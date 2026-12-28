# strixd — Implementation Prompt (Spoonfeeder Brief)

## 1. Mission

Build **`strixd`**, a Linux-native Rust AI inference control plane, OpenAI + Anthropic `/v1/*` API gateway, and embedded React/TypeScript WebUI for AMD Strix Halo (`gfx1151`) systems. Read this entire file before writing any code; your training data is out of date for the target engines (`libosmos`, `project-maya`, `gufo`, `crucible-strix-halo`), AMD TheRock nightly ROCm tarballs, Biome v2, Rust edition 2024, and `fallow`.

## 2. How to Work

1. Complete milestones **in strict numerical order (M1 -> M12)**, one GitHub issue and one topic branch (`feat/m<N>-<slug>`) per milestone.
2. Never start milestone `M(N+1)` until every command in `M(N)`'s **Acceptance** block passes verbatim.
3. Stage explicit repo-relative paths (`git add <file>...`), never `git add -A` or `git add .`. Sign off every commit (`git commit --signoff`). Never push directly to `main` and never bypass Lefthook (`--no-verify`, `LEFTHOOK=0`).
4. Never skip, delete, or weaken existing tests, and never add `NOSONAR`, `@ts-ignore`, `.skip(`, or `#[ignore]`.
5. Never guess CLI flags, crate APIs, or upstream engine flags. Look them up in this order: (a) local crate/package source or `.d.ts`, (b) `--help`, (c) a throwaway experiment in `<SCRATCH_DIR>`.
6. Log every discovery, API quirk, or discrepancy in `docs/NOTES.md` with the exact command and output.
7. Stop after 3 identical failures on the same error and document what was tried in `docs/NOTES.md` and the GitHub issue.
8. **Hard rules:**
   - Never commit machine-local paths (`/home/<user>/...`, `/Users/<user>/...`, `file:///...`) or secrets.
   - Never bind `0.0.0.0` without enforcing bearer API key auth on `/v1/*` and token auth on management/UI endpoints.
   - Never invoke `sudo` implicitly; `strixd doctor` is strictly read-only, and `strixd setup --apply` must print the exact commands before executing.
   - Never pass untrusted user input through `sh -c`; always spawn subprocesses with explicit argv arrays (`tokio::process::Command::new(...).args([...])`).
   - Follow [GLOSSARY.md](../GLOSSARY.md) verbatim (**Engine**, **Runner**, **Recipe**, **Slot**, **Route**, **Channel**, **Memory Budget**, **Tier Store**).

## 3. Paths and Setup

- Repository root: `<REPO_ROOT>` (`Heretek-AI/strixd`).
- Disposable scratch directory (git-ignored): `<SCRATCH_DIR>` = `<REPO_ROOT>/.scratch`.
- Topic branch naming: `git checkout -b feat/m01-core-schema` (matching the GitHub issue number).
- Verified toolchain baseline:
  - `rustc --version` -> `rustc 1.101.0` (pinned exact in `rust-toolchain.toml`; MSRV `1.94`, edition `2024`)
  - `cargo --version` -> `cargo 1.101.0`
  - `cargo deny --version` -> `cargo-deny 0.20.2`
  - `bun --version` -> `1.4.4`
  - `fallow --version` -> `fallow 3.53.0` (pinned exact devDependency in `web/package.json` / `web/bun.lock`; run via `cd web && bun run dead-code`)
  - `lefthook version` -> `2.2.4`
  - `actionlint --version` -> `1.7.12`
- Reference repositories (clone into `<SCRATCH_DIR>` when verifying engine flags):
  - `Heretek-AI/strixd-runners` (`runners.json` schema `strixd.runners.v1`)
  - `Heretek-AI/strixd-recipes` (`strixd.recipe.v1` TOML recipes)
  - `mrsirg97-rgb/libosmos`, `mw00/project-maya`, `gufo-org/gufo`, `jaedync/crucible-strix-halo`, `ggml-org/llama.cpp`

## 4. Verified Facts

