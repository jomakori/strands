-- WhatsApp directory identity: LID↔PN aliases, cached group rosters, and job
-- report counters.
--
-- whatsapp_aliases persists the mapping between a LID JID and its resolved
-- phone-number JID so GET /api/v1/whatsapp can merge the two rows without any
-- network lookup in the request path. Roster cache and job counters live on
-- their existing rows so the status response and import job DTO stay reads.

ALTER TABLE whatsapp_chats
    ADD COLUMN roster JSONB,
    ADD COLUMN roster_fetched_at TIMESTAMPTZ;

CREATE TABLE whatsapp_aliases (
    user_id     UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    lid_jid     TEXT NOT NULL,
    pn_jid      TEXT NOT NULL,
    source      TEXT NOT NULL CHECK (source IN ('lid_lookup', 'group_roster', 'manual')),
    observed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, lid_jid)
);

CREATE INDEX whatsapp_aliases_user_id ON whatsapp_aliases (user_id);

ALTER TABLE jobs
    ADD COLUMN notes_imported INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN notes_media_skipped INTEGER NOT NULL DEFAULT 0;

COMMENT ON TABLE whatsapp_aliases IS 'Resolved WhatsApp LID to phone-number JID aliases per user';
COMMENT ON COLUMN whatsapp_chats.roster IS 'Cached group roster members as serialized WhatsAppChatMember JSON';
COMMENT ON COLUMN jobs.notes_imported IS 'Notes this job wrote, for the import progress report';
COMMENT ON COLUMN jobs.notes_media_skipped IS 'Attachment-only messages skipped by this job';
