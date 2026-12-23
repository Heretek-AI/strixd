# Budgeted multi-slot LRU lifecycle and split NVMe tier store

Status: Accepted
Amends: —
Supersedes: —

`strixd` manages active **Slots** against an auto-detected Strix Halo **Memory Budget** (with pin-able slots and automatic LRU eviction of idle slots when loading a larger **Recipe**), backed by a split **Tier Store** (`model_dir` for general weights and `nvme_tier_dir` for `O_DIRECT` NVMe Engram tables and KV offload pools). Strix Halo systems combine large unified LPDDR5X RAM (64–128 GB) with high-throughput NVMe streaming (`libosmos`, `project-maya`, `crucible-strix-halo`), so neither exclusive single-slot locking nor a flat model cache handles concurrent helper + frontier MoE workloads safely without OOM kills or I/O bottlenecks.

## Considered Options

- **Single active Slot (exclusive lock)**: Simple, but prevents keeping a lightweight embedding or helper model resident alongside a main coding model.
- **Manual-only Slots (503 on overflow)**: Predictable, but breaks transparent `/v1/*` multi-model routing for coding agents.
- **Single flat model directory**: Simpler configuration, but risks placing 40–200 GB `O_DIRECT` Engram tables on slower secondary storage or NAS mounts.

## Consequences

- `strixd` reads AMD `sysfs`/DRM memory counters (`mem_info_vram_used`, `mem_info_gtt_used`) directly in Rust to reconcile estimated vs. live **Slot** footprints.
- The built-in downloader verifies SHA-256 checksums and routes weight shards vs. Engram/KV tier files to their respective **Tier Store** roots.
