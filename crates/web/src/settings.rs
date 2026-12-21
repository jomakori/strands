//! Connector settings screen (T13): one row per registered connector, each with its
//! scopes, a status chip, and — when the connector's own status check failed — its
//! error text. A failing connector's row renders inline; it never blocks the others
//! or the page itself (ticket acceptance).
//!
//! WhatsApp (T28) is the one row with a live lifecycle: its panel polls the link
//! status while it is mounted, so pairing moves the chip to Connected without a
//! page reload, and the QR it renders is the one the phone scans.
//!
//! Reached at `/settings`. Loads through [`crate::api::list_connectors`] with
//! `use_resource` (the same fetch-on-mount shape `use_resource`'s own docs show),
//! so the list re-fetches whenever the component remounts and needs no manual
//! wiring for the pending/ready states.

use dioxus::prelude::*;
use strands_api_types::{
    ConnectorStatus, ConnectorSummary, WhatsAppImportReport, WhatsAppLinkState, WhatsAppStatus,
};

use crate::api;
use crate::nav::ScreenHead;
use crate::photos_pick;
use crate::routes::Route;
use crate::state::{self, EmptyNotice, RetryNotice, Skeleton};

/// How often the WhatsApp panel asks the server for the link state. Two seconds:
/// fast enough that scanning a QR feels immediate, slow enough that an idle
/// settings tab is not a request stream.
const WHATSAPP_POLL: u32 = 2_000;

/// What a sync reports: counts, plus the attachments it had to skip. An empty
/// allowlist asks for a pick instead of narrating a skip count.
fn imported_line(report: &WhatsAppImportReport) -> String {
    if report.allowlist_empty {
        return "Pick the chats to import first.".to_owned();
    }
    let mut line = format!(
        "Imported {} notes from {} chats.",
        report.notes_created, report.chats_imported
    );
    if report.media_skipped > 0 {
        line.push_str(&format!(
            " {} attachments had no caption and were skipped.",
            report.media_skipped
        ));
    }
    if report.tag_fallback > 0 {
        line.push_str(&format!(
            " AI classification unavailable for {} messages — filed under Inbox.",
            report.tag_fallback
        ));
    }
    line
}

/// Quote a string as a JS double-quoted literal, for use inside
/// `dioxus::document::eval` scripts. The pairing code is server-generated
/// (letters, digits, a hyphen) but this still escapes backslashes, quotes and
/// newlines so a copy never produces broken JS.
fn quote_js_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// The whole settings screen: a back link, then the connector list.
#[component]
pub fn Settings() -> Element {
    // Bumping `attempt` is what a retry does: the resource re-runs when it changes.
    let mut attempt = use_signal(|| 0_u32);
    let connectors = use_resource(move || async move {
        let _ = attempt();
        api::list_connectors().await
    });

    rsx! {
        div { class: "app",
            ScreenHead {
                title: "Connectors".to_string(),
                title_id: Some("settings-title".to_string()),
                close_to: Route::HomeView {},
            }
            main { class: "feed", "aria-label": "Connector settings",
                div { class: "feed-inner",
                    match &*connectors.read() {
                        None => rsx! { Skeleton { lines: 3, label: "Loading connectors…" } },
                        Some(Ok(summaries)) => rsx! { ConnectorList { summaries: summaries.clone() } },
                        Some(Err(error)) => rsx! {
                            RetryNotice {
                                message: format!("Could not load connectors: {}", state::describe(error)),
                                onretry: move |_| attempt += 1,
                            }
                        },
                    }
                }
            }
        }
    }
}

/// The row list, or a short empty state when the registry has nothing registered.
#[component]
fn ConnectorList(summaries: Vec<ConnectorSummary>) -> Element {
    if summaries.is_empty() {
        return rsx! {
            EmptyNotice {
                title: "No connectors registered.".to_owned(),
                hint: "Connectors appear here once the server has one configured.".to_owned(),
            }
        };
    }

    rsx! {
        div { class: "connector-list", id: "connector-list", role: "list", "aria-label": "Connectors",
            for summary in summaries.iter() {
                if summary.id == "whatsapp" {
                    // The WhatsApp row drives its own status from the link
                    // endpoint: the registry summary is a snapshot, and pairing
                    // happens after it was taken.
                    WhatsAppRow { key: "{summary.id}", summary: summary.clone() }
                } else if summary.id == photos_pick::PHOTOS_CONNECTOR_ID {
                    // Photos carries its pick panel on the row itself: it has no
                    // preview to browse, so the row is where the import happens.
                    PhotosRow { key: "{summary.id}", summary: summary.clone() }
                } else {
                    ConnectorRow { key: "{summary.id}", summary: summary.clone() }
                }
            }
        }
    }
}

