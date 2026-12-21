//! Import jobs (T35): the phase rows, the needs-attention issues and the
//! cancel boundary an import runs behind.
//!
//! `POST /api/v1/connectors/{id}/import` records a job here and answers with its
//! id; [`run`] then walks connect -> import -> summarize in this process. The
//! import phase calls the connector once per item so a cancel lands on an item
//! boundary, with every row it already wrote committed by the connector's own
//! transaction.

use serde_json::json;
use sqlx::PgPool;
use strands_api_types::{
    ImportJob, ImportJobIssue, ImportJobIssueLevel, ImportJobPhase, ImportJobPhaseName,
    ImportJobPhaseState, ImportJobStatus,
};
use strands_core::connector::Connector;
use strands_core::{ImportOutcome, JobIssueLevel, JobKind, JobPhase, JobPhaseState, JobState};
use uuid::Uuid;

use crate::error::AppError;

/// The three phases every import job reports, in execution order.
const PHASES: [JobPhase; 3] = [JobPhase::Connect, JobPhase::Import, JobPhase::Summarize];

/// Record a queued import job with its three empty phase rows; returns its id.
pub async fn enqueue(
    pool: &PgPool,
    user: Uuid,
    connector: &str,
    container: Option<&str>,
    item_keys: &[String],
) -> Result<Uuid, AppError> {
    let mut tx = pool.begin().await?;
    let job_id = insert_job(&mut tx, user, connector, container, item_keys).await?;
    tx.commit().await?;
    Ok(job_id)
}

/// Record a job, or join the connector's active one. Returns the id and whether
/// this call created a fresh job the caller must start.
pub async fn enqueue_or_join(
    pool: &PgPool,
    user: Uuid,
    connector: &str,
    container: Option<&str>,
    item_keys: &[String],
) -> Result<(Uuid, bool), AppError> {
    let mut tx = pool.begin().await?;
    let lock_key = format!("{connector}:{user}");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .execute(&mut *tx)
        .await?;
    let active: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM jobs WHERE user_id = $1 AND connector = $2 \
           AND state IN ('queued'::job_state, 'running'::job_state) \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(user)
    .bind(connector)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(job_id) = active {
        tx.commit().await?;
        return Ok((job_id, false));
    }
    let job_id = insert_job(&mut tx, user, connector, container, item_keys).await?;
    tx.commit().await?;
    Ok((job_id, true))
}

