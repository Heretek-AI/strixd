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
