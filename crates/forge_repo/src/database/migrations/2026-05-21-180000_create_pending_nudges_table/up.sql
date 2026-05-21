-- Pending nudges: out-of-process queue of system messages to inject into
-- an active conversation. graff-memd uses this to ask the agent to e.g.
-- "review whether this turn warrants a skill update" without needing to
-- live in the same process as the orchestrator (Hermes does the inline
-- equivalent because it's a single Python process; we need the queue
-- because graff-memd is a sidecar).
--
-- Drained at the start of each user turn (FIFO by `created_at` then `id`)
-- and stamped with `consumed_at` once injected. Rows are kept around after
-- consumption so callers can inspect what was injected — purge is left to
-- a separate retention policy.
CREATE TABLE IF NOT EXISTS pending_nudges (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    consumed_at BIGINT
);

-- Drain query is keyed on (conversation_id, consumed_at IS NULL); the
-- index covers both the FIFO order and the unconsumed filter.
CREATE INDEX IF NOT EXISTS idx_pending_nudges_drain
    ON pending_nudges(conversation_id, consumed_at, created_at, id);
