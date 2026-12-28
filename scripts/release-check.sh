#!/usr/bin/env bash
# strixd release-check --local: pre-tag rehearsal ritual (S-15, issue #40).
#
# LOCAL REHEARSAL ONLY -- not a release authorization. This script
# never creates a tag, never creates or uploads a GitHub Release,
# and never publishes anything. Passing it authorizes nothing; it
# only proves the local gates below were green at run time. The
# release workflow (.github/workflows/release.yml) is the sole
# publisher, and it re-derives policy itself.
#
# Usage:
#   bash scripts/release-check.sh [--local] [--gate-report <path>]
#
# --local is the only mode (the no-argument form is the same
# rehearsal); there is deliberately no non-local/authorizing mode.
#
# Gates, in order:
#   1. Rust: cargo fmt --check, clippy -D warnings, cargo test,
#      cargo deny check.
#   2. Python: scripts/tests unittest discover; seven-modality
#      surface gate (scripts/check-modality-surface.py, fail-closed);
#      Tier Store schema floor -- the value in
#      crates/strixd-store/src/lib.rs schema_version() must equal
#      SCHEMA_FLOOR in scripts/release-policy.py (drift fails; the
#      store is the source of truth and the script value is a
#      duplicated floor).
#   3. WebUI: bun run lint, bun test, bun run build, bun run
#      dead-code (dependencies are assumed present from the frozen
#      lockfile; no unpinned npx/bunx download).
#   4. Runner-pin readiness: when STRIXD_RUNNERS_URL is configured
#      (the env var crates/strixd-cli reads), its manifest URL must
#      be reachable. When unset this gate is SKIP-noted, not passed.
#   5. Package contents: build the nfpm .deb and assert it contains
#      /usr/bin/strixd and /usr/lib/systemd/system/strixd.service
#      (S-17 system service model) and NOT the old user unit at
#      /usr/lib/systemd/user/strixd.service.
#   6. Gate report: with --gate-report <path>, run
#      scripts/check-gate-report.py on it requiring the named smoke
#      checks (install, doctor, load-chat, unload); an unnamed or
#      all-SKIP self-asserted report fails. Without the flag this
#      gate is SKIP-noted, not passed.
#
# Strictness decision (fail-closed ritual): a MISSING REQUIRED TOOL
# (cargo, cargo-deny, python3, bun, fallow via the pinned web
# devDependency, nfpm, curl when a runners URL is configured) FAILS
# the rehearsal with an install hint -- a ritual that silently passes
# without its tools proves nothing. The two operator-supplied evidence
# gates above (runners URL configured? gate report supplied?) SKIP-note
# instead, because --local by definition cannot fabricate that evidence;
# a skip is listed in the summary and is never reported as a pass.

set -uo pipefail

FAILURES=0
SKIPS=()

info() { printf 'PASS  %s\n' "$*"; }
warn() { printf 'WARN  %s\n' "$*"; }
fail() {
  printf 'FAIL  %s\n' "$*" >&2
  FAILURES=$((FAILURES + 1))
}
skip_note() {
  printf 'SKIP  %s\n' "$*"
  SKIPS+=("$*")
}
step() { printf '\n== %s\n' "$*"; }
usage() {
  cat <<'EOF'
Usage: bash scripts/release-check.sh [--local] [--gate-report <path>]

  --local              Local rehearsal only (the only mode; default).
  --gate-report PATH   Also run scripts/check-gate-report.py on PATH.
  -h, --help           Show this help.

This script never tags, publishes, or uploads. Its final line is
always: LOCAL REHEARSAL ONLY — not a release authorization
EOF
}

