//! Deterministic end-to-end coverage for the backfill paging engine (STRD-95).
//!
//! `evaluate_page` and `UserFlights` already have unit coverage in
//! `backfill.rs`; nothing exercised `BackfillEngine::run_user` itself against
//! the store with a scripted bridge. This file drives the engine directly
//! (no spawned tasks, no network) against a live, migrated database and a
//! `FakeBridge` that scripts pages, disconnects, pauses and a stuck waiter.

mod common;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use strands_server::auth::identity::BoxFuture;
use strands_server::whatsapp::backfill::{
    BackfillBridge, BackfillEngine, BackfillPageRequest, PageDelivery, PageOutcome, PageWaiter,
};
use strands_server::whatsapp::bridge::{BufferedMessage, Jid, WhatsAppError};
use strands_server::whatsapp::store;
use uuid::Uuid;

/// Short enough that a bug which actually hangs fails the test fast; long
/// enough that every scripted (immediately-resolving) outcome never trips it.
const TEST_TIMEOUT: Duration = Duration::from_millis(300);

async fn user(pool: &PgPool, label: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, google_sub, email, name) VALUES ($1, $2, $3, 'Test')")
        .bind(id)
        .bind(format!("whatsapp-backfill-engine-{label}-{id}"))
        .bind(format!("whatsapp-backfill-engine-{label}-{id}@example.com"))
        .execute(pool)
        .await
        .expect("insert test user");
    id
}

/// Seed one archived message so the engine has an anchor cursor for a fresh job.
async fn seed_anchor(
    pool: &PgPool,
    user_id: Uuid,
    chat_jid: &str,
    message_id: &str,
    sent_at_ms: i64,
) {
    sqlx::query(
        "INSERT INTO whatsapp_history_messages (user_id, chat_jid, message_id, sent_at, from_me, sender, body) \
         VALUES ($1, $2, $3, $4, false, NULL, 'anchor')",
    )
    .bind(user_id)
    .bind(chat_jid)
    .bind(message_id)
    .bind(at(sent_at_ms))
    .execute(pool)
    .await
    .expect("seed anchor message");
}

async fn only_job(pool: &PgPool, user_id: Uuid, identity_id: &str) -> store::BackfillJob {
    store::backfill_jobs(pool, user_id)
        .await
        .expect("list jobs")
        .into_iter()
        .find(|job| job.identity_id == identity_id)
        .expect("job exists")
}

fn at(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).expect("test timestamp in range")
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

/// `count` messages older than `start_ms`, one second further back each;
/// returns the block plus its oldest message's timestamp and id (the point
/// the engine should anchor its next request on).
fn older_block(
    chat: &str,
    prefix: &str,
    start_ms: i64,
    count: usize,
) -> (Vec<BufferedMessage>, i64, String) {
    let mut messages = Vec::with_capacity(count);
    let mut oldest_ms = start_ms;
    let mut oldest_id = String::new();
    for i in 0..count {
        let sent_at_ms = start_ms - 1_000 * (i as i64 + 1);
        let id = format!("{prefix}-{i:02}");
        let built = message(chat, &id, sent_at_ms);
        if i + 1 == count {
            oldest_ms = sent_at_ms;
            oldest_id = id;
        }
        messages.push(built);
    }
    (messages, oldest_ms, oldest_id)
}

/// One scripted answer to a page request, keyed per chat JID.
enum ScriptedOutcome {
    Delivered(PageDelivery),
    Disconnected,
    /// Never resolves: used to drive the engine's own page timeout.
    Pending,
}

#[derive(Default)]
struct Inner {
    requests: Mutex<Vec<BackfillPageRequest>>,
    responses: Mutex<HashMap<String, VecDeque<ScriptedOutcome>>>,
    next_id: Mutex<u64>,
    in_flight: Mutex<usize>,
    max_in_flight: Mutex<usize>,
}

