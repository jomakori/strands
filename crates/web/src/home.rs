//! The home surface: five category chips, a counts header, and the tag grid.
//!
//! The grid is the server's rows: [`install`] reads `GET /api/v1/tags`, the caller's categories,
//! and each tag's threads once per app load, and maps them into [`Tag`] (T25). Until that read
//! answers the surface shows a skeleton; an empty answer is an empty state, not a sample grid;
//! a failed read offers the same retry control as every other fetch-backed surface. A 401 never
//! reaches these states — the client hands it to the gate (T24) through `session::refused`.
//!
//! Filtering is component state only — pressing a chip recomputes the visible set and the
//! grid re-renders in place. No navigation, no reload, no server round trip (spec §7.1).
//!
//! The grid itself lives in a context signal (provided by `App`) so quick capture (T12) can
//! insert a note optimistically and have the grid show it on the way back.

use std::collections::HashMap;

use dioxus::prelude::*;
use strands_api_types::{CategorySummary, TagSummary, ThreadSummary};
use uuid::Uuid;

use crate::api::{self, ApiError};
use crate::compose::{NewStrandFab, NewStrandSheet};
use crate::constellation::ConstellationGraph;
use crate::data::{self, CategoryView, Tag};
use crate::keys::{self, Shortcuts};
use crate::nav::TopRow;
use crate::pull::{self, Drag, Pull};
use crate::routes::Route;
use crate::state::{self, EmptyNotice, RetryNotice, Skeleton};
use crate::view::{View, ViewChoice};

/// The grid every surface reads: the app provides it once, capture mutates it, home renders it.
#[derive(Clone, Copy)]
pub struct Grid(pub Signal<Vec<Tag>>);

/// Where the grid's one read stands. The rows live in [`Grid`]; this says whether they are
/// still being read, are in hand, or could not be read at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Loading,
    Ready,
    Failed(String),
}

/// The grid's read, provided beside [`Grid`] so a route change does not re-ask the server and
/// an optimistic capture survives the trip back to `/`.
#[derive(Clone, Copy)]
pub struct HomeLoad {
    pub phase: Signal<Phase>,
    /// The caller's categories in chip order, straight from `GET /api/v1/categories`.
    pub categories: Signal<Vec<CategoryView>>,
}

/// Read the grid once, at app start, and hand every route the handle to it.
pub fn install(grid: Signal<Vec<Tag>>) -> HomeLoad {
    let load = HomeLoad {
        phase: use_signal(|| Phase::Loading),
        categories: use_signal(Vec::new),
    };
    use_hook(|| read(grid, load));
    load
}

/// Ask the server again after a failed read.
pub fn retry(grid: Signal<Vec<Tag>>, load: HomeLoad) {
    read(grid, load);
}

/// Re-read the grid after a connector import so Home shows the new rows without a reload.
pub fn refresh(grid: Signal<Vec<Tag>>, load: HomeLoad) {
    read(grid, load);
}

/// One read of the server's rows into the grid.
fn read(mut grid: Signal<Vec<Tag>>, mut load: HomeLoad) {
    let mut phase = load.phase;
    spawn(async move {
        phase.set(Phase::Loading);
        match fetch().await {
            Ok((rows, categories)) => {
                grid.set(rows);
                load.categories.set(categories);
                phase.set(Phase::Ready);
            }
            // The gate already took over: an error panel behind a sign-in screen would only
            // describe a request the visitor is about to be asked to make again.
            Err(ApiError::Status(401)) => {}
            Err(error) => phase.set(Phase::Failed(state::describe(&error))),
        }
    });
}

/// The three reads the grid needs. Categories come first because a row without a category has
/// no chip to sit under; the thread previews are advisory, so one failed preview read thins a
/// card instead of failing the surface.
async fn fetch() -> Result<(Vec<Tag>, Vec<CategoryView>), ApiError> {
    let categories: Vec<CategorySummary> = api::list_categories().await?;
    let tags: Vec<TagSummary> = api::list_tags().await?;

    let answers = futures::future::join_all(tags.iter().map(|tag| api::list_threads(tag.id))).await;
    let mut threads: HashMap<Uuid, Vec<ThreadSummary>> = HashMap::new();
    for (tag, answer) in tags.iter().zip(answers) {
        if let Ok(rows) = answer {
            threads.insert(tag.id, rows);
        }
    }

    let rows = data::home_rows(&tags, &categories, &threads, data::now());
    Ok((rows, data::chip_order(&categories)))
}

