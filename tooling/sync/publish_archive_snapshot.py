#!/usr/bin/env python3
"""Incremental publisher for the archive snapshot catalog (``<network>/v1/manifest.json``).

Extends an already published catalog to a newer block ``D_new`` without touching any object
it already lists:

  1. Read the live manifest from object storage and validate it as strictly as
     ``ethrex archive snapshot-sync`` does. Any gap, overlap, broken seam or malformed entry
     stops the run.
  2. Export the missing chain history ``(H_prev + 1)..=D_new`` and, in ``full`` mode, the live
     state, the bytecode, the bootstrap sidecar and the archive segment that starts at the
     last published one.
  3. Check every export locally: ranges, seams, sizes, SHA-256 digests, ``zstd -t``.
  4. Upload the new immutable objects, then check each one through the public URL.
  5. With ``--anchor-next``, build the archive that the next full publish exports, which starts
     at the block being published, beside the node's current one.
  6. Store a rollback copy of the live manifest, replace ``manifest.json`` with one PUT, and
     read it back from the bucket. Then put the new archive in place of the current one, which
     is kept beside it.
  7. Read the manifest back through the public URL, and delete the local files that are no
     longer needed.
  8. With ``--gc``, delete the objects that neither the live manifest nor any manifest
     replaced within the grace period lists.

The manifest is the only mutable object, and it changes only after everything it lists is
readable by clients. A run that stops at any earlier point leaves the catalog as it was. One
that stops between replacing the manifest and the archive is finished by the next run, as long
as the node was not started in between.

The node that owns ``--datadir`` must be stopped: exports take its exclusive datadir lock.
``--preflight``, which only checks the disk space a run needs, works while the node is running.

Uses the Python standard library plus the ``rclone``, ``zstd`` and ``ethrex`` binaries.
``--self-test`` needs none of them and no network.
"""

from __future__ import annotations

import argparse
import contextlib
import copy
import fcntl
import hashlib
import http.client
import http.server
import io
import json
import os
import queue
import re
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import traceback
import unittest
import unittest.mock
import urllib.error
import urllib.parse
import urllib.request
import weakref
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Callable, Iterable, Iterator, NoReturn, Optional

SCHEMA_VERSION = 1
HISTORY_FORMAT = "ethrex-history-v1"
DEFAULT_HISTORY_SEGMENT_BLOCKS = 32_768

# Limits of the snapshot-sync client. A catalog beyond them cannot be restored.
MAX_MANIFEST_BYTES = 64 * 1024 * 1024
MAX_ARCHIVE_SEGMENTS = 64
MAX_HISTORY_CHUNK_BLOCKS = 256

# The largest answer of an RPC server that is read, which holds the receipts or the traces of any
# block.
MAX_RPC_BYTES = 256 * 1024 * 1024
DEFAULT_ARCHIVE_MODE = "sparse"
DEFAULT_TRIE_STRIDE = 4096

# A full snapshot-sync takes up to about five hours and downloads by the manifest it read at
# the start, so an object must outlive the manifest that listed it by more than that.
MIN_GC_GRACE_HOURS = 6.0

# Room for an archive that was just anchored: the summary of one state, and no block.
NEXT_ARCHIVE_BYTES = 1024**3
# In a staging directory that --keep-work asked to keep.
KEPT_MARKER = "kept"

IMMUTABLE_CACHE = "public, max-age=31536000, immutable"
MANIFEST_CACHE = "public, max-age=60"
ARTIFACT_SUFFIXES = (".bodies", ".receipts", ".bals", ".zst")
SIDECAR_SUFFIX = ".sha256"

R2_VARIABLES = ("R2_ENDPOINT_URL", "R2_ACCESS_KEY_ID", "R2_SECRET_ACCESS_KEY", "R2_BUCKET")
SLACK_VARIABLE = "SLACK_WEBHOOK_URL"
RPC_VARIABLE = "ARCHIVE_REFERENCE_RPC"
# `make NAME=value` passes the assignment on to every process it starts in these.
MAKE_VARIABLES = ("MAKEFLAGS", "MAKEOVERRIDES", "MFLAGS")

# What `urllib` raises when a request fails or its response is cut short.
HTTP_FAILURES = (OSError, http.client.HTTPException)

Manifest = dict[str, Any]
Log = Callable[[str], None]


class PublishError(Exception):
    """A check failed. The live manifest is unchanged unless the message says otherwise."""


class Terminated(BaseException):
    """SIGTERM arrived, which is how systemd ends a run at its time limit."""


def require(condition: bool, message: str) -> None:
    if not condition:
        raise PublishError(message)


def utc_now() -> datetime:
    return datetime.now(timezone.utc)


def iso_seconds(moment: datetime) -> str:
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def log_line(message: str) -> None:
    print(f"[{iso_seconds(utc_now())}] {message}", flush=True)


def human_duration(seconds: float) -> str:
    minutes, rest = divmod(int(seconds), 60)
    hours, minutes = divmod(minutes, 60)
    if hours:
        return f"{hours}h {minutes}m"
    return f"{minutes}m {rest}s" if minutes else f"{rest}s"


def human_bytes(count: int) -> str:
    size = float(count)
    for unit in ("B", "KiB", "MiB", "GiB"):
        if size < 1024:
            return f"{size:.0f} {unit}" if unit == "B" else f"{size:.1f} {unit}"
        size /= 1024
    return f"{size:.1f} TiB"


# ---------------------------------------------------------------------------
# Secrets
# ---------------------------------------------------------------------------

_ENV_LINE = re.compile(r"(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)")


def parse_env_text(text: str) -> dict[str, str]:
    """Parse ``KEY=VALUE`` lines with optional ``export``, quotes and ``#`` comments.

    Errors give the line number only: a malformed line may hold part of a secret.
    """
    values: dict[str, str] = {}
    for number, raw in enumerate(text.splitlines(), start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        match = _ENV_LINE.fullmatch(line)
        if match is None:
            raise PublishError(f"env file line {number} is not KEY=VALUE")
        name, value = match.groups()
        if value[:1] in ("'", '"'):
            end = value.find(value[0], 1)
            require(end > 0, f"env file line {number} has an unterminated quote")
            rest = value[end + 1 :].strip()
            require(
                not rest or rest.startswith("#"),
                f"env file line {number} has text after the closing quote",
            )
            value = value[1:end]
        elif value.startswith("#"):
            value = ""
        else:
            value = re.split(r"\s+#", value, maxsplit=1)[0].rstrip()
        values[name] = value
    return values


def redact(text: str, secrets: Iterable[str]) -> str:
    """Replace each of ``secrets`` in ``text``, also where it is percent-encoded."""
    values = {value for value in secrets if value}
    values |= {urllib.parse.quote(value, safe="") for value in values}
    for value in sorted(values, key=len, reverse=True):
        text = text.replace(value, "<redacted>")
    return text


def url_secrets(url: Optional[str]) -> set[str]:
    """What identifies the holder of ``url``: the URL, and its path and query, where API keys
    and webhook tokens are."""
    if not url:
        return set()
    try:
        parts = urllib.parse.urlsplit(url)
    except ValueError:
        return {url}
    # Short path parts such as `v1` identify nobody.
    named = {part for part in (*parts.path.split("/"), parts.query) if len(part) >= 8}
    return {url, *named, *filter(None, (parts.username, parts.password))}


class R2Settings:
    """Object storage settings. Never printable: neither ``repr`` nor errors show a value."""

    def __init__(self, values: dict[str, str]) -> None:
        self._values = values
        try:
            host = urllib.parse.urlsplit(values["R2_ENDPOINT_URL"]).hostname or ""
        except ValueError:
            host = ""
        require(bool(host), "R2_ENDPOINT_URL is not a URL")
        self.secrets = {*values.values(), host, host.split(".")[0]}

    def __repr__(self) -> str:
        return "R2Settings(<redacted>)"

    @property
    def bucket(self) -> str:
        return self._values["R2_BUCKET"]

    def redact(self, text: str) -> str:
        return redact(text, self.secrets)

    def rclone_environ(self) -> dict[str, str]:
        """Environment for ``rclone``: a remote named ``r2`` that exists only in this process.

        Ambient ``RCLONE_*`` variables are dropped so they cannot redirect or alter transfers.
        """
        environ = {k: v for k, v in scrubbed_environ().items() if not k.startswith("RCLONE_")}
        environ.update(
            RCLONE_CONFIG=os.devnull,
            RCLONE_CONFIG_R2_TYPE="s3",
            RCLONE_CONFIG_R2_PROVIDER="Cloudflare",
            RCLONE_CONFIG_R2_REGION="auto",
            RCLONE_CONFIG_R2_NO_CHECK_BUCKET="true",
            # R2 answers an upload with a version id, and rclone 1.60 then sends a HEAD with
            # `?versionId=` for the object, which R2 refuses with 501 NotImplemented. That HEAD
            # only confirms the size, which `Publisher.verify_objects` checks for every object
            # before the manifest lists it.
            RCLONE_CONFIG_R2_NO_HEAD="true",
            RCLONE_CONFIG_R2_ENDPOINT=self._values["R2_ENDPOINT_URL"],
            RCLONE_CONFIG_R2_ACCESS_KEY_ID=self._values["R2_ACCESS_KEY_ID"],
            RCLONE_CONFIG_R2_SECRET_ACCESS_KEY=self._values["R2_SECRET_ACCESS_KEY"],
        )
        return environ


def load_r2_env(path: Optional[Path], environ: dict[str, str]) -> R2Settings:
    """Load the ``R2_*`` settings from ``path``, falling back to ``environ`` per variable."""
    values = {name: environ[name] for name in R2_VARIABLES if environ.get(name)}
    if path is not None:
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as exc:
            raise PublishError(f"cannot read --r2-env file: {type(exc).__name__}") from None
        parsed = parse_env_text(text)
        values.update({name: parsed[name] for name in R2_VARIABLES if parsed.get(name)})
    missing = [name for name in R2_VARIABLES if name not in values]
    require(not missing, f"missing R2 settings: {', '.join(missing)}")
    return R2Settings(values)


def scrubbed_environ() -> dict[str, str]:
    """This process's environment without the secrets child processes have no use for."""
    hidden = (*R2_VARIABLES, RPC_VARIABLE, *MAKE_VARIABLES)
    return {
        k: v for k, v in os.environ.items() if k not in hidden and not k.startswith(SLACK_VARIABLE)
    }


class RedactingParser(argparse.ArgumentParser):
    """Keeps URLs out of its error messages, which quote what is on the command line."""

    def error(self, message: str) -> NoReturn:
        super().error(re.sub(r"[^\s'\"]*://\S*", "<redacted>", message))


# ---------------------------------------------------------------------------
# Manifest validation
# ---------------------------------------------------------------------------

_HASH = re.compile(r"0x[0-9a-fA-F]{64}")
_SHA256 = re.compile(r"[0-9a-fA-F]{64}")


def _unique_members(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    members = dict(pairs)
    require(len(members) == len(pairs), "manifest JSON repeats an object member")
    return members


def parse_manifest(raw: bytes) -> Manifest:
    require(len(raw) <= MAX_MANIFEST_BYTES, "manifest exceeds the client's 64 MiB limit")
    try:
        manifest = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_members)
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise PublishError(f"manifest is not valid JSON: {exc}") from None
    require(isinstance(manifest, dict), "manifest is not a JSON object")
    return manifest


def _uint(entry: dict[str, Any], name: str, label: str) -> int:
    value = entry.get(name)
    if type(value) is not int or not 0 <= value < 2**64:
        raise PublishError(f"{label}: {name} is not an unsigned integer: {value!r}")
    return value


def _hash(entry: dict[str, Any], name: str, label: str) -> str:
    value = entry.get(name)
    if not isinstance(value, str) or _HASH.fullmatch(value) is None:
        raise PublishError(f"{label}: {name} is not a 32-byte hash: {value!r}")
    return value.lower()


def _entries(manifest: Manifest, name: str) -> list[dict[str, Any]]:
    entries = manifest.get(name, [])
    require(
        isinstance(entries, list) and all(isinstance(entry, dict) for entry in entries),
        f"manifest {name} is not a list of objects",
    )
    return entries


def _check_object(entry: Any, label: str, seen: set[str]) -> None:
    """Check one downloadable object: a safe unique key, a SHA-256 digest and a size."""
    require(isinstance(entry, dict), f"{label}: not an object")
    key = entry.get("key")
    require(
        isinstance(key, str)
        and bool(key)
        and ".." not in key
        and "\\" not in key
        and all(ch.isprintable() and not ch.isspace() for ch in key),
        f"{label}: unsafe object key {key!r}",
    )
    require(key not in seen, f"{label}: duplicate object key {key!r}")
    seen.add(key)
    digest = entry.get("sha256")
    require(
        isinstance(digest, str) and _SHA256.fullmatch(digest) is not None,
        f"{label}: invalid SHA-256 digest {digest!r}",
    )
    require(_uint(entry, "size_bytes", label) > 0, f"{label}: zero-byte object {key!r}")


def _identity(entry: dict[str, Any], label: str) -> tuple[str, str]:
    return _hash(entry, "block_hash", label), _hash(entry, "state_root", label)


def check_history_segment(segment: dict[str, Any], seen: set[str]) -> None:
    label = f"history segment {segment.get('id')!r}"
    for name in ("id", "fork"):
        require(
            isinstance(segment.get(name), str) and bool(segment[name]), f"{label}: missing {name}"
        )
    start, end = _uint(segment, "from_block", label), _uint(segment, "to_block", label)
    require(start <= end, f"{label}: invalid range {start}..={end}")
    require(
        _uint(segment, "block_count", label) == end - start + 1,
        f"{label}: block_count {segment['block_count']} does not match {start}..={end}",
    )
    _uint(segment, "transaction_count", label)
    for name in ("parent_hash", "first_hash", "block_hash"):
        _hash(segment, name, label)
    require(
        segment.get("format") == HISTORY_FORMAT,
        f"{label}: unsupported format {segment.get('format')!r}",
    )
    require(
        1 <= _uint(segment, "chunk_blocks", label) <= MAX_HISTORY_CHUNK_BLOCKS,
        f"{label}: chunk_blocks out of range",
    )
    objects = ["bodies", "receipts"] + (["bals"] if segment.get("bals") is not None else [])
    for name in objects:
        _check_object(segment.get(name), f"{label} {name}", seen)
        require(isinstance(segment[name].get("codec"), str), f"{label} {name}: missing codec")


def check_history_chain(segments: list[dict[str, Any]], genesis_hash: str) -> None:
    """Check that ``segments`` cover one unbroken chain from the genesis block on."""
    if not segments:
        return
    first = segments[0]
    require(first["from_block"] == 0, f"history starts at block {first['from_block']}, not 0")
    require(
        first["first_hash"].lower() == genesis_hash, "history does not start at the genesis block"
    )
    check_history_seams(segments)


def check_history_seams(segments: list[dict[str, Any]]) -> None:
    """Check that each segment starts at the block after the previous one ends."""
    for older, newer in zip(segments, segments[1:]):
        require(
            newer["from_block"] == older["to_block"] + 1,
            f"history segment {newer['id']!r} starts at block {newer['from_block']}, "
            f"but {older['id']!r} ends at {older['to_block']}",
        )
        require(
            newer["parent_hash"].lower() == older["block_hash"].lower(),
            f"history segment {newer['id']!r} parent_hash is not the last block of {older['id']!r}",
        )


def _check_archive_chain(segments: list[dict[str, Any]], seen: set[str]) -> None:
    """Check that archive segments are contiguous.

    Unlike history, neighbours share their boundary block: a segment's database is anchored
    at the last block of the one before it.
    """
    require(bool(segments), "manifest has no archive_segments")
    require(
        len(segments) <= MAX_ARCHIVE_SEGMENTS,
        f"{len(segments)} archive segments exceed the {MAX_ARCHIVE_SEGMENTS} a client can mount; "
        "merge older segments first",
    )
    for segment in segments:
        label = f"archive segment {segment.get('key')!r}"
        _check_object(segment, label, seen)
        start, end = _uint(segment, "from_block", label), _uint(segment, "to_block", label)
        require(start < end, f"{label}: invalid range {start}..={end}")
        _identity(segment, label)
        for name in ("start_hash", "start_state_root"):
            if segment.get(name) is not None:
                _hash(segment, name, label)
        require(
            archive_layout(segment) == archive_layout(segments[0]),
            f"{label}: mode or trie_stride differs from the other segments",
        )
    for older, newer in zip(segments, segments[1:]):
        label = f"archive segment {newer['key']!r}"
        require(
            newer["from_block"] == older["to_block"],
            f"{label} starts at block {newer['from_block']}, "
            f"but {older['key']!r} ends at {older['to_block']}",
        )
        for name, end_name in (("start_hash", "block_hash"), ("start_state_root", "state_root")):
            if newer.get(name) is not None:
                require(
                    newer[name].lower() == older[end_name].lower(),
                    f"{label}: {name} does not match the end of {older['key']!r}",
                )


def archive_layout(segment: dict[str, Any]) -> tuple[Any, Any]:
    return (
        segment.get("mode", DEFAULT_ARCHIVE_MODE),
        segment.get("trie_stride", DEFAULT_TRIE_STRIDE),
    )


@dataclass(frozen=True)
class Catalog:
    """A manifest that passed every check, and the entries the next publish extends."""

    manifest: Manifest
    state: dict[str, Any]
    archive_tip: dict[str, Any]
    history_tip: Optional[dict[str, Any]]

    @property
    def state_block(self) -> int:
        return self.state["to_block"]

    @property
    def history_block(self) -> int:
        """Last block with published history, or -1 when there is none."""
        return self.history_tip["to_block"] if self.history_tip else -1


def validate_manifest(manifest: Manifest, network: str) -> Catalog:
    """Validate a whole manifest, or raise :class:`PublishError` at the first problem."""
    version = manifest.get("schema_version")
    require(
        type(version) is int and version == SCHEMA_VERSION,
        f"unsupported manifest schema_version {version!r} (expected {SCHEMA_VERSION})",
    )
    require(
        manifest.get("network") == network,
        f"manifest is for network {manifest.get('network')!r}, not {network!r}",
    )
    require(_uint(manifest, "chain_id", "manifest") > 0, "manifest chain_id is zero")
    genesis_hash = _hash(manifest, "genesis_hash", "manifest")
    forks = manifest.get("forks", {})
    require(isinstance(forks, dict), "manifest forks is not an object")
    for name in forks:
        _uint(forks, name, "manifest forks")

    seen: set[str] = set()
    archive = sorted(
        _entries(manifest, "archive_segments"),
        key=lambda entry: _uint(entry, "from_block", "archive segment"),
    )
    _check_archive_chain(archive, seen)

    files = {}
    for name in ("state_snapshots", "bootstraps", "checkpoints"):
        files[name] = _entries(manifest, name)
        for entry in files[name]:
            label = f"{name} entry {entry.get('key')!r}"
            _check_object(entry, label, seen)
            _uint(entry, "to_block", label)
            _identity(entry, label)
    for entry in files["bootstraps"]:
        _uint(entry, "from_block", f"bootstraps entry {entry['key']!r}")

    require(bool(files["state_snapshots"]), "manifest has no state_snapshots")
    durable = max(entry["to_block"] for entry in files["state_snapshots"])

    def only(name: str, marker: str) -> dict[str, Any]:
        found = [e for e in files[name] if e["to_block"] == durable and marker in e["key"]]
        require(
            len(found) == 1,
            f"expected one {marker or 'bootstrap'} entry in {name} at block {durable}, "
            f"found {len(found)}",
        )
        return found[0]

    state = only("state_snapshots", "ethrexdb.dat")
    tip = archive[-1]
    require(
        tip["to_block"] == durable,
        f"archive segments end at block {tip['to_block']}, but the state is at {durable}",
    )
    for entry in (only("state_snapshots", "ethrexdb-code"), only("bootstraps", ""), tip):
        require(
            _identity(entry, entry["key"]) == _identity(state, state["key"]),
            f"{entry['key']!r} and {state['key']!r} are not for the same block",
        )

    history = sorted(
        _entries(manifest, "chain_history_segments"),
        key=lambda entry: _uint(entry, "from_block", "history segment"),
    )
    for segment in history:
        check_history_segment(segment, seen)
    ids = [segment["id"] for segment in history]
    require(len(set(ids)) == len(ids), "manifest repeats a history segment id")
    check_history_chain(history, genesis_hash)
    if history and history[-1]["to_block"] >= durable:
        # A client restores history up to the block of the state it downloads, so a segment has
        # to end exactly there.
        at_state = [segment for segment in history if segment["to_block"] == durable]
        require(bool(at_state), f"no history segment ends at the state's block {durable}")
        require(
            at_state[0]["block_hash"].lower() == state["block_hash"].lower(),
            f"history and state disagree on the hash of block {durable}",
        )
    return Catalog(manifest, state, tip, history[-1] if history else None)


# ---------------------------------------------------------------------------
# Building the next manifest
# ---------------------------------------------------------------------------


def partition_history(
    first: int, last: int, segment_blocks: int, cuts: Iterable[int]
) -> list[tuple[int, int]]:
    """Split ``first..=last`` into inclusive ranges of at most ``segment_blocks`` blocks.

    A range also ends at every block of ``cuts`` inside the interval.
    """
    require(segment_blocks > 0, "--history-segment-blocks must be positive")
    ends = sorted({cut for cut in cuts if first <= cut < last} | {last})
    ranges = []
    start = first
    for end in ends:
        while start <= end:
            stop = min(start + segment_blocks - 1, end)
            ranges.append((start, stop))
            start = stop + 1
    return ranges


def fork_at(catalog: Catalog, block: int) -> str:
    """Name of the newest fork active at ``block``, as a label for a history segment.

    Several names can share an activation block; the previous segment's name wins if it is
    one of them.
    """
    active = {n: b for n, b in catalog.manifest.get("forks", {}).items() if b <= block}
    previous = catalog.history_tip["fork"] if catalog.history_tip else None
    if not active:
        return previous or catalog.manifest["network"]
    newest = max(active.values())
    names = sorted(name for name, start in active.items() if start == newest)
    return previous if previous in names else names[0]


@dataclass
class StateEntries:
    """Manifest entries of one full publish."""

    dat: dict[str, Any]
    code: dict[str, Any]
    bootstrap: dict[str, Any]
    archive: dict[str, Any]


def build_next_manifest(
    base: Catalog,
    history: list[dict[str, Any]],
    state: Optional[StateEntries],
    now: datetime,
) -> Catalog:
    """Append to ``base`` and validate the result as a whole."""
    manifest = copy.deepcopy(base.manifest)
    if history:
        manifest.setdefault("chain_history_segments", []).extend(copy.deepcopy(history))
    if state is not None:
        manifest["archive_segments"].append(state.archive)
        manifest["state_snapshots"] = [state.dat, state.code]
        manifest["bootstraps"] = [state.bootstrap]
    manifest["updated_at"] = iso_seconds(now)
    following = validate_manifest(manifest, base.manifest["network"])
    check_only_appended(base.manifest, manifest, replaces_state=state is not None)
    return following


def check_only_appended(old: Manifest, new: Manifest, replaces_state: bool) -> None:
    """Check that ``new`` keeps everything ``old`` published, in the same order."""
    refreshed = {"updated_at"}
    if replaces_state:
        refreshed |= {"state_snapshots", "bootstraps"}
    for name, value in old.items():
        if name in refreshed:
            continue
        kept = new.get(name)
        if name in ("archive_segments", "chain_history_segments"):
            kept = kept[: len(value)] if isinstance(kept, list) else None
        require(kept == value, f"refusing to publish: existing {name} would change")


# ---------------------------------------------------------------------------
# Object storage and the public endpoint
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class RemoteObject:
    size: int
    uploaded_at: datetime


def parse_rfc3339(text: str) -> datetime:
    moment = datetime.fromisoformat(re.sub(r"\.\d+", "", text).replace("Z", "+00:00"))
    return moment if moment.tzinfo else moment.replace(tzinfo=timezone.utc)


class RcloneStore:
    """Bucket access through ``rclone``, which gets its credentials from its environment."""

    def __init__(self, settings: R2Settings, binary: str) -> None:
        self.settings = settings
        self._binary = binary
        self._environ = settings.rclone_environ()

    def _run(self, action: str, *args: str) -> bytes:
        try:
            done = subprocess.run(
                [self._binary, *args], env=self._environ, capture_output=True, check=False
            )
        except OSError as exc:
            raise PublishError(f"cannot run rclone: {exc.strerror}") from None
        if done.returncode != 0:
            detail = self.settings.redact(done.stderr.decode("utf-8", "replace")).strip()
            raise PublishError(f"rclone failed to {action} (rc={done.returncode}): {detail[-600:]}")
        return done.stdout

    def _path(self, key: str) -> str:
        return f"r2:{self.settings.bucket}/{key}"

    def get(self, key: str) -> bytes:
        data = self._run(f"read {key}", "cat", self._path(key))
        # rclone lists a missing object as an empty directory and exits with success.
        require(bool(data), f"object {key} is missing or empty")
        return data

    def put(self, source: Path, key: str, cache_control: str, content_type: str) -> None:
        self._run(
            f"upload {key}",
            "copyto",
            str(source),
            self._path(key),
            "--ignore-times",
            "--s3-chunk-size=64M",
            "--s3-upload-concurrency=8",
            f"--header-upload=Cache-Control: {cache_control}",
            f"--header-upload=Content-Type: {content_type}",
        )

    def list(self, prefix: str) -> dict[str, RemoteObject]:
        # The server's time is when the object was uploaded. By default rclone reports the
        # source file's own modification time, which can be much older.
        raw = self._run(
            f"list {prefix}",
            "lsjson",
            self._path(prefix),
            "--recursive",
            "--files-only",
            "--no-mimetype",
            "--fast-list",
            "--use-server-modtime",
        )
        return {
            f"{prefix}/{item['Path']}": RemoteObject(item["Size"], parse_rfc3339(item["ModTime"]))
            for item in json.loads(raw)
        }

    def delete(self, key: str) -> None:
        self._run(f"delete {key}", "deletefile", self._path(key))


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_args: Any, **_kwargs: Any) -> None:
        return None


