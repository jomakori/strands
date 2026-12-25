//! Where a WhatsApp link keeps its state: the connector row, the encrypted
//! session blob, the chat snapshot, and the notes an import writes.
//!
//! Nothing here decides *whether* a chat may be imported — that is the
//! allowlist's job in `bridge.rs`. This module only stores what the allowlist
//! already approved.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use strands_api_types::WhatsAppChatMember;
use strands_core::{Note, Source};
use uuid::Uuid;

use crate::connectors::ledger;
use crate::error::AppError;
use crate::ingest::{FALLBACK_TAG_NAME, TagIndex, load_tag_names};
use crate::secrets::{CURRENT_KEY_VERSION, Opened, SecretError, SecretKey};
use crate::tagging::{TagItem, Tagger, assign_batches};
use crate::whatsapp::bridge::{AllowList, BufferedMessage, ChatSummary, Jid, MediaKind};
use crate::whatsapp::identity::RosterEntry;

/// The `connectors.kind` this module owns.
pub const CONNECTOR_KIND: &str = "whatsapp";

/// Seals and opens connector secrets in one account's context.
///
/// A thin front for [`SecretKey`]: a WhatsApp session blob and an OAuth token are
/// the same at-rest problem, so they share one per-user derivation and one
/// key-version story rather than keeping two copies of AES-GCM in the tree.
#[derive(Clone)]
pub struct SessionCipher {
    key: std::sync::Arc<SecretKey>,
}

impl SessionCipher {
    /// The master key, as base64 of exactly 32 bytes.
    pub fn from_env() -> Option<Self> {
        let key = SecretKey::from_env()?.ok()?;
        Some(Self {
            key: std::sync::Arc::new(key),
        })
    }

