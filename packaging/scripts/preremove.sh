#!/bin/sh
# strixd preremove (S-17, deb prerm / rpm %preun).
#
# On FINAL removal only, stop and disable the service while the
# unit file is still on disk. $1 differs by packager: deb passes
# the action ("remove" on removal, "upgrade" on upgrade); rpm
# passes 0 on final removal and 1 on upgrade. Upgrades must not
# stop/disable the service, so anything else is a no-op.
#
# The stop goes through deb-systemd-invoke when present (deb
# installs): it asks /usr/sbin/policy-rc.d before the systemctl
# call, so an operator's denial is honored. Disable is not a
# policy-gated start/stop action and stays a direct systemctl
# call; the rpm path keeps plain systemctl stop.
#
# Fail-soft by contract: never fail the package transaction.
set -u

case "${1:-}" in
remove | 0)
  if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    if command -v deb-systemd-invoke >/dev/null 2>&1; then
      deb-systemd-invoke stop strixd.service || true
    else
      systemctl stop strixd.service || true
    fi
    systemctl disable strixd.service || true
  fi
  ;;
esac

exit 0