/// Deterministic, in-process stand-in for the live `whatsapp-rust` transport.
struct FakeBridge(Arc<Inner>);

impl FakeBridge {
    fn new() -> Self {
        Self(Arc::new(Inner::default()))
    }

    /// Queue outcomes for one chat JID, answered in call order.
    fn script(&self, chat_jid: &str, outcomes: Vec<ScriptedOutcome>) {
        self.0
            .responses
            .lock()
            .expect("fake bridge responses lock")
            .entry(chat_jid.to_owned())
            .or_default()
            .extend(outcomes);
    }

    fn requests(&self) -> Vec<BackfillPageRequest> {
        self.0
            .requests
            .lock()
            .expect("fake bridge requests lock")
            .clone()
    }

    /// Highest number of page requests this bridge ever had outstanding at
    /// once; per-user serialization requires this to never exceed 1.
    fn max_in_flight(&self) -> usize {
        *self.0.max_in_flight.lock().expect("max in-flight lock")
    }
}

impl BackfillBridge for FakeBridge {
    fn generate_request_id(&self) -> String {
        let mut next_id = self.0.next_id.lock().expect("next id lock");
        *next_id += 1;
        format!("fake-req-{next_id}")
    }

    fn request_page(
        &self,
        request: BackfillPageRequest,
    ) -> BoxFuture<'static, Result<PageWaiter, WhatsAppError>> {
        self.0
            .requests
            .lock()
            .expect("fake bridge requests lock")
            .push(request.clone());

        let outcome = self
            .0
            .responses
            .lock()
            .expect("fake bridge responses lock")
            .get_mut(&request.chat_jid)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| {
                panic!(
                    "no scripted backfill page left for chat {}",
                    request.chat_jid
                )
            });

        {
            let mut in_flight = self.0.in_flight.lock().expect("in-flight lock");
            *in_flight += 1;
            let mut max_in_flight = self.0.max_in_flight.lock().expect("max in-flight lock");
            *max_in_flight = (*max_in_flight).max(*in_flight);
        }

        let inner = Arc::clone(&self.0);
        let waiter: PageWaiter = match outcome {
            ScriptedOutcome::Pending => Box::pin(std::future::pending()),
            ScriptedOutcome::Delivered(delivery) => Box::pin(async move {
                let mut in_flight = inner.in_flight.lock().expect("in-flight lock");
                *in_flight = in_flight.saturating_sub(1);
                PageOutcome::Delivered(delivery)
            }),
            ScriptedOutcome::Disconnected => Box::pin(async move {
                let mut in_flight = inner.in_flight.lock().expect("in-flight lock");
                *in_flight = in_flight.saturating_sub(1);
                PageOutcome::Disconnected
            }),
        };
        Box::pin(async move { Ok(waiter) })
    }

    fn forget_page(&self, _request_id: &str) {
        let mut in_flight = self.0.in_flight.lock().expect("in-flight lock");
        *in_flight = in_flight.saturating_sub(1);
    }
}

