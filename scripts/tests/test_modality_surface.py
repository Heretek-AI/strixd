#!/usr/bin/env python3
"""Tests for ``scripts/check-modality-surface.py`` (#273).

Uses synthetic fixture source strings so the seven-modality surface
gate is tested independently of the sibling #252 modality
implementation: complete fixture passes, every missing route/task/
connect field/authz pattern fails with a clear message, and comments or
#[cfg(test)] code never satisfy the gate.
"""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "check-modality-surface.py"

_spec = importlib.util.spec_from_file_location("check_modality_surface", SCRIPT)
assert _spec is not None and _spec.loader is not None
check_modality_surface = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = check_modality_surface
_spec.loader.exec_module(check_modality_surface)

REQUIRED_ROUTES = check_modality_surface.REQUIRED_ROUTES
REQUIRED_TASKS = check_modality_surface.REQUIRED_TASKS
REQUIRED_CONNECT_FIELDS = check_modality_surface.REQUIRED_CONNECT_FIELDS
TASK_ALIASES = dict(REQUIRED_TASKS)


def gateway_source(
    routes: list[str] | None = None,
    *,
    method: str = "post",
    multiline: bool = False,
    extra: str = "",
) -> str:
    selected = list(REQUIRED_ROUTES) if routes is None else list(routes)
    lines = [
        "pub fn build_router_with_state() -> Router {",
        "    let v1 = Router::new()",
        '        .route("/v1/models", get(list_models))',
        '        .route("/v2/rerank", post(proxy_rerank_v2))',
    ]
    for route in selected:
        if multiline:
            lines.append(f'        .route(\n            "{route}",\n            {method}(handler),\n        )')
        else:
            lines.append(f'        .route("{route}", {method}(handler))')
    lines.extend(
        [
            "        .with_state(state);",
            "    v1",
            "}",
        ]
    )
    lines.append(extra)
    lines.append("#[cfg(test)]")
    lines.append("mod tests {")
    lines.append('    fn t() { let _ = Router::new().route("/v1/decision-test", post(h)); }')
    lines.append("}")
    return "\n".join(lines) + "\n"


def core_source(
    variants: dict[str, str] | None = None,
    *,
    extra: str = "",
) -> str:
    if variants is None:
        variants = {
            "Llm": "llm",
            "Embedding": "embedding",
            "Rerank": "rerank",
            "Tts": "tts",
            "Asr": "asr",
            "Image": "image",
            "Decision": "decision",
        }
    enum_lines = ["pub enum RecipeTask {"]
    for variant in variants:
        enum_lines.append(f"    {variant},")
    enum_lines.append("}")
    arm_lines = ["    pub const fn as_str(self) -> &'static str {", "        match self {"]
    for variant, task in variants.items():
        arm_lines.append(f'            Self::{variant} => "{task}",')
    arm_lines.append("        }")
    arm_lines.append("    }")
    return (
        "\n".join(enum_lines)
        + "\nimpl RecipeTask {\n"
        + "\n".join(arm_lines)
        + "\n}\n"
        + extra
        + '#[cfg(test)]\nmod tests { fn t() { let _ = RecipeTask::Llm; } }\n'
    )


def connect_source(
    fields: list[tuple[str, str]] | None = None,
    *,
    initialized: list[str] | None = None,
    extra: str = "",
) -> str:
    selected = list(REQUIRED_CONNECT_FIELDS) if fields is None else list(fields)
    init_names = (
        {name for name, _ in selected}
        if initialized is None
        else set(initialized)
    )
    struct_lines = ["pub struct ConnectEndpoints {"]
    for name, _path in selected:
        struct_lines.append(f"    pub {name}: String,")
    struct_lines.append("}")
    new_lines = ["impl ConnectEndpoints {", "    pub fn new() -> Self {", "        Self {"]
    for name, path in selected:
        if name in init_names:
            new_lines.append(f'            {name}: "{path}".to_string(),')
    new_lines.extend(["        }", "    }", "}"])
    return "\n".join(struct_lines + new_lines) + "\n" + extra + (
        "#[cfg(test)]\nmod tests { fn t() { let _ = ConnectEndpoints::new(); } }\n"
    )


def authz_source(routes: list[str] | None = None, *, extra: str = "") -> str:
    selected = list(REQUIRED_ROUTES) if routes is None else list(routes)
    pattern_lines = "\n".join(f'            "{route}",' for route in selected)
    return (
        "static ROUTE_RUNS: &[RouteRun] = &[\n"
        "    RouteRun {\n"
        "        method: MethodTag::Post,\n"
        "        class: RouteClass::Inference,\n"
        "        patterns: &[\n"
        f"{pattern_lines}\n"
        "        ],\n"
        "    },\n"
        "];\n"
        + extra
        + '#[cfg(test)]\nmod tests { const R: &str = "/v1/test-only"; }\n'
    )


