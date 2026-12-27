# Third-Party Notices

strixd's own source code is not covered by this file. This file records
third-party code and documentation adapted from other MIT-licensed
projects, with the original copyright and license text retained below.
The notices below are retained for the portions actually copied or
adapted; they do not relicense the rest of strixd.

## MBufo (dardeaw/MBufo, a Gufo fork)

The verification, conformance, and serving-benchmark scripts under
`scripts/` adapt code and structure from [MBufo](https://github.com/dardeaw/MBufo),
a fork of Gufo, pinned at commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`.
Adapted files retain a provenance header and are listed in the table below.

| Component | License | Source | Adapted files |
| --- | --- | --- | --- |
| MBufo (dardeaw/MBufo, a Gufo fork) | MIT | https://github.com/dardeaw/MBufo commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` | `scripts/bench-probes.py`, `scripts/golden-loop.py`, `scripts/serving-bench.py`, `scripts/verify-conformance.py`, `scripts/verify-live.py`, `scripts/verify-openai-wire.py`, `scripts/strixd_verify/__init__.py`, `scripts/strixd_verify/client.py`, `scripts/strixd_verify/conformance.py`, `scripts/strixd_verify/golden_loop.py`, `scripts/strixd_verify/live_gate.py`, `scripts/strixd_verify/probes.py`, `scripts/strixd_verify/serving_bench.py`, `scripts/strixd_verify/text.py`, `scripts/strixd_verify/wire.py`, `scripts/tests/test_attribution.py`, `scripts/tests/test_golden_loop.py`, `scripts/tests/test_serving_bench.py`, `scripts/tests/test_serving_probes.py`, `scripts/tests/test_verify_conformance.py`, `scripts/tests/test_verify_live.py`, `scripts/tests/test_verify_openai_wire.py` |

Adapted portions:

- `scripts/strixd_verify/client.py` — adapted from
  `tools/mbufo/verify/client.py` (bearer auth, URL validation, fixed
  `get_json`, strixd `/healthz` and management endpoint helpers).
- `scripts/strixd_verify/text.py`, `scripts/strixd_verify/live_gate.py` —
  adapted from `tools/mbufo/verify/checks.py` (leak/garble/repetition
  checks, gate runner, FakeClient test design; strixd discovery/admin and
  unknown-vision probe fixes, `strixd.live-gate.v1` wrapper report).
- `scripts/strixd_verify/wire.py` — adapted from
  `tools/ci/verify_inkling_agent.py` (SSE invariants, tool-call delta
  assembly, multi-turn cache reuse, concurrent latency probe).
- `scripts/strixd_verify/conformance.py` — adapted from the
  `tests/functional/run.py` suite/`--baseline` selection pattern and
  `tests/functional/metrics.py` canonical comparison ideas; reduced to
  generic HTTP conformance suites.
- `scripts/strixd_verify/serving_bench.py` — adapted from
  `tools/mbufo/serving_bench.py` (multi-stream concurrency sweeps,
  client/server TTFT/ITL, exactness hashes, speculative acceptance,
  privacy-safe JSON schema; `strixd.serving-benchmark.v1` schema, dropped
  nonexistent `strixd diagnose --fingerprint --json` call in favor of
  `--fingerprint` file fallback, S-37 record body mapping).
- `scripts/strixd_verify/probes.py` — adapted from
  `tools/bench/serving_bench.py` fairness mode and
  `tools/bench/v2fast_bench.py` PP-ladder/decode scenario protocols.
- `scripts/strixd_verify/golden_loop.py` — adapted from
  `tools/mbufo/verify/loop.py` (forbidden production ports, free-port
  allocation, owned process-group cleanup, skip semantics, dry-run).
- `scripts/tests/test_verify_live.py`,
  `scripts/tests/test_verify_openai_wire.py`,
  `scripts/tests/test_verify_conformance.py`,
  `scripts/tests/test_serving_bench.py`,
  `scripts/tests/test_serving_probes.py`,
  `scripts/tests/test_golden_loop.py` — adapted from MBufo
  `tests/tools/verify_live_gate_test.py`,
  `tests/tools/serving_bench_test.py`,
  `tests/tools/verify_golden_loop_test.py`, and the
  `tests/functional/` comparison tests.
- Entry scripts (`scripts/verify-live.py`, `scripts/verify-openai-wire.py`,
  `scripts/verify-conformance.py`, `scripts/serving-bench.py`,
  `scripts/bench-probes.py`, `scripts/golden-loop.py`) are thin wrappers
  adapted from the corresponding MBufo entry points.

No model weights, binaries, or third-party conversion scripts are copied.

MBufo is distributed under the MIT License:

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
