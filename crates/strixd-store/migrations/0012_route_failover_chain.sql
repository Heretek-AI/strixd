-- Issue #281 / ADR-0006 amendment schema: ordered Route failover chain.
--
-- `routes.fallback_assignment_names_json` stores the ordered JSON
-- array of fallback Assignment names tried after the row's primary
-- `assignment_name` when its load fails (bounded by the core
-- MAX_ROUTE_CHAIN_LEN cap at the API/core edge). NULL = no
-- fallbacks (pre-migration rows and explicit single-Assignment
-- Routes).
--
-- `routes.owns_assignments` marks implicit Assignments created from
-- a Route's `recipe_ids` chain as owned by the Route so deleting or
-- repointing the Route cleans them up. Existing rows default to 0
-- (explicit/legacy assignments are never deleted implicitly); the
-- legacy `recipe_ids[1..]` tail backfill converts rows carrying one
-- into understood chains and sets the flag when it creates them.
--
-- `legacy_recipe_ids_json` stays for one-release wire compatibility
-- as a deprecated mirror; the ordered chain is authoritative.

ALTER TABLE routes ADD COLUMN fallback_assignment_names_json TEXT;
ALTER TABLE routes ADD COLUMN owns_assignments INTEGER NOT NULL DEFAULT 0
    CHECK (owns_assignments IN (0, 1));

CREATE INDEX IF NOT EXISTS idx_routes_owns_assignments ON routes (owns_assignments);