def write_fixture(
    root: Path,
    *,
    gateway: str | None = None,
    core: str | None = None,
    connect: str | None = None,
    authz: str | None = None,
) -> Path:
    files = {
        check_modality_surface.GATEWAY_LIB: gateway_source() if gateway is None else gateway,
        check_modality_surface.CORE_LIB: core_source() if core is None else core,
        check_modality_surface.CONNECT_RS: connect_source() if connect is None else connect,
        check_modality_surface.AUTHZ_RS: authz_source() if authz is None else authz,
    }
    for rel, content in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    return root


class ParserTests(unittest.TestCase):
    def test_multiline_route_registration_is_parsed(self):
        routes = check_modality_surface.extract_gateway_routes(
            gateway_source(multiline=True)
        )
        self.assertIn("/v1/audio/speech", routes)
        self.assertIn("post", routes["/v1/audio/speech"])
        self.assertIn("/v2/rerank", routes)

    def test_comments_and_cfg_test_routes_do_not_count(self):
        source = gateway_source(
            routes=[r for r in REQUIRED_ROUTES if r != "/v1/audio/speech"],
            extra=(
                '// .route("/v1/audio/speech", post(handler))\n'
                '/* .route("/v1/audio/speech", post(handler)) */\n'
                '/// .route("/v1/audio/speech", post(handler))\n'
            ),
        )
        routes = check_modality_surface.extract_gateway_routes(source)
        self.assertNotIn("/v1/audio/speech", routes)
        self.assertNotIn("/v1/decision-test", routes)

    def test_commented_task_arm_does_not_count(self):
        variants = {"Llm": "llm", "Embedding": "embedding", "Rerank": "rerank"}
        source = core_source(variants)
        source = source.replace(
            "    }\n}\n",
            '            // Self::Tts => "tts",\n    }\n}\n',
            1,
        )
        _variants, tasks = check_modality_surface.extract_recipe_tasks(source)
        self.assertEqual(tasks, {"llm", "embedding", "rerank"})

    def test_commented_connect_field_does_not_count(self):
        source = connect_source(
            fields=[(n, p) for n, p in REQUIRED_CONNECT_FIELDS if n != "classify"]
        )
        source = source.replace(
            "pub struct ConnectEndpoints {",
            'pub struct ConnectEndpoints {\n    // pub classify: String,',
        )
        fields, initialized = check_modality_surface.extract_connect_endpoints(source)
        self.assertNotIn("classify", fields)
        self.assertNotIn("classify", initialized)