/// One connector's row: label, scopes, a status chip, and its error text if it has one.
/// Rendered purely from its own [`ConnectorSummary`] — a neighbour's failure cannot
/// reach in and change this row's markup.
#[component]
fn ConnectorRow(summary: ConnectorSummary) -> Element {
    let act = match summary.status {
        Some(ConnectorStatus::Connected) => "Manage",
        _ => "Connect",
    };

    rsx! {
        article { class: "connector-row", "data-connector-id": "{summary.id}", role: "listitem",
            Link {
                class: "connector-open",
                to: Route::ConnectorScreen { id: summary.id.clone() },
                "aria-label": "{act} {summary.label}",
                span { class: "connector-label", "{summary.label}" }
                StatusChip { status: summary.status, has_error: summary.error.is_some() }
                span { class: "connector-act", "{act}" }
                svg {
                    class: "connector-chevron",
                    width: "16",
                    height: "16",
                    view_box: "0 0 24 24",
                    fill: "none",
                    stroke: "currentColor",
                    stroke_width: "1.8",
                    stroke_linecap: "round",
                    stroke_linejoin: "round",
                    "aria-hidden": "true",
                    path { d: "m9 6 6 6-6 6" }
                }
            }
            if !summary.scopes.is_empty() {
                ul { class: "connector-scopes", "aria-label": "Scopes",
                    for scope in summary.scopes.iter() {
                        li { class: "connector-scope", "{scope}" }
                    }
                }
            }
            if let Some(error) = &summary.error {
                p { class: "connector-error", "data-connector-error": "true", "{error}" }
            }
        }
    }
}

/// The Photos row (B5): the registry summary, then the pick panel.
///
/// The panel is on the row rather than behind the connector screen because a
/// pick has nothing to preview — the user starts it, picks in Google's UI, and
/// the notes appear. The row still links to the screen (for scopes and the
/// disconnect action); the pick lives here as well so the common case is one
/// tap from Settings.
#[component]
fn PhotosRow(summary: ConnectorSummary) -> Element {
    rsx! {
        article { class: "connector-row connector-photos", "data-connector-id": "{summary.id}",
            role: "listitem",
            div { class: "connector-head",
                Link {
                    class: "connector-open",
                    to: Route::ConnectorScreen { id: summary.id.clone() },
                    "aria-label": "Open {summary.label}",
                    span { class: "connector-label", "{summary.label}" }
                }
                StatusChip { status: summary.status, has_error: summary.error.is_some() }
            }
            if !summary.scopes.is_empty() {
                ul { class: "connector-scopes", "aria-label": "Scopes",
                    for scope in summary.scopes.iter() {
                        li { class: "connector-scope", "{scope}" }
                    }
                }
            }
            if let Some(error) = &summary.error {
                p { class: "connector-error", "data-connector-error": "true", "{error}" }
            }
            photos_pick::PhotoPicker { status: summary.status }
        }
    }
}

