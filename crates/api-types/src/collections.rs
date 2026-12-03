//! Collections DTOs: user-made photo albums (Google Photos has none we can
//! read, so every album the app shows is one of ours).
//!
//! [`CollectionSummary`] is the list-screen shape; [`CollectionItem`] is one
//! member note as the items screen needs it. Kept free of `sqlx`/`axum` for
//! the same reason every other DTO here is: `strands-web` reads these too.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One collection, as the list screen draws a card for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionSummary {
    pub id: Uuid,
    pub name: String,
    pub item_count: i64,
    /// The most recently added member note, for the card's thumbnail.
    pub cover_note_id: Option<Uuid>,
    pub last_added_at: Option<DateTime<Utc>>,
}

/// One member note, as the items screen needs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionItem {
    pub note_id: Uuid,
    pub starred: bool,
    pub is_screenshot: bool,
    pub added_at: DateTime<Utc>,
}

/// Body of `POST /api/v1/collections`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCollection {
    pub name: String,
}

/// Body of `PATCH /api/v1/collections/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameCollection {
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_collection_summary_round_trips_through_json() {
        let summary = CollectionSummary {
            id: Uuid::nil(),
            name: "Lisbon".to_owned(),
            item_count: 3,
            cover_note_id: Some(Uuid::nil()),
            last_added_at: Some(Utc::now()),
        };
        let json = serde_json::to_string(&summary).expect("serialize");
        let back: CollectionSummary = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(summary, back);
    }

    #[test]
    fn a_collection_item_round_trips_through_json() {
        let item = CollectionItem {
            note_id: Uuid::nil(),
            starred: true,
            is_screenshot: false,
            added_at: Utc::now(),
        };
        let json = serde_json::to_string(&item).expect("serialize");
        let back: CollectionItem = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(item, back);
    }
}
