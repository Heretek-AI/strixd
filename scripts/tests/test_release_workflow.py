#!/usr/bin/env python3
"""Tests for the S-15 release workflow wiring (``.github/workflows/release.yml``
and the schema-floor loader in ``scripts/release-check.sh``).

Runnable with ``python3 -m unittest discover -s scripts/tests`` from
the repository root. The workflow cannot execute locally, so these
tests assert the load-bearing wiring textually (checkout refs,
concurrency group, loader registration order) and execute the
verify step's inline Python against on-disk fixtures (real
``sha256sum`` line formats, tampered API digests).
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "release.yml"
LIVE_VERIFY = REPO_ROOT / ".github" / "workflows" / "live-verify.yml"
ACTIONLINT_CONFIG = REPO_ROOT / ".github" / "actionlint.yaml"
RELEASE_CHECK = REPO_ROOT / "scripts" / "release-check.sh"


def _job_section(text: str, start_marker: str, end_marker: str) -> str:
    start = text.index(start_marker)
    end = text.index(end_marker, start)
    return text[start:end]


def _policy_section(text: str) -> str:
    return _job_section(text, "\n  policy:\n", "\n  build:\n")


def _build_section(text: str) -> str:
    return _job_section(text, "\n  build:\n", "\n  publish:\n")


def _publish_section(text: str) -> str:
    return _job_section(text, "\n  publish:\n", "\n  verify-published:\n")


def _extract_verify_block(workflow_text: str) -> str:
    """Return the verify step's inline Python, dedented."""
    marker = workflow_text.index("Recompute digests and compare")
    heredoc = workflow_text.index("<<'PY'\n", marker) + len("<<'PY'\n")
    lines: list[str] = []
    for line in workflow_text[heredoc:].splitlines():
        if line.strip() == "PY":
            break
        lines.append(line)
    return textwrap.dedent("\n".join(lines)) + "\n"


def _extract_inline_python_after(workflow_text: str, marker: str) -> str:
    """Return the first ``<<'PY'`` heredoc after *marker*, dedented."""
    start = workflow_text.index(marker)
    heredoc = workflow_text.index("<<'PY'\n", start) + len("<<'PY'\n")
    lines: list[str] = []
    for line in workflow_text[heredoc:].splitlines():
        if line.strip() == "PY":
            break
        lines.append(line)
    return textwrap.dedent("\n".join(lines)) + "\n"


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _run_verify_block(
    block_code: str,
    *,
    payload: bytes,
    sums_api_digest: str | None,
    payload_api_digest: str | None,
) -> subprocess.CompletedProcess:
    """Run the extracted verify block against fixture assets.

    ``SHA256SUMS.txt`` is written with the real two-space
    ``sha256sum`` text format. A ``None`` API digest makes the API
    claim a zero digest instead of the file's true digest.
    """
    payload_digest = hashlib.sha256(payload).hexdigest()
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        verify_dir = tmp_path / "verify-published"
        verify_dir.mkdir()
        (verify_dir / "strixd").write_bytes(payload)
        sums_bytes = f"{payload_digest}  strixd\n".encode()
        (verify_dir / "SHA256SUMS.txt").write_bytes(sums_bytes)
        sums_digest = hashlib.sha256(sums_bytes).hexdigest()
        release = {
            "assets": [
                {
                    "name": "strixd",
                    "digest": "sha256:" + (payload_api_digest or payload_digest),
                },
                {
                    "name": "SHA256SUMS.txt",
                    "digest": "sha256:" + (sums_api_digest or sums_digest),
                },
            ]
        }
        (tmp_path / "verify-release.json").write_text(json.dumps(release))
        script = tmp_path / "verify_block.py"
        script.write_text(block_code)
        env = dict(os.environ, RUNNER_TEMP=str(tmp_path), RELEASE_TAG="v1.2.3")
        return subprocess.run(
            [sys.executable, str(script)],
            capture_output=True,
            text=True,
            check=False,
            env=env,
        )


