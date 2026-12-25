-- Durable per-chat WhatsApp backfill jobs (STRD-94): on-demand history
-- backfill survives a process restart by persisting one job per user + chat
-- identity, with its own pagination cursor.
--
-- A merged chat identity (see identity.rs::merge_identities) can span more
-- than one JID -- a LID and its linked PN -- so the job keys on
-- (user_id, identity_id), not (user_id, jid): paging an alias never spawns a
-- second UI row, and `current_jid` plus the cursor columns say which alias
-- and which message this job last walked back to.
--
-- The cursor mirrors store::HistoryCursor's shape (message id, from_me,
-- sent_at) plus the JID it was read from, so advancing it needs no extra
-- lookup once a page lands, and reconciling against whatsapp_history_messages
-- needs no join back to the job's own alias list.

CREATE TABLE whatsapp_backfill_jobs (
    id                 UUID PRIMARY KEY,
    user_id            UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    identity_id        TEXT NOT NULL,
    current_jid        TEXT NOT NULL,
    state              TEXT NOT NULL DEFAULT 'queued',
    cursor_jid         TEXT,
    cursor_message_id  TEXT,
    cursor_from_me     BOOLEAN,
    cursor_sent_at     TIMESTAMPTZ,
    pages              INTEGER NOT NULL DEFAULT 0,
    added              INTEGER NOT NULL DEFAULT 0,
    last_error         TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at         TIMESTAMPTZ,
    completed_at       TIMESTAMPTZ,
    UNIQUE (user_id, identity_id)
);

CREATE INDEX whatsapp_backfill_jobs_user_id_state_idx
    ON whatsapp_backfill_jobs (user_id, state);

COMMENT ON TABLE whatsapp_backfill_jobs IS 'Durable per-chat-identity WhatsApp on-demand history backfill jobs and their pagination cursors';
COMMENT ON COLUMN whatsapp_backfill_jobs.state IS 'queued | running | paused | completed | error';
COMMENT ON COLUMN whatsapp_backfill_jobs.identity_id IS 'WhatsAppChatIdentity.id: stable across the merged alias JIDs it may span';
COMMENT ON COLUMN whatsapp_backfill_jobs.current_jid IS 'The alias JID this job is paging right now';
COMMENT ON COLUMN whatsapp_backfill_jobs.cursor_jid IS 'The alias JID the oldest-paged cursor message belongs to';
