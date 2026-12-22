#!/bin/sh
# strixd postremove (S-17, deb postrm / rpm %postun).
#
# On FINAL removal only (same $1 conventions as preremove.sh:
# deb "remove"/"purge", rpm 0; upgrades are no-ops), clean up any
# enablement symlink a removal may have left and reload systemd
# so the now-uninstalled unit disappears from its view.
#
# Fail-soft by contract: never fail the package transaction.
set -u

case "${1:-}" in
remove | purge | 0)
  if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    systemctl disable strixd.service || true
    systemctl daemon-reload || true
  fi
  ;;
esac

exit 0
