# Tune edits live beside the shipped values

Status: Accepted (2026-12-25, W2-07 #164; owner answers from the
Wave 2 plan adopted Hal0 ADR-0071 semantics for strixd)
Amends: ADR-0005
Supersedes: —

> Decision record for the operator-editable Tune store (W2-07).
> Hal0 evidence: `Hal0ai/hal0@next/2.0` ADR-0071 ("built-in
> profiles are edited in place, beside the shipped values",
> PROPOSED 2026-12-08; operator approved the behaviour in
> prototype v8). Strixd adapts the semantics to its SQLite
> store and the S-63 quarantine discipline; the Hal0 TOML
> mechanics do not import.

## Context

ADR-0005 made the shipped catalog `Tune` the owner of "how it
runs" (`strixd.tune.v1`), bound to a `Recipe` by an `Assignment`.
Catalog tunes are read-only files: an operator who wants a
different `context_length` or launch flags for a shipped Tune
had nowhere stamped to put the edit — only two escape hatches
existed, both wrong:

- duplicate the Tune under a new id and rebind the
  `Assignment` (forks the name the operator sees everywhere);
- sparse per-`Assignment` overrides (S-27) — right for
  per-binding tweaks, wrong for "fix this Tune for every
  binding" edits, and invisible in the Tune's own row.

This is exactly Hal0's pre-ADR-0071 problem: built-ins come
from code and win over a same-named entry on disk, so an edit
had nowhere to live except a renamed copy.

## Decision

**Shipped catalog Tune = built-in default; an operator edit
lives in SQLite beside it, under the Tune's own id**
(migration `0009_tunes.sql`, ADR-0005 numbering rule: the
tunes table takes the next free number after `0008`).

- One `tunes` row per Tune id: `id`, `tune_json`, `seed_stamp`,
  `edited`, `created_at`, `updated_at`. While `edited = 0` the
  row mirrors the current shipped values and stamp. While
  `edited = 1` it holds the operator's values plus the stamp
  captured at edit time.
- `seed_stamp` = SHA-256 hex over the canonical JSON of the
  shipped `Tune` (strixd-core `Tune::seed_stamp()`, shared
  canonicalization with the lineup checksum). Stamps are
  computed by strixd-core; the store treats them as opaque.
- **Seeding:** on catalog load, every shipped Tune is
  seeded/upserted when absent, refreshed when unedited, and
  left untouched when edited. Edited rows therefore survive
  catalog upgrades byte-for-byte.
- **Load reconciliation** (`load_tunes_from_store`, gateway):
  - unedited rows refresh to current shipped values/stamp
    (best-effort upsert);
  - an edited row is an active edit only when it has a
    non-empty stamp, parses as a valid `Tune`, its embedded id
    matches the row id, and its values differ from the current
    shipped tuple;
  - stamp mismatch against the *current* shipped stamp ⇒
    `default_updated` (the edit still wins; the row reports a
    newer default is waiting);
  - edit-back to the shipped tuple drops the edit
    (`edited = 0`, fresh stamp) — the row returns to mirroring
    shipped values;
  - stamp-less, corrupt, or id-contradicting rows are
    **quarantined** with a reason (S-63 discipline): shipped
    values stay active, the row is preserved, never deleted;
  - edited rows whose id left the catalog stay dormant
    (`orphaned`) and never resolve.
- **Provenance:** keys resolved from an applied edit report
  `seeded-edit` (`TuneSource::SeededEdit`); sparse
  `Assignment` overrides still win per-key afterwards.
  Effective-tune resolution is the single seam — preview ==
  launch (ADR-0005 Q5) is preserved because the edited values
  replace the catalog values inside the same `TuneResolver`.
- **Refused mutations** (API lands in W2-08): deleting or
  renaming a built-in Tune is refused; `restore` removes the
  edit and re-stamps to the current shipped tuple.
- **Downgrade safety:** the table is additive. A pre-0009
  binary refuses a v9 database by schema version (S-42
  upgrade floor) and never rewrites it, so edits survive a
  downgrade untouched and re-apply on the next upgrade. No
  migration of operator data is needed in either direction.

## Consequences

- Operators edit shipped Tunes in place, see `edited` /
  `default_updated`, and restore in one step — unlocking
  S-62 (#78) edit stamps via W2-08/W2-09.
- Two sources of Tune truth now exist (catalog files vs the
  store). The load reconciliation above is the only place
  they meet; everything downstream resolves through the one
  `TuneResolver`, so there is no second resolution path.
- Quarantined tune rows keep serving shipped values, which
  can surprise an operator expecting their edit — the reason
  string is surfaced by the API (W2-08) and boot logging.
- Schema version moves 8 → 9; the release-policy floor moves
  in lockstep (`scripts/release-policy.py` `SCHEMA_FLOOR`).

## Follow-ups

- W2-08 (#165): `GET`/`PUT`/`POST restore` API + CLI, locked
  writes (S-28), audit rows (S-12), save-time screening
  (S-07) on edits.
- W2-09 (#78): editing UI with `edited` / `default_updated`
  stamps and restore.