def start_thread(target: Callable[[], None]) -> None:
    """Run ``target`` in a thread that takes no signals: one goes to any thread that does not
    block it, and :func:`signals_held` only does so in the thread that calls it."""
    held = signal.pthread_sigmask(signal.SIG_BLOCK, signal.valid_signals())
    try:
        threading.Thread(target=target, daemon=True).start()
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, held)


def read_answer(request: urllib.request.Request, limit: int, timeout: float) -> bytes:
    """The body of the answer to ``request``. A redirect is a failure, and so is an answer of more
    than ``limit`` bytes, or one that is not here whole ``timeout`` seconds from now."""
    done: queue.SimpleQueue[Any] = queue.SimpleQueue()

    def exchange() -> None:
        try:
            with urllib.request.build_opener(_NoRedirect).open(request, timeout=timeout) as answer:
                done.put(answer.read(limit + 1))
        except Exception as exc:  # Raised below, in the thread that asked.
            done.put(exc)

    # The timeout of a socket starts again with every byte, so a slow server could go on forever.
    start_thread(exchange)
    try:
        body = done.get(timeout=timeout)
    except queue.Empty:
        raise TimeoutError(f"no whole answer in {timeout} seconds") from None
    if isinstance(body, Exception):
        raise body
    if len(body) > limit:
        raise RuntimeError(f"the answer is over {limit} bytes")
    return body


class PublicEndpoint:
    """The URL clients download from. Redirects count as failures."""

    def __init__(self, base_url: str, timeout: float) -> None:
        self._base = check_public_base_url(base_url)
        self._timeout = timeout
        self._opener = urllib.request.build_opener(_NoRedirect)

    def _open(self, method: str, key: str) -> Any:
        request = urllib.request.Request(
            f"{self._base}/{urllib.parse.quote(key, safe='/')}",
            method=method,
            headers={
                "User-Agent": "ethrex-snapshot-publisher/1.0",
                "Accept-Encoding": "identity",
            },
        )
        return self._opener.open(request, timeout=self._timeout)

    def head(self, key: str) -> tuple[int, Optional[int]]:
        """HTTP status and ``Content-Length`` of ``key``. Status 0 means no response."""
        try:
            with self._open("HEAD", key) as response:
                length = response.headers.get("Content-Length")
                return response.status, int(length) if length and length.isdigit() else None
        except urllib.error.HTTPError as exc:
            return exc.code, None
        except HTTP_FAILURES:
            return 0, None

    def get(self, key: str) -> bytes:
        try:
            with self._open("GET", key) as response:
                return response.read(MAX_MANIFEST_BYTES + 1)
        except HTTP_FAILURES as exc:
            raise PublishError(f"cannot download {key}: {exc}") from None


def check_public_base_url(url: str) -> str:
    """Return ``url`` without a trailing slash if clients can resolve bucket keys against it."""
    parts = urllib.parse.urlsplit(url)
    local = parts.hostname in ("localhost", "127.0.0.1", "::1")
    require(
        parts.scheme == "https" or (parts.scheme == "http" and local),
        "--public-base-url must be an https:// URL",
    )
    # The client joins keys that start with the network name to the URL's origin.
    require(
        bool(parts.hostname) and parts.path in ("", "/") and not parts.query and not parts.fragment,
        "--public-base-url must be an origin without a path",
    )
    return url.rstrip("/")


