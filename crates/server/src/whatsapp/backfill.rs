//! Per-chat WhatsApp history backfill paging engine (STRD-95).
//!
//! The durable job store in [`super::store`] records one backfill job per
//! chat identity. This module drives those jobs: it asks the phone for one
//! history page anchored on the oldest message already archived for the chat,
//! waits for the matching `HistorySync` answer, and advances the persisted
//! cursor one page at a time until a response adds nothing strictly older or
//! the phone says there is no more history.
//!
//! Properties held here:
//!
//! * **No total-message cap.** Page size is [`BACKFILL_PAGE_COUNT`]; the loop
//!   keeps going for as many pages as the phone keeps returning older
//!   messages. Only zero new strictly-older messages or an explicit phone
//!   exhaustion signal ends a job.
//! * **One in-flight page per user.** [`BackfillEngine::run_user`] is the
//!   only driver for a user's jobs and awaits each page before choosing the
//!   next job, so a second chat's request never overlaps a first chat's ask.
//! * **Timeouts are terminal for the attempt.** Every page has a deadline
//!   ([`BACKFILL_PAGE_TIMEOUT`], overridable for deterministic tests). A
//!   timeout records `error` while preserving the persisted cursor, so the
//!   job can never remain `running` forever.
//! * **A sent request is not an answer.** Only a matching delivered page
//!   advances the cursor or completes a job; a disconnect leaves the job
//!   `running` on its last persisted cursor for reconnect resume.
//! * **The transport is behind [`BackfillBridge`].** Tests script page
//!   outcomes without a phone or network; production wraps `whatsapp-rust`
//!   and correlates `peer_data_request_session_id` from `Event::HistorySync`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::PgPool;
use strands_core::UserId;

use super::bridge::{BufferedMessage, WhatsAppError};
use super::store::{self, BackfillJob, BackfillPageAdvance, HistoryCursor};
use crate::auth::identity::BoxFuture;
use crate::error::AppError;

/// Messages requested per on-demand history page. This is the per-request
/// ask count only; there is deliberately no cap on how many pages a job may
/// walk.
pub const BACKFILL_PAGE_COUNT: i32 = 50;

/// How long one page request may wait for the phone's matching history chunk
/// before the attempt is recorded as an error (cursor preserved).
pub const BACKFILL_PAGE_TIMEOUT: Duration = Duration::from_secs(45);

/// One page request sent to the phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillPageRequest {
    pub identity_id: String,
    pub chat_jid: String,
    /// Cursor the page request anchors on: the oldest archived message.
    pub oldest_msg_id: String,
    pub oldest_from_me: bool,
    pub oldest_sent_at_ms: i64,
    pub count: i32,
    /// Fresh correlation id generated before the request goes out.
    pub request_id: String,
}

/// One drained `HistorySync` page response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageDelivery {
    /// Messages carried by this response, already drained through the
    /// existing history chunk path.
    pub messages: Vec<BufferedMessage>,
    pub progress: Option<u32>,
    /// Message ids already archived for this chat immediately before this
    /// page was archived. Used to keep `added` honest and to stop on a page
    /// that only repeats archived history.
    pub already_archived: HashSet<String>,
    /// The phone explicitly signalled that no older history remains.
    pub exhausted: bool,
}

/// What waiting for a page request produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageOutcome {
    Delivered(PageDelivery),
    Timeout,
    Disconnected,
}

/// Future resolved with the outcome of one sent page request.
pub type PageWaiter = BoxFuture<'static, PageOutcome>;

/// Transport seam for the paging engine.
///
/// Production backs this with a live `whatsapp-rust` client; deterministic
/// tests implement it directly so pages, timeouts and disconnects are
/// scripted without a phone or compressed fixture.
pub trait BackfillBridge: Send + Sync {
    /// Generate a fresh message id usable as the request's correlation id
    /// before the request is sent.
    fn generate_request_id(&self) -> String;

    /// Send one page request. Resolving the outer future means the send
    /// attempt finished; the returned waiter resolves with the matching
    /// response, a timeout, or a disconnect.
    fn request_page(
        &self,
        request: BackfillPageRequest,
    ) -> BoxFuture<'static, Result<PageWaiter, WhatsAppError>>;

    /// Drop an outstanding waiter whose deadline already passed so a late
    /// answer cannot be routed to a stale caller.
    fn forget_page(&self, request_id: &str);
}

