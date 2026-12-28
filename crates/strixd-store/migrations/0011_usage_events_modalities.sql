-- Extend the usage_events endpoint CHECK with the 7-modality
-- gateway endpoints added by #252 (TTS, ASR, translations, image
-- generation/edits, and Decision). SQLite cannot ALTER a CHECK
-- constraint, so rebuild the table, copy every existing row, and
-- recreate the indexes. SQLite drops the old table's sqlite_sequence
-- row on DROP TABLE, so capture the AUTOINCREMENT high-water mark and
-- restore it after the rename (an empty ledger after retention pruning
-- must never reuse previously issued ids).

CREATE TEMP TABLE usage_events_old_seq (seq INTEGER NOT NULL);
INSERT INTO usage_events_old_seq (seq)
SELECT seq FROM sqlite_sequence WHERE name = 'usage_events';

CREATE TABLE usage_events_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    request_id TEXT,
    route_alias TEXT,
    assignment_name TEXT,
    recipe_id TEXT,
    engine TEXT NOT NULL,
    slot_id TEXT,
    endpoint TEXT NOT NULL
        CHECK (endpoint IN (
            'chat-completions',
            'messages',
            'responses',
            'embeddings',
            'rerank',
            'audio-speech',
            'audio-transcriptions',
            'audio-translations',
            'images-generations',
            'images-edits',
            'systemone',
            'classify'
        )),
    stream INTEGER NOT NULL DEFAULT 0 CHECK (stream IN (0, 1)),
    outcome TEXT NOT NULL
        CHECK (outcome IN ('ok', 'error', 'cancelled')),
    http_status INTEGER,
    prompt_tokens INTEGER CHECK (prompt_tokens IS NULL OR prompt_tokens >= 0),
    completion_tokens INTEGER CHECK (completion_tokens IS NULL OR completion_tokens >= 0),
    total_tokens INTEGER CHECK (total_tokens IS NULL OR total_tokens >= 0),
    tokens_source TEXT NOT NULL DEFAULT 'unknown'
        CHECK (tokens_source IN ('upstream', 'unknown')),
    ttft_ms REAL,
    duration_ms REAL,
    error_kind TEXT
);

INSERT INTO usage_events_new (
    id, ts_ms, request_id, route_alias, assignment_name, recipe_id,
    engine, slot_id, endpoint, stream, outcome, http_status,
    prompt_tokens, completion_tokens, total_tokens, tokens_source,
    ttft_ms, duration_ms, error_kind
)
SELECT
    id, ts_ms, request_id, route_alias, assignment_name, recipe_id,
    engine, slot_id, endpoint, stream, outcome, http_status,
    prompt_tokens, completion_tokens, total_tokens, tokens_source,
    ttft_ms, duration_ms, error_kind
FROM usage_events;

DROP TABLE usage_events;
ALTER TABLE usage_events_new RENAME TO usage_events;

INSERT INTO sqlite_sequence (name, seq)
SELECT 'usage_events', seq
FROM usage_events_old_seq
WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'usage_events');

UPDATE sqlite_sequence
SET seq = (SELECT seq FROM usage_events_old_seq)
WHERE name = 'usage_events'
  AND EXISTS (SELECT 1 FROM usage_events_old_seq)
  AND seq < (SELECT seq FROM usage_events_old_seq);

DROP TABLE usage_events_old_seq;

CREATE INDEX IF NOT EXISTS idx_usage_events_ts ON usage_events (ts_ms);
CREATE INDEX IF NOT EXISTS idx_usage_events_route ON usage_events (route_alias);
CREATE INDEX IF NOT EXISTS idx_usage_events_assignment ON usage_events (assignment_name);
CREATE INDEX IF NOT EXISTS idx_usage_events_engine ON usage_events (engine);
