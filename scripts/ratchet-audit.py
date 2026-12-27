#!/usr/bin/env python3
"""Read-only cap/exemption ratchet audit for strixd (MB-10).

Adapted from MBufo tools/ci/contract_audit.py (read-only contract-audit
and expiring-exemption pattern; Copyright (c) 2026 gufo contributors,
MIT License; pinned MBufo commit
235c2736e5a3eb2a1a9e14245f09733e7db81d3b). See
THIRD_PARTY_NOTICES.md for provenance and license terms.

The policy lives in ``scripts/ratchet-policy.json``; each rule has a
numeric cap and optional exemptions carrying ``path`` (or item id),
``reason``, ``owner``, and an ISO ``expires`` date. The audit is
read-only, stdlib-only, and fast enough for CI:

* ``large_source_files`` -- Rust files under ``crates/*/src`` above the
  1500-line guideline.
* ``strixd_env_names`` -- unique ``STRIXD_*`` names referenced in Rust
  source.
* ``process_command_spawn_sites`` -- process spawn sites in non-test
  crate source (the scanner stops at the first ``#[cfg(test)]`` block
  in each file, matching the repository convention).

Failures: a count above cap, an uncovered violation, an expired
exemption, or an exemption path that no longer exists. Use
``--today YYYY-MM-DD`` for deterministic runs/tests; default is UTC today.

Usage:
    python3 scripts/ratchet-audit.py --check [--format summary|json]
                                      [--today YYYY-MM-DD] [--root PATH]
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import sys
from pathlib import Path
from typing import Any

POLICY_SCHEMA = "strixd.ratchet-policy.v1"
DEFAULT_POLICY = Path("scripts/ratchet-policy.json")
DAY_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
ENV_NAME_RE = re.compile(r"\bSTRIXD_[A-Z0-9_]+\b")
SPAWN_RE = re.compile(r"\b[A-Za-z_]*Command::new\s*\(")
CFG_TEST_RE = re.compile(r"^\s*#\[cfg\(test\)\]")
RAW_STRING_RE = re.compile(r"(?<![A-Za-z0-9_])b?r(?P<hashes>#{0,255})\"")


class PolicyError(ValueError):
    """Raised for malformed ratchet policy files."""


def parse_day(value: str, what: str) -> dt.date:
    if not isinstance(value, str) or not DAY_RE.fullmatch(value):
        raise PolicyError(f"{what}: expected YYYY-MM-DD date, got {value!r}")
    try:
        return dt.date.fromisoformat(value)
    except ValueError as error:
        raise PolicyError(f"{what}: invalid date {value!r}: {error}") from error


def _resolve_policy_path(raw: str | Path) -> Path:
    """Resolve a policy path and keep relative arguments inside the cwd."""
    candidate = Path(raw).expanduser()
    if not candidate.is_absolute():
        cwd = Path.cwd().resolve()
        resolved = (cwd / candidate).resolve()
        if not resolved.is_relative_to(cwd):
            raise PolicyError(f"policy path escapes current directory: {raw!r}")
    else:
        resolved = candidate.resolve()
    return resolved


def load_policy(path: Path) -> dict[str, Any]:
    path = _resolve_policy_path(path)
    if not path.is_file():
        raise PolicyError(f"policy not found: {path}")
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        raise PolicyError(f"{path}: invalid JSON: {error}") from error
    if not isinstance(data, dict) or data.get("schema") != POLICY_SCHEMA:
        raise PolicyError(f"{path}: expected schema {POLICY_SCHEMA!r}")
    rules = data.get("rules")
    if not isinstance(rules, dict) or not rules:
        raise PolicyError(f"{path}: rules must be a non-empty object")
    known = {
        "large_source_files",
        "strixd_env_names",
        "process_command_spawn_sites",
    }
    unknown = sorted(set(rules) - known)
    if unknown:
        raise PolicyError(f"{path}: unknown rule(s): {', '.join(unknown)}")
    for rule_id, rule in rules.items():
        if not isinstance(rule, dict):
            raise PolicyError(f"{path}: rule {rule_id}: expected object")
        cap = rule.get("cap")
        if isinstance(cap, bool) or not isinstance(cap, int) or cap < 0:
            raise PolicyError(f"{path}: rule {rule_id}: cap must be a non-negative int")
        if rule_id == "large_source_files":
            threshold = rule.get("threshold_lines", 1500)
            if (
                isinstance(threshold, bool)
                or not isinstance(threshold, int)
                or threshold < 1
            ):
                raise PolicyError(
                    f"{path}: rule {rule_id}: threshold_lines must be a positive int"
                )
        exemptions = rule.get("exemptions", [])
        if not isinstance(exemptions, list):
            raise PolicyError(f"{path}: rule {rule_id}: exemptions must be a list")
        seen_ids: set[str] = set()
        for index, exemption in enumerate(exemptions):
            where = f"{path}: rule {rule_id} exemption {index}"
            if not isinstance(exemption, dict):
                raise PolicyError(f"{where}: expected object")
            item_id = exemption.get("path", exemption.get("name"))
            if not isinstance(item_id, str) or not item_id.strip():
                raise PolicyError(f"{where}: path (or name) must be a non-empty string")
            if item_id in seen_ids:
                raise PolicyError(f"{where}: duplicate exemption for {item_id!r}")
            seen_ids.add(item_id)
            for field in ("reason", "owner"):
                value = exemption.get(field)
                if not isinstance(value, str) or not value.strip():
                    raise PolicyError(f"{where}: {field} must be non-empty")
            parse_day(exemption.get("expires"), f"{where}: expires")
            if "max" in exemption:
                maximum = exemption["max"]
                if (
                    isinstance(maximum, bool)
                    or not isinstance(maximum, int)
                    or maximum < 0
                ):
                    raise PolicyError(f"{where}: max must be a non-negative int")
    return data


def sanitize_rust_lines(lines: list[str]) -> list[str]:
    """Blank Rust string/char literals and comments so braces can be counted."""
    sanitized: list[str] = []
    block_depth = 0
    raw_hashes: int | None = None
    in_string = False
    for line in lines:
        out: list[str] = []
        index = 0
        while index < len(line):
            if in_string:
                if line[index] == "\\":
                    index += 2
                elif line[index] == '"':
                    in_string = False
                    index += 1
                else:
                    index += 1
                continue
            if raw_hashes is not None:
                closing = '"' + "#" * raw_hashes
                end = line.find(closing, index)
                if end == -1:
                    break
                index = end + len(closing)
                raw_hashes = None
                out.append(" ")
                continue
            if block_depth:
                if line.startswith("/*", index):
                    block_depth += 1
                    index += 2
                elif line.startswith("*/", index):
                    block_depth -= 1
                    index += 2
                else:
                    index += 1
                continue
            if line.startswith("//", index):
                break
            if line.startswith("/*", index):
                block_depth = 1
                index += 2
                continue
            raw = RAW_STRING_RE.match(line, index)
            if raw is not None:
                raw_hashes = len(raw.group("hashes"))
                index = raw.end()
                continue
            char = line[index]
            if char == '"':
                in_string = True
                out.append(" ")
                index += 1
                continue
            if char == "'":
                # Char literal (including escapes) or a lifetime marker.
                scan = index + 1
                if scan < len(line) and line[scan] == "\\":
                    scan += 2
                    while scan < len(line) and line[scan] != "'":
                        scan += 1
                    if scan < len(line) and line[scan] == "'":
                        index = scan + 1
                        out.append(" ")
                        continue
                elif scan + 1 < len(line) and line[scan + 1] == "'":
                    index = scan + 2
                    out.append(" ")
                    continue
                out.append(char)
                index += 1
                continue
            out.append(char)
            index += 1
        sanitized.append("".join(out))
    return sanitized


def strip_cfg_test_attribute(lines: list[str]) -> list[tuple[int, str]]:
    """Return (line_number, line) for production code, skipping cfg(test) items."""
    sanitized = sanitize_rust_lines(lines)
    result: list[tuple[int, str]] = []
    index = 0
    while index < len(lines):
        line = lines[index]
        attr = CFG_TEST_RE.match(line)
        if attr is None:
            result.append((index + 1, line))
            index += 1
            continue
        # Skip this attribute and the following item's brace block.
        depth = 0
        saw_open = False
        current = sanitized[index][attr.end() :]
        while True:
            for character in current:
                if character == "{":
                    depth += 1
                    saw_open = True
                elif character == "}":
                    depth = max(0, depth - 1)
            index += 1
            if saw_open and depth == 0:
                break
            if not saw_open and current.strip().endswith(";"):
                break
            if index >= len(lines):
                break
            current = sanitized[index]
    return result


def scan_large_files(repo_root: Path, threshold: int) -> list[dict[str, Any]]:
    items: list[dict[str, Any]] = []
    crates = repo_root / "crates"
    if not crates.is_dir():
        return items
    for path in sorted(crates.glob("*/src/**/*.rs")):
        if not path.is_file():
            continue
        line_count = len(path.read_text(encoding="utf-8").splitlines())
        if line_count > threshold:
            items.append(
                {
                    "id": path.relative_to(repo_root).as_posix(),
                    "count": 1,
                    "lines": line_count,
                }
            )
    return items


def scan_env_names(repo_root: Path) -> list[dict[str, Any]]:
    names: set[str] = set()
    crates = repo_root / "crates"
    if crates.is_dir():
        for path in sorted(crates.rglob("*.rs")):
            if not path.is_file():
                continue
            names.update(
                ENV_NAME_RE.findall(path.read_text(encoding="utf-8", errors="replace"))
            )
    return [{"id": name, "count": 1} for name in sorted(names)]


def scan_spawn_sites(repo_root: Path) -> list[dict[str, Any]]:
    sites_by_file: dict[str, list[int]] = {}
    crates = repo_root / "crates"
    if crates.is_dir():
        for path in sorted(crates.glob("*/src/**/*.rs")):
            if not path.is_file():
                continue
            lines = path.read_text(encoding="utf-8").splitlines()
            hits: list[int] = []
            for number, line in strip_cfg_test_attribute(lines):
                hits.extend(
                    number for _match in SPAWN_RE.finditer(line)
                )
            if hits:
                sites_by_file[path.relative_to(repo_root).as_posix()] = hits
    return [
        {"id": path, "count": len(lines), "lines": lines}
        for path, lines in sorted(sites_by_file.items())
    ]


def run_audit(
    repo_root: Path, policy: dict[str, Any], today: dt.date
) -> dict[str, Any]:
    rules = policy["rules"]
    results: dict[str, Any] = {}
    for rule_id, rule in sorted(rules.items()):
        rule_errors: list[str] = []
        exemptions = rule.get("exemptions", [])
        valid_exemptions: dict[str, dict[str, Any]] = {}
        for exemption in exemptions:
            item_id = exemption.get("path", exemption.get("name"))
            expires = parse_day(exemption["expires"], f"exemption {item_id}")
            if expires < today:
                rule_errors.append(
                    f"expired exemption for {item_id} (expired {expires.isoformat()}, "
                    f"today {today.isoformat()}): {exemption['reason']}"
                )
                continue
            if rule_id != "strixd_env_names" and not (repo_root / item_id).exists():
                rule_errors.append(f"exemption path does not exist: {item_id}")
                continue
            valid_exemptions[item_id] = exemption

        if rule_id == "large_source_files":
            items = scan_large_files(repo_root, rule.get("threshold_lines", 1500))
        elif rule_id == "strixd_env_names":
            items = scan_env_names(repo_root)
        else:
            items = scan_spawn_sites(repo_root)

        violations: list[dict[str, Any]] = []
        allowed: list[dict[str, Any]] = []
        for item in items:
            item_id = item["id"]
            if rule_id == "strixd_env_names":
                # Cap-only rule: unique names are counted against cap;
                # individual names are not pre-allowlisted.
                continue
            exemption = valid_exemptions.get(item_id)
            if exemption is not None:
                if rule_id == "process_command_spawn_sites":
                    maximum = exemption.get("max", 1)
                    if item["count"] <= maximum:
                        allowed.append(
                            {
                                "id": item_id,
                                "count": item["count"],
                                "expires": exemption["expires"],
                            }
                        )
                        continue
                    rule_errors.append(
                        f"{item_id}: {item['count']} spawn site(s) exceed exemption "
                        f"max={maximum} (lines {item.get('lines')})"
                    )
                else:
                    allowed.append(
                        {
                            "id": item_id,
                            "count": item["count"],
                            "expires": exemption["expires"],
                        }
                    )
                    continue
            violations.append(item)

        observed = sum(item["count"] for item in items)
        if observed > rule["cap"]:
            rule_errors.append(
                f"observed count {observed} exceeds cap {rule['cap']}"
            )
        for item in violations:
            detail = f"lines {item['lines']}" if "lines" in item else ""
            if item_id := item["id"]:
                rule_errors.append(
                    f"uncovered violation: {item_id} (count {item['count']})"
                    + (f" {detail}" if detail else "")
                )
        results[rule_id] = {
            "cap": rule["cap"],
            "observed": observed,
            "items": items,
            "allowed": allowed,
            "violations": violations,
            "errors": rule_errors,
        }
    all_errors = [
        f"{rule_id}: {error}"
        for rule_id in sorted(results)
        for error in results[rule_id]["errors"]
    ]
    return {
        "schema": "strixd.ratchet-audit.v1",
        "today": today.isoformat(),
        "passed": not all_errors,
        "errors": all_errors,
        "rules": results,
    }


def render_summary(report: dict[str, Any]) -> str:
    lines = [f"ratchet audit today={report['today']} passed={report['passed']}"]
    for rule_id, outcome in sorted(report["rules"].items()):
        lines.append(
            f"  {rule_id}: observed={outcome['observed']} cap={outcome['cap']} "
            f"allowed={len(outcome['allowed'])} violations={len(outcome['violations'])}"
        )
        for error in outcome["errors"]:
            lines.append(f"    ERROR: {error}")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="repository root directory")
    parser.add_argument(
        "--policy",
        type=Path,
        default=None,
        help=f"policy file (default: <root>/{DEFAULT_POLICY})",
    )
    parser.add_argument(
        "--today",
        default=None,
        help="date for expiry checks (YYYY-MM-DD; default UTC today)",
    )
    parser.add_argument(
        "--format",
        choices=("summary", "json"),
        default="summary",
        help="output format (default: summary)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="explicit CI-gate spelling (the audit always exits non-zero on errors)",
    )
    args = parser.parse_args(argv)
    repo_root = Path(args.root).resolve()
    policy_path = args.policy or (repo_root / DEFAULT_POLICY)
    today = (
        parse_day(args.today, "--today")
        if args.today is not None
        else dt.datetime.now(dt.timezone.utc).date()
    )
    try:
        policy = load_policy(policy_path)
        report = run_audit(repo_root, policy, today)
    except PolicyError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    if args.format == "json":
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(render_summary(report))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
