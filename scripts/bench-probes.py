#!/usr/bin/env python3
"""Entry point for fairness, PP-ladder, and decode probes.

Adapted from MBufo tools/bench/{serving_bench,v2fast_bench,verify_suite}.py
(MIT, see THIRD_PARTY_NOTICES.md).
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from strixd_verify.probes import main  # noqa: E402

if __name__ == "__main__":
    raise SystemExit(main())
