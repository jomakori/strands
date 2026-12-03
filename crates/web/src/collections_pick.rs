//! The Google Photos album picker: the grid the Photos import
//! screen opens into, instead of handing the user to Google's own window with
//! nothing to choose from.
//!
//! Google's library API does not expose albums at all (see
//! `migrations/0016_collections.sql`), so every album here is one of ours: a
//! name the user gave, with the notes already ingested as its members. The
//! picker therefore browses what this account holds, and an album is the unit
//! both the grid and the adding path work in.
//!
//! Mounted from `import.rs` in place of the wizard, the same way
//! `whatsapp_pick.rs` and `photos_pick.rs` are: the Photos connector has no
//! preview to import, so this screen *is* the import surface.

use dioxus::prelude::*;
use strands_api_types::{PhotoPickResult, PhotoPickState, PhotoSession};
use uuid::Uuid;

use crate::api;
use crate::photos_pick::{PHOTOS_CONNECTOR_ID, PHOTOS_POLL, pick_state_key, receipt_line};
use crate::routes::Route;
use crate::state::{self, EmptyNotice, RetryNotice, Skeleton};

/// `/api/v1/notes/{note_id}/thumbnail` — the stored preview bytes.
fn thumbnail_url(note_id: Uuid) -> String {
    format!("/api/v1/notes/{note_id}/thumbnail")
}

/// `1 photo` / `3 photos` — one place, so the card and the album header agree.
fn photo_count(count: i64) -> String {
    if count == 1 {
        "1 photo".to_owned()
    } else {
        format!("{count} photos")
    }
}

/// `/connectors/photos/import` — every album, then one album's photos.
#[component]
pub fn CollectionsPickOnly() -> Element {
    let mut attempt = use_signal(|| 0_u32);
    let mut open = use_signal(|| None::<(Uuid, String)>);
    let collections = use_resource(move || async move {
        let _ = attempt();
        api::list_collections().await
    });

    rsx! {
        div { class: "app",
            header { class: "top-row",
                Link { class: "back-link", to: Route::Settings {}, "aria-label": "Back to connectors",
                    "← Connectors"
                }
            }
            main { class: "feed", "aria-label": "Import from photos",
                div { class: "feed-inner", "data-testid": "collections-pick",
                    match open() {
                        None => rsx! {
                            h1 { class: "name", id: "import-title", "Google Photos albums" }
                            p { class: "picker-intro",
                                "Google does not publish your albums, so these are the albums Strands keeps: pick one to see its photos."
                            }
                            NewAlbum { oncreated: move |_| attempt += 1 }
                            match &*collections.read() {
                                None => rsx! { Skeleton { lines: 3, label: "Loading albums…" } },
                                Some(Err(error)) => rsx! {
                                    RetryNotice {
                                        message: format!("Could not read the albums: {}", state::describe(error)),
                                        onretry: move |_| attempt += 1,
                                    }
                                },
                                Some(Ok(albums)) => rsx! {
                                    if albums.is_empty() {
                                        div { "data-testid": "collections-empty",
                                            EmptyNotice {
                                                title: "No albums yet.".to_owned(),
                                                hint: "Name one above. Photos picked into it are filed here, and that album is what this screen shows next time.".to_owned(),
                                            }
                                        }
                                    } else {
                                        ul { class: "album-grid", "data-testid": "album-grid",
                                            for album in albums.iter() {{
                                                let album = album.clone();
                                                let id = album.id;
                                                let name = album.name.clone();
                                                let cover = album.cover_note_id;
                                                let count = photo_count(album.item_count);
                                                let label = format!("Open {name}, {count}");
                                                let opened = name.clone();
                                                rsx! {
                                                    li { class: "album-card", key: "{id}",
                                                        button {
                                                            class: "album-open",
                                                            "data-testid": "collection-card",
                                                            "data-collection-id": "{id}",
                                                            onclick: move |_| open.set(Some((id, opened.clone()))),
                                                            "aria-label": "{label}",
                                                            if let Some(note_id) = cover {
                                                                img {
                                                                    class: "album-cover",
                                                                    src: thumbnail_url(note_id),
                                                                    alt: "",
                                                                    loading: "lazy",
                                                                }
                                                            } else {
                                                                div { class: "album-cover album-cover-empty", "aria-hidden": "true" }
                                                            }
                                                            span { class: "album-name", "{name}" }
                                                            span { class: "album-count", "data-testid": "collection-count", "{count}" }
                                                        }
                                                    }
                                                }
                                            }}
                                        }
                                    }
                                }
                            }
                        },
                        Some((id, name)) => rsx! {
                            AlbumView {
                                collection_id: id,
                                name,
                                onback: move |_| {
                                    attempt += 1;
                                    open.set(None);
                                },
                            }
                        },
                    }
                }
            }
        }
    }
}

