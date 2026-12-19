//! The WhatsApp link routes: pair, review chats, allowlist, import, sync, unlink.
//!
//! The order of the endpoints is the ticket's order of events. Pairing yields a
//! QR code the client renders; `GET /api/v1/whatsapp` keeps returning the chat
//! list until the user has picked a subset; only `import` writes notes, and it
//! writes for allowlisted chats alone.

pub mod bridge;
pub mod history;
pub mod live;
pub mod qr;
pub mod store;

use std::collections::HashMap;

use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use strands_api_types::{
    WHATSAPP_DISCLOSURE, WhatsAppAddChat, WhatsAppAllowlist, WhatsAppChat, WhatsAppImportReport,
    WhatsAppLinkState, WhatsAppPairRequest, WhatsAppStatus,
};
use strands_core::UserId;
use uuid::Uuid;

use crate::app::AppState;
use crate::auth::CurrentUser;
use crate::error::AppError;
use bridge::{
    AllowList, BufferedMessage, ChatSummary, Jid, LinkState, WhatsAppError, WhatsAppSession, select,
};
use store::{SessionCipher, StoredChat};

/// Mount the link under the versioned API.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/whatsapp", get(status))
        .route("/api/v1/whatsapp/qr.svg", get(qr_image))
        .route("/api/v1/whatsapp/pair", post(pair))
        .route("/api/v1/whatsapp/allowlist", put(set_allowlist))
        .route("/api/v1/whatsapp/import", post(import))
        .route("/api/v1/whatsapp/sync", post(sync_now))
        .route("/api/v1/whatsapp/disconnect", post(disconnect))
        .route("/api/v1/whatsapp/chats", post(add_chat))
}

async fn status(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<WhatsAppStatus>, AppError> {
    Ok(Json(build_status(&state, user.id).await?))
}

/// The live pairing payload as an SVG the phone can scan.
///
/// Served as its own response rather than a field on [`WhatsAppStatus`]: the QR
/// changes every time the bridge refreshes it, and an `<img>` that only reloads
/// when the payload changes keeps the status poll cheap.
async fn qr_image(State(state): State<AppState>, user: CurrentUser) -> Result<Response, AppError> {
    let payload = state
        .whatsapp
        .session(user.id)
        .and_then(|session| match session.state() {
            LinkState::AwaitingScan { qr: Some(code), .. } => Some(code.value),
            _ => None,
        })
        .ok_or_else(|| {
            AppError::BadRequest("no pairing code is live: press Connect to start one".to_owned())
        })?;
    let svg = qr::svg(&payload).ok_or_else(|| {
        AppError::Unavailable("the pairing code did not encode as a QR".to_owned())
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            // A stale QR is worse than none: it silently stops working.
            (header::CACHE_CONTROL, "no-store"),
        ],
        svg,
    )
        .into_response())
}

/// Start pairing, or report the one already running.
///
/// `phone` in the body names the number to issue a code for; absent or blank
/// keeps the number the deploy configured, which is what a bodyless request
/// sends.
async fn pair(
    State(state): State<AppState>,
    user: CurrentUser,
    body: Option<Json<WhatsAppPairRequest>>,
) -> Result<Json<WhatsAppStatus>, AppError> {
    let cipher = cipher(&state)?;
    let row = store::connector(&state.pool, user.id).await?;

    // A session the bridge reports as dead is not a pairing in progress: drop it
    // and start a fresh one, which is what makes Retry pairing work.
    if let Some(session) = state.whatsapp.session(user.id)
        && session.state().is_dead()
    {
        state.whatsapp.forget(user.id);
    }
    if state.whatsapp.session(user.id).is_none() {
        // A parked session means the phone is still linked: reopen it instead
        // of asking the user to scan again; with nothing parked, open fresh
        // here because pairing is the one action allowed to start a brand
        // new link (status polling must not).
        match reopen_parked(&state, user.id, row.id, Some(cipher)).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = state.whatsapp.connect(user.id, None).await {
                    store::set_status(&state.pool, row.id, "error", Some(&error.to_string()))
                        .await?;
                    return Err(error.into());
                }
            }
            Err(error) => {
                let message = match &error {
                    AppError::BadRequest(message) | AppError::Unavailable(message) => {
                        message.clone()
                    }
                    _ => "the parked WhatsApp session could not be reopened".to_owned(),
                };
                store::set_status(&state.pool, row.id, "error", Some(&message)).await?;
                return Err(error);
            }
        }
    }

    let request = body.map(|Json(body)| body);
    let requested = request.as_ref().and_then(requested_pair_phone);
    if let Some(requested) = requested {
        let phone = parse_pair_phone(requested)?;
        let session = state.whatsapp.session(user.id).ok_or_else(|| {
            AppError::Unavailable("the WhatsApp bridge has no session to ask for a code".to_owned())
        })?;
        session
            .pair_with_phone(phone)
            .await
            .map_err(|error| match error {
                // A refused number is the caller's to act on, not a server fault.
                WhatsAppError::Rejected(reason) => AppError::BadRequest(reason),
                other => other.into(),
            })?;
    }
    Ok(Json(build_status(&state, user.id).await?))
}

