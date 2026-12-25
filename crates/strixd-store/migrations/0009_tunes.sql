-- W2-07 schema (ADR-0007): operator-edited Tune store.
--
-- Shipped catalog Tunes are built-in defaults; an operator edit
-- lives in this table beside them under the Tune's own id
-- (Hal0 ADR-0071 edited-in-place semantics, adapted to SQLite).
--
-- Row semantics:
-- - `tune_json` is the shipped Tune JSON while `edited = 0`, and
--   the operator-edited Tune JSON while `edited = 1`.
-- - `seed_stamp` is the SHA-256 of the shipped Tune values at
--   the time of the edit (canonical JSON, computed by
--   strixd-core). A row is an active edit only when it has a
--   non-empty stamp, `edited = 1`, and its values differ from
--   the current shipped Tune; `default_updated` is derived by
--   comparing `seed_stamp` against the stamp of the current
--   shipped values. Seeding refreshes unedited rows to the
--   current shipped values and never touches edited rows.
--
-- This table is additive and dormant for older binaries: a
-- pre-0009 binary refuses a v9 database by version (S-42) and
-- never rewrites it, so edits survive a downgrade untouched
-- (ADR-0007 downgrade safety). No foreign keys: the file
-- catalog owns shipped Tunes, so referential checks live in
-- the load path (quarantine, S-63).

CREATE TABLE IF NOT EXISTS tunes (
    id TEXT PRIMARY KEY,
    tune_json TEXT NOT NULL,
    seed_stamp TEXT NOT NULL,
    edited INTEGER NOT NULL DEFAULT 0 CHECK (edited IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_tunes_edited ON tunes (edited);