    pub fn from_base64(encoded: &str) -> Option<Self> {
        let key = SecretKey::from_base64(encoded).ok()?;
        Some(Self {
            key: std::sync::Arc::new(key),
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let key = SecretKey::from_bytes(bytes)?;
        Some(Self {
            key: std::sync::Arc::new(key),
        })
    }

    /// Seal a session blob for `user_id`, always at the current key version.
    pub fn seal(&self, user_id: Uuid, plaintext: &[u8]) -> Result<Vec<u8>, AppError> {
        self.key
            .seal(user_id, plaintext)
            .map_err(|error| secret_error("whatsapp seal", error))
    }

    /// Open a stored blob, reporting the re-sealed bytes when the row was
    /// written by an older key version.
    pub fn open(&self, user_id: Uuid, key_version: i16, stored: &[u8]) -> Result<Opened, AppError> {
        self.key
            .open_upgrading(user_id, key_version, stored)
            .map_err(|error| secret_error("whatsapp open", error))
    }
}

fn secret_error(context: &'static str, error: SecretError) -> AppError {
    AppError::internal(context, sqlx::Error::Protocol(error.to_string()))
}

/// The connector row's own state, as the routes need it.
#[derive(Debug, Clone)]
pub struct ConnectorRow {
    pub id: Uuid,
    /// `connectors.status` as stored: the last thing this link did, which is the
    /// only evidence left after a restart drops the in-memory session (T28).
    pub status: String,
    pub allowlist: AllowList,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

/// One stored chat, with the watermark an import advances.
#[derive(Debug, Clone)]
pub struct StoredChat {
    pub jid: Jid,
    pub display_name: Option<String>,
    pub is_group: bool,
    pub imported_through: Option<DateTime<Utc>>,
}

/// Fetch the connector row, creating it on first use.
///
/// `config.allowlist` is where the JID allowlist lives; its absence means the
/// account allows nothing, which is also the safe default.
pub async fn connector(pool: &PgPool, user_id: Uuid) -> Result<ConnectorRow, AppError> {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO connectors (id, user_id, kind) VALUES ($1, $2, $3) \
         ON CONFLICT (user_id, kind) DO UPDATE SET kind = EXCLUDED.kind \
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(CONNECTOR_KIND)
    .fetch_one(pool)
    .await?;

    let (config, last_sync_at, last_error, status) = sqlx::query_as::<
        _,
        (
            serde_json::Value,
            Option<DateTime<Utc>>,
            Option<String>,
            String,
        ),
    >(
        "SELECT config, last_sync_at, last_error, status::text FROM connectors WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;

    let allowlist = parse_allowlist(&config)?;
    Ok(ConnectorRow {
        id,
        status,
        allowlist,
        last_sync_at,
        last_error,
    })
}

fn parse_allowlist(config: &serde_json::Value) -> Result<AllowList, AppError> {
    let entries: Vec<String> = config
        .get("allowlist")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    AllowList::parse(entries).map_err(|error| {
        AppError::internal(
            "whatsapp allowlist",
            sqlx::Error::Protocol(format!("stored allowlist is invalid: {error}")),
        )
    })
}

/// Replace the JID allowlist.
pub async fn save_allowlist(
    pool: &PgPool,
    connector_id: Uuid,
    allowlist: &AllowList,
) -> Result<(), AppError> {
    let jids: Vec<String> = allowlist.jids().iter().map(|jid| jid.to_string()).collect();
    let config = serde_json::json!({ "allowlist": jids });
    sqlx::query("UPDATE connectors SET config = $2 WHERE id = $1")
        .bind(connector_id)
        .bind(config)
        .execute(pool)
        .await?;
    Ok(())
}

/// Record the link's status and, when it failed, why.
pub async fn set_status(
    pool: &PgPool,
    connector_id: Uuid,
    status: &str,
    last_error: Option<&str>,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE connectors SET status = $2::connector_status, last_error = $3 WHERE id = $1",
    )
    .bind(connector_id)
    .bind(status)
    .bind(last_error)
    .execute(pool)
    .await?;
    Ok(())
}

/// Store the session blob, sealed for its owner, replacing any previous one.
///
/// The write always lands at [`CURRENT_KEY_VERSION`], which is what makes a
/// re-pair after the deploy carry the per-account derivation.
pub async fn save_session(
    pool: &PgPool,
    connector_id: Uuid,
    user_id: Uuid,
    cipher: &SessionCipher,
    session: &[u8],
) -> Result<(), AppError> {
    let ciphertext = cipher.seal(user_id, session)?;
    sqlx::query(
        "INSERT INTO connector_secrets (connector_id, user_id, ciphertext, key_version) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (connector_id) DO UPDATE \
         SET ciphertext = EXCLUDED.ciphertext, user_id = EXCLUDED.user_id, \
             key_version = EXCLUDED.key_version",
    )
    .bind(connector_id)
    .bind(user_id)
    .bind(ciphertext)
    .bind(CURRENT_KEY_VERSION)
    .execute(pool)
    .await?;
    Ok(())
}

/// Read back the session blob, decrypted, upgrading a legacy row in place.
///
/// The row's own `user_id` decides the derivation, so the reopen path after a
/// restart cannot be talked into opening another account's session.
pub async fn load_session(
    pool: &PgPool,
    connector_id: Uuid,
    cipher: &SessionCipher,
) -> Result<Option<Vec<u8>>, AppError> {
    let stored: Option<(Uuid, Vec<u8>, i16)> = sqlx::query_as(
        "SELECT user_id, ciphertext, key_version FROM connector_secrets \
          WHERE connector_id = $1",
    )
    .bind(connector_id)
    .fetch_optional(pool)
    .await?;

    let Some((user_id, blob, key_version)) = stored else {
        return Ok(None);
    };
    let opened = cipher.open(user_id, key_version, &blob)?;

    if let Some(upgraded) = opened.upgraded {
        sqlx::query(
            "UPDATE connector_secrets SET ciphertext = $3, key_version = $4 \
              WHERE connector_id = $1 AND user_id = $2 AND key_version = $5",
        )
        .bind(connector_id)
        .bind(user_id)
        .bind(upgraded)
        .bind(CURRENT_KEY_VERSION)
        .bind(key_version)
        .execute(pool)
        .await?;
    }

    Ok(Some(opened.plaintext))
}

/// Forget the session: called when the device is unlinked or the phone logs us out.
pub async fn clear_session(pool: &PgPool, connector_id: Uuid) -> Result<(), AppError> {
    sqlx::query("DELETE FROM connector_secrets WHERE connector_id = $1")
        .bind(connector_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Disconnect in one transaction: the stored session material and the tokens
/// that came with it are deleted, and the row records that it is disconnected.
///
/// Both happen together so a crash cannot leave a row that claims to be
/// disconnected while its credentials are still on disk, or the reverse.
pub async fn disconnect(pool: &PgPool, connector_id: Uuid) -> Result<(), AppError> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM connector_secrets WHERE connector_id = $1")
        .bind(connector_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE connectors SET status = 'disconnected', last_error = NULL WHERE id = $1")
        .bind(connector_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Merge live chats into the stored snapshot without deleting stored chats.
///
/// A live session list can be partial (a restart or reconnect reports only the
/// chats it has seen), so it is additive: stored chats absent from `chats`
/// survive, while matching rows are updated in place so `imported_through` and
/// a display name already supplied by history sync are kept.
pub async fn save_chats(
    pool: &PgPool,
    user_id: Uuid,
    chats: &[ChatSummary],
) -> Result<(), AppError> {
    let mut tx = pool.begin().await?;
    for chat in chats {
        sqlx::query(
            "INSERT INTO whatsapp_chats (user_id, jid, display_name, is_group) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (user_id, jid) DO UPDATE \
             SET display_name = COALESCE(EXCLUDED.display_name, whatsapp_chats.display_name), \
                 is_group = EXCLUDED.is_group, \
                 seen_at = now()",
        )
        .bind(user_id)
        .bind(chat.jid.as_str())
        .bind(chat.display_name.as_deref())
        .bind(chat.is_group)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Add or rename one chat without touching the rest of the snapshot.
///
/// This never deletes: it is how a number is added before the phone has ever
/// reported it, or how a live event names a chat it just saw. The `ON CONFLICT`
/// makes a repeat add rename instead of duplicate, and a missing display name
/// keeps the one already stored.
pub async fn upsert_chat(pool: &PgPool, user_id: Uuid, chat: &ChatSummary) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO whatsapp_chats (user_id, jid, display_name, is_group) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (user_id, jid) DO UPDATE \
         SET display_name = COALESCE(EXCLUDED.display_name, whatsapp_chats.display_name), \
             is_group = EXCLUDED.is_group, \
             seen_at = now()",
    )
    .bind(user_id)
    .bind(chat.jid.as_str())
    .bind(chat.display_name.as_deref())
    .bind(chat.is_group)
    .execute(pool)
    .await?;
    Ok(())
}

/// The stored chat snapshot.
pub async fn chats(pool: &PgPool, user_id: Uuid) -> Result<Vec<StoredChat>, AppError> {
    let rows = sqlx::query_as::<_, (String, Option<String>, bool, Option<DateTime<Utc>>)>(
        "SELECT jid, display_name, is_group, imported_through FROM whatsapp_chats \
         WHERE user_id = $1 ORDER BY display_name NULLS LAST, jid",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    let mut chats = Vec::with_capacity(rows.len());
    for (jid, display_name, is_group, imported_through) in rows {
        // A row written by an older build could hold a JID this build rejects;
        // skipping it keeps the list renderable rather than failing the request.
        if let Ok(jid) = Jid::parse(&jid) {
            chats.push(StoredChat {
                jid,
                display_name,
                is_group,
                imported_through,
            });
        }
    }
    Ok(chats)
}

/// How a LID→PN mapping was learned. Stored verbatim in the source column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasSource {
    LidLookup,
    GroupRoster,
    Manual,
}

impl AliasSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LidLookup => "lid_lookup",
            Self::GroupRoster => "group_roster",
            Self::Manual => "manual",
        }
    }
}

/// One stored LID→PN alias, read without the allowlist decision.
#[derive(Debug, Clone)]
pub struct StoredAlias {
    pub lid_jid: Jid,
    pub pn_jid: Jid,
}

/// Fetch the user's persisted LID↔PN aliases in a stable order.
pub async fn aliases(pool: &PgPool, user_id: Uuid) -> Result<Vec<StoredAlias>, AppError> {
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT lid_jid, pn_jid FROM whatsapp_aliases \
         WHERE user_id = $1 ORDER BY lid_jid",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    let mut aliases = Vec::with_capacity(rows.len());
    for (lid_jid, pn_jid) in rows {
        let (Ok(lid_jid), Ok(pn_jid)) = (Jid::parse(&lid_jid), Jid::parse(&pn_jid)) else {
            continue;
        };
        aliases.push(StoredAlias { lid_jid, pn_jid });
    }
    Ok(aliases)
}

/// Insert or refresh one LID→PN alias, recording where it came from and when.
pub async fn upsert_alias(
    pool: &PgPool,
    user_id: Uuid,
    lid_jid: &Jid,
    pn_jid: &Jid,
    source: AliasSource,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO whatsapp_aliases (user_id, lid_jid, pn_jid, source, observed_at) \
         VALUES ($1, $2, $3, $4, now()) \
         ON CONFLICT (user_id, lid_jid) DO UPDATE \
         SET pn_jid = EXCLUDED.pn_jid, source = EXCLUDED.source, observed_at = now()",
    )
    .bind(user_id)
    .bind(lid_jid.as_str())
    .bind(pn_jid.as_str())
    .bind(source.as_str())
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetch cached group rosters keyed by the group JID.
pub async fn rosters(pool: &PgPool, user_id: Uuid) -> Result<HashMap<Jid, RosterEntry>, AppError> {
    let rows = sqlx::query_as::<_, (String, Option<serde_json::Value>, Option<DateTime<Utc>>)>(
        "SELECT jid, roster, roster_fetched_at FROM whatsapp_chats \
         WHERE user_id = $1 AND is_group AND roster IS NOT NULL ORDER BY jid",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    let mut rosters = HashMap::new();
    for (jid, roster, fetched_at) in rows {
        let Ok(jid) = Jid::parse(&jid) else {
            continue;
        };
        let Some(roster) = roster else {
            continue;
        };
        let Ok(members) = serde_json::from_value::<Vec<WhatsAppChatMember>>(roster) else {
            continue;
        };
        rosters.insert(
            jid,
            RosterEntry {
                members,
                fetched_at,
            },
        );
    }
    Ok(rosters)
}

/// Fetch one group's cached roster, keyed by its group JID.
pub async fn roster(
    pool: &PgPool,
    user_id: Uuid,
    jid: &Jid,
) -> Result<Option<RosterEntry>, AppError> {
    let row = sqlx::query_as::<_, (Option<serde_json::Value>, Option<DateTime<Utc>>)>(
        "SELECT roster, roster_fetched_at FROM whatsapp_chats \
         WHERE user_id = $1 AND jid = $2 AND is_group",
    )
    .bind(user_id)
    .bind(jid.as_str())
    .fetch_optional(pool)
    .await?;
    let Some((Some(roster), fetched_at)) = row else {
        return Ok(None);
    };
    let Ok(members) = serde_json::from_value::<Vec<WhatsAppChatMember>>(roster) else {
        return Ok(None);
    };
    Ok(Some(RosterEntry {
        members,
        fetched_at,
    }))
}

/// Store one group's fetched roster and return the timestamp it was stamped
/// with, so the response carries the same `fetched_at` the cache holds.
pub async fn save_roster(
    pool: &PgPool,
    user_id: Uuid,
    jid: &Jid,
    members: &[WhatsAppChatMember],
) -> Result<DateTime<Utc>, AppError> {
    let roster = serde_json::to_value(members).map_err(|error| AppError::Internal {
        context: "whatsapp roster",
        source: sqlx::Error::Protocol(error.to_string()),
    })?;
    let fetched_at = sqlx::query_scalar(
        "INSERT INTO whatsapp_chats (user_id, jid, is_group, roster, roster_fetched_at) \
         VALUES ($1, $2, TRUE, $3, now()) \
         ON CONFLICT (user_id, jid) DO UPDATE \
         SET is_group = TRUE, roster = EXCLUDED.roster, roster_fetched_at = now() \
         RETURNING roster_fetched_at",
    )
    .bind(user_id)
    .bind(jid.as_str())
    .bind(roster)
    .fetch_one(pool)
    .await?;
    Ok(fetched_at)
}

/// Persisted history-sync progress, one row per user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySyncRow {
    pub state: String,
    pub percent: i16,
    pub chunk_order: Option<i32>,
    pub sync_type: Option<i32>,
    pub messages_received: i32,
    pub chats_received: i32,
    pub last_error: Option<String>,
    pub updated_at: DateTime<Utc>,
}

impl Default for HistorySyncRow {
    fn default() -> Self {
        Self {
            state: "idle".to_owned(),
            percent: 0,
            chunk_order: None,
            sync_type: None,
            messages_received: 0,
            chats_received: 0,
            last_error: None,
            updated_at: Utc::now(),
        }
    }
}

/// One drained chunk's progress update.
#[derive(Debug, Clone, Copy)]
pub struct HistoryChunkSync<'a> {
    pub state: &'a str,
    pub percent: i16,
    pub chunk_order: Option<i32>,
    pub sync_type: Option<i32>,
    pub messages: i32,
    pub chats: i32,
    pub last_error: Option<&'a str>,
}

/// Read the user's history-sync row, or `None` when no sync was recorded yet.
pub async fn history_sync(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<Option<HistorySyncRow>, AppError> {
    let row = sqlx::query_as::<
        _,
        (
            String,
            i16,
            Option<i32>,
            Option<i32>,
            i32,
            i32,
            Option<String>,
            DateTime<Utc>,
        ),
    >(
        "SELECT state, percent, chunk_order, sync_type, messages_received, chats_received, \
                last_error, updated_at \
         FROM whatsapp_history_sync WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(
            state,
            percent,
            chunk_order,
            sync_type,
            messages_received,
            chats_received,
            last_error,
            updated_at,
        )| HistorySyncRow {
            state,
            percent,
            chunk_order,
            sync_type,
            messages_received,
            chats_received,
            last_error,
            updated_at,
        },
    ))
}

/// Clear the legacy relink error once the server takes over recovery.
pub async fn clear_history_sync_relink_marker(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE whatsapp_history_sync SET last_error = NULL, updated_at = now() \
         WHERE user_id = $1 AND state = 'idle' AND last_error ILIKE '%re-link%'",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Start a fresh full-history request for a restored link.
pub async fn begin_history_sync_request(pool: &PgPool, user_id: Uuid) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO whatsapp_history_sync \
            (user_id, state, percent, messages_received, chats_received, \
             last_error, started_at, updated_at) \
         VALUES ($1, 'running', 0, 0, 0, NULL, now(), now()) \
         ON CONFLICT (user_id) DO UPDATE SET \
           state = 'running', percent = 0, chunk_order = NULL, sync_type = NULL, \
           messages_received = 0, chats_received = 0, last_error = NULL, \
           started_at = now(), completed_at = NULL, updated_at = now()",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record one drained chunk in the user's history-sync progress row.
pub async fn record_history_chunk(
    pool: &PgPool,
    user_id: Uuid,
    update: HistoryChunkSync<'_>,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO whatsapp_history_sync \
            (user_id, state, percent, chunk_order, sync_type, messages_received, \
             chats_received, last_error, started_at, completed_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now(), \
                 CASE WHEN $2 = 'completed' THEN now() ELSE NULL END, now()) \
         ON CONFLICT (user_id) DO UPDATE SET \
           state = EXCLUDED.state, \
           percent = EXCLUDED.percent, \
           chunk_order = COALESCE(EXCLUDED.chunk_order, whatsapp_history_sync.chunk_order), \
           sync_type = COALESCE(EXCLUDED.sync_type, whatsapp_history_sync.sync_type), \
           messages_received = CASE \
             WHEN whatsapp_history_sync.state = 'running' \
             THEN whatsapp_history_sync.messages_received + EXCLUDED.messages_received \
             ELSE EXCLUDED.messages_received END, \
           chats_received = CASE \
             WHEN whatsapp_history_sync.state = 'running' \
             THEN whatsapp_history_sync.chats_received + EXCLUDED.chats_received \
             ELSE EXCLUDED.chats_received END, \
           last_error = EXCLUDED.last_error, \
           started_at = CASE \
             WHEN whatsapp_history_sync.state = 'running' \
             THEN COALESCE(whatsapp_history_sync.started_at, now()) ELSE now() END, \
           completed_at = CASE \
             WHEN EXCLUDED.state = 'completed' THEN now() \
             WHEN whatsapp_history_sync.state = 'running' THEN whatsapp_history_sync.completed_at \
             ELSE NULL END, \
           updated_at = now()",
    )
    .bind(user_id)
    .bind(update.state)
    .bind(update.percent)
    .bind(update.chunk_order)
    .bind(update.sync_type)
    .bind(update.messages)
    .bind(update.chats)
    .bind(update.last_error)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record an archive write failure without disturbing earlier counts.
pub async fn record_history_sync_error(
    pool: &PgPool,
    user_id: Uuid,
    message: &str,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO whatsapp_history_sync (user_id, state, percent, last_error, updated_at) \
         VALUES ($1, 'error', 0, $2, now()) \
         ON CONFLICT (user_id) DO UPDATE SET \
           state = 'error', last_error = EXCLUDED.last_error, updated_at = now()",
    )
    .bind(user_id)
    .bind(message)
    .execute(pool)
    .await?;
    Ok(())
}

/// Upsert drained history messages into the durable archive.
pub async fn upsert_history_messages(
    pool: &PgPool,
    user_id: Uuid,
    messages: &[BufferedMessage],
) -> Result<(), AppError> {
    for chunk in messages.chunks(1_000) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO whatsapp_history_messages \
                (user_id, chat_jid, message_id, sent_at, from_me, sender, body, media_kind) ",
        );
        query.push_values(chunk, |mut row, message| {
            row.push_bind(user_id)
                .push_bind(message.jid.as_str())
                .push_bind(&message.message_id)
                .push_bind(message.sent_at)
                .push_bind(message.from_me)
                .push_bind(&message.sender)
                .push_bind(&message.body)
                .push_bind(message.media.map(MediaKind::as_str));
        });
        query.push(
            " ON CONFLICT (user_id, chat_jid, message_id) DO UPDATE SET \
                sent_at = EXCLUDED.sent_at, from_me = EXCLUDED.from_me, \
                sender = EXCLUDED.sender, body = EXCLUDED.body, \
                media_kind = EXCLUDED.media_kind, updated_at = now()",
        );
        query.build().execute(pool).await?;
    }
    Ok(())
}

