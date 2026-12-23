-- S-25 schema (ADR-0005 Q3): persistent Assignments + Route rewiring.
--
-- `assignments` is the durable binding of a stable operator-chosen
-- name to the Recipe file it runs (distinct from a live Slot);
-- `name` is the PK and identity derives from it, so a rename is
-- delete+create. `tune_ref` stays nullable during migration (null =
-- legacy tune, S-26); `execution_mode` null = backend default;
-- `pinned` mirrors live Slot.pinned (re-pinned on (re)load);
-- `priority` is reserved for S-31 tiers (no semantics yet);
-- `overrides_json` is reserved (unused by S-25).
--
-- Routes gain `assignment_name` (the row's Assignment) and
-- `legacy_recipe_ids_json` (the deprecated `recipe_ids[1..]` tail,
-- preserved one release by the boot backfill, then dropped with
-- the `recipe_ids_json` column itself). Legacy rows carry NULL
-- `assignment_name` until the backfill rewires them.
--
-- No new foreign keys: ALTER TABLE cannot add one retroactively,
-- and `recipe_id` has no recipes table to reference (the file
-- catalog owns Recipes), so referential checks live in the
-- API/backfill layers instead.

CREATE TABLE IF NOT EXISTS assignments (
    name TEXT PRIMARY KEY,
    recipe_id TEXT NOT NULL,
    tune_ref TEXT,
    execution_mode TEXT CHECK (execution_mode IN ('native', 'container')),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    priority INTEGER,
    overrides_json TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

ALTER TABLE routes ADD COLUMN assignment_name TEXT;
ALTER TABLE routes ADD COLUMN legacy_recipe_ids_json TEXT;

CREATE INDEX IF NOT EXISTS idx_routes_assignment_name ON routes (assignment_name);
