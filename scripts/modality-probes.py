#!/usr/bin/env python3
"""Live modality surface probes for a running strixd gateway (#273).

Posts a minimal ``{}`` JSON body to every required modality route and
checks that the route is registered (HTTP status other than 404/405,
which includes validation 4xx and no-slot 503 answers from a live
gateway). Also checks ``GET /api/v1/connect`` exposes the seven
modality endpoint fields mapped to their canonical paths.

This proves the live gateway surface is wired; it is not a model
quality/accuracy test. For loaded-model verification use
``scripts/hw-smoke.py``, ``scripts/verify-conformance.py``,
``scripts/verify-openai-wire.py``, and ``scripts/verify-live.py``.

Output: a ``strixd.release-gate-report.v1`` JSON wrapper (``--out``)
with one row per modality (``modality-<name>``) plus
``connect-modalities``. Exit 0 iff every row passes; 1 otherwise; 2 on
usage errors. Stdlib only; standalone strixd code (not MBufo-derived).

Usage:
    python3 scripts/modality-probes.py --url http://127.0.0.1:18100 \
        --out /tmp/modality-probes.json [--token-env STRIXD_API_KEY]
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROUTES_BY_MODALITY: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("llm", ("/v1/chat/completions", "/v1/responses")),
    ("embedding", ("/v1/embeddings",)),
    ("rerank", ("/v1/rerank",)),
    ("tts", ("/v1/audio/speech",)),
    ("asr", ("/v1/audio/transcriptions", "/v1/audio/translations")),
    ("image", ("/v1/images/generations", "/v1/images/edits")),
    ("decision", ("/v1/systemone", "/v1/classify")),
)

# Keep in sync with REQUIRED_CONNECT_FIELDS in check-modality-surface.py.
CONNECT_FIELDS: tuple[tuple[str, str], ...] = (
    ("audio_speech", "/v1/audio/speech"),
    ("audio_transcriptions", "/v1/audio/transcriptions"),
    ("audio_translations", "/v1/audio/translations"),
    ("images_generations", "/v1/images/generations"),
    ("images_edits", "/v1/images/edits"),
    ("systemone", "/v1/systemone"),
    ("classify", "/v1/classify"),
)

REPORT_SCHEMA = "strixd.release-gate-report.v1"


def _validate_url(raw: str) -> str:
    parsed = urllib.parse.urlparse(raw)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        raise ValueError(f"--url must be an http(s) URL with a host: {raw!r}")
    if parsed.username or parsed.password:
        raise ValueError("--url must not embed credentials")
    return raw.rstrip("/")


def _request(
    method: str,
    url: str,
    token: str | None,
    body: bytes | None,
    timeout: float,
) -> tuple[int | None, str]:
    headers = {"Accept": "application/json"}
    if body is not None:
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(url, data=body, headers=headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return int(response.status), response.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        try:
            detail = exc.read(200).decode("utf-8", "replace")
        except OSError:
            detail = ""
        finally:
            exc.close()
        return int(exc.code), detail
    except (urllib.error.URLError, OSError, TimeoutError) as exc:
        return None, str(exc)


def probe_modalities(
    base_url: str,
    *,
    token: str | None = None,
    timeout: float = 30.0,
) -> dict[str, object]:
    """Probe all seven modality route groups and connect endpoint fields."""
    rows: list[dict[str, str]] = []
    for modality, routes in ROUTES_BY_MODALITY:
        outcomes: list[str] = []
        failures: list[str] = []
        for route in routes:
            status, detail = _request(
                "POST",
                f"{base_url}{route}",
                token,
                b"{}",
                timeout,
            )
            detail_lower = detail.lower()
            unregistered = status is None or status == 405 or (
                status == 404 and "model_not_found" not in detail_lower
            )
            if status is None:
                failures.append(f"{route}: connection error ({detail[:120]})")
                outcomes.append(f"{route}=error")
            elif unregistered:
                failures.append(f"{route}: HTTP {status} (route not registered)")
                outcomes.append(f"{route}={status}")
            else:
                outcomes.append(f"{route}={status}")
        rows.append(
            {
                "name": f"modality-{modality}",
                "status": "fail" if failures else "pass",
                "detail": "; ".join(failures) if failures else ", ".join(outcomes),
            }
        )

    connect_failures: list[str] = []
    status, detail = _request("GET", f"{base_url}/api/v1/connect", token, None, timeout)
    endpoints: dict[str, object] = {}
    if status != 200:
        connect_failures.append(
            f"/api/v1/connect: HTTP {status if status is not None else 'error'} "
            f"{detail[:120]}"
        )
    else:
        try:
            payload = json.loads(detail) if detail else {}
        except json.JSONDecodeError as exc:
            payload = {}
            connect_failures.append(f"/api/v1/connect: invalid JSON ({exc})")
        raw_endpoints = payload.get("endpoints") if isinstance(payload, dict) else None
        if isinstance(raw_endpoints, dict):
            endpoints = raw_endpoints
        elif not connect_failures:
            connect_failures.append("/api/v1/connect: response has no endpoints object")
    for field, expected_path in CONNECT_FIELDS:
        value = endpoints.get(field)
        if not isinstance(value, str) or not value:
            connect_failures.append(f"/api/v1/connect endpoints.{field} missing")
        elif value != expected_path:
            connect_failures.append(
                f"/api/v1/connect endpoints.{field}={value!r} (expected {expected_path!r})"
            )
    rows.append(
        {
            "name": "connect-modalities",
            "status": "fail" if connect_failures else "pass",
            "detail": (
                "; ".join(connect_failures)
                if connect_failures
                else ", ".join(f"{name}={path}" for name, path in CONNECT_FIELDS)
            ),
        }
    )

    passed = sum(1 for row in rows if row["status"] == "pass")
    failed = len(rows) - passed
    return {
        "schema": REPORT_SCHEMA,
        "evaluated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "passed": failed == 0,
        "summary": {
            "total": len(rows),
            "pass": passed,
            "fail": failed,
            "skip": 0,
            "deferred": 0,
            "running": 0,
        },
        "rows": rows,
    }


def _atomic_write(path: Path, text: str) -> None:
    resolved = path.expanduser().resolve()
    if resolved.suffix != ".json":
        raise ValueError("--out path must end in .json")
    if not resolved.parent.is_dir():
        raise ValueError(f"--out parent directory does not exist: {resolved.parent}")
    descriptor, temporary = tempfile.mkstemp(
        prefix=".modality-probes-", suffix=".tmp", dir=resolved.parent
    )
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            handle.write(text)
        os.replace(temporary, resolved)
    except BaseException:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
        raise


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Probe live seven-modality routes and /api/v1/connect endpoints."
    )
    parser.add_argument("--url", default="http://127.0.0.1:8080")
    parser.add_argument(
        "--token-env",
        default=None,
        help="Env var holding the bearer token (name only; never printed)",
    )
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument("--out", type=Path, default=None, help="Write JSON report")
    args = parser.parse_args(argv)
    try:
        base_url = _validate_url(args.url)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    token = None
    if args.token_env is not None:
        if not args.token_env or args.token_env not in os.environ:
            print(
                f"ERROR: token environment variable {args.token_env!r} is not set",
                file=sys.stderr,
            )
            return 2
        token = os.environ[args.token_env]
        if not token:
            print("ERROR: token environment variable is empty", file=sys.stderr)
            return 2
    report = probe_modalities(base_url, token=token, timeout=args.timeout)
    text = json.dumps(report, indent=2, sort_keys=True) + "\n"
    for row in report["rows"]:
        print(f"{row['status']:4s} {row['name']:20s} {row['detail']}")
    print(
        f"--- SUMMARY {base_url}: {'PASS' if report['passed'] else 'FAIL'} "
        f"(passed={report['summary']['pass']}/{report['summary']['total']}) ---"
    )
    if args.out is not None:
        try:
            _atomic_write(args.out, text)
        except (OSError, ValueError) as exc:
            print(f"ERROR: cannot write report {args.out}: {exc}", file=sys.stderr)
            return 2
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
