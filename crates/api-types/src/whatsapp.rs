//! WhatsApp link DTOs (ticket T15).
//!
//! The connector links a phone in-process through `whatsapp-rust`, so every
//! shape here describes a session this server drives itself: no webhook ever
//! answers these endpoints. The chat list is its own response — the UI must be
//! able to show what is on the phone *before* any history is imported, so the
//! list is never folded into the import report.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The ToS/ban warning the UI must show before pairing (decision D10).
///
/// The route is unofficial: WhatsApp bans numbers it finds behind third-party
/// clients, and the user accepted that risk when choosing this connector.
pub const WHATSAPP_DISCLOSURE: &str = "Unofficial WhatsApp link. WhatsApp's Terms of Service \
     forbid third-party clients, and using one can get this phone number banned. Strands only \
     reads: there is no send path in this build.";

/// Where the link is in its lifecycle, as the UI renders it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WhatsAppLinkState {
    /// No session: either never paired, unlinked from the phone, or logged out.
    Unlinked,
    /// A pairing attempt is live; the client scans `qr` or types `pair_code`.
    AwaitingScan {
        qr: Option<String>,
        pair_code: Option<String>,
        expires_in_seconds: u64,
    },
    /// The phone is linked and the chat list is available.
    Linked,
    /// The bridge went down on its own (the phone unlinked this device, or the
    /// client logged out). The row says so and offers a retry.
    Failed { reason: String },
}

/// One chat identity as the phone reports it, merged across all its JIDs,
/// plus whether this account allows it.
///
/// Rendered as the Choose step's chat list (mock v35: `pickBlock()`): the tick
/// boxes toggle `allowed` through `PUT /api/v1/whatsapp/allowlist`, and this
/// row carries only counts — never message bodies, which stay behind the
/// allowlist gate even for the owning account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppChatIdentity {
    /// Stable within a user: `pn:<digits>` for a resolved 1:1 person,
    /// `jid:<jid>` for an unmapped LID or a group.
    pub id: String,
    pub display_name: Option<String>,
    pub is_group: bool,
    /// Digits only, display formatted by the client. Empty for groups and
    /// unmapped LIDs.
    pub phone_numbers: Vec<String>,
    /// Every underlying JID; allowlisting this identity writes all of them.
    pub aliases: Vec<String>,
    /// True only when every alias is in the allowlist.
    pub allowed: bool,
    pub identity_state: IdentityState,
    /// Messages the bridge has buffered for this identity, imported or not.
    pub buffered_messages: usize,
    pub messages: WhatsAppMessageCount,
    /// Group roster summary; the member list is fetched separately.
    pub members: WhatsAppMembers,
    /// This identity's per-chat history backfill job, if one has ever run.
    /// Absent (never started) decodes to the idle default via `serde(default)`,
    /// so older clients/stubs built before this field existed still parse.
    #[serde(default)]
    pub backfill: WhatsAppChatBackfill,
}

/// One chat identity's durable history-backfill progress (ticket STRD-96).
///
/// Mirrors `whatsapp_backfill_jobs`, but keyed by identity rather than by a
/// single JID so a merged alias (LID + resolved phone number) reports one
/// summary instead of two. An identity with no job yet reports the idle
/// default — it is never hidden or reset just because nothing has started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WhatsAppChatBackfill {
    /// `idle` (no job yet), `queued`, `running`, `paused`, `error`, or `completed`.
    pub state: String,
    /// History pages paged in so far.
    pub pages: usize,
    /// Distinct messages this job has archived.
    pub added: usize,
    /// Set only while `state` is `error`; cleared by a retry.
    pub last_error: Option<String>,
}

impl Default for WhatsAppChatBackfill {
    fn default() -> Self {
        Self {
            state: "idle".to_owned(),
            pages: 0,
            added: 0,
            last_error: None,
        }
    }
}

/// How well an identity's phone number is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityState {
    /// A phone-number identity, either direct or resolved from a LID alias.
    Resolved,
    /// A LID with no known phone-number mapping; never guess one.
    Unmapped,
    /// A chat that is not a resolved direct person, such as a group.
    Standalone,
}

