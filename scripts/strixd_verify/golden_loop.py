# Adapted from MBufo (dardeaw/MBufo, MIT License, Copyright (c) 2026 gufo
# contributors) at commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b:
# tools/mbufo/verify/loop.py. Changes for strixd: targets are Models/Routes
# discovered from /v1/models or listed in a manifest (no GGUF asset
# auto-discovery), isolated servers are explicitly supplied via a per-target
# argv `serve_cmd` template with `{port}` (no implicit production spawn), and
# forbidden production ports are guard-railed (8080 plus MBufo legacy
# 8741/8742). See THIRD_PARTY_NOTICES.md.

"""Golden-loop driver for strixd live verification."""

from __future__ import annotations

import argparse
import json
import os
import re
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from .cli_common import resolve_token
from .client import LiveClient, ServerError
from .live_gate import ALL_SUITES, GateReport, run_live_gate
from .report import atomic_write_json, build_wrapper
from .safe_paths import ensure_directory, resolve_existing_path

GOLDEN_LOOP_SCHEMA = "strixd.golden-loop.v1"
FORBIDDEN_PORTS = {8080, 8741, 8742}
LOOPBACK_HOSTS = {"127.0.0.1", "localhost", "::1"}


@dataclass
class Target:
    id: str
    model: str | None = None
    suites: str = "all"
    expect_speculative: str = "auto"
    expect_vision: str = "auto"
    url: str | None = None
    serve_cmd: list[str] = field(default_factory=list)
    reason: str | None = None


def load_manifest(path: Path) -> list[Target]:
    manifest_path = resolve_existing_path(path)
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    rows = data.get("targets") if isinstance(data, dict) else data
    if not isinstance(rows, list) or not rows:
        raise ValueError("manifest must contain a non-empty targets list")
    targets: list[Target] = []
    seen: set[str] = set()
    for index, row in enumerate(rows):
        if not isinstance(row, dict):
            raise ValueError(f"manifest target {index} must be an object")
        identifier = row.get("id")
        if not isinstance(identifier, str) or not identifier.strip():
            raise ValueError(f"manifest target {index} needs a non-empty id")
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", identifier):
            raise ValueError(
                f"manifest target id {identifier!r} must match [A-Za-z0-9][A-Za-z0-9._-]*"
            )
        if identifier in seen:
            raise ValueError(f"duplicate manifest target id {identifier!r}")
        seen.add(identifier)
        model = row.get("model")
        if model is not None and (not isinstance(model, str) or not model.strip()):
            raise ValueError(f"manifest target {identifier!r} model must be a string")
        serve_cmd = row.get("serve_cmd") or []
        if not isinstance(serve_cmd, list) or not all(isinstance(a, str) for a in serve_cmd):
            raise ValueError(
                f"manifest target {identifier!r} serve_cmd must be a list of strings"
            )
        reason = row.get("reason")
        if reason is not None and not isinstance(reason, str):
            raise ValueError(f"manifest target {identifier!r} reason must be a string")
        if not model and not reason:
            raise ValueError(
                f"manifest target {identifier!r} needs model or explicit reason"
            )
        targets.append(
            Target(
                id=identifier,
                model=model,
                suites=str(row.get("suites") or "all"),
                expect_speculative=str(row.get("expect_speculative") or "auto"),
                expect_vision=str(row.get("expect_vision") or "auto"),
                url=row.get("url") if isinstance(row.get("url"), str) else None,
                serve_cmd=list(serve_cmd),
                reason=reason,
            )
        )
    return targets


def url_port(url: str) -> int:
    parsed = urllib.parse.urlsplit(url)
    if parsed.port is not None:
        return parsed.port
    return 443 if parsed.scheme == "https" else 80


def validate_loopback_url(url: str) -> str:
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        raise ValueError(f"invalid URL: {url!r}")
    if parsed.hostname not in LOOPBACK_HOSTS:
        raise ValueError(
            f"golden-loop only targets loopback servers; refusing host {parsed.hostname!r}"
        )
    port = url_port(url)
    if port in FORBIDDEN_PORTS:
        raise ValueError(
            f"refusing forbidden production port {port}; use an isolated server port"
        )
    return LiveClient(url, timeout=1).base_url


def free_port() -> int:
    while True:
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        if port not in FORBIDDEN_PORTS:
            return port


