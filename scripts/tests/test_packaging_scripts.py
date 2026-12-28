#!/usr/bin/env python3
"""Behavioural tests for packaging lifecycle scripts (PB-12 / F-E-09).

Runs ``packaging/scripts/postremove.sh`` against a temporary root via the
test-only STRIXD_ROOT prefix (production leaves it empty and disables the
host systemctl path), asserting the purge vs remove contract and the
signed-bootstrap APT repository residue cleanup.
"""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
POSTREMOVE = REPO_ROOT / "packaging" / "scripts" / "postremove.sh"
POSTINSTALL = REPO_ROOT / "packaging" / "scripts" / "postinstall.sh"
PREREMOVE = REPO_ROOT / "packaging" / "scripts" / "preremove.sh"
FRESH_TEST = REPO_ROOT / "scripts" / "fresh-test.sh"
NFPM = REPO_ROOT / "packaging" / "nfpm.yaml"
LICENSE = REPO_ROOT / "LICENSE"


def write_shim(directory: Path, name: str, body: str) -> None:
    path = directory / name
    path.write_text("#!/bin/sh\n" + body, encoding="utf-8")
    path.chmod(0o755)


class PostremovePurgeContractTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.files = [
            self.root / "var/lib/strixd/strixd.db",
            self.root / "etc/strixd/config.toml",
            self.root / "etc/apt/sources.list.d/strixd-nightly.list",
            self.root / "etc/apt/keyrings/strixd-nightly.gpg",
        ]
        for path in self.files:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("fixture\n", encoding="utf-8")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def run_postremove(self, action: str) -> None:
        env = dict(os.environ, STRIXD_ROOT=str(self.root))
        subprocess.run(
            ["sh", str(POSTREMOVE), action],
            check=True,
            env=env,
            capture_output=True,
            text=True,
        )

    def test_purge_removes_state_config_and_bootstrap_apt_repo_files(self) -> None:
        self.run_postremove("purge")
        for path in self.files:
            self.assertFalse(path.exists(), f"purge left residue: {path}")

    def test_remove_keeps_operator_data_and_apt_repo_files(self) -> None:
        self.run_postremove("remove")
        for path in self.files:
            self.assertTrue(path.exists(), f"remove must preserve: {path}")

    def test_fresh_test_watches_bootstrap_apt_repo_files(self) -> None:
        script = FRESH_TEST.read_text(encoding="utf-8")
        for watched in (
            "/etc/apt/sources.list.d/strixd-nightly.list",
            "/etc/apt/keyrings/strixd-nightly.gpg",
        ):
            self.assertIn(watched, script, f"fresh-test residue guard missing {watched}")