/// Per-identity distinct message counts across every alias.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppMessageCount {
    pub imported: usize,
    pub pending: usize,
    pub total: usize,
}

/// How much of a group's roster this response knows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhatsAppMembersState {
    #[default]
    Unknown,
    Loading,
    Ready,
    Error,
    NotApplicable,
}

/// One member of a WhatsApp group, as the roster route reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppChatMember {
    pub jid: String,
    pub display_name: Option<String>,
    pub phone_number: Option<String>,
    pub is_admin: bool,
    pub alias_jids: Vec<String>,
}

/// `POST /api/v1/whatsapp/chats/members`: the full roster of one group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppMembersRequest {
    /// The group's `...@g.us` JID.
    pub jid: String,
}

/// Group roster summary carried on status rows; `members` is filled by the
/// on-demand members route and stays empty here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppMembers {
    pub state: WhatsAppMembersState,
    pub count: Option<usize>,
    pub fetched_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    #[serde(default)]
    pub members: Vec<WhatsAppChatMember>,
}

impl Default for WhatsAppMembers {
    fn default() -> Self {
        Self {
            state: WhatsAppMembersState::Unknown,
            count: None,
            fetched_at: None,
            error: None,
            members: Vec::new(),
        }
    }
}

/// Background directory-resolution progress, so the UI can explain why a row
/// still says its number is unknown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppEnrichment {
    /// Direct LID chats still waiting for a phone-number mapping.
    pub pending: usize,
    /// Whether a bounded resolver is currently running for this user.
    pub running: bool,
}

/// Persistent WhatsApp history-sync progress, as the picker and import job see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppHistorySync {
    /// `idle`, `running`, `completed` or `error`.
    pub state: String,
    pub percent: u8,
    pub messages_received: usize,
    pub chats_received: usize,
    pub last_error: Option<String>,
}

impl Default for WhatsAppHistorySync {
    fn default() -> Self {
        Self {
            state: "idle".to_owned(),
            percent: 0,
            messages_received: 0,
            chats_received: 0,
            last_error: None,
        }
    }
}

/// `GET /api/v1/whatsapp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppStatus {
    pub state: WhatsAppLinkState,
    pub disclosure: String,
    /// The JID allowlist as stored; empty means "import nothing".
    pub allowlist: Vec<String>,
    pub chats: Vec<WhatsAppChatIdentity>,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub enrichment: WhatsAppEnrichment,
    #[serde(default)]
    pub history_sync: WhatsAppHistorySync,
}

/// `POST /api/v1/whatsapp/chats`: add a chat before the phone has reported it.
///
/// `number` accepts a bare number, one with `+ - ( )` and spaces, or a full
/// `...@s.whatsapp.net` JID — whatever the client happened to have on hand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppAddChat {
    pub number: String,
    pub display_name: Option<String>,
}

/// `POST /api/v1/whatsapp/pair`.
///
/// Pairing by code needs a phone number; the body may name it, so the number is
/// no longer fixed at start-up. An absent or blank `phone` keeps whatever the
/// deploy configured, which is what a bodyless `POST` sends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppPairRequest {
    #[serde(default)]
    pub phone: Option<String>,
}

/// `PUT /api/v1/whatsapp/allowlist`.
///
/// Replaces the whole list: the client sends the chats it wants, and anything
/// absent stops being imported. Unknown JIDs are rejected rather than stored,
/// so a typo cannot silently import nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppAllowlist {
    pub jids: Vec<String>,
}

/// `POST /api/v1/whatsapp/backfill/retry`.
///
/// Names the chat whose paused or errored backfill job should resume from its
/// saved cursor. Either the identity id (`pn:...` / `jid:...`) or any of its
/// alias JIDs selects the same row; both fields default so an older or partial
/// body still decodes and is then rejected as empty by the handler.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppBackfillRetry {
    #[serde(default, alias = "identity_id")]
    pub identity: Option<String>,
    #[serde(default, alias = "chat_jid")]
    pub jid: Option<String>,
}

