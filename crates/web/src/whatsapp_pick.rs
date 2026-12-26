//! WhatsApp conversation picker (R2): the one way WhatsApp chats are chosen
//! for import, replacing the old zero-chat dead end entirely.
//!
//! WhatsApp has no generic preview: its candidates are whatever the phone's
//! own snapshot reports (`GET /api/v1/whatsapp`), not `connector_preview`,
//! which refuses for this connector on purpose. So, like the Google Photos
//! pick, this panel replaces the wizard for this connector id rather than
//! feeding it through the preview path — see `photos_pick.rs` for the sibling
//! pattern and `import.rs` for where the two meet.
//!
//! The picker covers every link state the status probe can report: unlinked,
//! still pairing, a dead bridge, and linked. "Linked but zero chats" used to be
//! its own dead-end notice (`fixable: false`, in `import.rs`); it is now this
//! same screen with its rows hidden, because the add-by-number field and the
//! Sync action are a real way forward, not a wait.

use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;
use strands_api_types::{
    ImportJobAccepted, WhatsAppChatIdentity, WhatsAppChatMember, WhatsAppLinkState,
    WhatsAppMembers, WhatsAppMembersState, WhatsAppMessageCount, WhatsAppStatus,
};

use crate::api;
use crate::routes::Route;
use crate::state::{self, EmptyNotice, RetryNotice, Skeleton};
use crate::whatsapp_import_job::WhatsAppImport;

/// The WhatsApp connector's registry id (`crates/server/src/connectors/whatsapp.rs::ID`).
pub const WHATSAPP_CONNECTOR_ID: &str = "whatsapp";

/// Per-group expand/fetch state for the inline member roster block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MemberBoard {
    expanded: bool,
    loading: bool,
    loaded: Option<WhatsAppMembers>,
    error: Option<String>,
}

/// Fetch one group's roster and record the answer on its board. Called once
/// per expand (and from Retry after a failure), never during polling.
fn fetch_members(mut boards: Signal<HashMap<String, MemberBoard>>, chat_id: String, jid: String) {
    {
        let mut map = boards.write();
        let board = map.entry(chat_id.clone()).or_default();
        board.loading = true;
        board.error = None;
    }
    spawn(async move {
        let outcome = api::whatsapp_chat_members(jid).await;
        let mut map = boards.write();
        let board = map.entry(chat_id).or_default();
        board.loading = false;
        match outcome {
            Ok(loaded) if loaded.state == WhatsAppMembersState::Error => {
                board.error = Some(
                    loaded
                        .error
                        .clone()
                        .unwrap_or_else(|| "Could not load group members.".to_owned()),
                );
                board.loaded = Some(loaded);
            }
            Ok(loaded) => {
                board.loaded = Some(loaded);
                board.error = None;
            }
            Err(error) => {
                board.error = Some(state::describe(&error));
            }
        }
    });
}

/// Resume one chat's paused or errored backfill job. Loops never happen here
/// (unlike the allowlist save): a retry click is a single request, and a
/// second click while one is in flight is blocked by the `retrying` set.
fn retry_backfill(
    identity: String,
    mut retrying: Signal<HashSet<String>>,
    mut retry_errors: Signal<HashMap<String, String>>,
    onchanged: EventHandler<()>,
) {
    if retrying().contains(&identity) {
        return;
    }
    {
        let mut set = retrying();
        set.insert(identity.clone());
        retrying.set(set);
    }
    {
        let mut errors = retry_errors();
        errors.remove(&identity);
        retry_errors.set(errors);
    }
    spawn(async move {
        let outcome = api::whatsapp_backfill_retry(identity.clone()).await;
        {
            let mut set = retrying();
            set.remove(&identity);
            retrying.set(set);
        }
        match outcome {
            Ok(_) => onchanged.call(()),
            Err(error) => {
                let mut errors = retry_errors();
                errors.insert(
                    identity,
                    format!("Could not retry backfill ({}).", state::describe(&error)),
                );
                retry_errors.set(errors);
            }
        }
    });
}

/// The allowlist payload for a selection: every alias of every selected identity.
fn selected_jids(chats: &[WhatsAppChatIdentity], selected: &HashSet<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut jids = Vec::new();
    for chat in chats.iter().filter(|chat| selected.contains(&chat.id)) {
        for alias in &chat.aliases {
            if seen.insert(alias.clone()) {
                jids.push(alias.clone());
            }
        }
    }
    jids
}

fn checked_from_status(status: &WhatsAppStatus) -> HashSet<String> {
    status
        .chats
        .iter()
        .filter(|chat| chat.allowed)
        .map(|chat| chat.id.clone())
        .collect()
}

fn allowlist_from_status(status: &WhatsAppStatus) -> HashSet<String> {
    status.allowlist.iter().cloned().collect()
}

/// Apply a toggle to the selected ids and optimistic allowlist snapshot.
fn toggled_selection(
    chat: &WhatsAppChatIdentity,
    checked: &HashSet<String>,
    allowlist: &HashSet<String>,
) -> (HashSet<String>, HashSet<String>) {
    let mut next_checked = checked.clone();
    let mut next_allowlist = allowlist.clone();
    if checked.contains(&chat.id) {
        next_checked.remove(&chat.id);
        for alias in &chat.aliases {
            next_allowlist.remove(alias);
        }
    } else {
        next_checked.insert(chat.id.clone());
        for alias in &chat.aliases {
            next_allowlist.insert(alias.clone());
        }
    }
    (next_checked, next_allowlist)
}

/// Add every identity in `identities` to the current selection.
fn selecting_identities(
    identities: &[WhatsAppChatIdentity],
    checked: &HashSet<String>,
    allowlist: &HashSet<String>,
) -> (HashSet<String>, HashSet<String>) {
    let mut next_checked = checked.clone();
    let mut next_allowlist = allowlist.clone();
    for chat in identities {
        next_checked.insert(chat.id.clone());
        next_allowlist.extend(chat.aliases.iter().cloned());
    }
    (next_checked, next_allowlist)
}

