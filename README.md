# strixd

Linux-native Rust AI inference control plane, OpenAI/Anthropic `/v1/*` gateway, and embedded TypeScript WebUI for AMD Strix Halo (`gfx1151`).

## Companion Repositories

- [`Heretek-AI/strixd-runners`](https://github.com/Heretek-AI/strixd-runners) — Nightly ROCm (`TheRock gfx1151`) `.deb`, `.rpm`, and GHCR OCI **Runner** builds and `runners.json` registry.
- [`Heretek-AI/strixd-recipes`](https://github.com/Heretek-AI/strixd-recipes) — Declarative model **Recipes** for `libosmos`, `project-maya`, `gufo`, `crucible-strix-halo`, and `llama.cpp`.

## Quick Start (Development)

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cd web && bun install && bun test && bun run build
```

See [GLOSSARY.md](./GLOSSARY.md), [docs/adr/](./docs/adr/), and [docs/IMPLEMENTATION_PROMPT.md](./docs/IMPLEMENTATION_PROMPT.md) for the domain model, architectural decisions, and milestone-by-milestone implementation guide.
