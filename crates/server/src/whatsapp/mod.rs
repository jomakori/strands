//! The WhatsApp link routes: pair, review chats, allowlist, import, sync, unlink.
//!
//! The order of the endpoints is the ticket's order of events. Pairing yields a
//! QR code the client renders; `GET /api/v1/whatsapp` keeps returning the chat
//! list until the user has picked a subset; only `import` writes notes, and it
//! writes for allowlisted chats alone.

pub mod backfill;
pub mod bridge;
pub mod history;
pub mod identity;
pub mod import_job;
pub mod live;
pub mod qr;
pub mod rosters;
pub mod store;

use std::collections::HashMap;

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use strands_api_types::{
    ImportJobAccepted, WHATSAPP_DISCLOSURE, WhatsAppAddChat, WhatsAppAllowlist,
    WhatsAppBackfillRetry, WhatsAppChatBackfill, WhatsAppChatIdentity, WhatsAppEnrichment,
    WhatsAppHistorySync, WhatsAppImportReport, WhatsAppLinkState, WhatsAppMembers,
    WhatsAppMembersRequest, WhatsAppMembersState, WhatsAppPairRequest, WhatsAppStatus,
};
use strands_core::UserId;
use uuid::Uuid;

use crate::app::AppState;
use crate::auth::CurrentUser;
use crate::connectors::jobs;
use crate::error::AppError;
use bridge::{
    AllowList, BufferedMessage, ChatSummary, Jid, LinkState, WhatsAppError, WhatsAppSession, select,
};
use identity::{AliasMapping, DirectoryChat};
use store::{AliasSource, SessionCipher, StoredChat};

/// Mount the link under the versioned API.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/whatsapp", get(status))
        .route("/api/v1/whatsapp/qr.svg", get(qr_image))
        .route("/api/v1/whatsapp/pair", post(pair))
        .route("/api/v1/whatsapp/allowlist", put(set_allowlist))
        .route("/api/v1/whatsapp/backfill/retry", post(retry_backfill))
        .route("/api/v1/whatsapp/import", post(import))
        .route("/api/v1/whatsapp/sync", post(sync_now))
        .route("/api/v1/whatsapp/disconnect", post(disconnect))
        .route("/api/v1/whatsapp/chats", post(add_chat))
        .route("/api/v1/whatsapp/chats/members", post(chat_members))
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
    if let Some(session) = state.whatsapp.session(user.id) {
        save_chats_and_refresh(&state, user.id, &session).await?;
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
    let previous = row.allowlist.clone();
    store::save_allowlist(&state.pool, row.id, &allowlist).await?;
    sync_backfill_selection(&state, user.id, &previous, &allowlist).await?;
    Ok(Json(build_status(&state, user.id).await?))
}

