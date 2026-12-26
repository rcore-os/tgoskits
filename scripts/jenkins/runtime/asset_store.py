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
import cache
from cache import cache_root, locked

ZEPHYR_LABEL = "org.tgoskits.jenkins.zephyr"
SOURCE_FILES = ("source", "partial")
REVISION = r"[0-9a-f]{40}"
EVICTED = ".evicted-"


def sweep_sources(delete):
    return cache.sweep(cache_root("zephyr-v1"), ZEPHYR_LABEL, REVISION, SOURCE_FILES, delete)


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
                if path.is_symlink() and not path.name.startswith(EVICTED):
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


def prune_links(evicted=None):
    """Keep the generation of an evicted entry without retaining its payload."""
    root = cache_root("assets")
    if not root.is_dir():
        return
    categories = ("images", "firmware", "toolchains")
    if evicted is None:
        categories += ("sources",)
    with locked(root, wait=True):
        for path in links(root, categories):
            if evicted is not None and Path(os.readlink(path)).parent.name not in evicted:
                continue
            if re.fullmatch(r"\.next-[0-9a-f]{16}", path.name):
                path.unlink()
            elif not path.exists():
                source = path.parent == root / "sources"
                store = cache_root("zephyr-v1" if source else "inputs-v1")
                with suppress(ValueError):
                    payload = store / "placeholder" / ("source" if source else "data")
                    marker = path.with_name(EVICTED + path.name)
                    previous(path, payload)
                    previous(marker, payload)
                    path.replace(marker)


def after_eviction(evicted):
    try:
        prune_links(evicted)
    except (OSError, ValueError) as exc:
        blobs.warn(f"Asset link cleanup deferred to maintenance ({type(exc).__name__})")


def retire(root, payload):
    """Hold the publication lock. Never wait for an in-flight reader or writer."""
    folder = payload.parent
    if not folder.is_dir() or folder.is_symlink() or references(root, payload):
        return
    with suppress(BlockingIOError, FileNotFoundError):
        with locked(folder):
            if payload.name == "source":
                if not cache.managed_directory(folder, SOURCE_FILES):
                    return
                if cache.mounted(folder.name, ZEPHYR_LABEL):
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
    pattern = REVISION if payload.name == "source" else blobs.DIGEST
    digest = target.parent.name
    old = payload.parent.parent / digest / payload.name
    if not re.fullmatch(pattern, digest) or str(target) != os.path.relpath(old, link.parent):
        raise ValueError("Unsafe asset reference")
    return old


def publication_state(link, payload):
    """Validate both names under the asset lock, including during preview."""
    marker = link.with_name(EVICTED + link.name)
    return previous(link, payload), marker, previous(marker, payload)


def replace_link(root, key, payload, stamp):
    """Publish under the asset lock without letting a slower, older reader roll back a pin."""
    link = entry(root, key)
    link.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    old, marker, evicted = publication_state(link, payload)
    if old and link.lstat().st_mtime_ns >= stamp:
        return
    if evicted:
        generation = marker.lstat().st_mtime_ns
        if stamp < generation or (stamp == generation and evicted != payload):
            return
    temp = link.with_name(".next-" + secrets.token_hex(8))
    temp.symlink_to(os.path.relpath(payload, link.parent))
    try:
        os.utime(temp, ns=(stamp, stamp), follow_symlinks=False)
        temp.replace(link)
        if evicted:
            marker.unlink()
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
                for key in keys:
                    replace_link(root, key, payload, stamp)
                ready = True
            yield value
    finally:
        if ready:
            try:
                # Cancellation stops downloads, but the last reader must still
                # retire a superseded payload if the publication lock is free.
                stop = cache.lock_stop.get()
                with locked(root, wait=stop is None or not stop.is_set()):
                    retire(root, payload)
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                blobs.warn(f"Asset cleanup deferred ({type(exc).__name__})")


@contextmanager
def blob(keys, url, digest, *, keep=(), protected=frozenset(), stamp=None, evict=True, **options):
    root = cache_root("assets")
    payload = cache_root("inputs-v1") / digest / "data"
    with locked(root, create=True, wait=True):
        pins = set(protected or ())
        for key in set(keys).union(keep):
            old, _, _ = publication_state(entry(root, key), payload)
            if old:
                pins.add(old.parent.name)
    lease = blobs.open_blob(url, digest, evict=evict, protected=pins if protected is not None else None,
                            on_evict=after_eviction, **options)
    # Warming during preview must not switch names or retire previous versions.
    with (publish(keys, payload, lease, stamp=stamp) if evict else lease) as src:
        yield src