async fn insert_job(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: Uuid,
    connector: &str,
    container: Option<&str>,
    item_keys: &[String],
) -> Result<Uuid, sqlx::Error> {
    let job_id = Uuid::new_v4();
    let payload = json!({ "item_keys": item_keys, "container": container }).to_string();

    sqlx::query(
        "INSERT INTO jobs (id, user_id, kind, payload, state, connector, container) \
         VALUES ($1, $2, $3, $4::jsonb, $5, $6, $7)",
    )
    .bind(job_id)
    .bind(user)
    .bind(JobKind::Import)
    .bind(payload)
    .bind(JobState::Queued)
    .bind(connector)
    .bind(container)
    .execute(&mut **tx)
    .await?;

    for (position, phase) in PHASES.iter().enumerate() {
        let total = if *phase == JobPhase::Import {
            item_keys.len() as i32
        } else {
            0
        };
        sqlx::query(
            "INSERT INTO job_phases (id, job_id, user_id, phase, state, total, position) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(Uuid::new_v4())
        .bind(job_id)
        .bind(user)
        .bind(*phase)
        .bind(JobPhaseState::Pending)
        .bind(total)
        .bind(position as i32)
        .execute(&mut **tx)
        .await?;
    }
    Ok(job_id)
}

/// Run one queued job to a terminal state, recording anything that goes wrong.
pub async fn run(
    pool: &PgPool,
    connector: &dyn Connector,
    job_id: Uuid,
    user: Uuid,
    item_keys: &[String],
) {
    if let Err(error) = drive(pool, connector, job_id, user, item_keys).await {
        eprintln!("strands: import job {job_id} failed: {error}");
        if let Err(nested) = finish_failed(pool, job_id, user, &error.to_string()).await {
            eprintln!("strands: import job {job_id} could not record its failure: {nested}");
        }
    }
}

async fn drive(
    pool: &PgPool,
    connector: &dyn Connector,
    job_id: Uuid,
    user: Uuid,
    item_keys: &[String],
) -> Result<(), sqlx::Error> {
    if !begin(pool, job_id, user).await? {
        return Ok(());
    }

    set_phase(
        pool,
        job_id,
        user,
        JobPhase::Connect,
        JobPhaseState::Running,
    )
    .await?;
    if let Err(error) = connector.status(user).await {
        record_issue(pool, job_id, user, JobIssueLevel::Error, &error.0, None).await?;
        set_phase(pool, job_id, user, JobPhase::Connect, JobPhaseState::Failed).await?;
        set_state(pool, job_id, user, JobState::Failed).await?;
        return Ok(());
    }
    set_phase(
        pool,
        job_id,
        user,
        JobPhase::Connect,
        JobPhaseState::Completed,
    )
    .await?;

    set_phase(pool, job_id, user, JobPhase::Import, JobPhaseState::Running).await?;
    let mut done = 0;
    let mut imported = 0;
    for item_key in item_keys {
        if is_cancelled(pool, job_id, user).await? {
            set_phase(
                pool,
                job_id,
                user,
                JobPhase::Import,
                JobPhaseState::Cancelled,
            )
            .await?;
            set_state(pool, job_id, user, JobState::Cancelled).await?;
            return Ok(());
        }

        match connector.import(user, vec![item_key.clone()]).await {
            Ok(results) => {
                for result in results {
                    match result.outcome {
                        ImportOutcome::Imported => imported += 1,
                        ImportOutcome::SkippedAlreadyImported => {}
                        ImportOutcome::Failed(reason) => {
                            record_issue(
                                pool,
                                job_id,
                                user,
                                JobIssueLevel::Error,
                                &reason,
                                Some(&result.item_key),
                            )
                            .await?;
                        }
                    }
                }
            }
            Err(error) => {
                record_issue(
                    pool,
                    job_id,
                    user,
                    JobIssueLevel::Error,
                    &error.0,
                    Some(item_key),
                )
                .await?;
            }
        }

        done += 1;
        set_counters(pool, job_id, user, done, imported).await?;
    }
    set_phase(
        pool,
        job_id,
        user,
        JobPhase::Import,
        JobPhaseState::Completed,
    )
    .await?;

    // T35 has no summarization step to run; the row exists so the view shows all three.
    set_phase(
        pool,
        job_id,
        user,
        JobPhase::Summarize,
        JobPhaseState::Running,
    )
    .await?;
    set_phase(
        pool,
        job_id,
        user,
        JobPhase::Summarize,
        JobPhaseState::Completed,
    )
    .await?;
    set_state(pool, job_id, user, JobState::Completed).await
}

/// Claim a queued job; false when it was cancelled before it started.
pub(crate) async fn begin(pool: &PgPool, job_id: Uuid, user: Uuid) -> Result<bool, sqlx::Error> {
    let claimed = sqlx::query(
        "UPDATE jobs SET state = $3, attempts = attempts + 1 \
         WHERE id = $1 AND user_id = $2 AND state = $4",
    )
    .bind(job_id)
    .bind(user)
    .bind(JobState::Running)
    .bind(JobState::Queued)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(claimed == 1)
}

pub(crate) async fn is_cancelled(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND user_id = $2 AND state = $3)",
    )
    .bind(job_id)
    .bind(user)
    .bind(JobState::Cancelled)
    .fetch_one(pool)
    .await
}

pub(crate) async fn set_phase(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
    phase: JobPhase,
    state: JobPhaseState,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE job_phases SET state = $4 WHERE job_id = $1 AND user_id = $2 AND phase = $3",
    )
    .bind(job_id)
    .bind(user)
    .bind(phase)
    .bind(state)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set_counters(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
    done: i32,
    imported: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH phase AS ( \
           UPDATE job_phases SET done = $4 \
           WHERE job_id = $1 AND user_id = $2 AND phase = $3 \
           RETURNING job_id) \
         UPDATE jobs SET imported = $5 WHERE id = $1 AND user_id = $2",
    )
    .bind(job_id)
    .bind(user)
    .bind(JobPhase::Import)
    .bind(done)
    .bind(imported)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn set_state(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
    state: JobState,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE jobs SET state = $3 WHERE id = $1 AND user_id = $2")
        .bind(job_id)
        .bind(user)
        .bind(state)
        .execute(pool)
        .await?;
    Ok(())
}

