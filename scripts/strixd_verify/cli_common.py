"""Shared CLI helpers for the strixd verification wrappers."""

from __future__ import annotations

import os


def resolve_token(token_env: str | None) -> str | None:
    """Resolve an optional bearer token from an environment variable name."""
    if token_env is None:
        return None
    if not token_env:
        raise ValueError("--token-env must name an environment variable")
    value = os.environ.get(token_env)
    if value is None:
        raise ValueError(f"token environment variable {token_env!r} is not set")
    if not value:
        raise ValueError(f"token environment variable {token_env!r} is empty")
    return value


def parse_suites(spec: str, all_suites: tuple[str, ...]) -> tuple[str, ...]:
    if spec.strip().lower() == "all":
        return all_suites
    chosen = tuple(part.strip() for part in spec.split(",") if part.strip())
    if not chosen:
        raise ValueError("--suites selected no suites")
    unknown = [suite for suite in chosen if suite not in all_suites]
    if unknown:
        raise ValueError(f"unknown suites {unknown!r}; expected {all_suites!r}")
    return chosen
