#!/usr/bin/env python3
"""Unit tests for ``scripts/release-manifest.py`` (S-16).

Runnable with ``python3 -m unittest discover -s scripts/tests`` from
the repository root. Covers channel-file selection from S-15 policy
(including the already-current signing case and the older-line
refusal), previous-tag selection, manifest building/validation
(schema mirror), and the CLI gate spellings.
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "release-manifest.py"
POLICY_SCRIPT = REPO_ROOT / "scripts" / "release-policy.py"
SCHEMA = REPO_ROOT / "packaging" / "release-manifest.schema.json"


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


release_manifest = _load("release_manifest", SCRIPT)
release_policy = release_manifest.release_policy

DEB_BYTES = b"fake deb bytes\n"
RPM_BYTES = b"fake rpm bytes\n"
PUBLISHED_AT = "2026-12-21T12:00:00Z"


def write_assets(directory: Path, version: str) -> tuple[Path, Path]:
    deb_name, rpm_name = release_manifest.asset_filenames(version)
    deb = directory / deb_name
    rpm = directory / rpm_name
    deb.write_bytes(DEB_BYTES)
    rpm.write_bytes(RPM_BYTES)
    return deb, rpm


def build(directory: Path, tag: str, **kwargs):
    policy = release_policy.ReleasePolicy.from_tag(
        tag, current_stable=kwargs.pop("current_stable", None)
    )
    deb, rpm = write_assets(directory, policy.version)
    return release_manifest.build_manifest(
        tag=tag,
        channel_file=release_manifest.channel_file_for_policy(policy.to_dict()),
        deb_path=deb,
        rpm_path=rpm,
        upgrade_from=kwargs.pop("upgrade_from", None),
        published_at=kwargs.pop("published_at", PUBLISHED_AT),
        current_stable=policy.current_stable,
    )


class ChannelFileTests(unittest.TestCase):
    def policy_dict(self, tag, current_stable=None):
        return release_policy.ReleasePolicy.from_tag(
            tag, current_stable=current_stable
        ).to_dict()

    def test_stable_newer_moves_stable_pointer(self):
        self.assertEqual(
            release_manifest.channel_file_for_policy(
                self.policy_dict("v1.3.0", current_stable="v1.2.2")
            ),
            "stable.json",
        )

    def test_stable_already_current_is_signable(self):
        policy = self.policy_dict("v1.3.0", current_stable="v1.3.0")
        self.assertIsNone(policy["pointer"])
        self.assertEqual(policy["pointer_reason"], "already-current")
        self.assertEqual(
            release_manifest.channel_file_for_policy(policy), "stable.json"
        )

    def test_stable_older_line_has_no_manifest(self):
        policy = self.policy_dict("v1.2.4", current_stable="v1.3.0")
        self.assertEqual(policy["pointer_reason"], "older-line")
        self.assertIsNone(release_manifest.channel_file_for_policy(policy))

    def test_preview_is_nightly_channel(self):
        self.assertEqual(
            release_manifest.channel_file_for_policy(self.policy_dict("v1.4.0-rc.1")),
            "nightly.json",
        )

    def test_unknown_channel_rejected(self):
        with self.assertRaises(release_manifest.ManifestError):
            release_manifest.channel_file_for_policy({"channel": "bogus"})


class PreviousTagTests(unittest.TestCase):
    # Predecessor selection is creation-order based: the lists are
    # `gh release list` output (newest-created first) and the
    # predecessor is the first eligible tag created BEFORE the
    # target. The boundary is fixed at the target's creation, so a
    # backport published afterwards cannot change the predecessor
    # of an already-signed release on redispatch (S-16 review).

    def test_previous_stable_skips_backport_created_after_target(self):
        # v1.2.3 (backport) was created after v1.3.0; version-order
        # selection would now pick it and break redispatch identity.
        tags = ["v1.2.3", "v1.3.0", "v1.2.2"]
        self.assertEqual(release_manifest.previous_stable_tag("v1.3.0", tags), "v1.2.2")

    def test_previous_stable_skips_previews_and_junk_after_boundary(self):
        tags = ["v1.3.0", "v2.0.0-rc.1", "junk", "v1.2.10", "v1.2.2"]
        self.assertEqual(
            release_manifest.previous_stable_tag("v1.3.0", tags), "v1.2.10"
        )

    def test_previous_stable_none_when_no_older_created(self):
        self.assertIsNone(release_manifest.previous_stable_tag("v0.1.0", ["v0.1.0"]))

    def test_previous_stable_none_when_target_absent(self):
        # Without the target in the list the creation boundary
        # cannot be established; fail closed to None.
        self.assertIsNone(release_manifest.previous_stable_tag("v1.3.0", ["v1.2.2"]))

    def test_previous_preview_skips_newer_created_after_target(self):
        # Regression (S-16 review): rc.2 was created after rc.1, so
        # it must not be rc.1's predecessor.
        tags = ["v1.4.0-rc.2", "v1.4.0-rc.1", "v1.4.0-alpha.3"]
        self.assertEqual(
            release_manifest.previous_preview_tag("v1.4.0-rc.1", tags),
            "v1.4.0-alpha.3",
        )

    def test_previous_preview_uses_creation_order(self):
        tags = ["v1.4.0-rc.2", "v1.4.0-rc.1", "v1.3.0"]
        self.assertEqual(
            release_manifest.previous_preview_tag("v1.4.0-rc.2", tags),
            "v1.4.0-rc.1",
        )
        self.assertIsNone(
            release_manifest.previous_preview_tag("v1.4.0-rc.1", ["v1.4.0-rc.1"])
        )

    def test_previous_preview_none_when_target_absent(self):
        self.assertIsNone(
            release_manifest.previous_preview_tag("v1.4.0-rc.1", ["v1.4.0-rc.2"])
        )


class BuildManifestTests(unittest.TestCase):
    def test_stable_manifest_fields(self):
        with tempfile.TemporaryDirectory() as tmp:
            manifest = build(
                Path(tmp),
                "v1.2.3",
                current_stable="v1.2.2",
                upgrade_from="v1.2.2",
            )
        self.assertEqual(manifest["schema_version"], 1)
        self.assertEqual(manifest["version"], "v1.2.3")
        self.assertEqual(manifest["channel"], "stable")
        self.assertEqual(
            manifest["url_deb"],
            release_manifest.release_url("v1.2.3", "strixd_1.2.3_amd64.deb"),
        )
        self.assertEqual(
            manifest["url_rpm"],
            release_manifest.release_url("v1.2.3", "strixd_1.2.3-1.x86_64.rpm"),
        )
        self.assertEqual(manifest["sha256_deb"], hashlib.sha256(DEB_BYTES).hexdigest())
        self.assertEqual(manifest["sha256_rpm"], hashlib.sha256(RPM_BYTES).hexdigest())
        self.assertEqual(manifest["signer_identity"], release_manifest.SIGNER_IDENTITY)
        self.assertEqual(
            manifest["signer_identity"],
            "https://github.com/Heretek-AI/strixd/.github/workflows/release.yml@refs/heads/main",
        )
        self.assertEqual(
            manifest["signer_issuer"],
            "https://token.actions.githubusercontent.com",
        )
        self.assertEqual(manifest["min_schema_version"], release_manifest.SCHEMA_FLOOR)
        self.assertEqual(manifest["upgrade_from"], "v1.2.2")
        self.assertEqual(manifest["published_at"], PUBLISHED_AT)
        self.assertNotIn("sha256", manifest)

    def test_preview_manifest_is_nightly_channel(self):
        with tempfile.TemporaryDirectory() as tmp:
            manifest = build(Path(tmp), "v1.4.0-rc.1", upgrade_from="v1.4.0-alpha.3")
        self.assertEqual(manifest["channel"], "nightly")
        self.assertTrue(manifest["url_deb"].endswith("strixd_1.4.0-rc.1_amd64.deb"))

    def test_older_line_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            policy = release_policy.ReleasePolicy.from_tag(
                "v1.2.4", current_stable="v1.3.0"
            )
            deb, rpm = write_assets(Path(tmp), policy.version)
            with self.assertRaises(release_manifest.ManifestError):
                release_manifest.build_manifest(
                    tag="v1.2.4",
                    channel_file="stable.json",
                    deb_path=deb,
                    rpm_path=rpm,
                    upgrade_from="v1.2.3",
                    published_at=PUBLISHED_AT,
                    current_stable="v1.3.0",
                )

    def test_wrong_artifact_name_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            deb, rpm = write_assets(directory, "1.2.3")
            wrong = directory / "strixd_9.9.9_amd64.deb"
            wrong.write_bytes(DEB_BYTES)
            with self.assertRaises(release_manifest.ManifestError):
                release_manifest.build_manifest(
                    tag="v1.2.3",
                    channel_file="stable.json",
                    deb_path=wrong,
                    rpm_path=rpm,
                    upgrade_from=None,
                    published_at=PUBLISHED_AT,
                )

    def test_missing_artifact_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            deb, rpm = write_assets(directory, "1.2.3")
            deb.unlink()
            with self.assertRaises(release_manifest.ManifestError):
                release_manifest.build_manifest(
                    tag="v1.2.3",
                    channel_file="stable.json",
                    deb_path=directory / "strixd_1.2.3_amd64.deb",
                    rpm_path=rpm,
                    upgrade_from=None,
                    published_at=PUBLISHED_AT,
                )

    def test_bad_upgrade_from_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            deb, rpm = write_assets(directory, "1.2.3")
            for bad in ("1.2.2", "v1.2.3", "https://evil.example/x.deb"):
                with self.assertRaises(release_manifest.ManifestError):
                    release_manifest.build_manifest(
                        tag="v1.2.3",
                        channel_file="stable.json",
                        deb_path=deb,
                        rpm_path=rpm,
                        upgrade_from=bad,
                        published_at=PUBLISHED_AT,
                    )

    def test_bad_published_at_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            deb, rpm = write_assets(directory, "1.2.3")
            with self.assertRaises(release_manifest.ManifestError):
                release_manifest.build_manifest(
                    tag="v1.2.3",
                    channel_file="stable.json",
                    deb_path=deb,
                    rpm_path=rpm,
                    upgrade_from=None,
                    published_at="2026-12-21",
                )


class ValidateManifestTests(unittest.TestCase):
    def valid(self) -> dict:
        with tempfile.TemporaryDirectory() as tmp:
            return build(Path(tmp), "v1.2.3", upgrade_from="v1.2.2")

    def test_tampered_digest_format_rejected(self):
        manifest = self.valid()
        manifest["sha256_deb"] = "Z" * 64
        with self.assertRaises(release_manifest.ManifestError):
            release_manifest.validate_manifest(manifest)

    def test_bogus_url_rejected(self):
        manifest = self.valid()
        manifest["url_deb"] = "https://evil.example/strixd_1.2.3_amd64.deb"
        with self.assertRaises(release_manifest.ManifestError):
            release_manifest.validate_manifest(manifest)

    def test_wrong_signer_identity_rejected(self):
        manifest = self.valid()
        manifest["signer_identity"] = "repo:evil/x@refs/heads/main"
        with self.assertRaises(release_manifest.ManifestError):
            release_manifest.validate_manifest(manifest)

    def test_extra_field_rejected(self):
        manifest = self.valid()
        manifest["sha256"] = manifest["sha256_deb"]
        with self.assertRaises(release_manifest.ManifestError):
            release_manifest.validate_manifest(manifest)

    def test_missing_field_rejected(self):
        manifest = self.valid()
        del manifest["upgrade_from"]
        with self.assertRaises(release_manifest.ManifestError):
            release_manifest.validate_manifest(manifest)

    def test_min_schema_version_zero_rejected(self):
        # Regression (S-16 fix round): schema minimum is 1; the
        # generator never emits 0, so this pins validator
        # defense-in-depth against hand-crafted manifests.
        manifest = self.valid()
        manifest["min_schema_version"] = 0
        with self.assertRaises(release_manifest.ManifestError) as caught:
            release_manifest.validate_manifest(manifest)
        self.assertIn("min_schema_version", str(caught.exception))

    def test_nightly_channel_on_stable_version_rejected(self):
        manifest = self.valid()  # v1.2.3, channel stable
        manifest["channel"] = "nightly"
        with self.assertRaises(release_manifest.ManifestError) as caught:
            release_manifest.validate_manifest(manifest)
        self.assertIn("channel", str(caught.exception))
        self.assertIn("v1.2.3", str(caught.exception))

    def test_stable_channel_on_preview_version_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            manifest = build(Path(tmp), "v1.4.0-rc.1", upgrade_from=None)
        self.assertEqual(manifest["channel"], "nightly")
        release_manifest.validate_manifest(manifest)  # valid pair passes
        manifest["channel"] = "stable"
        with self.assertRaises(release_manifest.ManifestError) as caught:
            release_manifest.validate_manifest(manifest)
        self.assertIn("channel", str(caught.exception))

    def test_unparseable_version_rejected(self):
        manifest = self.valid()
        manifest["version"] = "not-a-tag"
        with self.assertRaises(release_manifest.ManifestError) as caught:
            release_manifest.validate_manifest(manifest)
        self.assertIn("version", str(caught.exception))


class SchemaFileTests(unittest.TestCase):
    def test_schema_parses_and_pins_identity(self):
        schema = json.loads(SCHEMA.read_text(encoding="utf-8"))
        self.assertEqual(
            schema["$schema"], "https://json-schema.org/draft/2020-12/schema"
        )
        props = schema["properties"]
        self.assertEqual(
            props["signer_identity"]["const"],
            "https://github.com/Heretek-AI/strixd/.github/workflows/release.yml@refs/heads/main",
        )
        self.assertEqual(
            props["signer_issuer"]["const"],
            "https://token.actions.githubusercontent.com",
        )
        self.assertEqual(set(schema["required"]), set(props))
        self.assertFalse(schema["additionalProperties"])
        self.assertIn("sha256_deb", props)
        self.assertNotIn("sha256", props)
        # min_schema_version in the generator is the policy floor,
        # never a literal duplicated in this script.
        self.assertEqual(release_manifest.SCHEMA_FLOOR, release_policy.SCHEMA_FLOOR)


class CliTests(unittest.TestCase):
    def run_cli(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_cli_writes_manifest_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            write_assets(directory, "1.2.3")
            out = directory / "stable.json"
            result = self.run_cli(
                "--tag",
                "v1.2.3",
                "--current-stable",
                "v1.2.2",
                "--asset-dir",
                str(directory),
                "--upgrade-from",
                "v1.2.2",
                "--published-at",
                PUBLISHED_AT,
                "--out",
                str(out),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            manifest = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(manifest["version"], "v1.2.3")

    def test_cli_older_line_exits_1(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            write_assets(directory, "1.2.4")
            result = self.run_cli(
                "--tag",
                "v1.2.4",
                "--current-stable",
                "v1.3.0",
                "--asset-dir",
                str(directory),
                "--published-at",
                PUBLISHED_AT,
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("older-line", result.stderr)

    def test_cli_invalid_tag_exits_1(self):
        result = self.run_cli(
            "--tag",
            "v1.2",
            "--asset-dir",
            "/nonexistent",
            "--published-at",
            PUBLISHED_AT,
        )
        self.assertEqual(result.returncode, 1)


if __name__ == "__main__":
    unittest.main()
