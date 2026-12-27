# Third-Party Notices

strixd's own source code is not covered by this file. This file records
third-party code and documentation adapted from other MIT-licensed
projects, with the original copyright and license text retained below.

## MBufo (Gufo fork)

Several maintainability scripts, tests, documentation structures, and
gateway/core contract modules in this repository were adapted from MBufo
(a fork of Gufo) at pinned commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b`.

Gateway admission, stream lifecycle, liveness, and observability modules
are adapted from MBufo as well (rewritten in Rust), along with the
`docs/AGENT_CLIENTS.md` guidance structure. The MCP tool-surface contract,
tool-defaults schema/validation (narrowed to capabilities strixd serves),
and typed MCP error/result handling are adapted from MBufo's MCP server
organs, validator, errors, and contract tests.

| Component | License | Source | Adapted files |
| --- | --- | --- | --- |
| MBufo (Gufo fork) | MIT | https://github.com/dardeaw/MBufo commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` | `scripts/check-docs.py`, `scripts/check-pr-title.py`, `scripts/check-notices.py`, `scripts/bench-report.py`, `scripts/prof.py`, `scripts/isa_mix.py`, `scripts/ratchet-audit.py`, `scripts/golden-parity.py`, `scripts/tool-ladder.py`, `scripts/test-impact.py`, `docs/BENCHMARKS.md`, `docs/TESTING.md`, `docs/GOLDEN-FIXTURES.md`, `docs/REFACTOR-LAYERING.md`, `docs/PROFILING.md`, `docs/RUNTIME_ROBUSTNESS.md`, `crates/strixd-core/src/reasoning.rs`, `crates/strixd-core/src/sampling.rs`, `crates/strixd-core/src/validation.rs`, `crates/strixd-core/src/pooling.rs`, `crates/strixd-gateway/src/preflight.rs`, `crates/strixd-gateway/src/loop_guard.rs`, `crates/strixd-gateway/src/responses.rs`, `crates/strixd-gateway/src/anthropic.rs`, `crates/strixd-gateway/src/lib.rs`, `crates/strixd-gateway/src/admission.rs`, `crates/strixd-gateway/src/stream.rs`, `crates/strixd-gateway/src/liveness.rs`, `crates/strixd-gateway/src/observability.rs`, `docs/AGENT_CLIENTS.md`, `docs/NOTES.md` |
| MBufo (Gufo fork) — MCP tool-surface contract & tool defaults | MIT | https://github.com/dardeaw/MBufo commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` | `crates/strixd-core/src/tool_defaults.rs`, `crates/strixd-gateway/src/mcp.rs`, `crates/strixd-gateway/src/mcp/tools.rs`, `crates/strixd-gateway/tests/mcp.rs`, `docs/MCP.md` |
| MBufo (Gufo fork) — verification, conformance & serving-benchmark toolkit | MIT | https://github.com/dardeaw/MBufo commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` | `scripts/bench-probes.py`, `scripts/golden-loop.py`, `scripts/serving-bench.py`, `scripts/verify-conformance.py`, `scripts/verify-live.py`, `scripts/verify-openai-wire.py`, `scripts/strixd_verify/__init__.py`, `scripts/strixd_verify/cli_common.py`, `scripts/strixd_verify/client.py`, `scripts/strixd_verify/conformance.py`, `scripts/strixd_verify/conformance_cli.py`, `scripts/strixd_verify/golden_loop.py`, `scripts/strixd_verify/live_cli.py`, `scripts/strixd_verify/live_gate.py`, `scripts/strixd_verify/probes.py`, `scripts/strixd_verify/report.py`, `scripts/strixd_verify/serving_bench.py`, `scripts/strixd_verify/text.py`, `scripts/strixd_verify/wire.py`, `scripts/strixd_verify/wire_cli.py`, `scripts/tests/test_attribution.py`, `scripts/tests/test_golden_loop.py`, `scripts/tests/test_serving_bench.py`, `scripts/tests/test_serving_probes.py`, `scripts/tests/test_verify_conformance.py`, `scripts/tests/test_verify_live.py`, `scripts/tests/test_verify_openai_wire.py` |
| MBufo (Gufo fork) — Strix Halo host guard, session accounting, cache contracts, speculation & NPU docs | MIT | https://github.com/dardeaw/MBufo commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` | `crates/strixd-sysfs/src/guard.rs`, `crates/strixd-core/src/host_guard.rs`, `crates/strixd-core/src/accounting.rs`, `crates/strixd-core/src/cache_contracts.rs`, `docs/strix-halo-memory-guard.md`, `docs/cache-contracts.md`, `docs/lossless-speculation.md`, `docs/npu-heterogeneous-playbook.md` |

The verification toolkit under `scripts/strixd_verify/` adapts MBufo's
`tools/mbufo/verify/client.py`, `tools/mbufo/verify/checks.py`,
`tools/ci/verify_inkling_agent.py`, `tools/mbufo/verify/loop.py`,
`tools/mbufo/serving_bench.py`, `tools/bench/serving_bench.py`,
`tools/bench/v2fast_bench.py`, the `tests/functional/` suite/baseline
comparison patterns, and corresponding MBufo verify/serving-bench tests.
Changes include bearer-token auth, URL validation, strixd `/healthz` and
management endpoints, a fixed `get_json` helper, wrapper report schemas
(`strixd.live-gate.v1`, `strixd.openai-wire.v1`, `strixd.conformance.v1`,
`strixd.serving-benchmark.v1`), and `--fingerprint FILE` instead of a
nonexistent diagnose command. No model weights, binaries, or third-party
conversion scripts are copied.

No model weights, model-specific corpus claims, license-encumbered
conversion scripts, or MBufo C++ constraint-engine code were copied.
Adapted files retain a provenance header and are validated against this
table by `scripts/check-notices.py`.

The MCP/tool-defaults adaptation in particular rejected unsafe MBufo
defaults (default `0.0.0.0` bind, optional auth by default, DNS-rebinding
protection disabled, arbitrary local path reads from LLM arguments, unpinned
transitive dependencies) rather than porting them. Upstream source:
`tools/mbufo-mcp/mbufo_mcp/organs/params.py`, `tools/mbufo-mcp/params.schema.json`,
`tools/mbufo-mcp/mbufo_mcp/{server.py,errors.py,validate.py,backend.py,media.py}`,
`organs/_base.py`, `organs/status.py`, `tests/test_params.py`,
`tests/test_list_changed.py`, and `tools/mbufo-mcp/README.md`.

MBufo is itself a fork of Gufo; its own `NOTICE` and
`THIRD_PARTY_NOTICES.md` list additional upstream works. No C++/HIP/NPU
kernels, `.xclbin` assets, model weights, or Windows NPU plumbing were copied
into strixd by the MB-08 adaptation; only the documented contract semantics and
native Rust reimplementations are included. The full MBufo MIT text is also
retained in [`licenses/MBufo-MIT.txt`](./licenses/MBufo-MIT.txt).

### MBufo / Gufo MIT License

```text
MIT License

Copyright (c) 2026 gufo contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
