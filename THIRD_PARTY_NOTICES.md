# Third-Party Notices

This repository's own code is licensed under Apache-2.0 (see the
workspace manifest). This file records third-party code and contract
text adapted into this repository; the upstream license and copyright
notice is retained below.

| Component | License | Source | Adapted files |
| --- | --- | --- | --- |
| MBufo (`dardeaw/MBufo`) | MIT | https://github.com/dardeaw/MBufo commit `235c2736e5a3eb2a1a9e14245f09733e7db81d3b` | `crates/strixd-core/src/tool_defaults.rs`, `crates/strixd-gateway/src/mcp.rs`, `crates/strixd-gateway/tests/mcp.rs`, `docs/MCP.md` |

No model weights, model-specific engine code, or license-encumbered
conversion scripts were copied. Unsafe MBufo defaults (default `0.0.0.0`
bind, optional auth by default, DNS-rebinding protection disabled,
arbitrary local path reads from LLM arguments, unpinned transitive
dependencies) were rejected rather than ported.

## MBufo (`dardeaw/MBufo`) — MIT

- **Source:** `MBufo` (a gufo fork), commit
  `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`
- **Upstream license:** MIT, Copyright (c) 2026 gufo contributors
- **Adapted into:**
  - `crates/strixd-core/src/tool_defaults.rs` — single-source
    operator per-model tool-defaults schema/validation/resolution
    pattern adapted from `tools/mbufo-mcp/mbufo_mcp/organs/params.py`
    and `tools/mbufo-mcp/params.schema.json`, narrowed to capabilities
    strixd actually serves.
  - `crates/strixd-gateway/src/mcp.rs` — MCP tool-listing contract
    (`status` always listed, visibility-change-only notifications,
    unloaded-capability hints), typed `isError` results with wired
    status→hint mapping, strict schema argument validation, inline
    image content blocks and `readOnlyHint` annotations adapted from
    `tools/mbufo-mcp/mbufo_mcp/{server.py,errors.py,validate.py,backend.py,media.py}`,
    `organs/_base.py`, `organs/status.py`, and
    `tests/test_list_changed.py`.
  - `crates/strixd-gateway/tests/mcp.rs` — offline contract/security
    test structure adapted from `tests/test_params.py` and
    `tests/test_list_changed.py`.
  - `docs/MCP.md` — documented contract/security checklist shape
    adapted from `tools/mbufo-mcp/README.md` and the audit findings.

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