### Toolchain & Linter Quirks (Verified by Running)
- `fallow` **ignores** `fallow.json`; it ONLY reads `.fallowrc.json`, `.fallowrc.jsonc`, `fallow.toml`, or `.fallow.toml`. `web/.fallowrc.json` is already configured with `{"ignoreBinaries": ["fallow"]}` and exits 0 with `✓ No issues found`.
- `cargo-deny` with `wildcards = "deny"` and `allow-wildcard-paths = true` requires `publish = false` on any workspace crate that declares internal path dependencies. Keep `publish = false` on internal crates.
- Rust `1.100.1` warns on unused `[workspace.dependencies]` and `[workspace.package]` fields. Only add a crate to root `Cargo.toml` `[workspace.dependencies]` in the milestone that actually uses it.
- Workspace clippy enables `pedantic = warn` with `-D warnings` in CI (`clippy::doc_markdown` requires backticks around `NVMe`, `ROCm`, `WebUI`, etc.).

### Upstream Engine Facts (Verified Against Live Repos)
- **`libosmos`** (`mrsirg97-rgb/libosmos`): C + HIP, zero Python at runtime; exposes OpenAI-compatible HTTP server (`osmos-api`, default `127.0.0.1:8091`); requires Strix Halo Linux TTM tuning (`options ttm pages_limit=29637704` in `/etc/modprobe.d/ttm.conf`) and `O_DIRECT` NVMe storage for Engram packs.
- **`project-maya`** (`mw00/project-maya`): C++ / CMake; exposes both OpenAI and Anthropic-compatible APIs; uses tiered VRAM + RAM + NVMe expert paging.
- **`gufo`** (`gufo-org/gufo`): C++ / Rust (CMake + Cargo); single binary for AMD Ryzen AI (Strix Halo/Point); exposes OpenAI-compatible APIs.
- **`crucible-strix-halo`** (`jaedync/crucible-strix-halo`): C++/HIP + Rust for `gfx1151`; exposes both OpenAI and Anthropic APIs; uses dynamic GPU KV pool + NVMe tiering.
- **`llama-cpp`** (`ggml-org/llama.cpp`): Baseline ROCm/Vulkan `llama-server` with OpenAI-compatible API.

### AMD Nightly ROCm Tarball Fact (Verified Against Live Index)
- `https://nightly.repo.amd.com/rocm/core/tarball/` serves HTML with an embedded JS array `const files = [{"name": "therock-dist-linux-gfx1151-10.4.0a20261221.tar.gz", "mtime": ...}, ...]`. Always exclude `-tests-` archives.

### Not Verified, Be Careful
- Exact CLI launch flags for `osmos-api`, `project-maya` server binary, `gufo` server binary, and `crucible-strix-halo` binary are **not yet verified against compiled binaries** — check each repo's `README.md` or `--help` inside `<SCRATCH_DIR>` before finalizing Milestone M5 adapters, and record the exact flags in `docs/NOTES.md`.
- Real Strix Halo `/sys/class/drm/card*/device/` paths vary by card index (`card0` vs `card1`); always discover the AMD GPU card by checking `vendor == "0x1002"` in `sysfs` (never hardcode `card0`).

## 5. Target Layout

```text
<REPO_ROOT>/
├── Cargo.toml                  # Rust workspace root (6 crates, clippy pedantic)
├── deny.toml                   # cargo-deny policy
├── GLOSSARY.md                 # Canonical domain terms
├── docs/
│   ├── adr/0001..0004.md       # Architectural Decision Records
│   ├── IMPLEMENTATION_PROMPT.md
│   └── NOTES.md                # Discovery & verification log (created in M1)
├── packaging/
│   ├── nfpm.yaml               # Reproducible .deb/.rpm manifest
│   └── strixd.service          # systemd --user unit
├── crates/
│   ├── strixd-core/            # Domain types, config.toml, runners.json & recipe.v1 schemas
│   ├── strixd-store/           # SQLite WAL (sqlx) migrations & repositories
│   ├── strixd-sysfs/           # AMD sysfs/DRM telemetry + doctor + setup --apply
│   ├── strixd-runtime/         # TierStore downloader, EngineAdapter, native/container supervisor, LRU MemoryBudget
│   ├── strixd-gateway/         # Axum /v1/* OpenAI+Anthropic gateway, auth, REST API, SSE, rust-embed UI
│   └── strixd-cli/             # `strixd` binary (clap)
└── web/                        # Bun + React 19 + Vite + Tailwind v4 + TanStack Query + Biome + fallow
```