#[tokio::test]
async fn multi_page_over_50_no_cap() {
    let Some(pool) = common::connect("whatsapp_backfill_engine").await else {
        return;
    };
    let user_id = user(&pool, "multipage").await;
    let identity = "identity-multipage";
    let chat = "15551230101@s.whatsapp.net";
    const ANCHOR_MS: i64 = 1_700_000_000_000;
    seed_anchor(&pool, user_id, chat, "ANCHOR", ANCHOR_MS).await;

    let bridge = Arc::new(FakeBridge::new());
    let (page1, oldest1_ms, oldest1_id) = older_block(chat, "P1", ANCHOR_MS, 60);
    let (page2, oldest2_ms, oldest2_id) = older_block(chat, "P2", oldest1_ms, 60);
    let (page3, oldest3_ms, oldest3_id) = older_block(chat, "P3", oldest2_ms, 60);
    bridge.script(
        chat,
        vec![
            ScriptedOutcome::Delivered(PageDelivery {
                messages: page1,
                progress: Some(20),
                ..PageDelivery::default()
            }),
            ScriptedOutcome::Delivered(PageDelivery {
                messages: page2,
                progress: Some(50),
                ..PageDelivery::default()
            }),
            ScriptedOutcome::Delivered(PageDelivery {
                messages: page3,
                progress: Some(80),
                ..PageDelivery::default()
            }),
            // The phone has nothing older left: this page ends the job.
            ScriptedOutcome::Delivered(PageDelivery::default()),
        ],
    );

    let engine = BackfillEngine::with_timeout(
        pool.clone(),
        Arc::clone(&bridge) as Arc<dyn BackfillBridge>,
        TEST_TIMEOUT,
    );
    engine
        .select_chat(user_id, identity, chat)
        .await
        .expect("select chat");
    engine.run_user(user_id).await.expect("run user");

    let requests = bridge.requests();
    assert_eq!(
        requests.len(),
        4,
        "every page is requested in order, with no hidden page cap"
    );
    assert_eq!(requests[0].oldest_msg_id, "ANCHOR");
    assert_eq!(requests[1].oldest_msg_id, oldest1_id);
    assert_eq!(requests[2].oldest_msg_id, oldest2_id);
    assert_eq!(requests[3].oldest_msg_id, oldest3_id);

    let job = only_job(&pool, user_id, identity).await;
    assert_eq!(job.state, "completed");
    assert_eq!(
        job.pages, 3,
        "the exhaustion page advances no further cursor"
    );
    assert_eq!(job.added, 180);
    assert_eq!(job.cursor_message_id.as_deref(), Some(oldest3_id.as_str()));
    assert_eq!(
        job.cursor_sent_at.map(|ts| ts.timestamp_millis()),
        Some(oldest3_ms)
    );
}

#[tokio::test]
async fn duplicate_or_zero_new_stops_completed() {
    let Some(pool) = common::connect("whatsapp_backfill_engine").await else {
        return;
    };
    let user_id = user(&pool, "duplicate").await;
    let identity = "identity-duplicate";
    let chat = "15551230102@s.whatsapp.net";
    const ANCHOR_MS: i64 = 1_700_000_000_000;
    seed_anchor(&pool, user_id, chat, "ANCHOR", ANCHOR_MS).await;

    let bridge = Arc::new(FakeBridge::new());
    let already: HashSet<String> = ["D1".to_owned(), "D2".to_owned()].into_iter().collect();
    bridge.script(
        chat,
        vec![ScriptedOutcome::Delivered(PageDelivery {
            messages: vec![
                message(chat, "D1", ANCHOR_MS - 1_000),
                message(chat, "D2", ANCHOR_MS - 2_000),
            ],
            already_archived: already,
            ..PageDelivery::default()
        })],
    );

    let engine = BackfillEngine::with_timeout(
        pool.clone(),
        Arc::clone(&bridge) as Arc<dyn BackfillBridge>,
        TEST_TIMEOUT,
    );
    engine
        .select_chat(user_id, identity, chat)
        .await
        .expect("select chat");
    engine.run_user(user_id).await.expect("run user");

    assert_eq!(
        bridge.requests().len(),
        1,
        "one page is enough to see it is all already-archived duplicates"
    );

    let job = only_job(&pool, user_id, identity).await;
    assert_eq!(job.state, "completed");
    assert_eq!(
        job.added, 0,
        "already-archived ids are never double counted"
    );
    assert_eq!(job.pages, 1);
    assert!(
        job.last_error
            .as_deref()
            .is_some_and(|reason| reason.contains("already archived")),
        "the terminal reason is recorded: {:?}",
        job.last_error
    );
}

