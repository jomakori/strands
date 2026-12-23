//! The `whatsapp-rust` transport behind the link.
//!
//! One [`LiveSession`] per account. It owns a `whatsapp-rust` client on a
//! background task and keeps the pairing surface (QR / pair code) plus the
//! chats it has seen in memory.
//!
//! Deliberate properties of this layer:
//!
//! * **Read-only.** No send path exists here. The type implements only
//!   [`WhatsAppSession`], which has no method that transmits a message, and
//!   the inbound handler copies text out of the event and nothing else.
//! * **Allowlist-blind.** Filtering by chat lives in `store::write_messages`
//!   (one place, exercised by tests). This layer buffers what arrives; a chat
//!   that is not allowlisted is dropped before it can become a note.
//! * **Pairing is server-driven.** `open` returns as soon as the client is
//!   spawned, with [`LinkState::AwaitingScan`]; the QR / pair code arrives on
//!   a callback and is surfaced through `state()`.
//!
//! ## Session durability
//!
//! The client uses `whatsapp-rust-sqlite-storage` behind a private SQLite file
//! in the process temp directory. `park` stops the client, waits for it to
//! release the backend, and returns the database bytes; `open(restore)` writes
//! those bytes back before opening the store. The server seals the bytes in
//! Postgres (`connector_secrets`) on shutdown, so a restart restores the device
//! instead of asking for another scan. The temp file is removed as soon as the
//! session is parked or dropped.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::DateTime;
use sqlx::PgPool;
use strands_core::UserId;
use uuid::Uuid;
use whatsapp_rust::pair_code::{PairCodeOptions, PairError};
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::store::device::{Device, DevicePropsOverride, default_history_sync_config};
use whatsapp_rust::wacore::store::traits::DeviceStore;
use whatsapp_rust::wacore::types::events::LazyHistorySync;
use whatsapp_rust::waproto::whatsapp::device_props::PlatformType;
use whatsapp_rust::waproto::whatsapp::message::peer_data_operation_request_response_message::peer_data_operation_result::FullHistorySyncOnDemandResponseCode;

use super::bridge::{
    BufferedMessage, ChatSummary, GroupMember, Jid, LinkState, MediaKind, PairingCode,
    SessionFactory, WhatsAppError, WhatsAppSession,
};
use super::history;
use super::store::{self, HistoryChunkSync};
use crate::auth::identity::BoxFuture;
use crate::error::AppError;

/// Bound on the in-memory inbox. A phone that syncs years of history at once
/// must not grow the process without limit; the oldest entries are dropped
/// first, because `peek`/`drain` consume the buffer from the front.
const BUFFER_LIMIT: usize = 5_000;

/// How long a pair-code request waits for the socket handshake to finish.
const PAIR_SOCKET_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a shutdown may take before the session is abandoned. Parking or
/// unlinking must not hang a request: the device is already gone by then.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// WhatsApp throttles pair-code requests per phone number and answers its own
/// throttle with `bad-request`, the same status as malformed input, so the
/// client is told both what happened and what still works.
const PAIR_THROTTLED: &str = "WhatsApp is limiting pair-code requests for this number: wait a \
     minute, then try again or scan the QR code";

/// A pair-code failure in the words the pairing screen can show.
fn pair_refusal_text(error: &PairError) -> String {
    if error.lost_the_flow_to_another_request() {
        return "a pairing code is already live: enter it, or wait for it to expire".to_owned();
    }
    match error.rejection() {
        Some(rejection) if rejection.is_throttled() => PAIR_THROTTLED.to_owned(),
        _ => format!("WhatsApp refused the pairing code ({error}): scan the QR code instead"),
    }
}

/// Existing links were paired with recent-only props.
fn is_relink_marker(row: &store::HistorySyncRow) -> bool {
    row.state == "idle"
        && row
            .last_error
            .as_deref()
            .is_some_and(|message| message.contains("re-link"))
}

/// A restored link needs an on-demand request when its stored device props are
/// not the full-sync row, or when an earlier build left the legacy relink marker.
fn needs_full_history_recovery(restored: bool, props_ready: bool, relink_marker: bool) -> bool {
    restored && (!props_ready || relink_marker)
}

/// Whether the stored device props advertise the full-history on-demand row.
fn has_full_history_props(device: &Device) -> bool {
    device.device_props.require_full_sync == Some(true)
        && device
            .device_props
            .history_sync_config
            .as_option()
            .and_then(|config| config.on_demand_ready)
            .unwrap_or(false)
}

/// One request per restored session; connection retries must not loop.
#[derive(Default)]
struct HistoryRecoveryGate(AtomicBool);

impl HistoryRecoveryGate {
    fn claim(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }
}

/// The primary's answer to a full-history on-demand request, in picker words.
fn history_response_error(
    code: Option<FullHistorySyncOnDemandResponseCode>,
) -> Option<&'static str> {
    use FullHistorySyncOnDemandResponseCode as Code;
    match code {
        Some(Code::REQUEST_SUCCESS) => None,
        Some(Code::REQUEST_TIME_EXPIRED) => Some(
            "WhatsApp's full history request expired before the phone answered; retrying on the next reconnect",
        ),
        Some(Code::DECLINED_SHARING_HISTORY) => Some(
            "the phone declined to share full history — enable history sharing in WhatsApp on the phone",
        ),
        Some(Code::GENERIC_ERROR) => {
            Some("WhatsApp could not prepare the full history from the phone")
        }
        Some(Code::ERROR_REQUEST_ON_NON_SMB_PRIMARY) => Some(
            "the primary phone cannot serve full history on demand because it is not an SMB primary",
        ),
        Some(Code::ERROR_HOSTED_DEVICE_NOT_CONNECTED) => Some(
            "the phone is not connected to WhatsApp, so it could not answer the full history request",
        ),
        Some(Code::ERROR_HOSTED_DEVICE_LOGIN_TIME_NOT_SET) => Some(
            "the phone has not set its WhatsApp login time, so it could not answer the full history request",
        ),
        Some(Code::ERROR_MULTI_PROVIDER_NOT_CONFIGURED) => {
            Some("the phone's multi-provider setup is not configured for full history sharing")
        }
        None | Some(_) => Some("WhatsApp returned an unknown response to the full history request"),
    }
}

/// The `win_hybrid` device-props row that asks WhatsApp for a full backfill.
fn full_sync_device_props() -> DevicePropsOverride {
    DevicePropsOverride::new()
        .with_platform_type(PlatformType::UWP)
        .with_require_full_sync(true)
        .with_history_sync_config(
            default_history_sync_config()
                .with_full_sync_days_limit(365)
                .with_on_demand_ready(true)
                .with_complete_on_demand_ready(true),
        )
}

/// A pool handle for the durable history archive.
#[derive(Clone)]
struct ArchiveSink {
    pool: PgPool,
}

/// Map one drained chunk's progress to a persisted sync state and percent.
fn chunk_sync_status(progress: Option<u32>, failed: Option<&str>) -> (&'static str, i16) {
    let percent = progress.unwrap_or(0).min(100) as i16;
    let state = match failed {
        Some(_) => "error",
        None if percent >= 100 => "completed",
        None => "running",
    };
    (state, percent)
}

/// One drained history chunk ready to be archived and counted.
struct DrainedHistoryChunk<'a> {
    chats: &'a [ChatSummary],
    messages: &'a [BufferedMessage],
    chunk_order: Option<u32>,
    sync_type: i32,
    progress: Option<u32>,
    failed: Option<&'a str>,
}

