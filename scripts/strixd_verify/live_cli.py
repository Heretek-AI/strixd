"""CLI for the strixd live verification gate."""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

from .cli_common import parse_suites, resolve_token
from .client import LiveClient, ServerError
from .live_gate import ALL_SUITES, GateReport, combined_report, run_live_gate
from .report import atomic_write_json


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="verify-live.py",
        description=(
            "Run unified live verification against a running strixd gateway "
            "(discovery, clean text/anti-garble, tools, prompt cache, vision, "
            "speculative draft counters, management memory/state)."
        ),
    )
    parser.add_argument(
        "--url",
        default="http://127.0.0.1:8080",
        help="Running strixd base URL (default: http://127.0.0.1:8080)",
    )
    parser.add_argument(
        "--token-env",
        default=None,
        help="Env var holding the bearer token (name only; never printed)",
    )
    parser.add_argument(
        "--model",
        action="append",
        default=[],
        help="Served Route/Assignment model id (repeatable; defaults to all /v1/models)",
    )
    parser.add_argument(
        "--suites",
        default="all",
        help=f"Comma-separated subset of {','.join(ALL_SUITES)} or 'all'",
    )
    parser.add_argument(
        "--expect-speculative",
        default="auto",
        help="Expected speculative mode (auto, off, mtp, dflash2, dspark)",
    )
    parser.add_argument(
        "--expect-vision",
        choices=("auto", "on", "off"),
        default="auto",
        help="Expected vision support (auto from metadata/probe, on, or off)",
    )
    parser.add_argument("--timeout", type=int, default=180, help="Per-request HTTP timeout (s)")
    parser.add_argument("--max-tokens", type=int, default=1024, help="Max generation tokens per check")
    parser.add_argument(
        "--cache-words",
        type=int,
        default=1450,
        help="Shared prefix size in words for prompt-cache checks",
    )
    parser.add_argument(
        "--max-recompute-ratio",
        type=float,
        default=0.25,
        help="Maximum allowed recomputed/prefix ratio for cache reuse checks",
    )
    parser.add_argument("--server-log", type=Path, default=None, help="Optional server log path")
    parser.add_argument(
        "--max-live-used-mib",
        type=int,
        default=None,
        help="Optional management memory bound (live_used_bytes or estimated_used_bytes)",
    )
    parser.add_argument("--out", type=Path, default=None, help="Write JSON report to path")
    return parser


def print_report(report: GateReport) -> None:
    print(f"=== {report.model} ({report.url}) ===")
    for item in report.results:
        print(
            f"  [{item.status:4s}] {item.suite:9s} {item.name:24s} "
            f"{item.elapsed_s:5.2f}s  {item.detail}"
        )
    verdict = "PASS" if report.passed else "FAIL"
    print(
        f"--- SUMMARY {report.model}: {verdict} "
        f"(spec={report.speculative_mode}, vision={report.supports_images}, "
        f"draft_tokens={report.draft_tokens}, accepted={report.draft_tokens_accepted}) ---"
    )


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        suites = parse_suites(args.suites, ALL_SUITES)
        token = resolve_token(args.token_env)
        client = LiveClient(args.url, timeout=args.timeout, token=token)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    models = list(args.model)
    if not models:
        try:
            listing = client.models()
        except ServerError as exc:
            print(f"error: cannot query {args.url}/v1/models: {exc}", file=sys.stderr)
            return 2
        except ValueError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 2
        models = [m["id"] for m in listing.get("data", []) if isinstance(m, dict) and m.get("id")]
        if not models:
            print(f"error: no models loaded at {args.url}/v1/models", file=sys.stderr)
            return 2

    reports: list[GateReport] = []
    for model_id in models:
        report = run_live_gate(
            client=client,
            model=model_id,
            suites=suites,
            expect_speculative=args.expect_speculative,
            expect_vision=args.expect_vision,
            max_tokens=args.max_tokens,
            cache_words=args.cache_words,
            max_recompute_ratio=args.max_recompute_ratio,
            server_log=args.server_log,
            max_live_used_mib=args.max_live_used_mib,
        )
        print_report(report)
        reports.append(report)

    if args.out is not None:
        payload = reports[0].to_dict() if len(reports) == 1 else combined_report(reports)
        try:
            atomic_write_json(args.out, payload)
        except OSError as exc:
            print(f"error: cannot write {args.out}: {exc}", file=sys.stderr)
            return 2

    return 0 if all(r.passed for r in reports) else 1


if __name__ == "__main__":
    raise SystemExit(main())
