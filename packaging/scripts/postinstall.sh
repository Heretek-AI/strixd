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
# On deb installs the start/restart goes through
# deb-systemd-invoke when present: it asks /usr/sbin/policy-rc.d
# before the systemctl call, so an operator's denial is honored
# instead of bypassed by a direct systemctl start. The helper
# has no try-restart action (start|stop|restart only), so the
# upgrade branch emulates try-restart with an is-active check:
# restart when already running, start otherwise — the same end
# state systemctl try-restart + start-if-inactive produced. The
# rpm path (no helper) keeps the plain systemctl calls. Enable,
# daemon-reload, and is-active are not policy-gated starts and
# stay direct systemctl calls on both packagers.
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
  if command -v deb-systemd-invoke >/dev/null 2>&1; then
    if systemctl is-active --quiet strixd.service; then
      deb-systemd-invoke restart strixd.service || true
    else
      deb-systemd-invoke start strixd.service || true
    fi
  elif systemctl is-active --quiet strixd.service; then
    systemctl restart strixd.service || true
  else
    systemctl start strixd.service || true
  fi
fi

# S-46 install/upgrade failure evidence: write the doctor
# diagnosis (which names failed checks such as a missing
# /dev/kfd) beside the store DB. Run with the packaged
# service's directory settings (strixd.service), not the
# installer's env (HOME=/root would probe/write the wrong
# tree and miss /etc/strixd/config.toml). Fail-soft like
# everything above: a report-write failure must never fail
# the install.
if command -v strixd >/dev/null 2>&1; then
  STATE_DIRECTORY=/var/lib/strixd CONFIGURATION_DIRECTORY=/etc/strixd \
    strixd doctor --write-report >/dev/null 2>&1 || true
fi

exit 0