/// Persist chat metadata learned from history sync without deleting older chats.
pub async fn save_history_chats(
    pool: &PgPool,
    user_id: Uuid,
    chats: &[ChatSummary],
) -> Result<(), AppError> {
    for chat in chats {
        upsert_chat(pool, user_id, chat).await?;
    }
    Ok(())
}

/// Load archived messages for every alias JID of one chat identity.
pub async fn history_messages_for_jids(
    pool: &PgPool,
    user_id: Uuid,
    jids: &[String],
) -> Result<Vec<BufferedMessage>, AppError> {
    if jids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<
        _,
        (
            String,
            String,
            DateTime<Utc>,
            bool,
            Option<String>,
            String,
            Option<String>,
        ),
    >(
        "SELECT chat_jid, message_id, sent_at, from_me, sender, body, media_kind \
         FROM whatsapp_history_messages \
         WHERE user_id = $1 AND chat_jid = ANY($2) \
         ORDER BY sent_at, message_id",
    )
    .bind(user_id)
    .bind(jids)
    .fetch_all(pool)
    .await?;

    let mut messages = Vec::with_capacity(rows.len());
    for (chat_jid, message_id, sent_at, from_me, sender, body, media_kind) in rows {
        let Ok(jid) = Jid::parse(&chat_jid) else {
            continue;
        };
        messages.push(BufferedMessage {
            jid,
            message_id,
            sent_at,
            from_me,
            sender,
            body,
            media: media_kind.as_deref().and_then(MediaKind::parse),
        });
    }
    Ok(messages)
}