/// Resume one chat's paused or errored backfill job from its saved cursor.
async fn retry_backfill(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<WhatsAppBackfillRetry>,
) -> Result<Json<WhatsAppStatus>, AppError> {
    let identity = body
        .identity
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let jid = body
        .jid
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if identity.is_none() && jid.is_none() {
        return Err(AppError::BadRequest(
            "name a chat identity or JID to retry its backfill".to_owned(),
        ));
    }

    let row = store::connector(&state.pool, user.id).await?;
    let session = state.whatsapp.session(user.id);
    let live = session
        .as_ref()
        .map(|session| session.chats())
        .unwrap_or_default();
    let buffered = session
        .as_ref()
        .map(|session| session.peek())
        .unwrap_or_default();
    let identities =
        directory_identities_for(&state.pool, user.id, &row.allowlist, &live, &buffered, true)
            .await?;
    let jobs = store::backfill_jobs(&state.pool, user.id).await?;

    let identity_id = identities
        .iter()
        .find(|candidate| {
            identity.is_some_and(|wanted| candidate.id == wanted)
                || jid.is_some_and(|wanted| candidate.aliases.iter().any(|alias| alias == wanted))
        })
        .map(|candidate| candidate.id.clone())
        .or_else(|| {
            jobs.iter()
                .find(|job| {
                    identity.is_some_and(|wanted| job.identity_id == wanted)
                        || jid.is_some_and(|wanted| {
                            job.current_jid == wanted || job.cursor_jid.as_deref() == Some(wanted)
                        })
                })
                .map(|job| job.identity_id.clone())
        })
        .ok_or(AppError::NotFound)?;
    let Some(job) = jobs.iter().find(|job| job.identity_id == identity_id) else {
        return Err(AppError::NotFound);
    };
    let current_jid = job.current_jid.clone();
    let resumed = match job.state.as_str() {
        "paused" | "error" => store::retry_backfill_job(&state.pool, user.id, &identity_id)
            .await?
            .ok_or(AppError::NotFound)?,
        _ => job.clone(),
    };
    if let Some(session) = session
        .as_ref()
        .filter(|session| session.state().is_linked())
    {
        match session
            .select_backfill_chat(&identity_id, &resumed.current_jid)
            .await
        {
            Ok(()) | Err(WhatsAppError::NotConfigured) => {}
            Err(error) => tracing::warn!(
                %user.id,
                %identity_id,
                %current_jid,
                %error,
                "whatsapp backfill retry could not resume the live session"
            ),
        }
    }
    Ok(Json(build_status(&state, user.id).await?))
}

