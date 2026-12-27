# Third-party notices

## MBufo

Portions of `strixd-core` (`reasoning`, `sampling`, `validation` contract
primitives), `strixd-gateway` (`preflight`, `loop_guard`, Anthropic/Responses
translation fidelity, agent-client guidance), and related tests/docs are
adapted from MBufo (`https://github.com/dardeaw/MBufo`) at commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b`.

```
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

## Adapted files

| Component | License | Source | Adapted files |
| --- | --- | --- | --- |
| MBufo (gufo fork) | MIT | https://github.com/dardeaw/MBufo at `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` | `crates/strixd-core/src/reasoning.rs`, `crates/strixd-core/src/sampling.rs`, `crates/strixd-core/src/validation.rs`, `crates/strixd-core/src/pooling.rs`, `crates/strixd-gateway/src/preflight.rs`, `crates/strixd-gateway/src/loop_guard.rs`, `crates/strixd-gateway/src/responses.rs`, `crates/strixd-gateway/src/anthropic.rs`, `crates/strixd-gateway/src/lib.rs`, `docs/AGENT_CLIENTS.md`, `docs/NOTES.md` |

MBufo itself is a fork of gufo and carries additional third-party notices in
its `NOTICE` and `THIRD_PARTY_NOTICES.md`; only the original Rust adaptations
and documentation text of this repository are derived from it. No MBufo
model weights, kernels, or C++ constraint engine are copied.
