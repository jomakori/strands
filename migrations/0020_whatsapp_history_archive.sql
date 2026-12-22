-- Durable WhatsApp history archive: every drained history message survives
-- past the in-memory BUFFER_LIMIT and a process restart, plus a per-user
-- history-sync progress row the picker and import job poll.
--
-- whatsapp_history_messages mirrors the buffered message shape so the import
-- job can read from either source through the same write path; the unique key
-- makes a re-sync's upsert idempotent with no special-case retry logic.
-- whatsapp_history_sync is one row per user: the live session updates it per
-- drained chunk, and a stale updated_at is how a bounded wait gives up.

CREATE TABLE whatsapp_history_messages (
    user_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    chat_jid   TEXT NOT NULL,
    message_id TEXT NOT NULL,
    sent_at    TIMESTAMPTZ NOT NULL,
    from_me    BOOLEAN NOT NULL DEFAULT FALSE,
    sender     TEXT,
    body       TEXT NOT NULL DEFAULT '',
    media_kind TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, chat_jid, message_id)
);

CREATE INDEX whatsapp_history_messages_user_id_chat_jid_idx
    ON whatsapp_history_messages (user_id, chat_jid);

CREATE TABLE whatsapp_history_sync (
    user_id           UUID PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    state             TEXT NOT NULL DEFAULT 'idle',
    percent           SMALLINT NOT NULL DEFAULT 0,
    chunk_order       INTEGER,
    sync_type         INTEGER,
    messages_received INTEGER NOT NULL DEFAULT 0,
    chats_received    INTEGER NOT NULL DEFAULT 0,
    last_error        TEXT,
    started_at        TIMESTAMPTZ,
    completed_at      TIMESTAMPTZ,
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);

COMMENT ON TABLE whatsapp_history_messages IS 'Durable archive of drained WhatsApp history messages, beyond the in-memory buffer cap';
COMMENT ON TABLE whatsapp_history_sync IS 'Per-user WhatsApp history-sync progress, updated per drained chunk';
COMMENT ON COLUMN whatsapp_history_sync.state IS 'idle | running | completed | error';
