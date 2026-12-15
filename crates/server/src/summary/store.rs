//! Every SQL statement summary generation runs (ticket T7), mirroring how
//! `auth::store` is the only place that touches its own tables.
//!
//! Runtime-checked `sqlx` calls only, so building this crate needs no
//! `DATABASE_URL`. The user id is always a parameter, never assumed, so every
//! query here is auditable the same way `auth::store`'s are.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use strands_api_types::SummaryState as WireState;
use strands_api_types::SummaryVersion;
use strands_core::{SummaryPreset, SummaryState, TagId, UserId};
use uuid::Uuid;

use super::prompt::StrandNotes;
use super::{guide_columns, guide_from_columns};
use strands_api_types::SummaryGuide;

/// How many versions a tag keeps; older ones are pruned on every insert.
const MAX_VERSIONS_PER_TAG: i64 = 20;

/// One `summaries` row, before it is turned into the wire [`SummaryVersion`].
/// Carries `source_hash`, which the DTO deliberately does not expose.
pub struct SummaryVersionRow {
    pub id: Uuid,
    pub tag_id: TagId,
    pub version: i32,
    pub body: String,
    pub model_alias: String,
    pub preset: Option<SummaryPreset>,
    pub guide_text: Option<String>,
    pub source_hash: String,
    pub state: SummaryState,
    pub created_at: DateTime<Utc>,
}

impl From<SummaryVersionRow> for SummaryVersion {
    fn from(row: SummaryVersionRow) -> Self {
        SummaryVersion {
            id: row.id,
            tag_id: row.tag_id,
            version: row.version,
            body: row.body,
            guide: guide_from_columns(row.preset, row.guide_text),
            model_alias: row.model_alias,
            state: wire_state(row.state),
            created_at: row.created_at,
        }
    }
}

/// The wire mirror of a stored state. The two enums live in different crates
/// (`strands_core` owns the Postgres one, `strands_api_types` the JSON one), so
/// the mapping is written out rather than derived.
fn wire_state(state: SummaryState) -> WireState {
    match state {
        SummaryState::Proposed => WireState::Proposed,
        SummaryState::Approved => WireState::Approved,
        SummaryState::Discarded => WireState::Discarded,
        SummaryState::Edited => WireState::Edited,
        SummaryState::Failed => WireState::Failed,
    }
}

/// The column tuple a `summaries` SELECT returns, in the order [`row_from_tuple`]
/// unpacks it.
type SummaryRowTuple = (
    Uuid,
    Uuid,
    i32,
    String,
    String,
    Option<SummaryPreset>,
    Option<String>,
    String,
    SummaryState,
    DateTime<Utc>,
);

/// What [`insert_version`] needs to write one new row.
pub struct NewVersion<'a> {
    pub tag_id: TagId,
    pub user_id: UserId,
    pub guide: &'a SummaryGuide,
    pub body: &'a str,
    pub model_alias: &'a str,
    pub source_hash: &'a str,
    /// `Proposed` for freshly generated text, `Edited` for a person's rewrite.
    pub state: SummaryState,
}

/// True if and only if `tag_id` belongs to `user_id` — the ownership check a
/// handler runs before touching anything else under that tag (spec: "not
/// yours" and "does not exist" must take the same 404 path).
pub async fn tag_exists_for_user(
    pool: &PgPool,
    tag_id: TagId,
    user_id: UserId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tags WHERE id = $1 AND user_id = $2)")
        .bind(tag_id)
        .bind(user_id)
        .fetch_one(pool)
        .await
}

/// A tag's notes in the two shapes summary generation needs, from one
/// query: the flat chronological bodies `compute_source_hash` hashes, and
/// the same notes grouped by strand (see [`group_by_strand`]) that
/// `build_prompt` renders. Reading the notes once keeps the hash and the
/// prompt describing the same snapshot.
pub async fn fetch_notes_for_summary(
    pool: &PgPool,
    tag_id: TagId,
    user_id: UserId,
) -> Result<(Vec<String>, Vec<StrandNotes>), sqlx::Error> {
    let rows: Vec<(Option<Uuid>, Option<String>, String)> = sqlx::query_as(
        "SELECT notes.thread_id, threads.title, notes.body \
         FROM notes LEFT JOIN threads ON threads.id = notes.thread_id \
         WHERE notes.tag_id = $1 AND notes.user_id = $2 \
         ORDER BY notes.occurred_at ASC, notes.id ASC",
    )
    .bind(tag_id)
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    let notes = rows.iter().map(|(_, _, body)| body.clone()).collect();
    Ok((notes, group_by_strand(rows)))
}