/// The number a pair request names, if it names one: blank counts as unset, so
/// a form that posts an empty field keeps the number the deploy configured.
fn requested_pair_phone(body: &WhatsAppPairRequest) -> Option<&str> {
    body.phone
        .as_deref()
        .map(str::trim)
        .filter(|phone| !phone.is_empty())
}

/// The digits of a number supplied at pairing time.
///
/// WhatsApp takes the international number with no JID, no local leading zero,
/// so anything outside 7 to 15 digits is refused rather than guessed at.
fn parse_pair_phone(phone: &str) -> Result<String, AppError> {
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    if !(7..=15).contains(&digits.len()) {
        return Err(AppError::BadRequest(format!(
            "not a phone number: give the full international number, 7 to 15 digits, such as \
             +1 555 123 4567 (got {})",
            phone.trim()
        )));
    }
    Ok(digits)
}

/// Replace the JID allowlist; an empty list is valid and imports nothing.
async fn set_allowlist(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<WhatsAppAllowlist>,
) -> Result<Json<WhatsAppStatus>, AppError> {
    let allowlist = AllowList::parse(body.jids.iter().map(String::as_str))
        .map_err(|error| AppError::BadRequest(format!("not a WhatsApp JID: {error}")))?;
    let row = store::connector(&state.pool, user.id).await?;
    store::save_allowlist(&state.pool, row.id, &allowlist).await?;
    Ok(Json(build_status(&state, user.id).await?))
}

