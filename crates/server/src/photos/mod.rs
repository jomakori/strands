//! Google Photos Picker routes (ticket T14).
//!
//! The Picker is a three-request handoff: create a session, wait for the user
//! to pick in Google's UI, then read the picked items out. That spans requests,
//! so the session lives in `photo_picker_sessions` and every poll re-enters it
//! by Google's session id.
//!
//! Two failure modes decide the shape of this module:
//!
//! * **A lapsed `baseUrl`.** Google hands out download URLs that live for 60
//!   minutes ([`BASE_URL_WINDOW_MINUTES`]); past that they are dead and no retry
//!   revives them. The only recovery is a *new* session, so an expiry is not an
//!   error here — it is a state the poll reports, carrying the replacement
//!   session the client should switch to.
//! * **A re-polled session.** Importing the same pick twice must not duplicate
//!   anything, so notes dedupe on `(user_id, dedupe_key)` where the key is the
//!   picker's media item id. Each item is written in its own transaction, so a
//!   rotation mid-import keeps whatever already landed and the retry skips it.
//!
//! A session can also be opened bound to a collection (`begin_pick` with
//! `Some(collection_id)`, from `POST /api/v1/collections/{id}/pick`); every
//! note the poll writes for that session is also filed into the collection.
//! The plain connector path (`POST /api/v1/connectors/photos/sessions`) is
//! `begin_pick` with `None` and behaves exactly as before.

use std::sync::Arc;

use crate::media;
use crate::thumbs;
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::Path;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{DateTime, Duration, Utc};
use sqlx::{Postgres, Transaction};
use strands_api_types::{PhotoPickResult, PhotoPickState, PhotoSession, PickedPhoto};
use strands_connector_photos::picker::BASE_URL_WINDOW_MINUTES;
use strands_connector_photos::{
    PhotosError, PickedItem, PickerApi, PickerSession, Thumbnail, caption, dedupe_key, note_body,
};
use strands_core::{Note, NoteKind, Source};
use uuid::Uuid;

use crate::app::AppState;
use crate::auth::CurrentUser;
use crate::connectors::ledger;
use crate::error::AppError;
use crate::ingest::{FALLBACK_TAG_NAME, TagIndex, load_tag_names, load_tag_summaries};
use crate::tagging::{ImageInput, TagItem, Tagger, assign_batches, clean_tag_name};

/// `connectors.kind` for this lane; also the `source` label stored in meta.
/// `pub(crate)` so the connector's status check reads the same row this lane
/// writes (T27).
pub(crate) const CONNECTOR_KIND: &str = "google_photos";

/// The `connector_items.connector` value this lane writes under (T33b).
///
/// Deliberately the trait manifest id (`"photos"`), not [`CONNECTOR_KIND`]:
/// slice 3's generic `preview`/`import` HTTP path will key the ledger off
/// `Connector::manifest().id`, so writing under any other string here would
/// make this import invisible to that future read.
const LEDGER_CONNECTOR: &str = "photos";
/// Appended to `notes.meta` so a note can be traced back to its pick.
const IMPORT_LABEL: &str = "google_photos_picker";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/connectors/photos/sessions", post(create_session))
        .route(
            "/api/v1/connectors/photos/sessions/{session_id}",
            get(poll_session),
        )
        // The bytes are stored, not referenced: this is the only way back to
        // them, and it obeys the same ownership rule as the note itself.
        .route("/api/v1/notes/{note_id}/thumbnail", get(note_thumbnail))
        .route(
            "/api/v1/notes/{note_id}/media",
            get(note_media)
                .post(upload_note_media)
                .layer(DefaultBodyLimit::max(25 * 1024 * 1024)),
        )
}

/// One session row, as the poll needs it.
#[derive(sqlx::FromRow)]
struct SessionRow {
    session_id: String,
    expires_at: DateTime<Utc>,
    state: String,
    notes_created: i32,
    notes_skipped: i32,
    created_at: DateTime<Utc>,
    /// The collection this pick was opened for, or `None` for the plain
    /// connector path.
    collection_id: Option<Uuid>,
}

