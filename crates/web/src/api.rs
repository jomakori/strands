//! Typed HTTP client over the T4 API surface (architecture §6: the wire
//! types arrive with the client, then get mapped into `data`'s view types
//! at the call site — the DTOs here stay the wire shape, nothing more).
//!
//! One function per endpoint, each a bare GET decoded straight into the
//! shared `strands-api-types` DTO. Same-origin `fetch` sends the session
//! cookie automatically, so there is no credentials wiring to do here.

// The API-backed screens land one at a time, so some client functions have no
// caller in the bundle yet; that is expected rather than dead weight.
#![allow(dead_code)]

use gloo_net::http::{Request, RequestBuilder};
use serde::Serialize;
use serde::de::DeserializeOwned;
use strands_api_types::{
    CategorySummary, CollectionItem, CollectionSummary, ConnectorHistory, ConnectorImportRequest,
    ConnectorImportResult, ConnectorPreview, ConnectorSummary, CreateCollection,
    EditSummaryRequest, GenerateSummaryRequest, ImportJob, ImportJobAccepted, JudgeLinksResponse,
    LinkSummary, NewTag, NewThread, PhotoPickResult, PhotoSession, PlaceDetail, Profile,
    SearchResult, SummaryHistory, SummaryVersion, TagDetail, TagSummary, ThreadDetail,
    ThreadSummary, WhatsAppAddChat, WhatsAppAllowlist, WhatsAppBackfillRetry, WhatsAppImportReport,
    WhatsAppMembers, WhatsAppMembersRequest, WhatsAppPairRequest, WhatsAppStatus,
};
use uuid::Uuid;

use crate::session;

/// Failure modes a caller must handle: the request/parse itself failed, or
/// the server answered but rejected it.
#[derive(Debug)]
pub enum ApiError {
    /// `fetch` failed, or the body was not valid JSON for the target type.
    Network(gloo_net::Error),
    /// The server answered with a non-2xx status and no readable reason.
    Status(u16),
    /// The server answered with a non-2xx status and its own reason, which a
    /// form shows verbatim rather than restating as a number.
    Rejected(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network(error) => write!(f, "network error: {error}"),
            Self::Status(status) => write!(f, "server returned {status}"),
            Self::Rejected(reason) => write!(f, "{reason}"),
        }
    }
}

impl From<gloo_net::Error> for ApiError {
    fn from(error: gloo_net::Error) -> Self {
        Self::Network(error)
    }
}

/// `GET /api/v1/me` — the signed-in user, or [`ApiError::Status`]`(401)`.
pub async fn me() -> Result<Profile, ApiError> {
    get_json("/api/v1/me").await
}

/// `POST /auth/logout` — drops the session cookie server-side.
pub async fn logout() -> Result<(), ApiError> {
    let response = Request::post("/auth/logout").send().await?;
    if !response.ok() {
        return Err(status_error(response.status()));
    }
    Ok(())
}

/// `GET /api/v1/tags` — every tag the caller owns.
pub async fn list_tags() -> Result<Vec<TagSummary>, ApiError> {
    get_json("/api/v1/tags").await
}

/// `GET /api/v1/tags/{id}` — a foreign id answers [`ApiError::Status`]`(404)`.
pub async fn tag_detail(id: Uuid) -> Result<TagDetail, ApiError> {
    get_json(&format!("/api/v1/tags/{id}")).await
}

/// `GET /api/v1/tags/{id}/threads` — threads under one tag.
pub async fn list_threads(tag_id: Uuid) -> Result<Vec<ThreadSummary>, ApiError> {
    get_json(&format!("/api/v1/tags/{tag_id}/threads")).await
}

/// `GET /api/v1/threads/{id}`.
pub async fn thread_detail(id: Uuid) -> Result<ThreadDetail, ApiError> {
    get_json(&format!("/api/v1/threads/{id}")).await
}

/// `GET /api/v1/places/{id}` — one place and the strands that mention it.
pub async fn place_detail(id: Uuid) -> Result<PlaceDetail, ApiError> {
    get_json(&format!("/api/v1/places/{id}")).await
}

/// `POST /api/v1/threads/{id}/archive` — the thread leaves its tag's list. Success is a
/// `204` with no body, so there is nothing to decode and only the status to check.
pub async fn archive_thread(id: Uuid) -> Result<(), ApiError> {
    let response = Request::post(&format!("/api/v1/threads/{id}/archive"))
        .send()
        .await?;
    if response.ok() {
        return Ok(());
    }
    Err(status_error(response.status()))
}