class OwnedProcess:
    """A subprocess in its own process group that only we may terminate."""

    def __init__(self, argv: list[str], log_path: Path) -> None:
        self.argv = argv
        self.log_path = log_path
        self.proc: subprocess.Popen[bytes] | None = None
        self._log_handle: Any = None

    def start(self) -> None:
        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        self._log_handle = self.log_path.open("ab")
        self.proc = subprocess.Popen(
            self.argv,
            stdout=self._log_handle,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )

    def poll(self) -> int | None:
        return None if self.proc is None else self.proc.poll()

    def stop(self, timeout: float = 10.0) -> None:
        try:
            if self.proc is not None and self.proc.poll() is None:
                try:
                    os.killpg(self.proc.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    self.proc.wait(timeout=timeout)
                except subprocess.TimeoutExpired:
                    try:
                        os.killpg(self.proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    self.proc.wait(timeout=timeout)
        finally:
            if self._log_handle is not None:
                self._log_handle.close()
                self._log_handle = None


def wait_ready(base_url: str, proc: OwnedProcess, timeout_s: float) -> None:
    deadline = time.monotonic() + timeout_s
    last_error = "not probed"
    while time.monotonic() < deadline:
        code = proc.poll()
        if code is not None:
            raise RuntimeError(f"isolated server exited early with code {code}")
        try:
            with urllib.request.urlopen(base_url + "/healthz", timeout=2) as response:
                body = json.loads(response.read().decode("utf-8", "replace"))
            if body.get("status") == "ok":
                return
            last_error = f"unexpected healthz: {body!r}"
        except Exception as exc:  # noqa: BLE001 - poll until deadline
            last_error = f"{type(exc).__name__}: {exc}"
        time.sleep(0.1)
    raise TimeoutError(
        f"isolated server at {base_url} did not become ready within {timeout_s}s "
        f"({last_error})"
    )


def skip_report(target_id: str, url: str, reason: str) -> dict[str, Any]:
    return build_wrapper(
        [{"name": "golden-loop", "status": "skip", "detail": reason[:500]}],
        schema="strixd.live-gate.v1",
        extra={
            "url": url,
            "model": target_id,
            "status": "SKIP",
            "skip_reason": reason,
            "passed": False,
            "results": [],
        },
    )


def discover_targets(url: str, timeout: float, token: str | None) -> list[Target]:
    client = LiveClient(url, timeout=int(timeout), token=token)
    listing = client.models()
    ids = [
        m["id"]
        for m in listing.get("data", [])
        if isinstance(m, dict) and isinstance(m.get("id"), str)
    ]
    if not ids:
        raise ValueError(f"no models advertised at {url}/v1/models")
    return [Target(id=model_id, model=model_id) for model_id in ids]


def run_golden_loop(
    *,
    out_dir: Path,
    url: str | None,
    token: str | None,
    manifest: Path | None,
    only: tuple[str, ...],
    dry_run: bool,
    overwrite: bool,
    startup_timeout: float,
    timeout: int,
    max_tokens: int,
    cache_words: int,
    max_recompute_ratio: float,
    server_log: Path | None,
    max_live_used_mib: int | None,
) -> tuple[list[dict[str, Any]], bool]:
    if manifest is not None:
        targets = load_manifest(manifest)
    else:
        if url is None:
            raise ValueError("either --url or --manifest is required")
        validated = validate_loopback_url(url)
        targets = discover_targets(validated, timeout, token)
    if only:
        targets = [t for t in targets if any(sel in t.id for sel in only)]
        if not targets:
            raise ValueError(f"--only selectors {only!r} matched no target")

    if url is not None and manifest is None:
        validate_loopback_url(url)

    if not dry_run:
        out_dir = ensure_directory(out_dir)
    summaries: list[dict[str, Any]] = []
    any_fail = False
    any_pass = False
    for target in targets:
        report_path = out_dir / f"{target.id}.json"
        if target.reason and dry_run:
            print(f"DRY {target.id}: SKIP {target.reason}")
            summaries.append({"id": target.id, "status": "DRY", "reason": target.reason})
            continue
        if target.reason:
            if report_path.exists() and not overwrite:
                summaries.append(
                    {
                        "id": target.id,
                        "status": "SKIP",
                        "reason": "report exists (use --overwrite)",
                    }
                )
                continue
            base_url = target.url or url or ""
            document = skip_report(target.id, base_url, target.reason)
            atomic_write_json(report_path, document)
            summaries.append({"id": target.id, "status": "SKIP", "reason": target.reason})
            continue

        base_url = target.url or url
        spawn_port: int | None = None
        if target.serve_cmd:
            spawn_port = free_port()
            rendered = [arg.replace("{port}", str(spawn_port)) for arg in target.serve_cmd]
            base_url = f"http://127.0.0.1:{spawn_port}"
        else:
            rendered = []
            if not base_url:
                raise ValueError(f"target {target.id!r} has no --url or url")
            base_url = validate_loopback_url(base_url)

        if dry_run:
            if rendered:
                print(f"DRY {target.id}: {' '.join(rendered)}")
            else:
                print(f"DRY {target.id}: {base_url} model={target.model}")
            summaries.append({"id": target.id, "status": "DRY", "target": base_url})
            continue

        if report_path.exists() and not overwrite:
            summaries.append(
                {
                    "id": target.id,
                    "status": "SKIP",
                    "reason": "report exists (use --overwrite)",
                }
            )
            continue

        proc: OwnedProcess | None = None
        try:
            if rendered:
                proc = OwnedProcess(rendered, out_dir / f"{target.id}.server.log")
                proc.start()
                wait_ready(base_url, proc, startup_timeout)

            client = LiveClient(base_url, timeout=timeout, token=token)
            try:
                listing = client.models()
            except ServerError as exc:
                raise RuntimeError(f"model discovery failed: {exc}") from exc
            ids = {
                m.get("id")
                for m in listing.get("data", [])
                if isinstance(m, dict)
            }
            model = target.model or ""
            if model not in ids:
                reason = f"model {model!r} not served at {base_url}"
                document = skip_report(target.id, base_url, reason)
                atomic_write_json(report_path, document)
                summaries.append({"id": target.id, "status": "SKIP", "reason": reason})
                continue

            suites = ALL_SUITES if target.suites.strip().lower() == "all" else tuple(
                part.strip() for part in target.suites.split(",") if part.strip()
            )
            unknown = [s for s in suites if s not in ALL_SUITES]
            if unknown:
                raise ValueError(f"target {target.id!r} has unknown suites {unknown!r}")

            report: GateReport = run_live_gate(
                client=client,
                model=model,
                suites=suites,
                expect_speculative=target.expect_speculative,
                expect_vision=target.expect_vision,
                max_tokens=max_tokens,
                cache_words=cache_words,
                max_recompute_ratio=max_recompute_ratio,
                server_log=server_log,
                max_live_used_mib=max_live_used_mib,
            )
            document = report.to_dict()
            document["status"] = "PASS" if report.passed else "FAIL"
            atomic_write_json(report_path, document)
            summaries.append(
                {
                    "id": target.id,
                    "status": document["status"],
                    "rows": document.get("rows", []),
                }
            )
            if report.passed:
                any_pass = True
            else:
                any_fail = True
        except Exception as exc:  # noqa: BLE001 - one target failure does not abort loop
            any_fail = True
            document = build_wrapper(
                [
                    {
                        "name": "golden-loop",
                        "status": "fail",
                        "detail": str(exc)[:500],
                    }
                ],
                schema="strixd.live-gate.v1",
                extra={
                    "url": base_url or "",
                    "model": target.model or target.id,
                    "status": "FAIL",
                    "results": [],
                },
            )
            atomic_write_json(report_path, document)
            summaries.append({"id": target.id, "status": "FAIL", "error": str(exc)})
        finally:
            if proc is not None:
                proc.stop()
    # A SKIP-only run has no passing target and is a FAIL/non-zero exit;
    # dry-run remains an execution plan (no evidence claimed either way).
    return summaries, not any_fail and (dry_run or any_pass)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="golden-loop.py",
        description=(
            "Run the live verification gate over every target sequentially on "
            "isolated loopback servers and write one JSON report per target."
        ),
    )
    parser.add_argument("--out", type=Path, required=True, help="Report directory")
    parser.add_argument("--url", default=None, help="Isolated strixd base URL")
    parser.add_argument(
        "--manifest",
        type=Path,
        default=None,
        help="JSON manifest of targets (id/model/suites/serve_cmd/url/reason)",
    )
    parser.add_argument("--token-env", default=None)
    parser.add_argument("--only", action="append", default=[])
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--overwrite", action="store_true")
    parser.add_argument("--startup-timeout", type=float, default=240.0)
    parser.add_argument("--timeout", type=int, default=180)
    parser.add_argument("--max-tokens", type=int, default=1024)
    parser.add_argument("--cache-words", type=int, default=1450)
    parser.add_argument("--max-recompute-ratio", type=float, default=0.25)
    parser.add_argument("--server-log", type=Path, default=None)
    parser.add_argument("--max-live-used-mib", type=int, default=None)
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        token = resolve_token(args.token_env)
        summaries, ok = run_golden_loop(
            out_dir=args.out,
            url=args.url,
            token=token,
            manifest=args.manifest,
            only=tuple(args.only),
            dry_run=args.dry_run,
            overwrite=args.overwrite,
            startup_timeout=args.startup_timeout,
            timeout=args.timeout,
            max_tokens=args.max_tokens,
            cache_words=args.cache_words,
            max_recompute_ratio=args.max_recompute_ratio,
            server_log=args.server_log,
            max_live_used_mib=args.max_live_used_mib,
        )
    except (ValueError, OSError, json.JSONDecodeError, ServerError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    for summary in summaries:
        detail = summary.get("reason") or summary.get("error") or summary.get("target") or ""
        print(f"{summary['status']:4s} {summary['id']}: {detail}")
    print(
        f"--- GOLDEN-LOOP: {'PASS' if ok else 'FAIL'} "
        f"({len(summaries)} target(s)) ---"
    )
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
