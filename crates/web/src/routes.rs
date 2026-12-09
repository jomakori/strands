//! The route table (T6, T12): the home grid, a tag's detail view, and quick capture.
//!
//! Selecting a tag from the grid pushes `/tags/:tag_id`; the grid's primary action pushes
//! `/capture`. The browser's own back action (and dioxus-router's history) return to `/`. No
//! server routing is involved — these are client-side pushes, so the bundle's static file
//! server never needs to know these paths.

// The `Routable` derive expands to a match whose last arm is a bare `unreachable!()`, which
// rustc 1.100 reports as `unreachable_code` under `-D warnings` while pointing at the derive.
// The call is the macro's, not this table's: every variant below is a live route. An attribute
// on the enum does not reach the generated impl, so the allow is file-wide, and this file
// holds nothing but the route table.
#![allow(unreachable_code)]

use dioxus::prelude::*;
use strands_keymap::Action;

use crate::account::Account;
use crate::capture::Capture;
use crate::connector::ConnectorScreen;
use crate::constellation::Constellation;
use crate::detail::TagDetail;
use crate::help::ShortcutMap;
use crate::home::HomeView;
use crate::import::ImportWizard;
use crate::keys::{self, Shortcuts};
use crate::legal::{Privacy, Terms};
use crate::pull::Pull;
use crate::search::SearchSheet;
use crate::settings::Settings;

#[derive(Clone, Debug, PartialEq, Routable)]
pub enum Route {
    // Every route renders inside the one shell layout, which is what lets the keyboard
    // listener, the search sheet and the `?` map exist once for the whole app.
    #[layout(Shell)]
    #[route("/")]
    HomeView {},

    #[route("/tags/:tag_id")]
    TagDetail { tag_id: String },

    #[route("/capture")]
    Capture {},

    #[route("/constellation")]
    Constellation {},

    #[route("/settings")]
    Settings {},

    #[route("/connectors/:id/import")]
    ImportWizard { id: String },

    #[route("/connectors/:id")]
    ConnectorScreen { id: String },

    #[route("/account")]
    Account {},

    // Public policy pages. They are routes as well as being rendered above the gate, so a
    // signed-in visitor following the same link lands on the identical page.
    #[route("/privacy")]
    Privacy {},

    #[route("/terms")]
    Terms {},
}

/// App shell: the active route, plus the overlays and the one listener every route shares.
#[component]
pub fn Shell() -> Element {
    let shortcuts = use_context_provider(Shortcuts::new);
    // The pull's state outlives both the grid and the sheet, so it is provided here rather
    // than inside either: a finger that gets half way and then loses the route must not leave
    // the panel stranded, and the keyboard's door clears whatever the last drag left behind.
    let pull = use_context_provider(Pull::new);
    let navigator = use_navigator();
    let view_choice = use_context::<crate::view::ViewChoice>();

    keys::use_listener(shortcuts);

    // The listener only raises an action; routing and sheet state change here, inside the
    // reactive runtime. Actions that belong to a screen are parked for that screen instead.
    use_effect(move || {
        let Some(action) = shortcuts.take_pending() else {
            return;
        };
        let mut state = shortcuts;
        let mut pull = pull;
        match action {
            Action::OpenSearch => {
                pull.show();
                state.search_open.set(true);
            }
            Action::CloseSearch => state.search_open.set(false),
            Action::OpenHelp => state.help_open.set(true),
            Action::CloseHelp => state.help_open.set(false),
            // Escape out of the menu puts focus back on the orb it came from.
            Action::CloseAccount => {
                state.account_open.set(false);
                crate::keys::focus("#acctBtn");
            }
            Action::CloseCompose => state.compose_open.set(false),
            Action::OpenCapture => {
                navigator.push(Route::Capture {});
            }
            Action::OpenSettings => {
                navigator.push(Route::Settings {});
            }
            // The view choice is not a route: the feed re-renders in place (T36).
            Action::ToggleView => {
                view_choice.toggle();
                // `/constellation` is a URL for one view; leaving that view from there must
                // not leave the address bar claiming otherwise.
                if matches!(use_route::<Route>(), Route::Constellation {})
                    && (view_choice.0)() == crate::view::View::Cards
                {
                    navigator.replace(Route::HomeView {});
                }
            }
            // Back replaces rather than pushes, so `Esc` out of a tag does not pile up
            // history entries the user then has to walk back through.
            Action::Back => {
                navigator.replace(Route::HomeView {});
            }
            Action::ApproveSummary
            | Action::DiscardSummary
            | Action::ToggleHistory
            | Action::ArchiveThread => state.park(action),
        }
    });

    rsx! {
        Outlet::<Route> {}
        SearchSheet {}
        ShortcutMap {}
    }
}
