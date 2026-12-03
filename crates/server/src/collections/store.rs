//! Persistence for collections: user-made photo albums (see
//! `migrations/0016_collections.sql` for why they have to be ours).

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use strands_api_types::{CollectionItem, CollectionSummary};
use uuid::Uuid;

/// Which items `list_items` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemFilter {
    All,
    Screenshots,
    Starred,
}

type SummaryRow = (Uuid, String, i64, Option<Uuid>, Option<DateTime<Utc>>);

/// One collection's summary, if it exists and belongs to `user_id`. Shared by
/// `list_summaries`, `create` (via a fresh row) and `rename`, so the cover and
/// count logic lives in exactly one query.
async fn summary_by_id(
    pool: &PgPool,
    user_id: Uuid,
    collection_id: Uuid,
) -> Result<Option<CollectionSummary>, sqlx::Error> {
    let row: Option<SummaryRow> = sqlx::query_as(
        "SELECT c.id, c.name, COUNT(ci.note_id), \
                (SELECT note_id FROM collection_items \
                  WHERE collection_id = c.id ORDER BY added_at DESC LIMIT 1), \
                MAX(ci.added_at) \
         FROM collections c \
         LEFT JOIN collection_items ci ON ci.collection_id = c.id \
         WHERE c.id = $1 AND c.user_id = $2 \
         GROUP BY c.id, c.name",
    )
    .bind(collection_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(
        |(id, name, item_count, cover_note_id, last_added_at)| CollectionSummary {
            id,
            name,
            item_count,
            cover_note_id,
            last_added_at,
        },
    ))
}

/// Every collection the caller owns, newest first; the cover and
/// `last_added_at` come from the most recently added member, so an empty
/// collection reports `None` for both rather than a stale value.
pub async fn list_summaries(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<Vec<CollectionSummary>, sqlx::Error> {
    let rows: Vec<SummaryRow> = sqlx::query_as(
        "SELECT c.id, c.name, COUNT(ci.note_id), \
                (SELECT note_id FROM collection_items \
                  WHERE collection_id = c.id ORDER BY added_at DESC LIMIT 1), \
                MAX(ci.added_at) \
         FROM collections c \
         LEFT JOIN collection_items ci ON ci.collection_id = c.id \
         WHERE c.user_id = $1 \
         GROUP BY c.id, c.name, c.created_at \
         ORDER BY c.created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(id, name, item_count, cover_note_id, last_added_at)| CollectionSummary {
                id,
                name,
                item_count,
                cover_note_id,
                last_added_at,
            },
        )
        .collect())
}

/// Create one collection and answer its (empty) summary.
pub async fn create(
    pool: &PgPool,
    user_id: Uuid,
    name: &str,
) -> Result<CollectionSummary, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO collections (id, user_id, name) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(user_id)
        .bind(name)
        .execute(pool)
        .await?;

    // A brand new collection has no members, so this is cheaper and no less
    // correct than re-reading what was just written.
    Ok(CollectionSummary {
        id,
        name: name.to_owned(),
        item_count: 0,
        cover_note_id: None,
        last_added_at: None,
    })
}

/// Rename, if and only if it is the caller's; `None` if not found or not
/// owned, so the route can answer 404 without a separate ownership query.
pub async fn rename(
    pool: &PgPool,
    user_id: Uuid,
    collection_id: Uuid,
    name: &str,
) -> Result<Option<CollectionSummary>, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE collections SET name = $1, updated_at = now() WHERE id = $2 AND user_id = $3",
    )
    .bind(name)
    .bind(collection_id)
    .bind(user_id)
    .execute(pool)
    .await?
    .rows_affected();

    if updated == 0 {
        return Ok(None);
    }

    summary_by_id(pool, user_id, collection_id).await
}

/// Drop the album, if and only if it is the caller's. The members' notes stay
/// alive — `collection_items` cascades off `collections`, never off `notes`.
pub async fn delete(
    pool: &PgPool,
    user_id: Uuid,
    collection_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let deleted = sqlx::query("DELETE FROM collections WHERE id = $1 AND user_id = $2")
        .bind(collection_id)
        .bind(user_id)
        .execute(pool)
        .await?
        .rows_affected();

    Ok(deleted > 0)
}

/// Whether `collection_id` exists and belongs to `user_id`.
pub async fn owned_by(
    pool: &PgPool,
    user_id: Uuid,
    collection_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let owned: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM collections WHERE id = $1 AND user_id = $2")
            .bind(collection_id)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;

    Ok(owned.is_some())
}

/// Members of one collection, newest first, if and only if it is the
/// caller's; `None` lets the route answer 404 instead of an empty list for a
/// foreign or unknown id.
pub async fn list_items(
    pool: &PgPool,
    user_id: Uuid,
    collection_id: Uuid,
    filter: ItemFilter,
) -> Result<Option<Vec<CollectionItem>>, sqlx::Error> {
    if !owned_by(pool, user_id, collection_id).await? {
        return Ok(None);
    }

    let rows: Vec<(Uuid, bool, bool, DateTime<Utc>)> = match filter {
        ItemFilter::All => {
            sqlx::query_as(
                "SELECT note_id, starred, is_screenshot, added_at FROM collection_items \
                 WHERE collection_id = $1 AND user_id = $2 ORDER BY added_at DESC",
            )
            .bind(collection_id)
            .bind(user_id)
            .fetch_all(pool)
            .await?
        }
        ItemFilter::Screenshots => {
            sqlx::query_as(
                "SELECT note_id, starred, is_screenshot, added_at FROM collection_items \
                 WHERE collection_id = $1 AND user_id = $2 AND is_screenshot ORDER BY added_at DESC",
            )
            .bind(collection_id)
            .bind(user_id)
            .fetch_all(pool)
            .await?
        }
        ItemFilter::Starred => {
            sqlx::query_as(
                "SELECT note_id, starred, is_screenshot, added_at FROM collection_items \
                 WHERE collection_id = $1 AND user_id = $2 AND starred ORDER BY added_at DESC",
            )
            .bind(collection_id)
            .bind(user_id)
            .fetch_all(pool)
            .await?
        }
    };

    Ok(Some(
        rows.into_iter()
            .map(
                |(note_id, starred, is_screenshot, added_at)| CollectionItem {
                    note_id,
                    starred,
                    is_screenshot,
                    added_at,
                },
            )
            .collect(),
    ))
}

/// Toggle one member's star, if and only if the collection is the caller's;
/// `None` if the collection, or the note within it, is not found.
pub async fn set_starred(
    pool: &PgPool,
    user_id: Uuid,
    collection_id: Uuid,
    note_id: Uuid,
    starred: bool,
) -> Result<Option<CollectionItem>, sqlx::Error> {
    let row: Option<(Uuid, bool, bool, DateTime<Utc>)> = sqlx::query_as(
        "UPDATE collection_items ci SET starred = $1 \
         FROM collections c \
         WHERE ci.collection_id = c.id AND c.id = $2 AND c.user_id = $3 \
           AND ci.user_id = $3 AND ci.note_id = $4 \
         RETURNING ci.note_id, ci.starred, ci.is_screenshot, ci.added_at",
    )
    .bind(starred)
    .bind(collection_id)
    .bind(user_id)
    .bind(note_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(
        |(note_id, starred, is_screenshot, added_at)| CollectionItem {
            note_id,
            starred,
            is_screenshot,
            added_at,
        },
    ))
}
