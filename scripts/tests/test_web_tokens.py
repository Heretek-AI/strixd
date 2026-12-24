#!/usr/bin/env python3
"""Grep gate for the S-47 semantic-token sweep (issue #66).

No raw palette classes (``bg-zinc-900`` etc.) and no raw hex
colors may appear in ``web/src`` outside ``ui/`` (primitives own
the palette) — ``web/src/index.css`` holds the @theme token
definitions. Views/App must use the semantic tokens
(``bg-bg``, ``text-mute``, ``border-line`` …) instead.
"""

from __future__ import annotations

import re
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SRC = REPO_ROOT / "web" / "src"

PALETTE_RE = re.compile(
    r"(?:bg|text|border|ring|from|to|via|divide|outline|fill|stroke|"
    r"placeholder|decoration|accent|caret)-"
    r"(?:zinc|sky|emerald|amber|red|rose|green|yellow|orange|slate|gray|"
    r"neutral|stone|blue|teal|cyan|indigo|violet|purple|pink|fuchsia)-[0-9]+"
)
# 6/8-digit hex with at least one a-f letter: all-digit matches are
# issue/PR references (`#116`), not colors. Every palette hex the
# sweep replaced contains a letter.
HEX_RE = re.compile(r"#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{8})\b")


def _is_hex_color(match: str) -> bool:
    return any(ch in "abcdefABCDEF" for ch in match)


class WebTokenGateTests(unittest.TestCase):
    def test_no_raw_palette_or_hex_outside_ui(self) -> None:
        offenders: list[str] = []
        for path in sorted(SRC.rglob("*")):
            if path.suffix not in (".ts", ".tsx"):
                continue
            if "ui" in path.relative_to(SRC).parts:
                continue
            text = path.read_text(encoding="utf-8")
            for lineno, line in enumerate(text.splitlines(), 1):
                hex_hit = any(_is_hex_color(m.group(0)) for m in HEX_RE.finditer(line))
                if PALETTE_RE.search(line) or hex_hit:
                    offenders.append(
                        f"{path.relative_to(REPO_ROOT)}:{lineno}: {line.strip()}"
                    )
        self.assertEqual([], offenders, "\n".join(offenders[:20]))

    def test_theme_tokens_cover_the_swept_palette(self) -> None:
        css = (SRC / "index.css").read_text(encoding="utf-8")
        for token in (
            "--color-bg:",
            "--color-surface:",
            "--color-raised:",
            "--color-line:",
            "--color-fg:",
            "--color-mute:",
            "--color-info:",
            "--color-ok:",
            "--color-warn:",
            "--color-err:",
            "--font-sans:",
            "--font-mono:",
            "--radius-lg:",
        ):
            self.assertIn(token, css)


if __name__ == "__main__":
    unittest.main()