# ---------------------------------------------------------------------------
# Local artifacts
# ---------------------------------------------------------------------------


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(8 * 1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def _fingerprint(path: Path) -> tuple[int, int, int]:
    info = path.stat()
    return info.st_ino, info.st_size, info.st_mtime_ns


@contextlib.contextmanager
def unchanged(files: Iterable[Path]) -> Iterator[None]:
    """Fail if any of ``files`` is modified while the body reads them."""
    watched = {path: _fingerprint(path) for path in files}
    yield
    for path, before in watched.items():
        require(
            path.exists() and _fingerprint(path) == before, f"{path} changed while it was packed"
        )


def compress_file(source: Path, target: Path, level: int) -> None:
    with unchanged([source]):
        command = ["zstd", "-T0", f"-{level}", "-q", "-f", "-o", str(target), str(source)]
        done = subprocess.run(command, env=scrubbed_environ(), capture_output=True, check=False)
    detail = done.stderr.decode(errors="replace").strip()
    require(done.returncode == 0, f"zstd failed on {source}: {detail}")


def compress_tar(members: list[Path], target: Path, level: int) -> None:
    """Pack ``members`` flat into a ``.tar.zst``.

    Every member becomes a plain file entry, since the client's extractor refuses links and
    sparse entries. Owners, modes and times are fixed so equal inputs give equal archives.
    """
    command = ["zstd", "-T0", f"-{level}", "-q", "-f", "-o", str(target)]
    with unchanged(members), tempfile.TemporaryFile() as errors:
        packer = subprocess.Popen(
            command, env=scrubbed_environ(), stdin=subprocess.PIPE, stderr=errors
        )
        failure: Optional[OSError] = None
        try:
            with tarfile.open(
                fileobj=packer.stdin, mode="w|", format=tarfile.PAX_FORMAT, bufsize=1 << 20
            ) as tar:
                for path in members:
                    entry = tarfile.TarInfo(path.name)
                    entry.size = path.stat().st_size
                    entry.mode = 0o644
                    with path.open("rb") as handle:
                        tar.addfile(entry, handle)
        except OSError as exc:
            failure = exc
        with contextlib.suppress(OSError):
            packer.stdin.close()
        code = packer.wait()
        errors.seek(0)
        detail = errors.read().decode(errors="replace").strip()
    require(code == 0, f"zstd failed on {target.name}: {detail}")
    require(failure is None, f"cannot pack {target.name}: {failure}")


def check_zstd(path: Path) -> None:
    done = subprocess.run(
        ["zstd", "-t", "-q", str(path)], env=scrubbed_environ(), capture_output=True, check=False
    )
    require(done.returncode == 0, f"zstd -t rejected {path.name}")


_ROCKSDB_FILE = re.compile(r"CURRENT|IDENTITY|MANIFEST-\d+|OPTIONS-\d+|\d+\.(?:sst|log|blob)")
_ROCKSDB_SKIPPED = re.compile(r"LOCK|LOG|LOG\.old\.\d+|\d+\.dbtmp|OPTIONS-\d+\.dbtmp")
# Entries of a writable archive that a mounted segment never reads: older mounted segments,
# bulk-ingest scratch, and the records that undo a commit the main database did not finish.
_ARCHIVE_SKIPPED = re.compile(r"segments|segments\.json|\.ingest_tmp|pending_rollback\..+")
_CODE_FILES = ("ethrexdb.code", "ethrexdb.code.cidx")


def rocksdb_members(
    directory: Path, extra: tuple[str, ...] = (), skipped: re.Pattern[str] = _ROCKSDB_SKIPPED
) -> list[Path]:
    """Files of a closed RocksDB directory plus those named in ``extra``, minus ``skipped``.

    An unknown name is an error: leaving it out could publish an incomplete database.
    """
    members = []
    for path in sorted(directory.iterdir()):
        if skipped.fullmatch(path.name) or _ROCKSDB_SKIPPED.fullmatch(path.name):
            continue
        known = path.name in extra or _ROCKSDB_FILE.fullmatch(path.name)
        require(
            bool(known) and path.is_file() and not path.is_symlink(),
            f"unexpected entry {path.name!r} in {directory}",
        )
        members.append(path)
    names = {path.name for path in members}
    missing = {"CURRENT", *extra} - names
    require(not missing, f"{directory} is missing {', '.join(sorted(missing))}")
    return members


@dataclass(frozen=True)
class Artifact:
    """A verified local file waiting to be uploaded under ``key``.

    ``has_sidecar`` is false for history objects, whose name already is their digest.
    """

    key: str
    path: Path
    size: int
    sha256: str
    has_sidecar: bool

    def sidecar_bytes(self) -> bytes:
        return f"{self.sha256}  {self.key.rsplit('/', 1)[-1]}\n".encode()


def staging_dir(work_dir: Path, network: str, block: int, block_hash: str) -> Path:
    # Keyed by hash, so files left by an earlier run are never reused for another chain.
    return work_dir / f"{network}-{block}-{block_hash[2:14]}"


def abandoned_staging(work_dir: Path, network: str, history_block: int) -> dict[Path, int]:
    """Staging directories, with their blocks, that are of no use to a full publish of a later
    block or to any run after it.

    A full publish targets the node's durable block, which only moves forward, so what an
    earlier one packed is never asked for again. History alone can still be published at any
    block past the published history, so exports of nothing else count only up to there.
    """
    name = re.compile(re.escape(network) + r"-(0|[1-9][0-9]*)-[0-9a-f]{12}")
    found = {}
    for path in sorted(work_dir.iterdir()) if work_dir.is_dir() else ():
        match = name.fullmatch(path.name)
        if match is None or not _is_real_dir(path):
            continue
        block = int(match.group(1))
        # The bootstrap is the first thing that only a full publish exports.
        if block <= history_block or any(path.glob("bootstrap*")):
            if not (path / KEPT_MARKER).exists():
                found[path] = block
    return found


def remove_abandoned_staging(
    args: argparse.Namespace, target: int, history_block: int, current: Path, log: Log
) -> None:
    for path, block in abandoned_staging(args.work_dir, args.network, history_block).items():
        if block <= target and path != current:
            log(f"deleting {path}, left by an earlier run")
            shutil.rmtree(path)


def used_bytes(path: Path) -> int:
    """Bytes ``path`` takes up, with everything in it if it is a directory. Holes in a file do
    not count, and neither does a file that a running node deletes meanwhile."""
    with contextlib.suppress(FileNotFoundError):
        info = path.lstat()
        if stat.S_ISDIR(info.st_mode):
            return sum(used_bytes(child) for child in path.iterdir())
        return min(info.st_size, info.st_blocks * 512)
    return 0


def sync_to_disk(path: Path) -> None:
    """Make a file, or the names in a directory, survive a power loss."""
    descriptor = os.open(path, os.O_RDONLY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


class Staging:
    """Directory holding the artifacts of one target block.

    An artifact gets its final name and its digest file only once it is complete, so a run that
    resumes after a crash can reuse it. Rebuilding would give different bytes for the same
    immutable key.
    """

    def __init__(self, directory: Path, log: Log) -> None:
        self.directory = directory
        self._log = log
        directory.mkdir(parents=True, exist_ok=True)

    def build(self, key: str, make: Callable[[Path], None]) -> Artifact:
        name = key.rsplit("/", 1)[-1]
        final = self.directory / name
        digest_file = self.directory / (name + SIDECAR_SUFFIX)
        if final.is_file() and digest_file.is_file():
            digest = sha256_file(final)
            if digest_file.read_text(encoding="utf-8").split()[:1] == [digest]:
                self._log(f"reusing {name}")
                return Artifact(key, final, final.stat().st_size, digest, True)
        digest_file.unlink(missing_ok=True)
        partial = self.directory / f".partial-{name}"
        make(partial)
        digest = sha256_file(partial)
        # On disk, with what `make` left beside it, before the digest file declares it complete,
        # and that one before the artifact can be uploaded.
        sync_to_disk(partial)
        os.replace(partial, final)
        sync_to_disk(self.directory)
        artifact = Artifact(key, final, final.stat().st_size, digest, True)
        digest_file.write_bytes(artifact.sidecar_bytes())
        sync_to_disk(digest_file)
        sync_to_disk(self.directory)
        self._log(f"built {name} ({human_bytes(artifact.size)})")
        return artifact


# ---------------------------------------------------------------------------
# Exports from a stopped node
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ArchiveStats:
    """What ``ethrex archive stats`` reports about a data directory."""

    mode: str
    trie_stride: Optional[int]
    lowest: Optional[int]
    highest: Optional[int]
    pivot_block: Optional[int]
    pivot_hash: Optional[str]
    pivot_root: Optional[str]
    has_mounted_segments: bool
    durable_block: Optional[int]


def parse_stats(text: str) -> ArchiveStats:
    def find(pattern: str) -> Optional[re.Match[str]]:
        return re.search(pattern, text, re.MULTILINE)

    mode = find(r"^mode +(\S+)$")
    require(mode is not None, "cannot read the archive mode from `ethrex archive stats`")
    stride = find(r"^trie stride +(\d+) blocks$")
    blocks = find(r"^archived blocks +(\d+)\.\.=(\d+)$")
    empty = find(r"^archived blocks +none yet; serves from block (\d+)$")
    lowest = blocks or empty
    pivot = find(r"^pivot base +(\d+) \((0x[0-9a-f]{64}), state (0x[0-9a-f]{64})\)$")
    durable = find(r"^disk edge block +(\d+)$")
    return ArchiveStats(
        mode=mode.group(1),
        trie_stride=int(stride.group(1)) if stride else None,
        lowest=int(lowest.group(1)) if lowest else None,
        highest=int(blocks.group(2)) if blocks else None,
        pivot_block=int(pivot.group(1)) if pivot else None,
        pivot_hash=pivot.group(2) if pivot else None,
        pivot_root=pivot.group(3) if pivot else None,
        has_mounted_segments=find(r"^mounted segments \d+$") is not None,
        durable_block=int(durable.group(1)) if durable else None,
    )


def check_archive_delta(stats: ArchiveStats, tip: dict[str, Any], target: Optional[int]) -> None:
    """Check that the archive covers exactly ``tip['to_block']..=target``, or that it starts at
    ``tip['to_block']`` and holds no block yet if ``target`` is ``None``.

    A client mounts the segment only if the database itself starts at the block the previous
    segment ends at, with the same hash and state root, and ends at the target.
    """
    mode, stride = archive_layout(tip)
    require(stats.mode == mode, f"archive mode is {stats.mode!r}, the catalog's is {mode!r}")
    if mode == "sparse":
        require(
            stats.trie_stride == stride,
            f"archive trie stride is {stats.trie_stride}, the catalog's is {stride}",
        )
    # With mounted segments, the lowest archived block is the oldest segment's.
    start = stats.pivot_block if stats.has_mounted_segments else stats.lowest
    require(
        start == stats.pivot_block == tip["to_block"],
        f"the archive starts at block {start} (pivot {stats.pivot_block}), but the published "
        f"segments end at {tip['to_block']}. Anchor a new archive with `ethrex archive "
        "anchor-pivot` after each full publish, or pass one with --archive-delta-dir. A node that "
        "has moved on without one has to be restored from the catalog, in an empty data directory, "
        "with `ethrex archive snapshot-sync --state-only`",
    )
    require(
        (stats.pivot_hash, stats.pivot_root)
        == (tip["block_hash"].lower(), tip["state_root"].lower()),
        f"the archive is anchored to a different block {tip['to_block']} than the catalog's",
    )
    require(
        stats.highest == target,
        f"the archive ends at block {stats.highest}, not {target}"
        if target is not None
        else f"the archive already holds blocks up to {stats.highest}",
    )


@contextlib.contextmanager
def datadir_lock(datadir: Path) -> Iterator[None]:
    """Hold the lock a running ethrex node holds on its data directory."""
    handle = os.open(datadir / ".ethrex_datadir.lock", os.O_RDWR | os.O_CREAT, 0o644)
    try:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise PublishError(f"{datadir} is in use by an ethrex process; stop it") from None
        yield
    finally:
        os.close(handle)


def check_state_files(datadir: Path) -> None:
    """Check that the state and the bytecode are complete in the files a client restores."""
    require((datadir / "ethrexdb.dat").is_file(), f"{datadir} has no ethrexdb.dat")
    # Without this file the bytecode may be in a slab outside the datadir, which only the
    # database's own metadata names. Publishing would then lose contract code.
    require(
        (datadir / "ethrexdb.code").is_file(),
        f"{datadir} has no ethrexdb.code; publishing state needs a node that runs with "
        "`code_slab = true` under [storage.ethrexdb] and the default slab path",
    )
    pending = sorted(
        path.name
        for path in datadir.iterdir()
        if path.name.startswith("ethrexdb.dat.drun.") or path.name == "ethrexdb.pivot_manifest"
    )
    require(
        not pending,
        f"part of the durable state is outside ethrexdb.dat ({', '.join(pending[:3])}); "
        "restart the node with ETHREXDB_MAX_DELTA_RUNS=0 until those files are gone",
    )


def _is_real_dir(path: Path) -> bool:
    return path.is_dir() and not path.is_symlink()


class EthrexNode:
    """Exports from the data directory of a stopped node, through the ``ethrex`` binary."""

    def __init__(self, args: argparse.Namespace, log: Log) -> None:
        self._binary = args.ethrex_bin
        self._network = args.network
        self._base = args.datadir
        self._datadir = args.datadir / args.network
        self._archive = args.archive_delta_dir or self._datadir / "archive"
        self._level = args.zstd_level
        self._log = log

    def _run(self, command: str, *args: str) -> str:
        argv = [str(self._binary), "archive", command, "--network", self._network]
        argv += ["--datadir", str(self._base), "--storage-backend", "ethrexdb", *args]
        try:
            done = subprocess.run(
                argv,
                env=scrubbed_environ(),
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                check=False,
            )
        except OSError as exc:
            raise PublishError(f"cannot run {self._binary}: {exc.strerror}") from None
        output = done.stdout.decode("utf-8", "replace")
        if done.returncode != 0:
            tail = "\n".join(output.strip().splitlines()[-8:])
            raise PublishError(f"`ethrex archive {command}` failed (rc={done.returncode}):\n{tail}")
        return output

    def stats(self) -> ArchiveStats:
        # An existing archive keeps the mode and stride it was created with.
        return parse_stats(
            self._run("stats", "--archive", "--archive.datadir", str(self._archive))
        )

    def export_history(
        self, start: int, end: int, output: Path, manifest_out: Path, prefix: str, fork: str
    ) -> None:
        self._run(
            "export-history",
            "--from-block",
            str(start),
            "--to-block",
            str(end),
            "--output",
            str(output),
            "--manifest-out",
            str(manifest_out),
            "--key-prefix",
            prefix,
            "--fork-label",
            fork,
        )

    def pack_bootstrap(self, block: int, block_hash: str, target: Path) -> None:
        directory = target.parent / "bootstrap"
        shutil.rmtree(directory, ignore_errors=True)
        self._run(
            "export-bootstrap",
            "--block",
            str(block),
            "--expected-hash",
            block_hash,
            "--output",
            str(directory),
        )
        extra = ("bootstrap_meta.json", "metadata.json")
        compress_tar(rocksdb_members(directory, extra), target, self._level)
        check_zstd(target)
        metadata = target.parent / "bootstrap_meta.json"
        shutil.copyfile(directory / metadata.name, metadata)
        sync_to_disk(metadata)
        shutil.rmtree(directory)

    def locked(self) -> contextlib.AbstractContextManager[None]:
        return datadir_lock(self._datadir)

    def pack_state(self, target: Path) -> None:
        check_state_files(self._datadir)
        compress_file(self._datadir / "ethrexdb.dat", target, self._level)
        check_zstd(target)

    def pack_code(self, target: Path) -> None:
        check_state_files(self._datadir)
        files = [self._datadir / name for name in _CODE_FILES if (self._datadir / name).is_file()]
        compress_tar(files, target, self._level)
        check_zstd(target)

    def pack_archive(self, target: Path) -> None:
        members = rocksdb_members(self._archive, skipped=_ARCHIVE_SKIPPED)
        compress_tar(members, target, self._level)
        check_zstd(target)

    def export_size(self) -> int:
        """Bytes taken up by the files a full publish packs. The node can be running."""
        for name in ("ethrexdb.dat", "ethrexdb.code"):
            require((self._datadir / name).is_file(), f"{self._datadir} has no {name}")
        files = [self._datadir / name for name in ("ethrexdb.dat", *_CODE_FILES)]
        if self._archive.is_dir():
            files += [p for p in self._archive.iterdir() if not _ARCHIVE_SKIPPED.fullmatch(p.name)]
        else:
            # A swap that stopped halfway leaves none, and needs no space to be finished.
            require(_is_real_dir(self._sibling("next")), f"there is no archive at {self._archive}")
        return sum(map(used_bytes, files))

    @property
    def archive_parent(self) -> Path:
        """The directory that holds the archive, the next one and the replaced ones."""
        return self._archive.parent

    def _sibling(self, suffix: str) -> Path:
        return self._archive.with_name(f"{self._archive.name}.{suffix}")

    def check_next_paths(self, block: int) -> None:
        """Check that the names a swap at ``block`` uses are free. ``archive.next`` may be left
        from a run that stopped before its swap: it is built again."""
        following, kept = self._sibling("next"), self._sibling(f"published-{block}")
        require(not os.path.lexists(kept), f"{kept} already exists; move it away")
        require(
            not os.path.lexists(following) or _is_real_dir(following),
            f"{following} is not a directory; move it away",
        )

    def build_next(self, entry: dict[str, Any]) -> None:
        """Build an archive that starts where the archive segment ``entry`` ends, which has to
        be the durable block. The current archive stays in place."""
        following = self._sibling("next")
        self.check_next_paths(entry["to_block"])
        mode, stride = archive_layout(entry)
        layout = ["--archive", "--archive.mode", mode, "--archive.datadir", str(following)]
        if mode == "sparse":
            layout += ["--archive.trie-stride", str(stride)]
        try:
            if following.exists():
                shutil.rmtree(following)
            self._run("anchor-pivot", *layout)
            self.check_next(entry)
        except PublishError:
            shutil.rmtree(following, ignore_errors=True)
            raise

    def check_next(self, entry: dict[str, Any]) -> None:
        """Check that ``archive.next`` starts at the end of ``entry`` and holds no block, and
        that the node's state is at the same block."""
        following, block = self._sibling("next"), entry["to_block"]
        stats = parse_stats(self._run("stats", "--archive", "--archive.datadir", str(following)))
        try:
            check_archive_delta(stats, entry, None)
            require(
                stats.durable_block == block, f"the node's state is at block {stats.durable_block}"
            )
        except PublishError as exc:
            raise PublishError(f"{following} is not an archive for block {block}: {exc}") from None

    def is_half_swapped(self, block: int) -> bool:
        """Whether a run can have stopped after moving the archive published at ``block`` away
        and before replacing it. Only means something while the archive cannot be read: a copy
        of a finished publish and a leftover ``archive.next`` can also be there together."""
        return _is_real_dir(self._sibling(f"published-{block}")) and _is_real_dir(
            self._sibling("next")
        )

    def install_next(self, block: int) -> Path:
        """Put ``archive.next`` in place of the archive published at ``block`` and return where
        that one is kept. Also finishes a swap that stopped halfway."""
        following, kept = self._sibling("next"), self._sibling(f"published-{block}")
        aside = kept
        if os.path.lexists(kept):
            # A node started without its archive creates an empty one, and then does not run.
            aside = self._sibling(f"unused-{block}")
        replaced = os.path.lexists(self._archive)
        try:
            if replaced:
                require(not os.path.lexists(aside), f"{aside} already exists; move it away")
                self._archive.rename(aside)
            try:
                following.rename(self._archive)
            except OSError:
                if replaced:
                    aside.rename(self._archive)
                raise
            sync_to_disk(self.archive_parent)
        except OSError as exc:
            raise PublishError(f"cannot replace {self._archive}: {exc.strerror}") from None
        return kept

    def prune_published(self, segments: list[dict[str, Any]]) -> list[Path]:
        """Delete the archives that earlier publishes replaced, except the newest one.

        Each is the local copy of the segment that ends at the block in its name. One without
        such a segment in ``segments`` is not covered by the catalog and is left alone.
        """
        name = re.compile(re.escape(self._archive.name) + r"\.published-(0|[1-9][0-9]*)")
        ends = {segment["to_block"] for segment in segments}
        copies = {}
        for path in self.archive_parent.iterdir():
            match = name.fullmatch(path.name)
            if match and int(match.group(1)) in ends and _is_real_dir(path):
                copies[int(match.group(1))] = path
        old = [copies[block] for block in sorted(copies)[:-1]]
        for path in old:
            shutil.rmtree(path)
        return old


# ---------------------------------------------------------------------------
# Reference RPC
# ---------------------------------------------------------------------------


def rpc_block(url: str, tag: str) -> tuple[int, str]:
    """Number and hash of a block. Errors never show ``url``, which can hold an API key."""
    payload = {"jsonrpc": "2.0", "id": 1, "method": "eth_getBlockByNumber", "params": [tag, False]}
    try:
        request = urllib.request.Request(
            url,
            data=json.dumps(payload).encode(),
            headers={
                "Content-Type": "application/json",
                "User-Agent": "ethrex-snapshot-publisher/1.0",
            },
        )
        block = json.loads(read_answer(request, MAX_RPC_BYTES, 60)).get("result")
        return int(block["number"], 16), _hash(block, "hash", f"RPC block {tag}")
    except (*HTTP_FAILURES, RuntimeError, ValueError, KeyError, TypeError, AttributeError) as exc:
        raise PublishError(f"--rpc-url returned no block {tag}: {type(exc).__name__}") from None


# ---------------------------------------------------------------------------
# Publishing
# ---------------------------------------------------------------------------


def resolve_object_key(key: str, prefix: str) -> Optional[str]:
    """Bucket key a manifest key refers to, by the client's rules. ``None`` for a full URL."""
    if "://" in key:
        return None
    trimmed = key.lstrip("/")
    root = prefix.split("/", 1)[0]
    if trimmed.startswith(prefix) or trimmed.startswith(root + "/"):
        return trimmed
    return f"{prefix}/{trimmed}"


def manifest_bytes(manifest: Manifest) -> bytes:
    return (json.dumps(manifest, indent=2) + "\n").encode()


def listed_objects(node: Any) -> Iterator[dict[str, Any]]:
    """Every JSON object with a ``key`` member anywhere in a manifest.

    Reading keys by shape instead of by section also covers sections added later.
    """
    if isinstance(node, dict):
        if isinstance(node.get("key"), str):
            yield node
        for value in node.values():
            yield from listed_objects(value)
    elif isinstance(node, list):
        for value in node:
            yield from listed_objects(value)


class Publisher:
    """Moves verified artifacts and the manifest to the bucket, in crash-safe order."""

    def __init__(
        self,
        store: Any,
        public: Any,
        prefix: str,
        network: str,
        log: Log,
        sleep: Callable[[float], None],
    ) -> None:
        self.store = store
        self.public = public
        self.prefix = prefix
        self.network = network
        self.manifest_key = f"{prefix}/manifest.json"
        self._log = log
        self._sleep = sleep

    def list_network(self) -> dict[str, RemoteObject]:
        return self.store.list(self.prefix.split("/", 1)[0])

    def _is_stored(self, artifact: Artifact, listing: dict[str, RemoteObject]) -> bool:
        remote = listing.get(artifact.key)
        if remote is None:
            return False
        same = remote.size == artifact.size
        if artifact.has_sidecar:
            sidecar = artifact.key + SIDECAR_SUFFIX
            if sidecar not in listing:
                # An earlier run stopped between the two uploads, so nothing lists the object.
                return False
            same = same and self.store.get(sidecar) == artifact.sidecar_bytes()
        require(
            same,
            f"{artifact.key} already exists with different content; immutable objects are never "
            "overwritten. Publish a later block, or delete the object if no manifest lists it",
        )
        return True

    def upload(self, artifacts: list[Artifact], workdir: Path) -> tuple[int, int]:
        """Upload what the bucket does not have yet. Returns how many objects and bytes that
        was."""
        listing = self.list_network()
        uploaded = size = 0
        for artifact in artifacts:
            if self._is_stored(artifact, listing):
                self._log(f"already uploaded: {artifact.key}")
                continue
            self._log(f"uploading {artifact.key} ({human_bytes(artifact.size)})")
            self.store.put(
                artifact.path, artifact.key, IMMUTABLE_CACHE, "application/octet-stream"
            )
            uploaded += 1
            size += artifact.size
            if artifact.has_sidecar:
                sidecar = workdir / "sidecar.tmp"
                size += sidecar.write_bytes(artifact.sidecar_bytes())
                key = artifact.key + SIDECAR_SUFFIX
                self.store.put(sidecar, key, IMMUTABLE_CACHE, "text/plain; charset=utf-8")
                uploaded += 1
        return uploaded, size

    def verify_objects(self, artifacts: list[Artifact], attempts: int = 6) -> None:
        """Check through the public URL that every object answers 200 with its exact size."""
        expected = {artifact.key: artifact.size for artifact in artifacts}
        for artifact in artifacts:
            if artifact.has_sidecar:
                expected[artifact.key + SIDECAR_SUFFIX] = len(artifact.sidecar_bytes())
        for key, size in expected.items():
            for attempt in range(1, attempts + 1):
                status, length = self.public.head(key)
                if (status, length) == (200, size):
                    break
                require(
                    attempt < attempts,
                    f"public check failed for {key}: HTTP {status}, Content-Length {length}, "
                    f"expected 200 and {size}",
                )
                self._sleep(2.0**attempt)
        self._log(f"verified {len(expected)} objects through the public URL")

    def verify_references(self, manifest: Manifest) -> None:
        """Check that every object ``manifest`` lists is in the bucket with its listed size."""
        listing = self.list_network()
        for entry in listed_objects(manifest):
            key = resolve_object_key(entry["key"], self.prefix)
            if key is None:
                continue
            remote = listing.get(key)
            require(remote is not None, f"the manifest lists {key}, which is not in the bucket")
            require(
                remote.size == entry["size_bytes"],
                f"{key} has {remote.size} bytes, the manifest lists {entry['size_bytes']}",
            )

    def swap_manifest(
        self, base_raw: bytes, base: Catalog, following: Catalog, now: datetime, workdir: Path
    ) -> str:
        """Replace the live manifest and return the key of the rollback copy.

        Returns only once the bucket itself is seen to have the new manifest.
        """
        body = manifest_bytes(following.manifest)
        validate_manifest(parse_manifest(body), self.network)

        stamp = now.strftime("%Y%m%dT%H%M%SZ")
        backup_key = f"{self.prefix}/manifests/manifest-{base.state_block}-{stamp}.json"
        backup = workdir / "previous-manifest.json"
        backup.write_bytes(base_raw)
        self.store.put(backup, backup_key, IMMUTABLE_CACHE, "application/json")
        require(self.store.get(backup_key) == base_raw, "the rollback copy did not read back")

        replacement = workdir / "manifest.json"
        replacement.write_bytes(body)
        require(
            self.store.get(self.manifest_key) == base_raw,
            "the live manifest changed during this run; another publisher is active",
        )
        failure = None
        try:
            self.store.put(replacement, self.manifest_key, MANIFEST_CACHE, "application/json")
        except PublishError as exc:
            # The upload can have reached the bucket all the same, so the bucket decides.
            failure = exc
        self._confirm_swap(base_raw, body, failure, backup_key)
        self._log(f"replaced {self.manifest_key}; rollback copy: {backup_key}")
        return backup_key

    def _confirm_swap(
        self,
        base_raw: bytes,
        body: bytes,
        failure: Optional[PublishError],
        backup_key: str,
        attempts: int = 6,
    ) -> None:
        """Return if the bucket has ``body``. Raise ``failure``, what the upload raised, if it
        still has ``base_raw``."""
        problem = ""
        for attempt in range(1, attempts + 1):
            if attempt > 1:
                self._sleep(2.0**attempt)
            try:
                live = self.store.get(self.manifest_key)
            except PublishError as exc:
                problem = str(exc)
                continue
            if live == body:
                return
            require(
                live == base_raw,
                "manifest.json is neither the one this run uploaded nor the one before it; "
                f"another publisher is active. The previous manifest is {backup_key}",
            )
            if failure is not None:
                raise failure
            problem = "the bucket still has the previous manifest"
        raise PublishError(
            "cannot tell whether manifest.json WAS replaced"
            f"{f' (the upload failed: {failure})' if failure else ''}: {problem}. Compare it with "
            f"the previous manifest, {backup_key}"
        )

    def verify_manifest(self, body: bytes, attempts: int = 31, delay: float = 10.0) -> Catalog:
        """Wait until the public URL serves exactly ``body``, then validate what it serves.

        Caches keep the previous manifest for up to a minute.
        """
        problem = ""
        for attempt in range(attempts):
            if attempt:
                self._sleep(delay)
            try:
                served = self.public.get(self.manifest_key)
            except PublishError as exc:
                problem = str(exc)
                continue
            if served == body:
                return validate_manifest(parse_manifest(served), self.network)
            problem = "the public URL still serves a different manifest"
        raise PublishError(problem)


# ---------------------------------------------------------------------------
# Garbage collection
# ---------------------------------------------------------------------------

_BACKUP_NAME = re.compile(r"manifest-\d+-(\d{8}T\d{6}Z)\.json")


def protected_keys(manifest: Manifest, prefix: str) -> set[str]:
    """Bucket keys a manifest may refer to, under every way a client could resolve them."""
    keys = set()
    for entry in listed_objects(manifest):
        key = entry["key"]
        path = urllib.parse.urlsplit(key).path if "://" in key else key
        trimmed = path.lstrip("/")
        keys |= {trimmed, f"{prefix}/{trimmed}"}
    return keys


def plan_gc(
    publisher: Publisher, active: Manifest, now: datetime, grace: timedelta
) -> tuple[list[str], int]:
    """Return the keys safe to delete and their total size.

    An object is deleted only if all of these hold:
      - it is an artifact, or an artifact's digest file, under this catalog's prefix;
      - the live manifest does not list it;
      - no manifest replaced within ``grace`` lists it, so running downloads finish;
      - no other catalog of the same network lists it;
      - it was uploaded more than ``grace`` ago, so a publish in progress is left alone.
    A manifest that has to be read but cannot be parsed stops the collection.
    """
    prefix = publisher.prefix
    listing = publisher.list_network()
    protected = protected_keys(active, prefix)
    for key, remote in listing.items():
        directory, _, name = key.rpartition("/")
        if directory.endswith("/manifests"):
            owner = directory[: -len("/manifests")]
            replaced_at = remote.uploaded_at
            named = _BACKUP_NAME.fullmatch(name)
            if named:
                stamp = datetime.strptime(named.group(1), "%Y%m%dT%H%M%SZ")
                replaced_at = max(replaced_at, stamp.replace(tzinfo=timezone.utc))
            if now - replaced_at <= grace:
                protected |= protected_keys(parse_manifest(publisher.store.get(key)), owner)
        elif name == "manifest.json":
            protected |= protected_keys(parse_manifest(publisher.store.get(key)), directory)

    doomed = []
    for key, remote in sorted(listing.items()):
        artifact = key[: -len(SIDECAR_SUFFIX)] if key.endswith(SIDECAR_SUFFIX) else key
        if (
            key.startswith(f"{prefix}/")
            and not key.startswith(f"{prefix}/manifests/")
            and artifact.endswith(ARTIFACT_SUFFIXES)
            and artifact not in protected
            and now - remote.uploaded_at > grace
        ):
            doomed.append(key)
    return doomed, sum(listing[key].size for key in doomed)


def collect_garbage(
    publisher: Publisher, now: datetime, grace: timedelta, dry_run: bool, log: Log
) -> list[str]:
    """Delete unreferenced objects and return their keys. A dry run only reports them."""
    live = publisher.store.get(publisher.manifest_key)
    active = validate_manifest(parse_manifest(live), publisher.network).manifest
    doomed, size = plan_gc(publisher, active, now, grace)
    verb = "would delete" if dry_run else "deleting"
    log(f"gc: {verb} {len(doomed)} unreferenced objects ({human_bytes(size)})")
    for key in doomed:
        log(f"gc: {verb} {key}")
    if dry_run or not doomed:
        return doomed
    require(
        publisher.store.get(publisher.manifest_key) == live,
        "gc: the live manifest changed; nothing was deleted",
    )
    for key in doomed:
        publisher.store.delete(key)
    return doomed


# ---------------------------------------------------------------------------
# A whole run
# ---------------------------------------------------------------------------


@dataclass
class Outcome:
    target: int = 0
    history_segments: int = 0
    uploaded: int = 0
    uploaded_bytes: int = 0
    backup_key: Optional[str] = None
    deleted: list[str] = field(default_factory=list)
    # Only finished what an earlier run left undone after replacing the manifest.
    resumed: bool = False
    # Steps that failed after the manifest was replaced.
    failures: list[str] = field(default_factory=list)


def resolve_target(
    args: argparse.Namespace, base: Catalog, node: Any, stats: Optional[ArchiveStats], log: Log
) -> tuple[int, Optional[str]]:
    """Choose the target block: its number, and its hash per ``--rpc-url``.

    A full publish can only target the node's durable block, which is the one its state files
    hold.
    """
    target = args.target_block
    if stats is not None:
        require(stats.durable_block is not None, "the node has no durable state")
        require(
            target in (None, stats.durable_block),
            f"--target-block is {target}, but the node's state is at block {stats.durable_block}",
        )
        target = stats.durable_block

    expected_hash = None
    if args.rpc_url:
        finalized, _ = rpc_block(args.rpc_url, "finalized")
        target = finalized if target is None else target
        require(target <= finalized, f"block {target} is not finalized yet (latest: {finalized})")
        number, expected_hash = rpc_block(args.rpc_url, hex(target))
        require(number == target, f"--rpc-url returned block {number} instead of {target}")
    else:
        log("WARNING: without --rpc-url, nothing checks that the target block is finalized")
        if target is None:
            target = node.stats().durable_block
            require(target is not None, "the node has no durable state")

    if args.mode == "full":
        require(
            target > base.state_block,
            f"target block {target} does not advance the published state ({base.state_block})",
        )
        require(
            target >= base.history_block,
            f"target block {target} is below the published history ({base.history_block}), so no "
            "history segment would end at it",
        )
    else:
        require(
            target > base.history_block,
            f"target block {target} does not advance the published history ({base.history_block})",
        )
    return target, expected_hash


def read_history_export(
    manifest_out: Path, output: Path, start: int, end: int, prefix: str
) -> tuple[dict[str, Any], list[Artifact]]:
    """Check one exported history segment against its files on disk."""
    try:
        segments = json.loads(manifest_out.read_bytes())
    except (OSError, ValueError) as exc:
        raise PublishError(f"cannot read {manifest_out.name}: {type(exc).__name__}") from None
    require(
        isinstance(segments, list) and len(segments) == 1 and isinstance(segments[0], dict),
        f"{manifest_out.name} does not hold exactly one segment",
    )
    segment = segments[0]
    check_history_segment(segment, set())
    require(
        (segment["from_block"], segment["to_block"]) == (start, end),
        f"exported blocks {segment['from_block']}..={segment['to_block']}, asked for "
        f"{start}..={end}",
    )
    artifacts = []
    for name in ("bodies", "receipts", "bals"):
        entry = segment.get(name)
        if entry is None:
            continue
        digest = entry["sha256"].lower()
        require(
            entry["key"] == f"{prefix}/{digest}.{name}",
            f"unexpected key {entry['key']!r} for the {name} of blocks {start}..={end}",
        )
        path = output / f"{digest}.{name}"
        require(path.is_file(), f"export did not write {path.name}")
        size = path.stat().st_size
        require(
            size == entry["size_bytes"],
            f"{path.name} has {size} bytes, its metadata says {entry['size_bytes']}",
        )
        require(sha256_file(path) == digest, f"{path.name} does not match its SHA-256 digest")
        artifacts.append(Artifact(entry["key"], path, size, digest, False))
    return segment, artifacts


def export_history(
    base: Catalog,
    node: Any,
    ranges: list[tuple[int, int]],
    prefix: str,
    fork_label: Optional[str],
    directory: Path,
    log: Log,
) -> tuple[list[dict[str, Any]], list[Artifact]]:
    segments, artifacts = [], []
    output = directory / "history"
    for start, end in ranges:
        manifest_out = directory / f"seg_{start}_{end}.json"

        def read() -> tuple[dict[str, Any], list[Artifact]]:
            return read_history_export(manifest_out, output, start, end, prefix)

        found = None
        if manifest_out.exists():
            with contextlib.suppress(PublishError):
                found = read()
        if found is None:
            log(f"exporting history {start}..={end}")
            fork = fork_label or fork_at(base, start)
            node.export_history(start, end, output, manifest_out, prefix, fork)
            found = read()
        else:
            log(f"reusing history {start}..={end}")
        segments.append(found[0])
        artifacts += found[1]
    check_history_seams([*filter(None, [base.history_tip]), *segments])
    return segments, artifacts


def canonical_hash(node: Any, block: int, directory: Path) -> str:
    """Hash of a block of the node's canonical chain, read by exporting only that block."""
    with tempfile.TemporaryDirectory(dir=directory) as scratch:
        manifest_out = Path(scratch) / "block.json"
        node.export_history(block, block, Path(scratch) / "block", manifest_out, "probe", "probe")
        segment, _ = read_history_export(
            manifest_out, Path(scratch) / "block", block, block, "probe"
        )
    return segment["block_hash"].lower()


def export_state(
    base: Catalog, node: Any, target: int, block_hash: str, prefix: str, staging: Staging
) -> tuple[StateEntries, list[Artifact]]:
    """Pack the bootstrap sidecar, the live state, the bytecode and the archive delta."""
    network = base.manifest["network"]
    tip = base.archive_tip
    mode, stride = archive_layout(tip)

    bootstrap = staging.build(
        f"{prefix}/bootstraps/bootstrap-{network}-00000000-{target}.tar.zst",
        lambda path: node.pack_bootstrap(target, block_hash, path),
    )
    meta = json.loads((staging.directory / "bootstrap_meta.json").read_bytes())
    state_root = _hash(meta, "state_root", "bootstrap metadata")
    expected = {
        "network": network,
        "chain_id": base.manifest["chain_id"],
        "genesis_hash": base.manifest["genesis_hash"].lower(),
        "from_block": 0,
        "to_block": target,
        "block_hash": block_hash,
        "headers_exported": target + 1,
    }
    for name, value in expected.items():
        require(
            meta.get(name) == value, f"bootstrap {name} is {meta.get(name)!r}, expected {value!r}"
        )

    with node.locked():
        dat = staging.build(f"{prefix}/state/state-v6-{target}-ethrexdb.dat.zst", node.pack_state)
        # The client finds this entry by `ethrexdb-code` in its key and extracts it as a tar.
        code = staging.build(
            f"{prefix}/state/state-v6-{target}-ethrexdb-code.tar.zst", node.pack_code
        )
        archive = staging.build(
            f"{prefix}/archive/archive-{mode}-{stride}-{tip['to_block']}-{target}.tar.zst",
            node.pack_archive,
        )

    published_at = iso_seconds(utc_now())

    def entry(artifact: Artifact, **extra: Any) -> dict[str, Any]:
        return {
            "key": artifact.key,
            "sha256": artifact.sha256,
            "size_bytes": artifact.size,
            **extra,
            "to_block": target,
            "block_hash": block_hash,
            "state_root": state_root,
            "compression": "zstd",
            "published_at": published_at,
        }

    entries = StateEntries(
        dat=entry(dat),
        code=entry(code),
        bootstrap=entry(bootstrap, from_block=0),
        archive=entry(
            archive,
            from_block=tip["to_block"],
            start_hash=tip["block_hash"],
            start_state_root=tip["state_root"],
            mode=mode,
            trie_stride=stride,
        ),
    )
    return entries, [bootstrap, dat, code, archive]


@contextlib.contextmanager
def work_dir_lock(directory: Path) -> Iterator[None]:
    directory.mkdir(parents=True, exist_ok=True)
    with (directory / ".publish.lock").open("w") as handle:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise PublishError(f"another publisher is using {directory}") from None
        yield


def nearest_dir(path: Path) -> Path:
    """``path``, or its closest parent that exists."""
    path = path.absolute()
    while not path.is_dir():
        path = path.parent
    return path


def device_of(path: Path) -> int:
    return path.stat().st_dev


def check_space(args: argparse.Namespace, node: Any, store: Any, log: Log) -> None:
    """Check that the disk has room for a publish. Changes nothing, and reads only the live
    manifest and file sizes, so the node can be running.

    How well the exports compress is unknown beforehand, so each counts as much as the files it
    is made from. What cannot be sized from the node's files is estimated from what the last
    publish needed.
    """
    raw = store.get(f"{args.r2_prefix}/manifest.json")
    base = validate_manifest(parse_manifest(raw), args.network)
    work = 0
    if args.rpc_url and base.history_tip:
        blocks = max(0, rpc_block(args.rpc_url, "finalized")[0] - base.history_block)
        size = sum(entry["size_bytes"] for entry in listed_objects(base.history_tip))
        work += size * blocks // base.history_tip["block_count"]
    else:
        log("WARNING: without --rpc-url, the estimate leaves out the chain history")
    reclaimed = 0
    if args.mode == "full":
        work += node.export_size()
        # Exported to a directory first, and packed from there.
        work += 2 * sum(
            entry["size_bytes"]
            for entry in base.manifest["bootstraps"]
            if entry["to_block"] == base.state_block
        )
        # The run reuses these or deletes them before it exports anything.
        reclaimed = sum(
            map(used_bytes, abandoned_staging(args.work_dir, args.network, base.history_block))
        )
    # The node writes until it is stopped, and the estimate is no better than its inputs.
    work += work // 10

    needs = [(nearest_dir(args.work_dir), max(0, work - reclaimed))]
    if args.anchor_next:
        needs.append((node.archive_parent, NEXT_ARCHIVE_BYTES))
    by_device: dict[int, list[tuple[Path, int]]] = {}
    for path, size in needs:
        by_device.setdefault(device_of(path), []).append((path, size))
    for entries in by_device.values():
        paths = " and ".join(str(path) for path, _ in entries)
        need, free = sum(size for _, size in entries), shutil.disk_usage(entries[0][0]).free
        log(f"preflight: {paths}: needs about {human_bytes(need)}, {human_bytes(free)} free")
        require(
            need <= free,
            f"not enough disk space at {paths}: a publish needs about {human_bytes(need)}, and "
            f"{human_bytes(free)} is free",
        )


@contextlib.contextmanager
def signals_held() -> Iterator[None]:
    """Make requests to stop wait until the body is done."""
    held = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT, signal.SIGTERM})
    try:
        yield
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, held)


