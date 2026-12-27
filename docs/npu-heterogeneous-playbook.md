# NPU heterogeneous playbook (Linux Strix Halo / XDNA 2)

Status: ported/adapted guidance for Runner qualification (MB-08). Adapted for
Linux Strix Halo from MBufo `docs/NPU_HETEROGENEOUS_PLAYBOOK.md`,
`docs/NEW_NPU_ENGINE_GUIDE.md`, `docs/MIXED_BATCH.md` and the Linux-relevant
hardware notes of `docs/WINDOWS_NPU_PORT.md` at commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b3` (MIT; see
[`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md) and
[`licenses/MBufo-MIT.txt`](../licenses/MBufo-MIT.txt)).

This is a strixd design/qualification guide, not engine code. No C++ kernels,
`.xclbin` assets, model weights or Windows NPU/driver plumbing are copied into
strixd. Engine-internal implementation remains the Runner's responsibility;
strixd owns `Recipe`/`Tune`/`Runner` metadata, adapters, memory admission,
supervision and doctor readiness.

## 1. CPU + NPU work split (Strix Halo and Krackan, Linux)

| Workload | Placement |
| --- | --- |
| Large multi-row matrices (prefill, encoder, DiT) | NPU |
| Single-row decode on machines with more than 16 threads, or models without fused-layer kernels | CPU int8 |
| Single-row decode on 16-thread-or-fewer machines with fused-layer kernels | NPU fused layer |
| Large-vocabulary LM head | CPU (VNNI where available) |
| VAE convolutions | NPU; GroupNorm and attention stay CPU |
| Norm, residual, RoPE, GELU, BF16 pack/unpack | CPU |
| GGUF chat models | GPU path (unless the Runner genuinely supports NPU) |

Rules of thumb (MBufo measurements; re-verify on the pinned Runner build):

- Do not put a small decoder on NPU just because it fits; compare measured
  latency against CPU.
- Keep Q4 off accuracy-sensitive paths unless a fresh validation passes; MBufo
  measured cosine drops on ASR (0.968), TTS (0.981), FLUX (0.853) and Z-Image
  (0.975) Q4 variants. Q8 is the default accuracy path.
- Export kernels at the model's native `head_dim` (e.g. 64) rather than
  padding to 128; padding wastes bandwidth and changes numerics.
- Clean stale kernel build caches before every geometry compile
  (`build/aie2p`, `build/Qwen3_*`, fused-decode/GDN caches). Stale artifacts
  can silently link wrong shapes or instructions.

## 2. Shared component responsibilities (Runner design checklist)

MBufo's shared helpers translate into these Runner-side responsibilities; the
names are conceptual, not APIs strixd ships:

| Responsibility | What the Runner must provide |
| --- | --- |
| BF16 CPU helpers | Pack/unpack/accumulate with tail-safe handling; reuse one implementation across models |
| Text encoder | Shared batching for embedding/reranker; compute common prefixes once |
| Cross-request batching | Coalesce waiting jobs into a batch; never hold hardware/queue locks while submitting device work |
| Vision tower | Fuse Q/K/V reads over the same input into one matrix where possible |
| Language decoder | Shared model stack across VLM/ASR/TTS/image text encoders |
| Decode batching | A weight read serves multiple rows; cap rows per dispatch (e.g. up to 4 in MBufo) |
| CPU int8 GEMM | Small-row decode on CPU when threads exceed the NPU break-even |
| Attention | Long sequences on NPU, short CPU paths where measured faster; block/quantized KV layouts shared with GPU codecs only if validated |

Porting rules:

- **One parallel loop scheme per pipeline.** Do not mix two thread-pool/Runtime
  schemes (MBufo forbids mixing `#pragma omp` with `PoolFor` because of
  spin-wait contention and compiler flags). strixd Runner qualification should
  check for one ownership of thread pools.
- **Compiler lambda/target trap.** If a parallel-loop lambda does not inherit
  the enclosing target attribute (e.g. AVX-512/VNNI), extract the SIMD inner
  loop into a standalone static helper; verify generated code/benchmarks.
- **Deferred dispatch chaining** is legal only when **every** decode layer is
  fused (`all_fused`). Any fallback layer or non-fused/sliding-window model
  must flush before host reads or it will read stale buffer objects and emit
  corrupted output. Verify sliding-window models with multi-turn/multi-request
  runs.
- **Device dispatch bounds.** Keep per-submission buffer bindings within the
  Runner's tested driver limit (MBufo's Windows HRX path caps at 6 buffer
  objects per submission; Linux Operators must respect whatever limit the
  pinned XRT/amdxdna stack and Runner implementation test). Do not copy Windows
  UI/tray/installer plumbing into strixd.
- **Kernel asset location is Runner-owned.** NPU `.xclbin`/`.insts.bin` and
  FastFlow/external SDK assets are not part of strixd or its recipes until a
  packaging/licensing decision lands; a Runner must declare/validate its own
  asset directory and fail with a clear error when missing. Missing kernels
  are not a silent CPU/GPU fallback unless explicitly advertised.
- **Device serialization.** XDNA 2 executes kernels serially per device; an
  Engine's per-process device lock does **not** provide cross-process
  exclusivity. strixd must own cross-process NPU exclusivity (sidecar / single
  NPU Slot policy) if an NPU Runner can coexist with GPU Slots.