class PolicyCheckoutTests(unittest.TestCase):
    def test_policy_job_loads_from_workflow_revision_not_tag(self):
        # Regression (S-15 review): pinning the policy checkout to
        # inputs.tag deletes scripts/release-policy.py whenever a
        # dispatch targets a tag predating that file; the loader
        # then fails before evaluating anything. The policy job
        # must check out the workflow revision (no ref override).
        workflow = WORKFLOW.read_text(encoding="utf-8")
        self.assertNotIn("ref: ${{ inputs.tag }}", _policy_section(workflow))

    def test_build_and_publish_jobs_stay_pinned_to_tag(self):
        # The fix above must not unpin the jobs that build/publish
        # the requested tag's contents. Static inputs.tag refs only:
        # a dynamic step-output ref is CodeQL-tainted as an
        # untrusted checkout (cache-poisoning rule), so the
        # dispatch-first flow pushes the tag first and publishes
        # only from the dispatch (see SignBeforePublishTests).
        workflow = WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("ref: ${{ inputs.tag }}", _build_section(workflow))
        self.assertIn("ref: ${{ inputs.tag }}", _publish_section(workflow))


class SignBeforePublishTests(unittest.TestCase):
    def test_sign_runs_before_publish_and_pair_rides_the_create(self):
        # Immutable releases reject appended assets (HTTP 422 on
        # the v0.1.1/v0.2.0 signing dispatches), so dispatch-first
        # signing must complete before publish and the pair must
        # travel as an artifact into the same create. Publishing
        # is dispatch-only: a tag-push run builds but never
        # publishes unsigned (which would lock the release
        # without a pair forever).
        workflow = WORKFLOW.read_text(encoding="utf-8")
        publish = _publish_section(workflow)
        self.assertIn("needs: [policy, build, sign-channel]", publish)
        self.assertIn("github.event_name == 'workflow_dispatch'", publish)
        self.assertIn("name: channel-pair", publish)
        self.assertIn("signed_mode == 'fresh'", publish)
        sign = _job_section(workflow, "\n  sign-channel:\n", "\n  verify-published:\n")
        self.assertIn("needs: [policy, build]", sign)
        self.assertIn("steps.probe.outputs.mode == 'fresh'", sign)
        self.assertIn("mode == 'append'", sign)
        self.assertIn("mode == 'blocked'", sign)
        self.assertIn("name: channel-pair", sign)
        # No direct bot commit to main (ruleset requires PRs).
        self.assertNotIn("packaging/channel", sign.split("outputs:")[1])


class ConcurrencyTests(unittest.TestCase):
    def test_single_shared_group_serializes_publication(self):
        # Regression (S-15 review): github_latest is snapshotted by
        # the policy job before the build and applied at publish
        # time. Per-tag groups let an older line publish
        # --latest=true after a newer line already won. One shared
        # literal group (no per-tag expression) prevents overlap.
        workflow = WORKFLOW.read_text(encoding="utf-8")
        concurrency = workflow[workflow.index("concurrency:") :]
        concurrency = concurrency[: concurrency.index("\njobs:")]
        match = re.search(r"(?m)^\s+group:\s*(.+)$", concurrency)
        self.assertIsNotNone(match)
        self.assertEqual(match.group(1).strip(), "release-publish")
        self.assertIn("cancel-in-progress: false", concurrency)
        # NOTE: queue: max would retain up to 100 pending runs
        # instead of the default queue: single replacing the one
        # pending run, but actionlint 1.7.12 (latest) rejects the
        # queue key -- adopting it would red this repo's workflow
        # gate. The tradeoff is documented in release.yml.


