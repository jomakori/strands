//! Thread DTOs: `GET /api/v1/tags/{id}/threads` (list) and
//! `GET /api/v1/threads/{id}` (detail).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One row of `GET /api/v1/tags/{id}/threads`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub id: Uuid,
    pub tag_id: Uuid,
    pub title: String,
    pub source_count: i32,
    pub updated_at: DateTime<Utc>,
    /// Newest note in the thread that has media or a stored preview.
    pub thumb_note_id: Option<Uuid>,
    /// Places linked to any note in this thread, for the card's chips.
    #[serde(default)]
    pub places: Vec<crate::places::PlaceRef>,
    /// Place names mentioned as `[[Place Name]]` with no place row yet.
    #[serde(default)]
    pub unresolved_mentions: Vec<String>,
}

/// Body of `GET /api/v1/threads/{id}`, scoped to the caller (spec: a foreign
/// id answers 404, never 403 or 200).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadDetail {
    pub id: Uuid,
    pub tag_id: Uuid,
    pub title: String,
    pub source_count: i32,
    pub updated_at: DateTime<Utc>,
    /// Places resolved and linked to any note in this thread, with the
    /// coordinates the place sheet shows.
    #[serde(default)]
    pub places: Vec<crate::places::LinkedPlace>,
    /// Place names mentioned as `[[Place Name]]` but not yet resolved.
    #[serde(default)]
    pub unresolved_mentions: Vec<String>,
}

/// Body of `POST /api/v1/threads` — one captured note (T12).
///
/// `tag_id` is optional: without it the note lands in the caller's per-user
/// "Inbox" tag, so a capture never has to wait for the user to pick one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewThread {
    /// What the user typed. Bounded at 5000 characters by the server.
    pub body: String,
    pub tag_id: Option<Uuid>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_thread_round_trips_through_json() {
        let request = NewThread {
            body: "a note".to_owned(),
            tag_id: Some(Uuid::nil()),
        };
        let json = serde_json::to_string(&request).expect("serialize");
        let back: NewThread = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(request, back);
    }

    #[test]
    fn new_thread_accepts_a_missing_tag() {
        let back: NewThread =
            serde_json::from_str(r#"{"body":"a note","tag_id":null}"#).expect("deserialize");
        assert_eq!(back.tag_id, None);
    }

    #[test]
    fn thread_summary_round_trips_through_json() {
        let summary = ThreadSummary {
            id: Uuid::nil(),
            tag_id: Uuid::nil(),
            title: "A night that starts at 2 a.m.".to_owned(),
            source_count: 2,
            updated_at: Utc::now(),
            thumb_note_id: Some(Uuid::nil()),
            places: Vec::new(),
            unresolved_mentions: Vec::new(),
        };
        let json = serde_json::to_string(&summary).expect("serialize");
        let back: ThreadSummary = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(summary, back);
    }
}
