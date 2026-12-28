#!/usr/bin/env python3
"""Grep gate for the S-47 semantic-token sweep (issue #66).

No raw palette classes (``bg-zinc-900`` etc.) and no raw hex
colors may appear in ``web/src`` outside ``ui/`` (primitives own
the palette) — ``web/src/index.css`` holds the @theme token
definitions. Views/App must use the semantic tokens
(``bg-bg``, ``text-mute``, ``border-line`` …) instead.
"""

from __future__ import annotations

import colorsys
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
            "--color-control-border:",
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


def _hsl_token(css: str, token: str) -> tuple[float, float, float]:
    match = re.search(
        rf"{re.escape(token)}\s*:\s*hsl\(\s*([0-9.]+)\s+([0-9.]+)%\s+([0-9.]+)%\s*\)",
        css,
    )
    if match is None:
        raise AssertionError(f"missing hsl token {token}")
    return tuple(float(part) for part in match.groups())  # type: ignore[return-value]


def _relative_luminance(hsl: tuple[float, float, float]) -> float:
    hue, saturation, lightness = hsl
    red, green, blue = colorsys.hls_to_rgb(hue / 360.0, lightness / 100.0, saturation / 100.0)

    def linear(channel: float) -> float:
        if channel <= 0.03928:
            return channel / 12.92
        return ((channel + 0.055) / 1.055) ** 2.4

    return 0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue)


def _contrast_ratio(first: tuple[float, float, float], second: tuple[float, float, float]) -> float:
    light, dark = sorted((_relative_luminance(first), _relative_luminance(second)), reverse=True)
    return (light + 0.05) / (dark + 0.05)


class WebTokenContrastTests(unittest.TestCase):
    """WCAG AA normal-text contrast gate for foreground tokens (#256)."""

    def test_text_tokens_meet_wcag_aa_on_panel_surfaces(self) -> None:
        css = (SRC / "index.css").read_text(encoding="utf-8")
        surfaces = ["--color-bg", "--color-surface", "--color-raised"]
        text_tokens = [
            "--color-fg",
            "--color-fg-2",
            "--color-fg-3",
            "--color-mute",
            "--color-faint",
            "--color-blood",
            "--color-info",
            "--color-info-strong",
            "--color-ok",
            "--color-warn",
            "--color-warn-fg",
            "--color-err",
            "--color-err-2",
            "--color-err-3",
        ]
        failures: list[str] = []
        for token in text_tokens:
            foreground = _hsl_token(css, token)
            for surface in surfaces:
                ratio = _contrast_ratio(foreground, _hsl_token(css, surface))
                if ratio < 4.5:
                    failures.append(f"{token} on {surface}: {ratio:.2f}:1")
        self.assertEqual([], failures, "\n".join(failures))

    def test_control_border_meets_non_text_contrast_on_panels(self) -> None:
        css = (SRC / "index.css").read_text(encoding="utf-8")
        surfaces = ["--color-bg", "--color-surface", "--color-raised"]
        border = _hsl_token(css, "--color-control-border")
        failures: list[str] = []
        for surface in surfaces:
            ratio = _contrast_ratio(border, _hsl_token(css, surface))
            if ratio < 3.0:
                failures.append(f"--color-control-border on {surface}: {ratio:.2f}:1")
        self.assertEqual([], failures, "\n".join(failures))

    def test_checkbox_uses_control_border_and_forced_colors_fallback(self) -> None:
        css = (SRC / "index.css").read_text(encoding="utf-8")
        checkbox_rule = css[css.index('input[type="checkbox"] {') :]
        checkbox_rule = checkbox_rule[: checkbox_rule.index("}")]
        self.assertIn("var(--color-control-border)", checkbox_rule)
        forced = css[css.index("@media (forced-colors: active)") :]
        self.assertIn("appearance: auto;", forced)
        self.assertIn("background: none;", forced)


if __name__ == "__main__":
    unittest.main()
