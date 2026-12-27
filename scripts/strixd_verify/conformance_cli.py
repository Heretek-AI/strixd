"""CLI for generic strixd HTTP conformance suites."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from .cli_common import parse_suites, resolve_token
from .client import LiveClient, ServerError
from .conformance import ALL_SUITES, report_to_dict, run_conformance
from .report import atomic_write_json
from .safe_paths import resolve_existing_path


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="verify-conformance.py",
        description=(
            "Run generic HTTP conformance suites (OpenAI chat/responses/embeddings/"
            "rerank, Anthropic messages, streaming, tools, cache, tool-choice)."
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
        help="Chat model/Route id (defaults to the single non-embedding model if unambiguous)",
    )
    parser.add_argument("--embedding-model", default=None)
    parser.add_argument("--rerank-model", default=None)
    parser.add_argument(
        "--suites",
        default="all",
        help=f"Comma-separated subset of {','.join(ALL_SUITES)} or 'all'",
    )
    parser.add_argument("--max-tokens", type=int, default=256)
    parser.add_argument("--max-recompute-ratio", type=float, default=0.25)
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--baseline", type=Path, default=None)
    parser.add_argument("--record-baseline", type=Path, default=None)
    parser.add_argument("--out", type=Path, default=None)
    return parser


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

    model = args.model
    if not model:
        try:
            listing = client.models()
        except (ServerError, ValueError) as exc:
            print(f"error: cannot query {args.url}/v1/models: {exc}", file=sys.stderr)
            return 2
        ids = [
            m["id"]
            for m in listing.get("data", [])
            if isinstance(m, dict) and isinstance(m.get("id"), str)
        ]
        if len(ids) != 1:
            print(
                f"error: model discovery found {len(ids)} model(s); pass --model",
                file=sys.stderr,
            )
            return 2
        model = ids[0]

    baseline_doc = None
    if args.baseline is not None:
        try:
            baseline = resolve_existing_path(args.baseline)
            baseline_doc = json.loads(baseline.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            print(f"error: cannot read baseline {args.baseline}: {exc}", file=sys.stderr)
            return 2

    try:
        report = run_conformance(
            client,
            model,
            suites=suites,
            embedding_model=args.embedding_model,
            rerank_model=args.rerank_model,
            max_tokens=args.max_tokens,
            max_recompute_ratio=args.max_recompute_ratio,
            baseline=baseline_doc,
        )
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    document = report_to_dict(report)
    for result in report.suites:
        print(f"{result.status:4s} {result.name:12s} {result.elapsed_s:5.2f}s {result.detail}")
    if report.baseline is not None:
        diffs = report.baseline.get("differences") or []
        print(
            f"BASELINE compared={report.baseline.get('compared', 0)} "
            f"differences={len(diffs)} added={report.baseline.get('added') or []}"
        )
        for diff in diffs:
            print(f"  DIFF: {diff}")
    print(
        f"--- SUMMARY {report.model}: {'PASS' if report.passed else 'FAIL'} "
        f"(passed={sum(s.status == 'PASS' for s in report.suites)}/"
        f"{len(report.suites)}, skipped={sum(s.status == 'SKIP' for s in report.suites)}, "
        f"failed={sum(s.status == 'FAIL' for s in report.suites)}) ---"
    )
    if args.record_baseline is not None:
        try:
            atomic_write_json(args.record_baseline, report.baseline_document())
        except OSError as exc:
            print(f"error: cannot write baseline {args.record_baseline}: {exc}", file=sys.stderr)
            return 2
    if args.out is not None:
        try:
            atomic_write_json(args.out, document)
        except OSError as exc:
            print(f"error: cannot write {args.out}: {exc}", file=sys.stderr)
            return 2
    return 0 if report.passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