@contextlib.contextmanager
def noting(failures: list[str], step: str) -> Iterator[None]:
    """Run a step that follows the replacement of the manifest. The publish is done by then, so
    a failure is only noted, and the other steps still run."""
    try:
        yield
    except (PublishError, OSError) as exc:
        failures.append(f"{step} failed: {exc}")


def start_next_archive(
    args: argparse.Namespace, base: Catalog, node: Any, stats: Optional[ArchiveStats], log: Log
) -> None:
    """Start the next archive for a run that stopped after publishing the node's durable block.

    ``stats`` is ``None`` if that run stopped halfway through swapping the archives. Unless the
    catalog and the node agree on the block, its hash, its state root and the blocks of the
    archive, nothing is changed.
    """
    tip = base.archive_tip
    block = tip["to_block"]
    require(
        args.target_block in (None, block),
        f"--target-block is {args.target_block}, but the node's state is at block {block}",
    )
    if stats is not None and stats.pivot_block == block:
        check_archive_delta(stats, tip, None)
        log(f"block {block} is already published, and the next archive starts at it")
        return
    log(f"plan: block {block} is already published; start the next archive at it")
    if stats is not None:
        previous = [
            segment
            for segment in base.manifest["archive_segments"]
            if segment["to_block"] == tip["from_block"]
        ]
        try:
            require(bool(previous), "it is the first archive segment")
            check_archive_delta(stats, previous[0], block)
            node.check_next_paths(block)
        except PublishError as exc:
            raise PublishError(
                f"block {block} is already published, and the next archive cannot be started "
                f"from the node's: {exc}"
            ) from None
    if args.dry_run:
        return
    if stats is not None:
        found = canonical_hash(node, block, args.work_dir)
        require(
            found == tip["block_hash"].lower(),
            f"the node's block {block} is {found}, but the published one is {tip['block_hash']}",
        )
        node.build_next(tip)
    else:
        node.check_next(tip)
    with node.locked(), signals_held():
        kept = node.install_next(block)
    log(f"next archive starts at block {block}; the published one is kept at {kept}")


def finish_publish(
    args: argparse.Namespace,
    publisher: Publisher,
    node: Any,
    published: Catalog,
    body: bytes,
    staging: Path,
    outcome: Outcome,
    clock: Callable[[], datetime],
    log: Log,
) -> None:
    """Check and clean up after ``body`` became the live manifest and the next archive started.

    No later run depends on any of this, so every step runs even if another one failed.
    """
    failures = outcome.failures
    if args.anchor_next and not failures:
        with noting(failures, "deleting the replaced archives"):
            for path in node.prune_published(published.manifest["archive_segments"]):
                log(f"deleted {path}, whose blocks are published")
    with noting(failures, "deleting the exports"):
        if args.keep_work and staging.is_dir():
            (staging / KEPT_MARKER).touch()
        elif _is_real_dir(staging):
            shutil.rmtree(staging)
        remove_abandoned_staging(args, outcome.target, published.history_block, staging, log)
    served = False
    with noting(failures, "the public check of manifest.json"):
        publisher.verify_manifest(body)
        served = True
    if args.gc and served:
        with noting(failures, "gc"):
            grace = timedelta(hours=args.gc_grace_hours)
            outcome.deleted = collect_garbage(publisher, clock(), grace, False, log)
    elif args.gc:
        log("gc: skipped, clients may still get the previous manifest")
    backup = f". The previous manifest is {outcome.backup_key}" if outcome.backup_key else ""
    require(
        not failures,
        f"block {outcome.target} was published and manifest.json WAS replaced, but "
        f"{'; '.join(failures)}{backup}",
    )


def run_publish(
    args: argparse.Namespace,
    node: Any,
    store: Any,
    public: Any,
    log: Log = log_line,
    sleep: Callable[[float], None] = time.sleep,
    clock: Callable[[], datetime] = utc_now,
) -> Outcome:
    """Run one publish. ``store`` may be ``None`` in a dry run without credentials."""
    prefix = args.r2_prefix
    publisher = Publisher(store, public, prefix, args.network, log, sleep)
    source = public if store is None else store
    base_raw = source.get(publisher.manifest_key)
    base = validate_manifest(parse_manifest(base_raw), args.network)
    log(f"live catalog: state at {base.state_block}, history to {base.history_block}")

    stats = None
    if args.mode == "full" and (args.target_block is None or not args.dry_run):
        try:
            stats = node.stats()
        except PublishError:
            # The archive cannot be read halfway through a swap, and there is no other excuse.
            if not args.anchor_next or not node.is_half_swapped(base.state_block):
                raise
        if stats is None or (args.anchor_next and stats.durable_block == base.state_block):
            # The node has nothing newer than the catalog, so this is all there is to do.
            outcome = Outcome(target=base.state_block, resumed=True)
            start_next_archive(args, base, node, stats, log)
            if args.dry_run:
                log("dry run: nothing was changed")
            else:
                block_hash = base.state["block_hash"].lower()
                staged = staging_dir(args.work_dir, args.network, outcome.target, block_hash)
                finish_publish(args, publisher, node, base, base_raw, staged, outcome, clock, log)
            return outcome

    target, rpc_hash = resolve_target(args, base, node, stats, log)
    if stats is not None:
        check_archive_delta(stats, base.archive_tip, target)
    ranges = []
    if target > base.history_block:
        ranges = partition_history(
            base.history_block + 1, target, args.history_segment_blocks, [base.state_block]
        )
    outcome = Outcome(target=target, history_segments=len(ranges))
    log(f"plan: {args.mode} publish at block {target}")
    if ranges:
        log(f"plan: history {ranges[0][0]}..={target} in {len(ranges)} segments")
    if args.mode == "full":
        log(f"plan: archive segment {base.archive_tip['to_block']}..={target}, state, bootstrap")
    if args.anchor_next:
        node.check_next_paths(target)
        log(f"plan: start the next archive at block {target}")
    grace = timedelta(hours=args.gc_grace_hours)
    if args.dry_run:
        if args.gc and store is None:
            log("gc: skipped, listing the bucket needs R2 credentials")
        elif args.gc:
            collect_garbage(publisher, clock(), grace, True, log)
        log("dry run: nothing was exported, uploaded or deleted")
        return outcome

    block_hash = canonical_hash(node, target, args.work_dir)
    require(
        rpc_hash in (None, block_hash),
        f"the node's block {target} is {block_hash}, but --rpc-url has {rpc_hash}",
    )
    staging = Staging(staging_dir(args.work_dir, args.network, target, block_hash), log)
    if args.mode == "full":
        remove_abandoned_staging(args, target, base.history_block, staging.directory, log)

    segments, artifacts = export_history(
        base,
        node,
        ranges,
        f"{prefix}/history/objects",
        args.fork_label,
        staging.directory,
        log,
    )
    last = segments[-1] if segments else base.history_tip
    if last is not None:
        require(
            last["to_block"] == target and last["block_hash"].lower() == block_hash,
            f"history does not end at block {target} ({block_hash})",
        )

    state = None
    if args.mode == "full":
        state, state_artifacts = export_state(base, node, target, block_hash, prefix, staging)
        artifacts += state_artifacts
        # The durable block only moves forward. Finding it unchanged now means that it was the
        # target the whole time the state was being packed.
        after = node.stats()
        require(after == stats, "the node's database changed while it was being exported")
        require(
            canonical_hash(node, target, staging.directory) == block_hash,
            f"block {target} was reorganized during the export",
        )

    following = build_next_manifest(base, segments, state, clock())
    outcome.uploaded, outcome.uploaded_bytes = publisher.upload(artifacts, staging.directory)
    publisher.verify_objects(artifacts)
    publisher.verify_references(following.manifest)
    if args.anchor_next:
        # Built before the manifest is replaced, so that little can go wrong or be interrupted
        # between that and the swap of the archives. If the node were to move on with an
        # archive that starts below the published block, it could never publish again.
        node.build_next(state.archive)
    with node.locked() if args.anchor_next else contextlib.nullcontext(), signals_held():
        outcome.backup_key = publisher.swap_manifest(
            base_raw, base, following, clock(), staging.directory
        )
        if args.anchor_next:
            with noting(outcome.failures, "starting the next archive"):
                kept = node.install_next(target)
                log(f"next archive starts at block {target}; the published one is kept at {kept}")
    log(
        f"published: state at {following.state_block}, history to {following.history_block}, "
        f"{len(following.manifest['archive_segments'])} archive segments"
    )
    body = manifest_bytes(following.manifest)
    finish_publish(args, publisher, node, following, body, staging.directory, outcome, clock, log)
    return outcome


@dataclass(frozen=True)
class Report:
    """A finished run as Slack shows it: a title and a few lines of ``mrkdwn``."""

    title: str
    lines: list[str]

    def payload(self) -> dict[str, Any]:
        text = "\n".join(self.lines)
        return {
            "text": self.title,
            "blocks": [
                {"type": "header", "text": {"type": "plain_text", "text": self.title[:150]}},
                {"type": "section", "text": {"type": "mrkdwn", "text": text[:2900]}},
            ],
        }


def success_report(label: str, outcome: Outcome, elapsed: float) -> Report:
    if outcome.resumed:
        lines = [
            f"*Block:* `{outcome.target}`",
            f"*Elapsed:* {human_duration(elapsed)}",
            "Nothing newer was published: the node's state is at this block.",
        ]
        return Report(f"✅ {label}: finished the publish of an earlier run", lines)
    lines = [
        f"*Block:* `{outcome.target}`",
        f"*Uploaded:* {human_bytes(outcome.uploaded_bytes)} in {outcome.uploaded} objects",
        f"*Elapsed:* {human_duration(elapsed)}",
        f"*New history segments:* {outcome.history_segments}",
        f"*Deleted objects:* {len(outcome.deleted)}",
        f"*Rollback copy:* `{outcome.backup_key}`",
    ]
    return Report(f"✅ {label} published", lines)


def failure_report(label: str, reason: str, elapsed: float, secrets: Iterable[str]) -> Report:
    # Redacted before it is cut, so that no part of a secret is left at the end.
    reason = redact(reason, secrets)[:500].replace("`", "'")
    for char, entity in (("&", "&amp;"), ("<", "&lt;"), (">", "&gt;")):
        reason = reason.replace(char, entity)
    lines = [f"*Reason:*\n```{reason}```", f"*Elapsed:* {human_duration(elapsed)}"]
    return Report(f"❌ {label} failed", lines)


def notify_slack(webhook: Optional[str], report: Report, log: Log) -> None:
    """Post ``report``. The run is over by now, so a failure to do so is only logged, and by
    its type alone: the message can hold the webhook."""
    if not webhook:
        return
    try:
        if urllib.parse.urlsplit(webhook).scheme != "https":
            raise ValueError("not an https URL")
        request = urllib.request.Request(
            webhook,
            data=json.dumps(report.payload()).encode(),
            headers={"Content-Type": "application/json"},
        )
        with urllib.request.urlopen(request, timeout=10):
            pass
    except (*HTTP_FAILURES, ValueError) as exc:
        log(f"Slack notification failed: {type(exc).__name__}")


# ---------------------------------------------------------------------------
# Self-tests: offline, on temporary directories and in-memory stand-ins
# ---------------------------------------------------------------------------

_TEST_NOW = datetime(2030, 1, 10, 12, 0, tzinfo=timezone.utc)
_TEST_PREFIX = "mainnet/v1"
_UNIT = Path(__file__).with_name("systemd") / "ethrex-archive-snapshot-publish.service"
_MAKEFILE = Path(__file__).with_name("Makefile")


def serve_http(test: unittest.TestCase, answer: Callable[[Any], None]) -> str:
    """The URL of a server that lives as long as ``test`` and answers every request that way."""

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            self.rfile.read(int(self.headers.get("Content-Length", 0)))
            answer(self)

        do_POST = do_GET

        def log_message(self, *_args: Any) -> None:
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    test.addCleanup(server.server_close)
    test.addCleanup(server.shutdown)
    start_thread(server.serve_forever)
    return f"http://127.0.0.1:{server.server_port}"


def _test_hash(label: Any) -> str:
    return "0x" + hashlib.sha256(f"test {label}".encode()).hexdigest()


def _test_segment(start: int, end: int, prefix: str = f"{_TEST_PREFIX}/history/objects") -> Any:
    """History segment entry and object contents of a chain whose hashes follow block numbers."""
    contents = {name: f"{name} {start} {end}".encode() for name in ("bodies", "receipts")}
    segment = {
        "id": f"osaka-{start:08}-{end:08}",
        "fork": "osaka",
        "from_block": start,
        "to_block": end,
        "parent_hash": _test_hash(start - 1),
        "first_hash": _test_hash(start),
        "block_hash": _test_hash(end),
        "block_count": end - start + 1,
        "transaction_count": 7,
        "format": HISTORY_FORMAT,
        "chunk_blocks": 64,
    }
    for name, data in contents.items():
        digest = hashlib.sha256(data).hexdigest()
        segment[name] = {
            "key": f"{prefix}/{digest}.{name}",
            "sha256": digest,
            "size_bytes": len(data),
            "codec": f"{name}-zstd",
        }
    return segment, contents


def _test_file(key: str, block: int, **extra: Any) -> dict[str, Any]:
    data = key.encode()
    return {
        "key": f"{_TEST_PREFIX}/{key}",
        "sha256": hashlib.sha256(data).hexdigest(),
        "size_bytes": len(data),
        "to_block": block,
        "block_hash": _test_hash(block),
        "state_root": _test_hash(f"root {block}"),
        "compression": "zstd",
        **extra,
    }


def _test_manifest() -> Manifest:
    """Catalog with state at block 200, two archive segments and two history segments."""
    return {
        "schema_version": 1,
        "network": "mainnet",
        "chain_id": 1,
        "genesis_hash": _test_hash(0),
        "updated_at": "2030-01-01T00:00:00Z",
        "forks": {"genesis": 0, "osaka": 90, "fusaka": 90},
        "archive_segments": [
            _test_file("archive/archive-sparse-4096-0-120.tar.zst", 120, from_block=0),
            _test_file(
                "archive/archive-sparse-4096-120-200.tar.zst",
                200,
                from_block=120,
                start_hash=_test_hash(120),
                start_state_root=_test_hash("root 120"),
            ),
        ],
        "state_snapshots": [
            _test_file("state/state-v6-200-ethrexdb.dat.zst", 200),
            _test_file("state/state-v6-200-ethrexdb-code.tar.zst", 200),
        ],
        "bootstraps": [
            _test_file("bootstraps/bootstrap-mainnet-00000000-200.tar.zst", 200, from_block=0)
        ],
        "checkpoints": [],
        "chain_history_segments": [_test_segment(0, 99)[0], _test_segment(100, 200)[0]],
        "tx_locator": {"version": 2, "strategy": "local-build"},
        "vendor_extension": {"kept": True},
    }


