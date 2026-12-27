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
are adapted from MBufo as well (rewritten in Rust).

| Component | License | Source | Adapted files |
| --- | --- | --- | --- |
| MBufo (Gufo fork) | MIT | https://github.com/dardeaw/MBufo commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` | `scripts/check-docs.py`, `scripts/check-pr-title.py`, `scripts/check-notices.py`, `scripts/bench-report.py`, `scripts/prof.py`, `scripts/isa_mix.py`, `scripts/ratchet-audit.py`, `scripts/golden-parity.py`, `scripts/tool-ladder.py`, `scripts/test-impact.py`, `docs/BENCHMARKS.md`, `docs/TESTING.md`, `docs/GOLDEN-FIXTURES.md`, `docs/REFACTOR-LAYERING.md`, `docs/PROFILING.md`, `docs/RUNTIME_ROBUSTNESS.md`, `crates/strixd-core/src/reasoning.rs`, `crates/strixd-core/src/sampling.rs`, `crates/strixd-core/src/validation.rs`, `crates/strixd-core/src/pooling.rs`, `crates/strixd-gateway/src/preflight.rs`, `crates/strixd-gateway/src/loop_guard.rs`, `crates/strixd-gateway/src/responses.rs`, `crates/strixd-gateway/src/anthropic.rs`, `crates/strixd-gateway/src/lib.rs`, `crates/strixd-gateway/src/admission.rs`, `crates/strixd-gateway/src/stream.rs`, `crates/strixd-gateway/src/liveness.rs`, `crates/strixd-gateway/src/observability.rs`, `docs/AGENT_CLIENTS.md`, `docs/NOTES.md` |

No model weights, model-specific corpus claims, license-encumbered
conversion scripts, or MBufo C++ constraint-engine code were copied.
Adapted files retain a provenance header and are validated against this
table by `scripts/check-notices.py`.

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