/// Fold flat `(thread_id, thread_title, body)` rows into one [`StrandNotes`]
/// per thread, preserving first-seen order. A `None` thread id never joins
/// another row, so every threadless note is its own strand.
fn group_by_strand(rows: Vec<(Option<Uuid>, Option<String>, String)>) -> Vec<StrandNotes> {
    let mut strands: Vec<StrandNotes> = Vec::new();
    let mut thread_index: HashMap<Uuid, usize> = HashMap::new();

    for (thread_id, title, body) in rows {
        match thread_id {
            Some(id) => {
                if let Some(&index) = thread_index.get(&id) {
                    strands[index].bodies.push(body);
                } else {
                    thread_index.insert(id, strands.len());
                    strands.push(StrandNotes {
                        title,
                        bodies: vec![body],
                    });
                }
            }
            None => strands.push(StrandNotes {
                title: None,
                bodies: vec![body],
            }),
        }
    }

    strands
}

/// The highest-numbered version for a tag, if any exists yet.
pub async fn newest_version(
    pool: &PgPool,
    tag_id: TagId,
    user_id: UserId,
) -> Result<Option<SummaryVersionRow>, sqlx::Error> {
    let row: Option<SummaryRowTuple> = sqlx::query_as(
        "SELECT id, tag_id, version, body, model_alias, preset, guide, source_hash, state, created_at \
         FROM summaries WHERE tag_id = $1 AND user_id = $2 \
         ORDER BY version DESC LIMIT 1",
    )
    .bind(tag_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(row_from_tuple))
}

/// Every version for a tag, newest first (spec acceptance: "history lists
/// versions newest first").
pub async fn history(
    pool: &PgPool,
    tag_id: TagId,
    user_id: UserId,
) -> Result<Vec<SummaryVersionRow>, sqlx::Error> {
    let rows: Vec<SummaryRowTuple> = sqlx::query_as(
        "SELECT id, tag_id, version, body, model_alias, preset, guide, source_hash, state, created_at \
         FROM summaries WHERE tag_id = $1 AND user_id = $2 \
         ORDER BY version DESC",
    )
    .bind(tag_id)
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(row_from_tuple).collect())
}

/// One version, scoped to its tag and owner. `None` covers both "no such
/// version" and "someone else's" — the reviewer endpoints answer 404 for either.
pub async fn version_for_tag(
    pool: &PgPool,
    tag_id: TagId,
    user_id: UserId,
    summary_id: Uuid,
) -> Result<Option<SummaryVersionRow>, sqlx::Error> {
    let row: Option<SummaryRowTuple> = sqlx::query_as(
        "SELECT id, tag_id, version, body, model_alias, preset, guide, source_hash, state, created_at \
         FROM summaries WHERE id = $1 AND tag_id = $2 AND user_id = $3",
    )
    .bind(summary_id)
    .bind(tag_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(row_from_tuple))
}

