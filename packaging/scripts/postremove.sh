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
# Fail-soft by contract: never fail the package transaction.
set -u

case "${1:-}" in
remove | purge | 0)
  if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    systemctl disable strixd.service || true
    systemctl daemon-reload || true
  fi
  case "${1:-}" in
  purge | 0)
    rm -rf /var/lib/strixd /etc/strixd || true
    ;;
  esac
  ;;
esac

exit 0
