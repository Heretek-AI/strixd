#!/usr/bin/env python3
"""Signed channel-manifest generation for strixd (S-16, issue #41).

Stdlib only, like ``scripts/release-policy.py`` (same hyphenated
sibling, loaded by path below), so the release workflow can run it
on a bare ``ubuntu-24.04`` runner with the system ``python3``.

One manifest is generated per release, for the Channel the release
moves (S-15 pointer semantics, with one refinement):

    * stable tag newer than the current stable line -> ``stable.json``
    * stable tag equal to the current stable line  -> ``stable.json``
      (``pointer_reason == "already-current"``). This case MUST be
      signable: the canonical signing flow dispatches
      ``release.yml`` from ``main`` after the tag push already
      published the release, at which point policy reads the tag as
      already-current. Without it the primary flow could never sign
      a normal stable release.
    * older-line stable tag (``pointer_reason == "older-line"``)
      -> no manifest is GENERATED: a backport deliberately moves
      no Channel pointer. (A tag that was current when first
      signed still carries that historical pair on its release;
      the workflow's verify step re-authenticates such a pair on
      redispatch — reuse of an authenticated historical pair is
      distinct from generating a new backport manifest.)
    * preview tag -> ``nightly.json`` (the S-15 ``preview`` pointer
      is this program's nightly Channel file; see docs/NOTES.md
      S-16 for the naming decision).

The manifest is a small JSON document (schema:
``packaging/release-manifest.schema.json``, draft 2020-12) that the
release workflow signs with cosign keyless ``sign-blob --bundle``
(bundle only, no legacy ``.sig``/``.crt``) under the single pinned
identity in :data:`SIGNER_IDENTITY`, then uploads beside the
release assets. Verifiers authenticate the manifest bytes against
its bundle BEFORE parsing them, then validate the fields here.

Digest fields: the issue sketch carried one ``sha256``, but a
release ships two artifacts (``.deb`` and ``.rpm``) with different
bytes and therefore different digests; a single field would be
ambiguous. This schema instead carries ``sha256_deb`` and
``sha256_rpm`` (deviation documented in docs/NOTES.md S-16).

``min_schema_version`` is the Tier Store schema floor at release
time, imported from ``release-policy.py``'s ``SCHEMA_FLOOR`` (which
duplicates ``schema_version()`` in ``crates/strixd-store``; the
release-check ritual fails on drift) so this script never invents
a second floor value.

Usage (called by the ``sign-channel`` job in ``release.yml``)::

    python3 scripts/release-manifest.py \
        --tag v1.2.3 --current-stable v1.2.2 \
        --asset-dir <dir with strixd_1.2.3_amd64.deb + .rpm> \
        --upgrade-from v1.2.2 --published-at 2026-12-21T00:00:00Z \
        --out stable.json

``--out -`` (default) prints the manifest JSON to stdout. Exit 1
with the reason on stderr for any invalid input; nothing is
written on failure.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import re
import sys
from pathlib import Path

# --- Pinned signing identity (S-16; confirmed 2026-12-21) ----------
# The single program identity, shared in pattern/bundle format with
# strixd-runners (S-43). cosign keyless sign-blob --bundle only.
# This is the Fulcio certificate URI SAN (cosign verify-blob
# --certificate-identity matches the SAN, which Fulcio sets to the
# GitHub job-workflow URL), NOT the OIDC `repo:...` subject claim.
SIGNER_IDENTITY = (
    "https://github.com/Heretek-AI/strixd/.github/workflows/release.yml@refs/heads/main"
)
SIGNER_ISSUER = "https://token.actions.githubusercontent.com"

MANIFEST_SCHEMA_VERSION = 1

# S-15 policy channel/pointer -> channel manifest filename.
CHANNEL_FILES = {"stable": "stable.json", "preview": "nightly.json"}

RELEASE_DOWNLOAD_BASE = "https://github.com/Heretek-AI/strixd/releases/download"

_HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
_TAG_RE = re.compile(
    r"^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(-(alpha|beta|rc)\.(0|[1-9][0-9]*))?$"
)
_RFC3339_RE = re.compile(
    r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})$"
)


def _load_release_policy():
    path = Path(__file__).resolve().with_name("release-policy.py")
    spec = importlib.util.spec_from_file_location("release_policy", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


release_policy = _load_release_policy()
SCHEMA_FLOOR = release_policy.SCHEMA_FLOOR


class ManifestError(ValueError):
    """Raised when manifest inputs or a manifest violate the schema."""


def channel_file_for_policy(policy: dict) -> str | None:
    """Channel manifest filename for a ``release-policy.py`` dict.

    ``None`` when the release moves no Channel pointer and is not
    the already-current stable line (older-line backport): such a
    release carries no signed channel manifest by design.
    """
    channel = policy.get("channel")
    if channel == "preview":
        return "nightly.json"
    if channel == "stable":
        if policy.get("pointer") == "stable":
            return "stable.json"
        if policy.get("pointer_reason") == "already-current":
            return "stable.json"
        return None
    raise ManifestError(f"unknown release channel: {channel!r}")


def _previous_in_creation_order(
    tag: str, tags_creation_order, is_eligible
) -> str | None:
    """First eligible tag created before *tag*, or ``None``.

    *tags_creation_order* is ``gh release list`` output (newest
    created first). Entries created after *tag* (those listed
    before it) are skipped: the predecessor boundary is fixed at
    *tag*'s creation, so a backport published later can never
    change an already-signed release's ``upgrade_from`` on
    redispatch. If *tag* is absent from the list the boundary
    cannot be established and ``None`` is returned.
    """
    seen_target = False
    for candidate in tags_creation_order:
        if candidate == tag:
            seen_target = True
            continue
        if not seen_target:
            continue
        try:
            policy = release_policy.ReleasePolicy.from_tag(candidate)
        except release_policy.InvalidTagError:
            continue
        if is_eligible(policy):
            return policy.tag
    return None


def previous_stable_tag(tag: str, stable_tags_creation_order) -> str | None:
    """Stable tag created immediately before *tag*, or ``None``.

    Creation-order boundary (see :func:`_previous_in_creation_order`):
    stable across redispatches even when an older-line backport is
    published after *tag*.
    """
    return _previous_in_creation_order(
        tag, stable_tags_creation_order, lambda policy: policy.is_stable
    )


def previous_preview_tag(tag: str, preview_tags_creation_order) -> str | None:
    """Preview tag created immediately before *tag*, or ``None``.

    Same creation-order boundary as :func:`previous_stable_tag`:
    previews created after *tag* are skipped, never selected.
    """
    return _previous_in_creation_order(
        tag, preview_tags_creation_order, lambda policy: policy.channel == "preview"
    )


def asset_filenames(version: str) -> tuple[str, str]:
    """(deb, rpm) release-asset names for a packaged *version*.

    Mirrors the naming in ``release.yml``'s build job
    (``strixd_${RELEASE_VERSION}_amd64.deb`` and
    ``strixd_${RELEASE_VERSION}-1.x86_64.rpm``) where
    ``RELEASE_VERSION`` is the policy version (tag without ``v``).
    """
    return (f"strixd_{version}_amd64.deb", f"strixd_{version}-1.x86_64.rpm")


def release_url(tag: str, asset_name: str) -> str:
    return f"{RELEASE_DOWNLOAD_BASE}/{tag}/{asset_name}"


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def build_manifest(
    *,
    tag: str,
    channel_file: str,
    deb_path: Path,
    rpm_path: Path,
    upgrade_from: str | None,
    published_at: str,
    current_stable: str | None = None,
) -> dict:
    """Build (and validate) the manifest dict for one release.

    Digests are computed from the artifact bytes at *deb_path* /
    *rpm_path*; the workflow passes the assets it downloaded from
    the published release, never locally built copies.
    *current_stable* is the S-15 policy input (highest published
    stable line before this release) under which channel-file
    eligibility is decided.
    """
    try:
        policy = release_policy.ReleasePolicy.from_tag(
            tag, current_stable=current_stable
        )
    except release_policy.InvalidTagError as exc:
        raise ManifestError(str(exc)) from None
    expected_file = channel_file_for_policy(policy.to_dict())
    if expected_file is None:
        raise ManifestError(
            f"tag {tag!r} moves no channel pointer "
            f"({policy.pointer_reason}); no channel manifest is generated"
        )
    if channel_file != expected_file:
        raise ManifestError(
            f"channel file {channel_file!r} does not match policy "
            f"channel file {expected_file!r} for tag {tag!r}"
        )
    channel = "stable" if expected_file == "stable.json" else "nightly"
    deb_name, rpm_name = asset_filenames(policy.version)
    if deb_path.name != deb_name:
        raise ManifestError(
            f"deb artifact must be named {deb_name!r}, got {deb_path.name!r}"
        )
    if rpm_path.name != rpm_name:
        raise ManifestError(
            f"rpm artifact must be named {rpm_name!r}, got {rpm_path.name!r}"
        )
    for label, path in (("deb", deb_path), ("rpm", rpm_path)):
        if not path.is_file():
            raise ManifestError(f"{label} artifact not found: {path}")
    if upgrade_from is not None and _TAG_RE.fullmatch(upgrade_from) is None:
        raise ManifestError(f"upgrade_from {upgrade_from!r} is not a release tag")
    if upgrade_from == tag:
        raise ManifestError("upgrade_from must not be the release tag itself")
    if _RFC3339_RE.fullmatch(published_at or "") is None:
        raise ManifestError(
            f"published_at {published_at!r} is not an RFC 3339 timestamp"
        )
    manifest = {
        "schema_version": MANIFEST_SCHEMA_VERSION,
        "version": tag,
        "channel": channel,
        "url_deb": release_url(tag, deb_name),
        "url_rpm": release_url(tag, rpm_name),
        "sha256_deb": _sha256_file(deb_path),
        "sha256_rpm": _sha256_file(rpm_path),
        "signer_identity": SIGNER_IDENTITY,
        "signer_issuer": SIGNER_ISSUER,
        "min_schema_version": SCHEMA_FLOOR,
        "upgrade_from": upgrade_from,
        "published_at": published_at,
    }
    validate_manifest(manifest)
    return manifest


def validate_manifest(manifest: dict) -> None:
    """Raise :class:`ManifestError` unless *manifest* fits the schema.

    Mirrors ``packaging/release-manifest.schema.json`` with stdlib
    checks only (the workflow runner has no ``jsonschema``). This
    runs AFTER signature authentication in verifiers; it is never
    a substitute for it.
    """
    if not isinstance(manifest, dict):
        raise ManifestError("manifest is not a JSON object")
    required = {
        "schema_version",
        "version",
        "channel",
        "url_deb",
        "url_rpm",
        "sha256_deb",
        "sha256_rpm",
        "signer_identity",
        "signer_issuer",
        "min_schema_version",
        "upgrade_from",
        "published_at",
    }
    keys = set(manifest)
    if keys != required:
        raise ManifestError(
            f"manifest fields differ from schema "
            f"(missing={sorted(required - keys)}, extra={sorted(keys - required)})"
        )
    version = manifest["version"]
    if not isinstance(version, str) or _TAG_RE.fullmatch(version) is None:
        raise ManifestError(f"version {version!r} is not a release tag")
    if manifest["schema_version"] != MANIFEST_SCHEMA_VERSION:
        raise ManifestError(
            f"schema_version {manifest['schema_version']!r} != "
            f"{MANIFEST_SCHEMA_VERSION}"
        )
    if manifest["channel"] not in ("stable", "nightly"):
        raise ManifestError(f"channel {manifest['channel']!r} not in stable|nightly")
    policy = release_policy.ReleasePolicy.from_tag(version)
    # Channel/version coherence (post-auth defense-in-depth; the
    # generator never emits incoherent pairs): stable tags are the
    # stable channel, preview tags the nightly channel -- decided
    # by the S-15 policy parser itself, the single grammar.
    expected_channel = "stable" if policy.is_stable else "nightly"
    if manifest["channel"] != expected_channel:
        raise ManifestError(
            f"channel {manifest['channel']!r} is incoherent with version "
            f"{version!r} (expected {expected_channel!r})"
        )
    deb_name, rpm_name = asset_filenames(policy.version)
    expected_deb = release_url(version, deb_name)
    expected_rpm = release_url(version, rpm_name)
    if manifest["url_deb"] != expected_deb:
        raise ManifestError(f"url_deb {manifest['url_deb']!r} != {expected_deb!r}")
    if manifest["url_rpm"] != expected_rpm:
        raise ManifestError(f"url_rpm {manifest['url_rpm']!r} != {expected_rpm!r}")
    for field in ("sha256_deb", "sha256_rpm"):
        value = manifest[field]
        if not isinstance(value, str) or _HEX64_RE.fullmatch(value) is None:
            raise ManifestError(
                f"{field} {value!r} is not a lowercase sha256 hex digest"
            )
    if manifest["signer_identity"] != SIGNER_IDENTITY:
        raise ManifestError(
            f"signer_identity {manifest['signer_identity']!r} != pinned "
            f"{SIGNER_IDENTITY!r}"
        )
    if manifest["signer_issuer"] != SIGNER_ISSUER:
        raise ManifestError(
            f"signer_issuer {manifest['signer_issuer']!r} != {SIGNER_ISSUER!r}"
        )
    floor = manifest["min_schema_version"]
    if not isinstance(floor, int) or isinstance(floor, bool) or floor < 1:
        raise ManifestError(f"min_schema_version {floor!r} is not a positive integer")
    upgrade_from = manifest["upgrade_from"]
    if upgrade_from is not None:
        if not isinstance(upgrade_from, str) or _TAG_RE.fullmatch(upgrade_from) is None:
            raise ManifestError(
                f"upgrade_from {upgrade_from!r} is not a release tag or null"
            )
        if upgrade_from == version:
            raise ManifestError("upgrade_from must not be the version itself")
    published_at = manifest["published_at"]
    if not isinstance(published_at, str) or _RFC3339_RE.fullmatch(published_at) is None:
        raise ManifestError(
            f"published_at {published_at!r} is not an RFC 3339 timestamp"
        )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Build a signed channel manifest for a strixd release (S-16)."
    )
    parser.add_argument("--tag", required=True, help="Release tag, e.g. v1.2.3")
    parser.add_argument(
        "--current-stable",
        default=None,
        help="Current stable line (X.Y.Z, leading v allowed); policy input",
    )
    parser.add_argument(
        "--asset-dir",
        required=True,
        help="Directory holding the published .deb/.rpm assets for --tag",
    )
    parser.add_argument(
        "--upgrade-from",
        default="",
        help="Previous tag to upgrade from (empty = null)",
    )
    parser.add_argument(
        "--published-at",
        required=True,
        help="Release published_at timestamp (RFC 3339, from the GitHub API)",
    )
    parser.add_argument(
        "--out",
        default="-",
        help="Output manifest path (default: stdout)",
    )
    args = parser.parse_args(argv)
    try:
        policy = release_policy.ReleasePolicy.from_tag(
            args.tag, current_stable=args.current_stable
        )
        channel_file = channel_file_for_policy(policy.to_dict())
        if channel_file is None:
            raise ManifestError(
                f"tag {args.tag!r} moves no channel pointer "
                f"({policy.pointer_reason}); refusing to generate a manifest"
            )
        deb_name, rpm_name = asset_filenames(policy.version)
        asset_dir = Path(args.asset_dir)
        manifest = build_manifest(
            tag=args.tag,
            channel_file=channel_file,
            deb_path=asset_dir / deb_name,
            rpm_path=asset_dir / rpm_name,
            upgrade_from=args.upgrade_from or None,
            published_at=args.published_at,
            current_stable=args.current_stable,
        )
    except (ManifestError, release_policy.InvalidTagError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    text = json.dumps(manifest, indent=2) + "\n"
    if args.out == "-":
        sys.stdout.write(text)
    else:
        Path(args.out).write_text(text, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
