-- User profile facts: durable typed key/value store mined from session
-- digests by graff-memd, used by Honcho-style user-model consumers + skill
-- selection heuristics.
--
-- The shape mirrors a Hermes user_facts row: each fact is uniquely keyed,
-- carries a free-form value, an optional source label that lets a caller
-- distinguish (e.g. user-stated vs derived-from-trajectory), a confidence
-- score in `[0.0, 1.0]`, and a unix-ms `updated_at` so consumers can
-- expire stale facts without touching content.
--
-- Pure key/value: every write is an UPSERT keyed on `key`, so there's no
-- history table here — fact mutation is the responsibility of the caller
-- (graff-memd's mining loop maintains its own digest history elsewhere).
CREATE TABLE IF NOT EXISTS user_facts (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    source TEXT,
    confidence REAL,
    updated_at BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_user_facts_updated_at
    ON user_facts(updated_at);