/// Import the allowlisted backlog.
async fn import(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<WhatsAppImportReport>, AppError> {
    let session = linked_session(&state, user.id)?;
    let row = store::connector(&state.pool, user.id).await?;
    let report = drain_into_notes(&state, user.id, row.id, &row.allowlist, &session).await?;
    Ok(Json(report))
}

/// Ask the phone for anything new, then import it.
async fn sync_now(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<WhatsAppImportReport>, AppError> {
    let session = linked_session(&state, user.id)?;
    let row = store::connector(&state.pool, user.id).await?;

    if let Err(error) = session.sync().await {
        store::set_status(&state.pool, row.id, "error", Some(&error.to_string())).await?;
        return Err(error.into());
    }
    store::save_chats(&state.pool, user.id, &session.chats()).await?;
    let report = drain_into_notes(&state, user.id, row.id, &row.allowlist, &session).await?;
    Ok(Json(report))
}

/// Unlink the device on the phone and forget the session here.
async fn disconnect(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<WhatsAppStatus>, AppError> {
    let row = store::connector(&state.pool, user.id).await?;
    if let Some(session) = state.whatsapp.session(user.id) {
        // Unlinking is the one operation that must reach the phone: if it fails,
        // the session stays in place and the client is told, rather than
        // pretending the device is gone.
        session.unlink().await?;
        state.whatsapp.forget(user.id);
    }
    store::disconnect(&state.pool, row.id).await?;
    Ok(Json(build_status(&state, user.id).await?))
}

/// Add a chat by phone number, before the phone has ever reported it.
async fn add_chat(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<WhatsAppAddChat>,
) -> Result<Json<WhatsAppStatus>, AppError> {
    let jid = parse_number(&body.number)?;
    let row = store::connector(&state.pool, user.id).await?;
    let mut allowlist = row.allowlist;
    allowlist.insert(jid.clone());
    store::save_allowlist(&state.pool, row.id, &allowlist).await?;
    let display_name = body
        .display_name
        .unwrap_or_else(|| default_display_name(&jid));
    store::upsert_chat(
        &state.pool,
        user.id,
        &ChatSummary {
            jid,
            display_name: Some(display_name),
            is_group: false,
        },
    )
    .await?;
    Ok(Json(build_status(&state, user.id).await?))
}

/// Parse a phone number or a full JID into a direct-chat [`Jid`].
///
/// Accepts `+1 555 123 4567`, `15551234567`, or a full `...@s.whatsapp.net`
/// address; anything else (empty, or carrying a non-digit once the usual
/// formatting characters are stripped) is rejected with the accepted forms.
fn parse_number(number: &str) -> Result<Jid, AppError> {
    let accepted = "a phone number such as +1 555 123 4567 or 15551234567, \
                     or a full ...@s.whatsapp.net JID";
    if number.contains('@') {
        return Jid::parse(number)
            .map_err(|error| AppError::BadRequest(format!("{error}: expected {accepted}")));
    }
    let digits: String = number
        .chars()
        .filter(|char| !matches!(char, '+' | '-' | '(' | ')' | ' '))
        .collect();
    if digits.is_empty() || !digits.chars().all(|char| char.is_ascii_digit()) {
        return Err(AppError::BadRequest(format!(
            "not a phone number: expected {accepted}"
        )));
    }
    Jid::parse(&format!("{digits}@s.whatsapp.net"))
        .map_err(|error| AppError::BadRequest(format!("{error}: expected {accepted}")))
}

/// The digits a parsed JID carries, used as the chat's name when none was given.
fn default_display_name(jid: &Jid) -> String {
    jid.as_str()
        .split('@')
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// Select, write, then consume: a failed write leaves the buffer intact.
async fn drain_into_notes(
    state: &AppState,
    user_id: Uuid,
    connector_id: Uuid,
    allowlist: &AllowList,
    session: &std::sync::Arc<dyn WhatsAppSession>,
) -> Result<WhatsAppImportReport, AppError> {
    let buffered = session.peek();
    let selection = select(buffered, allowlist);
    let allowlist_empty = allowlist.is_empty();
    if selection.is_empty() {
        return Ok(WhatsAppImportReport {
            notes_created: 0,
            chats_imported: 0,
            chats_skipped: bridge::report_skipped(&selection, allowlist_empty),
            media_skipped: 0,
            allowlist_empty,
        });
    }

    let chats_skipped = bridge::report_skipped(&selection, allowlist_empty);
    let stored = store::chats(&state.pool, user_id).await?;
    let category_id = current_category(&state.pool, user_id).await?;
    let batches: Vec<(StoredChat, Vec<BufferedMessage>)> = selection
        .allowed
        .into_iter()
        .map(|(jid, messages)| {
            let chat = stored
                .iter()
                .find(|chat| chat.jid == jid)
                .cloned()
                .unwrap_or(StoredChat {
                    display_name: None,
                    is_group: jid.is_group(),
                    imported_through: None,
                    jid,
                });
            (chat, messages)
        })
        .collect();
    let chats_imported = batches.len();

    let written = store::write_messages(
        &state.pool,
        state.tagger.as_ref(),
        user_id,
        category_id,
        &batches,
    )
    .await?;
    session.drain();
    store::set_status(&state.pool, connector_id, "connected", None).await?;

    Ok(WhatsAppImportReport {
        notes_created: written.notes_created,
        chats_imported,
        chats_skipped,
        media_skipped: written.media_skipped,
        allowlist_empty,
    })
}

/// Same jid set and same display_name per jid, in either order.
fn chats_match(live: &[ChatSummary], stored: &[StoredChat]) -> bool {
    if live.len() != stored.len() {
        return false;
    }
    let stored_by_jid: HashMap<&str, Option<&str>> = stored
        .iter()
        .map(|chat| (chat.jid.as_str(), chat.display_name.as_deref()))
        .collect();
    live.iter().all(|chat| {
        stored_by_jid
            .get(chat.jid.as_str())
            .is_some_and(|name| *name == chat.display_name.as_deref())
    })
}

/// Reopen a parked session through the same connect path pairing uses.
async fn reopen_parked(
    state: &AppState,
    user_id: Uuid,
    connector_id: Uuid,
    cipher: Option<&SessionCipher>,
) -> Result<Option<std::sync::Arc<dyn WhatsAppSession>>, AppError> {
    let Some(cipher) = cipher else {
        return Ok(None);
    };
    let Some(parked) = store::load_session(&state.pool, connector_id, cipher).await? else {
        return Ok(None);
    };
    let session = state.whatsapp.connect(user_id, Some(parked)).await?;
    Ok(Some(session))
}

async fn build_status(state: &AppState, user_id: Uuid) -> Result<WhatsAppStatus, AppError> {
    let row = store::connector(&state.pool, user_id).await?;
    let mut session = state.whatsapp.session(user_id);

    // Reopen the parked session before concluding a connected row is dead.
    if session.is_none()
        && row.status == "connected"
        && let Ok(Some(live)) =
            reopen_parked(state, user_id, row.id, state.whatsapp_cipher.as_deref()).await
    {
        session = Some(live);
    }

    let state_snapshot = session
        .as_ref()
        .map(|session| session.state())
        .unwrap_or(LinkState::Unlinked);

    // The chat list comes from the live session once it has one, because that is
    // the list the client must render before any import. A parked link falls
    // back to the stored snapshot so the list survives a restart.
    let live = session
        .as_ref()
        .map(|session| session.chats())
        .unwrap_or_default();
    let stored = store::chats(&state.pool, user_id).await?;
    // Memory is the only complete copy after a history push: persist it here
    // so a restart (which empties the in-memory map) does not lose the list.
    if !live.is_empty() && !chats_match(&live, &stored) {
        store::save_chats(&state.pool, user_id, &live).await?;
    }
    // Per-chat backlog size, so the client can show what is waiting without
    // pulling the messages themselves.
    let buffered = session
        .as_ref()
        .map(|session| session.peek())
        .unwrap_or_default();
    let waiting = |jid: &Jid| {
        buffered
            .iter()
            .filter(|message| &message.jid == jid)
            .count()
    };
    // Honest member count: 2 for a 1:1 chat, distinct observed senders for a
    // group (never a fetched roster — the bridge does not have one).
    let members = |jid: &Jid, is_group: bool| {
        bridge::member_count(
            is_group,
            buffered
                .iter()
                .filter(|message| &message.jid == jid)
                .filter_map(|message| message.sender.as_deref()),
        )
    };
    let chats: Vec<WhatsAppChat> = if live.is_empty() {
        stored
            .iter()
            .map(|chat| WhatsAppChat {
                jid: chat.jid.to_string(),
                display_name: chat.display_name.clone(),
                is_group: chat.is_group,
                allowed: row.allowlist.permits(&chat.jid),
                buffered_messages: waiting(&chat.jid),
                member_count: members(&chat.jid, chat.is_group),
            })
            .collect()
    } else {
        live.iter()
            .map(|chat| WhatsAppChat {
                jid: chat.jid.to_string(),
                display_name: chat.display_name.clone(),
                is_group: chat.is_group,
                allowed: row.allowlist.permits(&chat.jid),
                buffered_messages: waiting(&chat.jid),
                member_count: members(&chat.jid, chat.is_group),
            })
            .collect()
    };

    let mut last_error = row.last_error.clone();
    // A stored "connected" with no live session means the process that held the
    // device link is gone: a restart drops the in-memory transport, and the
    // phone is still linked upstream. Repair the row once and tell the user what
    // to do, rather than showing a green link that can never receive anything.
    if session.is_none() && row.status == "connected" {
        let message = "the WhatsApp bridge is not holding a session (a restart drops the \
                       device link): press Connect and scan again";
        store::set_status(&state.pool, row.id, "needs_sign_in", Some(message)).await?;
        last_error = Some(message.to_owned());
    }

    // A live, healthy link is the truth: record it, so a row that had been
    // marked failed recovers as soon as the retry succeeds.
    if state_snapshot.is_linked() && (row.status != "connected" || row.last_error.is_some()) {
        store::set_status(&state.pool, row.id, "connected", None).await?;
        last_error = None;
    }

    // A live session that died on its own is a failure, not a user action: the
    // row has to say so, and only the bridge is affected.
    if let LinkState::Failed { reason } = &state_snapshot {
        if row.status != "error" || row.last_error.as_deref() != Some(reason.as_str()) {
            store::set_status(&state.pool, row.id, "error", Some(reason)).await?;
        }
        last_error = Some(reason.clone());
    }

    // A pair-code refusal is live state and outranks a stored error: while it
    // stands, the pairing screen must not keep reading "waiting for scan".
    if let Some(refusal) = session.as_ref().and_then(|session| session.pair_refusal()) {
        last_error = Some(refusal);
    }

    Ok(WhatsAppStatus {
        state: link_state(state_snapshot),
        disclosure: WHATSAPP_DISCLOSURE.to_owned(),
        allowlist: row.allowlist.jids().iter().map(Jid::to_string).collect(),
        chats,
        last_sync_at: row.last_sync_at,
        last_error,
    })
}

fn link_state(state: LinkState) -> WhatsAppLinkState {
    match state {
        LinkState::Unlinked => WhatsAppLinkState::Unlinked,
        LinkState::AwaitingScan { qr, pair_code } => WhatsAppLinkState::AwaitingScan {
            // Whichever code the client is looking at owns the countdown: a
            // phone-only pairing has no QR, and 0 seconds reads as expired.
            expires_in_seconds: qr
                .as_ref()
                .or(pair_code.as_ref())
                .map_or(0, |code| code.expires_in_seconds),
            qr: qr.map(|code| code.value),
            pair_code: pair_code.map(|code| code.value),
        },
        LinkState::Linked => WhatsAppLinkState::Linked,
        LinkState::Failed { reason } => WhatsAppLinkState::Failed { reason },
    }
}

fn cipher(state: &AppState) -> Result<&SessionCipher, AppError> {
    state.whatsapp_cipher.as_deref().ok_or_else(|| {
        AppError::Unavailable(
            "WhatsApp is not configured on this server (STRANDS_SECRET_KEY is unset)".to_owned(),
        )
    })
}

fn linked_session(
    state: &AppState,
    user_id: UserId,
) -> Result<std::sync::Arc<dyn WhatsAppSession>, AppError> {
    state.whatsapp.session(user_id).ok_or_else(|| {
        AppError::BadRequest("no WhatsApp link is open: pair a phone first".to_owned())
    })
}

/// The tag/thread tree every import hangs off; the oldest category is the default.
async fn current_category(pool: &sqlx::PgPool, user_id: Uuid) -> Result<Uuid, AppError> {
    sqlx::query_scalar(
        "SELECT id FROM categories WHERE user_id = $1 ORDER BY position, name LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::BadRequest("create a category before importing".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_bare_number() {
        let jid = parse_number("15551234567").expect("digits only");
        assert_eq!(jid.as_str(), "15551234567@s.whatsapp.net");
    }

    #[test]
    fn parses_a_number_with_plus_dashes_and_spaces() {
        let jid = parse_number("+1 (555) 123-4567").expect("formatted number");
        assert_eq!(jid.as_str(), "15551234567@s.whatsapp.net");
    }

    #[test]
    fn parses_a_full_jid() {
        let jid = parse_number("15551234567@s.whatsapp.net").expect("full jid");
        assert_eq!(jid.as_str(), "15551234567@s.whatsapp.net");
    }

    #[test]
    fn rejects_junk() {
        let error = parse_number("not a number").expect_err("junk is rejected");
        match error {
            AppError::BadRequest(message) => assert!(message.contains("expected")),
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[test]
    fn rejects_an_empty_number() {
        assert!(parse_number("").is_err());
        assert!(parse_number("   ").is_err());
    }

    #[test]
    fn a_body_without_a_number_keeps_the_configured_one() {
        assert_eq!(requested_pair_phone(&WhatsAppPairRequest::default()), None);
        assert_eq!(
            requested_pair_phone(&WhatsAppPairRequest {
                phone: Some("   ".to_owned()),
            }),
            None,
            "a blank field is not a number"
        );
        assert_eq!(
            requested_pair_phone(&WhatsAppPairRequest {
                phone: Some(" +1 612 ".to_owned()),
            }),
            Some("+1 612")
        );
    }

    #[test]
    fn keeps_the_digits_of_a_formatted_pairing_number() {
        assert_eq!(
            parse_pair_phone("+1 (612) 555-0100").expect("formatted number"),
            "16125550100"
        );
    }

    #[test]
    fn rejects_a_pairing_number_without_digits() {
        let error = parse_pair_phone("abc").expect_err("junk is refused");
        match error {
            AppError::BadRequest(message) => assert!(message.contains("7 to 15 digits")),
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[test]
    fn rejects_a_pairing_number_that_is_too_short() {
        assert!(parse_pair_phone("123456").is_err());
    }

    #[test]
    fn rejects_a_pairing_number_that_is_too_long() {
        assert!(parse_pair_phone("1234567890123456").is_err());
    }
}
