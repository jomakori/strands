//! The web client's only door to data (architecture §6: every read goes through one module).
//!
//! [`home_rows`] maps the server's `GET /api/v1/tags` projection — plus the thread previews
//! read from `GET /api/v1/tags/{id}/threads` — into the grid's view model: one [`Tag`] per
//! row the server returned, its count as the server counted it, up to three previews. Nothing
//! here invents a row; an empty answer renders the empty grid, not a sample one.
//!
//! The types live here, not in `strands-core`: this is the client-side view model. The wire
//! types arrive with the client and get mapped into these.
//!
//! Rows are owned rather than `&'static` because quick capture (T12) inserts a note into the
//! grid before the server answers, then rewrites it with the server's row.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use strands_api_types::{CategorySummary, TagSummary, ThreadSummary};
use uuid::Uuid;

/// One category as the server returns it: identity, label, colour and chip order
/// (`GET /api/v1/categories`). Owned rather than `Copy` because an account can hold any
/// number of categories, not the five the mockup shipped with (STRD-74).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryView {
    pub id: String,
    pub name: String,
    pub color: String,
    pub position: i32,
}

impl CategoryView {
    /// Stable lowercase slug for `data-chip` / `data-cat` selectors and DOM keys.
    pub fn key(&self) -> String {
        self.name
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect()
    }

    /// The server's display name, verbatim.
    pub fn label(&self) -> &str {
        &self.name
    }

    /// Server colour when it is a literal hex value; grey otherwise so a malformed colour
    /// can never inject extra CSS declarations through the inline style.
    pub fn accent(&self) -> String {
        let raw = self.color.trim();
        let hex = raw.strip_prefix('#').unwrap_or("");
        if matches!(hex.len(), 3 | 4 | 6 | 8) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            format!("#{hex}")
        } else {
            "#888888".to_owned()
        }
    }

    /// Inner markup of the 24×24 stroked glyph. The five seed categories keep their design
    /// reference mark, matched by name case-insensitively; any other category (Photos, future)
    /// gets one neutral tag glyph rather than a hardcoded special case.
    pub fn glyph(&self) -> &'static str {
        let name = self.name.trim();
        if name.eq_ignore_ascii_case("Travel") {
            r#"<circle cx="12" cy="12" r="9"/><path d="m15.5 8.5-2 5-5 2 2-5z"/>"#
        } else if name.eq_ignore_ascii_case("Tech") {
            r#"<path d="m8 8-4 4 4 4M16 8l4 4-4 4M13.5 6l-3 12"/>"#
        } else if name.eq_ignore_ascii_case("Food") {
            r#"<path d="M4 12h16a8 8 0 0 1-16 0zM9 8c0-1.5 1-1.5 1-3M14 8c0-1.5 1-1.5 1-3"/>"#
        } else if name.eq_ignore_ascii_case("Reading") {
            r#"<path d="M4 5.5C6 4.5 9 4.5 12 6c3-1.5 6-1.5 8-.5V19c-2-1-5-1-8 .5-3-1.5-6-1.5-8-.5zM12 6v13.5"/>"#
        } else if name.eq_ignore_ascii_case("Ideas") {
            r#"<circle cx="6" cy="7" r="2"/><circle cx="18" cy="6" r="1.6"/><circle cx="12" cy="17" r="2.6"/><path d="m7.6 8.6 3 6.2M16.9 7.5l-3.5 7.4"/>"#
        } else {
            r#"<path d="M4 4h8l8 8-8 8-8-8z"/><circle cx="8.5" cy="8.5" r="1.4"/>"#
        }
    }
}

/// Fallback used only when no server category is available to file a new row under; the
/// grid still has something coherent to paint rather than unwrapping.
impl Default for CategoryView {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "Unknown".to_owned(),
            color: "#888888".to_owned(),
            position: i32::MAX,
        }
    }
}

impl From<&CategorySummary> for CategoryView {
    fn from(summary: &CategorySummary) -> Self {
        Self {
            id: summary.id.to_string(),
            name: summary.name.clone(),
            color: summary.color.clone(),
            position: summary.position,
        }
    }
}

