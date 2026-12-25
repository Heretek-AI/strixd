#!/usr/bin/env python3
"""Cross-repo drift control (S-24, issue #49).

Three checks, one per contract surface that must not silently
drift:

* ``--glossary``: ``GLOSSARY.md`` is byte-identical in all
  three Heretek-AI repos (strixd, strixd-runners,
  strixd-recipes). This repo pins the canonical SHA-256; each
  sibling repo pins the same value in its own copy of this
  script. To change the glossary: edit all three copies to
  identical bytes, then update the pinned hash here and in
  both sibling scripts in the same change window (the CI job
  in the repo whose copy diverged fails naming the file).
* ``--engines``: the Engine set is identical across its three
  owners — the Rust ``Engine`` enum in ``strixd-core``, the
  JSON schema enum in strixd-recipes, and the Python
  ``VALID_ENGINES`` set in strixd-recipes. In CI (siblings not
  checked out) the Rust enum is compared against the pinned
  set below; locally the sibling files are compared too when
  present.
* ``--adr-refs``: every ``ADR-NNNN`` citation in tracked
  text files resolves to a tracked file under ``docs/adr/``
  (or an explicitly allowlisted external citation, see
  ``EXTERNAL_ADR_REFS``), and every ADR file is listed in
  ``docs/adr/README.md``. ADR numbers are never reused; gaps
  are documented in the index, never filled retroactively.

Stdlib only. ``--ci`` selects the CI mode: sibling checkouts
are not required (pinned comparisons still enforced).
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path

# Canonical generated recipe JSON Schema SHA-256 (S-39):
# crates/strixd-core/schemas/recipe.schema.json is generator
# output (see generate-recipe-schema); strixd-recipes carries
# the byte-identical mirror at schemas/recipe.schema.json.
# Regenerate + update this pin in the same change window.
PINNED_RECIPE_SCHEMA_SHA256 = (
    "a6cf19c1691ce01bf39375f66b4eaf6ceaca1bc03e8a85790f6115a4b54ac1ce"
)

# Canonical generated lineup envelope JSON Schema SHA-256 (S-59):
# crates/strixd-core/schemas/lineup.schema.json is generator output
# (see generate-lineup-schema); strixd-recipes carries the
# byte-identical mirror at schemas/lineup.schema.json. Regenerate +
# update this pin in the same change window.
PINNED_LINEUP_SCHEMA_SHA256 = (
    "c12a22a257c18b4e8cc8a35f6355e8eacf98f02da27b989f16330ae9d9c39821"
)

# Canonical GLOSSARY.md SHA-256 (all three repos carry the same
# pinned value; update in lockstep on any glossary change).
PINNED_GLOSSARY_SHA256 = (
    "ce55f6f172c8dcb5ce7a56b58753472d5aad4bfc40e8d1f515e3c903daf5c04e"
)

# The Engine kebab-case set, mirrored in strixd-core (Rust
# enum), strixd-recipes schema + validator (JSON/Python).
PINNED_ENGINES = frozenset(
    {
        "crucible-strix-halo",
        "gufo",
        "libosmos",
        "llama-cpp",
        "project-maya",
    }
)

# External ADR citations that legitimately do not resolve to
# this repo's docs/adr/ tree, keyed by (ADR number, path) with
# the reason. Anything not listed here must resolve locally.
EXTERNAL_ADR_REFS: dict[tuple[str, str], str] = {
    (
        "ADR-0029",
        "docs/NOTES.md",
    ): "Hal0 ADR-0029 cited as external evidence (Hal0 ownership "
    "split) in the S-07 notes entry; not a strixd ADR.",
    (
        "ADR-0057",
        "docs/U-1-SCOPE-MEMO.md",
    ): "Hal0 ADR-0057 cited as external evidence (xdna runner "
    "explicit-only/opt-in decision) in the U-1 memo; not a strixd ADR.",
    (
        "ADR-0059",
        "docs/U-1-SCOPE-MEMO.md",
    ): "Hal0 ADR-0059 cited as external evidence (per-op xdna "
    "vs FLM trichotomy) in the U-1 memo; not a strixd ADR.",
    (
        "ADR-0071",
        "docs/NOTES.md",
    ): "Hal0 ADR-0071 cited as external evidence (built-in "
    "profiles edited in place) in the W2-02 delta entry; "
    "not a strixd ADR.",
    (
        "ADR-0071",
        "docs/adr/0007-tune-edits-live-beside-shipped-values.md",
    ): "Hal0 ADR-0071 cited as external evidence for the "
    "edited-in-place Tune store decision; not a strixd ADR.",
    (
        "ADR-0071",
        "crates/strixd-store/migrations/0009_tunes.sql",
    ): "Hal0 ADR-0071 cited as external evidence for the "
    "tune-store schema semantics; not a strixd ADR.",
}

ADR_REF_RE = re.compile(r"\bADR-(\d{4})\b")
ADR_FILE_RE = re.compile(r"^(\d{4})-.*\.md$")
SCAN_SUFFIXES = {".md", ".rs", ".py", ".toml", ".yml", ".yaml", ".sh", ".json"}


def sha256_of(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def check_glossary(root: Path, ci_mode: bool) -> list[str]:
    errors: list[str] = []
    local = root / "GLOSSARY.md"
    if not local.is_file():
        return [f"GLOSSARY.md: missing at {local}"]
    digest = sha256_of(local)
    if digest != PINNED_GLOSSARY_SHA256:
        errors.append(
            f"GLOSSARY.md: sha256 {digest} != pinned "
            f"{PINNED_GLOSSARY_SHA256} (sync all three repos and "
            "update the pin in scripts/check-drift.py)"
        )
    for sibling in ("strixd-runners", "strixd-recipes"):
        candidate = root.parent / sibling / "GLOSSARY.md"
        if candidate.is_file():
            sib_digest = sha256_of(candidate)
            if sib_digest != digest:
                errors.append(
                    f"{candidate}: sha256 {sib_digest} != "
                    f"GLOSSARY.md sha256 {digest} (glossary drift "
                    "between repos)"
                )
        elif not ci_mode:
            errors.append(
                f"{candidate}: sibling glossary not found "
                "(expected a sibling checkout next to this repo; "
                "use --ci outside the three-repo layout)"
            )
    return errors


RUST_ENGINE_RE = re.compile(r"pub enum Engine \{(?P<body>.*?)\n\}", re.DOTALL)
RUST_AS_STR_RE = re.compile(r'Self::\w+ => "([^"]+)"')


def rust_engine_set(root: Path) -> set[str]:
    source = (root / "crates/strixd-core/src/lib.rs").read_text(encoding="utf-8")
    if RUST_ENGINE_RE.search(source) is None:
        raise ValueError("Engine enum not found in crates/strixd-core/src/lib.rs")
    # The kebab strings live in `impl Engine { fn as_str }` right
    # after the enum (serde rename_all = "kebab-case" must agree);
    # scope the arm scan to that impl block only.
    impl_at = source.find("impl Engine {")
    if impl_at < 0:
        raise ValueError("impl Engine block not found in crates/strixd-core/src/lib.rs")
    block = source[impl_at : impl_at + 2048]
    names = RUST_AS_STR_RE.findall(block)
    if len(names) != len(set(names)) or not names:
        raise ValueError(f"Engine as_str mapping malformed: {names!r}")
    return set(names)


def schema_engine_set(path: Path) -> set[str]:
    data = json.loads(path.read_text(encoding="utf-8"))

    def walk(node: object) -> set[str]:
        if isinstance(node, dict):
            enum = node.get("enum")
            if (
                isinstance(enum, list)
                and enum
                and all(isinstance(item, str) for item in enum)
                and "libosmos" in enum
            ):
                return set(enum)
            for value in node.values():
                found = walk(value)
                if found:
                    return found
        elif isinstance(node, list):
            for item in node:
                found = walk(item)
                if found:
                    return found
        return set()

    found = walk(data)
    if not found:
        raise ValueError(f"engine enum not found in {path}")
    return found


def python_engine_set(path: Path) -> set[str]:
    tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
    for node in tree.body:
        if isinstance(node, ast.Assign) and any(
            isinstance(target, ast.Name) and target.id == "VALID_ENGINES"
            for target in node.targets
        ):
            value = ast.literal_eval(node.value)
            if isinstance(value, (set, frozenset)):
                return {str(item) for item in value}
    raise ValueError(f"VALID_ENGINES not found in {path}")


def check_engines(root: Path, ci_mode: bool) -> list[str]:
    errors: list[str] = []
    owners: dict[str, set[str]] = {}
    try:
        owners["strixd-core Engine enum (Rust)"] = rust_engine_set(root)
    except (OSError, ValueError) as error:
        errors.append(f"strixd-core Engine enum (Rust): {error}")
    schema_path = root.parent / "strixd-recipes" / "schemas" / "recipe.schema.json"
    if schema_path.is_file():
        try:
            owners["strixd-recipes recipe.schema.json (JSON)"] = schema_engine_set(
                schema_path
            )
        except (OSError, ValueError, json.JSONDecodeError) as error:
            errors.append(f"strixd-recipes recipe.schema.json (JSON): {error}")
    elif not ci_mode:
        errors.append(
            f"{schema_path}: sibling schema not found (use --ci outside the layout)"
        )
    validator_path = root.parent / "strixd-recipes" / "scripts" / "validate-recipes.py"
    if validator_path.is_file():
        try:
            owners["strixd-recipes VALID_ENGINES (Python)"] = python_engine_set(
                validator_path
            )
        except (OSError, ValueError, SyntaxError) as error:
            errors.append(f"strixd-recipes VALID_ENGINES (Python): {error}")
    elif not ci_mode:
        errors.append(
            f"{validator_path}: sibling validator not found (use --ci outside the layout)"
        )
    for owner, values in owners.items():
        if values != PINNED_ENGINES:
            errors.append(
                f"{owner}: engine set differs from pinned set "
                f"(only here: {sorted(values - PINNED_ENGINES)}, "
                f"only pinned: {sorted(PINNED_ENGINES - values)})"
            )
    return errors


def tracked_files(root: Path) -> list[Path]:
    proc = subprocess.run(
        ["git", "ls-files", "-z"],
        cwd=root,
        capture_output=True,
        check=False,
        timeout=60,
    )
    if proc.returncode != 0:
        return sorted(
            path
            for path in root.rglob("*")
            if path.is_file() and path.suffix in SCAN_SUFFIXES
        )
    names = proc.stdout.decode("utf-8", "surrogateescape").split("\0")
    return [root / name for name in names if name]


# Files that legitimately contain the citation PATTERN as
# data (the allowlist key itself, the regex, fixture strings
# for orphan tests). Excluded by path in check_adr_refs;
# every other tracked file is scanned.
SELF_SCAN_EXEMPT = frozenset(
    {"scripts/check-drift.py", "scripts/tests/test_check_drift.py"}
)


def check_adr_refs(root: Path) -> list[str]:
    errors: list[str] = []
    adr_dir = root / "docs" / "adr"
    known: dict[str, Path] = {}
    if adr_dir.is_dir():
        for path in sorted(adr_dir.iterdir()):
            match = ADR_FILE_RE.match(path.name)
            if match:
                known[match.group(1)] = path
    index_path = adr_dir / "README.md"
    indexed: set[str] = set()
    if index_path.is_file():
        index_text = index_path.read_text(encoding="utf-8")
        indexed = set(ADR_FILE_RE.findall(index_text))
        indexed |= set(re.findall(r"\b(\d{4})\b", index_text))
    else:
        errors.append("docs/adr/README.md: ADR index missing")
    for number, path in sorted(known.items()):
        if number not in indexed:
            errors.append(
                f"docs/adr/README.md: ADR-{number} ({path.name}) "
                "is not listed in the index"
            )
    for path in tracked_files(root):
        if path.suffix not in SCAN_SUFFIXES or not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        if rel in SELF_SCAN_EXEMPT:
            continue
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        for number in sorted(set(ADR_REF_RE.findall(text))):
            adr_id = f"ADR-{number}"
            if number in known:
                continue
            if (adr_id, rel) in EXTERNAL_ADR_REFS:
                continue
            errors.append(
                f"{rel}: cites {adr_id} but no tracked "
                f"docs/adr/{number}-*.md exists and it is not an "
                "allowlisted external citation"
            )
    return errors


def check_recipe_schema(root: Path, ci_mode: bool) -> list[str]:
    rel = "crates/strixd-core/schemas/recipe.schema.json"
    local = root / rel
    if not local.is_file():
        return [f"{rel}: missing at {local}"]
    errors: list[str] = []
    digest = sha256_of(local)
    if digest != PINNED_RECIPE_SCHEMA_SHA256:
        errors.append(
            f"{rel}: sha256 {digest} != pinned "
            f"{PINNED_RECIPE_SCHEMA_SHA256} (regenerate with "
            "generate-recipe-schema, mirror to strixd-recipes, "
            "update the pin in scripts/check-drift.py)"
        )
    candidate = root.parent / "strixd-recipes" / "schemas" / "recipe.schema.json"
    if candidate.is_file():
        sib_digest = sha256_of(candidate)
        if sib_digest != digest:
            errors.append(
                f"{candidate}: sha256 {sib_digest} != {rel} sha256 "
                f"{digest} (recipe schema drift between repos)"
            )
    elif not ci_mode:
        errors.append(
            f"{candidate}: sibling recipe schema not found "
            "(expected a sibling checkout next to this repo; "
            "use --ci outside the three-repo layout)"
        )
    return errors


def check_lineup_schema(root: Path, ci_mode: bool) -> list[str]:
    rel = "crates/strixd-core/schemas/lineup.schema.json"
    local = root / rel
    if not local.is_file():
        return [f"{rel}: missing at {local}"]
    errors: list[str] = []
    digest = sha256_of(local)
    if digest != PINNED_LINEUP_SCHEMA_SHA256:
        errors.append(
            f"{rel}: sha256 {digest} != pinned "
            f"{PINNED_LINEUP_SCHEMA_SHA256} (regenerate with "
            "generate-lineup-schema, mirror to strixd-recipes, "
            "update the pin in scripts/check-drift.py)"
        )
    candidate = root.parent / "strixd-recipes" / "schemas" / "lineup.schema.json"
    if candidate.is_file():
        sib_digest = sha256_of(candidate)
        if sib_digest != digest:
            errors.append(
                f"{candidate}: sha256 {sib_digest} != {rel} sha256 "
                f"{digest} (lineup schema drift between repos)"
            )
    elif not ci_mode:
        errors.append(
            f"{candidate}: sibling lineup schema not found "
            "(expected a sibling checkout next to this repo; "
            "use --ci outside the three-repo layout)"
        )
    return errors


CHECKS = {
    "glossary": check_glossary,
    "engines": check_engines,
    "recipe-schema": check_recipe_schema,
    "lineup-schema": check_lineup_schema,
}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="repository root (default: parent of scripts/)",
    )
    parser.add_argument(
        "--ci", action="store_true", help="CI mode: siblings may be absent"
    )
    parser.add_argument("--glossary", action="store_true")
    parser.add_argument("--engines", action="store_true")
    parser.add_argument("--adr-refs", action="store_true")
    parser.add_argument("--recipe-schema", action="store_true")
    parser.add_argument("--lineup-schema", action="store_true")
    parser.add_argument("--all", action="store_true")
    args = parser.parse_args(argv)
    root: Path = args.root
    selected: list[str] = []
    if args.all or not (
        args.glossary
        or args.engines
        or args.adr_refs
        or args.recipe_schema
        or args.lineup_schema
    ):
        selected = [
            "glossary",
            "engines",
            "adr-refs",
            "recipe-schema",
            "lineup-schema",
        ]
    else:
        if args.glossary:
            selected.append("glossary")
        if args.engines:
            selected.append("engines")
        if args.adr_refs:
            selected.append("adr-refs")
        if args.recipe_schema:
            selected.append("recipe-schema")
        if args.lineup_schema:
            selected.append("lineup-schema")
    failed = False
    for name in selected:
        if name == "adr-refs":
            errors = check_adr_refs(root)
        else:
            errors = CHECKS[name](root, args.ci)
        if errors:
            failed = True
            print(f"FAIL {name}:")
            for error in errors:
                print(f"  - {error}")
        else:
            print(f"PASS {name}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
