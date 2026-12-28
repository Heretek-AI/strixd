# strixd

Linux-native Rust AI inference control plane, OpenAI/Anthropic `/v1/*` 7-modality gateway (LLM, Embedding, Rerank, TTS, ASR, Decision, Image), and embedded TypeScript WebUI for AMD Strix Halo (`gfx1151`).

## Client guidance

AI coding agents and operator clients should read
[`docs/AGENT_CLIENTS.md`](docs/AGENT_CLIENTS.md) for endpoint/model
discovery, omit-sampling and explicit-zero precedence, thinking-setting
consistency, client-side loop guards, copyable OpenAI/Anthropic/curl
examples, and troubleshooting. Per-Route snippets are also generated live
by `GET /api/v1/connect` and shown in the WebUI `Routes & API` view.

## Companion Repositories

- [`Heretek-AI/strixd-runners`](https://github.com/Heretek-AI/strixd-runners) — Nightly ROCm (`TheRock gfx1151`) `.deb`, `.rpm`, and GHCR OCI **Runner** builds and `runners.json` registry.
- [`Heretek-AI/strixd-recipes`](https://github.com/Heretek-AI/strixd-recipes) — Declarative model **Recipes** for `libosmos`, `project-maya`, `gufo`, `crucible-strix-halo`, and `llama.cpp`.

## Service (systemd)

Installing the `.deb`/`.rpm` package installs a **system service**
(`/usr/lib/systemd/system/strixd.service`, `WantedBy=multi-user.target`)
and enables and starts it from the package maintainer scripts — on a
systemd host, `systemctl is-active strixd` reports `active` right after
installation, with zero manual edits. On hosts without systemd (some
containers/LXC), the maintainer scripts are guarded no-ops and the
install still succeeds; start the service by your environment's means.
The packages declare their runtime ABI requirements (`libc6` /
`glibc >= 2.39`, `libgcc-s1` / `libgcc`) and fail the install if the
systemd service cannot be started, instead of reporting a healthy
install over a non-executable binary. Both packages install
`/usr/share/doc/strixd/LICENSE` (Apache-2.0),
`/usr/share/doc/strixd/THIRD_PARTY_NOTICES.md`, and
`/usr/share/doc/strixd/licenses/MBufo-MIT.txt`.

The service runs as a static system account named `strixd`
(created by the packaged `sysusers.d` fragment, with
`/etc/subuid` / `/etc/subgid` ranges added by postinstall; needs
systemd ≥ 244 — the release the man page annotates for
`$STATE_DIRECTORY` / `$CONFIGURATION_DIRECTORY`, which the CLI
honors ahead of the XDG/HOME paths; the unit also sets those
variables explicitly) with `SupplementaryGroups=render video` for
`/dev/kfd` and `/dev/dri` access. Paths under the system service:

| Purpose | Path |
| --- | --- |
| Config | `/etc/strixd/config.toml` (created by you; missing file = built-in defaults) |
| Database | `/var/lib/strixd/strixd.db` |
| Tier Store `model_dir` (when unset in config; the resolved default or legacy `.local/share/strixd/models` written verbatim counts as unset) | `/var/lib/strixd/models` |

> **Loopback by default:** the service binds `127.0.0.1:8080` only.
> Exposing the gateway on the LAN requires an explicit bind override
> *and* bearer auth — the gateway refuses to start keyless on a
> non-loopback bind:
>
> ```ini
> # systemctl edit strixd
> [Service]
> ExecStart=
> ExecStart=/usr/bin/strixd serve --bind 0.0.0.0:8080
> # STRIXD_API_KEYS=infer-key,admin:admin-key (root-only)
> EnvironmentFile=/etc/strixd/strixd.env
> ```
>
> `STRIXD_API_KEYS` is a comma-separated plaintext key list. Bare
> entries (or explicit `inference:<key>`) are inference-scoped only —
> the safe default. Prefix an entry with `admin:` (for example
> `STRIXD_API_KEYS=infer-key,admin:admin-key`) to grant admin scope
> for management routes (`/api/v1/*`, `/metrics`), the embedded WebUI
> and `/mcp/admin`; alternatively set `STRIXD_UI_TOKEN` as the
> management bearer secret. `admin:` and `inference:` are reserved
> entry prefixes; malformed entries and duplicate keys fail startup
> loudly without echoing key material. The CLI prefers the first
> `admin:` entry when `--token` is omitted.

> **Container mode (rootless podman/docker):** supported under the
> packaged service. The unit runs as the static `strixd` account with
> `HOME=/var/lib/strixd`, `XDG_RUNTIME_DIR=/run/strixd`
> (`RuntimeDirectory=strixd`), subuid/subgid ranges
> (`100000-165535` by default, added by postinstall), and
> `NoNewPrivileges=no` so the setuid `newuidmap`/`newgidmap`
> helpers from the `uidmap` package can map the rootless user
> namespace. Install a rootless podman or docker runtime plus `uidmap`
> on the host; all other hardening (`ProtectSystem=strict`,
> `ProtectHome=yes`, `PrivateTmp=yes`, `RestrictAddressFamilies=`) is
> retained. Per-engine and per-runner-configuration images avoid
> forcing every container Engine into one global image:
>
> ```toml
> execution_mode = "container"
> # Optional global fallback:
> container_image = "ghcr.io/heretek-ai/strixd-runner:latest"
> [container_images]
> "gufo" = "ghcr.io/heretek-ai/gufo-rocm-gfx1151:latest"
> "gufo/rocm-gfx1151-npu" = "ghcr.io/heretek-ai/gufo-rocm-gfx1151-npu:latest"
> "llama-cpp" = "ghcr.io/heretek-ai/llama-cpp-rocm-gfx1151:latest"
> ```
>
> Image resolution is most-specific-first:
> `"<engine>/<runner_configuration>"`, then `"<engine>"`, then the
> global `container_image` fallback. Keys must name a known engine
> (`libosmos`, `project-maya`, `gufo`, `crucible-strix-halo`,
> `llama-cpp`) and optional runner configuration; values must be
> non-blank image references without whitespace (validated at boot).
> Container mode requires either the global fallback or at least one
> `[container_images]` entry.

Explicit Tier Store paths (`model_dir`, `nvme_tier_dir`) must
live under `/var/lib/strixd` (the unit's writable state
directory) or be allow-listed via a `ReadWritePaths=` drop-in;
`ProtectSystem=strict` otherwise makes them read-only at
runtime.

Development/user-mode runs are unchanged: invoking `strixd serve`
directly still uses `~/.config/strixd/config.toml`,
`~/.local/share/strixd/strixd.db`, and the Tier Store `model_dir`
anchored at `$XDG_DATA_HOME/strixd/models` (fallback
`~/.local/share/strixd/models`), with `$XDG_CONFIG_HOME` /
`$XDG_DATA_HOME` respected and never resolved against the launch
working directory. State/config dirs are created `0750`, config
`0640`, and the database with its WAL/SHM sidecars `0600` regardless
of ambient `umask`. The systemd-provided `$CONFIGURATION_DIRECTORY` /
`$STATE_DIRECTORY` take precedence only when systemd sets them.

Migration note: this system service is the fresh-install path. Data
from an earlier user-mode run (`~/.config/strixd`, `~/.local/share/strixd`)
is **not** migrated automatically and keeps working in user mode; copy
it manually if you want the service to pick it up. Do **not** copy the
database files while either daemon is running: the store uses SQLite
WAL (`journal_mode=WAL`), so committed records can live only in
`strixd.db-wal` until a checkpoint/close, and the package auto-starts
the destination service, whose open database must not be overwritten.
Safe sequence:

1. Stop the user-mode `strixd serve` process, then take a consistent
   snapshot with a SQLite backup (it reads through any WAL an abrupt
   stop left behind). Resolve the source with the CLI's own rule —
   `$XDG_DATA_HOME/strixd/strixd.db` when `$XDG_DATA_HOME` is set,
   else `~/.local/share/strixd/strixd.db` — and require it to exist
   first: opening a missing path would make SQLite create an empty
   database and silently back up nothing. Put the snapshot in a
   private temporary directory (`mktemp -d` is `0700`): under a
   typical `umask 022` a snapshot in a world-accessible directory is
   created world-readable, and it can contain model metadata,
   API key hashes, and audit records.
   Feed `.backup` on stdin with `.bail on`: the sqlite3 CLI splits
   dot-command arguments on whitespace, so an unquoted snapshot path
   breaks whenever `$TMPDIR` (hence the `mktemp -d` path) contains a
   space; shell quoting alone does not survive this second parse, so
   the path is double-quoted for the dot-command parser with `\` and
   `"` escaped (a single-quoted filename cannot be escaped this way,
   which is why the fixed `strixd.db` name under the temp dir plus
   double-quoting is used). `.bail on` makes a failed backup exit
   non-zero, and the `test -s` check refuses to continue without a
   snapshot — **do not proceed to step 3 if this step fails**:

    ```sh
    src="${XDG_DATA_HOME:-$HOME/.local/share}/strixd/strixd.db"
    test -f "$src" || { echo "no user-mode database at $src" >&2; exit 1; }
    snapdir="$(mktemp -d)"
    snap="$snapdir/strixd.db"
    snapq="\"$(printf '%s' "$snap" | sed 's/\\/\\\\/g; s/"/\\"/g')\""
    printf '.bail on\n.backup %s\n' "$snapq" | sqlite3 "$src" || exit 1
    test -s "$snap" || { echo "snapshot creation failed: $snap" >&2; exit 1; }
    ```

2. Stop the system service if it is installed and running
   (`sudo systemctl stop strixd`) — the package enables and starts it.
   Keep both daemons stopped throughout the replacement.
3. Clear the old destination database state: stopping does not
   guarantee `strixd.db-wal` disappears (there is no signal-driven
   database close/checkpoint), and a stale destination WAL replayed
   over an imported main file would resurrect old destination rows.
   Back up `/var/lib/strixd/strixd.db` and its `-wal`/`-shm` sidecars
   (if any exist) to a rollback directory **outside** `$snapdir` —
   step 1's cleanup deletes `$snapdir`, so a rollback copy there
   would be discarded with the snapshot — then remove all three
   files together. Two hazards shape the commands: your shell
   expands `strixd.db*` *before* `sudo` runs, and the state
   directory may sit behind `/var/lib/private` (older `DynamicUser`
   installs symlink `/var/lib/strixd` there), which unprivileged users
   cannot traverse — so the glob must expand inside the privileged
   shell (`sudo sh -c '...'` with the destination passed as `$1`),
   and removal must only run after the backup succeeded. Ownership
   likewise: old `DynamicUser` installs have `/var/lib/strixd` as a
   symlink into `/var/lib/private`, so a plain `stat` reads the
   link's (root) ownership; use `sudo stat -Lc %u/%g` to dereference
   and take numeric IDs. The static `strixd` account's ownership is
   resolved from `/etc/passwd`. Install the snapshot with the state
   directory's effective service ownership — a root-copied file
   would be root-owned, systemd does not re-own files beneath an
   already-correctly-owned state directory, and the service could
   then not open the database for writing:

    ```sh
    destbak="$(mktemp -d)"
    sudo sh -c 'for f in /var/lib/strixd/strixd.db*; do [ -e "$f" ] || continue; cp -a "$f" "$1/" || exit 1; done' _ "$destbak" \
      || { echo "destination backup failed; keeping $destbak, not removing anything" >&2; exit 1; }
    sudo rm -f /var/lib/strixd/strixd.db /var/lib/strixd/strixd.db-wal /var/lib/strixd/strixd.db-shm
    sudo install -o "$(sudo stat -Lc %u /var/lib/strixd)" -g "$(sudo stat -Lc %g /var/lib/strixd)" -m 0600 \
      "$snap" /var/lib/strixd/strixd.db \
      || { echo "install failed; keep $snapdir and do not start the service" >&2; exit 1; }
    cfg="${XDG_CONFIG_HOME:-$HOME/.config}/strixd/config.toml"
    test -f "$cfg" && sudo install -m 0640 "$cfg" /etc/strixd/config.toml  # optional
    ```

    The `[ -e "$f" ] || continue` loop handles the fresh-install
    case (no destination database yet: the unmatched glob must not
    fail the backup), while `cp ... || exit 1` inside plus the outer
    `|| exit 1` gate stop the whole sequence on a real backup
    failure, before `rm` can delete the originals without a rollback
    copy. Likewise the snapshot `install` is gated: if it fails, the
    destination database is already removed, so stop — keep
    `$snapdir` (step 1's `rm -rf` below would destroy the only
    snapshot) and re-run from step 1; the source at `$src` is
    untouched.

    Remove the snapshot (it holds the full database contents) only
    once the install above succeeded: `rm -rf "$snapdir"`.
4. Start the system service (`sudo systemctl start strixd`) only after
   the copy **and** the install succeeded. Never start it after a
   failed step 3 — it would come up on an empty database.

## Quick Start (Development)

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cd web && bun install && bun test && bun run build
```

See [GLOSSARY.md](./GLOSSARY.md), [docs/README.md](./docs/README.md), [docs/adr/](./docs/adr/), and [docs/IMPLEMENTATION_PROMPT.md](./docs/IMPLEMENTATION_PROMPT.md) for the domain model, architectural decisions, architecture/contract docs, and milestone-by-milestone implementation guide. strixd is licensed under [Apache-2.0](./LICENSE); adapted third-party material is recorded in [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md) and [licenses/MBufo-MIT.txt](./licenses/MBufo-MIT.txt).

Client configuration guidance: [docs/AGENT_CLIENTS.md](./docs/AGENT_CLIENTS.md).

Maintainer references: [docs/STATUS.md](./docs/STATUS.md) (living status and
guards), [docs/TESTING.md](./docs/TESTING.md) (change-to-check matrix and
verification policy), [docs/REFACTOR-LAYERING.md](./docs/REFACTOR-LAYERING.md)
(layering and ratchet policy), [docs/BENCHMARKS.md](./docs/BENCHMARKS.md)
(artifact-backed benchmark tables), and [docs/PROFILING.md](./docs/PROFILING.md)
(trace/ISA analysis).
