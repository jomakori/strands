//! Place mentions: `[[Place Name]]` written inside a strand.
//!
//! A mention is recorded at capture time, not looked up: the request path
//! links the names this user already has a `places` row for and queues the rest
//! in `place_candidates` (`origin = 'mention'`). `POST /api/v1/places/backfill`
//! drains that queue when a Places key is configured, and both lanes write the
//! same generated `place_key`, so a saved restaurant and a strand that names it
//! resolve to one row instead of two.

use std::collections::HashMap;

use sqlx::{PgConnection, PgPool};
use strands_api_types::{MentionResolveResult, PlaceRef};
use uuid::Uuid;

use crate::app::AppState;
use crate::error::AppError;
use crate::gmaps::places::ResolvedPlace;

/// Longest name accepted inside a mention, so a stray bracket run cannot become
/// a provider query.
const MAX_MENTION_CHARS: usize = 120;

/// Pending mention candidates one backfill pass looks up.
const RESOLVE_BATCH: i64 = 25;

/// What the backfill route answers when no key is configured, instead of
/// reporting zeroes as if the lookup had been tried.
const NO_KEY: &str = "no Google Places API key is configured";

/// Places linked to one thread, plus the names it mentions that have none.
#[derive(Debug, Default, Clone)]
pub struct ThreadPlaces {
    pub places: Vec<PlaceRef>,
    pub unresolved: Vec<String>,
}