/// The version currently in force for a tag, if one has been approved.
pub async fn approved_version_id(
    pool: &PgPool,
    tag_id: TagId,
    user_id: UserId,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT summary_approved_id FROM tags WHERE id = $1 AND user_id = $2")
        .bind(tag_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map(Option::flatten)
}

/// Commit one version: it becomes the tag's summary, and its row records that
/// it was approved. The pointer on `tags` — not the row states — decides which
/// version is in force, so approving a newer version leaves the earlier
/// approved row's own history intact.
pub async fn approve(
    pool: &PgPool,
    tag_id: TagId,
    user_id: UserId,
    summary_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;

    let updated = sqlx::query(
        "UPDATE summaries SET state = 'approved' \
         WHERE id = $1 AND tag_id = $2 AND user_id = $3 AND state <> 'discarded'",
    )
    .bind(summary_id)
    .bind(tag_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if updated == 0 {
        return Ok(false);
    }

    sqlx::query("UPDATE tags SET summary_approved_id = $1 WHERE id = $2 AND user_id = $3")
        .bind(summary_id)
        .bind(tag_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(true)
}

/// Drop one version without applying it: it is marked discarded, and if it was
/// the approved one the tag is left with no summary at all rather than a
/// pointer to something the caller just threw away.
pub async fn discard(
    pool: &PgPool,
    tag_id: TagId,
    user_id: UserId,
    summary_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;

    let updated = sqlx::query(
        "UPDATE summaries SET state = 'discarded' \
         WHERE id = $1 AND tag_id = $2 AND user_id = $3",
    )
    .bind(summary_id)
    .bind(tag_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if updated == 0 {
        return Ok(false);
    }

    sqlx::query(
        "UPDATE tags SET summary_approved_id = NULL \
         WHERE id = $1 AND user_id = $2 AND summary_approved_id = $3",
    )
    .bind(tag_id)
    .bind(user_id)
    .bind(summary_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(true)
}

/// Insert the next version for a tag and prune anything past the newest
/// [`MAX_VERSIONS_PER_TAG`], all in one transaction so a reader never sees a
/// tag with more than the kept history, even momentarily.
pub async fn insert_version(
    pool: &PgPool,
    new: NewVersion<'_>,
) -> Result<SummaryVersionRow, sqlx::Error> {
    let mut tx = pool.begin().await?;

    let (preset, guide_text) = guide_columns(new.guide);

    let next_version: i32 =
        sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) + 1 FROM summaries WHERE tag_id = $1")
            .bind(new.tag_id)
            .fetch_one(&mut *tx)
            .await?;

    let id = Uuid::new_v4();
    let (created_at,): (DateTime<Utc>,) = sqlx::query_as(
        "INSERT INTO summaries \
            (id, user_id, tag_id, version, body, state, model_alias, guide, preset, source_hash) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         RETURNING created_at",
    )
    .bind(id)
    .bind(new.user_id)
    .bind(new.tag_id)
    .bind(next_version)
    .bind(new.body)
    .bind(new.state)
    .bind(new.model_alias)
    .bind(&guide_text)
    .bind(preset)
    .bind(new.source_hash)
    .fetch_one(&mut *tx)
    .await?;

    // Keep only the newest MAX_VERSIONS_PER_TAG rows for this tag.
    sqlx::query(
        "DELETE FROM summaries WHERE tag_id = $1 AND id NOT IN ( \
            SELECT id FROM summaries WHERE tag_id = $1 ORDER BY version DESC LIMIT $2 \
         )",
    )
    .bind(new.tag_id)
    .bind(MAX_VERSIONS_PER_TAG)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(SummaryVersionRow {
        id,
        tag_id: new.tag_id,
        version: next_version,
        body: new.body.to_owned(),
        model_alias: new.model_alias.to_owned(),
        preset,
        guide_text,
        source_hash: new.source_hash.to_owned(),
        state: new.state,
        created_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        thread_id: Option<Uuid>,
        title: Option<&str>,
        body: &str,
    ) -> (Option<Uuid>, Option<String>, String) {
        (thread_id, title.map(str::to_owned), body.to_owned())
    }

    #[test]
    fn same_thread_notes_stay_in_one_strand_in_chronological_order() {
        let thread = Uuid::new_v4();
        let rows = vec![
            row(Some(thread), Some("Trip"), "first"),
            row(Some(thread), Some("Trip"), "second"),
            row(Some(thread), Some("Trip"), "third"),
        ];

        let strands = group_by_strand(rows);

        assert_eq!(strands.len(), 1);
        assert_eq!(strands[0].bodies, vec!["first", "second", "third"]);
    }

    #[test]
    fn two_threadless_notes_become_two_strands() {
        let rows = vec![row(None, None, "alone one"), row(None, None, "alone two")];

        let strands = group_by_strand(rows);

        assert_eq!(strands.len(), 2);
        assert_eq!(strands[0].bodies, vec!["alone one"]);
        assert_eq!(strands[1].bodies, vec!["alone two"]);
    }

    #[test]
    fn mixed_thread_and_threadless_rows_each_keep_their_own_strand() {
        let thread_a = Uuid::new_v4();
        let rows = vec![
            row(Some(thread_a), Some("A"), "a1"),
            row(None, None, "loose note"),
            row(Some(thread_a), Some("A"), "a2"),
        ];

        let strands = group_by_strand(rows);

        assert_eq!(strands.len(), 2);
        assert_eq!(strands[0].title.as_deref(), Some("A"));
        assert_eq!(strands[0].bodies, vec!["a1", "a2"]);
        assert_eq!(strands[1].title, None);
        assert_eq!(strands[1].bodies, vec!["loose note"]);
    }

    #[test]
    fn thread_title_propagates_to_the_strand_it_belongs_to() {
        let thread = Uuid::new_v4();
        let rows = vec![
            row(Some(thread), Some("Weekend plans"), "one"),
            row(Some(thread), Some("Weekend plans"), "two"),
        ];

        let strands = group_by_strand(rows);

        assert_eq!(strands.len(), 1);
        assert_eq!(strands[0].title.as_deref(), Some("Weekend plans"));
    }
}

fn row_from_tuple(row: SummaryRowTuple) -> SummaryVersionRow {
    let (
        id,
        tag_id,
        version,
        body,
        model_alias,
        preset,
        guide_text,
        source_hash,
        state,
        created_at,
    ) = row;
    SummaryVersionRow {
        id,
        tag_id,
        version,
        body,
        model_alias,
        preset,
        guide_text,
        source_hash,
        state,
        created_at,
    }
}
