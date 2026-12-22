# Assignment and Tune ownership: slim Recipe, persistent binding, live Slot

Status: Accepted (2026-12-22, user decision via Depth-0)
Amends: —
Supersedes: —

> Spike record (S-58, issue #77). Accepted 2026-12-22 by user
> decision relayed via Depth-0, with all six open questions
> resolved to the recommendations below (sentinel home = Tune;
> `Tune.engine` nullable-any; `extra_args` override =
> replace-whole-vector; `/v1/models` identity = Assignment
> name; `tunes[]` embedded in `catalog.v2`; reserved toggle
> names `vision`/`speculation`/`enable_thinking` adopted now,
> semantics per-Engine in S-26/S-27). The §4 glossary diff is
> applied identically in this change (pin updated in
> lockstep). No code accompanies this ADR.
> Hal0 evidence is cited by path in the pinned Hal0 tree
> (`docs/adr/0029-profile-centric-config.md`,
> `docs/adr/0045-slots-carry-a-sparse-tune-override-table.md`).

## Context

### The conflation

**Recipe** — "a declarative model definition that binds model
weights … to an **Engine**, expected unified-RAM footprint, and
launch flags" (`GLOSSARY.md:15-17`) — carries two jobs. Its struct
(`crates/strixd-core/src/lib.rs:914-934`) mixes file facts
(`artifacts`, `overlays`/`drafter`/`vision` components,
`revision`/`sha256`, `memory` at `lib.rs:758-775`) with
how-it-runs fields: `context_length` (`lib.rs:919`) and `launch`
(`extra_args` `lib.rs:899-900`; opt-in readiness `sentinel`
`lib.rs:906-907`, read at `crates/strixd-runtime/src/scheduler.rs:732`).
One weights file can therefore only run one way; two Slots wanting
it at different contexts/flags need two Recipes duplicating
artifacts.

No persistent placement object exists. **Slot** is live-only
(`GLOSSARY.md:19-21`; struct `lib.rs:1215-1236`; rows in
`crates/strixd-store/migrations/0001_init.sql:7`, `failure_reason`
added by `0002_routes_and_slot_failure.sql`). **Route**
(`lib.rs:1337-1340`; persisted `recipe_ids_json`,
`crates/strixd-store/src/lib.rs:67-72`) binds an alias straight to
Recipe ids: resolution uses `recipe_ids.first()` only
(`crates/strixd-gateway/src/lib.rs:1066-1069`), derives Slot id
from the alias (`slot_id_for_alias`, gateway `lib.rs:1219-1233`,
used `:1079`), and ignores `recipe_ids[1..]`.

### Hal0 ownership split (evidence)

Hal0 separated the same conflation in
`docs/adr/0029-profile-centric-config.md`: file facts stay on the
model, "every tune" moves to a reusable named Profile, placement
plus the model+tune pointers stay on the Slot (decision 1).
Enforcement is at the load boundary: `SlotConfig` forbids unknown
keys, slot writes reject tuning keys (`slot.tuning_key_denied`),
`slot_tuning_keys` in `src/hal0/config/schema.py` enumerates them;
`ProfileConfig` (`schema.py:1037-1115`) is the whole tune
(`flags`, `ctx_size`, `enable_thinking`, `vision`,
`reasoning_effort/budget`, `speculation`, `runner`). Its
`docs/adr/0045-…` adds six closed sparse Slot overrides with a
`tune_effective{…,sources}` read contract (thinking live-applies;
ctx/vision/speculation restart). Neither noun imports verbatim:
Hal0's Slot *is* the persistent placement, and "Profile" is
banned for Recipe (`GLOSSARY.md:17`).

### Constraints any design must preserve

- **Screening (S-07):** save-time screen of `launch.extra_args`
  in `Recipe::validate()` (`lib.rs:979-986`) against
  `UNIVERSAL_MANAGED_FLAGS` (`lib.rs:819-831`); launch-time
  per-Engine screen (`crates/strixd-runtime/src/adapters.rs:271-285`,
  tables at `adapters.rs:157`) authoritative;
  `dedupe_owned_flags_last_wins` (`adapters.rs:321`). Adapters
  read tune fields off Recipe today (`LaunchRequest`
  `adapters.rs:49-51`; `context_length==0` refused
  `adapters.rs:252-258`; `extra_args` appended last,
  `adapters.rs:404-409`).
- **Readiness (S-04):** `sentinel` is a Recipe property today
  (`scheduler.rs:732`); probe kinds are per-Engine adapter facts
  (`adapters.rs:120-140`), not Recipe fields.
- **Budget (S-02):** footprint provenance is Recipe memory
  (`lib.rs:758-775`); `context_assumption` is advisory, never
  clamps `context_length` (`lib.rs:761-765`).
- **Strict shapes:** `deny_unknown_fields` on Recipe/launch/
  memory/catalog (`lib.rs:913,897,757,1054`) and
  `additionalProperties:false` in the sibling schema — a field
  move breaks the unmoved peer in both directions.
- **No typed toggles exist:** no thinking/vision/speculation
  field in core/adapters; speculation is `--speculative` in
  `extra_args` plus a `drafter` component (`lib.rs:931`). Live
  catalog: 19 Recipes, `extra_args` ∈ {`--speculative`,
  `--dflash2`, `--flash-attn on`} (S-07 entry, `docs/NOTES.md`);
  sibling validator allows only `extra_args` under `[launch]`
  (`strixd-recipes/scripts/validate-recipes.py:48`).

## Decision needed

### Q1 — Nouns: adopt "Assignment" + "Tune"

**Adopt both.** Assignment = persistent named binding (Recipe +
Tune + placement intent) that survives restarts and that Routes
point at. Tune = reusable named "how it runs". Slot stays
live-only; Route stays the alias; Recipe slims to file facts
(§4). Rejected: *Binding* (generic); *Placement* (Hal0's Slot
role — importing it while strixd Slot is live invites drift);
*Profile* (banned `GLOSSARY.md:17`, Hal0 vocabulary); persistent
*Slot* (breaks live-only meaning). Both words already head the
S-25/S-26/S-27 issues, so adoption ratifies backlog language.

### Q2 — Recipe slimming boundary

| Field today | Destination | Why |
| --- | --- | --- |
| `context_length` (`lib.rs:919,961-965`) | **Tune** | A launch choice, not a file fact; budgeting already treats it separable (`lib.rs:761-765`). Rejected: keep as Recipe ceiling — two owners, Hal0's pre-0029 failure. |
| `launch.extra_args` (`lib.rs:899-900`) | **Tune** | The core of "how it runs"; screening moves with it (Q5). |
| `launch.sentinel` (`lib.rs:906-907`) | **Tune** | Per-launch readiness strictness, read at spawn (`scheduler.rs:732`). Least certain call — open question 1. |
| `schema,id,name,engine` (`lib.rs:915-918`); `revision,sha256` (`:921-923`) | Recipe | Identity, engine binding, which bytes. |
| `memory{estimated,min_host,context_assumption,source,measured_on}` (`lib.rs:758-775`) | Recipe | Footprint *provenance* (how the number was obtained) must not fork per tune. |
| `artifacts[]`, `overlays[]`, `drafter`, `vision` (`lib.rs:927-933`) | Recipe | Component *presence* is a file fact. Whether vision *loads* / speculation *runs* is a future Tune toggle — named, not specced here (none exists today). |
| thinking/vision/speculation toggles | **Tune, reserved names only** | New surface, not relocation; semantics are S-26/S-27 work (Q8). |

Interim: additive optional `Recipe.tune_ref` during migration
(Q7), removed at the slim break. Rejected: moving `memory.*`
to Tune (destroys the measured/vendor/estimated audit trail).

### Q3 — Assignment shape, persistence, Route answer

**Recommendation:** `Assignment{name, recipe_id, tune_ref,
execution_mode?, pinned, priority?}` persisted; **Route becomes
`{alias, assignment_name}`** (one Assignment per Route; many
Routes may name one Assignment).

- `name` PK, operator-chosen, stable: identity derives from it,
  so rename = delete+create, never relabel under a live Slot.
- `recipe_id` NOT NULL — the file this binding runs.
- `tune_ref` nullable only during migration (null = legacy tune,
  Q7); the binding site S-26 needs.
- `execution_mode?` nullable `native|container` (adapters
  already branch on it, `adapters.rs:64-72`); null = default.
- `pinned` 0/1 persistent intent mirroring live `Slot.pinned`
  (`lib.rs:1222`): re-pinned on (re)load, LRU-exempt.
- `priority?` nullable, reserved for S-31 tiers — column now,
  values later; this ADR assigns no semantics.
- No `route_alias` field: the pointer lives on Route only.
  Slot-id derivation moves from alias
  (`slot_id_for_alias`, gateway `lib.rs:1219`) to the same
  encoding of Assignment name, so two aliases to one Assignment
  share one Slot instead of spawning duplicates.

**Route.recipe_ids answer (S-34): REPLACE.** `recipe_ids[1..]`
is dead weight — resolution reads `.first()` only
(gateway `lib.rs:1066-1069`) while validation allows lists
(`lib.rs:1350-1370`), implying fallback that never happens.
Migration: `[0]` → auto-created Assignment + Route rewired;
`[1..]` preserved one release in `legacy_recipe_ids_json`,
defined ignored/deprecated, then dropped. Future fallback is
S-34 ranked semantics over Assignments, not a resurrected list.
Rejected: keep as ordered fallback list (misleading field;
fallback must not repeatedly evict, which a list can't express).

Persistence sketch (S-25 implements; not this PR) —
`migrations/0004_assignments.sql`, after `0003_audit.sql`:

```sql
CREATE TABLE assignments (
    name TEXT PRIMARY KEY, recipe_id TEXT NOT NULL, tune_ref TEXT,
    execution_mode TEXT CHECK (execution_mode IN ('native','container')),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0,1)),
    priority INTEGER, overrides_json TEXT,
    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
ALTER TABLE routes ADD COLUMN assignment_name TEXT;
ALTER TABLE routes ADD COLUMN legacy_recipe_ids_json TEXT;
```

**Numbering vs S-37 (bench):** Assignments take **0004**,
S-37 bench columns **0005** — the gated S-25/26/27 chain goes
first; bench alters are independent. Governing rule either way:
whoever merges first takes the lower number, the other renumbers.

### Q4 — Tune binding + sparse overrides (S-27 sketch)

`tune_ref` names the Tune; resolution yields one *effective
tune* (Tune fields, sparse Assignment overrides winning) with
per-key `sources` provenance (`tune|assignment|legacy-recipe|
default`), mirroring Hal0's `tune_effective` read contract.
Closed override set = Tune fields only. Recommend
`extra_args` override as **replace-whole-vector**, never
token-merge (keeps provenance per-key). Restart-required:
`context_length`, `extra_args`; a future thinking toggle is the
sole live-apply candidate. Persisted as `overrides_json`
(Q3), validated closed-set at save — unknown key refused naming
Tune as owner. Full merge design is S-27's.

### Q5 — Launch argv composition (4 layers)

Adapters compose: **(1) base** — owned flags (host/port/model;
ctx value now from the *effective tune*; the
`context_length==0` check at `adapters.rs:252-258` moves
source, not existence); **(2) engine/model** — component paths
from Recipe artifacts; **(3) tune** — `extra_args` + typed
toggles (keeps today's last position via `finish`,
`adapters.rs:404-409`, preserving argv parity); **(4)
assignment overrides** — typed values emitted as adapter flags
only (free-form change = a Tune edit). Screening: save-time in
`Tune::validate` against `UNIVERSAL_MANAGED_FLAGS` (screen at
`lib.rs:979-986` moves with its field); launch-time per-Engine
screen (`adapters.rs:271-285`) authoritative over the merged
vector. `dedupe_owned_flags_last_wins` (`adapters.rs:321`)
applies to the owned segment as today. **Preview == launch:**
the S-27 resolved read calls the same `build_command` over the
effective tune with layer provenance labels; a re-implemented
preview is rejected as a second source of truth.

### Q6 — Cross-repo contract (sketch for relay)

`strixd.tune.v1` (strixd-recipes owns, #9/S-26):

```text
schema: "strixd.tune.v1" (const)   id: ^[a-z0-9][a-z0-9._-]*$
name: string(min 1)   engine: <engine enum> | null (null = any)
context_length: integer(min 1)
launch: { extra_args: string[](default []), sentinel: bool(default false) }
# reserved names only: enable_thinking, vision, speculation
```

Recipe sheds `context_length`+`launch`; with
`additionalProperties:false` a tune key at Recipe top level is
rejected — error must name `strixd.tune.v1`. Recommend bumping
Recipe schema to `strixd.recipe.v2` (Q7). Catalog becomes
`strixd.catalog.v2 {recipes[], tunes[]}`; cross-checks: every
`tune_ref` resolves; Tune context vs bound Recipe's
`memory.context_assumption` warns, never clamps
(`lib.rs:761-765` semantics across the split). `sentinel` also
needs the sibling mirror S-04 flagged (`LAUNCH_KEYS` is
`{"extra_args"}` today). Glossary §4 then lands byte-identical
×3 with pin updated in lockstep, recipes/runners mirroring
strixd — none of that is this PR.

### Q7 — Migration / compat plan

1. **strixd reads both:** catalog reader accepts v1+v2,
   normalising v1 tune fields into an implicit legacy Tune in
   memory (`deny_unknown_fields` stays on Recipe itself).
2. **Assignments land** (Q3 migration): routes backfilled,
   gateway resolves alias→Assignment→(Recipe, effective Tune),
   slot-id derivation switches to Assignment name; live Slots
   are disposable (`GLOSSARY.md:19-21`) so id change at restart
   is acceptable and release-noted.
3. **Dual-publish:** recipes repo emits v1+v2 catalogs;
   `tunes/` backfilled from the 19 Recipes verbatim (slug
   derived from Recipe slug; determinism spec'd in S-26).
4. **Slim break:** Recipe v2 drops tune fields + interim
   `tune_ref`; v1 catalogs rejected naming the migration.
   Rollback during 1–3: prior binary + v1 catalog restores
   service; assignments table is additive/dormant (sqlx
   migrations are forward-only — rollback stops *using*,
   never rewrites). `recipe_ids_json` dropped only at phase 4.

### Q8 — Non-goals / rejected

Hal0 vocabulary imports (Profile, persistent Slot, backend);
per-digest lanes; lineup bundles (S-59 spike, later, separate);
settings UI + locked writes (S-28 gate stays separate —
Assignment writes must later share its one seam); ordered
fallback (Q3); typed-toggle semantics (reserved names only).

## Consequences

**Gate:** until Depth-0/the user accepts this ADR, S-25, S-26,
and S-27 are blocked pending that decision (issue #77 gate);
nothing in Q1–Q8 may be implemented ahead of it.

**Unblocks (on acceptance):** S-25 (Assignments/store/gateway),
S-26 (Tune split), S-27 (overrides+preview contract), S-28
(write target), S-34 (a defined Route).

**Risks:** (a) schema-break blast radius under
`deny_unknown_fields` — mitigated only by Q7 order (strixd
first, dual-publish second); (b) 19-Recipe backfill must be
byte-deterministic or every diff is noise; (c) argv parity —
`context_length` source move (`adapters.rs:252-258`) and
`extra_args` owner move need same-Recipe-two-Tunes argv tests
(S-26 acceptance); (d) slot-id re-derivation orphans live Slot
records at cutover (release-note it).

**Open questions for Depth-0/user:**

1. `sentinel`: Tune (recommended) vs Assignment?
2. Tune `engine`: nullable-any (recommended) vs required?
3. `extra_args` override: replace-whole (recommended) vs merge?
4. `/v1/models` identity: Assignment name, alias, or both?
5. `tunes[]` inside `catalog.v2` vs separate tune catalog?
6. Adopt Hal0 toggle names (`vision`, `speculation`,
   `enable_thinking`) now, or derive per-Engine in S-26/27?

## Glossary diff (applied on acceptance)

Exact text, applied identically in all three repos with the
pin updated in lockstep (2026-12-22). Slot shown unchanged
for completeness.

```diff
 **Recipe**:
-A declarative model definition that binds model weights (and optional overlays, drafters, vision encoders, or NVMe engrams) to an **Engine**, expected unified-RAM footprint, and launch flags.
+A declarative model definition that binds model weights (and optional overlays, drafters, vision encoders, or NVMe engrams) to an **Engine** and its expected unified-RAM footprint.
 _Avoid_: Pack, profile, model config

+**Tune**:
+A reusable, named launch configuration — context length and launch flags — bound to a **Recipe** by an **Assignment**; the same **Recipe** under different **Tunes** runs differently.
+_Avoid_: Profile, preset
+
+**Assignment**:
+A persistent, named binding of a **Recipe** to a **Tune** (with placement intent such as pinning); a **Route** alias resolves through exactly one **Assignment**, and swapping the **Recipe** or **Tune** behind the name leaves clients untouched.
+_Avoid_: Slot (a live process, not the persistent binding), binding
+
 **Slot**:
 A live, supervised **Engine** process or container actively serving a loaded **Recipe** within the host's unified-RAM budget.
 _Avoid_: Instance, worker, pod

 **Route**:
-A stable API model alias exposed on the `/v1/*` gateway that maps incoming inference requests to one or more **Recipes**.
+A stable API model alias exposed on the `/v1/*` gateway that maps incoming inference requests to one **Assignment**.
 _Avoid_: Endpoint, mapping
```
