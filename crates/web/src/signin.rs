//! The sign-in screen the gate puts in front of the app (T24).
//!
//! Everything the app proper shows — the grid, the chips, the counts, the settings and account
//! links — lives below the router, so swapping the router out for this screen removes all of it.
//! There is exactly one control here, and it leaves the app for the server's OIDC start.

use dioxus::prelude::*;

use crate::session;

/// The signed-out screen: product name, what the app is for, and the two policy pages a
/// visitor is entitled to read before they hand over an account.
///
/// `next` is the route the visitor was trying to reach, so signing in returns them there
/// instead of dumping everybody on the grid.
#[component]
pub fn SignIn(next: String) -> Element {
    let href = session::sign_in_href(&next);
    rsx! {
        main { class: "gate", id: "gate",
            div { class: "gate-card",
                h1 { class: "gate-title", "Strands" }
                p { class: "gate-line", "A note for every tag." }
                p { class: "gate-about",
                    "Save a note or a link, file it under a tag, and ask what that tag has been \
                     collecting. Signing in with Google returns your name and address and nothing \
                     more: no mailbox is read, and Photos is only touched if you connect it yourself."
                }
                a { class: "gate-cta", id: "sign-in", href: "{href}", "Sign in with Google" }
                nav { class: "gate-links", "aria-label": "Legal",
                    a { class: "gate-link", id: "gate-privacy", href: "/privacy", "Privacy" }
                    a { class: "gate-link", id: "gate-terms", href: "/terms", "Terms" }
                }
            }
        }
    }
}

/// The probe is still in flight: brand only.
///
/// This is not decoration. Rendering the gate first and swapping it out when `/api/v1/me`
/// answers would make every signed-in reload flash a sign-in screen, and rendering the app
/// first would leak the shell to visitors who have no session. Neither is acceptable, so the
/// only thing on screen while we ask is the wordmark.
#[component]
pub fn Probing() -> Element {
    rsx! {
        div { class: "gate gate-probing", id: "gate-probing",
            span { class: "gate-title", "Strands" }
        }
    }
}