async fn persist_history_chunk(
    sink: &ArchiveSink,
    user_id: Uuid,
    chunk: DrainedHistoryChunk<'_>,
) -> Result<(), AppError> {
    let DrainedHistoryChunk {
        chats,
        messages,
        chunk_order,
        sync_type,
        progress,
        failed,
    } = chunk;
    store::upsert_history_messages(&sink.pool, user_id, messages).await?;
    store::save_history_chats(&sink.pool, user_id, chats).await?;
    let (state, percent) = chunk_sync_status(progress, failed);
    store::record_history_chunk(
        &sink.pool,
        user_id,
        HistoryChunkSync {
            state,
            percent,
            chunk_order: chunk_order.and_then(|order| i32::try_from(order).ok()),
            sync_type: Some(sync_type),
            messages: i32::try_from(messages.len()).unwrap_or(i32::MAX),
            chats: i32::try_from(chats.len()).unwrap_or(i32::MAX),
            last_error: failed,
        },
    )
    .await
}

/// State shared with the client's event callbacks.
///
/// `std::sync::Mutex` on purpose: every critical section is a handful of
/// clones, and none is held across an await.
struct Shared {
    state: Mutex<LinkState>,
    chats: Mutex<BTreeMap<Jid, ChatSummary>>,
    buffer: Mutex<Vec<BufferedMessage>>,
    /// Why the last pair-code request produced nothing, until a code arrives.
    pair_refusal: Mutex<Option<String>>,
}

impl Shared {
    fn new(state: LinkState) -> Self {
        Self {
            state: Mutex::new(state),
            chats: Mutex::new(BTreeMap::new()),
            buffer: Mutex::new(Vec::new()),
            pair_refusal: Mutex::new(None),
        }
    }

    fn state(&self) -> LinkState {
        self.state
            .lock()
            .expect("link state is never poisoned")
            .clone()
    }

    /// Drive the committed state machine. Late events from a dead connection
    /// are rejected there (a late QR must not resurrect an unlinked device),
    /// so an error here is expected noise, not a failure to report.
    fn mutate(&self, event: impl FnOnce(&mut LinkState) -> Result<(), super::bridge::LinkError>) {
        let mut state = self.state.lock().expect("link state is never poisoned");
        let _ = event(&mut state);
    }

    /// Why the last pair-code request produced nothing, if it did.
    fn pair_refusal(&self) -> Option<String> {
        self.pair_refusal
            .lock()
            .expect("pair refusal is never poisoned")
            .clone()
    }

    fn record_refusal(&self, reason: String) {
        *self
            .pair_refusal
            .lock()
            .expect("pair refusal is never poisoned") = Some(reason);
    }

    /// A code arrived, so the earlier refusal no longer describes anything.
    fn clear_refusal(&self) {
        *self
            .pair_refusal
            .lock()
            .expect("pair refusal is never poisoned") = None;
    }

    fn record(&self, ctx: &MessageContext, archive: Option<&ArchiveSink>, user_id: Uuid) {
        let Ok(chat) = Jid::parse(&ctx.info.source.chat.to_string()) else {
            // A JID this server cannot address can never be allowlisted, so
            // dropping it loses nothing an import could have used.
            return;
        };
        // A group's name is its subject, which history sync supplies; the push
        // name here belongs to whoever just spoke, so it may name a 1:1 chat
        // only. A group already named by an import keeps that subject.
        let display_name = (!chat.is_group())
            .then(|| ctx.info.push_name.trim())
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let summary = ChatSummary {
            is_group: chat.is_group(),
            jid: chat.clone(),
            display_name,
        };
        if let Ok(mut chats) = self.chats.lock() {
            upsert(&mut chats, &summary);
        }

        let message = BufferedMessage {
            jid: chat.clone(),
            message_id: ctx.info.id.to_string(),
            sent_at: DateTime::from_timestamp_millis(ctx.info.timestamp.as_millis())
                .unwrap_or_default(),
            from_me: ctx.info.source.is_from_me,
            sender: Some(ctx.info.source.sender.to_string()),
            body: ctx.message.text_content().unwrap_or_default().to_owned(),
            media: media_kind(&ctx.message),
        };

        self.append(vec![message.clone()]);

        // Durably persist to archive if configured, without blocking the in-memory append.
        if let Some(sink) = archive {
            let pool = sink.pool.clone();
            let msg = message;
            let chat = summary;
            tokio::spawn(async move {
                if let Err(e) = store::upsert_history_messages(&pool, user_id, &[msg]).await {
                    tracing::warn!(%user_id, ?e, "failed to archive live message");
                }
                if let Err(e) = store::upsert_chat(&pool, user_id, &chat).await {
                    tracing::warn!(%user_id, ?e, "failed to archive live chat");
                }
            });
        }
    }

    /// Fold one drained history chunk into the cache: chats in a single lock
    /// acquisition, then the inbox in another, each chat and message inserted
    /// once so a re-sync cannot duplicate what the live path already recorded.
    fn merge(&self, chunk: history::Chunk) -> Cached {
        if let Ok(mut chats) = self.chats.lock() {
            for incoming in &chunk.chats {
                upsert(&mut chats, incoming);
            }
        }
        self.append(chunk.messages)
    }

    /// Remove only the identified messages, keyed by `(chat JID, message id)`,
    /// keeping every message that was not part of the written batch.
    fn consume(&self, messages: &[(Jid, String)]) -> Vec<BufferedMessage> {
        let Ok(mut buffer) = self.buffer.lock() else {
            return Vec::new();
        };
        let targets: HashSet<(&str, &str)> = messages
            .iter()
            .map(|(jid, message_id)| (jid.as_str(), message_id.as_str()))
            .collect();
        let mut consumed = Vec::new();
        buffer.retain(|message| {
            if targets.contains(&(message.jid.as_str(), message.message_id.as_str())) {
                consumed.push(message.clone());
                false
            } else {
                true
            }
        });
        consumed
    }

    /// Append to the inbox in one pass: drop entries already buffered (same
    /// chat, same message id), then evict from the front until the bound holds.
    fn append(&self, incoming: Vec<BufferedMessage>) -> Cached {
        let Ok(mut buffer) = self.buffer.lock() else {
            return Cached::default();
        };
        let mut known: HashSet<(Jid, String)> = buffer
            .iter()
            .map(|message| (message.jid.clone(), message.message_id.clone()))
            .collect();
        let fresh: Vec<BufferedMessage> = incoming
            .into_iter()
            .filter(|message| known.insert((message.jid.clone(), message.message_id.clone())))
            .collect();
        // A chunk larger than the bound keeps its newest tail: the oldest
        // history is the least interesting part of a resync.
        let overflow = fresh.len().saturating_sub(BUFFER_LIMIT);
        let buffered = fresh.len() - overflow;
        let room = BUFFER_LIMIT.saturating_sub(fresh.len());
        let dropped = buffer.len().saturating_sub(room);
        buffer.drain(..dropped);
        buffer.extend(fresh.into_iter().skip(overflow));
        Cached {
            buffered,
            evicted: dropped + overflow,
        }
    }
}

/// What one chunk actually put in the cache, after dedupe and eviction.
#[derive(Debug, Default, Clone, Copy)]
struct Cached {
    buffered: usize,
    evicted: usize,
}

/// Insert a chat, or fill in what the row is missing. Chats are keyed by their
/// normalised JID, so an import and a live message about the same conversation
/// land on one row: nothing is duplicated and a name is never erased by an
/// event that had none.
fn upsert(chats: &mut BTreeMap<Jid, ChatSummary>, incoming: &ChatSummary) {
    match chats.get_mut(&incoming.jid) {
        Some(known) => {
            if incoming.display_name.is_some() {
                known.display_name.clone_from(&incoming.display_name);
            }
        }
        None => {
            chats.insert(incoming.jid.clone(), incoming.clone());
        }
    }
}

