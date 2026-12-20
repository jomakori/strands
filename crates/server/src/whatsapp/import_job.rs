//! The WhatsApp import runner (T5): connect/sync, then write each selected
//! identity's buffered messages with per-chat errors recorded as job issues.

use std::collections::HashSet;
use std::sync::Arc;

use strands_core::{JobIssueLevel, JobPhase, JobPhaseState};
use uuid::Uuid;

use crate::app::AppState;
use crate::connectors::jobs;
use crate::error::AppError;

use super::bridge::{AllowList, Jid, WhatsAppSession, select};
use super::store::StoredChat;

/// Run one WhatsApp import job to a terminal state, keeping every note already
/// written if a later chat fails or the user cancels.
pub async fn run(state: AppState, job_id: Uuid, user_id: Uuid, item_keys: Vec<String>) {
    if let Err(error) = drive(&state, job_id, user_id, &item_keys).await {
        eprintln!("strands: whatsapp import job {job_id} failed: {error:?}");
        let message = "the WhatsApp import job could not finish";
        if let Err(nested) = jobs::record_issue(
            &state.pool,
            job_id,
            user_id,
            JobIssueLevel::Error,
            message,
            None,
        )
        .await
        {
            eprintln!(
                "strands: whatsapp import job {job_id} could not record its failure: {nested}"
            );
        }
        if let Err(nested) = jobs::fail_if_running(&state.pool, job_id, user_id).await {
            eprintln!("strands: whatsapp import job {job_id} could not mark its state: {nested}");
        }
    }
}