class ModuleLoaderTests(unittest.TestCase):
    def _assert_registers_before_exec(self, text: str, label: str) -> None:
        register = text.index("sys.modules[spec.name] = module")
        execute = text.index("spec.loader.exec_module(module)")
        self.assertLess(
            register,
            execute,
            f"{label}: module must be registered in sys.modules "
            "before exec_module (dataclass lookup; fails on "
            "Python 3.11-3.13 otherwise)",
        )

    def test_workflow_loader_registers_module(self):
        self._assert_registers_before_exec(
            WORKFLOW.read_text(encoding="utf-8"), "release.yml"
        )

    def test_release_check_loader_registers_module(self):
        self._assert_registers_before_exec(
            RELEASE_CHECK.read_text(encoding="utf-8"), "release-check.sh"
        )


class VerifyStepTests(unittest.TestCase):
    def test_sha256sums_regex_consumes_full_delimiter(self):
        # Regression (S-15 review): sha256sum writes two delimiter
        # characters (space + text/binary marker). A single-char
        # class leaves a leading space/'*' in the captured filename.
        # Regression (S-16 review): EVERY SHA256SUMS parser in the
        # workflow must consume both characters (the sign-channel
        # parser captured ' strixd'); sha256sum never emits a lone
        # single-space delimiter, so both forms are two characters.
        workflow = WORKFLOW.read_text(encoding="utf-8")
        patterns = re.findall(r're\.fullmatch\(r"([^"]+)"', workflow)
        self.assertGreaterEqual(
            len(patterns), 2, "expected sign + verify SHA256SUMS parsers"
        )
        digest = "a" * 64
        for pattern in patterns:
            compiled = re.compile(pattern)
            for line, filename in (
                (f"{digest}  strixd", "strixd"),  # text mode: two spaces
                (f"{digest} *strixd", "strixd"),  # binary mode: space + '*'
            ):
                parsed = compiled.fullmatch(line)
                self.assertIsNotNone(parsed, f"{pattern}: {line}")
                self.assertEqual(parsed.group(2), filename, f"{pattern}: {line}")

    def test_verify_block_accepts_correct_publication(self):
        block = _extract_verify_block(WORKFLOW.read_text(encoding="utf-8"))
        result = _run_verify_block(
            block,
            payload=b"binary-bytes",
            sums_api_digest=None,
            payload_api_digest=None,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_verify_block_rejects_tampered_sums_api_digest(self):
        # Regression (S-15 review): SHA256SUMS.txt itself must be
        # hashed and compared against its API digest; excluding it
        # from every check let a mismatched checksum file pass.
        block = _extract_verify_block(WORKFLOW.read_text(encoding="utf-8"))
        result = _run_verify_block(
            block,
            payload=b"binary-bytes",
            sums_api_digest="0" * 64,
            payload_api_digest=None,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("SHA256SUMS.txt", result.stderr)

    def test_verify_block_rejects_tampered_payload_api_digest(self):
        block = _extract_verify_block(WORKFLOW.read_text(encoding="utf-8"))
        result = _run_verify_block(
            block,
            payload=b"binary-bytes",
            sums_api_digest=None,
            payload_api_digest="0" * 64,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("strixd", result.stderr)


class HistoricalPairTests(unittest.TestCase):
    """Round-2 regression: a release signed while it was the current
    stable line keeps its signed stable pair after a newer line
    takes the pointer. Redispatching it reads ``older-line`` policy,
    which must tolerate-and-authenticate that historical pair —
    never generate a new one or move the channel pointer
    (``channel_file_for_policy`` stays ``None`` for older-line; see
    test_release_manifest.ChannelFileTests)."""

    TAG = "v1.3.0"
    DEB_NAME = "strixd_1.3.0_amd64.deb"
    RPM_NAME = "strixd_1.3.0-1.x86_64.rpm"
    IDENTITY = (
        "https://github.com/Heretek-AI/strixd/.github/workflows/"
        "release.yml@refs/heads/main"
    )

    def _manifest_bytes(self, *, sha256_deb=None, version=None):
        manifest = {
            "schema_version": 1,
            "version": version or self.TAG,
            "channel": "stable",
            "url_deb": (
                "https://github.com/Heretek-AI/strixd/releases/download/"
                f"{self.TAG}/{self.DEB_NAME}"
            ),
            "url_rpm": (
                "https://github.com/Heretek-AI/strixd/releases/download/"
                f"{self.TAG}/{self.RPM_NAME}"
            ),
            "sha256_deb": sha256_deb or _sha256(b"deb-bytes"),
            "sha256_rpm": _sha256(b"rpm-bytes"),
            "signer_identity": self.IDENTITY,
            "signer_issuer": "https://token.actions.githubusercontent.com",
            "min_schema_version": 3,
            "upgrade_from": "v1.2.2",
            "published_at": "2026-12-21T12:00:00Z",
        }
        return json.dumps(manifest).encode()

    def _fixture_dir(self, tmp_path: Path, channel_assets: dict) -> None:
        verify_dir = tmp_path / "verify-published"
        verify_dir.mkdir(parents=True, exist_ok=True)
        files = {
            "strixd": b"binary-bytes",
            self.DEB_NAME: b"deb-bytes",
            self.RPM_NAME: b"rpm-bytes",
        }
        files.update(channel_assets)
        sums = "".join(
            f"{_sha256(files[name])}  {name}\n"
            for name in ("strixd", self.DEB_NAME, self.RPM_NAME)
        )
        files["SHA256SUMS.txt"] = sums.encode()
        for name, data in files.items():
            (verify_dir / name).write_bytes(data)
        release = {
            "assets": [
                {"name": name, "digest": "sha256:" + _sha256(data)}
                for name, data in files.items()
            ]
        }
        (tmp_path / "verify-release.json").write_text(json.dumps(release))

    def _run_block(self, tmp_path: Path, code: str, env_overrides: dict):
        script = tmp_path / "block_under_test.py"
        script.write_text(code)
        env = dict(
            os.environ,
            RUNNER_TEMP=str(tmp_path),
            RELEASE_TAG=self.TAG,
            POLICY_CHANNEL="stable",
            POLICY_POINTER="",
            POLICY_POINTER_REASON="older-line",
        )
        env.update(env_overrides)
        return subprocess.run(
            [sys.executable, str(script)],
            capture_output=True,
            text=True,
            check=False,
            env=env,
        )

    def _cosign_env(self, tmp_path: Path, exit_code: int) -> dict:
        shim_dir = tmp_path / "bin"
        shim_dir.mkdir(exist_ok=True)
        shim = shim_dir / "cosign"
        shim.write_text(f"#!/bin/sh\nexit {exit_code}\n")
        shim.chmod(0o755)
        return {"PATH": f"{shim_dir}:{os.environ.get('PATH', '')}"}

    def _blocks(self):
        workflow = WORKFLOW.read_text(encoding="utf-8")
        return (
            _extract_verify_block(workflow),
            _extract_inline_python_after(
                workflow,
                "- name: Authenticate channel manifest before parsing",
            ),
            _extract_inline_python_after(workflow, "- name: Collision preflight"),
        )

    def _historical_pair(self, **manifest_kwargs):
        return {
            "stable.json": self._manifest_bytes(**manifest_kwargs),
            "stable.json.bundle": b"{}",
        }

    def test_preflight_accepts_historical_pair_on_older_line(self):
        _, _, preflight = self._blocks()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            local = {
                "strixd": b"binary-bytes",
                self.DEB_NAME: b"deb-bytes",
                self.RPM_NAME: b"rpm-bytes",
                "SHA256SUMS.txt": b"sums",
            }
            (tmp_path / "local.tsv").write_text(
                "".join(f"{name}\t{_sha256(data)}\n" for name, data in local.items())
            )
            assets = [
                {"name": name, "digest": "sha256:" + _sha256(data)}
                for name, data in local.items()
            ]
            assets += [
                {"name": "stable.json", "digest": "sha256:" + "a" * 64},
                {"name": "stable.json.bundle", "digest": "sha256:" + "b" * 64},
            ]
            (tmp_path / "existing.json").write_text(json.dumps({"assets": assets}))
            result = self._run_block(
                tmp_path,
                preflight,
                {
                    "LOCAL_DIGESTS": str(tmp_path / "local.tsv"),
                    "EXISTING_RELEASE": str(tmp_path / "existing.json"),
                },
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_preflight_rejects_wrong_channel_pair_on_older_line(self):
        _, _, preflight = self._blocks()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            local = {"strixd_1.3.0_amd64.deb": b"deb-bytes"}
            (tmp_path / "local.tsv").write_text(
                f"{self.DEB_NAME}\t{_sha256(b'deb-bytes')}\n"
            )
            assets = [
                {"name": self.DEB_NAME, "digest": "sha256:" + _sha256(b"deb-bytes")},
                {"name": "nightly.json", "digest": "sha256:" + "a" * 64},
                {"name": "nightly.json.bundle", "digest": "sha256:" + "b" * 64},
            ]
            (tmp_path / "existing.json").write_text(json.dumps({"assets": assets}))
            result = self._run_block(
                tmp_path,
                preflight,
                {
                    "LOCAL_DIGESTS": str(tmp_path / "local.tsv"),
                    "EXISTING_RELEASE": str(tmp_path / "existing.json"),
                },
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("nightly.json", result.stderr)

    def test_verify_blocks_accept_authenticated_historical_pair(self):
        checksum, auth, _ = self._blocks()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            self._fixture_dir(tmp_path, self._historical_pair())
            env = self._cosign_env(tmp_path, 0)
            sums_result = self._run_block(tmp_path, checksum, env)
            self.assertEqual(sums_result.returncode, 0, sums_result.stderr)
            auth_result = self._run_block(tmp_path, auth, env)
            self.assertEqual(auth_result.returncode, 0, auth_result.stderr)
            self.assertIn("Verified signed channel manifest", auth_result.stdout)

    def test_verify_auth_rejects_historical_pair_when_cosign_fails(self):
        _, auth, _ = self._blocks()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            self._fixture_dir(tmp_path, self._historical_pair())
            result = self._run_block(tmp_path, auth, self._cosign_env(tmp_path, 1))
            self.assertEqual(result.returncode, 1)
            self.assertIn("authentication failed", result.stderr)

    def test_verify_auth_rejects_partial_historical_pair(self):
        _, auth, _ = self._blocks()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            self._fixture_dir(tmp_path, {"stable.json": self._manifest_bytes()})
            result = self._run_block(tmp_path, auth, self._cosign_env(tmp_path, 0))
            self.assertEqual(result.returncode, 1)
            self.assertIn("partial", result.stderr)

    def test_verify_auth_rejects_historical_pair_digest_mismatch(self):
        _, auth, _ = self._blocks()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            self._fixture_dir(
                tmp_path,
                self._historical_pair(sha256_deb="0" * 64),
            )
            result = self._run_block(tmp_path, auth, self._cosign_env(tmp_path, 0))
            self.assertEqual(result.returncode, 1)
            self.assertIn("sha256_deb", result.stderr)

    def test_verify_blocks_accept_older_line_without_any_pair(self):
        checksum, auth, _ = self._blocks()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            self._fixture_dir(tmp_path, {})
            env = self._cosign_env(tmp_path, 0)
            self.assertEqual(self._run_block(tmp_path, checksum, env).returncode, 0)
            auth_result = self._run_block(tmp_path, auth, env)
            self.assertEqual(auth_result.returncode, 0, auth_result.stderr)
            self.assertIn("no signed channel manifest", auth_result.stdout)

    def test_verify_blocks_reject_wrong_channel_pair_on_older_line(self):
        checksum, auth, _ = self._blocks()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            self._fixture_dir(
                tmp_path,
                {"nightly.json": b"{}", "nightly.json.bundle": b"{}"},
            )
            env = self._cosign_env(tmp_path, 0)
            self.assertEqual(self._run_block(tmp_path, checksum, env).returncode, 1)
            auth_result = self._run_block(tmp_path, auth, env)
            self.assertEqual(auth_result.returncode, 1)
            self.assertIn("unexpected channel asset", auth_result.stderr)

    def test_current_stable_pair_still_accepted(self):
        checksum, auth, _ = self._blocks()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            self._fixture_dir(tmp_path, self._historical_pair())
            env = {
                **self._cosign_env(tmp_path, 0),
                "POLICY_POINTER": "stable",
                "POLICY_POINTER_REASON": "stable-newer-than-current",
            }
            self.assertEqual(self._run_block(tmp_path, checksum, env).returncode, 0)
            self.assertEqual(self._run_block(tmp_path, auth, env).returncode, 0)


MODALITY_TASKS = (
    "modality-llm",
    "modality-embedding",
    "modality-rerank",
    "modality-tts",
    "modality-asr",
    "modality-image",
    "modality-decision",
    "connect-modalities",
)


class ModalityAndLiveGateWiringTests(unittest.TestCase):
    def test_release_input_declares_gate_report_run_id(self):
        workflow = WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("      gate_report_run_id:\n", workflow)
        self.assertIn("required: false", workflow)
        self.assertIn('type: string', workflow)

    def test_build_runs_modality_gate_on_checked_out_tag(self):
        workflow = WORKFLOW.read_text(encoding="utf-8")
        build = _build_section(workflow)
        checkout_ref = build.index("ref: ${{ inputs.tag }}")
        modality_gate = build.index("python3 scripts/check-modality-surface.py")
        cargo_build = build.index("cargo build --release")
        self.assertLess(checkout_ref, modality_gate)
        self.assertLess(modality_gate, cargo_build)

    def test_publish_requires_successful_live_verification_report(self):
        workflow = WORKFLOW.read_text(encoding="utf-8")
        publish = _publish_section(workflow)
        # Tag pushes can never publish; dispatch-only publication gate.
        self.assertIn("github.event_name == 'workflow_dispatch'", publish)
        self.assertIn("!inputs.dry_run", publish)
        gate = publish.index("Require live verification gate report (fail-closed)")
        create = publish.index("Create GitHub Release")
        self.assertLess(gate, create)
        # Gate step fails closed on missing id, validates the run's
        # workflow path + success conclusion, downloads the artifact,
        # binds tag+commit, and runs the named-row freshness checker.
        gate_section = publish[gate : publish.index("- name: Download release assets")]
        for needle in (
            "GATE_REPORT_RUN_ID: ${{ inputs.gate_report_run_id }}",
            "gate_report_run_id is required to publish",
            ".github/workflows/live-verify.yml",
            'run.get("conclusion") != "success"',
            "gh run download",
            "live-verify-gate-report",
            "report.get(\"tag\")",
            "report.get(\"commit\")",
            "python3 scripts/check-gate-report.py",
            "--require install",
            "--require doctor",
            "--require load-chat",
            "--require unload",
            "--require discovery",
            "--require chat",
            "--require stream",
            "--require embeddings",
            "--require rerank",
            "--require chat_plain",
            "--require chat_stream",
        ):
            self.assertIn(needle, gate_section)
        for task in MODALITY_TASKS:
            self.assertIn(f"--require {task}", gate_section)
        self.assertIn("actions: read", publish)

    def test_dry_run_still_works_without_gate_report(self):
        workflow = WORKFLOW.read_text(encoding="utf-8")
        policy = _policy_section(workflow)
        self.assertNotIn("gate_report_run_id", policy)
        self.assertIn("if: ${{ inputs.dry_run }}", workflow)
        publish = _publish_section(workflow)
        self.assertIn(
            "if: ${{ github.event_name == 'workflow_dispatch' && !inputs.dry_run",
            publish,
        )


class ReleaseSupplyChainPinningTests(unittest.TestCase):
    def test_release_build_pins_rust_and_sha256_verified_bun(self):
        workflow = WORKFLOW.read_text(encoding="utf-8")
        build = _build_section(workflow)
        self.assertNotIn("rustup update stable", build)
        self.assertNotIn("bun-download-url", build)
        self.assertNotIn("oven-sh/setup-bun", build)
        self.assertIn("rustup toolchain install 1.101.0", build)
        self.assertIn("rustup show", build)
        self.assertIn('BUN_VERSION: "1.4.4"', build)
        self.assertIn(
            "bf8ccbfb2b0b80159e0f9a6d15c55317add8077534dbc6130a3edb52fccb395c",
            build,
        )
        self.assertIn(
            "baa6bb36f51d6e58561e02bbea825038a9df454f673d6d776e8bbf86f8c7850e",
            build,
        )
        self.assertIn("sha256sum -c -", build)
        self.assertIn("bun install --frozen-lockfile --ignore-scripts", build)

    def test_live_verify_pins_rust_toolchain(self):
        text = LIVE_VERIFY.read_text(encoding="utf-8")
        self.assertNotIn("rustup update stable", text)
        self.assertIn("rustup toolchain install 1.101.0", text)
        self.assertIn("rustup show", text)

    def test_rust_toolchain_file_declares_pinned_version(self):
        toolchain = (REPO_ROOT / "rust-toolchain.toml").read_text(encoding="utf-8")
        self.assertRegex(toolchain, r'(?m)^channel = "1\.101\.0"$')


class LiveVerifyWorkflowTests(unittest.TestCase):
    def setUp(self):
        self.text = LIVE_VERIFY.read_text(encoding="utf-8")

    def test_workflow_dispatch_serialized_on_self_hosted_strix_halo(self):
        self.assertIn("workflow_dispatch:", self.text)
        self.assertIn("group: live-verify", self.text)
        self.assertIn("cancel-in-progress: false", self.text)
        self.assertIn("runs-on: [self-hosted, stx-halo, rocm, gfx1151]", self.text)
        actionlint = ACTIONLINT_CONFIG.read_text(encoding="utf-8")
        for label in ("stx-halo", "rocm", "gfx1151"):
            self.assertIn(f"- {label}", actionlint)

    def test_gpu_lock_isolated_loopback_state_and_teardown(self):
        text = self.text
        self.assertIn("flock -w 3600 /tmp/strixd-gpu.lock", text)
        self.assertIn("free -h", text)
        self.assertIn("trap cleanup EXIT", text)
        self.assertIn("kill \"$server_pid\"", text)
        self.assertIn("RUNNER_TEMP", text)
        self.assertIn("XDG_CONFIG_HOME", text)
        self.assertIn("XDG_DATA_HOME", text)
        self.assertIn("127.0.0.1", text)
        self.assertIn("range(18100, 19000)", text)
        self.assertIn("strixd serve --bind", text)

    def test_invokes_verification_toolkit_and_modality_gate(self):
        for needle in (
            "python3 scripts/check-modality-surface.py",
            "scripts/hw-smoke.py",
            "scripts/verify-conformance.py",
            "scripts/verify-openai-wire.py",
            "scripts/modality-probes.py",
            "scripts/check-gate-report.py",
            "actions/upload-artifact@",
            "name: live-verify-gate-report",
            'if: always()',
        ):
            self.assertIn(needle, self.text)
        for task in MODALITY_TASKS:
            self.assertIn(f"--require {task}", self.text)

    def test_inputs_are_bound_via_env_not_inline_shell_interpolation(self):
        for line in self.text.splitlines():
            if "${{ inputs." not in line:
                continue
            stripped = line.strip()
            self.assertRegex(
                stripped,
                r"^([A-Z_]+: \${{ inputs\.[a-z_]+ }}(?: ||)$|ref: \${{ inputs\.tag }}$)",
                line,
            )

    def test_aggregate_report_is_tag_and_commit_bound(self):
        self.assertIn('"tag": os.environ.get("VERIFY_TAG", "")', self.text)
        self.assertIn('"commit": os.environ.get("VERIFY_COMMIT", "")', self.text)
        self.assertIn("VERIFY_COMMIT=$(git rev-parse HEAD)", self.text)


if __name__ == "__main__":
    unittest.main()
