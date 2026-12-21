//! Import job DTOs (T35): the handle `POST .../import` now answers with, and
//! the job view that `GET .../jobs/{job_id}` and `GET .../jobs/latest` return.
//!
//! The header carries what a page needs to draw a status pill and a progress
//! bar (connector, container, landed count, percent); the phases and issues
//! carry the rows underneath it, so a reload rebuilds the whole view from one
//! read instead of replaying the import.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// `POST /api/v1/connectors/{connector}/import` body (T35).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportJobRequest {
    /// The preview keys to import, in the order the user selected them.
    pub item_keys: Vec<String>,
    /// Container the keys came from, when the client knows which one it was.
    #[serde(default)]
    pub container: Option<String>,
}

/// `POST .../import` answer: the job the work now runs under (T35).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportJobAccepted {
    pub job_id: Uuid,
}

/// The pill the job view shows (T35).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportJobStatus {
    /// Queued or running.
    Importing,
    /// Finished, but at least one item needs a human.
    NeedsAttention,
    /// Finished with nothing left to look at.
    Done,
    /// Stopped by the user; what landed before the stop stayed imported.
    Cancelled,
}

/// One of the three phases every import job reports (T35).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportJobPhaseName {
    Connect,
    Import,
    Summarize,
}

/// How far one phase got (T35).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportJobPhaseState {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// One phase row: state plus the counters the view draws its bar from (T35).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportJobPhase {
    pub phase: ImportJobPhaseName,
    pub state: ImportJobPhaseState,
    pub done: i32,
    pub total: i32,
}

/// One needs-attention row: an item the job could not import (T35).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportJobIssue {
    pub level: ImportJobIssueLevel,
    pub message: String,
    pub item_key: Option<String>,
    pub resolved: bool,
}

/// Severity of a job issue; `error` is what turns the pill needs_attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportJobIssueLevel {
    Warn,
    Error,
}

/// A whole job: header, phases and issues (T35).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportJob {
    pub id: Uuid,
    /// Connector id the job belongs to, echoing the request path.
    pub connector: String,
    /// Container the imported keys came from, when the client named one.
    pub container: Option<String>,
    /// Items this job wrote; stays put when the job is cancelled.
    pub imported: i32,
    /// Notes this job inserted, for the import final report.
    #[serde(default)]
    pub notes_imported: i32,
    /// Attachment-only messages skipped because attachments are not downloaded.
    #[serde(default)]
    pub notes_media_skipped: i32,
    /// Share of the job's item counters that is done, 0-100.
    pub percent: u8,
    pub status: ImportJobStatus,
    pub phases: Vec<ImportJobPhase>,
    pub issues: Vec<ImportJobIssue>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_round_trips_through_json() {
        let job = ImportJob {
            id: Uuid::from_u128(7),
            connector: "whatsapp".to_owned(),
            container: Some("Family".to_owned()),
            imported: 2,
            notes_imported: 5,
            notes_media_skipped: 1,
            percent: 50,
            status: ImportJobStatus::NeedsAttention,
            phases: vec![ImportJobPhase {
                phase: ImportJobPhaseName::Import,
                state: ImportJobPhaseState::Completed,
                done: 4,
                total: 4,
            }],
            issues: vec![ImportJobIssue {
                level: ImportJobIssueLevel::Error,
                message: "media expired".to_owned(),
                item_key: Some("whatsapp/Family/9".to_owned()),
                resolved: false,
            }],
        };
        let json = serde_json::to_string(&job).expect("serialize");
        let back: ImportJob = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(job, back);
        assert!(
            json.contains("\"needs_attention\""),
            "status pill is snake_case on the wire: {json}"
        );
    }

    #[test]
    fn older_job_json_defaults_the_new_note_counters() {
        let json = serde_json::json!({
            "id": Uuid::from_u128(7),
            "connector": "whatsapp",
            "container": null,
            "imported": 2,
            "percent": 50,
            "status": "done",
            "phases": [],
            "issues": []
        });
        let job: ImportJob = serde_json::from_value(json).expect("deserialize older job");
        assert_eq!(job.notes_imported, 0);
        assert_eq!(job.notes_media_skipped, 0);
    }

    #[test]
    fn request_treats_a_missing_container_as_none() {
        let request: ImportJobRequest =
            serde_json::from_str(r#"{"item_keys":["a"]}"#).expect("deserialize");
        assert_eq!(request.item_keys, vec!["a".to_owned()]);
        assert_eq!(request.container, None);
    }
}