LOCAL=false
GATE_REPORT=""
while [[ $# -gt 0 ]]; do
  case "$1" in
  --local)
    LOCAL=true
    shift
    ;;
  --gate-report)
    if [[ $# -lt 2 ]]; then
      printf 'ERROR: --gate-report requires a path argument\n' >&2
      exit 2
    fi
    GATE_REPORT="$2"
    shift 2
    ;;
  --gate-report=*)
    GATE_REPORT="${1#--gate-report=}"
    shift
    ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    usage >&2
    printf 'Unknown argument: %s\n' "$1" >&2
    exit 2
    ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${REPO_ROOT}" || exit 2

CHECK_TMPDIR="$(mktemp -d "${TMPDIR:-/tmp}/strixd-release-check.XXXXXX")"
# shellcheck disable=SC2329 # invoked indirectly via the EXIT trap below
cleanup() {
  rm -rf "${CHECK_TMPDIR}"
}
trap cleanup EXIT

if [[ "${LOCAL}" == true ]]; then
  warn "LOCAL rehearsal mode: publication-read-only (no tag, release, or upload will be created)"
fi

# ── 1. Rust gates ─────────────────────────────────────────────────────────────
step "1. Rust: fmt, clippy, test, cargo-deny"

if ! command -v cargo >/dev/null 2>&1; then
  fail "cargo not found -- install the Rust toolchain (see docs/IMPLEMENTATION_PROMPT.md toolchain baseline)"
else
  if cargo fmt --all -- --check; then
    info "cargo fmt --all -- --check"
  else
    fail "cargo fmt --all -- --check"
  fi
  if cargo clippy --workspace --all-targets -- -D warnings; then
    info "cargo clippy --workspace --all-targets -- -D warnings"
  else
    fail "cargo clippy --workspace --all-targets -- -D warnings"
  fi
  if cargo test --workspace; then
    info "cargo test --workspace"
  else
    fail "cargo test --workspace"
  fi
  if command -v cargo-deny >/dev/null 2>&1; then
    if cargo deny check; then
      info "cargo deny check"
    else
      fail "cargo deny check"
    fi
  else
    fail "cargo-deny not found -- install pinned 0.20.2 (SHA-256-verified steps in .github/workflows/ci.yml) or: cargo install cargo-deny --version 0.20.2 --locked"
  fi
fi

# ── 2. Python gates: unit tests + modality surface + schema floor ────────────
step "2. Python: scripts/tests + modality surface + schema floor (strixd-store schema_version)"

if ! command -v python3 >/dev/null 2>&1; then
  fail "python3 not found -- install Python 3 (scripts/tests, modality surface, and the schema-floor gate are stdlib-only python3)"
else
  if python3 -m unittest discover -s scripts/tests; then
    info "python3 -m unittest discover -s scripts/tests"
  else
    fail "python3 -m unittest discover -s scripts/tests"
  fi

  if python3 scripts/check-modality-surface.py; then
    info "python3 scripts/check-modality-surface.py"
  else
    fail "modality surface gate failed (scripts/check-modality-surface.py): seven first-class modalities must be exposed"
  fi

  if python3 - <<'PY'
import importlib.util
import re
import sys
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "release_policy", Path("scripts/release-policy.py")
)
assert spec is not None and spec.loader is not None
module = importlib.util.module_from_spec(spec)
# Register before exec: @dataclass field processing in
# release-policy.py looks up the defining module via sys.modules
# (AttributeError on Python 3.11-3.13 without this).
sys.modules[spec.name] = module
spec.loader.exec_module(module)
floor = module.SCHEMA_FLOOR

source = Path("crates/strixd-store/src/lib.rs").read_text(encoding="utf-8")
match = re.search(r"pub const fn schema_version\(\)[^{]*\{\s*(\d+)", source)
if match is None:
    print("FAIL  could not extract schema_version() from crates/strixd-store/src/lib.rs", file=sys.stderr)
    sys.exit(1)
store_value = int(match.group(1))
print(f"schema floor: scripts/release-policy.py SCHEMA_FLOOR={floor}; "
      f"crates/strixd-store/src/lib.rs schema_version()={store_value}")
if floor != store_value:
    print("FAIL  schema floor drift: release-policy.py SCHEMA_FLOOR != store schema_version()", file=sys.stderr)
    sys.exit(1)
PY
  then
    info "schema floor matches strixd-store schema_version() (crates/strixd-store/src/lib.rs)"
  else
    fail "schema floor drift between scripts/release-policy.py SCHEMA_FLOOR and crates/strixd-store/src/lib.rs schema_version()"
  fi
fi

# ── 3. WebUI gates ────────────────────────────────────────────────────────────
step "3. WebUI: bun lint, test, build, fallow (deps assumed present)"

if ! command -v bun >/dev/null 2>&1; then
  fail "bun not found -- install pinned Bun 1.4.4 (SHA-256-verified steps in .github/workflows/ci.yml)"