## 6. Milestones (Small Slices — One GitHub Issue Each)

### M1 — Core Domain Schemas & Config (`strixd-core`)
- **Do:**
  - Re-run the baseline toolchain verification (`cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cd web && bun test && fallow dead-code --no-cache`) and create `docs/NOTES.md`.
  - Implement serde structs & validators in `crates/strixd-core/src/`: `RunnerManifest` (`strixd.runners.v1`), `Recipe` (`strixd.recipe.v1`), `Slot`, `Route`, `ApiKeyConfig`, `StrixdConfig::load_or_default(path)` with strict path validation.
- **Acceptance:** `cargo test -p strixd-core` passes >= 8 unit tests covering valid/invalid TOML configs, `runners.json` fixture parsing, and `strixd.recipe.v1` fixture parsing; `cargo clippy --workspace --all-targets -- -D warnings` exits 0.

### M2 — SQLite Persistence & Migrations (`strixd-store`)
- **Do:**
  - Add `sqlx` (sqlite + runtime-tokio + migrate) and `uuid` to workspace & `strixd-store`.
  - Write `crates/strixd-store/migrations/0001_init.sql` creating tables: `slots`, `downloads`, `api_keys`, `chats`, `chat_messages`, `prompts`, `benchmarks`.
  - Enable WAL mode (`PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;`) on pool init and implement typed CRUD repositories with in-memory SQLite tests (`sqlite::memory:`).
- **Acceptance:** `cargo test -p strixd-store` passes CRUD + migration round-trip tests on `sqlite::memory:`; `cargo deny check` exits 0.

### M3 — Strix Halo Sysfs Telemetry, `doctor`, and `setup --apply` (`strixd-sysfs` + `strixd-cli`)
- **Do:**
  - Implement AMD DRM card discovery (`vendor == 0x1002`) in `strixd-sysfs` reading `gpu_busy_percent`, `mem_info_vram_used`, `mem_info_vram_total`, `mem_info_gtt_used`, `mem_info_gtt_total`, `hwmon` edge/junction temp, and `pp_dpm_sclk` using injectable root path `Path` for deterministic unit tests.
  - Implement `DoctorReport` checking `/sys/module/ttm/parameters/pages_limit`, `/dev/kfd`, `/dev/dri/renderD*`, user groups (`render`, `video`), `/opt/strixd/rocm/current`, Podman/Docker availability, and `O_DIRECT` test on `nvme_tier_dir`.
  - Wire `strixd doctor [--json]` and `strixd setup [--apply]` (dry-run prints exact commands; `--apply` prompts/executes explicit `/etc/modprobe.d/strixd-ttm.conf` + APT/RPM repo setup).
- **Acceptance:** `cargo test -p strixd-sysfs` passes mock-sysfs fixture tests for telemetry + doctor checks; `cargo run -p strixd-cli -- doctor --json` prints valid JSON without panicking on non-AMD dev hosts.

### M4 — Tier Store & Resumable SHA-256 Downloader (`strixd-runtime`)
- **Do:**
  - Add `reqwest` (`rustls-tls`, `stream`, `json`) and `sha2` to `strixd-runtime`.
  - Implement `TierStoreManager` resolving `model_dir` vs `nvme_tier_dir` with strict path containment (reject `..`, symlinks, escapes).
  - Implement resumable HTTP / Hugging Face Hub downloader with HTTP `Range` support, `.part` atomic rename, SHA-256 verification, and progress channel persisted to `strixd-store` `downloads`.
