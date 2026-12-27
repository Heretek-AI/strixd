#!/usr/bin/env python3
"""Entry point for the strixd golden-loop verification driver.

Adapted from MBufo tools/mbufo/verify/loop.py (MIT, see
THIRD_PARTY_NOTICES.md).
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from strixd_verify.golden_loop import main  # noqa: E402

if __name__ == "__main__":
    raise SystemExit(main())