/// One server category by id, for the picker screens that hold a selection as an id rather
/// than a cloned view.
pub fn category_view(categories: &[CategorySummary], id: Option<Uuid>) -> Option<CategoryView> {
    let id = id?;
    categories
        .iter()
        .find(|row| row.id == id)
        .map(CategoryView::from)
}

/// One place a card can chip: id to open, name to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceLink {
    pub id: String,
    pub name: String,
}

/// One preview line on a card: a thread and how long ago it last moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadPreview {
    /// Thread id. A capture that has not been answered yet carries a `local-…` id, which
    /// is what reconciliation replaces.
    pub id: String,
    pub title: String,
    /// Age in minutes at render time; the view formats it (see [`relative`]).
    pub age_minutes: u32,
    /// Note whose preview stands for the thread, when one has media.
    pub thumb_note_id: Option<String>,
    /// Places this strand mentions, shown as chips on its card.
    pub places: Vec<PlaceLink>,
    /// Mentioned names with no place row yet, shown as pending chips.
    pub unresolved: Vec<String>,
}

impl ThreadPreview {
    /// A preview of a just-captured note: no server round trip yet.
    pub fn captured(id: String, title: String) -> Self {
        Self {
            id,
            title,
            age_minutes: 0,
            thumb_note_id: None,
            places: Vec::new(),
            unresolved: Vec::new(),
        }
    }
}

/// A tag as the home grid needs it: identity, category, how many threads it holds, and the
/// few most recent previews. A card shows at least one preview, or its count when it has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub id: String,
    pub name: String,
    pub category: CategoryView,
    /// Total threads, not just the previews carried here.
    pub thread_count: u32,
    pub threads: Vec<ThreadPreview>,
}

/// Header totals for the current view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub tags: usize,
    pub threads: u32,
}

/// How many previews a card carries (design: three lines of the most recent threads).
pub const PREVIEWS: usize = 3;

/// Every grid row the server returned, most-recently-active first (spec §7.1 grid ordering).
///
/// `threads` is keyed by tag id and holds only what the server answered for that tag; a tag
/// whose preview read failed keeps its server count and renders without previews, which is a
/// thinner card, not a wrong one. `now` is the render clock, because the server sends instants
/// and the card shows ages.
pub fn home_rows(
    tags: &[TagSummary],
    categories: &[CategorySummary],
    threads: &HashMap<Uuid, Vec<ThreadSummary>>,
    now: DateTime<Utc>,
) -> Vec<Tag> {
    let by_id: HashMap<Uuid, CategoryView> = categories
        .iter()
        .map(|category| (category.id, CategoryView::from(category)))
        .collect();

    let mut rows: Vec<Tag> = tags
        .iter()
        .filter_map(|summary| {
            // `by_id` is built from the categories the same server just returned, so a tag's
            // category is always found. The filter only covers a tag pointing at a category id
            // that is not in the caller's own list — data no chip can draw.
            by_id.get(&summary.category_id).map(|category| {
                tag_row(
                    summary,
                    category.clone(),
                    threads.get(&summary.id).map(Vec::as_slice),
                    now,
                )
            })
        })
        .collect();
    rows.sort_by_key(latest_activity);
    rows
}

/// Every server category, in chip order (position ascending): the home chip bar draws one chip
/// per category the server returns, including a category no tag has used yet (STRD-74).
pub fn chip_order(categories: &[CategorySummary]) -> Vec<CategoryView> {
    let mut views: Vec<CategoryView> = categories.iter().map(CategoryView::from).collect();
    views.sort_by_key(|view| view.position);
    views
}

/// One grid card from one server row: identity and count from the summary, previews from the
/// tag's thread list, newest first.
pub fn tag_row(
    summary: &TagSummary,
    category: CategoryView,
    threads: Option<&[ThreadSummary]>,
    now: DateTime<Utc>,
) -> Tag {
    let mut rows: Vec<&ThreadSummary> = threads.unwrap_or_default().iter().collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.updated_at));

    Tag {
        id: summary.id.to_string(),
        name: summary.name.clone(),
        category,
        thread_count: u32::try_from(summary.thread_count).unwrap_or(u32::MAX),
        threads: rows
            .into_iter()
            .take(PREVIEWS)
            .map(|thread| preview(thread, now))
            .collect(),
    }
}

