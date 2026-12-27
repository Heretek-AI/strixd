# Strix Halo unified-memory host guard and gfx1151 remap TLB hazard

Status: implemented (MB-08). Adapted from MBufo `src/mem/ledger.{hpp,cpp}` and
`src/mem/remap_barrier.hpp` at commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b3` (MIT; see
[`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md) and
[`licenses/MBufo-MIT.txt`](../licenses/MBufo-MIT.txt)).

## Why `MemAvailable` is not enough on UMA

On Strix Halo, host RAM and GPU access share one physical pool. `MemAvailable`
counts reclaimable page cache and `CmaFree` pages that GPU allocations cannot
use, so a host can report a large `MemAvailable` while having only a few GiB
actually free. MBufo's host guard records the observed consequence: 2,335
compaction stalls and 4.6 s of GPU queue evictions with `MemAvailable` at
20 GB but only 2–4 GB free.

strixd therefore sizes load admission from:

- **`MemFree - CmaFree`** from `/proc/meminfo` (a missing `CmaFree` counts as
  zero; a missing/unparseable `MemFree` is unknown), and
- **free `/proc/buddyinfo` blocks of order ≥ 9** over all zones: 2 MiB blocks
  with 4 KiB base pages, summed as bytes.

Unknown counters are never treated as zero and never refuse a load. A known
counter below its floor refuses admission; `strixd doctor` reports the same
reading as a `Warn` (never `Fail` on transient memory pressure).

## Thresholds and configuration

Defaults match the MBufo contract:

| Setting | Default | Meaning |
| --- | ---: | --- |
| `host_guard.reserve_bytes` | 4 GiB | Host RAM left free above the loading `Slot`'s request |
| `host_guard.buddy_margin_bytes` | 512 MiB (256 × 2 MiB blocks) | Contiguous order-9 margin beyond the request |

Configure in `config.toml` (restart-required settings; validated through the
same config changeset surface):

```toml
[host_guard]
reserve_bytes = 4294967296
buddy_margin_bytes = 536870912
```

For a prospective load of `request_bytes` the pure guard in
`strixd_core::host_guard` requires:

- `gpu_usable_free_bytes >= reserve_bytes + request_bytes`, and
- `order9_free_bytes >= buddy_margin_bytes + request_bytes`.

`request_bytes` is the `Slot`'s estimated footprint (`reserved_need`, including
replacement floor and admission headroom), not live RSS. Both checks mirror
MBufo's `CanCreatePagesWithoutReclaim`; without `/proc/buddyinfo` the free-pages
check still applies, and with neither counter known the guard is inert.

## Integration points

- **`strixd-sysfs`**: `HostMemory` carries `mem_free_bytes`,
  `mem_available_bytes`, `cma_free_bytes`, `order9_free_bytes`; helpers
  `gpu_usable_free_bytes()` and `mem_available_minus_cma_bytes()` expose the
  arithmetic. Parsing lives in `strixd-sysfs::guard` with fixture tests.
- **Doctor**: `host_memory_guard` (frozen id, immediately after `host_memory`)
  reports `Pass` with measured bytes, `Warn` with High confidence on a measured
  shortfall, or `Warn` with Medium confidence when counters are unreadable.
  Evidence always includes the gfx1151 remap TLB hazard warning; the check
  never writes or changes host state.
- **Load admission**: the gateway installs a live `HostGuardProbe`
  (`SlotScheduler::with_host_guard_probe`) that reads `/proc/meminfo` and
  `/proc/buddyinfo` on every admission, fit and memory-status evaluation, so
  the guard tracks host memory after Slots load, unload or other processes
  change it without restarting strixd. The boot `HostMemory` snapshot
  (`with_host_guard`) remains the fallback for tests/static callers and drives
  the startup warning; the configured `[host_guard]` policy is passed to
  `with_host_guard_policy`. `plan_load` and `ensure_loaded` refuse with
  `RuntimeError::HostMemoryGuard` before any adapter build or eviction.
  `assess_recipe` returns `FitVerdict::Exceeds` with the guard reason
  (request includes admission headroom, matching the load gate).
- **`GET /api/v1/memory`**: additive fields `host_guard` (measured counters,
  thresholds, after-reserve/after-margin values, `ok`) and
  `outstanding_promised_bytes` (promised slot estimate minus live used when
  live counters are available). Existing PB-02 fields are unchanged.