/// `GET /api/v1/connectors` — every registered connector's settings row.
pub async fn list_connectors() -> Result<Vec<ConnectorSummary>, ApiError> {
    get_json("/api/v1/connectors").await
}

/// `GET /api/v1/connectors/{id}/preview` — everything this connector can
/// currently see, each item flagged with whether an earlier import already
/// landed it (T32/T33c).
pub async fn connector_preview(id: &str) -> Result<ConnectorPreview, ApiError> {
    get_json(&format!("/api/v1/connectors/{id}/preview")).await
}

/// `POST /api/v1/connectors/{id}/import` — import exactly `item_keys`; the
/// server rejects an empty selection before this ever sends it (T32).
pub async fn connector_import(
    id: &str,
    item_keys: Vec<String>,
) -> Result<ConnectorImportResult, ApiError> {
    let body = ConnectorImportRequest { item_keys };
    post_json(&format!("/api/v1/connectors/{id}/import"), &body).await
}

/// `GET /api/v1/connectors/{id}/history` — this user's import runs, newest first.
pub async fn connector_history(id: &str) -> Result<ConnectorHistory, ApiError> {
    get_json(&format!("/api/v1/connectors/{id}/history")).await
}

/// `GET /api/v1/search?q=` — the caller's threads matching `query` by title or note
/// body, best match first. A blank `query` asks for the recent threads instead, which
/// is the same endpoint the sheet uses before anything has been typed.
pub async fn search(query: &str) -> Result<Vec<SearchResult>, ApiError> {
    send_json(Request::get("/api/v1/search").query([("q", query)])).await
}

/// `POST /api/v1/tags/{id}/summary` — generate a summary; `force: true` in the
/// request is the "regenerate" action, which always mints a new version.
pub async fn generate_summary(
    tag_id: Uuid,
    request: &GenerateSummaryRequest,
) -> Result<SummaryVersion, ApiError> {
    post_json(&format!("/api/v1/tags/{tag_id}/summary"), request).await
}

/// `GET /api/v1/tags/{id}/summary/history` — every version, newest first, plus
/// the version in force.
pub async fn summary_history(tag_id: Uuid) -> Result<SummaryHistory, ApiError> {
    get_json(&format!("/api/v1/tags/{tag_id}/summary/history")).await
}

/// `POST /api/v1/tags/{id}/summary/{version}/approve` — commit a proposal. The
/// answer is the tag's fresh review state, so one call updates the whole card.
pub async fn approve_summary(tag_id: Uuid, summary_id: Uuid) -> Result<SummaryHistory, ApiError> {
    send_json(Request::post(&review_path(tag_id, summary_id, "approve"))).await
}

/// `POST /api/v1/tags/{id}/summary/{version}/discard` — drop a proposal without
/// applying it.
pub async fn discard_summary(tag_id: Uuid, summary_id: Uuid) -> Result<SummaryHistory, ApiError> {
    send_json(Request::post(&review_path(tag_id, summary_id, "discard"))).await
}

/// `POST /api/v1/tags/{id}/summary/{version}/edit` — record a rewrite as a new
/// `edited` version; the original proposal is left untouched.
pub async fn edit_summary(
    tag_id: Uuid,
    summary_id: Uuid,
    body: &str,
) -> Result<SummaryHistory, ApiError> {
    let request = EditSummaryRequest {
        body: body.to_owned(),
    };
    post_json(&review_path(tag_id, summary_id, "edit"), &request).await
}

/// The three review actions share a URL shape; only the last segment differs.
fn review_path(tag_id: Uuid, summary_id: Uuid, action: &str) -> String {
    format!("/api/v1/tags/{tag_id}/summary/{summary_id}/{action}")
}

/// `GET /api/v1/categories` — the caller's own categories, in seed order. Quick capture
/// needs a `category_id` before it can file a brand-new tag.
pub async fn list_categories() -> Result<Vec<CategorySummary>, ApiError> {
    get_json("/api/v1/categories").await
}

/// `POST /api/v1/tags` — create a tag under one of the caller's categories. A foreign or
/// unknown category answers [`ApiError::Status`]`(404)`.
pub async fn create_tag(name: &str, category_id: Uuid) -> Result<TagSummary, ApiError> {
    let body = NewTag {
        name: name.to_owned(),
        category_id,
    };
    post_json("/api/v1/tags", &body).await
}

