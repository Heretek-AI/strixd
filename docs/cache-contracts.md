# Prompt-cache capability, retention and disk-manifest contracts

Status: contracts + validators implemented (MB-08). Adapted from MBufo
`src/cache/{types,identity,retention,disk,streaming}.hpp`,
`src/cache/disk.cpp`, `docs/cache-redesign/cards/07-retention-policy.md` and
`11-publication-and-crash-safety.md` at commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b3` (MIT; see
[`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md) and
[`licenses/MBufo-MIT.txt`](../licenses/MBufo-MIT.txt)).

strixd does not own an Engine KV cache. The gateway forwards requests
byte-exactly and each Engine owns its continuation cache. These contracts make
runner cache claims explicit and testable: types/validators live in
`strixd_core::cache_contracts`, and `RunnerSupports.prompt_cache` in
`runners.json` advertises what a Runner actually supports.

## Component identity and capability schema

| Type | Meaning |
| --- | --- |
| `CacheMode` | `ram` / `disk` tier advertised by a Runner |
| `CacheComponentKind` | `append_rows` (attention K/V-like append rows) or `private_state` (recurrent/GDN/indexer/position/sampling state copied at an exact boundary) |
| `CacheComponentDescriptor` | `id`, `layout_version`, `kind`, `row_bytes`, `rows_per_chunk`, `state_bytes` |
| `CacheComponentPosition` | per-component `valid_rows` logical boundary (append components count their own rows, not prompt tokens) |
| `CacheCapabilities` | explicit `continuation`, `persistent_encoding`, `shared_restore` booleans |
| `PromptCacheCapabilities` | `modes`, `identity_scoped`, `capabilities`, optional `components` |

Contract rules:

- **Compatibility identity** is opaque bytes supplied by the Runner and must
  cover weights, tokenizer/chat template, state ABI/precision, context policy,
  and all model/speculative configuration that changes restored semantics.
  Display names never participate in the persistent compatibility key.
- **Input identity** separates non-token inputs (images/audio) at boundaries:
  reuse must match both token prefix and supplemental input identity through
  the boundary.
- **Exact coherent boundaries**: a checkpoint is restorable only at an exact
  saved boundary; a hybrid-recurrent model cannot truncate a checkpoint to an
  arbitrary earlier position. Whole-checkpoint snapshots may only be reused
  as an exact prefix. Component caches must declare each component's position,
  row geometry and private state before advertising `shared_restore`.
- **Persistence identity** includes every field above; a mismatch is a miss,
  never a best-effort restore.
- `cache_contracts` validates descriptors: append components require
  `row_bytes > 0`, `rows_per_chunk > 0`, `state_bytes == 0`; private-state
  components require `state_bytes > 0` and zero row/rows-per-chunk fields;
  component IDs are unique.

### `supports.prompt_cache` in `runners.json`

```json
{
  "draft_kinds": [],
  "prompt_cache": {
    "modes": ["ram", "disk"],
    "identity_scoped": true,
    "capabilities": {
      "continuation": true,
      "persistent_encoding": true,
      "shared_restore": false
    },
    "components": [
      {
        "id": 1,
        "layout_version": 1,
        "kind": "append_rows",
        "row_bytes": 16,
        "rows_per_chunk": 2048,
        "state_bytes": 0
      }
    ]
  }
}
```

Validation (`RunnerSupports::validate`): declaring `prompt_cache` requires at
least one mode, rejects duplicate modes, requires `identity_scoped: true` when
`disk` is advertised, and validates component descriptors. The field is
optional and omitted on the wire when absent, so pre-MB-08 runners stay
byte-compatible. A publication gate should require live evidence for every
advertised mode before releasing a Runner that claims it.

## Engine flags verified for cache (gufo 0.45.0)

The MBufo audit verifier and an MB-08 live check on LXC 156
(`/opt/strixd/runners/gufo/bin/gufo`, `gufo version 0.45.0`) of
`gufo serve llm --help` verified these flags:

- `--cache-ram-bytes <N|off>` — retained RAM-cache budget (default `0` = auto:
  half of free RAM, at most 32 GiB; explicit values may use free RAM minus
  4 GiB).
- `--cache-ram-reserve-bytes <N>` — RAM left to the OS/other processes
  (default `4294967296` = 4 GiB).
- `--cache-disk <DIR>` — opt-in restart-safe continuation cache directory
  (Flash-Next: owned by one process).
- `--cache-disk-bytes <N>` — retained disk-cache budget (default 8 GiB).
- `--cache-disk-staging-bytes <N>` — Flash-Next pinned transfer buffer
  (default `0` = 8 MiB); other models default `0` = auto, at most the disk
  budget and 1/8 available RAM.
- `--cache-disk-max-age <DURATION>` — retire an unused disk checkpoint after
  `N`s/`m`/`h`/`d` (default no limit).
- `--cache-events` — serve the experimental `GET /cache` listing and
  `GET /cache/events` stream of retained checkpoints.

Staging is configurable, not a universal constant: MBufo pinned
`kDefaultDiskStagingBytes = 1 MiB` while gufo's Flash-Next help default is
8 MiB (and other models use an auto cap). The invariant is bounded staging that
is **at least the largest component `row_bytes`** so a restore can always make
progress without buffering a whole checkpoint. Operators configuring a Runner
must pick the staging size from the Runner's own help/schema, never from another
engine's default.

No cache flags are invented or wired for `libosmos`, `project-maya`,
`crucible-strix-halo`, or `llama.cpp` in this change; those runners must stay
without `prompt_cache` claims until a live `--help` + behavioral check proves
support. `extra_args` remains the escape hatch, but unverified cache flags are
not advertised capability.

