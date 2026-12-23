# Route resolution: exactly one Assignment, no fallback

Status: Accepted (2026-12-23, owner decision recorded in the
Phase 0 hygiene pass of the Hal0-program remediation)
Amends: ADR-0005
Supersedes: —

> Decision record for S-34 (issue #58). The behavior this ADR
> records was already shipped by S-25 (persistent `Assignment`,
> ADR-0005 Q3); this ADR pins the *intent* of the legacy
> `recipe_ids[1..]` tail so it is not re-litigated as an
> undocumented fallback. The per-request decision log line
> remains the code follow-up in #58 (Phase 2).

## Context

The pre-S-25 wire shape bound a **Route** alias to a *list*,
`recipe_ids`. A list reads as an ordered preference order —
try the first Recipe, fall back to the second on failure —
but resolution only ever read `.first()` (recorded in
ADR-0005's context and in the `Route` doc comment,
`crates/strixd-core/src/lib.rs`), so the tail implied a
fallback that never happened.

S-25 replaced the list with one persistent `Assignment` per
Route (`assignment_name`; many Routes may name one
Assignment, ADR-0005 Q3): `recipe_ids[0]` became the
auto-created Assignment's Recipe at the boot backfill
(`crates/strixd-gateway/src/lib.rs`, `backfill_assignments`),
and `recipe_ids[1..]` is preserved one release in
`legacy_recipe_ids_json`, ignored by resolution and dropped
at the next break (`crates/strixd-core/src/lib.rs`, `Route`
and `RouteLegacy`). The canonical terms already say this:
"a Route alias resolves through exactly one Assignment"
(`GLOSSARY.md`, **Route**).

Hal0's evidence for S-34 is a fixed resolution order with
one structured line per decision — and a pinned target that
never falls back. The synthesis verdict for S-34 was
"Adopt explicitness / Reject heuristics": decide the
semantics, write them down, and do not import ranked
selection heuristics nobody asked for.

## Decision

1. **First-wins, single Assignment.** A Route alias resolves
   through exactly one `Assignment`. There is no ordered
   fallback across Recipes or Assignments: if the bound
   Assignment's Slot cannot load or serve, the failure
   surfaces instead of silently loading a second Recipe —
   crash-loop breaker refusals carry `Retry-After` (S-03);
   other load failures (e.g. a missing Recipe) and upstream
   serve errors use their existing generic 503/pass-through
   paths without it. This also guarantees first-Recipe
   success never triggers a second load, and a both-failed
   scenario can never become a spawn storm.

   Qualification (shipped behavior): model-name resolution
   is *assignment-first* — `resolve_assignment_name` checks
   the Assignment map before the Route map, so a model
   string equal to an Assignment name resolves to that
   Assignment even if a Route alias of the same string binds
   elsewhere (alias uniqueness is checked only against
   Routes, so such a collision is reachable). Binding-based
   resolution is the guarantee for non-colliding aliases;
   the collision case is the documented exception, not a
   fallback path.
2. **Explicit repointing instead of implicit failover.** An
   operator who wants a different Recipe/Tune behind an
   alias must change the binding deliberately; failover is
   an operator act, not a request-time heuristic. Note: no
   supported Route/Assignment update operation exists today
   (the Routes API is create-only — a duplicate alias 409s —
   and S-28 changesets write `StrixdConfig`, not
   Routes/Assignments), so repointing is future work needing
   its own endpoint. Until then, recovery from a failing
   Recipe/Tune means fixing the *resolved* Assignment's
   Recipe/Tune — under assignment-first resolution that is
   not necessarily the Route-bound one when names collide
   (Decision 1 qualification) — or correcting persisted
   state out-of-band, never expecting request-time fallback.
3. **Legacy tail stays inert.** `legacy_recipe_ids_json`
   (`recipe_ids[1..]`) is preserved for one release for
   downgrade/inspection and is ignored by resolution; it is
   dropped at the next wire break. It must never be
   reinterpreted as a preference list.
4. **No ranked selection, no lane-pin header.** Ranked
   selection (Running > Pending > unknown > Failed
   tombstone) and any lane-pin request header are rejected
   until a named caller exists. If that changes, it needs
   its own ADR amending this one.
5. **One decision log line per request (follow-up).**
   Inference dispatch emits exactly one structured log line
   `{alias, recipe, slot, reason}` per request so the
   resolution above is observable. This is the remaining
   code acceptance in #58; the semantics it logs are the
   ones decided here.

## Consequences

- Positive: request-time behavior is deterministic and
  explainable from the Route→Assignment binding alone; no
  repeated-eviction risk from fallback policies (the
  scheduler's budget preflight stays atomic and single-shot
  per S-19); the crash-loop breaker remains the only
  retry-shaping mechanism, in one place.
- Negative: a bound Recipe that starts OOM-looping fails
  requests until an operator repoints or fixes it — there
  is no automatic second chance. That is the explicitness
  trade S-34 chose; the breaker surface (`Retry-After` on
  crash-loop refusals) makes it loud rather than silent.
- Follow-ups: #58 code acceptance (decision log line +
  shape-asserting test); drop `legacy_recipe_ids_json` at
  the next wire break (already noted on the field).
