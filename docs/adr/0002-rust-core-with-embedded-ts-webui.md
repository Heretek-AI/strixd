# Rust core with embedded TypeScript WebUI and blocking fallow gates

Status: Accepted
Amends: —
Supersedes: —

`strixd` is written in Rust (`axum`, `tokio`, `sqlx`) for the daemon, API gateway, and CLI, while the WebUI is a React 19 + Vite + Tailwind CSS v4 + TanStack Query SPA built with Bun and embedded directly into the Rust binary via `rust-embed`. This delivers a single zero-runtime-dependency Linux binary while letting us enforce `Heretek-AI/.github`'s `fallow` (JS/TS) alongside `cargo-fallow`, `cargo-machete`, and `cargo-deny` (Rust) in blocking CI mode (`DEAD_CODE_BLOCKING=true`).

## Considered Options

- **100% Rust WASM WebUI (Leptos / Dioxus)**: Eliminates TypeScript, but sacrifices the mature React/Vite ecosystem for rich interactive views (live telemetry charts, multi-turn chat, benchmark comparisons) and leaves `fallow` (JS/TS) unused.
- **Server-rendered HTML + HTMX**: Lightweight, but poorly suited for high-frequency SSE/WebSocket telemetry, rich chat history, and interactive benchmark dashboards.

## Consequences

- `Heretek-AI/.github` gains a `rust-bun` hybrid fleet profile (combining `rust-cargo` and `bun-biome` checks) so all three `strixd` repos stay fleet-synced.
- End users never need Node.js or Bun installed; the compiled `strixd` binary serves the embedded SPA directly.
