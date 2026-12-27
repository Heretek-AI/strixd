# Layering, Ratchets, and File-Size Policy

This living contract records crate dependency direction and bounded
exemptions. It is reviewed with
[STATUS.md](STATUS.md) and enforced by `scripts/check-drift.py`,
`scripts/ratchet-audit.py`, and `scripts/check-notices.py`.

## Crate layers (dependencies point down only)

| Layer | Crate | May depend on workspace crates |
| --- | --- | --- |
| Domain and schemas | `crates/strixd-core` | none |
| Persistence | `crates/strixd-store` | none (store stays independent of core DTOs) |
| Host telemetry | `crates/strixd-sysfs` | none |
| Runtime supervision | `crates/strixd-runtime` | `strixd-core`, `strixd-store` |
| Gateway and API | `crates/strixd-gateway` | `strixd-core`, `strixd-store`, `strixd-runtime`, `strixd-sysfs` |
| CLI composition | `crates/strixd-cli` | all workspace crates |

Rules:

1. Domain and persistence crates never import gateway/CLI/runtime modules.
2. Engine process spawning stays in `crates/strixd-runtime` (the
   supervisor owns process lifetime); the CLI keeps only its explicit
   launch/verification paths recorded in
   [ratchet-policy.json](../scripts/ratchet-policy.json).
3. Adding a workspace dependency edge or a new crate requires updating
   this table and the [ADR index](adr/README.md) when it changes an
   architectural decision.
4. Shared repo contracts (glossary hash, Engine set, schema pins, ADR
   citations) remain owned by `scripts/check-drift.py`; this document
   does not duplicate those checks.

## Ratchet caps and expiring exemptions

`scripts/ratchet-audit.py` performs a read-only scan using
[ratchet-policy.json](../scripts/ratchet-policy.json). It fails CI when
a count exceeds its cap, a violation is uncovered, an exemption is
expired, or an exemption path no longer exists.

| Rule | Cap | Exemption policy |
| --- | ---: | --- |
| `large_source_files` (Rust files over 1500 lines) | 10 | Existing oversized modules are listed in the policy with an owner, reason, and expiry of 2027-06-30; split when touched. |
| `strixd_env_names` (unique `STRIXD_*` names in crates) | 12 | New behavioral environment names need policy review instead of silent growth; raised from 9 for the three documented MB-04 opt-in toggles (`STRIXD_LOOP_GUARD`, `STRIXD_PREFLIGHT`, `STRIXD_SAMPLING_PRESETS`). |
| `process_command_spawn_sites` (non-test crate source) | 5 | `crates/strixd-cli/src/main.rs` (max 2) and `crates/strixd-runtime/src/supervisor.rs` (max 3). |

Run the audit locally:

```bash
python3 scripts/ratchet-audit.py --check --format summary
python3 scripts/ratchet-audit.py --format json --today 2026-12-27
```

Exemption conventions:

- Every exemption carries `path`, `reason`, `owner`, and `expires`
  (`YYYY-MM-DD`); optional `max` limits per-file counts.
- Expired exemptions fail closed; renew deliberately with a new reason
  and revisit plan, or remove the violation.
- Never raise a cap just to pass a PR without recording the decision and
  revisit trigger in this document or [STATUS.md](STATUS.md).

## File-size guideline (1500 lines)

New or split owned files target <= 1500 lines. The ten pre-existing Rust
modules above the guideline are frozen as exempt baselines in the policy;
splitting them is opportunistic when touched, not a standalone rewrite.
Generated schema/lineup fixtures outside `crates/*/src` are outside the scan.
Test code inside `crates/*/src` still counts toward `large_source_files` and
`strixd_env_names`; only the `process_command_spawn_sites` scan skips
`#[cfg(test)]` items.
