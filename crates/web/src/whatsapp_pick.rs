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

use std::collections::HashSet;

use dioxus::prelude::*;
use strands_api_types::{WhatsAppChat, WhatsAppImportReport, WhatsAppLinkState, WhatsAppStatus};

use crate::api;
use crate::routes::Route;
use crate::state::{self, EmptyNotice, RetryNotice, Skeleton};

/// The WhatsApp connector's registry id (`crates/server/src/connectors/whatsapp.rs::ID`).
pub const WHATSAPP_CONNECTOR_ID: &str = "whatsapp";

/// `/connectors/whatsapp/import`: read the link state, then either point at
/// Settings or show the conversation picker.
#[component]
pub fn WhatsAppPickOnly() -> Element {
    let mut attempt = use_signal(|| 0_u32);
    let status = use_resource(move || async move {
        let _ = attempt();
        api::whatsapp_status().await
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
    let mut checked = use_signal(|| {
        status
            .chats
            .iter()
            .filter(|chat| chat.allowed)
            .map(|chat| chat.jid.clone())
            .collect::<HashSet<String>>()
    });
    let mut add_number = use_signal(String::new);
    let mut add_error = use_signal(|| None::<String>);
    let mut add_busy = use_signal(|| false);
    let mut sync_busy = use_signal(|| false);
    let mut importing = use_signal(|| false);
    let mut import_error = use_signal(|| None::<String>);
    let mut report = use_signal(|| None::<WhatsAppImportReport>);

    let base = status.clone();
    let snapshot = match add_answer() {
        Some((from, fresh)) if from == base => fresh,
        _ => base.clone(),
    };
    let chats = snapshot.chats.clone();
    let needle = query().trim().to_lowercase();
    let visible: Vec<WhatsAppChat> = chats
        .iter()
        .filter(|chat| matches_search(chat, &needle))
        .cloned()
        .collect();

    let checked_now = checked();
    let ticked = checked_now.len();

    let do_import = use_callback(move |_: ()| {
        if importing() || checked().is_empty() {
            return;
        }
        let jids: Vec<String> = checked().into_iter().collect();
        importing.set(true);
        import_error.set(None);
        spawn(async move {
            // The allowlist is the import's whole input: it is written first,
            // then the backlog is drained against it in a second call.
            match api::whatsapp_set_allowlist(jids).await {
                Ok(_) => match api::whatsapp_import().await {
                    Ok(result) => {
                        report.set(Some(result));
                        importing.set(false);
                        onchanged.call(());
                    }
                    Err(error) => {
                        import_error.set(Some(format!(
                            "Import failed ({}).",
                            state::describe(&error)
                        )));
                        importing.set(false);
                    }
                },
                Err(error) => {
                    import_error.set(Some(format!(
                        "Could not save the allowlist ({}).",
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
                            move |_| {
                                let mut set = checked();
                                for chat in visible.iter() {
                                    set.insert(chat.jid.clone());
                                }
                                checked.set(set);
                            }
                        },
                        "Select all"
                    }
                    button {
                        class: "button",
                        r#type: "button",
                        "data-testid": "wa-chat-clear",
                        disabled: ticked == 0,
                        onclick: move |_| checked.set(HashSet::new()),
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

                if visible.is_empty() {
                    EmptyNotice {
                        title: "No conversations match that search.".to_owned(),
                        hint: "Try a different name or number, or clear the search.".to_owned(),
                    }
                } else {
                    div { class: "whatsapp-chat-list", role: "group", "aria-label": "Conversations",
                        for chat in visible.iter().cloned() {
                            {
                                let is_checked = checked_now.contains(&chat.jid);
                                let jid = chat.jid.clone();
                                let jid2 = chat.jid.clone();
                                let name = display_name(&chat);
                                rsx! {
                                    div {
                                        key: "{chat.jid}",
                                        class: if is_checked { "candidate-card checked" } else { "candidate-card" },
                                        role: "checkbox",
                                        "aria-checked": if is_checked { "true" } else { "false" },
                                        "aria-label": "{name}",
                                        tabindex: "0",
                                        "data-testid": "wa-chat-row",
                                        "data-jid": "{chat.jid}",
                                        onclick: move |_| {
                                            let mut set = checked();
                                            if set.contains(&jid) {
                                                set.remove(&jid);
                                            } else {
                                                set.insert(jid.clone());
                                            }
                                            checked.set(set);
                                        },
                                        onkeydown: move |event| {
                                            let key = event.key().to_string();
                                            if key == "Enter" || key == " " {
                                                event.prevent_default();
                                                let mut set = checked();
                                                if set.contains(&jid2) {
                                                    set.remove(&jid2);
                                                } else {
                                                    set.insert(jid2.clone());
                                                }
                                                checked.set(set);
                                            }
                                        },
                                        span { class: "candidate-label", "{name}" }
                                        if chat.is_group {
                                            span { class: "kind-chip", "data-testid": "wa-chat-group-badge", "Group" }
                                        }
                                        span { class: "sub", "{chat.member_count} members" }
                                        if chat.buffered_messages > 0 {
                                            span { class: "sub", "data-testid": "wa-chat-waiting", "{chat.buffered_messages} waiting" }
                                        }
                                        span { class: "check-mark", "aria-hidden": "true", if is_checked { "✓" } else { "" } }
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
                                    // The route allowlists the chat as it creates it, so
                                    // the new jid is already picked here.
                                    if let Some(jid) = newly_added_jid(&before, &fresh) {
                                        let mut set = checked();
                                        set.insert(jid);
                                        checked.set(set);
                                    }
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
                    spawn(async move {
                        let _ = api::whatsapp_sync().await;
                        sync_busy.set(false);
                        onchanged.call(());
                    });
                },
                if sync_busy() { "Syncing…" } else { "Sync now" }
            }

            if let Some(message) = import_error() {
                RetryNotice { message, onretry: move |_| do_import(()) }
            }

            if let Some(result) = report() {
                div { class: "import-result", role: "status", "aria-live": "polite", "data-testid": "wa-import-result",
                    if result.allowlist_empty {
                        p { class: "sub", "Pick the chats to import first." }
                    } else {
                        p {
                            "Imported {result.chats_imported} · skipped {result.chats_skipped} · notes {result.notes_created} · media skipped {result.media_skipped}."
                        }
                    }
                }
            }

            footer { class: "import-footer whatsapp-picker-footer",
                p { class: "import-summary", id: "import-summary", "aria-live": "polite",
                    if ticked == 0 { "Nothing selected yet" } else { "Import {ticked} {plural(ticked)}" }
                }
                button {
                    class: "button button-primary",
                    r#type: "button",
                    "data-testid": "wa-chat-import",
                    disabled: ticked == 0 || importing(),
                    onclick: move |_| do_import(()),
                    if importing() { "Importing…" } else { "Import {ticked} {plural(ticked)}" }
                }
            }
        }
    }
}

/// The chat's display name, falling back to the JID's number the way the
/// server does for a chat with none on file (`default_display_name` in
/// `crates/server/src/whatsapp/mod.rs`).
/// `conversation`/`conversations`, so the footer never says "Import 1 conversations".
fn plural(count: usize) -> &'static str {
    if count == 1 {
        "conversation"
    } else {
        "conversations"
    }
}

fn display_name(chat: &WhatsAppChat) -> String {
    chat.display_name
        .clone()
        .unwrap_or_else(|| chat.jid.split('@').next().unwrap_or(&chat.jid).to_owned())
}

/// Match a conversation by display name, JID, or phone digits.
///
/// Digits match direct chats only: a query like `555` should find the phone
/// number, not a group whose internal id happens to contain it.
fn matches_search(chat: &WhatsAppChat, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if display_name(chat).to_lowercase().contains(needle) {
        return true;
    }
    if chat.jid.to_lowercase().contains(needle) {
        return true;
    }
    let digits: String = needle.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() || chat.is_group {
        return false;
    }
    let jid_digits: String = chat.jid.chars().filter(char::is_ascii_digit).collect();
    jid_digits.contains(&digits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(jid: &str, name: Option<&str>, is_group: bool) -> WhatsAppChat {
        WhatsAppChat {
            jid: jid.to_owned(),
            display_name: name.map(str::to_owned),
            is_group,
            member_count: 0,
            buffered_messages: 0,
            allowed: false,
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
        assert!(!matches_search(&group, "123456789"));
    }
}

/// The jid add-by-number just created: whichever jid the fresh snapshot has
/// that the previous one did not, since `POST /whatsapp/chats` both creates
/// and allowlists the chat in one call.
fn newly_added_jid(previous: &[WhatsAppChat], fresh: &WhatsAppStatus) -> Option<String> {
    let before: HashSet<&str> = previous.iter().map(|chat| chat.jid.as_str()).collect();
    fresh
        .chats
        .iter()
        .find(|chat| !before.contains(chat.jid.as_str()))
        .map(|chat| chat.jid.clone())
}