/// Write the selected identities' aliases, then loop while another toggle
/// arrives mid-flight so the last request always reflects the latest pick.
fn queue_allowlist_save(
    chats: Vec<WhatsAppChatIdentity>,
    mut checked: Signal<HashSet<String>>,
    mut allowlist: Signal<HashSet<String>>,
    mut saved_checked: Signal<HashSet<String>>,
    mut saved_allowlist: Signal<HashSet<String>>,
    mut saving: Signal<bool>,
    mut error: Signal<Option<String>>,
    onchanged: EventHandler<()>,
) {
    if saving() {
        return;
    }
    saving.set(true);
    spawn(async move {
        loop {
            let target = checked();
            let jids = selected_jids(&chats, &target);
            match api::whatsapp_set_allowlist(jids).await {
                Ok(fresh) => {
                    let server_checked = checked_from_status(&fresh);
                    let server_allowlist = allowlist_from_status(&fresh);
                    saved_checked.set(server_checked.clone());
                    saved_allowlist.set(server_allowlist.clone());
                    if checked() == target {
                        checked.set(server_checked);
                        allowlist.set(server_allowlist);
                        error.set(None);
                        onchanged.call(());
                        break;
                    }
                }
                Err(err) => {
                    if checked() == target {
                        checked.set(saved_checked());
                        allowlist.set(saved_allowlist());
                        error.set(Some(format!(
                            "Could not save the allowlist ({}).",
                            state::describe(&err)
                        )));
                        break;
                    }
                }
            }
        }
        saving.set(false);
    });
}

fn commit_selection(
    chats: &[WhatsAppChatIdentity],
    next_checked: HashSet<String>,
    next_allowlist: HashSet<String>,
    mut checked: Signal<HashSet<String>>,
    mut allowlist: Signal<HashSet<String>>,
    saved_checked: Signal<HashSet<String>>,
    saved_allowlist: Signal<HashSet<String>>,
    saving: Signal<bool>,
    error: Signal<Option<String>>,
    onchanged: EventHandler<()>,
) {
    checked.set(next_checked);
    allowlist.set(next_allowlist);
    queue_allowlist_save(
        chats.to_vec(),
        checked,
        allowlist,
        saved_checked,
        saved_allowlist,
        saving,
        error,
        onchanged,
    );
}

/// `/connectors/whatsapp/import`: read the link state, then either point at
/// Settings or show the conversation picker.
#[component]
pub fn WhatsAppPickOnly() -> Element {
    let mut attempt = use_signal(|| 0_u32);
    let status = use_resource(move || async move {
        let _ = attempt();
        api::whatsapp_status().await
    });

    // Re-fetch status every ~2.5s while any chat's backfill job is still
    // queued or running; stops scheduling once none are (next render resets).
    use_future(move || async move {
        loop {
            TimeoutFuture::new(2_500).await;
            let active = status
                .read()
                .as_ref()
                .and_then(|result| result.as_ref().ok())
                .is_some_and(any_backfill_active);
            if active {
                attempt += 1;
            }
        }
    });

    rsx! {
        div { class: "app",
            header { class: "top-row",
                Link { class: "back-link", to: Route::Settings {}, "aria-label": "Back to connectors",
                    "← Connectors"
                }
            }
            main { class: "feed", "aria-label": "Import from whatsapp",
                div { class: "feed-inner", "data-testid": "whatsapp-import-pick",
                    h1 { class: "name", id: "import-title", "Import from whatsapp" }
                    match &*status.read() {
                        None => rsx! { Skeleton { lines: 4, label: "Loading WhatsApp status…" } },
                        Some(Err(error)) => rsx! {
                            RetryNotice {
                                message: format!("Could not read the WhatsApp link: {}", state::describe(error)),
                                onretry: move |_| attempt += 1,
                            }
                        },
                        Some(Ok(current)) => match &current.state {
                            WhatsAppLinkState::Unlinked => rsx! {
                                LinkGate {
                                    gate: "unlinked",
                                    title: state::WHATSAPP_UNLINKED_TITLE.to_owned(),
                                    hint: state::WHATSAPP_UNLINKED_HINT.to_owned(),
                                }
                            },
                            WhatsAppLinkState::AwaitingScan { .. } => rsx! {
                                LinkGate {
                                    gate: "awaiting-scan",
                                    title: state::WHATSAPP_PAIRING_TITLE.to_owned(),
                                    hint: state::WHATSAPP_PAIRING_HINT.to_owned(),
                                }
                            },
                            WhatsAppLinkState::Failed { reason } => rsx! {
                                LinkGate {
                                    gate: "failed",
                                    title: state::WHATSAPP_FAILED_TITLE.to_owned(),
                                    hint: format!("The bridge stopped: {reason}. {}", state::WHATSAPP_FAILED_HINT),
                                }
                            },
                            WhatsAppLinkState::Linked => rsx! {
                                ChatPicker {
                                    status: current.clone(),
                                    onchanged: move |_| attempt += 1,
                                }
                            },
                        },
                    }
                }
            }
        }
    }
}

/// A link state the picker cannot act on: the one way forward is Settings.
#[component]
fn LinkGate(gate: &'static str, title: String, hint: String) -> Element {
    rsx! {
        div {
            class: "import-zero-chats",
            "data-testid": "import-zero-chats",
            "data-whatsapp-gate": gate,
            EmptyNotice { title, hint }
            footer { class: "import-footer",
                Link {
                    class: "button button-primary",
                    to: Route::Settings {},
                    "data-testid": "import-open-settings",
                    "Open Settings"
                }
            }
        }
    }
}

