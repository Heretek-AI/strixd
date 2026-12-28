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
# Fail-closed on active systemd (#271): a failed stop/disable is
# reported on stderr and fails the removal instead of silently
# claiming the service was stopped. On systems without systemd the
# script is a guarded no-op and exits 0.
set -u

FAILED=0

report_failure() {
  printf 'ERROR: strixd preremove: %s\n' "$*" >&2
  FAILED=1
}

case "${1:-}" in
remove | 0)
  if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    if command -v deb-systemd-invoke >/dev/null 2>&1; then
      if ! deb-systemd-invoke stop strixd.service; then
        report_failure "deb-systemd-invoke stop strixd.service failed"
      fi
    else
      if ! systemctl stop strixd.service; then
        report_failure "systemctl stop strixd.service failed"
      fi
    fi
    if ! systemctl disable strixd.service; then
      report_failure "systemctl disable strixd.service failed"
    fi
  fi
  ;;
esac

if [ "$FAILED" -ne 0 ]; then
  printf 'ERROR: strixd preremove failed; service stop/disable did not complete cleanly\n' >&2
  exit 1
fi
exit 0