/// Mark a running job failed unless a cancel already won.
pub(crate) async fn fail_if_running(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE jobs SET state = $3 \
         WHERE id = $1 AND user_id = $2 AND state = 'running'::job_state",
    )
    .bind(job_id)
    .bind(user)
    .bind(JobState::Failed)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark a running job completed unless a cancel already won.
pub(crate) async fn complete_if_running(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE jobs SET state = $3 \
         WHERE id = $1 AND user_id = $2 AND state = 'running'::job_state",
    )
    .bind(job_id)
    .bind(user)
    .bind(JobState::Completed)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// Write both the phase progress and a connector-specific header counters.
pub(crate) async fn set_import_progress(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
    done: i32,
    imported: i32,
    notes_imported: i32,
    notes_media_skipped: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH phase AS ( \
           UPDATE job_phases SET done = $4 \
           WHERE job_id = $1 AND user_id = $2 AND phase = $3 \
           RETURNING job_id) \
         UPDATE jobs SET imported = $5, notes_imported = $6, notes_media_skipped = $7 \
         WHERE id = $1 AND user_id = $2",
    )
    .bind(job_id)
    .bind(user)
    .bind(JobPhase::Import)
    .bind(done)
    .bind(imported)
    .bind(notes_imported)
    .bind(notes_media_skipped)
    .execute(pool)
    .await?;
    Ok(())
}

/// Set one phase's counter row without touching the job header.
pub(crate) async fn set_phase_progress(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
    phase: JobPhase,
    done: i32,
    total: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE job_phases SET done = $4, total = $5 \
         WHERE job_id = $1 AND user_id = $2 AND phase = $3",
    )
    .bind(job_id)
    .bind(user)
    .bind(phase)
    .bind(done)
    .bind(total)
    .execute(pool)
    .await?;
    Ok(())
}

async fn finish_failed(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
    message: &str,
) -> Result<(), sqlx::Error> {
    record_issue(pool, job_id, user, JobIssueLevel::Error, message, None).await?;
    set_state(pool, job_id, user, JobState::Failed).await
}

pub(crate) async fn record_issue(
    pool: &PgPool,
    job_id: Uuid,
    user: Uuid,
    level: JobIssueLevel,
    message: &str,
    item_key: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO job_issues (id, job_id, user_id, level, message, item_key) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(Uuid::new_v4())
    .bind(job_id)
    .bind(user)
    .bind(level)
    .bind(message)
    .bind(item_key)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE jobs SET last_error = $3 WHERE id = $1 AND user_id = $2")
        .bind(job_id)
        .bind(user)
        .bind(message)
        .execute(pool)
        .await?;
    Ok(())
}

/// One job's header, phases and issues, scoped to `user` and `connector`.
pub async fn header(
    pool: &PgPool,
    user: Uuid,
    connector: &str,
    job_id: Uuid,
) -> Result<ImportJob, AppError> {
    // One snapshot for the header, phases and issues: a reader polling a live
    // import must not mix counters from before a commit with a phase state
    // written after it.
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;

    let job: Option<(JobState, i32, Option<String>, i32, i32)> = sqlx::query_as(
        "SELECT state, imported, container, notes_imported, notes_media_skipped FROM jobs \
         WHERE id = $1 AND user_id = $2 AND connector = $3",
    )
    .bind(job_id)
    .bind(user)
    .bind(connector)
    .fetch_optional(&mut *tx)
    .await?;
    let (state, imported, container, notes_imported, notes_media_skipped) =
        job.ok_or(AppError::NotFound)?;

    let phase_rows: Vec<(JobPhase, JobPhaseState, i32, i32)> = sqlx::query_as(
        "SELECT phase, state, done, total FROM job_phases \
         WHERE job_id = $1 AND user_id = $2 ORDER BY position",
    )
    .bind(job_id)
    .bind(user)
    .fetch_all(&mut *tx)
    .await?;
    let phases: Vec<ImportJobPhase> = phase_rows
        .into_iter()
        .map(|(phase, state, done, total)| ImportJobPhase {
            phase: phase_name(phase),
            state: phase_state(state),
            done,
            total,
        })
        .collect();

    let issue_rows: Vec<(JobIssueLevel, String, Option<String>, bool)> = sqlx::query_as(
        "SELECT level, message, item_key, resolved FROM job_issues \
         WHERE job_id = $1 AND user_id = $2 ORDER BY created_at, id",
    )
    .bind(job_id)
    .bind(user)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let issues: Vec<ImportJobIssue> = issue_rows
        .into_iter()
        .map(|(level, message, item_key, resolved)| ImportJobIssue {
            level: issue_level(level),
            message,
            item_key,
            resolved,
        })
        .collect();

    let needs_attention = issues
        .iter()
        .any(|issue| issue.level == ImportJobIssueLevel::Error && !issue.resolved);

    Ok(ImportJob {
        id: job_id,
        connector: connector.to_owned(),
        container,
        imported,
        notes_imported,
        notes_media_skipped,
        percent: percent(&phases, state),
        status: status(state, needs_attention),
        phases,
        issues,
    })
}