/// The name field and its button. Kept apart so the list's resource is the only
/// thing that refreshes on success.
#[component]
fn NewAlbum(oncreated: EventHandler<()>) -> Element {
    let mut name = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);

    let create = move |event: FormEvent| {
        event.prevent_default();
        let trimmed = name().trim().to_owned();
        if trimmed.is_empty() || busy() {
            return;
        }
        busy.set(true);
        error.set(None);
        spawn(async move {
            match api::create_collection(&trimmed).await {
                Ok(_) => {
                    name.set(String::new());
                    oncreated.call(());
                }
                Err(failure) => error.set(Some(state::describe(&failure))),
            }
            busy.set(false);
        });
    };

    rsx! {
        form { class: "album-new", onsubmit: create,
            label { class: "album-new-label", r#for: "album-name", "New album" }
            input {
                id: "album-name",
                class: "album-name-input",
                "data-testid": "collection-name-input",
                r#type: "text",
                value: "{name}",
                placeholder: "Lisbon, Kitchen rebuild, …",
                oninput: move |event| name.set(event.value()),
            }
            button {
                class: "button button-primary",
                r#type: "submit",
                "data-testid": "collection-create",
                disabled: busy() || name().trim().is_empty(),
                if busy() { "Creating…" } else { "Create album" }
            }
            if let Some(message) = error() {
                p { class: "connector-error", "data-testid": "collection-create-error", "{message}" }
            }
        }

        p { class: "picker-intro",
            "Photos can also be picked straight into the library, without an album: "
            Link {
                class: "inline-link",
                "data-testid": "photos-import-start-pick",
                to: Route::ConnectorScreen { id: PHOTOS_CONNECTOR_ID.to_owned() },
                "pick without an album"
            }
            "."
        }
    }
}