/// One chat's oldest archived message: the pagination cursor an on-demand
/// history page request anchors on. The phone needs to know the oldest
/// message this server has already archived for a chat before it can answer
/// with anything older than that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryCursor {
    pub message_id: String,
    pub from_me: bool,
    pub sent_at_ms: i64,
}

/// The oldest archived message per chat, keyed by chat JID.
///
/// A chat absent from the returned map has no archived message yet and
/// cannot be anchored this way — the caller skips it rather than guessing a
/// starting point.
pub async fn oldest_history_message_per_chat(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<HashMap<String, HistoryCursor>, AppError> {
    let rows = sqlx::query_as::<_, (String, String, DateTime<Utc>, bool)>(
        "SELECT DISTINCT ON (chat_jid) chat_jid, message_id, sent_at, from_me \
         FROM whatsapp_history_messages \
         WHERE user_id = $1 \
         ORDER BY chat_jid, sent_at ASC, message_id ASC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(chat_jid, message_id, sent_at, from_me)| {
            (
                chat_jid,
                HistoryCursor {
                    message_id,
                    from_me,
                    sent_at_ms: sent_at.timestamp_millis(),
                },
            )
        })
        .collect())
}

/// Archived distinct message ids per chat JID, from one aggregate query.
pub async fn archived_messages(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<HashMap<String, HashSet<String>>, AppError> {
    let rows: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT chat_jid, array_agg(message_id) AS message_ids \
         FROM whatsapp_history_messages \
         WHERE user_id = $1 GROUP BY chat_jid",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(jid, ids)| (jid, ids.into_iter().collect()))
        .collect())
}

