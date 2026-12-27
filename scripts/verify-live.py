#!/usr/bin/env python3
"""Entry point for the strixd live verification gate.

Adapted from MBufo tools/mbufo/verify/cli.py (MIT, see
THIRD_PARTY_NOTICES.md). Invoke via:

    python3 scripts/verify-live.py --url http://127.0.0.1:8080 \\
        --token-env STRIXD_UI_TOKEN --model <route> --out report.json
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from strixd_verify.live_cli import main  # noqa: E402

if __name__ == "__main__":
    raise SystemExit(main())