/// One album, opened: its photos, and the one way more arrive.
///
/// Adding is a pick bound to this album (`POST …/collections/{id}/pick`): Google
/// still owns the choosing, because its API publishes no album listing, but the
/// photos come back filed here rather than into whatever tag the import guessed.
#[component]
fn AlbumView(collection_id: Uuid, name: String, onback: EventHandler<MouseEvent>) -> Element {
    let mut attempt = use_signal(|| 0_u32);
    let mut pick = use_signal(|| None::<PhotoSession>);
    let mut added = use_signal(|| None::<PhotoPickResult>);
    let mut pick_error = use_signal(|| None::<String>);
    let mut starting = use_signal(|| false);

    let items = use_resource(move || async move {
        let _ = attempt();
        api::collection_items(collection_id).await
    });

    // Same timer shape as the pick panel: it reads the open session each tick,
    // so opening a pick needs no new future and finishing one no cancellation.
    use_future(move || async move {
        loop {
            if let Some(open) = pick() {
                match api::photos_pick(&open.session_id).await {
                    Ok(result) => match result.state {
                        PhotoPickState::Pending => {}
                        PhotoPickState::Imported | PhotoPickState::Empty => {
                            pick.set(None);
                            pick_error.set(None);
                            added.set(Some(result));
                            attempt += 1;
                        }
                        PhotoPickState::Expired => {
                            // The server already opened the replacement.
                            pick.set(result.session.clone());
                            added.set(None);
                            pick_error.set(Some(
                                "That pick lapsed before the photos came back. A new one is open; pick again."
                                    .to_owned(),
                            ));
                        }
                    },
                    Err(error) => {
                        pick.set(None);
                        pick_error.set(Some(format!("Could not read the pick: {error}")));
                    }
                }
            }
            gloo_timers::future::TimeoutFuture::new(PHOTOS_POLL).await;
        }
    });

    let open_pick = pick();
    let receipt = added();
    let photo_total = match &*items.read() {
        Some(Ok(list)) => Some(photo_count(list.len() as i64)),
        _ => None,
    };

    rsx! {
        div { "data-testid": "album-view",
            header { class: "album-header",
                button {
                    class: "back-link",
                    "data-testid": "album-back",
                    onclick: move |event| onback.call(event),
                    "← Albums"
                }
                h1 { class: "name", id: "import-title", "{name}" }
                if let Some(total) = photo_total {
                    span { class: "album-count", "data-testid": "album-count", "{total}" }
                }
                if let Some(open) = open_pick.as_ref() {
                    a {
                        class: "button button-primary",
                        "data-testid": "album-picker-link",
                        href: "{open.picker_uri}",
                        target: "_blank",
                        rel: "noreferrer",
                        "Open Google Photos picker"
                    }
                } else {
                    button {
                        class: "button button-primary",
                        "data-testid": "album-add",
                        r#type: "button",
                        disabled: starting(),
                        onclick: move |_| {
                            starting.set(true);
                            pick_error.set(None);
                            added.set(None);
                            spawn(async move {
                                match api::collection_pick(collection_id).await {
                                    Ok(started) => pick.set(Some(started)),
                                    Err(error) => pick_error.set(Some(format!(
                                        "Could not open a pick for this album: {}",
                                        state::describe(&error)
                                    ))),
                                }
                                starting.set(false);
                            });
                        },
                        if starting() { "Opening…" } else { "Add photos" }
                    }
                }
            }

            if open_pick.is_some() {
                p { class: "photo-pick-hint", "aria-live": "polite",
                    "Pick the photos in that tab. They are filed into this album, and this page fills in on its own."
                }
            } else if let Some(result) = receipt.as_ref() {
                p { class: "photo-pick-line", "aria-live": "polite", "data-testid": "album-receipt",
                    "data-pick-state": "{pick_state_key(result.state)}",
                    "{receipt_line(result)}"
                }
            }

            if let Some(message) = pick_error() {
                div { "data-testid": "album-pick-error",
                    p { class: "connector-error", "{message}" }
                    // The likeliest cause is a grant that lapsed, and the panel that
                    // reconnects is the connector screen, not this album.
                    Link {
                        class: "inline-link",
                        "data-testid": "album-pick-connect",
                        to: Route::ConnectorScreen { id: PHOTOS_CONNECTOR_ID.to_owned() },
                        "Check the Google Photos connection"
                    }
                }
            }

            match &*items.read() {
                None => rsx! { Skeleton { lines: 3, label: "Loading photos…" } },
                Some(Err(error)) => rsx! {
                    RetryNotice {
                        message: format!("Could not read this album: {}", state::describe(error)),
                        onretry: move |_| attempt += 1,
                    }
                },
                Some(Ok(photos)) if photos.is_empty() => rsx! {
                    div { "data-testid": "album-empty",
                        EmptyNotice {
                            title: "Nothing in this album yet.".to_owned(),
                            hint: "Add photos above; they are filed here and stay put on the next pick.".to_owned(),
                        }
                    }
                },
                Some(Ok(photos)) => rsx! {
                    ul { class: "photo-grid", "data-testid": "album-items",
                        for (index, photo) in photos.iter().enumerate() {{
                            let note_id = photo.note_id;
                            let alt = format!("Photo {} of {}", index + 1, photos.len());
                            rsx! {
                                li { class: "photo-cell", key: "{note_id}",
                                    img {
                                        class: "photo-thumb",
                                        "data-testid": "album-item",
                                        src: thumbnail_url(note_id),
                                        alt: "{alt}",
                                        loading: "lazy",
                                    }
                                }
                            }
                        }}
                    }
                },
            }
        }
    }
}

/// Card labels the picker shows, kept pure so the counts are testable without
/// a browser.
#[cfg(test)]
mod tests {
    use super::photo_count;

    #[test]
    fn counts_read_as_singular_or_plural() {
        assert_eq!(photo_count(0), "0 photos");
        assert_eq!(photo_count(1), "1 photo");
        assert_eq!(photo_count(2), "2 photos");
    }

    #[test]
    fn a_thumbnail_url_names_the_note() {
        let id = uuid::Uuid::nil();
        assert_eq!(
            super::thumbnail_url(id),
            "/api/v1/notes/00000000-0000-0000-0000-000000000000/thumbnail"
        );
    }
}
