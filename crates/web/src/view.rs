//! The feed's view choice (T36): the card grid or the constellation, swapped in place.

use dioxus::prelude::*;

/// The localStorage key the choice is kept under.
pub const STORAGE_KEY: &str = "strands:view";

/// Which surface the feed is showing. Neither is a route: the URL does not change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Cards,
    Constellation,
}

impl View {
    /// The stored spelling of this view.
    pub fn stored(self) -> &'static str {
        match self {
            View::Cards => "cards",
            View::Constellation => "const",
        }
    }

    /// The view a stored string names; a missing or unknown value is the card grid.
    pub fn parse(raw: Option<&str>) -> View {
        match raw {
            Some("const") => View::Constellation,
            _ => View::Cards,
        }
    }

    /// The other view, for the `V` toggle and the selector's two buttons.
    pub fn toggled(self) -> View {
        match self {
            View::Cards => View::Constellation,
            View::Constellation => View::Cards,
        }
    }
}

/// The chosen view, provided by `App` so the shell can toggle it from the keymap.
#[derive(Clone, Copy)]
pub struct ViewChoice(pub Signal<View>);

impl ViewChoice {
    /// Fresh state, seeded from what this browser remembered.
    pub fn new() -> ViewChoice {
        ViewChoice(Signal::new(remembered()))
    }

    /// Show `view` and keep it for the next load.
    pub fn choose(self, view: View) {
        let mut current = self.0;
        current.set(view);
        remember(view);
    }

    /// Swap to the other view.
    pub fn toggle(self) {
        self.choose((self.0)().toggled());
    }
}

/// The view this browser remembered, or the card grid when nothing usable is stored.
pub fn remembered() -> View {
    let stored = storage().and_then(|storage| storage.get_item(STORAGE_KEY).ok().flatten());
    View::parse(stored.as_deref())
}

/// Keep the choice for the next load; a browser that refuses storage keeps it in memory only.
pub fn remember(view: View) {
    if let Some(storage) = storage() {
        let _ = storage.set_item(STORAGE_KEY, view.stored());
    }
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_view_survives_a_storage_round_trip() {
        for view in [View::Cards, View::Constellation] {
            assert_eq!(View::parse(Some(view.stored())), view);
        }
    }

    #[test]
    fn an_unknown_stored_value_is_the_card_grid() {
        assert_eq!(View::parse(Some("grid")), View::Cards);
        assert_eq!(View::parse(None), View::Cards);
        assert_eq!(View::parse(Some("")), View::Cards);
    }
}
