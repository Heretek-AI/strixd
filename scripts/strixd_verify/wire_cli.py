"""CLI for the strixd OpenAI agent wire-contract verifier."""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

from .cli_common import resolve_token
from .client import LiveClient, ServerError
from .report import atomic_write_json
from .wire import run_wire_checks


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="verify-openai-wire.py",
        description=(
            "Verify OpenAI agent wire invariants (SSE framing, tool-call delta "
            "assembly, multi-turn cache reuse, concurrent latency) against strixd."
        ),
    )
    parser.add_argument("--url", default="http://127.0.0.1:8080")
    parser.add_argument(
        "--token-env",
        default=None,
        help="Env var holding the bearer token (name only; never printed)",
    )
    parser.add_argument(
        "--model",
        default=None,
        help="Served model id (defaults to the single model at /v1/models)",
    )
    parser.add_argument("--max-tokens", type=int, default=2048)
    parser.add_argument(
        "--loop-tokens",
        type=int,
        default=12000,
        help="Stop the tool loop once a prompt exceeds this many tokens",
    )
    parser.add_argument(
        "--only",
        action="append",
        default=[],
        help="Run only tests whose name contains this substring (repeatable)",
    )
    parser.add_argument("--timeout", type=int, default=1200)
    parser.add_argument("--out", type=Path, default=None)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        token = resolve_token(args.token_env)
        client = LiveClient(args.url, timeout=args.timeout, token=token)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    model = args.model
    if not model:
        try:
            listing = client.models()
        except (ServerError, ValueError) as exc:
            print(f"error: cannot query {args.url}/v1/models: {exc}", file=sys.stderr)
            return 2
        identifiers = [
            m["id"]
            for m in listing.get("data", [])
            if isinstance(m, dict) and isinstance(m.get("id"), str)
        ]
        if len(identifiers) != 1:
            print(
                f"error: model discovery found {len(identifiers)} model(s); pass --model",
                file=sys.stderr,
            )
            return 2
        model = identifiers[0]

    report = run_wire_checks(
        client,
        model,
        max_tokens=args.max_tokens,
        loop_tokens=args.loop_tokens,
        only=tuple(args.only),
    )
    for result in report.results:
        print(f"{result.status:4s} {result.name:18s} {result.elapsed_s:5.1f}s {result.detail}")
    print(
        f"--- SUMMARY {report.model}: "
        f"{'PASS' if report.passed else 'FAIL'} "
        f"(passed={sum(r.status == 'PASS' for r in report.results)}/"
        f"{len(report.results)}) ---"
    )
    if args.out is not None:
        try:
            atomic_write_json(args.out, report.to_dict())
        except OSError as exc:
            print(f"error: cannot write {args.out}: {exc}", file=sys.stderr)
            return 2
    return 0 if report.passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
