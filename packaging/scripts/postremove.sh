#!/bin/sh
# strixd postremove (S-17, deb postrm / rpm %postun).
#
# On FINAL removal only (same $1 conventions as preremove.sh:
# deb "remove"/"purge", rpm 0; upgrades are no-ops), clean up any
# enablement symlink a removal may have left and reload systemd
# so the now-uninstalled unit disappears from its view.
#
# Purge vs remove (W2-11 rehearsal finding, S-44 zero-residue
# contract): deb "purge" and rpm erase (0) also remove the state
# and configuration directories (/var/lib/strixd,
# /etc/strixd — the unit's StateDirectory/ConfigurationDirectory,
# including the postinstall install-report and the store DB).
# Plain deb "remove" keeps them, so a reinstall preserves
# operator data; purge is the operator's explicit "delete
# everything" and must leave nothing behind.
#
# The signed bootstrap (strixd-runners install.sh) also creates
# /etc/apt/sources.list.d/strixd-nightly.list and
# /etc/apt/keyrings/strixd-nightly.gpg. Purge removes those too once
# no strixd-runner-* packages remain, so an uninstall leaves no apt
# repository residue; a remaining runner package keeps the repo
# usable for updates. STRIXD_ROOT is a test-only prefix (empty in
# production) that also disables host systemctl side effects.
#
# Fail-soft by contract: never fail the package transaction.
set -u

ROOT="${STRIXD_ROOT:-}"
STATE_DIR="${ROOT}/var/lib/strixd"
CONFIG_DIR="${ROOT}/etc/strixd"
APT_LIST="${ROOT}/etc/apt/sources.list.d/strixd-nightly.list"
APT_KEYRING="${ROOT}/etc/apt/keyrings/strixd-nightly.gpg"

case "${1:-}" in
remove | purge | 0)
  if [ -z "$ROOT" ] && command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    systemctl disable strixd.service || true
    systemctl daemon-reload || true
  fi
  case "${1:-}" in
  purge | 0)
    rm -rf "$STATE_DIR" "$CONFIG_DIR" || true
    # #240: purge also removes the static service account and its
    # subordinate-ID ranges (never touched for a plain remove).
    if [ -z "$ROOT" ]; then
      if command -v userdel >/dev/null 2>&1 && getent passwd strixd >/dev/null 2>&1; then
        userdel --system strixd >/dev/null 2>&1 || true
      fi
      if [ -f /etc/subuid ]; then
        sed -i '/^strixd:/d' /etc/subuid || true
      fi
      if [ -f /etc/subgid ]; then
        sed -i '/^strixd:/d' /etc/subgid || true
      fi
    fi
    runners_installed=false
    if [ -z "$ROOT" ] && command -v dpkg-query >/dev/null 2>&1; then
      if dpkg-query -W -f='${Status}\n' 'strixd-runner-*' 2>/dev/null | grep -q '^install ok installed'; then
        runners_installed=true
      fi
    fi
    if [ "$runners_installed" = false ]; then
      rm -f "$APT_LIST" "$APT_KEYRING" || true
    fi
    ;;
  esac
  ;;
esac

exit 0
