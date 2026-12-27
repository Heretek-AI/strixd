# Third-party notices

## MBufo

Portions of the Strix Halo host-memory guard (`strixd-sysfs::guard`,
`strixd-sysfs::HostMemory` extensions, `strixd-core::host_guard`,
`strixd-core::accounting`), the cache contract types/validators
(`strixd-core::cache_contracts`), and the design documentation
(`docs/strix-halo-memory-guard.md`, `docs/cache-contracts.md`,
`docs/lossless-speculation.md`, `docs/npu-heterogeneous-playbook.md`) are
adapted from MBufo:

- Source: <https://github.com/dardeaw/MBufo>
- Pinned commit: `235c2736e5a3eb2a1a9e14245f09733e7db81d3b3`
- Copyright (c) 2026 gufo contributors
- License: MIT — full text retained in
  [`licenses/MBufo-MIT.txt`](./licenses/MBufo-MIT.txt)

MBufo is itself a fork of Gufo; its own `NOTICE` and
`THIRD_PARTY_NOTICES.md` list additional upstream works. No C++/HIP/NPU
kernels, `.xclbin` assets, model weights, or Windows NPU plumbing were copied
into strixd by this adaptation; only the documented contract semantics and
native Rust reimplementations are included.