/// `POST /api/v1/threads` — capture one note. `tag_id: None` files it in the caller's inbox;
/// a foreign tag id answers [`ApiError::Status`]`(404)`.
pub async fn create_thread(body: &str, tag_id: Option<Uuid>) -> Result<ThreadDetail, ApiError> {
    let body = NewThread {
        body: body.to_owned(),
        tag_id,
    };
    post_json("/api/v1/threads", &body).await
}

/// `DELETE /api/v1/account/data` — erase every note, tag, thread and summary the
/// caller owns. The account itself stays, so the caller is still signed in after.
pub async fn delete_my_data() -> Result<(), ApiError> {
    let response = Request::delete("/api/v1/account/data").send().await?;
    if !response.ok() {
        return Err(status_error(response.status()));
    }
    Ok(())
}

/// `GET /api/v1/links` — every judged tag pair, strongest first. The constellation
/// draws nodes and edges from this one payload.
pub async fn list_links() -> Result<Vec<LinkSummary>, ApiError> {
    get_json("/api/v1/links").await
}

/// `POST /api/v1/links/judge` — re-judge the current evidence and report what
/// changed. Nothing to compare is a success with `judged: 0`.
pub async fn judge_links() -> Result<JudgeLinksResponse, ApiError> {
    send_json(Request::post("/api/v1/links/judge")).await
}

/// Where the export download points. An anchor with `download` lets the browser
/// own the save dialog and send the session cookie, so there is no second code
/// path that could disagree with `GET /api/v1/account/export`.
pub const EXPORT_PATH: &str = "/api/v1/account/export";

/// Where the KML download points. Same trick as [`EXPORT_PATH`]: an anchor with
/// `download` keeps the session cookie and the server's own
/// `application/vnd.google-earth.kml+xml` type, and leaves the unresolved count
/// on the response header rather than inventing a second code path.
pub const KML_PATH: &str = "/api/v1/places/kml";

/// Where the live pairing QR is fetched from (T28). Rendered as an `<img>`: the
/// route answers `image/svg+xml` with `no-store`, so a changed payload is a new
/// URL (see [`whatsapp_qr_url`]) rather than a cached image that silently stops
/// working.
pub const WHATSAPP_QR_PATH: &str = "/api/v1/whatsapp/qr.svg";

/// Connector id used for WhatsApp job routes.
const WHATSAPP_CONNECTOR_ID: &str = "whatsapp";

/// `GET /api/v1/whatsapp` — link state, the phone's chat snapshot, the
/// allowlist and the unofficial-bridge disclosure.
pub async fn whatsapp_status() -> Result<WhatsAppStatus, ApiError> {
    get_json("/api/v1/whatsapp").await
}

/// `POST /api/v1/whatsapp/pair` — start a pairing attempt, or report the one
/// already running (the QR refreshes on its own while the user scans).
pub async fn whatsapp_pair() -> Result<WhatsAppStatus, ApiError> {
    post_no_body("/api/v1/whatsapp/pair").await
}

/// `POST /api/v1/whatsapp/pair` with a phone — ask for a code bound to that
/// number instead of the one the deploy configured; the existing QR (if any)
/// keeps running alongside it.
pub async fn whatsapp_pair_with_phone(phone: String) -> Result<WhatsAppStatus, ApiError> {
    post_json_reason(
        "/api/v1/whatsapp/pair",
        &WhatsAppPairRequest { phone: Some(phone) },
    )
    .await
}

/// `POST /api/v1/whatsapp/sync` — ask the phone for new messages, then import
/// the allowlisted ones. Keeps the server's own refusal sentence on failure.
pub async fn whatsapp_sync() -> Result<WhatsAppImportReport, ApiError> {
    post_no_body_reason("/api/v1/whatsapp/sync").await
}

/// `POST /api/v1/whatsapp/disconnect` — unlink the phone and purge the stored
/// session.
pub async fn whatsapp_disconnect() -> Result<WhatsAppStatus, ApiError> {
    post_no_body("/api/v1/whatsapp/disconnect").await
}