/// Enqueue the allowlisted backlog as an async import job.
async fn import(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<(StatusCode, Json<ImportJobAccepted>), AppError> {
    let row = store::connector(&state.pool, user.id).await?;
    if row.allowlist.is_empty() {
        return Err(AppError::BadRequest(
            "Pick at least one chat before importing".to_owned(),
        ));
    }
    let session = state.whatsapp.session(user.id).ok_or_else(|| {
        AppError::BadRequest("no WhatsApp link is open: pair a phone first".to_owned())
    })?;
    let live = session.chats();
    let buffered = session.peek();
    let identities =
        directory_identities(&state.pool, user.id, &row, &live, &buffered, true).await?;
    let item_keys: Vec<String> = identities
        .into_iter()
        .filter(|chat| chat.allowed)
        .map(|chat| chat.id)
        .collect();
    if item_keys.is_empty() {
        return Err(AppError::BadRequest(
            "Pick at least one chat before importing".to_owned(),
        ));
    }
    let (job_id, created) = jobs::enqueue_or_join(
        &state.pool,
        user.id,
        store::CONNECTOR_KIND,
        None,
        &item_keys,
    )
    .await?;
    if created {
        let state = state.clone();
        tokio::spawn(async move {
            import_job::run(state, job_id, user.id, item_keys).await;
        });
    }
    Ok((StatusCode::ACCEPTED, Json(ImportJobAccepted { job_id })))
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
    save_chats_and_refresh(&state, user.id, &session).await?;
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
    let mut allowlist = row.allowlist.clone();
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
    sync_backfill_selection(&state, user.id, &row.allowlist, &allowlist).await?;
    Ok(Json(build_status(&state, user.id).await?))
}

/// Start newly selected chats' backfill jobs and pause deselected ones.
///
/// Durable job rows are the source of truth, so selection works even when no
/// live session is open; a linked session is only kicked to page right now.
async fn sync_backfill_selection(
    state: &AppState,
    user_id: Uuid,
    previous: &AllowList,
    current: &AllowList,
) -> Result<(), AppError> {
    let session = state.whatsapp.session(user_id);
    let live = session
        .as_ref()
        .map(|session| session.chats())
        .unwrap_or_default();
    let buffered = session
        .as_ref()
        .map(|session| session.peek())
        .unwrap_or_default();
    let before =
        directory_identities_for(&state.pool, user_id, previous, &live, &buffered, true).await?;
    let after =
        directory_identities_for(&state.pool, user_id, current, &live, &buffered, true).await?;
    let before_allowed: std::collections::HashSet<&str> = before
        .iter()
        .filter(|identity| identity.allowed)
        .map(|identity| identity.id.as_str())
        .collect();
    let known: std::collections::HashSet<&str> =
        live.iter().map(|chat| chat.jid.as_str()).collect();
    let stored = store::chats(&state.pool, user_id).await?;
    let known: std::collections::HashSet<&str> = known
        .into_iter()
        .chain(stored.iter().map(|chat| chat.jid.as_str()))
        .collect();
    let jobs = store::backfill_jobs(&state.pool, user_id).await?;
    let after_allowed: std::collections::HashSet<&str> = after
        .iter()
        .filter(|identity| identity.allowed)
        .map(|identity| identity.id.as_str())
        .collect();

    for identity in after.iter().filter(|identity| identity.allowed) {
        let newly_selected = !before_allowed.contains(identity.id.as_str());
        let job = jobs.iter().find(|job| job.identity_id == identity.id);
        if !newly_selected
            && !matches!(
                job.map(|job| job.state.as_str()),
                Some("queued" | "running")
            )
        {
            continue;
        }
        let chat_jid = choose_backfill_jid(identity, job, &known);
        let job =
            store::enqueue_backfill_job(&state.pool, user_id, &identity.id, &chat_jid).await?;
        if matches!(job.state.as_str(), "paused" | "error") {
            store::retry_backfill_job(&state.pool, user_id, &identity.id).await?;
        }
        if let Some(session) = session
            .as_ref()
            .filter(|session| session.state().is_linked())
        {
            let jid = if job.state == "queued" {
                chat_jid.as_str()
            } else {
                job.current_jid.as_str()
            };
            match session.select_backfill_chat(&identity.id, jid).await {
                Ok(()) | Err(WhatsAppError::NotConfigured) => {}
                Err(error) => tracing::warn!(
                    %user_id,
                    identity_id = %identity.id,
                    %error,
                    "whatsapp backfill selection could not start the live session"
                ),
            }
        }
    }

    for identity in before
        .iter()
        .filter(|identity| identity.allowed && !after_allowed.contains(identity.id.as_str()))
    {
        store::pause_backfill_job(&state.pool, user_id, &identity.id).await?;
        if let Some(session) = session
            .as_ref()
            .filter(|session| session.state().is_linked())
        {
            match session.deselect_backfill_chat(&identity.id).await {
                Ok(()) | Err(WhatsAppError::NotConfigured) => {}
                Err(error) => tracing::warn!(
                    %user_id,
                    identity_id = %identity.id,
                    %error,
                    "whatsapp backfill deselection could not stop the live session"
                ),
            }
        }
    }
    Ok(())
}

/// Pick the alias JID a new job should page: a known chat alias, phone-number
/// form first, else the identity's first alias.
fn choose_backfill_jid(
    identity: &WhatsAppChatIdentity,
    job: Option<&store::BackfillJob>,
    known: &std::collections::HashSet<&str>,
) -> String {
    if let Some(job) = job {
        return job.current_jid.clone();
    }
    identity
        .aliases
        .iter()
        .filter(|alias| known.contains(alias.as_str()))
        .min_by_key(|alias| (!alias.ends_with("@s.whatsapp.net"), alias.as_str()))
        .or_else(|| {
            identity
                .aliases
                .iter()
                .min_by_key(|alias| (!alias.ends_with("@s.whatsapp.net"), alias.as_str()))
        })
        .cloned()
        .unwrap_or_default()
}

/// Return a group's on-demand roster, served from the 24-hour cache when fresh
/// and otherwise fetched once per group through the linked session.
async fn chat_members(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<WhatsAppMembersRequest>,
) -> Result<Json<WhatsAppMembers>, AppError> {
    let jid = Jid::parse(body.jid.trim())
        .map_err(|error| AppError::BadRequest(format!("not a WhatsApp group JID: {error}")))?;
    if !jid.is_group() {
        return Err(AppError::BadRequest(
            "not a WhatsApp group JID: expected a ...@g.us JID".to_owned(),
        ));
    }
    if let Some(cached) = cached_members(&state, user.id, &jid).await? {
        return Ok(Json(cached));
    }
    let session = state
        .whatsapp
        .session(user.id)
        .ok_or_else(no_linked_session)?;
    if !session.state().is_linked() {
        return Err(no_linked_session());
    }
    let _flight = state.whatsapp_rosters.lock(user.id, &jid).await;
    if let Some(cached) = cached_members(&state, user.id, &jid).await? {
        return Ok(Json(cached));
    }
    match session.group_members(jid.clone()).await {
        Ok(raw) => {
            let mut members = Vec::with_capacity(raw.len());
            let mut hints = Vec::new();
            for raw_member in raw {
                if let Some(converted) = rosters::convert_member(raw_member) {
                    if let Some(hint) = converted.alias_hint {
                        hints.push(hint);
                    }
                    members.push(converted.member);
                }
            }
            for (lid_jid, pn_jid) in hints {
                store::upsert_alias(
                    &state.pool,
                    user.id,
                    &lid_jid,
                    &pn_jid,
                    AliasSource::GroupRoster,
                )
                .await?;
            }
            let fetched_at = store::save_roster(&state.pool, user.id, &jid, &members).await?;
            Ok(Json(WhatsAppMembers {
                state: WhatsAppMembersState::Ready,
                count: Some(members.len()),
                fetched_at: Some(fetched_at),
                error: None,
                members,
            }))
        }
        Err(WhatsAppError::NotLinked) => Err(no_linked_session()),
        Err(error) => {
            if matches!(error, WhatsAppError::NotConfigured) {
                return Err(no_linked_session());
            }
            Ok(Json(WhatsAppMembers {
                state: WhatsAppMembersState::Error,
                count: None,
                fetched_at: None,
                error: Some("could not load group members from WhatsApp".to_owned()),
                members: Vec::new(),
            }))
        }
    }
}

fn no_linked_session() -> AppError {
    AppError::Unavailable("no WhatsApp link is open: pair a phone first".to_owned())
}

/// The cached roster, only when its `roster_fetched_at` is inside the TTL.
async fn cached_members(
    state: &AppState,
    user_id: Uuid,
    jid: &Jid,
) -> Result<Option<WhatsAppMembers>, AppError> {
    let Some(entry) = store::roster(&state.pool, user_id, jid).await? else {
        return Ok(None);
    };
    if !rosters::roster_is_fresh(entry.fetched_at) {
        return Ok(None);
    }
    Ok(Some(WhatsAppMembers {
        state: WhatsAppMembersState::Ready,
        count: Some(entry.members.len()),
        fetched_at: entry.fetched_at,
        error: None,
        members: entry.members,
    }))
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
            tag_fallback: 0,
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
    let written_keys: Vec<(Jid, String)> = batches
        .iter()
        .flat_map(|(_, messages)| {
            messages
                .iter()
                .map(|message| (message.jid.clone(), message.message_id.clone()))
        })
        .collect();
    session.consume(&written_keys);
    store::set_status(&state.pool, connector_id, "connected", None).await?;

    Ok(WhatsAppImportReport {
        notes_created: written.notes_created,
        chats_imported,
        chats_skipped,
        media_skipped: written.media_skipped,
        tag_fallback: written.tag_fallback,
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

fn start_refresher(
    state: &AppState,
    user_id: Uuid,
    session: &std::sync::Arc<dyn WhatsAppSession>,
) -> bool {
    state
        .whatsapp_refresher
        .trigger(state.pool.clone(), user_id, std::sync::Arc::clone(session))
}

/// Persist live chat changes before starting the bounded directory refresher.
async fn save_chats_and_refresh(
    state: &AppState,
    user_id: Uuid,
    session: &std::sync::Arc<dyn WhatsAppSession>,
) -> Result<(), AppError> {
    let live = session.chats();
    if !live.is_empty() {
        let stored = store::chats(&state.pool, user_id).await?;
        if !chats_match(&live, &stored) {
            store::save_chats(&state.pool, user_id, &live).await?;
        }
    }
    start_refresher(state, user_id, session);
    Ok(())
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
    let mut should_refresh = false;
    if !live.is_empty() && !chats_match(&live, &stored) {
        store::save_chats(&state.pool, user_id, &live).await?;
        should_refresh = true;
    }
    // Every known chat stays listed: stored chats survive a missing live entry
    // and a live entry refreshes the stored one, never dropping it.
    let mut directory: Vec<DirectoryChat> = stored
        .iter()
        .map(|chat| DirectoryChat {
            jid: chat.jid.clone(),
            display_name: chat.display_name.clone(),
            is_group: chat.is_group,
            allowed: row.allowlist.permits(&chat.jid),
        })
        .collect();
    for chat in &live {
        if let Some(existing) = directory
            .iter_mut()
            .find(|candidate| candidate.jid == chat.jid)
        {
            if chat.display_name.is_some() {
                existing.display_name = chat.display_name.clone();
            }
            existing.is_group = chat.is_group;
        } else {
            directory.push(DirectoryChat {
                jid: chat.jid.clone(),
                display_name: chat.display_name.clone(),
                is_group: chat.is_group,
                allowed: row.allowlist.permits(&chat.jid),
            });
        }
    }
    let stored_aliases = store::aliases(&state.pool, user_id).await?;
    let aliases: Vec<AliasMapping> = stored_aliases
        .into_iter()
        .map(|alias| AliasMapping {
            lid_allowed: row.allowlist.permits(&alias.lid_jid),
            pn_allowed: row.allowlist.permits(&alias.pn_jid),
            lid_jid: alias.lid_jid,
            pn_jid: alias.pn_jid,
        })
        .collect();
    let rosters = store::rosters(&state.pool, user_id).await?;
    let mut chats: Vec<WhatsAppChatIdentity> =
        identity::merge_identities(&directory, &aliases, &rosters);

    // Per-chat backlog size, so the client can show what is waiting without
    // pulling the messages themselves.
    let buffered = session
        .as_ref()
        .map(|session| session.peek())
        .unwrap_or_default();
    for chat in &mut chats {
        let waiting = buffered
            .iter()
            .filter(|message| {
                chat.aliases
                    .iter()
                    .any(|alias| alias == message.jid.as_str())
            })
            .count();
        chat.buffered_messages = waiting;
    }
    let imported = store::imported_messages(&state.pool, user_id).await?;
    let archived = store::archived_messages(&state.pool, user_id).await?;
    identity::apply_message_counts(&mut chats, &imported, &buffered, &archived);
    // Durable per-chat jobs are attached by identity id, falling back to an
    // alias match so a job enqueued under one alias reports on the merged row.
    let jobs = store::backfill_jobs(&state.pool, user_id).await?;
    for chat in &mut chats {
        let job = jobs
            .iter()
            .find(|job| job.identity_id == chat.id)
            .or_else(|| {
                jobs.iter()
                    .find(|job| chat.aliases.iter().any(|alias| alias == &job.current_jid))
            });
        if let Some(job) = job {
            chat.backfill = WhatsAppChatBackfill {
                state: job.state.clone(),
                pages: job.pages.max(0) as usize,
                added: job.added.max(0) as usize,
                last_error: if job.state == "error" {
                    job.last_error.clone()
                } else {
                    None
                },
            };
        }
    }
    let pending = identity::pending_resolution(&directory, &aliases);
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
        should_refresh = true;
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
    if should_refresh && let Some(session) = session.as_ref() {
        start_refresher(state, user_id, session);
    }
    let enrichment = WhatsAppEnrichment {
        pending,
        running: state.whatsapp_refresher.is_running(user_id),
    };
    let sync = store::history_sync(&state.pool, user_id)
        .await?
        .unwrap_or_default();
    let history_sync = WhatsAppHistorySync {
        state: sync.state,
        percent: sync.percent.clamp(0, 100) as u8,
        messages_received: sync.messages_received.max(0) as usize,
        chats_received: sync.chats_received.max(0) as usize,
        last_error: sync.last_error,
    };

    Ok(WhatsAppStatus {
        state: link_state(state_snapshot),
        disclosure: WHATSAPP_DISCLOSURE.to_owned(),
        allowlist: row.allowlist.jids().iter().map(Jid::to_string).collect(),
        chats,
        last_sync_at: row.last_sync_at,
        last_error,
        enrichment,
        history_sync,
    })
}

/// Merge every chat this account knows about: stored snapshot, live session,
/// buffered messages and (when enqueuing) allowlist entries. Alias rows and
/// cached rosters fold LID/PN pairs into one identity.
async fn directory_identities(
    pool: &sqlx::PgPool,
    user_id: Uuid,
    row: &store::ConnectorRow,
    live: &[ChatSummary],
    buffered: &[BufferedMessage],
    include_allowlist: bool,
) -> Result<Vec<WhatsAppChatIdentity>, AppError> {
    directory_identities_for(
        pool,
        user_id,
        &row.allowlist,
        live,
        buffered,
        include_allowlist,
    )
    .await
}

async fn directory_identities_for(
    pool: &sqlx::PgPool,
    user_id: Uuid,
    allowlist: &AllowList,
    live: &[ChatSummary],
    buffered: &[BufferedMessage],
    include_allowlist: bool,
) -> Result<Vec<WhatsAppChatIdentity>, AppError> {
    let mut by_jid: HashMap<Jid, DirectoryChat> = HashMap::new();
    for chat in store::chats(pool, user_id).await? {
        by_jid.insert(
            chat.jid.clone(),
            DirectoryChat {
                allowed: allowlist.permits(&chat.jid),
                jid: chat.jid,
                display_name: chat.display_name,
                is_group: chat.is_group,
            },
        );
    }
    for chat in live {
        by_jid.insert(
            chat.jid.clone(),
            DirectoryChat {
                allowed: allowlist.permits(&chat.jid),
                jid: chat.jid.clone(),
                display_name: chat.display_name.clone(),
                is_group: chat.is_group,
            },
        );
    }
    for message in buffered {
        by_jid
            .entry(message.jid.clone())
            .or_insert_with(|| DirectoryChat {
                allowed: allowlist.permits(&message.jid),
                is_group: message.jid.is_group(),
                jid: message.jid.clone(),
                display_name: None,
            });
    }
    if include_allowlist {
        for jid in allowlist.jids() {
            by_jid.entry(jid.clone()).or_insert_with(|| DirectoryChat {
                allowed: true,
                is_group: jid.is_group(),
                jid,
                display_name: None,
            });
        }
    }
    let directory: Vec<DirectoryChat> = by_jid.into_values().collect();
    let stored_aliases = store::aliases(pool, user_id).await?;
    let aliases: Vec<AliasMapping> = stored_aliases
        .into_iter()
        .map(|alias| AliasMapping {
            lid_allowed: allowlist.permits(&alias.lid_jid),
            pn_allowed: allowlist.permits(&alias.pn_jid),
            lid_jid: alias.lid_jid,
            pn_jid: alias.pn_jid,
        })
        .collect();
    let rosters = store::rosters(pool, user_id).await?;
    Ok(identity::merge_identities(&directory, &aliases, &rosters))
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
