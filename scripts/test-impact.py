#!/usr/bin/env python3
"""Plan affected test suites from reviewed path ownership (MB-10, #91 delta).

Adapted from MBufo tests/functional/impact.py (Copyright (c) 2026 gufo
contributors, MIT License; pinned MBufo commit
235c2736e5a3eb2a1a9e14245f09733e7db81d3b). See
THIRD_PARTY_NOTICES.md for provenance and license terms.

The planner is pure Python, read-only, and never runs a build or test.
It maps changed repository paths to behavior tags and suites declared in
``scripts/tests/impact.json``:

* conservative selection: a suite is chosen when any behavior it covers
  or uses intersects the rule's affected behavior tags, or when it is a
  baseline suite;
* ``full`` tier selects every matching suite except explicitly
  ``deferred`` ones;
* ``pr`` tier defers suites marked ``tier: release`` unless a path
  matches their ``escalate`` globs, recording the escalation path.

Issue #91 is trigger-gated (PR median > 8 minutes or > 2 000 tests) and
this planner is advisory only; no workflow job is added until that
trigger fires. Run it manually to inspect the plan:

  python3 scripts/test-impact.py --repo . --base origin/main --head HEAD --tier pr
  python3 scripts/test-impact.py docs/NOTES.md scripts/check-docs.py

Exit codes: 0 on a plan, 1 on validation/input errors.
"""

from __future__ import annotations

import argparse
import fnmatch
import json
import re
import subprocess
import sys
from pathlib import Path, PurePosixPath
from typing import Any

MANIFEST_SCHEMA = 1
PLAN_SCHEMA = "strixd.impact-plan.v1"
GIT_REF_RE = re.compile(r"[A-Za-z0-9_][A-Za-z0-9._/@{}~^:+-]*")
COMMIT_RE = re.compile(r"[0-9a-f]{40}")

# Single registry of test suites; scripts/tests/impact.json must declare
# exactly these suites so the manifest cannot drift from runnable commands.
SUITE_REGISTRY: dict[str, str] = {
    "python-scripts": "python3 -m unittest discover -s scripts/tests",
    "cargo-core": "cargo test -p strixd-core",
    "cargo-store": "cargo test -p strixd-store",
    "cargo-sysfs": "cargo test -p strixd-sysfs",
    "cargo-runtime": "cargo test -p strixd-runtime",
    "cargo-gateway": "cargo test -p strixd-gateway",
    "cargo-cli": "cargo test -p strixd-cli",
    "cargo-workspace": "cargo test --workspace",
    "web-unit": "cd web && bun test",
    "web-e2e": "cd web && bun run test:e2e",
    "release-check": "bash scripts/release-check.sh",
}
SUITES = tuple(SUITE_REGISTRY)


class ManifestError(ValueError):
    """Raised when the impact manifest or planner input is invalid."""


def suite_names() -> list[str]:
    return list(SUITES)


def validate(manifest: Any, names: list[str] | tuple[str, ...] = SUITES) -> None:
    if not isinstance(manifest, dict) or manifest.get("schema") != MANIFEST_SCHEMA:
        raise ManifestError(f"Unsupported impact schema (expected {MANIFEST_SCHEMA})")
    if set(names) != set(manifest.get("suites", {})):
        raise ManifestError(
            "Suite registry and impact manifest differ: "
            + str(sorted(set(names) ^ set(manifest.get("suites", {}))))
        )
    behaviors = manifest.get("behaviors")
    if (
        not isinstance(behaviors, list)
        or not behaviors
        or len(set(behaviors)) != len(behaviors)
        or not all(isinstance(tag, str) and tag for tag in behaviors)
    ):
        raise ManifestError("behaviors must be a list of unique non-empty strings")
    tags = set(behaviors)
    suites = manifest["suites"]
    for name in sorted(suites):
        suite = suites[name]
        if not isinstance(suite, dict):
            raise ManifestError(f"Suite {name}: expected object")
        covers = suite.get("covers")
        uses = suite.get("uses", [])
        if not isinstance(covers, list) or not covers or not set(covers) <= tags:
            raise ManifestError(f"Unknown suite behavior: {name}")
        if not isinstance(uses, list) or not set(uses) <= tags:
            raise ManifestError(f"Unknown suite behavior: {name}")
        if suite.get("status") not in ("active", "deferred"):
            raise ManifestError(f"Unknown suite status: {name}")
        if suite.get("tier", "pr") not in ("pr", "release"):
            raise ManifestError(f"Unknown suite tier: {name}")
        if "escalate" in suite:
            if (
                suite.get("tier") != "release"
                or not isinstance(suite["escalate"], list)
                or not suite["escalate"]
                or not all(isinstance(item, str) and item for item in suite["escalate"])
            ):
                raise ManifestError(
                    f"Only release suites escalate, by non-empty path globs: {name}"
                )
    rules = manifest.get("rules")
    if not isinstance(rules, list) or not rules:
        raise ManifestError("rules must be a non-empty list")
    ids: set[str] = set()
    combined = [*rules, {"id": "fallback", **manifest.get("fallback", {})}]
    for rule in combined:
        if not isinstance(rule, dict):
            raise ManifestError("rule entries must be objects")
        rule_id = rule.get("id")
        if not isinstance(rule_id, str) or not rule_id:
            raise ManifestError("rule id must be a non-empty string")
        if rule_id in ids:
            raise ManifestError(f"Duplicate rule: {rule_id}")
        ids.add(rule_id)
        if rule_id != "fallback":
            paths = rule.get("paths")
            if (
                not isinstance(paths, list)
                or not paths
                or not all(isinstance(path, str) and path for path in paths)
            ):
                raise ManifestError(f"Rule {rule_id}: paths must be non-empty strings")
            priority = rule.get("priority")
            if isinstance(priority, bool) or not isinstance(priority, int):
                raise ManifestError(f"Rule {rule_id}: priority must be an integer")
            if not isinstance(rule.get("ignored", False), bool):
                raise ManifestError(f"Rule {rule_id}: ignored must be boolean")
        affects = rule.get("affects")
        if not isinstance(affects, list) or not set(affects) <= tags | {"*"}:
            raise ManifestError(f"Unknown rule behavior: {rule_id}")
        obligations = rule.get("obligations", [])
        if not isinstance(obligations, list) or not all(
            isinstance(item, str) and item for item in obligations
        ):
            raise ManifestError(f"Rule {rule_id}: obligations must be strings")
    baseline = manifest.get("baseline_suites", [])
    if not isinstance(baseline, list) or not set(baseline) <= set(names):
        raise ManifestError("Unknown baseline suite")
    if not all(isinstance(tag, str) and tag for tag in manifest.get("behaviors", [])):
        raise ManifestError("Invalid behavior tags")