class RuntimeDependencyAndMaintainerScriptTests(unittest.TestCase):
    def _shim_env(self, tmp: Path, *, start_rc: int, log: Path) -> dict[str, str]:
        bin_dir = tmp / "bin"
        bin_dir.mkdir()
        write_shim(
            bin_dir,
            "systemctl",
            'echo "systemctl $*" >> "$STRIXD_TEST_LOG"\n'
            'case "$1" in is-active) exit 1 ;; esac\n'
            "exit 0\n",
        )
        write_shim(
            bin_dir,
            "deb-systemd-invoke",
            'echo "deb-systemd-invoke $*" >> "$STRIXD_TEST_LOG"\n'
            f"exit {start_rc}\n",
        )
        write_shim(bin_dir, "strixd", 'echo "doctor $*" >> "$STRIXD_TEST_LOG"\nexit 0\n')
        return {
            **os.environ,
            "PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
            "STRIXD_TEST_LOG": str(log),
        }

    def test_postinstall_fails_loud_when_service_start_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_name:
            tmp = Path(tmp_name)
            log = tmp / "calls.log"
            env = self._shim_env(tmp, start_rc=1, log=log)
            result = subprocess.run(
                ["sh", str(POSTINSTALL), "configure"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            calls = log.read_text(encoding="utf-8")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("ERROR", result.stderr)
        self.assertIn("start", result.stderr.lower())
        self.assertIn("deb-systemd-invoke start strixd.service", calls)

    def test_postinstall_succeeds_when_service_start_succeeds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_name:
            tmp = Path(tmp_name)
            log = tmp / "calls.log"
            env = self._shim_env(tmp, start_rc=0, log=log)
            result = subprocess.run(
                ["sh", str(POSTINSTALL), "configure"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_preremove_fails_loud_when_service_stop_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_name:
            tmp = Path(tmp_name)
            log = tmp / "calls.log"
            env = self._shim_env(tmp, start_rc=1, log=log)
            result = subprocess.run(
                ["sh", str(PREREMOVE), "remove"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            calls = log.read_text(encoding="utf-8")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("ERROR", result.stderr)
        self.assertIn("stop", result.stderr.lower())
        self.assertIn("deb-systemd-invoke stop strixd.service", calls)

    def test_nfpm_manifest_declares_deb_and_rpm_runtime_dependencies(self) -> None:
        manifest = NFPM.read_text(encoding="utf-8")
        for needle in (
            "libc6 (>= 2.39)",
            "libgcc-s1",
            "glibc >= 2.39",
            "libgcc",
        ):
            self.assertIn(needle, manifest)
        self.assertIn("  deb:\n    depends:", manifest)
        self.assertIn("  rpm:\n    depends:", manifest)

    def test_package_contents_ci_asserts_runtime_dependencies(self) -> None:
        ci = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        for needle in (
            "Depends:",
            "libc6 (>= 2.39)",
            "libgcc-s1",
            "glibc >= 2.39",
            "libgcc",
        ):
            self.assertIn(needle, ci)


class LicenseAndNoticesPackagingTests(unittest.TestCase):
    def test_root_license_is_canonical_apache_2_0(self) -> None:
        self.assertTrue(LICENSE.is_file(), "repository root LICENSE missing")
        text = LICENSE.read_text(encoding="utf-8")
        for needle in (
            "Apache License",
            "Version 2.0, January 2004",
            "TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION",
            "END OF TERMS AND CONDITIONS",
            "APPENDIX: How to apply the Apache License to your work.",
        ):
            self.assertIn(needle, text)
        self.assertIn('license = "Apache-2.0"', (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8"))

    def test_nfpm_manifest_ships_license_and_third_party_notices(self) -> None:
        manifest = NFPM.read_text(encoding="utf-8")
        for src in (
            "src: ./LICENSE",
            "src: ./THIRD_PARTY_NOTICES.md",
            "src: ./licenses/MBufo-MIT.txt",
        ):
            self.assertIn(src, manifest)
        for dst in (
            "/usr/share/doc/strixd/LICENSE",
            "/usr/share/doc/strixd/THIRD_PARTY_NOTICES.md",
            "/usr/share/doc/strixd/licenses/MBufo-MIT.txt",
        ):
            self.assertIn(dst, manifest)
        self.assertIn('license: "Apache-2.0"', manifest)

    def test_package_contents_ci_asserts_license_and_notice_paths(self) -> None:
        ci = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        for rel in (
            "./usr/share/doc/strixd/LICENSE",
            "./usr/share/doc/strixd/THIRD_PARTY_NOTICES.md",
            "./usr/share/doc/strixd/licenses/MBufo-MIT.txt",
        ):
            self.assertIn(rel, ci)
        for rel in (
            "/usr/share/doc/strixd/LICENSE",
            "/usr/share/doc/strixd/THIRD_PARTY_NOTICES.md",
            "/usr/share/doc/strixd/licenses/MBufo-MIT.txt",
        ):
            self.assertIn(rel, ci)

    def test_release_check_package_gate_asserts_license_and_notice_paths(self) -> None:
        script = (REPO_ROOT / "scripts" / "release-check.sh").read_text(encoding="utf-8")
        for rel in (
            "usr/share/doc/strixd/LICENSE",
            "usr/share/doc/strixd/THIRD_PARTY_NOTICES.md",
            "usr/share/doc/strixd/licenses/MBufo-MIT.txt",
        ):
            self.assertIn(rel, script)


if __name__ == "__main__":
    unittest.main()