else
  if (cd web && bun run lint); then
    info "web: bun run lint"
  else
    fail "web: bun run lint"
  fi
  if (cd web && bun test); then
    info "web: bun test"
  else
    fail "web: bun test"
  fi
  if (cd web && bun run build); then
    info "web: bun run build"
  else
    fail "web: bun run build"
  fi
  if (cd web && bun run dead-code); then
    info "web: bun run dead-code (fallow 3.53.0 from the pinned lockfile)"
  else
    fail "web: bun run dead-code (install pinned devDependencies with bun install --frozen-lockfile --ignore-scripts)"
  fi
fi

# ── 4. Runner-pin readiness (STRIXD_RUNNERS_URL, when configured) ────────────
step "4. Runner-pin readiness (STRIXD_RUNNERS_URL)"

RUNNERS_URL="${STRIXD_RUNNERS_URL:-}"
if [[ -z "${RUNNERS_URL}" ]]; then
  skip_note "STRIXD_RUNNERS_URL is not configured; runner-pin readiness not checked (SKIP, not pass). Export STRIXD_RUNNERS_URL=<runners.json URL> to include this gate."
else
  case "${RUNNERS_URL}" in
  http://* | https://*)
    if ! command -v curl >/dev/null 2>&1; then
      fail "curl not found -- required to check the configured STRIXD_RUNNERS_URL"
    elif curl -fsSL --max-time 30 -o /dev/null "${RUNNERS_URL}"; then
      info "configured STRIXD_RUNNERS_URL is reachable"
    else
      fail "configured STRIXD_RUNNERS_URL is not reachable"
    fi
    ;;
  file://*)
    RUNNERS_PATH="${RUNNERS_URL#file://}"
    if [[ -f "${RUNNERS_PATH}" ]]; then
      info "configured STRIXD_RUNNERS_URL (file://) exists"
    else
      fail "configured STRIXD_RUNNERS_URL (file://) does not point at an existing file"
    fi
    ;;
  *)
    fail "configured STRIXD_RUNNERS_URL uses an unsupported scheme (expected http://, https://, or file://)"
    ;;
  esac
fi

# ── 5. Package contents (nfpm .deb) ───────────────────────────────────────────
step "5. Package contents: nfpm .deb contains /usr/bin/strixd, unit, notices, and runtime deps"

if ! command -v nfpm >/dev/null 2>&1; then
  fail "nfpm not found -- install pinned nfpm 2.49.2 (SHA-256-verified steps in .github/workflows/release.yml)"
else
  PKG_OK=true
  if [[ ! -x "${REPO_ROOT}/target/release/strixd" ]]; then
    if command -v cargo >/dev/null 2>&1; then
      if ! cargo build --release --locked -p strixd-cli; then
        fail "cargo build --release --locked -p strixd-cli (needed for the package-contents gate)"
        PKG_OK=false
      fi
    else
      fail "target/release/strixd is missing and cargo is unavailable to build it"
      PKG_OK=false
    fi
  fi
  if [[ "${PKG_OK}" == true ]]; then
    DEB_PATH="${CHECK_TMPDIR}/strixd-package.deb"
    if STRIXD_VERSION="${STRIXD_VERSION:-0.0.0}" nfpm pkg --config packaging/nfpm.yaml --packager deb --target "${DEB_PATH}"; then
      if STRIXD_DEB="${DEB_PATH}" python3 - <<'PY'
import io
import os
import sys
import tarfile
from pathlib import Path

# Expected paths are the ones packaging/nfpm.yaml ships (S-17
# system service model + #246 license/notice texts + #240 sysusers):
# /usr/bin/strixd, /usr/lib/systemd/system/strixd.service,
# /usr/share/doc/strixd/{LICENSE,THIRD_PARTY_NOTICES.md,
# licenses/MBufo-MIT.txt}, and /usr/lib/sysusers.d/strixd.conf. The
# pre-S-17 user unit path must NOT come back.
EXPECTED = {
    "usr/bin/strixd",
    "usr/lib/systemd/system/strixd.service",
    "usr/share/doc/strixd/LICENSE",
    "usr/share/doc/strixd/THIRD_PARTY_NOTICES.md",
    "usr/share/doc/strixd/licenses/MBufo-MIT.txt",
    "usr/lib/sysusers.d/strixd.conf",
}
FORBIDDEN = {"usr/lib/systemd/user/strixd.service"}

data = Path(os.environ["STRIXD_DEB"]).read_bytes()
if not data.startswith(b"!<arch>\n"):
    print("FAIL  built .deb is not an ar archive", file=sys.stderr)
    sys.exit(1)
