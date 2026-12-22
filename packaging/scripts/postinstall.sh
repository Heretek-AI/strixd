#!/bin/sh
# strixd postinstall (S-17, deb postinst / rpm %post).
#
# Enables the system service and leaves it running, so a fresh
# install reaches `systemctl is-active strixd` with zero manual
# steps. On upgrade a running service is restarted onto the new
# binary (try-restart); a service the operator stopped is started
# again by this script — that is the documented fresh-install
# behavior of this package.
#
# Fail-soft by contract: idempotent, and on systems without
# systemd (containers, LXC without systemd as PID 1, chroots) it
# does nothing and still exits 0 — a packaging script must never
# fail the package install. The $1 argument differs between deb
# ("configure") and rpm (instance count) and is ignored here.
set -u

if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
  systemctl daemon-reload || true
  systemctl enable strixd.service || true
  systemctl try-restart strixd.service || true
  if ! systemctl is-active --quiet strixd.service; then
    systemctl start strixd.service || true
  fi
fi

exit 0
