# strixd

Linux-native Rust AI inference control plane, OpenAI/Anthropic `/v1/*` gateway, and embedded TypeScript WebUI for AMD Strix Halo (`gfx1151`).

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

The service runs as a systemd `DynamicUser` named `strixd` (no static
account is created; needs systemd ≥ 244 — the release the man page
annotates for `$STATE_DIRECTORY` / `$CONFIGURATION_DIRECTORY`, which
the CLI honors ahead of the XDG/HOME paths; the unit also sets those
variables explicitly) with `SupplementaryGroups=render video` for
`/dev/kfd` and `/dev/dri` access. Paths under the system service:

| Purpose | Path |
| --- | --- |
| Config | `/etc/strixd/config.toml` (created by you; missing file = built-in defaults) |
| Database | `/var/lib/strixd/strixd.db` |
| Tier Store `model_dir` (when unset in config; writing the compiled default `.local/share/strixd/models` verbatim counts as unset) | `/var/lib/strixd/models` |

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
> # STRIXD_API_KEYS=… (root-only)
> EnvironmentFile=/etc/strixd/strixd.env
> ```

> **Container mode limitation:** `execution_mode = "container"`
> (rootless podman by default) is **not supported** under this
> `DynamicUser` system service — the dynamic user has no
> subuid/subgid ranges, no logind runtime dir or writable HOME,
> and `NoNewPrivileges` blocks setuid `newuidmap`/`newgidmap`,
> so container Slot loads fail at runtime while the service
> itself stays active. Use native mode under the system service,
> or run user-mode (below) for container launches.

Explicit Tier Store paths (`model_dir`, `nvme_tier_dir`) must
live under `/var/lib/strixd` (the unit's writable state
directory) or be allow-listed via a `ReadWritePaths=` drop-in;
`ProtectSystem=strict` otherwise makes them read-only at
runtime.

Development/user-mode runs are unchanged: invoking `strixd serve`
directly still uses `~/.config/strixd/config.toml` and
`~/.local/share/strixd/strixd.db` (with `$XDG_CONFIG_HOME` /
`$XDG_DATA_HOME` respected). The systemd-provided
`$CONFIGURATION_DIRECTORY` / `$STATE_DIRECTORY` take precedence only
when systemd sets them.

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
   created world-readable, and it can contain chat messages/prompts:

    ```sh
    src="${XDG_DATA_HOME:-$HOME/.local/share}/strixd/strixd.db"
    test -f "$src" || { echo "no user-mode database at $src" >&2; exit 1; }
    snapdir="$(mktemp -d)"
    sqlite3 "$src" ".backup $snapdir/strixd.db"
    ```

2. Stop the system service if it is installed and running
   (`sudo systemctl stop strixd`) — the package enables and starts it.
   Keep both daemons stopped throughout the replacement.
3. Clear the old destination database state: stopping does not
   guarantee `strixd.db-wal` disappears (there is no signal-driven
   database close/checkpoint), and a stale destination WAL replayed
   over an imported main file would resurrect old destination rows.
   Back up `/var/lib/strixd/strixd.db` and its `-wal`/`-shm` sidecars
   if present, remove all three files together, then install the
   snapshot **with the state directory's service ownership**: the
   unit runs as a `DynamicUser` named `strixd`
   (`User=`/`Group=strixd`), so a root-copied file would be
   root-owned, and systemd does not re-own files beneath an
   already-correctly-owned state directory — the service could then
   not open the database for writing. Take the effective owner from
   the state directory itself (or use `-o strixd -g strixd`):

    ```sh
    sudo cp -a /var/lib/strixd/strixd.db* "$snapdir/dest-backup/"  # if present
    sudo rm -f /var/lib/strixd/strixd.db /var/lib/strixd/strixd.db-wal /var/lib/strixd/strixd.db-shm
    sudo install -o "$(stat -c %U /var/lib/strixd)" -g "$(stat -c %G /var/lib/strixd)" -m 0644 \
      "$snapdir/strixd.db" /var/lib/strixd/strixd.db
    sudo install -m 0644 ~/.config/strixd/config.toml /etc/strixd/config.toml  # if present
    ```

    Remove the snapshot (it holds the full database contents) once
    installed: `rm -rf "$snapdir"`.
4. Start the system service (`sudo systemctl start strixd`) only after
   the copy is complete.

## Quick Start (Development)

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cd web && bun install && bun test && bun run build
```

See [GLOSSARY.md](./GLOSSARY.md), [docs/adr/](./docs/adr/), and [docs/IMPLEMENTATION_PROMPT.md](./docs/IMPLEMENTATION_PROMPT.md) for the domain model, architectural decisions, and milestone-by-milestone implementation guide.