/// The whole home screen. Reads the grid through the context signal, so a note captured on
/// the capture screen is already in the list when the user comes back.
#[component]
pub fn HomeView() -> Element {
    let grid = use_context::<Grid>().0;
    let load = use_context::<HomeLoad>();
    let active = use_signal(Vec::<String>::new);
    let categories = (load.categories)();

    let phase = load.phase;
    let all = grid();
    let shown = data::visible(&all, &active());
    let counts = data::counts(&shown);
    let tags_label = data::tag_plural(counts.tags);
    let threads_label = data::thread_plural(counts.threads);
    let loaded = phase() == Phase::Ready;
    // Zero tags anywhere is a different problem than "the active chips exclude everything":
    // the first one has nothing to capture into yet, so the fix is importing from a connector,
    // not writing a note. The second has rows, just not under these chips, so capture still
    // lands somewhere — this state keeps the plain `EmptyNotice` and the capture hint (T29).
    let first_run = all.is_empty();

    // The sheet announces what it saved through this line, so the news outlives the sheet the
    // way a toast does (T31).
    let announce = use_signal(String::new);
    let shortcuts = use_context::<Shortcuts>();
    let view = use_context::<ViewChoice>().0;

    rsx! {
        div { class: "app has-fab",
            TopRow {}
            main { class: "feed", "aria-label": "Strands feed",
                PullStrip {}
                div { class: "feed-inner",
                    div { class: "feed-head",
                        div {
                            class: "filter-row",
                            role: "group",
                            "aria-label": "Filter tags by category",
                            for category in categories.iter() {
                                Chip { key: "{category.id}", category: category.clone(), active }
                            }
                        }
                        div { class: "head-line",
                            p { class: "sub", id: "feed-count", "aria-live": "polite",
                                // The header counts the rows in hand, so it equals what the server
                                // listed — including zero. Until the read answers there are no rows
                                // to count, and the line stays silent rather than printing a number
                                // it would have to take back.
                                if loaded {
                                    "{tags_label} · {threads_label}"
                                }
                            }
                            ViewSelector {}
                        }
                    }
                    if view() == View::Constellation {
                        ConstellationGraph {}
                    } else {
                        match phase() {
                            Phase::Loading => rsx! {
                                Skeleton { lines: 6, label: "Reading your tags".to_string() }
                            },
                            Phase::Failed(message) => rsx! {
                                RetryNotice {
                                    message,
                                    onretry: move |_| retry(grid, load),
                                }
                            },
                            Phase::Ready => rsx! {
                                if shown.is_empty() {
                                    if first_run {
                                        // Nothing anywhere: capture has no tag to land in yet, so
                                        // the way forward is a connector, not a blank capture form.
                                        FirstRunNotice {}
                                    } else {
                                        // Tags exist; the active chips just exclude all of them.
                                        // Capture still lands somewhere, so this stays the plain
                                        // notice with the capture hint.
                                        EmptyNotice {
                                            title: "Nothing in these categories".to_string(),
                                            hint: "Capture a note and it lands in a tag here.".to_string(),
                                        }
                                    }
                                }
                                ul { class: "grid", id: "grid",
                                    for tag in shown.iter() {
                                        li { class: "grid-item", key: "{tag.id}",
                                            TagCard { tag: tag.clone() }
                                        }
                                    }
                                }
                            },
                        }
                    }
                }
            }
            // The one create affordance: a `+` over the feed and the sheet it opens. Both sit
            // inside `.app` so they share its stacking context: above the feed, under the
            // search and help layers (T31).
            NewStrandFab {}
            NewStrandSheet { open: shortcuts.compose_open, announce }
            p {
                class: "sr-only",
                id: "new-strand-announce",
                "data-testid": "new-strand-announce",
                role: "status",
                "aria-live": "polite",
                "aria-atomic": "true",
                "{announce()}"
            }
        }
    }
}

/// The true first-run state: no tags anywhere, so there is nothing to capture into yet.
/// Points at the connectors screen first (import-first onboarding, T29) and keeps a quiet
/// second path to capture for the reader who would rather type than import. This is a
/// different problem than a category filter hiding everything — see the `first_run` branch
/// in [`HomeView`] that keeps the two states apart.
#[component]
fn FirstRunNotice() -> Element {
    rsx! {
        div { class: "empty-notice first-run", "data-state": "empty",
            p { class: "empty-title", "No strands yet" }
            p { class: "first-run-lede",
                "Import from the apps you already write in — Gmail, Photos, WhatsApp, Maps. \
                 Every item you pick becomes a strand."
            }
            div { class: "first-run-actions",
                Link {
                    class: "button button-primary",
                    "data-testid": "first-run-import",
                    to: Route::Settings {},
                    "Import strands"
                }
                Link {
                    class: "first-run-quiet",
                    "data-testid": "first-run-capture",
                    to: Route::Capture {},
                    "or capture a note"
                }
            }
        }
    }
}

