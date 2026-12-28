"""Host cache paths, directory leases and idle eviction shared by Jenkins jobs."""

from contextlib import contextmanager, nullcontext
from contextvars import ContextVar
import errno
import fcntl
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

RETENTION_DAYS = 14
HEAVY_STOP_PERCENT = 90
ASSET_DIRS = ("metadata", "blobs", "sources")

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


def cache_base():
    base = Path(os.getenv("TGOSKITS_CACHE_DIR") or Path.home() / ".cache/tgoskits-jenkins")
    if not base.is_absolute():
        raise ValueError("TGOSKITS_CACHE_DIR must be absolute")
    return base.resolve()


def cache_root(name):
    root = (cache_root("assets") if name in ASSET_DIRS else cache_base()) / name
    if root.is_symlink():
        raise ValueError("Unsafe cache root")
    return root


def asset_paths():
    """Report the selected stores without exposing the host's absolute path."""
    base = cache_base()
    return {name: str(cache_root(name).relative_to(base)) for name in ASSET_DIRS}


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


def can_remove_tree(path):
    return shutil.rmtree.avoids_symlink_attacks and not any(
        mount.is_relative_to(path) for mount in mounted_paths()
    )


def remove_tree(path, *, delete=True):
    """Check host mounts under the caller's cache lease, even for a preview."""
    if not can_remove_tree(path):
        raise OSError(errno.EBUSY, "Cannot safely reclaim cache directory", path)
    if delete:
        shutil.rmtree(path)


def mounted(key, label):
    # A Docker container may outlive its launcher after agent failure.
    return bool(subprocess.check_output([
        "docker", "ps", "-aq", "--filter", f"label={label}={key}",
    ], timeout=30).strip())


def limit_gib(variable, default=20):
    gib = int(os.getenv(variable, str(default)))
    if gib < 1:
        raise ValueError(f"{variable} must be a positive integer")
    return gib


def disk_headroom(path):
    """Reserve the same free blocks required to admit heavy checks."""
    fs = os.statvfs(path)
    reserve = (fs.f_blocks * (100 - HEAVY_STOP_PERCENT) + 99) // 100
    return (fs.f_bavail - reserve) * fs.f_frsize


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
                remove_tree(path, delete=delete)
                print(f"{reason} {path.parent.name} cache: {path.name}, delete={delete}")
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


def idle_directory(path, allowed, label):
    """Recheck ownership and Docker users under the caller's exclusive lease."""
    return managed_directory(path, allowed) and not mounted(path.name, label)


def sweep(root, label, pattern, allowed, delete, limit_kib=None):
    print(f"Cache: {root}, retention={RETENTION_DAYS} days, delete={delete}")
    if not root.exists():
        return True

    # Serialize measurement and eviction so concurrent sweeps cannot spend
    # the same excess twice. Age-only stores need just the per-entry leases.
    try:
        with locked(root) if limit_kib else nullcontext():
            return _sweep(root, label, pattern, allowed, delete, limit_kib)
    except BlockingIOError:
        print(f"WARNING: Cache sweep busy: {root.name}", file=sys.stderr)
        return False


def _sweep(root, label, pattern, allowed, delete, limit_kib):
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
        print(f"Managed {root.name}: {'' if complete else 'at least '}{total} KiB, limit={limit_kib} KiB")

    reclaimed = evict_idle(candidates, delete=delete, excess=total - (limit_kib or 0),
                           eligible=lambda path: idle_directory(path, allowed, label), unit="KiB")
    return complete and reclaimed