- **Sidecar memory check.** MBufo's NPU sidecar uses a 2 GiB safety margin
  before accepting work; a strixd Runner should report its memory requirement
  and participate in the host memory guard rather than overcommitting unified
  memory.

## 3. Strix Halo / XDNA 2 hardware and driver guardrails

Record any change with kernel version, XRT/amdxdna version, Runner revision and
measured output; these are MBufo-source notes that must be re-verified before
shipping an NPU Runner.

- **`amdxdna` runtime power management**: resuming the NPU after autosuspend
  can hang the driver. MBufo keeps `power/control` at `on` via a udev rule
  (`99-amdxdna-no-runtime-pm.rules`). Verify the host policy; strixd doctor
  should report NPU readiness read-only and never write privileged sysfs.
- **Watchdog/panic policy**: MBufo configures systemd
  `RuntimeWatchdogSec=60s` / `RebootWatchdogSec=10min` and kernel panic
  sysctls (`kernel.panic=10`, `softlockup_panic=1`, `hardlockup_panic=1`,
  `hung_task_panic=1`) for hung NPU work. Verify spelling on the target
  systemd/kernel before applying; document as host prerequisite, not an
  automatic strixd action.
- **Fused GDN variants**: keep MBufo's `gdn_1d` alternate dispatch off on
  pinned Strix Halo builds if its gated path is not re-validated; MBufo
  measured +39–56% warm-latency regression and a `hybrid.xclbin` deadlock
  pairing. This is a Runner-internal option, not a strixd Tune flag.
- **Non-fused and sliding-window VLM guard**: scope deferred chaining to
  `all_fused` and verify `attn_min_k == 0` edge handling so `lfm3-vl-2b-npu`,
  `InternVL2.5` and `GOT-OCR2` stay corruption-free.
- **Prefix cache / snapshot KV format**: keep an exact default (e.g. `f32`)
  until quantized KV snapshot parity is verified; MBufo measured snapshot sizes
  of 63.8 MiB (`f32`), 19.4 MiB (`q8`), 15.7 MiB (`k8v4`) and 11.9 MiB (`q4`)
  for one 2B model with the same output. Strixd does not choose KV quant; a
  Runner may advertise cache modes only with evidence.
- **Tokenizer/LM-head vocabulary**: pad constrained-decoding vocabularies to
  the model's true logits width when tokenizer and output head sizes differ
  (e.g. 248,077 vs 248,320 tokens) with empty/non-stop pieces; do not truncate
  or guess.
- **NPU readiness in strixd**: doctor's `npu_readiness` check is informational
  (explicit opt-in; presence is never validated) and `RunnerSupports.accel`
  (`"accel0"`) is advisory metadata. A Runner claiming NPU use must still
  publish its own live evidence and hardware gate.

## 4. Verification matrix for an NPU Runner

| Layer | Evidence required |
| --- | --- |
| Kernel/quantizer | Unit or microbench vs FP32 reference with declared cosine/max-abs tolerance |
| Head precision | Logit cosine/top-1 agreement plus end-to-end 256-token parity for the task |
| Whole model correctness | Exact transcript/OCR strings, probability deltas, or image similarity as the task dictates |
| Deferred chaining/sliding window | Clean UTF-8 across multi-turn/multi-request runs for non-fused and sliding-window models |
| Performance | Same-session PP/TG or cold/warm latency against the agreed baseline; alternating runs with output check |
| Isolation/cleanup | Isolated free port and owned PID for tests; never disturb a production port; stop only what was started |
| Device/driver health | `dmesg` / `journalctl -k` free of `amdxdna` Oops, IO page faults or D-state tasks |
| strixd integration | Recipe/Tune pins runner; `/api/v1/doctor` `npu_readiness` and `accel` metadata honest; no unsupported Tune flags |

A skip caused by a missing model/device is not a pass. "Returned 200" is not a
pass. Record metric, threshold, date, binary revision, OS/hardware and exact
command.

## 5. NPU Runner qualification checklist

- [ ] CPU/NPU split declared using the table above and cross-checked against
      measured latency; GGUF chat models not advertised as NPU without proof.
- [ ] Runner manifest declares `supports.accel = "accel0"` only when the
      package and device path require it; propositional NPU model/quant support
      aligns with verified artifact metadata.
- [ ] No mixed thread-pool usage; SIMD inner loops in standalone target helpers.
- [ ] Deferred chaining gated on all-fused layers; sliding-window edge tested.
- [ ] Native `head_dim` kernels exported; kernel build caches cleaned before
      geometry builds; kernel asset directory validation fails loud.
- [ ] Q4 paths either excluded from accuracy-sensitive models or re-validated
      with recorded cosine/end-to-end evidence.
- [ ] Memory report participates in host guard and sidecar safety margin;
      cross-process NPU exclusivity owned by strixd policy.
- [ ] Live verification matrix completed for the pinned runner build; no
      temporary diagnostic switches left on; strixd docs/recipe metadata match
      the runner's actual flags (never guess flags).
- [ ] No C++/kernel/Windows plumbing copied into strixd; attribution updated
      if new MBufo-derived docs/contracts are added.

## 6. Out of scope / not ported

- C++/HIP/NPU kernels, `.xclbin` binaries, FastFlow SDK redistribution and
  Windows HRX/MCDM/tray/vcpkg plumbing are not part of strixd. Initial NPU
  packaging and live NPU parity remain Runner-repository / hardware-gate work
  (tracked separately; no live NPU run was performed during MB-08).