/// One category chip. Additive toggle: pressing it adds or removes that category from the
/// selection, and an empty selection shows everything.
#[component]
fn Chip(category: CategoryView, active: Signal<Vec<String>>) -> Element {
    let pressed = active.read().contains(&category.id);

    rsx! {
        button {
            class: "fchip",
            r#type: "button",
            "data-chip": "{category.key()}",
            style: "--cat: {category.accent()};",
            "aria-pressed": if pressed { "true" } else { "false" },
            onclick: { let id = category.id.clone(); move |_| toggle(active, id.clone()) },
            CatGlyph { category: category.clone(), size: 18 }
            span { "{category.label()}" }
        }
    }
}

/// One tag in the grid: category eyebrow, name, up to three thread previews, and the count.
#[component]
fn TagCard(tag: Tag) -> Element {
    let weight = data::weight(tag.thread_count);
    let glow = data::glow(tag.thread_count);
    let thread_label = data::thread_plural(tag.thread_count);
    let latest = tag
        .threads
        .first()
        .map(|thread| data::relative(thread.age_minutes));

    rsx! {
        Link {
            class: "tag",
            style: "--cat: {tag.category.accent()}; --glow: {glow:.2};",
            "data-tag-id": tag.id.clone(),
            "data-cat": tag.category.key(),
            to: Route::TagDetail { tag_id: tag.id.to_string() },
            div { class: "cat-row",
                CatGlyph { category: tag.category.clone(), size: 18 }
                span { class: "cat-name", "{tag.category.label()}" }
                span { class: "pips", "aria-hidden": "true",
                    for step in 1..=data::PIPS {
                        i { class: if step <= weight { "on" } else { "" } }
                    }
                }
            }
            div { class: "tag-body",
                h2 { class: "name", "{tag.name}" }
                if tag.threads.is_empty() {
                    span { class: "peeks",
                        span { class: "peek-line",
                            span { class: "peek-title", "{thread_label} so far" }
                        }
                    }
                } else {
                    span { class: "peeks",
                        for thread in tag.threads.iter().take(3) {
                            span { class: "peek-line",
                                span { class: "peek-title", "{thread.title}" }
                                span { class: "peek-age", "{data::relative(thread.age_minutes)}" }
                            }
                        }
                    }
                }
            }
            div { class: "foot",
                "{thread_label}"
                if let Some(age) = latest {
                    span { class: "foot-age", " · last {age}" }
                }
            }
        }
    }
}

/// The 24×24 stroked category mark, shared by chips, card eyebrows and the detail card.
/// The inner markup is a static string from [`CategoryView::glyph`], not user input.
#[component]
pub(crate) fn CatGlyph(category: CategoryView, size: u8) -> Element {
    let glyph = category.glyph();
    rsx! {
        svg {
            class: "glyph",
            width: "{size}",
            height: "{size}",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "1.8",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            "aria-hidden": "true",
            dangerous_inner_html: glyph,
        }
    }
}

/// Add or remove a category from the selection. Pure client state — the grid re-renders,
/// the document does not reload.
fn toggle(mut active: Signal<Vec<String>>, category_id: String) {
    let mut selected = active.write();
    match selected.iter().position(|chosen| *chosen == category_id) {
        Some(index) => {
            selected.remove(index);
        }
        None => selected.push(category_id),
    }
}