members: dict[str, bytes] = {}
offset = 8
while offset + 60 <= len(data):
    header = data[offset:offset + 60]
    name = header[0:16].decode("ascii", "replace").strip().rstrip("/")
    try:
        size = int(header[48:58].decode("ascii").strip())
    except ValueError:
        break
    if name.startswith(("data.tar", "control.tar")):
        members[name] = data[offset + 60:offset + 60 + size]
    offset += 60 + size + (size % 2)
data_member = next((value for key, value in members.items() if key.startswith("data.tar")), None)
control_member = next((value for key, value in members.items() if key.startswith("control.tar")), None)
if data_member is None:
    print("FAIL  built .deb has no data.tar member", file=sys.stderr)
    sys.exit(1)
with tarfile.open(fileobj=io.BytesIO(data_member), mode="r:*") as archive:
    names = {entry.name.lstrip("./") for entry in archive.getmembers()}
print("deb contents: " + ", ".join(sorted(names)))
missing = sorted(EXPECTED - names)
if missing:
    print(f"FAIL  built .deb is missing expected paths: {missing}", file=sys.stderr)
    sys.exit(1)
forbidden = sorted(FORBIDDEN & names)
if forbidden:
    print(f"FAIL  built .deb still ships the pre-S-17 user unit path(s): {forbidden}", file=sys.stderr)
    sys.exit(1)
if control_member is None:
    print("FAIL  built .deb has no control.tar member", file=sys.stderr)
    sys.exit(1)
with tarfile.open(fileobj=io.BytesIO(control_member), mode="r:*") as archive:
    control_entry = archive.extractfile("./control")
    control = control_entry.read().decode("utf-8", "replace") if control_entry else ""
depends_lines = [line for line in control.splitlines() if line.startswith("Depends:")]
if not depends_lines:
    print("FAIL  built .deb control has no Depends: field", file=sys.stderr)
    sys.exit(1)
depends = " ".join(depends_lines)
for requirement in ("libc6 (>= 2.39)", "libgcc-s1"):
    if requirement not in depends:
        print(f"FAIL  built .deb Depends missing {requirement!r}: {depends}", file=sys.stderr)
        sys.exit(1)
print(f"deb Depends: {depends}")
PY
      then
        info "nfpm .deb contains /usr/bin/strixd, systemd system unit, LICENSE/THIRD_PARTY_NOTICES/license texts, sysusers fragment, and libc6>=2.39/libgcc-s1 deps (no user unit)"
      else
        fail "nfpm .deb package contents (see packaging/nfpm.yaml)"
      fi
    else
      fail "nfpm pkg --config packaging/nfpm.yaml --packager deb"
    fi
  fi
fi

# ── 6. Gate report (only with --gate-report) ──────────────────────────────────
step "6. Gate report freshness/coherence (--gate-report)"

if [[ -z "${GATE_REPORT}" ]]; then
  skip_note "no --gate-report <path> supplied; gate-report gate not run (SKIP, not pass). Pass --gate-report to check a fresh coherent report."
elif ! command -v python3 >/dev/null 2>&1; then
  fail "python3 not found -- required to run scripts/check-gate-report.py"
elif python3 scripts/check-gate-report.py "${GATE_REPORT}" \
  --require install --require doctor --require load-chat --require unload; then
  info "gate report accepted: python3 scripts/check-gate-report.py ${GATE_REPORT} --require install --require doctor --require load-chat --require unload"
else
  fail "gate report rejected: python3 scripts/check-gate-report.py ${GATE_REPORT} --require install --require doctor --require load-chat --require unload"
fi

# ── Summary ───────────────────────────────────────────────────────────────────
printf '\n'
if [[ "${#SKIPS[@]}" -gt 0 ]]; then
  printf 'Skipped (not passed):\n'
  for skip in "${SKIPS[@]}"; do
    printf '  SKIP  %s\n' "${skip}"
  done
fi
if [[ "${FAILURES}" -eq 0 ]]; then
  info "release-check --local: every executed gate passed"
  printf 'LOCAL REHEARSAL ONLY — not a release authorization\n'
  exit 0
fi
printf 'release-check --local FAILED: %d gate(s) failed\n' "${FAILURES}" >&2
printf 'LOCAL REHEARSAL ONLY — not a release authorization\n'
exit 1