/// Imported distinct message ids per chat JID, from one aggregate query.
pub async fn imported_messages(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<HashMap<String, HashSet<String>>, AppError> {
    let rows: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT meta->>'chat_jid' AS chat_jid, \
                array_agg(DISTINCT external_id) AS message_ids \
         FROM notes \
         WHERE user_id = $1 AND source = 'whatsapp' \
           AND external_id IS NOT NULL \
           AND meta->>'chat_jid' IS NOT NULL \
         GROUP BY 1",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(jid, ids)| (jid, ids.into_iter().collect()))
        .collect())
}

/// Durable per-identity WhatsApp backfill job and its pagination progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillJob {
    pub id: Uuid,
    pub identity_id: String,
    pub current_jid: String,
    pub state: String,
    pub cursor_jid: Option<String>,
    pub cursor_message_id: Option<String>,
    pub cursor_from_me: Option<bool>,
    pub cursor_sent_at: Option<DateTime<Utc>>,
    pub pages: i32,
    pub added: i32,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

impl BackfillJob {
    /// Last advanced cursor and its alias JID; `None` before the first page.
    pub fn cursor(&self) -> Option<(String, HistoryCursor)> {
        let jid = self.cursor_jid.clone()?;
        let message_id = self.cursor_message_id.clone()?;
        let from_me = self.cursor_from_me?;
        let sent_at = self.cursor_sent_at?;
        Some((
            jid,
            HistoryCursor {
                message_id,
                from_me,
                sent_at_ms: sent_at.timestamp_millis(),
            },
        ))
    }
}

