#!/usr/bin/env python3
"""Entry point for the strixd OpenAI agent wire-contract verifier.

Adapted from MBufo tools/ci/verify_inkling_agent.py (MIT, see
THIRD_PARTY_NOTICES.md).
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from strixd_verify.wire_cli import main  # noqa: E402

if __name__ == "__main__":
    raise SystemExit(main())