/// Classify an inbound attachment without downloading it. `text_content`
/// covers captions, so a captioned photo still imports as text; this only
/// names what the import report counted as skipped.
///
/// Shared with [`super::history`], which classifies imported messages the same
/// way so a history sync and the live path agree on what counts as media.
pub(super) fn media_kind(message: &wa::Message) -> Option<MediaKind> {
    if message.image_message.is_set() {
        Some(MediaKind::Image)
    } else if message.video_message.is_set() || message.ptv_message.is_set() {
        Some(MediaKind::Video)
    } else if message.audio_message.is_set() {
        Some(MediaKind::Audio)
    } else if message.document_message.is_set() {
        Some(MediaKind::Document)
    } else if message.sticker_message.is_set() {
        Some(MediaKind::Sticker)
    } else {
        None
    }
}

/// Private SQLite file holding one account's device state while the client runs.
struct SessionFiles {
    dir: PathBuf,
    db: PathBuf,
}

impl SessionFiles {
    async fn create() -> Result<Self, WhatsAppError> {
        let dir = std::env::temp_dir().join(format!("strands-whatsapp-{}", Uuid::new_v4()));
        create_private_dir(&dir)
            .map_err(|error| WhatsAppError::Transport(format!("session directory: {error}")))?;
        let db = dir.join("session.sqlite");
        Ok(Self { dir, db })
    }

    fn url(&self) -> Result<&str, WhatsAppError> {
        self.db
            .to_str()
            .ok_or_else(|| WhatsAppError::Transport("session path is not UTF-8".to_owned()))
    }

    async fn read(&self) -> std::io::Result<Vec<u8>> {
        tokio::fs::read(&self.db).await
    }

    async fn remove(&self) {
        if let Err(error) = tokio::fs::remove_dir_all(&self.dir).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "whatsapp session directory was not removed");
        }
    }
}

impl Drop for SessionFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(dir)
    }
}

/// Open the SQLite backend, first laying down parked bytes when restoring.
async fn open_store(
    files: &SessionFiles,
    restore: Option<&[u8]>,
) -> Result<SqliteStore, WhatsAppError> {
    if let Some(bytes) = restore {
        tokio::fs::write(&files.db, bytes)
            .await
            .map_err(|error| WhatsAppError::Transport(format!("session restore: {error}")))?;
    }
    SqliteStore::open(files.url()?)
        .await
        .map_err(|error| WhatsAppError::Transport(format!("session store: {error}")))
}

/// One account's live client.
pub struct LiveSession {
    shared: Arc<Shared>,
    handle: Mutex<Option<BotHandle>>,
    files: SessionFiles,
}

impl WhatsAppSession for LiveSession {
    fn state(&self) -> LinkState {
        self.shared.state()
    }

    fn chats(&self) -> Vec<ChatSummary> {
        self.shared
            .chats
            .lock()
            .expect("chat map is never poisoned")
            .values()
            .cloned()
            .collect()
    }

