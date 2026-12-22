# strixd

A Linux-native AI inference control plane, API gateway, and WebUI for AMD Strix Halo (`gfx1151`) systems, backed by nightly ROCm-targeted engine builds and declarative model recipes.

## Language

**Engine**:
An upstream AI inference runtime supervised by `strixd` (e.g., `libosmos`, `project-maya`, `gufo`, `crucible-strix-halo`, `llama.cpp`).
_Avoid_: Backend, server, runtime

**Runner**:
A versioned, ROCm-pinned packaged build of an **Engine** — published as a native `.deb`/`.rpm`/tarball and an OCI container image, and indexed with SHA-256 digests in `runners.json`.
_Avoid_: Image, binary, build

**Recipe**:
A declarative model definition that binds model weights (and optional overlays, drafters, vision encoders, or NVMe engrams) to an **Engine** and its expected unified-RAM footprint.
_Avoid_: Pack, profile, model config

**Tune**:
A reusable, named launch configuration — context length and launch flags — bound to a **Recipe** by an **Assignment**; the same **Recipe** under different **Tunes** runs differently.
_Avoid_: Profile, preset

**Assignment**:
A persistent, named binding of a **Recipe** to a **Tune** (with placement intent such as pinning); a **Route** alias resolves through exactly one **Assignment**, and swapping the **Recipe** or **Tune** behind the name leaves clients untouched.
_Avoid_: Slot (a live process, not the persistent binding), binding

**Slot**:
A live, supervised **Engine** process or container actively serving a loaded **Recipe** within the host's unified-RAM budget.
_Avoid_: Instance, worker, pod

**Route**:
A stable API model alias exposed on the `/v1/*` gateway that maps incoming inference requests to one **Assignment**.
_Avoid_: Endpoint, mapping

**Channel**:
A promotion tier in `runners.json` — either `nightly` (CI-built and smoke-checked) or `verified` (passed a Strix Halo hardware gate).
_Avoid_: Track, stream, release ring

**Memory Budget**:
The configured unified-RAM ceiling on the Strix Halo host that governs how many **Slots** may run concurrently before idle LRU **Slots** are evicted.
_Avoid_: VRAM cap, quota

**Tier Store**:
A split local storage layout separating general **Recipe** weights (`model_dir`) from high-throughput `O_DIRECT` NVMe artifacts such as Engram tables and KV offload pools (`nvme_tier_dir`).
_Avoid_: Cache dir, model folder
