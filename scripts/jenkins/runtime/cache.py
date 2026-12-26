"""Host cache paths, directory leases and idle eviction shared by Jenkins jobs."""

from contextlib import contextmanager
from contextvars import ContextVar
import fcntl
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

RETENTION_DAYS = 14

# Download services can cancel blocked workers. Cleanup outside request
# handlers keeps native blocking locks.
lock_stop = ContextVar("lock_stop", default=None)


class LockCancelled(Exception):
    """A stopped service no longer needs this lock. Do not mark a failed download."""


def check_cancelled():
    stop = lock_stop.get()
    if stop is not None and stop.is_set():
        raise LockCancelled()


def acquire_lock(fd, mode):
    stop = lock_stop.get()
    if stop is None or mode & fcntl.LOCK_NB:
        return fcntl.flock(fd, mode)
    while not stop.is_set():
        try:
            return fcntl.flock(fd, mode | fcntl.LOCK_NB)
        except BlockingIOError:
            stop.wait(0.1)
    raise LockCancelled()


def cache_root(name):
    base = Path(os.getenv("TGOSKITS_CACHE_DIR") or Path.home() / ".cache/tgoskits-jenkins")
    if not base.is_absolute():
        raise ValueError("TGOSKITS_CACHE_DIR must be absolute")
    root = base.resolve() / name
    # Keep using existing stores until an offline move. Never rename a live mount.
    asset = {"inputs": "metadata", "inputs-v1": "blobs", "zephyr-v1": "sources"}.get(name)
    if asset:
        target = cache_root("assets") / asset
        if not (root.exists() or root.is_symlink()):
            root = target
    if root.is_symlink():
        raise ValueError("Unsafe cache root")
    return root


@contextmanager
def locked(path, *, create=False, shared=False, wait=False):
    # Lock the directory itself. A concurrent sweep may have removed it
    # between lookup and lock acquisition.
    while True:
        if create:
            path.mkdir(mode=0o700, parents=True, exist_ok=True)
        try:
            fd = os.open(path, os.O_DIRECTORY | os.O_NOFOLLOW)
            try:
                mode = fcntl.LOCK_SH if shared else fcntl.LOCK_EX
                acquire_lock(fd, mode if wait else mode | fcntl.LOCK_NB)
                if os.path.samestat(os.fstat(fd), path.lstat()):
                    break
                raise FileNotFoundError(path)
            except BaseException:
                os.close(fd)
                raise
        except FileNotFoundError:
            if not create:
                raise
    try:
        # A publisher may downgrade to a read lease before leaving this scope.
        yield fd
    finally:
        os.close(fd)


def mounted_paths():
    # st_dev cannot identify a bind mount on the same filesystem.
    for line in Path("/proc/self/mountinfo").read_text(errors="surrogateescape").splitlines():
        path = line.split(" ")[4]
        yield Path(re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), path))


def mounted(key, label):
    # A Docker container may outlive its launcher after agent failure.
    return bool(subprocess.check_output([
        "docker", "ps", "-aq", "--filter", f"label={label}={key}",
    ], timeout=30).strip())


def limit_gib(variable):
    gib = int(os.getenv(variable, "20"))
    if gib < 1:
        raise ValueError(f"{variable} must be a positive integer")
    return gib


def usage_kib(path):
    size, *_ = subprocess.check_output(["du", "-sk", "--", path], text=True, timeout=60).split()
    return int(size)


def evict_idle(candidates, *, excess, delete, eligible, unit="bytes"):
    """Apply the same age and budget policy to downloads, compiler data and inputs.

    Each inventory supplies sizes and excess in the same unit. Recheck use and
    ownership under the directory lock, including during a dry run.
    """
    cutoff = (time.time() - RETENTION_DAYS * 86400) * 1_000_000_000
    complete = True
    for stamp, path, size in sorted(candidates):
        expired = stamp < cutoff
        if not expired and excess <= 0:
            break
        if not expired and not size:
            continue
        try:
            with locked(path):
                if path.stat().st_mtime_ns != stamp or not eligible(path):
                    continue
                reason = "Expired" if expired else "Over budget"
                print(f"{reason} {path.parent.name} cache: {path.name}, delete={delete}")
                if delete:
                    shutil.rmtree(path)
                excess -= size
        except BlockingIOError:
            continue
        except (OSError, subprocess.SubprocessError) as exc:
            if isinstance(exc, FileNotFoundError) and not path.exists():
                continue
            print(f"WARNING: Cannot reclaim {path.name} ({type(exc).__name__})", file=sys.stderr)
            complete = False
    if excess > 0:
        print(f"WARNING: Cache remains over budget by {excess} {unit} after eligible removals", file=sys.stderr)
        return False
    return complete


def managed_directory(path, allowed):
    return all(p.name in allowed and not p.is_symlink() for p in path.iterdir())


def sweep(root, label, pattern, allowed, delete, limit_kib=None):
    print(f"Cache: {root}, retention={RETENTION_DAYS} days, delete={delete}")
    if not root.exists():
        return True

    # Count only managed directories. A lease may be acquired between measurement
    # and eviction, so recheck the directory under an exclusive lock below.
    candidates = []
    complete = True
    for path in root.iterdir():
        if not re.fullmatch(pattern, path.name) or path.is_symlink() or not path.is_dir():
            continue
        try:
            if not managed_directory(path, allowed):
                continue
            stamp = path.stat().st_mtime_ns
        except FileNotFoundError:
            continue
        try:
            size = usage_kib(path) if limit_kib else 0
        except (OSError, subprocess.SubprocessError, ValueError) as exc:
            # A concurrent download can change the tree while du walks it.
            print(f"WARNING: Cannot measure {path.name}, retaining cache ({type(exc).__name__})", file=sys.stderr)
            complete = False
            continue
        candidates.append((stamp, path, size))
    total = sum(size for _, _, size in candidates)
    if limit_kib:
        print(f"Managed downloads: {'' if complete else 'at least '}{total} KiB, limit={limit_kib} KiB")

    def idle(path):
        return managed_directory(path, allowed) and not mounted(path.name, label)

    reclaimed = evict_idle(candidates, delete=delete, excess=total - (limit_kib or 0), eligible=idle, unit="KiB")
    return complete and reclaimed
