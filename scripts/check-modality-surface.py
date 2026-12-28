#!/usr/bin/env python3
"""Fail-closed seven-modality surface gate for strixd (issue #273).

Verifies that the shipped gateway/core source actually exposes all seven
first-class modalities (LLM, Embedding, Reranking, TTS, ASR, Image
Generation, Decision), not only in comments or docs:

1. Gateway routes registered in ``crates/strixd-gateway/src/lib.rs`` with
   a ``POST`` handler for every required OpenAI-compatible / Decision
   endpoint. Comments, doc examples, and ``#[cfg(test)]`` code do not
   count. ``/v2/rerank`` is allowed as a bonus but not required.
2. The canonical task strings returned by ``RecipeTask::as_str`` in
   ``crates/strixd-core/src/lib.rs`` cover all seven canonical tasks.
   The expected set follows the #252 modality-surface contract
   (``llm``, ``embedding``, ``rerank``, ``tts``, ``asr``, ``image``,
   ``decision``); the central constants below accept the documented
   spellings ``image``/``image_generation`` and
   ``decision``/``decide`` so a coordinator rebase can align once #252
   lands, without weakening the seven-task requirement.
3. ``ConnectEndpoints`` in ``crates/strixd-gateway/src/connect.rs``
   declares and initializes the modality endpoint fields exposed by
   ``GET /api/v1/connect`` (``audio_speech``, ``audio_transcriptions``,
   ``audio_translations``, ``images_generations``, ``images_edits``,
   ``systemone``, ``classify``), mapped to the expected endpoint paths.
4. The gateway authz route-classification table
   (``crates/strixd-gateway/src/authz.rs``) includes each required
   route literal so new modalities cannot bypass the S-08 table
   (comments and test code do not count).

Exit 0 when every surface is present; exit 1 listing every missing
surface (fail-closed). Stdlib only. This script is standalone strixd
code with no third-party adaptation.

Usage:
    python3 scripts/check-modality-surface.py [--root PATH] [--json]
    python3 scripts/check-modality-surface.py --check-source PATH
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

GATEWAY_LIB = "crates/strixd-gateway/src/lib.rs"
CORE_LIB = "crates/strixd-core/src/lib.rs"
CONNECT_RS = "crates/strixd-gateway/src/connect.rs"
AUTHZ_RS = "crates/strixd-gateway/src/authz.rs"

# Required POST routes in the shipped gateway router. `/v2/rerank` is an
# allowed bonus, never required.
REQUIRED_ROUTES = (
    "/v1/chat/completions",
    "/v1/responses",
    "/v1/embeddings",
    "/v1/rerank",
    "/v1/audio/speech",
    "/v1/audio/transcriptions",
    "/v1/audio/translations",
    "/v1/images/generations",
    "/v1/images/edits",
    "/v1/systemone",
    "/v1/classify",
)

# Canonical RecipeTask task strings, with accepted aliases aligned to the
# #252 contract. Keep this table as the single alignment point if #252
# lands with a different canonical spelling.
REQUIRED_TASKS = (
    ("llm", ("llm",)),
    ("embedding", ("embedding",)),
    ("rerank", ("rerank",)),
    ("tts", ("tts",)),
    ("asr", ("asr",)),
    ("image", ("image", "image_generation")),
    ("decision", ("decision", "decide")),
)

# Field name -> expected endpoint path for GET /api/v1/connect.
REQUIRED_CONNECT_FIELDS = (
    ("audio_speech", "/v1/audio/speech"),
    ("audio_transcriptions", "/v1/audio/transcriptions"),
    ("audio_translations", "/v1/audio/translations"),
    ("images_generations", "/v1/images/generations"),
    ("images_edits", "/v1/images/edits"),
    ("systemone", "/v1/systemone"),
    ("classify", "/v1/classify"),
)

HTTP_METHODS = frozenset(
    {"get", "post", "put", "delete", "patch", "head", "options"}
)

_CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
_IDENT_START = re.compile(r"[A-Za-z_]")
_IDENT_CONT = re.compile(r"[A-Za-z0-9_]")


@dataclass(frozen=True)
class Token:
    kind: str  # "ident" | "string" | "punct"
    value: str


def strip_rust_comments(source: str) -> str:
    """Replace Rust comments with spaces, preserving strings and newlines.

    Handles line comments, nested block comments, normal/byte strings,
    raw strings (``r#"..."#``), and char literals so ``//`` or ``/*``
    inside a string does not start a comment.
    """
    out: list[str] = []
    i = 0
    n = len(source)
    while i < n:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            out.append("  ")
            i += 2
            while i < n and source[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if ch == "/" and nxt == "*":
            out.append("  ")
            i += 2
            depth = 1
            while i < n and depth:
                if source.startswith("/*", i):
                    out.append("  ")
                    depth += 1
                    i += 2
                elif source.startswith("*/", i):
                    out.append("  ")
                    depth -= 1
                    i += 2
                else:
                    out.append("\n" if source[i] == "\n" else " ")
                    i += 1
            continue
        # Raw string: r"..." / r#"..."# / br#"..."#
        raw = _raw_string_at(source, i)
        if raw is not None:
            end = raw
            out.append(source[i:end])
            i = end
            continue
        if ch == '"' or (ch == "b" and nxt == '"'):
            start = i
            if ch == "b":
                i += 1
            i += 1  # opening quote
            while i < n:
                if source[i] == "\\":
                    i += 2
                    continue
                if source[i] == '"':
                    i += 1
                    break
                i += 1
            out.append(source[start:i])
            continue
        if ch == "'":
            end = _char_literal_end(source, i)
            if end is not None:
                out.append(source[i:end])
                i = end
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def _raw_string_at(source: str, index: int) -> int | None:
    """Return end offset if a raw string starts at *index*, else None."""
    i = index
    if source.startswith("br", i) or source.startswith("rb", i):
        i += 2
    elif source.startswith("r", i):
        i += 1
    else:
        return None
    hashes = 0
    while i < len(source) and source[i] == "#":
        hashes += 1
        i += 1
    if i >= len(source) or source[i] != '"':
        return None
    i += 1
    terminator = '"' + "#" * hashes
    end = source.find(terminator, i)
    if end == -1:
        return len(source)
    return end + len(terminator)


def _char_literal_end(source: str, index: int) -> int | None:
    """Return end offset of a char literal at *index*, or None for lifetime."""
    n = len(source)
    if index + 1 >= n:
        return None
    if source[index + 1] == "\\":
        i = index + 2
        while i < n and i < index + 12:
            if source[i] == "'":
                return i + 1
            i += 1
        return None
    if index + 2 < n and source[index + 2] == "'":
        return index + 3
    return None


def _decode_rust_string(raw: str) -> str:
    """Decode the common escapes in a normal string literal token."""
    content = raw[1:-1]
    result: list[str] = []
    i = 0
    while i < len(content):
        if content[i] == "\\" and i + 1 < len(content):
            nxt = content[i + 1]
            mapping = {"n": "\n", "t": "\t", "r": "\r", '"': '"', "\\": "\\"}
            if nxt in mapping:
                result.append(mapping[nxt])
                i += 2
                continue
        result.append(content[i])
        i += 1
    return "".join(result)


def tokenize(code: str) -> list[Token]:
    """Tokenize comment-free Rust into ident/string/punct tokens."""
    tokens: list[Token] = []
    i = 0
    n = len(code)
    while i < n:
        ch = code[i]
        if ch.isspace():
            i += 1
            continue
        raw_end = _raw_string_at(code, i)
        if raw_end is not None:
            # Raw string layout: prefix r/br + #* + " + content + "#*
            j = i
            if code.startswith("br", j) or code.startswith("rb", j):
                j += 2
            else:
                j += 1
            hashes = 0
            while j < n and code[j] == "#":
                hashes += 1
                j += 1
            j += 1  # opening quote
            terminator = '"' + "#" * hashes
            end_content = raw_end - len(terminator)
            tokens.append(Token("string", code[j:end_content]))
            i = raw_end
            continue
        if ch == '"' or (ch == "b" and i + 1 < n and code[i + 1] == '"'):
            start = i
            if ch == "b":
                i += 1
            i += 1
            while i < n:
                if code[i] == "\\":
                    i += 2
                    continue
                if code[i] == '"':
                    i += 1
                    break
                i += 1
            tokens.append(Token("string", _decode_rust_string(code[start:i])))
            continue
        if ch == "'":
            end = _char_literal_end(code, i)
            if end is not None:
                i = end
                continue
            tokens.append(Token("punct", ch))
            i += 1
            continue
        if _IDENT_START.match(ch):
            j = i + 1
            while j < n and _IDENT_CONT.match(code[j]):
                j += 1
            tokens.append(Token("ident", code[i:j]))
            i = j
            continue
        tokens.append(Token("punct", ch))
        i += 1
    return tokens


def _production_source(source: str) -> str:
    """Strip comments and truncate at the first #[cfg(test)] block."""
    code = strip_rust_comments(source)
    match = _CFG_TEST_RE.search(code)
    if match is not None:
        code = code[: match.start()]
    return code


def _matching(tokens: list[Token], open_index: int, opener: str, closer: str) -> int | None:
    depth = 0
    for index in range(open_index, len(tokens)):
        value = tokens[index].value
        if tokens[index].kind == "punct" and value == opener:
            depth += 1
        elif tokens[index].kind == "punct" and value == closer:
            depth -= 1
            if depth == 0:
                return index
    return None


def _find_block(tokens: list[Token], keyword: str, name: str) -> list[Token] | None:
    """Return tokens inside ``<keyword> <name> { ... }`` (impl/enum/struct)."""
    for index in range(len(tokens) - 2):
        if (
            tokens[index].kind == "ident"
            and tokens[index].value == keyword
            and tokens[index + 1].kind == "ident"
            and tokens[index + 1].value == name
        ):
            brace = index + 2
            # Allow `impl<T>` style generics only minimally; these
            # declarations are non-generic in strixd.
            while brace < len(tokens) and tokens[brace].value != "{":
                if tokens[brace].value == ";":
                    break
                brace += 1
            if brace < len(tokens) and tokens[brace].value == "{":
                close = _matching(tokens, brace, "{", "}")
                if close is not None:
                    return tokens[brace + 1 : close]
    return None


def extract_gateway_routes(source: str) -> dict[str, set[str]]:
    """Parse real ``.route("path", post(handler))`` registrations."""
    tokens = tokenize(_production_source(source))
    routes: dict[str, set[str]] = {}
    index = 0
    while index < len(tokens):
        if (
            tokens[index].value == "."
            and index + 3 < len(tokens)
            and tokens[index + 1].kind == "ident"
            and tokens[index + 1].value == "route"
            and tokens[index + 2].value == "("
        ):
            path_token = tokens[index + 3]
            if path_token.kind != "string":
                index += 1
                continue
            close = _matching(tokens, index + 2, "(", ")")
            if close is None:
                index += 1
                continue
            methods: set[str] = set()
            depth = 0
            for cursor in range(index + 2, close):
                token = tokens[cursor]
                if token.kind == "punct" and token.value == "(":
                    depth += 1
                elif token.kind == "punct" and token.value == ")":
                    depth -= 1
                elif (
                    depth == 1
                    and token.kind == "ident"
                    and token.value in HTTP_METHODS
                    and cursor + 1 < close
                    and tokens[cursor + 1].value == "("
                ):
                    methods.add(token.value)
            routes.setdefault(path_token.value, set()).update(methods)
            index = close + 1
            continue
        index += 1
    return routes


def extract_recipe_tasks(source: str) -> tuple[set[str], set[str]]:
    """Return (enum variants, as_str task strings) for RecipeTask."""
    tokens = tokenize(_production_source(source))
    variants: set[str] = set()
    enum_block = _find_block(tokens, "enum", "RecipeTask")
    if enum_block is not None:
        index = 0
        while index < len(enum_block):
            token = enum_block[index]
            if token.kind == "punct" and token.value == "#":
                # Skip attribute tokens through matching ']'.
                bracket = index + 1
                while bracket < len(enum_block) and enum_block[bracket].value != "[":
                    bracket += 1
                if bracket < len(enum_block):
                    close = _matching(enum_block, bracket, "[", "]")
                    index = (close + 1) if close is not None else index + 1
                    continue
            if token.kind == "punct" and token.value == ",":
                index += 1
                continue
            if token.kind == "ident":
                variants.add(token.value)
                # Advance to the next top-level comma.
                depth = 0
                cursor = index + 1
                while cursor < len(enum_block):
                    value = enum_block[cursor].value
                    if enum_block[cursor].kind == "punct" and value in "({[":
                        depth += 1
                    elif enum_block[cursor].kind == "punct" and value in ")}]":
                        depth -= 1
                    elif depth == 0 and enum_block[cursor].kind == "punct" and value == ",":
                        break
                    cursor += 1
                index = cursor + 1
                continue
            index += 1

    task_values: set[str] = set()
    impl_block = _find_block(tokens, "impl", "RecipeTask")
    if impl_block is not None:
        for index in range(len(impl_block) - 8):
            if not (
                impl_block[index].kind == "ident"
                and impl_block[index].value == "fn"
                and impl_block[index + 1].kind == "ident"
                and impl_block[index + 1].value == "as_str"
            ):
                continue
            brace = index + 2
            while brace < len(impl_block) and impl_block[brace].value != "{":
                brace += 1
            if brace >= len(impl_block):
                continue
            close = _matching(impl_block, brace, "{", "}")
            if close is None:
                continue
            body = impl_block[brace + 1 : close]
            for cursor in range(len(body) - 6):
                if body[cursor].kind != "ident":
                    continue
                if body[cursor].value not in ("Self", "RecipeTask"):
                    continue
                if body[cursor + 1].value != ":" or body[cursor + 2].value != ":":
                    continue
                if body[cursor + 3].kind != "ident":
                    continue
                if body[cursor + 4].value != "=" or body[cursor + 5].value != ">":
                    continue
                if body[cursor + 6].kind == "string":
                    task_values.add(body[cursor + 6].value)
    return variants, task_values


def extract_connect_endpoints(source: str) -> tuple[set[str], dict[str, str]]:
    """Return (ConnectEndpoints fields, field -> initialized string path)."""
    tokens = tokenize(_production_source(source))
    fields: set[str] = set()
    struct_block = _find_block(tokens, "struct", "ConnectEndpoints")
    if struct_block is not None:
        for segment in _split_top_level(struct_block, ","):
            colon = next(
                (i for i, tok in enumerate(segment) if tok.kind == "punct" and tok.value == ":"),
                None,
            )
            if colon is not None and colon > 0 and segment[colon - 1].kind == "ident":
                fields.add(segment[colon - 1].value)

    initialized: dict[str, str] = {}
    impl_block = _find_block(tokens, "impl", "ConnectEndpoints")
    if impl_block is not None:
        for index in range(len(impl_block) - 2):
            if not (
                impl_block[index].kind == "ident"
                and impl_block[index].value == "fn"
                and impl_block[index + 1].kind == "ident"
                and impl_block[index + 1].value == "new"
            ):
                continue
            brace = index + 2
            while brace < len(impl_block) and impl_block[brace].value != "{":
                brace += 1
            if brace >= len(impl_block):
                continue
            close = _matching(impl_block, brace, "{", "}")
            if close is None:
                continue
            body = impl_block[brace + 1 : close]
            for literal in range(len(body) - 1):
                if not (
                    body[literal].kind == "ident"
                    and body[literal].value == "Self"
                    and body[literal + 1].value == "{"
                ):
                    continue
                literal_close = _matching(body, literal + 1, "{", "}")
                if literal_close is None:
                    continue
                inside = body[literal + 2 : literal_close]
                for segment in _split_top_level(inside, ","):
                    colon = next(
                        (
                            i
                            for i, tok in enumerate(segment)
                            if tok.kind == "punct" and tok.value == ":"
                        ),
                        None,
                    )
                    if colon is None or colon == 0:
                        continue
                    if segment[colon - 1].kind != "ident":
                        continue
                    name = segment[colon - 1].value
                    string_value = next(
                        (
                            tok.value
                            for tok in segment[colon + 1 :]
                            if tok.kind == "string"
                        ),
                        "",
                    )
                    initialized[name] = string_value
    return fields, initialized


def _split_top_level(tokens: list[Token], separator: str) -> list[list[Token]]:
    segments: list[list[Token]] = []
    current: list[Token] = []
    depth = 0
    for token in tokens:
        if token.kind == "punct" and token.value in "({[":
            depth += 1
        elif token.kind == "punct" and token.value in ")}]":
            depth -= 1
        if depth == 0 and token.kind == "punct" and token.value == separator:
            if current:
                segments.append(current)
            current = []
            continue
        current.append(token)
    if current:
        segments.append(current)
    return segments


def extract_string_literals(source: str) -> set[str]:
    """Return all string literal values in production (non-test) code."""
    return {
        token.value
        for token in tokenize(_production_source(source))
        if token.kind == "string"
    }


def check_surface(root: Path) -> dict[str, object]:
    """Check the modality surface under *root*; return a JSON-able result."""
    root = Path(root)
    errors: list[str] = []

    def read(rel: str) -> str | None:
        path = root / rel
        if not path.is_file():
            errors.append(f"missing file: {rel}")
            return None
        try:
            return path.read_text(encoding="utf-8")
        except OSError as exc:
            errors.append(f"cannot read {rel}: {exc}")
            return None

    gateway_source = read(GATEWAY_LIB)
    core_source = read(CORE_LIB)
    connect_source = read(CONNECT_RS)
    authz_source = read(AUTHZ_RS)

    routes: dict[str, set[str]] = {}
    if gateway_source is not None:
        routes = extract_gateway_routes(gateway_source)
        for route in REQUIRED_ROUTES:
            if route not in routes:
                errors.append(f"missing gateway route (POST): {route}")
            elif "post" not in routes[route]:
                methods = ", ".join(sorted(routes[route])) or "none"
                errors.append(
                    f"gateway route {route} is registered without POST "
                    f"(methods: {methods})"
                )

    variants: set[str] = set()
    tasks: set[str] = set()
    if core_source is not None:
        variants, tasks = extract_recipe_tasks(core_source)
        for canonical, aliases in REQUIRED_TASKS:
            if not any(alias in tasks for alias in aliases):
                accepted = "/".join(aliases)
                errors.append(
                    f"missing RecipeTask as_str task: {canonical} "
                    f"(expected one of: {accepted})"
                )

    connect_fields: set[str] = set()
    connect_initialized: dict[str, str] = {}
    if connect_source is not None:
        connect_fields, connect_initialized = extract_connect_endpoints(connect_source)
        for field, expected_path in REQUIRED_CONNECT_FIELDS:
            if field not in connect_fields:
                errors.append(
                    f"missing /api/v1/connect endpoint field: {field} "
                    f"(expected {expected_path})"
                )
                continue
            if field not in connect_initialized:
                errors.append(
                    f"/api/v1/connect field {field} is not initialized in "
                    f"ConnectEndpoints::new()"
                )
                continue
            actual = connect_initialized[field]
            if actual and actual != expected_path:
                errors.append(
                    f"/api/v1/connect field {field} maps to {actual!r}, "
                    f"expected {expected_path!r}"
                )

    if authz_source is not None:
        authz_literals = extract_string_literals(authz_source)
        for route in REQUIRED_ROUTES:
            if route not in authz_literals:
                errors.append(f"missing authz route classification pattern: {route}")

    return {
        "ok": not errors,
        "root": str(root),
        "errors": errors,
        "missing": errors,
        "observed": {
            "routes": sorted(routes),
            "recipe_task_variants": sorted(variants),
            "recipe_tasks": sorted(tasks),
            "connect_fields": sorted(connect_fields),
        },
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Fail-closed seven-modality surface gate: verify gateway routes, "
            "RecipeTask tasks, /api/v1/connect endpoint fields, and authz "
            "route classification."
        )
    )
    parser.add_argument(
        "--root",
        "--check-source",
        dest="root",
        default=".",
        help="Repository root to inspect (default: current directory)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit the result as JSON on stdout",
    )
    args = parser.parse_args(argv)
    result = check_surface(Path(args.root).resolve())
    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    elif result["ok"]:
        print(
            "modality surface OK: 7/7 modalities present "
            f"({len(REQUIRED_ROUTES)} POST routes, {len(REQUIRED_TASKS)} RecipeTask "
            f"tasks, {len(REQUIRED_CONNECT_FIELDS)} connect endpoint fields, authz)"
        )
    else:
        print(f"modality surface INCOMPLETE: {len(result['errors'])} missing surface(s)")
        for error in result["errors"]:
            print(f"  - {error}")
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
