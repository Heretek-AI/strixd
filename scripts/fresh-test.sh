#!/usr/bin/env bash
# Disposable-box release gate (S-44): install -> doctor ->
# upgrade -> rollback -> purge on a throwaway machine/container,
# asserting zero residue afterwards.
#
# Usage (on the disposable target, as root):
#   fresh-test.sh --deb <path.deb> [--prev-deb <path.deb>]
#                 [--state-dir <dir>] [--api http://127.0.0.1:PORT]
#
# Flow:
#   1. install --deb (postinstall writes install-report.json)
#   2. strixd doctor --json must parse (install_ok)
#   3. start the service (or binary) and run hw-smoke.py (smoke_ok)
#   4. upgrade: install the same/other deb again (upgrade_ok)
#   5. rollback: reinstall --prev-deb when given (rollback_ok;
#      skipped-ok when no previous package is supplied)
#   6. purge: remove the package, then assert no residue remains
#      under the watched paths (config/state/unit/user dirs)
#
# Output: one JSON line
#   {"install_ok":bool,"smoke_ok":bool,"upgrade_ok":bool,
#    "rollback_ok":bool,"residue":[paths...]}
# Exit 0 iff install/smoke/upgrade/rollback pass and residue is
# empty. CI-lab only: never run against a live container/host —
# point it at a disposable VM/container and destroy it after.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
DEB=""
PREV_DEB=""
STATE_DIR="${STATE_DIR:-/var/lib/strixd}"
API="${STRIXD_API_URL:-http://127.0.0.1:8080}"
TIMEOUT_SECS=180

usage() {
  cat >&2 <<'EOF'
Usage: fresh-test.sh --deb <path.deb> [--prev-deb <path.deb>]
                      [--state-dir <dir>] [--api <url>]
EOF
}

die_usage() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 2
}

while [[ "$#" -gt 0 ]]; do
  case "$1" in
  --deb)
    [[ "$#" -ge 2 ]] || die_usage "--deb needs a value"
    DEB="$2"; shift 2
    ;;
  --prev-deb)
    [[ "$#" -ge 2 ]] || die_usage "--prev-deb needs a value"
    PREV_DEB="$2"; shift 2
    ;;
  --state-dir)
    [[ "$#" -ge 2 ]] || die_usage "--state-dir needs a value"
    STATE_DIR="$2"; shift 2
    ;;
  --api)
    [[ "$#" -ge 2 ]] || die_usage "--api needs a value"
    API="$2"; shift 2
    ;;
  -h | --help)
    usage; exit 0
    ;;
  *)
    echo "ERROR: unknown argument: $1" >&2; exit 2
    ;;
  esac
done

[[ -n "$DEB" ]] || die_usage "--deb is required"
[[ -f "$DEB" ]] || die_usage "--deb not found: $DEB"
if [[ -n "$PREV_DEB" && ! -f "$PREV_DEB" ]]; then
  die_usage "--prev-deb not found: $PREV_DEB"
fi

# Watched residue paths (S-44): config, state, unit files, user dir.
WATCHED_PATHS=(
  "/etc/strixd"
  "$STATE_DIR"
  "/etc/systemd/system/strixd.service"
  "/usr/lib/systemd/system/strixd.service"
  "/usr/lib/systemd/user/strixd.service"
  "/usr/lib/sysusers.d/strixd.conf"
  "/usr/bin/strixd"
  "/home/strixd"
  "/etc/apt/sources.list.d/strixd-nightly.list"
  "/etc/apt/keyrings/strixd-nightly.gpg"
)

install_ok=false
smoke_ok=false
upgrade_ok=false
rollback_ok=false

emit_report() {
  local residue_json
  residue_json="$(printf '%s\n' "${RESIDUE[@]:-}" | jq -R . | jq -sc .)"
  printf '{"install_ok":%s,"smoke_ok":%s,"upgrade_ok":%s,"rollback_ok":%s,"residue":%s}\n' \
    "$install_ok" "$smoke_ok" "$upgrade_ok" "$rollback_ok" "$residue_json"
}

RESIDUE=()

# --- 1+2. install + doctor ---
if dpkg -i "$DEB" >/dev/null 2>&1 && strixd doctor --json >/dev/null 2>&1; then
  install_ok=true
fi

# --- 3. smoke (service already started by postinstall when systemd
# ---    is PID 1; otherwise start the binary briefly) ---
SMOKE_PID=""
cleanup_smoke() {
  if [[ -n "$SMOKE_PID" ]]; then
    kill "$SMOKE_PID" 2>/dev/null || true
    wait "$SMOKE_PID" 2>/dev/null || true
  fi
}
trap cleanup_smoke EXIT
if [[ "$install_ok" == true ]]; then
  if ! curl -fsS --max-time 3 "$API/healthz" >/dev/null 2>&1; then
    strixd serve >/dev/null 2>&1 &
    SMOKE_PID=$!
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      curl -fsS --max-time 3 "$API/healthz" >/dev/null 2>&1 && break
      sleep 1
    done
  fi
  if python3 "$SCRIPT_DIR/hw-smoke.py" --api "$API" \
    --timeout-secs "$TIMEOUT_SECS" >/dev/null 2>&1; then
    smoke_ok=true
  fi
  cleanup_smoke
  SMOKE_PID=""
  trap - EXIT
fi

# --- 4. upgrade (reinstall same package: idempotent upgrade) ---
if dpkg -i "$DEB" >/dev/null 2>&1; then
  upgrade_ok=true
fi

# --- 5. rollback ---
if [[ -n "$PREV_DEB" ]]; then
  if dpkg -i "$PREV_DEB" >/dev/null 2>&1; then
    rollback_ok=true
  fi
else
  rollback_ok=true
fi

# --- 6. purge + residue assertion ---
dpkg -P strixd >/dev/null 2>&1 || apt-get purge -y strixd >/dev/null 2>&1 || true
systemctl daemon-reload >/dev/null 2>&1 || true
for watched in "${WATCHED_PATHS[@]}"; do
  if [[ -e "$watched" ]]; then
    RESIDUE+=("$watched")
  fi
done

emit_report
if [[ "$install_ok" == true && "$smoke_ok" == true &&
  "$upgrade_ok" == true && "$rollback_ok" == true &&
  "${#RESIDUE[@]}" -eq 0 ]]; then
  exit 0
fi
exit 1
