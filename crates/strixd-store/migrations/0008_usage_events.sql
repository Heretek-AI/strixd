-- W2-04 schema: per-request usage ledger (unlocks S-71).
--
-- Append-only record of inference requests that reached the
-- gateway dispatch path: token counts, first-token/total
-- durations, and route->assignment->recipe->engine->slot
-- attribution captured at dispatch. Prompt and completion text
-- are NEVER stored here (metadata only); redaction at the write
-- edge still applies to attribution strings.
--
-- `tokens_source` is the honesty axis (S-71 anti-pattern guard):
-- 'upstream' = the engine reported usage; 'unknown' = it did not
-- (token columns stay NULL, never 0 and never a chars/4 estimate
-- presented as fact). The only 'heuristic' rows are operator-
-- recorded benchmarks, which do not land in this table.
--
-- `id` is INTEGER AUTOINCREMENT, not the house TEXT uuid style:
-- this is an ordered append-only log (same precedent as `audit`,
-- migration 0003), giving a monotonic insertion-order tiebreak
-- for equal `ts_ms` and cheap oldest-first retention pruning.

CREATE TABLE IF NOT EXISTS usage_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    request_id TEXT,
    route_alias TEXT,
    assignment_name TEXT,
    recipe_id TEXT,
    engine TEXT NOT NULL,
    slot_id TEXT,
    endpoint TEXT NOT NULL
        CHECK (endpoint IN ('chat-completions', 'messages', 'responses')),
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

CREATE INDEX IF NOT EXISTS idx_usage_events_ts ON usage_events (ts_ms);
CREATE INDEX IF NOT EXISTS idx_usage_events_route ON usage_events (route_alias);
CREATE INDEX IF NOT EXISTS idx_usage_events_assignment ON usage_events (assignment_name);
CREATE INDEX IF NOT EXISTS idx_usage_events_engine ON usage_events (engine);