- **Acceptance:** `cargo test -p strixd-runtime` passes local mock-HTTP resume + SHA-256 mismatch rejection + path-traversal rejection tests.

### M5 — Dual-Mode Runner Supervisor & Engine Adapters (`strixd-runtime`)
- **Do:**
  - Implement `RunnerRegistryClient` fetching `runners.json` (selecting `nightly` or `verified` **Channel**) and verifying artifact SHA-256.
  - Define `EngineAdapter` trait (`build_command`, `health_url`, `supports_anthropic`, `parse_metrics`) and implement adapters for `libosmos`, `project-maya`, `gufo`, `crucible-strix-halo`, and `llama-cpp` (logging exact verified flags in `docs/NOTES.md`).
  - Implement `SlotSupervisor` supporting `ExecutionMode::Native` (direct argv spawn + log ring buffer + SIGTERM/SIGKILL graceful shutdown) and `ExecutionMode::Container` (`podman`/`docker run` with `--device=/dev/kfd --device=/dev/dri`).
- **Acceptance:** `cargo test -p strixd-runtime` passes adapter command-generation tests for all 5 engines in both Native and Container modes plus a live mock-subprocess health/shutdown lifecycle test.

### M6 — Unified-RAM `MemoryBudget` & Multi-Slot LRU Scheduler (`strixd-runtime`)
- **Do:**
  - Implement `SlotScheduler` tracking active **Slots**, pinned state, last-used timestamp, and estimated vs live sysfs GTT/VRAM bytes against `MemoryBudget::allocatable_bytes()`.
  - On `ensure_loaded(recipe_id)`: return existing live slot if loaded; otherwise evict oldest unpinned idle LRU slots until budget fits, or return structured `BudgetExceeded` error if pinned slots block allocation.
- **Acceptance:** `cargo test -p strixd-runtime` passes unit tests for concurrent small slots, LRU eviction order, pinned-slot protection, and `BudgetExceeded` error reporting.

### M7 — OpenAI `/v1/*` Gateway & Opt-In Auth Middleware (`strixd-gateway`)
- **Do:**
  - Implement `/v1/models`, `/v1/chat/completions`, `/v1/responses` routing via **Routes** -> `SlotScheduler::ensure_loaded` -> streaming HTTP proxy (`reqwest` -> `axum::body::Body` SSE passthrough).
  - Implement bind-aware auth middleware: allow unauthenticated requests ONLY when bound to loopback (`127.0.0.1`/`::1`); refuse startup if bound to non-loopback without configured API key / UI token, and require `Authorization: Bearer <key>` on `/v1/*`.
- **Acceptance:** `cargo test -p strixd-gateway` passes integration tests against a mock upstream OpenAI server (streaming & non-streaming) plus non-loopback auth enforcement tests.

### M8 — Anthropic `/v1/messages` Passthrough & Translator (`strixd-gateway`)
- **Do:**
  - Route `/v1/messages` natively when `EngineAdapter::supports_anthropic()` is true (`project-maya`, `crucible-strix-halo`).
  - Implement lossless Anthropic `/v1/messages` <-> OpenAI `/v1/chat/completions` request/response & SSE stream translator (system prompts, tool_use/tool_result, thinking blocks, usage counters, `message_start`/`content_block_delta`/`message_stop` events) for `libosmos`, `gufo`, and `llama-cpp`.
- **Acceptance:** `cargo test -p strixd-gateway` passes golden fixture tests for both native passthrough and translated streaming/tool-call `/v1/messages` responses.

### M9 — Management REST API, SSE Streams & Embedded SPA (`strixd-gateway` + `strixd-cli`)
- **Do:**
  - Expose `/api/v1/{health,doctor,telemetry/stream,slots,recipes,runners,routes,downloads,chats,prompts,benchmarks}` REST + SSE endpoints.
  - Serve embedded `web/dist` assets via `rust-embed` with SPA `index.html` fallback for non-API routes.
  - Wire full `strixd` CLI subcommands (`serve`, `doctor`, `setup`, `models`, `runners`, `slots`, `routes`, `bench`).
