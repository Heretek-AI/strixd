# Lossless speculation and draft-plan verification contract

Status: contract + runner qualification criteria (MB-08). Adapted from MBufo
`src/core/speculative/draft_plan.hpp`, `draft_backend.hpp`,
`docs/NEW_ENGINE_GUIDE.md` and `docs/CLI.md` at commit
`235c2736e5a3eb2a1a9e14245f09733e7db81d3b3` (MIT; see
[`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md) and
[`licenses/MBufo-MIT.txt`](../licenses/MBufo-MIT.txt)).

strixd owns no draft backend or verifier kernel. This design contract defines
what any Runner advertising speculative draft kinds (`supports.draft_kinds`)
must satisfy, and what strixd may honestly display. It is intentionally
separate from the gateway's request forwarding: the gateway must not alter
sampling defaults to make speculation look better.

## Two acceptance policies

- **Greedy (temperature 0 / argmax)**: speculative output must be token-for-token
  identical to plain autoregressive decode for the same model, prompt and
  numeric execution path. Any divergence is a spec failure, not a quality
  tolerance.
- **Sampled (temperature > 0)**: speculative decoding must preserve the target
  model's sampling distribution, but need not reproduce the same sequence as an
  autoregressive run with the same seed. Losslessness is a distribution parity
  requirement, not sequence identity.

Gate declaration on evidence: a Runner may advertise a draft kind only after
both greedy exactness and live sampled parity checks pass for the target family
on the pinned build. A draft that does not pay for itself ships off by default.

## Draft proposal invariants

A draft backend proposes up to `max_tokens` drafts, optionally batched:

1. **Exact sampled distribution (`q`)**: `ProposeSampled` (guarded by
   `SupportsSampledProposals`) must return proposal rows describing the
   distribution actually sampled, conditional on earlier draft proposals. It
   must include the sparse candidate tokens and probabilities needed for
   lossless rejection sampling; probabilities need not be normalized by the
   caller only if the verifier validates normalization and rejects malformed
   rows.
2. **Never condition the proposal on its own probability**: do not sample a
   token and then discard it based on its own probability — that changes the
   reported `q` without updating it.
3. **Numeric target controls guide `q`, never constrain `p`**: target sampling
   controls (temperature, penalties, etc.) may steer the draft proposal
   distribution; they must not alter the target verification distribution.
4. **Per-request RNG**: each request owns its RNG state; batching draft
   forwards must preserve each request's proposal distribution and independent
   RNG.
5. **Capability flag**: a backend that cannot return exact sampled proposal
   rows must explicitly report `SupportsSampledProposals == false` (or the
   Runner must reject sampled speculation with that backend) instead of
   emitting approximations.
6. **Draft state**: if the draft carries state (ring KV, controller state), it
   must expose snapshot/persistence payloads when continuation caches are
   advertised, and declare required target hidden layers/session binding.
7. **Feedback**: accept/reject feedback and target context updates must not
   alter the target distribution; malformed/un-normalized sampled proposals
   and invalid candidate rows are rejected, not guessed.

## Draft plan rack/verify invariants

For joint verification of multiple sessions or chunks:

- **Prefix selection**: acceptance probabilities `reach[i][d]` are the chance
  drafts `0..d` of session `i` are all accepted, never rising with `d`; the
  plan keeps a prefix per session.
- **Budget**: choose the number of drafts per session that maximizes expected
  tokens per millisecond (`(base + sum of reach) / verify_ms(rows)`) subject to
  `max_rows`; `fixed` drafts are verified unconditionally; `verify_ms` is the
  measured cost of verifying `rows` rows (each session's anchor included).
  `PlanDrafts` in MBufo is the reference algorithm (Rust implementations should
  be ported/adapted with attribution, not copied as C++).
- **Exactness of verification**: every proposed token is verified against the
  target row-invariant decode attention; drafts reuse the existing KV store and
  do not add a new KV layout. A verification must not commit a draft token that
  the target sampler would reject under the chosen acceptance policy.
- **Batch refusal**: a merged prefill+decode or multi-session verify batch that
  cannot satisfy its preconditions must return a typed refusal with **no state
  mutated**; the scheduler then falls back to separate steps. Never repeat a
  completed advance or sample a prepared decode twice; poison a session that
  failed halfway and report the error.
- **Output gate**: apply the output gate once; mixed attention kernels already
  include it. `prefill_phase` stays false inside a batch.
- **Compare within one kernel family**: decode and prefill rows use different
  arithmetic; parity checks compare against the matching baseline.

## Qualification acceptance tests (require live Engine runs)

These checks cannot be satisfied by a mock gateway test; they are live Runner
qualification gates (report exact binary revision, model, kernel/ROCm, date):

- [ ] **Greedy exactness**: seeded greedy generation with speculation on
      matches plain autoregressive output token-for-token across short and long
      prompts, multi-turn history, tool calls and stop/EOS paths.
- [ ] **Sampled distribution parity**: fixed-seed repetition over a controlled
      prompt corpus; compare target distribution / acceptance statistics with
      draft on vs off, and validate proposal-row normalization and candidate
      bounds under failure injection. Define the statistical test and margin in
      the qualification report rather than claiming parity from one run.
- [ ] **Acceptance and speed**: record acceptance rate, draft tokens proposed
      and accepted, verification steps, and end-to-end wall time / tokens per
      second on the real workload; compare alternating runs with the same
      output checks.
- [ ] **State boundaries**: continuation cache restore + speculation replay
      preserves output distribution and does not reuse draft state across
      incompatible boundaries.
- [ ] **Malformed/late failures**: invalid sampled rows, missing RNG state,
      draft backend failure or timeout refuse/fall back cleanly with no stale
      committed state.
- [ ] **Independent review**: no C++ verifier/kernel code was copied into
      strixd; only contract behavior and attribution docs are shared.

Until these live runs exist, strixd surfaces draft kinds as capability
metadata only and does not claim lossless acceptance parity in docs or UI.