/// Receipt for `POST /import` and `POST /sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppImportReport {
    /// Chats whose messages were written.
    pub chats_imported: usize,
    /// Chats the bridge held messages for but the allowlist excluded.
    pub chats_skipped: usize,
    /// Notes actually inserted; duplicates and redeliveries leave this at 0.
    pub notes_created: usize,
    /// Messages that were only an attachment (no text or caption) and were
    /// therefore not imported. Attachments are never downloaded; counting them
    /// here keeps the skip visible instead of silent.
    pub media_skipped: usize,
    /// Messages whose classification failed and therefore landed under Inbox.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tag_fallback: usize,
    /// True when the account's allowlist holds no chats at all (ticket STRD-65).
    ///
    /// The honest answer there is "nothing is picked yet", not a skip count:
    /// `chats_skipped` would otherwise read like a fault when the real answer
    /// is that the Choose step has not been used.
    pub allowlist_empty: bool,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_round_trips_through_json() {
        let allowlist = WhatsAppAllowlist {
            jids: vec!["15550100@s.whatsapp.net".to_owned()],
        };
        let json = serde_json::to_string(&allowlist).expect("serialize");
        let back: WhatsAppAllowlist = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(allowlist, back);
    }

    #[test]
    fn empty_allowlist_round_trips_through_json() {
        let allowlist = WhatsAppAllowlist { jids: vec![] };
        let json = serde_json::to_string(&allowlist).expect("serialize");
        assert_eq!(json, "{\"jids\":[]}");
        let back: WhatsAppAllowlist = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(allowlist, back);
    }

    #[test]
    fn chat_round_trips_through_json_with_identity_fields() {
        let chat = WhatsAppChatIdentity {
            id: "pn:15550100".to_owned(),
            display_name: Some("Ana".to_owned()),
            is_group: false,
            phone_numbers: vec!["15550100".to_owned()],
            aliases: vec!["15550100@s.whatsapp.net".to_owned(), "12345@lid".to_owned()],
            allowed: true,
            identity_state: IdentityState::Resolved,
            buffered_messages: 3,
            messages: WhatsAppMessageCount {
                imported: 4,
                pending: 3,
                total: 7,
            },
            members: WhatsAppMembers::default(),
            backfill: WhatsAppChatBackfill::default(),
        };
        let json = serde_json::to_string(&chat).expect("serialize");
        let back: WhatsAppChatIdentity = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(chat, back);
        assert!(json.contains("\"identity_state\":\"resolved\""));
        assert!(json.contains("\"backfill\":{\"state\":\"idle\""));
    }

    #[test]
    fn chat_json_without_backfill_decodes_to_the_idle_default() {
        let legacy = r#"{
            "id": "pn:15550100",
            "display_name": "Ana",
            "is_group": false,
            "phone_numbers": ["15550100"],
            "aliases": ["15550100@s.whatsapp.net"],
            "allowed": true,
            "identity_state": "resolved",
            "buffered_messages": 0,
            "messages": {"imported": 0, "pending": 0, "total": 0},
            "members": {"state": "unknown", "count": null, "fetched_at": null, "error": null}
        }"#;
        let chat: WhatsAppChatIdentity = serde_json::from_str(legacy).expect("legacy decode");
        assert_eq!(chat.backfill, WhatsAppChatBackfill::default());
        assert_eq!(chat.backfill.state, "idle");
        assert_eq!(chat.backfill.pages, 0);
        assert_eq!(chat.backfill.added, 0);
        assert_eq!(chat.backfill.last_error, None);

        let partial = r#"{
            "id": "pn:15550101",
            "display_name": null,
            "is_group": false,
            "phone_numbers": ["15550101"],
            "aliases": ["15550101@s.whatsapp.net"],
            "allowed": false,
            "identity_state": "resolved",
            "buffered_messages": 0,
            "messages": {"imported": 0, "pending": 0, "total": 0},
            "members": {"state": "not_applicable", "count": null, "fetched_at": null, "error": null, "members": []},
            "backfill": {"state": "error", "last_error": "page timed out"}
        }"#;
        let chat: WhatsAppChatIdentity =
            serde_json::from_str(partial).expect("partial backfill decodes with field defaults");
        assert_eq!(chat.backfill.state, "error");
        assert_eq!(chat.backfill.pages, 0);
        assert_eq!(chat.backfill.added, 0);
        assert_eq!(chat.backfill.last_error.as_deref(), Some("page timed out"));
    }

    #[test]
    fn chat_with_backfill_round_trips_through_json() {
        let chat = WhatsAppChatIdentity {
            id: "pn:15550100".to_owned(),
            display_name: None,
            is_group: false,
            phone_numbers: vec!["15550100".to_owned()],
            aliases: vec!["15550100@s.whatsapp.net".to_owned()],
            allowed: true,
            identity_state: IdentityState::Resolved,
            buffered_messages: 0,
            messages: WhatsAppMessageCount::default(),
            members: WhatsAppMembers::default(),
            backfill: WhatsAppChatBackfill {
                state: "paused".to_owned(),
                pages: 3,
                added: 120,
                last_error: None,
            },
        };
        let json = serde_json::to_string(&chat).expect("serialize");
        let back: WhatsAppChatIdentity = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(chat, back);
        assert!(json.contains("\"pages\":3"));
        assert!(json.contains("\"added\":120"));
    }

    #[test]
    fn backfill_retry_defaults_missing_fields() {
        let empty: WhatsAppBackfillRetry = serde_json::from_str("{}").expect("empty body");
        assert_eq!(empty, WhatsAppBackfillRetry::default());
        let by_jid: WhatsAppBackfillRetry =
            serde_json::from_str(r#"{"jid":"15550100@s.whatsapp.net"}"#).expect("jid body");
        assert_eq!(by_jid.identity, None);
        assert_eq!(by_jid.jid.as_deref(), Some("15550100@s.whatsapp.net"));
        let by_identity: WhatsAppBackfillRetry =
            serde_json::from_str(r#"{"identity":"pn:15550100"}"#).expect("identity body");
        assert_eq!(by_identity.identity.as_deref(), Some("pn:15550100"));
    }

    #[test]
    fn unmapped_identity_state_serializes_snake_case() {
        let json = serde_json::to_string(&IdentityState::Unmapped).expect("serialize");
        assert_eq!(json, "\"unmapped\"");
    }

    #[test]
    fn status_round_trips_with_identities_and_enrichment() {
        let status = WhatsAppStatus {
            state: WhatsAppLinkState::Linked,
            disclosure: WHATSAPP_DISCLOSURE.to_owned(),
            allowlist: vec!["15550100@s.whatsapp.net".to_owned()],
            chats: vec![WhatsAppChatIdentity {
                id: "pn:15550100".to_owned(),
                display_name: Some("Ana".to_owned()),
                is_group: false,
                phone_numbers: vec!["15550100".to_owned()],
                aliases: vec!["15550100@s.whatsapp.net".to_owned()],
                allowed: true,
                identity_state: IdentityState::Resolved,
                buffered_messages: 1,
                messages: WhatsAppMessageCount::default(),
                members: WhatsAppMembers::default(),
                backfill: WhatsAppChatBackfill::default(),
            }],
            last_sync_at: None,
            last_error: None,
            enrichment: WhatsAppEnrichment {
                pending: 2,
                running: false,
            },
            history_sync: WhatsAppHistorySync {
                state: "running".to_owned(),
                percent: 42,
                messages_received: 17,
                chats_received: 3,
                last_error: None,
            },
        };
        let json = serde_json::to_string(&status).expect("serialize");
        let back: WhatsAppStatus = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(status, back);
        let members = serde_json::to_string(&WhatsAppMembers::default()).expect("serialize");
        assert!(members.contains("\"state\":\"unknown\""));
    }

    #[test]
    fn import_report_round_trips_with_allowlist_empty() {
        let report = WhatsAppImportReport {
            chats_imported: 0,
            chats_skipped: 494,
            notes_created: 0,
            media_skipped: 0,
            tag_fallback: 2,
            allowlist_empty: true,
        };
        let json = serde_json::to_string(&report).expect("serialize");
        let back: WhatsAppImportReport = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(report, back);
    }
}