/// The conversation list for a linked phone: search, select, add by number,
/// Import. Zero chats renders the same chrome with the rows hidden rather than
/// a separate dead end — Sync and add-by-number both still work at zero.
#[component]
fn ChatPicker(status: WhatsAppStatus, onchanged: EventHandler<()>) -> Element {
    // The add-by-number answer is kept beside the probe result it came from: the
    // route returns the whole payload, so the new row shows without a second
    // read, and a later probe (an import, a sync) takes over again because its
    // payload is no longer the one this answer was derived from.
    let mut add_answer = use_signal(|| None::<(WhatsAppStatus, WhatsAppStatus)>);
    let mut query = use_signal(String::new);
    let initial_checked: HashSet<String> = status
        .chats
        .iter()
        .filter(|chat| chat.allowed)
        .map(|chat| chat.id.clone())
        .collect();
    let initial_allowlist: HashSet<String> = status.allowlist.iter().cloned().collect();
    let mut checked = use_signal(|| initial_checked.clone());
    let mut saved_checked = use_signal(|| initial_checked.clone());
    let mut allowlist = use_signal(|| initial_allowlist.clone());
    let mut saved_allowlist = use_signal(|| initial_allowlist.clone());
    let saving = use_signal(|| false);
    let allowlist_error = use_signal(|| None::<String>);
    let mut add_number = use_signal(String::new);
    let mut add_error = use_signal(|| None::<String>);
    let mut add_busy = use_signal(|| false);
    let mut sync_busy = use_signal(|| false);
    let mut sync_error = use_signal(|| None::<String>);
    let mut sync_warning = use_signal(|| None::<String>);
    let mut importing = use_signal(|| false);
    let mut import_error = use_signal(|| None::<String>);
    let mut accepted = use_signal(|| None::<ImportJobAccepted>);
    let progress = use_context::<WhatsAppImport>();
    let mut boards = use_signal(HashMap::<String, MemberBoard>::new);
    // Per-chat retry state for the backfill block (ticket STRD-97): which
    // identities currently have a retry request in flight, and the last
    // retry failure text per identity (cleared on the next attempt).
    let retrying = use_signal(HashSet::<String>::new);
    let retry_errors = use_signal(HashMap::<String, String>::new);

    let base = status.clone();
    let snapshot = match add_answer() {
        Some((from, fresh)) if from == base => fresh,
        _ => base.clone(),
    };
    let chats = snapshot.chats.clone();
    let history_sync = snapshot.history_sync.clone();
    let needle = query().trim().to_lowercase();
    let visible: Vec<WhatsAppChatIdentity> = chats
        .iter()
        .filter(|chat| matches_search(chat, &needle))
        .cloned()
        .collect();

    let checked_now = checked();
    let allowlist_now = allowlist();
    let ticked = checked_now.len();

    let do_import = use_callback(move |_: ()| {
        if importing() || saving() || checked().is_empty() {
            return;
        }
        importing.set(true);
        import_error.set(None);
        spawn(async move {
            match api::whatsapp_import().await {
                Ok(result) => {
                    accepted.set(Some(result));
                    progress.start(result);
                    importing.set(false);
                    onchanged.call(());
                }
                Err(error) => {
                    import_error.set(Some(format!(
                        "Could not start import ({}).",
                        state::describe(&error)
                    )));
                    importing.set(false);
                }
            }
        });
    });

    rsx! {
        div { class: "whatsapp-picker", "data-testid": "whatsapp-chat-picker",
            h2 { class: "whatsapp-picker-title", "Choose the conversations to import" }
            p { class: "whatsapp-picker-count", "data-testid": "wa-chat-count",
                if needle.is_empty() {
                    "{chats.len()} conversations"
                } else {
                    "{visible.len()} of {chats.len()} conversations"
                }
            }

            if history_sync.state == "running"
                || history_sync.state == "error"
                || history_sync.last_error.is_some()
            {
                div {
                    class: "wa-sync-progress",
                    role: "status",
                    "data-testid": "wa-history-sync",
                    "data-state": "{history_sync.state}",
                    p { class: "wa-sync-title",
                        if history_sync.state == "running" {
                            "Importing history from WhatsApp — {history_sync.percent}%"
                        } else if history_sync.state == "idle" {
                            "Requesting full history from WhatsApp"
                        } else {
                            "WhatsApp history sync hit a problem"
                        }
                    }
                    div { class: "wa-sync-track", "aria-hidden": "true",
                        div { class: "wa-sync-fill", style: "width: {history_sync.percent}%" }
                    }
                    p { class: "sub", "data-testid": "wa-history-sync-counts",
                        "{history_sync.messages_received} messages · {history_sync.chats_received} chats"
                    }
                    if let Some(message) = history_sync.last_error.clone() {
                        p { class: "load-error-text", "data-testid": "wa-history-sync-error", "{message}" }
                    }
                }
            }

            if chats.is_empty() {
                div {
                    class: "wa-empty",
                    "data-testid": "import-zero-chats",
                    "data-whatsapp-gate": "linked-empty",
                    EmptyNotice {
                        title: "WhatsApp history has not synced yet.".to_owned(),
                        hint: "Chats appear here as the sync arrives — or add one by number below.".to_owned(),
                    }
                }
            } else {
                input {
                    class: "whatsapp-picker-search",
                    r#type: "search",
                    "data-testid": "wa-chat-search",
                    placeholder: "Search by name or number",
                    "aria-label": "Search conversations by name or number",
                    value: "{query}",
                    oninput: move |event| query.set(event.value()),
                }

                div { class: "gallery-actions",
                    button {
                        class: "button",
                        r#type: "button",
                        "data-testid": "wa-chat-select-all",
                        onclick: {
                            let visible = visible.clone();
                            let all_chats = chats.clone();
                            move |_| {
                                let (next_checked, next_allowlist) =
                                    selecting_identities(&visible, &checked(), &allowlist());
                                commit_selection(
                                    &all_chats,
                                    next_checked,
                                    next_allowlist,
                                    checked,
                                    allowlist,
                                    saved_checked,
                                    saved_allowlist,
                                    saving,
                                    allowlist_error,
                                    onchanged,
                                );
                            }
                        },
                        "Select all"
                    }
                    button {
                        class: "button",
                        r#type: "button",
                        "data-testid": "wa-chat-clear",
                        disabled: ticked == 0,
                        onclick: {
                            let all_chats = chats.clone();
                            move |_| {
                                commit_selection(
                                    &all_chats,
                                    HashSet::new(),
                                    HashSet::new(),
                                    checked,
                                    allowlist,
                                    saved_checked,
                                    saved_allowlist,
                                    saving,
                                    allowlist_error,
                                    onchanged,
                                );
                            }
                        },
                        "Clear selection"
                    }
                    if !needle.is_empty() {
                        button {
                            class: "button",
                            r#type: "button",
                            "data-testid": "wa-chat-clear-search",
                            onclick: move |_| query.set(String::new()),
                            "Clear search"
                        }
                    }
                }
                if let Some(message) = allowlist_error() {
                    p {
                        class: "load-error-text",
                        role: "alert",
                        "data-testid": "wa-chat-allowlist-error",
                        "{message}"
                    }
                }

                if visible.is_empty() {
                    EmptyNotice {
                        title: "No conversations match that search.".to_owned(),
                        hint: "Try a different name or number, or clear the search.".to_owned(),
                    }
                } else {
                    div { class: "whatsapp-chat-list", role: "group", "aria-label": "Conversations",
                        for chat in visible.iter().cloned() {
                            {
                                let is_checked = checked_now.contains(&chat.id);
                                let is_partial = !is_checked
                                    && is_partially_allowed(&chat, &allowlist_now);
                                let name = display_name(&chat);
                                let name_id = chat_name_id(&chat);
                                let phones = phone_numbers_label(&chat);
                                let board = boards
                                    .read()
                                    .get(&chat.id)
                                    .cloned()
                                    .unwrap_or_default();
                                let expanded = board.expanded;
                                let member_count = group_member_count(&chat, &board);
                                let card_class = match (is_checked, is_partial, chat.is_group) {
                                    (true, _, true) => "candidate-card checked has-toggle",
                                    (true, _, false) => "candidate-card checked",
                                    (false, true, true) => "candidate-card partial has-toggle",
                                    (false, true, false) => "candidate-card partial",
                                    (false, false, true) => "candidate-card has-toggle",
                                    (false, false, false) => "candidate-card",
                                };
                                let click_chat = chat.clone();
                                let click_chats = chats.clone();
                                let key_chat = chat.clone();
                                let key_chats = chats.clone();
                                let toggle_chat_id = chat.id.clone();
                                let toggle_jid = group_jid(&chat).unwrap_or_default();
                                let retry_chat_id = chat.id.clone();
                                let retry_jid = group_jid(&chat).unwrap_or_default();
                                rsx! {
                                    div { key: "{chat.id}", class: "wa-chat-entry",
                                        div {
                                            class: "{card_class}",
                                            role: "checkbox",
                                            "aria-checked": if is_checked { "true" } else if is_partial { "mixed" } else { "false" },
                                            "aria-label": "{name}",
                                            tabindex: "0",
                                            "data-testid": "wa-chat-row",
                                            "data-identity-id": "{chat.id}",
                                            onclick: move |_| {
                                                let (next_checked, next_allowlist) =
                                                    toggled_selection(&click_chat, &checked(), &allowlist());
                                                commit_selection(
                                                    &click_chats,
                                                    next_checked,
                                                    next_allowlist,
                                                    checked,
                                                    allowlist,
                                                    saved_checked,
                                                    saved_allowlist,
                                                    saving,
                                                    allowlist_error,
                                                    onchanged,
                                                );
                                            },
                                            onkeydown: move |event| {
                                                let key = event.key().to_string();
                                                if key == "Enter" || key == " " {
                                                    event.prevent_default();
                                                    let (next_checked, next_allowlist) =
                                                        toggled_selection(&key_chat, &checked(), &allowlist());
                                                    commit_selection(
                                                        &key_chats,
                                                        next_checked,
                                                        next_allowlist,
                                                        checked,
                                                        allowlist,
                                                        saved_checked,
                                                        saved_allowlist,
                                                        saving,
                                                        allowlist_error,
                                                        onchanged,
                                                    );
                                                }
                                            },
                                            div { class: "wa-chat-main",
                                                div { class: "wa-chat-heading",
                                                    span { class: "candidate-label", "{name}" }
                                                    if chat.is_group {
                                                        span { class: "kind-chip", "data-testid": "wa-chat-group-badge", "Group" }
                                                    }
                                                    if let Some(name_id) = name_id {
                                                        span {
                                                            class: "wa-name-id-chip",
                                                            "data-testid": "wa-chat-name-id",
                                                            "Name ID · {name_id}"
                                                        }
                                                    }
                                                }
                                                if let Some(phones) = phones {
                                                    span {
                                                        class: "sub wa-chat-phones",
                                                        "data-testid": "wa-chat-phones",
                                                        "{phones}"
                                                    }
                                                }
                                                div { class: "wa-chat-counts",
                                                    if let Some(count) = member_count {
                                                        span { class: "sub", "data-testid": "wa-group-member-count", "{members_label(count)}" }
                                                    }
                                                    span {
                                                        class: "sub",
                                                        "data-testid": "wa-chat-messages",
                                                        title: format!("{} imported", chat.messages.imported),
                                                        "{messages_hint(&chat)}"
                                                    }
                                                    if chat.buffered_messages > 0 {
                                                        span { class: "sub", "data-testid": "wa-chat-waiting", "{chat.buffered_messages} waiting" }
                                                    }
                                                }
                                                if should_show_backfill(&chat) {
                                                    {
                                                        let retry_identity = chat.id.clone();
                                                        let is_retrying = retrying().contains(&retry_identity);
                                                        let retry_failure = retry_errors().get(&retry_identity).cloned();
                                                        rsx! {
                                                            div {
                                                                class: "wa-row-backfill",
                                                                "data-testid": "wa-row-backfill",
                                                                "data-state": "{chat.backfill.state}",
                                                                onclick: move |event| event.stop_propagation(),
                                                                if chat.messages.total == 0 && !chat.allowed {
                                                                    p {
                                                                        class: "wa-row-backfill-hint",
                                                                        "data-testid": "wa-backfill-hint",
                                                                        "Select this chat to backfill its history"
                                                                    }
                                                                } else {
                                                                match chat.backfill.state.as_str() {
                                                                    "running" | "queued" => rsx! {
                                                                        div { class: "wa-row-backfill-line",
                                                                            span {
                                                                                class: "wa-row-backfill-title",
                                                                                "data-testid": "wa-backfill-title",
                                                                                if chat.backfill.state == "running" {
                                                                                    "Backfilling older messages…"
                                                                                } else {
                                                                                    "Queued to backfill older messages…"
                                                                                }
                                                                            }
                                                                            span {
                                                                                class: "wa-row-backfill-meta",
                                                                                "data-testid": "wa-backfill-meta",
                                                                                "Page {chat.backfill.pages} · {chat.backfill.added} added"
                                                                            }
                                                                        }
                                                                        div { class: "wa-row-backfill-track", "aria-hidden": "true",
                                                                            div { class: "wa-row-backfill-fill" }
                                                                        }
                                                                    },
                                                                    "completed" => rsx! {
                                                                        div { class: "wa-row-backfill-line",
                                                                            span {
                                                                                class: "wa-row-backfill-done",
                                                                                "data-testid": "wa-backfill-title",
                                                                                "✓ History up to date"
                                                                            }
                                                                            span {
                                                                                class: "wa-row-backfill-meta",
                                                                                "data-testid": "wa-backfill-meta",
                                                                                "{chat.backfill.added} added · {chat.backfill.pages} pages"
                                                                            }
                                                                        }
                                                                    },
                                                                    "error" | "paused" => {
                                                                        let message = chat
                                                                            .backfill
                                                                            .last_error
                                                                            .clone()
                                                                            .unwrap_or_else(|| "the backfill stopped".to_owned());
                                                                        let click_identity = retry_identity.clone();
                                                                        rsx! {
                                                                            div { class: "wa-row-backfill-line",
                                                                                span {
                                                                                    class: "wa-row-backfill-error",
                                                                                    "data-testid": "wa-backfill-title",
                                                                                    "Backfill paused: {message}"
                                                                                }
                                                                                span {
                                                                                    class: "wa-row-backfill-meta",
                                                                                    "data-testid": "wa-backfill-meta",
                                                                                    "{chat.backfill.added} added"
                                                                                }
                                                                            }
                                                                            p {
                                                                                class: "wa-row-backfill-note",
                                                                                "data-testid": "wa-backfill-note",
                                                                                "Older pages kept. Nothing already imported was removed."
                                                                            }
                                                                            button {
                                                                                class: "button wa-row-backfill-retry",
                                                                                r#type: "button",
                                                                                "data-testid": "wa-backfill-retry",
                                                                                disabled: is_retrying,
                                                                                onclick: move |event| {
                                                                                    event.stop_propagation();
                                                                                    retry_backfill(
                                                                                        click_identity.clone(),
                                                                                        retrying,
                                                                                        retry_errors,
                                                                                        onchanged,
                                                                                    );
                                                                                },
                                                                                if is_retrying { "Retrying…" } else { "Retry backfill" }
                                                                            }
                                                                            if let Some(failure) = retry_failure.clone() {
                                                                                p {
                                                                                    class: "load-error-text",
                                                                                    "data-testid": "wa-backfill-retry-error",
                                                                                    "{failure}"
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                    _ => rsx! {},
                                                                }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            if chat.is_group {
                                                button {
                                                    class: "wa-group-toggle",
                                                    r#type: "button",
                                                    "data-testid": "wa-group-toggle",
                                                    "aria-expanded": if expanded { "true" } else { "false" },
                                                    "aria-label": if expanded { "Hide members of {name}" } else { "Show members of {name}" },
                                                    onclick: move |event| {
                                                        event.stop_propagation();
                                                        let cid = toggle_chat_id.clone();
                                                        let jid = toggle_jid.clone();
                                                        let was_expanded = boards
                                                            .read()
                                                            .get(&cid)
                                                            .map(|board| board.expanded)
                                                            .unwrap_or(false);
                                                        {
                                                            let mut map = boards.write();
                                                            map.entry(cid.clone()).or_default().expanded = !was_expanded;
                                                        }
                                                        if !was_expanded {
                                                            let needs_fetch = boards
                                                                .read()
                                                                .get(&cid)
                                                                .is_some_and(|board| board.loaded.is_none() && !board.loading);
                                                            if needs_fetch {
                                                                fetch_members(boards, cid, jid);
                                                            }
                                                        }
                                                    },
                                                    onkeydown: move |event| event.stop_propagation(),
                                                    if expanded { "Hide members" } else { "Show members" }
                                                }
                                            }
                                            span {
                                                class: "check-mark",
                                                "aria-hidden": "true",
                                                if is_checked {
                                                    "✓"
                                                } else if is_partial {
                                                    "−"
                                                } else {
                                                    ""
                                                }
                                            }
                                        }
                                        if chat.is_group && expanded {
                                            div { class: "wa-group-members", "data-testid": "wa-group-members",
                                                if board.loading {
                                                    p { class: "wa-members-status", "data-testid": "wa-group-members-loading", "Loading members…" }
                                                } else if let Some(error) = board.error.clone() {
                                                    div { class: "wa-members-error",
                                                        p { class: "wa-members-error-text", "data-testid": "wa-group-members-error", "{error}" }
                                                        button {
                                                            class: "button wa-members-retry",
                                                            r#type: "button",
                                                            "data-testid": "wa-group-members-retry",
                                                            onclick: move |event| {
                                                                event.stop_propagation();
                                                                fetch_members(boards, retry_chat_id.clone(), retry_jid.clone());
                                                            },
                                                            "Retry"
                                                        }
                                                    }
                                                } else if let Some(loaded) = board.loaded.clone() {
                                                    if loaded.members.is_empty() {
                                                        p { class: "wa-members-status", "data-testid": "wa-group-members-empty", "No members reported." }
                                                    } else {
                                                        ul { class: "wa-member-list",
                                                            for member in loaded.members.iter().cloned() {
                                                                li { key: "{member.jid}", class: "wa-member-row", "data-testid": "wa-member-row",
                                                                    span { class: "wa-member-name", "{member_name(&member)}" }
                                                                    span { class: "wa-member-phone", "data-testid": "wa-member-phone",
                                                                        if let Some(phone) = member.phone_number.clone() {
                                                                            "{format_phone(&phone)}"
                                                                        } else {
                                                                            "Number unknown"
                                                                        }
                                                                    }
                                                                    if member.is_admin {
                                                                        span { class: "wa-member-admin", "data-testid": "wa-member-admin", "admin" }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                    p { class: "wa-members-footer", "data-testid": "wa-group-members-count",
                                                        "{members_label(loaded.count.unwrap_or(loaded.members.len()))}"
                                                    }
                                                } else {
                                                    p { class: "wa-members-status", "Members not loaded" }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            div { class: "whatsapp-add-chat",
                label { class: "whatsapp-add-label", r#for: "wa-chat-add-input", "Add a chat by number" }
                input {
                    id: "wa-chat-add-input",
                    class: "whatsapp-add-input",
                    r#type: "text",
                    inputmode: "tel",
                    "data-testid": "wa-chat-add-input",
                    placeholder: "+1 555 123 4567",
                    value: "{add_number}",
                    oninput: move |event| add_number.set(event.value()),
                }
                button {
                    class: "button",
                    r#type: "button",
                    "data-testid": "wa-chat-add-submit",
                    disabled: add_busy() || add_number().trim().is_empty(),
                    onclick: move |_| {
                        let number = add_number().trim().to_owned();
                        if number.is_empty() {
                            return;
                        }
                        let before = chats.clone();
                        let from = base.clone();
                        add_busy.set(true);
                        add_error.set(None);
                        spawn(async move {
                            match api::whatsapp_add_chat(number, None).await {
                                Ok(fresh) => {
                                    // Adopt the server's allowlist, which already includes the new chat.
                                    let fresh_checked = checked_from_status(&fresh);
                                    let fresh_allowlist = allowlist_from_status(&fresh);
                                    saved_checked.set(fresh_checked.clone());
                                    saved_allowlist.set(fresh_allowlist.clone());
                                    if let Some(added_id) = newly_added_jid(&before, &fresh)
                                        && fresh_checked.contains(&added_id)
                                    {
                                        let mut set = checked();
                                        set.insert(added_id);
                                        checked.set(set);
                                    }
                                    allowlist.set(fresh_allowlist);
                                    add_answer.set(Some((from, fresh)));
                                    add_number.set(String::new());
                                }
                                Err(error) => {
                                    add_error.set(Some(state::describe(&error)));
                                }
                            }
                            add_busy.set(false);
                        });
                    },
                    "Add"
                }
                if let Some(message) = add_error() {
                    p { class: "load-error-text", "data-testid": "wa-chat-add-error", "{message}" }
                }
            }

            button {
                class: "button",
                r#type: "button",
                "data-testid": "wa-chat-sync",
                disabled: sync_busy(),
                onclick: move |_| {
                    sync_busy.set(true);
                    sync_error.set(None);
                    sync_warning.set(None);
                    spawn(async move {
                        match api::whatsapp_sync().await {
                            Ok(report) => {
                                if report.tag_fallback > 0 {
                                    sync_warning.set(Some(format!(
                                        "AI classification unavailable for {} messages — filed under Inbox.",
                                        report.tag_fallback
                                    )));
                                }
                                onchanged.call(());
                            }
                            Err(error) => sync_error.set(Some(format!(
                                "Could not sync WhatsApp ({}).",
                                state::describe(&error)
                            ))),
                        }
                        sync_busy.set(false);
                    });
                },
                if sync_busy() { "Syncing…" } else { "Sync now" }
            }
            if let Some(message) = sync_error() {
                p {
                    class: "load-error-text",
                    role: "alert",
                    "data-testid": "wa-chat-sync-error",
                    "{message}"
                }
            }
            if let Some(message) = sync_warning() {
                p {
                    class: "sub",
                    role: "status",
                    "data-testid": "wa-chat-sync-warning",
                    "{message}"
                }
            }

            if let Some(message) = import_error() {
                RetryNotice { message, onretry: move |_| do_import(()) }
            }

            if let Some(result) = accepted() {
                div { class: "import-result", role: "status", "aria-live": "polite", "data-testid": "wa-import-result",
                    p { class: "sub", "data-job-id": "{result.job_id}", "Import started. Progress will continue in the background." }
                }
            }

            footer { class: "import-footer whatsapp-picker-footer",
                p { class: "import-summary", id: "import-summary", "aria-live": "polite",
                    if ticked == 0 { "Nothing selected yet" } else { "Import {ticked} {plural(ticked)}" }
                }
                if ticked == 0 {
                    p { class: "sub", "data-testid": "wa-import-hint", "Pick chats first" }
                }
                button {
                    class: "button button-primary",
                    r#type: "button",
                    "data-testid": "wa-chat-import",
                    disabled: ticked == 0 || importing() || saving(),
                    onclick: move |_| do_import(()),
                    if importing() { "Importing…" } else { "Import {ticked} {plural(ticked)}" }
                }
            }
        }
    }
}

/// `conversation`/`conversations`, so the footer never says "Import 1 conversations".
fn plural(count: usize) -> &'static str {
    if count == 1 {
        "conversation"
    } else {
        "conversations"
    }
}

/// The chat's display name, falling back to the JID's number the way the
/// server does for a chat with none on file.
fn display_name(chat: &WhatsAppChatIdentity) -> String {
    chat.display_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            chat.phone_numbers
                .first()
                .map(|digits| format_phone(digits))
        })
        .or_else(|| {
            chat.aliases
                .first()
                .map(|jid| jid.split('@').next().unwrap_or(jid).to_owned())
        })
        .unwrap_or_else(|| chat.id.clone())
}

/// The local part of the identity's LID alias, shown as the secondary Name ID chip.
fn chat_name_id(chat: &WhatsAppChatIdentity) -> Option<String> {
    chat.aliases.iter().find_map(|alias| {
        alias
            .strip_suffix("@lid")
            .filter(|local| !local.is_empty())
            .map(str::to_owned)
    })
}

/// Every reported number formatted for the row, or "Number unknown" for a direct
/// identity with no number on file. Groups never show a number line.
fn phone_numbers_label(chat: &WhatsAppChatIdentity) -> Option<String> {
    if chat.is_group {
        return None;
    }
    if chat.phone_numbers.is_empty() {
        return Some("Number unknown".to_owned());
    }
    Some(
        chat.phone_numbers
            .iter()
            .map(|digits| format_phone(digits))
            .collect::<Vec<_>>()
            .join(" · "),
    )
}

/// Some aliases allowlisted but not all: the identity renders indeterminate.
fn is_partially_allowed(chat: &WhatsAppChatIdentity, allowlist: &HashSet<String>) -> bool {
    let present = chat
        .aliases
        .iter()
        .filter(|alias| allowlist.contains(*alias))
        .count();
    present > 0 && present < chat.aliases.len()
}

/// Match a conversation by display name, alias JID, or phone digits.
///
/// Digits match direct chats only: a query like `555` should find the phone
/// number, not a group whose internal id happens to contain it.
fn matches_search(chat: &WhatsAppChatIdentity, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if display_name(chat).to_lowercase().contains(needle) {
        return true;
    }
    let digits: String = needle.chars().filter(char::is_ascii_digit).collect();
    if digits.len() != needle.len()
        && chat
            .aliases
            .iter()
            .any(|jid| jid.to_lowercase().contains(needle))
    {
        return true;
    }
    if digits.is_empty() || chat.is_group {
        return false;
    }
    chat.phone_numbers
        .iter()
        .any(|phone| phone.contains(&digits))
        || chat.aliases.iter().any(|jid| {
            let alias_digits: String = jid.chars().filter(char::is_ascii_digit).collect();
            alias_digits.contains(&digits)
        })
}

/// The group's own `...@g.us` JID, which the members route takes.
fn group_jid(chat: &WhatsAppChatIdentity) -> Option<String> {
    if !chat.is_group {
        return None;
    }
    chat.aliases
        .iter()
        .find(|alias| alias.ends_with("@g.us"))
        .cloned()
        .or_else(|| {
            chat.id
                .strip_prefix("jid:")
                .filter(|jid| jid.ends_with("@g.us"))
                .map(str::to_owned)
        })
}

/// The member count shown on a group row: the fetched roster first, then a
/// cached status count; never an observed-sender number and never a direct chat.
fn group_member_count(chat: &WhatsAppChatIdentity, board: &MemberBoard) -> Option<usize> {
    if !chat.is_group {
        return None;
    }
    if let Some(loaded) = board.loaded.as_ref()
        && loaded.state == WhatsAppMembersState::Ready
    {
        return loaded.count.or(Some(loaded.members.len()));
    }
    (chat.members.state == WhatsAppMembersState::Ready)
        .then_some(chat.members.count)
        .flatten()
}

/// Row counter label: total, plus pending when any remain.
fn messages_label(messages: &WhatsAppMessageCount) -> String {
    if messages.pending > 0 {
        format!("{} messages · {} pending", messages.total, messages.pending)
    } else {
        format!("{} messages", messages.total)
    }
}

/// The counter shown beside a chat row (ticket STRD-97): the same `N
/// messages[ · M pending]` text as `messages_label`, kept as its own name
/// because the row renders it from the whole chat rather than the count
/// alone — a zero-message chat still reads "0 messages" and stays visible.
fn messages_hint(chat: &WhatsAppChatIdentity) -> String {
    messages_label(&chat.messages)
}

/// Whether a row carries a backfill block at all: a selected (allowed) chat
/// shows its job's live state, and a chat with no messages yet — which has
/// no job to report on because selecting it is what starts one — gets a
/// nudge to select it instead of an empty row.
fn should_show_backfill(chat: &WhatsAppChatIdentity) -> bool {
    chat.allowed || chat.messages.total == 0
}

/// Whether any chat's backfill job is still progressing, i.e. worth polling
/// `whatsapp_status` for. Completed/paused/error/idle jobs need no polling —
/// the next user action (retry, selection change) already refreshes status.
fn any_backfill_active(status: &WhatsAppStatus) -> bool {
    status
        .chats
        .iter()
        .any(|chat| matches!(chat.backfill.state.as_str(), "queued" | "running"))
}

fn members_label(count: usize) -> String {
    if count == 1 {
        "1 member".to_owned()
    } else {
        format!("{count} members")
    }
}

fn member_name(member: &WhatsAppChatMember) -> String {
    member
        .display_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Unknown name".to_owned())
}

/// Format reported digits for display; missing digits stay "Number unknown"
/// upstream, so this only ever renders a number the roster actually reported.
fn format_phone(digits: &str) -> String {
    let all_digits = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    if digits.len() == 11 && digits.starts_with('1') && all_digits {
        format!("+1 {} {} {}", &digits[1..4], &digits[4..7], &digits[7..])
    } else if all_digits {
        format!("+{digits}")
    } else {
        digits.to_owned()
    }
}

/// The identity id add-by-number just created: whichever id the fresh snapshot
/// has that the previous one did not, since `POST /whatsapp/chats` both creates
/// and allowlists the chat in one call.
fn newly_added_jid(previous: &[WhatsAppChatIdentity], fresh: &WhatsAppStatus) -> Option<String> {
    let before: HashSet<&str> = previous.iter().map(|chat| chat.id.as_str()).collect();
    fresh
        .chats
        .iter()
        .find(|chat| !before.contains(chat.id.as_str()))
        .map(|chat| chat.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use strands_api_types::{IdentityState, WhatsAppMembers};

    fn chat(jid: &str, name: Option<&str>, is_group: bool) -> WhatsAppChatIdentity {
        let local = jid.split('@').next().unwrap_or(jid);
        let phone_digits =
            (!is_group && jid.ends_with("@s.whatsapp.net")).then(|| local.to_owned());
        let id = if let Some(digits) = &phone_digits {
            format!("pn:{digits}")
        } else {
            format!("jid:{jid}")
        };
        let identity_state = if is_group {
            IdentityState::Standalone
        } else if phone_digits.is_some() {
            IdentityState::Resolved
        } else {
            IdentityState::Unmapped
        };
        WhatsAppChatIdentity {
            id,
            display_name: name.map(str::to_owned),
            is_group,
            phone_numbers: phone_digits.into_iter().collect(),
            aliases: vec![jid.to_owned()],
            allowed: false,
            identity_state,
            buffered_messages: 0,
            messages: WhatsAppMessageCount::default(),
            members: WhatsAppMembers::default(),
            backfill: Default::default(),
        }
    }

    #[test]
    fn search_matches_name_and_phone_digits() {
        let ana = chat("15550100@s.whatsapp.net", Some("Ana Lima"), false);
        assert!(matches_search(&ana, "ana"));
        assert!(matches_search(&ana, "lima"));
        assert!(matches_search(&ana, "15550100"));
        assert!(matches_search(&ana, "+1 555 0100"));
        assert!(!matches_search(&ana, "bob"));
    }

    #[test]
    fn search_matches_a_name_or_numberless_jid_query() {
        let unnamed = chat("15550200@s.whatsapp.net", None, false);
        assert!(matches_search(&unnamed, "15550200"));
        assert!(matches_search(&unnamed, "s.whatsapp.net"));
    }

    #[test]
    fn digit_search_does_not_hit_group_ids() {
        let group = chat("123456789@g.us", Some("Family"), true);
        assert!(matches_search(&group, "family"));
        assert!(matches_search(&group, "@g.us"));
        assert!(matches_search(&group, "123456789@g.us"));
        assert!(!matches_search(&group, "123456789"));
    }

    #[test]
    fn unnamed_direct_identity_displays_its_formatted_number() {
        let unnamed = chat("15551234567@s.whatsapp.net", None, false);
        assert_eq!(display_name(&unnamed), "+1 555 123 4567");

        let empty = chat("15551234567@s.whatsapp.net", Some("  "), false);
        assert_eq!(display_name(&empty), "+1 555 123 4567");
    }

    #[test]
    fn merged_identity_shows_name_id_and_formatted_numbers() {
        let mut merged = chat("15551234567@s.whatsapp.net", Some("Joel Makori"), false);
        merged.aliases = vec![
            "15551234567@s.whatsapp.net".to_owned(),
            "12345@lid".to_owned(),
        ];

        assert_eq!(chat_name_id(&merged).as_deref(), Some("12345"));
        assert_eq!(
            phone_numbers_label(&merged).as_deref(),
            Some("+1 555 123 4567")
        );
        assert!(matches_search(&merged, "1555"));
        assert!(matches_search(&merged, "12345"));
        assert!(matches_search(&merged, "12345@lid"));

        let mut unique_lid = merged.clone();
        unique_lid.aliases = vec![
            "15551234567@s.whatsapp.net".to_owned(),
            "54321@lid".to_owned(),
        ];
        assert!(matches_search(&unique_lid, "54321"));

        let unmapped = chat("54321@lid", Some("Unknown caller"), false);
        assert_eq!(unmapped.id, "jid:54321@lid");
        assert_eq!(chat_name_id(&unmapped).as_deref(), Some("54321"));
        assert_eq!(
            phone_numbers_label(&unmapped).as_deref(),
            Some("Number unknown")
        );
        assert!(matches_search(&unmapped, "54321"));

        let group = chat("123456789@g.us", Some("Family"), true);
        assert_eq!(chat_name_id(&group), None);
        assert_eq!(phone_numbers_label(&group), None);
    }

    #[test]
    fn partial_allowlist_is_indeterminate_and_toggle_writes_every_alias() {
        let mut merged = chat("15551234567@s.whatsapp.net", Some("Joel Makori"), false);
        let pn = "15551234567@s.whatsapp.net".to_owned();
        let lid = "12345@lid".to_owned();
        merged.aliases = vec![pn.clone(), lid.clone()];
        let other = chat("15550002222@s.whatsapp.net", Some("Ana Lima"), false);

        let partial = HashSet::from([pn.clone()]);
        assert!(is_partially_allowed(&merged, &partial));
        let full = HashSet::from([pn.clone(), lid.clone()]);
        assert!(!is_partially_allowed(&merged, &full));

        let checked = HashSet::from([merged.id.clone()]);
        assert_eq!(
            selected_jids(&[merged.clone(), other.clone()], &checked),
            vec![pn.clone(), lid.clone()]
        );

        let (next_checked, next_allowlist) = toggled_selection(&merged, &partial, &partial);
        assert!(next_checked.contains(&merged.id));
        assert!(next_allowlist.contains(&pn));
        assert!(next_allowlist.contains(&lid));
        assert!(!is_partially_allowed(&merged, &next_allowlist));

        let (cleared, empty_allowlist) = toggled_selection(&merged, &next_checked, &next_allowlist);
        assert!(cleared.is_empty());
        assert!(!empty_allowlist.contains(&pn));
        assert!(!empty_allowlist.contains(&lid));

        let (selected, selected_allow) = selecting_identities(
            &[merged.clone(), other.clone()],
            &HashSet::new(),
            &HashSet::new(),
        );
        assert_eq!(selected.len(), 2);
        assert!(selected_allow.contains(&lid));
    }

    #[test]
    fn a_group_uses_its_group_jid_and_never_a_direct_chat() {
        let group = chat("123456789@g.us", Some("Family"), true);
        assert_eq!(group_jid(&group).as_deref(), Some("123456789@g.us"));
        let direct = chat("15550100@s.whatsapp.net", Some("Ana"), false);
        assert_eq!(group_jid(&direct), None);
    }

    #[test]
    fn member_count_comes_from_the_roster_or_cached_status_count() {
        let mut group = chat("123456789@g.us", Some("Family"), true);
        assert_eq!(group_member_count(&group, &MemberBoard::default()), None);

        group.members = WhatsAppMembers {
            state: WhatsAppMembersState::Ready,
            count: Some(4),
            fetched_at: None,
            error: None,
            members: Vec::new(),
        };
        assert_eq!(group_member_count(&group, &MemberBoard::default()), Some(4));

        let fetched = MemberBoard {
            expanded: true,
            loading: false,
            loaded: Some(WhatsAppMembers {
                state: WhatsAppMembersState::Ready,
                count: Some(3),
                fetched_at: None,
                error: None,
                members: Vec::new(),
            }),
            error: None,
        };
        assert_eq!(group_member_count(&group, &fetched), Some(3));

        let direct = chat("15550100@s.whatsapp.net", Some("Ana"), false);
        assert_eq!(group_member_count(&direct, &MemberBoard::default()), None);
    }

    #[test]
    fn member_rows_show_a_name_or_unknown_and_formatted_number() {
        let named = WhatsAppChatMember {
            jid: "15550100@s.whatsapp.net".to_owned(),
            display_name: Some("Ana Lima".to_owned()),
            phone_number: Some("15550100".to_owned()),
            is_admin: false,
            alias_jids: vec!["15550100@s.whatsapp.net".to_owned()],
        };
        assert_eq!(member_name(&named), "Ana Lima");
        assert_eq!(format_phone("15550100"), "+15550100");
        assert_eq!(format_phone("15550001111"), "+1 555 000 1111");

        let unnamed = WhatsAppChatMember {
            display_name: None,
            phone_number: None,
            ..named
        };
        assert_eq!(member_name(&unnamed), "Unknown name");
        assert_eq!(members_label(3), "3 members");
        assert_eq!(members_label(1), "1 member");
    }

    #[test]
    fn message_label_shows_total_and_pending_suffix() {
        let imported_only = WhatsAppMessageCount {
            imported: 4,
            pending: 0,
            total: 4,
        };
        assert_eq!(messages_label(&imported_only), "4 messages");

        let with_pending = WhatsAppMessageCount {
            imported: 3,
            pending: 2,
            total: 5,
        };
        assert_eq!(messages_label(&with_pending), "5 messages · 2 pending");
    }
}
