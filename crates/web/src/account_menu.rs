//! The account orb in the top row: identity, the screen menu, and sign out (T36).

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use strands_keymap::Action;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Document, PointerEvent};

use crate::api;
use crate::keys::{Shortcuts, focus};
use crate::routes::Route;
use crate::session::{self, Session};

/// The four screens the menu opens, in reading order; sign out is not navigation.
const ITEMS: [(&str, &str); 4] = [
    ("settings", "Settings"),
    ("connectors", "Connectors"),
    ("imports", "Import status"),
    ("shortcuts", "Keyboard shortcuts"),
];

#[component]
pub fn AccountMenu() -> Element {
    let shortcuts = use_context::<Shortcuts>();
    // The shell holds the flag because an open menu is a keyboard overlay: the keymap has
    // to know about it.
    let mut open = shortcuts.account_open;
    // The flag lives in the shell, which outlives this component: a stale `true` would
    // keep the next screen inside the menu overlay.
    use_drop(move || open.set(false));
    let mut note = use_signal(|| None::<String>);
    let session = use_context::<Signal<Session>>();
    let navigator = use_navigator();

    use_dismiss(open);
    // Focus the first item once the menu is on the page; a menu is not a modal, so Tab stays free.
    use_effect(move || {
        if open() {
            note.set(None);
            focus("#acctMenu [role='menuitem']");
        }
    });

    let identity = match &*session.read() {
        Session::SignedIn(profile) if !profile.name.trim().is_empty() => profile.name.clone(),
        Session::SignedIn(profile) => profile.email.clone(),
        _ => "Signed in".to_string(),
    };
    let status = note.read().clone();

    rsx! {
        div { class: "acct",
            // Keys belong to the menu while it is up: focus can still be on the orb for a
            // frame, and the page behind must not act on `v` or `/` in the meantime.
            onkeydown: move |event| {
                if !open() {
                    return;
                }
                match event.key().to_string().as_str() {
                    "ArrowDown" => {
                        event.prevent_default();
                        event.stop_propagation();
                        step(1);
                    }
                    "ArrowUp" => {
                        event.prevent_default();
                        event.stop_propagation();
                        step(-1);
                    }
                    // Tab leaves the menu the way it leaves any menu: focus moves on and
                    // the menu closes behind it.
                    "Tab" => open.set(false),
                    _ => {}
                }
            },
            button {
                class: "acct-orb",
                id: "acctBtn",
                r#type: "button",
                "aria-haspopup": "menu",
                "aria-expanded": if open() { "true" } else { "false" },
                "aria-label": "Account menu",
                "aria-controls": "acctMenu",
                title: "Account",
                onclick: move |_| open.toggle(),
                OrbGlyph {}
            }
            if open() {
                div {
                    class: "menu",
                    id: "acctMenu",
                    role: "menu",
                    "aria-label": "Account",
                    Link {
                        class: "menu-head",
                        role: "menuitem",
                        "data-i": "0",
                        to: Route::Account {},
                        onclick: move |_| open.set(false),
                        span { class: "orb-glyph", "aria-hidden": "true", OrbGlyph {} }
                        span { class: "menu-who",
                            strong { "Your account" }
                            span { class: "menu-id", id: "acct-id", "{identity}" }
                        }
                    }
                    for (index, (target, label)) in ITEMS.into_iter().enumerate() {
                        button {
                            key: "{target}",
                            class: "mi",
                            id: "acct-m-{target}",
                            r#type: "button",
                            role: "menuitem",
                            "data-m": "{target}",
                            "data-i": "{index + 1}",
                            onclick: move |_| {
                                open.set(false);
                                match target {
                                    "shortcuts" => shortcuts.raise(Action::OpenHelp),
                                    // Settings, connectors and import status all live on the
                                    // connectors screen: it is the only surface that shows them.
                                    _ => {
                                        navigator.push(Route::Settings {});
                                    }
                                }
                            },
                            "{label}"
                        }
                    }
                    button {
                        class: "mi danger",
                        id: "acct-m-signout",
                        r#type: "button",
                        role: "menuitem",
                        "data-m": "signout",
                        "data-i": "5",
                        onclick: move |_| {
                            spawn(async move {
                                match api::logout().await {
                                    Ok(()) => {
                                        open.set(false);
                                        session::refused();
                                    }
                                    Err(_) => {
                                        note.set(Some("Could not sign out. Try again.".to_owned()));
                                    }
                                }
                            });
                        },
                        "Sign out"
                    }
                    p {
                        class: "menu-note",
                        role: "status",
                        hidden: status.is_none(),
                        {status.clone().unwrap_or_default()}
                    }
                }
            }
        }
    }
}

/// A person mark, shared by the orb and the menu header.
#[component]
fn OrbGlyph() -> Element {
    rsx! {
        svg {
            width: "20",
            height: "20",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "1.7",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            "aria-hidden": "true",
            circle { cx: "12", cy: "8.5", r: "3.5" }
            path { d: "M4.8 20a7.2 7.2 0 0 1 14.4 0" }
        }
    }
}

/// Move focus one item down (`1`) or up (`-1`), wrapping at both ends.
fn step(delta: i32) {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    let Ok(items) = document.query_selector_all("#acctMenu [data-i]") else {
        return;
    };
    let count = items.length() as i32;
    if count == 0 {
        return;
    }
    let current = document
        .active_element()
        .and_then(|element| element.get_attribute("data-i"))
        .and_then(|index| index.parse::<i32>().ok())
        .unwrap_or(-1);
    let next = if current < 0 {
        if delta > 0 { 0 } else { count - 1 }
    } else {
        (current + delta).rem_euclid(count)
    };
    focus(&format!("#acctMenu [data-i=\"{next}\"]"));
}

/// Close the menu on a pointer press that lands outside the orb and the menu.
fn use_dismiss(open: Signal<bool>) {
    let slot = use_hook(|| Rc::new(RefCell::new(None::<Dismiss>)));

    use_effect(move || {
        let shown = *open.read();
        let mut held = slot.borrow_mut();
        match (shown, held.is_some()) {
            (true, false) => *held = install(open),
            // Dropping the holder unregisters the listener; see `Drop` below, which also
            // covers a component torn down while the menu was never closed.
            (false, true) => *held = None,
            _ => {}
        }
    });
}

struct Dismiss {
    document: Document,
    listener: Closure<dyn FnMut(PointerEvent)>,
}

impl Drop for Dismiss {
    fn drop(&mut self) {
        let _ = self.document.remove_event_listener_with_callback(
            "pointerdown",
            self.listener.as_ref().unchecked_ref(),
        );
    }
}

fn install(open: Signal<bool>) -> Option<Dismiss> {
    let document = web_sys::window()?.document()?;
    let listener = {
        let document = document.clone();
        let mut open = open;
        Closure::<dyn FnMut(PointerEvent)>::new(move |event: PointerEvent| {
            let Some(target) = event
                .target()
                .and_then(|node| node.dyn_into::<web_sys::Element>().ok())
            else {
                return;
            };
            let inside = |id: &str| {
                document
                    .get_element_by_id(id)
                    .is_some_and(|node| node.contains(Some(&target)))
            };
            if inside("acctBtn") || inside("acctMenu") {
                return;
            }
            open.set(false);
        })
    };
    document
        .add_event_listener_with_callback("pointerdown", listener.as_ref().unchecked_ref())
        .ok()?;
    Some(Dismiss { document, listener })
}
