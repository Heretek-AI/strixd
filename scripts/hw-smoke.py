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
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import subprocess
import sys
import urllib.error
import urllib.request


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
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        return 0, str(exc)


def _row(name: str, ok: bool, detail: str = "") -> dict:
    row = {"name": name, "status": "pass" if ok else "fail"}
    if detail:
        row["detail"] = detail[:200]
    return row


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
        "DELETE", f"{api}/api/v1/slots/{slot_id}", token, None, timeout
    )
    unload_ok = unload_status in (200, 404)
    return smoke_ok, unload_ok, detail


def main(argv: list[str] | None = None) -> int:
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
    args = parser.parse_args(argv)

    token = os.environ.get(args.token_env) if args.token_env else None
    alias = args.slot or "smoke"
    binary_ok, doctor_ok, doctor_detail = run_doctor(args.binary, args.timeout_secs)
    rows = [
        _row("install", binary_ok, "" if binary_ok else doctor_detail),
        _row("doctor", doctor_ok, doctor_detail),
    ]
    if binary_ok and doctor_ok:
        # Resolve the slot id behind the alias via the slots list.
        _, body = _request(
            "GET", f"{args.api}/api/v1/slots", token, None, args.timeout_secs
        )
        slot_id = alias
        try:
            slots = json.loads(body).get("slots") or []
            for entry in slots:
                if entry.get("id") == alias or entry.get("recipe_id") == alias:
                    slot_id = str(entry["id"])
                    break
        except (json.JSONDecodeError, AttributeError):
            pass
        smoke_ok, unload_ok, detail = run_smoke(
            args.api, token, alias, slot_id, args.timeout_secs
        )
        rows.append(_row("load-chat", smoke_ok, detail))
        rows.append(
            _row("unload", unload_ok, "" if unload_ok else "unload request failed")
        )
    else:
        rows.append(_row("load-chat", False, "skipped: doctor failed"))
        rows.append(_row("unload", False, "skipped: doctor failed"))

    passed = sum(1 for r in rows if r["status"] == "pass")
    report = {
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
    line = json.dumps(report)
    print(line)
    if args.report:
        with open(args.report, "w", encoding="utf-8") as fh:
            fh.write(line + "\n")
    return 0 if passed == len(rows) else 1


if __name__ == "__main__":
    sys.exit(main())
