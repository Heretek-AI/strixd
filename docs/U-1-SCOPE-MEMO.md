# W2-13 — U-1 scope memo: NPU / multi-GPU

Status: **for owner decision — no implementation authorized by this memo until the owner picks.**
Date: 2026-12-25. Scope of this document: recommend one Wave-3 direction;
the owner picks. Read-only evidence review across `Heretek-AI/strixd`,
`strixd-runners`, `strixd-recipes`, plus Hal0 patterns at
`Hal0ai/hal0@0657c12` (fetched via `gh api …/git/trees/0657c12?recursive=1`
and file contents). Related issues: S-66 (`strixd#82`, conditional Tier C —
“NPU readiness/fit + multi-GPU enumeration”, trigger: “NPU Engine lands /
multi-GPU in scope (owner decision U-1)”, acceptance: “Presence≠validated;
advisory size never gates; two-card fixture pairing survives non-AMD card0”)
and S-61 (`strixd-runners#18`, external-image optional runner).

## 1. Context & current state

### 1.1 Single-GPU reality

**Discovery returns exactly one AMD card.** `AMD_VENDOR_ID = "0x1002"`
(`crates/strixd-sysfs/src/lib.rs:14`); `discover_amd_card`
(`crates/strixd-sysfs/src/lib.rs:105-130`) scans sorted `card*` DRM dirs,
filters on `device/vendor == 0x1002`, sorts again, and returns
`candidates.into_iter().next()` (`:125-130`). The doc comment is explicit:
“returns the first whose `device/vendor` reads `0x1002`… a non-AMD `card0`
is skipped in favour of an AMD `card1`” (`:107-110`). A second AMD card, if
present, is silently invisible to every consumer.

**Telemetry is a single-card snapshot.** `TelemetrySnapshot` is one flat
struct, no per-card list (`crates/strixd-sysfs/src/lib.rs:22-33`);
`read_telemetry` reads only the discovered card (`:189-207`, guard at
`:190-192`). `live_used_total` prefers the GTT pair, falls back to VRAM
(`:166-180`). Gateway callers read the same single snapshot
(`crates/strixd-gateway/src/api.rs:1355`,
`crates/strixd-gateway/src/lib.rs:1951`).

**The memory model is one unified-RAM pool, deliberately not per-device.**
`HostMemory` carries `MemTotal` + cgroup limit; its `gtt_total_bytes` /
`vram_total_bytes` are “carried for doctor and telemetry diagnosis only…
never summed with RAM and never folded into `live_pool_bytes`” because on
UMA/Strix Halo they overlap host RAM (`crates/strixd-sysfs/src/lib.rs:244-262`,
`live_pool_bytes()` at `:291-306` = `min(MemTotal, finite cgroup)`).
`MemoryBudget` is a single `max_bytes`/`reserve_bytes` pair
(`crates/strixd-core/src/lib.rs:145-153`) with one ceiling,
`allocatable_capped(live_pool)` (`:184-210`). That UMA invariant is the
load-bearing assumption multi-GPU discrete cards would break (§3b).

**Scheduler placement assumes one device implicitly by having no device
concept at all.** `SlotScheduler` holds one `budget`, one
`live_pool_bytes: Option<u64>`, one `host_ram_gib: Option<u64>`
(`crates/strixd-runtime/src/scheduler.rs:592-604`); admission is
`allocatable() = budget.allocatable_capped(live_pool_bytes)` (`:746-754`)
against the sum of `Slot::estimated_ram_bytes` (module docs `:1-20`).
`Slot` itself has no device/card/accel field — `id, recipe_id, engine,
state, pinned, estimated_ram_bytes, pid, last_used_at_unix_ms, stalled,
requests_*, last_ttft_ms` (`crates/strixd-core/src/lib.rs:2289-2325`).
There is no per-device queue, no `HIP_VISIBLE_DEVICES`-style env, and no
placement decision to extend — placement would be net-new (`:677-691`
documents the injected-snapshot construction only).

