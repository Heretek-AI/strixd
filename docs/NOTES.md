# Discovery & Verification Log

## M1 — baseline toolchain (run on clean `main` before branching)

Commands run from the repository root:

```text
$ rustc --version
rustc 1.100.1 (20ddd0171 2026-11-25) (Homebrew)
$ cargo --version
cargo 1.100.1 (3acc79c0c 2026-11-05) (Homebrew)
$ cargo deny --version
cargo-deny 0.20.2
$ bun --version
1.4.4
$ fallow --version
fallow 3.53.0
$ lefthook version
2.2.4
$ actionlint --version
1.7.12
```

Baseline results (pre-implementation, all exit 0):

```text
$ cargo test --workspace
cargo test: 6 passed (11 suites, 0.00s)
$ cargo clippy --workspace --all-targets -- -D warnings
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.07s
$ cargo test -p strixd-core
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
$ (cd web && bun test)
 1 pass
 0 fail
$ (cd web && fallow dead-code --no-cache)
✓ No issues found (0.01s)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok
```

Matches the verified baseline in `docs/IMPLEMENTATION_PROMPT.md` Section 3.

## M1 — `runners.json` schema (sibling `Heretek-AI/strixd-runners`, read locally)

Verified by reading `../strixd-runners/runners.json` (not from memory):

- Top level: `"schema": "strixd.runners.v1"`, a `rocm_base` object, and a
  `runners` array of 8 entries.
- `rocm_base` is `{"target": "gfx1151", "source_index":
  "https://nightly.repo.amd.com/rocm/core/tarball/", "channels": {"nightly":
  null, "verified": null}}`.
- Each runner entry has `id`, `engine` (kebab-case, e.g. `libosmos`,
  `project-maya`, `gufo`, `crucible-strix-halo`, `llama-cpp`),
  `upstream_repo` (`owner/repo`), `configuration` (e.g. `rocm-gfx1151`,
  `vulkan`), `recipe_dir` (e.g. `runners/libosmos`), and `channels`.
- Every `channels.nightly` / `channels.verified` value in the live file is
  currently `null`. No populated release object shape exists in any sibling
  file yet. The strixd-runners brief only states that the registry exposes
  both channels “with SHA-256 digests”, and its resolver example emits
  `version` and `url` fields. `RunnerRelease` therefore models `version`,
  `url`, and `sha256` as optional fields and validates only fields that are
  present (a populated shape will be pinned when strixd-runners M1/R6 lands).

## M1 — `strixd.recipe.v1` schema (sibling `Heretek-AI/strixd-recipes`, read locally)

Verified by reading all five files under `../strixd-recipes/recipes/` plus
`../strixd-recipes/scripts/validate-recipes.py`:

- `schema = "strixd.recipe.v1"`, `id`, `name`, `engine`, `context_length`.
- `[memory]` table: `estimated_ram_gib` (float), `min_host_ram_gib` (int).
- `[launch]` table: `extra_args` (list of strings, possibly empty).
- `[[artifacts]]` entries: `kind` (e.g. `weights`, `kv-pool`, `nvme-offload`),
  `tier` (`model_dir` or `nvme_tier_dir`), `source` (e.g. `hf://...`,
  `local://...`).
- The Python validator additionally requires: schema match, non-empty
  `id`/`name`/`engine`, engine in the five-engine roster, numeric
  `estimated_ram_gib`, non-empty artifacts list, valid tier, non-empty
  `kind`/`source`. The Rust parser mirrors these rules and adds positivity
  checks (`context_length > 0`, both memory fields `> 0`).

## M1 — config and dependency facts

- No sample `config.toml` exists anywhere in this repository (searched
  `*.toml`/`*.md`/`*.yaml`); the only TOML shapes that exist are the five
  recipes above. `StrixdConfig` keeps its existing field set and defaults.
- `serde_json` is already a workspace dependency (used by
  `strixd-gateway`), so adding it to `strixd-core` for `runners.json`
  parsing introduces no new crate (IMPLEMENTATION_PROMPT Section 7, gotcha 3).
- `ApiKeyConfig` stores the SHA-256 hex digest of a bearer key, never the
  plaintext key; M2 persists API keys in SQLite and M7 enforces auth.

## M1 — live sibling fixture verification (post-implementation)

A throwaway integration test (run once, then deleted — it depends on the
sibling checkouts existing next to this repo, so it is not committed) parsed
every live sibling fixture through the new Rust types:

```text
$ cargo test -p strixd-core --test sibling_fixtures_verify
running 1 test
test parses_all_live_sibling_fixtures ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

That test loaded `strixd-runners/runners.json` (asserting 8 runners) and all
five `strixd-recipes/recipes/*/*.toml` files (asserting each parsed `id`
matches its path) via `RunnerManifest::from_json` and `Recipe::from_toml`.

## M2 — `sqlx` / `uuid` API verification

Verified before adding dependencies (no guessed flags or APIs):

```text
$ cargo search sqlx
sqlx = "0.9.1"                          # The Rust SQL Toolkit...
$ cargo search uuid
uuid = "1.29.3"                   # A library to generate and parse UUIDs.
$ cargo info sqlx@0.9.1
version: 0.9.1
license: MIT OR Apache-2.0
rust-version: 1.94.0
$ grep -n "runtime-tokio\|^sqlite \|^uuid =\|^migrate =" ~/.cargo/registry/src/*/sqlx-0.9.1/Cargo.toml
runtime-tokio = [
sqlite = [
migrate = [
uuid = [
```

So `sqlx = { version = "0.9", features = ["sqlite", "runtime-tokio",
"migrate", "uuid"] }` exists as written (the `sqlite` feature bundles the
C `SQLite` amalgamation via `libsqlite3-sys`, so no system library or TLS
feature is needed offline). `uuid = { version = "1", features = ["v4"] }`
resolves to `1.29.3` in `Cargo.lock`. `sqlx::migrate!("./migrations")`,
`SqliteConnectOptions::journal_mode(SqliteJournalMode::Wal)`,
`.foreign_keys(true)`, and `SqlitePoolOptions::connect_with` were checked
in the local registry sources for `sqlx 0.9.1` / `sqlx-sqlite 0.9.1`
before use. Queries use the runtime `query` / `query_as` APIs (no
compile-time `query!` macros, so no `DATABASE_URL` is needed at build).

Discovery while compiling: `sqlx-sqlite` implements `Decode` but not
`Encode` for `u64` (first build failed with `the trait bound
'u64: sqlx::Encode<'_, Sqlite>' is not satisfied`), because `SQLite`
`INTEGER` is signed 64-bit. Byte-count record fields therefore use `i64`
(non-negative `CHECK` constraints in `0001_init.sql`); `u32` pids still
encode directly.

## M2 — store design decisions

- No `strixd-core` dependency: `strixd-store` defines its own record
  structs (`SlotRecord`, `DownloadRecord`, `ApiKeyRecord`, `ChatRecord`,
  `ChatMessageRecord`, `PromptRecord`, `BenchmarkRecord`) mirroring the
  tables, so persistence does not force domain-type changes. Callers in
  later milestones map explicitly. `publish = false` was added to
  `strixd-store` anyway as an internal crate (IMPLEMENTATION_PROMPT
  Section 7, gotcha 2), so a future internal path dependency cannot break
  `cargo deny` wildcard rules.
- `0001_init.sql` uses `CREATE TABLE IF NOT EXISTS`: the `sqlx` migrator
  already records applied versions and runs each migration once, so this
  is belt-and-braces for manual reuse, not the versioning mechanism.
- Pool init runs `PRAGMA foreign_keys=ON` and `PRAGMA
  journal_mode=WAL`, and also sets both via `SqliteConnectOptions` so
  every pooled connection inherits them. On `sqlite::memory:` the `WAL`
  pragma returns `memory` and is not an error (covered by a test); on a
  file database it returns `wal` (also tested, with
  `PRAGMA foreign_keys` returning `1`).
- `chat_messages.chat_id` is a real foreign key to `chats(id)` with
  `ON DELETE CASCADE`: inserting a message for a missing chat fails, and
  deleting a chat removes its messages (both tested).
- `api_keys.key_hash` stores only the `SHA-256` hex digest, mirroring
  `ApiKeyConfig`; `get_api_key_by_hash` supports later auth lookups.
- `Store::connect(&Path)` creates the file if missing, `connect_memory()`
  uses `sqlite::memory:` with a single-connection pool (each pooled
  connection would otherwise see a different in-memory database), and
  `connect_url(&str)` covers both shapes.

## M2 — review fixes: MSRV, pool expiry, memory-URL decoding, `NaN` benchmarks

Verified against live sources during PR #15 review (all four findings
reproduced before fixing):

- **MSRV raised 1.88 → 1.94 (intentional, docs updated together).**
  `sqlx 0.9.1` declares `rust-version = "1.94.0"` (`cargo info
  sqlx@0.9.1`), conflicting with the workspace `rust-version = "1.88"`.
  Downgrading to `sqlx 0.8.6` is not viable: it pins
  `libsqlite3-sys = "=0.30.1"` exactly (see
  `~/.cargo/registry/src/*/sqlx-sqlite-0.8.6/Cargo.toml`), which
  `cargo deny check advisories` flags as RUSTSEC-2026-0459
  (CVE-2026-119375, bundled SQLite < 3.54.0) — even with the
  `sqlite-unbundled` feature, which still resolves 0.30.1. `sqlx 0.9.1`
  allows `libsqlite3-sys >=0.30.1, <0.41.0`; lockfile pins 0.40.0
  (patched). `uuid 1.29.3` needs Rust 1.89, subsumed by 1.94. CI
  installs stable, so no workflow change was needed. Updated
  `Cargo.toml` `rust-version` and `docs/IMPLEMENTATION_PROMPT.md`
  Section 3 together.
- **Memory pools never expire.** `sqlx-core` pool defaults are
  `idle_timeout = 600s`, `max_lifetime = 1800s`
  (`~/.cargo/registry/src/*/sqlx-core-0.9.1/src/pool/options.rs:161-162`),
  which can reap the sole `sqlite::memory:` connection and discard the
  database. `connect_memory()` and the memory branch of
  `connect_url()` now set `.idle_timeout(None).max_lifetime(None)`;
  regression test `memory_store_connection_never_expires` asserts
  `Store::is_memory()` plus record retention.
- **Memory-URL detection decodes query params.** `sqlx-sqlite` parses
  `mode` via `url::form_urlencoded` (see `options/parse.rs`), so
  `mode=%6demory` is `memory`. The substring check missed that and
  picked 5 connections (each private-cache connection a separate DB).
  `is_memory_url()` now decodes with the `url` crate (workspace dep);
  test `connect_url_detects_memory_after_decoding` covers plain,
  encoded, and `:memory:` URLs.
- **`NaN` benchmark measurements rejected.** `SQLite` stores `NaN` as
  `NULL` in the nullable `REAL` columns, while `insert_benchmark`
  returned the original record (`Some(NaN)`), so the returned value
  differed from a later read. `insert_benchmark`/`update_benchmark`
  now return `StoreError::InvalidBenchmarkMeasurement(field)` before
  executing; regression test `benchmark_rejects_nan_measurements`
  covers all three fields.

## M2 — `strixd.recipe.v1` optional `revision` parity (sibling PR #8)

Verified against the sibling branch
`feat/issue-2-recipe-revision-required-fields` (PR #8):
`schemas/recipe.schema.json` `$defs/revision` pattern
`^(?!.*\.\.)(?!.*\.$)(?!.*\.lock$)[A-Za-z0-9][A-Za-z0-9._-]*(?:/[A-Za-z0-9][A-Za-z0-9._-]*)*$`,
referenced by the top-level `Recipe.revision`, `artifacts[].revision`, and
component (`overlays`/`drafter`/`vision`) `revision` properties; sibling
`scripts/validate-recipes.py` `_valid_revision` additionally rejects
whitespace/control characters.

Rust mirror decision: `Recipe`, `RecipeArtifact`, and `RecipeComponent`
each gain optional `revision: Option<String>` (`#[serde(default,
skip_serializing_if = "Option::is_none")]`, beside `sha256`), validated in
`validate()` when present with messages naming the field.
`is_valid_revision` implements the pattern manually (component/character
checks) — no `regex` dependency added. Absent `revision` still parses,
mirroring pre-existing fixtures.

## M3 — `O_DIRECT` flag and probe-shape verification

Verified on the dev host before coding (no guessed constants):

```text
$ python3 -c "import os; print(hex(os.O_DIRECT)); print(os.O_DIRECT)"
0x4000
16384
$ python3 -c "..."   # temp regular file + temp dir opened with os.O_DIRECT
O_DIRECTORY_FILE_DIRECT_OK b'x'
dir_direct_err OSError [Errno 22] Invalid argument: '/tmp/...'
DIR_PLAIN_OK
```

So on Linux x86_64 `O_DIRECT` is `040000` octal = 16384, which the
`strixd-sysfs` probe passes via `OpenOptionsExt::custom_flags(16384)`
(no `libc` dependency added). Opening a directory with `O_DIRECT` fails
with `EINVAL` on this kernel, so `doctor` never opens the configured
`nvme_tier_dir` itself: it opens (read-only, open-only — no read, no
allocation) the first existing regular file inside the directory in
sorted order. `doctor` creates no files in production paths. An empty
directory, a missing/not-a-directory `nvme_tier_dir`, an unconfigured
`nvme_tier_dir` (`None`), or any probe `open` error (including
`EINVAL`/`EPERM`) is a `Warn`, never a `Fail`; only a successful
`O_DIRECT` open is a `Pass`. Limitation: an open-only probe proves the
filesystem accepts the flag at open time; it does not prove aligned
`O_DIRECT` reads succeed.

## M3 — sysfs telemetry, doctor, and setup-plan decisions

- AMD discovery scans `<sys_root>/class/drm/card*` (all-digit suffixes
  only, so `card1-DP-1` connectors are ignored), sorts deterministically,
  and returns the first card whose `device/vendor` is `0x1002`; the index
  is never hardcoded. All attribute reads are best-effort: missing,
  unreadable, or garbage files yield `None`, never a panic, and every
  existence check uses `fs::metadata` (no `exists()` calls). New
  `TelemetrySnapshot` fields (`vram_total_bytes`, `gtt_total_bytes`,
  `junction_temp_millicelsius`, `sclk_mhz`) keep the pre-existing fields
  and the `parse_sysfs_u64` test untouched. Temperatures come from the
  `hwmon*` subdirectories' `temp*_label`/`temp*_input` pairs (`edge` /
  `junction`, millicelsius); `sclk_mhz` parses only the `*`-marked
  `pp_dpm_sclk` line. Public entry points: `discover_amd_card(root)`,
  `read_telemetry(root)`, and `TelemetryReader { root }` (injectable
  root, default `/sys` at the CLI).
- Doctor severities: `amd_gpu_card`, `dev_kfd`, `dev_dri_render`, and
  `rocm_current` are `Fail` when missing; `ttm_pages_limit` is `Fail`
  when missing/non-numeric and `Warn` when numeric but below the
  expected 29637704 (`libosmos` requirement); `user_groups`,
  `container_runtime`, and `o_direct_nvme_tier_dir` are `Pass`/`Warn`.
  `DoctorReport.ok` is `true` exactly when no check is `Fail`. The
  `podman`/`docker` probe walks the injected `PATH` dirs and requires a
  regular file with an execute bit (`fs::metadata` + Unix mode bits);
  doctor spawns no subprocesses and is strictly read-only.
- Setup plan (pure builder, exact argv arrays, never `sh -c`):
  `["/usr/bin/tee", "/etc/modprobe.d/strixd-ttm.conf"]` with stdin
  `options ttm pages_limit=29637704`, then `["/usr/sbin/modprobe", "ttm"]`,
  then `["/usr/sbin/usermod", "-aG", "render,video", "<user>"]` (absolute
  trusted program paths since issue #269; the CLI resolves/validates them
  without `PATH`, never trusts `$USER`, resolves the target from the real
  euid and a validated `SUDO_USER` passwd entry, shell-quotes display
  output, and stops on the first failure; empty becomes the `<user>`
  placeholder for dry-run). The CLI prints the plan before anything runs;
  `--apply` requires root and executes the same argv arrays via
  `tokio::process::Command` with piped stdin where the plan carries one.
  **Omitted with reason:** the `ROCm` APT/RPM
  repository steps from the milestone sketch are deliberately not
  planned — no distribution, repository URL, key, or package-manager
  flags were verified locally in M3, and inventing them would violate
  the never-guess-flags rule. They belong in a later milestone once
  verified against a real distribution.
- Dev-host doctor run (non-AMD host: `card1` vendor is `0x10de`,
  `pages_limit` is `0`, no `/dev/kfd`, no `/opt/strixd/rocm/current`):
  `cargo run -p strixd-cli -- doctor --json` exited 0 with valid JSON
  (`ok=false`, `amd_card=null`, 8 checks) — checked additionally with
  `./target/debug/strixd doctor --json | python3 -m json.tool`.
  `cargo run -p strixd-cli -- setup` printed the 3-command dry-run
  (including stdin content) and exited 0 without executing anything.

## M3 — verification results

```text
$ cargo test -p strixd-sysfs
cargo test: 15 passed (2 suites, 0.01s)
$ cargo test --workspace
cargo test: 59 passed (11 suites, 0.06s)
$ cargo clippy --workspace --all-targets -- -D warnings
cargo clippy: No issues found
$ cargo fmt --all -- --check
(exit 0, no output)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok
$ cargo run -p strixd-cli -- --help
Commands: serve, doctor, setup, help
```

## M4 — dependency verification (Tier Store downloader)

Verified before adding (`cargo search` / `cargo info`, never guessed):

```text
$ cargo search reqwest --limit 3
reqwest = "0.13.5"
$ cargo info reqwest@0.13.5
version: 0.13.5, license: MIT OR Apache-2.0, rust-version: 1.85.0 (<= MSRV 1.94)
features include: rustls, stream, json (no rustls-tls feature in 0.13.x)
$ cargo info reqwest@0.12.28
version: 0.12.28, rust-version: 1.64.0; local manifest features:
  rustls-tls = ["rustls-tls-webpki-roots"], stream, json
$ cargo info sha2
sha2 0.11.3, license: MIT OR Apache-2.0, rust-version: 1.88 (<= MSRV 1.94)
$ cargo info futures-util
futures-util 0.3.34, rust-version: 1.71
```

Decisions: `reqwest 0.13.5` was tried first with its `rustls`
feature, but `cargo deny check licenses` FAILED on
`webpki-root-certs 1.0.12` (`CDLA-Permissive-2.0`, pulled in by
`rustls-platform-verifier`), which `deny.toml` does not allow.
`reqwest 0.12.28`'s `rustls-tls` feature (= `rustls-tls-webpki-roots`
plus the `ring` provider, checked in the local registry manifest)
fails the same way: `webpki-roots 1.0.12` is CDLA-Permissive-2.0, and
`cargo info webpki-roots@0.26.11` shows the older line is CDLA too.
Rather than widen `deny.toml`'s license allow-list, the workspace dep
is `reqwest = { version = "0.12", default-features = false, features =
["rustls-tls-native-roots", "stream", "json"] }` (resolves
`0.12.28`): rustls with the `ring` provider and roots loaded from the
operating system's trust store via `rustls-native-certs`
(MIT/Apache-2.0) — the right shape for a `.deb`-installed Linux
daemon — with no bundled roots bundle and no `aws-lc-rs`/C build.
The `json` feature is kept for the M5 `runners.json` client.
`futures-util` is a direct dependency because
`Response::bytes_stream()` items are polled with `StreamExt::next`;
`sha2 = "0.11"` supplies the `Digest`/`Sha256` API (its digests no
longer implement `LowerHex`, so hex encoding is a small local helper;
one `sha2` version then serves both this crate and `sqlx`).

## M4 — Tier Store containment, Range/HF, and `O_NOFOLLOW` decisions

- `TierStoreManager::resolve` derives the destination file name from
  the artifact `source` basename (scheme/query/fragment and `@revision`
  stripped, final segment percent-decoded). Absolute sources and any
  `..` segment — raw or percent-encoded (`%2e%2e`, `%2f`) in *any*
  segment, caught by a first-test failure during development — are
  `PathEscape`, never silently flattened into the root. Only the two
  configured roots are created (`create_dir_all` on the root itself);
  the root is canonicalized with `realpath` and the returned path is
  `canonical_root/filename`, boundary-checked as exactly one normal
  component. An existing final component that is a symlink is rejected
  outright (`SymlinkRejected`), as is a `.part` symlink; root ancestors
  may contain symlinks (canonicalization resolves them).
- `.part` handling: the part file is opened with
  `OpenOptionsExt::custom_flags(O_NOFOLLOW)` (Linux value `0400000`
  octal = 131072, verified with
  `python3 -c "import os; print(oct(os.O_NOFOLLOW), os.O_NOFOLLOW)"`),
  append mode for a resumed `206`, truncate mode for a fresh or
  restarted `200`; an `ELOOP` open failure maps to `SymlinkRejected`.
  Sizes always come from `symlink_metadata`, never `exists()`.
- Resume semantics: existing `.part` size `n > 0` sends
  `Range: bytes=n-`; `206` appends, `200` truncates and restarts,
  `416` finalizes when the part is provably complete (`SHA-256` match,
  or `Content-Range` total equal to the local size) and otherwise
  restarts exactly once. After streaming, an expected `SHA-256` is
  verified over the `.part` file; a mismatch deletes it and fails the
  store row. Success is an atomic same-filesystem rename onto the
  destination.
- URLs: `https://` with a non-empty host only (mirroring the
  `strixd-core` check), plus `http://` for loopback hosts
  (`127.0.0.1`, `::1`, `localhost`) solely so tests can use a local
  mock server; `ftp://` and host-less URLs are `InvalidUrl` before any
  request. The default client sets a 10s connect timeout and no total
  timeout (a multi-GB stream must not be cut off). `reqwest`'s default
  redirect policy (<= 10) is kept for Hugging Face resolve URLs.
- `hf_resolve_url` builds
  `https://huggingface.co/{owner}/{repo}/resolve/{revision}/{path}`
  from `hf://owner/repo/path[@revision]` (revision defaults to
  `main`, taken after the last `@`). Owner/repo must be exactly two
  segments; the revision check is a minimal local re-implementation
  (non-empty, no whitespace/control/`..`) because
  `strixd-core::is_valid_revision` is private.
- Store persistence: with a draft supplied, the row is inserted (or
  updated when the draft id already exists, for resumed attempts) in
  state `downloading`, updated per streamed chunk with
  `downloaded_bytes`/`total_bytes`, and marked `complete` after the
  rename or `failed` on any error — a failed persist during streaming
  aborts the download as a store error.
- Tests use a `tokio` `TcpListener` mock on `127.0.0.1` with an
  ephemeral port (no external network): fresh download (content,
  atomic rename, monotonic progress, complete store row), `206`
  resume asserting the exact `Range` header, `200` restart truncating
  a garbage prefix, `416` finalize of a complete `.part`,
  `SHA-256` mismatch (error variant, `.part` deleted, row `failed`),
  traversal/absolute/symlink-escape resolution rejections,
  unconfigured `NVMe` tier, invalid URLs, the Hub URL builder, and a
  known-answer `SHA-256` vector.

## M4 — verification results

```text
$ cargo test -p strixd-runtime
cargo test: 14 passed (2 suites, 0.03s)
$ cargo clippy --workspace --all-targets -- -D warnings
cargo clippy: No issues found
$ cargo fmt --all -- --check
(exit 0, no output)
$ cargo test --workspace
cargo test: 72 passed (11 suites, 0.05s)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok
```

## M4 — review fixes (206 validation, redirects, HF grammar, 416, store truth)

Independent review demonstrated (against loopback mocks) that a `206`
whose `Content-Range` slice did not match the resume offset, a short
`206` body, a redirect to a non-allowlisted host, garbage `.part`
finalized by a `416` length assert, and percent-encoded `hf://`
traversal were all accepted without `SHA-256`. Root-cause fixes:

- **206 validation.** `Content-Range` is fully parsed
  (`start`, `end`, `total`); a `206` whose start differs from the
  resume offset is rejected (`InvalidPartialContent`) before any byte
  is written, and the final on-disk length must equal the reported
  total (`IncompleteDownload`). Regression tests: `wrong_slice_206`,
  `short_206_body`.
- **Redirect policy.** The default client follows at most 10 redirects
  and only to `https://` targets or loopback `http://` targets
  (`redirect_policy`), blocking downgrade and pivot redirects.
- **HF grammar.** `hf_resolve_url` now mirrors the full
  `strixd.recipe.v1` revision grammar (`is_valid_hub_revision`, same
  rules as `strixd-core` `is_valid_revision`) and rejects
  percent-decoded traversal (`%2e%2e`, `%2f`, `%5c`), backslashes, and
  `?`/`#` in every segment (`is_safe_path_segment`).
- **416.** Without a `SHA-256` expectation a `416` no longer
  finalizes on server-asserted length; the download restarts cleanly
  (matching-SHA finalize retained).
- **Store truth + hashing.** The downloads row is materialized before
  URL/SHA validation so failures persist as `failed`; `total_bytes`
  is overwritten (incl. clearing) on every persist; `sha256_hex`
  opens with `O_NOFOLLOW` like the write path; `lstat` component
  checks in `TierStoreManager::resolve` now enforce (non-directory
  component ⇒ `PathEscape`); default client gains a 30s read timeout
  and returns `RuntimeError::Http` instead of a policy-free fallback
  (`with_default_client`, `Default` panics only on build failure).

## M4 — second-review fixes (parser-differential URLs, downgrade ban)

Re-review found two remaining bypasses, both fixed at root cause:

- **Parser-differential SSRF.** The URL validator used manual
  authority splitting while `reqwest::Url::parse` (WHATWG) treats `\`
  as a path delimiter, so `http://127.0.0.2\@127.0.0.1/…` passed the
  loopback check yet fetched `127.0.0.2`. The validator now rejects
  backslashes, empty authorities (`https:///…`, which WHATWG would
  normalize to a host), and userinfo, and decides ONLY from the
  parsed `Url` (scheme + `host_str()`, with `[::1]` bracket-aware
  loopback matching via `is_loopback_host`).
- **Redirect downgrade.** The redirect policy inspected only the
  target, allowing `https` → loopback `http`. It now tracks whether
  any previous hop was `https` (`attempt.previous()`) and requires
  `https` targets thereafter (no downgrade, no pivot).
- Additionally: `206` validation now bounds-checks `end`
  (`start <= end < total`) and cross-checks `Content-Length` against
  the slice length (`validate_partial_slice`); `416` totals parse the
  standard `bytes */total` form so SHA-complete rows persist
  `total_bytes`; early-validation `failed` rows record the normalized
  expected `SHA-256`.


## M5 — upstream flag verification method (clones + `gh api` raw docs)

No flags were guessed. Method, with exact commands run from the
`strixd` repository root:

```text
$ for spec in "libosmos mrsirg97-rgb/libosmos" "project-maya mw00/project-maya" \
    "gufo gufo-org/gufo" "crucible-strix-halo jaedync/crucible-strix-halo" \
    "llama-cpp ggml-org/llama.cpp"; do
    set -- $spec
    git clone --depth 1 --filter=blob:none --no-checkout \
      "https://github.com/$2.git" ".scratch/upstream/$1"
  done
# each: "Cloning into '.scratch/upstream/<name>'..." exit:0
$ git -C .scratch/upstream/<name> rev-parse HEAD
libosmos            875c8b419a324120d6c482b061eb743516357aa6
project-maya        51748ca0ee993e970e7dd15f06bbac624531e102
gufo                b0d218f06290d3153ecb7489ce8482381d84e1a7
crucible-strix-halo 12a28248af96fc811afbcb461d85715962815384
llama-cpp           d106dbe71754139eb02cee17317ee915e8ffc0cd
$ gh api "repos/<owner>/<repo>/readme" -H "Accept: application/vnd.github.raw+json"
libosmos ok 521 / project-maya ok 636 / gufo ok 190 / crucible ok 104 / llama ok 103 (lines)
```

Selective checkout of the blob-filtered clones succeeded for
`libosmos` and `project-maya` (exit 0) and timed out for `gufo`
`src` after 180s (`subprocess.TimeoutExpired`), so `crucible` and
`llama-cpp` trees were never checked out. All remaining evidence
comes from the authenticated `gh api` raw fetches below
(`contents/<path>` with `Accept: application/vnd.github.raw+json`
and `search/code`), recorded per engine with upstream `file:line`.

## M5 — verified engine flags (clone/`gh api` evidence)

- **`libosmos`** (`osmos-api`): `README.md:127` `./bin/osmos-api
  --config ~/Models/osmos/<pack>`; flag table `README.md:137-140`
  `--config <dir|osmos.json>`, `--host` (default `127.0.0.1`),
  `--port` (default `8091`), `--ctx <N|Nk|Nm>`; base URL
  `README.md:112` `http://127.0.0.1:8091/v1`. Health:
  `gh api .../contents/tools/api/route.c` shows `route.c:129
  if (!strcmp(path, "/health"))` (`:210` also lists `GET /health,
  GET /metrics`). Metrics: `tools/api/metrics.c:1-2`
  “Prometheus text exposition (0.0.4) for GET/HEAD /metrics” with
  `vllm:request_generation_tokens_sum` and
  `vllm:request_decode_time_seconds_sum`. Adapter: `osmos-api
  --config <model_path> --host <h> --port <p> --ctx <recipe
  context_length>` — for this `Engine`, `model_path` is the pack
  directory (or its `osmos.json`).
- **`project-maya`** (`maya.sh` launcher): `docs/FLAGS.md:36-40`
  the launcher (`./maya.sh`/`maya.py`) “launches the dashboard and
  API server”, the HTTP server is `serve/server.py`, and the
  engine binaries (`maya`, `maya-ds4`, …) speak only Maya’s stdio
  `--serve` protocol — so there is no compiled HTTP server binary
  to exec. Verified launcher flags: `docs/FLAGS.md:127-128`
  `--host` (default `127.0.0.1`) and `--port` (default `8080`) are
  start flags; `docs/FLAGS.md:78` `--model-dir DIR` “Use existing
  local model files … Must be writable”; `docs/FLAGS.md:108`
  `--context N`. Health: `docs/SETUP.md:277` “`/health` answers as
  before” and `:292` “The dashboard and `/health` say `unloaded`”.
  **Best-effort/unverified:** `--context` and `--model-dir` are
  setup flags saved into `maya-<model>.json`
  (`docs/FLAGS.md:37,108`: setup flags are ignored on an installed
  -config start unless `--setup` is passed), so the adapter’s
  one-shot `maya.sh --model-dir <parent> --host --port --context`
  is the documented serving entry (`README.md:467`
  `./maya.sh --setup --host 0.0.0.0 --api-key <secret>`) but exact
  installed-model resolution was not verified against a compiled
  Maya (README build is 20–40 minutes, `README.md:510`). The
  sibling `runners/project-maya/` currently holds only
  `nfpm.yaml`, so no packaged binary name exists upstream yet.
  No verified `/metrics` format, so the adapter keeps the default
  `parse_metrics` returning `None`.
- **`gufo`** (`gufo`): `docs/server/README.md:8` `gufo serve
  --port 8080 llm --model "$MODEL"`; `:113-115` (llama-swap
  example) `gufo serve --host 127.0.0.1 --port ${PORT} llm --model
  /path/to/model.gguf`; `docs/cli/serve.md:9,35-36` server options
  precede the modality, `--host`/`-i` default `127.0.0.1`,
  `--port`/`-p` default `8080`; `docs/cli/text.md:8-11`
  `--model`/`-m` is “the GGUF file” and `--context`/`-c` is tokens
  per request. Health/readiness: `docs/server/README.md:67-69`
  every server answers `GET /health`, `GET /ready`, `GET
  /v1/models`; `docs/server/operations.md:11-16` `/ready` returns
  200 “once the model can serve” while all routes answer 503
  during loading — the adapter therefore uses `/ready`. Metrics:
  `docs/server/operations.md:71-76` `GET /metrics` serves the
  Prometheus format and “exports llama-server’s `llamacpp:*`
  families”. Container precedent: `README.md:106-112` upstream’s
  own container wrapper uses `--network host`, `--device /dev/kfd
  --device /dev/dri`, `-v ./models:/models`. **Discrepancy
  recorded:** `docs/server/README.md:3,57` claims Gufo speaks
  Anthropic Messages (`/v1/messages`), but the canonical M1/M8
  roster (`supports_native_anthropic`) limits native Anthropic to
  `project-maya` and `crucible-strix-halo`; the adapter follows
  the roster (`supports_anthropic() == false`) pending an M8
  revisit.
- **`crucible-strix-halo`** (`crucible`): `docs/SERVER.md:5-6`
  “binds to `127.0.0.1` by default, on port 8790 unless `--port`
  selects another port. `--host ADDRESS` selects another bind
  address”; `:24` `crucible serve "$CKPT" --ctx 32768`; `:141-147`
  llama-swap launches `/path/to/crucible serve /path/to/checkpoint
  --port ${PORT}` and polls `checkEndpoint` (default `/health`).
  Health: `docs/SERVER.md:98-99` “Use `GET /health` to check
  readiness … A ready server returns HTTP 200 with `status:
  "ok"`”. Adapter passes the checkpoint path positionally (the
  `README.md:37` `./crucible serve nemochonk` family-alias form
  also exists upstream but is not used). Metrics: no `/metrics`
  route found in `docs/SERVER.md` (`grep` no matches), so
  `parse_metrics` keeps the default `None` — **unverified**
  whether Crucible exposes metrics elsewhere.
- **`llama-cpp`** (`llama-server`): `tools/server/README.md:101`
  `-m, --model FNAME`; `:50` `-c, --ctx-size N`; `:199-200`
  `--host` (default `127.0.0.1`), `--port` (default `9931` in this
  doc; strixd always passes an explicit port); `:488`
  `./llama-server -m models/7B/ggml-model.gguf -c 2048`. Health:
  `:524-535` `GET /health` returns 503 while “Loading model” and
  200 `{"status": "ok"}` when loaded. Metrics: `:1291-1296`
  `/metrics` table including `llamacpp:predicted_tokens_seconds`
  (“Average generation throughput in tokens/s”) and the
  `tokens_predicted_total` / `tokens_predicted_seconds_total`
  counters.

## M5 — adapter, container, and supervisor decisions

- `EngineAdapter` contract: `parse_metrics` returns decode
  throughput (tokens/second) — the `llamacpp:predicted_tokens_seconds`
  gauge for `llama-cpp`/`gufo` (falling back to the
  tokens/seconds counter ratio), the `vllm:` counter ratio for
  `libosmos`, and `None` for `project-maya`/`crucible-strix-halo`
  (no verified format). `supports_anthropic()` defaults to
  `supports_native_anthropic()` so the trait cannot drift from
  the canonical roster.
- Container networking: `--network=host` with the `Engine`’s own
  `--host`/`--port` flags, `--device=/dev/kfd
  --device=/dev/dri`, model parent mounted at `/models` (read-only generally; read-write for project-maya, whose `--model-dir` must be writable)
  (inner path `/models/<file>`), optional `nvme_tier_dir` mounted read-only
  read-only at `/nvme`, image then binary then engine args —
  argv arrays only, never `sh -c`. Host networking follows
  Gufo’s upstream container example (`README.md:106`) and avoids
  loopback-bind/port-publish edge cases under rootless
  `podman`; the tradeoff (shared host network namespace, weaker
  isolation) is accepted for M5. Upstream `llama.cpp`’s own
  Docker example (`tools/server/README.md:505`) instead publishes
  `-p 8080:8080` with `--host 0.0.0.0` — a different, also valid
  shape that strixd does not use. Gufo’s wrapper additionally
  passes `--device /dev/accel/accel0` (`README.md:108`); the M5
  spec’s `--device=/dev/kfd --device=/dev/dri` set is used
  unchanged, and any accel-device need is left unverified here.
- `SlotSupervisor` manages exactly one `Slot` (scheduler-owned
  registries come in M6). Graceful stop sends `SIGTERM` via the
  `kill` program (`["kill", "-TERM", pid]`), waits up to 5s,
  escalates to `["kill", "-KILL", pid]`, and always `wait()`s so
  no zombie or orphan remains — `tokio`’s `Child` has no signal
  API and no `libc`/`nix` dependency is added for this. In
  container mode the signal reaches the `podman`/`docker run`
  client, which forwards termination to the container. Log
  lines from both pipes go into a 500-line `Mutex<VecDeque>`
  ring. `kill_on_drop(false)` is set, so dropping a supervisor
  without `stop()` leaves the child running by design (callers
  must stop explicitly). `Slot.pid` retains the last child pid
  after stop/failure as diagnostics. Health failure kills and
  reaps the child before returning `HealthTimeout`, with the
  `Slot` left `Failed`.
- Registry: `redirect_policy`, `validate_download_url`,
  `sha256_hex`, and `to_hex` became `pub(crate)` in
  `downloader.rs`; `RunnerRegistryClient` builds its own client
  with the same 10s connect / 30s read timeouts and the shared
  no-downgrade redirect policy (no `Downloader::client()`
  accessor added). `select_release` takes an explicit
  `configuration: Option<&str>`; `None` requires exactly one
  entry for the `Engine` (`AmbiguousRunner` otherwise, matching
  the duplicate `vulkan`/`rocm-gfx1151` entries in
  `runners.json`). New `RuntimeError` variants:
  `ChannelUnavailable`, `AmbiguousRunner`, `RunnerNotFound`,
  `InvalidManifest`, `InvalidLaunch`, `HealthTimeout`. No new
  dependencies (`reqwest`/`sha2`/`tokio` were already present).

## M5 — CodeRabbit round-1 fixes (manual stacked-base review)

Verified against live code/upstream during PR #19 closure:

- **Absolute container binds.** Relative model parents (`weights/…`)
  became Docker named volumes; `absolute_host_path` (current-dir join
  + lexical `.`/`..` normalization) now absolutizes `/models` and
  `/nvme` bind sources.
- **`--entrypoint`.** The engine binary is passed via
  `--entrypoint=<binary>` before the image (upstream llama.cpp rocm
  image already sets `ENTRYPOINT ["/app/llama-server"]`; a trailing
  binary arg would duplicate it).
- **project-maya serving contract corrected.** Upstream treats a
  non-empty `--model-dir` as a SETUP request (null-stdin prompts,
  config rewrite, possible download/build). The adapter now starts
  from the installed config only: `maya.sh --config <maya-<model>.json>
  --host --port` (context lives in the config; setup flags are ignored
  on an installed-config start). `model_path` for this Engine is the
  config path.
- **Registry redirect policy enforced for injected clients.**
  `RunnerRegistryClient::new` now takes a `ClientBuilder` and installs
  the shared no-downgrade redirect policy before building;
  `with_client_unchecked` remains as a documented test seam.
- **Supervisor bounds + checked termination.** Health polls are
  bounded per-request (client 2s timeouts, fail-fast build) AND by
  the caller's absolute deadline (`health_ok_bounded`); `kill`
  invocations are timeout-bounded; TERM/KILL results are checked
  with a native `Child::kill` fallback and child retention on
  failure; child reaping is `wait_bounded` (5s); log pumps drain to
  EOF (bounded 2s) before abort so exit diagnostics survive.
- **Container termination targets the container.** The supervisor
  retains the container `--name` + runtime program from the launch
  command and terminates via `podman|docker stop|kill <name>`
  (signalling only the `run` client does not stop the container).
- **Docs.** Clone-loop `$spec` split fixed (`set -- $spec` before
  `$1`/`$2`); model-mount docs state the project-maya read-write
  exception.

## M5 — verification results

```text
$ cargo test -p strixd-runtime
cargo test: 37 passed (2 suites, 0.35s)
$ cargo clippy --workspace --all-targets -- -D warnings
cargo clippy: No issues found
$ cargo fmt --all -- --check
(exit 0, no output)
$ cargo test --workspace
cargo test: 95 passed (11 suites)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok
```

New tests cover command generation for all 5 `Engine`s in Native
and Container modes (verified flags, `--device=/dev/kfd`, mounts,
recipe `extra_args` last, no `sh`/`-c` token), registry channel
selection/ambiguity/SHA-256 verification and manifest fetching
against a loopback mock, and a live lifecycle test (`yes`/`sleep`
children by argv plus a `tokio` health server on loopback:
start → `Running` → log capture → graceful `Stopped` with the pid
reaped, and health-timeout → `Failed` with no orphan).

## M4 — CodeRabbit round-1 fixes (destination lock, resume identity, rollback)

Manual CodeRabbit review of PR #18 (7 threads, all verified):

- **Destination lock.** A process-wide registry
  (`DestinationGuard`, keyed by destination path, static so cloned
  `Downloader`s share it) is acquired before `.part` inspection and
  held through verification/rename; concurrent calls fail with
  `DestinationBusy` instead of interleaving truncation/rename.
- **Resume identity.** `.part` prefixes append only with a sidecar
  (`<dest>.part.meta`) proving URL + validators; resumes send
  `If-Range`, and a `200` answer (changed representation) restarts
  clean. Unknown-identity prefixes are truncated, never appended.
- **Slice rollback.** A streamed-slice mismatch truncates `.part`
  back to the pre-response offset (`check_streamed_slice`) so
  rejected bytes cannot enter a later completed artifact; transport
  failures keep the valid prefix.
- **HF revision encoding.** `hf_resolve_url` percent-encodes the
  whole revision as one segment (`%2F` for slashes, mirroring
  `huggingface_hub` `quote(..., safe="")`), and `TierStoreManager`
  strips `@revision` before basename selection so `@refs/pr/1`
  resolves to `model.gguf`, not `1`.
- **Staging namespace.** Final destinations ending in `.part` are
  rejected in both `resolve()` and `download()` (staging collision).
- **Publish vs persist.** `finalize_part` returns `published=true`
  only after rename; a completion-row failure after publication is
  `PublishPersistFailed`, never marked `failed` afterwards.

## M6 — `SlotScheduler`: accounting, eviction, factory design

- **Accounting (estimated only).** `SlotScheduler::used_bytes()` is
  the saturating sum of `Slot::estimated_ram_bytes` over retained
  live `Slots` (after `prune_dead()`), and `allocatable()` is
  `MemoryBudget::allocatable_bytes()` (saturating `max - reserve`
  in `strixd-core`). A `Recipe` need is
  `estimated_bytes(recipe.memory.estimated_ram_gib)`:
  `ceil(gib * 1024^3)` as `u64`, rejecting non-finite, `<= 0`,
  zero-rounding, and `>= 2^64`-byte values with `InvalidLaunch`.
  Live sysfs `GTT`/`VRAM` telemetry is **not** consulted in M6 —
  that integration is M7/M9; the scheduler accounts recipe
  estimates only.
- **Eviction semantics.** `ensure_loaded` first prunes dead slots
  (child exited while `Running`/`Starting`; `try_wait` in
  `SlotSupervisor::is_running` reaps it), then returns an existing
  live `slot_id` after touching `last_used_at_unix_ms` (idempotent,
  no respawn, regardless of the passed `Recipe`). For a new slot:
  `need > allocatable` fails immediately with
  `RuntimeError::BudgetExceeded { needed_bytes, allocatable_bytes,
  used_bytes }`. There is no in-flight-request tracking in M6, so
  "idle" means LRU by `last_used_at_unix_ms` only (ties broken by
  slot id) — the gateway must `touch` a `Slot` when it serves a
  request through it. Pinned slots are never evicted: if
  `pinned_used + need > allocatable` the scheduler returns
  `BudgetExceeded` **without evicting anything** (atomic preflight,
  no partial eviction); otherwise it stops+removes LRU unpinned
  slots one at a time until `used + need <= allocatable`. The
  adapter command is built and the provisional `Slot` validated
  before any eviction, so a PREFLIGHT `InvalidLaunch` evicts
  nothing (an `InvalidLaunch` after the child starts — early exit
  before health — may occur after evictions).
- **Factory design.** `SlotScheduler::new(budget, factory)` takes
  `AdapterFactory = Arc<dyn Fn(Engine) -> Box<dyn EngineAdapter> +
  Send + Sync>`: each supervisor owns its adapter, so every load
  calls the factory for a fresh `'static` boxed adapter for
  `recipe.engine`. Production passes
  `Arc::new(|engine| adapter_for(engine))`; tests pass a factory
  returning a fake adapter whose command is `sleep 30` by argv.
  The container name is the sanitized `slot_id`. On
  `SlotSupervisor::start` failure (spawn error or health timeout —
  `start` kills/reaps the child on timeout) the error propagates
  and the failed slot is never inserted, so a retry starts clean.
- **Concurrency shape.** All mutating methods take `&mut self` with
  no interior mutability and no lock held across `.await` (`unload`
  and the eviction stops are `async` because supervisor stop is).
  M7 wraps the scheduler in `Arc<tokio::sync::Mutex<SlotScheduler>>`
  to serialize `ensure_loaded`. `used_bytes()`/`list_slots()` take
  `&mut self` because they prune dead slots first. The scheduler's
  `Slot` copy is authoritative for `last_used_at_unix_ms`/`pinned`:
  supervisor `set_state` stamps wall-clock time into its own copy,
  so after a successful start the scheduler overwrites
  `last_used_at_unix_ms` with the caller-supplied `now_ms`
  (deterministic LRU ordering in tests).
- **New errors.** `RuntimeError::BudgetExceeded { needed_bytes,
  allocatable_bytes, used_bytes }` and
  `RuntimeError::SlotNotFound { slot_id }` (from `pin` on an
  unknown id; `touch` returns `false` and `unload` returns
  `Ok(false)` for unknown ids instead). No new dependencies.

## M6 — verification results

```text
$ cargo test -p strixd-runtime
cargo test: 50 passed (2 suites, 0.43s)
$ cargo clippy --workspace --all-targets -- -D warnings
cargo clippy: No issues found
$ cargo fmt --all -- --check
(exit 0, no output)
$ cargo test --workspace
cargo test: 108 passed (11 suites, 0.47s)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok
```

New tests cover concurrent small slots (used-bytes sum, LRU-ordered
listing), LRU eviction of exactly the oldest unpinned slot (pid
reaped), pinned-oldest skipped, pinned-block `BudgetExceeded`
fields with zero evictions (all-pinned and partially-pinnable
atomic cases), need-over-allocatable rejection, idempotent reload
(same pid, updated `last_used`), `estimated_bytes` edges
(0/negative/`NaN`/infinite/overflow rejected, `0.5` GiB and `0.1`
GiB ceil), health-timeout leaving no slot with a succeeding retry,
unknown-slot operations plus unload reaping the pid, and a
`SIGKILL`-crashed slot being pruned so its budget is reusable.

## M7 — gateway proxy + auth: backend seam, env bootstrap, verification

- **Dependency verification.** No new crates were added to the
  workspace root: `reqwest` (workspace pin `0.12`, features
  `rustls-tls-native-roots`/`stream`/`json` — verified via
  `cargo search reqwest` → `0.13.5` latest, but the workspace
  deliberately stays on the `0.12.28` line because `0.13.x`'s
  `webpki-root-certs` is `CDLA-Permissive-2.0` and fails
  `deny.toml` licenses, see M4), `sha2 0.11` (→ `0.11.3`),
  `serde`, `thiserror`, `futures-util`, `tokio`, `tracing` were
  already workspace deps. `strixd-gateway` gained path deps on
  `strixd-core`, `strixd-runtime`, `strixd-store` and
  `publish = false` (required: `cargo-deny` `wildcards = "deny"`
  on internal path deps, IMPLEMENTATION_PROMPT Section 7
  gotcha 2). Gateway now resolves the same `reqwest 0.12.28`
  graph as the runtime, so `cargo deny check` stays clean with
  no `deny.toml` change.
- **Backend seam.** Routing is `Route` → `SlotBackend::ensure_loaded`
  → upstream HTTP. The `SlotBackend` trait uses boxed futures
  (`Pin<Box<dyn Future + Send>>`) so it is dyn-compatible as
  `Arc<dyn SlotBackend>` in `GatewayState`. Production uses
  `SchedulerBackend`, which maps a `Route` alias to its first
  `Recipe`, looks up the recipe and model path, allocates a
  loopback port per alias (sequential from 19000, wrapping at
  19999), and calls `SlotScheduler::ensure_loaded` with the
  M5/M6 health defaults (300s timeout, 1s interval — verified in
  `supervisor.rs` `SlotLaunch::new`). `touch` updates the slot's
  LRU timestamp after a served request.
- **Scheduler Send-gap workaround.** `SlotScheduler` is `!Send`
  because `SlotSupervisor` owns `Box<dyn EngineAdapter>` and the
  `EngineAdapter` trait (`adapters.rs:109`) has no `Send`/`Sync`
  supertraits — its `ensure_loaded` future cannot be `Send`,
  so it cannot run on axum worker tasks, and the scheduler cannot
  even be moved into a thread. `SchedulerBackend` therefore
  takes `budget` + `AdapterFactory` (both `Send`) and constructs
  `SlotScheduler` inside a dedicated `strixd-scheduler` worker
  thread running its own current-thread runtime, processing
  ensure/touch commands over a `tokio` mpsc channel. Gateway
  handler futures only send commands and await oneshot replies.
  Adding `Send + Sync` to `EngineAdapter` in a later milestone
  would let this collapse to `Arc<Mutex<SlotScheduler>>`.
- **Proxy semantics.** The request body is forwarded byte-for-byte
  (raw `Bytes` passthrough; only `model`/`stream` are read for routing)
  to `{target}/v1/chat/completions` or
  `{target}/v1/responses`; `stream: true` bodies stream back via
  `Body::from_stream` over `reqwest`'s `bytes_stream` with
  `text/event-stream` + `no-cache` headers; non-streaming bodies
  are buffered. Upstream error statuses forward their status and
  body verbatim (tested with `429`). Unknown model → `404`
  `{error:{message,type:"invalid_request_error",code:"model_not_found"}}`;
  backend failure (`BudgetExceeded`, health, spawn) → `503`
  `code:"backend_unavailable"`. The upstream client follows no
  redirects (`Policy::none()`), uses a 10s connect / 30s read-idle
  timeout and no total timeout, and upstream base URLs are
  validated as `https` or loopback `http` before joining.
- **Auth.** `validate_bind_auth` refuses startup for
  non-loopback binds (`0.0.0.0`, `192.168.1.5`, …) with no
  enabled API key and no UI token; loopback (`127.0.0.0/8`,
  `::1`) always passes. Middleware applies to `/v1/*` only:
  loopback binds pass through; non-loopback requires
  `Authorization: Bearer <key>` — the presented key is
  `SHA-256`-hex hashed and compared against every stored hash
  with no early exit (position does not leak through timing);
  the UI token is also accepted as a bearer credential for M7.
  `/healthz` stays public. An optional `Store` handle enables
  store-backed lookup via `get_api_key_by_hash` (disabled keys
  rejected, store errors fail closed to `401` + `warn`).
- **Env bootstrap (M7 only).** `STRIXD_API_KEYS` (comma-separated
  plaintext, hashed at load via `sha2`; bare/`inference:` entries are
  inference-scoped, `admin:<key>` entries are admin-scoped for
  management/WebUI/`/mcp/admin`, #267) and `STRIXD_UI_TOKEN` seed the
  in-memory key set; malformed/duplicate entries fail startup loudly.
  The CLI `serve` arm builds state via `env_state(bind)` (single
  source of truth: `serve(state)` validates and binds from the same
  state; construction itself rejects keyless non-loopback binds) with
  no routes/recipes (`UnavailableBackend`; any model `404`s at the
  route check, models `[]`). The previous `build_router()` signature
  is preserved (health-only stub) for compatibility.
- **Smoke check.** `cargo run -p strixd-cli -- serve --bind
  0.0.0.0:18099` (no keys env) exits with
  `Error: gateway config: non-loopback bind 0.0.0.0:18099
  requires at least one API key or a UI token; refusing to
  start without bearer auth`
  — the hard rule (never bind `0.0.0.0` without bearer auth)
  holds end-to-end. `doctor --json` regression prints valid JSON.
- **Review fixes.** `SchedulerBackend` drop now drains gracefully
  via a helper-thread blocking send (a plain `try_send` on a full
  channel deadlocked `join()`); request bodies forward as raw
  bytes (only `model`/`stream` parsed for routing), with an
  explicit 2 MiB `DefaultBodyLimit`; `Bearer` scheme matching is
  case-insensitive; upstream `Authorization` is forwarded
  verbatim (targets are operator-configured loopback).
- **M9 follow-ups.** Store-backed wiring (API keys, routes,
  recipes + model paths from `strixd-store`/config into
  `SchedulerBackend`), UI-token enforcement on management
  routes (`/api/v1/*`), and an `EngineAdapter: Send + Sync`
  cleanup to drop the scheduler worker thread.

## M7 — verification results

```text
$ cargo test -p strixd-gateway
cargo test: 20 passed (3 suites)
$ cargo clippy --workspace --all-targets -- -D warnings
cargo clippy: No issues found
$ cargo fmt --all -- --check
(exit 0, no output)
$ cargo test --workspace
cargo test: 128 passed (12 suites)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok
$ cargo run -p strixd-cli -- doctor --json
(valid JSON, ok=false on this non-AMD dev host — regression pass)
```

New tests cover `/v1/models` alias listing, non-streaming proxy
(body forwarded verbatim, asserted against what the mock upstream
received), streaming `SSE` passthrough (content type + chunk
contents), unknown-model `404` shape, backend-failure `503`,
`/v1/responses` passthrough, upstream-error forwarding (`429`),
non-loopback auth (no header `401`, wrong key `401`, right key
`200` with the known `sha256("secret")` vector, `/healthz` public
without a key), loopback unauthenticated access, and
`validate_bind_auth` for loopback / wildcard / LAN binds with and
without credentials.

## M8 — Anthropic `/v1/messages`: routing, error envelope, translator

- **Routing.** `POST /v1/messages` is registered inside the same
  auth-layer scope as the other `/v1/*` routes. The handler parses
  only `model`/`stream` (plus the parsed body the translator
  reuses) from the raw bytes, checks the `Route` alias exists,
  calls `SlotBackend::ensure_loaded`, then branches on
  `strixd_runtime::supports_native_anthropic(engine)` — the
  canonical M5 roster (`project-maya`, `crucible-strix-halo`
  native; `libosmos`, `gufo`, `llama-cpp` translated). The M5
  `gufo` discrepancy (upstream docs claim native `/v1/messages`)
  is unchanged: the roster wins, so `gufo` requests translate.
- **Error envelope decision.** Gateway-generated errors on
  `/v1/messages` use the `Anthropic` envelope
  `{type:"error",error:{type,message}}` (`not_found_error` for
  unknown models, `invalid_request_error` for bad bodies,
  `api_error` for backend/upstream failures,
  `authentication_error` when the shared auth middleware rejects
  a `/v1/messages` request). The `OpenAI` routes keep the
  `OpenAI` `{error:{message,type,param,code}}` envelope
  byte-identically. Upstream error statuses/bodies still forward
  verbatim in both native and translated modes, so an upstream
  `OpenAI`-shaped error body reaches a translated client as-is —
  documented limitation, matching the M7 passthrough rule.
- **Refactor.** `proxy_to_upstream` now delegates sending to
  `send_upstream_bytes(state,target,path,raw,headers)` (base-URL
  validation, `Authorization` forwarding, transport) and keeps its
  streaming/buffering tail unchanged; the `OpenAI` routes use it
  directly, and native `Anthropic` passthrough (`proxy_native`)
  uses it too but maps transport failures to the `Anthropic`
  envelope (the shared `OpenAI` mapper would be unparseable by
  `Anthropic` SDKs). No new dependencies (`serde_json` was already
  present); `publish = false` unchanged.
- **Request translation (`Anthropic` -> `OpenAI`).**

  | Anthropic | OpenAI |
  | --- | --- |
  | `model`, `max_tokens`, `temperature`, `top_p`, `stream` | passed through when present |
  | `stop_sequences` | `stop` |
  | `system` string / text blocks | first `system` message (blocks joined with `\n`) |
  | string content | `{role, content}` unchanged |
  | text blocks (pure) | `content` string joined with `\n` |
  | text + image blocks | content parts; `image` (`base64`/`url` source) -> `image_url` (`data:<media>;base64,<data>` or the URL) |
  | `tool_use` (assistant) | `tool_calls[{id,type:function,function:{name,arguments}}]` (`arguments` = JSON string of `input`); preceding text becomes `content` (`null` when none) |
  | `tool_result` (user) | `role:tool` message (`tool_call_id`, text joined with `\n`), flushed in order |
  | `tools[{name,description,input_schema}]` | `tools[{type:function,function:{name,description,parameters:input_schema}}]` |
  | `tool_choice` `auto`/`any`/`tool`/`none` | `"auto"` / `"required"` / `{type:function,function:{name}}` / `"none"` |

- **Response translation (`OpenAI` -> `Anthropic`, non-stream).**
  `content` string -> one `text` block (empty omitted);
  `tool_calls` -> `tool_use` blocks (`input` = parsed `arguments`,
  `{}` on parse failure); usage `prompt_tokens`/`completion_tokens`
  -> `input_tokens`/`output_tokens`; `finish_reason`
  `stop`/`tool_calls`/`length`/other ->
  `end_turn`/`tool_use`/`max_tokens`/`end_turn`.
- **Streaming translation.** `AnthropicStreamTranslator`
  (`push_openai_chunk`/`finish`, pure and golden-tested) emits
  `message_start` (id/model/usage from the first chunk),
  `content_block_start`/`delta`/`stop` per block (`text_delta`,
  `thinking_delta`, `input_json_delta`), `message_delta` deferred
  to `finish()` (so trailing usage-only chunks count), and
  `message_stop` at `[DONE]`/`finish()`. Tool
  argument fragments arriving before the tool `id`/`name`
  (`llama.cpp` chunking) are buffered and flushed on block open.
  The HTTP layer buffers partial `SSE` lines across transport
  chunks before feeding the translator.
- **Known lossy edges (honest list).** (1) Request `thinking` /
  `redacted_thinking` blocks are dropped on the translated path —
  `OpenAI` chat completions cannot represent them (best-effort
  lossless applies to system/tool/usage, not thinking). (2)
  Response `thinking` blocks carry no `signature` (the `OpenAI`
  upstream sends none). (3) Upstream message `id` passes through
  verbatim (`chatcmpl-...`, not re-prefixed `msg_...`); only a
  missing id falls back to `msg_unknown`. (4) `tool_result`
  `is_error` and non-text tool-result parts (e.g. images) have no
  `OpenAI` `tool`-message representation and are dropped. (5)
  Parallel interleaved tool streams re-open blocks best-effort;
  sequential tool calls (the observed shape) are exact.

## M8 — verification results

```text
$ cargo test -p strixd-gateway
cargo test: 40 passed (4 suites)
$ cargo clippy --workspace --all-targets -- -D warnings
cargo clippy: No issues found
$ cargo fmt --all -- --check
(exit 0, no output)
$ cargo test --workspace
cargo test: 148 passed (13 suites)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok
```

New tests: 11 golden unit tests in `anthropic.rs` (system string/
blocks, tool_use+tool_result, tools+tool_choice `any`/`tool`,
image blocks, thinking-drop, non-stream text+tool+usage+`length`,
reasoning blocks, multi-chunk text/tool streaming, thinking
streaming, buffered tool args) and 6 integration tests in
`tests/anthropic.rs` (native verbatim + native `SSE` passthrough
via mock upstream, translated non-stream and streaming for the
`LlamaCpp` target asserting both the upstream-received
`/v1/chat/completions` body and the client-visible `Anthropic`
shape, unknown-model `Anthropic` `404`, non-loopback auth on
`/v1/messages`). The 20 pre-existing M7 gateway tests stay green
unweakened.

## M9 — management API, telemetry `SSE`, SPA fallback, CLI clients

- **Endpoints (`crates/strixd-gateway/src/api.rs`, all under
  `/api/v1`, JSON error envelope `{error:{message,type,code}}`,
  `201` creates / `400` validation / `404` not found / `409`
  duplicate route / `503` unconfigured):**
  `GET /health` (`{status,service,version,embedded_ui}`, distinct
  from the public `/healthz` probe, which is unchanged);
  `GET /doctor` (verbatim `strixd_sysfs::doctor` report, `200`
  even when checks fail); `GET /telemetry/stream` (`SSE`
  `data: {TelemetrySnapshot JSON}` per tick, default interval
  `2s`, never panics without an AMD card — all-`None` snapshot);
  `GET /slots`, `POST /slots/{id}/pin {pinned}`,
  `DELETE /slots/{id}` (unload), `GET /slots/{id}/logs`
  (`{slot_id,lines}`); `GET /recipes`; `GET /runners`
  (`503 runners_not_configured` until a registry URL is set via
  `GatewayState::with_runners_url` / `STRIXD_RUNNERS_URL`;
  `?engine=` filters by `Engine`, `?channel=nightly|verified`
  keeps only entries with a release on that `Channel`, other
  values `400`); `GET|POST /routes` + `GET /routes/{alias}`;
  `GET|POST /downloads`; chats (`POST/GET/GET{id}/DELETE{id}`,
  `GET|POST /chats/{id}/messages`); prompts
  (`POST/GET/GET{id}/PUT{id}/DELETE{id}`, `PUT` is
  fetch-merge-save where absent fields keep their values);
  benchmarks (`POST/GET/GET{id}/DELETE{id}`, `report_json`
  accepts a string or any `JSON` value, stored as compact text).
- **Auth.** The M7 bind-aware middleware now also wraps
  `/api/v1/*`: loopback open, non-loopback requires a bearer API
  key (in-memory or store-backed) — and, as in M7, the UI token
  is accepted as a bearer credential on the API too
  (`presented_key_valid`); a dedicated UI-token scheme remains
  an M10 refinement. `/healthz` and the SPA shell stay public.
- **State additions.** `GatewayState` gains `config:
  StrixdConfig`, `sysfs_roots: SysfsRoots {sys,dev,opt,
  proc_status,group}` (real `/sys,/dev,/opt,/proc/self/status,
  /etc/group` by default; builders `with_config`,
  `with_sysfs_roots`, `with_telemetry_interval` — zero clamps to
  `10ms` — and `with_runners_url`), plus shared
  `Arc<Mutex<Vec<Route>>>` routes: axum clones state per request,
  so a plain `Vec` snapshot would hide runtime route creations
  from later requests (and from `/v1/models`, which now lists
  runtime routes — covered by a test).
- **In-memory routes caveat.** `POST /api/v1/routes` is runtime
  state only: the M2 schema has no routes table, routes reset on
  restart, and nothing is persisted. The handler also registers
  the route with the `SlotBackend` (`add_route`, worker command
  for `SchedulerBackend`) so a runtime route can actually proxy;
  `Slot` pin/unload/logs likewise act on the live scheduler.
- **Slot backend seam.** `SlotBackend` gains default-empty
  `list_slots` / `pin_slot` (`Ok(false)` = unknown id) /
  `unload_slot` / `slot_logs` (`GatewayError::SlotNotFound` =
  `404`) / `recipes` / `add_route`, so `UnavailableBackend` and
  existing mocks compile unchanged. `SchedulerBackend`
  implements them as worker commands; its `Recipe` catalog is a
  sorted snapshot taken at construction. Logs for
  starter-owned `Slot`s are served by the new
  `SlotControl::Logs` channel in `strixd-runtime`
  (`SlotScheduler::logs_for`, bounded `recv_timeout` on the
  scheduler worker thread — the same shape `Poll` already used;
  still-starting slots yield `[]`).
- **Downloads.** `POST /downloads {source, dest_path?, sha256?,
  tier?, recipe_id?}` validates that `dest_path`, when present,
  is a plain file name, resolves the destination through
  `TierStoreManager` (`tier: model_dir` default,
  `nvme_tier_dir` optional; `hf://` sources go through
  `hf_resolve_url`), inserts a `pending` row, returns `201`
  with that row, and spawns the downloader fire-and-forget with
  the draft: the row is the source of truth (`downloading` ->
  `complete`/`failed`, progress persisted by the downloader).
  `GET /downloads` lists rows. No/still-absent store = `503
  store_not_configured` on every store-backed endpoint.
- **Store error mapping.** Benchmark `NaN` never reaches the
  store over `JSON` (a raw `NaN` literal is invalid `JSON` and
  fails body parsing with `400`; non-finite parsed values are
  also rejected `400` in the handler, and the store's
  `InvalidBenchmarkMeasurement` is mapped to `400` as a
  backstop). Chat-message inserts go straight to the store so
  the foreign key rejects orphans: mapped to `400
  foreign_key_violation` (no existence pre-check).
- **SPA fallback.** Unmatched `GET`s outside `/api/` and `/v1/`
  serve the embedded `index.html`; `/assets/{*}` serves the
  embedded file by extension MIME type or a JSON `404`;
  `/api/v1/unknown` (and `/v1/unknown`) are JSON `404`, never
  the index; non-`GET` SPA paths are `404`. `web/dist` is
  embedded at compile time (`rust-embed`, already wired in M7):
  the local dev build exists; CI's rust job does NOT build `web`
  first (separate job/runner), so a fresh checkout embeds only
  `.gitkeep` and serves the explicit 503 `embedded_ui_missing`
  (the SPA test accepts either contract hermetically);
  `.gitkeep` untouched and no `dist` output staged.
- **CLI clients (`crates/strixd-cli`).** Global `--api-url`
  (default `http://127.0.0.1:8080`) and `--token` (default: first
  `admin:` entry of `STRIXD_API_KEYS`, else its first entry) apply to
  the new client
  subcommands: `models` (`GET /v1/models`), `runners
  [--channel] [--engine]`, `slots list|unload <id>|pin <id>
  [--pinned|--unpinned]` (plain `pin <id>` pins; `--unpinned`
  unpins; both flags together is an error), `routes
  list|create --alias <a> --recipe <r>...`, and `bench <alias>
  [--prompt] [--engine] [--max-tokens N]`. `bench` streams
  `/v1/chat/completions`, measures time-to-first-token (first
  non-empty chunk) and total time, prints both plus a token
  estimate, then posts the benchmark record. Token counts use
  the documented chars/4 heuristic (output chars / 4, ceil) —
  figures are estimates, not tokenizer counts (a loopback smoke
  run against a fake upstream printed the expected huge
  loopback tok/s, which is arithmetically honest for `1.2ms`).
  Errors exit `1` with the status and body.
- **`serve` wiring.** `serve` now loads the config file
  (refusing a corrupt config instead of silently defaulting),
  opens the store at `$XDG_DATA_HOME/strixd/strixd.db` (or
  `~/.local/share/strixd/strixd.db`), and builds a
  `SchedulerBackend` from the configured `MemoryBudget` with
  an empty `Recipe`/model-path catalog and no routes (runtime
  routes are created via the API; catalog loading lands in a
  later milestone). Registry URL from `STRIXD_RUNNERS_URL`.
- **Dependencies.** No new crates: gateway gains only the
  `strixd-sysfs` path dep (`publish = false` already set); CLI
  gains workspace `reqwest`/`futures-util` and path deps on
  `strixd-runtime`/`strixd-store` for `serve` wiring
  (`cargo info reqwest@0.12.28` re-verified; the workspace pin is
  unchanged, see the M4 entry). `Cargo.lock` diff is edge-only.
  Synchronous `sysfs` reads in the `doctor`/telemetry handlers
  are short reads kept off `spawn_blocking` for M9 simplicity
  (documented in `api.rs`).

## M9 — verification results

```text
$ cargo test -p strixd-gateway
cargo test: 52 passed (5 suites)
$ cargo test --workspace
cargo test: 167 passed (14 suites)
$ cargo clippy --workspace --all-targets -- -D warnings
cargo clippy: No issues found
$ cargo fmt --all -- --check
(exit 0, no output)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok
$ cargo machete
cargo-machete didn't find any unused dependencies in this directory. Good job!
$ cargo run -p strixd-cli -- --help
Commands: serve, doctor, setup, models, runners, slots, routes, bench, help
```

New tests: 12 integration tests in `tests/api.rs` (health
shape, doctor pass/fail temp fixtures, telemetry first `SSE`
frame on a missing card aborting after one event, slots
list/pin/unload/logs + recipes via `MockBackend` fixtures,
runners `503` + `?engine=`/`?channel=` filters against a
loopback manifest mock, routes create/list/get/duplicate-`409`
with `/v1/models` visibility, downloads `503`-without-store and
a store-backed kick-off reaching `complete` with the file on
disk in the tier root, chats CRUD + FK `400` + cascade delete,
prompts CRUD with fetch-merge `PUT`, benchmarks CRUD + raw
`NaN` `400`, the SPA fallback matrix including a real embedded
asset discovered from `web/dist/assets` at test time, and
non-loopback API auth: no key `401`, wrong key `401`, API key
and UI-token bearers `200`, loopback open), 1 runtime test
(`logs_for` unknown/starter-owned), and 4 CLI unit tests
(token resolution, chars/4 estimate, `SSE` content extraction,
data-db path). `MockBackend` gained `with_slots` /
`with_logs` / `with_recipes` builder fixtures on its existing
constructors (no existing test constructions changed). Manual
smoke against a live `serve` (temp `XDG` dirs): `/api/v1/health`
`200`, `models`/`routes list|create`/`slots list` round-tripped,
`runners` and `bench` (no loaded recipe) reported readable
`503` errors with exit `1`, and `bench` against a fake upstream
gateway printed metrics and posted its benchmark record.

## M10 — WebUI core views: API inventory, budget-bar and token decisions

All field names below were read from the Rust structs, never guessed.
Endpoints used (`crates/strixd-gateway/src/api.rs` router `74-88`):
`GET /api/v1/doctor` (verbatim `DoctorReport`, handler `216-234`);
`GET /api/v1/telemetry/stream` (`SSE` `data: {TelemetrySnapshot JSON}`
per tick, `236-271`); `GET /api/v1/slots` (`273-275`),
`POST /api/v1/slots/{id}/pin {pinned}` -> `{id,pinned}` (`277-292`),
`DELETE /api/v1/slots/{id}` -> `{id,unloaded}` (`294-300`),
`GET /api/v1/slots/{id}/logs` -> `{slot_id,lines}` (`302-307`);
`GET /api/v1/recipes` (`309-311`); `GET /api/v1/runners` (`319-383`,
`?channel=nightly|verified`, `?engine=`, `503 runners_not_configured`
when no registry URL is set); `GET|POST /api/v1/routes`
(`385-429`, request `{alias,recipe_ids}` at `400-403`, `201` on
create, server validation/duplicate messages surfaced verbatim);
`GET /api/v1/downloads` (`446-458`, row shape from `download_json`
`431-444`: `id,recipe_id,source,dest_path,total_bytes,downloaded_bytes,
sha256,state,created_at,updated_at`). Errors use the
`{error:{message,type,code}}` envelope (`api_error`, `118-127`); the
client throws `Error` with that `message`.
Struct shapes: `DoctorReport{checks,ok,amd_card}` and
`DoctorCheck{name,status,detail}` with `status` serialized
`pass|warn|fail` (`crates/strixd-sysfs/src/lib.rs:210-255`);
`TelemetrySnapshot` all-`Option` fields serialized as `null`
(`gpu_busy_percent,vram_used_bytes,gtt_used_bytes,
edge_temp_millicelsius,vram_total_bytes,gtt_total_bytes,
junction_temp_millicelsius,sclk_mhz`, `strixd-sysfs/src/lib.rs:18`);
`Slot{id,recipe_id,engine,state,pinned,estimated_ram_bytes,pid?,
last_used_at_unix_ms}` with kebab-case `Engine` and snake_case
`SlotState` (`crates/strixd-core/src/lib.rs:18,712,725`);
`Recipe{...,memory{estimated_ram_gib,min_host_ram_gib},artifacts[]}`
with `ArtifactTier` `model_dir|nvme_tier_dir`
(`strixd-core/src/lib.rs:503,511,563,580`); `Route{alias,recipe_ids}`
(`strixd-core/src/lib.rs:775`); `RunnerManifest{schema,rocm_base,
runners[]}` entries `{id,engine,upstream_repo,configuration,
recipe_dir,channels{nightly,verified}}`, releases
`{version?,url?,sha256?}` or `null`
(`strixd-core/src/lib.rs:346,414,426`).

- **Memory Budget bar decision (no invented number).** Verified by
  grep: `api.rs` exposes no budget/`allocatable` field and
  `DoctorReport` has none either; `MemoryBudget` exists only in
  config (`strixd-core/src/lib.rs:90-127`). The Dashboard therefore
  shows the estimated total (`sum(Slot.estimated_ram_bytes)`) plus
  Slot count and honest text that a used-versus-total bar is
  unavailable until the API exposes the ceiling.
- **Token storage decision.** The Routes & API view stores a bearer
  token in `localStorage` under `strixd-token`; `web/src/api.ts`
  attaches `Authorization: Bearer <token>` when present and stays
  header-free otherwise (loopback binds are open). `EventSource`
  cannot set headers, so telemetry needs a loopback bind — stated
  in the UI. Save/clear helpers are used by that view only.
- **Runners native/container note.** `RunnerEntry` carries no
  execution-mode field, so the view makes no native/container
  claim per entry and says so; the Channel toggle filters both
  server-side (`?channel=`) and client-side by release presence
  (`filterRunnersByChannel`, unit-tested). UI labels use only the
  GLOSSARY terms (Engine, Runner, Recipe, Slot, Route, Channel,
  Memory Budget, Tier Store).
- **Logs auto-scroll.** Implemented as a callback `ref` that scrolls
  to the bottom on each commit when the auto-scroll checkbox is on
  (default on): Biome's `useExhaustiveDependencies` rejects a
  `useEffect` whose only trigger is the `lines` value it does not
  read, and the callback ref needs no dependency list.
- **Fallow unused-type fix.** Eight exported types with no external
  consumers (`DoctorCheck`, `DoctorSeverity`, `SlotLogs`, `Recipe`,
  `Route`, `RunnerRelease`, `RunnerChannels`, `RunnerManifest`) had
  their `export` keyword removed instead of any `.fallowrc.json`
  change; views infer those shapes from the client return types.
  Pure helpers (`formatBytes`, `percentUsed`, `doctorSeverity`,
  `failingChecks`, `filterRunnersByChannel`, `parseRecipeIds`,
  `totalEstimatedBytes`, `hasActiveDownloads`, `formatTemp`,
  `shortDigest`) are all used by views and unit-tested in
  `App.test.tsx` (11 tests); `formatMemoryGiB` stays exported from
  `App.tsx` for the pre-existing test.

## M10 — verification results

```text
$ (cd web && bun run lint)
$ bunx --bun @biomejs/biome check .
Checked 11 files in 18ms. No fixes applied.
$ (cd web && bun test)
 11 pass
 0 fail
 37 expect() calls
$ (cd web && bun run build)
✓ 76 modules transformed.
dist/index.html                   0.47 kB │ gzip:  0.32 kB
dist/assets/index-DuV7L1bu.css   12.71 kB │ gzip:  3.56 kB
dist/assets/index-Byy10cL6.js   294.80 kB │ gzip: 89.47 kB
✓ built in 475ms
$ (cd web && fallow dead-code --no-cache)
✓ No issues found (0.01s)
$ cargo test --workspace
test result: ok. (all suites; exit 0)
$ git checkout HEAD -- web/dist/.gitkeep
$ git status --short
 M web/src/App.test.tsx
 M web/src/App.tsx
?? web/src/api.ts
?? web/src/views.tsx
```

(`.opencode/` is untracked harness state and was never staged; no
`web/dist` changes are tracked. Rust sources untouched.)

## M11 — WebUI Chat, Prompt Library & Benchmark Suite + gate report

CONTRACT: strixd.verified-gate.v1 mirrors sibling validate-gate-report.py — no sibling change needed.

- **Gate contract (verified from the sibling, read-only).**
  `Heretek-AI/strixd-runners/scripts/validate-gate-report.py` requires
  `schema == "strixd.verified-gate.v1"`, `runner_id`, `result`
  (`pass`|`fail`, promotion refuses anything but `pass`), `sha256`
  (64 lowercase hex) and `version`; optional `url` (valid https,
  must equal the nightly entry when present there), `hardware`
  (object), `evaluated_at` (`RFC 3339` with offset) and `metrics`
  (free-form object); unknown keys are ignored. The sibling
  `.github/workflows/promote-verified.yml` additionally requires
  `result == pass` and `sha256`/`version`/`url` equal to the
  current nightly entry. The new gateway endpoint emits exactly
  that document — no sibling file was changed.
- **Gateway (`POST /api/v1/benchmarks/gate-report`, `api.rs`).**
  Validates `runner_id`/`version` (non-empty, no whitespace),
  `sha256` (64 lowercase hex — uppercase/mixed rejected `400`,
  never normalized), `result` enum, `url` when present (https +
  non-empty host, mirroring the sibling validator's host rule,
  including `[ipv6]` and `:port` authorities), and `hardware`/
  `metrics` as objects when present. Returns the canonical
  document (`200`); `evaluated_at` is `now` formatted as
  `RFC 3339` UTC with `+00:00` offset by a dependency-free
  civil-from-days formatter (`format_rfc3339_utc`, unit-tested at
  epochs 0, 2000-01-01, 2023-11-14T22:13:20, leap day
  2024-02-29, and 2026-12-21T09:00:00). The document is an export
  artifact, not a store row: when a store is configured **and** an
  engine is known (request `engine` field, else `metrics.engine`),
  a benchmarks row is also inserted with `report_json` set to the
  serialized document and numeric fields lifted from `metrics`
  when finite/valid; with no store or no engine the row is
  skipped and the document is still returned. No new Rust
  dependencies. Chat needs no new proxy: `POST /v1/chat/completions`
  (and `/v1/messages`) already exist from M7/M8.
- **Web client (`web/src/api.ts`).** Typed CRUD mirroring the M9
  handler JSON (`chat_json`/`message_json`/`prompt_json`/
  `benchmark_json` field names verbatim): `createChat`, `listChats`,
  `getChat`, `listMessages`, `postMessage`, `deleteChat`, prompt
  CRUD (`createPrompt`/`listPrompts`/`getPrompt`/`updatePrompt`/
  `deletePrompt`), `listBenchmarks`, `createBenchmark`,
  `createGateReport`. `streamChatCompletion` posts bearer-auth
  (stored token, like `request`) streamed completions, parses
  `SSE` client-side via the incremental `SseDeltaParser` (chunk
  boundaries may split a `data:` line; `[DONE]`/malformed lines
  ignored), supports `AbortSignal`, and falls back to one
  non-stream request when the response is JSON/no-body or the
  stream fails before any content (never after partial content).
  Pure helpers (all used by the views and unit-tested):
  `estimateTokens` (chars/4 ceil over code points, matching the
  CLI bench), `summarizeBenchmark`, `exportChatMarkdown`
  (`# title`, metadata list, `## <role>` sections, trailing
  newline), `exportChatJson` (`{chat, messages}`),
  `validateGateReportPayload` (client mirror of the gateway
  rules), `buildSystemMessage` (Prompt Library `system_prompt`,
  else body).
- **Chat view.** Sidebar (create/select/delete with inline
  confirm), Route picker synced from the chats' stored
  `route_alias`, Prompt Library system-prompt selector (plus
  "Use in Chat" hand-off via App-level pending-prompt state).
  On send: the user message is persisted first, the reply
  streams with incremental append, and the assistant message is
  saved only on completion — backend errors (inline, role
  `alert`) and stopped/empty replies are never saved. Stop uses
  an `AbortController`. Markdown/JSON export downloads the
  persisted thread.
- **Prompt Library view.** CRUD list with body/system previews,
  create/edit form (`getPrompt` loads the edit target; `PUT`
  fetch-merge semantics respected), inline delete confirm, and
  "Use in Chat" (sets the pending prompt and navigates to Chat).
- **Benchmark Suite view — measurement honesty.** TTFT
  (request start to first delta) and total time are *measured*
  with `performance.now()`. Output tok/s is an *estimate*:
  token count uses the documented chars/4 heuristic over the
  full output, divided by the decode window (total minus TTFT);
  the UI labels it "estimate" everywhere and stamps
  `heuristic: "chars/4"` into the stored `report_json`. Prefill
  tok/s is deliberately **not** derived from TTFT (TTFT already
  includes queueing + prefill): WebUI runs store `prefill_tok_s`
  empty, and the results table shows `—` for it (values posted
  by other clients still display). Peak GTT/VRAM sampling: the
  view opens its own `GET /api/v1/telemetry/stream`
  `EventSource` for the duration of the run and keeps the maxima
  of the `gtt_used_bytes`/`vram_used_bytes` fields across the
  frames received (2s tick); peaks between frames are not
  captured, and the UI says so. A benchmark row is posted at the
  end, and also on failure (with `failed: <error>` in `notes`).
  Side-by-side comparison selects two rows (checkboxes) and
  shows per-metric values with a signed B−A delta column.
- **Gate export flow.** The Runner select lists only manifest
  entries with a populated nightly release carrying version +
  SHA-256 (plus `rocm_base` when populated, matching the
  sibling validator's alias handling); version/SHA-256/URL are
  read-only from that nightly entry. `result` is an explicit
  Pass/Fail choice (no default, no auto-pass from run success)
  with a warning when Pass is selected ("only export Pass for
  gate-verified runs"). Client-side validation mirrors the
  gateway; on success the canonical JSON is downloaded as
  `gate-report-<runner_id>.json` and previewed. Metrics (from
  the last successful run this session, incl. the chars/4
  heuristic label) and its engine are attached when available.
- **Biome quirks found.** (1) `noExcessiveCognitiveComplexity`
  (warn, max 15) forced real decomposition (`ChatSidebar`/
  `ChatThread`/`performChatSend`/`finishChatSend`, `useBenchmarkRun`
  helpers, `BenchmarkRunPanel`/`PastBenchmarksPanel`/
  `GateReportPanel` + gate subcomponents) rather than three
  large view functions. (2) `biome check --write` organize-imports
  rewrote `summarizeBenchmark` as a *type* import (it is used via
  `ReturnType<typeof …>`), which then broke `tsc`
  (`TS1361: 'summarizeBenchmark' cannot be used as a value`);
  the import stays a value import and plain `bun run lint`
  (check, no `--write`) is clean. (3) `aria-label` on a plain
  `div` is an a11y error; the message thread is a `section`.

## M11 — verification results

```text
$ (cd web && bun run lint && bun test && bun run build && fallow dead-code --no-cache)
$ bunx --bun @biomejs/biome check .
Checked 11 files in 37ms. No fixes applied.
$ bun test
 26 pass
 0 fail
 91 expect() calls
$ bun run build
✓ 76 modules transformed.
dist/index.html                   0.47 kB │ gzip:  0.33 kB
✓ built in 527ms
$ fallow dead-code --no-cache
✓ No issues found (0.03s)
$ cargo test -p strixd-gateway
cargo test: 60 passed (5 suites, 0.25s)
$ cargo clippy --workspace --all-targets -- -D warnings
cargo clippy: No issues found
$ cargo fmt --all -- --check
(exit 0, no output)
$ cargo test --workspace
cargo test: 175 passed (14 suites, 0.72s)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok (exit 0; pre-existing duplicate/license warnings only)
$ cargo machete
cargo-machete didn't find any unused dependencies in this directory. Good job!
$ git checkout HEAD -- web/dist/.gitkeep
```

New tests: 4 gateway integration tests (`gate_report_*`: exact
document keys with and without optionals, uppercase/short SHA +
bad URL + bad result/result-enum/whitespace/non-object metrics
`400`s, no-store document still returned, store+`metrics.engine`
row persistence with parseable `report_json`), 2 gateway unit
tests (known-epoch `RFC 3339` formatting, https host rules), and
15 web tests appended in `App.test.tsx` (exact Markdown export,
JSON shape, chars/4 estimate incl. code points, TTFT/decode
partitioning at fixed timestamps incl. no-token and zero-decode
edges, gate-payload validation mirror, `SSE` parser across split
chunks/`[DONE]`/malformed/CRLF/flush, system-message
construction). No new Rust or web dependencies; M10 views are
behaviorally untouched (imports/nav only). `.opencode/` was
never staged and `web/dist` output is untracked (`.gitkeep`
restored).

## M12 — nfpm install verification (pinned, SHA-256 checked)

`go version` is present (`go1.27.5 linux/amd64`), but the pinned
download was used instead of `go install ...@latest` so the local
tool exactly matches the release workflow and the sibling
`strixd-runners` nightly install (same version + hashes, read from
`../strixd-runners/.github/workflows/nightly-build.yml:158-185`):

```text
$ uname -m
x86_64
$ NFPM_VERSION=2.49.2
  asset="nfpm_${NFPM_VERSION}_Linux_x86_64.tar.gz"
  sum="494554fc9105c0bcea5c5e8e6cb9b4ac155ff5b22f27501c9e9e8d8803ca1c15"
  url="https://github.com/goreleaser/nfpm/releases/download/v${NFPM_VERSION}/${asset}"
$ curl -fsSL --proto '=https' --proto-redir '=https' --max-time 120 -o "$tmp/nfpm.tar.gz" "$url"
$ printf '%s  %s\n' "$sum" "$tmp/nfpm.tar.gz" | sha256sum -c -
/tmp/opencode/nfpm-install.XXXXXX/nfpm.tar.gz: OK
$ tar -xzf "$tmp/nfpm.tar.gz" -C "$tmp" nfpm && install -m 0755 "$tmp/nfpm" /tmp/opencode/bin/nfpm
$ /tmp/opencode/bin/nfpm --version
GitVersion:    2.49.2
GitCommit:     5614537372de80eba1476714a92af5cbb3ff5c46
GoVersion:     go1.27.5
Platform:      linux/amd64
$ sha256sum /tmp/opencode/bin/nfpm
d2291ef61f8547f891becf122e223baf843e3ac95d94237fe2a33888f0fdaeae  /tmp/opencode/bin/nfpm
```

No `sudo` used locally (user tooling under `/tmp/opencode/bin`);
the release workflow installs the same pinned tarball to
`/usr/local/bin` on the runner. `actionlint --version` ->
`1.7.12` (verified). Exact `nfpm pkg` flags (never guessed):

```text
$ nfpm pkg --help
USAGE
  nfpm package [--flags]
FLAGS
  -f --config    Config file to be used (nfpm.yaml)
  -h --help      Help for package
  -p --packager  Which packager implementation to use [apk|archlinux|deb|ipk|msi|msix|rpm|srpm]
  -t --target    Where to save the generated package (filename, folder or empty for current folder)
```

## M12 — nfpm version-expansion bug found and fixed (`packaging/nfpm.yaml`)

The manifest shipped `version: "${STRIXD_VERSION:-0.1.0}"`. Verified
experimentally with `nfpm` 2.49.2 (`STRIXD_VERSION=9.9.9-test1` in
throwaway configs): `${STRIXD_VERSION}` and `$STRIXD_VERSION`
expand, but the shell `:-default` syntax does **not** — the
result sanitizes to an invalid version and `nfpm` silently falls
back to `0.0.0~rc0` in the `.deb` `control` file (reproduced with
the shipped manifest at `STRIXD_VERSION=0.1.0-test.1` ->
`Version: 0.0.0~rc0`). Unset `${STRIXD_VERSION}` also yields
`0.0.0~rc0`, so callers **must** set `STRIXD_VERSION` (the release
workflow sets it from the tag and now fail-fasts on empty
`RELEASE_VERSION`/`STRIXD_VERSION` before invoking nfpm). Fix:
`version: "${STRIXD_VERSION}"` plus a YAML comment stating the
requirement. The publish job also checks out `inputs.tag` (fails
fast on a nonexistent dispatched ref) and creates the release
with `gh release create --verify-tag` — no `--target`, so a tag
that does not already exist aborts instead of being created at
the dispatch commit with assets built from another ref. Observation (sibling
read-only, not changed here): `strixd-runners` runner manifests
use the same `${RUNNER_VERSION:-0.1.0}` pattern and would hit the
same fallback when the variable is set.

## M12 — package contents evidence (deb + rpm)

Built from `cd web && bun run build` (embedded `web/dist`) then
`cargo build --release -p strixd-cli`, then
`STRIXD_VERSION=0.1.0-test.1 nfpm pkg --config packaging/nfpm.yaml
--packager deb --target /tmp/opencode/strixd.deb` (and `--packager
rpm`), both exit 0 (`created package: ...`). Assertions:

```text
$ ar t /tmp/opencode/strixd.deb
debian-binary
control.tar.gz
data.tar.gz
$ ar p strixd.deb control.tar.gz | tar -xzOf - ./control
Package: strixd
Version: 0.1.0~test.1
Section: utils
Priority: optional
Architecture: amd64
Maintainer: Heretek-AI <maintainers@heretek-ai.org>
$ ar p strixd.deb data.tar.gz | tar -tzf -   (modes via python tarfile)
0o755 15713672 ./usr/bin/strixd
0o644        266 ./usr/lib/systemd/user/strixd.service
$ rpm -qlp /tmp/opencode/strixd.rpm
/usr/bin/strixd
/usr/lib/systemd/user/strixd.service
$ rpm2cpio strixd.rpm | cpio -t
./usr/bin/strixd
./usr/lib/systemd/user/strixd.service
$ rpm -qip strixd.rpm | grep -E '^(Name|Version|Architecture|License)'
Name         : strixd
Version      : 0.1.0~test.1
Architecture : x86_64
License      : Apache-2.0
$ sha256sum strixd.deb strixd.rpm
2cf7a07897276f0931db53dea7c36f4f365a1b665af9e84b9c35f8676b79f21a  strixd.deb
e0ba0faaeab7cd3ae3c8bdf32a7b800114292c7297016bcfb06f21797c1404e7  strixd.rpm
```

Extracted `data.tar.gz` to `/tmp/opencode/pkg-test`:
`usr/bin/strixd` is mode `0755`, `strixd --help` exits 0 listing
`serve, doctor, setup, models, runners, slots, routes, bench,
help`, and `--version` prints `strixd 0.1.0`. The `amd64` config
arch maps to `x86_64` in the `rpm` (expected `nfpm` translation).
`ldd` on the binary shows only the base loader/libs
(`linux-vdso`, `libgcc_s.so.1`, `libm.so.6`, `libc.so.6`,
`ld-linux`) — SQLite is bundled via `sqlx` and `reqwest` uses
`rustls` native roots, so no `depends:` entries were invented.
The binary is not stripped (15 MB); stripping is out of M12
scope. (No `dpkg-deb` on this host; deb inspection used
`ar` + Python `tarfile`, rpm used `rpm`/`rpm2cpio` which are
present.)

## M12 — `strixd.service` audit against CLI `serve` defaults

`packaging/strixd.service` has `ExecStart=/usr/bin/strixd serve`
(`Type=simple`, `Restart=on-failure`, user unit
`/usr/lib/systemd/user/strixd.service`, `WantedBy=default.target`)
— correct as shipped, no change. `serve`'s `--bind` defaults to
`127.0.0.1:8080` (`crates/strixd-cli/src/main.rs:43`), and
`run_serve` loads the config file (memory budget / tier store,
refusing a corrupt config) plus env auth. **Gap recorded:**
`StrixdConfig.bind_addr` defaults to the same loopback value and
is validated on load, but `run_serve` binds the CLI `--bind`
value only — a custom `bind_addr` in `config.toml` is currently
ignored for the actual listener. The shipped unit is
loopback-safe either way; fixing that precedence is a behavior
change outside M12.

## M12 — release workflow SHA provenance (`.github/workflows/release.yml`)

Trigger: `push` tags `v*.*.*` plus `workflow_dispatch` with
optional `tag` input (defaults to the workflow ref). Top-level
`permissions: contents: read`; only the `publish` job escalates
to `contents: write`. Build job (read-only) builds the WebUI
(`bun install --frozen-lockfile`, `bun run build`) before
`cargo build --release -p strixd-cli`, installs pinned `nfpm`
2.49.2 with the sibling's `sha256sum -c` snippet, builds `.deb` +
`.rpm` with `STRIXD_VERSION` = tag minus leading `v` (validated:
no whitespace/`/`, version starts with a digit), stages the raw
binary + packages + `SHA256SUMS.txt`, and uploads them as an
artifact; publish job downloads and uses the preinstalled `gh`
CLI (`gh release create`, rerun-safe `gh release upload
--clobber`) exactly like `strixd-runners` nightly-build — no new
release action is introduced. Rust: `rustup update stable`
mirroring `ci.yml` (stable >= workspace MSRV `1.94`). Each pinned
SHA below was verified with `gh api repos/<owner>/<repo>/commits/<tag>`:

| Action | Pinned SHA | Source / verification |
| --- | --- | --- |
| `actions/checkout` | `3d3c42e5aac5ba805825da76410c181273ba90b1` `# v7.0.1` | Copied from `ci.yml`; `gh api repos/actions/checkout/commits/v7.0.1` -> same SHA |
| `oven-sh/setup-bun` | `0c5077e51419868618aeaa5fe8019c62421857d6` | Copied verbatim from `ci.yml`. **Discrepancy:** `gh api repos/oven-sh/setup-bun/commits/0c5077...` shows that commit is the `release: v2.2.0` commit, while `commits/v2.0.2` resolves to `735343b6...`; `ci.yml`'s `# v2.0.2` label is stale. `release.yml` keeps `ci.yml`'s exact SHA but corrects the comment to `# v2.2.0`; `ci.yml` itself was not edited (out of M12 scope) |
| `actions/upload-artifact` | `ea165f8d65b6e75b540449e92b4886f43607fa02` `# v4` | Copied from sibling `strixd-runners` `nightly-build.yml:287`; `gh api .../commits/v4` -> same SHA |
| `actions/download-artifact` | `d3f86a106a0bac45b974a628896c90dbdf5c8093` `# v4` | Copied from sibling `nightly-build.yml:313`; `gh api .../commits/v4` -> same SHA |

`actionlint .github/workflows/release.yml` and bare `actionlint`
both exit 0 (`1.7.12`).

## M12 — ADR audit (`docs/adr/0001..0004.md`)

No stale paths or names were found, so no ADR text was edited;
unimplemented or overstated claims are recorded here as gaps
rather than edited away:

- **0001 three-repo split + dual runtime — implemented (this repo
  + siblings).** Three-repo split: sibling `strixd-runners`
  (`runners.json`, nightly CI) and `strixd-recipes` (`recipes/`)
  exist read-only next to this repo. Dual runtime:
  `ExecutionMode::{Native,Container}` (`crates/strixd-core/src/lib.rs:52`),
  `EngineAdapter` trait + `adapter_for`
  (`crates/strixd-runtime/src/adapters.rs:114,614`), container
  launch via `podman`/`docker run` and native argv spawn in
  `supervisor.rs`. Hosted APT/RPM repository: implemented in the
  sibling `strixd-runners` `nightly-build.yml` Pages publish
  job — external to this repo, not verifiable here beyond
  reading that workflow.
- **0002 Rust core + embedded TS WebUI — implemented, with two
  overstated consequences.** Rust `axum`/`tokio`/`sqlx`, React 19
  + Vite + Tailwind v4 + TanStack Query via Bun
  (`web/package.json`), `rust-embed` SPA
  (`crates/strixd-gateway/src/lib.rs:42`); end users need no
  Node/Bun at runtime. Gaps: (a) "single zero-runtime-dependency
  Linux binary" overstates it — the binary dynamically links
  glibc/`libm`/`libgcc_s` (see `ldd` above), so it needs a
  glibc host, just no language runtime; (b) "blocking CI mode
  (`DEAD_CODE_BLOCKING=true`)": the web `fallow` step in
  `ci.yml` is blocking, but this repo's reusable
  `code-quality.yml` / `dead-code-and-deps.yml` calls pass
  `blocking: false`, and `cargo-fallow` runs only as an advisory
  Lefthook check (`lefthook.yml:178`) — the always-blocking claim
  for the Rust dead-code gates is not reflected in this repo.
  The `rust-bun` fleet profile exists (`lefthook.yml:1`).
- **0003 shared ROCm nightly layer — sibling-owned; partial in
  this repo.** Building `rocm-nightly-gfx1151` from TheRock
  tarballs and the GHCR/APT/RPM layers are `strixd-runners`
  responsibilities. This repo only checks `/opt/strixd/rocm/current`
  in `doctor` (`crates/strixd-sysfs/src/lib.rs:645`); `setup`
  deliberately omits ROCm repository steps (M3 entry). "Packages
  generated reproducibly via `nfpm` targeting Ubuntu 24.04 /
  Debian 13 / Fedora 41+": partially — `packaging/nfpm.yaml` is
  a generic deb/rpm manifest built on `ubuntu-24.04` runners,
  with no per-distro pins.
- **0004 budgeted multi-Slot LRU + split Tier Store — mostly
  implemented, two gaps.** `SlotScheduler` LRU eviction with
  pinning (`crates/strixd-runtime/src/scheduler.rs:93,147,491`),
  split `TierStore { model_dir, nvme_tier_dir }`
  (`crates/strixd-core/src/lib.rs:61`) with `ArtifactTier`
  routing (`lib.rs:503`) and the `O_DIRECT` doctor probe,
  SHA-256-verifying downloader (`tier_store.rs`/`downloader.rs`).
  Gaps: (a) "**Memory Budget** (auto-detected)" — not
  auto-detected: defaults are static (`110 GiB` max, `8 GiB`
  reserve, `lib.rs:81-94`), overridable in `config.toml`;
  (b) "reads `sysfs` counters to reconcile estimated vs. live
  **Slot** footprints" — telemetry reads `mem_info_vram_used` /
  `mem_info_gtt_used` (`strixd-sysfs/src/lib.rs:176-177`), but
  scheduler budget accounting sums `estimated_ram_bytes` only
  (`scheduler.rs:784,795`); live reconciliation is not
  implemented.

## M12 — GLOSSARY audit

All eight canonical terms are implemented with matching types in
`crates/strixd-core/src/lib.rs`; no renames, no edits:
**Engine** (`enum Engine`, `:18`), **Runner** (`RunnerManifest`
`:426`, `RunnerRelease` `:346`, SHA-256 validated when present),
**Recipe** (`Recipe` `:580`, `strixd.recipe.v1`), **Slot**
(`Slot` `:725`), **Route** (`Route` `:775`, `/v1/*` alias),
**Channel** (`enum Channel` `:43`, `nightly|verified`),
**Memory Budget** (`MemoryBudget` `:75`, `allocatable_bytes`),
**Tier Store** (`TierStore` `:61`). Glossary wording matches the
code (e.g. **Runner** publication/OCI indexing is the sibling
`strixd-runners` side; **Tier Store** `model_dir` /
`nvme_tier_dir` split matches `TierStoreManager`).

## M12 — verification results

```text
$ cargo fmt --all -- --check
(exit 0, no output)
$ cargo clippy --workspace --all-targets -- -D warnings
    Finished `dev` profile [unoptimized + debuginfo] target(s) (exit 0)
$ cargo test --workspace
cargo test: 176 passed (14 suites)
$ cargo deny check
advisories ok, bans ok, licenses ok, sources ok (exit 0)
$ cargo machete
cargo-machete didn't find any unused dependencies in this directory. Good job!
$ (cd web && bun run lint)
Checked 11 files in 36ms. No fixes applied.
$ (cd web && bun test)
 27 pass
 0 fail
 99 expect() calls
$ (cd web && bun run build)
✓ 76 modules transformed.
dist/assets/index-Cjc3MN0N.js   340.14 kB │ gzip: 100.07 kB
✓ built in 516ms
$ (cd web && fallow dead-code --no-cache)
✓ No issues found (0.02s)
$ actionlint .github/workflows/release.yml && actionlint
(exit 0, no output)
$ STRIXD_VERSION=0.1.0-test.1 nfpm pkg --config packaging/nfpm.yaml --packager deb --target /tmp/opencode/strixd.deb
created package: /tmp/opencode/strixd.deb
$ STRIXD_VERSION=0.1.0-test.1 nfpm pkg --config packaging/nfpm.yaml --packager rpm --target /tmp/opencode/strixd.rpm
created package: /tmp/opencode/strixd.rpm
$ /tmp/opencode/pkg-test/usr/bin/strixd --help
(exit 0; lists serve, doctor, setup, models, runners, slots, routes, bench, help)
$ git checkout HEAD -- web/dist/.gitkeep
$ git status --short
 M packaging/nfpm.yaml
 M docs/NOTES.md
?? .github/workflows/release.yml
```

(`.opencode/` is untracked harness state and was never staged;
no `web/dist` output is tracked, `.gitkeep` restored. No commit
was made for M12 — changes are left in the working tree for
review.)

## S-01 (issue #27) — `serve` catalog wiring, config honoring, Route/Slot persistence, boot reconcile

**Catalog source decision.** New `catalog_path` config key
(`Option<PathBuf>`, default `None`). When set, `run_serve` loads
`RecipeCatalog::load_from_path` (`strixd.catalog.v1` in
`strixd-core`): the path may be the sibling recipes repo
`dist/catalog.json` file **or** a directory containing
`catalog.json` (`dist/`). A configured-but-missing/invalid
catalog is a boot error (refuse to serve) — silently serving an
empty catalog would hide operator misconfiguration; `None` keeps
the historical empty-catalog boot. Catalog schema carries
**Recipe**s only (verified read-only against sibling
`strixd-recipes/dist/catalog.json` + `scripts/build-catalog.py`:
`{schema, recipes[]}`, no routes/model-paths), so model paths
are derived at boot: primary artifact (`kind == "weights"`, else
first) resolved through `TierStoreManager` inside the configured
**Tier Store**; an unresolvable artifact (e.g. unconfigured
`nvme_tier_dir` primary) warns and leaves that **Recipe** without
a model path instead of aborting boot for all recipes.
**Route**s are *not* catalog data: they come from the persisted
store (below), so no **Route** is auto-created from the catalog.

**Config honoring.** `SchedulerBackend::with_mode_and_store`
replaces the hardcoded `ExecutionMode::Native` in
`SchedulerBackend::new` (kept delegating with `Native`/`Nightly`
for existing callers); `run_serve` passes
`file_config.execution_mode` and `file_config.default_channel`
via `build_scheduler_backend`. The backend stores both (worker
launches use the mode; the **Channel** is carried for
**Runner** selection — `RunnerRegistryClient::select_release`
consumes a `Channel`; the `/api/v1/runners` endpoint stays
query-param driven, unchanged).

**Persistence (migration `0002_routes_and_slot_failure.sql`).**
New `routes` table (`alias` PK, `recipe_ids_json`, timestamps)
with `RouteRecord` CRUD + `upsert_route` in `strixd-store`
(mirroring the `SlotRecord` shape; `schema_version()` is now 2).
`POST /api/v1/routes` claims the alias in memory (409 guard),
persists via `upsert_route` before registering with the
scheduler backend, and rolls the claim back + answers 500 on
store failure — persist-before-broadcast (Hal0 evidence). Without
a store, routes stay memory-only (existing test/dev states).
Boot loads persisted routes into both `GatewayState` and
`SchedulerBackend`; unreadable/invalid rows warn + skip.
`Slot` lifecycle mirrors best-effort into `slots` rows from the
scheduler worker (load upsert, pin update, unload delete): a
store-write failure only `warn!`s — the load that triggered it
already succeeded and is never failed by the sink.

**Boot reconcile.** `Store::reconcile_stale_slots` moves
persisted `pending`/`starting`/`running` rows to
`state='failed'` with `failure_reason='daemon_restart'` (new
`slots.failure_reason` column) and `pid` cleared, **pin
preserved** (and every other field), returning the reconciled
rows; `run_serve` calls it at boot and warns with ids/count.
Nothing is respawned or adopted: adoption would first need a
port/pid/cmdline probe proving the recorded process is the same
**Engine** — deferred as a future slice; v1's minimum (landed
here) is reconcile-to-`Failed`, pin preserved, no phantom port
conflict (the port allocator starts fresh each boot and the
cleared pid claims no live process).

**Migration numbering note.** `0002` is taken by S-01; later
store migrations (S-12 audit, S-37 metrics, …) must sequence
after it (`0003_…` onward, in stacked-PR order).

**Regression tests (new; all reference APIs absent on
`origin/main` — `catalog_path`/`RouteRecord` grep counts are 0
there).** Core: catalog fixture parse + file/dir load, schema/
duplicate/bad-recipe rejection, missing-path `CatalogIo`,
`catalog_path` config validation, `SlotState::as_str`.
Store: `routes` CRUD + upsert-preserves-`created_at`, slot
upsert, reconcile (running→`failed{daemon_restart}`, pin kept,
pid cleared, terminal rows untouched, idempotent), file-backed
restart survival. Gateway unit: slot-record conversion +
closed-pool sink swallows failure. Gateway integration
(`tests/serve_wiring.rs`): route created via API survives a
file-store restart (routes + `/v1/models` + duplicate 409);
slot load through `SchedulerBackend` with a **closed-pool**
store still succeeds, and with a healthy store persists
running/pin/unload (fake `sleep` adapter + health server on
port 19000, the runtime scheduler-test pattern). CLI unit:
catalog→maps derivation, backend honors
`execution_mode=container`/`default_channel=verified`, boot
helpers (persisted routes + reconcile) survive a file restart.

**Live verification (read-only sibling catalog).** Built
`strixd`, booted `serve` with temp config/data dirs and
`catalog_path` pointing at the sibling `dist/catalog.json`:
`loaded recipe catalog count=19`; `GET /api/v1/recipes` → 19;
`POST /api/v1/routes {alias: probe-model}` → 201 and visible in
`/v1/models`; after kill + restart the route still served; a
hand-inserted `running`+pinned slot row reconciled at boot
(log: `reconciled stale slots … count=1`) to
`('failed', pinned=1, pid=NULL, failure_reason='daemon_restart')`.
A real-**Engine** `/v1/chat/completions` load needs engine
binaries/weights not present on this host; the load path is
exercised end-to-end by the fake-adapter integration test above
plus the existing scheduler/supervisor suites.

**S-01 fix round (reviewer REQUESTED CHANGES).** (1) New E2E
integration test (`tests/serve_wiring.rs`): fixture catalog on
disk → real `SchedulerBackend` (fake adapter + loopback engine
answering `/health` and `/v1/chat/completions` on port 19000) →
`GatewayState` → `POST /v1/chat/completions` asserts 200 body
and a persisted `running` Slot row. Tests binding the fixed
scheduler ports serialize on a `LazyLock<tokio::Mutex<()>>`.
(2) `default_channel` is now consumed: `GET /api/v1/runners`
defaults to `state.config.default_channel` when `?channel` is
absent (explicit `?channel` still overrides); existing runners
test updated to the new semantics (param-less = nightly-only on
the default config), plus a verified-config regression test.
(3) Slot sink completeness: after each successful load the
worker sweeps persisted `running` rows for Slots no longer
live (LRU-evicted/pruned) and deletes them best-effort
(historical `failed` rows are kept); `shutdown_all` deletes
rows for unloaded/pruned Slots (`Ok`) but keeps rows on
`Err` (retained child → boot reconcile). Tests cover eviction
(budget fits one Slot) and shutdown deletion. **Discovery:**
with the 1-connection in-memory pool, a delete issued from the
scheduler worker during `SchedulerBackend::drop` starves
(`PoolTimedOut` after 30s, `num_idle=0` before drop) because
pool release bookkeeping is bound to the runtime thread that
created the pool, which `drop()` blocks on `recv_timeout`;
file-backed pools (production shape, 5 connections) open a
fresh connection and are unaffected — drop-path tests therefore
use file stores. `strixd-core/Cargo.toml` also gained
`publish = false` (matching the other internal crates).

**CodeRabbit fix round 1 (PR #93, 9 findings, all verified valid).**
(0) Directory artifacts: `TierStoreManager::resolve_launch_path`
(allows an existing directory destination; `resolve` stays
file-only for downloads — shared `resolve_inner(…, file_only)`,
identical containment/symlink checks). Catalog model-path
derivation uses the launch resolver, so `libosmos` pack dirs map
to a launch path. Tests at both layers. (1) Container image:
sibling `runners.json` `RunnerRelease` is version/url/sha256 —
no image field exists to select (verified read-only), so the
honest seam is config: new `container_image` key, validated
required (non-blank, no whitespace) iff
`execution_mode = "container"` — boot fails loud instead of
per-Route 503; `build_scheduler_backend` passes it through;
backend exposes `container_image()`. Test drives a container-mode
load through a recording adapter asserting the launch carries the
image (real podman argv wrapping stays covered in runtime tests).
(2) Port probe: allocator try-binds `127.0.0.1:<candidate>` and
skips occupied ports (e.g. a surviving `Engine` on 19000 after
daemon exit); never adopts. Consequential test change: fake
children now bind their allocated port themselves (python HTTP
server) instead of pre-bound health servers, which the probe
would now correctly skip; occupied-port regression test added.
(3) `RouteClaimGuard` (drop-armed rollback in `create_route`)
makes the claim cancellation-safe; unit test covers drop/disarm.
(4) Pin persistence builds the record from the live scheduler
snapshot when the stored row is missing. (5) Stale `running`
rows are swept in `shutdown_all` (post-prune), and explicit
unload deletes the row on `Ok(false)` too; `failed` history kept.
(6) Eviction sweep runs on both load outcomes before the
original error propagates (deterministic post-eviction spawn
failure via a `/bin/false` child for one recipe). (7) Stored pin
merged on reload (record + `scheduler.pin`), so reconciled pins
survive. (8) `upsert_slot`/`upsert_route` use `RETURNING` and
return the persisted row. Test-harness notes: drop-path tests use
file-backed stores (1-connection memory pool stalls `drop()` 30s);
the closed-pool injection test kills its child then `mem::forget`s
the backend; all slot-binding tests serialize on `SLOT_PORT_LOCK`.

**CodeRabbit fix round 2 (PR #93, 4 findings, all verified valid).**
(9) Route registration can no longer be stranded by handler
cancellation: `create_route` spawns the bounded-channel
`add_route` send as a detached task and disarms the
`RouteClaimGuard` only after spawning it; the guard (now also
carrying the store) additionally deletes the persisted row on
cancel-rollback via a detached delete, so neither the claim nor
a DB row leaks. Unit test: armed-guard drop with a landed row
deletes claim + row. (10) Explicit unload on `Ok(false)` (Slot
absent from the scheduler — including the API-404 case for
boot-reconciled `failed` rows) deletes the stored row only when
its state is `running`; `failed` history (saved pin) survives.
`Ok(true)` deletion unchanged. Test covers both rows. (11) The
eviction sweep runs a second time after the success-path
persist, catching children that exit during the persist awaits.
(12) Stored-pin restore on load is gated on the Slot being NEW
(pre-load `list_slots()` membership); already-live Slots keep
their live pin, so an acknowledged unpin whose store write
failed is never reversed by reuse. Test: unpin against a closed
pool, then reuse — still unpinned.

**CodeRabbit fix round 3 (PR #93, 6 findings, all verified valid).**
(13) Store-failure warning asserted: a recording `tracing` layer
(global default — scoped dispatch does not cross to the worker
thread) captures the sink's `warn!`; the failed-store load test
asserts a `WARN` naming slot `fake-model` ("failed to persist
slot record") alongside load success. Injection is now a
recoverable trigger (`RAISE(ABORT)` on `slots` INSERT), so
teardown is clean; `sqlx` + `tracing-subscriber` added as
gateway dev-dependencies (both already in the lockfile/workspace;
`cargo deny` green). (14) `RouteClaimGuard` holds the alias claim
until its detached cleanup finishes (retry 409s meanwhile) and
scopes the delete to its OWN row (`created_at` from the
upsert `RETURNING`), so a successor's row can never be deleted
by alias; successor-survival regression test added. (15+16)
`add_route` now returns `Result` (enqueue confirmation = send
completion; closed worker = `Err`): `create_route` spawns the
send detached and awaits ONLY its oneshot confirmation before
201; on failure the still-armed guard rolls back claim + own
row and the handler answers `503` via `backend_error`. (17)
Pin restore derives new-vs-reused from the load itself by PID
identity against the pre-load snapshot — NOT `last_used`, which
the scheduler stamps on reuse (verified empirically: composite
identity never matched) — so a prune+respawn Slot (new pid)
inherits the stored pin while a reused Slot (same pid) keeps
its live pin. (18) Unpin test reworked: trigger-based
recoverable failure, readable stored row asserted still-pinned
+ live unpinned BEFORE reuse; removing the identity guard
re-pins on reuse and fails the test.

**CodeRabbit fix round 4 (PR #93, 2 findings; extra-contractual —
contract max is 3 rounds, lead-flagged).** (19) `create_route`
records the INTENDED `created_at` on the guard BEFORE the
upsert await, so a cancel mid-write still scoped-deletes a
landed row; an older conflicting row (upsert preserves its
earlier `created_at`) is correctly left alone. (20) ONE
cancellation-safe owner for registration settlement: a detached
lifecycle task (`run_route_lifecycle`) owns enqueue + confirm +
rollback. The handler awaits only the oneshot confirmation
(201 on confirmed enqueue; 503 on failure — findings 15/16
preserved). If the handler cancels (receiver dropped) or the
enqueue fails, the task settles in order, exactly once:
conditional backend removal via new `RemoveRoute{expected}`
(the worker removes only on exact `Route` equality — a
successor's different `recipe_ids` never match), own-row delete
(scoped by intended `created_at`), then alias-claim release.
The `RouteClaimGuard` is disarmed the moment the lifecycle task
spawns, so guard-Drop cleanup (pre-registration only) and
lifecycle settlement can never double-clean. `SlotBackend::
remove_route` defaults to no-op `Ok(false)` for mocks;
`SchedulerBackend` implements it over the worker channel.
Regression: gated delayed `add_route` + aborted handler +
successor create — backend, DB, and memory hold the successor
only (bounded polls, no sleep-as-sync). Test-harness note:
`serve_wiring` now includes shared `tests/common` (dead mock
helpers carry `#[allow(dead_code)]`, matching existing items).

## S-36 strixd mirror (recipes PR #17) — `memory.context_assumption`

Verified read-only against sibling
`origin/feat/issue-10-context-envelope-advisory` (`f793a4e`):
`schemas/recipe.schema.json` `memory.context_assumption` is an
optional integer with minimum 1, advisory only (absence warns the
footprint estimate declares no context budget; a value below
`context_length` warns the estimate may understate KV — never
clamps `context_length`); sibling `validate-recipes.py` allows the
key in `MEMORY_KEYS` and errors on a non-positive-integer value.
No naming mismatch: the sibling key is `memory.context_assumption`,
mirrored exactly.

Decision: `RecipeMemory.context_assumption: Option<u64>`
(`#[serde(default, skip_serializing_if = "Option::is_none")]`
in `strixd-core`), validated `> 0` when present in `Recipe::
validate()` with an error naming `memory.context_assumption`
(mirroring `min_host_ram_gib`). `RecipeMemory` keeps
`deny_unknown_fields`, so the field is now accepted by both
`Recipe::from_toml` and `RecipeCatalog::from_json`; absent stays
valid and is omitted on serialization. No advisory warning is
emitted by strixd — the sibling validator owns the warning; this
mirror only accepts the field. Executed check: a throwaway test
(run, then removed) parsed all 19 TOMLs from the sibling branch
(extracted via `git archive` to gitignored `.scratch/`) through
`Recipe::from_toml` — 19/19 passed (0 carried the field yet), and
an injected `context_assumption = 4096` on a sibling shape parsed
as `Some(4096)`. Core regression tests cover present-valid
(parse+validate+round-trip), zero rejected via `validate()`, and
absent (parses, validates, omitted on round-trip).

## S-39 strixd mirror (recipes PR #18) — footprint provenance `source`/`measured_on`

Verified read-only against sibling
`origin/feat/issue-11-footprint-provenance`: schema
`memory.source` enum `{measured,vendor,estimated}` (default
`estimated`) and `memory.measured_on` pattern
`^[0-9]{4}-[0-9]{2}-[0-9]{2}$`, required iff `source == measured`
(schema `allOf` if/then); Python `_valid_measured_on` additionally
requires a calendar-valid date via `datetime.date.fromisoformat`
(rejects `2023-02-29`, month 13, day 00, year 0000; accepts leap
`2024-02-29`/`2000-02-29`), and validates `measured_on` whenever
present — a present-but-valid date with a non-`measured` source is
allowed (verified against the sibling validator logic). All 19
sibling **Recipe**s are backfilled `source = "estimated"`. No
naming mismatch (`memory.source`, `memory.measured_on`); `peak_*`
fields are excluded from the sibling diff and not mirrored.

Decision: `FootprintSource::{Measured,Vendor,Estimated}`
(`#[serde(rename_all = "snake_case")]`, `Default = Estimated`,
`as_str()` mirroring `Engine`/`Channel`) in `strixd-core`;
`RecipeMemory.source: FootprintSource` (`#[serde(default)]`,
serializes as `"estimated"`) and
`measured_on: Option<String>` (`default` + skip-if-none). `Recipe::
validate()` hand-rolls the strict calendar check (`is_valid_measured_on`:
ten chars, `-` separators, digits, year 0001..9999, month 1..12,
day valid for month incl. the div-4/100/400 leap rule): invalid
date rejected whenever present (any source, mirroring Python);
`measured` without a date rejected naming the field. Executed
check: a throwaway test (run, then removed) parsed all 19 TOMLs
from the sibling branch (via `git archive` to gitignored
`.scratch/`) through `Recipe::from_toml` — 19/19 passed, all
`source = "estimated"`, including the turboderp-artifact
representative (`flash-next-exl3-4.05bpw`). Web `RecipeMemory`
gains additive `source?`/`measured_on?`.

## S-02 (issue #28) — host-derived `Memory Budget` ceiling + `min_host_ram_gib` enforcement

Verified live on this host before designing (2026-12-21):
`/proc/self/cgroup` is `0::/user.slice/user-1000.slice/
user@1000.service/app.slice/ptyxis-spawn-*.scope` (cgroup v2);
every `memory.max` on that chain reads `max` and
`/sys/fs/cgroup/memory.max` does not exist at all;
`/proc/meminfo` `MemTotal` is 65519320 kB (~62.48 GiB); the
`DRM` card is NVIDIA (`device/vendor` = `0x10de`), so
`GTT`/`VRAM` counters are absent here — the host-memory read
must (and does) degrade to `None` there without panicking.

Decisions:

- **Live pool (UMA-safe):**
  `live_pool = min(MemTotal, tightest finite cgroup v2
  memory.max on the process chain)`, `None` only when both are
  unknown. `sysfs` `mem_info_gtt_total`/`vram_total` are read
  into `HostMemory` for doctor/telemetry but **never summed
  with RAM and never folded into the pool or host-RAM figures**:
  on Strix Halo the `GTT` window and any `VRAM` carve-out are
  overlapping views of the same system memory (Hal0's
  `_derive_unified_memory_mb` reaches the same conclusion:
  "Summing ram_mb + vram_mb would double-count"). Fixture
  hosts pin this: an AMD fixture with `vram_total` 64 GiB +
  `gtt_total` 32 GiB on a 32/64/128 GiB `MemTotal` still yields
  a live pool of exactly `MemTotal`.
- **Cgroup chain reader** (adapting Hal0
  `_chain_limit_bytes`): walk leaf→root reading `memory.max`
  at each level (limits usually sit on a slice, not the leaf);
  missing files are skipped; `.`/`..`/empty components of the
  `/proc/self/cgroup` path are dropped so the path can never
  escape the cgroup root; `"max"`, empty, garbage, `0`, and
  `>= 2^60` sentinel values all mean "no finite limit". A
  missing v2 listing falls back to the root file only. v2
  only — no v1 `memory.limit_in_bytes` chain (the host is v2;
  recorded here as an explicit non-goal/seam).
- **Host RAM for `min_host_ram_gib`:** `MemTotal` bytes —
  deliberately **not** cgroup-capped, since the minimum is a
  host-size requirement and a tighter cgroup is enforced via
  the live-pool cap instead. Integer `GiB` conversion
  (`host_ram_gib_from_bytes`, **amended in the fix round**):
  `min_host_ram_gib` declares a *marketed* host size, but
  `MemTotal` never equals it — kernel/firmware carve-outs
  typically leave 97–98% visible (65519320 kB ≈ 62.48 GiB =
  2.4% below marketed 64). A byte count within **3%** below a
  power-of-two GiB boundary therefore reads as that marketed
  size; **everything else is the exact floor** (no nearest
  rounding, no upward snap). The original 8% band was a review
  defect: it admitted a 64-minimum recipe on a true 63 GiB
  host (colonized `MemTotal` ≈ 61.5 GiB, 3.9% below 64 — below
  the 3% band, floors to 61, refused; regression-tested at
  both the conversion and scheduler layers, plus 118 GiB
  refusing 128). Residual ambiguity is inherent: a `MemTotal`
  inside the band (e.g. exactly 63.0 GiB) is indistinguishable
  from a marketed host minus carve-outs, so doctor's Pass
  detail shows the sampled `MemTotal` bytes next to the GiB
  figure. The conversion is used **only** for the integer
  minimum check; the budget ceiling always uses exact pool
  bytes. A sub-`GiB` `MemTotal` floors to 0 and reads as
  **unknown** (`host_ram_gib() → None`, doctor `Warn`), while
  its exact bytes still cap the live pool (fix round MINOR 2).
- **Missing counter = unknown:** both-pool-unknown yields
  `None` end-to-end — core `allocatable_capped(None)` returns
  the configured allocatable unchanged, the scheduler skips
  host enforcement, and doctor reports `Warn`. `Some(0)` is
  sanitized to `None` at the sysfs/scheduler boundaries **and
  inside `allocatable_capped` itself** (fix round MINOR 1: a
  defaulted 0 must never zero the ceiling through the core
  API); parsers reject zero counters outright. Never 0, never
  a default dressed as a measurement.
- **Scheduler injection shape:** snapshot primitives at
  construction via `SlotScheduler::with_host_memory(budget,
  factory, live_pool_bytes, host_ram_gib)`; `SlotScheduler::new`
  keeps its exact signature (both `None`) so every existing
  direct construction is untouched. Runtime stays sysfs-free
  (no new dependency): the gateway worker extracts the two
  primitives from one `HostMemory` in the new
  `SchedulerBackend::with_mode_and_store_and_host_memory`
  (existing `with_mode_and_store` delegates with `None`), and
  the CLI's `build_scheduler_backend` performs the single
  `HostMemoryReader::live()` read at boot and logs the
  resulting ceiling inputs (warn when unknown). Host RAM is a
  boot-time constant, so a snapshot — not a per-load probe —
  is the honest shape and also makes fixture tests exact.
- **Enforcement point:** `RuntimeError::InsufficientHostRam
  {recipe_id, min_host_ram_gib, host_ram_gib}` (both numbers in
  the variant and the message), raised at the top of
  `check_budget` — which `ensure_loaded` calls before
  `build_validated_launch` — so refusal is pre-launch-build
  with provably zero adapter builds and zero evictions
  (asserted with a counting factory + a live slot present).
  The gateway surfaces it unchanged via
  `GatewayError::Backend(error.to_string())`.
- **Doctor (minimal S-02 slice only):** one `host_memory`
  check — `Pass` when `MemTotal` is known (detail reports
  host GiB, sampled `MemTotal` bytes, live-pool bytes,
  cgroup-cap note, and the raw `GTT`/`VRAM` totals or
  `unknown`), `Warn` when unknown (`Warn` never fails
  `DoctorReport.ok`). The `Warn` detail distinguishes
  *ceiling capped by the live pool* (finite `cgroup` limit or
  sub-`GiB` `MemTotal` known — fix round MINOR 3; the CLI
  boot log uses the same three-way wording) from *ceiling
  unchanged* (no pool known). It is derived from the existing
  `doctor()` roots (`sys_root/fs/cgroup`, grandparent of
  `proc_status`), so `doctor()`'s signature is unchanged for
  the CLI and gateway callers. The full doctor shape is S-18
  (later issue); `check_host_memory` + `HostMemory` are the
  seam it extends.

**Fix round (review defects).** MAJOR: snap 8%→3% + floor
elsewhere (see Host RAM bullet; regression tests pin
62.48→64 admit, 61.5→61 refuse-64, 118→118 refuse-128, and
scheduler-level 63 refuses 64 / admits 63). MINOR 1:
`allocatable_capped(Some(0))` == `allocatable_capped(None)`.
MINOR 2: sub-`GiB` `MemTotal` → `host_ram_gib()` `None` →
doctor `Warn` (tiny-pool bytes still cap the pool).
MINOR 3: doctor/CLI wording now reflects capped-vs-unchanged
truth (fixture asserts “capped by live pool … finite
cgroup” and the absence of “stands unchanged”). MINOR 4:
the `..`-containment trap now sits at the real escape target
(`<root>/sys/etc/evil` for cgroup root
`<root>/sys/fs/cgroup` joined with `../../etc/evil`) so an
unfiltered join *would* find it — the old `<root>/etc/evil`
trap was unreachable either way. Symlink components under
the cgroup root are **followed** by the plain `fs` reads
(pinned by a dedicated test): accepted low risk, because
the live roots are kernel-controlled and the containment
guarantee covers the lexical `..` supplied via
`/proc/self/cgroup`, not symlink resolution under a trusted
root — changing that would be a deliberate, separately
reviewed decision.

## S-03 — crash-loop breaker: constants, classification, and semantics

Policy adapted from Hal0 (`slots/manager.py`
`_check_crash_loop_gate`/`_crash_loop_remaining_s`, `SlotCrashLooping`
in `slots/state.py`: exponential backoff, park after consecutive
failures, one half-open trial after a cool-down, operator reset,
`503` + `Retry-After`). Numbers are **not** Hal0's (base 5s / cap
300s / park after 5 / park cap 3600s → half-open): strixd's default
load already burns up to a 300s health wait (300s timeout / 1s
interval, `SlotLaunch::new`), so a half-open trial is expensive
worker time and fast failures (spawn error / early exit) need real
request-cadence throttling. Chosen constants (scheduler.rs):

- **Base backoff 30s** after the 1st consecutive failure: 10% of one
  health window; instant crash loops spawn at most ~2/min, while a
  transient fault (port still bound, GPU initializing) still
  half-opens automatically within a minute.
- **Exponential ×2, cap 300s**: 30s → 60s → 120s → 240s → (park).
  The cap equals one health-timeout window; waiting longer adds
  little information and delays recovery.
- **Park after 5 consecutive failures**: cumulative backoff ≥450s
  plus attempt burn (worst case 5×300s health waits) before humans
  are required — persistent misconfiguration parks instead of
  repeatedly burning the single scheduler worker in 300s waits.
- **Parked is terminal until reset (deliberate deviation from
  Hal0's parked half-open):** no automatic trial at any future
  clock; `pin`/`unload` is the explicit “cause fixed” signal. Each
  trial can cost 300s of worker time, so auto-trials from a parked
  state are not worth it in v1. The `retry_after_secs` reported
  while parked is the 300s cap as a recheck hint (clients re-ask
  after it and are refused again until reset) — **not** an
  auto-recovery promise; `> 0` in backoff and in park alike, as
  required. Half-open applies to the pre-park backoff phase only.

Classification is by **phase, not variant**: only a failure from an
actual spawn attempt (starter outcome: spawn `Io`, early child
exit, `HealthTimeout`, `TerminationUnconfirmed`, starter-thread
death) increments the counter. Preflight refusals never count and
keep surfacing their own errors — `InvalidLaunch` from slot-id/now
validation, the RAM estimate (`check_budget`), launch-command
build/validation (`build_validated_launch`), plus
`BudgetExceeded` and `InsufficientHostRam`. (The supervisor's
early-exit-before-health error is also spelled `InvalidLaunch`,
but it is post-spawn — a real crash loop — so it counts; the
phase, not the variant name, decides.) The gate sits after
`check_budget` but **before any adapter build**: an in-backoff
retry with a would-be-invalid recipe therefore surfaces its
preflight error (no mixed-case masking for the budget/estimate
family), costs zero builds, and a refused retry never
increments the counter.

State lives in a `HashMap<slot_id, CrashLoopState>` on the
scheduler, **outside** the live-`Slot` map (a confirmed-cleanup
failure leaves no live `Slot`), keyed by the stable slot id the
gateway derives injectively from the route alias
(`slot_id_for_alias`). In-memory v1 only: never persisted to the
S-01 `slots` rows (`failure_reason` untouched); a daemon restart
starts with a clear breaker. Timestamps are failure
**completion** times (review fix): the spawning call's synthetic
`now_ms` plus the attempt's real elapsed time (`Instant` stored
per pending record, so detached completions in
`reconcile_pending` stamp the same way). Stamping attempt start
was a defect — with the gateway's 300s health timeout and
`now_ms` sampled at attempt start, every pre-park backoff
(30–240s) was already expired before the first retry, so the
always-timeout scenario only throttled at park. Tests advance a
synthetic clock with ≥5s slack over each completion-stamped
expiry (attempt elapsed is ~200ms health + kill/reap), never
sleep out a backoff. Half-open singularity is structural: scheduler methods
take `&mut self`, the gateway worker processes backend commands
one at a time on its dedicated thread, and a trial's pending
reservation absorbs reattachers (`await_existing_pending`).

Resets: a successful start clears the counter; `pin` (either
value) and `unload` clear it as operator intent. Because a
backing-off/parked id has **no live `Slot`**, `pin` on a
breaker-only id now succeeds (clears the record, `Ok`) instead of
`SlotNotFound`, and `unload` on a breaker-only id returns
`Ok(true)` (unknown ids still `Ok(false)`/`SlotNotFound`), so the
existing gateway pin/unload endpoints reset a parked slot with
`200` unchanged. A failed `unload` stop propagates and keeps the
breaker. A retained-child `Failed` reservation is **not** handed
out `Ok` while the breaker is tripped (review fix): the
existing-slot path surfaces `CrashLooping` for it exactly like
the no-live-slot path; with an expired/clear breaker the
pre-existing retained-reservation semantics are unchanged.

Gateway: `RuntimeError::CrashLooping{slot_id, retry_after_secs}`
converts structurally to `GatewayError::CrashLooping` (other
runtime errors keep the `Backend(String)` shape), and both the
OpenAI proxy and `/v1/messages` map it to `503` +
`Retry-After: <secs>` (sanitized to ≥1) — OpenAI body
`code: "slot_crash_looping"`, Anthropic envelope preserved. The
refusal is generated in `ensure_loaded` **before** any upstream
call, and `proxy_to_upstream` is untouched, so upstream error
forwarding (status/body, e.g. `429`) cannot clobber it and it
cannot clobber them. (Pre-existing behavior stands: upstream
response headers other than content-type are not forwarded.)

Tests (deterministic synthetic clocks; short health timeouts on
the closed port 1, existing pattern): always-health-timeout fake —
attempt 1 spawns, immediate retry `CrashLooping` at the base
level (≥29s, completion-stamp slack) with zero additional builds
(counting factory), half-open past the stamped expiry spawns
exactly once more and re-backs-off at the 60s level; park after 5
refuses even at +10⁷ms until `unload` (and, in a twin test, `pin`)
resets; success-after-failure clears (proven via kill-child, no
pin/unload: next failure restarts at the base level, not 60s);
spawn-`Io` failure counts; repeated preflight `InvalidLaunch`
(estimate + build-command), `BudgetExceeded`, and
`InsufficientHostRam` never trip the breaker and a valid load
then spawns immediately. The pre-S-03
`health_timeout_retains_no_slot_and_retry_succeeds` test now
advances its synthetic clock past the base backoff for the
half-open retry (its assertions are otherwise unchanged).
Gateway: `MockBackend::crash_looping` drives `503` +
`Retry-After` through the real router on both
`/v1/chat/completions` and `/v1/messages`, plus unit tests for
the typed `RuntimeError → GatewayError` conversion and the
zero-clamp.

**Review fixes.** (1) Completion stamps as above, with a
dedicated regression: a cancelled attempt whose `Instant` is
backdated 60s in-module (simulating a production attempt longer
than the 30s base backoff, no real sleeps) records its failure at
≈start+60s, so the retry at simulated completion+1s is refused
with zero builds — a start stamp would have spawned. Existing
offsets gained 5s slack per step for the elapsed term.
(2) Retained-child `Failed` existing-slot path surfaces
`CrashLooping` while tripped (white-box test: real
`TerminationUnconfirmed` cannot be forced deterministically),
expired-breaker semantics preserved. (3) A joiner of a pending
attempt that settles failed gets `CrashLooping` with remaining
seconds instead of `InvalidLaunch("startup did not complete")`
(deterministic cancelled-caller test on the closed port).
(4) `retry_after` ceil uses `saturating_add(999)`; boundary unit
test pins `i64::MAX` behaviour.


## S-04 (issue #30) — layered readiness, opt-in sentinel, `Warming`, single dispatch predicate

Adapted from Hal0's layered probe (`providers/container.py:2228-2334`),
output-sanity seam (`slots/state.py:267-283`), and ready-set seam
(`is_ready_for_dispatch`, `slots/state.py:147-149,159`). Policy:
health answering is necessary but no longer sufficient for verified
`Engine`s — a false-green (200 health, no servable model list) must
fail the load, reap the child, and feed the S-03 breaker.

### Per-`Engine` readiness probe table

| Engine | `/v1/models` evidence | Probe kind (default) |
|---|---|---|
| `gufo` | M5: `docs/server/README.md:67-69` every server answers `GET /v1/models` | `ModelsNonEmpty` |
| `llama-cpp` | Fresh 2026-12-21: `gh api repos/ggml-org/llama.cpp/contents/tools/server/README.md` `:1414` "GET `/v1/models`: OpenAI-compatible Model Info API" (M5 did not quote it; verified now before enabling) | `ModelsNonEmpty` |
| `libosmos` | M5: `tools/api/route.c:129,210` lists `GET /health`, `GET /metrics` only — no `/v1/models` route found | `HealthOnly` (unverified) |
| `project-maya` | M5: no `/v1/models` evidence (`/health` only) | `HealthOnly` (unverified) |
| `crucible-strix-halo` | M5: `docs/SERVER.md:98-99` `GET /health` readiness; no `/v1/models` route found | `HealthOnly` (unverified) |

Mechanism: `ReadinessProbeKind` on `EngineAdapter` (trait default
`HealthOnly` = zero change; `EngineSpec.models_verified` drives the
real adapters; `readiness_url()` derives `http://host:port/v1/models`).

### Readiness phase (supervisor)

After the health poll passes, when a readiness URL is configured
the `Slot` enters `Warming` and the supervisor polls
`GET /v1/models` until it returns a success status whose body is
an OpenAI-shaped list with a nonempty `data` array. Parsing is
defensive (`models_first_id`): garbage, non-JSON, wrong-shape, and
empty-list bodies are all simply "not ready" and are re-polled.
The phase is bounded by the REMAINING shared health budget (the
same `started` deadline as health: 300s total in production, same
1s poll interval) — health + readiness share one budget, so a slow
model load cannot extend the wait past it. Only readiness passing
may enter `Running`. Failure (deadline, early child exit) kills and
reaps the child, marks the `Slot` `Failed`, and returns the new
distinct **`RuntimeError::ReadinessFailed { url, detail }`** —
post-spawn, so it feeds the S-03 breaker exactly like a health
failure (phase-based classification; never preflight).

### Opt-in sentinel

`Recipe.launch.sentinel: Option<bool>` in core (serde default
`None` = off, omitted on serialization; scheduler
`unwrap_or(false)`). Default OFF everywhere — no recipe sets it.
When `Some(true)`, after `/v1/models` passes the supervisor POSTs
one minimal chat completion (`Say pong.`, `max_tokens: 16`,
non-streaming) to `{upstream-origin}/v1/chat/completions` using
the first listed model id (fallback: recipe id) and requires a
coherent completion: valid JSON whose first choice carries
nonempty text (`message.content` string or text parts, or legacy
`text`). Shape only, never exact-match. Timeout is its own
`DEFAULT_SENTINEL_TIMEOUT` = **30s** (per-request plus wrapper),
independent of the shared health budget — slow-prefill false
positives are the accepted opt-in tradeoff. Failure kills/reaps,
marks `Failed`, and returns the distinct
**`RuntimeError::SentinelFailed { detail }`**, also feeding the
breaker. Sentinel-off tradeoff (documented + tested): a garbage
completion is never probed and the `Slot` runs.

**Sibling-mirror flag (future, not edited here):** the sibling
`strixd-recipes` validator/schema does not yet allow
`launch.sentinel` (its `deny_unknown_fields`/`LAUNCH_KEYS` would
reject `sentinel = true` in a recipe TOML). Catalogs built by the
recipes repo therefore cannot contain the field yet; strixd core
accepts it today (TOML + catalog JSON). A sibling mirror (schema +
validator key) is required before any recipe may set it.

### `Warming` + observability

`SlotState::Warming` (`"warming"`, serde-additive) sits between
health-ok and `Running`. The supervisor publishes a `Slot`
snapshot on every state transition (`SlotLaunch.state_tx`); the
scheduler drains those into the pending record in
`reconcile_pending`, so `Starting`/`Warming` are observable via
`list_slots` while the starter thread still owns the supervisor
(a `Running` snapshot is capped back while pending — the
completion outcome is what flips the record). Exhaustive-match
audit: core `as_str`, supervisor `poll_child` (child exit while
`Warming` => `Failed`), scheduler `prune_dead` (pools `Warming`
with `Starting`/`Running`), store boot reconcile (persisted
`warming` is stale alongside `pending`/`starting`/`running`).
Web `Slot.state` is a plain `string`, so `warming` flows through
with no web state change; web `RecipeLaunch` gains additive
`sentinel?: boolean`.

### Single dispatch predicate + gateway refusal

ONE definition: `SlotScheduler::is_ready_for_dispatch(&Slot)`
(scheduler.rs) — `state == Running` only. Grep-provable:

```text
$ grep -rn "pub fn is_ready_for_dispatch" crates/
crates/strixd-runtime/src/scheduler.rs:    pub fn is_ready_for_dispatch
```

Gateway consumption (all three dispatch paths funnel through
`SlotBackend::ensure_loaded`): the `SchedulerWorker` checks the
predicate on its pre-load snapshot AND on the loaded `Slot`; a
refusal returns `GatewayError::SlotNotReady { slot_id }`, mapped
to a structured `503` — OpenAI envelope with
`code: "slot_not_ready"`, `type: "server_error"` (message names
the slot); Anthropic envelope `type: "api_error"` (message names
the slot). Scheduler-level `ensure_loaded` pending semantics are
preserved (direct callers still await/reattach a pending start);
the prompt refusal fires at the gateway dispatch seam, reachable
in practice for a detached pending load (e.g. its original caller
cancelled) whose slot is observable as `Warming`.

### Tests (acceptance mapping)

Supervisor (fake upstream routing health/models/chat):
empty `/v1/models` => `ReadinessFailed` + `Failed` + pid reaped;
garbage models body => `ReadinessFailed`; slow-but-correct models
within budget => `Running` with `Starting -> Warming -> Running`
observed on the state sink; sentinel-on garbage completion =>
distinct `SentinelFailed` + reaped; sentinel-off same garbage =>
`Running`; sentinel-on coherent => `Running`; parser tables for
models/sentinel/`upstream_origin`.
Scheduler: readiness failure leaves no live slot and feeds the
breaker exactly once (immediate retry `CrashLooping`, zero builds
via counting factory); `Warming` observable during gated-models
readiness via `list_slots` and predicate-refused, then finalizes
to `Running`; `launch.sentinel = Some(true)` recipe with garbage
completion => `SentinelFailed` + breaker; predicate state table
(only `Running` ready). Existing scheduler/gateway fakes now
declare the models probe and serve a nonempty `/v1/models`
(assertions unchanged).
Gateway: `MockBackend::not_ready` drives `503` +
`code: "slot_not_ready"` on `/v1/chat/completions` and the
Anthropic `503` envelope on `/v1/messages`.
Core: `launch.sentinel` absent=`None`/omitted, present parses;
`SlotState::Warming.as_str() == "warming"`.

## S-05 (issue #31) — watchdog tick, slot tombstones, lifecycle events, `stalled`

Adapted from Hal0's push fail-watcher (`slots/watchdog.py`
`SlotWatchdog._fail_watch_loop`): a background loop judges live
`Slot`s on (a) child liveness and (b) repeated health-probe
failures, with `Warming` judged on liveness only. Strixd's shape
differs in ownership: one scheduler worker thread already owns
every `Slot`, so a single periodic tick replaces Hal0's per-slot
tasks (and its self-cancellation/lock dance is unnecessary —
`&mut self` serializes everything).

### Tick threading

`SlotScheduler::watchdog_tick(now_ms)` (runtime) runs prune, then
probes. The gateway worker loop `select!`s the command channel
against `tokio::time::interval` (default **3s**, spec range 2–5s;
`SchedulerBackend::with_mode_and_store_and_host_memory_and_watchdog_interval`
configures it, zero sanitizes to the default; missed ticks `Skip`,
never burst). **Accepted delay (S-29):** a long `Ensure` load is
handled inline on the same worker, so ticks fire between commands
and can be delayed by a load. No lane restructuring here — that is
S-29's scope; the tick is delayed, never starved out permanently.
Worst-case tick duration is sequential by design: prune polls
cost ≤200ms per `Slot` only when a starter thread wedges without
acking, probes ≤ probe_timeout (2s) per Running-idle `Slot` —
≈ `N_slots × 200ms + N_running_idle × 2s` wedged, milliseconds
plus fast local probes healthy. Probes are not parallelized
(the live set is a handful of `Slot`s).

### Tombstones: classification (what records, what does not)

`SlotTombstone` (core; a dead-`Slot` record, never a `Slot`):
`{slot_id, recipe_id?, pid?, last_error, died_at_ms, exit_code?,
exit_signal?, exit_status?, flap_count}` in a scheduler-side ring
bounded at **64** FIFO entries (`SLOT_TOMBSTONE_RING_CAPACITY`).
Exit info is captured by the supervisor's poll (`last_exit_info`:
code/signal/display string) and rides the starter-thread `Poll`
ack (`SlotPoll`).

Recorded **exactly once per death**, only at the central
death-discovery site `prune_dead_at` (every entry point and the
tick funnel here; the record leaves the live map in the same pass,
plus a slot-id+pid dedupe guard). Tombstoned: a `Slot` that was
live (`Running`/`Starting`/`Warming` state on a non-pending
record) whose child is found dead. NOT tombstoned:

- **Load failures** (spawn/health/readiness/sentinel/start-thread
  death): no live `Slot` was ever inserted (confirmed-cleanup) or
  the reservation is retained-`Failed`; the S-03 breaker already
  reports them. This includes a `Warming` child that dies
  mid-readiness (the supervisor converts that to a readiness load
  failure) — pending records are starter-owned and judged by
  their outcome, never by the tick. A `Warming` `Slot` with a
  live child is therefore never tombstoned.
- **Deliberate stops**: explicit `unload` of a live `Slot`, LRU
  eviction, gateway shutdown drain. (An `unload` whose
  entry-point prune finds the child *already* dead records the
  death in that prune, then the same call's tombstone-only
  branch clears the just-recorded tombstone as operator cleanup
  — see the flap paragraph below.)

Every recorded death emits a `warn!` lifecycle event carrying
`slot_id`, `recipe_id`, `pid`, state at death, exit info, and
`flap_count` — no silent suppression at any count. `flap_count`
counts consecutive recorded deaths per slot id; a successful
reload removes the tombstone record (live wins, `info!` event)
but **not** the count (a reload-then-die sequence is the only way
a second death can occur, and it must read 2, 3, …).

Flap resets are operator-only and success-only (review M-1/M-2,
symmetric):

- Operator `pin` resets flap **only when the pin succeeds** (live
  `Slot`, or a breaker record it cleared — the two `Ok` paths); a
  `SlotNotFound` pin changes nothing, flap included (pinned by
  test: tombstone-only id, failed pin, reload+die still reads 2).
- `unload` resets flap whenever it clears state: live-`Slot`
  removal, breaker-record clear, **or tombstone-only clear** —
  unloading a dead id is the operator explicitly clearing its
  tombstone record, so the tombstone is removed too and the call
  reports `Ok(true)` (truly unknown ids stay `Ok(false)`).
- The gateway's stored-pin **state restoration** on reload uses
  `pin_for_state_restore`, NOT operator `pin`: restoration is not
  operator intent, so flap survives it (die → reload-with-stored-pin
  → die reads 2; pinned by scheduler + gateway tests). Breaker
  reset semantics are unchanged (already cleared by the
  successful load restoration follows).

**Persistence seam (deliberate):** tombstones are in-memory only
(v1, like the breaker) — no store table this issue; a restart
starts with an empty ring. The S-01 store rows for pruned `Slot`s
keep their existing lifecycle with one exact guarantee (review
M-3): the scheduler counts tombstones recorded since the last
sweep ack (`unacked_tombstone_count`, incremented by
`record_tombstone` on **every** discovery path — tick or any
entry-point prune), and the gateway tick sweeps evicted
`running` rows iff that count is > 0 at tick time, then acks the
count it observed. So a tombstoned `Slot`'s persisted `running`
row is swept best-effort (warn-only on store failure, acked
after the attempt) by the first tick after its death was
discovered by any path — or by the pre-existing load/shutdown
sweeps, whichever comes first. It is NOT swept by the discovering
entry-point call itself (non-tick commands never sweep).

### `stalled`: real probe, report-only

Decision: **real health re-probe** (not the `last_used` fallback,
which false-positives on idle-but-healthy `Slot`s). The scheduler
retains each `Slot`'s health URL at registration and owns a
bounded `reqwest` client; each tick probes every live,
non-pending, `Running`, **idle** (`users == 0` — a long in-flight
run holds health down by itself, Hal0's serving guard) `Slot`
sequentially with a **2s** timeout (`set_watchdog_probe_timeout`
for tests). Failure = transport error, timeout (hung peer), or
non-success status. **3** consecutive failures
(`STALL_PROBE_FAILURE_THRESHOLD`) set `stalled: true`
(serde-additive on core `Slot`, omitted when `false`; scheduler
stamps it from the streak on every `list_slots` clone); one
success clears it. Transitions log (`warn!` on entry with the
streak, `info!` on recovery).

Scope limits, explicit: `stalled` is **report-only** — the child
is never killed on it and `is_ready_for_dispatch` is unchanged
(`Running` only; a stalled `Slot` stays dispatchable, pinned by
the predicate test). Killing/gating a hung `Slot` is an operator
action (`unload`) this issue, matching S-05's "report, do not
kill". `Warming`/`Starting`/pending and in-use `Slot`s are never
probbed. A child dying mid-probe is pruned next tick.

### API + web shape

`GET /api/v1/slots` changed from a bare array to the envelope
`{"slots": [...], "tombstones": [...]}` (the additive-field
choice for S-05; consumers: web `getSlots()` now returns
`SlotsListResponse` and reads `.slots`, CLI `slots list` passes
raw JSON through unchanged). `SlotBackend::tombstones()` defaults
empty for mock/unavailable backends; `SchedulerBackend` serves
the ring via a worker command. Live `Slot` JSON gains `stalled`
only when true. Web types: `Slot.stalled?`, `SlotTombstone`,
`SlotsListResponse` (additive).

### Tests (acceptance mapping)

Scheduler: SIGKILL fake child -> `watchdog_tick` tombstones
exactly once (signal 9, flap 1, no duplicates on re-tick/re-query),
reload clears, repeat death flap 2; explicit unload of a live
`Slot` records nothing; ring unit (70 deaths -> 64 retained,
FIFO head `slot-6`, dedupe by slot-id+pid); controllable health
server failing then hanging (200ms probe timeout) -> `stalled`
at strike 3, pid alive throughout, recovery clears both modes;
gated-models `Warming` slot ticked while child alive -> no
tombstone, still `Warming`, not stalled; S-04 readiness-failure
test gains a no-tombstone assertion; predicate test pins
stalled-`Running` dispatchable. Supervisor poll captures exit
code/signal (asserted via the SIGKILL tombstone). Gateway worker
(50ms tick): kill -> after 750ms of *no backend calls* the first
`tombstones()` query returns the record stamped >250ms before
the query (background tick, not query-prune), flap 2 on repeat,
reload clears, explicit unload records nothing. API:
envelope + `stalled: true` only on the hung fixture +
tombstone field round-trip. Core: `stalled` absent-default /
skipped-when-false / present-when-true; tombstone round-trip.
Review-fix additions: failed (tombstone-only) `pin` leaves flap
at 2 after reload+die while tombstone-only `unload` clears
record+flap (`Ok(true)`, next death reads 1; unknown id stays
`Ok(false)`); `pin_for_state_restore` preserves flap (scheduler
unit + gateway stored-pin reload reads flap 2, pin restored);
entry-prune discovery increments `unacked_tombstone_count`
(scheduler unit) and a **file-backed store gateway test** proves
the next tick sweeps that death's `running` row while recording
nothing new itself; self-`exit(3)` child tombstones with
`exit_code = Some(3)`; in-use (`mark_in_use`) ticks accrue no
probe streak.

## S-06 (issue #32) — single lifecycle-budget constants + legal-transition guard

Hal0 pattern adopted (derivation only, read at
`/tmp/opencode/hal0-next2/src/hal0/slot_lifecycle_budget.py` and
`slots/state.py` legal map): one budget module because client and
server numbers drifted, a pure `slot_lifecycle_timeout_s(loads,
unloads)` derivation from per-phase primitives, and a legal-
transition map enforced by the manager. Hal0's values (180s
health, 930s load) are NOT imported; every strixd value below is
the pre-existing audited literal, centralized unchanged.

### Audit (non-test sources) → budget constants

New module `crates/strixd-core/src/budget.rs` (`pub mod budget`
in core `lib.rs`), owning `_S` seconds constants plus `Duration`
forms:

| Site (pre-S-06 literal) | Constant |
|---|---|
| supervisor `SlotLaunch::new` health 300s / poll 1s; gateway worker copy of the same pair passed to `ensure_loaded` | `HEALTH_TIMEOUT_S`/`HEALTH_INTERVAL_S` (+ `Duration` forms) |
| supervisor `STOP_GRACE` 5s TERM→KILL grace | `STOP_GRACE_S` |
| supervisor `REAP_TIMEOUT` 5s (`wait_bounded`) | `REAP_WAIT_S` |
| supervisor `PUMP_DRAIN_TIMEOUT` 2s | `PUMP_DRAIN_TIMEOUT_S` |
| supervisor health client timeout+connect 2s/2s | `HEALTH_REQUEST_TIMEOUT_S` (both calls) |
| supervisor `DEFAULT_SENTINEL_TIMEOUT` 30s (S-04) | `SENTINEL_TIMEOUT_S` (supervisor keeps a `pub(crate)` alias) |
| scheduler `WATCHDOG_PROBE_TIMEOUT` 2s (S-05) | `WATCHDOG_PROBE_TIMEOUT_S`; the 3-strike count stays scheduler watchdog policy |
| scheduler starter-stop ack wait 30s | `Duration::from_secs(lifecycle_timeout_s(0, 1))` — identical value |
| gateway `SchedulerBackend` `Drop` ack 35s / done 40s | derived: `lifecycle_timeout_s(0, 1) + STOP_GRACE` (=35s), plus `REAP_WAIT` (=40s) — identical values |
| gateway upstream client connect 10s / read 30s; runtime downloader + registry clients (same copy) | `UPSTREAM_CONNECT_TIMEOUT_S` / `UPSTREAM_READ_IDLE_S` |
| supervisor container terminate call bound 10s | `TERMINATE_CALL_TIMEOUT_S` |
| supervisor native `kill` call bound 2s | `SIGNAL_CALL_TIMEOUT_S` |
| CLI (`strixd-cli/src/main.rs`) | no duration literals exist (grep-verified); its `reqwest::Client::new()` stays intentionally unbounded — a total client timeout would change long-generation behavior, so no value is wired there |

Derivation (pure, saturating): `LOAD_BUDGET_S = HEALTH_TIMEOUT_S
+ SENTINEL_TIMEOUT_S` (330s — readiness shares the health window,
the sentinel runs on its own bound after it) and
`UNLOAD_BUDGET_S = TERMINATE_CALL_TIMEOUT_S + STOP_GRACE_S +
TERMINATE_CALL_TIMEOUT_S + REAP_WAIT_S` (30s: TERM call, grace,
KILL call, reap). `lifecycle_timeout_s(loads, unloads)` sums
them; `lifecycle_timeout_s(0, 1) = 30` is exactly the historical
scheduler ack bound.

Boundary, explicit: S-03 crash-loop breaker constants
(`30_000`/`300_000` ms, park-after, parked retry-after) stay in
the scheduler — breaker policy, not `Slot` lifecycle time. The
gateway watchdog tick interval (3s, `DEFAULT_WATCHDOG_INTERVAL`)
stays gateway worker cadence. Local poll cadences stay local
(supervisor exit poll 50ms, scheduler pending/control polls
10ms/200ms, scheduler log-reply wait 2s, gateway telemetry clamp
10ms): they bound polls, not lifecycle phases.

### Parity test

`budget::tests::lifecycle_literals_live_only_in_budget_module`
(core): scans the non-test prefix (up to the first
`#[cfg(test)]`) of supervisor/scheduler/gateway-lib/CLI-main
plus runtime downloader/registry, resolved via
`CARGO_MANIFEST_DIR`, `fs::metadata`-checked fail-loud (never
skipped), forbidding the centralized literal spellings per file
(the 2s spelling is banned only where no legitimate local 2s
remains — the scheduler's log-reply bound is the documented
exception). Test fixtures keep their short test durations by
construction (scan truncation). Proof during development: a
temporary `Duration::from_secs(300)` const added to
`supervisor.rs` made the test fail with "`supervisor.rs`
re-declares lifecycle literal `from_secs(300)`"; reverted after
capturing the failure, test green again.

### Legal-transition guard

`SlotState::can_transition(to)` + `SlotState::transition(to,
force) -> Result<SlotState, CoreError>` in core, with
`Slot::transition(&mut self, to, force)` applying it to a record
(illegal unforced moves return `CoreError::Validation` naming
both states and change nothing). Table derived from every
production assignment site audited (supervisor
start/spawn-error/early-exit/health-timeout/readiness/sentinel/
poll-exit/stop; scheduler outcome installs, retained-failure
installs, pending snapshot sync):

- `Pending -> Starting`
- `Starting -> Warming | Running | Failed` (health-only launches
  skip `Warming` — observed at the supervisor success site)
- `Warming -> Running | Failed`
- `Running -> Stopping | Failed` (unexpected child exit via poll)
- `Stopping -> Stopped`
- `Failed -> Stopping` (retrying stop of a retained child)
- `Stopped ->` terminal; self-transitions are not transitions

Production sites now go through the guard: supervisor
`set_state(state, force)` (warn-logs and refuses illegal moves,
physical cleanup continues; the launch-record `Starting` entry
is refused with `InvalidLaunch` before spawn) and scheduler
`transition_slot_state` / `sync_snapshot_state` helpers. The
snapshot helper replays the un-emitted initial `Starting` step
(`Pending -> Starting -> Warming/Failed`) because the supervisor
assigns `Starting` directly without a sink emission — the
record still only traverses legal edges. The ONLY force site is
the supervisor stop completion: after the child exit is
confirmed/reaped, `Stopped` is forced so a drifted record
(e.g. poll-stamped `Failed`) cannot strand a reaped `Slot`.
Proven at the real call site by
`stop_with_drifted_state_forces_stopped_after_confirmed_exit`
(record drifted to `Pending` mid-life; stop still reaps the
child and lands on `Stopped`). Direct test-fixture assignments
in test code are untouched (they construct drift/fixtures).

Exhaustive test: `slot_state_transition_table_is_exhaustive`
asserts all 49 (from, to) pairs against an explicit expected
matrix written in the test (independent of the impl match), plus
forced-transition landing and error-message naming; derivation
and value pins live in `budget.rs` tests. Store-row string
states (`failed`/`running` in `strixd-store`/gateway
reconciliation) are persisted-record reconciliation, not
`SlotState` lifecycle moves, and are out of scope.

## S-07 (issue #33) — per-`Engine` owned-flag screening for `extra_args`

Pattern adapted from Hal0 (`slots/argv.py` `_canon` at `:620-636`:
split `flag=value` before lookup, `_` reads as `-` in long flags,
short spellings fold onto their long partner; the managed-flag
denylist at `:160-169` screened at save and launch, ADR-0029
Dec.2). Hal0's llama-specific lists are **not** copied: every
spelling below is an adapter-injected flag verified in the M5
evidence above. One deliberate strengthening over Hal0's `_canon`
(which is token-exact): the attached short form (`-p8080`) also
matches, by the first-letter rule below.

### Per-`Engine` owned-flag tables (`EngineAdapter::managed_flags`)

Each adapter declares the spellings it injects itself — the
single source for launch screening (`EngineSpec::owned_flags`,
next to the `build_*_args` that emit them). The `mode` parameter
is carried for adapters whose container wrapping could inject
different `Engine` flags; all five inject identical `Engine`
flags in both modes (container harness flags `--name`,
`--network=host`, `--entrypoint=…` are `podman`/`docker` arguments
before the image, never `Engine` flags, and stay out of
`extra_args` scope — screening applies equally in container mode
to the tokens after the image).

| Engine | Adapter injects | Screened spellings | M5 provenance (upstream citations in the M5 entry above) |
|---|---|---|---|
| `libosmos` | `--config <pack> --host --port --ctx` | `--config`, `--host`, `--port`, `--ctx` | `README.md:137-140` flag table; no short spellings verified, none screened |
| `project-maya` | `--config <installed maya-<model>.json> --host --port` | `--config`, `--host`, `--port` | `--host`/`--port` `docs/FLAGS.md:127-128`; `--config` is the adapter's installed-config serving start (M5 CodeRabbit correction) |
| `gufo` | `serve --host --port llm --model --context` | `--host`, `-i`, `--port`, `-p`, `--model`, `-m`, `--context`, `-c` | shape `docs/server/README.md:8,113-115`; `-i`/`-p` aliases `docs/cli/serve.md:35-36`; `-m`/`-c` aliases `docs/cli/text.md:8-11` |
| `crucible-strix-halo` | `serve <checkpoint> --host --port --ctx` | `--host`, `--port`, `--ctx` | `docs/SERVER.md:5-6` host/port, `:24` `--ctx` example; checkpoint is positional, so no model-path flag exists to own |
| `llama-cpp` | `--model --host --port --ctx-size` | `--model`, `-m`, `--host`, `--port`, `--ctx-size`, `-c` | `tools/server/README.md:101` `-m, --model`; `:50` `-c, --ctx-size`; `:199-200` host/port |

`gufo` flags are screened by token match over the appended
`extra_args` regardless of the `serve`/modality position they
follow in the assembled argv.

### Two screening layers

- **Save (`strixd-core`):** `Recipe::validate()` screens
  `launch.extra_args` against `UNIVERSAL_MANAGED_FLAGS` — the
  documented union of the five tables above (`--host`, `--port`,
  `--config`, `--ctx`, `--ctx-size`, `--model`, `--context`,
  `-i`, `-p`, `-m`, `-c`). Core has no adapter, so this
  engine-agnostic union is the save-time set; a runtime test
  (`universal_managed_flags_match_adapter_union`) pins it to the
  union of the adapter tables so the two cannot drift. The error
  is `CoreError::Validation` naming the declared flag, the
  offending token, and the universal owner. Catalog loading goes
  through the same screen: `RecipeCatalog::from_json` /
  `load_from_path` validate every `Recipe`.
- **Launch (`strixd-runtime`):** `EngineSpec::build_command`
  screens `extra_args` against its own `managed_flags(mode)`
  before building/wrapping the command (both modes). This
  per-`Engine` screen is authoritative at launch — it also
  guards `Recipe`s that reach the adapter without save-time
  validation. The error is `RuntimeError::InvalidLaunch` naming
  the declared flag, the offending token, and the owning
  `Engine` (kebab-case `Engine` string).

### Matching rules (shared matcher in `strixd-core`)

- Case-sensitive: no case folding (`--Port` never matches
  `--port`); flags are case-sensitive upstream.
- Long flags: the name before any `=` must match exactly after
  `_`→`-` folding applied to BOTH declared and user spellings
  (`--ctx_size=8192` matches `--ctx-size`); `--ports` does not
  match `--port` (no prefix matching outside the `=` split).
- Short flags: the FIRST letter after `-` decides — `-p`,
  `-p=8080`, and the attached-value form `-p8080` all match a
  declared `-p`. Letters after the first are never treated as
  separate bundled shorts: every owned short here takes a value,
  so an `Engine` parser consumes the rest of the token as that
  value anyway (a bundle starting with an owned letter is
  rejected; bundles starting with other letters pass — documented
  residual, no bundled form of the OWNED shorts is verified in
  the M5 evidence).
- Token scan, no value consumption: a bare `--port` matches
  whatever token follows (even one intended as its value), and an
  owned-looking token matches even in value position after a
  non-owned flag.
- A bare `--` stops screening: tokens after it are positional in
  the `Engine`'s own parsing too, so they pass through untouched
  (adapters append `extra_args` last, keeping this consistent).
- Malformed tokens (`=x`, bare `-`, `--=x`) match nothing and
  pass through; argv arrays only, never shell-joined.

### Duplicate owned flags: shared last-wins helper

`dedupe_owned_flags_last_wins` runs on adapter-assembled argv in
`build_command` (after `build_args`, before `extra_args` are
appended by `finish`): if an adapter ever injected the same owned
flag twice, only the last occurrence survives, at its last
position — the `Engine`s' own last-wins semantics, made
deterministic. Occurrences group as `(flag, value?)` (joined
`--flag=value` and attached `-fvalue` carry their value;
otherwise a following non-flag token is the value) and key on the
declared spelling. The five `build_*_args` each inject every
owned flag once, so the helper is a no-op today and is unit-tested
directly. User duplicates of NON-owned flags are never deduped —
they pass through and the `Engine` last-wins them itself.

### Tested residuals (unscreened by design)

- Flags NOT in the M5 verified tables above stay unscreened —
  including Hal0's host-owned/preset lists, which are not copied.
- `project-maya` `--model-dir` / `--context`: verified upstream
  setup flags (`docs/FLAGS.md:78,108`) the adapter deliberately
  never injects on a serving launch, hence not owned and
  unscreened (pinned by a launch pass-through test referencing
  this residual).
- Positional `extra_args` tokens (e.g. a second positional for
  `crucible`'s checkpoint slot) are not flag tokens and stay
  unscreened; screening is token-match over flags only.
- Short bundles whose first letter is not owned (see above).

### Sibling catalog check (executed)

A throwaway integration test (run, then removed — it depends on
the sibling checkout existing) loaded
`../strixd-recipes/dist/catalog.json` via
`RecipeCatalog::load_from_path` and re-validated every entry:
19/19 `Recipe`s pass under the new rules. Their current
`extra_args` are only `--speculative`, `--dflash2`, and
`--flash-attn on` — none owned by any adapter or in the universal
set.

## S-08 (issue #34) — route-class table + CI ratchet + auth-status endpoint

Pattern adapted from Hal0: ordered rules with unclassified
requests falling to the most restrictive class
(`security/exposure.py` ordered `RULES`, unclassified → admin;
pinned `Hal0ai/hal0@next/2.0` `21401b7`). The strixd table is
`strixd-gateway/src/authz.rs` (`ROUTE_CLASSES`, first match
wins), consulted by `require_auth` in `lib.rs` before any
credential check. Explicitly **not** Hal0 posture-OFF:
refuse-to-start (`validate_bind_auth`) is untouched.

Behavior is preserved exactly (one-bit): `Public`
(`/healthz`, SPA fallback, `GET /api/v1/auth/status`) never
requires a credential; `Inference` (`/v1/models`,
`/v1/chat/completions`, `/v1/responses`, `/v1/messages`),
`Management` (read/stream `GET /api/v1/*`) and
`ManagementWrite` (mutating `POST`/`PUT`/`DELETE /api/v1/*`)
pass on loopback binds and require a valid bearer credential
(in-memory or store-backed API key, or the UI token as bearer)
on non-loopback binds. The `ManagementWrite` split is
classification-only groundwork for S-40 tiers/rotation — no
tier enforcement ships in S-08. Unclassified `(method, path)`
pairs deny by default as `ManagementWrite` (prefix rows for
`/api/v1/{*path}` and `/v1/{*path}` precede the SPA rule).

Method audit (preserved): the auth layer runs before method
routing, so `HEAD`/`OPTIONS` on protected paths required a
credential on LAN pre-S-08 and still do — `HEAD` follows the
`GET` table entry (axum `get(...)` serves `HEAD`), `OPTIONS`
matches no method entry and lands in the deny-by-default class
(`401` without a credential, `405` with one). `/healthz` and
the SPA fallback sit outside the auth layers, so their
`HEAD`/`OPTIONS`/non-`GET` behavior (`405`/`404` from the
handlers) is public and unchanged.

`GET /api/v1/auth/status` returns `{bind_loopback,
auth_required, presented_tier}` with `presented_tier` ∈
`loopback|unauthenticated|api_key|ui_token`. It is public
(wired outside the auth layer; classified `Public`): a LAN
caller without a credential gets `200` +
`auth_required: true` + `presented_tier: "unauthenticated"` —
the surface the `WebUI` needs instead of a dead `401` page.
An invalid presented key is indistinguishable from a missing
one (no existence oracle) and key material is never echoed.
Loopback precedence: on a loopback bind the tier is `loopback`
and no credential is consulted; when one string matches both
an API key and the UI token the tier is `api_key`.

Ratchet design (chosen approach (b), source-scan parity in the
S-06 style): the `authz` unit test scans the production
`.route("...")` registrations in `lib.rs`/`api.rs` (path
literal plus chained `get(`/`post(`/`put(`/`delete(` tokens up
to the next registration or router terminator) and asserts
parity with `ROUTE_CLASSES` in both directions — every
registered `(method, pattern)` has a table row and every
method-specific non-wildcard row has a registration — plus a
duplicate `(method, pattern)` detection. Dev proof: a
throwaway `GET /api/v1/throwaway-unclassified` registration
failed the ratchet (`unclassified route registered: GET
/api/v1/throwaway-unclassified`), then was reverted.

## S-09 (issue #35) — pre-auth `Origin` check for state-changing requests

Adapted from Hal0's pre-auth `Origin` defence
(`api/auth.py:786-856,1347-1381` at the pinned Hal0 commit
`21401b7`), implemented in the new
`strixd-gateway/src/origin.rs` and consulted by `require_auth`
in `lib.rs`; the S-08 `classify_route` table is reused as-is
(no second path table, table order untouched).

Decisions:

- **Ordering: Origin first.** Classification → Origin check
  (non-`Public` classes only) → loopback bypass → bearer
  credential, at every bind posture. A cross-origin probe
  gets `403`, never `401`, so it learns nothing about
  credential validity; the loopback bypass does not exempt
  the check (a page on another origin driving the loopback
  daemon through a victim browser is the rebinding/`CSRF`
  vector this targets).
- **Methods:** only `POST`/`PUT`/`PATCH`/`DELETE` are
  checked. `GET`/`HEAD` are exempt reads; `OPTIONS` is
  exempt (preflight is not state-changing; no `CORS` layer
  exists, and `OPTIONS` on a protected path still needs a
  credential on LAN under the auth layer, then `405`).
- **Absent `Origin`** (curl/scripts) is unaffected on every
  bind. A present `Origin` must be allowlisted or
  IP-literal same-host (`Origin` authority == `Host`
  authority, case-insensitive, default-port normalized:
  `http`⇔80, `https`⇔443, missing `Host` port takes the
  `Origin` scheme default).
- **Rebinding exclusion (Hal0 `auth.py:807-811`):** the
  same-host shortcut applies only to IP-literal hosts. A
  DNS-name `Host` never takes it — under rebinding the
  attacker controls DNS, so a matching DNS `Origin`/`Host`
  pair proves nothing. DNS-name origins (incl. `localhost`
  dev origins and the `WebUI` under a hostname) must be
  allowlisted explicitly.
- **Env:** `STRIXD_ALLOWED_ORIGINS` — comma-separated
  `scheme://host[:port]` entries, parsed at boot
  (`env_gateway_config`, now fallible;
  `GatewayState::with_origin_policy`). **Fail-loud:** an
  invalid entry is a boot error (`InvalidConfig` naming the
  entry), never a silent skip — a skipped typo would be a
  silent hole. Empty entries (trailing commas) are skipped,
  matching `parse_env_api_keys`.
- **Fail-closed parsing:** malformed `Origin` (unparseable,
  multiple headers, non-UTF8, `null`, userinfo, path beyond
  `/`, query/fragment, bad port) ⇒ `403`, no panic. The
  `403` body names the policy without echoing the raw
  `Origin` value (`origin_forbidden` code); the server log
  gets a truncated, control-stripped rendering.
- **Envelopes per surface:** `/v1/*` → OpenAI shape
  (`code: "origin_forbidden"`); `/v1/messages` → Anthropic
  `api_error` shape (no code field, as in that envelope);
  `/api/v1/*` → management shape (`code:
  "origin_forbidden"`).
- **Future WS (S-41):** `origin_allowed(method, origin, host,
  allowlist)` is the method-aware wrapper;
  `OriginPolicy::origin_permitted(origin, host)` is the
  method-agnostic core a `WS` upgrade handler (a `GET`
  handshake, exempt above) must call directly. Unit tests
  cover the WS-shaped handshake against the core.

## S-10 (issue #36) — request-id + access-log query scrub + mgmt error `details`

Adapted from Hal0's pure-ASGI request-id middleware, query
scrub, and validation `input` stripping (pinned Hal0 commit
`21401b7`). Implemented in the new
`strixd-gateway/src/request_id.rs` (middleware + scrubbed span)
and `api.rs` (management `details`); `tower-http` `0.6` with
the `trace` feature (already in the lock graph via `axum`)
provides `TraceLayer`.

Decisions:

- **Layer order: request-id outermost, trace inside it.**
  `request_id::instrument` wraps the assembled router last
  (`router.layer(trace).layer(request_id)` — last-added runs
  first), so the id is resolved and planted as an extension
  BEFORE the trace span is created, and the `X-Request-Id`
  response header is stamped after every inner layer — auth
  `401`, `Origin` `403`, fallback `404`, `500`s, SPA, and `SSE`
  connects (header at connect time; the body is never touched,
  so streams pass through unbuffered). `tower-http`'s
  `SetResponseHeaderLayer` was rejected: its maker closure
  sees only the response, so it cannot echo a per-request
  validated id or plant the extension.
- **Validity (echo rule):** non-empty, ≤128 bytes, RFC 9110
  `token` characters only (no whitespace/CRLF/controls/
  separators/non-ASCII). Absent or invalid ⇒ minted `UUIDv4`
  (`uuid` was already a workspace dependency; no new crate).
  The sanitized id replaces the request header downstream.
- **Scrubbed span:** `ScrubbedMakeSpan` records `method`,
  `path` (query string dropped — `?api_key=...` never reaches
  a log line), and `request_id` at `INFO`;
  `DefaultOnRequest`/`DefaultOnResponse` are raised to `INFO`
  (the access-log pair), body-chunk/eos hooks disabled.
  Handler logs inherit the span fields. No other gateway site
  logs a URI/query (origin rejection logs the path only).
- **S-12 seam (exact):** the id rides request extensions as
  `strixd_gateway::RequestId` (defined in `request_id.rs`,
  re-exported at the crate root; `RequestId::as_str()` /
  `Display`). Handlers extract
  `axum::extract::Extension<RequestId>` or read
  `request.extensions().get::<RequestId>()`; S-12's audit
  writer consumes it from there. Always present on routed
  requests (minted when absent/invalid).
- **Management `details`:** the management envelope gains
  `error.details.fields[{loc,msg,type}]` on validation `400`s
  only (`bad_request_detailed`/`bad_request_field`/
  `bad_request_body` in `api.rs`); all other management errors
  keep their historical shape, and the `OpenAI`/`Anthropic`
  envelopes are byte-identical (existing suites pin them;
  their raw-serde interpolation in `completion_meta`/
  `anthropic_meta` is deliberately untouched per spec).
  Handlers now take raw `Bytes` + `parse_json_body` instead of
  axum's `Json<T>` extractor (whose rejection has no such
  shape), and every management JSON-body request struct
  gained `#[serde(deny_unknown_fields)]` (mirroring
  `strixd-core`). Documented exception: `RunnersQuery` (the
  one `GET` query struct) stays permissive — axum's `Query`
  rejection for an unknown key would be a plain-text `400`
  bypassing the management envelope, so unknown query keys
  remain ignored.
  Mapping (never any submitted VALUE; the raw serde text is
  used only to extract a field NAME for three shapes):

  | serde failure | `loc` | `type` |
  | --- | --- | --- |
  | `missing field \`X\`` | `[X]` | `missing_field` |
  | `unknown field \`X\`` | `[X]` | `unknown_field` |
  | `duplicate field \`X\`` | `[X]` | `duplicate_field` |
  | EOF (empty/truncated) | `[]` | `eof` |
  | syntax | `[]` | `syntax_error` (+line/column) |
  | data/shape mismatch | `[]` | `invalid_type` (+line/column) |
  | IO | `[]` | `io_error` |

  Post-parse validation (empty fields, gate-report rules,
  runner query filters, …) maps to `validation_error` with
  `loc=[field]` where one field is named, else `[]`;
  `Route::validate()` likewise `loc=[]` — its message names
  the submitted alias (the caller's own identifier in its own
  error; accepted, no body dump). Raw-interpolation audit:
  the remaining `{error}` interpolations in `api.rs` are
  store/backend/runner-client errors (not request-body serde
  errors), left as-is; the two former request-serde sites
  (`invalid recipe_ids`, validate) are converted above.
  Acceptance field: `POST /api/v1/prompts` missing `title`
  ⇒ `details.fields[0].loc == ["title"]`.

## S-35 (issue #15) — `RunnerEntry.supports` core mirror + build-floor refusal

Typed mirror of the sibling `strixd-runners` publication-gate
`supports{}` (branch `feat/issue-15-supports-publication-gate`,
PR #24). The publication gate itself stays runners-side CI
(`scripts/check-publication-gate.py`); core only parses,
validates, and refuses a positively below-floor selection.

- **Shape (bit-compatible with sibling `runners.json`):**
  `RunnerSupports { draft_kinds: Vec<String>, min_build:
  Option<u64> }` (field order `draft_kinds`, then `min_build`;
  `min_build` skipped when `None`). `RunnerEntry.supports` is
  `Option<RunnerSupports>`, defaulted and skipped when `None`,
  serialized **between `recipe_dir` and `channels`** to match the
  sibling field order exactly (the brief said "after channels";
  the sibling-verified order won — flagged for Depth-0).
  Back-compat: absent ⇒ `None` (all pre-S-35 entries; sibling
  `runners.json` today carries `supports` on exactly the two
  llama entries, 6 entries total — executed parse check, §
  below); present-but-empty `{}` ⇒ `Some(default)`. No
  `deny_unknown_fields` on the manifest family (sibling gate
  owns unknown-key rejection publisher-side); `RunnerEntry`
  never had the attribute, so sibling `supports` parsed by
  being ignored before this slice.
- **Validation** (`RunnerSupports::validate`, mirroring
  `RunnerRelease::validate`, called from
  `RunnerManifest::validate`): `min_build == Some(0)` rejected
  naming `runners[<id>].supports.min_build`; every
  `draft_kinds` entry must satisfy `!is_blank_or_whitespace`,
  rejected naming `runners[<id>].supports.draft_kinds[<i>]`
  **without echoing the offending value**. Sibling-only rules
  (draft-kind uniqueness, unknown `supports` keys) are
  deliberately not duplicated core-side — the gate owns them.
- **Parse rule (Depth-0 ruling — supersedes the brief's
  fail-closed suggestion for unparseable versions):** the
  sibling `BUILD_RE = (?<![A-Za-z0-9])b(\d+)(?![A-Za-z0-9])` +
  `_floor_errors`, mirrored regex-free in
  `registry::version_build_number` (leftmost `b` at
  start-or-non-alphanumeric boundary, ASCII digit run, then
  end-or-non-alphanumeric). `select_release` refuses
  (`RuntimeError::RunnerBuildBelowFloor { runner_id, required,
  actual }`, naming entry + both builds) **only** when the
  pattern matches and the parsed build is `< min_build`.
  No match (date `2026.1`, semver `v1.2.3`, `HEAD`-sha, glued
  `xb123`/`b123x`, missing `version`) ⇒ floor passes, never
  refuses — identical outcome to the sibling gate. A matched
  digit run overflowing `u64` counts as satisfying the floor
  (overflow-as-above-floor, matching the sibling's
  arbitrary-precision compare). Floor is evaluated only after
  the single entry is picked and its release is populated;
  `null` channel ⇒ `ChannelUnavailable` unchanged, floor never
  evaluated. ASCII-digit restriction vs Python `\d` (which also
  matches Unicode decimal digits) is accepted: release
  versions are ASCII in practice.
- **No `RunnerEntry` literals existed** to update (every
  construction site parses JSON; grep-verified) — the new field
  is compile-transparent workspace-wide.
- **Executed sibling check (throwaway, removed after run):**
  `origin/feat/issue-15-supports-publication-gate:runners.json`
  through `RunnerManifest::from_json` ⇒ `entries=6,
  supports_present=2` (`llama-cpp-rocm-gfx1151`,
  `llama-cpp-vulkan`, each `{draft_kinds: [], min_build: null}`
  ⇒ `Some` with `min_build: None`). Committed parser tests use
  inline JSON in that exact shape.

## S-11 (#37) — redaction core at choke-points

Rust port (core subset, hand-rolled — no `regex` dependency) of
Hal0's `redaction.py` (`Hal0ai/hal0@next/2.0` @ `21401b7`:
`SENSITIVE_KEY_RE`, `is_token_count_key` carve-out, `{value,set}`
projection, `LOG_SECRET_RE` + shape rules) in
`crates/strixd-core/src/redaction.rs`, wired at the gateway seams
below. Exported for S-12's audit dump (`redact_config`,
`redact_value`, `redact_log_line`, `redact_text_tree`, `MASK`).

**Pattern table (core):**

| Hal0 source | Ported rule |
|---|---|
| `SENSITIVE_KEY_RE` (:49-65) | key-NAME contains `secret/token/password/pass/salt/api?key/access?key/private?key/encryption?key`, `==key`, or ends `_key` (ci) ⇒ value → `{value:"***REDACTED***",set:<non-null/non-empty>}`, whole subtree |
| `is_token_count[_key]` (:1533-1542) | `*tokens` key with NUMBER/`null` value passes (`max_tokens:4096`); string/list/object still redacted |
| `LOG_SECRET_RE` + shape rules (:126-152,:916-975) | prefix-preserved masking: `Authorization:` (known scheme kept; raw 8+ masked), bare `Bearer`, long `client_id=` (16+), URL userinfo password (colon-less 16+ whole), secret `--flag`, secret `NAME[=:]value` incl. `*_KEY=`/`KEY=`, quoted/escaped-quoted values and plain/escaped quote-wrapped names, known prefixes whole-masked ≥20 body (`hf_ sk- gh*_ github_pat_ xox*- hal0ak_`), `AKIA`+16, JWT `eyJ…` (segments ≤1024 scan-capped); packed `;`/`,` tails fail closed (#2529 core, packed heads re-recognize `MASK` values so pass-2 is stable); glued prefixes/JWT mask from prefix start |

**Choke-points (gateway `api.rs`/`lib.rs`):** slot-logs SSE lines
redacted on READ (`log_line_payload` — engine stdout);
key-name projection on list/get/create route echoes, runner
manifest; text-tree + projection on slot list (tombstone
`last_error`), recipe list (+ `extra_args` argv split-token pass),
runner URLs; text-tree on download echoes (`source` userinfo);
gate-report document redacted before BOTH stored `report_json`
and response, text-scanned again in `benchmark_json` re-echo;
synthesized error messages scanned (`backend_error`,
`store_failure`, `backend_unavailable`, runners client/fetch
errors). Deliberately NOT redacted: inference pass-through bodies
and streams, success AND upstream-error (byte fidelity is a
feature — boundary commented at `proxy_to_upstream`); doctor
(sysfs-only, no secret values today); chats/prompts (user
content). `ApiKeyConfig` stores hashes only — no plaintext echo
exists to redact (verified).

**Deviations from Hal0 (final):** already-projected values kept
(idempotent empty-string case; Hal0 flips `set:false→true`);
`token_count` singular in numeric carve-out; `-key` suffix counts;
raw `Authorization` masks first token only (Hal0: to header end);
JWT segments scan-capped at 1024; `redact_value` is the recursive
form here (Hal0: single-value projection); no literal harvest,
swallowed-secret machinery, or audit-argument masking.
Complexity: name/flag rules run-start only (`-` is a name char,
Hal0 #2501 — an interior-start version measured 16.5s on a 200k
hyphen run; regression tests pin `--token-x-`×20000).

**Fixture-corpus honesty:** Hal0's pinned corpus
`tests/fixtures/redaction_shapes.json` could NOT be read in this
environment — a local secret-scan hook blocks the file (fake
secrets trip it) and was not bypassed. Strixd's corpus
(`crates/strixd-core/tests/fixtures/redaction_shapes.json`, 48 log
cases + 8 config cases) is therefore AUTHORED from the Hal0
source patterns cited above, one+ case per pattern family, with
idempotency asserted on inputs and outputs — an adapted subset,
not the upstream corpus verbatim. Lead to flag the waiver to
Depth-0.

## S-12 (#38) — durable audit table for management mutations

Migration `0003_audit.sql` (sequenced after `0002` via the single
embedded `sqlx` migrator — Hal0's three-authority split is the
anti-pattern avoided): `audit {id INTEGER PK AUTOINCREMENT, ts_ms,
actor, action, target, outcome CHECK IN ('ok','error'), message,
before_json, after_json, error, duration_ms CHECK >= 0,
request_id}` + indexes on `ts_ms`/`action`/`outcome`. The
`INTEGER AUTOINCREMENT` id (deviation from the house `TEXT` uuid
resource ids, deliberate): the table is an ordered append-only
log, and a monotonic id is the `ts_ms` tiebreak for ordering and
stays monotonic across retention deletes.

**Writer:** `with_audit` in `crates/strixd-gateway/src/api.rs`
(Hal0 activity/__init__.py:449-505 precedent — outcome recorded
AFTER the body, ok+error, duration+request_id, then the original
response propagates unchanged: a failed unload of an unknown
`Slot` still 404s). Each mutating handler is a thin audited
wrapper over its unchanged `*_inner` body: `before` is a
pre-mutation snapshot where cheap (live `Slot` JSON for
pin/unload; existing chat/prompt-metadata/benchmark JSON for
update/delete; `NULL` for creates), `after` is the response
payload JSON on success (or the envelope `error.message` → `error`
column on failure). Best-effort sink (S-01 posture): insert
failure warns and never fails the mutation; no-store states
(tests/dev) skip silently at `debug` (documented). The response
body is buffered bounded (16 MiB cap; every wired handler
returns small JSON, no streaming mutation exists) to derive
`after`; status/headers/bytes forward verbatim.

**Action catalog** (dot-style; `target` = primary id/alias, or the
`after` snapshot's `id`/`alias` for generated-id creates):
`slot.pin`, `slot.unload`, `route.create`, `download.create`,
`chat.create`, `chat.update`, `chat.delete`,
`chat_message.create`, `prompt.create`, `prompt.update`,
`prompt.delete`, `benchmark.create`, `benchmark.delete`,
`gate_report.create`.

**Actor design:** `require_auth` plants an `ActorInfo` extension
(tier + fingerprint) on every pass path before handlers run (the
S-10 `RequestId` seam's sibling; pass/fail decisions unchanged,
API-key precedence over UI token preserved, store lookup still
short-circuited behind in-memory/UI matches). `actor` =
`loopback` | `ui_token` | `unauthenticated` |
`api_key:<fp>` where `<fp>` = first 8 hex chars of the matched
STORED hash (in-memory `ApiKeyConfig` or store record) — never
plaintext, never recomputed from presented material; the bearer
string itself is touched only inside the constant-time compares
the middleware already did. No new auth tiers (S-40's groundwork
untouched). Missing extension (handler reached outside the
layered router) falls back to the bind posture.

**Redaction (S-11 helpers, double-pass):** write path —
`before`/`after` snapshots pass `redact_text_tree` then
`redact_config`; `target`/`error` pass `redact_log_line`. Read
path (`GET /api/v1/audit`) re-parses and re-redacts snapshots and
log-line-scans `message`/`error` again (Hal0 double-pass lesson:
rows written before a helper change cannot smuggle secret-shaped
text past the read). Data minimization: snapshots are the
resource's existing echo MINUS user-content bodies — chat-message
`content` and prompt `body`/`system_prompt` are stripped
(`strip_snapshot_keys`; prompt `before` is metadata-only by
construction), so message/prompt bodies never enter the audit
table at all. (A secret planted in a prompt TITLE is still
masked by the text scan — `api_key=…` in a string value — while
the create response echo keeps the caller's title verbatim:
redaction is audit-side only.) `message` column stays `NULL`
today (no handler produces a distinct summary; reserved).

**Query:** `GET /api/v1/audit?since=&action=&outcome=&limit=`
(classified `Management`; ratchet row added in the GET Management
run, ahead of the prefix deny). `since` = inclusive `ts_ms >=`
epoch-millis cursor; non-numeric/negative ⇒ structured `400`
(S-10 `details`). `outcome`/`action` filter literally (no match
⇒ empty page). `limit` default 200, clamp max 1000,
non-numeric/non-positive ⇒ `400`. Rows oldest-first
(`ts_ms, id`), snapshots returned as parsed JSON values.

**Retention:** boot-only prune in `run_serve` (after store
connect + slot reconciliation; never mid-flight):
`STRIXD_AUDIT_RETENTION_DAYS` (default 90) age cutoff +
`STRIXD_AUDIT_MAX_ROWS` (default 100_000) oldest-excess cap, via
`Store::prune_audit` (age `DELETE`, then `id IN (SELECT … ORDER BY
id LIMIT excess)`). Defaults live in `strixd-store`
(`DEFAULT_AUDIT_RETENTION_DAYS`/`DEFAULT_AUDIT_MAX_ROWS`);
config-file keys are S-28 territory (not added here). Invalid
env values warn + fall back to defaults (retention is
non-security-critical — deliberately unlike the fail-loud
`STRIXD_ALLOWED_ORIGINS`); prune failures warn and never block
boot; pruned count logs at `info`. No metrics (S-37).

## S-13 (#39, strixd slice) — named gates made real: pinned cargo-deny in CI + ShellCheck scope

Scope: strixd repo only. Sibling slices (Python validator tests in
strixd-runners/strixd-recipes; `runners/*/build.sh` shellcheck) are
separate issues and were not touched.

**Reusable-workflow findings (read before duplicating):** the local
`dead-code-and-deps.yml`/`code-quality.yml`/`hygiene.yml` are thin
callers of `Heretek-AI/.github` reusables pinned at
`d83e83a385e803588b3d9db161b72e1da8c92830`. Reading
`dead-code-and-deps.yml` at that SHA: its `rust-hygiene` job installs
with unpinned `cargo install --locked cargo-machete cargo-deny` and
runs `cargo deny check` with
`continue-on-error: ${{ needs.detect.outputs.blocking != 'true' }}` —
and this repo's caller passes `blocking: false`, so that deny run is
advisory-only (the PASS seen in PR checks never blocked a merge).
code-quality (aislop) and hygiene (zizmor/typos) run no deny and no
shellcheck. **Overlap decision:** keep the reusable as the fleet
advisory scan; add the blocking, pinned deny step to the inline rust
job named "Rust fmt, clippy, test, deny" in `ci.yml` (flipping the
reusable to `blocking: true` would also harden deptry/skylos/fallow/
gdstyle fleet behaviour — out of scope here). Duplication is
intentional: advisory scan vs merge gate, different pinning.

**Pinned cargo-deny (rust job, after Test):** version 0.20.2 (the
locally verified baseline; latest upstream is 0.22.3 — not adopted,
0.20.2 is proven green on this lockfile/config). nfpm-style
SHA-verified install copied from `release.yml`:

- x86_64: `cargo-deny-0.20.2-x86_64-unknown-linux-musl.tar.gz`
  sha256 `9f12ed4c49936e09b48bf862b595cde2fe64fcbd9d74dfacac6131ca824c8d5f`
- aarch64: `cargo-deny-0.20.2-aarch64-unknown-linux-musl.tar.gz`
  sha256 `995c82be0defc7a025cae49a2aa2644ce8245c9a3318fc4103907c6a285e8c7d`
- Source: `https://github.com/EmbarkStudios/cargo-deny/releases/download/0.20.2/<asset>`
  (recorded in the workflow comment). Both hashes match the upstream
  `.tar.gz.sha256` release assets byte-for-byte (downloaded and
  compared); the workflow verifies with `sha256sum -c` before install
  and fails closed on mismatch/unknown arch. Step: `cargo deny check`
  (advisories+bans+licenses+sources).

**deny.toml hygiene:** no policy change — `ignore = []` stays empty
(green without exemptions), `multiple-versions = "warn"` stays warn,
license allow-list unchanged. Rationale comments added in-file:
MPL-2.0/CC0-1.0 produce 2 `license-not-encountered` warnings (exit 0);
kept because transitive deps can appear under feature/target variance
and pruning risks a red gate for no security gain. 11 duplicate-crate
warnings (windows-sys ×3, getrandom ×3, syn, hashbrown, …) are
transitive and exit 0. Verified exit codes locally with the pinned
binary: full check and each section (advisories/bans/licenses/sources)
exit 0, final line `advisories ok, bans ok, licenses ok, sources ok`.

**Lefthook:** pre-push `cargo-deny` job no longer swallows failures
(`|| echo WARN` removed) — when cargo-deny is installed it fails on a
nonzero `cargo deny check` (warning-only findings exit 0, so dev loops
are unaffected). Missing binary keeps the documented house policy:
WARN + fail-closed unless `LEFTHOOK_STRICT=0`; CI is the enforcing
gate either way. Header advisory list updated to drop cargo-deny.
Note lefthook.yml is fleet-synced from Heretek-AI/.github — mirror
this change upstream so org-sync does not revert it.

**ShellCheck (this repo's scope):** tracked `*.sh` =
`.claude/hooks/{post-edit-format,pre-bash-guard,pre-edit-guard,stop-verify-gate}.sh`
only (no `packaging/*.sh`, no `scripts/` in this repo today). New
`shellcheck` job in `ci.yml`: pinned ShellCheck v0.11.0 (same version
as local), nfpm-style SHA-verified install — x86_64
`shellcheck-v0.11.0.linux.x86_64.tar.xz` sha256
`8c3be12b05d5c177a04c29e3c78ce89ac86f1595681cab149b65b97c4e227198`,
aarch64 sha256
`12b331c1d2db6b9eb13cfca64306b1b157a86eb69db83023e261eaa7e7c14588`
(koalaman publishes no checksum file; hashes computed from the
release assets and re-verified on a second download — identical).
Run step enumerates `git ls-files -z -- '*.sh'` so future
`packaging/*.sh`/`scripts/*.sh` are covered automatically, and skips
cleanly if the set is ever empty. Lefthook pre-commit already had a
blocking shellcheck job (`glob: "*.sh"`, staged files) — unchanged.

**Seeded-error proofs (local, not committed):**

- Bad license: doctored copy of deny.toml with `MIT` removed from
  `allow`, run with the pinned binary
  (`cargo-deny --config <copy> check licenses`) ⇒ exit 4,
  `error[rejected]: failed to satisfy license requirements` …,
  final line `licenses FAILED`. The CI step runs the same
  `cargo deny check`, so this fails CI by construction.
- Shell error: appended `echo $SEEDED_UNQUOTED` to
  `.claude/hooks/pre-edit-guard.sh`, ran the CI-equivalent
  pinned-shellcheck loop over `git ls-files '*.sh'` ⇒ exit 1
  (SC2086/SC2317); reverted with `git checkout`.

**Local gates (verbatim, trimmed):**

```
$ actionlint            # (all workflows, incl. edited ci.yml)
actionlint_exit:0
$ lefthook validate
All good
$ printf ... | sha256sum -c -   # both pinned tarballs, workflow shape
...cargo-deny-0.20.2-x86_64-unknown-linux-musl.tar.gz: OK
...shellcheck-v0.11.0.linux.x86_64.tar.xz: OK
$ .scratch pinned cargo-deny check   (and local cargo deny check)
advisories ok, bans ok, licenses ok, sources ok   (exit 0)
$ cargo fmt --all -- --check  → fmt_exit:0
$ cargo clippy --workspace --all-targets -- -D warnings  → clippy_exit:0
$ cargo test --workspace  → test_exit:0
```

tombi/taplo not installed locally, so the deny.toml comment edit was
not tombi-verified; comments are plain TOML comments and
`cargo deny check` re-verified green on the edited file.

## S-15 (#40, strixd slice) — immutable publication: tag policy, collision preflight, verify-published, release-check ritual

Scope: strixd repo only. The sibling slice (the same preflight in
`strixd-runners:.github/workflows/nightly-build.yml`) is NOT in this
change and was not touched; see "Sibling seam" below.

**Hal0 discipline adapted, not copied:** Hal0's
`src/hal0/release/policy.py` (`ReleasePolicy.from_tag`, preview/stage
grammar, older-line final moves no pointer, newest-final param),
its `release.yml` collision check (fail on an asset name that
already exists) + read-only `authorize-pointer` job (re-download by
tag, recompute digests, compare manifest targets/prerelease/latest
against policy), and its 8-gate `scripts/release-check.sh`
(fail-closed gates, `--local` publication-read-only rehearsal that
never authorizes, embedded freshness/counts checker) were read at
the pinned Hal0 checkout and adapted to strixd's shape: strixd
publishes a binary + `.deb`/`.rpm` + `SHA256SUMS.txt` (no PyPI, no
channel manifests yet — those are S-16), so there are no pointer
manifests to move; the policy's `pointer`/`github_latest` fields
carry the eligibility decision into `gh release create` flags.

**Policy grammar decisions (`scripts/release-policy.py`, stdlib
only):** stable `vX.Y.Z`; preview `vX.Y.Z-(alpha|beta|rc).N` (the
accepted suffix set; `alpha.0` valid). All numeric components
reject leading zeros (semver) and are ASCII-only (`[0-9]`;
non-ASCII digits rejected, never normalized); absurdly long digit
strings are a clean grammar error, never an int-overflow
traceback. Build metadata (`v1.2.3+build`) is
REJECTED, not stripped — two tags could otherwise share one
packaged `STRIXD_VERSION` and defeat version equality, which is
the point of the module. `-nightly.*`/`-dev.*` are rejected for
strixd tags (nightly Runner publication lives in strixd-runners).
Invalid tags exit 1 with the grammar named on stderr (CLI `--check`
is the workflow-gate spelling; plain mode prints the policy JSON).
`rc != final` is structural: a preview is `channel=preview`,
`is_prerelease=true`, moves only the `preview` pointer, and
`v1.3.0-rc.1` never satisfies `v1.3.0`. Pointer rules with
`current_stable` supplied: newer stable → `stable` pointer;
older-line stable (v1.2.4 under current 1.3.0) → `pointer=None`,
reason `older-line`; tag == current → `pointer=None`, reason
`already-current` (decided: not an error — re-dispatch of the
current line belongs to the collision preflight below, which
decides idempotent-skip vs fail; the policy layer never moves a
pointer onto the same version). `current_stable=None` (not told)
keeps a stable tag pointer-eligible (Hal0 precedent); the workflow
always supplies the line when releases exist (highest stable tag
by numeric tuple via the policy module itself over
`gh release list --limit 1000` — release-list order is creation
order, so a later-created backport must not win; residual: beyond
1000 release creations the true maximum could fall outside the
window and mis-set `--latest` on an older-line publish — revisit
with pagination if the release count ever approaches that).
`current_stable` itself must be a clean final `X.Y.Z` (leading `v`
allowed); a prerelease current line is an error.
`SCHEMA_FLOOR = 3` duplicates `schema_version()` in
`crates/strixd-store/src/lib.rs` (source of truth; its
`schema_version_tracks_latest_migration` test pins 3) because
stdlib scripts cannot import the Rust crate; `release-check.sh`
fails on drift (see below).

**release.yml changes:** new FIRST `policy` job (contents: read)
runs `--check` on `inputs.tag || github.ref_name` and outputs
tag/version/channel/prerelease/latest/pointer — an invalid tag
fails pre-build. `build` now needs `policy` and forwards its
version (the old hand-rolled tag validation is gone; policy is the
single grammar). `publish` (contents: write, unchanged minimal
scope) gains a collision preflight BEFORE any upload:
`gh api repos/<repo>/releases/tags/<tag>` distinguishes absent
(404 → plain `gh release create --verify-tag` with
policy-derived `--prerelease`/`--latest`) from present; when
present, every to-be-uploaded asset must already exist with the
same `sha256:` digest and the asset sets must be exactly equal —
all-identical → idempotent skip with a notice (re-dispatch
succeeds, nothing uploaded); any differing/missing/extra asset,
a missing remote digest, or a non-404 API error FAILS the job
before upload. No `--clobber` text remains anywhere in the
workflow (verified by grep count 0) and assets are never
overwritten. New read-only `verify-published` job (needs policy +
publish, contents: read only, no checkout): `gh release
download <tag>` into a temp dir, then recomputes every asset's
SHA-256 and requires equality with BOTH `SHA256SUMS.txt` and the
API `assets[].digest` values, plus exact asset-set equality
across downloaded/API/`SHA256SUMS.txt` — mismatch exits 1.
**Dry-run dispatch:** `workflow_dispatch` gains `dry_run`
(boolean, default FALSE — decided for backward compatibility: an
existing dispatch already means "release this tag", and silently
flipping the default would surprise operators; tag-push behaviour
is unchanged). With `dry_run=true` only the policy job runs and
prints the policy JSON; build/publish/verify are all gated on
`github.event_name == 'push' || !inputs.dry_run`, so a dry run
cannot publish. `ci.yml` gains a `release-policy` job (contents:
read) running `python3 -m unittest discover -s scripts/tests`.

**release-check.sh (bash, shellcheck-clean; `--local` is the only
mode — there is no authorizing mode):** header + final line state
`LOCAL REHEARSAL ONLY — not a release authorization`; it never
tags/publishes/uploads. Gates: (a) `cargo fmt --check`, clippy
`-D warnings`, `cargo test --workspace`, `cargo deny check`;
(b) WebUI `bun run lint && bun test && bun run build` (deps
assumed present, no install) + fallow (binary, else the CI-pinned
`npx --yes fallow@3.53.0` fallback, else FAIL); (c) runner-pin
readiness via `STRIXD_RUNNERS_URL` (the env var `strixd-cli`
reads; verified at `crates/strixd-cli/src/main.rs` — no URL is
invented): configured → the manifest must be reachable (curl, or
an existing `file://` path); unset → SKIP-noted, never passed;
(d) schema floor: extracts `schema_version()` from
`crates/strixd-store/src/lib.rs` and fails on any drift from
`SCHEMA_FLOOR` in `scripts/release-policy.py`; (e) package
contents: builds the nfpm `.deb` (building `strixd-cli` first if
`target/release/strixd` is absent) with stdlib-python ar/tar
parsing and asserts `usr/bin/strixd` +
`usr/lib/systemd/user/strixd.service` (today's `packaging/nfpm.yaml`
paths; S-17 changes the service model and this expectation);
(f) `--gate-report <path>` runs `scripts/check-gate-report.py`,
otherwise SKIP-noted. STRICTNESS DECISION (fail-closed): a missing
required tool (cargo, cargo-deny, python3, bun, fallow/npx, nfpm,
curl when a runners URL is set) FAILS with an install hint —
pinned versions point at the SHA-verified installs in `ci.yml`/
`release.yml`. The two operator-supplied evidence gates (runners
URL configured, gate report supplied) SKIP-note instead, because
`--local` cannot fabricate that evidence; skips are listed and
never reported as passes. Python `scripts/tests` also run as a
gate (they guard the ritual itself, per S-13).

**Gate-report checker input contract vs sibling schema (flagged
mismatch):** the sibling schema `strixd.verified-gate.v1`
(`strixd-runners/scripts/validate-gate-report.py`; also emitted by
strixd's `POST /api/v1/benchmarks/gate-report`) has fields
`schema`, `runner_id`, `result` (`pass|fail`), `sha256`, `version`,
optional `url`/`hardware`/`metrics` (free-form objects) and
`evaluated_at` — it has NO rows, summary counts, or named checks.
`scripts/check-gate-report.py` therefore accepts two shapes:
(1) a wrapper shape (Hal0 field names): `evaluated_at` (or Hal0
`generated` epoch), `summary{total,pass,fail,skip|skipped,
deferred,running}`, `rows[{name,status}]` with statuses
`pass|fail|running|skip|skipped|deferred`, optional embedded
`required` names; (2) the sibling shape, mapped to one synthesized
row `{name: runner_id, status: result}` plus any named checks under
`metrics.checks`/`hardware.checks` when present. Documented limits
of the mapping: a sibling-shaped report can only satisfy a
required-row name equal to its `runner_id` (or a `checks` entry) —
it cannot prove other named checks, and this checker (stricter
than the sibling validator) REQUIRES `evaluated_at` because
freshness cannot be proven without it. Rules in both shapes:
counts==rows (total and per-status, recomputed from rows; JSON
booleans and unknown summary keys rejected), ≤24h old, ≤5m future
skew (`--now` injectable, RFC 3339 or epoch), fail==0 counted from
rows, any `running` row fails (unfinished gate is not evidence),
at least one pass row, and NAMED-ROW PASS REQUIRED — every
required name (embedded list ∪ `--require` CLI) must have a
passing row; a missing required row fails even when all present
rows pass, and a skipped/deferred/running/fail required row fails.
Tests: tampered counts, stale, future-skew, fail row, missing
named row, skipped-required, malformed JSON all exit 1; coherent
fresh reports (both shapes) exit 0. NOTE the follow-up this
implies: strixd's gate-report export (M11) emits only the sibling
shape, so a future release gate that needs named rows must either
wrap it (as above) or extend the export — not decided here.

**Sibling seam (not touched):** `strixd-runners`'s
`nightly-build.yml` publish job still overwrites assets in place
when the dated release already exists (rerun-safety), and its
bundle-attach step does the same for `runners.json.bundle`. The
S-15 sibling slice should apply the same discipline there
(same-name+same-digest idempotent skip, differing digest = fail,
no overwriting upload), adapted to its rerun semantics (same run
id + date on job rerun legitimately reproduces identical bytes).
Until that lands, the two repos' publication guarantees differ —
flagged for the sibling slice owner.

**S-16 hook point:** signature/bundle re-verification lands inside
`release.yml`'s read-only `verify-published` job (a marked TODO
comment sits above the digest step; deliberately no placeholder
step). The policy module's `channel`/`is_prerelease`/
`github_latest` outputs are the inputs such a job would check the
published flags against, mirroring Hal0's `authorize-pointer`.

**Verification (this host):** python unittests (54: policy grammar/
pointer/CLI + checker freshness/coherence/named-row/sibling
mapping), `shellcheck scripts/release-check.sh`, `actionlint`,
`grep -c clobber .github/workflows/release.yml` → 0, full Rust
gates (`fmt --check`, clippy `-D warnings`, `cargo test
--workspace`, `cargo deny check`), and `scripts/release-check.sh
--local` with the pinned nfpm 2.49.2 installed into `.scratch/bin`
(SHA-256 verified per `release.yml`) since nfpm is not on this
host's PATH — see the commit message / PR for the verbatim trimmed
output. `dpkg-deb` is also absent on this host, which is why the
package gate parses the ar/tar with stdlib python instead.

## S-16 (#41, strixd slice) — signed channel manifests: cosign keyless bundles, authenticate-before-parse, `verify-channel` verb

Scope: strixd repo only (this change). The sibling slice it mirrors
is `strixd-runners` PRs #25/#28 (S-43 catalog signing harness +
nightly/promote wiring; read read-only from
`origin/feat/issue-16-sign-runners-catalog` and
`origin/feat/issue-16-signing-wiring`). Hal0 evidence (cosign
keyless `sign-blob --bundle`, self-verify under production identity
pinning, manifest authenticated before parsing at
`updater.py:125,1066`) is taken from the consolidated synthesis
(`/tmp/opencode/hal0-report-evidence/SYNTHESIS-Hal0-to-Strixd.md`
S-16 section) and the issue text: no Hal0 checkout exists on this
host, and no Hal0 file was re-read here — flagged, not fabricated.

**Identity (confirmed Depth-0 decision, implemented exactly):**
single program identity — cosign **3.1.7** keyless
`sign-blob --bundle` (bundles only; Rekor entry inside the bundle
survives certificate expiry; **no** legacy `.sig`/`.crt` pair),
issuer `https://token.actions.githubusercontent.com`, core subject
exactly
`https://github.com/Heretek-AI/strixd/.github/workflows/release.yml@refs/heads/main`
(the Fulcio certificate URI SAN, which is what cosign
`--certificate-identity` matches; the `repo:…` spelling is the
GitHub OIDC subject claim, not the SAN — corrected in review).
Same bundle format and verifier pattern as the runners sibling
(`sign-blob --bundle` + `verify-blob --bundle
--certificate-identity … --certificate-oidc-issuer …`, pinned
identity, self-verify before publish/commit).

**Ref/subject mechanics — the one forced design consequence
(flagged prominently):** a tag-push run of `release.yml` has
`ref=refs/tags/<tag>`, so its OIDC subject would be
`…release.yml@refs/tags/<tag>` and the pinned `@refs/heads/main`
verifier would reject anything it signed; signing there is
therefore *worse than useless* (a plausible-looking bundle under
the wrong identity). The runners workflows sign in-line because
they run on `main` themselves (schedule/dispatch). For strixd the
mirror is: tag push builds/publishes unsigned (S-15, unchanged);
the new `sign-channel` job runs **only on `workflow_dispatch`
dispatched from `main`** (`github.ref == 'refs/heads/main'`, tag
via the existing `tag` input), where the subject is exactly the
pinned identity. That dispatch's publish job is the S-15
idempotent path (identical assets → skip) when the tag push
already published, or the create path when dispatched first —
either way one operator action (`workflow_dispatch` from `main`
with the tag) completes a signed release, and *no* deviation from
the confirmed subject was needed. `workflow_run` was considered
and rejected: a `workflow_run`-triggered signing job would live in
a differently-named workflow (wrong subject) or a second
self-triggered `release.yml` run (loop machinery, policy re-entry
for an event shape the policy job does not speak) — strictly more
fragile than the dispatch, which reuses the whole S-15 chain.

**Channel manifests (`scripts/release-manifest.py`, stdlib only;
`packaging/release-manifest.schema.json`, draft 2020-12,
`additionalProperties: false`):** one manifest per release for the
Channel it moves — stable → `stable.json`, preview →
`nightly.json` (the S-15 `preview` pointer *is* this program's
nightly Channel file; the glossary's `Channel` term is the
runners.json promotion tier, a different axis, and no new term is
introduced). Only the moved pointer's manifest is generated per
release; the other Channel's file is a different release's asset.
One refinement, required for the dispatch flow above: a stable
tag equal to the current line (`pointer_reason ==
"already-current"`, `pointer=None`) **is** signable into
`stable.json`. Without it the primary flow could never sign: by
dispatch time the tag push has already made the tag current, so
policy reads it as already-current. An older-line backport
(`pointer_reason == "older-line"`) still generates **no**
manifest by design (it moves no pointer). Fields: `schema_version`
(manifest format, `1`), `version` (tag), `channel`
(`stable|nightly`), `url_deb`/`url_rpm` (exact predictable
`…/releases/download/<tag>/<asset>` URLs for `release.yml`'s
`strixd_<version>_amd64.deb` / `strixd_<version>-1.x86_64.rpm`
naming), `signer_identity`/`signer_issuer` (the pinned constants),
`min_schema_version` (`SCHEMA_FLOOR` imported from
`release-policy.py` — one floor, drift-checked by the release
ritual), `upgrade_from` (both channels: the eligible tag created
immediately before this tag — a creation-order boundary fixed at
this tag's creation, so later backports cannot change it on
redispatch; else `null`), and
`published_at` (the release API's `published_at`, so idempotent
re-dispatches regenerate byte-identical manifests — deliberate,
see the upload step). **Deviation from the issue sketch:**
`sha256` is split into `sha256_deb` + `sha256_rpm`. One field
cannot name two different digests; with no legacy consumers a
clean dual-field schema beats an ambiguous sentinel. The
generator computes both digests from the *downloaded published*
asset bytes (never a local build) and fails closed on wrong
asset names, missing assets, non-tag `upgrade_from`, or a
non-RFC-3339 `published_at`.

**`release.yml` changes:** (a) S-15 publish preflight tolerates
exactly the four S-16 channel-asset names as remote-only extras
(the sign job appends them after publish; anything else extra,
anything missing, or any digest mismatch still fails pre-upload)
— the comment and the embedded python both say so. (b) New
`sign-channel` job (`contents: write` + `id-token: write`, nothing
else): decide eligibility from the policy outputs via
`release-manifest.channel_file_for_policy` (unit-tested); download
the published assets by tag and re-authenticate their digests
against `SHA256SUMS.txt` *and* the API before generating/signing
anything; generate the manifest; install pinned cosign; `sign-blob
--bundle … --yes`; self-verify under the pinned identity; upload
append-only (**no `--clobber`**: an existing pair must verify and
match the regenerated manifest byte-for-byte or the job fails —
bundle bytes are *kept*, since each signing mints a fresh
ephemeral certificate/Rekor entry, so they differ per signing by
design while manifest bytes are the identity); then commit
`packaging/channel/<channel>.json{,.bundle}` to `main` with the
sibling's bot pattern (`[skip ci]`, token-URL push) — **committed
beside the catalogs, mirroring the runners**, as Depth-0 directed
for the dispatch-on-main case. Signing tooling is checked out
from `main` (the dispatch ref); artifact bytes/digests always
come from the published release. (c) `verify-published` (the S-15
TODO replaced): still `contents: read` only, now also `needs`
`sign-channel` and runs when it succeeded *or was skipped*
(tag-push runs: digest verification only, with a loud
::notice:: that signing is pending dispatch). When a manifest is
present it is **authenticated before parsing** (`cosign verify-blob`
with the pinned identity/issuer), then parsed and cross-checked:
policy channel file, `version == tag`, exact expected URLs,
recomputed deb/rpm digests vs `sha256_deb`/`sha256_rpm`, pinned
signer fields, schema version/floor sanity. Its SHA256SUMS
expectation now excludes the appended channel pair (still
API-digest-checked). A manifest without a bundle, two channel
files, a manifest on a no-pointer release, wrong identity, or any
tamper fails the job non-zero.

**cosign pin provenance (re-verified here, not copied):** cosign
3.1.7 `cosign-linux-amd64`
`51c91de4d1a42872db0067b48518175e8cb08f6c1d53c21bdc8cb1c552f53afe`
and `cosign-linux-arm64`
`c84ae4e7cf6e53144927a255cc74f160d737d916332d2e78eec681ec33b90977`
were downloaded from `sigstore/cosign` releases and matched
against the official `cosign_checksums.txt` on this host
(2026-12-21); the full hashes are pinned in both workflow install
steps with a provenance comment. Flags were taken from the
downloaded binary's `--help` (`sign-blob --bundle/--yes`,
`verify-blob --bundle/--certificate-identity/
--certificate-oidc-issuer`), never guessed. Local tamper proof
with a throwaway local key pair in `.scratch` (offline bundle,
`--rekor-threshold=0` equivalent): verify of the untampered blob
→ `Verified OK`; 1-byte-appended copy → exit 1
(`invalid signature …`); keyless verify of the local-key bundle →
exit 1. Keyless signing itself needs GitHub OIDC and cannot be
exercised locally; the committed regression is the CLI shim suite
below, and the first real signed publish proof is CI/manual on
the first dispatched tag.

**CLI (`crates/strixd-cli`):** new read-only `verify-channel`
subcommand (`--manifest` required, `--bundle` defaulting to
`<manifest>.bundle`, `--identity`/`--issuer` defaulting to the
pinned constants, `--cosign-bin`/`$STRIXD_COSIGN_BIN`, `--json`).
It invokes `cosign verify-blob` by explicit argv (no shell), and
**only on success reads and parses the manifest**, then validates:
schema version, tag shape, channel, exact expected asset URLs for
`version`, lowercase 64-hex digests, pinned signer fields
(`deny_unknown_fields` mirrors `additionalProperties: false`), and
`min_schema_version <= strixd_store::schema_version()` — the CLI
already depends on `strixd-store`, so no new crate edge beyond
adding the `serde` derive dep it already uses transitively via
the workspace. Missing cosign is a clean error naming the install
hint; any auth failure exits non-zero *as an auth failure* (tested:
invalid-JSON manifest + failing shim reports authentication, not
parsing). Deliberately **not** folded into `doctor`: doctor is
host diagnostics (sysfs/config), `verify-channel` is artifact
authentication — different inputs, different failure meanings;
the issue allowed either placement. Unit tests use a generated
shim `cosign` (argv assertions incl. the exact pinned identity/
issuer, exit-code plumbing, wrong-identity rejection, post-auth
digest-floor/unknown-field rejections) because CI has no
real-Rekor fixtures offline.

**Verification (this host):** python unittests (81: S-15 suites +
manifest channel selection incl. already-current/older-line,
previous-tag selection, build/validate tamper cases, schema-file
pins, CLI gates), `cargo fmt --check`, clippy `-D warnings`,
`cargo test --workspace` (incl. the 6 `verify-channel` tests),
`cargo deny check`, `actionlint` clean on `release.yml` (after
fixing its two shellcheck notes), plus the local-cosign tamper
proof above. Not verified: a real keyless sign/verify round-trip
(needs a main-branch dispatch), and `verify-published` against a
live signed release — both are first-tag CI/manual events, stated
here rather than claimed.

**S-16 reviewer fix round (post-auth completeness hardenings; the
primary cosign authentication was intact throughout):** (1) Both
validators now reject `min_schema_version == 0` (schema minimum 1;
Python already did — verified live pre-fix and now pinned by a
regression test — the CLI hole is fixed) and require channel/version
coherence: stable tag ⇔ `channel: "stable"`, preview tag ⇔
`"nightly"`, decided by the S-15 policy parser in Python and by the
stable-grammar shape in Rust, plus rejection of unparseable
versions in both. The generator never emits these shapes; the
validators remain defense-in-depth against hand-crafted manifests.
(2) The sign job's digest authentication now fails closed on a
*missing* `SHA256SUMS.txt` or API entry for the deb/rpm (previously
only a mismatching entry failed). (3) Channel-asset tolerance is
scoped to **this release's expected pair** derived from policy, in
both the publish preflight and `verify-published` (digest step and
auth step alike): the other channel's pair, a stray single file of
either pair, or any channel asset on a no-pointer release fails;
either file of the expected pair present requires both, cosign-
verified, before parsing; both absent remains the tag-push
digest-only path. `--identity`/`--issuer` help text now warns that
overrides weaken the production pin (local/test proofs only).
Regression coverage: CLI shim tests (floor-0, nightly-on-stable,
stable-on-rc, garbage version, coherent pairs pass) and mirrored
Python unittests; workflow embedded-Python scenario simulations
(stub cosign) for the pair logic. Full gates re-run green.

(S-17 correction to the S-15 entry above: the shipped unit is
now `/usr/lib/systemd/system/strixd.service` and
`release-check.sh` asserts that path with the user-unit path
forbidden; the "today's paths" wording quoted there is the
pre-S-17 state. The original S-17 note recorded container mode
as unsupported under the DynamicUser system service (no
subuid/subgid, no runtime dir, NoNewPrivileges blocks
newuidmap); #240 supersedes that limitation with a static
`strixd` account (sysusers.d + postinstall subuid/subgid),
working HOME/XDG_RUNTIME_DIR, `NoNewPrivileges=no`, and explicit
`KillMode=control-group`, while keeping the other sandbox
directives — see README "Service (systemd)". Explicit
Tier Store dirs must live under $STATE_DIRECTORY or
ReadWritePaths; writing the compiled model_dir default
verbatim counts as unset for the system-mode remap.)

## S-18 — diagnosis-shaped doctor (frozen ids, evidence, next steps, confidence)

Serde-additive over the legacy `DoctorCheck{name,status,detail}`
(kept byte-stable; existing detail strings are unchanged and
still pinned by the S-02/M3 tests). Every check now also carries
`id` (frozen `snake_case`, snapshot-pinned in
`doctor_diagnosis_snapshot_pins_frozen_ids_and_fields`),
`severity`, `confidence`, `evidence: Vec<String>`, `next_steps:
Vec<FixStep{id,label,command,stdin?}>` (`stdin` present only on
steps whose command consumes input, e.g. the ttm `tee` step), and `fixable` (`true` iff some
step carries a command). Ids are stored as owned `String`s
(values are string literals at each site) so `DoctorReport`
still round-trips through serde from owned buffers. Today
`id == name` for every check; the fields are separate so a
display rename can never break consumers keyed on `id`.

**Frozen id list (11 sysfs checks, in report order):**
`amd_gpu_card`, `ttm_pages_limit`, `host_memory`,
`kernel_string`, `dev_kfd`, `dev_dri_render`,
`render_node_char_device`, `user_groups`, `rocm_current`,
`container_runtime`, `o_direct_nvme_tier_dir` — plus the
CLI-side `config` check (a corrupt existing config; full
diagnosis via `DoctorCheck::config_error`, severity `fail`,
confidence `high`,
evidence = the formatted detail, which already carries the
config path from `load_config`). Adding or renaming an id
must deliberately update the snapshot test. No
`schema_version`/`checked_at` was added: not spec'd, avoided.

**Severity (derived, never stored independently):** `Pass` →
`ok`; `Warn` → `warn`; `Fail` → `fail`, except the two
critical findings — `amd_gpu_card` Fail and `dev_kfd` Fail →
`critical`. `DoctorReport.ok` semantics unchanged: `true` iff
no check is `Fail` (critical counts as fail for `ok`).

**Confidence rationale (Hal0 rule: `high` only for an
unconditional direct probe this run; never high on inference):**

| check | high when | medium when |
|---|---|---|
| `amd_gpu_card` | vendor read / canonical dir scanned | — |
| `ttm_pages_limit` | stat+read performed (incl. missing/garbage observed) | — |
| `host_memory` | counters read | `MemTotal` unread — claim inferred from the unread `meminfo` path, which the evidence names |
| `kernel_string` | osrelease read | osrelease unreadable/empty (evidence names the path) |
| `dev_kfd`, `rocm_current` | stat performed (incl. observed missing) | — |
| `dev_dri_render` | canonical `/dev/dri` listed this run | — |
| `render_node_char_device` | metadata mode bits observed per candidate | — |
| `user_groups` | both files read (Pass and missing-group Warn) | a file unreadable (evidence names it) |
| `container_runtime` | an executable file found on PATH | PATH walk found nothing (ambient env, inferred) |
| `o_direct_nvme_tier_dir` | open probe succeeded, or open refusal / not-a-directory observed | skipped (unconfigured), missing dir, or empty dir with nothing to probe |

**Next steps:** only for actionable Fail/Warn; `Pass` ⇒ empty.
Actionable steps reuse the `setup_plan` ids in plan order
(`ttm-modprobe-conf`, `ttm-modprobe-apply`,
`usermod-render-video` — `setup_plan` itself has no ids, so
these consts are the cross-reference, pinned by a test
asserting the rendered commands equal the `setup_plan` argv
joins). Commands are display-only shell-quoted renderings of
the exact argv arrays (POSIX single-quote helper;
`setup_plan`'s `<user>` placeholder is preserved and quoted,
since the sysfs crate does not know the CLI `$USER`) and are
never executed by doctor. Label-only steps (`command: null`)
are used where no honest command exists — the M3 precedent:
`install-amdgpu-driver` (no AMD card / no `/dev/kfd` / no render
node), `install-rocm`, `install-container-runtime`,
`fix-render-node`, `raise-memory-budget-ceiling` (host RAM
capped by a known live pool), `fix-config`. No distribution
package-manager commands are invented anywhere.

**New / tightened checks.** `render_node_char_device`:
presence is not usability — a regular file at the
`renderD*` path previously passed the name-only existence
check and could pass the whole doctor; it now Fails (mode
bits via `fs::metadata`, evidence per candidate). The
pass fixture therefore symlinks `renderD128` to `/dev/null`
(a real char device) instead of writing a regular file.
`kernel_string`: direct read of `<proc_root>/sys/kernel/
osrelease` (`proc_root` = grandparent of `proc_status`, the
same derivation `host_memory` uses, so `doctor()`'s signature
is unchanged); `Pass` on a nonempty string, `Warn` — never
`Fail` — when unreadable or empty. `host_memory` (S-02)
reshaped: evidence carries the MemTotal/pool/gtt/vram numbers
or the unread `meminfo` path; a capped ceiling gets the
label-only raise step.

**CLI/API parity (corrected in #237):** the original S-18 text
claimed only the CLI appended the `config` check. In fact the CLI
also appended `schema_version`, `context_envelope`, and
`permissions` while `/api/v1/doctor` returned only the 13 sysfs
checks. #237 moved the whole composition into
`strixd_gateway::doctor::assemble_doctor_report`; the CLI and the
gateway handler now both call it, so the API emits the same 16
checks (13 sysfs + `schema_version`, `context_envelope`,
`permissions`) plus the CLI-only `config` parse-error check when
present. Parity is pinned by `crates/strixd-cli/tests/doctor_parity.rs`
(spawns the real binary CLI + isolated serve and compares the check
ids and diagnosis fields). The web `DoctorCheck` TS type gained the
additive fields (`severity`, `confidence`, `evidence`,
`next_steps`, `fixable`, `id`); `DoctorBanner` rendering is
unchanged.

**Verification:** `cargo fmt --all -- --check`, clippy
`-D warnings`, `cargo test --workspace`, `cargo deny check`,
web `tsc`/lint/bun test/fallow — results in the commit/PR
message. One pre-existing flake observed during development:
`verify_channel_rejects_unknown_field_and_missing_cosign`
fails intermittently under parallel test load with
`Text file busy` writing its cosign shim and passes solo;
unrelated to S-18 (re-run to confirm). The gateway API doctor
test was updated for the char-device/osrelease fixtures and
the frozen id list, and validated by running it (direct reads
of that file are blocked in this environment by a secrets
scanner; the edit was made against narrow grep-verified
fixture lines).

## S-19 — admission plan (dry-run) + headroom + evidenced refusal

`SlotScheduler::plan_load(&self, recipe) -> Result<AdmissionPlan,
RuntimeError>` (strixd-runtime, exported with `EvictionCandidate`)
is a pure dry-run of the `ensure_loaded` budget gate, Hal0
`plan_admission` adapted to strixd's stronger preflight atomicity
(nothing is evicted on refusal, as before).

**One evaluation core.** `check_budget` and `plan_load` both run
`evaluate_admission` → `admission_snapshot` over the retained
`Slot` map: host-RAM preflight (S-02) and the `Recipe` estimate
first (the only `Err` classes plan returns — `InsufficientHostRam`,
estimate `InvalidLaunch`), then used/protected bytes and the full
LRU-ordered evictable candidate list from the single
`evictable_candidates()` ordering (`last_used_at_unix_ms` asc,
slot-id tie-break) that the eviction loop's `lru_victim_index`
now also consumes. The planned victim sequence therefore cannot
drift from the evictions over the same retained map ensure
evaluates after its entry prune (dead-unpruned slots count
until pruned): when the plan fits, `evictable_lru` is
the minimal prefix the eviction loop would take (same stop
condition simulated over a shrinking used total); `ensure_loaded`
evicts exactly that prefix, in order. When it does not fit, the
list is ALL evictable slots (maximum reclaimable evidence).

**Formula (exact).** Effective need = `need + headroom`
(saturating; `need` is the raw `Recipe` estimate and stays the
`needed_bytes` stamped on slots and refusals). Protected =
pinned + in-use (`users > 0`) + pending bytes; evictable +
protected partition used. Fits iff `effective_need <= allocatable
- protected` (saturating; `allocatable` is the S-02 live-pool
capped ceiling); `shortfall = effective_need - (allocatable -
protected)`, saturating, `0` iff fits. (The issue's shorthand
"need+headroom−allocatable−evictable" omits the used term; the
predicate-derived form above is what the tests pin numerically —
e.g. pinned 10 + need 25 over 30 allocatable ⇒ shortfall 5, not
0.) `RuntimeError::BudgetExceeded` gained `protected_bytes`,
`evictable_bytes`, `shortfall_bytes` (Display appends them after
the previously pinned prefix; the gateway's generic
`Backend(message)` mapping is unchanged, so 503 bodies carry the
evidence automatically).

**Headroom.** Scheduler field, default 0, set via
`with_headroom_bytes` builder / `set_headroom_bytes` setter,
reported on every plan as `headroom_bytes`. Gateway construction
is deliberately NOT wired this issue (settings seam later); the
scheduler API is the seam.

**Documented divergences (plan vs gate).**

- Dead slots: plan reads the retained map WITHOUT pruning
  (purity: polling a child reaps it, and no clock proves death),
  so a dead-but-unpruned `Slot` still counts in used/protected/
  evictable until the next mutating entry point prunes it —
  pinned by `plan_counts_dead_but_unpruned_slots_until_next_prune`
  (zombie detection via `/proc/<pid>/stat` because `/proc` exists
  until reaped). Rejected the `now_ms` variant: death is not
  clock-derivable.
- No adapter factory call (zero builds asserted): launch-build
  screening (`build_validated_launch` InvalidLaunch classes) and
  the crash-loop breaker gate remain `ensure_loaded`-only
  refusals; a `fits: true` plan is budget-admissible, not a
  launch-validity guarantee. Plan mirrors the gate's
  factory-free preflight subset in the gate's own order.
- No slot id in the signature ⇒ the already-loaded idempotent
  path is not detected: plan budgets a NEW `Slot` for the
  recipe (need = raw estimate, never 0; a same-recipe running
  `Slot` participates normally as protected/evictable, exactly
  as a load under a different slot id treats it) — pinned by
  `plan_budgets_a_new_load_even_for_a_running_recipe`.

**Tests.** Existing `BudgetExceeded` destructures extended (not
weakened: pinned-block 20/20/0/10 GiB split, empty-scheduler
31 GiB overshoot = 1 GiB shortfall, capped-ceiling loop
shortfall = need − ceiling). New: plan==ensure victim sequence
+ purity (retained snapshot + zero builds), shortfall arithmetic
+ refusal evidence equality, headroom boundary flip (exact-fit
at 0 → refuse at +11 GiB) + `u64::MAX` saturation, protected =
pinned+in-use+pending exactly, preflight `Err` classes with zero
builds, already-loaded semantics, dead-unpruned retention.

## S-20 — web shell seams: per-view split + tuned QueryClient + `ApiError` + error boundary + dev proxy

Web-only change (no Rust touched; `cargo fmt --all -- --check` still
green, gateway SPA test below). Patterns adapted from Hal0
`lib/queryClient.ts:93-125`, `Shell.tsx` `AreaBoundary`, and
`vite.config.ts:19-48` (read-only; strixd keeps its closed-dispatch
transport, which is stronger). All UI copy keeps the canonical
glossary (Engine/Runner/Recipe/Slot/Route/Channel/Memory Budget/
Tier Store); no Hal0 vocabulary terms appear as labels.

**Move inventory (verbatim; verified block-substring against HEAD).**
`views.tsx` deleted; `Dashboard` (embedded in `App.tsx`) →
`views/DashboardView.tsx` (`DashboardView`, plus its private
`DoctorBanner`/`MetricBar`/`TelemetryPanel`/`SlotCard`/
`stateBadgeClass`/`useTelemetry` and exported `formatMemoryGiB`).
From `views.tsx`: `ModelsView` (+`DownloadRow`/`DownloadCreateForm`/
`destinationName`) → `views/ModelsView.tsx`; `RunnersView` →
`views/RunnersView.tsx`; `snippetCopies`+`RoutesView` →
`views/RoutesView.tsx`; `LogsView` → `views/LogsView.tsx`;
`downloadText`/`previewText`/`ChatSidebar`/`ChatThread`/helpers+
`ChatView` → `views/ChatView.tsx`; `PromptsView` →
`views/PromptsView.tsx`; benchmark/gate helpers+`BenchmarksView` →
`views/BenchmarksView.tsx`; shared `QueryError` →
`views/QueryError.tsx` (deliberately NOT re-exported from the barrel:
fallow flagged the barrel re-export as unused once the shell stopped
importing it — views import it directly). `views/index.ts` barrel
re-exports the 8 views. `downloadText`/`previewText` are now exported
from `ChatView.tsx` (their original home) for their cross-view
callers in Benchmarks/Prompts — the only signature-level change in
the split (plus `Dashboard`→`DashboardView` rename). `App.tsx` keeps
shell/nav/`pendingPrompt` lift, status dot, and both navs verbatim.

**`lib/queryClient.ts`.** Singleton `QueryClient`: queries
`staleTime 30_000`, `gcTime 5*60_000`, `refetchOnWindowFocus: false`,
`retry: shouldRetry`; mutations `retry: 0`. `shouldRetry` is exported
for tests: `failureCount < 1` except `ApiError` 401 → false. Verified
against installed TanStack v5.108 `retryer.js`: `failureCount` starts
at 0 on the first failure, so `< 1` = exactly one retry (2 attempts).
`main.tsx` uses the singleton via the `@` alias (below); no other
`new QueryClient()` remains.

**`lib/errors.ts` + transport.** `ApiError extends Error
{status, code, type}` (defaults `unknown`), `isApiError` guard,
single `errorMessage` (absorbs the two duplicated copies in
`App.tsx`/`views.tsx`; non-empty strings pass through, everything
else non-`Error` falls back to "Something went wrong.").
`apiErrorFromEnvelope(status, body, fallback?)` parses both gateway
envelopes — mgmt `api_error` `{error:{message,type,code}}`
(api.rs:133) and OpenAI `openai_error` (+`param`, code may be null →
`unknown`) (lib.rs:1922) — and a null/non-envelope body yields
`Request failed (<status>)` with `unknown` code/type, status
preserved. **Decision (network):** a rejected `fetch` in `request()`
is wrapped as `ApiError{status:0, code:"network_error",
type:"network_error"}` via `networkApiError`, keeping `isApiError`
uniform and the retry predicate retryable; the `Refusing …` origin
guards rethrow verbatim. The closed-dispatch switch is byte-identical
(diff shows no URL-construction change — only a `.catch` on the
dispatch promise). `responseError` (chat completions) also returns
`ApiError` now, preserving its `Chat request failed (<status>)`
fallback; streamed-telemetry/SSE plain-`Error` throws are unchanged
(mid-stream failures, not HTTP envelopes; callers already degrade).

**`ui/ErrorBoundary.tsx`.** Class boundary, `console.error` in
`componentDidCatch` (targeted `biome-ignore noConsole` — deliberate
last-resort logging), QueryError-style fallback (heading + message
via `errorMessage` + Retry). Retry resets boundary state and calls
optional `onReset`; no Sign-in action (strixd has no sign-in flow —
explicit non-goal with Hal0's MutationCache auth-replay). Wired in
`App.tsx` as `<ErrorBoundary key={view} resetKey={view}>` around the
active view; `resetKey` change also clears caught state without a
remount. No render test (no DOM harness until S-49, by design).

**`vite.config.ts` / `index.html` / `tsconfig.json`.** `server.proxy`
for `/api` and `/v1` → `loadEnv(mode, cwd, "VITE_")` `VITE_API_TARGET`
or `http://127.0.0.1:8080`, `changeOrigin: true`, `secure` = target is
https (TLS verification on for https targets, irrelevant/off for the
http loopback default; verified against installed Vite 6.4.6
`ProxyOptions` types). **Decision (version stamp):** custom
`%APP_VERSION%` cannot use Vite's built-in HTML replacement, so a
`transformIndexHtml` plugin replaces it with the `package.json`
version read via `readFileSync` (Hal0 mechanism); `index.html` gained
`<meta name="app-version" content="%APP_VERSION%">`, stamped `0.1.0`
in both dev and build output. `@` alias added to both configs
(tsconfig `baseUrl`+`paths`, Vite `resolve.alias`); used by
`main.tsx` (`@/lib/queryClient`) and the new tests, proving tsc +
Vite build + bun test resolution. Existing relative imports were not
rewritten (verbatim moves).

**Tests.** `App.test.tsx` 28 tests unchanged in assertions (only the
`formatMemoryGiB` import path moved to `./views/DashboardView`, per
Biome import organizing). New `src/lib/errors.test.ts` (envelope
parse: mgmt, OpenAI, null-code, non-JSON/non-envelope; `isApiError`;
`errorMessage` incl. string/fallback; `networkApiError`; transport
integration through `getDoctor` with stubbed `window`/`fetch`:
401 envelope fields, non-JSON 500, rejected fetch → status 0) and
`src/lib/queryClient.test.ts` (`shouldRetry`: 401→false, 500
first→true/second→false, network→true then false, plain errors;
singleton defaults). 48 pass total.

**Live checks (this machine).** `bun run build` green; `vite preview`
served `/` and SPA fallback `/benchmarks` with 200 and the stamped
meta. Dev proxy: stub upstream on `127.0.0.1:18080` +
`VITE_API_TARGET=http://127.0.0.1:18080 bunx vite --port 5199`
→ `curl 127.0.0.1:5199/api/v1/health` and `/v1/models` both returned
the stub body with the proxied path (servers killed after; first
probe without `--host` hit Vite's IPv6-only localhost bind, rerun
with `--host 127.0.0.1`). Embedded smoke: `cargo test -p
strixd-gateway --test api spa_fallback_matrix` passed with the local
`web/dist` build present (test asserts the 200 text/html branch when
dist is built, else `embedded_ui_missing` 503); `web/dist` artifacts
are not committed (tracked `.gitkeep` restored after build's
`emptyOutDir` removed it).

**Gates.** `cd web && bun run lint` clean (25 files),
`bun test` 48 pass, `bun run build` green, `fallow dead-code
--no-cache` no issues. No Rust files changed.

## S-21 (#46) — Playwright smoke harness (route-mocks only)

Chromium-only `web/tests/e2e/` harness against the production
build via `vite preview` (shipped artefact, hashed assets;
rationale in `web/tests/e2e/README.md`). All gateway traffic is
stubbed at the network layer (`page.route`) with `src/api.ts`-
typed payloads; there is no in-page application mock and no
production/test-keyed code path. Telemetry needed no shim:
production telemetry is an authenticated `fetch` stream, so a
fulfilled SSE body suffices. Auto-guard fails specs on console
errors, page errors, off-origin requests, and unmocked gateway
calls (one narrow, URL-bound allowlist for Chromium's own 500
resource report on injected failures). Two viewport projects
(1440×900, 390×844), workers 1, retries 0, screenshots/traces
only on failure; whole suite ~15s locally incl. build. Specs
are named `*.e2e.ts` because `bun test` discovers `*.spec.*`.
`@playwright/test` is pinned exactly (1.66.1); the browser
binary is installed machine-locally / in CI
(`playwright install --with-deps chromium`) and never committed.

## S-22 (#47) — Hash routing + nav registry

Grammar `#/<view>[/<id>]?params` in `web/src/app/route.ts`
(pure `parseHash`/`toHash` + `useRoute`): unknown view or
>2 segments fall back to dashboard with params dropped (App
replaces the hash, no history spam); empty hash is dashboard
with no rewrite; malformed `%` escapes stay raw. One `AREAS`
registry (`app/areas.tsx`) renders both navs via a single
generator (landmarks `Primary` / `Primary mobile`,
`aria-current="page"` on the active link); `ViewName` is
defined once in `route.ts` and pinned against the registry by
test. Prompts→Chat handoff rides `?prompt=<id>`: Chat fetches
the prompt by id and applies it once per mount (guarded by an
applied ref, so manual changes are never fought); the param
stays in the URL until a new chat is created (first send or
New chat), when App replaces the route with `#/chat/<id>` —
refresh before sending re-applies, refresh after lands on the
chat. `#/chat/<id>` cold-links select that chat once the list
loads. Send is held while a handoff fetch is pending so an
instant send cannot silently omit the system prompt. The
error boundary keys by view and resets on `view/id` change
(`getDerivedStateFromProps`), so the mid-send consume-replace
does not remount ChatView.

## S-23 (#48) — Web safety/a11y quick pack

Global CSS in `web/src/index.css`: `:focus-visible` 2px
sky-400 ring (token verified in the installed Tailwind 4
theme, hex fallback), `color-scheme: dark` (no light toggle
exists), and a reduced-motion block whose four `!important`
declarations are intentional (documented inline; Biome warns,
lint still exits 0) because they must override Tailwind
utility animation shorthands. Shared `ui/EmptyState.tsx`
(title/detail/CTA plus a `filtered` marker only where a real
filter exists — Runners channel; Logs has no level filter, so
plain), `ui/Skeleton.tsx` pending regions (Dashboard doctor/
telemetry/Memory Budget/Slot list, Logs `<pre>`; errors still
render QueryError), and `ui/ConfirmButton.tsx` inline
second-click confirms naming the target with a one-line
consequence: Unload Slot, Clear UI token, route-create,
download-create, delete chat, delete prompt. Pin/Unpin,
gate-report export, Save token, benchmark run, and Chat Stop
are excluded with reasons (reversible toggles, create-only
actions, explicit abort intent). Known coverage gap, accepted:
chat/prompt delete confirms share the e2e-proven ConfirmButton
but have no dedicated e2e spec.

## S-24 (#49) — Glossary/ADR drift control + ADR index/template

`scripts/check-drift.py` (stdlib) gates three surfaces in CI
(`drift` job, `--ci` mode): (1) `GLOSSARY.md` SHA-256 equals
the pinned constant `4b06c5fe…b613d` (verified identical in
all three repos at adoption; locally the checker also
cross-compares sibling copies when present — sibling scripts
with the same pin are the coordinated follow-up, see below);
(2) the Engine kebab set is identical across the Rust enum
(`as_str` impl block in strixd-core), the pinned set, and —
when checked out — the strixd-recipes JSON schema enum and
Python `VALID_ENGINES`; (3) every `ADR-NNNN` citation in
tracked text resolves to a tracked `docs/adr/NNNN-*.md` and
every ADR file is listed in the new `docs/adr/README.md`
index. One path-scoped allowlist entry exists: the Hal0
ADR-0029 citation in the S-07 NOTES entry (external evidence,
not a strixd ADR; the same number cited elsewhere still
fails). ADR-0001..0004 gained `Status`/`Amends`/`Supersedes`
headers (additive only); numbers are never reused, gaps stay
listed, and 0005 is the next free number (reserved for the
S-58 Assignment+Tune spike). Seeded proofs run locally:
glossary tweak ⇒ FAIL naming GLOSSARY.md (revert ⇒ PASS);
appended orphan ADR citation ⇒ FAIL naming the file
(revert ⇒ PASS). Sibling coordination follow-ups (Depth-0): add the
same script+pins to strixd-runners/strixd-recipes CI, pointer
`docs/adr/README.md` files there, and the AGENTS.md drift
rule in all three repos.

## S-58 (#77) — Assignment+Tune design spike (ADR-0005, Proposed)

GATE: S-25/S-26/S-27 are blocked pending the Depth-0/user
decision on ADR-0005; no implementation of Q1–Q8 ahead of it.

DESIGN SPIKE ONLY — zero code changed (no `.rs`/`.ts`/`.py`
behavior change; `GLOSSARY.md` byte-identical, drift pin intact).
Produced `docs/adr/0005-assignment-and-tune-ownership.md`
(Proposed, not Accepted — acceptance is the Depth-0/user
decision the ADR is written for), its index row in
`docs/adr/README.md`, and this entry. The glossary amendment is
presented *inside* the ADR (§4, exact proposed text) rather
than applied to `GLOSSARY.md`: interpretation flagged here per
the spike brief — proposal-only means the file stays untouched
this PR, the pinned hash in `scripts/check-drift.py` stands,
and the diff lands (×3 repos, pin updated in lockstep) only on
acceptance. Hal0 evidence was re-read at the pinned tree
(`docs/adr/0029-profile-centric-config.md` ownership table +
refusal-enforced separation in `config/schema.py`;
`docs/adr/0045-slots-carry-a-sparse-tune-override-table.md`
sparse overrides + `tune_effective`); every strixd claim cites
verified `file:line` in the ADR. Recommendations: adopt
Assignment+Tune nouns and slim Recipe to file facts (Q2 table);
Route replaced by Assignment binding — `recipe_ids[0]`→
Assignment, `[1..]` deprecated-ignored (Q3, the S-34 answer);
4-layer argv with save+launch screening and preview==launch
(Q5); `strixd.tune.v1` + `catalog.v2` sketch for recipes#9/S-26
(Q6); additive 4-phase migration, assignments migration 0004
before S-37's 0005 (Q7). Six open questions listed in the ADR
for Depth-0/user (sentinel home, tune engine constraint,
override granularity, `/v1/models` identity, catalog embedding,
toggle names). Gate: `check-drift --all`, scripts unittest,
cargo test — see commit report.

## S-28 (#52) — changeset seam + atomic locked config writes

SCOPE DECISION: S-28 is conditional on a settings-write
decision and S-25 (Assignments) is BLOCKED by the ADR-0005 gate
(gate lifted by the 2026-12-22 acceptance recorded below). This slice builds
only the write SEAM for the existing config surface, designed
store-agnostic so S-25 can reuse it for assignment files: no
new settings UI, no Assignment code. The two endpoints below
exist as the proof vehicle for preview≡PUT (the acceptance
invariant), kept narrow (`POST /api/v1/config/preview`,
`PUT /api/v1/config`, classified `Management` /
`ManagementWrite` in the S-08 table).

Core (`crates/strixd-core/src/config_store.rs`):
`SETTINGS_FIELDS` classifies all 9 `StrixdConfig` leaves
(`bind_addr`, `default_channel`, `execution_mode`,
`catalog_path`, `container_image`, `memory_budget.{max,reserve}_bytes`,
`tier_store.{model_dir,nvme_tier_dir}`) — every one
`RestartRequired`, `Settings`-owned (each verified read only
at boot/serve construction). A ratchet test flattens a
fully-populated config and asserts leaf-set equality with
the table. `compute_changeset(current, patch)` (plus
`compute_changeset_with_table` for the `Owner::Other` refusal
mechanism, proven by a test-only table — no fake production
rows) deep-merges the JSON patch (objects recurse, arrays
replace wholesale, `null` removes `Option` leaves only),
validates via the canonical TOML value + `deny_unknown_fields`
+ `validate()`, drops no-ops, and classifies
added/removed/changed sorted by path; errors are typed
`CoreError::SettingsInvalid{path,message,hint}` with
value-free messages. `ConfigStore::write_if_unchanged(
expected_before, after)`: process mutex (per-path registry,
the `DestinationGuard` precedent) + cross-process sidecar
lockfile (`O_EXCL`, 5s spin → `LockBusy`, >30s stale mtime
stolen via rename-aside — documented risk), fresh disk read
inside the locks, leaf-level conflict check vs
expected-before (external edit → `Conflict{paths}`, no blind
overwrite), then same-dir temp → write → fsync → rename →
dir fsync, temp removed on any pre-rename failure. Rendering
uses `toml_edit` 0.22 (already transitive via `toml` 0.8;
promoted to a direct workspace dep), mutating existing items
in place and touching only diverging leaves, so operator
comments and untouched key order survive a rewrite
(test-proven).

Gateway: preview computes against the boot-loaded
`state.config` and is deliberately NOT audited (compute-only);
PUT (audited `config.update` via `with_audit`, `after`
reduced to the applied config) passes that same boot config
as expected-before, so disk divergence since boot answers
`409 config_conflict` with diverging paths; lock busy answers
`503 config.lock_busy` + `Retry-After: 1`; missing
`config_path` answers `503 config_not_configured` (preview
still works in-memory). `state.config` is NOT mutated by PUT
(every leaf is restart-required; the response carries
`requires_restart`). CLI `serve` hands the gateway the same
resolved path `load_config` reads, plus the S-17-remapped
tier store via a new `with_effective_tier_store` builder so
the changeset base stays the config as loaded from disk
while downloads keep the remapped paths. No `strixd-store`
schema change: the SQLite transaction boundary for config
writes is none — lock + atomic rename is the boundary.

Errors: unknown/owned-elsewhere/invalid leaves → S-10 `400`
`details.fields` with `loc` = dotted path segments (no
submitted values). Acceptance tests: preview deep-equals PUT
changeset; external-edit conflict (core + HTTP 409); fresh
sidecar → lock-busy (core short-timeout + HTTP 503); stale
sidecar stolen; read-only-dir fault injection leaves the
original byte-identical; leftover temp (structural kill-9
half — a literal kill of the test process is not asserted)
ignored by load; comment preservation; audit row for PUT
only. Known semantics: external edits after boot conflict
until restart (optimistic concurrency against the boot base —
coherent with the restart-required world).

## S-29 (#53) — per-slot command lanes (worker head-of-line killed)

Before: the gateway `SchedulerWorker` awaited
`SlotScheduler::ensure_loaded` inline, so one slot's spawn/health
wait (up to the 300s health budget) queued every other slot's
List/Pin/Touch/Unload/logs behind the 64-deep mpsc, and the S-05
tick only fired between commands. The scheduler already ran the
long part detached (starter thread owning the supervisor, outcome
parked in the pending record) — S-29 is the worker-loop split,
not new starter machinery.

Scheduler (`strixd-runtime`): `ensure_loaded` is now
`begin_load` + completion await, with identical direct-caller
semantics (new spawns via `await_pending_outcome`, joiners via
`await_existing_pending`, including the S-03 defect-3 verdicts).
`begin_load` runs the whole synchronous portion — validation,
entry prune, existing-slot handling, budget gate, crash-loop
gate, launch build/validation, LRU eviction stops, pending
registration + starter spawn — and returns `Ready`/`Pending`/
`JoinPending` without awaiting health. One shared
`apply_start_outcome` applicator backs the awaited, reconciled,
and new `poll_pending_outcome` paths (poll preserves the
starter's own error: HealthTimeout etc., not a synthesized
joiner verdict; breaker feeding stays exactly-once because only
the applicator records). Detached starters best-effort
`try_send` on a registered completion wake after parking their
outcome. `slot_snapshot`/`load_pending`/`crash_loop_refusal`
are the non-mutating waiter-fallback reads.

Gateway worker: `Ensure` now parks its oneshot in a waiter map
keyed by slot id and returns to the loop; a second Ensure for
the same alias JOINS the registered completion (same starter,
same result, zero extra builds — breaker fed once), while a
waiter-less pending leftover keeps the S-04 prompt
`SlotNotReady` dispatch refusal. Resolution runs on starter
wake, at every command entry, and at the head of the watchdog
tick (ticks now fire during loads — tombstones/persistence
sweeps no longer wait out a load). Caller cancellation drops
only its oneshot receiver; the starter finalizes detached
(S-03 semantics unchanged). `!Send` confinement is untouched:
the scheduler stays on the worker thread, starters keep their
own threads/runtimes, outcomes cross only as `Send` snapshots.
Shutdown drains pending starters against the derived
one-unload lifecycle budget (`lifecycle_timeout_s(0,1)`), then
`shutdown_all` skips still-pending slots (abandoned starters
keep their children — the existing Drop-timeout detach
semantics); beyond-deadline waiters get a shutting-down error.
A health-window constructor variant (zero = production
defaults) lets tests drive failure/shutdown paths on a fast
lane. Acceptance (gated-health fake engine, per-slot gate
files): B list/pin/touch + HTTP slots <1s during A's gated
load and B tombstones via tick mid-load; cancelled A caller →
B unaffected, A finalizes Running; 70 concurrent Ensures
complete deadlock-free with mid-storm list <1s; failure fan-out
to original+joiner with builds==2 and a single base backoff;
short-window shutdown drains with no orphan pid; S-01 row
persists on lane completion and re-Ensure is idempotent. The
bounded mpsc(64) stays — Touch-storm admission is S-30's
gateway-side scope.
**Acceptance (2026-12-22, user decision via Depth-0):**
ADR-0005 flipped Proposed → Accepted with all six open
questions resolved to the ADR recommendations (sentinel home
= Tune; `Tune.engine` nullable-any; `extra_args` override =
replace-whole-vector; `/v1/models` identity = Assignment
name; `tunes[]` embedded in `catalog.v2`; reserved toggle
names `vision`/`speculation`/`enable_thinking` adopted now,
semantics per-Engine in S-26/S-27). The §4 glossary diff is
applied verbatim to `GLOSSARY.md` (Recipe slimmed; Tune and
Assignment added; Route → one Assignment; Slot unchanged)
and the drift pin in `scripts/check-drift.py` updated in
lockstep (`ce55f6f1…c04e`); sibling repos receive identical
text via their leads (Depth-0 relay; not edited here). S-25,
S-26, and S-27 are unblocked.

## S-25 (#50) — persistent Assignment object (ADR-0005 Q3)

`Assignment{name, recipe_id, tune_ref?, execution_mode?, pinned,
priority?}` is now the durable binding (migration
`0004_assignments.sql`, `assignments` table); `Route` is
`{alias, assignment_name, legacy_recipe_ids_json?}`. Slot identity
derives from the Assignment name (`slot_id_for_assignment`, same
encoding as the old alias derivation), so two aliases naming one
Assignment share one Slot. `/v1/models` lists distinct Assignment
names of loaded Routes; the chat `model` param resolves assignment
name first, then alias (one-release compat shim). Unknown
assignment behind a route is a typed backend (503) error.

DEPRECATION (one release): legacy `{alias, recipe_ids}` payloads
still deserialize (assignment := alias, `[1..]` preserved in
`legacy_recipe_ids_json`, `[0]` not stored on Route) and
`POST /api/v1/routes` still accepts `recipe_ids` (implicit
Assignment created). The `routes.recipe_ids_json` column stays
until the backfill + one release have passed, then both the
column and the legacy payload are dropped. Boot backfill
(`backfill_assignments`, refusal on store failure) rewires
NULL-`assignment_name` rows; empty legacy lists stay skipped and
unresolvable. `tune_ref` is shape-validated only (S-26 resolves);
`priority` has no semantics yet (S-31); `overrides_json` is
reserved/unused. No assignments CRUD API in S-25 (store layer
only; rename = delete+create). Assignment `execution_mode`
overrides the backend default per load; `pinned` mirrors onto
the live Slot at load finish via `pin_for_state_restore`.

Fix round (review): operator pin/unpin now writes intent back to
the Assignment (store row + worker map) on every successful
`PinSlot` — live slot and breaker-only (`scheduler.pin` Ok with
no live Slot) alike, symmetric; pure not-found writes nothing.
Without this, an operator unpin of a pinned Assignment was
silently re-pinned at next load. Backfill: a slot-row read ERROR
(not mere absence) now skips the route (counted, retried next
boot) instead of permanently seeding `pinned=false`.

## S-26 Phase 1 (core) — Tune types + catalog v2 reader (#9)

Depth-0 contract from recipes PR #19 (`feat/issue-9-tune-dual-publish`,
read sibling read-only and re-verified): `schemas/tune.schema.json`
(`strixd.tune.v1`; required `schema`/`id`/`name`/`context_length`;
id `^[a-z0-9][a-z0-9._-]*$`; `engine` enum-or-null default null with
TOML-omit ≡ null; `launch{extra_args, sentinel}` both defaulted;
reserved `vision`/`speculation`/`enable_thinking` booleans;
`additionalProperties: false` throughout), `tunes/*.toml` (19 files,
engine omitted, `sentinel = false` explicit), `dist/catalog-v2.json`
(top keys `schema`/`recipes`/`tunes`, 19 + 19, no recipe carries
`tune_ref` yet), `schemas/recipe.schema.json` optional `tune_ref`
(same id pattern). `dist/catalog.json` unchanged (sha256
`6bd5ad55…`). Core now mirrors: `TUNE_SCHEMA`/`CATALOG_V2_SCHEMA`,
`Tune`/`TuneLaunch` (deny-unknown-fields; `engine: Option<Engine>`
reusing the existing enum; `Tune::from_toml` + `validate`), and
`Recipe.tune_ref: Option<String>` (shape-checked via the shared
`is_valid_tune_id` helper, extracted from S-25's
`Assignment.tune_ref` check; `Recipe.context_length`/`launch`
unchanged). Phase 1 is types + reader + validation only: adapters,
scheduler, and slot paths still consume the `Recipe` fields —
nothing launches from a `Tune` yet.

Validation mirrors the schema and the sibling
`validate-recipes.py` tune side exactly, including where that is
looser than house style: `name` and each `extra_args` entry reject
only the empty string (`minLength 1`; whitespace-only passes, as
the sibling's `not value` checks), while `context_length` 0 and
any `UNIVERSAL_MANAGED_FLAGS` offense in `launch.extra_args`
(screened identically to `Recipe::validate`, tokens after `--`
passing per matcher semantics) are rejected.

Catalog reader: `RecipeCatalog` gains `tunes` (serde-defaulted, so
v1 documents parse with `tunes` empty). `validate` accepts schema
v1 or v2 and enforces coherence: v2 requires a non-empty `tunes`
list, v1 must carry none (both naming the schema); duplicate tune
ids are refused; every `Recipe.tune_ref` must resolve. Engine
coherence is a core-only stricter rule (the sibling validator does
not check it): a bound tune with `engine: Some(e)` must match its
recipe's engine, since `None` means any Engine and `Some(e)`
therefore constrains the binding. `load_from_path`: an explicit
file path is honored as-is (v1 or v2 by `schema` field); a
directory now prefers `catalog-v2.json` over `catalog.json` — so
pointing `catalog_path` at the sibling dual-publish `dist/`
silently upgrades to v2 (intended dual-publish completion); a
present-but-unreadable v2 file errors rather than falling back.

`RecipeCatalog::effective_tune(recipe)` returns the bound tune
(cloned; defensive error if unresolvable) for `tune_ref: Some`,
else synthesizes the legacy tune verbatim from the `Recipe`:
id = recipe id with `/` → `-` only (dots/underscores kept —
`crucible-strix-halo/deepseek-v4.1-flash-exl3` →
`crucible-strix-halo-deepseek-v4.1-flash-exl3`, matching the
sibling tune filenames), name/context copied, `engine: None`,
launch copied (`sentinel.unwrap_or(false)`), toggles false.
Synthesized ids collide harmlessly: they are not catalog tunes.
`tune_for(recipe)` exposes plain resolution.

Parity (throwaway local test, deleted after; siblings are absent
in CI so committed tests use inline fixtures mirroring sibling
shapes): 19/19 `tunes/*.toml` parse via `Tune::from_toml` and
equal their `catalog-v2.json` tunes; `catalog-v2.json` parses
(19 recipes + 19 tunes) and synthesized `effective_tune` matched
the sibling tune (context/extra_args/sentinel/name/engine) for
19/19 recipes; v1 `dist/catalog.json` parses with empty tunes
and per-recipe synthesis. Recipes-side schema/catalog already
landed (PR #19); core now mirrors it. No consumption change:
S-26 Phase 2 wires adapters to `effective_tune`.

**WAIVER GRANTED (user decision 2026-12-21, relayed via
Depth-0):** the literal acceptance criterion "upstream
`redaction_shapes.json` corpus passes" is waived for S-11
closure. Substitute evidence: this authored pattern-family
corpus, the packed/escaped/glued-prefix regressions, the
reviewer-re-timed quadratic fix (16.5s → ~3.8ms on the 200k
input), and the final-round packed-`client_id` idempotency +
escaped-quote name fixes. The upstream corpus is NOT claimed
to pass; the waiver is terminal for this criterion (not a
deferral). Recorded on PR #106 and issue #37.

## S-26 Phase 2 + S-27 — slim Recipe wiring, effective tune, sparse overrides

Slim break core (ADR-0005 Q2/Q4/Q7): `Recipe` is now the slim
`strixd.recipe.v2` shape (identity, engine, revision/sha256,
memory, artifacts/components) — `context_length`, `launch`, and
interim `tune_ref` are gone from the struct and its serialized
form. `Recipe::from_toml` rejects tune keys at Recipe top level
(`context_length`, `launch`, `tune_ref`, `speculation`,
`enable_thinking`) with a `strixd.tune.v1` replacement error; the
catalog JSON reader does the same for v2 entries. Dual-publish
compatibility stays in the reader: `strixd.recipe.v1` catalog
entries normalize in memory into a slim `Recipe` plus private
legacy tune fields (`LegacyRecipeTune`), including legacy
`tune_ref` resolution/engine coherence and the S-07 extra_args
screen; v1 catalogs with slim v2 recipes are refused.

`RecipeCatalog` gained `tune_resolver()` / `tune_by_id()` /
`effective_tune_for_assignment(&Assignment)`. `TuneResolver`
resolves the effective tune (S-27 read contract): explicit
`Assignment.tune_ref` → source `tune`; legacy v1 recipe
`tune_ref` → source `tune`; legacy v1 recipe fields → synthesized
legacy tune with `legacy-recipe` / `default` sources; slim v2
recipe with no `tune_ref` → error naming the required
`strixd.tune.v1` binding. `EffectiveTune` serializes flat Tune
fields plus per-key `sources` (`context_length`, `extra_args`,
`sentinel`, `vision`, `speculation`, `enable_thinking`),
`restart_required`, and `restart_required_keys`.

S-27 sparse overrides: `Assignment.overrides: TuneOverrides`
(closed Tune-field set only; `launch.extra_args` is
replace-whole-vector; unknown keys refused via
`TuneOverrides::from_json` naming `strixd.tune.v1` as owner).
`overrides_json` persistence is wired through
`assignment_record_from_core` / `assignment_from_record` (empty
overrides persist NULL). `enable_thinking` is the sole
non-restart key (recorded without restarting; the reserved toggle is
not yet consumed by engine argv); `context_length`, `launch`,
`vision`, `speculation`, and `engine` changes are restart-class
(`Tune::requires_restart_from`). The scheduler records each live
Slot's launched tune; a restart-class change stops/respawns with
the new argv, a thinking-only change reuses the same slot/pid.

Adapter wiring: `LaunchRequest` carries `tune: Tune` alongside the
slim `Recipe`; `validate_request`/`finish`/`screen_extra_args`
read `context_length` and `launch.extra_args` from the effective
tune; scheduler `ensure_loaded`/`begin_load` take `&Tune` and pass
`tune.launch.sentinel` to the supervisor. The gateway worker
carries a `TuneResolver`, resolves each Assignment's effective
tune in `ensure_inputs` (before `begin_load`), and exposes
`GET /api/v1/assignments/{name}/effective-tune` (authz class
`Management`, redacted echo; unknown assignment → 404). The CLI
passes `catalog.tune_resolver()` into the backend. Web Recipe
type/fixture updated to the slim shape (Context length row
removed; Tune owns it).

Tests added: same Recipe + two Tunes → different adapter argv
(adapters unit); tune-key rejection naming `strixd.tune.v1`
(TOML + catalog JSON); legacy normalization / malformed legacy
rejection; effective-tune sources for legacy/tune/bound/error
paths; sparse overrides (thinking-only recorded without restart,
ctx/args restart marker, replace-whole extra_args, closed-set
unknown key naming Tune); scheduler fake-adapter restart semantics
(thinking reuses pid with zero extra builds; ctx/extra_args respawn
with new argv); gateway effective-tune echo redaction + 404 + assignment
record overrides round-trip.

Commands run locally (trimmed):
- `cargo fmt --all -- --check` → exit 0
- `cargo clippy --workspace --all-targets -- -D warnings` → no issues
- `cargo test -p strixd-core -p strixd-runtime -p strixd-cli -p strixd-store -p strixd-sysfs` → `cargo test: 291 passed (9 suites, 1.55s)`
- `cargo test -p strixd-gateway` → `cargo test: 168 passed (12 suites, 88.05s)`
- `cd web && bun test` → 96 pass, 0 fail; `bun run lint` → no issues; `bun run dead-code` → 0 issues
- Not verified here: GitHub Actions CI / CodeQL / e2e Playwright.

## S-26 slim break — reject retired catalog v1 / recipe v1 (ADR-0005 Q7 step 4)

Follow-up to Phase 2 (stacked): the dual-publish compatibility shim is
removed. `strixd.catalog.v1` is rejected naming the migration to
`strixd.catalog.v2`; a v2 catalog still carrying a `strixd.recipe.v1`
entry is rejected naming `strixd.recipe.v2` and `strixd.tune.v1`;
unknown catalog/recipe schemas are rejected too. `LegacyRecipeV1`,
`LegacyRecipeTune`, the in-memory legacy map, `RecipeLaunch`, and
`TuneResolver.legacy` are gone. `TuneResolver::effective_tune` now
requires `Assignment.tune_ref` for every recipe (no legacy
synthesis), keeping the S-27 sparse-override sources/restart
contract unchanged. Directory loading still prefers
`catalog-v2.json`, falls back to `catalog.json`, and rejects a v1
document on that fallback naming the migration; a dangling or
non-file `catalog-v2.json` still errors instead of falling back.

Tests updated to the slim fixtures: v1 catalog and legacy-recipe
rejection naming migration, directory precedence + retired-v1
fallback rejection, duplicate/bad catalog checks, slim effective-tune
resolution. Gateway fixture catalog now writes slim
`catalog-v2.json` and uses `catalog.tune_resolver()`; CLI fixture
catalog updated likewise. Local throwaway parity check (deleted
after): sibling `strixd-recipes/dist/catalog-v2.json` parses
(19 recipes + 19 tunes) and resolves the derived tune for recipe 0.

## S-26/S-27 review fixes (PR #125)

- Restart marker: `restart_required_keys` now lists only restart-class
  keys whose override actually changed the effective value relative to
  the bound Tune (an equal override keeps `assignment` provenance but
  needs no restart). Covered in `effective_tune_sparse_overrides...`.
- Secret argv redaction: `redact_secret_argv` normalizes `_` to `-`
  before matching sensitive flag names, so `--api_key` is masked like
  `--api-key`; paired regression test in `redaction.rs`.
- Tune-binding path: `POST /api/v1/routes` accepts optional `tune_ref`
  for the implicit Assignment and validates the binding through
  `SlotBackend::validate_assignment` before registration (400 naming
  `tune_ref` on failure). Unbound slim recipes default to the derived
  tune id (`recipe.id` `/` -> `-`) when that tune exists. CLI `routes
  create --tune-ref` and web Routes form carry the optional binding.
  Boot migration `bind_unbound_assignments` binds existing unbound
  Assignments to the derived tune when present (persisted best-effort).
- Pending loads: joining a pending starter under a restart-class
  different tune is refused in both scheduler (`InvalidLaunch`) and
  gateway waiter map (`Backend` error); same-tune joins still work.
- Replacement preflight: a restart-class tune change evaluates budget
  excluding the old slot and builds/validates the replacement launch
  BEFORE stopping the live slot; invalid container image / budget
  refusal leaves the working slot running. Valid replacement accounting
  excludes the old slot's bytes. Covered by new scheduler tests.
- Comments/docs describe `enable_thinking` as recorded without restart
  (reserved toggle, not yet consumed by engine argv), not live-applied.

Commands run locally (trimmed):
- `cargo fmt --all -- --check` → exit 0
- `cargo clippy --workspace --all-targets -- -D warnings` → no issues
- `cargo test -p strixd-core -p strixd-runtime -p strixd-cli -p strixd-store -p strixd-sysfs` → `cargo test: 291 passed (9 suites, 1.54s)`
- `cargo test -p strixd-gateway` → `cargo test: 172 passed (12 suites, 87.76s)`
- `cd web && bun test` → 96 pass, 0 fail; `bun run lint` / `bun run dead-code` clean
- Not verified here: GitHub Actions CI / CodeQL / e2e Playwright.

## S-26/S-27 second review pass (PR #125)

- `redact_secret_argv` now handles inline `--flag=value` secret
  arguments by masking everything after `=`, including spaces and
  punctuation (`--password=alpha beta` -> `--password=***REDACTED***`),
  with `_`/`-` normalization shared with separated-value flags.
  Regression coverage added in `redaction.rs` (`--api-key`,
  `--api_key`, `--password=alpha beta`).
- Legacy tune selection preservation: on the phase-2 branch
  `validate_assignment_binding`/`bind_unbound_assignments` try the
  unbound assignment first; the slim-break branch has no legacy
  synthesis so only genuinely unbound slim recipes remain.
- Boot migration preserves operator overrides: new store method
  `update_assignment_tune_ref` updates only `tune_ref` + `updated_at`
  (never rewrites `overrides_json`). `bind_unbound_assignments` uses
  it; tests cover an unparseable stored override surviving migration
  and a store-level round-trip.
- Replacement ordering: victim evictions run with the old slot excluded
  from accounting BEFORE stopping the old slot, so a victim
  `TerminationUnconfirmed` leaves the old process running. New test
  `replacement_victim_eviction_failure_keeps_live_slot_running`.

Commands run locally (trimmed):
- `cargo fmt --all -- --check` → exit 0
- `cargo clippy --workspace --all-targets -- -D warnings` → no issues
- `cargo test -p strixd-core -p strixd-runtime -p strixd-cli -p strixd-store -p strixd-sysfs` → `cargo test: 293 passed (9 suites, 1.56s)`
- `cargo test -p strixd-gateway` → `cargo test: 172 passed (12 suites, 87.32s)`
- `cd web && bun test` → 96 pass, 0 fail; `bun run lint` clean

## S-26/S-27 third review pass (PR #125)

- Replacement rollback: `ManagedSlot` now remembers its `LaunchSpec`
  (recipe/tune/model path/host/port/mode/image/health windows). A
  restart-class replacement records the previous working `LaunchSpec`
  as its rollback source and keeps its `Tune`. If the replacement
  fails startup after preflight (spawn/health/readiness/exit), the
  scheduler removes the failed record, respawns the previous working
  launch, and marks the restored slot with `rejected_tune` so a
  repeated request for the same failing restart-class tune reuses the
  restored slot without rebuilding or reapplying the failing tune.
  Retained-child failures keep the rollback spec for later manual
  unload (the retained child still owns the port).
- Test `replacement_start_failure_rolls_back_and_reuses_working_slot`:
  fake adapter fails spawn for context 65536 after preflight passes;
  the old context 32768 slot is respawned and reaches `Running`; a
  repeat request with the same failing tune is served by the restored
  slot with zero additional builds.
- Rollback capacity reserve: while a replacement is pending, the
  scheduler holds `held_reserve_bytes` so total accounting is
  `max(replacement, rollback)` until startup settles; the surplus is
  released on success. New test
  `replacement_pending_reserves_rollback_capacity` proves an
  intervening 15 GiB load is refused while a 10 GiB replacement of a
  20 GiB slot is pending, then succeeds after success releases the
  surplus.
- Pin preservation: `LaunchSpec` captures `pinned`; replacement and
  rollback provisionals inherit the old slot's pin, and rollback
  completion does not clear it. Rollback test pins the base slot and
  asserts the restored slot remains pinned.

## S-26/S-27 fourth review pass (PR #125)

- `AdmissionEvaluation` now keeps the raw Recipe `need_bytes` separate from
  the rollback reservation floor (`reserved_need_bytes` in the snapshot
  computation, reflected in `effective_need_bytes`); `BudgetExceeded
  .needed_bytes` remains the raw new Recipe estimate. Test
  `replacement_budget_refusal_reports_raw_new_recipe_need` (10 GiB
  replacement of a 20 GiB slot with pinned 10 GiB + 5 GiB headroom
  reports `needed_bytes == 10 GiB`).
- Pin preservation during startup: success completion copies the
  scheduler's current managed pin onto the installed Slot instead of
  clearing it (fresh loads still start unpinned), so a successful
  replacement keeps the pin; failure and starter-loss paths copy the
  current managed pin into the rollback spec before removing the failed
  record, so an operator unpin during pending startup survives rollback.
  `restart_class_tune_change_respawns_with_new_argv` pins the base slot
  and asserts the replacement keeps it; the rollback test asserts the
  restored slot remains pinned.

## S-30 (#54) — per-Slot request admission (gateway FIFO, never worker-queued)

- Cap home: `Assignment.max_inflight` (Option<u32>, absent =
  unlimited; `Some(0)` rejected at core validate + Route-create
  400 + DB CHECK migration 0005). Post-Tune-split this is a
  per-binding serving limit, like `pinned`/`priority`, not a
  Recipe file fact or Tune launch field. Settable only on the
  implicit-assignment Route creation path today (explicit
  `assignment_name` reuses the stored Assignment's cap).
- Registry: gateway-side `SlotAdmission` in `GatewayState`
  (shared across clones), keyed by Slot id carried on
  `UpstreamTarget` from the worker (slot_id + max_inflight ride
  `finish_load`/PendingEnsure assignment). Acquire after
  `ensure_loaded`, before proxy; permit held for the whole
  response including stream tail (same closure-capture pattern
  as `SlotGuard`, both handlers). Over-cap waiters queue FIFO
  (no priority inputs exist yet, so aging is a no-op until a
  named priority caller — S-31 owns tiers); timeout (default
  45s, `with_admission_timeout` builder) sheds pre-engine with
  503 + `Retry-After: 1` (`admission_timeout` OpenAI code /
  Anthropic `overloaded_error`). Cancelled waiters are skipped
  by the releaser's failed-send loop without leaking count.
- Tests: registry unit tests (unlimited, FIFO order, cap count
  + timeout shed, cancelled waiter) and a handler test
  (stream holds permit → concurrent request sheds 503 →
  release frees cap → third succeeds).
## S-42 (#63) — migration safety: snapshot-before-migrate, busy-first WAL, upgrade floor

- Backup gate (`strixd-store`): when migrations are pending on a
  file-backed database that already has applied versions, a
  `VACUUM INTO` snapshot is written to `<db_dir>/backups/` (dir
  `0700`, file `0600` created `O_EXCL`, name
  `<db>.pre-migration-v<from>-v<to>-<ms>.db`) BEFORE the migrator
  runs. Failure to create/write it aborts startup with the typed
  `StoreError::MigrationBackup` and the schema is untouched.
  Fresh databases (nothing applied) and in-memory stores take no
  snapshot. `run_migrations()` goes through the same gate via
  the path now retained on `Store`.
- Busy-before-WAL + race retry: `busy_timeout=5000` is set on
  connect options AND as the first pragma in `init`, before the
  WAL switch. The WAL pragma and the migrator itself retry
  (20 attempts, 50ms doubling to 800ms) on first-open race
  errors (`database is locked`, `_sqlx_migrations` UNIQUE) —
  20 concurrent first-opens on one file now all succeed
  (pre-fix they raced to UNIQUE-constraint failures).
- Upgrade floor surfaced: `MIN_SCHEMA_VERSION` (1) beside
  `schema_version()` (4); the S-16 channel manifest already
  carried `min_schema_version`/`upgrade_from`, and `strixd
  doctor` now adds a `schema_version` check (read-only probe,
  no create/migrate): match/no-DB = pass, pending upgrade =
  warn (snapshot+migrate on next serve), newer-than-binary =
  fail. Downgrade consequence, documented: the schema stays
  up; an older binary refuses to serve it (migrator validation
  + this check), it does not downgrade in place.
- Tests (`s42_*` in strixd-store, doctor check in strixd-sysfs):
  subset-migrator v3 fixture → snapshot exists at v3 + migrates
  to v4; `backups` planted as a file → typed refusal, DB stays
  v3; fresh/current → no snapshot; 20 concurrent opens succeed.
  All four failed pre-fix (0 snapshots / connect succeeded /
  UNIQUE race).
## S-34 (#58) — route decision log line (ADR-0006 follow-up)

- Semantics recorded in ADR-0006 (PR #126): a Route alias
  resolves through exactly one Assignment (assignment-first by
  model name, collision exception documented), no ordered
  fallback, legacy `recipe_ids[1..]` inert, ranked selection
  and lane-pin rejected until a named caller. `Retry-After`
  is crash-loop-refusal-only; no Route/Assignment update
  endpoint exists yet, so repointing is future work.
- Code: the scheduler worker's `begin_ensure` — the single
  chokepoint both OpenAI and Anthropic handlers funnel
  through — now emits exactly one structured `route decision`
  tracing line per dispatch, `{alias, recipe, slot, reason}`,
  on every exit path (`unresolved: ...`, `resolved`,
  `joined-inflight-load`, `join-refused-different-tune`,
  `slot-not-ready`, `load-refused: ...`). The line records
  resolution, not starter outcome. Field shape pinned by
  `route_decision_fields_shape_is_pinned`.

## S-31 (#55) — eviction priority tiers + idle-TTL sweep

- Priority semantics live on the reserved `Assignment.priority`
  seam (now defined): valid range 0..=255 strict in core
  `Assignment::validate`, clamped at the Route-create API edge,
  default tier 50 when absent. The gateway worker translates it
  (default + clamp, defensive for pre-validation DB rows) into
  `begin_load`; the scheduler stores it per ManagedSlot and in
  `LaunchSpec` (rollback preserves the old tier, like pin).
- Ordering: the ONE victim-selection path
  (`evictable_candidates_excluding`, shared by admission plan
  and eviction loop per S-19) now sorts
  `(priority asc, last_used asc, slot_id asc)` after the
  pinned/in-use/pending protection filter — pin stays absolute.
  `EvictionCandidate` carries `priority` so plans are auditable.
- Idle TTL: `idle_ttl_secs` config (default 0 = disabled),
  wired CLI -> SchedulerBackend -> `SlotScheduler::with_idle_ttl`.
  The watchdog tick evicts unpinned, unused, non-pending
  Running slots idle past the TTL (deliberate stop via the
  existing unload path; warn log is the lifecycle event, no
  tombstone — same as operator unload). Pressure-based idle
  eviction still waits for S-32's live probe.
- Tests: plan ordering by priority-then-LRU, watchdog idle
  eviction (pinned/in-use/fresh survive), core priority range
  validation, API clamp via RouteRequest.

## S-32 (#56) — live footprint reconciliation + advisory fit assessor

- Probe: `strixd_sysfs::live_used_total` prefers the GTT
  used/total pair, falls back to VRAM, `None` when neither pair
  is complete (unknown, never zero). The gateway injects it as
  the scheduler's `LiveProbe` (sysfs root via
  `with_tune_resolver`; CLI passes `/sys`, tests pass a
  nonexistent fixture root so CI stays estimate-only).
- Tightening: when the probe returns a footprint, admission
  caps the ceiling at the live total and counts live usage
  beyond slot estimates as protected (unattributed pressure
  cannot be evicted), with a warn log. Probe `None` is
  behaviour-identical to pre-S-32 (parity test). Live data
  never evicts by itself — victims still come only from the
  existing ordered candidate list.
- Assessor: `SlotScheduler::assess_recipe` (read-only) +
  `GET /api/v1/recipes/{id}/fit` (Management class). Verdicts:
  `fits` / `tight` (leaves <10% of allocatable free; the
  boundary itself is `fits`) / `exceeds` (incl. host-RAM floor)
  / `unknown` (no live counters, or invalid estimate — never
  `fits` on estimates alone).
- Tests: sysfs pair selection; assessor unknown/parity,
  fits/tight/exceeds boundaries; live-pressure plan flipping
  fits→shortfall; gateway unknown-verdict wiring test.

## S-33 (#57) — streaming stall guard (idle + total, distinct from read timeout)

- Semantics pinned by unit tests first: reqwest's 30s
  `read_timeout` (S-06 budget) is per-read idle — a slow-drip
  stream with gaps under the bound completes however long it
  runs. The S-33 guard mirrors that: idle bound applies only
  AFTER the first chunk (first-byte latency stays the read
  timeout's job), optional total bounds whole-stream lifetime.
- Config: `stream_idle_timeout_secs` (default 300 via the
  budget module's health-timeout constant, Hal0 parity) and
  `stream_total_timeout_secs` (default 0 = off), both
  restart-required settings wired CLI -> `GatewayState`
  builders. Zero idle disables the idle bound.
- Implementation: `stall_guarded_stream` wraps streamed
  successes in the OpenAI proxy, the Anthropic native
  passthrough, and the Anthropic translated output. On stall
  it yields one `TimedOut` error item and ends the body
  (warn-logged with slot/bound/idle/total durations), which
  drops the slot guard + admission permit via the existing
  closure-capture holds. Error-status bodies forward verbatim
  unguarded, as before.
- Tests: guard unit tests (drip completes, idle gap terminates
  with `TimedOut` then EOF) and a handler test (held stream
  tail terminates promptly with an error item under a 150ms
  idle bound).

## S-40 (#61) — key tiers/rotation, stream revalidation, secrets discipline

- Scopes: `KeyScope` in core (`inference` default / `admin`),
  persisted as `api_keys.scopes` (migration 0006, schema v6;
  release-policy floor pin bumped in step). `STRIXD_API_KEYS`
  entries stay inference-only; admin-scoped env keys are minted
  explicitly with the `admin:<key>` entry syntax in `STRIXD_API_KEYS`
  (#267), alongside the UI token or a minted admin key. Bare
  `STRIXD_API_KEYS` entries cannot reach management routes.
- Tiers: `PresentedTier::ApiKeyAdmin` joins the enum
  (auth-status wire value `api_key_admin`). Admission in
  `require_auth`: Inference class admits any valid credential;
  Management/ManagementWrite admit admin-tier only (UI token or
  admin-scoped key) and answer `403 insufficient_scope` —
  distinct from `401` for missing/invalid credentials.
- Key management API (all audited, secrets stripped from audit
  snapshots): `POST /api/v1/keys` (201, secret once),
  `GET /api/v1/keys` (fingerprints only),
  `POST /api/v1/keys/{id}/rotate` (new secret once; old hash
  invalid immediately → next request `401`; live streams
  revoked by fingerprint), `DELETE /api/v1/keys/{id}` (row gone
  + streams revoked). Env-managed keys refuse rotate/delete
  with `400`; unknown ids `404`. Labels validated (non-empty,
  no control chars — core `ApiKeyConfig::validate`).
- UI token: hashed at ingestion in `with_store`
  (`ui_token_hash` state field); comparisons hash the presented
  token and compare digests. Plaintext is never retained.
- Streams: telemetry + slot-logs register store-key
  fingerprints in `StreamRevocationRegistry`; rotate/delete
  revoke immediately (`event: revoked` frame, select-woken
  ≤1 tick), and a 30s ticker revalidates the key row
  (missing/disabled/rotated → revoked; lookup errors forgive
  once, revoke at the second consecutive error). Env-key
  streams register for rotate-style revocation by fingerprint
  but skip ticker revalidation (no store row).
- Deferred: login limiter (C-04b) — there is no login/session
  endpoint to throttle (per-request bearer auth with
  constant-time compares); revisit only if a cookie/session
  login surface is added.
- Tests: tier matrix (authz), keys API end-to-end (scopes,
  403 vs 401, rotate kills old secret, env refusal, audit
  secret-strip), registry unit test, telemetry revoke
  end-to-end test; existing LAN/audit tests updated to
  admin-scoped credentials where they exercise management.

## S-41 (#62) — single-bus SSE contract (epoch/replay/gap/reset)

- `crates/strixd-gateway/src/sse_bus.rs`: one bus per process,
  owned by `SchedulerBackend` (worker publishes telemetry per
  tick and slot tombstones as `slot`/`error` events) and adopted
  by `GatewayState` via `SlotBackend::event_bus` (stable
  fallback bus for mock/unavailable backends). Audit mutations
  publish in `with_audit` after the best-effort insert (bus-only
  when no store), carrying the already-redacted record shape.
- Contract: monotonic ids on data frames; first frame
  `event: epoch` (boot-random); `?since=&epoch=` on
  `GET /api/v1/events` replays exactly `id > since`
  (subscribe-first-then-backfill) or answers `event: reset`
  (`stale_since` below retained history, `epoch_mismatch` on a
  foreign boot epoch); bounded per-subscriber queues drop-oldest
  with one synthetic `event: events.gap {dropped}` frame;
  `?type=`/`?severity=` comma filters; 15s keep-alives; 30s
  key revalidation ticker + immediate registry revocation on
  rotate/delete (epoch/replay still precede a pending revoked
  frame so clients learn the cursor state first).
- Legacy telemetry/slot-log streams keep their cadence and
  payloads (the S-40 revocation wiring is unchanged); the bus
  surface is additive. Web consumers can migrate incrementally.
- Tests: bus unit tests (monotonic ids/replay window,
  subscribe-first dedup, gap synthesis, stale cursor, filters,
  frame formats) and an events end-to-end test (epoch-first,
  exact replay, typed live frame, epoch-mismatch reset).

## S-37 (#59) — benchmark identity/outcome/provenance (+ S-57 slot DTO)

- Schema (migration 0007, schema v7; release-policy floor pin
  bumped in step): benchmarks gain `outcome`
  (`ok|failed|oom|hang|skipped-contended|unknown`, validated at
  store + API edges), `heuristic` flag in the row itself (not
  only `report_json`), `workload_json` (kind, prompt/gen tokens,
  depth, sampler, concurrency, reps, per-rep raw TTFT and
  medians), `host_json` (kernel, `ROCm` version, total memory,
  exclusivity, concurrent users), `engine_digest`,
  `engine_build`, `lane`, `device`, `argv_hash`, and an
  identity-only `cell_key` (sha256 over engine|digest|lane|
  workload — host deliberately excluded, Hal0 `cell_key`
  precedent). Pre-S-37 rows keep NULLs/`unknown`.
- CLI bench: `--reps N` runs N streaming repetitions and posts
  medians; peak GTT/VRAM are sampled from sysfs telemetry
  during each rep (maxima merged); contended runs (other slots
  serving, checked via `/api/v1/slots` users) record
  `skipped-contended` and print a warning — recorded, never
  posted as measurement evidence; failures classify `failed`.
  Token figures stay chars/4-estimated but are now flagged
  `heuristic=true` on the row.
- Gate-report rows carry outcome from `result`, digest/build
  from the gated artifact, and metrics/hardware as
  workload/host JSON, with the same cell keying.
- Live slot counters (S-57 DTO slice): `Slot` gains serde-
  additive `requests_served`, `requests_failed`, `last_ttft_ms`;
  the scheduler stamps them via `record_request_outcome`
  (worker `RecordOutcome` command, fired by the dispatch
  outcome recorder on stream completion/error/cancel — success
  records TTFT from first content chunk). `GET /api/v1/slots`
  enriches each entry with `users` (in-use count; `null` =
  degraded/unknown from backends that cannot answer, never a
  fabricated zero). The full snapshot-join DTO (store record,
  log-ring length) remains future work.
- `parse_metrics` deleted (trait method, fn-pointer plumbing,
  Prometheus parsers, and their test): no engine exposes a
  verified `/metrics` endpoint we scrape, bench throughput is
  measured from timed streams, and dead-code policy applies.
  Reintroduce only alongside a real scrape consumer.
- Deferred to S-38: gate-side refusal of non-`ok`/stale/
  digest-mismatched evidence at promotion time.

## S-38 (#60) — verified-gate evidence requirements

- Producer (`create_gate_report`, additive on
  `strixd.verified-gate.v1`): optional `outcome` (allowlist-
  validated), `lane`, `device`, `workload`, `correctness`,
  `runner_image_digest` evidence fields are shape-validated
  when present and echoed into the document (redacted with the
  rest). The persisted benchmark row carries them as S-37
  provenance (outcome defaults from `result` for legacy
  producers; digest defaults to the gated sha256).
- CLI bench now runs a correctness probe per invocation (one
  short non-streaming completion, fixed prompt/budget):
  `passed` iff content returns within budget; failure flips a
  would-be `ok` outcome to `failed` and is recorded on the row.
- Promoter (`strixd-runners:validate-gate-report.py`, PR
  there): `pass` additionally requires `outcome == "ok"`,
  `runner_image_digest` equal to the gated sha256, non-empty
  `lane`/`device`, a `workload` object echo, a `correctness`
  block (`prompt` non-empty, `passed: true`, `budget_tokens`
  positive int), and `evaluated_at` freshness (24h default,
  5m future skew; `--max-age-hours`/`--now` seams). Legacy
  pass reports without evidence no longer promote.

## S-44 (#64) — disposable-box + hardware-smoke release gate

- `scripts/hw-smoke.py`: install -> doctor -> load -> chat ->
  unload against a running strixd, emitting one JSON line
  (`strixd.hw-smoke.v1`: `install_ok`/`smoke_ok`/`unload_ok`
  plus S-15 wrapper-shape rows `install`, `doctor`,
  `load-chat`, `unload` with summary counts). Rows feed
  `check-gate-report.py --require <name>` so promotion can
  require the smoke by name; doctor failure short-circuits
  chat. Token comes from `--token-env` (an env-var *name*,
  never printed). Stdlib only.
- `scripts/fresh-test.sh`: CI-lab disposable-box lifecycle —
  install deb -> doctor -> smoke (starts the binary briefly
  when no service answers) -> reinstall-as-upgrade ->
  rollback to `--prev-deb` when supplied (skipped-ok
  otherwise) -> purge, then asserts zero residue under the
  watched paths (`/etc/strixd`, state dir, unit files,
  `/usr/bin/strixd`, `/home/strixd`). Emits one JSON line
  `{install_ok,smoke_ok,upgrade_ok,rollback_ok,residue}`.
  Never run against a live container/host.
- Tests (`scripts/tests/test_hw_smoke.py`): fake doctor binary
  + loopback stub API — healthy path all-pass with unload
  DELETE asserted; doctor failure short-circuits smoke.

## S-51 (#70) — extract `lib/` pure logic out of `api.ts`

- Verbatim moves (behaviour-identical; test diffs are
  import-path-only, no assertion edits): `lib/token.ts`
  (bearer-token storage + chars/4 `estimateTokens`),
  `lib/format.ts` (bytes/temp/digest/percent formatting +
  doctor/runner/slot/download pure filters; type-only imports
  from `api.ts`), `lib/sse.ts` (`SseDeltaParser` +
  `deltaFromSseLine` + shared `isRecord`), `lib/benchmark.ts`
  (`summarizeBenchmark`, gate-report payload validation),
  `lib/chatStream.ts` (`buildSystemMessage`, chat exports,
  JSON completion content extraction).
- `api.ts` (1250 → 890 lines) keeps types, the closed-kind
  transport dispatch, endpoint wrappers, and the streaming
  fetch transports (`streamTelemetry`,
  `streamChatCompletion`), which import the moved pure helpers.
  No re-export shim: import sites moved to the `lib/` paths.
- Gates: `tsc --noEmit`, `bun test` (96 pass), Biome,
  fallow dead-code, and `vite build` all green.

## S-47 (#66) — semantic tokens via Tailwind `@theme` + primitives

- `web/src/index.css` gains an `@theme` block: semantic colors
  (`bg/surface/raised/hover/line/fg/mute/faint/inverse`,
  `info/ok/warn/err` tone sets), font and radius tokens. Every
  value is the exact hex of the palette entry it replaces, so
  the sweep is visually identical by construction (no pre-token
  screenshot baselines exist yet; S-69 owns baselines).
- All raw palette classes in `web/src` swept to tokens
  (variant/opacity preserved); `ui/` primitives re-tokenized
  too. New primitives in `web/src/ui/`: `Banner` (tones;
  `QueryError` now renders through it), `Button`
  (primary/ghost/danger, `pending` → `aria-busy`+disabled),
  `Card`, `Field`, `Progress` — adopted at the repeated sites
  (`QueryError`, Dashboard/Models progress bars, gate-report
  preview card, prompt form fields) with unit tests in
  `ui/primitives.test.tsx`.
- Grep gate: `scripts/tests/test_web_tokens.py` fails CI on
  raw palette classes or hex colors in `web/src` outside `ui/`.
- Biome: `tailwindDirectives` enabled so `@theme` parses.
- Gates: tsc, Biome, fallow, `vite build` green; bun 105 pass
  (96 + 9 primitive tests); scripts suite 127 pass.

## S-48 (#67) — web copy seam + `reasonFor` unavailable-state mapping

- New `web/src/copy.ts`: typed seam for shared strings
  (`COPY.nav` keyed by area, `COPY.actions.retry`,
  `COPY.states.*`). Nav labels in `app/areas.tsx` now resolve
  from `COPY.nav` (values unchanged; `areas.test.ts` verbatim
  pins hold). No i18n runtime — seam only, per issue.
- New `web/src/lib/query.ts`: `reasonFor(ApiError)` maps
  `store_not_configured` → store copy, 401 → token-required,
  404 → not-available, else the gateway message.
  `QueryError` gains an `error` prop rendered through
  `reasonFor` (message prop kept for pre-derived strings);
  all `message={errorMessage(x.error)}` call sites now pass
  `error={x.error}`.
- Mutation single-flight audit (the 6 `useMutation` sites):
  Dashboard pin/unload, Models download, Prompts save/delete,
  Routes create — every submit/action button already disables
  on `isPending`; no wiring change needed. `Button pending`
  coverage from S-47 tests stands.
- Tests: `lib/query.test.ts` (all mappings), `copy.test.ts`
  (every area resolves in COPY.nav; exact key coverage),
  `views/QueryError.test.tsx` (503 store copy renders).
  Bun 115 pass; tsc/Biome/fallow/build green.
- Not done: Playwright 503-injection e2e (route-mock harness
  has no status-injection seam yet) — the 503 path is covered
  by unit rendering above; per-view copy modules beyond
  nav/actions/states remain future seam work per the issue.

## S-49 (#68) — web DOM render test harness (happy-dom spike)

- Spike PASSED under the one `bun test` runner: `happy-dom`
  (devDep) + React `act` + `settle()` bounded-drain helper in
  `web/src/test/mount.tsx` (no fixed sleeps). Pure+DOM suites
  run together: 121 tests green.
- Specs landed: QueryError retry click (DOM), DoctorBanner
  pass/warn/fail severities, SlotCard pin pending-disabled and
  pin-failure error rendering (fetch-stubbed). `DoctorBanner`
  and `SlotCard` gained named exports for the specs.
- Known gap (verified by isolation repro, spec dropped):
  dispatched `input` events on controlled textareas do not
  drive React `onChange` under happy-dom (event reaches the
  root listener, value tracker never fires), so a Chat
  send-type-append DOM spec is not yet possible; the send
  guards remain covered by `ChatView.test.ts` pure tests.
  Revisit when happy-dom/React change-event handling improves
  or via the Vitest fallback the issue reserves.

## S-50 (#69) — web contract doc + shape-drift fixture test

- `web/CONTRACTS.md`: route inventory (35 paths: 29
  `/api/v1` + 4 `/v1` + `/healthz` + `/api/v1/auth/status`),
  client fn per route (`—` = gateway-only so far: keys,
  config, audit, events, assignments effective-tune, recipes
  fit, routes/{alias}, benchmarks/{id}), envelopes, and 503
  conditions (`store_not_configured`, `backend_unavailable`,
  `slot_not_ready`, `slot_crash_looping`).
- `web/src/api/shapes.json`: keys-only response shapes
  generated from the TS interfaces in `api.ts` (which mirror
  the Rust serde structs), nested by type reference.
- `web/src/api/shapes.test.ts`: recursive `diffShape` —
  planted wrapped-vs-bare drift (SlotsListResponse unwrapped)
  and planted missing nested keys both fail; shapes'
  top-level keys audited against the parsed TS interfaces;
  CONTRACTS.md route set audited equal to the gateway router
  paths grepped from `api.rs`+`lib.rs`; every documented
  client fn verified present in `api.ts`. Not codegen.
- Gates: bun 127 pass (incl. 6 shape/audit tests); tsc,
  Biome, fallow, build green; gateway cargo tests green.

## S-52 (#71) — phone bottom bar: 5 primary + More drawer

- `PhoneBar` in `app/areas.tsx` (renders from the AREAS
  registry): fixed bottom bar below `md:` with Dashboard /
  Models / Chat / Logs primary links (short labels from
  `COPY.navShort`) + More button toggling a drawer with
  Runners / Routes & API / Prompts / Benchmarks. ≥44px
  targets, `env(safe-area-inset-bottom)` padding,
  `aria-current` on the active slot and on More when the
  current area lives in the drawer; drawer links close it.
- The scrolling mobile nav in the header is removed (desktop
  aside unchanged); `main` reserves `pb-24` on mobile so
  page-end content (Logs `<pre>`, Chat composer) scrolls
  clear of the fixed bar.
- Tests: `app/PhoneBar.dom.test.tsx` (slot order/labels,
  aria-current, More expand/collapse, secondary marking).
  Bun 130 pass; tsc/Biome/fallow/build green.
## S-54 (#73) — Logs toolbar (search / pause / wrap / download)

- `web/src/views/LogsView.tsx`: client-side search over
  fetched lines (`filterLogLines`, case-insensitive substring,
  render-only — query cache unmutated), Pause/Resume (stops
  the 2s refetch and autoscroll; resets on Slot change),
  Wrap toggle (`whitespace-pre-wrap` ↔ `whitespace-pre`),
  Download of exactly the visible lines (`downloadText` Blob
  pattern, `strixd-logs-<slot>.log`), visible/total count
  while filtering, and a filtered-empty EmptyState.
- Level tinting deliberately NOT implemented: the logs API
  returns plain lines with no levels, and the issue forbids
  heuristic parsing.
- Tests: `filterLogLines` unit tests + DOM spec (pause toggle,
  wrap class toggle, download captures exactly the fetched
  lines). Also fixed `test/mount.tsx` settle() to always drain
  its tick budget (disabled-button heuristic misfired).
- Gates: bun 131 pass; tsc/Biome/fallow/build green.

## S-56 (#75) — diagnostics bundle download

- `lib/diagnostics.ts`: `buildDiagnosticsBundle` assembles
  exactly three sections (doctor, slots, logs); log lines pass
  `redactBundleLine` (Bearer/JWT/`token=` shapes → MASK) as
  defense in depth over the gateway's upstream S-11 redaction.
- `ui/DiagnosticsButton.tsx`: button + always-visible "May
  contain paths — review before sharing." note; pending while
  lines are fetched, inline failure text on error.
- Wired in Logs (visible/filtered lines, doctor from its own
  query) and Dashboard (doctor+slots queries; first Slot's
  logs fetched on click).
- Tests: bundle section-exactness + fixture-secret absence
  (`lib/diagnostics.test.ts`), DOM spec (note visible
  pre-click; downloaded JSON parses to the 3 sections).
  Bun 135 pass; tsc/Biome/fallow/build green.

## S-53 (#72) — focus-trapped confirm modal

- New `ui/ConfirmDialog.tsx`: controlled native `<dialog>`
  (`showModal()` confinement), purpose line, pending lock
  (Escape ignored + buttons disabled/`aria-busy` while
  pending), Cancel autofocused as the safe default,
  focus returns to the opener on
  close (native dialog behavior). Type-to-confirm rejected
  for current actions (unload/delete/clear-token are not
  highest-blast), per the issue's decide-per-action note.
- `ConfirmButton`'s `onConfirm` mode now delegates to the
  dialog (Unload, delete chat/prompt, clear-token sites
  upgraded with no call-site changes); the `submitWhenArmed`
  inline-arm mode is preserved verbatim (form-submit safety
  semantics unchanged).
- Tests (`ui/ConfirmButton.dom.test.tsx`): open→confirm runs
  once and closes; cancel is a no-op; Escape while pending
  locked (dialog stays open, confirm disabled); Escape when
  idle closes via onCancel.
- Gates: bun 138 pass; tsc/Biome/fallow/build green.

## S-55 (#74) — dashboard triage pack

- DoctorBanner: failing/warning checks render as rows (name +
  detail + Logs jump link) instead of a name list; every
  severity state gains a "Check again" action wired to the
  doctor refetch. Summary lines retained in spirit (heading +
  rows carry the names).
- Honest header (App.tsx): `doctorHeaderWord` renders
  "Gateway · Checking… / Doctor unreachable / Doctor failing /
  Doctor warnings / checks pass" — text carries the
  state, the dot stays decorative accompaniment.
- MemoryBudgetPanel: segmented estimated-RAM bar per Slot
  (proportional segments + named legend with GiB and %,
  role="img" aria-label summary); the no-ceiling explainer is
  retained — shares are of the estimated total, never a
  fabricated host total.
- Prompt editor: dirty-gated Save (`promptFormDirty`:
  create = any text, edit = differs from loaded record) +
  scope note "Changes apply to new messages; sent chats are
  unchanged."; same hint under the Chat system-prompt select.
  Form extracted to `PromptForm` (complexity budget).
- Tests: promptFormDirty units, DoctorBanner row/Logs-link
  assertions, doctorHeaderWord mapping, segmented-bar DOM
  spec. Bun 145 pass; tsc/Biome/fallow/build green.

## S-39 (#11) completion — generated recipe schema (single owner)

- `strixd-core` derives `schemars::JsonSchema` for `Recipe`
  and its nested types (Engine/ArtifactTier/FootprintSource/
  RecipeMemory/RecipeArtifact/RecipeComponent);
  `recipe_json_schema()` stamps `$id`/`title`, and the
  `generate-recipe-schema` binary prints it. Key constraints
  carried by attributes: `schema` const, id pattern, name
  minLength 1, sha256 64-hex patterns.
- Committed generated copy at
  `crates/strixd-core/schemas/recipe.schema.json` with a core
  test asserting committed == generated byte-for-byte;
  `scripts/check-drift.py --recipe-schema` pins its SHA-256
  and cross-checks the strixd-recipes mirror when present.
- The mirror lands in strixd-recipes PR (generated-schema
  branch): hand schema replaced by generator output. Lost
  vs hand schema: measured⇒measured_on if/then and
  context_assumption minimum 1 (generated: integer-or-null,
  minimum 0) — both still enforced by core `validate()` and
  the Python validator. Footprint provenance, backfill, and
  validator rules were already landed (see S-39 mirror entry
  above); generation was the remaining piece.

## S-36 (#10) — context/KV envelope guard (doctor + load slice)

- Core (pure, advisory): `affordable_context(envelope,
  weights, kv_mib_per_1k)` + `kv_bytes_for` + `assess_context_envelope`
  returning `ContextEnvelope::{WithinEnvelope, OverEnvelope,
  MissingAssumption}` with source+bytes reasons; default rate
  `KV_MIB_PER_1K_TOKENS = 8` MiB/1K, labelled a coarse estimate
  (0 selects it). `worst_context_advisory` joins catalog
  recipes×tunes (engine-matched) for the doctor surface.
- Runtime: `SlotScheduler::assess_context` + load-path
  `warn_context_envelope` in `begin_load` preflight — warns,
  never refuses/clamps. `FitAssessment` gains
  `context_advisory` (assumption-declared recipes), surfaced
  additively in `GET /api/v1/recipes/{id}/fit`.
- Doctor: CLI-appended `context_envelope` check (sysfs
  constructor + catalog join in `run_doctor`): Warn when the
  worst pairing is over-envelope or missing-assumption, Pass
  otherwise (incl. no/unreadable catalog); never Fail, so
  `report.ok` is unaffected. The sysfs frozen-id snapshot is
  unchanged (doctor()-embedded list only).
- Recipes already carry `context_assumption` on all 19
  (schema/Python/core landed earlier — the S-39 entry above);
  no recipe-file changes needed. Generated schema already
  includes the field via the Recipe derive.
- Tests: core envelope math (incl. the 262144-on-small-envelope
  acceptance fixture), scheduler assess_context + assessment
  advisory, sysfs constructor. Workspace gates green.

## S-60 (#13) — first-run kits (catalog + gateway + web)

- Core: `CatalogKit { min_ram_gb, recipes, eligible }` on
  `RecipeCatalog.kits` (additive; absent parses empty for
  pre-kits catalogs). `validate()` re-checks builder
  invariants: strictly ascending floors, every listed id
  exists, every member's `min_host_ram_gib` ≤ its tier floor.
- Gateway: `SlotBackend::kits()` (default empty) +
  `SchedulerBackend::with_tune_resolver_and_kits` (existing
  constructors delegate with empty kits);
  `GET /api/v1/recipes` wraps as `{recipes, kits}` only when
  kits exist — bare-array shape preserved otherwise.
- CLI: boot threads `catalog.kits` into the backend;
  `run_serve` bind migration extracted to
  `bind_unbound_at_boot` (complexity budget).
- Web: `RecipesResponse`/`CatalogKit` types + `unpackRecipes`
  normalizer; ModelsView renders a "First-run kits" section
  (per-tier curated picks + eligible counts) above the recipe
  grid when kits are present.
- Builder side lands in strixd-recipes (kits derived from
  distinct min_host_ram_gib floors; curated 32 GiB members).

## S-63 (#79) — quarantine invalid operator-edited store entries

- Assignment store load is now strict: `assignment_from_record`
  returns `Result<Assignment, String>` and refuses (instead of
  silently defaulting) bad `execution_mode`, unparseable or
  unknown-key `overrides_json`, out-of-range `max_inflight`
  (`0`, negative, `> u32::MAX`), `priority` outside `0..=255`,
  malformed name/`recipe_id`/`tune_ref`, and core `validate()`
  failures.
- `load_assignments_from_store(records, recipes, resolver, store)`
  returns `AssignmentLoadOutcome { assignments, quarantined,
  bound }`: shape-invalid rows are quarantined with `reason`
  before any migration; valid unbound rows still bind to derived
  tunes (S-26); rows whose binding still fails (missing recipe,
  dangling `tune_ref`, engine mismatch, unresolvable overrides)
  are quarantined with the resolver's reason. Quarantined rows
  are never deleted or rewritten; shipped config/catalog files
  remain fail-loud.
- Worker carries the quarantine snapshot (`QuarantinedAssignment
  { name, reason }`); naming a quarantined entry is a structured
  `409` `assignment_quarantined` error carrying the reason on
  `/v1/chat/completions`, `/v1/responses`, `/v1/messages`
  (Anthropic envelope), management effective-tune, and route
  creation referencing it. `/v1/models` omits quarantined
  assignments; all other assignments keep serving.
- `GET /api/v1/assignments` (read `Management`) returns
  `{assignments: [...], quarantined: [{name, reason}]}` (redacted)
  and `GET /api/v1/assignments/{name}/effective-tune` answers the
  structured `409` for quarantined names. `AddAssignment` (e.g.
  implicit route repair) clears the quarantine for that name.
- CLI boot logs each quarantined entry + reason (redacted) and
  installs the snapshot on the scheduler backend. Tests cover
  strict decode columns, store load partition (active kept,
  5 bad rows quarantined with reasons, unbound row bound), both
  HTTP surfaces, `/v1/models` filtering, route-create refusal,
  and repair clearing quarantine.

## S-69 (#85) — visual baselines `toHaveScreenshot`

- `web/tests/e2e/specs/screenshots.e2e.ts`: every one of the 8
  views captured in settled loaded state (canonical route-mock
  data, fixed timestamps, static telemetry stream, animations
  disabled, caret hidden) at both projects → 16 committed PNGs
  in `screenshots.e2e.ts-snapshots/`. No masks, no threshold
  loosening.
- Baselines are generated and verified in the Playwright 1.66.1
  noble container (Ubuntu 24.04 = CI runner OS) against the
  production preview build; Fedora local rendering differs
  (font packages), documented in tests/e2e/README.md with the
  exact docker command.
- Acceptance verified in-container: 16/16 pass; a prompts-only
  heading class change failed exactly the 2 prompts snapshots
  (14 passed).
- CI parity: the first CI run failed all 16 shots because the
  generic stack resolved to the host's fontconfig default (a CJK
  font in the container vs the runner default) — `--font-sans` /
  `--font-mono` now lead with `"Liberation Sans"` / `"Liberation
  Mono"` (installed on ubuntu-24.04 by playwright install-deps and
  in the container), making rendering identical across both.
- Review hardening: assertion uses `threshold: 0` (any per-pixel
  difference counts, catching sub-0.2 token shifts) with
  `maxDiffPixels: 32` — measured Skia antialiased border jitter is
  1-4 pixels between identical runs in the container, so a zero
  budget is flaky; real token/typography changes exceed 32 pixels.
  Every capture waits for the shared header doctor query plus each
  view's independent queries (Models downloads, Chat route/prompt/
  messages, Benchmarks routes/runners); README/comment startup
  builds in the foreground, backgrounds preview, and waits for
  HTTP 200 before Docker (the container has no Bun, so Playwright's
  webServer fallback must not be triggered).

## S-59 (#12) — portable lineup bundle with plan -> converge dry-run

- Core (`crates/strixd-core/src/lineup.rs`): `LineupBundle`
  (`strixd.lineup.v1`) = closed schema (`assignments: Vec<Assignment>`
  + `routes: [{alias, assignment_name}]`), `checksum {algorithm:
  "sha256", value: 64 lowercase hex}` over the canonical JSON of
  `{schema, assignments, routes}` (sorted keys; deterministic sorted
  rows on export), and host-path rejection (no absolute POSIX, `~`,
  `file://`, or drive paths anywhere in any string field — checked on
  export and again at parse even with a recomputed checksum; logical
  slash ids like `llama-cpp/qwen` pass). `build_lineup_bundle`
  exports active assignments/routes (deprecated legacy route tails
  dropped) and signs; `LineupBundle::from_json` strictly parses,
  verifies schema/algorithm/checksum, and rejects host paths.
- Envelope schema: `schemas/lineup.schema.json` generated from core
  via `generate-lineup-schema` (S-39 single owner), mirrored
  byte-identically to `strixd-recipes/schemas/lineup.schema.json`,
  pinned in `scripts/check-drift.py` (`lineup-schema`).
- Pure plan (`compute_lineup_plan`, shared by dry-run and converge —
  S-28 seam pattern: one computation serves preview and apply, and
  converge applies through one process lock + one SQLite transaction):
  declarative replace — valid rows create/update/keep; unpinned
  assignments and routes absent from the bundle are deleted; locally
  `pinned` Assignments are never updated or deleted (bundle row ->
  `skip-pinned`, omitted pinned row survives); invalid rows
  (structural, binding validation against the backend catalog, route
  to an assignment absent from the target lineup, duplicate names)
  are `rejected` with a reason while the rest applies, and a rejected
  row's existing name is protected from deletion; per-row report
  carries `kind/name/action/reason/before/after` plus `LineupSummary`
  counts, `before_checksum`, `after_checksum`, `bundle_checksum`, and
  `dry_run`.
- Store: `Store::apply_lineup` upserts/deletes all assignment and
  route rows in one SQLite transaction (failure rolls back; delete
  carries `pinned = 0` guard at the storage boundary).
- Gateway: `POST /api/v1/lineups/plan` (dry-run compute-only,
  `Management`, not audited; touches no store/backend/route state),
  `POST /api/v1/lineups/converge` (`ManagementWrite`, audited
  `lineup.converge`; persists then calls `SlotBackend::replace_lineup`
  which replaces worker maps and best-effort unloads Slots for
  removed/changed bindings, clears quarantine for target names, and
  syncs gateway routes), `GET /api/v1/lineups/export` (`Management`;
  returns the checksummed envelope; refuses host-path-bearing
  overrides). Authz table + `web/CONTRACTS.md` updated (no web
  client fn yet).
- Tests: core checksum round-trip/tamper/schema/algorithm/unknown
  field, host-path refusal export+parse, plan purity/diff/rejected+
  rest/pinned survival/route-to-missing; store transactional batch +
  rollback + pinned delete guard; gateway dry-run touches nothing +
  tamper 400 + converge per-row/pinned/export checksum + invalid rows
  applied-rest + idempotent re-converge; recipes schema mirror test.

- Review hardening (PR #155 threads): relative host paths (`./`,
  `../`, Windows forms) rejected alongside absolute/home forms;
  duplicate assignment names reject every row for that name before
  any upsert; a rejected route also preserves its existing
  assignment (cancelling the pending delete/report); export refuses
  secret-bearing `extra_args` (split and `--flag=value` forms)
  while plan/converge responses and audit snapshots redact them;
  `GET /api/v1/lineups/export` shares the converge mutation lock.
  `GatewayState.lineup_lock` serializes converge/export with
  operator pin changes and route creation (including detached
  route lifecycle/rollback settlement). Worker converge applies
  pin-only changes via `pin_for_state_restore` (no restart, slot
  row synced), stops pending starters through non-blocking
  `schedule_pending_unload`/`poll_pending_unloads` (reservation
  owned until confirmed; old waiters failed promptly), and
  `begin_load` now replaces a Slot whose Recipe changed even when
  the Tune is compatible. `SlotGuard` captures the immutable Slot
  identity at mark time and releases by that identity (`SlotBackend::
  mark_in_use_slot`/`unmark_in_use_slot`). Planning includes stored
  pinned rows (including quarantined names, reported `skip-pinned`);
  `Store::apply_lineup` atomically rejects an upsert targeting a
  stored pinned row with `LineupPinnedConflict` (409
  `lineup_conflict`) before any backend change. Regression tests:
  core (relative paths/secret export/duplicates/rejected-route
  assignment/extra stored pins), store (pin upsert conflict),
  runtime (deferred pending unload + same-tune Recipe replacement),
  gateway (quarantine pin protected + redaction/audit + export
  refusal, export/pin/route mutation lock serialization, pin-only
  live Slot update, deferred pending cleanup + nonblocking worker,
  SlotGuard identity release). Full workspace: 547 tests passed.

## S-68 (#84) — ownership/permissions table + drift audit

- `strixd-sysfs::perms` owns the single `PERMISSION_TABLE`:
  `/etc/strixd` 0750, `/etc/strixd/config.toml` 0640,
  `/var/lib/strixd` 0750, `/var/lib/strixd/models` 0750,
  `/var/lib/strixd/strixd.db` 0600 (service:service; tightened from
  0644 by issue #264), and
  `/usr/bin/strixd` 0755 / `/usr/lib/systemd/system/strixd.service`
  0644 (root:root). `packaging/strixd.service` sets
  `StateDirectoryMode=0750` / `ConfigurationDirectoryMode=0750`
  (pinned by a CLI unit test against the table).
- `audit_permissions(root, identity)` audits present rows only
  (absent rows skipped so user-mode/dev hosts are not flagged),
  reporting mode, uid/gid and kind drift (symlink/wrong type is
  non-fixable and never followed). Service identity resolves from
  `/etc/passwd` first, then systemd `DynamicUser`
  `/run/systemd/dynamic-uid/<uid>` (uid used for uid+gid); when
  unresolved, ownership is skipped honestly (mode still audited,
  confidence Medium). CLI doctor appends the `permissions` check:
  Pass/High when converged, Pass/Low when nothing is installed,
  Warn with evidence naming path + expected/actual and the
  `strixd doctor --fix` step on drift.
- `strixd doctor --fix` is explicit and root-gated before any change
  (`/proc/self/status` effective uid must be 0; non-root errors with
  "nothing was changed"), applies chown/chmod for fixable rows,
  verifies each by re-audit, prints failures to stderr, and reports
  the converged check. Covered by sysfs tests (table invariants,
  static/dynamic identity resolution, clean→hand-chmod drift→Warn
  with evidence→fix→re-audit Pass, owner drift + symlink refusal,
  unresolved identity skip, no-paths Pass/Low) and CLI tests (root
  gate refusal, unit/table mode sync).

## S-72 (#88) — chat starter cards from the Prompt Library

- `ChatView`: when the current chat has no messages (and messages
  settled, not sending), renders `ChatStarters` (aria-label "Chat
  starters") sourced from the loaded Prompt Library: each card shows
  the prompt title and a deterministic single-line body excerpt
  (`starterPreview`, 140 chars + ellipsis). Picking a card sets the
  composer draft to the prompt body and focuses the textarea via a
  ref; it never posts a message or selects/sends automatically
  (a caption states "fills the composer without sending; review or
  edit it before you send"). Empty prompt library renders nothing.
- Tests: Playwright `chat.e2e.ts` asserts the starter card is visible
  in the empty chat and that clicking it fills the textarea with the
  prompt body, focuses the textarea, keeps the chat empty ("No
  messages in this chat yet.") and enables Send. Chat visual baselines
  (`chat-chromium-1440-linux.png`, `chat-chromium-390-linux.png`)
  regenerated in the Playwright 1.66.1 noble container; full 16-shot
  screenshot suite passes.

## S-74 (#90) — nightly-only coverage signal

- `.github/workflows/nightly-coverage.yml`: schedule (`17 3 * * *`)
  + `workflow_dispatch` only — no `pull_request`/`push` triggers, so
  PR time is unchanged and coverage is never a PR gate. No
  `fail-under` threshold anywhere.
- `rust-coverage`: stable toolchain + `llvm-tools-preview`; pinned
  `cargo-llvm-cov` 0.9.4 binary (SHA-256 verified release asset);
  `cargo llvm-cov --workspace --lcov` produces `coverage/rust-lcov.info`
  and `cargo llvm-cov report --summary-only` writes
  `coverage/rust-summary.txt`; uploaded as `coverage-rust-<run_id>`
  artifact (14-day retention).
- `web-coverage`: pinned Bun setup; `bun test --coverage` with text +
  lcov reporters writes `coverage/web-summary.txt` and
  `coverage/web-lcov.info`; uploaded as `coverage-web-<run_id>`
  artifact (14-day retention).
- Deliverable is the artifact signal only (no UI/status badge, no
  thresholds); nothing reads it automatically — matching the Hal0
  "nothing read it" warning while keeping an opt-in nightly trail.

## W2-03 (#80) — bench planner + regression guard suite tool

- `scripts/bench-suite.py` (stdlib only, external driver — no
  daemon code, no writes): `plan` prints stale suite cells over
  S-37 records; `regress` flags decode regressions. Records come
  from `--records <file>` (bare API array or
  `{"benchmarks": [...]}` wrapper) or `--api-url` (`GET
  /api/v1/benchmarks`, bearer taken from the env var named by
  `--token-env`, default `STRIXD_API_KEYS`, first entry, never
  printed).
- Planner staleness is Hal0's two-clause set-difference: a cell is
  stale iff no `ok` record matches its identity, or the newest
  matching `ok` record is older than the suite `max_age_days`
  (evaluated at injected `--now-ms` for determinism). Identity =
  Engine | `engine_digest` | lane | workload-identity subset
  `{kind, prompt_tokens, depth, sampler, concurrency, reps}`.
  The subset is load-bearing: the stored S-37 `cell_key` hashes
  the *whole* workload JSON including per-rep measurements and
  the measured-estimate `gen_tokens`, so exact-key matching alone
  would re-plan every CLI-benched cell on every run. A suite cell
  may pin an exact stored `cell_key` instead (matched
  byte-for-byte; the replication of gateway `bench_cell_key`'s
  `engine|digest|lane|workload_json` format is pinned by a test).
- Hal0's empty-digest-at-plan-time hole is not copied: digest is
  identity when the suite pins it (digest change replans exactly
  the affected cells — tested); omitted-vs-omitted still matches,
  as in the gateway. Host provenance never stales a cell.
- Regression guard groups `ok` records by the same identity
  (stored `cell_key` fallback when no workload was recorded),
  compares the newest `decode_tok_s` against the trailing median
  of the prior ok records (default last 5, min history 3 incl.
  newest), and flags drops past the threshold (default 10%) only
  when host provenance (kernel, ROCm version, engine build)
  equals the previous record's. Any provenance difference —
  including known-vs-unknown — annotates an explained step and
  never flags. Heuristic (chars/4) figures are marked on the
  flag. `--fail-on-stale` / `--fail-on-regression` exit 1 for
  suite-driver use; default exit 0 with the JSON report.
- Tests: `scripts/tests/test_bench_suite.py`, 19 black-box cases
  (digests, exact cell_key format, expiry, provenance annotate,
  trailing-window median). `python3 -m unittest discover -s
  scripts/tests` → 146 tests OK; ruff clean on both files.

## W2-02 (#161) — Hal0 delta re-synthesis 21401b7..0657c12

Re-synthesized the Hal0 delta after the S-01..S-76 pin
(`Hal0ai/hal0@next/2.0` `21401b7`, 2026-12-10) to current upstream
(`0657c12`, 2026-12-22) via
`gh api repos/Hal0ai/hal0/compare/21401b7...0657c12` (7 commits ahead,
65 files) plus per-commit patches for the two shared-domain commits
(`c73e726`, `3962b63`). Strixd side verified at `strixd@20847c9`
(working tree pre-dirty in `docs/NOTES.md`; not touched by this audit).

| Commit | Subject | Files | Strixd verdict |
|---|---|---|---|
| `cd36273` | `fix(ci)`: get next/2.0 passing its checks (#4666) | 14 | Pattern-only; see S-75 note below |
| `295bd2d` | `fix(ui)`: Add memory / Delete fact / refused actions (#4654, #4655, #4625) | 15 | N/A — memory domain; no cached auth-status gate in strixd web |
| `c73e726` | `fix(ui)`: failed slots reach the bell, slot logs open the right log, secrets text is true (#4670, #4671, #4672) | 9 | **Applicable — genuine gap (different shape)** |
| `3962b63` | `fix(ui)`: tuning edits staged on one slot no longer carry over to the next (#4669) | 6 | Applicable as W2-09 design requirement; no live bug today |
| `85d44ed` | `feat(memory)`: promote a private memory to the shared bank (#4602) | 14 | N/A — no memory bank in strixd |
| `6b7a3d9` | `fix(memory)`: route 2.0 fact deletion through POST /api/memory/delete (#4655) | 9 | N/A — no memory bank in strixd |
| `0657c12` | `fix(runs)`: set `queue_reason` on queued and swapping runs (#4657) | 14 | N/A — no agent-runs queue in strixd |

Classification evidence: strixd has no `/api/memory`, no memory bank,
no `queue_reason`, and no `/api/runs` agent-run surface (grep over
`crates/` + `web/src/`: zero matches). Its queued/boot phases are
`Slot` states (`pending`/`starting`/`warming`, directly listed by
`list_slots`), and benchmark runs are a separate, already-modelled
domain — neither is Hal0's runs scheduler/tree/approvals domain.
`295bd2d`'s non-memory half (a 401 action rechecks sign-in instead of
trusting a cached status) has no strixd analogue: web has no
auth-status cache/hook at all, and the query retry policy already
refuses to retry 401s (`web/src/lib/queryClient.ts:8-13`).

### Shared-domain check A — failed-slot surfacing (`c73e726`): GAP

Hal0's defect: the notification bell matched slot state `failed`
while the server sends `error` (`ui/src/app/notifications.ts`), so a
slot that failed to load never reached the operator; its slot-logs
links also sent `slot=` where the Logs tab reads `source`, opening
the merged log instead of that slot's log.

What an operator sees in strixd today depends on *how* the slot
failed, and in three of the four cases the answer is "nothing":

1. **Crash-looping load (never live).** The S-03 breaker holds state
   in `SlotScheduler::crash_loops`
   (`crates/strixd-runtime/src/scheduler.rs:619-623`), explicitly
   "outside the live-`Slot` map because a failed load leaves no live
   `Slot`" (`scheduler.rs:35-48`). That state is exported nowhere:
   the live `Slot` DTO has no breaker/failure field
   (`crates/strixd-core/src/lib.rs:2289-2328`), and
   `GET /api/v1/slots` serializes only live slots plus `users`
   (`crates/strixd-gateway/src/api.rs:1658-1687`). The only surfacing
   is the inference-path `503 slot_crash_looping` + `Retry-After` to
   the *caller* (`crates/strixd-gateway/src/lib.rs:132-138`). In the
   web UI the slot simply does not exist: Dashboard shows the empty
   state (`web/src/views/DashboardView.tsx:618-632`) and Logs shows
   "No Slots yet" (`web/src/views/LogsView.tsx:54-68`).
2. **Live slot dies (watchdog prune).** A `SlotTombstone`
   (`crates/strixd-core/src/lib.rs:2344-2372`: `slot_id`, `recipe_id`,
   `last_error`, `died_at_ms`, exit code/signal/status, `flap_count`)
   is recorded in the bounded 64-ring
   (`crates/strixd-runtime/src/scheduler.rs:130,2994-2999`) and the
   gateway *does* expose it: `GET /api/v1/slots` returns
   `{slots, tombstones}` with `last_error` redacted
   (`crates/strixd-gateway/src/api.rs:1666,1676-1687`; shape pinned by
   `crates/strixd-gateway/tests/api.rs:619-677`). But the web client
   drops it on the floor: `SlotTombstone` is an *unexported* interface
   annotated "no external consumer today" (`web/src/api.ts:81-93`),
   `getSlots()` returns the envelope (`web/src/api.ts:96-99,506-507`),
   and every consumer reads only `.slots`
   (`web/src/views/DashboardView.tsx:537`,
   `web/src/views/LogsView.tsx:25`). The diagnostics bundle likewise
   carries only live `Slot[]`
   (`web/src/lib/diagnostics.ts:9-13,26-40`). The death is visible
   only in daemon logs / the S-41 slot event bus — never in the UI.
3. **Retained-child `Failed` reservation.** This one *is* visible:
   the slot stays in `list_slots` with state `"failed"` (core serde
   name, `crates/strixd-core/src/lib.rs:2203-2214`), and the web
   badge checks exactly that string
   (`web/src/views/DashboardView.tsx:278-289,321-323`) — so strixd
   does **not** have Hal0's `failed`-vs-`error` naming mismatch. But
   `SlotCard` shows only state/engine/recipe/estimated-RAM/pinned
   (`DashboardView.tsx:325-356`): there is no failure reason (the
   core `Slot` has no such field at all,
   `crates/strixd-core/src/lib.rs:2289-2328`), no `stalled` rendering
   (type exists, `web/src/api.ts:76-79`; UI never reads it — a
   hung-but-accepting slot badges plain green "running"), and no
   per-slot Logs link.
4. **Boot-reconciled persisted failures.** The store stamps
   `slots.state='failed', failure_reason='daemon_restart'`
   (`crates/strixd-store/migrations/0002_routes_and_slot_failure.sql:6-7,20`;
   `crates/strixd-store/src/lib.rs:68,90,923-951`). That reason is
   never serialized by any gateway route: live-derived rows always
   write `failure_reason: None`
   (`crates/strixd-gateway/src/lib.rs:1260-1273`), historical
   `failed` rows are deliberately kept in the store
   (`crates/strixd-gateway/src/lib.rs:1817,1824`) but `list_slots`
   returns live scheduler slots only. `failure_reason` on a persisted
   row is store/CLI-internal today.

Doctor does not cover any of this: the gateway doctor handler is
sysfs-derived only (`crates/strixd-gateway/src/api.rs:1214-1233`;
checks at `crates/strixd-sysfs/src/lib.rs:1819-1888` — AMD card, TTM,
host memory, kernel, `/dev/kfd`, render nodes, groups, ROCm symlink,
container runtime, O_DIRECT). The S-55 "triage" surfaces are the
`DoctorBanner` rows (`web/src/views/DashboardView.tsx:72-145`) and the
honest header word (`web/src/App.tsx:15-39`), both doctor-only by
design; there is no needs-look inbox entry for failed slots. Logs
deep-linking has the Hal0-shaped hole too: `LogsView` takes no route
props and owns its selection in local state
(`web/src/views/LogsView.tsx:13,20,31-41`), the only Logs links are
generic (`DashboardView.tsx:97-99`, nav), and `web/src/app/links.ts:8-17`
has no per-slot log helper — a retained-`Failed` slot's logs are
reachable only by manually selecting it, and a pruned/tombstoned
slot's logs are gone entirely (`logs_for` returns `None` →
`SlotNotFound`, `crates/strixd-gateway/src/lib.rs:2326-2331`).

Verdict: **gap**. S-03 + S-05 built the right *data* (breaker state,
tombstone ring, persisted `failure_reason`) and the API already
carries tombstones, but no operator surface renders tombstones,
breaker state, `stalled`, or persisted failure reasons. (The
`#4672` secrets-copy sub-fix is N/A: strixd web has no secrets UI and
no "encrypted" claim anywhere; API-key responses carry
labels/scopes/fingerprints only.)

### Shared-domain check B — staged tune-edit carryover (`3962b63`): no live bug; binding W2-09 requirement

Hal0's defect had two halves. (1) The slot drawer stayed mounted
across slots, so `QuickTuning` draft state staged on one slot was
still present — and applyable — on the next; the fix renders
`<OneSlotDrawer key={slot.current}>` so each slot gets fresh state,
with a regression test for both straight-switch and
closed-in-between. (2) The shared mutation helpers kept a single
inflight promise, so a *different* second request (restart/apply on
slot B while slot A was running) was silently answered with slot A's
result and never sent; the fix keys inflight promises by request
body (`Map<JSON.stringify(body), Promise>`).

Strixd today: tune *editing* UI does not exist — the only tune input
in web is the create-route form's optional `tune_ref` text field
(`web/src/views/RoutesView.tsx:37,189-197`), which is single-scope
(no entity switching), cleared on success (`RoutesView.tsx:47-52`),
and submitted trimmed per-create (`RoutesView.tsx:74-79`). There is
no mounted drawer/draft keyed by slot or assignment anywhere, the
Dashboard renders one `SlotCard` instance per slot
(`DashboardView.tsx:634-636`), and there is no single-flight mutation
helper to swallow a second request (mutations are per-component
TanStack `useMutation`, `retry: 0`, `web/src/lib/queryClient.ts:23-25`;
no `inflight` ref exists in `web/src`). The codebase even has the
correct pattern as precedent: `LogsView` resets its per-slot toolbar
state on selection change (`web/src/views/LogsView.tsx:212-217`).

Verdict: **covered today — no analogous live bug**, but W2-09 (tune
editing UI) must carry both Hal0 lessons as acceptance criteria:
reset/key staged draft state per assignment/slot switch (React `key`
on the editor subtree, or the `prevId` reset pattern), and never
dedupe in-flight mutations across different targets/bodies. Add the
Hal0-shaped regression test (stage an edit on A, switch to B, assert
draft empty and Apply would target B; run applies for two slots
concurrently, assert both requests sent). Fold into W2-09 itself —
no separate issue.

### Bench / profiles-tunes storage / CI scan

- **Bench:** no `src/hal0/bench/*` (or any bench path) in the delta's
  65 files. Nothing to re-synthesize.
- **Profiles/tunes storage:** the only touches are test-side —
  `tests/api/test_profiles_crud.py` formatting (`cd36273`) and
  `tests/slot_view/test_aggregator.py` adding the quick-tuning keys
  (`parallel`, `batch_size`, `ubatch_size`, `flash_attn`,
  `kv_cache_type`) to a snapshot assertion. No storage-shape change
  in this delta (ADR-0071 already read by the main agent).
- **CI / S-75 (strixd#91):** `cd36273` is not classifier/sharding
  work; it is flake removal — an autouse fixture disabling the
  lifespan boot-slot-restore in tests (plus a wiring proof that the
  lifespan still schedules it), recorded-shape comparisons that
  forgive only *named* hardware-sensor keys, time-relative mocks,
  and formatting. Strixd's recorded-shape check is a static
  keys-only diff against the committed `shapes.json`
  (`web/src/api/shapes.test.ts`, S-50), so the live-sensor variance
  problem does not arise in that form. The transferable lesson for
  S-75's evidence pack (W2-01): isolate lifespan background passes
  (boot restore/watchdog) from request-path tests, and keep a
  separate wiring test proving the pass is scheduled. S-75 remains
  trigger-gated (>8 min PR median or >2,000 tests); no new CI issue.

### Recommendation — one new issue

**File S-77:** `[S-77] Surface failed / dead / crash-looping slots to
the operator (tombstones + breaker state + persisted failure_reason)`

Scope sketch: (a) Dashboard renders tombstones from the existing
`SlotsListResponse.tombstones` (`slot_id`, recipe, `last_error`,
`died_at_ms`, exit info, `flap_count`) and the diagnostics bundle
includes them alongside live slots; (b) `SlotCard` renders the
`stalled` flag; (c) `GET /api/v1/slots` additively exposes crash-loop
breaker state per slot id (failures / parked / retry-after) from
`scheduler.crash_loops`; (d) decide persisted-`failed` surfacing —
either merge historical failed `SlotRecord`s (incl. `failure_reason`,
e.g. `daemon_restart`) into the slots response or document them as
store/CLI-only; if merged, core `Slot` needs the additive field
(currently absent, `crates/strixd-core/src/lib.rs:2289-2328` vs
`crates/strixd-store/src/lib.rs:90`); (e) per-slot Logs deep link via
a single `links.ts` helper (the Hal0 `toSlotLog` analogue) honoured
by `LogsView`, with tombstoned slots showing "logs no longer
available" rather than a dead link. Tests: gateway shape test for
the new fields; web DOM tests for tombstone/stalled/persisted-failed
rendering and the logs-link parameter.

No other S-77+ issues: `3962b63` folds into W2-09 as acceptance
criteria; `cd36273` folds into S-75/W2-01 evidence; `295bd2d`,
`85d44ed`, `6b7a3d9`, `0657c12` are memory/runs-domain N/A for strixd.

## W2-04 (#162) — usage ledger: schema + per-request recording

- Migration `0008_usage_events.sql`: append-only `usage_events`
  (INTEGER AUTOINCREMENT id, audit precedent) — `ts_ms`,
  `request_id`, route/assignment/recipe/engine/slot attribution,
  closed `endpoint` (`chat-completions`|`messages`|`responses`),
  `stream`, classified `outcome` (`ok`|`error`|`cancelled`),
  `http_status`, nullable token counts + `tokens_source`
  (`upstream`|`unknown`), `ttft_ms`, `duration_ms`, closed
  `error_kind`. No prompt/completion text columns exist.
  `schema_version()` bumped 7→8 with its tracking test.
- Recording lives in new `crates/strixd-gateway/src/usage.rs`:
  `UsageContext::resolve` captures attribution at dispatch
  (route via alias or Assignment-name resolution; recipe via the
  live-slot snapshot joined on `slot_id_for_assignment`), and an
  SSE `UsageTap` extracts only upstream-reported `usage` blocks
  (OpenAI terminal chunk incl. cross-chunk-boundary lines;
  Anthropic `message_start` input + `message_delta` output;
  Responses `response.completed` nested usage). Missing usage
  records `unknown` with NULL counts — never 0, never a
  chars/4 estimate (the S-71 anti-pattern guard). Buffering is
  bounded (64KiB line cap degrades to `unknown`).
- Wiring: `OutcomeRecorder` gained an optional `UsageCapture`
  (state clone + context + request id + HTTP status). Streams
  record from the `GuardedStream` end/drop hook (exactly once,
  detached task); non-stream OpenAI bodies are buffered in
  `proxy_to_upstream_guarded` for whole-document extraction;
  Anthropic non-stream chunks parse directly. Pre-dispatch
  rejections (unknown model, shed before send) write no row.
  Failures to persist warn and never fail a completed response.
- Store: `insert_usage_event` (RETURNING), `list_usage_events`
  (since + route filters), `count_usage_events`,
  `prune_usage_events` (age-then-size, audit contract);
  defaults 90d / 500k rows; CLI boot prune via
  `STRIXD_USAGE_RETENTION_DAYS` / `STRIXD_USAGE_MAX_ROWS`
  (`prune_usage_at_boot`, called next to the audit prune).
- Tests: usage tap unit tests (cross-boundary terminal chunk,
  Anthropic start+delta), store round-trip/prune tests, and
  `crates/strixd-gateway/tests/usage.rs` end-to-end (non-stream
  known/unknown, upstream-503 error row, streamed SSE terminal
  usage, translated-Anthropic, unknown-model writes nothing).

## W2-05 (#163) — usage query API + live events + prune (W2-04 follow-up)

- `GET /api/v1/usage` (Management read, route-class table +
  ratchet): half-open `[since, until)` window × `route` /
  `assignment` / `engine` / `outcome` filters × optional
  `bucket=hour|day`. Response carries `sample_count` and the
  ok/error/cancelled split, token sums over **upstream-reported
  rows only**, `upstream_count`/`unknown_count` provenance
  split, and nullable averages; `tokens_source: "upstream"`
  labels the sums. Field errors ride the standard envelope
  (`since`/`until`/`outcome`/`bucket` validated; `until <= since`
  rejected). Store-side `usage_rollup` / `usage_buckets` in
  `strixd-store` (epoch-aligned buckets, empty buckets omitted).
- Live events: `record_usage` now publishes the persisted row
  on the S-41 bus as kind `usage` (severity info/error by
  outcome) — typed events ride `data:` with a `type` field per
  the existing bus contract; subscribe via
  `/api/v1/events?type=usage`. Publish happens only after a
  successful insert (persisted row, never in-memory fiction).
- CLI: `strixd usage [--route] [--assignment] [--outcome]
  [--bucket hour|day] [--json]` against a running gateway;
  human summary always shows the provenance split. The CLI
  dispatch was split (`run_command` / `run_client_command` /
  `run_usage_command`) to stay under the line budget.
- Web contract (S-50 trio): `getUsage` client fn with closed
  `ApiKind` dispatch + `UsageRollup`/`UsageBucket`/`UsageQuery`
  interfaces, `shapes.json` fixture, `CONTRACTS.md` row — the
  shapes audit (router ↔ contracts ↔ client fns ↔ shapes) is
  green. New `web/src/api/usage.test.ts` covers URL building.
- Boot prune landed with W2-04 (`prune_usage_at_boot`, env
  knobs `STRIXD_USAGE_RETENTION_DAYS` / `STRIXD_USAGE_MAX_ROWS`).

## W2-06 (#87) — usage KPI row + throughput history chart

- `UsagePanel` on the Dashboard (below Telemetry/Memory Budget):
  window selector (`24h`/`7d`/`30d`/`all`, memoized query so
  `Date.now()` never churns the key), KPI row (requests with
  ok/error/cancelled split, upstream tokens with the
  reported-vs-total split, avg TTFT, avg duration), and a
  throughput chart (upstream tok/s by hour/day bucket) with its
  data table always visible — the chart never stands alone.
- Honesty states (S-71 acceptance): empty ledger renders an
  explicit empty state (no chart, no zeros); unknown-token rows
  trigger a "Partial data" line naming both counts; a fully
  upstream window says so explicitly. No client-side synthesis:
  every number is a `GET /api/v1/usage` ledger aggregate.
- Pure helpers in `web/src/lib/usage.ts` (window queries,
  formatting, bucket tok/s with null for unknown-only buckets)
  with unit tests; DOM tests cover populated/empty/full-upstream
  states. Fixed a refetch loop the DOM tests caught (unmemoized
  `Date.now()` query key).
- E2E: canonical usage mock (`defaultUsage`, fixed timestamps)
  in `tests/e2e/fixtures/mockApi.ts`; `usage.e2e.ts` asserts
  KPIs/provenance/chart/table + window switching; dashboard
  visual baselines regenerated in the Playwright 1.66.1 noble
  container (both viewports) and verified green there with the
  full 122-test e2e suite.

## W2-07 (#164) — tune-store ADR + schema (edited-in-place semantics)

- ADR-0007 (`docs/adr/0007-tune-edits-live-beside-shipped-values.md`,
  amends ADR-0005): shipped catalog Tune = built-in default; an
  operator edit lives in SQLite beside it under the Tune's own
  id. Hal0 ADR-0071 semantics adapted to strixd's store;
  external citations allowlisted in `scripts/check-drift.py`
  (ADR file + migration 0009). Glossary unchanged (no new noun).
- Migration `0009_tunes.sql`: `tunes(id, tune_json, seed_stamp,
  edited, created_at, updated_at)` + edited index.
  `schema_version()` 8→9 (store tracking test + python
  release-policy floor updated in lockstep). Unedited rows
  mirror shipped values; edited rows hold operator values +
  the stamp captured at edit time.
- Core stamps: `Tune::seed_stamp()` = SHA-256 over canonical
  JSON (shared with the lineup checksum via the now-public
  `lineup::canonical_json_string`); `Tune::from_json()` for the
  persisted shape. New `TuneSource::SeededEdit` provenance and
  `TuneResolver::{set_tune_override, mark_edited, is_edited}` —
  the resolver stays the single resolution seam (preview ==
  launch, ADR-0005 Q5).
- Load reconciliation (`load_tunes_from_store`, gateway):
  unedited rows refresh to shipped values/stamp; catalog-absent
  tunes seed on load; stamped edits apply and mark
  `seeded-edit`, with stamp mismatch reported as
  `default_updated` (edit still wins); edit-back to the shipped
  tuple drops the edit; stamp-less/corrupt/id-contradicting
  rows quarantine with a reason (row preserved, shipped values
  serve); orphaned edits stay dormant. Best-effort upserts
  warn and continue, never block boot.
- Downgrade safety: additive table only. A pre-0009 binary
  refuses v9 by version (S-42) and never rewrites it — edits
  survive untouched (covered by the S-42 snapshot tests over
  the v(N-1) fixture + fresh/upgrade paths; store round-trip
  and reconciliation tests cover fresh DB, stale-seed refresh,
  edit-back drop, corruption quarantine, and orphan dormancy).
- Tests: store CRUD/upsert + migration table list; gateway
  reconciliation suite (applied edit + provenance,
  default-updated, quarantine, edit-back/refresh persisted,
  orphaned, absent-catalog seeding). Gates: cargo workspace,
  python 151, drift PASS, web 162, fallow clean.

## W2-08 (#165) — tune-store API/CLI (edit in place, restore, stamps)

- Backend seam (`SlotBackend`): `tunes()` / `apply_tune_edit` /
  `restore_tune` returning `TuneSnapshot{id, active, default,
  edited, default_updated, seed_stamp, quarantined}`. The
  worker keeps the immutable shipped map, drifted stamps,
  quarantined edits, and orphan rows (installed at boot via
  `set_tune_state`, mirroring the S-63 quarantine install);
  snapshots derive `edited`/`default_updated` from resolver
  marks + stamps, never from a second store read. `TuneResolver`
  gained `clear_edited` / `tune_by_id` / `edited_ids` /
  `tune_ids` accessors.
- API: `GET /api/v1/tunes`, `GET /api/v1/tunes/{id}`,
  `PUT /api/v1/tunes/{id}`, `POST /api/v1/tunes/{id}/restore`
  (Management read / ManagementWrite in the route-class table;
  no DELETE/rename route exists). PUT validates the full
  document (`Tune::validate`, incl. the S-07 save-time screen
  over `UNIVERSAL_MANAGED_FLAGS`), refuses id/schema drift
  from the shipped Tune, then persist-then-apply under the
  lineup lock (S-28 write seam) with best-effort rollback of
  the store row on apply failure. Edit-back to the shipped
  tuple persists as unedited with a fresh stamp. Both
  mutations are audited (`tune.update` / `tune.restore`).
- Boot: `persisted_tunes` (CLI) loads rows, reconciles via
  `load_tunes_from_store` (W2-07 — now also carrying drifted
  stamps + orphan rows in `TuneLoadOutcome`), and installs
  shipped tunes + outcome on the backend (`set_tune_state`).
  `with_tune_resolver` grew a trailing `shipped_tunes` param.
- Web contract (S-50 trio): `getTunes`/`getTune`/`updateTune`/
  `restoreTune` + `TuneSnapshot`/`TuneDocument` types, closed
  `ApiKind` dispatch, `shapes.json` fixtures, `CONTRACTS.md`
  rows; shapes audit green. `web/src/api/tunes.test.ts`
  covers URL building.
- CLI: `strixd tunes list|show|edit|restore`. `edit` loads the
  snapshot's active document, applies the given flags
  (`--extra-arg` accepts hyphen values), and PUTs the full
  document; `--clear-extra-args` empties launch flags.
  Parse tests pin all four subcommands.
- Tests: `crates/strixd-gateway/tests/tunes.rs` end-to-end
  (edit → `edited=true`; edit-back drops + stamp refreshed;
  shipped-default change → `default_updated=true` with the
  edit intact; restore → shipped tuple; `--port` screening
  refusal; rename refusal; audit rows for edit/restore;
  `seeded-edit` vs `assignment` source precedence on the
  effective-tune read). Gates: cargo workspace, python 151,
  drift PASS, web 165, clippy `-D warnings` clean, fallow clean.

## W2-09 (#78) — tune editing UI + edit stamps (S-62 acceptance)

- New **Tunes** area (9th nav item after Routes; `route.ts`
  allowlist + nav registry + copy seam updated in lockstep,
  areas/route tests pinned). The phone bar is unchanged
  (its four primaries + More drawer render from the same
  registry; the drawer expectation gained "Tunes").
- `TunesView`: snapshot cards with `Edited` /
  `Default updated` / `Quarantined` badges and the seed stamp
  (truncated, "(at edit time)" vs "(shipped)"); per-card Edit
  opens the editor inline. The draft is **keyed-seeded per
  tune id** (Hal0 3962b63 carryover lesson): switching tunes
  always re-seeds from that tune's active document, so staged
  edits never leak across tunes — pinned by a DOM regression
  test. Refetches do not reseed (staged edits survive polls).
- Editor: context length, sentinel select, launch flags (one
  per line, parsed at save), vision/speculation/thinking
  toggles. Identity fields are never editable. Save is
  dirty-gated against the loaded baseline (field-by-field
  document comparison); context-length validation is inline.
  Save re-seeds from the response snapshot; errors surface
  inline. Restore uses the shared `ConfirmButton` dialog.
  Copy notes staged edits apply to new Slot loads only, and
  editing back to the shipped values clears the stamp.
- Pure helpers (`draftFromDocument`, `documentFromDraft`,
  `parseExtraArgs`, `tuneDraftDirty`) exported for unit tests.
- E2E: canonical `defaultTunes` mock (GET list/item, PUT with
  edit computation, POST restore) in `mockApi.ts` (handler
  split into item/put/restore helpers for the complexity
  budget); `tunes.e2e.ts` asserts listing, stamps, and the
  dirty gate. Screenshot baselines: 9 views × 2 viewports
  regenerated in the Playwright 1.66.1 noble container (the
  nav change re-rendered every view) and verified green with
  the full 126-test e2e suite.
- Acceptance (S-62): edited seeded tune shows its stamp ✓;
  edit-back clears it ✓ (API test + editor re-seed); restore
  equals the shipped tuple ✓. Hal0 ADR-0071 trigger note in
  W2-02 applies; trigger met via W2-07/W2-08.

## W2-10 (#166) — S-70a toast + undo-once for destructive deletes

- Single toast store (`web/src/ui/toast.ts`, Hal0 `toastStore`
  shape): module-level store + `useSyncExternalStore`; settle-
  once semantics — a toast settles exactly once via Undo
  (`activateToastUndo`), expiry, or Dismiss, and is removed
  synchronously before its callback runs, so a second Undo
  activation (double click, keyboard repeat, racing expiry)
  is a no-op. Pinned by unit tests (`toast.test.ts`,
  `deferredDelete.test.ts`) and DOM tests
  (`Toasts.dom.test.tsx`: `aria-live="polite"` region, Undo
  click-twice fires `onUndo` once).
- Deletes are **deferred**, not recreated: the backend DELETEs
  are hard deletes with no restore endpoint (and a deleted
  API key's secret cannot be recreated), so confirming hides
  the row optimistically (`removeFromQueryList`) and the
  DELETE commits only when the 8s toast window expires or is
  dismissed (`web/src/lib/deferredDelete.ts`). Undo restores
  visibility by invalidating the list query (chat also
  restores the selection). A failed commit restores the item
  and pushes an honest error toast (`Delete failed: … The
  item was restored.`) — never a fake success.
- Applied to all four destructive surfaces: chat delete
  (`ChatView`, selection-aware), prompt delete
  (`PromptsView`, also resets the editor when the edited
  prompt is deleted), benchmark delete (new Delete column in
  `PastBenchmarksPanel`; backend endpoint existed, WebUI had
  no button), API key delete (new store-backed keys table in
  `RoutesView` + `listKeys`/`deleteKey` client fns; creating
  keys stays API/CLI-side as before). New client fns
  `deleteBenchmark`/`listKeys`/`deleteKey` added with
  `ApiKeyRecord` shape pinned in `api/shapes.json` and
  `CONTRACTS.md` cells filled (`deleteBenchmark` was `—`).
- E2E: `toast-undo.e2e.ts` (prompt Undo restores with zero
  DELETEs; benchmark Dismiss commits exactly once; API-key
  Undo restores; chat Undo restores selection); the
  safety-a11y chat-delete spec updated to the deferred
  semantics (confirm → toast, Dismiss → DELETE). Mock gained
  mutable benchmark/key state and `deleted*Ids` recorders.
- Known edge: a view remount inside the undo window refetches
  the still-live row until the deferred DELETE commits; the
  toast remains available to undo/commit. Accepted for this
  slice (no polling on these lists, so no mid-window flicker
  in the originating view).

## S-77 (#171) — surface failed/dead/crash-looping Slots to the operator

Owner decision (Wave 3 planning, 2026-12-25): persisted failed
Slots **merge into the slots DTO** (not store/CLI-only).

- **Core**: additive `Slot.failure_reason` (serde-skipped when
  `None`; live `Slot` JSON byte-unchanged) + new
  `SlotBreakerState {slot_id, failures, parked,
  retry_after_secs, last_failure_ms}`. Pinned by
  `slot_failure_reason_serde_additive`.
- **Runtime**: `crash_loop_states(now_ms)` snapshots the S-03
  breaker map (sorted by slot id; parked = 5th failure with the
  300s recheck hint, backoff = remaining ceil seconds, expired
  backoff = `None` half-open). Unit-pinned in
  `crash_loop_states_snapshot_backoff_half_open_and_parked`.
- **Gateway**: `SlotBackend::crash_loop_states` (default empty;
  scheduler backend via new `BackendCommand::CrashLoopStates`).
  `GET /api/v1/slots` now merges persisted `failed` rows not
  currently live after the live Slots (`failed_slot_from_record`;
  unknown-engine rows skipped with a warn, store read failure
  degrades to live-only with a warn) and inserts per-entry
  `breaker` (snapshot object, or explicit `null` = no recorded
  failures — unknown, never a healthy claim; same posture as
  S-37 `users: null`). Existing payload otherwise unchanged
  (shape tests: `slots_list_carries_breaker_state_and_unknown_null`,
  `slots_list_merges_persisted_failed_slots` — the latter also
  pins: non-failed rows never merge, live ids never duplicate,
  live entries omit `failure_reason`).
- **Web**: `Slot` gains `users`/`failure_reason`/`breaker`;
  `SlotTombstone` exported; `links.slotLogsHref` is the single
  deep-link builder (`#/logs?slot=<id>`, honoured once per
  distinct param by `LogsView`; failed Slots are excluded from
  the Logs picker). Dashboard: `stalled` badge, breaker badges
  (parked/backoff/half-open copy mirrors gate states), failed
  cards show `failure_reason` with pin/unload/logs withheld,
  live cards gain a Logs deep link, Memory Budget counts live
  Slots only, and a new `DeadSlotsPanel` renders tombstones
  (recipe, cause, died-at, exit, flap count, "Logs no longer
  available" — no dead links). Diagnostics bundle gained a
  `tombstones` section (Dashboard passes them; Logs button
  defaults empty).
- **Tests**: gateway shape tests; scheduler snapshot test;
  web DOM tests (badges incl. parked/half-open copy, breaker
  null renders nothing, failed card contract, tombstone panel,
  Logs `?slot=` honoured + unknown falls back); diagnostics
  section tests; e2e `slot-failures.e2e.ts` (Dashboard surfaces
  all four states + live-only Memory Budget, live Logs deep
  link selects the Slot and excludes the failed one). Dashboard
  screenshot baseline verified unchanged in the Playwright
  noble container (the Slot card sits below the fixed
  viewport).

## W2-11 (#167) — CI-lab release rehearsal for 0.2.0 (no hardware claims)

**Hardware validation was NOT performed.** No gfx1151 host is
available (owner decision 2026-12-25); everything below ran in
containers on non-GPU machines. No GPU, Engine-load, or
hardware claim is made anywhere in this rehearsal, and W2-14
(strixd-recipes#24) remains blocked. `channels.verified` stay
`null`.

Staged artifacts (local lab staging, STRIXD_VERSION=0.2.0,
binary built in a Debian 13 container after the glibc finding
below; SHA256SUMS.txt alongside):

```
777aa6200b519d5eb679006bdff172ff579b1d89bcc153ec5dda1bc8e822c702  strixd
0cff517f26968b076658cf2c6e05c665fa732179693e63248f44fe68eff3adda  strixd_0.2.0_amd64.deb
4b1635685f4c36a41ea684e4c7d5b47318a6a61ffc5d44da44f74faf1ed1b1d6  strixd_0.2.0-1.x86_64.rpm
```

Note: the staged binary still reports `strixd 0.1.0` (workspace
`Cargo.toml` version) — the version bump is W2-12's job before
tagging; package version comes from `STRIXD_VERSION`.

### fresh-test.sh (Debian 13 disposable container, verbatim)

```
$ bash /tmp/fresh-test.sh --deb /tmp/strixd_0.2.0_amd64.deb --prev-deb /tmp/strixd_0.1.1_amd64.deb --api http://127.0.0.1:8080
{"install_ok":true,"smoke_ok":false,"upgrade_ok":true,"rollback_ok":true,"residue":["/var/lib/strixd"]}
EXIT=1
```

- `install_ok`/`upgrade_ok`/`rollback_ok` true: deb installs,
  doctor JSON parses, reinstall-as-upgrade and rollback to the
  published v0.1.1 deb both succeed.
- `smoke_ok` false is the lab's honest result, not a packaging
  failure: `strixd doctor --json` in the GPU-less container
  reports `ok=false` with criticals `amd_gpu_card` (no AMD DRM
  card) and `dev_kfd` (missing /dev/kfd), so hw-smoke's
  load-chat row cannot run. No hardware claim attempted.
- `residue:[/var/lib/strixd]` at script purge time comes from
  the **0.1.1 prev package's** postremove (rollback installs
  it last; its postinst wrote `install-report.json` and its
  postremove never cleaned the state dir). Fixed in 0.2.0 —
  see below — and proven separately: install 0.2.0 then
  `dpkg -P strixd` leaves no `/var/lib/strixd`, `/etc/strixd`,
  or `/usr/bin/strixd`.

### Defect found + fixed in this PR: purge left state residue

`packaging/scripts/postremove.sh` treated deb `remove` and
`purge` identically (disable only), so a purge left
`/var/lib/strixd` (install-report + store DB) and `/etc/strixd`
behind — violating the S-44 zero-residue contract
`fresh-test.sh` asserts. Fix: deb `purge` and rpm erase (`0`)
now also remove both directories; plain deb `remove` keeps
them (reinstall preserves operator data). Verified in-container
(above): 0.2.0 purge → zero residue.

### Lab-method finding: host-built binary not portable

A release binary built on the Fedora 46 dev host requires
`GLIBC_2.45` and does not even load on Debian 13 (glibc 2.41):
`strixd: /lib/x86_64-linux-gnu/libc.so.6: version 'GLIBC_2.45'
not found`. The production release workflow builds on
ubuntu-24.04 (glibc 2.39 symbol ceiling, verified in the
Debian-built artifact: max `GLIBC_2.39`), so shipped artifacts
are unaffected; lab staging must build on the oldest target
(Debian 13 container used here). Not a shipped-code defect.

### hw-smoke.py against the stub (verbatim)

Stub doctor on PATH (passing report) + stub HTTP API
(chat-shaped canned responses, clean 404 on slot delete):

```
{"schema": "strixd.hw-smoke.v1", "install_ok": true, "smoke_ok": true, "unload_ok": true, "alias": "smoke", "evaluated_at": "2026-12-25T11:25:07.579921+00:00", "summary": {"total": 4, "pass": 4, "fail": 0, "skip": 0, "deferred": 0, "running": 0}, "rows": [{"name": "install", "status": "pass"}, {"name": "doctor", "status": "pass"}, {"name": "load-chat", "status": "pass"}, {"name": "unload", "status": "pass"}]}
HWSMOKE_EXIT=0
```

Escaped defect filed: #183 (check-gate-report.py rejects the
`strixd.hw-smoke.v1` schema despite hw-smoke's docstring —
`ERROR: gate report schema must be ... 'strixd.hw-smoke.v1'`).

### release-check.sh --local ritual (verbatim summary)

Second run with the correct runners URL
(`https://raw.githubusercontent.com/Heretek-AI/strixd-runners/main/runners.json`;
the first run's gate-4 FAIL was a guessed Pages URL returning
404 — my error, not a gate defect):

```
WARN  LOCAL rehearsal mode: publication-read-only (no tag, release, or upload will be created)
== 1. Rust: fmt, clippy, test, cargo-deny
PASS  cargo fmt --all -- --check
PASS  cargo clippy --workspace --all-targets -- -D warnings
PASS  cargo test --workspace
PASS  cargo deny check
== 2. Python: scripts/tests + schema floor (strixd-store schema_version)
PASS  python3 -m unittest discover -s scripts/tests
PASS  schema floor matches strixd-store schema_version() (crates/strixd-store/src/lib.rs)
== 3. WebUI: bun lint, test, build, fallow (deps assumed present)
PASS  web: bun run lint
PASS  web: bun test
PASS  web: bun run build
PASS  web: fallow dead-code --no-cache
== 4. Runner-pin readiness (STRIXD_RUNNERS_URL)
PASS  configured STRIXD_RUNNERS_URL is reachable
== 5. Package contents: nfpm .deb contains /usr/bin/strixd + systemd system unit
PASS  nfpm .deb contains /usr/bin/strixd and /usr/lib/systemd/system/strixd.service (no user unit)
== 6. Gate report freshness/coherence (--gate-report)
SKIP  no --gate-report <path> supplied; gate-report gate not run (SKIP, not pass). Pass --gate-report to check a fresh coherent report.
PASS  release-check --local: every executed gate passed
LOCAL REHEARSAL ONLY — not a release authorization
```
(EXIT=0.)

### Signing path (S-16) mechanics + policy dry-run

- Channel manifest generated by `scripts/release-manifest.py`
  for `v0.2.0` (stable, `min_schema_version: 9`,
  `upgrade_from: v0.1.1`, digests cross-checked against the
  staged SHA256SUMS above).
- Local cosign 3.1.7 (SHA-256 pinned as in release.yml):
  throwaway local keypair sign-blob + verify-blob →
  `Verified OK`. Production keyless signing is bound to the
  GitHub OIDC identity `.../release.yml@refs/heads/main` and
  happens only in the main-branch dispatch `sign-channel`
  job — it cannot be replicated from a lab host, by design.
- Immutable-release `stable.json` append limitation stands as
  documented in S-16: the signed pair is appended to the
  already-published release; collision preflight tolerates
  exactly this release's channel pair (see release.yml).
- Policy dry-run dispatch (run 51777975905, `dry_run=true`,
  tag `v0.2.0`): completed/success — `"channel": "stable"`,
  `"pointer": "stable"`, `"github_latest": true`,
  `"current_stable": "0.1.1"`, `Dry run for v0.2.0: policy
  evaluated above; no build, upload, or publish steps will run.`

Exit criteria for W2-12 are met from the lab side: artifacts
stage cleanly, signing mechanics verify, policy accepts the
tag, the full local ritual is green, and the one packaging
defect found is fixed. Hardware validation remains NOT
performed; W2-14 stays blocked.

## W2-12 (#168) — 0.2.0/0.2.1 signed release evidence (verbatim)

**Hardware validation was NOT performed** (no gfx1151 host;
CI-lab evidence only). All `channels.verified` remain `null`.

### Signing-flow defects found during execution (both fixed)

1. **Immutable-release append (422)**: the v0.1.1 and v0.2.0
   main-dispatch signing runs failed at
   `HTTP 422: Cannot upload assets to an immutable release` —
   the S-16 append design cannot work with repository
   immutable releases enabled, and `packaging/channel/` never
   landed. Owner decision 2026-12-25: keep immutability.
2. **Ruleset push rejection (GH013)**: the #186 commit-only
   fallback (bot commit to `packaging/channel/`) was rejected
   by the `keep summer safe` ruleset (PR required, no bypass
   actors). The GitHub Actions Integration bypass actor is
   rejected on GitHub Free (422) and org rulesets require an
   upgrade (403). Owner decision 2026-12-25: sign-before-publish
   (#187): probe modes fresh/reused/append/blocked; dispatch-first
   signing from build artifacts; pair rides the single immutable
   create; publishing is dispatch-only (tag-push builds only —
   a dynamic step-output checkout ref was CodeQL-tainted, so
   refs stayed static `inputs.tag` and the tag is pushed first).

### v0.2.0 (unsigned, superseded) and v0.2.1 (signed, latest)

```
v0.2.1 assets (published 2026-12-25T12:27:08Z, pre=false):
  SHA256SUMS.txt        sha256:e3f60d7eb0237f305e4b16e10dea6b56dc9b5a0adfaeac87cda8f80385c8f991
  stable.json           sha256:37533ba2de9ba311ed090ae585da829b01ac48f66105c176de7fe70326ffb658
  stable.json.bundle    sha256:4f77ef40520a147d22495ff75ec9447722fb9fc2e85e51de83b4a559e3563e1a
  strixd                sha256:dac7e676ad5791710ac0c204501e8ffcd9d33b15d47a4ba2c00b84305b3c4a96
  strixd_0.2.1-1.x86_64.rpm  sha256:6e7a6a6ce0ef0c7cda8a1a7e4e38545c1bf50cfc9b6f7282d735abb5c5961bc4
  strixd_0.2.1_amd64.deb     sha256:15d793126d7a2f7bcf30c1bc63f555e098b96c61088eff97882b99e8ea09ccb3
$ sha256sum -c SHA256SUMS.txt   -> strixd: OK / .deb: OK / .rpm: OK
$ cosign verify-blob --bundle stable.json.bundle \
    --certificate-identity 'https://github.com/Heretek-AI/strixd/.github/workflows/release.yml@refs/heads/main' \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com stable.json
Verified OK
$ ./strixd --version  ->  strixd 0.2.1
latest (releases/latest) -> v0.2.1
```

Runs: tag-push `51784062039` success (policy+build; publish
skipped by design) → dispatch `51784090302` success (policy,
build, sign-channel, publish, verify-published). Known cosmetic
quirk: `stable.json.upgrade_from` is `null` (creation-order
derivation ran before the release existed); identity/digest
fields verified correct above. v0.2.0 remains immutable and
unsigned; its notes say so and point at v0.2.1. S-16 limitation
carried explicitly: pairs exist only at creation; re-dispatch
of an immutable unsigned release now fails loudly in
sign-channel with dispatch-first guidance.

### Runners Pages mirror (strixd-runners#69)

First dispatch rebuilt all targets, producing same-version
packages whose bytes differ from the pinned `runners.json`
digests — Pages parity correctly refused (run 51785008046).
The scheduled run then landed new digests via app PRs
(#70/#72: rocm `10.4.0a20261225`, project-maya `1.2.40`,
crucible `0.58.0`), and a `refresh_pages` dispatch
(51802988508, success) seeded the published pairs and staged
core v0.2.1. Live verification:

```
APT Packages (nightly): strixd 0.2.1; strixd-rocm-nightly-gfx1151
  10.4.0a20261225; crucible 0.58.0; gufo 0.45.0; libosmos 0.37.1;
  llama-cpp 1.2.0 (x2 configs); project-maya 1.2.40
gpg InRelease (clearsigned) : GOODSIG + VALIDSIG 7F50FDB0...0332B16
gpg Release.gpg over Release: GOODSIG + VALIDSIG (same key)
gpg repomd.xml.asc          : GOODSIG + VALIDSIG (same key)
key fingerprint: 7F50FDB068975D3AE939DD353A519E42A0332B16
```

Debian 13 container proof (`install.sh`): dry-run → real
install from the signed repo (`strixd_0.2.1_amd64.deb`),
`strixd 0.2.1`, `dpkg -l` shows `ii strixd 0.2.1 amd64`,
`apt-get check` OK. Watchdog dispatch (51804277015):
`"state": "healthy"`, success.

## W4-01 (#183) — hw-smoke schema accepted by check-gate-report

- `scripts/check-gate-report.py` gains a third accepted shape,
  `strixd.hw-smoke.v1` (schema 3 in the module docstring): the
  wrapper rows/summary rules apply unchanged, and the smoke
  booleans must agree with their rows (`install_ok`<->`install`,
  `smoke_ok`<->`load-chat`, `unload_ok`<->`unload`) when both
  are present; a boolean without its row, or a non-boolean
  value, fails. This makes hw-smoke's documented composition
  (`--require install --require doctor --require load-chat
  --require unload`) work as written.
- Regression tests (`HwSmokeShapeTests`, 6 cases): documented
  require command passes; boolean/row disagreement (both
  directions), missing row, non-boolean, and failed rows fail.
- Verified against the actual W2-11 rehearsal fixture:
  `check-gate-report.py hw-smoke-stub.json --require ...`
  → `gate report OK`, exit 0 (previously exit 1 on schema).

## W4-02 (#82) — passive tri-state NPU readiness in doctor (S-66 NPU half)

Owner decision U-1 = (a2) explicit-only NPU via Gufo, fixture-first
with a hard hardware gate. This slice is the sysfs readout only:
no load path, no supported claim.

- `NpuReadiness { accel_present, vpu_module_loaded,
  firmware_present, iommu_cmdline_hint, memlock_generous }` —
  each `Option<bool>`: `Some` only when the watched path was
  observable (`/dev/accel/accel*` naming, `/sys/module/amd-vpu`,
  firmware entry under `/sys/class/accel/*/device/firmware`,
  kernel cmdline hints, memlock from `/proc/self/limits` —
  soft limit, `unlimited` → `u64::MAX`; pure parser
  `parse_memlock_bytes` for fixtures). Unreadable inputs read
  `None` (unknown), never fabricated false/healthy. No driver
  calls; presence is never validity.
- Doctor gains `npu_readiness` (frozen id list updated in both
  the sysfs snapshot test and the gateway API test): always
  informational `Pass`/`ok`, Medium confidence, detail
  `NPU passive readout (presence only, not validated): accel=…;
  amd-vpu module=…; firmware=…; iommu cmdline=…; memlock=…`.
  An absent/unknown NPU never fails host readiness (explicit-only
  opt-in). `doctor()` probes the real limits file;
  `doctor_with_memlock` is the test seam.
- Live GPU-less evidence (dev host): `accel=no; amd-vpu
  module=no; firmware=unknown; iommu cmdline=no; memlock=yes`.
- Multi-GPU enumeration stays deferred per (a2); S-61 untouched.

## W4-03 (#82) — supports.accel floor + gufo-rocm-gfx1151-npu staging

- Core: `RunnerSupports.accel: Option<String>` (after
  `min_build`; serde-skipped when `None`, so legacy manifests
  serialize byte-identically). Validated as a non-empty
  whitespace-free token in `RunnerSupports::validate`.
  Advisory-only by construction: selection identity stays
  engine+configuration (`select_release` untouched); the floor
  declares what the runner requires, doctor reports what the
  host has, and neither validates the other (memo §1.6).
- Runners: publication gate accepts the `accel` key with the
  same token rule; admission script whitelists it and copies
  `supports` verbatim. The entry is staged via the established
  onboarding pattern (`scripts/onboarding-runners.json`,
  currently `[]`): runners.json cannot carry a null channel
  under the strict gate, so the nightly matrix builds it, the
  publish job admits + populates nightly in the same run —
  expected on the next nightly after merge. `verified` stays
  `null` (hardware gate as before).
- `gufo/build.sh` accepts `rocm-gfx1151-npu`: identical image
  and packages (same nfpm content); the configuration name only
  namespaces the output tree and OCI tag suffix. Nightly
  workflow base-wait and `--rocm-version` pinning widened to
  the new configuration string. Consistency checker derives
  accepted configurations from build.sh, so the staged entry
  validates immediately (`6 entries, all configurations
  buildable` + onboarding target in change matrix).

## W4-04 (#82) — gated accel passthrough; W4-05 — Gufo --npu verification

- Passthrough: `LaunchRequest.runner_configuration: Option<String>`
  (default `None`); container mode appends
  `--device=/dev/accel/accel0` iff it equals
  `NPU_RUNNER_CONFIGURATION` (`"rocm-gfx1151-npu"`). Native mode
  never mentions accel. Tests pin both directions incl. plain
  Gufo GPU and unknown/empty values. Originally staged as an
  explicit opt-in surface with no scheduler plumbing (a2 staging,
  W4-03 memo (iv): no scheduler device field); #234 now plumbs it
  from the additive `Tune.launch.runner_configuration` field through
  `scheduler::build_validated_launch` to production launches (see
  T02-04 note below).
- **Upstream verification (W4-05)**: cloned `gufo-org/gufo`
  (HEAD `5aaa2fc`, 2026-12-25; pinned release `v0.45.0` =
  `3b440f2`). Activation mechanism exists and is spelled
  `--npu` (boolean provider option; `--npu`, `--npu=true`,
  `--npu=false` all parse):
  - Declared per-model in `extension.json`:
    `qwen3-asr` (`serve asr`, `transcribe`),
    `qwen3-tts` (`serve tts`),
    `embeddinggemma-2` (`serve embedding`).
  - Read via `ext::FindOption<bool>(options.provider_options,
    "--npu")` in each provider.cpp (verified at v0.45.0:
    qwen3_asr:62, qwen3_tts:96, embedding_gemma2:441); absent
    ⇒ GPU path. Equivalent env vars exist only for design
    discovery (`GUFO_NPU_DESIGNS`) and profiling
    (`GUFO_NPU_PROFILE`) — not activation.
  - **No text-generation (`serve llm`) provider declares
    `--npu`**: our Gufo adapter serves `serve … llm`, and no
    shipped recipe/tune is an ASR/TTS/embedding model. An
    undeclared `--npu` token on `serve llm` would be rejected
    by provider-option validation rather than honored.
- Outcome: **no recipe tune shipped in W4-05** — there is
  nothing honest for it to attach to today. The verified
  spelling is recorded above for whenever an ASR/TTS/embedding
  recipe (or an upstream text-LLM NPU option) lands; that tune
  would carry `extra_args = ["--npu"]` behind the gated
  `rocm-gfx1151-npu` configuration + hardware validation.

## W4-06 (#194) — semantic table primitive (S-70 slice)

- `web/src/ui/Table.tsx`: typed `Table<T>` with `keyOf` row
  identity (routes key by alias, compare rows by label, usage
  rows by bucket start — no universal `id`), per-column `key`
  (Biome-safe, no index keys), separate `headerClassName` /
  `cellClassName` (body colors never leak into `<th>`), sr-only
  caption support, `framed={false}` for tables already inside a
  panel, and a `compact` density for the usage chart-data table.
- Migrated all five surfaces: Benchmarks past-benchmarks +
  side-by-side comparison, Routes list, API keys, UsagePanel
  throughput. No `<table>` remains in views.
- DOM tests (`Table.dom.test.tsx`, 4 cases): scoped headers,
  header/cell class separation, framed/unframed chrome, compact
  caption, empty-body rendering.
- **Pixel-identical**: all 18 screenshot baselines pass
  unchanged in the Playwright noble container (the primitive
  reproduces the hand-rolled classes exactly; compact last-
  column `pr-2` is the only theoretical delta and does not
  rasterize differently at the baselines' tolerance).
- S-70 remainder (docs showcase / code-split / Vite 7) stays
  trigger-gated in #86.

## MB-04 — reasoning/sampling contract, API fidelity, loop guard & preflight

- **Reasoning capability contract** (`crates/strixd-core/src/reasoning.rs`,
  adapted from MBufo `src/core/reasoning.hpp` at `235c2736` under MIT; see
  `THIRD_PARTY_NOTICES.md`): `ReasoningEffort`, `ThinkingSupport`,
  `ReasoningCapability`, `ReasoningFamily`, `capability_for_family`
  (Qwen/Flash-Next, Qwen4, DeepSeek, GPT-OSS, Inkling, Laguna, Llama,
  Glimmer, Gemma4, LFM3, Hy4-Flash, NemoChonk), and fail-fast
  `resolve_effective_reasoning` (default fill, explicit-off refusal on
  always-on families, off-means-lowest-effort, effort collapse, budget
  clamp/unsupported-budget absence). Dialect parsers cover Chat
  (`thinking`, `reasoning_effort`, `chat_template_kwargs`,
  canonical/legacy budgets), Responses (`reasoning.effort`), and Anthropic
  (`thinking.type`/`budget_tokens`/`display`, `output_config.effort`).
  `GET /v1/models` now emits additive `reasoning` + models.dev-shaped
  `reasoning_options` and `sampling_defaults` metadata; unmapped families
  stay `support: "unknown"` (pass-through).
- **Sampling presets** (`crates/strixd-core/src/sampling.rs`, adapted from
  MBufo `text_sampling_defaults.hpp`): presence-aware `SamplingOverrides`
  (explicit zero wins), thinking-aware Qwen presets and per-family presets,
  deterministic filter order (penalties → temperature → top-k → top-p →
  min-p), resolved defaults metadata, and opt-in `STRIXD_SAMPLING_PRESETS=1`
  injection on `/v1/chat/completions` (default path remains byte-exact
  pass-through). See `docs/AGENT_CLIENTS.md`.
- **Anthropic/Responses fidelity** (`crates/strixd-gateway/src/anthropic.rs`,
  `responses.rs`): translated `/v1/messages` now preserves `thinking`
  (`enable_thinking`), `budget_tokens` (`reasoning_budget_tokens`),
  `output_config.effort` (`reasoning_effort`), `top_k`, validated
  `stop_sequences` (≤64), and maps `stop_sequence` stop reasons; mapped
  families fail fast with the Anthropic envelope and echo
  `X-Strixd-Reasoning-Applied`. `/v1/responses` streams are normalized to
  typed `event:` frames with monotonic `sequence_number` (valid frames stay
  byte-exact). New `POST /v1/messages/count_tokens` is zero-side-effect
  (no load/LRU/admission/usage; 501 when unsupported/unloaded) and has a
  matching `Inference` route-class row.
- **Repeated-history loop guard** (`crates/strixd-gateway/src/loop_guard.rs`,
  adapted from MBufo `CollapseConsecutiveRepeatedHistory`): opt-in
  `STRIXD_LOOP_GUARD=1` wash of consecutive repeated tool-call/result units
  (period-1 and A-B-A-B cycles, signature ignores ids/argument order/
  `description`/trailing whitespace; system/developer/image units never
  collapsed; end-of-history keeps first+last). Default pass-through bytes
  are never parsed or mutated.
- **Preflight + error taxonomy** (`crates/strixd-gateway/src/preflight.rs`,
  `crates/strixd-core/src/validation.rs`): opt-in `STRIXD_PREFLIGHT=1`
  shared request validator (token-field spelling, stop limits, sampling
  ranges incl. neutral `mirostat=0`/`typical_p=1`, `response_format`/
  Responses `text.format` envelope + bounded schema keyword/depth/size
  checks, reasoning resolution, embeddings/rerank request shapes) and
  stable `ErrorCode` table (status/Retry-After/Anthropic type). No C++
  constraint engine copied; engine constrained decoding stays
  capability-gated. Pooling/rerank scoring helpers live in
  `crates/strixd-core/src/pooling.rs` (GGUF pooling mapping 1/2/3,
  shape-safe pooling, L2 norm refusal, sigmoid/yes-no/sequence head NaN on
  degenerate input, stable descending rank ties); gateway response
  validation remains a noted follow-up.


## MB-08 — Strix Halo UMA host guard, session accounting, cache contracts & NPU playbook

Sources: MBufo audit findings F-M3-03/04/05/06/08/14 and F-M4-11, pinned
commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (MIT; attribution in
`THIRD_PARTY_NOTICES.md` and `licenses/MBufo-MIT.txt`).

Implemented:

- **Host guard**: `strixd-sysfs::guard` parses `/proc/meminfo` guards
  (`MemFree - CmaFree`, `MemAvailable - CmaFree`) and `/proc/buddyinfo`
  order >= 9 free blocks; `HostMemory` carries the new optional counters (serde
  defaulted, additive). `host_memory_guard` doctor check (Pass/Warn, never
  Fail; frozen id list updated in sysfs + gateway API tests) includes the
  gfx1151 remap TLB hazard note. `strixd-core::host_guard` holds pure policy
  math (default 4 GiB reserve, 512 MiB buddy margin, configurable via
  `[host_guard]` in `config.toml`; `SETTINGS_FIELDS` rows added).
  `SlotScheduler::with_host_guard`/`with_host_guard_probe`/`with_host_guard_policy`
  read live `/proc/meminfo`+`/proc/buddyinfo` on every admission/fit/status
  evaluation (static snapshot fallback for tests/boot warning), refuse admission
  with `RuntimeError::HostMemoryGuard` before any adapter build/eviction and
  make `assess_recipe` return `Exceeds` with the guard reason. Unknown counters
  never refuse; boot logs a warning when the host starts below floor.
- **Session accounting**: `strixd-core::accounting::{fit_sessions, SessionFit,
  StateLedger, PromisedVsMapped}` implements MBufo `FitSessions` including the
  zero-session/zero-session_bytes edges, clamping, refusal rules and
  saturating promised-vs-mapped arithmetic. `FitAssessment` exposes additive
  `demand_bytes`; `GET /api/v1/recipes/{id}/fit?sessions=N` adds `session_fit`
  (shared cap/full sessions). `GET /api/v1/memory` adds additive
  `outstanding_promised_bytes` and `host_guard`; existing PB-02 fields remain.
- **Cache contracts**: `strixd-core::cache_contracts` defines component
  descriptor/position/capability types, `PromptCacheCapabilities` validated in
  `RunnerSupports.prompt_cache` (modes non-empty/unique, disk requires
  `identity_scoped`, component geometry), retention action/reason/event schema
  with 128-record limit and content-free events, and reference manifest
  validation/encoding/decoding with `CRC-64/ECMA-182`, SHA-256 trailer,
  size/reference bounds and `publish_cache_manifest` (exclusive temp write,
  fsync, no-replace atomic hard link, dir fsync). Docs cover retention order,
  disk publish/crash/quarantine invariants and live gufo 0.45 flags. No full
  disk cache engine was built.
- **Docs / contracts**: `docs/strix-halo-memory-guard.md`,
  `docs/cache-contracts.md`, `docs/lossless-speculation.md`,
  `docs/npu-heterogeneous-playbook.md`, `docs/README.md`; web contracts/types
  updated additively (`web/CONTRACTS.md`, `web/src/api.ts`).

Live checks on LXC 156:

- `/opt/strixd/runners/gufo/bin/gufo` (gufo version 0.45.0) help check
  (`gufo serve llm --help`): confirmed `--cache-ram-bytes`,
  `--cache-ram-reserve-bytes` (default 4294967296), `--cache-disk DIR`,
  `--cache-disk-bytes`, `--cache-disk-staging-bytes` (Flash-Next default 0 =
  8 MiB), `--cache-disk-max-age`, `--cache-events` (`GET /cache` listing and
  `GET /cache/events` stream), and `--speculative <MODE>`.
- `cargo run -p strixd-cli -- doctor --json` live: `host_memory_guard` warned
  with High confidence because measured order-9 free blocks were 467664896
  bytes (< 536870912 margin) while `MemFree-CmaFree` was 33057370112 bytes;
  evidence included the gfx1151 remap TLB hazard note. Earlier snapshots on
  the same dynamic host showed 390 MiB and 532 MiB of order-9 blocks, so the
  reading is calibration only.
- `gufo` is not on the default `PATH` in LXC 156; the pinned runner binary
  `/opt/strixd/runners/gufo/bin/gufo` (v0.45.0) was inspected directly.

Verification commands (LXC 156):

- `cargo fmt --all -- --check` — passed.
- `cargo clippy --workspace --all-targets -- -D warnings` — passed.
- `cargo test --workspace -- --skip writer_readonly_dir_failure_leaves_original_byte_identical --skip occupied_first_slot_port_is_skipped_by_allocator`
  — all suites passed (29 api, 136 core passed / 1 root-only filtered, 89 gateway, 138 runtime, 52 sysfs plus
  store/cli suites). Two skipped at invocation: (1)
  `writer_readonly_dir_failure_leaves_original_byte_identical` is a
  pre-existing root-only failure in this LXC (root bypasses chmod 0o500);
  (2) `occupied_first_slot_port_is_skipped_by_allocator` transiently failed
  because sibling agent processes were listening on 127.0.0.1:19000 (`osmos-api`)
  / 19001–19002 (`gufo`), so its fixture could not bind port 19000.
- `cd web && bun test` — 200 pass, 0 fail; `bunx --bun @biomejs/biome check src/api.ts CONTRACTS.md`
  — clean; `bun run build` — `tsc --noEmit` + vite build passed.
- `python3 scripts/check-drift.py --ci` — PASS glossary/engines/adr-refs/recipe-schema/lineup-schema.

## MB-03 (#214) — recipe components, scoped Tier Store, KV budget

- **Live gufo v0.45.0 verification (LXC 156, `/opt/strixd/runners/gufo/bin/gufo`):**
  - `gufo serve llm --help` exposes `--mmproj <PATH>`,
    `--speculative <MODE>` (`dspark`, `dflash2`, `mtp`, `off`),
    `--dflash-model <PATH>`, `--dspark-model <PATH>`,
    `--mtp-model <PATH>`, and `--lora <PATH>`.
  - `gufo serve llm --kv-quant q8 --help` -> `error: unexpected argument
    '--kv-quant' found`; `gufo serve llm --dflash2 --help` -> `error:
    unexpected argument '--dflash2' found`. Adapters therefore emit
    `--speculative <mode>` (+ mode-specific draft path) only where
    verified and fail closed for `kv_cache_quant` until a runner proves
    `--kv-quant` support.
  - libosmos v0.38.0 `osmos-serve --help` exposes `--drafter`, `--overlay`,
    `--kv-q8`, `--kv-q4` on the internal serve binary; the `osmos-api`
    adapter keeps its verified `--config` pack shape and rejects unverified
    component/quant flags rather than guessing.
- **Typed Tune controls:** additive `speculation_mode` (`off|auto|dspark|
  dflash2|mtp`) and `kv_cache_quant` (`f16|q8|k8v4|k4v8|q4`) fields on
  `Tune`; legacy `speculation: bool` still parses (`true` -> `auto`) and
  absent fields serialize away so existing seed stamps are unchanged.
  Named modes require `Recipe.drafter`, `vision = true` requires
  `Recipe.vision`, and named modes are gated by
  `RunnerSupports.draft_kinds`. `kv_cache_quant` is currently gated off
  on all five engines (gufo 0.45 rejects `--kv-quant`; MBufo-only until a
  verified runner lands), with explicit errors rather than silent drops.
- **Component launch wiring:** `LaunchRequest` carries resolved
  `drafter_path`/`vision_path`/`overlays`; gufo maps to `--mmproj`,
  `--speculative <mode>` + `--dflash-model`/`--dspark-model`/
  `--mtp-model`, and `--lora`; llama.cpp maps to `--mmproj`,
  `--model-draft`, `--lora`. Native host paths and container
  `/models`/`/nvme` mappings are covered by adapter and scheduler tests.
  Unsupported engines fail closed when components are requested.
- **Per-recipe artifact subdirs:** `TierStoreManager` now resolves
  downloads/launches/components under
  `<tier>/<sanitized-recipe-id>/<basename>` (sanitization is injective
  percent-escaping, e.g. `gufo/qwen4-35b-a3b` ->
  `gufo%2Fqwen4-35b-a3b`), with symlink/traversal containment; legacy
  flat paths remain readable for launch fallback, and
  `migrate_legacy_artifact` atomically renames flat files into scoped
  dirs (Moved/AlreadyScoped/Missing/Conflict). The gateway download API
  uses the scoped path when `recipe_id` is supplied.
- **KV/context budget:** `RecipeMemory` gains optional
  `kv_mib_per_1k_tokens`; `assess_context_envelope` now honors
  `context_assumption` by subtracting the assumption's KV cost from the
  estimated footprint before computing affordable context, uses the
  recipe rate when present, and reports `context_assumption` +
  `kv_mib_per_1k_tokens` on `/api/v1/recipes/{id}/fit`. All 22 recipes
  in `strixd-recipes` declare `context_assumption` equal to their
  derived Tune's `context_length` (kept `source = "estimated"`), and the
  stale `--dflash2`/bare `--speculative` tune flags were removed;
  `gufo-qwen4-35b-a3b-dflash2` now uses `speculation_mode = "dflash2"`.
- **Attribution:** KV-rate reference math (Flash-Next 256K table:
  f16 6.44 GB / q8 3.42 GB / k8v4 2.62 GB / q4 1.81 GB => ~24–26 /
  13–14 / 10–11 / 7 MiB per 1K tokens) is derived from MBufo
  `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` (MIT, Copyright (c) 2026
  gufo contributors); no MBufo source code was copied and the figures are
  labelled a Flash-Next-specific estimate, not a universal constant.

## MB-10 — CI/docs/benchmark/process refinements (issue #220)

- Inventory first: existing `scripts/` already own release policy/tag
  grammar (`release-policy.py`), release manifest, local rehearsal
  (`release-check.sh`), gate-report checking, hardware smoke, bench
  planner/regression (`bench-suite.py`), cross-repo drift
  (`check-drift.py`), and 9 fleet skills. New guards therefore target
  only missing contracts rather than duplicating those checks.
- Added stdlib scripts + `scripts/tests/` fixtures/tests, with MIT
  attribution in `THIRD_PARTY_NOTICES.md` and file headers:
  - `scripts/bench-report.py` + `docs/benchmarks/bench.json` +
    `docs/BENCHMARKS.md`: artifact-backed Markdown table renderer with
    `render --check` drift gate, TODO/N/A semantics, and deterministic
    output. No measured numbers are committed; rows stay `TODO`.
  - `scripts/prof.py` + `scripts/isa_mix.py`: stage-rollup/idle-gap
    trace profiler (`strixd.trace-profile.v1` JSON, pass splitting) and
    AMDGPU ISA instruction-mix classifier, adapted from MBufo
    `tools/prof/` (stage map verified at MBufo `prof.py:44`).
  - `scripts/ratchet-audit.py` + `scripts/ratchet-policy.json`:
    read-only caps with expiring exemptions for oversized Rust modules,
    unique `STRIXD_*` env names, and non-test process spawn sites;
    documented in `docs/REFACTOR-LAYERING.md`.
  - `scripts/check-docs.py`, `scripts/check-notices.py`,
    `scripts/check-pr-title.py`: offline docs link/anchor/JSON/required
    docs+skills guard, third-party notice/cargo-deny-policy guard, and
    Conventional Commit PR-title classifier (release tags remain owned
    by `release-policy.py`). Dependency licenses/advisories/bans/sources
    remain owned by `cargo deny check` (`deny.toml`), not duplicated.
  - `scripts/golden-parity.py` + example fixture and
    `docs/GOLDEN-FIXTURES.md`: reviewed-reason differential parity
    validator (owner/rationale/optional expiry, stale reasons fail).
  - `scripts/tool-ladder.py`: portable context-length tool-call ladder
    scaffold with importable runner and local HTTP/fake tests; no live
    model claims in unit tests.
  - `scripts/test-impact.py` + `scripts/tests/impact.json`: advisory
    path->behavior->suite planner with `pr`/`full` tiers as the #91
    delta. Issue #91 is trigger-gated (PR median > 8 min or > 2000
    tests), so no new CI workflow job is wired yet; documented in
    `docs/TESTING.md`/`docs/STATUS.md`.
- Living docs/skills: `docs/STATUS.md`, `docs/TESTING.md`,
  `docs/REFACTOR-LAYERING.md`, `docs/BENCHMARKS.md`,
  `docs/benchmarks/README.md`, `docs/PROFILING.md`,
  `docs/GOLDEN-FIXTURES.md`, plus missing
  `.agents/skills/{benchmark-and-profile,verify-live}/SKILL.md`.
- CI (`ci.yml` release-policy job) runs `scripts/tests`, docs/notices/
  ratchet/benchmark drift guards, and PR-title validation via
  `PR_TITLE` env binding. Unit tests include synthetic parser fixtures
  and local HTTP fakes; no live route/GPU trace was executed or claimed.

## MB-01 (#213) — MBufo verification, conformance & serving-benchmark toolkit

- Added `scripts/strixd_verify/` (stdlib-only) with wrapper entry points
  `scripts/verify-live.py`, `scripts/verify-openai-wire.py`,
  `scripts/verify-conformance.py`, `scripts/serving-bench.py`,
  `scripts/bench-probes.py`, and `scripts/golden-loop.py`; guide in
  `docs/VERIFICATION.md`. Adapted from MBufo `235c2736` (MIT); attribution and
  license in `THIRD_PARTY_NOTICES.md`.
- `scripts/check-gate-report.py` now accepts the wrapper-shaped
  `strixd.live-gate.v1`, `strixd.openai-wire.v1`, and
  `strixd.conformance.v1` schemas alongside the existing release-gate report
  shapes, so live-gate reports can be pinned with `--require <suite>`.
- MBufo defects handled: MBufo's vision fallback called a missing
  `LiveClient.get_json` method (now implemented; unknown capability probes an
  image request instead of assuming text-only); MBufo-only server-log regexes
  were replaced with a Rust panic marker audit; the nonexistent
  `strixd diagnose --fingerprint --json` call was dropped in favor of
  `--fingerprint FILE` with a recorded zero-fingerprint fallback reason; the
  report schema is `strixd.serving-benchmark.v1` with `openai` default profile
  and S-37 `/api/v1/benchmarks` body mapping (`--benchmark-out`).
- Unit tests (`scripts/tests/test_verify_live.py`, `test_verify_openai_wire.py`,
  `test_verify_conformance.py`, `test_serving_bench.py`, `test_serving_probes.py`,
  `test_golden_loop.py`, `test_attribution.py`) run without GPU/model via
  FakeClient and loopback stub servers:
  `python3 -m unittest discover -s scripts/tests` -> 230 tests OK.
- Live LXC 156 verification (2026-12-27, installed strixd 0.2.1 at
  `127.0.0.1:8080`, route `nemochonk-nano-liberated-q1`):
  - `GET /healthz` -> `{"embedded_ui":true,"service":"strixd","status":"ok"}`;
    `GET /v1/models` returned three routes
    (`embeddinggemma-2`, `qwen3-reranker-0.6b`,
    `nemochonk-nano-liberated-q1`).
  - Management `GET /api/v1/slots` accepted the UI bearer token (the API key
    returned `insufficient_scope`); `GET /api/v1/memory` returned HTTP 404 on
    this running build (source HEAD has the route; handled as degraded
    evidence in the admin suite).
  - `verify-live.py --suites discovery,text` -> 8/9 passed;
    `stop_sequence` failed with upstream libosmos HTTP 400
    `"stop: stop strings are not built (the model's own end of turn ends it)"`.
    Tools streaming/round-trip, vision clean 4xx probe, admin slots passed;
    `tools_noop` and conformance `tool-choice` hit the same upstream
    `tool_choice: auto only` limitation; simple `cache` prefix_reuse saw
    cached3/cached4=0 while `tool_loop_cache` passed (cached 3623/7230).
    `verify-openai-wire.py` selected checks 6/7 passed (same stop limitation);
    conformance selected suites 7/8 passed (`/v1/responses` upstream 404 -> SKIP
    on libosmos).
  - `serving-bench.py` one-round openai-profile run produced a
    `strixd.serving-benchmark.v1` report and S-37 record body
    (`prefill_tok_s=710.70`, `decode_tok_s=93.79`, client TTFT 346.38ms after
    counting `reasoning_content` deltas as useful events, timings source).
    `bench-probes.py pp-ladder --sizes 32,64` smoke-completed against the live
    route (unique prompts; engine reported actual `prompt_tokens=92`,
    `prefill_tps` 406.0/398.8 for targets 32/64).
  - Fairness/PP-ladder/decode thresholds remain report-only defaults; live
    LXC 156 calibration with a production model is still pending.

## #252 — 7-modality gateway surface and `strixd.decision.v1`

- Extended `RecipeTask` and `ToolCapability` to all seven canonical wire
  names (`llm`, `embedding`, `rerank`, `tts`, `asr`, `decision`, `image`),
  regenerated `crates/strixd-core/schemas/recipe.schema.json` (and pinned
  its SHA-256 in `scripts/check-drift.py`), and updated tool-defaults/MCP
  capability listing. gufo's `serve <modality>` subcommands align exactly
  with these strings (`gufo serve tts|asr|image|decision` verified from the
  installed binary's help strings); non-gufo per-task launch validation
  remains #283.
- Added first-class `Inference` routes for TTS (`/v1/audio/speech`), ASR
  (`/v1/audio/transcriptions`, `/v1/audio/translations`), image
  generation/edits (`/v1/images/generations`, `/v1/images/edits`), and
  Decision (`/v1/systemone`, `/v1/classify`). Multipart ASR/image-edit
  requests are parsed by a new bounded boundary parser that extracts
  `model`/`stream` form fields while forwarding the original bytes and
  `Content-Type`/`Accept` untouched; oversized bodies return structured
  `413 request_too_large`.
- Documented and enforced `strixd.decision.v1`
  (`docs/DECISION_CONTRACT.md`,
  `crates/strixd-core/schemas/decision.schema.json`): request contract
  always validated; upstream `2xx` JSON responses validated against the
  default result shapes or declared `output_schema` /
  `response_format.json_schema` bounded keyword subset, returning
  structured `502 invalid_decision_response` on violation.
- Usage ledger migration `0011_usage_events_modalities.sql` widens the
  endpoint CHECK with `audio-speech`, `audio-transcriptions`,
  `audio-translations`, `images-generations`, `images-edits`, `systemone`,
  and `classify` (schema version 11 at that migration; 12 after #281 migration 0012; `SCHEMA_FLOOR` updated). `/api/v1/connect`
  adds the seven endpoint fields (`audio_speech`, `audio_transcriptions`,
  `audio_translations`, `images_generations`, `images_edits`, `systemone`,
  `classify`) and per-modality snippets.
- Cross-repo seam for strixd-recipes: mirror the regenerated
  `schemas/recipe.schema.json` and update
  `scripts/validate-recipes.py` `VALID_TASKS` to include `tts`, `asr`,
  `decision`, `image`.

## T02-01 (#233) — live-adjusted eviction and deferred-victim restore

- `SlotScheduler::live_adjusted_capacity` is the single S-32 live
  reconciliation helper used by `admission_snapshot_excluding`,
  `evict_until_fits_excluding` and `try_restore_deferred_victims`.
  Admission records `AdmissionEvaluation.unattributed_bytes` (live
  usage above slot estimates); eviction computes its stop condition as
  current slot estimates plus that fixed unattributed pressure against
  the live-capped allocatable ceiling, matching the planned victim
  prefix instead of skipping victims under live pressure.
- Deferred victim restore compares live-adjusted used + need against
  the live-capped ceiling with the baseline unattributed pressure held
  fixed across sequential spawns, so live pressure cannot be
  overcommitted.
- Regression tests: `live_pressure_admission_evicts_planned_victim`
  (T02-01 probe), `live_total_ceiling_evicts_planned_victim`, and
  `deferred_victim_restore_respects_live_pressure` in
  `strixd-runtime::scheduler` tests.

## T02-04 (#234) — Tune-selected runner configuration reaches launches

- `TuneLaunch.runner_configuration: Option<String>` is additive
  (`skip_serializing_if` omitted when unset, so existing tunes and seed
  stamps are byte-unchanged), validated non-empty and whitespace-free
  in `Tune::validate`; JSON/TOML round-trip covered by core tests.
  `scheduler::build_validated_launch` forwards it to
  `LaunchRequest.runner_configuration` (shared by new loads and
  rollback/victim respawn), so container launches under a Tune with
  exact `rocm-gfx1151-npu` pass `--device=/dev/accel/accel0`; any other
  value or `None` does not.
- Selection surface: the Tune field is the operator opt-in for the
  Runner configuration identity; `RunnerRegistryClient::select_release`
  remains catalog/registry-only (container_image stays config-owned)
  and is not on the launch path. Native Gufo launches receive no
  invented flag/env: upstream v0.45.0 has no verified text-LLM NPU
  activation (`--npu` is declared only for ASR/TTS/embedding).
- Sibling seam (strixd-recipes, not edited): add optional
  `launch.runner_configuration` (`type: string`, `minLength: 1`,
  `pattern: "^\\S+$"`) to `schemas/tune.schema.json` inside the
  `additionalProperties: false` launch object, and add it to
  `TUNE_LAUNCH_KEYS` + validation in `scripts/validate-recipes.py`.

## T03-27/T03-28 (#248, #249) — downloader resume identity and SSRF hardening

- **Resume fail-closed (#248).** A `.part` prefix is reused only when
  the sidecar URL matches AND the sidecar carries a strong validator
  (`ETag` — weak `W/` tags skipped — or `Last-Modified`, sent as
  `If-Range`) or the caller supplied `expected_sha256` (which gates
  finalization). URL-only identity without either is truncated and the
  download restarts from byte zero instead of appending a stale prefix.
  `resumable_prefix_len` mirrors the same rule so gateway disk preflight
  subtracts only genuinely resumable bytes. A `206` whose response
  validator disagrees with the stored identity discards the prefix and
  restarts once; a `206` omitting validators keeps the stored ones. A
  SHA-256 mismatch on a resumed prefix deletes the rejected `.part` and
  retries once from byte zero (remaining mismatches fail cleanly as
  `Sha256Mismatch`, `.part` removed). P1 disk preflight and per-chunk
  progress/store accounting are unchanged.
- **SSRF hardening (#249).** Production downloads are public-`https`
  only: `validate_download_url` rejects loopback, private, shared/CGNAT,
  link-local/metadata, documentation/benchmarking, multicast, reserved,
  and unspecified IPv4/IPv6 hosts (including IPv4-mapped and
  link-local IPv6) plus `localhost` names. Production clients install
  a `PublicOnlyResolver` that fails closed when DNS returns any
  non-public address, and `redirect_policy()` validates every hop with
  the same host/scheme rules and blocks `https`→`http` downgrades.
  `RunnerRegistryClient::new`/`with_default_client` share the resolver
  and redirect policy; `fetch_manifest` uses the production validator
  (loopback only via the documented test-only `with_client_unchecked`
  seam). Loopback mock tests use explicit
  `Downloader::with_allow_loopback_for_tests` /
  `with_space_probe_for_tests` constructors; the gateway download route
  validates `source` with the resolved downloader before inserting a
  row and returns `400 source` without contacting the target, and
  `GatewayState::with_downloader` is the injection seam used by API
  tests instead of weakening the production default. The
  `GET /api/v1/runners` route uses the shared strict registry client
  in production with `GatewayState::with_runner_registry_client` as its
  explicit loopback-mock test seam.
- **Tests.** `url_only_sidecar_without_sha_restarts_instead_of_concatenating`,
  `validator_resume_sends_if_range_and_reuses_prefix`,
  `validator_mismatch_on_changed_content_restarts_from_zero`,
  `resumed_prefix_sha_mismatch_restarts_from_zero_and_succeeds`,
  `resumed_prefix_wrong_sha_fails_cleanly_after_one_restart`,
  `production_url_validation_rejects_non_public_hosts`,
  `production_default_client_rejects_loopback_download`,
  `redirect_policy_blocks_private_and_downgrade_targets`,
  `redirect_to_loopback_target_is_not_followed_by_strict_policy`,
  `redirect_to_private_or_metadata_targets_is_stopped`,
  `public_only_resolver_rejects_non_public_dns_answers`,
  `resumable_prefix_len_requires_matching_meta_identity`, registry
  `fetch_manifest_rejects_loopback_under_production_policy`, and gateway
  `download_create_rejects_non_public_sources_without_requesting_them` /
  injected-downloader loopback completion.

## P2 #255 — prune out-of-scope Chat and Prompt Library CMS

- Removed WebUI views, routes, nav entries, copy, client bindings, and
  tests for the persistent Chat app (`ChatView.tsx`, `chatStream.ts`,
  `chat.e2e.ts`, `chat-races.e2e.ts`, `ChatView.test.ts`), the Prompt
  Library CMS (`PromptsView.tsx`, `PromptsView.test.ts`), and their
  visual baselines. `PHONE_PRIMARY` is now Dashboard / Models /
  Playground / Logs; the lean built-in 7-modality Endpoint Playground
  remains the inference surface. `downloadText` moved to
  `lib/download.ts`; `CompletionMessage`/`completionContentFromJson`
  moved into `api.ts` (`streamChatCompletion` stays for the Playground
  LLM panel and Benchmarks).
- Removed the management API routes, handlers, audit helpers, authz
  entries, and tests for `/api/v1/chats`, `/api/v1/chats/{id}`,
  `/api/v1/chats/{id}/messages`, `/api/v1/prompts`, and
  `/api/v1/prompts/{id}`. Requests now fall through to the gateway's
  structured JSON `404` (`error.code = "not_found"`), pinned by
  `removed_chat_and_prompt_endpoints_return_structured_not_found`.
- Store: new migration `0013_drop_chat_prompt_cms.sql` drops
  `prompts`, `chat_messages`, and `chats` (and
  `idx_chat_messages_chat_id`) after the earlier migrations created
  them; `schema_version()` and `scripts/release-policy.py`
  `SCHEMA_FLOOR` bumped 12 -> 13. Removed the chat/message/prompt
  record structs, CRUD methods, and tests; added
  `migration_0013_drops_chat_prompt_cms_tables_and_preserves_other_rows`
  proving a seeded schema-12 DB upgrades cleanly while unrelated rows
  survive.
- Docs/contracts updated: `README.md` database-contents caution,
  `docs/STATUS.md` WebUI row, `web/CONTRACTS.md` route inventory
  (removed rows + pruned-route 404 note), and `web/src/api/shapes.json`
  (removed `ChatRecord`/`ChatMessageRecord`/`PromptRecord`). The 8
  remaining view screenshot baselines (16 PNGs) were regenerated in
  the Playwright 1.66.1 noble container.


## T02-08 (#236) — `sclk_mhz` parser accepts kernel `Mhz` casing

- `strixd_sysfs::parse_active_sclk_mhz` now strips an ASCII
  case-insensitive `MHz` suffix (`MHz`/`Mhz`/`mhz`, etc.) via
  `strip_mhz_suffix`, so the kernel's gfx1151 `pp_dpm_sclk` lines
  (`2: 2900Mhz *`) yield the active clock instead of `None`.
  Regression test `parses_active_sclk_suffix_case_insensitively` in
  `crates/strixd-sysfs/src/lib.rs` fails before the change and passes
  after; live isolated telemetry stream verified under the GPU lock.

## T02-09 (#237) — doctor CLI/API parity

- New shared `strixd_gateway::doctor::assemble_doctor_report`
  composes sysfs checks + optional config-error + store schema
  (`schema_version`) + context envelope + managed-path permissions;
  both `run_doctor` and `GET /api/v1/doctor` call it.
  `GatewayState::with_doctor_paths(DoctorPaths)` gained injectable
  `audit_root`, `passwd`, `dynamic_uid_dir`, and `data_db_path`
  fixtures (keeping `SysfsRoots`'s public shape unchanged).
  The false parity claim in S-18 above is corrected. Parity test
  `crates/strixd-cli/tests/doctor_parity.rs` compares CLI JSON with
  an isolated loopback serve (`schema_version`, `context_envelope`,
  `permissions` now present in the API).

## T02-10 (#238) — slot log SSE survives ring wrap

- `LogRing` in `strixd-runtime` retains a monotonic `next_seq`
  sequence counter alongside the bounded 500-line ring;
  `SlotLogSnapshot { lines, next_seq }` flows through
  `SlotSupervisor::log_snapshot`, `SlotControl::Logs`,
  `SlotScheduler::log_snapshot_for`, and the gateway
  `SlotBackend::slot_log_snapshot`. `LogStreamState` tracks
  `next_seq` and `pull_log_lines` computes the new lines from the
  snapshot base/head, so appends after the ring wraps are emitted
  (redaction and `?format=json` snapshot mode unchanged).
  Regression test `log_stream_emits_new_lines_after_ring_wraps`
  (500 lines, trim L0 + append L500) fails before and passes after.

## T02-11 (#239) — Engine child lifecycle/orphan cleanup

- Native/container children are spawned with `.process_group(0)`
  and `.kill_on_drop(true)`; `SlotSupervisor::drop` synchronously
  kills the native process group (or removes the named container)
  and `send_signal` targets the process group. Pending starters get
  a cooperative `SlotLaunch::with_cancel` flag (`ManagedSlot`
  `startup_cancel`); gateway shutdown latches cancellation for all
  pending loads, drains settlement, and `shutdown_all` no longer
  silently detaches pending starters. Every child carries the
  `STRXD_SLOT_OWNER` identity marker; `Store::reconcile_stale_slots`
  returns pre-reconcile PIDs and
  `strixd_runtime::reconcile_orphan_slot_pids` verifies `/proc`
  identity (marker or engine/runtime cmdline) before killing,
  leaving unrelated PIDs untouched. `packaging/strixd.service` sets
  explicit `KillMode=control-group`. Tests: supervisor drop probe
  (`dropping_spawned_child_kills_it`), reconcile identity/spare test
  (`kills_verified_marked_orphan_and_spares_unrelated_pid`), pending
  shutdown cancellation (`shutdown_cancels_long_pending_load_and_kills_child`),
  and store pre-reconcile pid preservation.

## T05-02 (#261) — Engine child environment cleared

- `build_spawn_command` now calls `.env_clear()` and passes only
  PATH (runner bin dir prepended for native), LD_LIBRARY_PATH,
  HOME, temp dirs, XDG runtime dirs, ROCm/HSA/GPU allowlisted
  variables, and explicit `launch.command.env`; container runtime
  terminate/remove/kill commands use the same cleared minimal
  environment. Canary regression test
  `child_env_clears_daemon_secrets_and_preserves_path` spawns
  `/usr/bin/env` via `SlotSupervisor::start` in an isolated child
  test with `STRIXD_API_KEYS`/`STRIXD_UI_TOKEN`/`UNRELATED_HOST_SECRET`
  canaries, asserting secrets are absent, PATH is present, and the
  explicit launch env is preserved.

## T02-12 (#240) — per-engine container images + packaged rootless containers

- `StrixdConfig.container_images: BTreeMap<String,String>` supports
  `"<engine>"` and `"<engine>/<runner_configuration>"` keys with
  validation (known engine prefix, non-empty/no-whitespace image
  values) and `resolve_container_image` precedence
  config-specific → engine → global `container_image` fallback.
  `SchedulerWorker::begin_ensure` selects the image per recipe
  engine/Tune runner configuration and `SchedulerBackend` gained
  `set_container_images` (shared map installed by the CLI backend
  builder); config_store supports
  map leaves through settings changesets and the comment-preserving
  TOML writer. Tests: core parse/resolve/validation,
  gateway `per_engine_and_runner_configuration_images_reach_adapter`.
- Packaging: `packaging/sysusers.d/strixd.conf` defines the static
  `strixd` account packaged via nfpm; postinstall materializes it and
  adds subuid/subgid ranges (`100000-165535`) with usermod; the
  service unit uses static `User=/Group=strixd`, `RuntimeDirectory=strixd`,
  `HOME=/var/lib/strixd`, `XDG_RUNTIME_DIR=/run/strixd`,
  `KillMode=control-group`, and `NoNewPrivileges=no` (required for
  setuid newuidmap/newgidmap) while retaining `ProtectSystem=strict`,
  `ProtectHome=yes`, `PrivateTmp=yes`, and
  `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6`. README documents
  container mode support and the `[container_images]` table; unit
  invariants pinned by Rust test
  `packaged_unit_supports_rootless_containers_and_kills_group`.
  Lightweight live smoke under the GPU lock (`docker run --rm ...
  ubuntu:24.04` with `--network=host --device=/dev/kfd
  --device=/dev/dri` from cached image) passed against the host's
  Docker 29.10.2 daemon; rootless podman/systemd unit execution itself
  is not live-tested on this host (no podman/uidmap installed).