type BackfillJobRow = (
    Uuid,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<bool>,
    Option<DateTime<Utc>>,
    i32,
    i32,
    Option<String>,
    DateTime<Utc>,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

fn backfill_job_from_row(row: BackfillJobRow) -> BackfillJob {
    let (
        id,
        identity_id,
        current_jid,
        state,
        cursor_jid,
        cursor_message_id,
        cursor_from_me,
        cursor_sent_at,
        pages,
        added,
        last_error,
        created_at,
        updated_at,
        started_at,
        completed_at,
    ) = row;
    BackfillJob {
        id,
        identity_id,
        current_jid,
        state,
        cursor_jid,
        cursor_message_id,
        cursor_from_me,
        cursor_sent_at,
        pages,
        added,
        last_error,
        created_at,
        updated_at,
        started_at,
        completed_at,
    }
}

/// Every backfill job belonging to one user, most recently touched first.
pub async fn backfill_jobs(pool: &PgPool, user_id: Uuid) -> Result<Vec<BackfillJob>, AppError> {
    let rows = sqlx::query_as::<_, BackfillJobRow>(
        "SELECT id, identity_id, current_jid, state, cursor_jid, cursor_message_id, \
                cursor_from_me, cursor_sent_at, pages, added, last_error, created_at, \
                updated_at, started_at, completed_at \
         FROM whatsapp_backfill_jobs \
         WHERE user_id = $1 ORDER BY updated_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(backfill_job_from_row).collect())
}

/// Enqueue idempotently, updating only the current alias JID if the job exists.
pub async fn enqueue_backfill_job(
    pool: &PgPool,
    user_id: Uuid,
    identity_id: &str,
    current_jid: &str,
) -> Result<BackfillJob, AppError> {
    let row = sqlx::query_as::<_, BackfillJobRow>(
        "INSERT INTO whatsapp_backfill_jobs (id, user_id, identity_id, current_jid, state) \
         VALUES ($1, $2, $3, $4, 'queued') \
         ON CONFLICT (user_id, identity_id) DO UPDATE SET \
           current_jid = EXCLUDED.current_jid, updated_at = now() \
         RETURNING id, identity_id, current_jid, state, cursor_jid, cursor_message_id, \
                   cursor_from_me, cursor_sent_at, pages, added, last_error, created_at, \
                   updated_at, started_at, completed_at",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(identity_id)
    .bind(current_jid)
    .fetch_one(pool)
    .await?;
    Ok(backfill_job_from_row(row))
}

/// Requeue a paused or errored job, preserving its cursor and counters.
pub async fn retry_backfill_job(
    pool: &PgPool,
    user_id: Uuid,
    identity_id: &str,
) -> Result<Option<BackfillJob>, AppError> {
    let row = sqlx::query_as::<_, BackfillJobRow>(
        "UPDATE whatsapp_backfill_jobs SET state = 'queued', last_error = NULL, \
           updated_at = now() \
         WHERE user_id = $1 AND identity_id = $2 AND state IN ('paused', 'error') \
         RETURNING id, identity_id, current_jid, state, cursor_jid, cursor_message_id, \
                   cursor_from_me, cursor_sent_at, pages, added, last_error, created_at, \
                   updated_at, started_at, completed_at",
    )
    .bind(user_id)
    .bind(identity_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(backfill_job_from_row))
}

/// Claim one queued job for this user and mark it running.
pub async fn claim_next_backfill_job(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<Option<BackfillJob>, AppError> {
    let row = sqlx::query_as::<_, BackfillJobRow>(
        "UPDATE whatsapp_backfill_jobs SET state = 'running', \
           started_at = COALESCE(started_at, now()), updated_at = now() \
         WHERE id = ( \
           SELECT id FROM whatsapp_backfill_jobs \
           WHERE user_id = $1 AND state = 'queued' \
           ORDER BY updated_at ASC \
           FOR UPDATE SKIP LOCKED LIMIT 1 \
         ) \
         RETURNING id, identity_id, current_jid, state, cursor_jid, cursor_message_id, \
                   cursor_from_me, cursor_sent_at, pages, added, last_error, created_at, \
                   updated_at, started_at, completed_at",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(backfill_job_from_row))
}

/// One landed backfill page's cursor and added-message delta.
#[derive(Debug, Clone, Copy)]
pub struct BackfillPageAdvance<'a> {
    pub cursor_jid: &'a str,
    pub cursor_message_id: &'a str,
    pub cursor_from_me: bool,
    pub cursor_sent_at_ms: i64,
    pub added_delta: i32,
}

/// Atomically advance a job's cursor, page count, added count, and clear its error.
pub async fn advance_backfill_page(
    pool: &PgPool,
    user_id: Uuid,
    identity_id: &str,
    page: BackfillPageAdvance<'_>,
) -> Result<Option<BackfillJob>, AppError> {
    let cursor_sent_at = DateTime::<Utc>::from_timestamp_millis(page.cursor_sent_at_ms)
        .ok_or_else(|| AppError::BadRequest("backfill cursor timestamp out of range".to_owned()))?;
    let row = sqlx::query_as::<_, BackfillJobRow>(
        "UPDATE whatsapp_backfill_jobs SET \
           cursor_jid = $3, cursor_message_id = $4, cursor_from_me = $5, \
           cursor_sent_at = $6, pages = pages + 1, added = added + $7, \
           state = 'running', last_error = NULL, updated_at = now() \
         WHERE user_id = $1 AND identity_id = $2 \
         RETURNING id, identity_id, current_jid, state, cursor_jid, cursor_message_id, \
                   cursor_from_me, cursor_sent_at, pages, added, last_error, created_at, \
                   updated_at, started_at, completed_at",
    )
    .bind(user_id)
    .bind(identity_id)
    .bind(page.cursor_jid)
    .bind(page.cursor_message_id)
    .bind(page.cursor_from_me)
    .bind(cursor_sent_at)
    .bind(page.added_delta)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(backfill_job_from_row))
}

/// Pause a non-completed job, preserving its cursor and counters.
pub async fn pause_backfill_job(
    pool: &PgPool,
    user_id: Uuid,
    identity_id: &str,
) -> Result<Option<BackfillJob>, AppError> {
    let row = sqlx::query_as::<_, BackfillJobRow>(
        "UPDATE whatsapp_backfill_jobs SET state = 'paused', updated_at = now() \
         WHERE user_id = $1 AND identity_id = $2 AND state <> 'completed' \
         RETURNING id, identity_id, current_jid, state, cursor_jid, cursor_message_id, \
         cursor_from_me, cursor_sent_at, pages, added, last_error, created_at, \
         updated_at, started_at, completed_at",
    )
    .bind(user_id)
    .bind(identity_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(backfill_job_from_row))
}

/// Mark a job complete, recording the terminal reason (if any) in `last_error`.
///
/// A completed row keeps the reason inspectable without a new column: `None`
/// clears any prior error, `Some(reason)` records why paging stopped.
pub async fn complete_backfill_job(
    pool: &PgPool,
    user_id: Uuid,
    identity_id: &str,
    reason: Option<&str>,
) -> Result<Option<BackfillJob>, AppError> {
    let row = sqlx::query_as::<_, BackfillJobRow>(
        "UPDATE whatsapp_backfill_jobs SET state = 'completed', last_error = $3, \
           completed_at = now(), updated_at = now() \
         WHERE user_id = $1 AND identity_id = $2 \
         RETURNING id, identity_id, current_jid, state, cursor_jid, cursor_message_id, \
                   cursor_from_me, cursor_sent_at, pages, added, last_error, created_at, \
                   updated_at, started_at, completed_at",
    )
    .bind(user_id)
    .bind(identity_id)
    .bind(reason)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(backfill_job_from_row))
}

/// Record a job failure, preserving its cursor and counters.
pub async fn error_backfill_job(
    pool: &PgPool,
    user_id: Uuid,
    identity_id: &str,
    message: &str,
) -> Result<Option<BackfillJob>, AppError> {
    let row = sqlx::query_as::<_, BackfillJobRow>(
        "UPDATE whatsapp_backfill_jobs SET state = 'error', last_error = $3, \
           updated_at = now() \
         WHERE user_id = $1 AND identity_id = $2 \
         RETURNING id, identity_id, current_jid, state, cursor_jid, cursor_message_id, \
         cursor_from_me, cursor_sent_at, pages, added, last_error, created_at, \
         updated_at, started_at, completed_at",
    )
    .bind(user_id)
    .bind(identity_id)
    .bind(message)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(backfill_job_from_row))
}

/// What one write pass did: the notes it inserted, and the messages it
/// deliberately left out because they carried an attachment and no text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteOutcome {
    pub notes_created: usize,
    pub media_skipped: usize,
    pub tag_fallback: usize,
    pub tag_error: Option<String>,
}