/// Minutes between a server instant and the render clock, floored at zero so a clock that
/// runs ahead of the server never renders a negative age.
pub fn age_minutes(at: DateTime<Utc>, now: DateTime<Utc>) -> u32 {
    (now - at).num_minutes().clamp(0, i64::from(u32::MAX)) as u32
}

/// The render clock. The server sends instants and the cards show ages, so the browser supplies
/// "now" — the one clock both ends of this app can read.
pub fn now() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(js_sys::Date::now() as i64).unwrap_or_default()
}

/// One preview line from one server thread row.
pub fn preview(thread: &ThreadSummary, now: DateTime<Utc>) -> ThreadPreview {
    ThreadPreview {
        id: thread.id.to_string(),
        title: thread.title.clone(),
        age_minutes: age_minutes(thread.updated_at, now),
        thumb_note_id: thread.thumb_note_id.map(|id| id.to_string()),
        places: thread
            .places
            .iter()
            .map(|place| PlaceLink {
                id: place.id.to_string(),
                name: place.name.clone(),
            })
            .collect(),
        unresolved: thread.unresolved_mentions.clone(),
    }
}

/// Look up one tag by id for the detail view. `None` when the server's rows do not hold that
/// id — the view renders a "not found" state rather than unwrapping.
pub fn find_tag(tags: &[Tag], tag_id: &str) -> Option<Tag> {
    tags.iter().find(|tag| tag.id == tag_id).cloned()
}

/// Breadcrumb segments for one thread in a tag's path stack: category, tag, thread title.
pub fn thread_path(tag: &Tag, thread: &ThreadPreview) -> Vec<String> {
    vec![
        tag.category.name.clone(),
        tag.name.to_string(),
        thread.title.to_string(),
    ]
}

/// Narrow the grid to the active categories. An empty selection means "everything", which is
/// the home surface's resting state — chips are additive, never a mode.
pub fn visible(tags: &[Tag], active: &[String]) -> Vec<Tag> {
    tags.iter()
        .filter(|tag| active.is_empty() || active.contains(&tag.category.id))
        .cloned()
        .collect()
}

/// Totals for the counts header: how many tags and threads the view currently holds.
pub fn counts(tags: &[Tag]) -> Counts {
    Counts {
        tags: tags.len(),
        threads: tags.iter().map(|tag| tag.thread_count).sum(),
    }
}

/// One captured note placed in the grid before the server has answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    /// Thread id the grid uses until the server names one.
    pub local_id: String,
    pub tag_name: String,
    pub category: CategoryView,
    pub title: String,
}

/// Put a capture at the top of the grid: prepend its preview to the tag's card, or add the
/// card when the tag is new. The note is visible on the next render, without a round trip.
pub fn insert_capture(tags: &mut Vec<Tag>, capture: &Capture) {
    let preview = ThreadPreview::captured(capture.local_id.clone(), capture.title.clone());

    match tags
        .iter_mut()
        .find(|tag| tag.name.eq_ignore_ascii_case(&capture.tag_name))
    {
        Some(tag) => {
            tag.threads.insert(0, preview);
            tag.thread_count += 1;
        }
        None => tags.push(Tag {
            // A brand-new tag has no server id yet; reconciliation fills it in.
            id: format!("local-tag-{}", capture.local_id),
            name: capture.tag_name.clone(),
            category: capture.category.clone(),
            thread_count: 1,
            threads: vec![preview],
        }),
    }
}

/// One strand the server has already accepted, ready to be placed in the grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Strand {
    /// The server's tag id, already created when the tag was new.
    pub tag_id: String,
    pub tag_name: String,
    pub category: CategoryView,
    pub thread_id: String,
    /// The title the server derived from the body.
    pub title: String,
}

