#!/bin/sh
# strixd preremove (S-17, deb prerm / rpm %preun).
#
# On FINAL removal only, stop and disable the service while the
# unit file is still on disk. $1 differs by packager: deb passes
# the action ("remove" on removal, "upgrade" on upgrade); rpm
# passes 0 on final removal and 1 on upgrade. Upgrades must not
# stop/disable the service, so anything else is a no-op.
#
# Fail-soft by contract: never fail the package transaction.
set -u

case "${1:-}" in
remove | 0)
  if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    systemctl stop strixd.service || true
    systemctl disable strixd.service || true
  fi
  ;;
esac

exit 0
