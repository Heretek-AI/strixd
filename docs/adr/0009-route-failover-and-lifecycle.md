# Route resolution: ordered failover chain and Route lifecycle

Status: Accepted (2026-12-28, remediation cycle decision for issue #281)
Amends: ADR-0005
Supersedes: ADR-0006

## Context

ADR-0006 made Route resolution first-wins over exactly one Assignment
and left the legacy `recipe_ids[1..]` tail inert. The audit finding for
#281 showed the consequences: a Route created with multiple
`recipe_ids` was accepted `201` while only `recipe_ids[0]` ever
dispatched, and a failing primary Recipe (missing engine, load failure,
crash-loop refusal) returned `503 backend_unavailable` even when the
operator had listed a second Recipe. The Routes API was also
create-only (`PUT`/`PATCH`/`DELETE` answered `405`), so an operator could
not repoint or delete an alias without out-of-band database edits.

The product requirement is real alias failover plus a complete Route
lifecycle. The crash-loop breaker (`Retry-After` on crash-loop
refusals) and client-validation error taxonomy remain unchanged, as
does the rule that client 4xx validation errors are never retried.

## Decision

1. **Ordered multi-recipe Route chain.** A Route resolves through an
   ordered chain of persistent Assignments: the primary
   `assignment_name` first, then `fallback_assignment_names` in
   configured order. A `POST /api/v1/routes` (and `PUT`/`PATCH`) with
   `recipe_ids: [r1, r2, ...]` creates one implicit owned Assignment per
   Recipe (`alias` for the primary, `alias#2`, `alias#3`, ... for
   fallbacks) and records the ordered chain on the Route. A single-recipe
   Route keeps first-wins semantics (one assignment, no fallback
   attempt). Explicit `assignment_name` Routes bind one existing
   Assignment and own nothing.
2. **Failover on backend unavailability/load failure only.** Each
   inference request attempts the chain sequentially, moving to the next
   Assignment only when the prior attempt fails with a backend/load-class
   error (`GatewayError::Backend`, `CrashLooping`, `SlotNotReady`). The
   first successful load wins and no earlier Recipe is retried after
   success. A single failing Recipe with no fallback surfaces the same
   failure as before. Client 4xx validation errors (preflight/request
   validation or an upstream Engine 4xx) never trigger failover;
   quarantined-assignment configuration refusals (`409`) likewise stop
   resolution instead of being masked by a fallback. Failover happens
   at resolution/load time, not as an automatic retry of a request that
   already reached upstream serving.
3. **Bounded chains, duplicate/cycle refusal.** A Route chain is capped
   at `MAX_ROUTE_CHAIN_LEN` (10) assignments; duplicate Recipe ids or
   duplicate Assignment names (self/cycle shape) are rejected `400`
   naming `recipe_ids`/the chain. Every chain attempt is sequential and
   gated by the existing per-Slot crash-loop breaker, so a failing
   primary is throttled rather than respawned in a storm.
4. **Route lifecycle API and CLI.** `PUT /api/v1/routes/{alias}`
   replaces a Route's chain or explicit Assignment binding,
   `PATCH /api/v1/routes/{alias}` partially updates it (rejecting
   ambiguous `assignment_name` + `recipe_ids`), and
   `DELETE /api/v1/routes/{alias}` removes the Route and cleans up its
   owned Assignments (and unloads their Slots). Missing Routes answer
   `404`; body-alias mismatches, invalid/duplicate/overlong chains, and
   missing/ambiguous bindings answer `400`; deleting a Route whose owned
   Assignment is still referenced by another Route answers `409`; a
   conflicting foreign Assignment name on update answers `409`. The CLI
   adds matching `strixd routes update` and `strixd routes delete`
   subcommands. `strixd routes list/create` keep their existing shape.
5. **Persistence and compatibility.** Migration `0011` adds
   `routes.fallback_assignment_names_json` and
   `routes.owns_assignments`. Boot backfill upgrades persisted legacy
   `recipe_ids[1..]` / `legacy_recipe_ids_json` tails into real ordered
   fallback Assignments. `legacy_recipe_ids_json` remains a deprecated
   one-release compatibility mirror; it is no longer the failover
   source of truth. Single-recipe Route API responses keep their
   existing `{alias, assignment_name, recipe_id?, ...}` shape; multi
   chains add the ordered `recipe_ids` array.
6. **Per-attempt decision logging.** Each inference attempt emits a
   structured `route decision` line (`alias`, `recipe`, `slot`,
   `reason`) with the concrete chain Assignment, recording
   `fallback: <cause>` on a failed attempt that will try the next
   Assignment and the resolved/fallback outcome on the winning attempt.
   This amends ADR-0006 Decision 5 (one line per request) to one line
   per attempt; no ranked selection or lane-pin header is introduced.
7. **ADR-0005 ownership preserved.** Each Assignment still binds one
   Recipe to one Tune; failover is an ordered chain of such bindings
   owned by the Route when implicitly created from `recipe_ids`. The
   glossary's "one Assignment" statement describes the primary binding;
   the ordered fallback chain is the explicit failover semantics
   recorded here.

## Consequences

- Positive: a broken/evicted/absent primary Recipe no longer fails an
  alias that lists a healthy alternate; operators can repoint or delete
  aliases through the API/CLI with deterministic `400`/`404`/`409`
  outcomes and automatic cleanup of route-owned Assignments; chain
  depth and duplicate/cycle misuse are refused before registration.
- Negative / limits: a request that succeeds in loading a Recipe but
  then receives an application-level upstream 4xx/5xx is still
  pass-through (no mid-request replay/respawn); failover can trigger an
  alternate Slot load, bounded by chain length and the crash-loop
  breaker. Legacy rows without a chain or with a broken tail stay
  resolvable as before until their detected backfill succeeds.
- Follow-ups: README/operator docs can surface multi-recipe failover
  usage and the `400`/`404`/`409` lifecycle contract; the deprecated
  `legacy_recipe_ids_json` mirror remains scheduled for removal at the
  next wire break.