async fn drive(
    state: &AppState,
    job_id: Uuid,
    user_id: Uuid,
    item_keys: &[String],
) -> Result<(), AppError> {
    if !jobs::begin(&state.pool, job_id, user_id).await? {
        return Ok(());
    }

    jobs::set_phase(
        &state.pool,
        job_id,
        user_id,
        JobPhase::Connect,
        JobPhaseState::Running,
    )
    .await?;
    let session = match connect(state, user_id).await {
        Ok(session) => session,
        Err(message) => {
            jobs::record_issue(
                &state.pool,
                job_id,
                user_id,
                JobIssueLevel::Error,
                &message,
                None,
            )
            .await?;
            jobs::set_phase(
                &state.pool,
                job_id,
                user_id,
                JobPhase::Connect,
                JobPhaseState::Failed,
            )
            .await?;
            jobs::fail_if_running(&state.pool, job_id, user_id).await?;
            return Ok(());
        }
    };
    jobs::set_phase(
        &state.pool,
        job_id,
        user_id,
        JobPhase::Connect,
        JobPhaseState::Completed,
    )
    .await?;

    if jobs::is_cancelled(&state.pool, job_id, user_id).await? {
        jobs::set_phase(
            &state.pool,
            job_id,
            user_id,
            JobPhase::Import,
            JobPhaseState::Cancelled,
        )
        .await?;
        return Ok(());
    }

    jobs::set_phase(
        &state.pool,
        job_id,
        user_id,
        JobPhase::Import,
        JobPhaseState::Running,
    )
    .await?;
    let row = super::store::connector(&state.pool, user_id).await?;
    let category_id = match super::current_category(&state.pool, user_id).await {
        Ok(category_id) => category_id,
        Err(error) => {
            let message = safe_error(&error, "create a category before importing");
            jobs::record_issue(
                &state.pool,
                job_id,
                user_id,
                JobIssueLevel::Error,
                &message,
                None,
            )
            .await?;
            jobs::set_phase(
                &state.pool,
                job_id,
                user_id,
                JobPhase::Import,
                JobPhaseState::Failed,
            )
            .await?;
            jobs::fail_if_running(&state.pool, job_id, user_id).await?;
            return Ok(());
        }
    };
    let buffered = session.peek();
    let live = session.chats();
    let identities =
        super::directory_identities(&state.pool, user_id, &row, &live, &buffered, true).await?;
    let stored = super::store::chats(&state.pool, user_id).await?;

    let mut done = 0i32;
    let mut imported = 0i32;
    let mut notes_imported = 0i32;
    let mut notes_media_skipped = 0i32;
    let mut handled: HashSet<&str> = HashSet::new();

    for item_key in item_keys {
        if jobs::is_cancelled(&state.pool, job_id, user_id).await? {
            record_media_skip(&state.pool, job_id, user_id, notes_media_skipped).await?;
            jobs::set_phase(
                &state.pool,
                job_id,
                user_id,
                JobPhase::Import,
                JobPhaseState::Cancelled,
            )
            .await?;
            return Ok(());
        }

        let Some(identity) = identities
            .iter()
            .find(|identity| matches_item_key(identity, item_key))
        else {
            jobs::record_issue(
                &state.pool,
                job_id,
                user_id,
                JobIssueLevel::Error,
                "this chat is no longer in the WhatsApp directory",
                Some(item_key),
            )
            .await?;
            done += 1;
            jobs::set_import_progress(
                &state.pool,
                job_id,
                user_id,
                done,
                imported,
                notes_imported,
                notes_media_skipped,
            )
            .await?;
            continue;
        };
        if !handled.insert(identity.id.as_str()) {
            done += 1;
            jobs::set_import_progress(
                &state.pool,
                job_id,
                user_id,
                done,
                imported,
                notes_imported,
                notes_media_skipped,
            )
            .await?;
            continue;
        }

        let mut allowed = AllowList::empty();
        for alias in &identity.aliases {
            if let Ok(jid) = Jid::parse(alias)
                && row.allowlist.permits(&jid)
            {
                allowed.insert(jid);
            }
        }
        let selection = select(buffered.iter().cloned(), &allowed);
        let batches: Vec<(StoredChat, Vec<super::bridge::BufferedMessage>)> = selection
            .allowed
            .into_iter()
            .map(|(jid, messages)| {
                let chat = stored
                    .iter()
                    .find(|chat| chat.jid == jid)
                    .cloned()
                    .unwrap_or_else(|| StoredChat {
                        is_group: jid.is_group(),
                        jid,
                        display_name: None,
                        imported_through: None,
                    });
                (chat, messages)
            })
            .collect();

        if !batches.is_empty() {
            match super::store::write_messages(
                &state.pool,
                state.tagger.as_ref(),
                user_id,
                category_id,
                &batches,
            )
            .await
            {
                Ok(written) => {
                    let written_keys: Vec<(Jid, String)> = batches
                        .iter()
                        .flat_map(|(_, messages)| {
                            messages
                                .iter()
                                .map(|message| (message.jid.clone(), message.message_id.clone()))
                        })
                        .collect();
                    session.consume(&written_keys);
                    imported += 1;
                    notes_imported += written.notes_created as i32;
                    notes_media_skipped += written.media_skipped as i32;
                    if written.tag_fallback > 0 {
                        let message = format!(
                            "AI classification unavailable for {} messages — filed under Inbox",
                            written.tag_fallback
                        );
                        jobs::record_issue(
                            &state.pool,
                            job_id,
                            user_id,
                            JobIssueLevel::Warn,
                            &message,
                            Some(item_key),
                        )
                        .await?;
                    }
                }
                Err(error) => {
                    let message = safe_error(&error, "could not save this chat's messages");
                    jobs::record_issue(
                        &state.pool,
                        job_id,
                        user_id,
                        JobIssueLevel::Error,
                        &message,
                        Some(item_key),
                    )
                    .await?;
                }
            }
        }

        done += 1;
        jobs::set_import_progress(
            &state.pool,
            job_id,
            user_id,
            done,
            imported,
            notes_imported,
            notes_media_skipped,
        )
        .await?;
    }

    record_media_skip(&state.pool, job_id, user_id, notes_media_skipped).await?;

    if jobs::is_cancelled(&state.pool, job_id, user_id).await? {
        jobs::set_phase(
            &state.pool,
            job_id,
            user_id,
            JobPhase::Import,
            JobPhaseState::Cancelled,
        )
        .await?;
        return Ok(());
    }
    jobs::set_phase(
        &state.pool,
        job_id,
        user_id,
        JobPhase::Import,
        JobPhaseState::Completed,
    )
    .await?;

    // Tagging runs inside `write_messages`, so the progress row reports the
    // classified notes before the phase closes.
    jobs::set_phase(
        &state.pool,
        job_id,
        user_id,
        JobPhase::Summarize,
        JobPhaseState::Running,
    )
    .await?;
    jobs::set_phase_progress(
        &state.pool,
        job_id,
        user_id,
        JobPhase::Summarize,
        notes_imported,
        notes_imported,
    )
    .await?;
    if jobs::is_cancelled(&state.pool, job_id, user_id).await? {
        jobs::set_phase(
            &state.pool,
            job_id,
            user_id,
            JobPhase::Summarize,
            JobPhaseState::Cancelled,
        )
        .await?;
        return Ok(());
    }
    jobs::set_phase(
        &state.pool,
        job_id,
        user_id,
        JobPhase::Summarize,
        JobPhaseState::Completed,
    )
    .await?;

    let completed = jobs::complete_if_running(&state.pool, job_id, user_id).await?;
    if !completed {
        jobs::set_phase(
            &state.pool,
            job_id,
            user_id,
            JobPhase::Summarize,
            JobPhaseState::Cancelled,
        )
        .await?;
        return Ok(());
    }
    Ok(())
}