/// Write one import pass inside a transaction: a thread per chat, one note per
/// message, deduped by message id and tagged by its content.
///
/// Messages already imported are filtered out before any model call. The rest
/// are classified in `BATCH_SIZE` chunks; a tagger failure falls back to `Inbox`
/// and is reported through [`WriteOutcome::tag_fallback`] so callers never lose
/// it. A redelivery that collides on `(user_id, dedupe_key)` rolls its
/// savepoint back, so it creates no tag row either; `notes_created` counts only
/// real insertions.
pub async fn write_messages(
    pool: &PgPool,
    tagger: &dyn Tagger,
    user_id: Uuid,
    category_id: Uuid,
    chats: &[(StoredChat, Vec<crate::whatsapp::bridge::BufferedMessage>)],
) -> Result<WriteOutcome, AppError> {
    let mut outcome = WriteOutcome::default();

    // Flatten candidates first: dedupe keys come from chat and message ids, and
    // an already-imported message must never reach the tagger.
    let mut candidates: Vec<(usize, usize, String)> = Vec::new();
    for (chat_index, (chat, messages)) in chats.iter().enumerate() {
        for (message_index, message) in messages.iter().enumerate() {
            if message.body.trim().is_empty() {
                // Attachments are not downloaded, so a message that is only an
                // attachment imports as nothing — but it is counted, so the
                // client can say it was skipped instead of losing it silently.
                if message.media.is_some() {
                    outcome.media_skipped += 1;
                }
                continue;
            }
            candidates.push((
                chat_index,
                message_index,
                format!("whatsapp:{}:{}", chat.jid, message.message_id),
            ));
        }
    }

    let keys: Vec<String> = candidates.iter().map(|(_, _, key)| key.clone()).collect();
    let already: HashSet<String> = if keys.is_empty() {
        HashSet::new()
    } else {
        sqlx::query_scalar(
            "SELECT dedupe_key FROM notes WHERE user_id = $1 AND dedupe_key = ANY($2)",
        )
        .bind(user_id)
        .bind(&keys)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect()
    };
    let pending: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, (_, _, key))| !already.contains(key))
        .map(|(position, _)| position)
        .collect();

    let mut names: HashMap<String, String> = HashMap::new();
    let mut tag_fallback = false;
    if !pending.is_empty() {
        let existing = load_tag_names(pool, user_id).await?;
        let items: Vec<TagItem> = pending
            .iter()
            .map(|position| {
                let (chat_index, message_index, _) = &candidates[*position];
                TagItem {
                    body: chats[*chat_index].1[*message_index].body.clone(),
                }
            })
            .collect();
        let assigned = match assign_batches(tagger, &existing, &items).await {
            Ok(names) => names,
            Err(error) => {
                outcome.tag_error = Some(error.to_string());
                tag_fallback = true;
                vec![FALLBACK_TAG_NAME.to_owned(); items.len()]
            }
        };
        for (position, name) in pending.iter().zip(assigned) {
            names.insert(candidates[*position].2.clone(), name);
        }
    }

    let mut tx = pool.begin().await?;
    let mut index = TagIndex::load(&mut tx, user_id, category_id).await?;

    for (chat, messages) in chats {
        let mut newest: Option<DateTime<Utc>> = None;
        for message in messages {
            if message.body.trim().is_empty() {
                continue;
            }
            let dedupe_key = format!("whatsapp:{}:{}", chat.jid, message.message_id);
            let Some(name) = names.get(&dedupe_key) else {
                // Already imported before this pass: no model call, no tag row.
                continue;
            };
            let note = Note::new(message.body.clone(), Source::WhatsApp)
                .map_err(|error| AppError::BadRequest(error.to_string()))?;

            // The savepoint makes tag creation atomic with the note insert: a
            // redelivery that loses the ON CONFLICT race rolls back any tag row
            // the resolve created, leaving a skipped message with no tag.
            sqlx::query("SAVEPOINT whatsapp_message")
                .execute(&mut *tx)
                .await?;
            let (tag_id, created_key) = index.resolve_tracked(&mut tx, user_id, name).await?;
            let inserted: Option<Uuid> = sqlx::query_scalar(
                "INSERT INTO notes \
                    (id, user_id, tag_id, kind, body, occurred_at, source, external_id, \
                     dedupe_key, meta) \
                 VALUES ($1, $2, $3, 'text', $4, $5, 'whatsapp', $6, $7, $8) \
                 ON CONFLICT (user_id, dedupe_key) DO NOTHING \
                 RETURNING id",
            )
            .bind(Uuid::new_v4())
            .bind(user_id)
            .bind(tag_id)
            .bind(note.body())
            .bind(message.sent_at)
            .bind(&message.message_id)
            .bind(&dedupe_key)
            .bind(serde_json::json!({
                "chat_jid": chat.jid.to_string(),
                "chat_name": chat.display_name,
                "from_me": message.from_me,
                "sender": message.sender,
            }))
            .fetch_optional(&mut *tx)
            .await?;
            let Some(note_id) = inserted else {
                sqlx::query("ROLLBACK TO SAVEPOINT whatsapp_message")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("RELEASE SAVEPOINT whatsapp_message")
                    .execute(&mut *tx)
                    .await?;
                if let Some(key) = created_key {
                    index.forget_new(&key);
                }
                continue;
            };
            sqlx::query("RELEASE SAVEPOINT whatsapp_message")
                .execute(&mut *tx)
                .await?;

            // Every message is its own strand: a fresh thread titled from the
            // message, holding this one note. The thread is created only after
            // the note insert wins, so a redelivery leaves no orphan thread.
            let thread_id =
                insert_message_thread(&mut tx, user_id, tag_id, &note.title(), message.sent_at)
                    .await?;
            sqlx::query("UPDATE notes SET thread_id = $1 WHERE id = $2 AND user_id = $3")
                .bind(thread_id)
                .bind(note_id)
                .bind(user_id)
                .execute(&mut *tx)
                .await?;

            // Same transaction as the note above (T33b): a crash here rolls
            // the whole message back, never leaving a strand with no ledger
            // row or the reverse. `dedupe_key` is already this connector's
            // item key (it is what `notes.dedupe_key` collides on too), so
            // the ledger agrees with the note on what "already imported"
            // means.
            ledger::record_import(
                &mut tx,
                user_id,
                CONNECTOR_KIND,
                &dedupe_key,
                &ledger::source_hash(message.body.as_bytes()),
                Some(thread_id),
            )
            .await?;

            outcome.notes_created += 1;
            if tag_fallback {
                outcome.tag_fallback += 1;
            }
            newest = Some(match newest {
                Some(previous) => previous.max(message.sent_at),
                None => message.sent_at,
            });
        }
        if let Some(imported_through) = newest {
            sqlx::query(
                "UPDATE whatsapp_chats SET imported_through = $3 \
                 WHERE user_id = $1 AND jid = $2 \
                   AND (imported_through IS NULL OR imported_through < $3)",
            )
            .bind(user_id)
            .bind(chat.jid.as_str())
            .bind(imported_through)
            .execute(&mut *tx)
            .await?;
        }
    }

    sqlx::query("UPDATE connectors SET last_sync_at = now() WHERE user_id = $1 AND kind = $2")
        .bind(user_id)
        .bind(CONNECTOR_KIND)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(outcome)
}

