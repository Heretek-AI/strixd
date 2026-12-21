# Agent Instructions — Heretek-AI/strixd

1. Read [GLOSSARY.md](./GLOSSARY.md) and [docs/adr/](./docs/adr/) before naming types, modules, endpoints, or UI elements. Never drift from the canonical terms (**Engine**, **Runner**, **Recipe**, **Slot**, **Route**, **Channel**, **Memory Budget**, **Tier Store**).
2. Read [docs/IMPLEMENTATION_PROMPT.md](./docs/IMPLEMENTATION_PROMPT.md) in full before implementing any milestone.
3. Work one milestone (one GitHub issue) per topic branch and PR. Never push directly to `main`.
4. Stage explicit repo-relative paths (`git add <file>...`), sign off commits (`git commit --signoff`), and never bypass Lefthook or CI gates.
5. Keep `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cd web && bun test`, and `cd web && fallow dead-code --no-cache` green on every PR.