    fn resolve_lid(&self, jid: Jid) -> BoxFuture<'_, Result<Option<Jid>, WhatsAppError>> {
        Box::pin(async move {
            let client = self
                .handle
                .lock()
                .expect("handle is never poisoned")
                .as_ref()
                .map(BotHandle::client);
            let Some(client) = client else {
                return Err(WhatsAppError::NotLinked);
            };
            let wa_jid = jid
                .as_str()
                .parse::<whatsapp_rust::Jid>()
                .map_err(|error| {
                    WhatsAppError::Transport(format!("cannot resolve LID {jid}: {error}"))
                })?;
            let entry = client
                .get_lid_pn_entry(&wa_jid)
                .await
                .map_err(|error| WhatsAppError::Transport(format!("LID lookup failed: {error}")))?;
            let Some(entry) = entry else {
                return Ok(None);
            };
            let pn =
                Jid::parse(&format!("{}@s.whatsapp.net", entry.phone_number)).map_err(|error| {
                    WhatsAppError::Transport(format!(
                        "WhatsApp returned an invalid phone number for {jid}: {error}"
                    ))
                })?;
            Ok(Some(pn))
        })
    }

    fn group_members(&self, jid: Jid) -> BoxFuture<'_, Result<Vec<GroupMember>, WhatsAppError>> {
        Box::pin(async move {
            let client = self
                .handle
                .lock()
                .expect("handle is never poisoned")
                .as_ref()
                .map(BotHandle::client);
            let Some(client) = client else {
                return Err(WhatsAppError::NotLinked);
            };
            let wa_jid = jid
                .as_str()
                .parse::<whatsapp_rust::Jid>()
                .map_err(|error| {
                    WhatsAppError::Transport(format!("invalid group JID {jid}: {error}"))
                })?;
            let metadata = client
                .groups()
                .fetch_metadata(&wa_jid)
                .await
                .map_err(|error| {
                    WhatsAppError::Transport(format!("group metadata lookup failed: {error}"))
                })?;

            let mut members = Vec::with_capacity(metadata.participants.len());
            for participant in metadata.participants {
                let Ok(primary) = Jid::parse(&participant.jid.to_string()) else {
                    continue;
                };
                let mut alias_jids = vec![primary.clone()];
                if let Some(lid) = participant
                    .lid
                    .as_ref()
                    .and_then(|lid| Jid::parse(&lid.to_string()).ok())
                    && !alias_jids.contains(&lid)
                {
                    alias_jids.push(lid);
                }
                let display_name = participant
                    .details
                    .as_ref()
                    .and_then(|details| details.display_name.as_ref())
                    .map(|name| name.to_string())
                    .filter(|name| !name.trim().is_empty())
                    .or_else(|| {
                        participant
                            .username
                            .as_ref()
                            .map(|name| name.to_string())
                            .filter(|name| !name.trim().is_empty())
                    });
                let phone_number = participant.phone_number.as_ref().and_then(|pn| {
                    Jid::parse(&pn.to_string())
                        .ok()
                        .and_then(|pn| {
                            pn.as_str()
                                .split_once('@')
                                .map(|(digits, _)| digits.to_owned())
                        })
                        .filter(|digits| {
                            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                        })
                });
                members.push(GroupMember {
                    jid: primary.to_string(),
                    display_name,
                    phone_number,
                    is_admin: participant.is_admin(),
                    alias_jids: alias_jids.into_iter().map(|jid| jid.to_string()).collect(),
                });
            }
            Ok(members)
        })
    }

    fn peek(&self) -> Vec<BufferedMessage> {
        self.shared
            .buffer
            .lock()
            .expect("inbox is never poisoned")
            .clone()
    }

    fn consume(&self, messages: &[(Jid, String)]) -> Vec<BufferedMessage> {
        self.shared.consume(messages)
    }

    fn drain(&self) -> Vec<BufferedMessage> {
        let mut buffer = self.shared.buffer.lock().expect("inbox is never poisoned");
        std::mem::take(&mut *buffer)
    }

    fn sync(&self) -> BoxFuture<'_, Result<(), WhatsAppError>> {
        Box::pin(async move {
            match self.shared.state() {
                LinkState::Linked => {
                    // History is pushed by the phone and the library
                    // acknowledges/downloads it on its own; there is nothing to
                    // request. "Sync now" therefore means "drain what
                    // arrived", which the route does right after this returns.
                    Ok(())
                }
                _ => Err(WhatsAppError::NotLinked),
            }
        })
    }

    fn pair_with_phone(&self, phone: String) -> BoxFuture<'_, Result<(), WhatsAppError>> {
        Box::pin(async move {
            // Read out of the slot and drop the guard: the client is an `Arc`,
            // and a pairing request must not hold the handle lock across its
            // network round trip.
            let client = self
                .handle
                .lock()
                .expect("handle is never poisoned")
                .as_ref()
                .map(BotHandle::client);
            let Some(client) = client else {
                return Err(WhatsAppError::NotLinked);
            };
            self.shared.clear_refusal();
            if let Err(error) = client.wait_for_socket_ready(PAIR_SOCKET_TIMEOUT).await {
                let refusal =
                    "the WhatsApp connection is not ready yet: try again in a moment".to_owned();
                tracing::warn!(%error, "whatsapp socket not ready for pair code");
                self.shared.record_refusal(refusal.clone());
                return Err(WhatsAppError::Rejected(refusal));
            }
            client
                .pair_with_code(PairCodeOptions {
                    phone_number: phone,
                    ..Default::default()
                })
                .await
                .map(|_code| ())
                .map_err(|error| {
                    let refusal = pair_refusal_text(&error);
                    // The earlier code is still on screen: recording a refusal
                    // would contradict a pairing that is working.
                    if !error.lost_the_flow_to_another_request() {
                        self.shared.record_refusal(refusal.clone());
                    }
                    WhatsAppError::Rejected(refusal)
                })
        })
    }

    fn pair_refusal(&self) -> Option<String> {
        self.shared.pair_refusal()
    }

    fn unlink(&self) -> BoxFuture<'_, Result<(), WhatsAppError>> {
        Box::pin(async move {
            let Some(handle) = self.handle.lock().expect("handle is never poisoned").take() else {
                return Err(WhatsAppError::NotLinked);
            };
            // Tell the phone first — this is what removes the device from its
            // linked-devices list. Local teardown happens regardless, so a
            // failed request cannot leave a half-alive session behind.
            let _ = handle.client().logout().await;
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, handle).await;
            self.shared.mutate(LinkState::on_unlinked);
            self.files.remove().await;
            Ok(())
        })
    }

    fn park(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, WhatsAppError>> {
        Box::pin(async move {
            let handle = self.handle.lock().expect("handle is never poisoned").take();
            let mut clean = true;
            if let Some(handle) = handle {
                let released = handle.client().store_release();
                match tokio::time::timeout(SHUTDOWN_TIMEOUT, handle.shutdown()).await {
                    Ok(report) => {
                        if !report.is_clean() {
                            clean = false;
                            tracing::warn!("whatsapp shutdown was not clean");
                        }
                    }
                    Err(_) => {
                        clean = false;
                        tracing::warn!("whatsapp shutdown timed out");
                    }
                }
                // The database is only checkpointed after the crate drops its
                // last backend owner, which may outlive the run loop.
                if tokio::time::timeout(SHUTDOWN_TIMEOUT, released.wait())
                    .await
                    .is_err()
                {
                    clean = false;
                    tracing::warn!("whatsapp store was not released before timeout");
                }
            }
            self.shared.mutate(LinkState::on_unlinked);
            if !clean {
                // A half-closed database must not be restored as if intact.
                return Ok(None);
            }
            match self.files.read().await {
                Ok(bytes) => {
                    self.files.remove().await;
                    Ok(Some(bytes))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(WhatsAppError::Transport(format!("session park: {error}"))),
            }
        })
    }
}

/// Record a server-side full-history request failure in the picker state.
async fn record_history_request_error(
    archive: Option<&ArchiveSink>,
    user_id: UserId,
    message: &str,
) {
    let Some(sink) = archive else {
        return;
    };
    if let Err(error) = store::record_history_sync_error(&sink.pool, user_id, message).await {
        tracing::warn!(
            %user_id,
            ?error,
            "whatsapp history request error could not be recorded"
        );
    }
}

/// Own identities whose Signal session is reset before a full-history request.
fn own_session_reset_targets(
    lid: Option<whatsapp_rust::Jid>,
    pn: Option<whatsapp_rust::Jid>,
) -> Vec<whatsapp_rust::Jid> {
    let mut targets: Vec<whatsapp_rust::Jid> = Vec::new();
    for candidate in [lid, pn].into_iter().flatten() {
        if !targets.contains(&candidate) {
            targets.push(candidate);
        }
    }
    targets
}

/// Drop stale own Signal sessions so the full-history request starts fresh.
async fn reset_own_signal_session(client: &Arc<Client>, user_id: UserId) {
    let own_ids = own_session_reset_targets(client.lid(), client.pn());
    if own_ids.is_empty() {
        return;
    }
    if let Err(error) = client.signal().delete_sessions(&own_ids).await {
        tracing::warn!(
            %user_id,
            ?error,
            "whatsapp own signal session could not be reset before full history request"
        );
    }
}

/// How many messages to ask for per chat in the on-demand probe. One page is
/// enough to learn whether the phone answers at all; this is not a backfill
/// loop.
const ON_DEMAND_PROBE_COUNT: i32 = 50;

/// Decide the probe's stored sync state and error text from how many
/// per-chat asks were issued and how many of those failed. Pure and
/// DB-free so the decision is testable without a phone or a pool:
/// - `asked > 0`, no failures: running, no error.
/// - `asked > 0`, some failures: running, with the last failure's text.
/// - `asked == 0`: error, with the last failure's text or a fallback
///   explaining nothing could be asked.
fn probe_outcome(
    asked: usize,
    failed: usize,
    last_failure: Option<String>,
) -> (&'static str, Option<String>) {
    if asked > 0 {
        ("running", last_failure.filter(|_| failed > 0))
    } else {
        (
            "error",
            Some(last_failure.unwrap_or_else(|| {
                "no stored chat had an archived message to anchor an on-demand request".to_owned()
            })),
        )
    }
}

/// Diagnostic probe: ask the primary phone for one on-demand history page per
/// stored chat, anchored on the oldest message this server already archived
/// for that chat.
///
/// This replaces [`request_full_history`]'s full-sync request for this
/// experiment — the goal is to learn whether a non-SMB consumer account's
/// phone answers per-chat `HISTORY_SYNC_ON_DEMAND` requests at all, not to
/// backfill. A chat with no archived message is skipped (logged) rather than
/// guessed at, and every request outcome is logged and reflected in the
/// stored sync status so the UI never claims a full-history request that was
/// never sent.
async fn request_on_demand_history_probe(
    client: &Arc<Client>,
    archive: Option<&ArchiveSink>,
    user_id: UserId,
) {
    let Some(sink) = archive else {
        tracing::warn!(
            %user_id,
            "whatsapp on-demand history probe skipped: no archive sink configured"
        );
        return;
    };

    let chats = match store::chats(&sink.pool, user_id).await {
        Ok(chats) => chats,
        Err(error) => {
            tracing::warn!(%user_id, ?error, "whatsapp on-demand history probe: stored chats could not be read");
            record_history_request_error(
                archive,
                user_id,
                &format!("stored chats could not be read: {error:?}"),
            )
            .await;
            return;
        }
    };
    if chats.is_empty() {
        tracing::info!(%user_id, "whatsapp on-demand history probe: no stored chats to ask");
        return;
    }

    let cursors = match store::oldest_history_message_per_chat(&sink.pool, user_id).await {
        Ok(cursors) => cursors,
        Err(error) => {
            tracing::warn!(%user_id, ?error, "whatsapp on-demand history probe: oldest archived messages could not be read");
            record_history_request_error(
                archive,
                user_id,
                &format!("oldest archived messages could not be read: {error:?}"),
            )
            .await;
            return;
        }
    };

    if let Err(error) = store::begin_history_sync_request(&sink.pool, user_id).await {
        tracing::warn!(
            %user_id,
            ?error,
            "whatsapp on-demand history probe state could not be started"
        );
    }
    reset_own_signal_session(client, user_id).await;

    let total = chats.len();
    let mut asked = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut last_failure: Option<String> = None;
    for chat in &chats {
        let chat_jid = chat.jid.as_str();
        let Some(cursor) = cursors.get(chat_jid) else {
            tracing::info!(
                %user_id,
                chat_jid,
                "whatsapp on-demand history probe: chat has no archived message, skipping"
            );
            skipped += 1;
            continue;
        };
        let wa_jid = match chat_jid.parse::<whatsapp_rust::Jid>() {
            Ok(jid) => jid,
            Err(error) => {
                tracing::warn!(
                    %user_id,
                    chat_jid,
                    %error,
                    "whatsapp on-demand history probe: stored chat JID could not be parsed, skipping"
                );
                let message = format!("chat {chat_jid}: invalid JID: {error}");
                record_history_request_error(archive, user_id, &message).await;
                last_failure = Some(message);
                failed += 1;
                continue;
            }
        };
        let request_id = client.generate_message_id();
        match client
            .fetch_message_history_with_id(
                &wa_jid,
                &cursor.message_id,
                cursor.from_me,
                cursor.sent_at_ms,
                ON_DEMAND_PROBE_COUNT,
                &request_id,
            )
            .await
        {
            Ok(()) => {
                tracing::info!(
                    %user_id,
                    chat_jid,
                    request_id = request_id.as_str(),
                    "whatsapp on-demand history page requested"
                );
                asked += 1;
            }
            Err(error) => {
                tracing::warn!(
                    %user_id,
                    chat_jid,
                    request_id = request_id.as_str(),
                    %error,
                    "whatsapp on-demand history page request failed"
                );
                let message = format!("chat {chat_jid}: on-demand history request failed: {error}");
                record_history_request_error(archive, user_id, &message).await;
                last_failure = Some(message);
                failed += 1;
            }
        }
    }

    tracing::info!(
        %user_id,
        total,
        asked,
        skipped,
        failed,
        "whatsapp on-demand history probe finished issuing per-chat requests"
    );

    // Reflect the probe's outcome in the stored sync row so the UI never
    // claims a full-history request that was never sent: `running` while at
    // least one page is in flight awaiting the phone's answer, `error` when
    // nothing could be asked at all.
    let (state, last_error) = probe_outcome(asked, failed, last_failure);
    if let Err(error) = store::record_history_chunk(
        &sink.pool,
        user_id,
        HistoryChunkSync {
            state,
            percent: 0,
            chunk_order: None,
            sync_type: Some(6), // HISTORY_SYNC_ON_DEMAND
            // Asks issued are not chats received: the phone has not answered
            // yet, so this probe has archived nothing this round. The real
            // `chats_received`/`messages_received` counts come later, from
            // `record_history_chunk` calls the HistorySync handler makes as
            // on-demand chunks actually drain.
            messages: 0,
            chats: 0,
            last_error: last_error.as_deref(),
        },
    )
    .await
    {
        tracing::warn!(
            %user_id,
            ?error,
            "whatsapp on-demand history probe status could not be recorded"
        );
    }
}

/// Opens [`LiveSession`]s.
pub struct LiveFactory {
    pair_phone: Option<String>,
    archive: Option<ArchiveSink>,
}

impl Default for LiveFactory {
    fn default() -> Self {
        Self::from_env()
    }
}

impl LiveFactory {
    /// Pairing by code is optional; QR always works.
    pub fn new(pair_phone: Option<String>) -> Self {
        Self {
            pair_phone: pair_phone
                .map(|phone| phone.trim().to_owned())
                .filter(|phone| !phone.is_empty()),
            archive: None,
        }
    }

    /// `STRANDS_WHATSAPP_PAIR_PHONE` enables pairing by code as well as QR.
    pub fn from_env() -> Self {
        Self::new(std::env::var("STRANDS_WHATSAPP_PAIR_PHONE").ok())
    }

    /// Install the Postgres pool used to archive drained history chunks.
    pub fn with_archive(mut self, pool: PgPool) -> Self {
        self.archive = Some(ArchiveSink { pool });
        self
    }
}

impl SessionFactory for LiveFactory {
    fn open(
        &self,
        user_id: UserId,
        restore: Option<Vec<u8>>,
    ) -> BoxFuture<'_, Result<Arc<dyn WhatsAppSession>, WhatsAppError>> {
        Box::pin(async move {
            let files = SessionFiles::create().await?;
            let store = match open_store(&files, restore.as_deref()).await {
                Ok(store) => store,
                Err(error) => {
                    files.remove().await;
                    return Err(error);
                }
            };
            let props_ready = match DeviceStore::load(&store).await {
                Ok(Some(device)) => has_full_history_props(&device),
                Ok(None) => false,
                Err(error) => {
                    tracing::warn!(%user_id, ?error, "whatsapp stored device props could not be read");
                    false
                }
            };
            let relink_marker = match &self.archive {
                Some(sink) => match store::history_sync(&sink.pool, user_id).await {
                    Ok(Some(row)) => is_relink_marker(&row),
                    Ok(None) => false,
                    Err(error) => {
                        tracing::warn!(%user_id, ?error, "whatsapp history sync state could not be read");
                        false
                    }
                },
                None => false,
            };
            let needs_recovery =
                needs_full_history_recovery(restore.is_some(), props_ready, relink_marker);
            if relink_marker
                && let Some(sink) = &self.archive
                && let Err(error) =
                    store::clear_history_sync_relink_marker(&sink.pool, user_id).await
            {
                tracing::warn!(%user_id, ?error, "whatsapp history relink marker could not be cleared");
            }

            let shared = Arc::new(Shared::new(LinkState::AwaitingScan {
                qr: None,
                pair_code: None,
            }));

            let qr = Arc::clone(&shared);
            let pair = Arc::clone(&shared);
            let refused = Arc::clone(&shared);
            let connected = Arc::clone(&shared);
            let logged_out = Arc::clone(&shared);
            let inbox = Arc::clone(&shared);
            let history = Arc::clone(&shared);
            let archive = self.archive.clone();
            let connected_archive = archive.clone();
            let response_archive = archive.clone();
            let message_archive = archive.clone();
            let recovery_gate = Arc::new(HistoryRecoveryGate::default());

            let mut builder = Bot::builder()
                .with_backend(store)
                .with_device_props(full_sync_device_props())
                .on_qr_code(move |code, timeout| {
                    let shared = Arc::clone(&qr);
                    async move {
                        shared.mutate(|s| {
                            s.on_qr(PairingCode {
                                value: code,
                                expires_in_seconds: timeout.as_secs(),
                            })
                        })
                    }
                })
                .on_pair_code(move |code, timeout| {
                    let shared = Arc::clone(&pair);
                    async move {
                        // A code arriving is the answer to any earlier refusal.
                        shared.clear_refusal();
                        shared.mutate(|s| {
                            s.on_pair_code(PairingCode {
                                value: code,
                                expires_in_seconds: timeout.as_secs(),
                            })
                        })
                    }
                })
                .on_pair_code_error(move |error, _client| {
                    let shared = Arc::clone(&refused);
                    async move {
                        // Without this the screen reads "waiting for scan" for
                        // ever after a throttle, because no code ever arrives.
                        let message = match error.rejection {
                            Some(rejection) if rejection.is_throttled() => {
                                PAIR_THROTTLED.to_owned()
                            }
                            _ => format!(
                                "WhatsApp refused the pairing code ({}): scan the QR code instead",
                                error.error
                            ),
                        };
                        shared.record_refusal(message);
                    }
                })
                .on_connected(move |client| {
                    let shared = Arc::clone(&connected);
                    let archive = connected_archive.clone();
                    let gate = Arc::clone(&recovery_gate);
                    async move {
                        shared.clear_refusal();
                        shared.mutate(LinkState::on_paired);
                        if needs_recovery && gate.claim() {
                            request_on_demand_history_probe(&client, archive.as_ref(), user_id)
                                .await;
                        }
                    }
                })
                .on_logged_out(move |_info| {
                    let shared = Arc::clone(&logged_out);
                    async move {
                        shared.mutate(|state| {
                            state.on_failed(
                                "the phone unlinked this device or the bridge logged out: \\
                                 press Retry pairing to link it again",
                            )
                        })
                    }
                })
                // The only place a message is ever read, and it only copies
                // text out of the event: no reply is ever sent from here.
                .on_message(move |ctx| {
                    let shared = Arc::clone(&inbox);
                    let archive = message_archive.clone();
                    let user = user_id;
                    async move { shared.record(&ctx, archive.as_ref(), user) }
                })
                // The phone pushes its conversation list when the device pairs.
                // Draining it is what fills the picker before anyone sends a
                // message. Registering this handler is also what makes the
                // library keep the blob at all: it drops a chunk nobody is
                // listening for, and owns the ack/transfer itself.
                .on_event_for(
                    &[EventKind::FullHistorySyncOnDemandResponse],
                    move |event, _client| {
                        let archive = response_archive.clone();
                        async move {
                            let Event::FullHistorySyncOnDemandResponse(response) = &*event else {
                                return;
                            };
                            if let Some(message) = history_response_error(response.response_code) {
                                tracing::warn!(
                                    %user_id,
                                    request_id = ?response.request_id,
                                    stanza_id = ?response.stanza_id,
                                    code = ?response.response_code,
                                    "whatsapp full history sync request refused"
                                );
                                record_history_request_error(archive.as_ref(), user_id, message)
                                    .await;
                            } else {
                                tracing::info!(
                                    %user_id,
                                    request_id = ?response.request_id,
                                    "whatsapp full history sync request accepted"
                                );
                            }
                        }
                    },
                )
                .on_event_for(&[EventKind::HistorySync], move |event, _client| {
                    let shared = Arc::clone(&history);
                    let archive = archive.clone();
                    async move {
                        let Event::HistorySync(sync) = &*event else {
                            return;
                        };
                        // Inflating and decoding is CPU work on a blob that can
                        // be tens of megabytes, so it runs off the runtime
                        // threads that carry live traffic.
                        let compressed = sync.compressed_bytes().clone();
                        let size = sync.decompressed_size();
                        let sync_type = sync.sync_type();
                        let order = sync.chunk_order();
                        let progress = sync.progress();
                        // On-demand chunks carry a correlation id back to the
                        // request that asked for them; server-pushed syncs
                        // (e.g. InitialBootstrap) have none. Read it before
                        // `compressed` moves into `spawn_blocking` below.
                        let session_id = sync.peer_data_request_session_id().map(str::to_owned);
                        let drained = tokio::task::spawn_blocking(move || {
                            let lazy =
                                LazyHistorySync::new(compressed, size, sync_type, order, progress);
                            history::drain(&lazy)
                        })
                        .await;
                        let mut chunk = match drained {
                            Ok(chunk) => chunk,
                            Err(error) => {
                                tracing::warn!(%error, "whatsapp history drain did not finish");
                                return;
                            }
                        };
                        let failed = chunk.failed.take();
                        let (counted, skipped, rejected) =
                            (chunk.counted, chunk.skipped, chunk.rejected);
                        let chats_for_archive = chunk.chats.clone();
                        let messages_for_archive = chunk.messages.clone();
                        let cached = shared.merge(chunk);
                        if let Some(sink) = &archive
                            && let Err(error) = persist_history_chunk(
                                sink,
                                user_id,
                                DrainedHistoryChunk {
                                    chats: &chats_for_archive,
                                    messages: &messages_for_archive,
                                    chunk_order: order,
                                    sync_type,
                                    progress,
                                    failed: failed.as_deref(),
                                },
                            )
                            .await
                        {
                            tracing::warn!(
                                %user_id,
                                chunk_order = order,
                                ?error,
                                "whatsapp history archive write failed"
                            );
                            if let Err(nested) = store::record_history_sync_error(
                                &sink.pool,
                                user_id,
                                &format!("{error:?}"),
                            )
                            .await
                            {
                                tracing::warn!(
                                    %user_id,
                                    ?nested,
                                    "whatsapp history sync error could not be recorded"
                                );
                            }
                        }
                        // One line per chunk: what arrived, what the library
                        // skipped, what this server refused, and what the
                        // bounded inbox kept or evicted.
                        let session_id = session_id.as_deref().unwrap_or("");
                        match failed {
                            Some(failure) => tracing::warn!(
                                sync_type,
                                chunk_order = order,
                                progress,
                                session_id,
                                counted,
                                skipped,
                                rejected,
                                buffered = cached.buffered,
                                evicted = cached.evicted,
                                failure = %failure,
                                "whatsapp history sync chunk drained with an error"
                            ),
                            None => tracing::info!(
                                sync_type,
                                chunk_order = order,
                                progress,
                                session_id,
                                counted,
                                skipped,
                                rejected,
                                buffered = cached.buffered,
                                evicted = cached.evicted,
                                "whatsapp history sync chunk drained"
                            ),
                        }
                    }
                });

            if let Some(phone) = &self.pair_phone {
                builder = builder.with_pair_code(PairCodeOptions {
                    phone_number: phone.clone(),
                    ..Default::default()
                });
            }

            let bot = builder
                .build()
                .await
                .map_err(|e| WhatsAppError::Transport(format!("client build: {e}")))?;
            let handle = bot.spawn();

            Ok(Arc::new(LiveSession {
                shared,
                handle: Mutex::new(Some(handle)),
                files,
            }) as Arc<dyn WhatsAppSession>)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::bytes::Bytes;
    use whatsapp_rust::wacore::history_sync::MAX_DECOMPRESSED;

    fn jid(raw: &str) -> Jid {
        Jid::parse(raw).expect("test jid parses")
    }

    fn message(id: &str) -> BufferedMessage {
        BufferedMessage {
            jid: jid("15551230000@s.whatsapp.net"),
            message_id: id.to_owned(),
            sent_at: chrono::Utc::now(),
            from_me: false,
            sender: None,
            body: "x".into(),
            media: None,
        }
    }

    #[test]
    fn own_session_reset_targets_dedupes_lid_and_pn() {
        use whatsapp_rust::Server;
        let lid = whatsapp_rust::Jid::new("1111", Server::Lid);
        let pn = whatsapp_rust::Jid::new("15551230000", Server::Pn);

        assert_eq!(
            own_session_reset_targets(None, None),
            Vec::<whatsapp_rust::Jid>::new()
        );
        assert_eq!(
            own_session_reset_targets(Some(lid.clone()), None),
            vec![lid.clone()]
        );
        assert_eq!(
            own_session_reset_targets(None, Some(pn.clone())),
            vec![pn.clone()]
        );
        assert_eq!(
            own_session_reset_targets(Some(lid.clone()), Some(pn.clone())),
            vec![lid.clone(), pn.clone()]
        );
        assert_eq!(
            own_session_reset_targets(Some(lid.clone()), Some(lid.clone())),
            vec![lid]
        );
    }

    #[test]
    fn pairing_surfaces_both_codes_while_scanning() {
        let shared = Shared::new(LinkState::AwaitingScan {
            qr: None,
            pair_code: None,
        });
        shared.mutate(|s| {
            s.on_qr(PairingCode {
                value: "qr-1".into(),
                expires_in_seconds: 20,
            })
        });
        shared.mutate(|s| {
            s.on_pair_code(PairingCode {
                value: "1234-5678".into(),
                expires_in_seconds: 60,
            })
        });
        match shared.state() {
            LinkState::AwaitingScan { qr, pair_code } => {
                assert_eq!(qr.expect("qr kept").value, "qr-1");
                let code = pair_code.expect("pair code kept");
                assert_eq!(code.value, "1234-5678");
                assert_eq!(code.expires_in_seconds, 60);
            }
            other => panic!("expected a scan in progress, got {other:?}"),
        }

        // Once linked, a late QR refresh must not drag the state backwards.
        shared.mutate(LinkState::on_paired);
        shared.mutate(|s| {
            s.on_qr(PairingCode {
                value: "qr-2".into(),
                expires_in_seconds: 20,
            })
        });
        assert_eq!(shared.state(), LinkState::Linked);
    }

    #[test]
    fn inbox_is_bounded() {
        let shared = Shared::new(LinkState::Linked);
        let filled: Vec<BufferedMessage> =
            (0..BUFFER_LIMIT).map(|n| message(&n.to_string())).collect();
        let first = shared.append(filled);
        assert_eq!(first.buffered, BUFFER_LIMIT);
        assert_eq!(first.evicted, 0);

        let next = shared.append(vec![message("last")]);
        assert_eq!(next.buffered, 1);
        assert_eq!(next.evicted, 1, "the oldest entry made room");
        let buffer = shared.buffer.lock().expect("inbox is never poisoned");
        assert_eq!(buffer.len(), BUFFER_LIMIT);
        assert_eq!(buffer.last().expect("last").message_id, "last");
    }

    #[test]
    fn consume_removes_only_the_named_messages() {
        let shared = Shared::new(LinkState::Linked);
        let handled = jid("15551230000@s.whatsapp.net");
        let unselected = jid("15550200@s.whatsapp.net");
        let mut other = message("B1");
        other.jid = unselected.clone();
        let mut late = message("A3");
        late.jid = handled.clone();
        shared.append(vec![message("A1"), other, message("A2"), late.clone()]);
        let keys = |ids: &[&str]| -> Vec<(Jid, String)> {
            ids.iter()
                .map(|id| (handled.clone(), (*id).to_owned()))
                .collect()
        };

        let consumed = shared.consume(&keys(&["A1", "A2"]));
        let ids: Vec<&str> = consumed.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(ids, vec!["A1", "A2"]);
        assert_eq!(
            shared.buffer.lock().expect("inbox is never poisoned").len(),
            2,
            "a newer message for the same chat stays buffered"
        );
        assert_eq!(
            shared.consume(&[]).len(),
            0,
            "nothing named consumes nothing"
        );
        assert_eq!(
            shared
                .consume(&[(handled.clone(), "missing".to_owned())])
                .len(),
            0
        );
        let buffer = shared.buffer.lock().expect("inbox is never poisoned");
        assert_eq!(buffer.len(), 2);
        assert_eq!(buffer[0].jid, unselected);
        assert_eq!(buffer[0].message_id, "B1");
        assert_eq!(buffer[1].jid, handled);
        assert_eq!(buffer[1].message_id, "A3");
    }

    #[test]
    fn a_resync_cannot_duplicate_a_chat_or_a_message() {
        let shared = Shared::new(LinkState::Linked);
        let group = ChatSummary {
            jid: jid("120363000000000001@g.us"),
            display_name: None,
            is_group: true,
        };
        // A live group message lands first: it has no subject to give the chat.
        {
            let mut chats = shared.chats.lock().expect("chat map is never poisoned");
            upsert(&mut chats, &group);
        }
        shared.append(vec![message("3A1")]);

        // The phone then resyncs the same conversation.
        let cached = shared.merge(history::Chunk {
            chats: vec![ChatSummary {
                display_name: Some("Project Atlas".into()),
                ..group
            }],
            messages: vec![message("3A1")],
            counted: 1,
            ..Default::default()
        });

        assert_eq!(cached.buffered, 0, "the message was already buffered");
        assert_eq!(cached.evicted, 0);
        let chats = shared.chats.lock().expect("chat map is never poisoned");
        assert_eq!(chats.len(), 1, "one row per chat, not one per source");
        assert_eq!(
            chats.values().next().expect("row").display_name.as_deref(),
            Some("Project Atlas"),
            "the import supplies the subject the live event could not"
        );
        drop(chats);
        assert_eq!(
            shared.buffer.lock().expect("inbox is never poisoned").len(),
            1
        );
    }

    /// A zlib-compressed `HistorySync` whose 1:1 chat carries the same `key.id`
    /// twice under two different `msgOrderId`s, plus a second message and a
    /// group. Generated, so the merge rules are exercised without a device.
    const DEDUPE_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/whatsapp_history_dedupe_and_wall_clock.bin");

    /// The fixture's wall clock on the wire, in unix seconds:
    /// 1_700_000_300 == 2023-11-14T22:18:20Z.
    const CHAT_ACTIVITY: i64 = 1_700_000_300;

    /// Drain the fixture afresh. A re-delivered chunk is the same bytes pushed
    /// again, so calling this twice is what a resync really looks like.
    fn chunk() -> history::Chunk {
        history::drain(&LazyHistorySync::new(
            Bytes::from_static(DEDUPE_FIXTURE),
            MAX_DECOMPRESSED as usize,
            0, // INITIAL_BOOTSTRAP
            None,
            None,
        ))
    }

    // The dedupe and wall-clock contract is proven here rather than in
    // `history` because the collapse happens in `merge`/`append`: these call
    // the same functions the event handler calls, on bytes a phone would push.

    #[test]
    fn a_second_merge_of_the_same_chunk_adds_no_chats_or_notes() {
        let shared = Shared::new(LinkState::Linked);

        let first = shared.merge(chunk());
        let chats_after_first = shared
            .chats
            .lock()
            .expect("chat map is never poisoned")
            .len();
        let notes_after_first = shared.buffer.lock().expect("inbox is never poisoned").len();

        assert_eq!(chats_after_first, 2, "a 1:1 chat and a group");
        assert_eq!(
            notes_after_first, 3,
            "four entries, one of them a repeated id"
        );
        assert_eq!(
            first.buffered, notes_after_first,
            "every drained message became a buffered note"
        );
        assert_eq!(first.evicted, 0);

        // The phone pushes the same conversation list again.
        let second = shared.merge(chunk());

        assert_eq!(second.buffered, 0, "a resync imports nothing new");
        assert_eq!(second.evicted, 0);
        assert_eq!(
            shared
                .chats
                .lock()
                .expect("chat map is never poisoned")
                .len(),
            chats_after_first,
            "the chat count is unchanged"
        );
        assert_eq!(
            shared.buffer.lock().expect("inbox is never poisoned").len(),
            notes_after_first,
            "the note count is unchanged"
        );
    }

    #[test]
    fn dedupe_ignores_msg_order_id() {
        let drained = chunk();
        // The chunk really does carry two entries for one `key.id`; the
        // fixture gives them different `msgOrderId`s, which the drain keeps as
        // separate entries because order is not identity.
        assert_eq!(
            drained
                .messages
                .iter()
                .filter(|message| message.message_id == "3A1")
                .count(),
            2,
            "the same id arrives twice under two order ids"
        );
        assert_eq!(drained.messages.len(), 4);

        let shared = Shared::new(LinkState::Linked);
        shared.merge(drained);

        let buffer = shared.buffer.lock().expect("inbox is never poisoned");
        let kept: Vec<&BufferedMessage> = buffer
            .iter()
            .filter(|message| message.message_id == "3A1")
            .collect();
        assert_eq!(
            kept.len(),
            1,
            "one id collapses to one note, whatever the msgOrderId"
        );
        assert_eq!(kept[0].body, "handshake one");
        assert_eq!(buffer.len(), 3, "the other ids are untouched");
    }

    #[test]
    fn history_note_keeps_wall_clock() {
        let shared = Shared::new(LinkState::Linked);
        shared.merge(chunk());

        let buffer = shared.buffer.lock().expect("inbox is never poisoned");
        let note = buffer
            .iter()
            .find(|message| message.message_id == "3A1")
            .expect("the merged note is buffered");
        let wall_clock =
            DateTime::from_timestamp_millis(CHAT_ACTIVITY * 1_000).expect("a real instant");

        assert_eq!(
            note.sent_at, wall_clock,
            "the wire stamp is seconds, so the note keeps the chunk's wall clock"
        );
        assert_eq!(note.sent_at.timestamp(), CHAT_ACTIVITY);
        assert_eq!(
            note.sent_at.format("%Y").to_string(),
            "2023",
            "seconds read as millis would date the note to 1970"
        );
        assert_ne!(note.sent_at.timestamp(), 0, "not the unix epoch");
    }

    #[test]
    fn pair_phone_is_trimmed_and_blank_is_no_phone() {
        assert_eq!(
            LiveFactory::new(Some(" 15551230000 ".into()))
                .pair_phone
                .as_deref(),
            Some("15551230000")
        );
        assert!(LiveFactory::new(Some("   ".into())).pair_phone.is_none());
        assert!(LiveFactory::new(None).pair_phone.is_none());
    }

    #[tokio::test]
    async fn park_returns_the_session_store_and_open_restores_it() {
        use whatsapp_rust::wacore::store::traits::DeviceStore;

        let files = SessionFiles::create()
            .await
            .expect("create session directory");
        {
            let store = open_store(&files, None).await.expect("open fresh store");
            DeviceStore::create(&store).await.expect("write device row");
            assert!(
                DeviceStore::exists(&store).await.expect("read device row"),
                "the fixture writes a device"
            );
        }

        let session = LiveSession {
            shared: Arc::new(Shared::new(LinkState::AwaitingScan {
                qr: None,
                pair_code: None,
            })),
            handle: Mutex::new(None),
            files,
        };
        let parked = session
            .park()
            .await
            .expect("parking succeeds")
            .expect("park returns the store bytes");
        assert!(
            parked.starts_with(b"SQLite format 3\0"),
            "the parked bytes are the SQLite database"
        );

        let restored_files = SessionFiles::create()
            .await
            .expect("create restore directory");
        let restored = open_store(&restored_files, Some(&parked))
            .await
            .expect("restore the parked bytes");
        assert!(
            DeviceStore::exists(&restored)
                .await
                .expect("read restored device row"),
            "the device row survived park and open"
        );
        assert!(
            !session.files.dir.exists(),
            "parking removes the private session file"
        );
    }

    #[test]
    fn full_sync_device_props_request_the_win_hybrid_row() {
        let props = full_sync_device_props();

        assert!(matches!(props.platform_type, Some(PlatformType::UWP)));
        assert_eq!(props.require_full_sync, Some(true));
        let config = props
            .history_sync_config
            .as_ref()
            .expect("history sync config is set");
        assert_eq!(config.full_sync_days_limit, Some(365));
        assert_eq!(config.on_demand_ready, Some(true));
        assert_eq!(config.complete_on_demand_ready, Some(true));
    }

    #[test]
    fn restored_links_need_recovery_only_when_props_or_marker_are_stale() {
        assert!(needs_full_history_recovery(true, false, false));
        assert!(needs_full_history_recovery(true, true, true));
        assert!(!needs_full_history_recovery(true, true, false));
        assert!(!needs_full_history_recovery(false, false, true));
        assert!(!needs_full_history_recovery(false, true, false));
    }

    #[test]
    fn stored_device_props_must_advertise_on_demand_full_history() {
        let mut device = Device::new();
        assert!(!has_full_history_props(&device));

        device.set_device_props(full_sync_device_props());
        assert!(has_full_history_props(&device));

        device.set_device_props(full_sync_device_props().with_require_full_sync(false));
        assert!(!has_full_history_props(&device));
    }

    #[test]
    fn legacy_relink_marker_is_detected_only_in_idle_state() {
        let marker = store::HistorySyncRow {
            state: "idle".to_owned(),
            last_error: Some(
                "this link was paired before full history sync was enabled: re-link your phone once \
                 to request full WhatsApp history"
                    .to_owned(),
            ),
            ..store::HistorySyncRow::default()
        };
        assert!(is_relink_marker(&marker));
        assert!(!is_relink_marker(&store::HistorySyncRow::default()));

        let running = store::HistorySyncRow {
            state: "running".to_owned(),
            ..marker
        };
        assert!(!is_relink_marker(&running));
    }

    #[test]
    fn history_recovery_gate_claims_a_single_request() {
        let gate = HistoryRecoveryGate::default();
        assert!(gate.claim());
        assert!(!gate.claim(), "reconnects must not send a second request");
    }

    #[test]
    fn history_response_codes_map_to_picker_errors() {
        use FullHistorySyncOnDemandResponseCode as Code;

        assert_eq!(history_response_error(Some(Code::REQUEST_SUCCESS)), None);
        let non_smb =
            history_response_error(Some(Code::ERROR_REQUEST_ON_NON_SMB_PRIMARY)).expect("error");
        assert!(non_smb.contains("not an SMB primary"), "{non_smb}");
        assert!(
            history_response_error(Some(Code::REQUEST_TIME_EXPIRED))
                .expect("error")
                .contains("expired")
        );
        assert!(
            history_response_error(Some(Code::DECLINED_SHARING_HISTORY))
                .expect("error")
                .contains("declined")
        );
        assert!(
            history_response_error(None)
                .expect("error")
                .contains("unknown response")
        );
    }

    // `ON_DEMAND_PROBE_COUNT > 0` is enforced at compile time, not by a
    // runtime test: clippy's `assertions_on_constants` rejects asserting a
    // `const` value in a `#[test]`, and a non-const assertion would just
    // restate the literal.
    const _: () = assert!(ON_DEMAND_PROBE_COUNT > 0);

    #[test]
    fn probe_outcome_running_with_no_error_when_every_ask_succeeded() {
        assert_eq!(probe_outcome(3, 0, None), ("running", None));
    }

    #[test]
    fn probe_outcome_running_with_error_text_when_some_asks_failed() {
        let (state, last_error) = probe_outcome(2, 1, Some("chat x: boom".to_owned()));
        assert_eq!(state, "running");
        assert_eq!(last_error.as_deref(), Some("chat x: boom"));
    }

    #[test]
    fn probe_outcome_drops_stale_failure_text_when_none_actually_failed() {
        // `last_failure` can only be `Some` when `failed > 0` in the real call
        // site, but the helper itself must not report an error state's text
        // on a fully successful run if ever called with mismatched counts.
        let (state, last_error) = probe_outcome(3, 0, Some("stale".to_owned()));
        assert_eq!(state, "running");
        assert_eq!(last_error, None);
    }

    #[test]
    fn probe_outcome_errors_with_last_failure_text_when_nothing_was_asked() {
        let (state, last_error) = probe_outcome(0, 1, Some("chat y: invalid JID".to_owned()));
        assert_eq!(state, "error");
        assert_eq!(last_error.as_deref(), Some("chat y: invalid JID"));
    }

    #[test]
    fn probe_outcome_errors_with_fallback_text_when_nothing_was_asked_or_failed() {
        let (state, last_error) = probe_outcome(0, 0, None);
        assert_eq!(state, "error");
        let message = last_error.expect("a fallback explanation is always set");
        assert!(
            message.contains("no stored chat had an archived message"),
            "{message}"
        );
    }

    #[test]
    fn chunk_sync_status_maps_progress_and_failure() {
        assert_eq!(chunk_sync_status(Some(42), None), ("running", 42));
        assert_eq!(chunk_sync_status(None, None), ("running", 0));
        assert_eq!(chunk_sync_status(Some(100), None), ("completed", 100));
        assert_eq!(chunk_sync_status(Some(150), None), ("completed", 100));
        assert_eq!(
            chunk_sync_status(Some(100), Some("decode failed")),
            ("error", 100),
            "a failed chunk is an error even at 100 percent"
        );
    }
}