/// `POST /api/v1/connectors/photos/sessions` — open a pick.
///
/// The caller gets back the URL to send the user to; the poll id is Google's
/// session id, which is the only handle the client ever holds.
pub async fn create_session(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<PhotoSession>, AppError> {
    Ok(Json(begin_pick(&state, user.id, None).await?))
}

/// Start (or resume) a pick, optionally bound to a collection: the plain
/// connector path calls this with `None`; `POST /api/v1/collections/{id}/pick`
/// calls it with `Some` so the poll files every note it writes into that
/// collection.
pub(crate) async fn begin_pick(
    state: &AppState,
    user_id: Uuid,
    collection_id: Option<Uuid>,
) -> Result<PhotoSession, AppError> {
    let token = access_token(state, user_id).await?;
    start_session(state, user_id, &token, collection_id).await
}

/// `GET /api/v1/connectors/photos/sessions/{session_id}` — where the pick
/// stands, and the import when it is ready.
///
/// Scoping is `session_id` + `user_id` in the same predicate and a missing row
/// is `404`, so another user's session is indistinguishable from one that never
/// existed. `403` would confirm the session is real.
pub async fn poll_session(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(session_id): Path<String>,
) -> Result<Json<PhotoPickResult>, AppError> {
    let row: SessionRow = sqlx::query_as(
        "SELECT session_id, expires_at, state, notes_created, notes_skipped, created_at, \
                collection_id \
           FROM photo_picker_sessions \
          WHERE session_id = $1 AND user_id = $2",
    )
    .bind(&session_id)
    .bind(user.id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or(AppError::NotFound)?;

    let created = row.notes_created.max(0) as usize;
    let skipped = row.notes_skipped.max(0) as usize;

    match row.state.as_str() {
        // Importing is a one-shot: the counts are the receipt, and the pick
        // cannot be re-read because the baseUrls died with it.
        "imported" => {
            return Ok(Json(PhotoPickResult {
                state: PhotoPickState::Imported,
                session: None,
                notes_created: 0,
                notes_skipped: created + skipped,
                tags: Vec::new(),
                items: Vec::new(),
            }));
        }
        // Already rotated once. Answering with *the same* successor keeps a
        // client that polls an expired session from minting a session per poll.
        "expired" => {
            let replacement =
                successor_or_new(&state, user.id, row.created_at, row.collection_id).await?;
            return Ok(Json(PhotoPickResult {
                state: PhotoPickState::Expired,
                session: Some(replacement),
                notes_created: 0,
                notes_skipped: created + skipped,
                tags: Vec::new(),
                items: Vec::new(),
            }));
        }
        _ => {}
    }

    let token = access_token(&state, user.id).await?;

    // The session itself has a lifetime of its own; a poll after it lapses can
    // never see items even if the user picked.
    if Utc::now() >= row.expires_at {
        return Ok(Json(
            expire_and_replace(
                &state,
                user.id,
                &row.session_id,
                row.created_at,
                created,
                skipped,
                row.collection_id,
            )
            .await?,
        ));
    }

    match state.photos.session_status(&token, &row.session_id).await {
        Ok(status) if !status.media_items_set => {
            return Ok(Json(PhotoPickResult {
                state: PhotoPickState::Pending,
                session: None,
                notes_created: 0,
                notes_skipped: 0,
                tags: Vec::new(),
                items: Vec::new(),
            }));
        }
        Ok(_) => {}
        // Google forgot the session (it is older than its retention), which no
        // retry fixes but a new session does.
        Err(PhotosError::Expired) => {
            return Ok(Json(
                expire_and_replace(
                    &state,
                    user.id,
                    &row.session_id,
                    row.created_at,
                    created,
                    skipped,
                    row.collection_id,
                )
                .await?,
            ));
        }
        Err(error) => return Err(picker_error(error, "polling the picker session")),
    }

    let items = match state.photos.list_items(&token, &row.session_id).await {
        Ok(items) => items,
        Err(PhotosError::Expired) => {
            return Ok(Json(
                expire_and_replace(
                    &state,
                    user.id,
                    &row.session_id,
                    row.created_at,
                    created,
                    skipped,
                    row.collection_id,
                )
                .await?,
            ));
        }
        Err(error) => return Err(picker_error(error, "listing the picked items")),
    };

    if items.is_empty() {
        mark(&state.pool, &row.session_id, user.id, "imported", 0, 0).await?;
        return Ok(Json(PhotoPickResult {
            state: PhotoPickState::Empty,
            session: None,
            notes_created: 0,
            notes_skipped: 0,
            tags: Vec::new(),
            items: Vec::new(),
        }));
    }

    match import_items(&state, user.id, &token, &items, row.collection_id).await? {
        Import::Written {
            created,
            skipped,
            tags,
            picked,
        } => {
            mark(
                &state.pool,
                &row.session_id,
                user.id,
                "imported",
                created,
                skipped,
            )
            .await?;
            Ok(Json(PhotoPickResult {
                state: PhotoPickState::Imported,
                session: None,
                notes_created: created,
                notes_skipped: skipped,
                tags: load_tag_summaries(&state.pool, user.id, &tags).await?,
                items: picked,
            }))
        }
        // Whatever landed before the download window closed stays; the retry
        // under the new session skips it by media item id.
        Import::Expired { created, skipped } => Ok(Json(
            expire_and_replace(
                &state,
                user.id,
                &row.session_id,
                row.created_at,
                created,
                skipped,
                row.collection_id,
            )
            .await?,
        )),
    }
}

/// How one import run ended.
enum Import {
    Written {
        created: usize,
        skipped: usize,
        tags: Vec<Uuid>,
        /// One entry per photo that resolved to a note, in pick order.
        picked: Vec<PickedPhoto>,
    },
    Expired {
        created: usize,
        skipped: usize,
    },
}

/// Download each picked item's preview and file it as a note.
///
/// One transaction per item rather than one for the run: a `baseUrl` that lapses
/// halfway must leave the earlier notes committed, or the user loses the part of
/// the pick that did work.
async fn import_items(
    state: &AppState,
    user_id: Uuid,
    token: &str,
    items: &[PickedItem],
    collection_id: Option<Uuid>,
) -> Result<Import, AppError> {
    let category_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM categories WHERE user_id = $1 ORDER BY position, name LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(&state.pool)
    .await?;

    // The baseUrls were issued by the list call just now, so the window opens
    // here: checking the clock before each download turns "Google says 403" into
    // "we knew this would fail, rotate instead".
    let download_until = Utc::now() + Duration::minutes(BASE_URL_WINDOW_MINUTES);

    let mut created = 0usize;
    let mut skipped = 0usize;
    let mut tag_ids: Vec<Uuid> = Vec::new();
    let mut picked: Vec<PickedPhoto> = Vec::new();
    // New tags created by this pick; each item commits in its own transaction so
    // the budget counter is carried across items explicitly.
    let mut created_tags = 0usize;
    let mut originals: Vec<(Uuid, String)> = Vec::new();

    for item in items {
        if Utc::now() >= download_until {
            return Ok(Import::Expired { created, skipped });
        }

        // A re-poll must not re-download, nor mint a tag for, what is already filed.
        let already: Option<(Uuid, Uuid)> =
            sqlx::query_as("SELECT id, tag_id FROM notes WHERE user_id = $1 AND dedupe_key = $2")
                .bind(user_id)
                .bind(dedupe_key(item))
                .fetch_optional(&state.pool)
                .await?;
        if let Some((note_id, tag_id)) = already {
            skipped += 1;
            picked.push(PickedPhoto {
                note_id,
                title: Note::new(note_body(item), Source::GooglePhotos)?.title(),
                tag_id,
                created: false,
            });
            continue;
        }

        let thumbnail = match state.photos.thumbnail(token, &item.base_url).await {
            Ok(thumbnail) => thumbnail,
            Err(PhotosError::Expired) => return Ok(Import::Expired { created, skipped }),
            // A video still has a baseUrl but no still image at the preview
            // size; skipping it keeps one odd item from failing the pick.
            Err(PhotosError::ThumbnailTooLarge) => {
                eprintln!(
                    "strands: skipping picked item {}: the preview exceeds the size cap",
                    item.id
                );
                skipped += 1;
                continue;
            }
            Err(error) => return Err(picker_error(error, "downloading a photo preview")),
        };

        // Tag only the photo's content: the caption text when it has one, the
        // preview bytes through vision otherwise. Provenance lines in the note
        // body (`Google Photos · …`, `Photo, …`) never reach the tagger.
        let existing = load_tag_names(&state.pool, user_id).await?;
        let name = classify_photo(state.tagger.as_ref(), &existing, item, &thumbnail).await;

        let mut tx = state.pool.begin().await?;
        let mut index = TagIndex::load_optional(&mut tx, user_id, category_id).await?;
        index.set_created(created_tags);
        let tag_id = index.resolve(&mut tx, user_id, &name).await?;
        let tags_after = index.created();
        let note = Note::new(note_body(item), Source::GooglePhotos)?;
        let title = note.title();
        match write_item(
            &mut tx,
            user_id,
            tag_id,
            item,
            &note,
            &thumbnail,
            collection_id,
        )
        .await?
        {
            Some(note_id) => {
                tx.commit().await?;
                created_tags = tags_after;
                created += 1;
                if !tag_ids.contains(&tag_id) {
                    tag_ids.push(tag_id);
                }
                originals.push((note_id, item.base_url.clone()));
                picked.push(PickedPhoto {
                    note_id,
                    title,
                    tag_id,
                    created: true,
                });
            }
            // The conflict says the note exists: roll the transaction back so
            // any tag row resolved here is discarded, then report the existing
            // note so the client still shows it.
            None => {
                tx.rollback().await?;
                skipped += 1;
                let existing: Option<(Uuid, Uuid)> = sqlx::query_as(
                    "SELECT id, tag_id FROM notes WHERE user_id = $1 AND dedupe_key = $2",
                )
                .bind(user_id)
                .bind(dedupe_key(item))
                .fetch_optional(&state.pool)
                .await?;
                if let Some((note_id, existing_tag_id)) = existing {
                    if !tag_ids.contains(&existing_tag_id) {
                        tag_ids.push(existing_tag_id);
                    }
                    picked.push(PickedPhoto {
                        note_id,
                        title,
                        tag_id: existing_tag_id,
                        created: false,
                    });
                }
                continue;
            }
        }

        // The original is fetched once the note's own transaction commits.
        for (note_id, base_url) in originals.drain(..) {
            store_original(state, user_id, note_id, token, &base_url).await;
        }
    }

    Ok(Import::Written {
        created,
        skipped,
        tags: tag_ids,
        picked,
    })
}

/// The content tag name for one picked photo: the caption's text tag, or a
/// vision tag from the preview bytes when there is no caption. A tagger failure
/// falls back to `Inbox` so the import still lands the note.
async fn classify_photo(
    tagger: &dyn Tagger,
    existing: &[String],
    item: &PickedItem,
    thumbnail: &Thumbnail,
) -> String {
    if let Some(caption) = caption(item) {
        let items = [TagItem {
            body: caption.to_owned(),
        }];
        return match assign_batches(tagger, existing, &items).await {
            Ok(mut names) => names.pop().unwrap_or_else(|| FALLBACK_TAG_NAME.to_owned()),
            Err(_) => FALLBACK_TAG_NAME.to_owned(),
        };
    }

    match tagger
        .assign_image(
            existing,
            ImageInput {
                content_type: &thumbnail.content_type,
                bytes: &thumbnail.bytes,
            },
        )
        .await
    {
        Ok(raw) => clean_tag_name(&raw).unwrap_or_else(|| FALLBACK_TAG_NAME.to_owned()),
        Err(_) => FALLBACK_TAG_NAME.to_owned(),
    }
}

/// Store a picked photo's original bytes, keeping the preview if that fails.
async fn store_original(
    state: &AppState,
    user_id: Uuid,
    note_id: Uuid,
    token: &str,
    base_url: &str,
) {
    match state.photos.original(token, base_url).await {
        Ok(original) => {
            let stored = media::put(
                &state.pool,
                note_id,
                user_id,
                &original.content_type,
                &original.bytes,
                0,
                0,
            )
            .await;
            if let Err(error) = stored {
                eprintln!("strands: could not store the original for {note_id}: {error:?}");
            }
        }
        Err(PhotosError::MediaTooLarge) => {
            eprintln!("strands: skipped the original for {note_id}: it exceeds the size cap")
        }
        Err(error) => eprintln!("strands: skipped the original for {note_id}: {error}"),
    }
}

/// Insert one photo note, its thread and its preview; `None` when the item was
/// already imported (the conflict is the idempotency, not a code path).
async fn write_item(
    conn: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    tag_id: Uuid,
    item: &PickedItem,
    note: &Note,
    thumbnail: &Thumbnail,
    collection_id: Option<Uuid>,
) -> Result<Option<Uuid>, AppError> {
    // A pick can predate its download, so the note is anchored to when the photo
    // was taken; without a capture time the import moment is the honest one.
    let occurred_at = item.create_time.unwrap_or_else(Utc::now);

    let meta = serde_json::json!({
        "captured_at": item.create_time,
        "mime_type": item.mime_type,
        "width": item.width,
        "height": item.height,
        "google_media_item_id": item.id,
        "import": IMPORT_LABEL,
    });

    let note_id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO notes \
            (id, user_id, tag_id, kind, body, occurred_at, source, external_id, dedupe_key, meta) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10::jsonb) \
         ON CONFLICT (user_id, dedupe_key) DO NOTHING \
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(tag_id)
    .bind(NoteKind::Photo)
    .bind(note.body())
    .bind(occurred_at)
    .bind(Source::GooglePhotos)
    .bind(&item.id)
    .bind(dedupe_key(item))
    .bind(meta.to_string())
    .fetch_optional(&mut **conn)
    .await?;

    let Some(note_id) = note_id else {
        return Ok(None);
    };

    let thread_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO threads (id, user_id, tag_id, title, source_count, updated_at) \
         VALUES ($1, $2, $3, $4, 1, $5)",
    )
    .bind(thread_id)
    .bind(user_id)
    .bind(tag_id)
    .bind(note.title())
    .bind(occurred_at)
    .execute(&mut **conn)
    .await?;

    sqlx::query("UPDATE notes SET thread_id = $1 WHERE id = $2 AND user_id = $3")
        .bind(thread_id)
        .bind(note_id)
        .bind(user_id)
        .execute(&mut **conn)
        .await?;

    sqlx::query(
        "INSERT INTO note_thumbnails (note_id, user_id, content_type, bytes, width, height) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(note_id)
    .bind(user_id)
    .bind(&thumbnail.content_type)
    .bind(&thumbnail.bytes)
    .bind(to_i32(item.width))
    .bind(to_i32(item.height))
    .execute(&mut **conn)
    .await?;

    // Collections are opt in per pick (`begin_pick`'s `collection_id`): a plain
    // connector pick never touches `collection_items` at all.
    if let Some(collection_id) = collection_id {
        sqlx::query(
            "INSERT INTO collection_items (collection_id, user_id, note_id, is_screenshot) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (collection_id, note_id) DO NOTHING",
        )
        .bind(collection_id)
        .bind(user_id)
        .bind(note_id)
        .bind(classify(&item.mime_type, None, None, None))
        .execute(&mut **conn)
        .await?;
    }

    // Same transaction as the note/thread/thumbnail above (T33b): a crash
    // here rolls the whole pick item back, never leaving a strand with no
    // ledger row or the reverse.
    ledger::record_import(
        conn,
        user_id,
        LEDGER_CONNECTOR,
        &dedupe_key(item),
        &ledger::source_hash(&thumbnail.bytes),
        Some(thread_id),
    )
    .await?;

    Ok(Some(note_id))
}

/// Pure screenshot heuristic for a picked item.
///
/// `true` for an image whose filename reads as a screenshot (`Screenshot`,
/// `Screenshot_`, or `screen-shot`, case-insensitively), or for a PNG with no
/// camera make/model at all — which is what a device's own screen capture
/// looks like once any EXIF has been stripped. Videos, and photos a camera
/// actually reported taking, are never screenshots.
///
/// The Picker API gives the server neither a filename nor camera EXIF today,
/// so every call site passes `None`/`None`/`None`; the parameters stay on the
/// signature so the rule is fully testable on its own.
pub(crate) fn classify(
    mime: &str,
    filename: Option<&str>,
    camera_make: Option<&str>,
    camera_model: Option<&str>,
) -> bool {
    if !mime.starts_with("image/") {
        return false;
    }

    let named_like_a_screenshot = filename.is_some_and(|name| {
        let lower = name.to_ascii_lowercase();
        lower.starts_with("screenshot") || lower.starts_with("screen-shot")
    });
    if named_like_a_screenshot {
        return true;
    }

    camera_make.is_none() && camera_model.is_none() && mime == "image/png"
}

/// `GET /api/v1/notes/{note_id}/thumbnail` — the stored preview bytes.
pub async fn note_thumbnail(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(note_id): Path<Uuid>,
) -> Result<Response, AppError> {
    let stored: Option<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT t.content_type, t.bytes \
           FROM note_thumbnails t \
           JOIN notes n ON n.id = t.note_id \
          WHERE t.note_id = $1 AND t.user_id = $2 AND n.user_id = $2",
    )
    .bind(note_id)
    .bind(user.id)
    .fetch_optional(&state.pool)
    .await?;

    if let Some((content_type, bytes)) = stored {
        return Ok(preview_response(content_type, bytes, 86400));
    }

    let kind: Option<(String,)> =
        sqlx::query_as("SELECT kind::text FROM notes WHERE id = $1 AND user_id = $2")
            .bind(note_id)
            .bind(user.id)
            .fetch_optional(&state.pool)
            .await?;
    let kind = kind.ok_or(AppError::NotFound)?.0;

    let original = media::get(&state.pool, note_id, user.id).await?;
    let persist = original.is_some();
    let (content_type, input) = original.unwrap_or_default();
    let hint = kind;
    let preview = tokio::task::spawn_blocking(move || thumbs::render(&content_type, &input, &hint))
        .await
        .map_err(|err| AppError::Unavailable(format!("preview render failed: {err}")))?;

    if persist {
        sqlx::query(
            "INSERT INTO note_thumbnails (note_id, user_id, content_type, bytes, width, height) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (note_id) DO UPDATE SET content_type = EXCLUDED.content_type, \
             bytes = EXCLUDED.bytes, width = EXCLUDED.width, height = EXCLUDED.height",
        )
        .bind(note_id)
        .bind(user.id)
        .bind(&preview.content_type)
        .bind(&preview.bytes)
        .bind(preview.width)
        .bind(preview.height)
        .execute(&state.pool)
        .await?;
    }

    // The tile is a stand-in until real bytes arrive, so it must not be cached for long.
    let max_age = if persist { 86400 } else { 60 };
    Ok(preview_response(
        preview.content_type,
        preview.bytes,
        max_age,
    ))
}