class _TestStore:
    """Bucket in a directory. ``events`` records every write and every public check in order."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.events: list[tuple[str, str]] = []
        self.headers: dict[str, str] = {}
        self.uploaded_at: dict[str, datetime] = {}
        self.fail_put: Optional[str] = None

    def seed(self, key: str, data: bytes, age_hours: float = 1000) -> None:
        path = self.root / key
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        self.uploaded_at[key] = _TEST_NOW - timedelta(hours=age_hours)

    def get(self, key: str) -> bytes:
        path = self.root / key
        require(path.is_file(), f"object {key} is missing or empty")
        return path.read_bytes()

    def put(self, source: Path, key: str, cache_control: str, _content_type: str) -> None:
        if self.fail_put and self.fail_put in key:
            raise PublishError(f"injected failure on {key}")
        self.seed(key, source.read_bytes(), age_hours=0)
        self.headers[key] = cache_control
        self.events.append(("put", key))

    def list(self, prefix: str) -> dict[str, RemoteObject]:
        found = {}
        for path in sorted((self.root / prefix).rglob("*")):
            if path.is_file():
                key = path.relative_to(self.root).as_posix()
                found[key] = RemoteObject(path.stat().st_size, self.uploaded_at[key])
        return found

    def delete(self, key: str) -> None:
        (self.root / key).unlink()
        self.events.append(("delete", key))

    def writes(self) -> list[str]:
        return [key for action, key in self.events if action == "put"]


class _TestPublic:
    """Public view of a :class:`_TestStore`."""

    def __init__(self, store: _TestStore) -> None:
        self.store = store
        self.wrong_length: Optional[str] = None
        self.stale_reads: list[bytes] = []

    def head(self, key: str) -> tuple[int, Optional[int]]:
        self.store.events.append(("head", key))
        path = self.store.root / key
        if not path.is_file():
            return 404, None
        off = 1 if self.wrong_length and self.wrong_length in key else 0
        return 200, path.stat().st_size + off

    def get(self, key: str) -> bytes:
        self.store.events.append(("get", key))
        return self.stale_reads.pop(0) if self.stale_reads else self.store.get(key)


class _Crash(BaseException):
    """The process dies here: nothing in the publisher may catch this."""


class _TestNode(EthrexNode):
    """A stopped node on disk whose durable block is ``durable``, with this class in place of the
    ``ethrex`` binary. An archive is a directory whose ``CURRENT`` holds the block it starts at."""

    def __init__(self, durable: int, archive_start: Optional[int] = 200) -> None:
        root = Path(tempfile.mkdtemp())
        weakref.finalize(self, shutil.rmtree, root, ignore_errors=True)
        super().__init__(parse_args(["--datadir", str(root)]), lambda _line: None)
        self.home = root / "mainnet"
        self.archive = self.home / "archive"
        self.home.mkdir()
        for name in ("ethrexdb.dat", "ethrexdb.code"):
            (self.home / name).write_bytes(b"x" * 1000)
        self.write_archive("archive", archive_start)
        self.durable = durable
        # The last block of the archives the node wrote to, where it is not the durable one.
        self.archive_end: Optional[int] = None
        self.commands: list[str] = []
        self.exports: list[str] = []
        self.corrupt_history = False
        self.advance_while_packing = False
        self.chain_id = 1
        # Reads of the target's hash, by position, that see another chain.
        self.reorged_reads: set[int] = set()
        self.hash_reads = 0
        self.anchor_error: Optional[BaseException] = None
        # Replacements in what `ethrex archive stats` prints.
        self.stats_edits: list[tuple[str, str]] = []

    def write_archive(self, name: str, start: Optional[int]) -> Path:
        path = self.home / name
        path.mkdir()
        (path / "CURRENT").write_text("" if start is None else str(start))
        return path

    def archives(self) -> dict[str, str]:
        """The start of every archive, by directory name."""
        found = sorted(self.home.glob("archive*/CURRENT"))
        return {path.parent.name: path.read_text() for path in found}

    def _run(self, command: str, *args: str) -> str:
        self.commands.append(command)
        with self.locked():
            if command == "stats":
                return self._print_stats(Path(args[args.index("--archive.datadir") + 1]))
            if command == "anchor-pivot":
                target = Path(args[args.index("--archive.datadir") + 1])
                require(not target.exists(), f"{target} is not empty")
                self.write_archive(target.name, None)
                if self.anchor_error is not None:
                    raise self.anchor_error
                (target / "CURRENT").write_text(str(self.durable))
                return ""
        raise AssertionError(f"unexpected command {command}")

    def _print_stats(self, archive: Path) -> str:
        require(archive.is_dir(), f"no archive at {archive}")
        text = (archive / "CURRENT").read_text()
        require(bool(text), "a new archive can only be attached at genesis")
        start, end = int(text), self.archive_end or self.durable
        blocks = f"{start}..={end}" if end > start else f"none yet; serves from block {start}"
        printed = (
            "mode             sparse\n"
            "trie stride      4096 blocks\n"
            f"archived blocks  {blocks}\n"
            f"pivot base       {start} ({_test_hash(start)}, state {_test_hash(f'root {start}')})\n"
            f"disk edge block  {self.durable}\n"
        )
        for old, new in self.stats_edits:
            printed = printed.replace(old, new)
        return printed

    def export_history(
        self, start: int, end: int, output: Path, manifest_out: Path, prefix: str, _fork: str
    ) -> None:
        segment, contents = _test_segment(start, end, prefix)
        if prefix == "probe":
            self.hash_reads += 1
            if self.hash_reads in self.reorged_reads:
                segment["block_hash"] = _test_hash(f"{end} on another chain")
        output.mkdir(parents=True, exist_ok=True)
        for name, data in contents.items():
            if self.corrupt_history and prefix != "probe":
                data = data[::-1]
            (output / f"{segment[name]['sha256']}.{name}").write_bytes(data)
        manifest_out.write_text(json.dumps([segment]))
        if prefix != "probe":
            self.exports.append(f"history {start} {end}")

    def pack_bootstrap(self, block: int, block_hash: str, target: Path) -> None:
        self._pack("bootstrap", target)
        meta = {
            "network": "mainnet",
            "chain_id": self.chain_id,
            "genesis_hash": _test_hash(0),
            "from_block": 0,
            "to_block": block,
            "block_hash": block_hash,
            "state_root": _test_hash(f"root {block}"),
            "headers_exported": block + 1,
        }
        (target.parent / "bootstrap_meta.json").write_text(json.dumps(meta))

    def _pack(self, name: str, target: Path) -> None:
        # Bytes differ on every call, as they do for a real database.
        self.exports.append(name)
        target.write_bytes(f"{name} build {len(self.exports)}".encode())

    def _pack_locked(self, name: str, target: Path) -> None:
        with contextlib.suppress(PublishError):
            with self.locked():
                raise AssertionError(f"{name} was packed without the datadir lock")
        self._pack(name, target)

    def pack_state(self, target: Path) -> None:
        self._pack_locked("state", target)

    def pack_code(self, target: Path) -> None:
        self._pack_locked("code", target)

    def pack_archive(self, target: Path) -> None:
        self._pack_locked("archive", target)
        if self.advance_while_packing:
            self.durable += 1


def make_with_reference_rpc(target: str, url: str, as_option: bool) -> tuple[str, str, str]:
    """Run a target of the Makefile with ``url`` as the reference RPC, given on the command line
    of make or in its environment, and with a script in place of ``python3``.

    Returns everything make printed, also with ``-n``, the script's command line, and the URL
    it found in its environment.
    """
    with tempfile.TemporaryDirectory() as tmp:
        script = Path(tmp) / "python3"
        script.write_text(
            f'#!/bin/sh\necho "$*" > {tmp}/arguments\nprintf %s "${RPC_VARIABLE}" > {tmp}/url\n'
        )
        script.chmod(0o755)
        # Without what a make that runs this test passes on.
        environ = {k: v for k, v in scrubbed_environ().items() if k != "MAKELEVEL"}
        environ["PATH"] = f"{tmp}{os.pathsep}{environ['PATH']}"
        command = ["make", "-C", str(_MAKEFILE.parent), target]
        if as_option:
            command.append(f"{RPC_VARIABLE}={url}")
        else:
            environ[RPC_VARIABLE] = url
        printed = ""
        for extra in (["-n"], []):
            done = subprocess.run(
                [*command, *extra],
                env=environ,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                check=True,
            )
            printed += done.stdout.decode()
        return printed, (Path(tmp) / "arguments").read_text(), (Path(tmp) / "url").read_text()


NEEDS_MAKE = unittest.skipUnless(
    shutil.which("make") and _MAKEFILE.is_file(), "needs make and the Makefile"
)


class ManifestTest(unittest.TestCase):
    def rejects(self, manifest: Manifest, message: str) -> None:
        with self.assertRaisesRegex(PublishError, message):
            validate_manifest(manifest, "mainnet")

    def test_appending_history_keeps_every_published_entry(self) -> None:
        base = validate_manifest(_test_manifest(), "mainnet")
        new = [_test_segment(201, 264)[0], _test_segment(265, 300)[0]]
        following = build_next_manifest(base, new, None, _TEST_NOW)

        history = following.manifest["chain_history_segments"]
        self.assertEqual(history[0]["from_block"], 0)
        self.assertEqual(history[-1]["to_block"], 300)
        self.assertEqual(len(history), 4)
        for older, newer in zip(history, history[1:]):
            self.assertEqual(newer["from_block"], older["to_block"] + 1)
            self.assertEqual(newer["parent_hash"], older["block_hash"])
        for name, value in _test_manifest().items():
            if name == "chain_history_segments":
                self.assertEqual(history[: len(value)], value)
            elif name != "updated_at":
                self.assertEqual(following.manifest[name], value, name)
        self.assertEqual(base.manifest, _test_manifest(), "the base manifest was modified")

    def test_malformed_manifests_are_rejected(self) -> None:
        def change(*path: Any, to: Any) -> Callable[[Manifest], None]:
            def apply(manifest: Manifest) -> None:
                node: Any = manifest
                for step in path[:-1]:
                    node = node[step]
                node[path[-1]] = to

            return apply

        history, archive = "chain_history_segments", "archive_segments"
        body_key = _test_segment(0, 99)[0]["bodies"]["key"]
        cases = [
            (change("schema_version", to=2), "schema_version 2"),
            (change("schema_version", to=True), "schema_version True"),
            (change("schema_version", to="1"), "schema_version '1'"),
            (change("network", to="sepolia"), "for network 'sepolia'"),
            (lambda m: m.pop("chain_id"), "chain_id"),
            (lambda m: m.pop("genesis_hash"), "genesis_hash"),
            (change("forks", "osaka", to=-1), "osaka"),
            (lambda m: m[history].pop(0), "starts at block 100, not 0"),
            (change(history, 0, "first_hash", to=_test_hash("x")), "genesis block"),
            (lambda m: m[history][1].update(from_block=101, block_count=100), "ends at 99"),
            (lambda m: m[history][1].update(from_block=99, block_count=102), "ends at 99"),
            (change(history, 1, "parent_hash", to=_test_hash("x")), "parent_hash is not"),
            (change(history, 1, "parent_hash", to="0x12"), "not a 32-byte hash"),
            (change(history, 1, "block_count", to=100), "block_count 100"),
            (change(history, 1, "format", to="v0"), "unsupported format"),
            (change(history, 1, "id", to="osaka-00000000-00000099"), "repeats a history"),
            (change(history, 1, "bodies", "key", to=body_key), "duplicate object key"),
            (change(history, 1, "bodies", "key", to="../x"), "unsafe object key"),
            (change(history, 1, "bodies", "sha256", to="zz" * 32), "invalid SHA-256"),
            (change(history, 1, "receipts", "sha256", to="ab" * 31), "invalid SHA-256"),
            (change(history, 1, "receipts", "size_bytes", to=0), "zero-byte object"),
            (change(history, 1, "block_hash", to=_test_hash("x")), "disagree on the hash"),
            (change(archive, to=[]), "no archive_segments"),
            (change(archive, 1, "from_block", to=121), "ends at 120"),
            (change(archive, 1, "from_block", to=119), "ends at 120"),
            (change(archive, 1, "start_hash", to=_test_hash("x")), "start_hash does not"),
            (change(archive, 1, "start_state_root", to=_test_hash("x")), "start_state_root"),
            (change(archive, 1, "trie_stride", to=8192), "trie_stride differs"),
            (change(archive, 1, "state_root", to=_test_hash("x")), "not for the same block"),
            (lambda m: m[archive].pop(), "segments end at block 120"),
            (lambda m: m["state_snapshots"].pop(), "ethrexdb-code"),
            (lambda m: m["state_snapshots"].pop(0), r"ethrexdb\.dat"),
            (lambda m: m["bootstraps"].clear(), "bootstrap entry"),
            (change("bootstraps", 0, "size_bytes", to=0), "zero-byte object"),
        ]
        validate_manifest(_test_manifest(), "mainnet")
        for index, (mutate, message) in enumerate(cases):
            manifest = _test_manifest()
            mutate(manifest)
            with self.subTest(case=index, message=message):
                self.rejects(manifest, message)

    def test_a_catalog_never_exceeds_the_segments_a_client_can_mount(self) -> None:
        manifest = _test_manifest()
        manifest["archive_segments"] = [
            _test_file(f"archive/{end}.tar.zst", end, from_block=end - 1)
            for end in range(200 - MAX_ARCHIVE_SEGMENTS, 201)
        ]
        self.rejects(manifest, "65 archive segments exceed the 64")
        manifest["archive_segments"].pop(0)
        validate_manifest(manifest, "mainnet")

    def test_history_past_the_state_needs_a_segment_ending_at_it(self) -> None:
        manifest = _test_manifest()
        manifest["chain_history_segments"] = [_test_segment(0, 99)[0], _test_segment(100, 250)[0]]
        self.rejects(manifest, "no history segment ends at the state's block 200")

    def test_repeated_json_members_are_rejected(self) -> None:
        with self.assertRaisesRegex(PublishError, "repeats an object member"):
            parse_manifest(b'{"schema_version": 1, "schema_version": 1}')

    def test_replacing_a_published_entry_is_refused(self) -> None:
        for name in ("archive_segments", "chain_history_segments", "forks", "tx_locator"):
            new = _test_manifest()
            new[name] = new[name][1:] if isinstance(new[name], list) else {}
            with self.subTest(name=name), self.assertRaisesRegex(PublishError, f"existing {name}"):
                check_only_appended(_test_manifest(), new, replaces_state=True)
        new = _test_manifest()
        new["state_snapshots"].pop()
        check_only_appended(_test_manifest(), new, replaces_state=True)
        with self.assertRaisesRegex(PublishError, "existing state_snapshots"):
            check_only_appended(_test_manifest(), new, replaces_state=False)

    def test_history_ranges_are_contiguous_and_end_at_cuts(self) -> None:
        self.assertEqual(partition_history(201, 201, 64, []), [(201, 201)])
        self.assertEqual(partition_history(0, 127, 64, []), [(0, 63), (64, 127)])
        self.assertEqual(
            partition_history(101, 300, 64, [50, 200, 300]),
            [(101, 164), (165, 200), (201, 264), (265, 300)],
        )

    def test_fork_label_follows_the_newest_active_fork(self) -> None:
        manifest = _test_manifest()
        base = validate_manifest(manifest, "mainnet")
        self.assertEqual(fork_at(base, 201), "osaka")
        manifest["forks"]["amsterdam"] = 250
        self.assertEqual(fork_at(base, 249), "osaka")
        self.assertEqual(fork_at(base, 250), "amsterdam")


class SecretsTest(unittest.TestCase):
    VALUES = {
        "R2_ENDPOINT_URL": "https://acct0123.r2.example.com",
        "R2_ACCESS_KEY_ID": "AKIDEXAMPLE",
        "R2_SECRET_ACCESS_KEY": "s3cr3t/with+chars=",
        "R2_BUCKET": "bucket-name",
    }

    def test_env_file_syntax(self) -> None:
        text = (
            "# comment\n\n"
            "export R2_ENDPOINT_URL=https://acct0123.r2.example.com  # trailing comment\n"
            "R2_ACCESS_KEY_ID='AKIDEXAMPLE' # quoted\n"
            '  export   R2_SECRET_ACCESS_KEY="s3cr3t/with+chars="\n'
            "R2_BUCKET = bucket-name\n"
            "HASH_INSIDE=a#b\nQUOTED_HASH='a # b'\nEMPTY=\nONLY_COMMENT= # nothing\n"
        )
        parsed = parse_env_text(text)
        self.assertEqual({name: parsed[name] for name in R2_VARIABLES}, self.VALUES)
        self.assertEqual(parsed["HASH_INSIDE"], "a#b")
        self.assertEqual(parsed["QUOTED_HASH"], "a # b")
        self.assertEqual((parsed["EMPTY"], parsed["ONLY_COMMENT"]), ("", ""))

    def test_errors_never_show_values(self) -> None:
        secret = self.VALUES["R2_SECRET_ACCESS_KEY"]
        for text in (f"R2_SECRET_ACCESS_KEY {secret}", f"K='{secret}", f"K='a' {secret}"):
            with self.assertRaises(PublishError) as caught:
                parse_env_text(f"# first line\n{text}\n")
            self.assertIn("line 2", str(caught.exception))
            self.assertNotIn(secret, str(caught.exception))

        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "r2.env"
            path.write_text(f"R2_SECRET_ACCESS_KEY={secret}\n")
            with self.assertRaises(PublishError) as caught:
                load_r2_env(path, {"R2_ACCESS_KEY_ID": "AKIDEXAMPLE"})
        self.assertEqual(
            str(caught.exception), "missing R2 settings: R2_ENDPOINT_URL, R2_BUCKET"
        )

    def test_rpc_errors_do_not_show_the_url(self) -> None:
        with self.assertRaises(PublishError) as caught:
            rpc_block("unsupported://rpc.example/v3/api-key-value", "finalized")
        self.assertEqual(str(caught.exception), "--rpc-url returned no block finalized: URLError")
        for url in ("api-key-value", "http://rpc.example/api-key-value x", "http://[api-key-value"):
            with self.assertRaises(PublishError) as caught:
                rpc_block(url, "finalized")
            self.assertNotIn("api-key", str(caught.exception))

    def test_an_rpc_answer_is_bounded_and_not_redirected(self) -> None:
        body = json.dumps({"result": {"number": "0x12c", "hash": _test_hash(300)}}).encode()
        here = sys.modules[__name__]

        def answer(request: Any) -> None:
            request.send_response(200)
            request.end_headers()
            with contextlib.suppress(OSError):
                request.wfile.write(body)

        def endless(request: Any) -> None:
            request.send_response(200)
            request.end_headers()
            with contextlib.suppress(OSError):
                for _ in range(100):
                    request.wfile.write(b" ")
                    time.sleep(0.05)

        def redirect(request: Any) -> None:
            request.send_response(302)
            request.send_header("Location", right)
            request.end_headers()

        right = serve_http(self, answer)
        self.assertEqual(rpc_block(right, "finalized"), (300, _test_hash(300)))
        with unittest.mock.patch.object(here, "MAX_RPC_BYTES", len(body)):
            self.assertEqual(rpc_block(right, "finalized"), (300, _test_hash(300)))
        with unittest.mock.patch.object(here, "MAX_RPC_BYTES", len(body) - 1):
            with self.assertRaisesRegex(PublishError, "no block finalized: RuntimeError"):
                rpc_block(right, "finalized")
        with self.assertRaisesRegex(PublishError, "no block finalized: HTTPError"):
            rpc_block(serve_http(self, redirect), "finalized")
        started = time.monotonic()
        with self.assertRaisesRegex(TimeoutError, "no whole answer in 0.3 seconds"):
            read_answer(urllib.request.Request(serve_http(self, endless)), 1_000, 0.3)
        self.assertLess(time.monotonic() - started, 3)

    def test_command_line_errors_do_not_show_urls(self) -> None:
        url = "https://rpc.example/v3/api-key-value"
        for flags in (["--rcp-url", url], ["--mode", url], [f"--target-block={url}"], [url]):
            output = io.StringIO()
            with contextlib.redirect_stderr(output), self.assertRaises(SystemExit):
                parse_args(flags)
            self.assertIn("error: ", output.getvalue())
            self.assertIn("<redacted>", output.getvalue())
            self.assertNotIn("api-key-value", output.getvalue())
            self.assertNotIn("rpc.example", output.getvalue())

    def test_secrets_are_not_on_the_command_line_of_a_child_process(self) -> None:
        url = "https://rpc.example/v3/api-key-value"
        ambient = {**self.VALUES, RPC_VARIABLE: url, "MAKEFLAGS": f" -- {RPC_VARIABLE}={url}"}
        ambient |= {SLACK_VARIABLE: url, f"{SLACK_VARIABLE}_FAILED": url}
        started = []

        def run(command: list[str], **options: Any) -> Any:
            started.append((command, options["env"]))
            return subprocess.CompletedProcess(command, 0, b"mode sparse", b"")

        with tempfile.TemporaryDirectory() as tmp, unittest.mock.patch.dict(os.environ, ambient):
            with unittest.mock.patch.object(subprocess, "run", run):
                node = EthrexNode(parse_args(["--datadir", tmp]), lambda _line: None)
                node.stats()
                node.export_history(1, 2, Path("out"), Path("seg"), "prefix", "osaka")
                compress_file(Path(__file__), Path("target"), 3)
                store = RcloneStore(load_r2_env(None, self.VALUES), "rclone")
                store.get("mainnet/v1/manifest.json")
                store.put(Path("source"), "key", "cache", "type")
        self.assertEqual(len(started), 5)
        secrets = [url, *(self.VALUES[name] for name in R2_VARIABLES if name != "R2_BUCKET")]
        for command, environ in started:
            for secret in secrets:
                self.assertNotIn(secret, " ".join(command))
            self.assertNotIn(url, str(environ))
            if command[0] != "rclone":
                self.assertNotIn(self.VALUES["R2_SECRET_ACCESS_KEY"], str(environ))

    @NEEDS_MAKE
    def test_make_passes_the_rpc_on_without_showing_it(self) -> None:
        url = "https://rpc.example/v3/api-key-value"
        for as_option in (True, False):
            printed, arguments, found = make_with_reference_rpc(
                "archive-snapshot-publish-dry-run", url, as_option
            )
            self.assertIn("publish_archive_snapshot.py --dry-run", printed)
            self.assertIn("--dry-run", arguments)
            self.assertNotIn("api-key-value", printed + arguments)
            self.assertEqual(found, url)

    def test_rclone_sends_no_version_id_to_the_bucket(self) -> None:
        ambient = {"RCLONE_CONFIG_R2_NO_HEAD": "false", "RCLONE_S3_VERSIONS": "true"}
        with unittest.mock.patch.dict(os.environ, ambient):
            environ = load_r2_env(None, self.VALUES).rclone_environ()
        self.assertEqual(environ["RCLONE_CONFIG_R2_NO_HEAD"], "true")
        # With versions on, listings and downloads would send version ids too.
        self.assertNotIn("RCLONE_S3_VERSIONS", environ)

    def test_rclone_failures_are_redacted(self) -> None:
        settings = load_r2_env(None, self.VALUES)
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / "rclone"
            fake.write_text(
                "#!/bin/sh\n"
                'echo "$RCLONE_CONFIG_R2_ENDPOINT $RCLONE_CONFIG_R2_ACCESS_KEY_ID" >&2\n'
                'echo "$RCLONE_CONFIG_R2_SECRET_ACCESS_KEY acct0123 $2" >&2\nexit 3\n'
            )
            fake.chmod(0o755)
            with self.assertRaises(PublishError) as caught:
                RcloneStore(settings, str(fake)).get("mainnet/v1/manifest.json")
        message = str(caught.exception)
        self.assertIn("mainnet/v1/manifest.json", message)
        self.assertIn("<redacted>", message)
        for value in (*self.VALUES.values(), "acct0123"):
            self.assertNotIn(value, message)
            self.assertNotIn(value, repr(settings))


class GarbageCollectionTest(unittest.TestCase):
    def setUp(self) -> None:
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.store = _TestStore(Path(scratch.name))
        self.publisher = Publisher(
            self.store, None, _TEST_PREFIX, "mainnet", lambda _line: None, lambda _seconds: None
        )
        self.store.seed(f"{_TEST_PREFIX}/manifest.json", json.dumps(_test_manifest()).encode())
        for entry in listed_objects(_test_manifest()):
            self.store.seed(entry["key"], b"live")

    def seed_backup(self, name: str, keys: list[str], age_hours: float, stamp_age: float) -> None:
        stamp = (_TEST_NOW - timedelta(hours=stamp_age)).strftime("%Y%m%dT%H%M%SZ")
        body = json.dumps({"state_snapshots": [{"key": key} for key in keys]})
        key = f"{_TEST_PREFIX}/manifests/manifest-{name}-{stamp}.json"
        self.store.seed(key, body.encode(), age_hours)

    def collect(self, dry_run: bool) -> list[str]:
        grace = timedelta(hours=24)
        return collect_garbage(self.publisher, _TEST_NOW, grace, dry_run, lambda _line: None)

    def test_only_unreferenced_objects_past_the_grace_period_are_deleted(self) -> None:
        state = f"{_TEST_PREFIX}/state"
        self.seed_backup("150", [f"{state}/recent.dat.zst"], age_hours=23, stamp_age=23)
        self.seed_backup("140", ["state/relative.dat.zst"], age_hours=24, stamp_age=24)
        self.seed_backup("130", [f"{state}/copied.dat.zst"], age_hours=2, stamp_age=300)
        self.seed_backup("120", [f"{state}/expired.dat.zst"], age_hours=25, stamp_age=25)
        sibling = {"later_section": {"nested": [{"key": f"{state}/sibling.dat.zst"}]}}
        self.store.seed("mainnet/v2/manifest.json", json.dumps(sibling).encode())
        kept = ["recent", "relative", "copied", "sibling"]
        for name in (*kept, "expired", "orphan"):
            self.store.seed(f"{state}/{name}.dat.zst", b"x")
            self.store.seed(f"{state}/{name}.dat.zst.sha256", b"x")
        self.store.seed(f"{state}/uploading.dat.zst", b"x", age_hours=3)
        self.store.seed(f"{_TEST_PREFIX}/README.md", b"x")
        self.store.seed("mainnet/other/unlisted.dat.zst", b"x")

        expected = sorted(
            f"{state}/{name}.dat.zst{suffix}"
            for name in ("expired", "orphan")
            for suffix in ("", SIDECAR_SUFFIX)
        )
        before = self.store.list("mainnet")
        self.assertEqual(self.collect(dry_run=True), expected)
        self.assertEqual(self.store.events, [], "a dry run must not change the bucket")
        self.assertEqual(self.store.list("mainnet"), before)

        self.assertEqual(self.collect(dry_run=False), expected)
        self.assertEqual(set(before) - set(self.store.list("mainnet")), set(expected))
        self.assertEqual(self.collect(dry_run=False), [])

    def test_an_unreadable_recent_manifest_stops_the_collection(self) -> None:
        self.store.seed(f"{_TEST_PREFIX}/state/orphan.dat.zst", b"x")
        self.store.seed(f"{_TEST_PREFIX}/manifests/manifest-1-broken.json", b"{", age_hours=1)
        with self.assertRaisesRegex(PublishError, "not valid JSON"):
            self.collect(dry_run=False)
        self.assertEqual(self.store.events, [])


class PublishCase(unittest.TestCase):
    """A bucket with the catalog of ``_test_manifest``, and a work dir."""

    def setUp(self) -> None:
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.store = _TestStore(self.root / "bucket")
        self.public = _TestPublic(self.store)
        self.manifest_key = f"{_TEST_PREFIX}/manifest.json"
        self.base = json.dumps(_test_manifest()).encode()
        self.store.seed(self.manifest_key, self.base)
        for start, end in ((0, 99), (100, 200)):
            segment, contents = _test_segment(start, end)
            for name, data in contents.items():
                self.store.seed(segment[name]["key"], data)
        for name in ("archive_segments", "state_snapshots", "bootstraps"):
            for entry in _test_manifest()[name]:
                self.store.seed(entry["key"], entry["key"][len(_TEST_PREFIX) + 1 :].encode())

    def publish(self, node: _TestNode, *flags: str) -> Outcome:
        (self.root / "work").mkdir(exist_ok=True)
        args = parse_args(
            ["--work-dir", str(self.root / "work"), "--history-segment-blocks", "64", *flags]
        )
        return run_publish(
            args,
            node,
            self.store,
            self.public,
            log=lambda _line: None,
            sleep=lambda _seconds: None,
            clock=lambda: _TEST_NOW,
        )

    def live(self) -> Manifest:
        return validate_manifest(
            parse_manifest(self.store.get(self.manifest_key)), "mainnet"
        ).manifest

    def assert_not_published(self, message: str, node: _TestNode, *flags: str) -> None:
        with self.assertRaisesRegex(PublishError, message):
            self.publish(node, *flags)
        self.assertEqual(self.store.get(self.manifest_key), self.base)
        self.assertNotIn(self.manifest_key, self.store.writes())


class PublishTest(PublishCase):
    def test_full_publish_uploads_and_checks_objects_before_the_manifest(self) -> None:
        outcome = self.publish(_TestNode(300), "--mode", "full")

        live = self.live()
        self.assertEqual({e["to_block"] for e in live["state_snapshots"]}, {300})
        self.assertEqual([e["to_block"] for e in live["bootstraps"]], [300])
        self.assertEqual(live["archive_segments"][:2], _test_manifest()["archive_segments"])
        delta = live["archive_segments"][2]
        self.assertEqual((delta["from_block"], delta["to_block"]), (200, 300))
        self.assertEqual(delta["start_hash"], _test_hash(200))
        self.assertTrue(delta["key"].endswith("/archive-sparse-4096-200-300.tar.zst"))
        self.assertEqual(
            [(s["from_block"], s["to_block"]) for s in live["chain_history_segments"]],
            [(0, 99), (100, 200), (201, 264), (265, 300)],
        )

        backup = f"{_TEST_PREFIX}/manifests/manifest-200-20300110T120000Z.json"
        self.assertEqual(outcome.backup_key, backup)
        self.assertEqual(self.store.get(backup), self.base)
        # Two objects for each of two history segments, four artifacts and four digest files.
        objects = self.store.writes()[:-2]
        self.assertEqual((len(objects), outcome.uploaded), (12, 12))
        self.assertEqual(outcome.uploaded_bytes, sum(len(self.store.get(key)) for key in objects))
        self.assertEqual(self.store.writes()[-2:], [backup, self.manifest_key])
        swap = self.store.events.index(("put", self.manifest_key))
        first_check = self.store.events.index(("head", objects[0]))
        for key in objects:
            self.assertLess(self.store.events.index(("put", key)), first_check)
            self.assertLess(first_check - 1, self.store.events.index(("head", key)))
            self.assertLess(self.store.events.index(("head", key)), swap)
            self.assertEqual(self.store.headers[key], IMMUTABLE_CACHE)
        self.assertEqual(self.store.headers[self.manifest_key], MANIFEST_CACHE)
        self.assertGreater(self.store.events.index(("get", self.manifest_key)), swap)
        self.assertEqual(os.listdir(self.root / "work"), [])

        # Checking the published manifest again changes nothing.
        writes = self.store.writes()
        publisher = Publisher(
            self.store, self.public, _TEST_PREFIX, "mainnet", lambda _l: None, lambda _s: None
        )
        for _ in range(2):
            publisher.verify_manifest(self.store.get(self.manifest_key))
            publisher.verify_references(live)
        self.assertEqual(self.store.writes(), writes)

    def test_history_only_publish_leaves_the_state_alone(self) -> None:
        node = _TestNode(300)
        self.publish(node, "--mode", "history-only", "--target-block", "250")
        live = self.live()
        for name in ("archive_segments", "state_snapshots", "bootstraps", "forks", "tx_locator"):
            self.assertEqual(live[name], _test_manifest()[name], name)
        self.assertEqual(live["chain_history_segments"][-1]["to_block"], 250)
        self.assertEqual(node.exports, ["history 201 250"])

        # A later full publish continues from the history, not from the older state.
        self.publish(_TestNode(300), "--mode", "full")
        self.assertEqual(
            [s["from_block"] for s in self.live()["chain_history_segments"]], [0, 100, 201, 251]
        )

    def test_targets_that_do_not_advance_are_refused(self) -> None:
        full, history = ("--mode", "full"), ("--mode", "history-only", "--target-block")
        self.assert_not_published("does not advance the published state", _TestNode(200), *full)
        self.assert_not_published("does not advance the published state", _TestNode(199), *full)
        self.assert_not_published(
            "does not advance the published history", _TestNode(300), *history, "200"
        )
        self.assert_not_published(
            "node's state is at block 300", _TestNode(300), *full, "--target-block", "250"
        )
        self.assertEqual(self.store.writes(), [])

    def test_the_reference_rpc_decides_finality_and_the_canonical_hash(self) -> None:
        def rpc(finalized: int, fork: str = "") -> Any:
            def block(_url: str, tag: str) -> tuple[int, str]:
                number = finalized if tag == "finalized" else int(tag, 16)
                return number, _test_hash(f"{number}{fork}")

            return unittest.mock.patch.object(sys.modules[__name__], "rpc_block", block)

        flags = ("--rpc-url", "https://rpc.example")
        with rpc(finalized=299):
            self.assert_not_published("block 300 is not finalized", _TestNode(300), *flags)
        with rpc(finalized=300, fork=" on another chain"):
            self.assert_not_published("but --rpc-url has", _TestNode(300), *flags)
        self.assertEqual(self.store.writes(), [])
        with rpc(finalized=280):
            outcome = self.publish(_TestNode(300), "--mode", "history-only", *flags)
        self.assertEqual(outcome.target, 280)

    def test_an_archive_that_does_not_continue_the_catalog_is_refused(self) -> None:
        self.assert_not_published(
            "archive starts at block 150", _TestNode(300, archive_start=150), "--mode", "full"
        )
        self.assertEqual(self.store.writes(), [])

    def test_corrupt_exports_are_never_uploaded(self) -> None:
        node = _TestNode(300)
        node.corrupt_history = True
        self.assert_not_published("does not match its SHA-256", node, "--mode", "full")
        node = _TestNode(300)
        node.advance_while_packing = True
        self.assert_not_published("changed while it was being exported", node, "--mode", "full")
        self.assertEqual(self.store.writes(), [])

    def test_exports_from_another_chain_are_refused(self) -> None:
        for reorged, message in (
            ({1}, "history does not end at block 300"),
            ({2}, "block 300 was reorganized during the export"),
        ):
            node = _TestNode(300)
            node.reorged_reads = reorged
            with self.subTest(message=message):
                self.assert_not_published(message, node, "--mode", "full")
        node = _TestNode(301)
        node.chain_id = 5
        self.assert_not_published("bootstrap chain_id is 5, expected 1", node, "--mode", "full")
        self.assertEqual(self.store.writes(), [])

    def test_an_object_that_fails_its_public_check_blocks_the_swap(self) -> None:
        self.public.wrong_length = "ethrexdb-code.tar.zst"
        self.assert_not_published("public check failed for .*code", _TestNode(300))

    def test_a_missing_published_object_blocks_the_swap(self) -> None:
        missing = _test_manifest()["archive_segments"][0]["key"]
        (self.store.root / missing).unlink()
        self.assert_not_published("is not in the bucket", _TestNode(300), "--mode", "full")

    def test_an_artifact_is_on_disk_before_it_is_declared_complete(self) -> None:
        synced = []
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "staging"
            digest = directory / ("a.zst" + SIDECAR_SUFFIX)

            def sync(path: Path) -> None:
                synced.append((path.name, digest.exists()))

            with unittest.mock.patch.object(sys.modules[__name__], "sync_to_disk", sync):
                staging = Staging(directory, lambda _line: None)
                staging.build("prefix/a.zst", lambda path: path.write_bytes(b"data") and None)
        self.assertEqual(
            synced,
            [
                (".partial-a.zst", False),
                ("staging", False),
                (digest.name, True),
                ("staging", True),
            ],
        )

    def test_an_interrupted_run_resumes_with_the_same_objects(self) -> None:
        node = _TestNode(300)
        self.store.fail_put = "ethrexdb-code.tar.zst"
        self.assert_not_published("injected failure", node, "--mode", "full")
        exports, uploaded = list(node.exports), self.store.writes()
        self.store.fail_put = None
        outcome = self.publish(node, "--mode", "full")
        self.assertEqual(node.exports, exports, "finished exports must be reused")
        self.assertEqual(len(uploaded) + outcome.uploaded, 12)
        self.assertEqual(len(set(self.store.writes())), len(self.store.writes()))

    def test_published_objects_are_never_overwritten(self) -> None:
        key = f"{_TEST_PREFIX}/state/state-v6-300-ethrexdb.dat.zst"
        self.store.seed(key, b"other")
        self.store.seed(key + SIDECAR_SUFFIX, b"other digest")
        self.assert_not_published("never overwritten", _TestNode(300), "--mode", "full")
        self.assertEqual(self.store.get(key), b"other")

    def test_a_concurrent_publish_is_detected(self) -> None:
        other = json.dumps({**_test_manifest(), "updated_at": "2030-01-09T00:00:00Z"}).encode()
        original = self.store.put

        def put(source: Path, key: str, *headers: str) -> None:
            original(source, key, *headers)
            if "/manifests/" in key:
                self.store.seed(self.manifest_key, other)

        self.store.put = put
        with self.assertRaisesRegex(PublishError, "another publisher is active"):
            self.publish(_TestNode(300), "--mode", "full")
        self.assertEqual(self.store.get(self.manifest_key), other)

    def test_a_stale_public_manifest_is_retried_then_reported(self) -> None:
        self.public.stale_reads = [self.base] * 30
        self.publish(_TestNode(300), "--mode", "history-only")
        self.public.stale_reads = [self.base] * 31
        with self.assertRaisesRegex(PublishError, "WAS replaced.*manifests/manifest-200-"):
            self.publish(_TestNode(400), "--mode", "history-only")

    def test_dry_run_changes_nothing(self) -> None:
        orphan = f"{_TEST_PREFIX}/state/orphan.dat.zst"
        self.store.seed(orphan, b"x")
        node = _TestNode(300)
        outcome = self.publish(node, "--mode", "full", "--dry-run", "--gc")
        self.assertEqual((outcome.target, outcome.history_segments), (300, 2))
        self.assertEqual((node.exports, self.store.events), ([], []))
        self.assertTrue((self.store.root / orphan).is_file())

    def test_the_next_full_publish_needs_the_next_archive(self) -> None:
        node = _TestNode(300)
        self.publish(node, "--mode", "full")
        node.durable = 400
        with self.assertRaisesRegex(PublishError, "Anchor a new archive"):
            self.publish(node, "--mode", "full")

        node = _TestNode(400, archive_start=300)
        self.publish(node, "--mode", "full", "--anchor-next")
        self.assertEqual(node.archives()["archive"], "400")
        node.durable = 500
        self.publish(node, "--mode", "full", "--anchor-next")
        self.assertEqual(
            [(s["from_block"], s["to_block"]) for s in self.live()["archive_segments"]][-3:],
            [(200, 300), (300, 400), (400, 500)],
        )

    def test_a_next_archive_that_cannot_be_built_stops_the_publish(self) -> None:
        node = _TestNode(300)
        node.anchor_error = PublishError("no space left")
        self.assert_not_published("no space left", node, "--anchor-next")
        self.assertEqual(node.archives(), {"archive": "200"})
        node.anchor_error = None
        self.publish(node, "--anchor-next")
        self.assertEqual(node.archives()["archive"], "300")

    def test_a_taken_name_for_the_replaced_archive_stops_the_run_before_it_exports(self) -> None:
        node = _TestNode(300)
        node.write_archive("archive.published-300", 7)
        self.assert_not_published("published-300 already exists", node, "--anchor-next")
        self.assertEqual((node.exports, self.store.writes()), ([], []))
        self.assertEqual(node.archives()["archive.published-300"], "7")

    def test_gc_after_a_publish_keeps_the_replaced_state(self) -> None:
        orphan = f"{_TEST_PREFIX}/state/orphan.dat.zst"
        self.store.seed(orphan, b"x")
        outcome = self.publish(_TestNode(300), "--mode", "full", "--gc")
        self.assertEqual(outcome.deleted, [orphan])
        for entry in listed_objects(_test_manifest()):
            self.assertTrue((self.store.root / entry["key"]).is_file(), entry["key"])


class AfterTheSwapTest(PublishCase):
    """What happens to the node once the manifest was replaced, and to the runs after that."""

    ANCHORED = {"archive": "300", "archive.published-300": "200"}
    FLAGS = ("--mode", "full", "--anchor-next")

    def assert_the_next_publish_works(self, node: _TestNode) -> None:
        node.durable = 400
        self.publish(node, *self.FLAGS)
        self.assertEqual(self.live()["archive_segments"][-1]["from_block"], 300)
        self.assertEqual(self.live()["state_snapshots"][0]["to_block"], 400)
        self.assertEqual(node.archives()["archive"], "400")

    def crash(self, node: _TestNode, *patch: Any) -> None:
        """Publish at block 300, and die where ``patch``, an object and the name and the
        replacement of one of its functions, says so."""
        with unittest.mock.patch.object(*patch), self.assertRaises(_Crash):
            self.publish(node, *self.FLAGS)

    def test_a_failed_public_check_does_not_keep_the_next_archive_from_starting(self) -> None:
        node = _TestNode(300)
        orphan = f"{_TEST_PREFIX}/state/orphan.dat.zst"
        self.store.seed(orphan, b"x")
        archives_at_check = []

        def stale(_key: str) -> bytes:
            archives_at_check.append(node.archives())
            return self.base

        with unittest.mock.patch.object(self.public, "get", stale):
            with self.assertRaisesRegex(
                PublishError,
                "300 was published and manifest.json WAS replaced, but the public check .* failed: "
                ".*previous manifest is mainnet/v1/manifests/manifest-200-",
            ):
                self.publish(node, *self.FLAGS, "--gc")
        self.assertEqual(archives_at_check[0], self.ANCHORED)
        self.assertEqual(node.archives(), self.ANCHORED)
        self.assertEqual(os.listdir(self.root / "work"), [], "the exports must still be deleted")
        self.assertTrue((self.store.root / orphan).is_file(), "clients may use the old manifest")
        self.assert_the_next_publish_works(node)

    def test_a_failed_cleanup_or_gc_is_reported_after_the_next_archive_started(self) -> None:
        rmtree = shutil.rmtree

        def failing(path: Path, *args: Any, **kwargs: Any) -> None:
            if Path(path).name.startswith("mainnet-300-"):
                raise OSError(5, "Input/output error")
            rmtree(path, *args, **kwargs)

        def delete(_key: str) -> None:
            raise PublishError("access denied")

        self.store.seed(f"{_TEST_PREFIX}/state/orphan.dat.zst", b"x")
        node = _TestNode(300)
        with (
            unittest.mock.patch.object(shutil, "rmtree", failing),
            unittest.mock.patch.object(self.store, "delete", delete),
            self.assertRaisesRegex(
                PublishError, "exports failed: .*Input/output error; gc failed: access denied"
            ),
        ):
            self.publish(node, *self.FLAGS, "--gc")
        self.assertEqual(node.archives(), self.ANCHORED)
        self.assert_the_next_publish_works(node)
        self.assertEqual(os.listdir(self.root / "work"), [])

    def failing_put(self, lands: bool, then_get: Any = None) -> Any:
        """The upload of the manifest raises, whether it ``lands`` or not. ``then_get`` replaces
        reads from the bucket after that."""
        put = self.store.put

        def replacement(source: Path, key: str, *headers: str) -> None:
            if key != self.manifest_key:
                return put(source, key, *headers)
            if lands:
                put(source, key, *headers)
            if then_get is not None:
                self.store.get = then_get
            raise PublishError("connection reset")

        return unittest.mock.patch.object(self.store, "put", replacement)

    def test_an_upload_that_fails_after_it_landed_counts(self) -> None:
        node = _TestNode(300)
        with self.failing_put(lands=True):
            self.publish(node, *self.FLAGS)
        self.assertEqual(self.live()["archive_segments"][-1]["to_block"], 300)
        self.assertEqual(node.archives(), self.ANCHORED)

    def test_an_upload_that_did_not_land_changes_nothing(self) -> None:
        node = _TestNode(300)
        with self.failing_put(lands=False):
            self.assert_not_published("^connection reset$", node, *self.FLAGS)
        self.assertEqual(node.archives(), {"archive": "200", "archive.next": "300"})
        # The node moves on, and what is left of the failed run is built again.
        node.durable = 350
        self.publish(node, *self.FLAGS)
        self.assertEqual(node.archives(), {"archive": "350", "archive.published-350": "200"})

    def test_the_bucket_is_read_again_until_it_answers(self) -> None:
        get, answers = self.store.get, [PublishError("timeout"), PublishError("timeout")]

        def flaky(key: str) -> bytes:
            if answers:
                raise answers.pop()
            return get(key)

        node = _TestNode(300)
        with self.failing_put(lands=True, then_get=flaky):
            self.publish(node, *self.FLAGS)
        self.assertEqual((node.archives(), answers), (self.ANCHORED, []))

    def test_an_upload_with_an_unknown_result_is_reported_as_such(self) -> None:
        def down(_key: str) -> bytes:
            raise PublishError("no route to host")

        get = self.store.get
        node = _TestNode(300)
        message = (
            "cannot tell whether manifest.json WAS replaced .*connection reset.*: "
            "no route to host.*manifests/manifest-200-"
        )
        with self.failing_put(lands=True, then_get=down):
            with self.assertRaisesRegex(PublishError, message):
                self.publish(node, *self.FLAGS)
        self.assertEqual(node.archives()["archive"], "200")
        # It had landed, and the next run finds out.
        self.store.get = get
        self.assertTrue(self.publish(node, *self.FLAGS).resumed)
        self.assertEqual(node.archives(), self.ANCHORED)

    def test_a_manifest_replaced_by_someone_else_is_detected(self) -> None:
        other = json.dumps({**_test_manifest(), "updated_at": "2030-01-09T00:00:00Z"}).encode()
        node = _TestNode(300)
        with self.failing_put(lands=False, then_get=lambda _key: other):
            with self.assertRaisesRegex(PublishError, "another publisher is active"):
                self.publish(node, *self.FLAGS)
        self.assertEqual(node.archives()["archive"], "200")

    def test_a_run_that_died_after_the_swap_is_finished_by_the_next_one(self) -> None:
        rename = Path.rename

        def die_after_the_manifest(
            store: _TestStore, source: Path, key: str, *headers: str
        ) -> None:
            put(store, source, key, *headers)
            if key == self.manifest_key:
                raise _Crash

        put = _TestStore.put

        def die_before(name: str) -> Callable[[Path, Path], Path]:
            def replacement(path: Path, target: Path) -> Path:
                if path.name == name:
                    raise _Crash
                return rename(path, target)

            return replacement

        def die(*_args: Any) -> None:
            raise _Crash

        old = {"archive": "200", "archive.next": "300"}
        half = {"archive.next": "300", "archive.published-300": "200"}
        for patch, left in (
            ((_TestStore, "put", die_after_the_manifest), old),
            ((Path, "rename", die_before("archive")), old),
            ((Path, "rename", die_before("archive.next")), half),
            ((_TestPublic, "get", die), self.ANCHORED),
        ):
            with self.subTest(left=left):
                self.setUp()
                node = _TestNode(300)
                self.crash(node, *patch)
                self.assertEqual(node.archives(), left)
                published, writes = self.store.get(self.manifest_key), self.store.writes()
                self.assertNotEqual(published, self.base)

                self.assertTrue(self.publish(node, *self.FLAGS, "--dry-run").resumed)
                self.assertEqual(node.archives(), left, "a dry run must not change anything")
                for _ in range(2):
                    outcome = self.publish(node, *self.FLAGS)
                    self.assertEqual((outcome.resumed, outcome.target), (True, 300))
                    self.assertEqual(node.archives(), self.ANCHORED)
                self.assertEqual(os.listdir(self.root / "work"), [])
                self.assertEqual(self.store.get(self.manifest_key), published)
                self.assertEqual(self.store.writes(), writes)
                self.assert_the_next_publish_works(node)

    def test_a_run_that_died_while_building_the_next_archive_is_repeated(self) -> None:
        node = _TestNode(300)
        node.anchor_error = _Crash()
        with self.assertRaises(_Crash):
            self.publish(node, *self.FLAGS)
        self.assertEqual(node.archives(), {"archive": "200", "archive.next": ""})
        self.assertEqual(self.store.get(self.manifest_key), self.base)
        node.anchor_error = None
        self.assertFalse(self.publish(node, *self.FLAGS).resumed)
        self.assertEqual(node.archives(), self.ANCHORED)

    def test_a_copy_of_an_earlier_publish_is_not_taken_for_half_a_swap(self) -> None:
        node = _TestNode(300)
        self.publish(node, *self.FLAGS)
        node.durable, node.anchor_error = 400, _Crash()
        with self.assertRaises(_Crash):
            self.publish(node, *self.FLAGS)
        self.assertEqual(node.archives(), {**self.ANCHORED, "archive.next": ""})
        node.anchor_error = None
        self.assert_the_next_publish_works(node)

    def test_half_a_swap_is_finished_after_the_node_tried_to_start(self) -> None:
        node = _TestNode(300)
        self.publish(node, *self.FLAGS)
        node.archive.rename(node.home / "archive.next")
        # The node creates an empty archive in place of the missing one, and then fails.
        node.write_archive("archive", None)
        self.assertTrue(self.publish(node, *self.FLAGS).resumed)
        self.assertEqual(node.archives(), {**self.ANCHORED, "archive.unused-300": ""})
        self.assert_the_next_publish_works(node)

    def test_nothing_is_finished_unless_the_node_matches_the_catalog(self) -> None:
        def stats_edit(old: str, new: str) -> Callable[[_TestNode], None]:
            return lambda node: node.stats_edits.append((old, new))

        def moved_on(node: _TestNode) -> None:
            node.durable = 350

        def behind(node: _TestNode) -> None:
            node.archive_end = 299

        def reorged(node: _TestNode) -> None:
            node.reorged_reads = {node.hash_reads + 1}

        def other_start(node: _TestNode) -> None:
            (node.archive / "CURRENT").write_text("150")

        def ahead(node: _TestNode) -> None:
            # The next archive is in place, but the node already wrote to it.
            node.archive_end = 301
            (node.archive / "CURRENT").write_text("300")

        next_root = _test_hash("root 300")
        for change, message in (
            (moved_on, "published segments end at 300.*snapshot-sync --state-only"),
            (behind, "archive ends at block 299, not 300"),
            (ahead, "already holds blocks up to 301"),
            (reorged, "block 300 is 0x.*but the published one is"),
            (other_start, "archive starts at block 150"),
            (stats_edit(_test_hash(200), _test_hash("x")), "different block 200"),
            (stats_edit(_test_hash("root 200"), _test_hash("x")), "different block 200"),
            (stats_edit(next_root, _test_hash("x")), "different block 300"),
            (stats_edit("4096", "8192"), "trie stride"),
            (stats_edit("sparse", "plain"), "archive mode"),
        ):
            with self.subTest(message=message):
                self.setUp()
                node = _TestNode(300)
                self.publish(node, "--mode", "full")
                published = self.store.get(self.manifest_key)
                change(node)
                before = node.archives()
                with self.assertRaisesRegex(PublishError, message):
                    self.publish(node, *self.FLAGS)
                self.assertEqual(node.archives(), before)
                self.assertEqual(self.store.get(self.manifest_key), published)

    def test_an_earlier_run_is_only_finished_for_the_block_that_was_asked_for(self) -> None:
        node = _TestNode(300)
        self.publish(node, "--mode", "full")
        for block in ("299", "301"):
            with self.assertRaisesRegex(PublishError, f"is {block}, but .* state is at block 300"):
                self.publish(node, *self.FLAGS, "--target-block", block)
        self.assertEqual(node.archives(), {"archive": "200"})
        self.assertTrue(self.publish(node, *self.FLAGS, "--target-block", "300").resumed)
        self.assertEqual(node.archives(), self.ANCHORED)

    def test_half_a_swap_is_not_finished_with_another_archive(self) -> None:
        node = _TestNode(300)
        self.publish(node, *self.FLAGS)
        shutil.rmtree(node.archive)
        node.write_archive("archive.next", 290)
        before = node.archives()
        with self.assertRaisesRegex(PublishError, "not an archive for block 300"):
            self.publish(node, *self.FLAGS)
        self.assertEqual(node.archives(), before)

    def test_a_node_that_was_started_meanwhile_stops_the_swap(self) -> None:
        node = _TestNode(300)
        build_next = node.build_next
        with contextlib.ExitStack() as running:

            def build(entry: dict[str, Any]) -> None:
                build_next(entry)
                running.enter_context(datadir_lock(node.home))

            with unittest.mock.patch.object(node, "build_next", build):
                self.assert_not_published("in use by an ethrex process", node, *self.FLAGS)
        self.assertEqual(node.archives()["archive"], "200")

    def test_a_request_to_stop_waits_until_the_next_archive_started(self) -> None:
        put, node = self.store.put, _TestNode(300)

        def stop(source: Path, key: str, *headers: str) -> None:
            if key == self.manifest_key:
                os.kill(os.getpid(), signal.SIGTERM)
            put(source, key, *headers)

        def terminate(_signal: int, _frame: Any) -> None:
            raise Terminated

        self.addCleanup(signal.signal, signal.SIGTERM, signal.signal(signal.SIGTERM, terminate))
        with unittest.mock.patch.object(self.store, "put", stop):
            with self.assertRaises(Terminated):
                self.publish(node, *self.FLAGS)
        self.assertNotEqual(self.store.get(self.manifest_key), self.base)
        self.assertEqual(node.archives(), self.ANCHORED)

    def test_a_thread_does_not_take_the_signals_that_are_held(self) -> None:
        ended, taken = threading.Event(), []
        self.addCleanup(ended.set)
        self.addCleanup(
            signal.signal, signal.SIGTERM, signal.signal(signal.SIGTERM, lambda *_: taken.append(1))
        )
        start_thread(ended.wait)
        with signals_held():
            os.kill(os.getpid(), signal.SIGTERM)
            time.sleep(0.05)
            self.assertEqual(taken, [])
        self.assertEqual(taken, [1])

    def test_only_the_newest_replaced_archive_is_kept(self) -> None:
        node = _TestNode(300)
        elsewhere = node.home / "elsewhere"
        elsewhere.mkdir()
        (elsewhere / "CURRENT").write_text("precious")
        node.write_archive("archive.published-120", 0)
        (node.home / "archive.published-200").symlink_to(elsewhere)
        untouched = [
            # Published nowhere, so the only copy.
            "archive.published-130",
            "archive.published-999",
            "archive.published-0120",
            "archive.published-120.bak",
            "archive.published-120-old",
            "archive.published-",
            "archive.published-x120",
            "archive2.published-120",
            "archive-published-120",
        ]
        for name in untouched:
            node.write_archive(name, 1)
        self.publish(node, *self.FLAGS)
        kept = {"archive", "archive.published-300", "archive.published-200", *untouched}
        self.assertEqual(set(node.archives()), kept)
        self.assertEqual((elsewhere / "CURRENT").read_text(), "precious")

        (node.home / "archive.published-200").unlink()
        node.durable = 400
        self.publish(node, *self.FLAGS)
        kept = {"archive", "archive.published-400", *untouched}
        self.assertEqual(set(node.archives()), kept)

    def test_replaced_archives_are_kept_unless_the_next_one_started(self) -> None:
        rename = Path.rename

        def failing(path: Path, target: Path) -> Path:
            if path.name == "archive.next":
                raise OSError(5, "Input/output error")
            return rename(path, target)

        node = _TestNode(300)
        for block in (120, 200):
            node.write_archive(f"archive.published-{block}", 0)
        with unittest.mock.patch.object(Path, "rename", failing):
            with self.assertRaisesRegex(PublishError, "starting the next archive failed: cannot"):
                self.publish(node, *self.FLAGS)
        left = {"archive", "archive.next", "archive.published-120", "archive.published-200"}
        self.assertEqual(set(node.archives()), left)
        self.publish(node, "--mode", "full", "--anchor-next")
        self.assertEqual(node.archives(), self.ANCHORED)

    def test_exports_of_abandoned_runs_are_deleted_before_new_ones_are_made(self) -> None:
        work = self.root / "work"
        work.mkdir()
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        (elsewhere / "bootstrap.tar.zst").write_bytes(b"precious")
        (work / "mainnet-251-0123456789ab").symlink_to(elsewhere)

        def leave(name: str, *files: str) -> str:
            (work / name).mkdir()
            for file in files:
                (work / name / file).write_bytes(b"x")
            return name

        leave("mainnet-250-0123456789ab", "bootstrap-mainnet-00000000-250.tar.zst")
        leave("mainnet-300-0123456789ab", ".partial-x", "bootstrap_meta.json")
        leave("mainnet-190-0123456789ab", "seg_100_190.json")
        history = leave("mainnet-260-0123456789ab", "seg_201_260.json")
        untouched = {
            "mainnet-251-0123456789ab",
            leave("mainnet-252-0123456789ab", "bootstrap.tar.zst", KEPT_MARKER),
            leave("mainnet-301-0123456789ab", "bootstrap.tar.zst"),
            leave("mainnet-250-0123456789a", "bootstrap.tar.zst"),
            leave("mainnet-253-0123456789AB", "bootstrap.tar.zst"),
            leave("mainnet-0250-0123456789ab", "bootstrap.tar.zst"),
            leave("mainnet-250-0123456789ab.bak", "bootstrap.tar.zst"),
            leave("sepolia-250-0123456789ab", "bootstrap.tar.zst"),
            leave("notes", "bootstrap.tar.zst"),
        }
        node = _TestNode(300)
        node.corrupt_history = True
        with self.assertRaisesRegex(PublishError, "does not match its SHA-256"):
            self.publish(node, *self.FLAGS)
        own = f"mainnet-300-{_test_hash(300)[2:14]}"
        # History alone could still be published at block 260.
        self.assertEqual(set(os.listdir(work)), {*untouched, history, own})

        node.corrupt_history = False
        self.publish(node, *self.FLAGS)
        self.assertEqual(set(os.listdir(work)), untouched)
        self.assertEqual((elsewhere / "bootstrap.tar.zst").read_bytes(), b"precious")

    def test_exports_that_were_asked_for_are_kept(self) -> None:
        node = _TestNode(300)
        self.publish(node, *self.FLAGS, "--keep-work")
        node.durable = 400
        self.publish(node, *self.FLAGS)
        name = f"mainnet-300-{_test_hash(300)[2:14]}"
        self.assertEqual(os.listdir(self.root / "work"), [name])
        self.assertIn("state-v6-300-ethrexdb.dat.zst", os.listdir(self.root / "work" / name))


class SpaceTest(PublishCase):
    """The preflight check, with small files and a small ``NEXT_ARCHIVE_BYTES``."""

    NEXT = 5000

    def setUp(self) -> None:
        super().setUp()
        self.work = self.root / "not" / "created" / "yet"
        self.node = _TestNode(300)
        module = sys.modules[__name__]
        for name, value in (
            ("NEXT_ARCHIVE_BYTES", self.NEXT),
            ("rpc_block", lambda _url, tag: (300, _test_hash(300)) if tag == "finalized" else None),
        ):
            patch = unittest.mock.patch.object(module, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        # 100 blocks of history as big as the last segment's, the state, the code, the archive,
        # and the bootstrap twice.
        history = sum(entry["size_bytes"] for entry in listed_objects(_test_segment(100, 200)[0]))
        self.history = history * 100 // 101
        archive = len("200")
        bootstrap = _test_manifest()["bootstraps"][0]["size_bytes"]
        self.need = self.history + 1000 + 1000 + archive + 2 * bootstrap
        self.need += self.need // 10

    def check(self, work: int, datadir: int, *flags: str, shared: bool = False) -> None:
        """Run the check with so many bytes free for the work dir and the datadir, which are on
        one filesystem if ``shared``."""
        existing = self.work if self.work.is_dir() else self.root
        free = {existing: work, self.node.home: datadir}
        devices = {existing: 1, self.node.home: 1 if shared else 2}
        args = parse_args(
            ["--work-dir", str(self.work), "--rpc-url", "https://rpc.example", *flags]
        )
        with (
            unittest.mock.patch.object(
                shutil, "disk_usage", lambda path: unittest.mock.Mock(free=free[path])
            ),
            unittest.mock.patch.object(
                sys.modules[__name__], "device_of", lambda path: devices[path]
            ),
        ):
            check_space(args, self.node, self.store, lambda _line: None)

    def files(self) -> dict[Path, tuple[int, int, int]]:
        found = [*self.root.rglob("*"), *self.node.home.parent.rglob("*")]
        return {path: _fingerprint(path) for path in found}

    def test_too_little_space_is_refused_and_nothing_is_changed(self) -> None:
        self.node.write_archive("archive.published-120", 0)
        with datadir_lock(self.node.home):
            before = self.files()
            self.check(self.need, self.NEXT, "--anchor-next")
            with self.assertRaisesRegex(
                PublishError, f"not enough disk space at {re.escape(str(self.root))}: "
            ):
                self.check(self.need - 1, 10**9, "--anchor-next")
            with self.assertRaisesRegex(
                PublishError, f"not enough disk space at {re.escape(str(self.node.home))}: "
            ):
                self.check(10**9, self.NEXT - 1, "--anchor-next")
            self.assertEqual(self.files(), before)
        self.assertEqual((self.node.commands, self.node.exports), ([], []))
        self.assertEqual(self.store.events, [])

    def test_directories_on_one_filesystem_share_its_space(self) -> None:
        both = self.need + self.NEXT
        self.check(both, both, "--anchor-next", shared=True)
        with self.assertRaisesRegex(
            PublishError, f"{re.escape(str(self.root))} and {re.escape(str(self.node.home))}"
        ):
            self.check(both - 1, both - 1, "--anchor-next", shared=True)

    def test_space_that_the_run_frees_or_reuses_counts_as_free(self) -> None:
        abandoned = self.work / "mainnet-250-0123456789ab"
        abandoned.mkdir(parents=True)
        (abandoned / "bootstrap.tar.zst").write_bytes(b"x" * 700)
        other = self.work / "mainnet-250-0123456789ab.bak"
        other.mkdir()
        (other / "bootstrap.tar.zst").write_bytes(b"x" * 700)
        self.check(self.need - 700, 0)
        with self.assertRaisesRegex(PublishError, "not enough disk space"):
            self.check(self.need - 701, 0)

    def test_history_alone_needs_space_for_nothing_else(self) -> None:
        shutil.rmtree(self.node.home)
        need = self.history + self.history // 10
        self.check(need, 0, "--mode", "history-only")
        with self.assertRaisesRegex(PublishError, "not enough disk space"):
            self.check(need - 1, 0, "--mode", "history-only")

    def test_a_node_without_the_files_to_publish_is_refused(self) -> None:
        (self.node.home / "ethrexdb.code").rename(self.node.home / "moved")
        with self.assertRaisesRegex(PublishError, "has no ethrexdb.code"):
            self.check(10**9, 10**9)
        (self.node.home / "moved").rename(self.node.home / "ethrexdb.code")
        self.node.archive.rename(self.node.home / "archive.next")
        self.check(10**9, 10**9)
        (self.node.home / "archive.next").rename(self.node.home / "moved")
        with self.assertRaisesRegex(PublishError, "there is no archive"):
            self.check(10**9, 10**9)

    def test_holes_in_files_take_no_space(self) -> None:
        path = self.root / "sparse"
        with path.open("wb") as handle:
            handle.truncate(1024**3)
        self.assertLess(used_bytes(path), 1024**2)
        self.assertEqual(used_bytes(self.root / "missing"), 0)

    @unittest.skipUnless(_UNIT.is_file(), f"needs {_UNIT.name}")
    def test_the_service_checks_the_space_before_it_stops_the_node(self) -> None:
        text = _UNIT.read_text(encoding="utf-8").replace("\\\n", " ")
        settings = [
            line.partition("=")[::2] for line in text.splitlines() if re.match(r"[A-Z]\w+=", line)
        ]
        before = [value for name, value in settings if name == "ExecStartPre"]
        preflight = next(i for i, value in enumerate(before) if " --preflight " in value)
        stop = next(i for i, value in enumerate(before) if "systemctl stop" in value)
        self.assertLess(preflight, stop)
        # Both commands get the same options, so that the check is for what the run does.
        command = dict(settings)["ExecStart"].split()
        checked = before[preflight].split()
        checked.remove("--preflight")
        self.assertEqual(
            [word for word in command if word not in checked], ["--gc", "--gc-grace-hours", "24"]
        )
        self.assertEqual([word for word in checked if word not in command], [])
        for name in ("TimeoutStartSec", "TimeoutStopSec"):
            self.assertRegex(dict(settings)[name], r"^[0-9]+(h|min)$")


class LocalFilesTest(unittest.TestCase):
    STATS = (
        "archive          /data/mainnet/archive\n"
        "mode             sparse\n"
        "layout version   3\n"
        "trie stride      4096 blocks\n"
        "archived blocks  0..=300\n"
        f"pivot base       200 ({_test_hash(200)}, state {_test_hash('root 200')})\n"
        "mounted segments 2\n"
        f"  seg-00000000-00000120    blocks 0..=120 (end {_test_hash(120)})\n"
        "disk edge block  300\n"
        "head block       310 (blocks above the disk edge are re-executed)\n"
    )

    def setUp(self) -> None:
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)

    def test_archive_stats_decide_whether_the_delta_fits(self) -> None:
        stats = parse_stats(self.STATS)
        self.assertEqual((stats.durable_block, stats.highest), (300, 300))
        tip = _test_manifest()["archive_segments"][1]
        check_archive_delta(stats, tip, 300)
        for old, new, message in (
            ("mode             sparse", "mode             plain", "archive mode"),
            ("4096 blocks", "8192 blocks", "trie stride"),
            ("base       200", "base       150", "starts at block 150"),
            ("mounted segments 2\n", "", "starts at block 0"),
            (_test_hash("root 200"), _test_hash("x"), "different block 200"),
            ("0..=300", "0..=299", "ends at block 299"),
        ):
            self.assertIn(old, self.STATS)
            with self.subTest(message=message), self.assertRaisesRegex(PublishError, message):
                check_archive_delta(parse_stats(self.STATS.replace(old, new)), tip, 300)

    def test_state_outside_the_published_files_is_refused(self) -> None:
        for name in ("ethrexdb.dat", "ethrexdb.code", "ethrexdb.code.cidx", "ethrexdb.dat.prev"):
            (self.root / name).write_bytes(b"x")
        check_state_files(self.root)
        (self.root / "ethrexdb.code").rename(self.root / "moved")
        with self.assertRaisesRegex(PublishError, "has no ethrexdb.code"):
            check_state_files(self.root)
        (self.root / "moved").rename(self.root / "ethrexdb.code")
        for name in ("ethrexdb.dat.drun.manifest", "ethrexdb.pivot_manifest"):
            (self.root / name).write_bytes(b"x")
            with self.assertRaisesRegex(PublishError, "outside ethrexdb.dat"):
                check_state_files(self.root)
            (self.root / name).unlink()

    def test_rocksdb_directories_are_packed_completely_or_not_at_all(self) -> None:
        for name in ("CURRENT", "MANIFEST-000005", "000012.sst", "000013.log", "LOCK", "LOG"):
            (self.root / name).write_bytes(b"x")
        (self.root / "segments").mkdir()
        (self.root / "pending_rollback.1_2_ab.bin").write_bytes(b"x")
        skipped = _ARCHIVE_SKIPPED
        names = [path.name for path in rocksdb_members(self.root, skipped=skipped)]
        self.assertEqual(names, ["000012.sst", "000013.log", "CURRENT", "MANIFEST-000005"])
        with self.assertRaisesRegex(PublishError, "unexpected entry 'pending_rollback"):
            rocksdb_members(self.root)
        (self.root / "000014.sst").symlink_to(self.root / "000012.sst")
        with self.assertRaisesRegex(PublishError, "unexpected entry '000014.sst'"):
            rocksdb_members(self.root, skipped=skipped)

    def test_a_locked_datadir_is_refused(self) -> None:
        with datadir_lock(self.root):
            with self.assertRaisesRegex(PublishError, "in use by an ethrex process"):
                with datadir_lock(self.root):
                    self.fail("the lock was taken twice")
        with datadir_lock(self.root):
            pass

    def test_client_key_resolution(self) -> None:
        for key, expected in (
            ("mainnet/v1/state/a", "mainnet/v1/state/a"),
            ("mainnet/v2/state/a", "mainnet/v2/state/a"),
            ("/state/a", "mainnet/v1/state/a"),
            ("https://elsewhere.example/a", None),
        ):
            self.assertEqual(resolve_object_key(key, _TEST_PREFIX), expected)

    def test_public_url_must_be_an_https_origin(self) -> None:
        self.assertEqual(check_public_base_url("https://cdn.example/"), "https://cdn.example")
        for url in ("http://cdn.example", "https://cdn.example/x", "ftp://cdn.example", "cdn"):
            with self.subTest(url=url), self.assertRaises(PublishError):
                check_public_base_url(url)

    @unittest.skipUnless(shutil.which("zstd"), "needs the zstd binary")
    def test_packed_archives_are_plain_and_reproducible(self) -> None:
        files = [self.root / "a.sst", self.root / "b.sst"]
        files[0].write_bytes(os.urandom(3_000_000))
        os.link(files[0], files[1])
        packs = [self.root / "one.tar.zst", self.root / "two.tar.zst"]
        for pack in packs:
            compress_tar(files, pack, 1)
            check_zstd(pack)
            os.utime(files[0], (1, 1))
        self.assertEqual(sha256_file(packs[0]), sha256_file(packs[1]))
        raw = subprocess.run(["zstd", "-dcq", str(packs[0])], capture_output=True, check=True)
        with tempfile.TemporaryFile() as handle:
            handle.write(raw.stdout)
            handle.seek(0)
            with tarfile.open(fileobj=handle) as tar:
                members = tar.getmembers()
                self.assertEqual([m.name for m in members], ["a.sst", "b.sst"])
                self.assertTrue(all(m.type == tarfile.REGTYPE for m in members))
                self.assertEqual(tar.extractfile("b.sst").read(), files[0].read_bytes())

        packs[0].write_bytes(packs[0].read_bytes()[:-100])
        with self.assertRaisesRegex(PublishError, "zstd -t rejected"):
            check_zstd(packs[0])

    def test_files_modified_while_packing_are_detected(self) -> None:
        path = self.root / "CURRENT"
        path.write_bytes(b"MANIFEST-1")
        with self.assertRaisesRegex(PublishError, "changed while it was packed"):
            with unchanged([path]):
                path.write_bytes(b"MANIFEST-22")


class ReportTest(unittest.TestCase):
    WEBHOOK = "https://hooks.example.com/services/T0EXAMPLE/B0EXAMPLE/tok3nEXAMPLEtok3n"
    RPC = "https://rpc.example.com/v3/0123456789abcdef-key"
    R2 = SecretsTest.VALUES

    def run_main(
        self, *flags: str, result: Any = None, post: Any = None, run: Any = None
    ) -> tuple[int, str, list[urllib.request.Request]]:
        """``main`` with ``run`` in place of ``run_publish``, or with that giving or raising
        ``result``, and the webhook raising ``post``: the exit code, everything printed, and the
        requests the webhook got."""
        requests: list[urllib.request.Request] = []

        def urlopen(request: urllib.request.Request, timeout: float) -> Any:
            self.assertLessEqual(timeout, 10)
            requests.append(request)
            if post is not None:
                raise post
            return contextlib.nullcontext()

        output = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as tmp,
            unittest.mock.patch.dict(os.environ, {**self.R2, "SLACK_WEBHOOK_URL": self.WEBHOOK}),
            unittest.mock.patch.object(urllib.request, "urlopen", urlopen),
            unittest.mock.patch.object(shutil, "which", return_value="/bin/true"),
            unittest.mock.patch.object(
                sys.modules[__name__], "run_publish", side_effect=run or [result]
            ),
            contextlib.redirect_stdout(output),
            contextlib.redirect_stderr(output),
        ):
            code = main(["--work-dir", tmp, "--rpc-url", self.RPC, *flags])
        return code, output.getvalue(), requests

    def outcome(self) -> Outcome:
        return Outcome(
            target=26703112,
            history_segments=2,
            uploaded=12,
            uploaded_bytes=5 * 1024**3,
            backup_key="mainnet/v1/manifests/manifest-1.json",
            deleted=["a", "b"],
        )

    def text_of(self, request: urllib.request.Request) -> str:
        self.assertEqual(request.get_header("Content-type"), "application/json")
        payload = json.loads(request.data)
        self.assertEqual([block["type"] for block in payload["blocks"]], ["header", "section"])
        self.assertEqual(payload["text"], payload["blocks"][0]["text"]["text"])
        return payload["text"] + "\n" + payload["blocks"][1]["text"]["text"]

    def test_a_publish_reports_its_block_size_and_duration(self) -> None:
        code, _, requests = self.run_main(result=self.outcome())
        self.assertEqual((code, len(requests)), (0, 1))
        self.assertEqual(requests[0].full_url, self.WEBHOOK)
        text = self.text_of(requests[0])
        self.assertIn("✅ mainnet archive snapshot (full) published", text)
        self.assertIn("*Block:* `26703112`", text)
        self.assertIn("*Uploaded:* 5.0 GiB in 12 objects", text)
        self.assertRegex(text, r"\*Elapsed:\* \d+s")
        self.assertEqual(
            [human_duration(n) for n in (59.9, 61, 3 * 3600 + 125)], ["59s", "1m 1s", "3h 2m"]
        )

    def test_a_webhook_given_as_an_option_is_used(self) -> None:
        other = "https://hooks.example.com/services/T1EXAMPLE/B1EXAMPLE/0therTOKENvalue"
        code, output, requests = self.run_main("--slack-webhook", other, result=self.outcome())
        self.assertEqual((code, requests[0].full_url), (0, other))
        self.assertNotIn("0therTOKENvalue", output)

    def test_a_failed_post_does_not_fail_a_publish(self) -> None:
        url = self.WEBHOOK
        for error in (
            urllib.error.HTTPError(url, 500, f"error at {url}", None, None),
            urllib.error.URLError(f"cannot reach {url}"),
            TimeoutError(url),
            http.client.InvalidURL(url),
            ValueError(url),
        ):
            code, output, requests = self.run_main(result=self.outcome(), post=error)
            self.assertEqual((code, len(requests)), (0, 1))
            self.assertIn(f"Slack notification failed: {type(error).__name__}", output)
            self.assertNotIn("hooks.example.com", output)
        for url in ("not a url", "http://hooks.example.com/x", "file:///etc/hosts", "https://["):
            code, output, requests = self.run_main("--slack-webhook", url, result=self.outcome())
            self.assertEqual((code, requests), (0, []))
            self.assertIn("Slack notification failed: ValueError", output)

    def test_a_failure_is_reported_and_keeps_its_exit_code(self) -> None:
        for post in (None, TimeoutError()):
            code, output, requests = self.run_main(
                result=PublishError("the archive ends at block 9, not 10"), post=post
            )
            self.assertEqual((code, len(requests)), (1, 1))
            self.assertIn("ERROR: the archive ends at block 9, not 10", output)
            text = self.text_of(requests[0])
            self.assertIn("❌ mainnet archive snapshot (full) failed", text)
            self.assertIn("the archive ends at block 9, not 10", text)
        code, output, requests = self.run_main(result=OSError(28, "No space left on device"))
        self.assertEqual((code, len(requests)), (1, 1))
        self.assertIn("No space left on device", self.text_of(requests[0]))

    def test_nothing_shown_or_sent_holds_a_secret(self) -> None:
        secrets = [self.WEBHOOK, self.RPC, *self.R2.values()]
        secrets += ["tok3nEXAMPLEtok3n", "0123456789abcdef-key", "acct0123", "T0EXAMPLE"]
        secrets.append(urllib.parse.quote(self.R2["R2_SECRET_ACCESS_KEY"], safe=""))
        message = " ".join(secrets)
        for error in (PublishError(message), RuntimeError(message)):
            _, output, requests = self.run_main(result=error)
            sent = self.text_of(requests[0])
            for secret in secrets:
                self.assertNotIn(secret, output)
                self.assertNotIn(secret, sent)
            self.assertIn("<redacted>", output)
            self.assertIn("&lt;redacted&gt;", sent)

        # A secret that the length limit would cut is gone before the cut.
        reason = "x" * 490 + self.R2["R2_SECRET_ACCESS_KEY"]
        lines = failure_report("label", reason, 1, self.R2.values()).lines
        self.assertNotIn("s3cr3t", lines[0])
        self.assertEqual(url_secrets("https://rpc.example.com/v1"), {"https://rpc.example.com/v1"})

    def test_a_reason_is_shown_as_plain_text_and_kept_short(self) -> None:
        report = failure_report("label", "```<!channel> & " + "<" * 5000, 1, ())
        self.assertNotIn("<!channel>", report.lines[0])
        self.assertIn("&lt;!channel&gt; &amp;", report.lines[0])
        self.assertEqual(report.lines[0].count("```"), 2)
        section = report.payload()["blocks"][1]["text"]["text"]
        self.assertTrue(section.endswith("*Elapsed:* 1s"))

    def test_a_finished_earlier_run_is_reported_as_such(self) -> None:
        outcome = Outcome(target=26703112, resumed=True)
        code, _, requests = self.run_main(result=outcome)
        self.assertEqual((code, len(requests)), (0, 1))
        text = self.text_of(requests[0])
        self.assertIn("finished the publish of an earlier run", text)
        self.assertIn("*Block:* `26703112`", text)
        self.assertNotIn("Rollback", text)

    def test_a_run_ended_by_sigterm_is_reported(self) -> None:
        self.addCleanup(signal.signal, signal.SIGTERM, signal.getsignal(signal.SIGTERM))

        def hang(*_args: Any) -> None:
            os.kill(os.getpid(), signal.SIGTERM)
            time.sleep(30)

        code, output, requests = self.run_main(run=hang)
        self.assertEqual((code, len(requests)), (143, 1))
        self.assertIn("stopped by SIGTERM", output)
        self.assertIn("stopped by SIGTERM", self.text_of(requests[0]))

    def test_the_preflight_check_only_reports_a_failure(self) -> None:
        def published(*_args: Any) -> None:
            self.fail("--preflight must not publish")

        checked = []
        for failure in (None, PublishError("not enough disk space: 1 B free")):

            def check(*args: Any) -> None:
                checked.append(args)
                if failure is not None:
                    raise failure

            with unittest.mock.patch.object(sys.modules[__name__], "check_space", check):
                code, output, requests = self.run_main("--preflight", run=published)
            self.assertEqual((code, len(requests)), (0, 0) if failure is None else (1, 1))
        self.assertEqual(len(checked), 2)
        self.assertIn("ERROR: not enough disk space", output)
        self.assertIn("not enough disk space", self.text_of(requests[0]))

    def test_a_dry_run_or_no_webhook_posts_nothing(self) -> None:
        for flags in (["--dry-run"], ["--slack-webhook", ""]):
            code, _, requests = self.run_main(*flags, result=self.outcome())
            self.assertEqual((code, requests), (0, []))

    def test_child_processes_do_not_get_the_webhook_or_the_rpc(self) -> None:
        ambient = {SLACK_VARIABLE: self.WEBHOOK, RPC_VARIABLE: self.RPC, "KEPT": "1"}
        with unittest.mock.patch.dict(os.environ, {**self.R2, **ambient}):
            self.assertEqual(parse_args([]).rpc_url, self.RPC)
            self.assertEqual({*scrubbed_environ()} & {*self.R2, *ambient}, {"KEPT"})


class NextArchiveTest(unittest.TestCase):
    """The archive swap, with a script in place of ``ethrex``."""

    ENTRY = _test_file("archive/archive-sparse-4096-200-300.tar.zst", 300, from_block=200)

    def setUp(self) -> None:
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.archive = self.root / "mainnet" / "archive"
        self.archive.mkdir(parents=True)
        (self.archive / "CURRENT").write_text("published")
        self.calls = self.root / "calls"

    def node(self, anchored: str = _test_hash(300), anchor_code: int = 0) -> EthrexNode:
        script = self.root / "ethrex"
        script.write_text(
            "#!/bin/sh\n"
            f'echo "$@" >> {self.calls}\n'
            'if [ "$2" = anchor-pivot ]; then\n'
            '  while [ "$1" != --archive.datadir ]; do shift; done\n'
            f'  mkdir "$2" && echo next > "$2/CURRENT"; exit {anchor_code}\n'
            "fi\n"
            "echo 'mode               sparse'\necho 'trie stride        4096 blocks'\n"
            "echo 'archived blocks    none yet; serves from block 300'\n"
            f"echo 'pivot base         300 ({anchored}, state {_test_hash('root 300')})'\n"
            "echo 'disk edge block    300'\n"
        )
        script.chmod(0o755)
        args = parse_args(["--datadir", str(self.root), "--ethrex-bin", str(script)])
        return EthrexNode(args, lambda _line: None)

    def files(self) -> dict[str, str]:
        found = sorted((self.root / "mainnet").iterdir())
        return {path.name: (path / "CURRENT").read_text().strip() for path in found}

    def test_the_new_archive_takes_the_place_of_the_published_one(self) -> None:
        node = self.node()
        node.build_next(self.ENTRY)
        self.assertEqual(self.files(), {"archive": "published", "archive.next": "next"})
        synced: list[Path] = []
        with unittest.mock.patch.object(sys.modules[__name__], "sync_to_disk", synced.append):
            kept = node.install_next(300)
        self.assertEqual(kept.name, "archive.published-300")
        self.assertEqual(self.files(), {"archive": "next", "archive.published-300": "published"})
        # The names it swapped outlive a power loss.
        self.assertEqual(synced, [self.archive.parent])
        anchor = self.calls.read_text().splitlines()[0]
        self.assertIn("--archive.mode sparse", anchor)
        self.assertIn("--archive.trie-stride 4096", anchor)

    def test_a_failed_or_wrong_anchor_leaves_the_archive_in_place(self) -> None:
        for node in (self.node(anchor_code=1), self.node(anchored=_test_hash("other"))):
            with self.assertRaises(PublishError):
                node.build_next(self.ENTRY)
            self.assertEqual(self.files(), {"archive": "published"})

    def test_a_failed_swap_is_undone(self) -> None:
        rename = Path.rename

        def failing(path: Path, target: Path) -> Path:
            if path.name == "archive.next":
                raise OSError(5, "Input/output error")
            return rename(path, target)

        node = self.node()
        node.build_next(self.ENTRY)
        with unittest.mock.patch.object(Path, "rename", failing):
            with self.assertRaisesRegex(PublishError, "Input/output error"):
                node.install_next(300)
        self.assertEqual(self.files(), {"archive": "published", "archive.next": "next"})

    def test_only_a_directory_of_an_unfinished_run_is_replaced(self) -> None:
        kept, following = (
            self.archive.with_name(name) for name in ("archive.published-300", "archive.next")
        )
        following.mkdir()
        (following / "CURRENT").write_text("unfinished")
        self.node().build_next(self.ENTRY)
        self.assertEqual(self.files()["archive.next"], "next")
        shutil.rmtree(following)

        for path, message in ((kept, "already exists"), (following, "is not a directory")):
            path.symlink_to(self.archive)
            with self.assertRaisesRegex(PublishError, message):
                self.node().build_next(self.ENTRY)
            self.assertEqual(self.files(), {"archive": "published", path.name: "published"})
            path.unlink()


def run_self_test() -> int:
    suite = unittest.TestSuite()
    for case in (
        ManifestTest,
        SecretsTest,
        GarbageCollectionTest,
        PublishTest,
        AfterTheSwapTest,
        SpaceTest,
        LocalFilesTest,
        ReportTest,
        NextArchiveTest,
    ):
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(case))
    result = unittest.TextTestRunner(verbosity=1).run(suite)
    for test, reason in result.skipped:
        print(f"SKIPPED {test.id()}: {reason}", file=sys.stderr)
    print(f"SELF-TEST {'PASS' if result.wasSuccessful() else 'FAIL'}: {result.testsRun} tests")
    return 0 if result.wasSuccessful() else 1


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def parse_args(argv: Optional[list[str]] = None) -> argparse.Namespace:
    parser = RedactingParser(
        description="Extend a published archive snapshot catalog to a newer block"
    )
    add = parser.add_argument
    add("--self-test", action="store_true", help="run the offline self-tests and exit")
    add("--dry-run", action="store_true", help="show the plan; export, upload and delete nothing")
    add(
        "--preflight",
        action="store_true",
        help="only check that the disk has room for a publish with these options; the node can "
        "be running",
    )
    add(
        "--mode",
        choices=("full", "history-only"),
        default="full",
        help="full: history, state, bootstrap and archive delta; history-only: chain history",
    )

    source = parser.add_argument_group("stopped node")
    add = source.add_argument
    add("--ethrex-bin", default="ethrex", help="ethrex binary built with the archive feature")
    add("--network", default="mainnet", help="mainnet, sepolia, hoodi, ...")
    add(
        "--datadir",
        type=Path,
        default=Path("./archive-data"),
        help="the --datadir the node runs with (its database is in <datadir>/<network>)",
    )
    add(
        "--archive-delta-dir",
        type=Path,
        help="archive database covering the last published segment's end up to the target block "
        "(default: <datadir>/<network>/archive)",
    )
    add(
        "--target-block",
        type=int,
        help="block to publish (default: the finalized block of --rpc-url in history-only mode, "
        "else the node's durable block)",
    )
    add(
        "--rpc-url",
        default=os.environ.get(RPC_VARIABLE) or None,
        help="independent RPC to check finality and the target's hash against "
        f"(default: {RPC_VARIABLE}, which unlike this option does not show in the process list)",
    )
    add("--history-segment-blocks", type=int, default=DEFAULT_HISTORY_SEGMENT_BLOCKS)
    add("--fork-label", help="label of new history segments (default: newest active fork)")
    add("--zstd-level", type=int, default=3, choices=range(1, 20), metavar="1..19")
    add(
        "--work-dir",
        type=Path,
        default=Path("./archive_publish_work"),
        help="scratch space for the compressed exports; an interrupted run resumes from it",
    )
    add("--keep-work", action="store_true", help="keep the exports after a successful publish")
    add(
        "--anchor-next",
        action="store_true",
        help="after a full publish, replace the node's archive with one that starts at the "
        "published block, as the next full publish needs; the current one is kept beside it, and "
        "those that earlier publishes replaced are deleted",
    )

    target = parser.add_argument_group("destination")
    add = target.add_argument
    add("--r2-env", type=Path, help=f"file with {', '.join(R2_VARIABLES)} (default: environment)")
    add("--r2-prefix", help="catalog location in the bucket (default: <network>/v1)")
    add("--public-base-url", default="https://snapshots.ethrex.io")
    add("--rclone-bin", default="rclone")
    add("--gc", action="store_true", help="after publishing, delete unreferenced old objects")
    add(
        "--gc-grace-hours",
        type=float,
        default=24.0,
        help="keep the objects of manifests replaced less than this long ago (default: 24, "
        f"minimum: {MIN_GC_GRACE_HOURS:g})",
    )
    add(
        "--slack-webhook",
        default=os.environ.get(SLACK_VARIABLE) or None,
        help=f"post the result to this Slack webhook (default: {SLACK_VARIABLE}, which unlike "
        "this option does not show in the process list)",
    )
    args = parser.parse_args(argv)

    if args.r2_prefix is None:
        args.r2_prefix = f"{args.network}/v1"
    args.r2_prefix = args.r2_prefix.strip("/")
    if re.fullmatch(r"[a-z0-9-]+", args.network) is None:
        parser.error("--network must be a network name")
    if re.fullmatch(r"[\w-][\w.-]*(/[\w-][\w.-]*)*", args.r2_prefix, re.ASCII) is None:
        parser.error("--r2-prefix must be a plain path such as mainnet/v1")
    if args.anchor_next and (args.mode != "full" or args.archive_delta_dir is not None):
        parser.error("--anchor-next needs --mode full and the node's own archive")
    if args.preflight and args.dry_run:
        parser.error("--preflight and --dry-run exclude each other")
    if args.history_segment_blocks < 1:
        parser.error("--history-segment-blocks must be positive")
    if not args.gc_grace_hours >= MIN_GC_GRACE_HOURS:
        parser.error(f"--gc-grace-hours must be at least {MIN_GC_GRACE_HOURS:g}")
    return args


def open_store(args: argparse.Namespace) -> Optional[RcloneStore]:
    """Connect to the bucket. A dry run may go without credentials."""
    if args.dry_run and args.r2_env is None and not all(map(os.environ.get, R2_VARIABLES)):
        return None
    settings = load_r2_env(args.r2_env, dict(os.environ))
    require(shutil.which(args.rclone_bin) is not None, f"{args.rclone_bin} not found")
    return RcloneStore(settings, args.rclone_bin)


def main(argv: Optional[list[str]] = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()
    label = f"{args.network} archive snapshot ({args.mode})"
    secrets = url_secrets(args.slack_webhook) | url_secrets(args.rpc_url)
    webhook = None if args.dry_run else args.slack_webhook
    started = time.monotonic()

    def log(line: str) -> None:
        log_line(redact(line, secrets))

    def failed(reason: str) -> None:
        print(f"ERROR: {redact(reason, secrets)}", file=sys.stderr)
        elapsed = time.monotonic() - started
        notify_slack(webhook, failure_report(label, reason, elapsed, secrets), log)

    def terminate(_signal: int, _frame: Any) -> NoReturn:
        # Another one must not cut the report short.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        raise Terminated

    signal.signal(signal.SIGTERM, terminate)
    try:
        store = open_store(args)
        if store is not None:
            secrets |= store.settings.secrets
        public = PublicEndpoint(args.public_base_url, timeout=60)
        node = EthrexNode(args, log)
        if args.dry_run:
            run_publish(args, node, store, public, log)
            return 0
        for tool in ("zstd", args.ethrex_bin):
            require(shutil.which(tool) is not None, f"{tool} not found")
        if args.preflight:
            check_space(args, node, store, log)
            return 0
        with work_dir_lock(args.work_dir):
            outcome = run_publish(args, node, store, public, log)
    except PublishError as exc:
        failed(str(exc))
        return 1
    except KeyboardInterrupt:
        print("interrupted", file=sys.stderr)
        return 130
    except Terminated:
        failed("stopped by SIGTERM before it was done")
        return 143
    except Exception as exc:
        print(redact(traceback.format_exc(), secrets), file=sys.stderr)
        failed(f"{type(exc).__name__}: {exc}")
        return 1
    notify_slack(webhook, success_report(label, outcome, time.monotonic() - started), log)
    return 0


if __name__ == "__main__":
    sys.exit(main())