/// The newest job for this connector, so a reload can restore the view.
pub async fn latest(pool: &PgPool, user: Uuid, connector: &str) -> Result<ImportJob, AppError> {
    let job_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM jobs WHERE user_id = $1 AND connector = $2 \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(user)
    .bind(connector)
    .fetch_optional(pool)
    .await?;
    header(pool, user, connector, job_id.ok_or(AppError::NotFound)?).await
}

/// Ask the run to stop; the runner stops before its next item and keeps what
/// already landed. Cancelling a finished job answers with its current header.
pub async fn cancel(
    pool: &PgPool,
    user: Uuid,
    connector: &str,
    job_id: Uuid,
) -> Result<ImportJob, AppError> {
    sqlx::query(
        "UPDATE jobs SET state = 'cancelled'::job_state \
         WHERE id = $1 AND user_id = $2 AND connector = $3 \
           AND state IN ('queued'::job_state, 'running'::job_state)",
    )
    .bind(job_id)
    .bind(user)
    .bind(connector)
    .execute(pool)
    .await?;
    header(pool, user, connector, job_id).await
}

fn percent(phases: &[ImportJobPhase], state: JobState) -> u8 {
    let done: i32 = phases.iter().map(|phase| phase.done).sum();
    let total: i32 = phases.iter().map(|phase| phase.total).sum();
    if total <= 0 {
        return if state == JobState::Completed { 100 } else { 0 };
    }
    ((done * 100 / total).clamp(0, 100)) as u8
}

fn status(state: JobState, needs_attention: bool) -> ImportJobStatus {
    match state {
        JobState::Cancelled => ImportJobStatus::Cancelled,
        JobState::Failed => ImportJobStatus::NeedsAttention,
        JobState::Completed if needs_attention => ImportJobStatus::NeedsAttention,
        JobState::Completed => ImportJobStatus::Done,
        JobState::Queued | JobState::Running => ImportJobStatus::Importing,
    }
}

fn phase_name(phase: JobPhase) -> ImportJobPhaseName {
    match phase {
        JobPhase::Connect => ImportJobPhaseName::Connect,
        JobPhase::Import => ImportJobPhaseName::Import,
        JobPhase::Summarize => ImportJobPhaseName::Summarize,
    }
}

fn phase_state(state: JobPhaseState) -> ImportJobPhaseState {
    match state {
        JobPhaseState::Pending => ImportJobPhaseState::Pending,
        JobPhaseState::Running => ImportJobPhaseState::Running,
        JobPhaseState::Completed => ImportJobPhaseState::Completed,
        JobPhaseState::Failed => ImportJobPhaseState::Failed,
        JobPhaseState::Cancelled => ImportJobPhaseState::Cancelled,
    }
}

fn issue_level(level: JobIssueLevel) -> ImportJobIssueLevel {
    match level {
        JobIssueLevel::Warn => ImportJobIssueLevel::Warn,
        JobIssueLevel::Error => ImportJobIssueLevel::Error,
    }
}
