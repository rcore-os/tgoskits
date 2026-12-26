"""Publish verified external inputs by name and retire superseded versions."""

from contextlib import contextmanager, suppress
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import time

import blob_cache as blobs
from cargo_cache import ZEPHYR_LABEL, cache_root, locked, mounted


def entry(root, key):
    path = root
    for index, part in enumerate(key):
        if not re.fullmatch(r"[\w-][\w.+-]{0,200}", part):
            raise ValueError("Invalid asset name")
        path = path / part
        if index < len(key) - 1 and path.is_symlink():
            raise ValueError("Unsafe asset directory")
    return path


def links(root, categories):
    for category in categories:
        folder = root / category
        if folder.is_symlink():
            raise ValueError("Unsafe asset directory")
        if not folder.is_dir():
            continue
        if category == "images":
            folders = (p for p in folder.iterdir() if not p.is_symlink() and p.is_dir())
        else:
            folders = (folder,)
        for directory in folders:
            for path in directory.iterdir():
                if path.is_symlink():
                    yield path


def references(root, payload):
    # Different logical names may share a digest.
    categories = ("sources",) if payload.name == "source" else ("images", "firmware", "toolchains")
    return any(os.readlink(path) == os.path.relpath(payload, path.parent)
               for path in links(root, categories))


def sweep(*, delete, protected=frozenset()):
    """Release the blob inventory lock before taking the publication lock."""
    healthy = blobs.sweep(delete=delete, protected=protected)
    if delete:
        prune_links()
    return healthy


def prune_links():
    """Remove abandoned publication links and pointers to evicted cache entries."""
    root = cache_root("assets")
    if not root.is_dir():
        return
    with locked(root, wait=True):
        for path in links(root, ("images", "firmware", "toolchains", "sources")):
            if re.fullmatch(r"\.next-[0-9a-f]{16}", path.name):
                path.unlink()
            elif not path.exists():
                source = path.parent == root / "sources"
                store = cache_root("zephyr-v1" if source else "inputs-v1")
                with suppress(ValueError):
                    previous(path, store / "placeholder" / ("source" if source else "data"))
                    path.unlink()


def retire(root, payload):
    """Hold the publication lock. Never wait for an in-flight reader or writer."""
    folder = payload.parent
    if not folder.is_dir() or folder.is_symlink() or references(root, payload):
        return
    with suppress(BlockingIOError, FileNotFoundError):
        with locked(folder):
            if payload.name == "source":
                if any(p.name not in ("source", "partial") or p.is_symlink() for p in folder.iterdir()):
                    return
                if mounted(folder.name, ZEPHYR_LABEL):
                    return
            elif not blobs.managed(folder):
                return
            shutil.rmtree(folder)


def previous(link, payload):
    if not link.is_symlink():
        if link.exists():
            raise ValueError("Unmanaged asset entry")
        return None
    target = Path(os.readlink(link))
    pattern = r"[0-9a-f]{40}" if payload.name == "source" else blobs.DIGEST
    digest = target.parent.name
    old = payload.parent.parent / digest / payload.name
    if not re.fullmatch(pattern, digest) or str(target) != os.path.relpath(old, link.parent):
        raise ValueError("Unsafe asset reference")
    return old


def replace_link(root, key, payload, stamp):
    """Publish under the asset lock without letting a slower, older reader roll back a pin."""
    link = entry(root, key)
    link.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    old = previous(link, payload)
    if old and link.lstat().st_mtime_ns >= stamp:
        return
    temp = link.with_name(".next-" + secrets.token_hex(8))
    temp.symlink_to(os.path.relpath(payload, link.parent))
    try:
        os.utime(temp, ns=(stamp, stamp), follow_symlinks=False)
        temp.replace(link)
    finally:
        temp.unlink(missing_ok=True)
    if old and old != payload:
        try:
            retire(root, old)
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            blobs.warn(f"Asset cleanup deferred ({type(exc).__name__})")


@contextmanager
def publish(keys, payload, lease, *, stamp=None):
    """Switch names only after verification, retaining the underlying read lease."""
    root = cache_root("assets")
    stamp = time.time_ns() if stamp is None else stamp
    ready = False
    try:
        with lease as value:
            with locked(root, create=True, wait=True):
                ready = True
                for key in keys:
                    replace_link(root, key, payload, stamp)
            yield value
    finally:
        if ready:
            try:
                with locked(root, wait=True):
                    retire(root, payload)
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                blobs.warn(f"Asset cleanup deferred ({type(exc).__name__})")


@contextmanager
def blob(keys, url, digest, *, keep=(), protected=frozenset(), stamp=None, **options):
    root = cache_root("assets")
    payload = cache_root("inputs-v1") / digest / "data"
    with locked(root, create=True, wait=True):
        pins = set(protected or ())
        for key in set(keys).union(keep):
            old = previous(entry(root, key), payload)
            if old:
                pins.add(old.parent.name)
    lease = blobs.open_blob(url, digest, protected=pins if protected is not None else None, **options)
    with publish(keys, payload, lease, stamp=stamp) as src:
        yield src
