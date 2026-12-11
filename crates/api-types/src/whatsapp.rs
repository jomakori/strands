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

/// One chat as the phone reports it, plus whether this account allows it.
///
/// Rendered as the Choose step's chat list (mock v35: `pickBlock()`): the tick
/// boxes toggle `allowed` through `PUT /api/v1/whatsapp/allowlist`, and this
/// row carries only counts — never message bodies, which stay behind the
/// allowlist gate even for the owning account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppChat {
    pub jid: String,
    pub display_name: Option<String>,
    pub is_group: bool,
    /// Whether history import may touch this chat.
    pub allowed: bool,
    /// Messages the bridge has buffered for this chat, imported or not.
    pub buffered_messages: usize,
    /// People in the chat: 2 for a 1:1 chat, the distinct senders this server
    /// has observed for a group. The bridge never fetches a group's full
    /// roster, so a group this account has not yet seen traffic from reports
    /// its known lower bound, not a definitive member list.
    pub member_count: usize,
}

/// `GET /api/v1/whatsapp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppStatus {
    pub state: WhatsAppLinkState,
    pub disclosure: String,
    /// The JID allowlist as stored; empty means "import nothing".
    pub allowlist: Vec<String>,
    pub chats: Vec<WhatsAppChat>,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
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
    /// True when the account's allowlist holds no chats at all (ticket STRD-65).
    ///
    /// The honest answer there is "nothing is picked yet", not a skip count:
    /// `chats_skipped` would otherwise read like a fault when the real answer
    /// is that the Choose step has not been used.
    pub allowlist_empty: bool,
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
    fn chat_round_trips_through_json_with_member_count() {
        let chat = WhatsAppChat {
            jid: "15550100@s.whatsapp.net".to_owned(),
            display_name: Some("Ana".to_owned()),
            is_group: false,
            allowed: true,
            buffered_messages: 3,
            member_count: 2,
        };
        let json = serde_json::to_string(&chat).expect("serialize");
        let back: WhatsAppChat = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(chat, back);
    }

    #[test]
    fn import_report_round_trips_with_allowlist_empty() {
        let report = WhatsAppImportReport {
            chats_imported: 0,
            chats_skipped: 494,
            notes_created: 0,
            media_skipped: 0,
            allowlist_empty: true,
        };
        let json = serde_json::to_string(&report).expect("serialize");
        let back: WhatsAppImportReport = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(report, back);
    }
}
