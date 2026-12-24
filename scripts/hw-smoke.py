#!/usr/bin/env python3
"""Hardware smoke gate (S-44): install -> doctor -> load -> chat
-> unload against a running strixd, emitting one JSON line that
feeds the S-15 release-gate checker rows.

Usage:
  hw-smoke.py --api http://127.0.0.1:8080 --token-env STRIXD_UI_TOKEN
              [--slot <alias>] [--timeout-secs N] [--report PATH]

Steps (each row separately reported):
  * install_ok: `strixd doctor --json` parses and the binary runs
  * smoke_ok:   a chat completion against the alias returns
                non-empty content (the load path end to end)
  * unload_ok:  DELETE /api/v1/slots/{id} succeeds or 404s clean

Output: one JSON line on stdout (and to --report when given):
  {"schema":"strixd.hw-smoke.v1","install_ok":bool,
   "smoke_ok":bool,"unload_ok":bool,"alias":str,
   "evaluated_at":RFC3339,"rows":[...]}

Rows use the wrapper shape consumed by check-gate-report.py
(names: install, doctor, load-chat, unload) so the report can
be required by name, e.g.::

    python3 scripts/check-gate-report.py report.json \\
        --require install --require doctor --require load-chat --require unload

Exit 0 iff every row passes; 1 otherwise; 2 on usage errors.
Stdlib only. Never prints credential material.

Operator-supplied arguments are validated before use (API URL
scheme/host, binary resolution through PATH or an executable
path, report path must stay a plain file path with a parent
directory); this is a local operator tool, so anything else
about the targets is the operator's explicit intent.
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import shutil
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path


def _request(
    method: str,
    url: str,
    token: str | None,
    payload: dict | None = None,
    timeout: float = 30.0,
):
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(url, data=data, method=method)
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            body = resp.read().decode("utf-8", "replace")
            return resp.status, body
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", "replace")
    except (urllib.error.URLError, OSError) as exc:
        return 0, str(exc)


def _row(name: str, ok: bool, detail: str = "") -> dict:
    row = {"name": name, "status": "pass" if ok else "fail"}
    if detail:
        row["detail"] = detail[:200]
    return row


def validate_api_url(raw: str) -> str:
    """Normalize an operator-supplied API base URL or raise ValueError."""
    parsed = urllib.parse.urlparse(raw)
    if parsed.scheme not in ("http", "https"):
        raise ValueError(f"--api scheme must be http or https: {raw!r}")
    if not parsed.hostname:
        raise ValueError(f"--api must carry a host: {raw!r}")
    if parsed.username or parsed.password:
        raise ValueError("--api must not carry embedded credentials")
    host = parsed.hostname
    if ":" in host:  # IPv6 literal needs brackets in the netloc
        host = f"[{host}]"
    netloc = host
    if parsed.port:
        netloc = f"{host}:{parsed.port}"
    base = urllib.parse.urlunsplit((parsed.scheme, netloc, "", "", "")).rstrip("/")
    return base


def resolve_binary(raw: str) -> str:
    """Resolve the doctor binary: PATH lookup for bare names, or an
    existing executable path. Unresolvable names pass through so the
    doctor row reports the spawn failure instead of crashing."""
    if "/" in raw:
        candidate = Path(raw)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate.resolve())
        return raw
    found = shutil.which(raw)
    return found if found is not None else raw


def run_doctor(binary: str, timeout: float) -> tuple[bool, bool, str]:
    """(binary_ok, doctor_ok, detail): run `strixd doctor --json`."""
    try:
        proc = subprocess.run(
            [binary, "doctor", "--json"],
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return False, False, f"doctor spawn failed: {exc}"
    if proc.returncode not in (0, 1):
        return False, False, f"doctor exit {proc.returncode}"
    try:
        report = json.loads(proc.stdout)
    except (json.JSONDecodeError, TypeError):
        return True, False, "doctor output is not JSON"
    checks = report.get("checks") or []
    critical = [c.get("name") for c in checks if c.get("severity") == "critical"]
    ok = report.get("ok") is True and not critical
    detail = (
        "" if ok else f"doctor not ok (critical: {','.join(str(c) for c in critical)})"
    )
    return True, ok, detail


def run_smoke(
    api: str, token: str | None, alias: str, slot_id: str, timeout: float
) -> tuple[bool, bool, str]:
    """(smoke_ok, unload_ok, detail): chat completion, then unload."""
    payload = {
        "model": alias,
        "stream": False,
        "max_tokens": 8,
        "messages": [{"role": "user", "content": "Reply with exactly: ok"}],
    }
    status, body = _request(
        "POST", f"{api}/v1/chat/completions", token, payload, timeout
    )
    smoke_ok = False
    detail = ""
    if status == 200:
        try:
            value = json.loads(body)
            content = value["choices"][0]["message"]["content"]
            smoke_ok = isinstance(content, str) and bool(content.strip())
            if not smoke_ok:
                detail = "empty completion content"
        except (json.JSONDecodeError, KeyError, IndexError, TypeError):
            detail = "completion body unparsable"
    else:
        detail = f"chat HTTP {status}: {body[:120]}"
    unload_status, _ = _request(
        "DELETE",
        f"{api}/api/v1/slots/{urllib.parse.quote(slot_id, safe='')}",
        token,
        None,
        timeout,
    )
    unload_ok = unload_status in (200, 404)
    return smoke_ok, unload_ok, detail


def resolve_slot_id(api: str, token: str | None, alias: str, timeout: float) -> str:
    """Slot id behind the alias via the slots list (alias fallback)."""
    _, body = _request("GET", f"{api}/api/v1/slots", token, None, timeout)
    try:
        slots = json.loads(body).get("slots") or []
    except (json.JSONDecodeError, AttributeError):
        return alias
    for entry in slots:
        if entry.get("id") == alias or entry.get("recipe_id") == alias:
            return str(entry["id"])
    return alias


def build_report(alias: str, rows: list[dict]) -> dict:
    passed = sum(1 for r in rows if r["status"] == "pass")
    return {
        "schema": "strixd.hw-smoke.v1",
        "install_ok": rows[0]["status"] == "pass",
        "smoke_ok": any(
            r["name"] == "load-chat" and r["status"] == "pass" for r in rows
        ),
        "unload_ok": any(r["name"] == "unload" and r["status"] == "pass" for r in rows),
        "alias": alias,
        "evaluated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "summary": {
            "total": len(rows),
            "pass": passed,
            "fail": len(rows) - passed,
            "skip": 0,
            "deferred": 0,
            "running": 0,
        },
        "rows": rows,
    }


def write_report(path: str, line: str) -> None:
    """Write the report line to an operator-chosen .json path whose
    parent directory already exists."""
    target = Path(path)
    if target.suffix != ".json":
        raise ValueError("--report path must end in .json")
    resolved = target.resolve()
    if not resolved.parent.is_dir():
        raise ValueError("--report parent directory does not exist")
    resolved.write_text(line + "\n", encoding="utf-8")


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--api", default="http://127.0.0.1:8080")
    parser.add_argument(
        "--token-env",
        default=None,
        help="env var holding the bearer token (never printed)",
    )
    parser.add_argument("--slot", default=None)
    parser.add_argument("--binary", default="strixd")
    parser.add_argument("--timeout-secs", type=float, default=120.0)
    parser.add_argument("--report", default=None)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        api = validate_api_url(args.api)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    token = os.environ.get(args.token_env) if args.token_env else None
    alias = args.slot or "smoke"
    binary_ok, doctor_ok, doctor_detail = run_doctor(
        resolve_binary(args.binary), args.timeout_secs
    )
    rows = [
        _row("install", binary_ok, "" if binary_ok else doctor_detail),
        _row("doctor", doctor_ok, doctor_detail),
    ]
    if binary_ok and doctor_ok:
        slot_id = resolve_slot_id(api, token, alias, args.timeout_secs)
        smoke_ok, unload_ok, detail = run_smoke(
            api, token, alias, slot_id, args.timeout_secs
        )
        rows.append(_row("load-chat", smoke_ok, detail))
        rows.append(
            _row("unload", unload_ok, "" if unload_ok else "unload request failed")
        )
    else:
        rows.append(_row("load-chat", False, "skipped: doctor failed"))
        rows.append(_row("unload", False, "skipped: doctor failed"))

    report = build_report(alias, rows)
    line = json.dumps(report)
    print(line)
    if args.report:
        try:
            write_report(args.report, line)
        except (ValueError, OSError) as exc:
            print(f"ERROR: {exc}", file=sys.stderr)
            return 2
    passed = report["summary"]["pass"]
    return 0 if passed == len(rows) else 1


if __name__ == "__main__":
    sys.exit(main())