/// Place a confirmed strand at the top of the grid: the server has already written it, so there
/// is nothing to reconcile and nothing to roll back — the row carries the real ids and the card
/// is the one it belongs to, whether or not that tag had a card before.
pub fn add_strand(tags: &mut Vec<Tag>, strand: &Strand) {
    let preview = ThreadPreview {
        id: strand.thread_id.clone(),
        title: strand.title.clone(),
        age_minutes: 0,
        thumb_note_id: None,
        // A capture is written before any mention resolves, so its card starts
        // without chips; the tag re-read fills them in.
        places: Vec::new(),
        unresolved: Vec::new(),
    };

    let at = tags
        .iter()
        .position(|tag| tag.id == strand.tag_id)
        .or_else(|| {
            tags.iter()
                .position(|tag| tag.name.eq_ignore_ascii_case(&strand.tag_name))
        });

    let Some(index) = at else {
        tags.insert(
            0,
            Tag {
                id: strand.tag_id.clone(),
                name: strand.tag_name.clone(),
                category: strand.category.clone(),
                thread_count: 1,
                threads: vec![preview],
            },
        );
        return;
    };

    let mut tag = tags.remove(index);
    // A card capture left behind carries a `local-tag-` id; the server's answer replaces it.
    tag.id = strand.tag_id.clone();
    tag.name = strand.tag_name.clone();
    tag.category = strand.category.clone();
    tag.thread_count += 1;
    tag.threads.insert(0, preview);
    tag.threads.truncate(PREVIEWS);
    // Most-recently-active first is the server's own ordering, so the moved card is where a
    // reload would put it.
    tags.insert(0, tag);
}

/// Replace the optimistic row with the server's answer: the real thread id, the title the
/// server derived from the body, and the tag the note actually landed in. The card the note
/// was optimistically filed under adopts the server's tag id, so the grid keeps one card per
/// tag instead of showing the optimistic one beside the real one.
pub fn reconcile_capture(
    tags: &mut Vec<Tag>,
    local_id: &str,
    tag_id: &str,
    thread_id: &str,
    title: &str,
) {
    let Some(source) = tags
        .iter()
        .position(|tag| tag.threads.iter().any(|thread| thread.id == local_id))
    else {
        return;
    };
    let row = tags[source]
        .threads
        .iter()
        .position(|thread| thread.id == local_id)
        .expect("the card was found holding this row");
    let mut preview = tags[source].threads.remove(row);
    preview.id = thread_id.to_owned();
    preview.title = title.to_owned();

    // A card for the server's tag may already exist (a second note into the same tag), in
    // which case the row moves there rather than duplicating the card.
    let target = match tags.iter().position(|tag| tag.id == tag_id) {
        Some(index) => index,
        None => {
            tags[source].id = tag_id.to_owned();
            source
        }
    };

    tags[target].threads.insert(0, preview);
    tags[target].thread_count += 1;

    if target != source {
        tags[source].thread_count = tags[source].thread_count.saturating_sub(1);
        let orphaned = tags[source].thread_count == 0 && tags[source].id.starts_with("local-tag-");
        if orphaned {
            tags.remove(source);
        }
    }
}

/// Drop an optimistic row whose write failed, and the card the capture created for it.
pub fn rollback_capture(tags: &mut Vec<Tag>, local_id: &str) {
    let Some(tag) = tags
        .iter_mut()
        .find(|tag| tag.threads.iter().any(|thread| thread.id == local_id))
    else {
        return;
    };

    tag.threads.retain(|thread| thread.id != local_id);
    tag.thread_count = tag.thread_count.saturating_sub(1);
    let orphaned = tag.thread_count == 0 && tag.id.starts_with("local-tag-");
    let tag_id = tag.id.clone();
    if orphaned {
        tags.retain(|kept| kept.id != tag_id);
    }
}

/// Archive one thread: drop its row from the tag it is filed under and hand back the title,
/// so the view can say what happened. `None` when that tag no longer holds the row.
pub fn archive_thread(tags: &mut [Tag], tag_id: &str, thread_id: &str) -> Option<String> {
    let tag = tags.iter_mut().find(|tag| tag.id == tag_id)?;
    let row = tag
        .threads
        .iter()
        .position(|thread| thread.id == thread_id)?;
    let thread = tag.threads.remove(row);
    tag.thread_count = tag.thread_count.saturating_sub(1);
    Some(thread.title)
}

