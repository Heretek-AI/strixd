-- S-01 schema: persisted Routes + Slot failure reason.
--
-- Routes created via the management API must survive a daemon
-- restart, so they move from memory-only state into this table.
-- `recipe_ids_json` is a JSON array of recipe ids (Route.recipe_ids).
-- `failure_reason` records why a persisted Slot left the live states
-- (boot reconcile stamps `daemon_restart`); NULL for live/healthy rows.
-- Later migrations (S-12 audit, S-37 metrics, ...) must sequence
-- after this one; sqlx applies migrations in filename order.

CREATE TABLE IF NOT EXISTS routes (
    alias TEXT PRIMARY KEY,
    recipe_ids_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_routes_created_at ON routes (created_at);

ALTER TABLE slots ADD COLUMN failure_reason TEXT;