def _resolve_cli_path(raw: str | Path, what: str) -> Path:
    """Resolve a CLI path and keep relative arguments inside the cwd."""
    candidate = Path(raw).expanduser()
    if not candidate.is_absolute():
        cwd = Path.cwd().resolve()
        resolved = (cwd / candidate).resolve()
        if not resolved.is_relative_to(cwd):
            raise ManifestError(f"{what}: path escapes current directory: {raw!r}")
    else:
        resolved = candidate.resolve()
    return resolved


def _resolve_commit(repo: Path, ref: str, what: str) -> str:
    """Resolve a CLI revision to a full commit hash before git diff uses it."""
    if not isinstance(ref, str) or not GIT_REF_RE.fullmatch(ref):
        raise ManifestError(f"{what}: invalid git revision: {ref!r}")
    try:
        output = subprocess.check_output(
            [
                "git",
                "-C",
                str(repo),
                "rev-parse",
                "--verify",
                "--end-of-options",
                f"{ref}^{{commit}}",
            ],
            stderr=subprocess.PIPE,
        )
    except subprocess.CalledProcessError as error:
        detail = error.stderr.decode("utf-8", errors="replace").strip()
        raise ManifestError(
            f"{what}: cannot resolve git revision {ref!r}: {detail or error.returncode}"
        ) from error
    commit = output.decode("utf-8", errors="replace").strip()
    if not COMMIT_RE.fullmatch(commit):
        raise ManifestError(
            f"{what}: git did not return a full commit hash for {ref!r}"
        )
    return commit


def changed_paths(repo: str | Path, base: str, head: str) -> list[str]:
    """Return changed paths with no rename detection (delete + add retained)."""
    repo_path = _resolve_cli_path(repo, "repository")
    if not repo_path.is_dir():
        raise ManifestError(f"repository not found: {repo}")
    base_commit = _resolve_commit(repo_path, base, "base")
    head_commit = _resolve_commit(repo_path, head, "head")
    try:
        output = subprocess.check_output(
            [
                "git",
                "-C",
                str(repo_path),
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                base_commit,
                head_commit,
                "--",
            ],
            stderr=subprocess.PIPE,
        )
    except subprocess.CalledProcessError as error:
        detail = error.stderr.decode("utf-8", errors="replace").strip()
        raise ManifestError(f"git diff failed: {detail or error.returncode}") from error
    return [item.decode("utf-8") for item in output.split(b"\0") if item]