async fn connect(state: &AppState, user_id: Uuid) -> Result<Arc<dyn WhatsAppSession>, String> {
    let row = super::store::connector(&state.pool, user_id)
        .await
        .map_err(|_| "could not read the WhatsApp link state".to_owned())?;
    let mut session = state.whatsapp.session(user_id);
    if session.is_none() {
        match super::reopen_parked(state, user_id, row.id, state.whatsapp_cipher.as_deref()).await {
            Ok(Some(live)) => session = Some(live),
            Ok(None) => {}
            Err(_) => return Err("the stored WhatsApp session could not be reopened".to_owned()),
        }
    }
    let Some(session) = session else {
        return Err("no WhatsApp link is open: pair a phone first".to_owned());
    };
    if !session.state().is_linked() {
        return Err(match session.state() {
            super::bridge::LinkState::Failed { reason } => {
                format!("the WhatsApp bridge stopped: {reason}")
            }
            _ => "no WhatsApp link is open: pair a phone first".to_owned(),
        });
    }

    if let Err(error) = session.sync().await {
        let message = format!("could not sync with WhatsApp: {error}");
        let _ = super::store::set_status(&state.pool, row.id, "error", Some(&message)).await;
        return Err(message);
    }
    let live = session.chats();
    if !live.is_empty() {
        let stored = super::store::chats(&state.pool, user_id)
            .await
            .map_err(|_| "could not read the stored WhatsApp chats".to_owned())?;
        if !super::chats_match(&live, &stored) {
            super::store::save_chats(&state.pool, user_id, &live)
                .await
                .map_err(|_| "could not save the WhatsApp chat list".to_owned())?;
        }
    }
    super::start_refresher(state, user_id, &session);
    let _ = super::store::set_status(&state.pool, row.id, "connected", None).await;
    Ok(session)
}

async fn record_media_skip(
    pool: &sqlx::PgPool,
    job_id: Uuid,
    user_id: Uuid,
    skipped: i32,
) -> Result<(), sqlx::Error> {
    if skipped > 0 {
        let message =
            format!("{skipped} attachment-only messages skipped (attachments are not downloaded)");
        jobs::record_issue(pool, job_id, user_id, JobIssueLevel::Warn, &message, None).await?;
    }
    Ok(())
}

fn matches_item_key(identity: &strands_api_types::WhatsAppChatIdentity, item_key: &str) -> bool {
    if identity.id == item_key {
        return true;
    }
    if let Some(jid) = item_key.strip_prefix("jid:") {
        return identity.aliases.iter().any(|alias| alias == jid);
    }
    if let Some(digits) = item_key.strip_prefix("pn:") {
        return identity
            .aliases
            .iter()
            .any(|alias| alias == &format!("{digits}@s.whatsapp.net"));
    }
    if let Some(digits) = item_key.strip_prefix("lid:") {
        return identity
            .aliases
            .iter()
            .any(|alias| alias == &format!("{digits}@lid"));
    }
    false
}

fn safe_error(error: &AppError, fallback: &str) -> String {
    match error {
        AppError::BadRequest(message) | AppError::Unavailable(message) => message.clone(),
        AppError::Internal { .. } => fallback.to_owned(),
        _ => fallback.to_owned(),
    }
}
