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
# Fail-closed on active systemd (#271): a failed start/restart (or
# enable/daemon-reload) is reported on stderr and fails the maintainer
# script, so installing on an unsupported host (e.g. glibc < 2.39,
# where /usr/bin/strixd cannot exec) never reports a healthy install.
# On systems without systemd (containers, LXC without systemd as PID 1,
# chroots) the script is a guarded no-op and still exits 0; a policy-rc.d
# denial is handled by deb-systemd-invoke (which exits 0).
# The $1 argument differs between deb ("configure") and rpm (instance
# count) and is ignored here.
set -u

FAILED=0

report_failure() {
  printf 'ERROR: strixd postinstall: %s\n' "$*" >&2
  FAILED=1
}

# #240: static strixd service account + subuid/subgid ranges for
# rootless container engines. Fail-soft and idempotent: sysusers
# handles the account when available, useradd/groupadd are the
# fallback, and usermod adds subordinate ranges when shadow-utils
# is present (an existing range is left intact).
if [ -f /usr/lib/sysusers.d/strixd.conf ] && command -v systemd-sysusers >/dev/null 2>&1; then
  systemd-sysusers /usr/lib/sysusers.d/strixd.conf >/dev/null 2>&1 || true
fi
if ! getent group strixd >/dev/null 2>&1 && command -v groupadd >/dev/null 2>&1; then
  groupadd --system strixd >/dev/null 2>&1 || true
fi
if ! getent passwd strixd >/dev/null 2>&1 && command -v useradd >/dev/null 2>&1; then
  useradd --system --gid strixd --home-dir /var/lib/strixd \
    --shell /usr/sbin/nologin --no-create-home strixd >/dev/null 2>&1 || true
fi
if getent passwd strixd >/dev/null 2>&1 && command -v usermod >/dev/null 2>&1; then
  usermod --add-subuids 100000-165535 --add-subgids 100000-165535 strixd \
    >/dev/null 2>&1 || true
fi

if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
  if ! systemctl daemon-reload; then
    report_failure "systemctl daemon-reload failed"
  fi
  if ! systemctl enable strixd.service; then
    report_failure "systemctl enable strixd.service failed"
  fi
  if command -v deb-systemd-invoke >/dev/null 2>&1; then
    if systemctl is-active --quiet strixd.service; then
      if ! deb-systemd-invoke restart strixd.service; then
        report_failure "deb-systemd-invoke restart strixd.service failed; the installed binary may not be executable on this host (check glibc >= 2.39 and libgcc-s1/libgcc)"
      fi
    else
      if ! deb-systemd-invoke start strixd.service; then
        report_failure "deb-systemd-invoke start strixd.service failed; the installed binary may not be executable on this host (check glibc >= 2.39 and libgcc-s1/libgcc)"
      fi
    fi
  elif systemctl is-active --quiet strixd.service; then
    if ! systemctl restart strixd.service; then
      report_failure "systemctl restart strixd.service failed; the installed binary may not be executable on this host (check glibc >= 2.39 and libgcc-s1/libgcc)"
    fi
  else
    if ! systemctl start strixd.service; then
      report_failure "systemctl start strixd.service failed; the installed binary may not be executable on this host (check glibc >= 2.39 and libgcc-s1/libgcc)"
    fi
  fi
fi

# S-46 install/upgrade failure evidence: write the doctor
# diagnosis (which names failed checks such as a missing
# /dev/kfd) beside the store DB. Run with the packaged
# service's directory settings (strixd.service), not the
# installer's env (HOME=/root would probe/write the wrong
# tree and miss /etc/strixd/config.toml). Diagnostic-report
# write failures stay fail-soft and never mask a service failure.
if command -v strixd >/dev/null 2>&1; then
  STATE_DIRECTORY=/var/lib/strixd CONFIGURATION_DIRECTORY=/etc/strixd \
    strixd doctor --write-report >/dev/null 2>&1 || true
fi

if [ "$FAILED" -ne 0 ]; then
  printf 'ERROR: strixd postinstall failed; package installation is incomplete because the systemd service did not start cleanly\n' >&2
  exit 1
fi
