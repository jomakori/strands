-- Import job progress (T35): phase rows, issues and a cancelled terminal state.
--
-- An import used to finish inside the request. It now records a job the client
-- polls: `jobs` holds the header (which connector, how many items landed), and
-- the three phases the job view draws a row for -- connect, import, summarize --
-- live in `job_phases` with their own state and done/total counters, so progress
-- is read from counters rather than inferred from timestamps.
--
-- `job_issues` backs the needs-attention list: one row per item a job could not
-- import, with a level, a message safe to show and a `resolved` flag for the
-- retry ticket. Cancelling keeps every row already written; only `jobs.state`
-- moves to 'cancelled'.

ALTER TYPE job_state ADD VALUE IF NOT EXISTS 'cancelled';

CREATE TYPE job_phase AS ENUM ('connect', 'import', 'summarize');
CREATE TYPE job_phase_state AS ENUM ('pending', 'running', 'completed', 'failed', 'cancelled');
CREATE TYPE job_issue_level AS ENUM ('warn', 'error');

ALTER TABLE jobs
    ADD COLUMN connector TEXT,
    ADD COLUMN container TEXT,
    ADD COLUMN imported INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN created_at TIMESTAMPTZ NOT NULL DEFAULT now();

-- `latest` reads "newest job for this connector", so the index carries the order.
CREATE INDEX jobs_user_id_connector_created_at_idx
    ON jobs (user_id, connector, created_at DESC);

CREATE TABLE job_phases (
    id       UUID PRIMARY KEY,
    job_id   UUID NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    user_id  UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    phase    job_phase NOT NULL,
    state    job_phase_state NOT NULL DEFAULT 'pending',
    done     INTEGER NOT NULL DEFAULT 0,
    total    INTEGER NOT NULL DEFAULT 0,
    position INTEGER NOT NULL,
    CONSTRAINT job_phases_job_id_phase_key UNIQUE (job_id, phase)
);

CREATE INDEX job_phases_user_id_idx ON job_phases (user_id);

CREATE TABLE job_issues (
    id         UUID PRIMARY KEY,
    job_id     UUID NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    user_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    level      job_issue_level NOT NULL,
    message    TEXT NOT NULL,
    item_key   TEXT,
    resolved   BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX job_issues_job_id_created_at_idx ON job_issues (job_id, created_at);
CREATE INDEX job_issues_user_id_idx ON job_issues (user_id);

COMMENT ON TABLE job_phases IS 'Per-job phase rows behind the import job view (T35)';
COMMENT ON TABLE job_issues IS 'Items a job could not import, with level and resolved flag (T35)';
COMMENT ON COLUMN jobs.imported IS 'Items this job actually wrote; kept as-is when the job is cancelled';