/// Every `[[Name]]` in a body, in first-seen order, deduped case-insensitively.
///
/// Inner whitespace collapses so `[[The  Larder]]` and `[[The Larder]]` are one
/// mention; an unclosed `[[` is not a mention and is left as text.
pub fn extract(body: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("[[") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("]]") else { break };
        let name = after[..end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let usable = !name.is_empty()
            && name.chars().count() <= MAX_MENTION_CHARS
            && !name.contains(['[', ']']);
        if usable && !names.iter().any(|seen| seen.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
        rest = &after[end + 2..];
    }
    names
}

/// The body text a mention search looks for: the name as written, lowercased,
/// which is how `lower(body)` is scanned.
fn needle(name: &str) -> String {
    format!("[[{}]]", name.to_lowercase())
}

/// Record the mentions of one captured note: link what this user already has,
/// queue the rest. Runs inside the capture transaction.
pub async fn stage(
    conn: &mut PgConnection,
    user_id: Uuid,
    note_id: Uuid,
    body: &str,
) -> Result<(), AppError> {
    for name in extract(body) {
        match owned_place(conn, user_id, &name).await? {
            Some(place_id) => link(conn, user_id, note_id, place_id).await?,
            None => queue(conn, user_id, &name).await?,
        }
    }
    Ok(())
}

/// Places linked to any note of `thread_ids`, and the mentions still unresolved.
///
/// Unresolved means "mentioned here and not linked here": a name is only
/// pending when no place row was found for it at capture time, so the count
/// answers the strand honestly instead of guessing at provider state.
pub async fn scan(
    pool: &PgPool,
    user_id: Uuid,
    thread_ids: &[Uuid],
) -> Result<HashMap<Uuid, ThreadPlaces>, AppError> {
    let mut out: HashMap<Uuid, ThreadPlaces> = thread_ids
        .iter()
        .map(|id| (*id, ThreadPlaces::default()))
        .collect();
    if thread_ids.is_empty() {
        return Ok(out);
    }

    let linked: Vec<(Option<Uuid>, Uuid, String)> = sqlx::query_as(
        "SELECT n.thread_id, p.id, p.name \
           FROM note_places np \
           JOIN notes n ON n.id = np.note_id AND n.user_id = np.user_id \
           JOIN places p ON p.id = np.place_id \
          WHERE np.user_id = $1 AND n.thread_id = ANY($2) \
          ORDER BY p.name",
    )
    .bind(user_id)
    .bind(thread_ids)
    .fetch_all(pool)
    .await?;

    let bodies: Vec<(Option<Uuid>, String)> = sqlx::query_as(
        "SELECT thread_id, body FROM notes \
          WHERE user_id = $1 AND thread_id = ANY($2)",
    )
    .bind(user_id)
    .bind(thread_ids)
    .fetch_all(pool)
    .await?;

    for (thread_id, place_id, name) in linked {
        let Some(entry) = thread_id.and_then(|id| out.get_mut(&id)) else {
            continue;
        };
        if !entry.places.iter().any(|seen| seen.id == place_id) {
            entry.places.push(PlaceRef { id: place_id, name });
        }
    }

    for (thread_id, body) in bodies {
        let Some(entry) = thread_id.and_then(|id| out.get_mut(&id)) else {
            continue;
        };
        for name in extract(&body) {
            let resolved = entry
                .places
                .iter()
                .any(|place| place.name.eq_ignore_ascii_case(&name));
            let queued = entry
                .unresolved
                .iter()
                .any(|seen| seen.eq_ignore_ascii_case(&name));
            if !resolved && !queued {
                entry.unresolved.push(name);
            }
        }
    }

    Ok(out)
}

/// The strands that mention one place, newest activity first.
pub async fn mentioned_in(
    pool: &PgPool,
    user_id: Uuid,
    place_id: Uuid,
) -> Result<Vec<(Uuid, String)>, AppError> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT t.id, t.title \
           FROM note_places np \
           JOIN notes n ON n.id = np.note_id AND n.user_id = np.user_id \
           JOIN threads t ON t.id = n.thread_id AND t.user_id = n.user_id \
          WHERE np.user_id = $1 AND np.place_id = $2 AND t.archived_at IS NULL \
          ORDER BY t.title",
    )
    .bind(user_id)
    .bind(place_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Drain queued mentions through the resolver, for one user.
pub async fn resolve_pending(
    state: &AppState,
    user_id: Uuid,
) -> Result<MentionResolveResult, AppError> {
    let pending: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, name FROM place_candidates \
          WHERE user_id = $1 AND origin = 'mention' AND state = 'pending' \
          ORDER BY found_at LIMIT $2",
    )
    .bind(user_id)
    .bind(RESOLVE_BATCH)
    .fetch_all(&state.pool)
    .await?;

    let mut result = MentionResolveResult {
        attempted: pending.len(),
        resolved: 0,
        unresolved: 0,
        reason: None,
    };
    if pending.is_empty() {
        return Ok(result);
    }
    if !state.geocoder.configured() {
        result.unresolved = pending.len();
        result.reason = Some(NO_KEY.to_owned());
        return Ok(result);
    }

    for (candidate_id, name) in pending {
        match state.geocoder.search(&name).await {
            Ok(Some(place)) => {
                let place_id = upsert_place(state, user_id, &place).await?;
                link_name(&state.pool, user_id, &name, place_id).await?;
                sqlx::query("DELETE FROM place_candidates WHERE id = $1 AND user_id = $2")
                    .bind(candidate_id)
                    .bind(user_id)
                    .execute(&state.pool)
                    .await?;
                result.resolved += 1;
            }
            Ok(None) => result.unresolved += 1,
            Err(err) => {
                result.unresolved += 1;
                result.reason.get_or_insert(err.to_string());
            }
        }
    }
    Ok(result)
}

/// The place row this lane should point at: adopted by name when the Maps
/// import left it unresolved, otherwise upserted on the same generated key the
/// import uses.
async fn upsert_place(
    state: &AppState,
    user_id: Uuid,
    place: &ResolvedPlace,
) -> Result<Uuid, AppError> {
    let adopted: Option<Uuid> = sqlx::query_scalar(ADOPT_UNRESOLVED)
        .bind(user_id)
        .bind(&place.name)
        .bind(place.place_id.clone().unwrap_or_default())
        .bind(place.address.clone())
        .bind(place.lat)
        .bind(place.lng)
        .bind(place.primary_type.clone())
        .bind(&place.types)
        .bind(place.metro.clone())
        .bind(place.locality.clone())
        .bind(place.country.clone())
        .fetch_optional(&state.pool)
        .await?;
    if let Some(id) = adopted {
        return Ok(id);
    }

    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO places \
         (id, user_id, name, address, lat, lng, place_id, primary_type, types, metro, \
          locality, country, source, enrichment, enriched_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 'strand_mention', \
                 'resolved', now()) \
         ON CONFLICT (user_id, place_key) DO UPDATE \
            SET address = coalesce(places.address, EXCLUDED.address), \
                enrichment = CASE WHEN places.enrichment = 'resolved' \
                                  THEN places.enrichment ELSE EXCLUDED.enrichment END \
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(&place.name)
    .bind(place.address.clone())
    .bind(place.lat)
    .bind(place.lng)
    .bind(place.place_id.clone())
    .bind(place.primary_type.clone())
    .bind(&place.types)
    .bind(place.metro.clone())
    .bind(place.locality.clone())
    .bind(place.country.clone())
    .fetch_one(&state.pool)
    .await?;
    Ok(id)
}