/// `POST /api/v1/whatsapp/chats` — create a chat the phone has not reported
/// yet, by number, allowlisting it in the same call. The answer is the whole
/// status payload so the picker can show the new row without a second read.
pub async fn whatsapp_add_chat(
    number: String,
    display_name: Option<String>,
) -> Result<WhatsAppStatus, ApiError> {
    let body = WhatsAppAddChat {
        number,
        display_name,
    };
    post_json_reason("/api/v1/whatsapp/chats", &body).await
}

/// `POST /api/v1/whatsapp/chats/members` — fetch one group's roster on demand;
/// the server serves its 24-hour cache when fresh and reports vendor failures
/// as a `state: "error"` roster instead of failing the request.
pub async fn whatsapp_chat_members(jid: String) -> Result<WhatsAppMembers, ApiError> {
    post_json_reason(
        "/api/v1/whatsapp/chats/members",
        &WhatsAppMembersRequest { jid },
    )
    .await
}

/// `PUT /api/v1/whatsapp/allowlist` — replace the whole list with `jids`:
/// anything absent stops being imported, and an unknown jid answers 400.
pub async fn whatsapp_set_allowlist(jids: Vec<String>) -> Result<WhatsAppStatus, ApiError> {
    put_json_reason("/api/v1/whatsapp/allowlist", &WhatsAppAllowlist { jids }).await
}

/// `POST /api/v1/whatsapp/backfill/retry` — resume one chat's paused or
/// errored backfill job from its saved cursor, keeping the server's own
/// refusal sentence (e.g. "unknown chat") rather than a bare status.
pub async fn whatsapp_backfill_retry(identity: String) -> Result<WhatsAppStatus, ApiError> {
    post_json_reason(
        "/api/v1/whatsapp/backfill/retry",
        &WhatsAppBackfillRetry {
            identity: Some(identity),
            jid: None,
        },
    )
    .await
}

/// `POST /api/v1/whatsapp/import` — enqueue the allowlisted backlog and return
/// the job the client follows for progress.
pub async fn whatsapp_import() -> Result<ImportJobAccepted, ApiError> {
    post_no_body("/api/v1/whatsapp/import").await
}

/// `GET /api/v1/connectors/whatsapp/jobs/{job_id}` — one import job's header,
/// phase rows and issues.
pub async fn whatsapp_import_job(job_id: Uuid) -> Result<ImportJob, ApiError> {
    get_json(&format!(
        "/api/v1/connectors/{WHATSAPP_CONNECTOR_ID}/jobs/{job_id}"
    ))
    .await
}

/// `GET /api/v1/connectors/whatsapp/jobs/latest` — the newest job, so a reload
/// can restore the progress view.
pub async fn whatsapp_latest_import_job() -> Result<ImportJob, ApiError> {
    get_json(&format!(
        "/api/v1/connectors/{WHATSAPP_CONNECTOR_ID}/jobs/latest"
    ))
    .await
}

/// `POST /api/v1/connectors/whatsapp/jobs/{job_id}/cancel` — stop after the
/// chat already in flight finishes.
pub async fn whatsapp_cancel_import_job(job_id: Uuid) -> Result<ImportJob, ApiError> {
    let path = format!("/api/v1/connectors/{WHATSAPP_CONNECTOR_ID}/jobs/{job_id}/cancel");
    post_no_body_reason(&path).await
}

/// Where the Google Photos grant starts. Rendered as a link, not fetched: the
/// route answers with a 302 into Google's consent screen, which only a browser
/// navigation can follow.
pub const PHOTOS_CONNECT_PATH: &str = "/api/v1/connectors/google_photos/connect";

/// `POST /api/v1/connectors/photos/sessions` — open one Google Photos pick.
///
/// This is the whole handoff: the answer carries the `picker_uri` the user
/// opens in Google's own UI, and the session id to poll. There is no preview or
/// import call in front of it — a pick *is* the import.
pub async fn photos_start_pick() -> Result<PhotoSession, ApiError> {
    post_no_body("/api/v1/connectors/photos/sessions").await
}

/// `GET /api/v1/connectors/photos/sessions/{id}` — where one pick stands.
///
/// Called on a timer for as long as a pick is open: `pending` means the user is
/// still in Google's picker, `imported`/`empty` end the wait, and `expired`
/// answers with the replacement session to keep polling.
pub async fn photos_pick(session_id: &str) -> Result<PhotoPickResult, ApiError> {
    get_json(&format!("/api/v1/connectors/photos/sessions/{session_id}")).await
}