**Adapters pass every container the same two GPU devices and nothing
else.** Container launch adds `--device=/dev/kfd` and
`--device=/dev/dri` (`crates/strixd-runtime/src/adapters.rs:432-433` within
`finish()`, `:413-478`); no `/dev/accel/accel0` (the amdxdna node) is
passed for any engine. Native mode is plain binary + argv (`:413-423`).

**Doctor checks presence of “an AMD card”, not a validated GPU stack, and
has no NPU check at all.** `DoctorReport.amd_card: Option<String>` is
singular (`crates/strixd-sysfs/src/lib.rs:815-825`); missing AMD card and
missing `/dev/kfd` are the only two `Critical` severities (`:827-838`).
`doctor()` (`:1819-1892`) builds `amd_gpu_card` from the single discovery
(`:1828-1856`), plus `ttm_pages_limit`, `host_memory`, `dev_kfd`,
`dev_dri_render`, render-node char-device, groups, ROCm-current, container
runtime, `O_DIRECT`. `check_render_devices` (`:1278-1361`) does list
multiple `renderD*` names joined into one Pass string (`:1356-1357`), and
`check_render_node_char_device` already encodes “presence is not usability”
for render nodes (`:1395-1400`) — but nothing enumerates cards by device,
reads `/sys/class/accel`, firmware, XRT, IOMMU cmdline, memlock, or fabric
clock. There is no NPU readiness surface to extend; it would be new.

### 1.2 A finding that changes the shape of option (a): Gufo already ships an NPU runtime

