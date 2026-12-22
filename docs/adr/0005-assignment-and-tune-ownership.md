# Assignment and Tune ownership

Status: Proposed
Amends: —
Supersedes: —

## Context

This is a design spike (issue #77, S-58): it proposes a noun and
field-ownership split and asks Depth-0/the user to decide. It
changes no code. Evidence was verified in-tree at `strixd@7a97093`;
the Hal0 synthesis/Hal0 checkout named in issue #77 provenance
(`/tmp/opencode/hal0-report-evidence/…`, `/tmp/opencode/hal0-next2`)
was absent on the authoring host (deviation, see Consequences), so
Hal0 claims below rest on the issue texts (#77 here, S-26 in
`Heretek-AI/strixd-recipes#9`) and are marked as such.

Verified strixd facts:

- `Recipe` (`crates/strixd-core/src/lib.rs:914-934`) conflates
  file-facts with how-to-run choices: `context_length:919`,
  `launch:926` (`RecipeLaunch{extra_args, sentinel}`, `:898-908`),
  alongside engine/artifacts/components/`memory` (`:918,924,927-933`).
  `RecipeMemory` (`:758-775`) holds `estimated_ram_gib`,
  `min_host_ram_gib`, `context_assumption`, `source`, `measured_on`.
- The same **Recipe** cannot be run two ways: one file, one
  `context_length`, one flag set (S-26 acceptance wants the
  opposite). Save-time S-07 screening already treats
  `launch.extra_args` as user-tune-like input
  (`UNIVERSAL_MANAGED_FLAGS` `:819-831`, screen in `Recipe::validate`).
- There is no persistent placement noun. `Slot` (`:1215-1236`) is
  live-only (pid, state, `estimated_ram_bytes`, `pinned`) and its
  persisted form is boot-reconciled (`crates/strixd-store/migrations/0002_routes_and_slot_failure.sql`
  adds `failure_reason`); nothing durable says "run recipe X this
  way on this host". `Slot.pinned:1222` is an eviction hint on a
  live process, not a placement record.
- `Route` (`:1337-1340`) is `alias + recipe_ids: Vec<String>`;
  resolution uses only `recipe_ids.first()`
  (`crates/strixd-gateway/src/lib.rs:1067` in `ensure_loaded`), so
  `recipe_ids[1..]` are currently inert yet user-visible — the open
  question S-34 left (ordered list vs single binding).
- Launch composition is adapter-owned today:
  `build_command` screens `recipe.launch.extra_args`, builds
  engine args, then `dedupe_owned_flags_last_wins`
  (`crates/strixd-runtime/src/adapters.rs:321,603`) collapses
  adapter-emitted managed flags only.

Hal0 precedent (per #77/#9, not re-verified locally): facts, tune,
and placement are separate nouns (`ProfileConfig` = a whole tune;
slot-level configs refuse tuning keys), enforced by refusal at the
wrong layer rather than by convention.

## Decision

Proposed, pending Depth-0. Each question: recommendation first,
rejected alternatives in one line.

### Q1 — Adopt `Assignment` + `Tune`; `Slot` stays live-only; `Recipe` slimmed; `Route` stays an alias

**Recommend:** adopt two nouns. `Tune` = reusable how-it-runs
parameters (`strixd.tune.v1`, Q6). `Assignment` = persistent
binding of one `Recipe` + one `Tune` (the unit a `Route` points
at, Q3/Q4). `Slot` remains the live process record and gains no
tune fields (it may snapshot `assignment_name` for display).
`Recipe` becomes file-facts only (Q2). `Route` remains the stable
`/v1/*` alias — it is already purely a naming/lookup noun
(`lib.rs:1334-1340`), no new alias concept is needed.

Rejected: (a) keep `Slot` as the persistent noun — it dies with
the process and is boot-reconciled, so placement intent would be
lost on restart; (b) fold tune into `Route` — routes are shared
aliases, tunes are per-deployment choices, and two aliases could
never share one tune cleanly; (c) keep one noun ("profile") —
glossary bans "profile" for Recipe (`GLOSSARY.md:17`) and the word
conflates facts+tune, which is the defect being fixed.

### Q2 — Field boundary

**Recommend** move exactly three things to `Tune`:

| Recipe field (today) | Verdict | Rationale |
| --- | --- | --- |
| `context_length` (`lib.rs:919`) | → Tune | A run-time budget choice; same weights run stably at 32k and 128k. `memory.context_assumption` stays as the footprint's stated assumption and already documents it "never clamps `context_length`" (`:761-765`). |
| `launch.extra_args` (`:900`) | → Tune | Free-form run flags; already S-07-screened as user input at save (`:975-979`). |
| `launch.sentinel` (`:907`) | → Tune | Post-spawn readiness policy for a launch, not a property of the weights. |

Stay on `Recipe` (file-facts, identical for every run of the file):

| Field | Rationale |
| --- | --- |
| `schema`, `id`, `name`, `revision`, `sha256` (`:915-923`) | Identity/provenance of the file itself. |
| `engine` (`:918`) | Which runtime the artifacts are for. |
| `artifacts`, `overlays`, `drafter`, `vision` (`:927-933`) | Bytes on disk; their tiers/revisions/sha256 are facts (`:642-663`). |
| `memory{estimated_ram_gib, min_host_ram_gib, context_assumption, source, measured_on}` (`:758-775`) | Footprint estimate + provenance; `context_assumption` describes the estimate, it does not set the run context (see above). |

Rejected: moving `memory.context_assumption` with `context_length`
— it is provenance for the estimate, and moving it would let a tune
silently rewrite a measured footprint claim; moving `engine` —
a tune must never make llama.cpp artifacts run under another engine.

### Q3 — `Assignment` shape and persistence

**Recommend** a store-persisted record (new table, next-free
migration — see collision note):

```text
Assignment { name, recipe_id, tune_ref, route_alias, pinned, priority? }
```

- `name` — operator-chosen stable id (what `Route` binds to, Q4).
- `recipe_id` — the `Recipe` it runs (file-facts).
- `tune_ref` — `Tune.name@version` (Q6); nullable only during the
  interim phase (Q7), where "no tune" means the synthesised default.
- `route_alias` — back-reference so a Route's binding is discoverable
  from both sides; kept in sync transactionally with `Route`.
- `pinned` — persistent placement intent (survives restart), unlike
  `Slot.pinned` which only protects a live process from LRU eviction.
- `priority?` — optional, default unset; only justified if/when two
  assignments compete for one host. Recommend **deferring** the
  column until a consumer exists (YAGNI), recorded here so the shape
  can grow additively.

Persistence: migration **`0004_assignments.sql`** — `0003` is taken
by audit (`migrations/0003_audit.sql`). **Collision, explicit:** the
S-37 bench/metrics work also expects `0004`; sqlx applies migrations
in filename order (`0002` header), so whichever lands second takes
the next free number — this ADR reserves `0004` for assignments and
asks S-37 to renumber, but if S-37 lands first, assignments become
`0005_…` with no semantic change. The number is a sequencing fact,
not a design choice.

Rejected: deriving assignments from live `Slot`s at boot — loses
intent for recipes not currently loaded; storing the assignment
JSON inside `routes.recipe_ids_json` — repeats the `recipe_ids`
mistake (two nouns in one column).

### Q4 — `Route.recipe_ids`: replace with a single Assignment binding

**Recommend: replace.** `Route { alias, assignment_name }` — one
alias binds exactly one `Assignment` at a time. This closes S-34's
open question: the ordered list never had semantics, since
resolution reads only `[0]` (`crates/strixd-gateway/src/lib.rs:1067`)
while implying fallback ordering to operators.

Migration from today's state:

1. `recipe_ids[0]` becomes the new assignment's `recipe_id`, paired
   with the synthesised default tune (Q7 interim); `Route` gains
   `assignment_name` additively and `recipe_ids` is read no longer.
2. `recipe_ids[1..]` are **not** silently dropped and **not**
   auto-assigned: they move to a one-release inert column
   (`legacy_recipe_ids_json`) so an operator can promote each with
   one action; after one release that column is dropped by a later
   migration. Loud over silent: boot logs each demoted id.
3. Gateway resolution becomes `alias → Assignment → Recipe+Tune`
   (today: `alias → recipe_ids.first() → Recipe`).

Rejected: keep the list and define `[1..]` as cold fallbacks —
inventing failover semantics nobody specified, and fallback across
different recipes changes model identity under one alias, which
clients cannot detect. (If Depth-0 wants failover, it belongs on
`Assignment` — same recipe, alternate tune — as a later ADR.)

### Q5 — argv composition and screening points

**Recommend** a fixed 4-layer composition, later layers' *managed*
flags winning, non-managed flags accumulating in order:

1. **base** — adapter defaults (binary, model path, host/port the
   supervisor owns).
2. **engine** — adapter `build_args` from `Recipe` file-facts
   (artifacts, `context_length` source value if the tune omits it).
3. **tune** — `Tune.extra_args` + `Tune.context_length` (the flag
   that sets context is engine-rendered from the tune value, never
   a raw user `--ctx-size` — S-07 already bans user spelling of it).
4. **assignment overrides** — reserved (Q3 defers `priority`, and no
   override fields exist yet); the layer exists so composition
   order is fixed before fields arrive, and is a no-op in v1.

Screening (S-07) stays at three points, all already built:
(i) tune save — universal managed set in core
(`first_managed_flag_offense`, `lib.rs:880-893`), exactly as recipe
save does today (`:979`); (ii) assignment save — validate
`tune_ref` resolves and the recipe/tune engine pair is admissible;
(iii) launch — the launching engine's adapter re-screens per-engine
and is authoritative (`adapters.rs:601`). `dedupe_owned_flags_last_wins`
(`adapters.rs:321`) already collapses adapter-emitted managed flags
last-wins; composition (layers 1–2) reuses it unchanged, and tune
flags are screened-not-deduped, so no new dedupe semantics are
introduced. Unknown tune keys are refused at the tune layer naming
the replacement (Q7), mirroring Hal0's refusal enforcement.

Rejected: screening only at launch — save-time errors are the
operator-feedback path and core already owns the universal set;
letting tune `extra_args` dedupe against adapter flags silently —
last-wins is an engine-parser behaviour, not a licence to accept
user managed flags.

### Q6 — Cross-repo schema sketch (`strixd.tune.v1`)

**Recommend** tunes live beside recipes in `strixd-recipes`
(catalogued like recipes, owned by `strixd-recipes#9`):

```toml
schema = "strixd.tune.v1"
name = "qwen3-32b-128k-coding"      # Tune identity (glossary: Tune)
version = "1"                       # bump = new behaviour, never edit in place
# engine: optional applicability hint; absent = any engine serving the recipe
engine = "llama.cpp"                # optional
context_length = 131072             # u64 > 0; absent inherited — see Q7
extra_args = ["--flash-attn", "on"] # S-07-screened at save + launch
sentinel = true                     # optional; maps to today's launch.sentinel
# thinking/vision/speculation knobs land here as they are implemented,
# never on Recipe
```

Catalog changes (recipes repo, owned by #9): `tunes/` directory +
`strixd.tune.v1` JSON-schema/`validate-tunes.py` mirroring
`validate-recipes.py` (including `deny_unknown_fields` parity and
the S-07 universal set); catalog index maps
`(recipe_id, tune_ref) → resolved launch parameters` for the
deterministic-rebuild acceptance in #9. Glossary sync: the diff in
§4 applied byte-identically in all three repos with the pinned hash
updated in each `scripts/check-drift.py` (per `AGENTS.md` drift
rule) — this spike does **not** do that; it proposes the text.

Rejected: tunes as recipe-repo-external operator files only — then
"same recipe under two tunes" (S-26 acceptance) is unshareable and
unvalidatable in CI; embedding tunes inside the recipe catalog
JSON — recreates the conflation one level up.

### Q7 — Migration/compat phases and non-goals

**Recommend** three additive phases; `deny_unknown_fields` posture
per phase (core types already deny, e.g. `lib.rs:641,754`):

- **Phase 0 (this ADR):** decision only, no schema moves.
- **Phase 1 (additive):** `assignments` table (Q3) + `Route.assignment_name`
  land; recipes gain optional `tune_ref` (interim, per #9) defaulting
  to "synthesised tune from this recipe's own
  `context_length`/`launch` fields" — old files load byte-identically
  and produce identical argv. Recipe/`Tune` parsers keep
  `deny_unknown_fields`; a tune key found at recipe top level gets
  an explicit pre-check error naming the replacement field in
  `strixd.tune.v1` (serde's bare "unknown field" is not enough
  operator guidance).
- **Phase 2 (cutover):** catalog tunes published; gateway resolves
  via Assignment (Q4 step 1–2); recipe `launch`/`context_length`
  fields become deprecated-but-read (synthesis path), then removed
  in a `strixd.recipe.v2` schema bump owned by #9 — never silently,
  since `schema` is itself a Recipe field (`lib.rs:915,946`).

Non-goals (explicit): no import of Hal0 vocabulary (its nouns are
evidence, not names — "profile" stays banned); no settings UI for
tunes/assignments in this spike's follow-ups unless separately
scoped; no lineup/multi-recipe bundles (that is an Assignment
*consumer*, possibly later, not part of this noun set); no
failover semantics for `recipe_ids[1..]` (Q4).

## Consequences

Positive: same recipe under two tunes becomes expressible and
testable (S-26 acceptance); placement intent survives restart;
Route semantics match implemented behaviour; refusal-at-wrong-layer
replaces convention. Negative/costs: 3-repo schema break (tunes in
recipes repo, core structs, gateway resolution) — effort L per #9;
one-release `legacy_recipe_ids_json` wart; migration-number race
with S-37 (Q3). Deviation recorded: Hal0/synthesis sources named in
#77 were absent on the authoring host, so Hal0 evidence is cited
from issue texts, not re-verified — Depth-0 should re-check the
ownership claims against Hal0 before accepting.

## Open questions (for Depth-0 / user)

1. Accept `Assignment`/`Tune` nouns, or rename (glossary §4 is a proposal)?
2. Q4: single binding now, or keep `recipe_ids` list with defined
   fallback semantics? (Recommendation: single; this closes S-34.)
3. Q3: reserve migration `0004` for assignments ahead of S-37, or
   take next-free at implementation time?
4. Q2: is `memory.context_assumption` correctly staying as footprint
   provenance, or should a tune be able to override the assumption?
5. Q6: may `Tune.engine` be absent (any-engine tunes), and who owns
   engine-specific tune validation — core or the recipes validator?
6. Q7: is a `strixd.recipe.v2` bump acceptable in Phase 2, or must
   `strixd.recipe.v1` fields stay forever-read?
7. Does `Assignment.pinned` duplicate `Slot.pinned` semantics
   (boot should re-pin), or is eviction protection purely per-live-slot?
8. Hal0 re-verification: confirm the facts/tune/placement refusal
   claims in the missing synthesis before acceptance (see Context).

## Proposed GLOSSARY.md diff (proposal only — `GLOSSARY.md` unchanged by this spike)

```diff
 **Recipe**:
-A declarative model definition that binds model weights (and optional overlays, drafters, vision encoders, or NVMe engrams) to an **Engine**, expected unified-RAM footprint, and launch flags.
+A declarative model definition that binds model weights (and optional overlays, drafters, vision encoders, or NVMe engrams) to an **Engine** and its expected unified-RAM footprint. A **Recipe** states file-facts only; how it runs is a **Tune**.
 _Avoid_: Pack, profile, model config
+
+**Tune**:
+A reusable set of run parameters for a **Recipe** — context length, extra launch flags, and readiness policy — bound to a **Recipe** by an **Assignment** rather than stored in the **Recipe** file.
+_Avoid_: Profile, launch config
+
+**Assignment**:
+A persistent binding of one **Recipe** to one **Tune**, optionally named by a **Route** alias. An **Assignment** is placement intent; a **Slot** is the live process an **Assignment** may produce.
+_Avoid_: Deployment, instance, placement config
```

(And, if Q4 is accepted, `Route`'s definition changes "one or more
**Recipes**" → "one **Assignment**" in the same synchronized edit.)
