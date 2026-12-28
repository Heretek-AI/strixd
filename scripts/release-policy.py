#!/usr/bin/env python3
"""Release-tag policy for strixd (S-15, issue #40).

Stdlib only, so the release workflow can run it on a bare
``ubuntu-24.04`` runner with the system ``python3``.

Grammar (the single accepted shape; anything else is rejected and the
error names this grammar):

    vX.Y.Z                      stable
    vX.Y.Z-(alpha|beta|rc).N    preview (GitHub prerelease)

* ``X``, ``Y``, ``Z`` and ``N`` are ASCII decimal integers with no
  leading zeros (semver clean: ``0`` itself is allowed, ``01`` is
  not; non-ASCII digits are rejected, never normalized). Absurdly
  long digit strings are a grammar error, not a traceback.
* Build metadata (``v1.2.3+build``) is REJECTED, not stripped: two
  distinct tags could otherwise carry the same packaged version
  (``STRIXD_VERSION`` derives from the tag in ``release.yml``), which
  would defeat the version-equality checks this module exists for.
* ``-nightly.*``, ``-dev.*`` and every other suffix are rejected for
  strixd tags; nightly Runner publication lives in the
  ``strixd-runners`` repository, not in this tag namespace.

Pointer eligibility (``pointer`` field):

* Stable tags move the ``stable`` pointer only when they are newer
  than the current stable line (``current_stable``): an older-line
  patch (e.g. ``v1.2.4`` while ``v1.3.0`` is current) moves NO
  pointer, and publishing the current version again
  (``tag == current_stable``) also moves no pointer
  (``pointer_reason == "already-current"``) -- that case belongs to
  the collision/immutability preflight in ``release.yml``, not to
  pointer motion.
* Preview tags (including ``rc``) move the ``preview`` pointer only;
  a preview never satisfies or moves the stable pointer
  (``v1.3.0-rc.1`` is not ``v1.3.0``).
* ``current_stable=None`` means "not told": a stable tag is then
  treated as pointer-eligible (Hal0 ``ReleasePolicy`` precedent).
  The workflow always supplies the current line when one exists.

Schema floor: ``SCHEMA_FLOOR`` below duplicates the store schema
version because stdlib scripts cannot import the Rust crate. The
source of truth is ``schema_version()`` in
``crates/strixd-store/src/lib.rs`` (pinned by its
``schema_version_tracks_latest_migration`` test);
``scripts/release-check.sh`` fails on any drift between the two.

Usage:
    python3 scripts/release-policy.py <tag> [--current-stable <tag>]
    python3 scripts/release-policy.py --check <tag> [--current-stable <tag>]

Plain mode prints the policy as JSON on stdout. ``--check`` is the
workflow-gate spelling: exit 0 when the tag is acceptable (policy
JSON still printed), exit 1 with the reason on stderr otherwise.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import asdict, dataclass

GRAMMAR = "vX.Y.Z[-(alpha|beta|rc).N] with no leading zeros; build metadata is rejected"

# Duplicated floor, NOT a second source of truth: keep equal to
# schema_version() in crates/strixd-store/src/lib.rs (test
# schema_version_tracks_latest_migration pins 12 there). The
# release-check.sh schema-floor gate fails closed on drift.
SCHEMA_FLOOR = 12

_NUM = r"(0|[1-9][0-9]*)"
_STABLE_RE = re.compile(rf"^v(?P<major>{_NUM})\.(?P<minor>{_NUM})\.(?P<patch>{_NUM})$")
_PREVIEW_RE = re.compile(
    rf"^v(?P<major>{_NUM})\.(?P<minor>{_NUM})\.(?P<patch>{_NUM})"
    rf"-(?P<stage>alpha|beta|rc)\.(?P<seq>{_NUM})$"
)
_CURRENT_RE = re.compile(
    rf"^(?:v)?(?P<major>{_NUM})\.(?P<minor>{_NUM})\.(?P<patch>{_NUM})$"
)


class InvalidTagError(ValueError):
    """Raised when a tag (or ``current_stable``) violates the grammar."""


def _grammar_error(value: str, what: str) -> InvalidTagError:
    return InvalidTagError(
        f"invalid {what} {value!r}: expected {GRAMMAR} (got {value!r})"
    )


def _int_component(text: str, value: str, what: str) -> int:
    # int() accepts non-ASCII digits (the regexes now forbid them)
    # and raises ValueError past Python's digit limit (3.11+): map
    # both onto the grammar error instead of leaking a traceback.
    try:
        return int(text)
    except ValueError:
        raise _grammar_error(value, what) from None


def _tuple_of(match: re.Match, value: str, what: str) -> tuple[int, int, int]:
    return (
        _int_component(match.group("major"), value, what),
        _int_component(match.group("minor"), value, what),
        _int_component(match.group("patch"), value, what),
    )


def parse_current_stable(value: str) -> tuple[int, int, int]:
    """Parse ``current_stable`` (leading ``v`` optional) as a stable line.

    Only clean final ``X.Y.Z`` is accepted: a prerelease current
    line would make every pointer comparison meaningless, so it is
    an error naming the grammar rather than silently accepted.
    """
    match = _CURRENT_RE.fullmatch(value)
    if match is None:
        raise _grammar_error(value, "current stable version")
    return _tuple_of(match, value, "current stable version")


@dataclass(frozen=True)
class ReleasePolicy:
    """Immutable policy derived from a parsed release tag."""

    tag: str
    base_version: str
    version: str
    channel: str  # "stable" | "preview"
    is_stable: bool
    is_prerelease: bool  # GitHub prerelease flag for this release
    prerelease_stage: str | None  # "alpha" | "beta" | "rc" | None
    prerelease_seq: int | None
    pointer: str | None  # "stable" | "preview" | None (moves no pointer)
    pointer_reason: str
    github_latest: bool
    current_stable: str | None  # normalized X.Y.Z line supplied by the caller
    schema_floor: int = SCHEMA_FLOOR

    @classmethod
    def from_tag(cls, tag: str, *, current_stable: str | None = None) -> ReleasePolicy:
        """Parse *tag* and derive its publication policy.

        *current_stable* is the highest already-published stable
        ``X.Y.Z`` (leading ``v`` allowed), or ``None`` when unknown.
        Raises :class:`InvalidTagError` naming the grammar for any
        tag outside it, and for a malformed *current_stable*.
        """
        current_tuple = (
            parse_current_stable(current_stable) if current_stable is not None else None
        )
        current_str = (
            ".".join(str(part) for part in current_tuple)
            if current_tuple is not None
            else None
        )

        preview = _PREVIEW_RE.fullmatch(tag)
        if preview is not None:
            base = ".".join(preview.group(name) for name in ("major", "minor", "patch"))
            return cls(
                tag=tag,
                base_version=base,
                version=tag[1:],
                channel="preview",
                is_stable=False,
                is_prerelease=True,
                prerelease_stage=preview.group("stage"),
                prerelease_seq=_int_component(preview.group("seq"), tag, "release tag"),
                pointer="preview",
                pointer_reason="preview",
                github_latest=False,
                current_stable=current_str,
            )

        stable = _STABLE_RE.fullmatch(tag)
        if stable is not None:
            base_tuple = _tuple_of(stable, tag, "release tag")
            base = ".".join(str(part) for part in base_tuple)
            if current_tuple is None:
                pointer: str | None = "stable"
                reason = "stable-current-unknown"
            elif base_tuple > current_tuple:
                pointer = "stable"
                reason = "stable-newer-than-current"
            elif base_tuple == current_tuple:
                # Re-publishing the current line: the collision
                # preflight in release.yml decides (identical =
                # idempotent skip, differing = fail). The policy
                # layer never moves a pointer onto the same version.
                pointer = None
                reason = "already-current"
            else:
                pointer = None
                reason = "older-line"
            return cls(
                tag=tag,
                base_version=base,
                version=base,
                channel="stable",
                is_stable=True,
                is_prerelease=False,
                prerelease_stage=None,
                prerelease_seq=None,
                pointer=pointer,
                pointer_reason=reason,
                github_latest=pointer == "stable",
                current_stable=current_str,
            )

        raise _grammar_error(tag, "release tag")

    def to_dict(self) -> dict:
        return asdict(self)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Derive release policy from a git tag (see module docstring)."
    )
    parser.add_argument("tag", help="Git tag, e.g. v1.2.3 or v1.3.0-rc.1")
    parser.add_argument(
        "--current-stable",
        metavar="X.Y.Z",
        default=None,
        help="Highest already-published stable version (leading v allowed)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Gate mode: exit 0 if the tag is acceptable, 1 with the reason on stderr",
    )
    args = parser.parse_args(argv)
    try:
        policy = ReleasePolicy.from_tag(args.tag, current_stable=args.current_stable)
    except InvalidTagError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(policy.to_dict(), indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