The `gufo` runner image already bakes a pinned XRT + amdxdna plugin
(stage 1, issue #34): XRT `06c43a7…` (2.27.0) + xdna-driver `010b7d2…`
(plugin 2.26.0), SHA-256-verified tarballs, XRT built `XRT_NPU=ON`
(`strixd-runners/runners/gufo/Dockerfile:5-17,92`, plugin `:105-125`).
Gufo’s NPU module `libgufo_npu_xrt.so` is dlopen’d on first NPU/model use
and links `xrt_coreutil` (`strixd-runners/runners/gufo/build.sh:491-499`;
smoke check `:614`). Native `.deb`/`.rpm` packages ship the module in
`lib/gufo/` but “rely on host XRT for NPU use” and declare no XRT package
dependency (`strixd-runners/docs/NOTES.md` R4 XRT bullet:641-668).

What does **not** exist anywhere in-repo: any strixd-side NPU activation
or gating. No recipe or tune mentions NPU/XDNA/XRT (`grep -ri
npu|xdna|accel|xrt strixd-recipes/recipes strixd-recipes/tunes` = 0 hits;
the three Gufo tunes carry `extra_args = []` or `["--dflash2"]`,
`strixd-recipes/tunes/gufo-*.toml`). The strixd Gufo adapter owns only
host/port/model/context flags (`GUFO_MANAGED_FLAGS`,
`crates/strixd-runtime/src/adapters.rs:674-683`; constructor `:722-733`)
and no verified Gufo NPU CLI flag/env spelling is recorded in any repo —
the activation mechanism inside Gufo is **unverified in-repo** and must be
pinned against upstream before any Wave-3 design is finalized. And per
§1.1, container mode never passes `/dev/accel/accel0`, so container Gufo
NPU cannot work as launched today.

### 1.3 Engine enum blast radius (quantified)

Canonical enum: five variants (`Libosmos, ProjectMaya, Gufo,
CrucibleStrixHalo, LlamaCpp`) + `as_str()` kebab names
(`crates/strixd-core/src/lib.rs:80-103`).

| Repo | Touch points for a new `Engine` variant |
|---|---|
| `strixd` | `grep -rn '\bEngine\b' crates --include='*.rs'` = **278 lines / 20 files** (incl. tests). Compiler-forced exhaustive matches: `Engine::as_str` (`crates/strixd-core/src/lib.rs:94-102`) and `adapter_for` (`crates/strixd-runtime/src/adapters.rs:761-771`). Pattern cost per engine: one `build_*_args` (`:549,568,599,615,629`), one owned-flags table (`:653-694`), one constructor (`:696-759`). Non-forced but intentional: `supports_native_anthropic` roster (`crates/strixd-runtime/src/lib.rs:38-52`, a `matches!`, so the compiler will not catch a missed case — the roster test must). Schema copy: `crates/strixd-core/schemas/recipe.schema.json:11-19`. Web UI engine literals are thin: 5 files / 12 lines under `web/src`. Rough: 1 variant + ~4–6 hand-written core/runtime sites, rest is test-fixture churn. |
| `strixd-runners` | `runners.json` has **6 entries / 5 engines** (`llama-cpp` × rocm+vulkan; `runners.json:17-103`). Each in-tree engine = `runners/<engine>/{Dockerfile,build.sh,nfpm.yaml}` (15 files for 5 engines) + entry + workflow matrix (`nightly-build.yml` engine cases, e.g. `:337`) + consistency/publication scripts (`scripts/check-runners-consistency.py`, `scripts/check-publication-gate.py`). A new in-tree engine is a new runner dir + entry + matrix rows + NOTES entry. `grep libosmos|llama-cpp|project-maya` over runners/schemas/scripts/tests ≈ 465 lines (mostly per-engine build scripts that a new engine replaces wholesale rather than edits). |
| `strixd-recipes` | Engine string enum duplicated in **three** places that must move together: `schemas/recipe.schema.json:11-19`, `schemas/tune.schema.json:76-78`, `scripts/validate-recipes.py:18-24` (`VALID_ENGINES`, enforced `:195-215,328-335`, plus the invariant recipe id prefix **and** directory must equal engine, `:204-215`). Content: 19 recipe TOMLs across 5 engine dirs (4/4/4/4/3) + 19 tunes. A new engine = 3 schema/validator edits + new `recipes/<engine>/` dir + at least one recipe+tune pair to be shippable. |

Net: a **new Engine variant is a three-repo, schema-bearing change**
(enum + adapter + 3 recipe-schema copies + validator + runner entry/build
+ workflows), even though the hand-written Rust is small. A **new
configuration of an existing engine** (e.g. Gufo) avoids the enum, both
recipe schemas, and the validator entirely — recipes/tunes stay
`engine = "gufo"`.

### 1.4 Hal0 patterns at `0657c12` — portable vs Hal0-specific

Fetched: `src/hal0/hardware/npu_host.py` (221 lines),
`src/hal0/slots/model_fit.py` (433 lines), ADRs 0057/0059/0003.

**Portable patterns (adopt the shape, not the facts):**

1. **Passive, per-fact tri-state readiness; presence ≠ validated.**
   Every probe returns `True | False | None` (unknown), never fabricates:
   `accel_device_backed(...) -> bool | None` (`npu_host.py:48-…`) is
   sysfs-existence only — “Passive: sysfs existence checks only, nothing
   that reaches the driver (on this hardware any driver call wakes the
   NPU from runtime suspend…)” (`:51-55`); `version_at_least(...) ->
   bool | None` returns `None` on unparseable input (`:82-…`);
   `host_readiness()` starts from the all-`None` `NPU_READINESS_NONE`
   shape (`:159-178,208-221`) and each probe fails independently to
   `None`. A stale `/dev/accel/accel0` node with no backing sysfs device
   is reported as a distinct fault, not as “present = ready”. This maps
   1:1 onto a strixd-sysfs doctor check: report firmware/XRT/cmdline/
   memlock/fclk/backing as separate tri-state facts; none of them alone
   (and mere `/dev/accel0` existence least of all) validates the NPU.
2. **Fused / per-op / unsupported trichotomy, classified from metadata,
   never refused for being slow.** `xdna_model_fit` requires arch +
   embedding length + a specific tensor type for “fused”, returns
   “per-op” (correct, slower) for anything short, and `xdna_path=None`
   only for an architecture the runner build cannot parse at all
   (`slots/model_fit.py:277-…` `XdnaFit`, `:294-305`
   `xdna_arch_unsupported`, `:306-380` `xdna_model_fit`). Only a
   *positively identified* mismatch is refused; unknown/empty is never
   judged (`:1-…` module doc, `model_runtime_mismatch`).
3. **Advisory size never gates.** The 6 GiB ceiling is explicitly
   “Advisory… Not a hardware limit… Never refuses a load”
   (`slots/model_fit.py:227,258-259` `_xdna_npu_advice` returns
   `(npu_ok, npu_note)` separate from `xdna_path:251-275`). Size and
   encoder-vs-textgen heuristics hide/note in pickers; they do not block
   loading. Strixd analogue: any NPU size/context advice stays out of
   scheduler admission (which already treats estimates as estimates,
   `scheduler.rs:8-11`).
4. **Optional, explicit-only tier; pinned kernels in the image, not
   per-host builds; correctness knobs baked in, not operator-tunable.**
   ADR-0057 decision 1–3: the xdna runner is opt-in, “not returned by
   `runner_for_backend` unless a profile or slot names it explicitly”,
   kernels/toolchain pinned and baked at image build, and the
   correctness-critical env default is set in the image ahead of profile
   flags. (Strixd-runners already follows the baked-pin half of this for
   Gufo’s XRT, §1.2.)
5. **One-device conflict is a load-time refusal with an operator
   opt-in, traffic never triggers it.** ADR-0059: per-op xdna vs the FLM
   anchor mutually exclude (second load fails `EINVAL` on hardware);
   refusal is `409 slot.npu_conflict` → slot back to OFFLINE, with an
   explicit `unload_npu_holder` opt-in; dispatcher traffic never unloads.
   Portable shape: if two strixd NPU lanes ever share one XDNA2, refusal
   + explicit opt-in beats warn-and-crash-loop. (Strixd today has at
   most one candidate NPU lane — Gufo — so this is a design constraint
   to record, not machinery to build now. Hal0 itself notes “two xdna
   slots at once are untested”, ADR-0059 open points.)

**Hal0-specific (do not import):** the FLM closed-engine trio and its
anchor/shadows (ADR-0003/0059); Tether `ggml-xdna` fork pins
(`mlir_aie==1.4.3`, `llvm-aie==22.0.0.2026090701+…`, `GGML_XDNA_*`
knobs, `GLU_A=0` correctness bug, Qwen3.5 fused geometry:
`qwen35` + `embedding_length 1024` + `blk.0.ssm_out.weight` Q5_K);
firmware ≥1.1.2.65 / XRT 2.25.0 floors (Gufo’s baked pair is XRT
2.27.0/plugin 2.26.0 — different numbers, §1.2); `iommu=pt amd_iommu=on`,
host-side `xrt-smi configure --pmode turbo`, fabric-clock guard; the
6 GiB advisory’s throughput basis. None of these facts transfer; only
the readiness/fit/advisory *separation* does.

### 1.5 External-image runner path (S-61) — what exists

`strixd-runners/docs/EXTERNAL_RUNNER_SPIKE.md` is spike-only: “Trigger
unmet: no closed/vendor Engine has been adopted… No `runners.json` entry
is added” (`:3-8`), because the core enum is closed with the five
in-tree engines (:12-19). The proposed shape when triggered (:23-61):
an additive entry with required `external_image {reference, digest:
sha256:<64 hex>}`, channels null/null; rules — digest required (tag-only
fails core + consistency validation), **never auto-selected** (default
resolution must skip it; selection requires explicit
engine+configuration or entry id), `verified` only by digest equality,
no `recipe_dir`, digest change = reviewable manifest change. Open
questions recorded (:75-82): which vendor/registry/digest source;
nightly participation; and core-owned “new Engine variant(s) vs
stringly-typed external engine ids” with a recommendation for an enum
variant per adopted vendor engine. A vendor NPU runtime (e.g. a closed
FLM-style engine) would need exactly this path **plus** a new `Engine`
variant (§1.3) **plus** device passthrough (`/dev/accel*`, §1.1) — the
spike covers the registry half only.

### 1.6 `runners.json` shape impact: where a capability gate goes

Today: every entry has `channels {nightly, verified}` (all `verified:
null` in the current file) and only the two `llama-cpp` entries carry
`supports` (`runners.json:67-71,86-90`). `RunnerSupports` has exactly
two fields, `draft_kinds` + `min_build` (`crates/strixd-core/src/lib.rs:819-832`),
validated non-empty/positive (`:834-852`), serialized between
`recipe_dir` and `channels` (`:855-867`). The runtime gate is narrow:
`select_release` (engine+configuration+channel, `crates/strixd-runtime/
src/registry.rs:106-…`) refuses only a positively-known `b<N>` below
`min_build` (`:94-145`); the runners-side publication gate rejects any
unknown `supports` keys (`scripts/check-publication-gate.py:41`
`SUPPORTS_KEYS = {"draft_kinds", "min_build"}`).

So an NPU/multi-GPU gate has no free home today; it needs a coordinated
three-repo schema addition. The natural placement, mirroring S-35:
**selection identity in `configuration`** (e.g. a Gufo entry with
`configuration: "rocm-gfx1151-npu"` — `select_release` already selects
by engine+configuration and errors `AmbiguousRunner` on duplicates,
`registry.rs:106-145`) and **capability floor in `supports`**
(e.g. additive `supports.accel` / minimum XRT/firmware fields beside
`min_build`, validated in core `RunnerSupports::validate` and in
`check-publication-gate.py` together). Runtime host readiness itself
belongs in doctor/sysfs (§1.4 pattern 1), not in the manifest — the
manifest declares what a runner **requires**, doctor reports what the
host **has**, and neither presence nor a manifest claim validates the
other. For S-61 external entries the gate is instead the
`external_image` block (§1.5) and `supports` should not be reused there.

### 1.7 Hardware availability — the binding constraint

All three repos target Strix Halo `gfx1151`
(`strixd-runners/GLOSSARY.md:3`; `rocm_base.target: "gfx1151"`,
`runners.json:4`): one integrated GPU + (on Strix Halo parts) one XDNA2
NPU. `verified` means “passed a Strix Halo hardware gate”
(`strixd-runners/GLOSSARY.md:36`), and every current entry is
`verified: null`. Per owner decision 2026-12-25, **no gfx1151 host is
available to the program right now**. Consequences, stated plainly:

- No NPU option can be hardware-validated today — not Gufo’s dlopen’d
  module, not a ggml-xdna-style fork, not a vendor runtime. Fixture
  tests can validate *code paths* (discovery, tri-state parsing,
  manifest validation, scheduling arithmetic); they cannot validate
  that an NPU loads a model, stays correct, or coexists with anything.
- Multi-GPU is worse: there is no multi-card Strix Halo configuration —
  it means discrete/multi-card hosts (different memory model, §1.1) or
  future parts the program does not own. Even fixture-level enumeration
  would be designing against a topology nobody can plug in.

Any recommendation that ignores this and schedules load-bearing NPU or
multi-GPU behaviour for Wave 3 without a hardware milestone is
recommending unverifiable work.

## 2. Options

### (a) NPU adoption

**a1 — New NPU `Engine` variant, auto-selected where present.**
Scope: full §1.3 blast radius in all three repos (enum, adapter,
owned-flags, 3 recipe-schema copies + validator, new `runners/<engine>/`
build, workflow matrix, recipes) **plus** scheduler routing that can
choose NPU placement (net-new, §1.1) **plus** doctor NPU readout.
Hardware validation: full — needs a gfx1151/XDNA2 host to prove the
runtime loads and is correct; auto-selection additionally needs
coexistence/performance evidence on that host before it may ever be a
default. Risks: auto-selection contradicts the only two precedents we
have — Hal0’s xdna is explicit-only/optional (ADR-0057 dec. 1) and
S-61’s external rule is never-auto-select (§1.5); presence≠validated
means an auto-selector would act on exactly the signal §1.4 warns
against. Largest scope, weakest justification. **S-61:** not triggered
(in-tree build, no vendor image). **S-66:** triggered in full, including
the multi-GPU enumeration acceptance item it does not need.

**a2 — Explicit-only NPU via the existing Gufo engine (no new Engine).**
Scope: (i) `strixd-sysfs` — passive tri-state NPU readiness in doctor
(accel backing, firmware, XRT, IOMMU cmdline, memlock; Hal0 pattern 1,
per-fact `bool|None`, never a driver call); (ii) `strixd-runners` — a
`gufo` `rocm-gfx1151-npu` configuration entry (§1.6) reusing the
already-baked XRT stage-1 image (§1.2), `supports` floor added in core +
publication gate together; (iii) `strixd-runtime` — container device
passthrough for `/dev/accel/accel0` gated to that configuration
(`adapters.rs:432-433` site), no scheduler device field yet (explicit
operator-chosen tune/recipe, not placement); (iv) `strixd-recipes` —
zero schema change; one Gufo tune carrying the **upstream-verified**
NPU activation (flag/env spelling to be pinned against gufo-org/gufo
first — currently unverified in-repo, §1.2). Hardware validation:
code + fixtures now; **a single gfx1151 host gate before the entry may
enter `verified`, before any recipe ships as NPU-default, and before
native-mode host-XRT requirements are documented as supported.**
Risks: Gufo’s NPU path may turn out flagless/model-dependent or
effectively unusable — that is discoverable only on hardware (or by
upstream-source verification); container passthrough and host-XRT
native split need care so “supported” is never claimed from a fixture.
**S-61:** not triggered (in-tree, digest-pinned by our own build).
**S-66:** triggered for the NPU readiness/fit half; its multi-GPU
enumeration item should be split out and deferred with (b).

**a3 — Explicit-only external vendor image (S-61 path).**
Scope: §1.5 spike implemented — core `RunnerEntry` gains optional
`external_image` (today `recipe_dir` is required,
`crates/strixd-core/src/lib.rs:855-867`, validated `:939-944`), enum
variant per §1.5’s recorded recommendation, never-auto-select in
`select_release`, consistency-gate exception, accel passthrough as in
a2. Hardware validation: the vendor image on a gfx1151 host, plus
vendor digest provenance. Risks: trigger is **unmet** — no vendor
engine is adopted or named anywhere (§1.5:12-19); building the generic
machinery before a vendor exists is speculative schema. **S-61:**
triggered only when the owner names/adopts a vendor engine. **S-66:**
NPU half applies to whichever engine lands.

### (b) Multi-GPU enumeration + budget + placement

Scope sketch: `discover_amd_cards` (plural, preserving the non-AMD
`card0` skip, S-66 acceptance) and per-card telemetry in `strixd-sysfs`;
`DoctorReport` amd_card list; **core model change** — per-device memory
pools replacing the single UMA pool (`MemoryBudget`,
`HostMemory::live_pool_bytes` invariant §1.1 breaks for discrete VRAM:
VRAM totals stop being double-counts and become real per-card budgets);
`Slot.device` field + per-pool admission/eviction in the scheduler
(net-new placement, §1.1); adapter device-selection env per engine
(spellings unverified per engine); container subset passthrough.
Hardware validation: a discrete/multi-card host that does not exist in
the program — the binding constraint (§1.7). Enumeration+doctor readout
alone is fixture-testable, but without budget/placement it is cosmetic.
Risks: highest design risk of the four options — it redesigns the
program’s central invariant (one unified-RAM budget, ADR-0004) for a
topology with no owner use-case stated (parallel slots? tensor split?
just visibility?) and no host to validate against. **S-61:** untouched.
**S-66:** its multi-GPU half is triggered; its NPU half is not.

### (c) Both (a) + (b)

Everything in a1/a2 plus everything in (b), sharing the sysfs/doctor
readout work. Scope is the sum, and the two halves have *different*
hardware triggers (one gfx1151 host vs a multi-card host that is not a
current product target), so (c) couples an achievable milestone to an
unachievable one. Risks = union of a+b. **S-66:** triggered in full —
which is precisely the problem: S-66 bundles both halves, and taking
(c) accepts the bundle uncritically. **S-61:** only if a3 is the chosen
(a) sub-option.

### (d) Defer both

Scope: none. S-61 stays a spike (`EXTERNAL_RUNNER_SPIKE.md:3-8`), S-66
stays conditional Tier C with its trigger unmet. Cost: the Gufo runner
keeps shipping a baked-but-unreachable NPU module (§1.2) — dead weight
in the image, but correctly inert: nothing claims NPU support, nothing
auto-selects, doctor makes no false claims. Risk: deferral must be an
explicit owner decision with a named re-trigger (host availability), or
it silently becomes permanent neglect of §1.2’s inconsistency.

## 3. Recommendation

**Adopt (a2) — explicit-only NPU via the existing Gufo engine, no new
`Engine` variant, no auto-selection — staged as fixture-testable code
first (sysfs tri-state doctor readout, `supports` floor, accel
passthrough, one upstream-verified Gufo NPU tune) with a hard hardware
gate: no `verified` channel, no default routing, and no “supported”
claim until a gfx1151/XDNA2 host proves the Gufo NPU path end-to-end.
Defer (b) multi-GPU entirely (split S-66 accordingly), reject a1
auto-selection, and leave a3/S-61 dormant until the owner names a
vendor engine.**

What would change this recommendation:

- **No gfx1151 host will be made available** → recommendation flips to
  (d): without the hardware gate, a2’s runtime half is unverifiable and
  only its doctor/manifest scaffolding would remain — not worth a
  three-repo schema addition on spec.
- **Upstream verification shows Gufo has no usable NPU activation**
  (no flag/env/model selection, or the module is effectively
  dormant) → a2 collapses; the honest successors are a3 (if the owner
  adopts a vendor NPU engine, triggering S-61) or (d).
- **The owner names a specific vendor/closed NPU engine** (e.g. an
  FLM-style runtime) → a3/S-61 becomes the path and a2 should not be
  built beside it.
- **The owner acquires a discrete/multi-card host and states a
  multi-GPU use-case** (not just enumeration curiosity) → (b) enters
  scope on its own trigger; (c) still does not follow automatically.

## 4. Open questions for the owner

1. Will a gfx1151/XDNA2 host be made available to the program, and on
   what timeline? (Determines a2 vs d, §3.)
2. Is Gufo’s upstream NPU activation (flag/env/schema) acceptable to
   pin as the a2 tune mechanism once verified against gufo-org/gufo —
   or is the intended NPU lane a different runtime entirely
   (ggml-xdna-style fork, closed vendor engine)? If closed/vendor:
   which engine, registry, and digest source of truth (S-61 questions,
   `EXTERNAL_RUNNER_SPIKE.md:75-82`)?
3. Should S-66 be split into an NPU-readiness issue and a multi-GPU
   enumeration issue, so the former can proceed under a2 without
   dragging in (b)?
4. For (b), if ever: what is the use-case — parallel independent slots
   per card, one model split across cards, or enumeration/visibility
   only? Each implies a different budget/placement design (§2b).
5. Does the owner accept Hal0’s advisory posture for strixd — NPU
   size/context advice shown but never gating admission (§1.4 pattern
   3) — and the explicit-only, never-auto-selected posture for any NPU
   lane (patterns 4–5)?
6. Native vs container: is host-XRT-dependent native Gufo NPU an
   acceptable supported mode, or must NPU support be container-only
   (where the pinned XRT prefix is baked, §1.2)?