/// Link every strand that writes this name to the place it resolved to.
async fn link_name(
    pool: &PgPool,
    user_id: Uuid,
    name: &str,
    place_id: Uuid,
) -> Result<(), AppError> {
    let note_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM notes WHERE user_id = $1 AND position($2 in lower(body)) > 0",
    )
    .bind(user_id)
    .bind(needle(name))
    .fetch_all(pool)
    .await?;
    for note_id in note_ids {
        sqlx::query(
            "INSERT INTO note_places (id, user_id, note_id, place_id) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (user_id, note_id, place_id) DO NOTHING",
        )
        .bind(Uuid::new_v4())
        .bind(user_id)
        .bind(note_id)
        .bind(place_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// A place row this user already has under the same name, resolved first so a
/// mention prefers the row with an address.
async fn owned_place(
    conn: &mut PgConnection,
    user_id: Uuid,
    name: &str,
) -> Result<Option<Uuid>, AppError> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM places WHERE user_id = $1 AND lower(btrim(name)) = lower($2) \
         ORDER BY (place_id IS NOT NULL) DESC, created_at LIMIT 1",
    )
    .bind(user_id)
    .bind(name)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(id)
}

async fn queue(conn: &mut PgConnection, user_id: Uuid, name: &str) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO place_candidates (id, user_id, candidate_key, name, poi_tag, origin) \
         VALUES ($1, $2, $3, $4, 'other', 'mention') \
         ON CONFLICT (user_id, candidate_key) DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(format!("mention:{}", name.to_lowercase()))
    .bind(name)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn link(
    conn: &mut PgConnection,
    user_id: Uuid,
    note_id: Uuid,
    place_id: Uuid,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO note_places (id, user_id, note_id, place_id) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (user_id, note_id, place_id) DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(note_id)
    .bind(place_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Take over the row the Maps import stored with no address, when there is one
/// and no resolved row already claims the same provider id.
const ADOPT_UNRESOLVED: &str = "\
WITH candidate AS ( \
    SELECT id FROM places \
     WHERE user_id = $1 AND place_id IS NULL AND lower(btrim(name)) = lower($2) \
       AND $3 <> '' \
       AND NOT EXISTS (SELECT 1 FROM places WHERE user_id = $1 AND place_id = $3) \
     ORDER BY created_at LIMIT 1) \
UPDATE places SET address = coalesce(address, $4), lat = $5, lng = $6, place_id = $3, \
       primary_type = coalesce(primary_type, $7), types = $8, metro = coalesce(metro, $9), \
       locality = coalesce(locality, $10), country = coalesce(country, $11), \
       enrichment = 'resolved', enriched_at = now() \
 WHERE id = (SELECT id FROM candidate) \
 RETURNING id";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_names_in_order_without_repeats() {
        let body = "Lunch at [[The Larder]] then [[Bar Basso]], and [[the larder]] again.";
        assert_eq!(extract(body), vec!["The Larder", "Bar Basso"]);
    }

    #[test]
    fn collapses_inner_whitespace() {
        assert_eq!(extract("[[The   Larder]]"), vec!["The Larder"]);
    }

    #[test]
    fn ignores_unclosed_and_empty_brackets() {
        assert_eq!(extract("[[unclosed and [[]] and [[A]]"), vec!["A"]);
    }

    #[test]
    fn ignores_names_longer_than_the_cap() {
        let long = "x".repeat(MAX_MENTION_CHARS + 1);
        assert!(extract(&format!("[[{long}]]")).is_empty());
    }

    #[test]
    fn needle_is_the_lowercased_bracketed_name() {
        assert_eq!(needle("The Larder"), "[[the larder]]");
    }
}