class CheckSurfaceTests(unittest.TestCase):
    def _tmp_root(self) -> Path:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        return Path(tmp.name)

    def _check(self, **kwargs) -> dict:
        return check_modality_surface.check_surface(write_fixture(self._tmp_root(), **kwargs))

    def test_complete_fixture_passes(self):
        result = self._check()
        self.assertTrue(result["ok"], result["errors"])
        self.assertEqual(result["errors"], [])

    def test_task_aliases_image_generation_and_decide_pass(self):
        variants = {
            "Llm": "llm",
            "Embedding": "embedding",
            "Rerank": "rerank",
            "Tts": "tts",
            "Asr": "asr",
            "ImageGeneration": "image_generation",
            "Decide": "decide",
        }
        result = self._check(core=core_source(variants))
        self.assertTrue(result["ok"], result["errors"])

    def test_each_missing_route_fails_with_clear_message(self):
        for route in REQUIRED_ROUTES:
            with self.subTest(route=route):
                remaining = [r for r in REQUIRED_ROUTES if r != route]
                result = self._check(gateway=gateway_source(remaining))
                self.assertFalse(result["ok"])
                self.assertIn(
                    f"missing gateway route (POST): {route}", result["errors"]
                )

    def test_route_only_in_comments_fails(self):
        route = "/v1/audio/speech"
        remaining = [r for r in REQUIRED_ROUTES if r != route]
        source = gateway_source(
            remaining,
            extra=f'// .route("{route}", post(handler))\n',
        )
        result = self._check(gateway=source)
        self.assertIn(f"missing gateway route (POST): {route}", result["errors"])

    def test_route_requires_post_method(self):
        remaining = [r for r in REQUIRED_ROUTES if r != "/v1/systemone"]
        result = self._check(gateway=gateway_source(remaining, method="get"))
        self.assertFalse(result["ok"])
        self.assertTrue(
            any(
                "/v1/chat/completions" in error and "without POST" in error
                for error in result["errors"]
            ),
            result["errors"],
        )

    def test_each_missing_task_fails(self):
        for canonical, aliases in REQUIRED_TASKS:
            with self.subTest(task=canonical):
                variants = {
                    "Llm": "llm",
                    "Embedding": "embedding",
                    "Rerank": "rerank",
                    "Tts": "tts",
                    "Asr": "asr",
                    "Image": "image",
                    "Decision": "decision",
                }
                variants = {
                    variant: task
                    for variant, task in variants.items()
                    if task not in aliases
                }
                result = self._check(core=core_source(variants))
                self.assertFalse(result["ok"])
                self.assertTrue(
                    any(
                        f"missing RecipeTask as_str task: {canonical}" in error
                        for error in result["errors"]
                    ),
                    result["errors"],
                )

    def test_each_missing_connect_field_fails(self):
        for field, path in REQUIRED_CONNECT_FIELDS:
            with self.subTest(field=field):
                remaining = [
                    (name, endpoint)
                    for name, endpoint in REQUIRED_CONNECT_FIELDS
                    if name != field
                ]
                result = self._check(connect=connect_source(remaining))
                self.assertFalse(result["ok"])
                self.assertTrue(
                    any(
                        f"missing /api/v1/connect endpoint field: {field}" in error
                        for error in result["errors"]
                    ),
                    result["errors"],
                )

    def test_connect_field_not_initialized_fails(self):
        names = [name for name, _path in REQUIRED_CONNECT_FIELDS]
        result = self._check(
            connect=connect_source(
                initialized=[name for name in names if name != "audio_speech"],
            )
        )
        self.assertFalse(result["ok"])
        self.assertTrue(
            any(
                "/api/v1/connect field audio_speech is not initialized" in error
                for error in result["errors"]
            ),
            result["errors"],
        )

    def test_connect_field_wrong_path_fails(self):
        wrong = [
            (name, "/v1/audio/speech" if name == "audio_translations" else path)
            for name, path in REQUIRED_CONNECT_FIELDS
        ]
        result = self._check(connect=connect_source(wrong))
        self.assertFalse(result["ok"])
        self.assertTrue(
            any(
                "field audio_translations maps to '/v1/audio/speech'" in error
                for error in result["errors"]
            ),
            result["errors"],
        )

    def test_commented_connect_field_fails(self):
        field = "images_edits"
        remaining = [
            (name, path) for name, path in REQUIRED_CONNECT_FIELDS if name != field
        ]
        source = connect_source(remaining).replace(
            "pub struct ConnectEndpoints {",
            f"pub struct ConnectEndpoints {{\n    // pub {field}: String,",
        )
        result = self._check(connect=source)
        self.assertTrue(
            any(
                error.startswith(
                    f"missing /api/v1/connect endpoint field: {field}"
                )
                for error in result["errors"]
            ),
            result["errors"],
        )

    def test_each_missing_authz_pattern_fails(self):
        for route in REQUIRED_ROUTES:
            with self.subTest(route=route):
                remaining = [r for r in REQUIRED_ROUTES if r != route]
                result = self._check(authz=authz_source(remaining))
                self.assertFalse(result["ok"])
                self.assertIn(
                    f"missing authz route classification pattern: {route}",
                    result["errors"],
                )

    def test_commented_authz_pattern_fails(self):
        route = "/v1/classify"
        remaining = [r for r in REQUIRED_ROUTES if r != route]
        source = authz_source(remaining, extra=f'// "{route}",\n')
        result = self._check(authz=source)
        self.assertIn(
            f"missing authz route classification pattern: {route}",
            result["errors"],
        )

    def test_missing_files_are_reported_fail_closed(self):
        result = check_modality_surface.check_surface(self._tmp_root())
        self.assertFalse(result["ok"])
        for rel in (
            check_modality_surface.GATEWAY_LIB,
            check_modality_surface.CORE_LIB,
            check_modality_surface.CONNECT_RS,
            check_modality_surface.AUTHZ_RS,
        ):
            self.assertIn(f"missing file: {rel}", result["errors"])


class CliTests(unittest.TestCase):
    def _run(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_complete_fixture_exit_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = write_fixture(Path(tmp))
            result = self._run("--root", str(root))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("modality surface OK", result.stdout)
            alias = self._run("--check-source", str(root))
            self.assertEqual(alias.returncode, 0, alias.stdout + alias.stderr)

    def test_incomplete_fixture_exit_one_and_lists_all_missing(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = write_fixture(Path(tmp), gateway=gateway_source([]))
            result = self._run("--root", str(root))
            self.assertEqual(result.returncode, 1)
            for route in REQUIRED_ROUTES:
                self.assertIn(f"missing gateway route (POST): {route}", result.stdout)

    def test_json_output_reports_errors(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = write_fixture(Path(tmp), authz=authz_source([]))
            result = self._run("--root", str(root), "--json")
            self.assertEqual(result.returncode, 1)
            payload = json.loads(result.stdout)
            self.assertFalse(payload["ok"])
            self.assertTrue(payload["errors"])
            self.assertTrue(
                any("missing authz route classification pattern" in e for e in payload["errors"])
            )

    def test_missing_root_exit_one(self):
        with tempfile.TemporaryDirectory() as tmp:
            result = self._run("--root", tmp)
            self.assertEqual(result.returncode, 1)
            self.assertIn("missing file:", result.stdout)


if __name__ == "__main__":
    unittest.main()
