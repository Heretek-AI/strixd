#!/usr/bin/env python3
"""Unit tests for ``scripts/check-drift.py`` (S-24, issue #49).

Runnable with ``python3 -m unittest discover -s scripts/tests``
from the repository root. Covers the pinned-hash and
pinned-set guards against the real repo, plus temp-fixture
divergences for each check.
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "check-drift.py"

_spec = importlib.util.spec_from_file_location("check_drift", SCRIPT)
assert _spec is not None and _spec.loader is not None
check_drift = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = check_drift
_spec.loader.exec_module(check_drift)


def make_root(tmp: str) -> Path:
    root = Path(tmp)
    (root / "docs" / "adr").mkdir(parents=True)
    (root / "crates" / "strixd-core").mkdir(parents=True)
    return root


class GlossaryTests(unittest.TestCase):
    def test_pinned_hash_matches_real_glossary(self) -> None:
        errors = check_drift.check_glossary(REPO_ROOT, ci_mode=True)
        self.assertEqual(errors, [])

    def test_diverged_glossary_fails_naming_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = make_root(tmp)
            (root / "GLOSSARY.md").write_text("# strixd\n\nextra line\n")
            errors = check_drift.check_glossary(root, ci_mode=True)
            self.assertTrue(
                any("GLOSSARY.md" in error for error in errors), errors
            )

    def test_pinned_constant_is_real_sha256_of_glossary(self) -> None:
        digest = hashlib.sha256(
            (REPO_ROOT / "GLOSSARY.md").read_bytes()
        ).hexdigest()
        self.assertEqual(digest, check_drift.PINNED_GLOSSARY_SHA256)


class EngineTests(unittest.TestCase):
    def test_rust_enum_matches_pinned_set(self) -> None:
        self.assertEqual(
            check_drift.rust_engine_set(REPO_ROOT),
            set(check_drift.PINNED_ENGINES),
        )

    def test_diverged_rust_enum_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = make_root(tmp)
            (root / "crates/strixd-core/src").mkdir(parents=True)
            (root / "crates/strixd-core/src/lib.rs").write_text(
                "pub enum Engine {\n"
                "    Libosmos,\n"
                "    Gufo,\n"
                "}\n"
                "impl Engine { pub const fn as_str(self) -> &'static str {\n"
                '    match self { Self::Libosmos => "libosmos", '
                'Self::Gufo => "gufo" } } }\n'
            )
            errors = check_drift.check_engines(root, ci_mode=True)
            self.assertTrue(
                any(
                    "strixd-core Engine enum (Rust)" in e and "differs" in e
                    for e in errors
                ),
                errors,
            )

    def test_python_engine_set_parser(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "validate.py"
            path.write_text('VALID_ENGINES = {"libosmos", "gufo"}\n')
            self.assertEqual(
                check_drift.python_engine_set(path), {"libosmos", "gufo"}
            )


class AdrRefTests(unittest.TestCase):
    def _fixture_repo(self, root: Path, body: str) -> None:
        (root / "docs" / "adr" / "0001-first.md").write_text(
            "# First\n\nStatus: Accepted\n\nBody.\n"
        )
        (root / "docs" / "adr" / "README.md").write_text(
            "# Index\n\n| ADR-0001 | First | Accepted |\n"
        )
        (root / "notes.md").write_text(body)

    def test_resolving_citation_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = make_root(tmp)
            self._fixture_repo(root, "See ADR-0001 for context.\n")
            subprocess.run(
                ["git", "init", "-q"], cwd=root, check=True, capture_output=True
            )
            subprocess.run(
                ["git", "add", "-A"], cwd=root, check=True, capture_output=True
            )
            self.assertEqual(check_drift.check_adr_refs(root), [])

    def test_orphan_citation_fails_naming_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = make_root(tmp)
            self._fixture_repo(root, "See ADR-9999 for context.\n")
            subprocess.run(
                ["git", "init", "-q"], cwd=root, check=True, capture_output=True
            )
            subprocess.run(
                ["git", "add", "-A"], cwd=root, check=True, capture_output=True
            )
            errors = check_drift.check_adr_refs(root)
            self.assertTrue(
                any("notes.md" in e and "ADR-9999" in e for e in errors), errors
            )

    def test_allowlisted_external_ref_is_path_scoped(self) -> None:
        # The seeded Hal0 ADR-0029 allowlist entry covers
        # docs/NOTES.md only; the same number elsewhere fails.
        adr_id, path = next(iter(check_drift.EXTERNAL_ADR_REFS))
        self.assertEqual((adr_id, path), ("ADR-0029", "docs/NOTES.md"))
        with tempfile.TemporaryDirectory() as tmp:
            root = make_root(tmp)
            self._fixture_repo(root, f"Cites {adr_id} here.\n")
            subprocess.run(
                ["git", "init", "-q"], cwd=root, check=True, capture_output=True
            )
            subprocess.run(
                ["git", "add", "-A"], cwd=root, check=True, capture_output=True
            )
            errors = check_drift.check_adr_refs(root)
            self.assertTrue(any("ADR-0029" in e for e in errors), errors)

    def test_missing_index_entry_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = make_root(tmp)
            (root / "docs" / "adr" / "0001-first.md").write_text("# First\n")
            (root / "docs" / "adr" / "README.md").write_text("# Index\n")
            errors = check_drift.check_adr_refs(root)
            self.assertTrue(any("not listed" in e for e in errors), errors)

    def test_real_repo_passes_all_checks(self) -> None:
        self.assertEqual(check_drift.check_glossary(REPO_ROOT, ci_mode=True), [])
        self.assertEqual(check_drift.check_engines(REPO_ROOT, ci_mode=True), [])
        self.assertEqual(check_drift.check_tasks(REPO_ROOT, ci_mode=True), [])
        self.assertEqual(check_drift.check_adr_refs(REPO_ROOT), [])
        self.assertEqual(
            check_drift.main(["--root", str(REPO_ROOT), "--all", "--ci"]), 0
        )


class PinnedContractLayoutTests(unittest.TestCase):
    """Issue #275: --ci must validate local pinned contracts in every
    repo layout (strixd or strixd-recipes) without requiring sibling
    checkouts, and fail closed on drift."""

    def _recipes_root(self, tmp: str) -> Path:
        root = Path(tmp) / "strixd-recipes"
        (root / "schemas").mkdir(parents=True)
        (root / "scripts").mkdir(parents=True)
        shutil.copyfile(
            REPO_ROOT / "crates/strixd-core/schemas/recipe.schema.json",
            root / "schemas/recipe.schema.json",
        )
        shutil.copyfile(
            REPO_ROOT / "crates/strixd-core/schemas/lineup.schema.json",
            root / "schemas/lineup.schema.json",
        )
        shutil.copyfile(REPO_ROOT / "GLOSSARY.md", root / "GLOSSARY.md")
        (root / "scripts/validate-recipes.py").write_text(
            'VALID_ENGINES = {\n'
            '    "crucible-strix-halo", "gufo", "libosmos",\n'
            '    "llama-cpp", "project-maya",\n'
            '}\n'
            'VALID_TASKS = {\n'
            '    "llm", "embedding", "rerank", "tts", "asr",\n'
            '    "decision", "image",\n'
            '}\n',
            encoding="utf-8",
        )
        return root

    def test_ci_passes_local_pins_in_recipes_layout_without_siblings(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = self._recipes_root(tmp)
            self.assertEqual(
                check_drift.main(
                    [
                        "--root",
                        str(root),
                        "--glossary",
                        "--engines",
                        "--tasks",
                        "--recipe-schema",
                        "--lineup-schema",
                        "--ci",
                    ]
                ),
                0,
            )

    def test_ci_fails_on_drifted_recipes_schema_and_glossary_without_siblings(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = self._recipes_root(tmp)
            with (root / "schemas/recipe.schema.json").open("a", encoding="utf-8") as handle:
                handle.write("\n")
            with (root / "GLOSSARY.md").open("a", encoding="utf-8") as handle:
                handle.write("<!-- drifted -->\n")
            for flag, needle in (
                ("--recipe-schema", "recipe.schema.json"),
                ("--glossary", "GLOSSARY.md"),
            ):
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--root",
                        str(root),
                        flag,
                        "--ci",
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("FAIL", result.stdout)
                self.assertIn(needle, result.stdout)

    def test_ci_fails_when_a_selected_contract_has_no_local_owner(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "empty-repo"
            root.mkdir()
            for flag in (
                "--glossary",
                "--engines",
                "--tasks",
                "--recipe-schema",
                "--lineup-schema",
            ):
                self.assertEqual(
                    check_drift.main(["--root", str(root), flag, "--ci"]),
                    1,
                    flag,
                )

    def test_recipes_engines_check_detects_validator_and_schema_drift(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = self._recipes_root(tmp)
            validator = root / "scripts/validate-recipes.py"
            validator.write_text(
                validator.read_text(encoding="utf-8").replace(
                    '"gufo", ', ""
                ),
                encoding="utf-8",
            )
            errors = check_drift.check_engines(root, ci_mode=True)
            self.assertTrue(
                any("strixd-recipes VALID_ENGINES" in error for error in errors),
                errors,
            )

    def test_recipes_tasks_check_detects_validator_drift(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = self._recipes_root(tmp)
            validator = root / "scripts/validate-recipes.py"
            validator.write_text(
                validator.read_text(encoding="utf-8").replace(', "image"', ""),
                encoding="utf-8",
            )
            errors = check_drift.check_tasks(root, ci_mode=True)
            self.assertTrue(
                any("VALID_TASKS" in error for error in errors), errors
            )

    def test_runners_layout_checks_local_engine_set_and_glossary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "strixd-runners"
            root.mkdir()
            shutil.copyfile(REPO_ROOT / "GLOSSARY.md", root / "GLOSSARY.md")
            (root / "runners.json").write_text(
                json.dumps(
                    {
                        "runners": [
                            {"engine": "gufo"},
                            {"engine": "libosmos"},
                            {"engine": "project-maya"},
                            {"engine": "crucible-strix-halo"},
                            {"engine": "llama-cpp"},
                        ]
                    }
                ),
                encoding="utf-8",
            )
            self.assertEqual(check_drift.check_glossary(root, ci_mode=True), [])
            self.assertEqual(check_drift.check_engines(root, ci_mode=True), [])
            (root / "runners.json").write_text(
                json.dumps({"runners": [{"engine": "rogue-engine"}]}),
                encoding="utf-8",
            )
            errors = check_drift.check_engines(root, ci_mode=True)
            self.assertTrue(
                any("runners.json" in error for error in errors), errors
            )


if __name__ == "__main__":
    unittest.main()
