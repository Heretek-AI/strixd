-- S-12 schema: durable audit rows for management mutations.
--
-- Every mutating management request (Slot pin/unload, Route/download/
-- chat/prompt/benchmark writes) appends one row AFTER the handler
-- outcome is known, capturing ok/error, duration and the S-10
-- request id (Hal0 `activity` precedent). The audit table is
-- append-only from the gateway's point of view; retention is a boot
-- prune (age cutoff + row cap, see `Store::prune_audit`).
--
-- `id` is INTEGER AUTOINCREMENT, not the house TEXT uuid style: this
-- is an ordered append-only log, and a monotonic id gives cheap
-- insertion-order scans plus a stable tiebreak for equal `ts_ms`
-- (and the `since` cursor stays a plain `ts_ms >= ?` predicate).
-- AUTOINCREMENT (not bare ROWID) keeps ids monotonic even after the
-- retention prune deletes the oldest rows.
-- `before_json`/`after_json` hold redacted resource snapshots (the
-- gateway redacts on write through the S-11 helpers and again on
-- read); `error` holds the redacted failure message on the error
-- path. `actor` is a tier label plus, for API keys, the first 8 hex
-- chars of the stored key hash — never key material.

CREATE TABLE IF NOT EXISTS audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    actor TEXT NOT NULL,
    action TEXT NOT NULL,
    target TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK (outcome IN ('ok', 'error')),
    message TEXT,
    before_json TEXT,
    after_json TEXT,
    error TEXT,
    duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0),
    request_id TEXT
);

CREATE INDEX IF NOT EXISTS idx_audit_ts_ms ON audit (ts_ms);
CREATE INDEX IF NOT EXISTS idx_audit_action ON audit (action);
CREATE INDEX IF NOT EXISTS idx_audit_outcome ON audit (outcome);
