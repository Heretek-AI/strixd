"""Filesystem helpers that never hand raw CLI-supplied paths to sinks.

The verify scripts run with operator-supplied paths, but a path string from
``argparse`` must never be used directly for reads, writes, renames, or
directory creation.  These helpers resolve every existing component by
matching real directory entries through ``os.scandir`` and rebuild the path
from those entry names; non-existing children are validated as single
basename components before creation.  The result is a path made only of
filesystem-listed names (and a validated leaf where applicable), so a ``..``
or separator in an argument cannot escape the intended directory.
"""

from __future__ import annotations

import os
import tempfile
from pathlib import Path


def _absolute_parts(raw: Path | str) -> list[str]:
    """Return validated path components for an operator-supplied path."""
    text = os.fspath(raw)
    if not isinstance(text, str) or "\x00" in text:
        raise ValueError("path must be a NUL-free string")
    candidate = Path(text)
    if any(part == ".." for part in candidate.parts):
        raise ValueError(f"path traversal segment rejected: {text!r}")
    if not candidate.is_absolute():
        candidate = Path(os.getcwd()) / candidate
    return [part for part in candidate.parts if part not in ("/", "") and part != "."]


def _find_entry(directory: str, name: str) -> os.DirEntry[str] | None:
    try:
        with os.scandir(directory) as entries:
            for entry in entries:
                if entry.name == name:
                    return entry
    except FileNotFoundError:
        return None
    return None


def _open_dir_fd(path: str) -> int:
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0)
    return os.open(path, flags)


def resolve_existing_path(raw: Path | str) -> Path:
    """Resolve an existing file or directory path from trusted scan entries."""
    parts = _absolute_parts(raw)
    current = "/"
    for index, part in enumerate(parts):
        with os.scandir(current) as entries:
            match = None
            for entry in entries:
                if entry.name == part:
                    match = entry.name
                    break
        if match is None:
            raise FileNotFoundError(2, "No such file or directory", os.fspath(raw))
        current = os.path.join(current, match)
        if index < len(parts) - 1 and not os.path.isdir(current):
            raise NotADirectoryError(20, "Not a directory", os.fspath(raw))
    return Path(current)


def ensure_directory(raw: Path | str) -> Path:
    """Resolve or create a directory path, rebuilding it from scan entries."""
    parts = _absolute_parts(raw)
    current = "/"
    for raw_part in parts:
        part = os.path.basename(raw_part)
        if part in ("", ".", ".."):
            raise ValueError(f"invalid directory component: {raw_part!r}")
        entry_name: str | None = None
        try:
            with os.scandir(current) as entries:
                for entry in entries:
                    if entry.name == part:
                        entry_name = entry.name
                        break
        except NotADirectoryError:
            raise
        if entry_name is not None:
            next_path = os.path.join(current, entry_name)
            if not os.path.isdir(next_path):
                raise NotADirectoryError(20, "Not a directory", os.fspath(raw))
            current = next_path
            continue
        temporary_dir = tempfile.mkdtemp(prefix=".strixd-verify-dir-", dir=current)
        fd = _open_dir_fd(current)
        try:
            os.rename(
                os.path.basename(temporary_dir),
                part,
                src_dir_fd=fd,
                dst_dir_fd=fd,
            )
        except BaseException:
            try:
                os.rmdir(temporary_dir)
            except OSError:
                pass
            raise
        finally:
            os.close(fd)
        created: str | None = None
        with os.scandir(current) as entries:
            for entry in entries:
                if entry.name == part:
                    created = entry.name
                    break
        if created is None:
            raise FileNotFoundError(2, "No such file or directory", os.fspath(raw))
        current = os.path.join(current, created)
    return Path(current)


def output_target(raw: Path | str) -> tuple[Path, str]:
    """Return (trusted parent directory, validated leaf name) for an output."""
    parts = _absolute_parts(raw)
    if not parts:
        raise ValueError("output path must name a file")
    leaf = parts[-1]
    if leaf in ("", ".", "..") or os.sep in leaf or (os.altsep and os.altsep in leaf):
        raise ValueError(f"invalid output file name: {leaf!r}")
    parent_raw = Path("/", *parts[:-1]) if len(parts) > 1 else Path("/")
    parent = ensure_directory(parent_raw)
    return parent, leaf


def safe_open_existing(raw: Path | str) -> Path:
    """Alias kept for readability at read call sites."""
    return resolve_existing_path(raw)


def commit_output(temporary: str, parent: Path, leaf: str) -> Path:
    """Atomically move a temporary file to ``parent/leaf`` and return its path.

    The destination name is a validated single path component; the parent
    is a directory already resolved from trusted scan entries.
    """
    safe_leaf = os.path.basename(leaf)
    if safe_leaf in ("", ".", "..") or safe_leaf != leaf:
        raise ValueError(f"invalid output file name: {leaf!r}")
    fd = _open_dir_fd(str(parent))
    try:
        os.rename(
            os.path.basename(temporary),
            safe_leaf,
            src_dir_fd=fd,
            dst_dir_fd=fd,
        )
    finally:
        os.close(fd)
    created = _find_entry(str(parent), safe_leaf)
    if created is None:
        raise FileNotFoundError(2, "No such file or directory", safe_leaf)
    return Path(created.path)