/// Minute age of a tag's most recent thread; `u32::MAX` when a tag has no previews so it
/// sorts last rather than first.
fn latest_activity(tag: &Tag) -> u32 {
    tag.threads
        .iter()
        .map(|thread| thread.age_minutes)
        .min()
        .unwrap_or(u32::MAX)
}

/// Pips filled for a card: a five-step read of how much the tag holds. Derived from thread
/// count rather than stored, so it stays honest when the real counts arrive.
pub fn weight(thread_count: u32) -> u8 {
    match thread_count {
        0 => 1,
        1..=3 => 2,
        4..=6 => 3,
        7..=10 => 4,
        _ => 5,
    }
}

/// How many pips a card draws.
pub const PIPS: u8 = 5;

/// `--glow` for a card: the mockup brightens busier tags. 0.0–1.0.
pub fn glow(thread_count: u32) -> f32 {
    (thread_count as f32 / 14.0).clamp(0.15, 1.0)
}

/// Compact relative age: `now`, `12m`, `3h`, `2d`, `5w`.
pub fn relative(age_minutes: u32) -> String {
    match age_minutes {
        0..=0 => "now".to_string(),
        1..=59 => format!("{age_minutes}m"),
        _ if age_minutes < 24 * 60 => format!("{}h", age_minutes / 60),
        _ if age_minutes < 7 * 24 * 60 => format!("{}d", age_minutes / (24 * 60)),
        _ => format!("{}w", age_minutes / (7 * 24 * 60)),
    }
}

/// `1 thread` / `7 threads`.
pub fn thread_plural(n: u32) -> String {
    if n == 1 {
        "1 thread".to_string()
    } else {
        format!("{n} threads")
    }
}

/// `1 tag` / `16 tags`.
pub fn tag_plural(n: usize) -> String {
    if n == 1 {
        "1 tag".to_string()
    } else {
        format!("{n} tags")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use strands_api_types::CategorySummary;

    fn category(name: &str, color: &str, position: i32) -> CategorySummary {
        CategorySummary {
            id: Uuid::new_v4(),
            name: name.to_owned(),
            color: color.to_owned(),
            position,
        }
    }

    #[test]
    fn sixth_category_survives_rows_and_chips_with_server_colour() {
        let mut categories: Vec<CategorySummary> = vec![
            category("Travel", "#0ea5e9", 0),
            category("Tech", "#a78bfa", 1),
            category("Food", "#f59e0b", 2),
            category("Reading", "#34d399", 3),
            category("Ideas", "#f472b6", 4),
            category("Photos", "#7aa2f7", 5),
        ];
        // Server order is not assumed; chips follow position.
        categories.swap(5, 0);
        let photos = categories
            .iter()
            .find(|row| row.name == "Photos")
            .expect("photos fixture");
        let tag = TagSummary {
            id: Uuid::new_v4(),
            name: "Camera roll".to_owned(),
            category_id: photos.id,
            thread_count: 3,
            created_at: Utc::now(),
        };
        let rows = home_rows(
            std::slice::from_ref(&tag),
            &categories,
            &HashMap::new(),
            Utc::now(),
        );
        assert_eq!(rows.len(), 1, "a sixth category's tag must not be dropped");
        assert_eq!(rows[0].category.name, "Photos");
        assert_eq!(rows[0].category.accent(), "#7aa2f7");
        assert_eq!(rows[0].category.key(), "photos");
        assert_eq!(rows[0].category.glyph(), CategoryView::default().glyph());

        let order = chip_order(&categories);
        assert_eq!(order.len(), 6);
        let names: Vec<&str> = order.iter().map(|c| c.label()).collect();
        assert_eq!(
            names,
            vec!["Travel", "Tech", "Food", "Reading", "Ideas", "Photos"]
        );

        let active = vec![photos.id.to_string()];
        assert_eq!(visible(&rows, &active).len(), 1);
        assert!(visible(&rows, &[Uuid::new_v4().to_string()]).is_empty());

        let mut category = rows[0].category.clone();
        category.color = "red; background:url(x)".to_owned();
        assert_eq!(category.accent(), "#888888");
    }
}
