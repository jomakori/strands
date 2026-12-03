-- Collections: user-made photo albums.
--
-- Google's Photos API cannot list a user's existing albums, and a Picker
-- result carries no album id or name — so albums have to be ours. Every
-- photo ingest targets one of these, and screenshots / favourites are local
-- flags on the membership row, never anything Google reports.

CREATE TABLE collections (
    id         UUID PRIMARY KEY,
    user_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- The list reads newest-first, so the index carries the order.
CREATE INDEX collections_user_id_created_at_idx
    ON collections (user_id, created_at DESC);

-- One row per photo filed into a collection. `starred` and `is_screenshot`
-- are local classification, set at import time and editable afterwards; they
-- say nothing about the note itself, which can sit in several collections.
CREATE TABLE collection_items (
    collection_id UUID NOT NULL REFERENCES collections (id) ON DELETE CASCADE,
    user_id       UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    note_id       UUID NOT NULL REFERENCES notes (id) ON DELETE CASCADE,
    added_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    starred       BOOLEAN NOT NULL DEFAULT FALSE,
    is_screenshot BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (collection_id, note_id)
);

CREATE INDEX collection_items_note_id_idx ON collection_items (note_id);
CREATE INDEX collection_items_user_id_idx ON collection_items (user_id);

-- Which collection a pick was opened for, so the poll that imports the items
-- knows where to file them; NULL keeps the existing unbound picker path
-- working exactly as it does today.
ALTER TABLE photo_picker_sessions
    ADD COLUMN collection_id UUID REFERENCES collections (id) ON DELETE SET NULL;
