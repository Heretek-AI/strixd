# Third-Party Notices

## MBufo (MIT)

Portions of strixd's gateway admission queue, stream lifecycle,
observability surfaces, and liveness policy are adapted from
[MBufo](https://github.com/dardeaw/MBufo) at committed source
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b`.

| Component | License | Source | Adapted files |
| --- | --- | --- | --- |
| MBufo (Gufo fork) | MIT | [MBufo](https://github.com/dardeaw/MBufo) commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` | `crates/strixd-gateway/src/admission.rs`, `crates/strixd-gateway/src/stream.rs`, `crates/strixd-gateway/src/liveness.rs`, `crates/strixd-gateway/src/observability.rs`, `docs/RUNTIME_ROBUSTNESS.md` |

AUDIT/ADAPTED FILES (ideas/code structure, rewritten in Rust):

- `crates/strixd-gateway/src/admission.rs`
- `crates/strixd-gateway/src/stream.rs`
- `crates/strixd-gateway/src/liveness.rs`
- `crates/strixd-gateway/src/observability.rs`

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