def plan(
    manifest: dict[str, Any],
    paths: list[str],
    tier: str = "full",
) -> dict[str, Any]:
    if tier not in ("pr", "full"):
        raise ManifestError("Unknown tier: " + tier)
    selected: dict[str, dict[str, Any]] = {}
    deferred: dict[str, dict[str, Any]] = {}
    obligations: list[dict[str, str]] = []
    resolutions: list[dict[str, Any]] = []
    baseline = set(manifest.get("baseline_suites", []))
    suites = manifest["suites"]
    rules = manifest["rules"]
    fallback = {"id": "fallback", **manifest.get("fallback", {})}

    def add_suite(suite_name: str, reason: dict[str, Any]) -> None:
        suite = suites[suite_name]
        target = deferred if suite["status"] == "deferred" else selected
        row = target.setdefault(
            suite_name,
            {
                "suite": suite_name,
                "command": SUITE_REGISTRY[suite_name],
                "covers": sorted(set(suite["covers"])),
                "reasons": [],
            },
        )
        if reason not in row["reasons"]:
            row["reasons"].append(reason)

    for suite_name in sorted(baseline):
        add_suite(
            suite_name,
            {
                "path": "<baseline>",
                "rule": "baseline",
                "behaviors": [],
                "baseline": True,
            },
        )

    if not paths:
        paths = []
    for path in sorted(set(paths)):
        parts = PurePosixPath(path).parts
        if not parts or path.startswith("/") or ".." in parts:
            raise ManifestError("Expected repository-relative path: " + path)
        matches = [
            rule
            for rule in rules
            if any(fnmatch.fnmatchcase(path, pattern) for pattern in rule["paths"])
        ]
        if matches:
            priority = max(rule["priority"] for rule in matches)
            active = [rule for rule in matches if rule["priority"] == priority]
        else:
            active = [fallback]
        resolutions.append(
            {"path": path, "rules": [rule["id"] for rule in active]}
        )
        for rule in active:
            if rule.get("ignored", False):
                continue
            obligations.extend(
                {"path": path, "rule": rule["id"], "check": check}
                for check in rule.get("obligations", [])
            )
            for suite_name, suite in suites.items():
                suite_tags = set(suite["covers"]) | set(suite.get("uses", []))
                intersects = "*" in rule["affects"] or bool(
                    suite_tags & set(rule["affects"])
                )
                is_baseline = suite_name in baseline
                if not intersects and not is_baseline:
                    continue
                add_suite(
                    suite_name,
                    {
                        "path": path,
                        "rule": rule["id"],
                        "behaviors": (
                            ["*"]
                            if "*" in rule["affects"]
                            else sorted(suite_tags & set(rule["affects"]))
                        ),
                        "baseline": is_baseline,
                    },
                )

    release_only: dict[str, dict[str, Any]] = {}
    if tier == "pr":
        for suite_name, row in list(selected.items()):
            suite = suites[suite_name]
            if suite.get("tier", "pr") != "release":
                continue
            escalated = sorted(
                path
                for path in set(paths)
                if any(
                    fnmatch.fnmatchcase(path, pattern)
                    for pattern in suite.get("escalate", [])
                )
            )
            if escalated:
                row["escalated_by"] = escalated
            else:
                release_only[suite_name] = selected.pop(suite_name)

    return {
        "schema": PLAN_SCHEMA,
        "tier": tier,
        "advisory": True,
        "paths": resolutions,
        "selected": sorted(selected.values(), key=lambda row: row["suite"]),
        "release_only": sorted(release_only.values(), key=lambda row: row["suite"]),
        "deferred": sorted(deferred.values(), key=lambda row: row["suite"]),
        "obligations": obligations,
    }


def main(argv: list[str] | None = None) -> int:
    default_manifest = Path(__file__).resolve().parent / "tests" / "impact.json"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", nargs="*")
    parser.add_argument("--manifest", type=Path, default=default_manifest)
    parser.add_argument("--repo", type=Path)
    parser.add_argument("--base")
    parser.add_argument("--head")
    parser.add_argument(
        "--tier",
        choices=("pr", "full"),
        default="full",
        help="pr defers release suites unless their escalation paths changed",
    )
    parser.add_argument("--output", type=Path)
    args = parser.parse_args(argv)
    try:
        manifest_path = _resolve_cli_path(args.manifest, "manifest")
        if not manifest_path.is_file():
            raise ManifestError(f"manifest not found: {args.manifest}")
        try:
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError as error:
            raise ManifestError(f"{manifest_path}: invalid JSON: {error}") from error
        validate(manifest, suite_names())
        if any((args.repo, args.base, args.head)):
            if not all((args.repo, args.base, args.head)) or args.paths:
                raise ManifestError(
                    "Use either paths or --repo/--base/--head together"
                )
            paths = changed_paths(args.repo, args.base, args.head)
        else:
            paths = args.paths
        result = plan(manifest, paths, args.tier)
        result.update(base=args.base, head=args.head)
        content = json.dumps(result, indent=2, sort_keys=True) + "\n"
        if args.output:
            output_path = _resolve_cli_path(args.output, "output")
            if not output_path.parent.is_dir():
                raise ManifestError(
                    f"output directory does not exist: {output_path.parent}"
                )
            output_path.write_text(content, encoding="utf-8")
        else:
            print(content, end="")
    except (ManifestError, OSError, KeyError) as error:
        parser.error(str(error))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
