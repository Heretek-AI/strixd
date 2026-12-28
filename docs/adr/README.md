# Architecture Decision Records — index

The canonical ADR tree for the Heretek-AI program lives in
this repository (`strixd/docs/adr/`). Sibling repos
(`strixd-runners`, `strixd-recipes`) carry pointer documents
only; the numbered records themselves exist exactly once,
here, so a citation like `ADR-0003` always resolves to one
tracked file (the Hal0 shadow-tree collision is the
anti-pattern this avoids).

## Index

| ADR | Title | Status |
| --- | --- | --- |
| ADR-0001 | Three-repo split and dual native/container runtime | Accepted |
| ADR-0002 | Rust core with embedded TypeScript WebUI and blocking fallow gates | Accepted |
| ADR-0003 | Shared nightly ROCm package and OCI base layer from TheRock tarballs | Accepted |
| ADR-0004 | Budgeted multi-slot LRU lifecycle and split NVMe tier store | Accepted |
| ADR-0005 | Assignment and Tune ownership | Accepted |
| ADR-0006 | Route resolution: exactly one Assignment, no fallback | Superseded by ADR-0009 |
| ADR-0007 | Tune edits live beside the shipped values | Accepted |
| ADR-0008 | Seven-modality gateway endpoints and the `strixd.decision.v1` contract | Accepted |
| ADR-0009 | Route resolution: ordered failover chain and Route lifecycle | Accepted |

Numbering gaps are possible and permanent: ADR numbers are
**never reused**, and a skipped number stays skipped (add a
row noting the gap rather than renumbering). Next free
number: **0010**.

## Rules

- Every `ADR-NNNN` citation in tracked files must resolve
  to a file in this directory. External citations (e.g. a
  Hal0 ADR discussed as evidence) must be allowlisted
  path-scoped in `scripts/check-drift.py`; everything else
  fails CI (`check-drift.py --adr-refs`).
- Every file here must be listed in the index above.
- New ADRs start from the template below; status changes
  edit the header in place (history lives in git).

## Template

```markdown
# <Title>

Status: <Proposed|Accepted|Superseded by ADR-NNNN>
Amends: <ADR-NNNN or —>
Supersedes: <ADR-NNNN or —>

## Context

<forces, evidence, constraints>

## Decision

<what was decided>

## Consequences

<positive, negative, follow-ups>
```