/// `GET /api/v1/notes/{note_id}/media` — the stored bytes, or the preview when the
/// note carries none, so the viewer never opens on a broken image.
pub async fn note_media(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(note_id): Path<Uuid>,
) -> Result<Response, AppError> {
    match media::get(&state.pool, note_id, user.id).await? {
        Some((content_type, bytes)) => Ok(preview_response(content_type, bytes, 86400)),
        None => note_thumbnail(State(state), user, Path(note_id)).await,
    }
}

/// Answers a thumbnail with its type and a private cache window.
fn preview_response(content_type: String, bytes: Vec<u8>, max_age: u32) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, format!("private, max-age={max_age}")),
        ],
        bytes,
    )
        .into_response()
}

/// Stores a note's uploaded media and writes the preview rendered from it.
async fn upload_note_media(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(note_id): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let owned: Option<(i32,)> =
        sqlx::query_as("SELECT 1 FROM notes WHERE id = $1 AND user_id = $2")
            .bind(note_id)
            .bind(user.id)
            .fetch_optional(&state.pool)
            .await?;
    if owned.is_none() {
        return Err(AppError::NotFound);
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| sniff_content_type(body.as_ref()).to_owned());

    media::put(
        &state.pool,
        note_id,
        user.id,
        &content_type,
        body.as_ref(),
        0,
        0,
    )
    .await?;

    let raw = body.to_vec();
    let preview = tokio::task::spawn_blocking(move || thumbs::render(&content_type, &raw, ""))
        .await
        .map_err(|err| AppError::Unavailable(format!("preview render failed: {err}")))?;

    sqlx::query(
        "INSERT INTO note_thumbnails (note_id, user_id, content_type, bytes, width, height) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (note_id) DO UPDATE SET content_type = EXCLUDED.content_type, \
         bytes = EXCLUDED.bytes, width = EXCLUDED.width, height = EXCLUDED.height",
    )
    .bind(note_id)
    .bind(user.id)
    .bind(&preview.content_type)
    .bind(&preview.bytes)
    .bind(preview.width)
    .bind(preview.height)
    .execute(&state.pool)
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "width": preview.width, "height": preview.height })),
    ))
}

