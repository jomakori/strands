-- Note media: original uploaded bytes kept per note, separate from thumbnails.

CREATE TABLE note_media (
    note_id UUID PRIMARY KEY REFERENCES notes (id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    content_type TEXT NOT NULL,
    byte_size BIGINT NOT NULL,
    bytes BYTEA NOT NULL
        CONSTRAINT note_media_size_check
        CHECK (octet_length(bytes) > 0 AND octet_length(bytes) <= 26214400),
    width INTEGER NOT NULL DEFAULT 0,
    height INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX note_media_user_id_idx ON note_media (user_id);
