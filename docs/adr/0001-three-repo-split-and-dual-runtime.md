# Three-repo split and dual native/container runtime

Status: Accepted
Amends: —
Supersedes: —

We split `strixd` into three repositories under `Heretek-AI` (`strixd`, `strixd-runners`, and `strixd-recipes`) and support both native host execution (default) and OCI container execution (opt-in) for **Runners**. Keeping engine builds and model recipes out of the core daemon repo lets nightly upstream commits and ROCm updates ship independently without churning `strixd` releases, while native-by-default avoids container overhead on Strix Halo unified memory without losing `hal0-runner-images`-style isolation when desired.

## Considered Options

- **Monorepo**: Simpler initial setup, but couples nightly C++/HIP engine rebuilds and recipe PRs to core Rust daemon releases.
- **One repo per Engine (lemonade-sdk style)**: Clean per-engine ownership, but fragments `runners.json`, shared ROCm base layers, and `Heretek-AI/.github` fleet governance across 7+ repos.
- **Container-only or native-only**: Container-only adds unnecessary runtime friction for host Strix Halo tuning (`O_DIRECT` NVMe Engrams, sysfs); native-only drops isolated testing and portability.

## Consequences

- `strixd-runners` owns `runners.json` (with `nightly` and `verified` **Channels**), nightly CI builds (`.deb`, `.rpm`, GHCR OCI), and the hosted APT/RPM repository.
- Every **Engine** adapter in `strixd` targets a unified lifecycle abstraction that can spawn either a native process or a Podman/Docker container.
