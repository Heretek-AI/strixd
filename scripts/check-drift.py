#!/usr/bin/env python3
"""Cross-repo drift control (S-24, issue #49; #275 fail-closed hardening).

Contract surfaces that must not silently drift across the three
Heretek-AI repos:

* ``--glossary``: ``GLOSSARY.md`` is pinned by SHA-256. The same pins
  live in this script, which is self-contained and can be copied
  verbatim into ``strixd-recipes`` and ``strixd-runners`` so every repo
  CI verifies its own local copy against the canonical pin.
* ``--engines``: the Engine kebab-case set is pinned and checked on
  every owner present locally (Rust ``Engine`` enum in strixd-core,
  recipe schema engine enum, recipes validator ``VALID_ENGINES``, and
  runners ``runners.json``); sibling copies are cross-compared when a
  sibling checkout is present.
* ``--tasks``: the RecipeTask modality set is pinned and checked on
  every owner present locally (Rust ``RecipeTask`` enum, recipe schema
  task enum, recipes validator ``VALID_TASKS``), with sibling
  cross-checks when present.
* ``--recipe-schema`` / ``--lineup-schema``: generated JSON Schemas are
  pinned by SHA-256. Both the strixd layout
  (``crates/strixd-core/schemas/...``) and the strixd-recipes mirror
  layout (``schemas/...``) are recognized; sibling copies are also
  compared byte-for-byte when present.
* ``--adr-refs`` (strixd only): every ``ADR-NNNN`` citation in tracked
  text files resolves to a tracked file under ``docs/adr/`` (or an
  explicitly allowlisted external citation, see
  ``EXTERNAL_ADR_REFS``), and every ADR file is listed in
  ``docs/adr/README.md``. ADR numbers are never reused; gaps are
  documented in the index, never filled retroactively.

Fail-closed ``--ci`` without requiring sibling checkouts (#275): every
selected check MUST verify at least one local pinned contract artifact;
a missing local owner is an error (never a vacuous PASS). Missing
sibling checkouts are tolerated under ``--ci`` only because the local
pinned contract is enforced and the same script+pins run in each
sibling CI; when sibling checkouts are present they are additionally
compared. ``--allow-absent-siblings`` permits absent siblings outside
``--ci`` for single-repo local runs and is never used in CI.

Stdlib only.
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
from typing import Callable

# Canonical generated recipe JSON Schema SHA-256 (S-39):
# crates/strixd-core/schemas/recipe.schema.json is generator
# output (see generate-recipe-schema); strixd-recipes carries
# the byte-identical mirror at schemas/recipe.schema.json.
# Regenerate + update this pin in the same change window.
PINNED_RECIPE_SCHEMA_SHA256 = (
    "a810f270dfed8640d4ef13ad3fb1d1ee38b2f1676e2bc1b4248a47add56c65d8"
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
# enum), strixd-recipes schema + validator (JSON/Python), and
# strixd-runners runners.json.
PINNED_ENGINES = frozenset(
    {
        "crucible-strix-halo",
        "gufo",
        "libosmos",
        "llama-cpp",
        "project-maya",
    }
)

# The seven canonical RecipeTask modality names (ADR-0008, #252),
# mirrored in strixd-core (Rust enum), strixd-recipes schema, and
# strixd-recipes validator.
PINNED_TASKS = frozenset(
    {
        "llm",
        "embedding",
        "rerank",
        "tts",
        "asr",
        "decision",
        "image",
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

RECIPE_SCHEMA_RELS = (
    "crates/strixd-core/schemas/recipe.schema.json",
    "schemas/recipe.schema.json",
)
LINEUP_SCHEMA_RELS = (
    "crates/strixd-core/schemas/lineup.schema.json",
    "schemas/lineup.schema.json",
)
SIBLING_REPOS = ("strixd", "strixd-recipes", "strixd-runners")


def sha256_of(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _same_path(left: Path, right: Path) -> bool:
    try:
        return left.resolve() == right.resolve()
    except OSError:
        return left == right


def _sibling_glossary_paths(root: Path, local: Path) -> list[Path]:
    candidates: list[Path] = []
    for sibling in SIBLING_REPOS:
        candidate = root.parent / sibling / "GLOSSARY.md"
        if _same_path(candidate, local):
            continue
        if candidate not in candidates:
            candidates.append(candidate)
    return candidates


def check_glossary(
    root: Path, ci_mode: bool, *, allow_absent_siblings: bool = False
) -> list[str]:
    errors: list[str] = []
    local = root / "GLOSSARY.md"
    if not local.is_file():
        return [f"GLOSSARY.md: missing at {local} (pinned hash cannot be verified)"]
    digest = sha256_of(local)
    if digest != PINNED_GLOSSARY_SHA256:
        errors.append(
            f"GLOSSARY.md: sha256 {digest} != pinned "
            f"{PINNED_GLOSSARY_SHA256} (sync all three repos and "
            "update the pin in scripts/check-drift.py)"
        )
    absent_ok = ci_mode or allow_absent_siblings
    for candidate in _sibling_glossary_paths(root, local):
        if candidate.is_file():
            sib_digest = sha256_of(candidate)
            if sib_digest != digest:
                errors.append(
                    f"{candidate}: sha256 {sib_digest} != "
                    f"GLOSSARY.md sha256 {digest} (glossary drift "
                    "between repos)"
                )
        elif not absent_ok:
            errors.append(
                f"{candidate}: sibling glossary not found "
                "(expected a sibling checkout next to this repo; "
                "use --ci for pinned single-repo verification)"
            )
    return errors


RUST_ENGINE_RE = re.compile(r"pub enum Engine \{(?P<body>.*?)\n\}", re.DOTALL)
RUST_TASK_ENUM_RE = re.compile(
    r"pub enum RecipeTask \{(?P<body>.*?)\n\}", re.DOTALL
)
RUST_AS_STR_RE = re.compile(r'Self::\w+ => "([^"]+)"')


def _rust_enum_wire_names(source: str, enum_name: str, label: str) -> set[str]:
    enum_re = RUST_ENGINE_RE if enum_name == "Engine" else RUST_TASK_ENUM_RE
    if enum_re.search(source) is None:
        raise ValueError(f"{label} enum not found in crates/strixd-core/src/lib.rs")
    # The kebab strings live in `impl <Enum> { fn as_str }` right
    # after the enum (serde rename_all = "kebab-case" must agree);
    # scope the arm scan to that impl block only.
    impl_at = source.find(f"impl {enum_name} {{")
    if impl_at < 0:
        raise ValueError(
            f"impl {enum_name} block not found in crates/strixd-core/src/lib.rs"
        )
    block = source[impl_at : impl_at + 2048]
    names = RUST_AS_STR_RE.findall(block)
    if len(names) != len(set(names)) or not names:
        raise ValueError(f"{label} as_str mapping malformed: {names!r}")
    return set(names)


def _rust_engine_set_file(path: Path) -> set[str]:
    return _rust_enum_wire_names(
        path.read_text(encoding="utf-8"), "Engine", "Engine"
    )


def _rust_task_set_file(path: Path) -> set[str]:
    return _rust_enum_wire_names(
        path.read_text(encoding="utf-8"), "RecipeTask", "RecipeTask"
    )


def rust_engine_set(root: Path) -> set[str]:
    return _rust_engine_set_file(root / "crates/strixd-core/src/lib.rs")


def rust_task_set(root: Path) -> set[str]:
    return _rust_task_set_file(root / "crates/strixd-core/src/lib.rs")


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


def schema_task_set(path: Path) -> set[str]:
    data = json.loads(path.read_text(encoding="utf-8"))

    def find_task_node(node: object) -> dict | None:
        if isinstance(node, dict):
            if isinstance(node.get("RecipeTask"), dict):
                return node["RecipeTask"]
            for value in node.values():
                found = find_task_node(value)
                if found is not None:
                    return found
        elif isinstance(node, list):
            for item in node:
                found = find_task_node(item)
                if found is not None:
                    return found
        return None

    task_node = find_task_node(data)
    if task_node is None:
        raise ValueError(f"RecipeTask definition not found in {path}")
    enum = task_node.get("enum")
    if (
        not isinstance(enum, list)
        or not enum
        or not all(isinstance(item, str) and item for item in enum)
    ):
        raise ValueError(f"RecipeTask enum malformed in {path}")
    return set(enum)


def _python_literal_set(path: Path, name: str) -> set[str]:
    tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
    for node in tree.body:
        if isinstance(node, ast.Assign) and any(
            isinstance(target, ast.Name) and target.id == name
            for target in node.targets
        ):
            value = ast.literal_eval(node.value)
            if isinstance(value, (set, frozenset)):
                return {str(item) for item in value}
    raise ValueError(f"{name} not found in {path}")


def python_engine_set(path: Path) -> set[str]:
    return _python_literal_set(path, "VALID_ENGINES")


def python_task_set(path: Path) -> set[str]:
    return _python_literal_set(path, "VALID_TASKS")


def runners_engine_set(path: Path) -> set[str]:
    data = json.loads(path.read_text(encoding="utf-8"))
    runners = data.get("runners") if isinstance(data, dict) else None
    if not isinstance(runners, list) or not runners:
        raise ValueError(f"runners list missing or empty in {path}")
    engines: set[str] = set()
    for index, row in enumerate(runners):
        if not isinstance(row, dict):
            raise ValueError(f"runners[{index}] is not an object in {path}")
        engine = row.get("engine")
        if not isinstance(engine, str) or not engine:
            raise ValueError(f"runners[{index}].engine missing in {path}")
        engines.add(engine)
    return engines


def _local_recipe_schema_path(root: Path) -> tuple[str | None, Path | None]:
    for rel in RECIPE_SCHEMA_RELS:
        path = root / rel
        if path.is_file():
            return rel, path
    return None, None


def _local_lineup_schema_path(root: Path) -> tuple[str | None, Path | None]:
    for rel in LINEUP_SCHEMA_RELS:
        path = root / rel
        if path.is_file():
            return rel, path
    return None, None


def _sibling_recipe_schema_path(root: Path, local_rel: str) -> Path:
    if local_rel.startswith("crates/"):
        return root.parent / "strixd-recipes" / "schemas" / "recipe.schema.json"
    return (
        root.parent
        / "strixd"
        / "crates"
        / "strixd-core"
        / "schemas"
        / "recipe.schema.json"
    )


def _sibling_lineup_schema_path(root: Path, local_rel: str) -> Path:
    if local_rel.startswith("crates/"):
        return root.parent / "strixd-recipes" / "schemas" / "lineup.schema.json"
    return (
        root.parent
        / "strixd"
        / "crates"
        / "strixd-core"
        / "schemas"
        / "lineup.schema.json"
    )


def _check_owner_sets(
    root: Path,
    *,
    pin: frozenset[str],
    kind: str,
    local_owners: list[tuple[str, Callable[[Path], set[str]], Path]],
    sibling_owners: list[tuple[str, Callable[[Path], set[str]], Path]],
    ci_mode: bool,
    allow_absent_siblings: bool,
    missing_sibling_error: Callable[[Path], str],
) -> list[str]:
    errors: list[str] = []
    values: dict[str, set[str]] = {}
    if not local_owners:
        errors.append(
            f"no local {kind} contract owner found under {root} "
            "(at least one pinned local artifact is required; --ci never vacates)"
        )
    for label, loader, path in local_owners:
        try:
            values[label] = loader(path)
        except (OSError, ValueError, SyntaxError, json.JSONDecodeError) as error:
            errors.append(f"{label}: {error}")
    absent_ok = ci_mode or allow_absent_siblings
    for label, loader, path in sibling_owners:
        if any(_same_path(path, local_path) for _, _, local_path in local_owners):
            continue
        if path.is_file():
            try:
                values[label] = loader(path)
            except (OSError, ValueError, SyntaxError, json.JSONDecodeError) as error:
                errors.append(f"{label}: {error}")
        elif not absent_ok:
            errors.append(missing_sibling_error(path))
    for owner, actual in values.items():
        if actual != pin:
            errors.append(
                f"{owner}: set differs from pinned set "
                f"(only here: {sorted(actual - pin)}, "
                f"only pinned: {sorted(pin - actual)})"
            )
    return errors


def check_engines(
    root: Path, ci_mode: bool, *, allow_absent_siblings: bool = False
) -> list[str]:
    rust_path = root / "crates/strixd-core/src/lib.rs"
    local_rust = (
        [("strixd-core Engine enum (Rust)", _rust_engine_set_file, rust_path)]
        if rust_path.is_file()
        else []
    )
    local_schema: list[tuple[str, Callable[[Path], set[str]], Path]] = []
    local_schema_rel, local_schema_path = _local_recipe_schema_path(root)
    if local_schema_path is not None and local_schema_rel is not None:
        local_schema = [
            (
                f"recipe schema engine enum ({local_schema_rel})",
                schema_engine_set,
                local_schema_path,
            )
        ]
    validator_path = root / "scripts/validate-recipes.py"
    local_validator: list[tuple[str, Callable[[Path], set[str]], Path]] = []
    if validator_path.is_file():
        local_validator = [
            (
                "strixd-recipes VALID_ENGINES (Python)",
                python_engine_set,
                validator_path,
            )
        ]
    runners_path = root / "runners.json"
    local_runners: list[tuple[str, Callable[[Path], set[str]], Path]] = []
    if runners_path.is_file():
        local_runners = [
            ("strixd-runners runners.json engines (JSON)", runners_engine_set, runners_path)
        ]
    sibling_owners: list[tuple[str, Callable[[Path], set[str]], Path]] = [
        (
            "strixd-core Engine enum (Rust)",
            _rust_engine_set_file,
            root.parent / "strixd" / "crates/strixd-core/src/lib.rs",
        ),
        (
            "strixd-recipes recipe.schema.json (JSON)",
            schema_engine_set,
            root.parent / "strixd-recipes" / "schemas" / "recipe.schema.json",
        ),
        (
            "strixd-recipes VALID_ENGINES (Python)",
            python_engine_set,
            root.parent / "strixd-recipes" / "scripts" / "validate-recipes.py",
        ),
        (
            "strixd-runners runners.json engines (JSON)",
            runners_engine_set,
            root.parent / "strixd-runners" / "runners.json",
        ),
    ]

    def missing(path: Path) -> str:
        return f"{path}: sibling engine contract not found (use --ci for pinned local checks)"

    return _check_owner_sets(
        root,
        pin=PINNED_ENGINES,
        kind="Engine",
        local_owners=local_rust + local_schema + local_validator + local_runners,
        sibling_owners=sibling_owners,
        ci_mode=ci_mode,
        allow_absent_siblings=allow_absent_siblings,
        missing_sibling_error=missing,
    )


def check_tasks(
    root: Path, ci_mode: bool, *, allow_absent_siblings: bool = False
) -> list[str]:
    rust_path = root / "crates/strixd-core/src/lib.rs"
    local_rust = (
        [("strixd-core RecipeTask enum (Rust)", _rust_task_set_file, rust_path)]
        if rust_path.is_file()
        else []
    )
    local_schema: list[tuple[str, Callable[[Path], set[str]], Path]] = []
    local_schema_rel, local_schema_path = _local_recipe_schema_path(root)
    if local_schema_path is not None and local_schema_rel is not None:
        local_schema = [
            (
                f"recipe schema RecipeTask enum ({local_schema_rel})",
                schema_task_set,
                local_schema_path,
            )
        ]
    validator_path = root / "scripts/validate-recipes.py"
    local_validator: list[tuple[str, Callable[[Path], set[str]], Path]] = []
    if validator_path.is_file():
        local_validator = [
            (
                "strixd-recipes VALID_TASKS (Python)",
                python_task_set,
                validator_path,
            )
        ]
    sibling_owners: list[tuple[str, Callable[[Path], set[str]], Path]] = [
        (
            "strixd-core RecipeTask enum (Rust)",
            _rust_task_set_file,
            root.parent / "strixd" / "crates/strixd-core/src/lib.rs",
        ),
        (
            "strixd-recipes recipe.schema.json RecipeTask enum (JSON)",
            schema_task_set,
            root.parent / "strixd-recipes" / "schemas" / "recipe.schema.json",
        ),
        (
            "strixd-recipes VALID_TASKS (Python)",
            python_task_set,
            root.parent / "strixd-recipes" / "scripts" / "validate-recipes.py",
        ),
    ]

    def missing(path: Path) -> str:
        return f"{path}: sibling task contract not found (use --ci for pinned local checks)"

    return _check_owner_sets(
        root,
        pin=PINNED_TASKS,
        kind="RecipeTask",
        local_owners=local_rust + local_schema + local_validator,
        sibling_owners=sibling_owners,
        ci_mode=ci_mode,
        allow_absent_siblings=allow_absent_siblings,
        missing_sibling_error=missing,
    )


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


def _check_pinned_schema(
    root: Path,
    *,
    rels: tuple[str, str],
    pin: str,
    ci_mode: bool,
    allow_absent_siblings: bool,
) -> list[str]:
    local_rel, local = _local_recipe_schema_path(root) if rels == RECIPE_SCHEMA_RELS else _local_lineup_schema_path(root)
    if local is None or local_rel is None:
        return [
            f"{rels[0]} or {rels[1]}: missing at {root} "
            "(a locally pinned schema is required; --ci never vacates)"
        ]
    errors: list[str] = []
    digest = sha256_of(local)
    if digest != pin:
        errors.append(
            f"{local_rel}: sha256 {digest} != pinned {pin} "
            f"(regenerate with generate-{local_rel.split('/')[-1].replace('.schema.json', '')}-schema, "
            "mirror to strixd-recipes, update the pin in scripts/check-drift.py)"
        )
    candidate = (
        _sibling_recipe_schema_path(root, local_rel)
        if rels == RECIPE_SCHEMA_RELS
        else _sibling_lineup_schema_path(root, local_rel)
    )
    if candidate.is_file():
        sib_digest = sha256_of(candidate)
        if sib_digest != digest:
            label = "recipe" if rels == RECIPE_SCHEMA_RELS else "lineup"
            errors.append(
                f"{candidate}: sha256 {sib_digest} != {local_rel} sha256 "
                f"{digest} ({label} schema drift between repos)"
            )
    elif not (ci_mode or allow_absent_siblings):
        errors.append(
            f"{candidate}: sibling schema not found "
            "(expected a sibling checkout next to this repo; "
            "use --ci for pinned single-repo verification)"
        )
    return errors


def check_recipe_schema(
    root: Path, ci_mode: bool, *, allow_absent_siblings: bool = False
) -> list[str]:
    return _check_pinned_schema(
        root,
        rels=RECIPE_SCHEMA_RELS,
        pin=PINNED_RECIPE_SCHEMA_SHA256,
        ci_mode=ci_mode,
        allow_absent_siblings=allow_absent_siblings,
    )


def check_lineup_schema(
    root: Path, ci_mode: bool, *, allow_absent_siblings: bool = False
) -> list[str]:
    return _check_pinned_schema(
        root,
        rels=LINEUP_SCHEMA_RELS,
        pin=PINNED_LINEUP_SCHEMA_SHA256,
        ci_mode=ci_mode,
        allow_absent_siblings=allow_absent_siblings,
    )


CHECKS = {
    "glossary": check_glossary,
    "engines": check_engines,
    "tasks": check_tasks,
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
        "--ci",
        action="store_true",
        help="CI mode: pinned local contracts replace absent sibling checkouts",
    )
    parser.add_argument(
        "--allow-absent-siblings",
        action="store_true",
        help="permit absent sibling checkouts outside --ci (never use in CI)",
    )
    parser.add_argument("--glossary", action="store_true")
    parser.add_argument("--engines", action="store_true")
    parser.add_argument("--tasks", action="store_true")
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
        or args.tasks
        or args.adr_refs
        or args.recipe_schema
        or args.lineup_schema
    ):
        selected = [
            "glossary",
            "engines",
            "tasks",
            "adr-refs",
            "recipe-schema",
            "lineup-schema",
        ]
    else:
        if args.glossary:
            selected.append("glossary")
        if args.engines:
            selected.append("engines")
        if args.tasks:
            selected.append("tasks")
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
            errors = CHECKS[name](
                root, args.ci, allow_absent_siblings=args.allow_absent_siblings
            )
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
