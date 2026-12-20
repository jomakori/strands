//! WhatsApp import progress (T6): a route-persistent dialog that polls the
//! server job, can minimize to a pill, and restores after a reload.

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;
use serde::{Deserialize, Serialize};
use strands_api_types::{
    ImportJob, ImportJobAccepted, ImportJobIssue, ImportJobIssueLevel, ImportJobPhase,
    ImportJobPhaseName, ImportJobPhaseState, ImportJobStatus,
};
use uuid::Uuid;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::api::{self, ApiError};
use crate::routes::Route;
use crate::state;

/// The polling cadence while a job is importing.
const JOB_POLL: u32 = 1_000;

/// Where the dialog remembers which job to restore.
pub const STORAGE_KEY: &str = "strands.whatsapp.import.job";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct StoredJob {
    job_id: Uuid,
    minimized: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    dismissed: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The shared job state, provided above the router so every screen and the
/// dialog itself read the same job.
#[derive(Clone, Copy, PartialEq)]
pub struct WhatsAppImport {
    job_id: Signal<Option<Uuid>>,
    job: Signal<Option<ImportJob>>,
    minimized: Signal<bool>,
    busy: Signal<bool>,
    polling: Signal<bool>,
    notice: Signal<Option<String>>,
}

impl WhatsAppImport {
    pub fn job_id(self) -> Option<Uuid> {
        (self.job_id)()
    }

    pub fn job(self) -> Option<ImportJob> {
        (self.job)()
    }

    pub fn minimized(self) -> bool {
        (self.minimized)()
    }

    pub fn busy(self) -> bool {
        (self.busy)()
    }

    fn polling(self) -> bool {
        (self.polling)()
    }

    pub fn notice(self) -> Option<String> {
        (self.notice)()
    }

    /// Begin following a newly accepted job.
    pub fn start(mut self, accepted: ImportJobAccepted) {
        self.job_id.set(Some(accepted.job_id));
        self.job.set(None);
        self.minimized.set(false);
        self.busy.set(false);
        self.notice.set(None);
        let _ = write_stored(Some(&StoredJob {
            job_id: accepted.job_id,
            minimized: false,
            dismissed: false,
        }));
    }

    fn adopt(mut self, job: ImportJob, minimized: bool) {
        let id = job.id;
        self.job_id.set(Some(id));
        self.job.set(Some(job));
        self.minimized.set(minimized);
        self.busy.set(false);
        self.notice.set(None);
        let _ = write_stored(Some(&StoredJob {
            job_id: id,
            minimized,
            dismissed: false,
        }));
    }

    /// Collapse the dialog into the floating pill without losing the job.
    pub fn minimize(mut self) {
        self.minimized.set(true);
        if let Some(id) = self.job_id() {
            let _ = write_stored(Some(&StoredJob {
                job_id: id,
                minimized: true,
                dismissed: false,
            }));
        }
    }

    /// Open the dialog again from the pill.
    pub fn expand(mut self) {
        self.minimized.set(false);
        if let Some(id) = self.job_id() {
            let _ = write_stored(Some(&StoredJob {
                job_id: id,
                minimized: false,
                dismissed: false,
            }));
        }
    }

    /// Forget a finished job and remember that its result is dismissed.
    pub fn dismiss(mut self) {
        let dismissed_id = self.job_id().or_else(|| self.job().map(|job| job.id));
        self.job_id.set(None);
        self.job.set(None);
        self.minimized.set(false);
        self.busy.set(false);
        self.notice.set(None);
        match dismissed_id {
            Some(job_id) => {
                let _ = write_stored(Some(&StoredJob {
                    job_id,
                    minimized: false,
                    dismissed: true,
                }));
            }
            None => {
                let _ = write_stored(None);
            }
        }
    }

    fn cancel(mut self, job_id: Uuid) {
        if self.busy()
            || self.job_id().is_none()
            || self
                .job
                .read()
                .as_ref()
                .is_some_and(|job| is_terminal(job.status))
        {
            return;
        }
        self.busy.set(true);
        self.notice.set(None);
        let mut this = self;
        spawn(async move {
            let outcome = api::whatsapp_cancel_import_job(job_id).await;
            if this.job_id() != Some(job_id) {
                return;
            }
            match outcome {
                Ok(updated) => {
                    let minimized = this.minimized();
                    this.job.set(Some(updated));
                    this.notice.set(None);
                    let _ = write_stored(Some(&StoredJob {
                        job_id,
                        minimized,
                        dismissed: false,
                    }));
                }
                Err(error) => {
                    this.notice.set(Some(format!(
                        "Could not stop the import ({}).",
                        state::describe(&error)
                    )));
                }
            }
            this.busy.set(false);
        });
    }
}

enum RestoreAction {
    Show { minimized: bool },
    Suppressed,
}

/// Decide how the latest job opens; only an explicit dismissal suppresses it.
fn restore_action(latest: &ImportJob, stored: Option<&StoredJob>) -> RestoreAction {
    let same = stored.filter(|saved| saved.job_id == latest.id);
    if same.is_some_and(|saved| saved.dismissed) {
        return RestoreAction::Suppressed;
    }
    RestoreAction::Show {
        minimized: same.is_some_and(|saved| saved.minimized),
    }
}

/// The layer mounted above the router: it owns the job signals, restores the
/// latest job on load, polls while active, and draws the dialog or pill.
#[component]
pub fn WhatsAppImportHost() -> Element {
    let job_id = use_signal(|| None::<Uuid>);
    let job = use_signal(|| None::<ImportJob>);
    let minimized = use_signal(|| false);
    let busy = use_signal(|| false);
    let polling = use_signal(|| false);
    let notice = use_signal(|| None::<String>);
    let controller = WhatsAppImport {
        job_id,
        job,
        minimized,
        busy,
        polling,
        notice,
    };
    use_context_provider(|| controller);

    let wake = use_signal(|| 0_u32);
    let visibility = use_hook(move || Rc::new(RefCell::new(install_visibility_wake(wake))));
    use_drop(move || {
        if let Some(listener) = visibility.borrow_mut().take() {
            listener.release();
        }
    });
    use_effect(move || {
        let _ = wake();
        spawn(async move { poll_once(controller).await });
    });

    use_future(move || async move {
        let mut controller = controller;
        let stored = read_stored();
        match api::whatsapp_latest_import_job().await {
            Ok(latest) => match restore_action(&latest, stored.as_ref()) {
                RestoreAction::Show { minimized } => controller.adopt(latest, minimized),
                RestoreAction::Suppressed => {}
            },
            Err(ApiError::Status(404)) => {
                let _ = write_stored(None);
            }
            Err(error) => {
                if let Some(saved) = stored.filter(|saved| !saved.dismissed) {
                    controller.job_id.set(Some(saved.job_id));
                    controller.minimized.set(saved.minimized);
                    controller.notice.set(Some(format!(
                        "Could not restore the import progress ({}). Retrying.",
                        state::describe(&error)
                    )));
                }
            }
        }
    });

    use_future(move || async move {
        loop {
            TimeoutFuture::new(JOB_POLL).await;
            poll_once(controller).await;
        }
    });

    rsx! {
        Router::<Route> {}
        WhatsAppImportOverlay { controller }
    }
}

async fn poll_once(mut controller: WhatsAppImport) {
    if document_hidden() || controller.polling() {
        return;
    }
    let Some(id) = controller.job_id() else {
        return;
    };
    let already_terminal = controller
        .job
        .read()
        .as_ref()
        .is_some_and(|job| is_terminal(job.status));
    if already_terminal {
        return;
    }
    controller.polling.set(true);
    let outcome = api::whatsapp_import_job(id).await;
    controller.polling.set(false);
    match outcome {
        Ok(updated) => {
            if controller.job_id() != Some(id) {
                return;
            }
            let already_terminal = controller
                .job
                .read()
                .as_ref()
                .is_some_and(|job| is_terminal(job.status));
            if already_terminal && !is_terminal(updated.status) {
                return;
            }
            let status_terminal = is_terminal(updated.status);
            let minimized = controller.minimized();
            controller.job.set(Some(updated));
            controller.notice.set(None);
            let _ = write_stored(Some(&StoredJob {
                job_id: id,
                minimized,
                dismissed: false,
            }));
            if status_terminal {
                controller.busy.set(false);
            }
        }
        Err(ApiError::Status(404)) => {
            let terminal = controller
                .job
                .read()
                .as_ref()
                .is_some_and(|job| is_terminal(job.status));
            if controller.job_id() == Some(id) && !terminal {
                controller.job_id.set(None);
                controller.job.set(None);
                controller.minimized.set(false);
                controller.notice.set(None);
                let _ = write_stored(None);
            }
        }
        Err(error) => {
            let terminal = controller
                .job
                .read()
                .as_ref()
                .is_some_and(|job| is_terminal(job.status));
            if controller.job_id() == Some(id) && !terminal {
                controller.notice.set(Some(format!(
                    "Could not read import progress ({}). Retrying.",
                    state::describe(&error)
                )));
            }
        }
    }
}

#[component]
fn WhatsAppImportOverlay(controller: WhatsAppImport) -> Element {
    if controller.job_id().is_none() {
        return rsx! {};
    }
    let snapshot = controller.job();
    let minimized = controller.minimized();
    let percent = snapshot
        .as_ref()
        .map(|job| job.percent.min(100))
        .unwrap_or(0);
    let status = snapshot
        .as_ref()
        .map(|job| job.status)
        .unwrap_or(ImportJobStatus::Importing);

    if minimized {
        let pill_label = pill_label(status, percent);
        return rsx! {
            div { class: "wa-import-layer is-pill",
                button {
                    class: "wa-import-pill",
                    r#type: "button",
                    "data-testid": "wa-import-pill",
                    "data-status": status_key(status),
                    "aria-label": "Open WhatsApp import progress",
                    onclick: move |_| controller.expand(),
                    span { class: "wa-import-pill-dot", "aria-hidden": "true" }
                    span { "{pill_label}" }
                    span { class: "wa-import-pill-expand", "aria-hidden": "true", "Maximize" }
                }
            }
        };
    }

    let job_ref = snapshot.as_ref();
    let terminal = job_ref.is_some_and(|job| is_terminal(job.status));
    let title = "Importing WhatsApp chats";
    let status_text = status_label(status);
    let current = current_line(job_ref);
    let issues: Vec<ImportJobIssue> = job_ref.map(|job| job.issues.clone()).unwrap_or_default();
    let job_for_cancel = job_ref.map(|job| job.id);
    let notice = controller.notice();
    let busy = controller.busy();

    rsx! {
        div { class: "wa-import-layer",
            section {
                class: "wa-import-dialog",
                role: "dialog",
                "aria-modal": "false",
                "aria-label": "WhatsApp import",
                "data-testid": "wa-import-dialog",
                "data-status": status_key(status),
                header { class: "wa-import-head",
                    div { class: "wa-import-heading",
                        h2 { class: "wa-import-title", "{title}" }
                        span {
                            class: "wa-import-status",
                            role: "status",
                            "aria-live": "polite",
                            "data-testid": "wa-import-status",
                            "{status_text}"
                        }
                    }
                    button {
                        class: "wa-import-icon-button",
                        r#type: "button",
                        "data-testid": "wa-import-minimize",
                        "aria-label": "Minimize import progress",
                        onclick: move |_| controller.minimize(),
                        "Minimize"
                    }
                }

                if terminal {
                    if let Some(job) = job_ref {
                        FinalReport { job: job.clone() }
                    }
                } else {
                    div { class: "wa-import-progress",
                        div {
                            class: "wa-import-bar",
                            role: "progressbar",
                            "aria-label": "Import progress",
                            "aria-valuemin": "0",
                            "aria-valuemax": "100",
                            "aria-valuenow": "{percent}",
                            div { class: "wa-import-bar-fill", style: "width: {percent}%;" }
                        }
                        p {
                            class: "wa-import-current",
                            "aria-live": "polite",
                            "data-testid": "wa-import-current",
                            "{current}"
                        }
                        div { class: "wa-import-phases",
                            for (index, phase_name) in phase_order().into_iter().enumerate() {
                                {
                                    let phase = phase_of(job_ref, phase_name);
                                    let label = phase_label(phase_name);
                                    let phase_state = phase_state_label(phase.state);
                                    let row_state = phase_state_key(phase.state);
                                    let row_key = phase_key(phase_name);
                                    let fill = phase_percent(phase);
                                    rsx! {
                                        div {
                                            key: "{row_key}",
                                            class: "wa-import-phase is-{row_state}",
                                            "data-testid": "wa-import-phase",
                                            "data-phase": phase_key(phase_name),
                                            "data-state": row_state,
                                            span { class: "wa-import-phase-index", "{index + 1}" }
                                            span { class: "wa-import-phase-name", "{label}" }
                                            span { class: "wa-import-phase-state", "{phase_state}" }
                                            span { class: "wa-import-phase-count", "{phase.done} / {phase.total}" }
                                            div { class: "wa-import-phase-bar", "aria-hidden": "true",
                                                div { class: "wa-import-phase-bar-fill", style: "width: {fill}%;" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if !issues.is_empty() {
                    div { class: "wa-import-issues", "data-testid": "wa-import-issues",
                        for (index, issue) in issues.iter().enumerate() {
                            {
                                let level = match issue.level {
                                    ImportJobIssueLevel::Warn => "Warn",
                                    ImportJobIssueLevel::Error => "Error",
                                };
                                let class = match issue.level {
                                    ImportJobIssueLevel::Warn => "wa-import-issue is-warn",
                                    ImportJobIssueLevel::Error => "wa-import-issue is-error",
                                };
                                let data_level = match issue.level {
                                    ImportJobIssueLevel::Warn => "warn",
                                    ImportJobIssueLevel::Error => "error",
                                };
                                let issue_key = format!("{index}-{}", issue.message);
                                rsx! {
                                    div {
                                        key: "{issue_key}",
                                        class: "{class}",
                                        "data-testid": "wa-import-issue",
                                        "data-level": data_level,
                                        if issue.resolved {
                                            "resolved"
                                        }
                                        strong { "{level} · " }
                                        span { "{issue.message}" }
                                        if let Some(key) = issue.item_key.as_ref() {
                                            code { class: "wa-import-issue-key", "{key}" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if let Some(message) = notice {
                    p { class: "wa-import-notice", role: "alert", "data-testid": "wa-import-error", "{message}" }
                }

                footer { class: "wa-import-actions",
                    if terminal {
                        Link {
                            class: "button button-primary",
                            "data-testid": "wa-import-view",
                            to: Route::HomeView {},
                            "View imported"
                        }
                        Link {
                            class: "button",
                            "data-testid": "wa-import-settings",
                            to: Route::Settings {},
                            "Open settings"
                        }
                        if status == ImportJobStatus::NeedsAttention {
                            Link {
                                class: "button",
                                "data-testid": "wa-import-retry",
                                to: Route::ImportWizard { id: "whatsapp".to_owned() },
                                "Retry import"
                            }
                        }
                        button {
                            class: "button",
                            r#type: "button",
                            "data-testid": "wa-import-dismiss",
                            onclick: move |_| controller.dismiss(),
                            "Dismiss"
                        }
                    } else if let Some(job_id) = job_for_cancel {
                        button {
                            class: "button",
                            r#type: "button",
                            "data-testid": "wa-import-cancel",
                            disabled: busy,
                            onclick: move |_| controller.cancel(job_id),
                            if busy { "Stopping…" } else { "Stop import" }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn FinalReport(job: ImportJob) -> Element {
    let headline = match job.status {
        ImportJobStatus::Done => "Import complete",
        ImportJobStatus::NeedsAttention => "Import finished with issues",
        ImportJobStatus::Cancelled => "Import cancelled",
        ImportJobStatus::Importing => "Importing",
    };
    let issue_count = job.issues.len();
    rsx! {
        div { class: "wa-import-final", "data-testid": "wa-import-report",
            p { class: "wa-import-final-title", "{headline}" }
            dl { class: "wa-import-stats",
                div { class: "wa-import-stat",
                    dt { "Chats imported" }
                    dd { "data-testid": "wa-import-imported", "{job.imported}" }
                }
                div { class: "wa-import-stat",
                    dt { "Notes imported" }
                    dd { "data-testid": "wa-import-notes", "{job.notes_imported}" }
                }
                div { class: "wa-import-stat",
                    dt { "Media skipped" }
                    dd { "data-testid": "wa-import-media-skipped", "{job.notes_media_skipped}" }
                }
                div { class: "wa-import-stat",
                    dt { "Issues" }
                    dd { "data-testid": "wa-import-issue-count", "{issue_count}" }
                }
            }
            if job.status == ImportJobStatus::Done && job.imported == 0 {
                p { class: "wa-import-final-note",
                    "data-testid": "wa-import-empty",
                    "0 chats imported · nothing new to import"
                }
            }
            if job.status == ImportJobStatus::Cancelled && job.imported > 0 {
                p { class: "wa-import-final-note",
                    "Chats already imported were kept."
                }
            }
        }
    }
}

fn phase_order() -> [ImportJobPhaseName; 3] {
    [
        ImportJobPhaseName::Connect,
        ImportJobPhaseName::Import,
        ImportJobPhaseName::Summarize,
    ]
}

fn phase_of(job: Option<&ImportJob>, name: ImportJobPhaseName) -> ImportJobPhase {
    job.and_then(|job| job.phases.iter().find(|phase| phase.phase == name))
        .copied()
        .unwrap_or(ImportJobPhase {
            phase: name,
            state: ImportJobPhaseState::Pending,
            done: 0,
            total: 0,
        })
}

fn phase_percent(phase: ImportJobPhase) -> u8 {
    if phase.total <= 0 {
        return if phase.state == ImportJobPhaseState::Completed {
            100
        } else {
            0
        };
    }
    let done = i64::from(phase.done.clamp(0, phase.total));
    let total = i64::from(phase.total);
    ((done * 100) / total).clamp(0, 100) as u8
}

fn current_line(job: Option<&ImportJob>) -> String {
    let Some(job) = job else {
        return "Waiting for import progress…".to_owned();
    };
    let Some(phase) = job
        .phases
        .iter()
        .find(|phase| phase.state == ImportJobPhaseState::Running)
    else {
        return if is_terminal(job.status) {
            "Finished".to_owned()
        } else {
            "Waiting for the next phase…".to_owned()
        };
    };
    let index = match phase.phase {
        ImportJobPhaseName::Connect => 1,
        ImportJobPhaseName::Import => 2,
        ImportJobPhaseName::Summarize => 3,
    };
    format!(
        "Phase {index} of 3 · {} · {} / {}",
        phase_label(phase.phase),
        phase.done,
        phase.total
    )
}

fn is_terminal(status: ImportJobStatus) -> bool {
    !matches!(status, ImportJobStatus::Importing)
}

fn status_label(status: ImportJobStatus) -> &'static str {
    match status {
        ImportJobStatus::Importing => "Importing",
        ImportJobStatus::NeedsAttention => "Needs attention",
        ImportJobStatus::Done => "Done",
        ImportJobStatus::Cancelled => "Cancelled",
    }
}

fn pill_label(status: ImportJobStatus, percent: u8) -> String {
    format!("{percent}% · {}", status_label(status))
}

fn status_key(status: ImportJobStatus) -> &'static str {
    match status {
        ImportJobStatus::Importing => "importing",
        ImportJobStatus::NeedsAttention => "needs_attention",
        ImportJobStatus::Done => "done",
        ImportJobStatus::Cancelled => "cancelled",
    }
}

fn phase_label(name: ImportJobPhaseName) -> &'static str {
    match name {
        ImportJobPhaseName::Connect => "Connect & sync",
        ImportJobPhaseName::Import => "Import chats",
        ImportJobPhaseName::Summarize => "AI enhance & finalize",
    }
}

fn phase_key(name: ImportJobPhaseName) -> &'static str {
    match name {
        ImportJobPhaseName::Connect => "connect",
        ImportJobPhaseName::Import => "import",
        ImportJobPhaseName::Summarize => "summarize",
    }
}

fn phase_state_label(state: ImportJobPhaseState) -> &'static str {
    match state {
        ImportJobPhaseState::Pending => "Pending",
        ImportJobPhaseState::Running => "Current",
        ImportJobPhaseState::Completed => "Done",
        ImportJobPhaseState::Failed => "Failed",
        ImportJobPhaseState::Cancelled => "Cancelled",
    }
}

fn phase_state_key(state: ImportJobPhaseState) -> &'static str {
    match state {
        ImportJobPhaseState::Pending => "pending",
        ImportJobPhaseState::Running => "running",
        ImportJobPhaseState::Completed => "completed",
        ImportJobPhaseState::Failed => "failed",
        ImportJobPhaseState::Cancelled => "cancelled",
    }
}

fn document_hidden() -> bool {
    web_sys::window()
        .and_then(|window| window.document())
        .is_some_and(|document| document.hidden())
}

struct VisibilityWake {
    document: web_sys::Document,
    listener: Closure<dyn FnMut()>,
}

impl VisibilityWake {
    fn release(self) {
        let _ = self.document.remove_event_listener_with_callback(
            "visibilitychange",
            self.listener.as_ref().unchecked_ref(),
        );
    }
}

fn install_visibility_wake(mut wake: Signal<u32>) -> Option<VisibilityWake> {
    let document = web_sys::window()?.document()?;
    let listener = Closure::<dyn FnMut()>::new(move || {
        if !document_hidden() {
            let next = wake().wrapping_add(1);
            wake.set(next);
        }
    });
    document
        .add_event_listener_with_callback("visibilitychange", listener.as_ref().unchecked_ref())
        .ok()?;
    Some(VisibilityWake { document, listener })
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn read_stored() -> Option<StoredJob> {
    let raw = storage()?.get_item(STORAGE_KEY).ok().flatten()?;
    decode_stored(&raw)
}

fn write_stored(record: Option<&StoredJob>) -> Result<(), ()> {
    let Some(storage) = storage() else {
        return Err(());
    };
    match record {
        Some(record) => {
            let text = serde_json::to_string(record).map_err(|_| ())?;
            storage.set_item(STORAGE_KEY, &text).map_err(|_| ())
        }
        None => storage.remove_item(STORAGE_KEY).map_err(|_| ()),
    }
}

fn decode_stored(raw: &str) -> Option<StoredJob> {
    serde_json::from_str::<StoredJob>(raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_job_round_trips_as_json() {
        let saved = StoredJob {
            job_id: Uuid::from_u128(7),
            minimized: true,
            dismissed: true,
        };
        let text = serde_json::to_string(&saved).expect("serialize");
        assert!(text.contains("\"job_id\""));
        assert!(text.contains("\"minimized\":true"));
        assert!(text.contains("\"dismissed\":true"));
        assert_eq!(decode_stored(&text), Some(saved));
        assert_eq!(decode_stored("not json"), None);
    }

    #[test]
    fn stored_job_without_dismissed_defaults_to_visible() {
        let raw = format!(
            "{{\"job_id\":\"{}\",\"minimized\":true}}",
            Uuid::from_u128(7)
        );
        let saved = StoredJob {
            job_id: Uuid::from_u128(7),
            minimized: true,
            dismissed: false,
        };
        assert_eq!(decode_stored(&raw), Some(saved));
        let text = serde_json::to_string(&saved).expect("serialize");
        assert!(!text.contains("dismissed"));
    }

    #[test]
    fn pill_label_reads_percent_then_status() {
        assert_eq!(
            pill_label(ImportJobStatus::Importing, 78),
            "78% · Importing"
        );
        assert_eq!(
            pill_label(ImportJobStatus::NeedsAttention, 100),
            "100% · Needs attention"
        );
        assert_eq!(pill_label(ImportJobStatus::Done, 100), "100% · Done");
        assert_eq!(
            pill_label(ImportJobStatus::Cancelled, 40),
            "40% · Cancelled"
        );
    }

    fn job(id: Uuid, status: ImportJobStatus) -> ImportJob {
        ImportJob {
            id,
            connector: "whatsapp".to_owned(),
            container: None,
            imported: 0,
            notes_imported: 0,
            notes_media_skipped: 0,
            percent: 100,
            status,
            phases: Vec::new(),
            issues: Vec::new(),
        }
    }

    #[test]
    fn terminal_latest_without_a_stored_record_still_shows_completion() {
        let latest = job(Uuid::from_u128(7), ImportJobStatus::Done);
        assert!(matches!(
            restore_action(&latest, None),
            RestoreAction::Show { minimized: false }
        ));
    }

    #[test]
    fn terminal_latest_with_another_stored_job_still_shows_completion() {
        let latest = job(Uuid::from_u128(7), ImportJobStatus::NeedsAttention);
        let stored = StoredJob {
            job_id: Uuid::from_u128(9),
            minimized: true,
            dismissed: false,
        };
        assert!(matches!(
            restore_action(&latest, Some(&stored)),
            RestoreAction::Show { minimized: false }
        ));
    }

    #[test]
    fn explicit_dismissal_suppresses_only_its_own_job() {
        let latest = job(Uuid::from_u128(7), ImportJobStatus::Done);
        let dismissed = StoredJob {
            job_id: Uuid::from_u128(7),
            minimized: false,
            dismissed: true,
        };
        assert!(matches!(
            restore_action(&latest, Some(&dismissed)),
            RestoreAction::Suppressed
        ));

        let newer = job(Uuid::from_u128(9), ImportJobStatus::Done);
        assert!(matches!(
            restore_action(&newer, Some(&dismissed)),
            RestoreAction::Show { minimized: false }
        ));
    }

    #[test]
    fn active_job_restores_its_minimized_state() {
        let latest = job(Uuid::from_u128(7), ImportJobStatus::Importing);
        let stored = StoredJob {
            job_id: Uuid::from_u128(7),
            minimized: true,
            dismissed: false,
        };
        assert!(matches!(
            restore_action(&latest, Some(&stored)),
            RestoreAction::Show { minimized: true }
        ));
    }

    #[test]
    fn only_importing_is_non_terminal() {
        assert!(!is_terminal(ImportJobStatus::Importing));
        assert!(is_terminal(ImportJobStatus::Done));
        assert!(is_terminal(ImportJobStatus::NeedsAttention));
        assert!(is_terminal(ImportJobStatus::Cancelled));
    }

    #[test]
    fn phase_progress_uses_clamped_counts() {
        let phase = ImportJobPhase {
            phase: ImportJobPhaseName::Import,
            state: ImportJobPhaseState::Running,
            done: 4,
            total: 9,
        };
        assert_eq!(phase_percent(phase), 44);
        let mut completed = phase;
        completed.state = ImportJobPhaseState::Completed;
        completed.total = 0;
        assert_eq!(phase_percent(completed), 100);
        let mut pending = phase;
        pending.total = 0;
        pending.state = ImportJobPhaseState::Pending;
        assert_eq!(phase_percent(pending), 0);
    }

    #[test]
    fn phase_labels_match_the_approved_three_rows() {
        assert_eq!(phase_label(ImportJobPhaseName::Connect), "Connect & sync");
        assert_eq!(phase_label(ImportJobPhaseName::Import), "Import chats");
        assert_eq!(
            phase_label(ImportJobPhaseName::Summarize),
            "AI enhance & finalize"
        );
        assert_eq!(phase_state_label(ImportJobPhaseState::Running), "Current");
    }
}