/// The QR URL for one payload.
///
/// The digest keeps the URL stable for a stable payload and new for a new one:
/// the browser then refetches exactly when the code changed, with no timer and
/// no cache headers to trust.
pub fn whatsapp_qr_url(payload: &str) -> String {
    let digest = payload.bytes().fold(2_166_136_261_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    });
    format!("{WHATSAPP_QR_PATH}?v={digest:08x}")
}

/// Shared GET-and-decode: every endpoint above is a plain GET with a JSON
/// body, so the per-call code is just the path and the target type.
async fn get_json<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    send_json(Request::get(path)).await
}

/// Shared POST-and-decode: send the DTO as the JSON body and decode the answer.
async fn post_json<T: DeserializeOwned>(path: &str, body: &impl Serialize) -> Result<T, ApiError> {
    decode(Request::post(path).json(body)?.send().await?).await
}

/// POST-and-decode that keeps the server's rejection sentence.
async fn post_json_reason<T: DeserializeOwned>(
    path: &str,
    body: &impl Serialize,
) -> Result<T, ApiError> {
    decode_reason(Request::post(path).json(body)?.send().await?).await
}

/// PUT-and-decode that keeps the server's rejection sentence.
async fn put_json_reason<T: DeserializeOwned>(
    path: &str,
    body: &impl Serialize,
) -> Result<T, ApiError> {
    decode_reason(Request::put(path).json(body)?.send().await?).await
}

/// Shared POST-and-decode for the routes that take no body (pair, sync,
/// disconnect): the server reads the caller's session, nothing else.
async fn post_no_body<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    decode(Request::post(path).send().await?).await
}

/// POST-without-body that keeps the server's rejection sentence.
async fn post_no_body_reason<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    decode_reason(Request::post(path).send().await?).await
}

/// Send one prepared request and decode its JSON body.
async fn send_json<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, ApiError> {
    decode(request.send().await?).await
}

/// One response body into `T`, mapping a non-2xx answer to `Status`.
/// A non-2xx answer, funnelled through one place because 401 is special: it means the session
/// behind whatever screen is open is gone, so the gate takes over instead of the caller
/// painting an error panel inside a screen nobody is signed in to.
fn status_error(status: u16) -> ApiError {
    if status == 401 {
        session::refused();
    }
    ApiError::Status(status)
}

async fn decode<T: DeserializeOwned>(response: gloo_net::http::Response) -> Result<T, ApiError> {
    if !response.ok() {
        return Err(status_error(response.status()));
    }
    Ok(response.json().await?)
}

/// Same decode for the two forms that show a rejection beside their own field:
/// the server's sentence beats a bare status number there.
async fn decode_reason<T: DeserializeOwned>(
    response: gloo_net::http::Response,
) -> Result<T, ApiError> {
    if response.ok() {
        return Ok(response.json().await?);
    }
    let status = response.status();
    if status == 401 {
        return Err(status_error(status));
    }
    match response.json::<ErrorBody>().await {
        Ok(ErrorBody { error }) => Err(ApiError::Rejected(error)),
        Err(_) => Err(status_error(status)),
    }
}

/// The shape [`AppError`] serializes into (see `crates/server/src/error.rs`).
#[derive(serde::Deserialize)]
struct ErrorBody {
    error: String,
}

/// `GET /api/v1/collections` — the caller's albums, newest first.
pub async fn list_collections() -> Result<Vec<CollectionSummary>, ApiError> {
    get_json("/api/v1/collections").await
}

/// `POST /api/v1/collections` — create an empty album. A blank name is a 400
/// the server words itself, so the form shows that sentence verbatim.
pub async fn create_collection(name: &str) -> Result<CollectionSummary, ApiError> {
    let body = CreateCollection {
        name: name.to_owned(),
    };
    post_json_reason("/api/v1/collections", &body).await
}

/// `GET /api/v1/collections/{id}/items` — one album's photos, newest first.
pub async fn collection_items(id: Uuid) -> Result<Vec<CollectionItem>, ApiError> {
    get_json(&format!("/api/v1/collections/{id}/items")).await
}

/// `POST /api/v1/collections/{id}/pick` — open a pick bound to this album, so
/// everything chosen in Google's window is filed into it on completion.
pub async fn collection_pick(id: Uuid) -> Result<PhotoSession, ApiError> {
    post_no_body(&format!("/api/v1/collections/{id}/pick")).await
}
