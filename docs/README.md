# strixd documentation index

- [Architecture Decision Records](./adr/README.md) — canonical decisions
  (three-repo split, Rust core + embedded WebUI, shared ROCm base, budgeted
  multi-slot LRU, assignment/tune ownership, route resolution, live tune edits).
- [Implementation Prompt](./IMPLEMENTATION_PROMPT.md) — milestone brief and
  verified toolchain/upstream facts.
- [Discovery & Verification Log](./NOTES.md) — dated commands, outputs and
  deliberate decisions.
- [Strix Halo memory guard](./strix-halo-memory-guard.md) — `MemFree−CmaFree`,
  order-9 buddy checks, reserve config, doctor/load integration, gfx1151 remap
  TLB hazard.
- [Decision modality contract](./DECISION_CONTRACT.md) — `strixd.decision.v1`
  request/response contract for `POST /v1/systemone` and `POST /v1/classify`,
  supported schema subset and fail-closed `502` behavior.
- [Cache contracts](./cache-contracts.md) — component identity/capability
  schema, `supports.prompt_cache`, retention/eviction policy + events, disk
  manifest checksum/fsync/no-replace invariants, verified gufo 0.45 flags.
- [Lossless speculation contract](./lossless-speculation.md) — greedy exactness,
  sampled proposal distribution invariants, draft-plan verification and live
  qualification checklist.
- [NPU heterogeneous playbook](./npu-heterogeneous-playbook.md) — Linux Strix
  Halo CPU+NPU split, guardrails and Runner qualification checklist (MBufo MIT
  attribution).
- [Third-party notices](../THIRD_PARTY_NOTICES.md) — copied/adapted source
  attribution.
