# Shared nightly ROCm package and OCI base layer from TheRock tarballs

Status: Accepted
Amends: —
Supersedes: —

`strixd-runners` builds a shared nightly `rocm-nightly-gfx1151` package (`.deb`, `.rpm`, and GHCR base OCI image) directly from AMD's `nightly.repo.amd.com/rocm/core/tarball/` (`therock-dist-linux-gfx1151-*`) installed under `/opt/strixd/rocm/<version>`, and all five **Engine** packages and containers depend on or layer atop it. Sharing the ROCm runtime avoids multi-gigabyte duplication across every engine artifact while isolating `strixd` from host distribution ROCm packages and allowing side-by-side ROCm version pinning and rollback.

## Considered Options

- **Self-contained bundles per Engine**: Zero external package dependencies, but bloats every engine `.deb`/`.rpm`/OCI image by several gigabytes and wastes nightly bandwidth/storage.
- **Host system ROCm for `.deb`/`.rpm`**: Keeps packages small, but reintroduces the fragile host ROCm version mismatch problem on bleeding-edge `gfx1151` hardware.

## Consequences

- Nightly CI triggers whenever either an upstream **Engine** commit/release changes or a newer `gfx1151` TheRock tarball appears.
- All `.deb` and `.rpm` packages are generated reproducibly via `nfpm` targeting Ubuntu 24.04/Debian 13 and Fedora 41+ glibc baselines.