/// Names a media type from magic bytes when the client sends no Content-Type.
fn sniff_content_type(bytes: &[u8]) -> &'static str {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'%', b'P', b'D', b'F', ..] => "application/pdf",
        [b'R', b'I', b'F', b'F', ..] if bytes.get(8..12) == Some(&b"WEBP"[..]) => "image/webp",
        [b'R', b'I', b'F', b'F', ..] if bytes.get(8..12) == Some(&b"WAVE"[..]) => "audio/wav",
        [b'I', b'D', b'3', ..] => "audio/mpeg",
        [0xFF, 0xFB, ..] => "audio/mpeg",
        _ if bytes.get(4..8) == Some(&b"ftyp"[..]) => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// Record how a session ended, so a later poll does not re-run the import.
async fn mark(
    pool: &sqlx::PgPool,
    session_id: &str,
    user_id: Uuid,
    state: &str,
    created: usize,
    skipped: usize,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE photo_picker_sessions \
            SET state = $3, notes_created = $4, notes_skipped = $5 \
          WHERE session_id = $1 AND user_id = $2",
    )
    .bind(session_id)
    .bind(user_id)
    .bind(state)
    .bind(created as i32)
    .bind(skipped as i32)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark `session_id` expired and hand back the session to use instead.
async fn expire_and_replace(
    state: &AppState,
    user_id: Uuid,
    session_id: &str,
    created_at: DateTime<Utc>,
    created: usize,
    skipped: usize,
    collection_id: Option<Uuid>,
) -> Result<PhotoPickResult, AppError> {
    mark(
        &state.pool,
        session_id,
        user_id,
        "expired",
        created,
        skipped,
    )
    .await?;
    let replacement = successor_or_new(state, user_id, created_at, collection_id).await?;
    Ok(PhotoPickResult {
        state: PhotoPickState::Expired,
        session: Some(replacement),
        // What this run managed before the URLs died; the replacement session
        // imports the rest, and its already-noted items are skipped.
        notes_created: created,
        notes_skipped: skipped,
        tags: Vec::new(),
        // A lapsed import's receipt is the counts: the list arrives with the
        // replacement session, which re-lists the items Google still holds.
        items: Vec::new(),
    })
}

