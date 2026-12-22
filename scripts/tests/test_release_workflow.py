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
        # the requested tag's contents.
        workflow = WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("ref: ${{ inputs.tag }}", _build_section(workflow))
        self.assertIn("ref: ${{ inputs.tag }}", _publish_section(workflow))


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


if __name__ == "__main__":
    unittest.main()
