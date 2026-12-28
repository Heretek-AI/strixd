---
name: verify-live
description: Verify a live strixd build or route with gate reports, hardware smoke, tool-call ladders, and golden parity units, and report honest evidence. Use when running post-deploy checks, preparing release evidence, or validating a loaded route.
license: MIT
compatibility: opencode claude codex copilot
metadata:
  audience: maintainers-and-agents
  workflow: live-verification
  opencode/slash: "true"
---

# Verify Live

Use this skill for live/post-deploy verification and release evidence.
Read [docs/TESTING.md](../../../docs/TESTING.md) and
[docs/GOLDEN-FIXTURES.md](../../../docs/GOLDEN-FIXTURES.md) first.

## Workflow

1. **Run the local gates that need no live model first.**
   ```bash
   python3 -m unittest discover -s scripts/tests
   python3 scripts/check-docs.py
   python3 scripts/check-notices.py
   python3 scripts/ratchet-audit.py --check
   python3 scripts/bench-report.py render --check
   python3 scripts/check-drift.py --all --ci
   python3 scripts/check-modality-surface.py
   ```
2. **Collect machine-readable gate evidence when a route/host is live.**
   - `scripts/hw-smoke.py` emits `strixd.hw-smoke.v1`; check it with
     `scripts/check-gate-report.py <report> --require install --require doctor --require load-chat --require unload`
     (wrapper reports must declare required names via `--require` or an
     embedded `required` list; sibling `strixd.verified-gate.v1` reports must
     carry `sha256`, `version`, and non-null evidence fields). SKIP-only or
     zero-PASS verification runs are FAIL, never PASS.
   - `bash scripts/release-check.sh --local` rehearses Rust/WebUI/package
     gates without publishing; pass `--gate-report <path>` to validate a
     fresh coherent report. Missing tools or absent live evidence fail or
     SKIP explicitly, never pass.
3. **Probe a loaded route's tool handling.** With the route serving and a
   model name known:
   ```bash
   python3 scripts/tool-ladder.py --model <served-route> \
     --lengths 0,2000 --out tool-ladder.json
   ```
   Export `STRIXD_API_KEY` if the gateway requires bearer auth; never put
   secrets in command lines or committed reports.
4. **Validate golden/parity fixtures without a model.**
   ```bash
   python3 scripts/golden-parity.py validate path/to/fixture.json --format json
   ```
   Every reference/candidate divergence needs a reviewed reason; run a
   real fixture generator against the pinned revision before claiming
   differential parity.
5. **Report evidence honestly.** Quote exact commands and trimmed output;
   list skipped/unavailable checks and why. `TODO`/`N/A`/`SKIP` is never a
   pass. Do not claim model-specific behavior from synthetic tests.

## Gotchas

- `scripts/release-check.sh` never tags or publishes.
- A missing model route, tool-capable model, or `rocprofv3` means the
  live check is unrun, not passing.
- Do not write private host paths, tokens, or raw user data into JSON
  reports or PR bodies.