/// The newest still-usable session opened after `after` for the same
/// collection binding, or a brand new one.
///
/// Reusing the successor is what makes an expired session's poll idempotent: a
/// client that retries gets the same replacement instead of another session.
/// Matching on `collection_id` keeps a collection-bound pick from ever being
/// handed an unrelated unbound session (or vice versa) as its rotation.
async fn successor_or_new(
    state: &AppState,
    user_id: Uuid,
    after: DateTime<Utc>,
    collection_id: Option<Uuid>,
) -> Result<PhotoSession, AppError> {
    let successor: Option<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT session_id, picker_uri, expires_at \
           FROM photo_picker_sessions \
          WHERE user_id = $1 AND state = 'pending' AND created_at > $2 \
            AND expires_at > now() \
            AND collection_id IS NOT DISTINCT FROM $3 \
          ORDER BY created_at DESC \
          LIMIT 1",
    )
    .bind(user_id)
    .bind(after)
    .bind(collection_id)
    .fetch_optional(&state.pool)
    .await?;

    if let Some((session_id, picker_uri, expires_at)) = successor {
        return Ok(PhotoSession {
            session_id,
            picker_uri,
            expires_at,
            collection_id,
        });
    }

    let token = access_token(state, user_id).await?;
    start_session(state, user_id, &token, collection_id).await
}

