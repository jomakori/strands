-- Link table between strands (notes) and the places they mention.
-- Enables both directions: "which strands mention this place" and "which
-- places does this strand mention".
CREATE TABLE note_places (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    note_id UUID NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    place_id UUID NOT NULL REFERENCES places(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT note_places_user_note_place_key UNIQUE (user_id, note_id, place_id)
);

CREATE INDEX note_places_by_note ON note_places (user_id, note_id);
CREATE INDEX note_places_by_place ON note_places (user_id, place_id);

-- Text mentions queue into the same candidate table the Nearby lane stages in.
-- Their coordinates are unknown until a lookup returns them, so both coordinate
-- columns become nullable; `origin` keeps the two lanes apart.
ALTER TABLE place_candidates
    ALTER COLUMN lat DROP NOT NULL,
    ALTER COLUMN lng DROP NOT NULL,
    ADD COLUMN origin TEXT NOT NULL DEFAULT 'nearby'
        CHECK (origin IN ('nearby', 'mention'));

CREATE INDEX place_candidates_mention_pending
    ON place_candidates (user_id, found_at)
    WHERE origin = 'mention' AND state = 'pending';