- **Acceptance:** `cargo test -p strixd-gateway` passes API + SSE + SPA fallback tests; `cargo run -p strixd-cli -- --help` lists all subcommands.

### M10 — WebUI Core Views (`web/`)
- **Do:**
  - Build responsive dark-mode navigation shell + 5 core views using React 19, Tailwind v4, TanStack Query:
    1. **Dashboard** (live SSE VRAM/GTT/clock/temp telemetry, **Memory Budget** bar, active **Slots** with pin/unload, Doctor health banner).
    2. **Models & Recipes** (`strixd-recipes` catalog browser, download progress, `model_dir` vs `nvme_tier_dir` selector).
    3. **Runners** (`nightly` vs `verified` **Channel**, native vs container toggle, ROCm version pin).
    4. **Routes & API** (manage `/v1/*` aliases, API keys, copyable Claude Code / OpenAI snippets).
    5. **Logs** (live streaming per-**Slot** log viewer).
- **Acceptance:** `cd web && bun run lint && bun test && bun run build && fallow dead-code --no-cache` all exit 0 with zero dead-code findings.

### M11 — WebUI Chat, Prompt Library & Benchmark Suite (`web/` + `strixd-gateway`)
- **Do:**
  - Add **Chat** (multi-turn history persisted in SQLite, model/**Route** picker, Markdown/JSON export), **Prompt Library** (reusable system/user templates), and **Benchmark Suite** (standardized TTFT, prefill/decode tok/s, peak GTT/VRAM runs with side-by-side comparison).
  - Add "Export `verified` Gate Report (JSON)" matching `Heretek-AI/strixd-runners` gate schema.
- **Acceptance:** `cd web && bun run lint && bun test && bun run build && fallow dead-code --no-cache` and `cargo test --workspace` all exit 0.

### M12 — Packaging (`nfpm`), Spec Audit & Release Readiness
- **Do:**
  - Verify `nfpm pkg --config packaging/nfpm.yaml --packager deb` and `--packager rpm` produce installable packages containing `/usr/bin/strixd` and `/usr/lib/systemd/user/strixd.service`.
  - Audit every ADR (`docs/adr/0001..0004.md`) and `GLOSSARY.md` term against the codebase.
  - Add `.github/workflows/release.yml` (pinned SHAs) building release binary + `.deb` + `.rpm` on `v*` tags.
- **Acceptance:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo deny check`, `cd web && bun run lint && bun test && bun run build && fallow dead-code --no-cache`, and `actionlint` all exit 0.

## 7. Gotchas

1. `fallow` ignores `fallow.json` — always use `web/.fallowrc.json`.
2. `cargo-deny` fails on internal path dependencies unless the crate has `publish = false`.
3. Rust `1.100.1` warns on unused `[workspace.dependencies]` — add dependencies only in the milestone that uses them.
4. `clippy::pedantic` is enabled with `-D warnings` — backtick technical acronyms (`NVMe`, `ROCm`, `WebUI`) in doc comments.
5. Never hardcode `/sys/class/drm/card0` — match `vendor == 0x1002`.
6. Never build `web/dist` into git (only `.gitkeep` is tracked); CI builds `web/dist` before `cargo build --release`.

## 8. Definition of Done

- [ ] Milestones M1–M12 merged via PRs with green CI (`ci.yml`, `hygiene.yml`, `dead-code-and-deps.yml`, `code-quality.yml`).
- [ ] `fallow dead-code --no-cache` and `cargo deny check` pass with 0 errors.
- [ ] All 5 **Engines** can be installed, launched (native or container), routed over `/v1/chat/completions` and `/v1/messages`, and benchmarked from the embedded WebUI.
- [ ] `.deb` and `.rpm` packages build cleanly via `nfpm`.