/// The WhatsApp row (T28): live link state, the QR/pair code while a
/// pairing is open, and the four actions the bridge supports.
///
/// The panel polls [`api::whatsapp_status`] for as long as it is mounted, so the
/// chip follows the link without the user reloading anything: scan the code and
/// the next poll says Connected. Nothing else on the screen polls, and a failed
/// link is a message in this row, not an error that replaces the list.
#[component]
fn WhatsAppRow(summary: ConnectorSummary) -> Element {
    let mut link = use_signal(|| None::<WhatsAppStatus>);
    let mut error = use_signal(|| summary.error.clone());
    let mut notice = use_signal(|| None::<String>);
    let mut busy = use_signal(|| false);
    // Phone-pairing toggle; while on, the pairing code replaces the QR view.
    let mut use_phone = use_signal(|| false);
    let mut phone_number = use_signal(String::new);
    let mut phone_busy = use_signal(|| false);
    let mut phone_error = use_signal(|| None::<String>);

    use_future(move || async move {
        loop {
            match api::whatsapp_status().await {
                Ok(status) => {
                    // The server's own failure text (a dropped bridge, a failed
                    // unlink) is the honest one to show; clear it when it goes.
                    error.set(status.last_error.clone());
                    link.set(Some(status));
                }
                Err(failure) => error.set(Some(format!("Could not read the link: {failure}"))),
            }
            gloo_timers::future::TimeoutFuture::new(WHATSAPP_POLL).await;
        }
    });

    let snapshot = link();
    let state = snapshot.as_ref().map(|status| status.state.clone());

    let phone_code = use_phone()
        && matches!(
            &state,
            Some(WhatsAppLinkState::AwaitingScan {
                pair_code: Some(_),
                ..
            })
        );
    let (chip_key, chip_text) = match (&state, error().is_some()) {
        (Some(WhatsAppLinkState::Linked), _) => ("connected", "Connected"),
        (Some(WhatsAppLinkState::AwaitingScan { .. }), _) if phone_code => {
            ("needs-sign-in", "Enter the code")
        }
        (Some(WhatsAppLinkState::AwaitingScan { .. }), _) => ("needs-sign-in", "Scan the code"),
        (Some(WhatsAppLinkState::Failed { .. }), _) => ("error", "Bridge down"),
        (Some(WhatsAppLinkState::Unlinked), true) => ("error", "Link failed"),
        (Some(WhatsAppLinkState::Unlinked), false) => ("disconnected", "Disconnected"),
        (None, true) => ("error", "Error"),
        (None, false) => match summary.status {
            Some(ConnectorStatus::Connected) => ("connected", "Connected"),
            Some(ConnectorStatus::NeedsSignIn) => ("needs-sign-in", "Needs sign-in"),
            Some(ConnectorStatus::Error) => ("error", "Error"),
            _ => ("disconnected", "Disconnected"),
        },
    };

    rsx! {
        article { class: "connector-row connector-whatsapp", "data-connector-id": "whatsapp",
            role: "listitem",
            div { class: "connector-head",
                span { class: "connector-label", "{summary.label}" }
                span { class: "status-chip", "data-status": "{chip_key}", "{chip_text}" }
            }

            // The phone-number alternative to scanning a QR (T28 follow-up): a
            // toggle beside the QR row, not instead of it, so the first of the
            // two to complete wins and neither cancels the other.
            if !matches!(state, Some(WhatsAppLinkState::Linked)) {
                div { class: "whatsapp-pair", "data-testid": "wa-pair-phone-panel",
                    button {
                        class: "whatsapp-action",
                        r#type: "button",
                        "data-testid": "wa-pair-phone-toggle",
                        onclick: move |_| use_phone.set(!use_phone()),
                        if use_phone() { "Use the QR code instead" } else { "Use phone number instead" }
                    }
                    if use_phone() {
                        div { class: "whatsapp-add-chat", "data-testid": "wa-pair-phone-form",
                            label { class: "whatsapp-add-label", r#for: "wa-pair-phone-input", "Pair by phone number" }
                            input {
                                id: "wa-pair-phone-input",
                                class: "whatsapp-add-input",
                                r#type: "text",
                                inputmode: "tel",
                                "data-testid": "wa-pair-phone-input",
                                placeholder: "+1 555 123 4567",
                                value: "{phone_number}",
                                oninput: move |event| phone_number.set(event.value()),
                            }
                            button {
                                class: "button",
                                r#type: "button",
                                "data-testid": "wa-pair-phone-submit",
                                disabled: phone_busy() || phone_number().trim().is_empty(),
                                onclick: move |_| {
                                    let phone = phone_number().trim().to_owned();
                                    if phone.is_empty() {
                                        return;
                                    }
                                    phone_busy.set(true);
                                    phone_error.set(None);
                                    spawn(async move {
                                        match api::whatsapp_pair_with_phone(phone).await {
                                            Ok(status) => {
                                                error.set(status.last_error.clone());
                                                link.set(Some(status));
                                            }
                                            Err(failure) => phone_error.set(Some(state::describe(&failure))),
                                        }
                                        phone_busy.set(false);
                                    });
                                },
                                "Pair"
                            }
                            if let Some(message) = phone_error() {
                                p { class: "load-error-text", "data-testid": "wa-pair-phone-error", "{message}" }
                            }
                        }
                    }
                }
            }

            match &state {
                Some(WhatsAppLinkState::AwaitingScan { qr, pair_code, expires_in_seconds }) => rsx! {
                    div { class: "whatsapp-pair",
                        if !use_phone() {
                            if let Some(payload) = qr {
                                div { class: "whatsapp-qr-wrap",
                                    img {
                                        class: "whatsapp-qr",
                                        src: api::whatsapp_qr_url(payload),
                                        alt: "WhatsApp pairing QR code",
                                        width: "220",
                                        height: "220",
                                    }
                                }
                            }
                        }
                        if use_phone() {
                            if let Some(code) = pair_code {
                                div { class: "whatsapp-pair-code-row",
                                    div {
                                        class: "whatsapp-pair-code",
                                        role: "group",
                                        "aria-label": "Pairing code {code}",
                                        "data-testid": "wa-pair-code",
                                        for (group_index, group) in code.split('-').enumerate() {
                                            if group_index > 0 {
                                                span { class: "pair-code-dash", "-" }
                                            }
                                            for ch in group.chars() {
                                                span { class: "pair-code-seg", "{ch}" }
                                            }
                                        }
                                    }
                                    button {
                                        class: "whatsapp-copy-code",
                                        r#type: "button",
                                        "data-testid": "wa-pair-copy",
                                        "aria-label": "Copy pairing code",
                                        title: "Copy pairing code",
                                        onclick: {
                                            let code = code.clone();
                                            move |_| {
                                                let script = format!(
                                                    "navigator.clipboard?.writeText({})",
                                                    quote_js_string(&code)
                                                );
                                                let _ = dioxus::document::eval(&script);
                                            }
                                        },
                                        svg {
                                            width: "18",
                                            height: "18",
                                            view_box: "0 0 24 24",
                                            fill: "none",
                                            stroke: "currentColor",
                                            stroke_width: "1.7",
                                            stroke_linecap: "round",
                                            stroke_linejoin: "round",
                                            "aria-hidden": "true",
                                            rect { x: "8", y: "8", width: "12", height: "12", rx: "2" }
                                            path { d: "M16 8V6a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v8a2 2 0 0 0 2 2h2" }
                                        }
                                    }
                                }
                            }
                        }
                        div { class: "whatsapp-pair-notice", role: "note",
                            p { class: "instructions",
                                if use_phone() {
                                    "On the phone: WhatsApp → Settings → Linked devices → Link a device → Link with phone number, then enter this code."
                                } else {
                                    "On the phone: WhatsApp → Settings → Linked devices → Link a device, then point the camera at this code."
                                }
                            }
                            p { class: "expiry",
                                "The code expires in about {*expires_in_seconds / 60} minutes; this row refreshes it on its own."
                            }
                        }
                    }
                },
                Some(WhatsAppLinkState::Linked)
                | Some(WhatsAppLinkState::Unlinked)
                | Some(WhatsAppLinkState::Failed { .. })
                | None => rsx! {},
            }

            if let Some(message) = error() {
                p { class: "connector-error", "data-connector-error": "true", "{message}" }
            }
            if let Some(message) = notice() {
                p { class: "whatsapp-notice", "data-whatsapp-notice": "true", "{message}" }
            }

            div { class: "whatsapp-actions",
                match state {
                    Some(WhatsAppLinkState::Linked) => rsx! {
                        Link {
                            class: "whatsapp-action",
                            "data-testid": "wa-choose-chats",
                            to: Route::ImportWizard { id: summary.id.clone() },
                            "Choose chats"
                        }
                        button {
                            class: "whatsapp-action",
                            r#type: "button",
                            disabled: busy(),
                            onclick: move |_| {
                                busy.set(true);
                                notice.set(None);
                                spawn(async move {
                                    match api::whatsapp_sync().await {
                                        Ok(report) => {
                                            error.set(None);
                                            // A3: a sync may be what makes the
                                            // history arrive, so the receipt is
                                            // read off the refreshed snapshot. No
                                            // chats means there was nothing to
                                            // count — the answer is why, not
                                            // "Imported 0 notes from 0 chats".
                                            let line = match api::whatsapp_status().await {
                                                Ok(status) => {
                                                    error.set(status.last_error.clone());
                                                    let no_chats = status.chats.is_empty();
                                                    // A3: only a linked phone can
                                                    // be waiting for a sync; with
                                                    // no link the receipt names
                                                    // the connection instead of a
                                                    // sync that will never come.
                                                    let receipt = if no_chats {
                                                        match &status.state {
                                                            WhatsAppLinkState::Linked => {
                                                                state::WHATSAPP_ZERO_CHAT_LINE
                                                            }
                                                            WhatsAppLinkState::Unlinked => {
                                                                state::WHATSAPP_UNLINKED_META
                                                            }
                                                            WhatsAppLinkState::AwaitingScan {
                                                                ..
                                                            } => state::WHATSAPP_PAIRING_META,
                                                            WhatsAppLinkState::Failed { .. } => {
                                                                state::WHATSAPP_FAILED_META
                                                            }
                                                        }
                                                        .to_owned()
                                                    } else {
                                                        imported_line(&report)
                                                    };
                                                    link.set(Some(status));
                                                    receipt
                                                }
                                                Err(_) => imported_line(&report),
                                            };
                                            notice.set(Some(line));
                                        }
                                        Err(failure) => error.set(Some(format!("Sync failed: {failure}"))),
                                    }
                                    busy.set(false);
                                });
                            },
                            "Sync now"
                        }
                        button {
                            class: "whatsapp-action whatsapp-danger",
                            r#type: "button",
                            disabled: busy(),
                            onclick: move |_| {
                                busy.set(true);
                                notice.set(None);
                                spawn(async move {
                                    match api::whatsapp_disconnect().await {
                                        Ok(status) => {
                                            error.set(status.last_error.clone());
                                            link.set(Some(status));
                                            notice.set(Some("The phone is unlinked and the stored session is purged.".to_owned()));
                                        }
                                        Err(failure) => error.set(Some(format!("Disconnect failed: {failure}"))),
                                    }
                                    busy.set(false);
                                });
                            },
                            "Disconnect"
                        }
                    },
                    _ => rsx! {
                        button {
                            class: "whatsapp-action",
                            r#type: "button",
                            disabled: busy(),
                            onclick: move |_| {
                                busy.set(true);
                                notice.set(None);
                                spawn(async move {
                                    match api::whatsapp_pair().await {
                                        Ok(status) => {
                                            error.set(status.last_error.clone());
                                            link.set(Some(status));
                                        }
                                        Err(failure) => error.set(Some(format!("Could not start pairing: {failure}"))),
                                    }
                                    busy.set(false);
                                });
                            },
                            if error().is_some() { "Retry pairing" } else { "Connect" }
                        }
                    },
                }
            }
        }
    }
}

/// The chip: one of the four known statuses, or "Error" when the connector's own
/// status check failed (its message lives in [`ConnectorRow`]'s error text, not here).
#[component]
pub(crate) fn StatusChip(status: Option<ConnectorStatus>, has_error: bool) -> Element {
    let (key, text) = match status {
        Some(ConnectorStatus::Connected) => ("connected", "Connected"),
        Some(ConnectorStatus::NeedsSignIn) => ("needs-sign-in", "Needs sign-in"),
        Some(ConnectorStatus::Disconnected) => ("disconnected", "Disconnected"),
        Some(ConnectorStatus::Error) => ("error", "Error"),
        None if has_error => ("error", "Error"),
        None => ("disconnected", "Disconnected"),
    };

    rsx! {
        span { class: "status-chip", "data-status": "{key}", "{text}" }
    }
}
