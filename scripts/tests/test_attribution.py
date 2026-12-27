#!/usr/bin/env python3
"""Attribution and toolkit wiring checks for MBufo-adapted scripts."""

from __future__ import annotations

import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
PIN = "235c2736e5a3eb2a1a9e14245f09733e7db81d3b"


class AttributionTests(unittest.TestCase):
    def test_third_party_notices_carry_mbufo_mit_license_and_pin(self) -> None:
        notices = (REPO_ROOT / "THIRD_PARTY_NOTICES.md").read_text(encoding="utf-8")
        for needle in (
            "dardeaw/MBufo",
            PIN,
            "MIT License",
            "Copyright (c) 2026 gufo contributors",
            "Permission is hereby granted, free of charge",
            "THE SOFTWARE IS PROVIDED \"AS IS\"",
        ):
            self.assertIn(needle, notices)

    def test_adapted_modules_include_attribution_header(self) -> None:
        for rel in (
            "scripts/strixd_verify/__init__.py",
            "scripts/strixd_verify/client.py",
            "scripts/strixd_verify/text.py",
            "scripts/strixd_verify/live_gate.py",
            "scripts/strixd_verify/wire.py",
            "scripts/strixd_verify/conformance.py",
            "scripts/strixd_verify/serving_bench.py",
            "scripts/strixd_verify/probes.py",
            "scripts/strixd_verify/golden_loop.py",
        ):
            text = (REPO_ROOT / rel).read_text(encoding="utf-8")
            self.assertIn("adapted from mbufo", text.lower(), rel)
            self.assertIn("THIRD_PARTY_NOTICES.md", text, rel)
            self.assertIn(PIN, text, rel)

    def test_entry_scripts_exist(self) -> None:
        for rel in (
            "scripts/verify-live.py",
            "scripts/verify-openai-wire.py",
            "scripts/verify-conformance.py",
            "scripts/serving-bench.py",
            "scripts/bench-probes.py",
            "scripts/golden-loop.py",
        ):
            self.assertTrue((REPO_ROOT / rel).is_file(), rel)


if __name__ == "__main__":
    unittest.main()