/// Create the thread for one imported message, suffixing the title when an
/// earlier strand under the same tag already uses it (threads have no unique
/// index, so the check-and-suffix happens here).
async fn insert_message_thread(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    tag_id: Uuid,
    base_title: &str,
    at: DateTime<Utc>,
) -> Result<Uuid, AppError> {
    let mut title = base_title.to_owned();
    let mut suffix = 1u32;
    loop {
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM threads WHERE user_id = $1 AND tag_id = $2 AND title = $3 LIMIT 1",
        )
        .bind(user_id)
        .bind(tag_id)
        .bind(&title)
        .fetch_optional(&mut **tx)
        .await?;
        if existing.is_none() {
            break;
        }
        suffix += 1;
        title = format!("{base_title} ({suffix})");
    }

    let thread_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO threads (id, user_id, tag_id, title, source_count, updated_at) \
         VALUES ($1, $2, $3, $4, 1, $5)",
    )
    .bind(thread_id)
    .bind(user_id)
    .bind(tag_id)
    .bind(&title)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(thread_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::KEY_VERSION_PER_USER;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;

    fn cipher() -> SessionCipher {
        SessionCipher::from_bytes(&[7u8; 32]).expect("32-byte key")
    }

    fn owner() -> Uuid {
        Uuid::from_u128(7)
    }

    #[test]
    fn session_round_trips_through_the_cipher() {
        let cipher = cipher();
        let plaintext = b"device keys and pre-keys".to_vec();
        let sealed = cipher.seal(owner(), &plaintext).expect("seals");
        assert_ne!(sealed, plaintext, "ciphertext must not be the plaintext");
        let opened = cipher
            .open(owner(), KEY_VERSION_PER_USER, &sealed)
            .expect("opens");
        assert_eq!(opened.plaintext, plaintext);
        assert!(
            opened.upgraded.is_none(),
            "a fresh write is already at the current version"
        );
    }

    #[test]
    fn sealing_twice_uses_a_fresh_nonce() {
        let cipher = cipher();
        let first = cipher.seal(owner(), b"same plaintext").expect("seals");
        let second = cipher.seal(owner(), b"same plaintext").expect("seals");
        assert_ne!(first, second, "a reused nonce would leak the plaintext");
    }

    #[test]
    fn a_foreign_account_cannot_open_the_session() {
        let sealed = cipher().seal(owner(), b"session").expect("seals");
        assert!(
            cipher()
                .open(Uuid::from_u128(8), KEY_VERSION_PER_USER, &sealed)
                .is_err(),
            "a session sealed for one account must not open for another"
        );
    }

    #[test]
    fn wrong_key_or_tampering_fails_closed() {
        let sealed = cipher().seal(owner(), b"session").expect("seals");
        let other = SessionCipher::from_bytes(&[9u8; 32]).expect("32-byte key");
        assert!(other.open(owner(), KEY_VERSION_PER_USER, &sealed).is_err());

        let mut tampered = sealed.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        assert!(
            cipher()
                .open(owner(), KEY_VERSION_PER_USER, &tampered)
                .is_err()
        );
        assert!(
            cipher()
                .open(owner(), KEY_VERSION_PER_USER, &[0u8; 4])
                .is_err()
        );
    }

    #[test]
    fn key_must_be_exactly_32_bytes() {
        assert!(SessionCipher::from_bytes(&[1u8; 31]).is_none());
        assert!(SessionCipher::from_bytes(&[1u8; 33]).is_none());
        let encoded = BASE64.encode([3u8; 32]);
        assert!(SessionCipher::from_base64(&encoded).is_some());
        assert!(SessionCipher::from_base64("not base64").is_none());
    }

    fn backfill_job(state: &str) -> BackfillJob {
        BackfillJob {
            id: Uuid::from_u128(42),
            identity_id: "pn:15551230000".to_owned(),
            current_jid: "15551230000@s.whatsapp.net".to_owned(),
            state: state.to_owned(),
            cursor_jid: None,
            cursor_message_id: None,
            cursor_from_me: None,
            cursor_sent_at: None,
            pages: 0,
            added: 0,
            last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            started_at: None,
            completed_at: None,
        }
    }

    #[test]
    fn cursor_is_none_until_a_page_has_landed() {
        let job = backfill_job("queued");
        assert!(
            job.cursor().is_none(),
            "a freshly enqueued job has nowhere to page from yet"
        );
    }

    #[test]
    fn cursor_is_none_when_any_column_is_still_missing() {
        // All four cursor columns must be set together.
        let mut job = backfill_job("running");
        job.cursor_jid = Some("15551230000@s.whatsapp.net".to_owned());
        job.cursor_message_id = Some("ABC123".to_owned());
        job.cursor_from_me = Some(false);
        // Leave cursor_sent_at unset.
        assert!(job.cursor().is_none());
    }

    #[test]
    fn cursor_reads_back_the_landed_page() {
        let mut job = backfill_job("running");
        job.cursor_jid = Some("15551230000@s.whatsapp.net".to_owned());
        job.cursor_message_id = Some("ABC123".to_owned());
        job.cursor_from_me = Some(true);
        job.cursor_sent_at =
            Some(DateTime::<Utc>::from_timestamp_millis(1_700_000_000_000).unwrap());

        let (jid, cursor) = job.cursor().expect("all four columns are set");
        assert_eq!(jid, "15551230000@s.whatsapp.net");
        assert_eq!(cursor.message_id, "ABC123");
        assert!(cursor.from_me);
        assert_eq!(cursor.sent_at_ms, 1_700_000_000_000);
    }
}