#[tokio::test]
async fn timeout_preserves_cursor() {
    let Some(pool) = common::connect("whatsapp_backfill_engine").await else {
        return;
    };
    let user_id = user(&pool, "timeout").await;
    let identity = "identity-timeout";
    let chat = "15551230103@s.whatsapp.net";
    const ANCHOR_MS: i64 = 1_700_000_000_000;
    seed_anchor(&pool, user_id, chat, "ANCHOR", ANCHOR_MS).await;

    // `run_user` never returns early on a `running` job: it keeps asking for
    // pages until a terminal state. So script one real page (advances the
    // cursor) followed by a page that never resolves, all on one bridge, and
    // let the engine's own short timeout trip on the second request.
    let bridge = Arc::new(FakeBridge::new());
    let (first_page, oldest_ms, oldest_id) = older_block(chat, "T1", ANCHOR_MS, 5);
    bridge.script(
        chat,
        vec![
            ScriptedOutcome::Delivered(PageDelivery {
                messages: first_page,
                progress: Some(10),
                ..PageDelivery::default()
            }),
            ScriptedOutcome::Pending,
        ],
    );
    let engine = BackfillEngine::with_timeout(
        pool.clone(),
        Arc::clone(&bridge) as Arc<dyn BackfillBridge>,
        Duration::from_millis(50),
    );
    engine
        .select_chat(user_id, identity, chat)
        .await
        .expect("select chat");
    engine.run_user(user_id).await.expect("run user");

    let after_timeout = only_job(&pool, user_id, identity).await;
    assert_eq!(after_timeout.state, "error");
    assert!(
        after_timeout
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("timed out")),
        "{:?}",
        after_timeout.last_error
    );
    assert_eq!(
        after_timeout.pages, 1,
        "the timed-out attempt never counts as a page"
    );
    assert_eq!(after_timeout.added, 5, "the timed-out attempt adds nothing");
    assert_eq!(
        after_timeout.cursor_message_id.as_deref(),
        Some(oldest_id.as_str())
    );
    assert_eq!(
        after_timeout.cursor_sent_at.map(|ts| ts.timestamp_millis()),
        Some(oldest_ms)
    );
}

#[tokio::test]
async fn disconnect_resume() {
    let Some(pool) = common::connect("whatsapp_backfill_engine").await else {
        return;
    };
    let user_id = user(&pool, "disconnect").await;
    let identity = "identity-disconnect";
    let chat = "15551230104@s.whatsapp.net";
    const ANCHOR_MS: i64 = 1_700_000_000_000;
    seed_anchor(&pool, user_id, chat, "ANCHOR", ANCHOR_MS).await;

    let flaky_bridge = Arc::new(FakeBridge::new());
    flaky_bridge.script(chat, vec![ScriptedOutcome::Disconnected]);
    let flaky_engine = BackfillEngine::with_timeout(
        pool.clone(),
        Arc::clone(&flaky_bridge) as Arc<dyn BackfillBridge>,
        TEST_TIMEOUT,
    );
    flaky_engine
        .select_chat(user_id, identity, chat)
        .await
        .expect("select chat");
    flaky_engine
        .run_user(user_id)
        .await
        .expect("run user with disconnect");

    let after_disconnect = only_job(&pool, user_id, identity).await;
    assert_eq!(
        after_disconnect.state, "running",
        "a disconnect leaves the job running, not errored"
    );
    assert_eq!(
        after_disconnect.cursor_message_id, None,
        "no answer landed, so the cursor never moved"
    );
    assert_eq!(flaky_bridge.requests().len(), 1);
    assert_eq!(flaky_bridge.requests()[0].oldest_msg_id, "ANCHOR");

    let working_bridge = Arc::new(FakeBridge::new());
    // Nothing older than the anchor: the next page ends the job.
    working_bridge.script(
        chat,
        vec![ScriptedOutcome::Delivered(PageDelivery::default())],
    );
    let working_engine = BackfillEngine::with_timeout(
        pool.clone(),
        Arc::clone(&working_bridge) as Arc<dyn BackfillBridge>,
        TEST_TIMEOUT,
    );
    working_engine
        .run_user(user_id)
        .await
        .expect("resume after reconnect");

    assert_eq!(
        working_bridge.requests()[0].oldest_msg_id,
        "ANCHOR",
        "resume anchors on the same cursor the disconnect left behind"
    );
    let after_resume = only_job(&pool, user_id, identity).await;
    assert_eq!(after_resume.state, "completed");
}