/// Where the next persisted cursor should point after one page, plus whether
/// the page terminates the job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BackfillCursorPoint {
    pub message_id: String,
    pub from_me: bool,
    pub sent_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageEvaluation {
    /// Oldest message in this page that is strictly older than the anchor,
    /// or `None` when the page carries nothing older.
    pub oldest_older: Option<BackfillCursorPoint>,
    /// New distinct strictly-older messages (not previously archived).
    pub added: i32,
    /// Terminal reason when this page ends the job.
    pub stop_reason: Option<String>,
}

/// Evaluate one delivered page against the job's anchor cursor.
///
/// A message is strictly older when its `(sent_at_ms, message_id)` sorts
/// before the cursor's pair. A page stops the job when it adds no distinct
/// strictly-older message, is empty for this chat, or the phone explicitly
/// signalled exhaustion.
pub(crate) fn evaluate_page(
    chat_jid: &str,
    cursor: &HistoryCursor,
    delivery: &PageDelivery,
) -> PageEvaluation {
    let page: Vec<&BufferedMessage> = delivery
        .messages
        .iter()
        .filter(|message| message.jid.as_str() == chat_jid)
        .collect();
    let chat_empty = page.is_empty();

    let mut older_by_id: HashMap<&str, BackfillCursorPoint> = HashMap::new();
    for message in &page {
        let sent_at_ms = message.sent_at.timestamp_millis();
        if (sent_at_ms, message.message_id.as_str())
            < (cursor.sent_at_ms, cursor.message_id.as_str())
        {
            older_by_id
                .entry(message.message_id.as_str())
                .or_insert_with(|| BackfillCursorPoint {
                    message_id: message.message_id.clone(),
                    from_me: message.from_me,
                    sent_at_ms,
                });
        }
    }

    let oldest_older = older_by_id
        .values()
        .min_by(|left, right| {
            (left.sent_at_ms, left.message_id.as_str())
                .cmp(&(right.sent_at_ms, right.message_id.as_str()))
        })
        .cloned();

    let new_messages = older_by_id
        .keys()
        .filter(|message_id| !delivery.already_archived.contains(**message_id))
        .count();
    let added = i32::try_from(new_messages).unwrap_or(i32::MAX);

    let stop_reason = if delivery.exhausted || delivery.progress == Some(100) {
        Some("completed: the phone signalled history exhaustion".to_owned())
    } else if chat_empty {
        Some("completed: the phone returned no messages for this chat".to_owned())
    } else if oldest_older.is_none() {
        Some("completed: page added no strictly older distinct message".to_owned())
    } else if added == 0 {
        Some(
            "completed: page added no new strictly older messages (all already archived)"
                .to_owned(),
        )
    } else {
        None
    };

    PageEvaluation {
        oldest_older,
        added,
        stop_reason,
    }
}

/// One worker slot per user; a trigger arriving while the worker runs queues
/// one rerun instead of starting a second concurrent driver.
#[derive(Default)]
struct UserFlights {
    workers: Mutex<HashMap<UserId, WorkerState>>,
}

#[derive(Default, Clone, Copy)]
struct WorkerState {
    running: bool,
    rerun: bool,
}

impl UserFlights {
    /// Returns true when the caller now owns the worker for `user`.
    fn begin(&self, user: UserId) -> bool {
        let mut workers = self.workers.lock().expect("worker map is never poisoned");
        match workers.get_mut(&user) {
            Some(state) if state.running => {
                state.rerun = true;
                false
            }
            _ => {
                workers.insert(
                    user,
                    WorkerState {
                        running: true,
                        rerun: false,
                    },
                );
                true
            }
        }
    }

    /// Finish one driver pass: true means another pass was requested while it ran.
    fn step_done(&self, user: UserId) -> bool {
        let mut workers = self.workers.lock().expect("worker map is never poisoned");
        match workers.get_mut(&user) {
            Some(state) if state.rerun => {
                state.rerun = false;
                true
            }
            _ => {
                workers.remove(&user);
                false
            }
        }
    }
}

/// Drives backfill jobs page by page, serialized per user.
pub struct BackfillEngine {
    pool: PgPool,
    bridge: Arc<dyn BackfillBridge>,
    timeout: Duration,
    flights: UserFlights,
    /// Identities the user explicitly deselected; a page already in flight is
    /// allowed to land, then the job is left paused before the next page.
    paused: Mutex<HashSet<(UserId, String)>>,
}

impl BackfillEngine {
    /// Engine with the production page timeout.
    pub fn new(pool: PgPool, bridge: Arc<dyn BackfillBridge>) -> Arc<Self> {
        Self::with_timeout(pool, bridge, BACKFILL_PAGE_TIMEOUT)
    }