/// The pull surface above the grid (T26, spec §7.5): a finger drags it down to search.
///
/// It renders only where the primary pointer is a finger. Without one there is nothing to
/// drag, `/` already opens the same sheet, and a strip of dead space above the first chip is
/// the sort of thing a desktop user reads as a bug.
///
/// The drag is real pointer events, not a synthesis of keystrokes: the sheet has to follow the
/// finger, and only the pointer knows where the finger is. `touch-action: none` on this one
/// element is what keeps the events ours — see [`crate::pull`].
#[component]
fn PullStrip() -> Element {
    let pull = use_context::<Pull>();
    let shortcuts = use_context::<Shortcuts>();
    let mut drag = use_signal(Drag::default);

    if !coarse_pointer() {
        return rsx! {};
    }

    rsx! {
        div {
            id: pull::STRIP,
            class: "pull",
            "aria-hidden": "true",
            "data-testid": "pull-strip",
            onpointerdown: move |event| {
                let data = event.data();
                // A mouse drag across a list is a selection, and a finger is the only thing
                // that can pull: anything else is left to the page.
                if data.pointer_type() == "mouse" {
                    return;
                }
                let point = data.client_coordinates();
                // The offset is read here rather than tracked in a signal: it is the browser's
                // number, it changes without telling us, and a stale copy would let a scrolled
                // grid open the sheet.
                drag.write().down(point.x, point.y, pull::scroll_offset() <= 0.0);
            },
            onpointermove: move |event| {
                let point = event.data().client_coordinates();
                let Some(distance) = drag.write().mov(point.x, point.y, true) else {
                    return;
                };
                let mut pull = pull;
                pull.follow(distance);
            },
            onpointerup: move |_| {
                let Some(distance) = drag.write().up() else {
                    return;
                };
                if pull::commits(distance) {
                    let mut pull = pull;
                    pull.settle_open();
                    let mut shortcuts = shortcuts;
                    shortcuts.search_open.set(true);
                } else {
                    // Under the threshold nothing happened: the panel goes back where it was,
                    // and the grid never moved, so there is nothing to undo there.
                    let mut pull = pull;
                    pull.settle_shut();
                }
            },
            onpointercancel: move |_| {
                // The browser took the pointer for a pan. Whatever the sheet was showing the
                // user did not ask for, so it goes back.
                drag.write().cancel();
                let mut pull = pull;
                pull.settle_shut();
            },
            div { class: "pull__grip" }
        }
    }
}

/// Whether this device's primary pointer is a finger.
///
/// `matchMedia` rather than a viewport width: a narrow window on a desktop is still a desktop,
/// and a tablet in landscape is still a finger.
fn coarse_pointer() -> bool {
    web_sys::window()
        .and_then(|window| window.match_media("(pointer: coarse)").ok().flatten())
        .is_some_and(|query| query.matches())
}

/// The Cards / Constellation switch (T36): it changes what fills the feed, never the URL.
#[component]
fn ViewSelector() -> Element {
    let view = use_context::<ViewChoice>();
    let current = view.0;

    rsx! {
        div {
            class: "vsel",
            id: "viewSel",
            role: "radiogroup",
            "aria-label": "View",
            onkeydown: move |event| {
                let next = match event.key().to_string().as_str() {
                    "ArrowRight" | "ArrowDown" => Some(View::Constellation),
                    "ArrowLeft" | "ArrowUp" => Some(View::Cards),
                    _ => None,
                };
                if let Some(next) = next {
                    event.prevent_default();
                    view.choose(next);
                    keys::focus(match next {
                        View::Cards => "#viewSel [data-view='cards']",
                        View::Constellation => "#viewSel [data-view='const']",
                    });
                }
            },
            button {
                r#type: "button",
                role: "radio",
                "aria-checked": current() == View::Cards,
                "data-view": "cards",
                title: "Card view",
                tabindex: if current() == View::Cards { "0" } else { "-1" },
                onclick: move |_| view.choose(View::Cards),
                svg {
                    width: "18",
                    height: "18",
                    view_box: "0 0 24 24",
                    fill: "none",
                    stroke: "currentColor",
                    stroke_width: "1.8",
                    stroke_linecap: "round",
                    "aria-hidden": "true",
                    rect { x: "3.5", y: "3.5", width: "7", height: "7", rx: "1.5" }
                    rect { x: "13.5", y: "3.5", width: "7", height: "7", rx: "1.5" }
                    rect { x: "3.5", y: "13.5", width: "7", height: "7", rx: "1.5" }
                    rect { x: "13.5", y: "13.5", width: "7", height: "7", rx: "1.5" }
                }
                span { class: "vl", "Cards" }
            }
            button {
                r#type: "button",
                role: "radio",
                "aria-checked": current() == View::Constellation,
                "data-view": "const",
                title: "Constellation view (V)",
                tabindex: if current() == View::Constellation { "0" } else { "-1" },
                onclick: move |_| view.choose(View::Constellation),
                svg {
                    width: "18",
                    height: "18",
                    view_box: "0 0 24 24",
                    fill: "none",
                    stroke: "currentColor",
                    stroke_width: "1.8",
                    stroke_linecap: "round",
                    "aria-hidden": "true",
                    line { x1: "8.2", y1: "6.6", x2: "15.8", y2: "6.2" }
                    line { x1: "7.7", y1: "8.9", x2: "11.2", y2: "15.8" }
                    line { x1: "16.4", y1: "8.3", x2: "13.8", y2: "15.7" }
                    circle { cx: "6", cy: "7", r: "2.4" }
                    circle { cx: "18", cy: "6", r: "2.4" }
                    circle { cx: "12.5", cy: "18", r: "2.4" }
                }
                span { class: "vl", "Constellation" }
            }
        }
    }
}