#[tokio::test]
async fn pause_resume() {
    let Some(pool) = common::connect("whatsapp_backfill_engine").await else {
        return;
    };
    let user_id = user(&pool, "pause").await;
    let identity = "identity-pause";
    let chat = "15551230105@s.whatsapp.net";
    const ANCHOR_MS: i64 = 1_700_000_000_000;
    seed_anchor(&pool, user_id, chat, "ANCHOR", ANCHOR_MS).await;

    let bridge = Arc::new(FakeBridge::new());
    let engine = BackfillEngine::with_timeout(
        pool.clone(),
        Arc::clone(&bridge) as Arc<dyn BackfillBridge>,
        TEST_TIMEOUT,
    );

    engine
        .select_chat(user_id, identity, chat)
        .await
        .expect("select chat");
    engine
        .deselect_chat(user_id, identity)
        .await
        .expect("deselect before any page runs");
    engine
        .run_user(user_id)
        .await
        .expect("paused run makes no request");
    assert!(
        bridge.requests().is_empty(),
        "a paused chat is never asked for a page"
    );
    assert_eq!(only_job(&pool, user_id, identity).await.state, "paused");

    bridge.script(
        chat,
        vec![ScriptedOutcome::Delivered(PageDelivery::default())],
    );
    engine
        .select_chat(user_id, identity, chat)
        .await
        .expect("reselect requeues");
    engine.run_user(user_id).await.expect("run after reselect");

    assert_eq!(bridge.requests().len(), 1);
    assert_eq!(only_job(&pool, user_id, identity).await.state, "completed");
}

#[tokio::test]
async fn per_user_serialization() {
    let Some(pool) = common::connect("whatsapp_backfill_engine").await else {
        return;
    };
    let user_id = user(&pool, "serial").await;
    let identity_a = "identity-serial-a";
    let identity_b = "identity-serial-b";
    let chat_a = "15551230106@s.whatsapp.net";
    let chat_b = "15551230107@s.whatsapp.net";
    const ANCHOR_MS: i64 = 1_700_000_000_000;
    seed_anchor(&pool, user_id, chat_a, "ANCHOR-A", ANCHOR_MS).await;
    seed_anchor(&pool, user_id, chat_b, "ANCHOR-B", ANCHOR_MS).await;

    let bridge = Arc::new(FakeBridge::new());
    bridge.script(
        chat_a,
        vec![ScriptedOutcome::Delivered(PageDelivery::default())],
    );
    bridge.script(
        chat_b,
        vec![ScriptedOutcome::Delivered(PageDelivery::default())],
    );

    let engine = BackfillEngine::with_timeout(
        pool.clone(),
        Arc::clone(&bridge) as Arc<dyn BackfillBridge>,
        TEST_TIMEOUT,
    );
    engine
        .select_chat(user_id, identity_a, chat_a)
        .await
        .expect("select a");
    engine
        .select_chat(user_id, identity_b, chat_b)
        .await
        .expect("select b");
    engine.run_user(user_id).await.expect("drive both jobs");

    assert_eq!(bridge.requests().len(), 2, "both chats are paged");
    assert_eq!(
        bridge.max_in_flight(),
        1,
        "run_user never has two page requests outstanding for one user"
    );
    assert_eq!(
        only_job(&pool, user_id, identity_a).await.state,
        "completed"
    );
    assert_eq!(
        only_job(&pool, user_id, identity_b).await.state,
        "completed"
    );
}