    /// Engine with an explicit page timeout, for deterministic tests.
    pub fn with_timeout(
        pool: PgPool,
        bridge: Arc<dyn BackfillBridge>,
        timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            bridge,
            timeout,
            flights: UserFlights::default(),
            paused: Mutex::new(HashSet::new()),
        })
    }

    fn is_paused(&self, user_id: UserId, identity_id: &str) -> bool {
        self.paused
            .lock()
            .expect("paused set is never poisoned")
            .contains(&(user_id, identity_id.to_owned()))
    }

    fn clear_paused(&self, user_id: UserId, identity_id: &str) {
        self.paused
            .lock()
            .expect("paused set is never poisoned")
            .remove(&(user_id, identity_id.to_owned()));
    }

    /// Enqueue (or resume) one chat's backfill job and make it runnable.
    ///
    /// A paused or errored job is requeued preserving its cursor/counters; a
    /// completed job stays completed, and a queued/running job keeps going.
    /// The caller (the live session) kicks the user's worker afterwards.
    pub async fn select_chat(
        &self,
        user_id: UserId,
        identity_id: &str,
        chat_jid: &str,
    ) -> Result<(), AppError> {
        self.clear_paused(user_id, identity_id);
        let job = store::enqueue_backfill_job(&self.pool, user_id, identity_id, chat_jid).await?;
        if matches!(job.state.as_str(), "paused" | "error") {
            store::retry_backfill_job(&self.pool, user_id, identity_id).await?;
        }
        Ok(())
    }

    /// Pause one chat before its next page. An in-flight page is not
    /// cancelled; the driver notices the pause when that page lands and does
    /// not request another until the chat is selected again.
    pub async fn deselect_chat(&self, user_id: UserId, identity_id: &str) -> Result<(), AppError> {
        self.paused
            .lock()
            .expect("paused set is never poisoned")
            .insert((user_id, identity_id.to_owned()));
        store::pause_backfill_job(&self.pool, user_id, identity_id).await?;
        Ok(())
    }

    /// Start a user's driver unless one is already running; a trigger that
    /// arrives mid-pass queues one more pass after it finishes.
    pub fn kick(self: &Arc<Self>, user_id: UserId) {
        if !self.flights.begin(user_id) {
            return;
        }
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if let Err(error) = engine.run_user(user_id).await {
                    tracing::warn!(%user_id, ?error, "whatsapp backfill engine pass failed");
                }
                if !engine.flights.step_done(user_id) {
                    break;
                }
            }
        });
    }

    /// Drive every runnable job for one user, one page at a time, until none
    /// remain or the link disconnects. Public so tests can await one full
    /// deterministic pass and so reconnect can resume without spawning.
    pub async fn run_user(&self, user_id: UserId) -> Result<(), AppError> {
        loop {
            let Some(job) = self.next_job(user_id).await? else {
                return Ok(());
            };
            if !self.run_page(user_id, job).await? {
                return Ok(());
            }
        }
    }

    /// Pick the next runnable job: an already-running job resumes from its
    /// persisted cursor; otherwise claim the oldest queued job.
    async fn next_job(&self, user_id: UserId) -> Result<Option<BackfillJob>, AppError> {
        let jobs = store::backfill_jobs(&self.pool, user_id).await?;
        if let Some(running) = jobs
            .into_iter()
            .find(|job| job.state == "running" && !self.is_paused(user_id, &job.identity_id))
        {
            return Ok(Some(running));
        }
        match store::claim_next_backfill_job(&self.pool, user_id).await? {
            Some(job) if self.is_paused(user_id, &job.identity_id) => {
                store::pause_backfill_job(&self.pool, user_id, &job.identity_id).await?;
                Ok(None)
            }
            other => Ok(other),
        }
    }

    /// Anchor the next request: the job's persisted cursor, or for a fresh
    /// job the oldest archived message for its current chat.
    async fn anchor_cursor(
        &self,
        user_id: UserId,
        job: &BackfillJob,
    ) -> Result<Option<HistoryCursor>, AppError> {
        if let Some((_cursor_jid, cursor)) = job.cursor() {
            return Ok(Some(cursor));
        }
        let mut oldest = store::oldest_history_message_per_chat(&self.pool, user_id).await?;
        Ok(oldest.remove(&job.current_jid))
    }

    /// Ask for and handle one page for `job`. Returns false when the link
    /// disconnected and the pass should stop until reconnect resumes it.
    async fn run_page(&self, user_id: UserId, job: BackfillJob) -> Result<bool, AppError> {
        let identity_id = job.identity_id.clone();
        let chat_jid = job.current_jid.clone();
        let Some(cursor) = self.anchor_cursor(user_id, &job).await? else {
            store::error_backfill_job(
                &self.pool,
                user_id,
                &identity_id,
                &format!(
                    "no archived message to anchor backfill for chat {chat_jid}; import the chat before backfilling older history"
                ),
            )
            .await?;
            return Ok(true);
        };

        let request_id = self.bridge.generate_request_id();
        let request = BackfillPageRequest {
            identity_id: identity_id.clone(),
            chat_jid: chat_jid.clone(),
            oldest_msg_id: cursor.message_id.clone(),
            oldest_from_me: cursor.from_me,
            oldest_sent_at_ms: cursor.sent_at_ms,
            count: BACKFILL_PAGE_COUNT,
            request_id: request_id.clone(),
        };

        let attempt = tokio::time::timeout(self.timeout, async {
            let waiter = self.bridge.request_page(request.clone()).await?;
            Ok::<PageOutcome, WhatsAppError>(waiter.await)
        })
        .await;

        let timeout_reason = || {
            format!(
                "backfill page timed out after {} ms waiting for the phone; cursor preserved",
                self.timeout.as_millis()
            )
        };

        let outcome = match attempt {
            Err(_) => {
                self.bridge.forget_page(&request_id);
                store::error_backfill_job(&self.pool, user_id, &identity_id, &timeout_reason())
                    .await?;
                return Ok(true);
            }
            Ok(Err(error)) => {
                self.bridge.forget_page(&request_id);
                store::error_backfill_job(
                    &self.pool,
                    user_id,
                    &identity_id,
                    &format!("backfill page request failed: {error}"),
                )
                .await?;
                return Ok(true);
            }
            Ok(Ok(PageOutcome::Timeout)) => {
                self.bridge.forget_page(&request_id);
                store::error_backfill_job(&self.pool, user_id, &identity_id, &timeout_reason())
                    .await?;
                return Ok(true);
            }
            Ok(Ok(PageOutcome::Disconnected)) => {
                // The link dropped with no answer: the request was sent but
                // not delivered, so never complete it and never advance its
                // cursor. Leave it running for the reconnect resume hook.
                tracing::info!(
                    %user_id,
                    chat_jid,
                    request_id,
                    "whatsapp backfill page disconnected before an answer; leaving job on its cursor"
                );
                return Ok(false);
            }
            Ok(Ok(PageOutcome::Delivered(delivery))) => delivery,
        };

        let evaluation = evaluate_page(&chat_jid, &cursor, &outcome);
        if let Some(oldest) = &evaluation.oldest_older {
            store::advance_backfill_page(
                &self.pool,
                user_id,
                &identity_id,
                BackfillPageAdvance {
                    cursor_jid: &chat_jid,
                    cursor_message_id: &oldest.message_id,
                    cursor_from_me: oldest.from_me,
                    cursor_sent_at_ms: oldest.sent_at_ms,
                    added_delta: evaluation.added,
                },
            )
            .await?;
        }

        if let Some(reason) = &evaluation.stop_reason {
            store::complete_backfill_job(&self.pool, user_id, &identity_id, Some(reason)).await?;
            self.clear_paused(user_id, &identity_id);
            return Ok(true);
        }

        // Deselect happened while this page was in flight. The landed page
        // has been recorded above; pause before requesting the next page and
        // wait for reselect to resume from this cursor.
        if self.is_paused(user_id, &identity_id) {
            store::pause_backfill_job(&self.pool, user_id, &identity_id).await?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whatsapp::bridge::Jid;
    use chrono::DateTime;
    use uuid::Uuid;

    fn at(millis: i64) -> DateTime<chrono::Utc> {
        DateTime::from_timestamp_millis(millis).expect("test timestamp in range")
    }

    fn message(chat: &str, id: &str, sent_at_ms: i64) -> BufferedMessage {
        BufferedMessage {
            jid: Jid::parse(chat).expect("valid test jid"),
            message_id: id.to_owned(),
            sent_at: at(sent_at_ms),
            from_me: false,
            sender: None,
            body: format!("body {id}"),
            media: None,
        }
    }

    fn cursor(sent_at_ms: i64, id: &str) -> HistoryCursor {
        HistoryCursor {
            message_id: id.to_owned(),
            from_me: false,
            sent_at_ms,
        }
    }

    const CHAT: &str = "15551230000@s.whatsapp.net";

    #[test]
    fn evaluate_page_requires_strictly_older_messages_with_id_tiebreak() {
        let anchor = cursor(1_000, "M2");
        // Same instant, lexicographically smaller id is older; same id and
        // newer id are not.
        let older = message(CHAT, "M1", 1_000);
        let same = message(CHAT, "M2", 1_000);
        let newer = message(CHAT, "M3", 1_000);

        let with_older = evaluate_page(
            CHAT,
            &anchor,
            &PageDelivery {
                messages: vec![same.clone(), newer.clone(), older],
                ..PageDelivery::default()
            },
        );
        assert_eq!(with_older.added, 1);
        assert_eq!(
            with_older
                .oldest_older
                .as_ref()
                .map(|point| point.message_id.as_str()),
            Some("M1"),
            "the strictly older id becomes the next anchor"
        );
        assert!(with_older.stop_reason.is_none());

        let without_older = evaluate_page(
            CHAT,
            &anchor,
            &PageDelivery {
                messages: vec![same, newer],
                ..PageDelivery::default()
            },
        );
        assert_eq!(without_older.added, 0);
        assert!(without_older.oldest_older.is_none());
        assert!(
            without_older
                .stop_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("no strictly older")),
            "{:?}",
            without_older.stop_reason
        );
    }

    #[test]
    fn evaluate_page_stops_when_older_messages_are_all_already_archived() {
        let anchor = cursor(2_000, "C");
        let duplicates = vec![message(CHAT, "D2", 1_500), message(CHAT, "D1", 1_500)];
        let already: HashSet<String> = ["D1", "D2"].into_iter().map(str::to_owned).collect();

        let evaluation = evaluate_page(
            CHAT,
            &anchor,
            &PageDelivery {
                messages: duplicates,
                already_archived: already,
                ..PageDelivery::default()
            },
        );

        assert_eq!(evaluation.added, 0, "no archived row is counted twice");
        assert_eq!(
            evaluation
                .oldest_older
                .as_ref()
                .map(|point| point.message_id.as_str()),
            Some("D1"),
            "the oldest returned message still anchors the next span"
        );
        assert!(
            evaluation
                .stop_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("already archived")),
            "{:?}",
            evaluation.stop_reason
        );
    }

    #[test]
    fn evaluate_page_treats_phone_progress_exhaustion_as_terminal() {
        let anchor = cursor(2_000, "C");
        let evaluation = evaluate_page(
            CHAT,
            &anchor,
            &PageDelivery {
                messages: vec![message(CHAT, "B1", 1_000)],
                progress: Some(100),
                ..PageDelivery::default()
            },
        );

        assert_eq!(
            evaluation.added, 1,
            "the landed page still counts its new message"
        );
        assert!(
            evaluation
                .stop_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("exhaustion")),
            "explicit phone exhaustion must end the job: {:?}",
            evaluation.stop_reason
        );
    }

    #[test]
    fn evaluate_page_ignores_messages_from_other_chats() {
        let anchor = cursor(2_000, "C");
        let evaluation = evaluate_page(
            CHAT,
            &anchor,
            &PageDelivery {
                messages: vec![message("15559999999@s.whatsapp.net", "X1", 1_000)],
                ..PageDelivery::default()
            },
        );

        assert_eq!(evaluation.added, 0);
        assert!(evaluation.oldest_older.is_none());
        assert!(
            evaluation
                .stop_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("no messages for this chat")),
            "{:?}",
            evaluation.stop_reason
        );
    }

    #[test]
    fn evaluate_page_dedupes_repeated_ids_before_counting_added() {
        let anchor = cursor(2_000, "C");
        let evaluation = evaluate_page(
            CHAT,
            &anchor,
            &PageDelivery {
                messages: vec![message(CHAT, "B1", 1_000), message(CHAT, "B1", 1_000)],
                ..PageDelivery::default()
            },
        );
        assert_eq!(evaluation.added, 1, "one id is one archived message");
        assert!(evaluation.stop_reason.is_none());
    }

    #[test]
    fn user_flights_run_one_worker_per_user_and_queue_one_rerun() {
        let flights = UserFlights::default();
        let user = Uuid::new_v4();
        let other = Uuid::new_v4();

        assert!(flights.begin(user), "first trigger owns the worker");
        assert!(
            !flights.begin(user),
            "a second trigger for the same user must not start a second concurrent driver"
        );
        assert!(
            flights.begin(other),
            "a different user has its own worker slot"
        );
        assert!(
            flights.step_done(user),
            "the queued trigger keeps this user's worker alive for one more pass"
        );
        assert!(
            !flights.step_done(user),
            "without another trigger the worker exits"
        );
        assert!(
            flights.begin(user),
            "a later trigger starts a fresh worker after exit"
        );
    }
}
