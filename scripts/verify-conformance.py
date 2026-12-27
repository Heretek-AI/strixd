#!/usr/bin/env python3
"""Entry point for generic strixd HTTP conformance suites.

Adapted from MBufo tests/functional harness structure (MIT, see
THIRD_PARTY_NOTICES.md).
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from strixd_verify.conformance_cli import main  # noqa: E402

if __name__ == "__main__":
    raise SystemExit(main())