## Retention and eviction policy

Contract reference: `strixd_core::cache_contracts` (`CacheRetentionPurpose`,
`CacheRetentionAction`, `CacheRetentionReason`, `CacheRetentionEvent`) and the
constants `CACHE_RETENTION_RECORD_LIMIT = 128`.

- **Record limit**: at most 128 retained checkpoint records; the byte budget
  is independent and never exceeded by the record limit.
- **Capture roles**: retry, history, continuation, branch point (distinct from
  provenance prompt/generated/grid/learned). Capture candidates may include
  stable/prompt boundaries, up to four 2,048-token grid points, and learned
  divergence points at least 512 tokens better than existing reuse; grid
  points within 128 tokens of prompt end are skipped.
- **Ranks**: retry 0, history 1, covered continuation 2, branch point or last
  copy 3; LRU within a rank.
- **Byte pressure order**: retry copies first; cheap checkpoints whose private
  state exceeds 8× the rows they restore; conversations not reused within one
  RAM-budget turnover, least recently used first; then reused conversations.
  A conversation's recency includes its retained descendants; forks/ancestors
  that two continuations extended outlive those leaves. An unreused
  conversation gives up covered near-duplicates, then leaves, then shallowest
  history boundaries shared by other prompts.
- **Admission**: charge unique new bytes (shared complete chunks contribute
  zero); preflight an impossible payload and refuse before evicting; retry a
  bounded eviction at the same execution boundary only on resource exhaustion.
- **Events**: every admission, refusal, removal and touch emits a typed event
  with `sequence`, `action`, `reason`, `checkpoint_id`, `boundary`, `purpose`,
  `rank`, `last_used`, `unique_bytes_freed`, `retained_records`,
  `ledger_bytes`, `retained_payload_bytes`. Events carry **no prompt tokens or
  model content**. A removal with external pins or shared chunks may free zero
  unique bytes; log actual ledger deltas, not logical policy bytes.

Observability mapping in strixd status/metrics is conditional on an Engine
exposing stats. gufo's experimental `GET /cache`/`/cache/events` (with
`--cache-events`) exists; do not invent a metrics API or status fields for
engines that do not expose one.

## Disk cache manifest and publish invariants

Reference implementation and validator:
`strixd_core::cache_contracts::{CacheManifest, encode_cache_manifest,
decode_cache_manifest, publish_cache_manifest, cache_checksum64}`.

- **Manifest**: schema `strixd.cache-manifest.v1`, non-zero checkpoint/lineage
  IDs, 64-hex compatibility SHA-256, bounded input identity (≤ 65,536 bytes),
  exact token prefix (≤ 2,097,152 tokens), non-empty components (≤ 256) sorted
  by strictly increasing ID, payload references (`32` lowercase hex file ID,
  positive bytes, `CRC-64/ECMA-182`) matching append-row chunk/tail geometry or
  private-state size and token boundary; bounded total references (≤ 65,536)
  and total encoded size (≤ 16 MiB). Duplicate/unknown/reused file references
  are rejected. MBufo's binary manifest uses the same limits and a CRC-64
  trailer; the strixd reference envelope is JSON payload + trailing SHA-256
  over the preceding payload bytes, validated before any allocation/parse.
- **Checksum**: decode rejects truncated, oversized, checksum-mismatched or
  geometrically invalid manifests. Payload checksums are verified during
  restore before state is executable; corruption invalidates and quarantines
  reverse dependents.
- **Publish order**: write payloads to a temp namespace; verify checksums and
  `fsync` each file; `fsync` payload directories; write + `fsync` the manifest;
  publish the manifest atomically **without replacing** an existing destination
  (`renameat2(RENAME_NOREPLACE)` in MBufo; the reference helper uses an
  exclusive temp write, `fsync`, atomic `hard_link` no-replace, and directory
  `fsync`); then remove the temp file and `fsync` again. Never publish a
  partial file or overwrite a destination.
- **Single writer**: one exclusive directory lock/owner per cache store in the
  initial version; multi-process sharing is out of scope. Two servers on the
  same Qwen/MBufo cache directory must fail at startup with a clear error.
- **Pins and quarantine**: pin files referenced by active readers/writers so
  eviction cannot delete them; quarantine reverse dependencies immediately on
  corruption without waiting on I/O locks; retire quarantined manifests only
  at an idle/recovery boundary after pins settle; reclaim orphans only after
  full manifest discovery and never touch unknown files/symlinks/hard links.
- **Staging**: fixed/bounded per-transfer staging buffer ≥ max row bytes;
  stream rows/chunks rather than buffering a whole checkpoint; model idle
  checks between pieces so writes do not stall inference indefinitely.

### Runner failure-injection checklist

- [ ] Kill publisher between every step (temp write, fsync, manifest publish,
      dir fsync, retirement) → restart exposes only complete manifests; no
      manifest references a missing file; orphans reclaimed in background.
- [ ] Corrupt or truncate a manifest / chunk / private file → rejected,
      reverse dependents quarantined, restore falls back safely.
- [ ] Existing destination manifest → publication refused; original untouched;
      no temp files left behind.
- [ ] Staging smaller than max `row_bytes` → refused/rejected, not a restore
      that can never finish.
- [ ] Reader/writer pin active during eviction/retirement → referenced files
      remain until pins settle.
- [ ] Disk full / short write → publication fails cleanly, bytes/accounting
      reconciled by recovery, no over-budget credit from undurable deletion.
