//! Collections routes: user-made photo albums (see
//! `migrations/0016_collections.sql` for why they have to be ours, and
//! `store.rs` for the queries behind them). Every route is owner-scoped
//! through [`CurrentUser`]; a foreign or unknown collection id is always
//! [`AppError::NotFound`], never a 403 that would confirm it exists.

pub mod store;

use axum::Json;
use axum::Router;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use serde::Deserialize;
use strands_api_types::{CollectionItem, CollectionSummary, CreateCollection, PhotoSession, RenameCollection};
use uuid::Uuid;

use crate::app::AppState;
use crate::auth::CurrentUser;
use crate::error::AppError;
use crate::photos::begin_pick;
use store::ItemFilter;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/collections",
            get(list_collections).post(create_collection),
        )
        .route(
            "/api/v1/collections/{id}",
            patch(rename_collection).delete(delete_collection),
        )
        .route("/api/v1/collections/{id}/items", get(list_items))
        .route(
            "/api/v1/collections/{id}/items/{note_id}",
            patch(set_starred),
        )
        .route("/api/v1/collections/{id}/pick", post(pick))
}

/// `GET /api/v1/collections` — every album the caller owns, newest first.
pub async fn list_collections(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<Vec<CollectionSummary>>, AppError> {
    Ok(Json(store::list_summaries(&state.pool, user.id).await?))
}

/// `POST /api/v1/collections` — create an (empty) album.
pub async fn create_collection(
    State(state): State<AppState>,
    user: CurrentUser,
    body: Result<Json<CreateCollection>, JsonRejection>,
) -> Result<Json<CollectionSummary>, AppError> {
    let Json(request) =
        body.map_err(|_| AppError::BadRequest("invalid collection body".into()))?;
    let name = request.name.trim();
    if name.is_empty() {
        return Err(AppError::BadRequest(
            "collection name cannot be empty".into(),
        ));
    }

    Ok(Json(store::create(&state.pool, user.id, name).await?))
}

/// `PATCH /api/v1/collections/{id}` — rename, if and only if it is the
/// caller's.
pub async fn rename_collection(
    State(state): State<AppState>,
    user: CurrentUser,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RenameCollection>, JsonRejection>,
) -> Result<Json<CollectionSummary>, AppError> {
    let Path(collection_id) =
        path.map_err(|_| AppError::BadRequest("invalid collection id".into()))?;
    let Json(request) =
        body.map_err(|_| AppError::BadRequest("invalid collection body".into()))?;
    let name = request.name.trim();
    if name.is_empty() {
        return Err(AppError::BadRequest(
            "collection name cannot be empty".into(),
        ));
    }

    store::rename(&state.pool, user.id, collection_id, name)
        .await?
        .map(Json)
        .ok_or(AppError::NotFound)
}

/// `DELETE /api/v1/collections/{id}` — drop the album; its member notes stay
/// alive, only the links go.
pub async fn delete_collection(
    State(state): State<AppState>,
    user: CurrentUser,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<StatusCode, AppError> {
    let Path(collection_id) =
        path.map_err(|_| AppError::BadRequest("invalid collection id".into()))?;

    if !store::delete(&state.pool, user.id, collection_id).await? {
        return Err(AppError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Which items `GET /api/v1/collections/{id}/items` returns.
#[derive(Debug, Deserialize)]
pub struct ItemsQuery {
    filter: Option<String>,
}

/// `GET /api/v1/collections/{id}/items?filter=screenshots|starred` — members,
/// newest first.
pub async fn list_items(
    State(state): State<AppState>,
    user: CurrentUser,
    path: Result<Path<Uuid>, PathRejection>,
    Query(query): Query<ItemsQuery>,
) -> Result<Json<Vec<CollectionItem>>, AppError> {
    let Path(collection_id) =
        path.map_err(|_| AppError::BadRequest("invalid collection id".into()))?;

    let filter = match query.filter.as_deref() {
        None => ItemFilter::All,
        Some("screenshots") => ItemFilter::Screenshots,
        Some("starred") => ItemFilter::Starred,
        Some(_) => return Err(AppError::BadRequest("unknown filter".into())),
    };

    store::list_items(&state.pool, user.id, collection_id, filter)
        .await?
        .map(Json)
        .ok_or(AppError::NotFound)
}

/// Body of `PATCH /api/v1/collections/{id}/items/{note_id}`.
#[derive(Debug, Deserialize)]
pub struct SetStarred {
    starred: bool,
}

/// `PATCH /api/v1/collections/{id}/items/{note_id}` — toggle one member's
/// star.
pub async fn set_starred(
    State(state): State<AppState>,
    user: CurrentUser,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
    body: Result<Json<SetStarred>, JsonRejection>,
) -> Result<Json<CollectionItem>, AppError> {
    let Path((collection_id, note_id)) =
        path.map_err(|_| AppError::BadRequest("invalid collection or note id".into()))?;
    let Json(request) = body.map_err(|_| AppError::BadRequest("invalid body".into()))?;

    store::set_starred(
        &state.pool,
        user.id,
        collection_id,
        note_id,
        request.starred,
    )
    .await?
    .map(Json)
    .ok_or(AppError::NotFound)
}

/// `POST /api/v1/collections/{id}/pick` — open a Google Photos picker session
/// bound to this collection; the poll in `crate::photos` files every note it
/// writes into `collection_id`.
pub async fn pick(
    State(state): State<AppState>,
    user: CurrentUser,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<PhotoSession>, AppError> {
    let Path(collection_id) =
        path.map_err(|_| AppError::BadRequest("invalid collection id".into()))?;

    if !store::owned_by(&state.pool, user.id, collection_id).await? {
        return Err(AppError::NotFound);
    }

    Ok(Json(
        begin_pick(&state, user.id, Some(collection_id)).await?,
    ))
}