- **Session accounting**: `strixd_core::accounting` adds demand-mapped
  `fit_sessions` and `StateLedger` promised-vs-mapped math;
  `GET /api/v1/recipes/{id}/fit?sessions=N` returns `session_fit`.

## gfx1151 remap TLB hazard (documented warning, not a runtime gate)

MBufo's `src/mem/remap_barrier.hpp` records a measured gfx1151/ROCm hazard for
engines that remap GPU-visible pages (`hipMemUnmap` followed by `hipMemMap`):

- The unmap/map calls return immediately, but the device keeps cached TLB
  translations for addresses it has used. Kernels and copies through that
  address continue reading/writing the **old** page with no error.
- Measured on gfx1151, ROCm 10.1, Linux 7.3.3 with the MES scheduler
  (November 2026): with 150 µs idle every address was new in 3,000 remaps; with
  no idle only 15% were new; with another thread running kernels back-to-back
  translations were still old after 200 ms. A second unmap, an access change,
  `hipDeviceSynchronize`, or freeing and re-reserving the address did not help.
- With another process keeping the GPU busy, idle time did not drop the
  translations either (gfx1151, Linux 7.0: 20 of 100 batches new after 400 µs
  idle; the other 80 still old after 500 ms). The server's workaround is a
  settle/flush barrier: drain device work and flush the process's translations
  (an allocation/free through the driver flushed 100/100 batches, quiet or
  beside another process), falling back to an idle window (~400 µs,
  `kIdleMicros`) where no flush is installed.
- A disk-write copy overlapping page replacement stalled a request by 290 ms;
  the barrier holds other device work back around unmap batches.
- Cause: before Linux commit `566ed98e48be` ("drm/amdgpu: fix TLB invalidation
  fence handling v4", 7.4-rc3), the amdgpu driver invalidated no TLB after an
  unmap on unified-memory Strix Halo.

strixd does **not** map GPU pages and does not enforce this in the gateway.
The hazard is a qualification requirement and warning for any Engine/Runner
that remaps KV or model-state pages: it must settle/flush translations before
reusing an address, and must report failed flushes instead of using stale
addresses. The doctor evidence + this dated note can be retired once a kernel
with the fix is the minimum supported host baseline.

## Runner compatibility checklist

- [ ] Confirm `MemFree - CmaFree` above the configured reserve + load estimate
      and enough order-9 contiguous blocks before creating large state pages.
- [ ] Treat unknown counters as unknown (never zero).
- [ ] If the Engine unmaps/remaps GPU-visible pages, implement a settle/flush
      barrier (or idle fallback), serialize unmap batches against device work,
      and fail closed on flush failure.
- [ ] Re-measure on current gfx1151 kernel/ROCm when the engine claims a remap
      path; record date, kernel, ROCm version and command output.

## Live calibration (LXC 156)

At MB-08 verification time `strixd doctor --json` inside LXC 156 reported
`host_memory_guard` as `warn` with High confidence:

- `MemFree-CmaFree 33057370112 bytes (MemFree 33057370112, CmaFree 0; from /proc/meminfo)`
- `order-9 free blocks 467664896 bytes (from /proc/buddyinfo)` — below the
  512 MiB (`536870912` bytes) margin
- detail: `host memory guard below floor (order-9 free blocks 467664896 < margin 536870912); load admission refuses new Slots while counters remain short; gfx1151 remap TLB hazard noted`

An earlier snapshot on the same host had ~45 GiB `MemFree` but only 390 MiB of
order-9 blocks; a later snapshot had 532 MiB (passing the margin) because host
free memory is dynamic. That is exactly why unknown/short counters are reported
honestly and admission refuses only on a measured shortfall; see `docs/NOTES.md`
for exact commands/output. This is calibration evidence, not a permanent
threshold claim.

## Tests

- `strixd-sysfs::guard` parsing fixtures: `MemFree - CmaFree` with/without
  `CmaFree`, saturation, missing/garbage counters, buddyinfo multi-zone/order
  boundaries, malformed tails.
- `strixd-sysfs` doctor fixtures: Pass, below-reserve Warn, fragmented-order9
  Warn, unknown-counter Warn Medium, remap-hazard evidence.
- `strixd-core::host_guard`: floor/request boundaries, unknown counters,
  custom policy, saturation, status serialization.
- `strixd-runtime::scheduler`: refusal below floor/fragmented/request overflow,
  unknown/custom policy, live probe recovery after host memory changes, fit
  reason; `strixd-gateway` API and probe-wiring fixture tests.