/// Ask Google for a session and remember it.
async fn start_session(
    state: &AppState,
    user_id: Uuid,
    token: &str,
    collection_id: Option<Uuid>,
) -> Result<PhotoSession, AppError> {
    let PickerSession {
        id,
        picker_uri,
        expires_at,
    } = state
        .photos
        .create_session(token)
        .await
        .map_err(|error| picker_error(error, "starting a picker session"))?;

    // Anything still `pending` past its own window was abandoned: retire it.
    sqlx::query(
        "UPDATE photo_picker_sessions SET state = 'expired' \
          WHERE user_id = $1 AND state = 'pending' AND expires_at <= now()",
    )
    .bind(user_id)
    .execute(&state.pool)
    .await?;

    sqlx::query(
        "INSERT INTO photo_picker_sessions \
            (id, user_id, session_id, picker_uri, expires_at, collection_id) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (user_id, session_id) DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(&id)
    .bind(&picker_uri)
    .bind(expires_at)
    .bind(collection_id)
    .execute(&state.pool)
    .await?;

    Ok(PhotoSession {
        session_id: id,
        picker_uri,
        expires_at,
        collection_id,
    })
}

/// The caller's stored Google Photos access token, or the reason there is none.
///
/// Every pick path reads its token here, so the one place that knows a token
/// can expire is also the one place that refreshes it (ticket B3).
async fn access_token(state: &AppState, user_id: Uuid) -> Result<String, AppError> {
    super::connectors::photos_access_token(state, user_id).await
}

/// Map a picker failure onto the answer the client can act on.
///
/// A refused token and an oversized preview are both the caller's problem to
/// resolve (reconnect, pick a different item), so they are `400` with a message
/// rather than a `500` that hides the cause. Transport failures stay ours.
fn picker_error(error: PhotosError, what: &str) -> AppError {
    match error {
        PhotosError::Refused(reason) => AppError::BadRequest(format!(
            "Google rejected the stored access token ({reason}); reconnect Google Photos"
        )),
        PhotosError::Expired => {
            AppError::BadRequest("the picker session has lapsed; start a new one".to_owned())
        }
        PhotosError::ThumbnailTooLarge => {
            AppError::BadRequest("the photo preview is larger than the size cap".to_owned())
        }
        PhotosError::MediaTooLarge => {
            AppError::BadRequest("the photo is larger than the size cap".to_owned())
        }
        PhotosError::Transport(reason) => AppError::internal(
            "google photos",
            sqlx::Error::Protocol(format!("{what}: {reason}")),
        ),
    }
}

/// Google's dimensions are `i64`; the column is `INTEGER`. Nothing real is
/// anywhere near the boundary, so clamp instead of wrapping.
fn to_i32(value: i64) -> i32 {
    value.clamp(0, i32::MAX as i64) as i32
}

/// Picker state kept next to the pool by [`AppState`].
pub type PickerHandle = Arc<dyn PickerApi>;

#[cfg(test)]
mod classify_tests {
    use super::classify;

    /// One row: (label, mime, filename, camera_make, camera_model, expected).
    type Case<'a> = (
        &'a str,
        &'a str,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
        bool,
    );

    /// Table-driven: each row is (label, mime, filename, camera_make,
    /// camera_model, expected).
    #[test]
    fn screenshot_classification_cases() {
        let cases: &[Case] = &[
            (
                "Screenshot-prefixed png, no camera",
                "image/png",
                Some("Screenshot_2024-06-02.png"),
                None,
                None,
                true,
            ),
            (
                "Screenshot-prefixed jpeg with camera still counts by name",
                "image/jpeg",
                Some("Screenshot 2024-06-02 at 10.00.00.jpeg"),
                Some("Apple"),
                Some("iPhone 15"),
                true,
            ),
            (
                "screen-shot variant, lowercase",
                "image/jpeg",
                Some("screen-shot-01.jpg"),
                None,
                None,
                true,
            ),
            (
                "cameraless png with an ordinary name is still a screenshot",
                "image/png",
                Some("IMG_0042.png"),
                None,
                None,
                true,
            ),
            (
                "cameraless jpeg is not a screenshot",
                "image/jpeg",
                Some("IMG_0042.jpg"),
                None,
                None,
                false,
            ),
            (
                "png with full camera metadata is a real photo",
                "image/png",
                Some("IMG_0042.png"),
                Some("Apple"),
                Some("iPhone 15"),
                false,
            ),
            (
                "png with only make set is still a real photo",
                "image/png",
                None,
                Some("Apple"),
                None,
                false,
            ),
            (
                "video is never a screenshot, whatever its name",
                "video/mp4",
                Some("Screenshot_2024.mp4"),
                None,
                None,
                false,
            ),
            (
                "no filename at all, cameraless png, still a screenshot",
                "image/png",
                None,
                None,
                None,
                true,
            ),
        ];

        for (label, mime, filename, camera_make, camera_model, expected) in cases {
            assert_eq!(
                classify(mime, *filename, *camera_make, *camera_model),
                *expected,
                "case failed: {label}"
            );
        }
    }
}
