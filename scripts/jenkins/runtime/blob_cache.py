"""Verified host downloads, per-digest leases, backoff and disk reservations."""

from contextlib import ExitStack, contextmanager, suppress
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
import errno
import fcntl
from functools import partial
import hashlib
from http.client import HTTPException
import os
import re
import secrets
import shutil
import sys
import time
from urllib.error import HTTPError
from urllib.request import urlopen

from cache import acquire_lock, cache_root, check_cancelled, evict_idle, limit_gib, locked

RELEASE = "https://github.com/rcore-os/tgosimages/releases/download/"
DIGEST = r"[0-9a-f]{64}"
DAY = 86400
SPACE_RETRY_SECONDS = 45
SPACE_ERRORS = (errno.ENOSPC, errno.EDQUOT)
FETCH_ERRORS = (OSError, HTTPException, ValueError)


def warn(message):
    print(f"Jenkins inputs: {message}", file=sys.stderr, flush=True)


def limit_bytes():
    return limit_gib("TGOSKITS_INPUT_CACHE_GIB") * 1024**3


def disk_headroom(root):
    # Preserve the heavy-check admission threshold used by resources.admit().
    fs = os.statvfs(root)
    return (fs.f_bavail - (fs.f_blocks + 9) // 10) * fs.f_frsize


def is_partial(path, name="part"):
    return re.fullmatch(re.escape(name) + r"(?:\.[0-9a-f]{16})?", path.name) is not None


def managed(folder):
    return all((p.name in ("data", "retry", "writer", "space") or is_partial(p))
               and not p.is_symlink() and p.is_file()
               for p in folder.iterdir())


def inventory(root, *, delete, protected, preview=False):
    """Hold the root lock. Writers hold object locks first, so never wait for one here."""
    used, candidates = 0, []
    for folder in root.iterdir():
        if not re.fullmatch(DIGEST, folder.name) or folder.is_symlink() or not folder.is_dir():
            continue
        # Asset publication can retire a superseded folder under its own lock.
        try:
            parts = [p for p in folder.iterdir() if is_partial(p)]
        except FileNotFoundError:
            continue
        if parts and (delete or preview):
            try:
                # The root lock serializes sweeps. A shared object lock excludes
                # writers of partials but can coexist with readers of verified data.
                with locked(folder, shared=True) as lease:
                    if managed(folder):
                        print(f"Abandoned input download: {folder.name}, delete={delete}")
                        if delete:
                            # Unlink changes directory mtime, our last-use clock.
                            # The root lock also excludes concurrent hit updates.
                            before = os.fstat(lease)
                            try:
                                for part in parts:
                                    part.unlink(missing_ok=True)
                            finally:
                                os.utime(lease, ns=(before.st_atime_ns, before.st_mtime_ns))
                        # A sweep previews the same post-cleanup budget it applies.
                        # Non-evicting reservations still count every on-disk byte.
                        parts.clear()
            except (BlockingIOError, FileNotFoundError):
                pass
        # Use payload bytes consistently, including any active fallocate reservation.
        try:
            stamp = folder.stat().st_mtime_ns
        except FileNotFoundError:
            continue
        size = 0
        for path in (*parts, folder / "data"):
            try:
                size += path.lstat().st_size
            except FileNotFoundError:
                pass
        used += size
        # Unknown pins protect complete files, independently of part cleanup.
        if protected is not None and folder.name not in protected:
            candidates.append((stamp, folder, size))

    return used, candidates


def admit_download(root, limit, needed, *, evict, protected, probe, evicted):
    """Lock enough eligible entries before sacrificing any verified downloads."""
    used, candidates = inventory(root, delete=evict, protected=protected)
    over_budget = used + needed - limit
    shortfall = needed - disk_headroom(root)
    if max(over_budget, shortfall) <= 0:
        return
    if not evict:
        raise OSError(errno.ENOSPC, "Insufficient disk space or cache budget")

    with ExitStack() as leases:
        selected = []
        for stamp, folder, size in sorted(candidates):
            if not size:
                continue
            try:
                leases.enter_context(locked(folder))
                if folder.stat().st_mtime_ns != stamp or not managed(folder):
                    continue
                data = (folder / "data").lstat()
            except (BlockingIOError, FileNotFoundError):
                continue
            # Hard links and sparse files may free fewer bytes than their length.
            selected.append((folder, data.st_size))
            over_budget -= data.st_size
            if data.st_nlink == 1:
                shortfall -= data.st_blocks * 512
            if max(over_budget, shortfall) <= 0:
                break
        else:
            raise OSError(errno.ENOSPC, "Insufficient reclaimable space for input")

        if probe:
            return
        for folder, size in selected:
            if used + needed <= limit and disk_headroom(root) >= needed:
                return
            print(f"Reclaiming idle input cache: {folder.name}")
            shutil.rmtree(folder)
            evicted.add(folder.name)
            used -= size
        if used + needed > limit or disk_headroom(root) < needed:
            raise OSError(errno.ENOSPC, "Insufficient disk space or cache budget")


def sweep(delete=False, *, protected=frozenset()):
    root, limit = cache_root("inputs-v1"), limit_bytes()
    if root.exists():
        try:
            with locked(root, wait=True):
                used, candidates = inventory(root, delete=delete, protected=protected, preview=not delete)
                return evict_idle(candidates, excess=used - limit, delete=delete, eligible=managed)
        except OSError as exc:
            warn(f"Input cleanup incomplete ({type(exc).__name__})")
            return False
    return True


class ReservationError(OSError):
    """Remember the minimum total size of the input, even for chunked downloads."""

    def __init__(self, size, reason):
        super().__init__(errno.ENOSPC, reason)
        self.size = size


def reserve(stream, size, *, evict, protected, on_evict):
    """With no output stream, only check feasibility before a new transfer."""
    start = stream.tell() if stream is not None else 0
    if size <= start:
        return
    root, limit = cache_root("inputs-v1"), limit_bytes()
    if size > limit:
        raise ReservationError(size, "Input exceeds the host cache budget")
    needed = size - start
    evicted = set()
    try:
        with locked(root, wait=True):
            try:
                admit_download(root, limit, needed, evict=evict, protected=protected,
                               probe=stream is None, evicted=evicted)
            except OSError as exc:
                if exc.errno != errno.ENOSPC:
                    raise
                raise ReservationError(size, exc.strerror) from exc
            if stream is not None:
                os.posix_fallocate(stream.fileno(), start, needed)
    finally:
        # Release inventory and object eviction locks before taking the asset lock.
        if evicted and on_evict:
            on_evict(evicted)


def prepare_partial(path, *, evict):
    """Under the directory lock, reclaim abandoned files before probing capacity."""
    if evict:
        for old in path.parent.iterdir():
            if is_partial(old, path.name) and not old.is_symlink() and old.is_file():
                old.unlink()
    elif path.exists():
        # An audit may warm a missing entry without reclaiming an older transfer.
        path = path.with_name(path.name + "." + secrets.token_hex(8))
    return path


@contextmanager
def temporary_output(path, *, buffering=-1):
    # Register cleanup only after exclusive creation succeeds.
    with path.open("xb", buffering=buffering) as output:
        try:
            yield output
        finally:
            path.unlink(missing_ok=True)


def stage(src, dst, size, allocate):
    if size is not None:
        if size < 0:
            raise ValueError("Negative input length")
        allocate(dst, size)
    check_cancelled()
    while chunk := src.read(4 * 1024 * 1024):
        check_cancelled()
        end = dst.tell() + len(chunk)
        if size is None:
            allocate(dst, end)
        elif end > size:
            raise ValueError("Input exceeds declared length")
        if dst.write(chunk) != len(chunk):
            raise OSError(errno.ENOSPC, "Short cache write")
    if size is not None and dst.tell() != size:
        raise ValueError("Truncated download")


def verified(path, digest):
    if not path.is_file() or path.is_symlink():
        return False
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest() == digest


class RateLimited(OSError):
    """The shared retry deadline supersedes per-object backoff."""

    def __init__(self, deadline):
        when = datetime.fromtimestamp(deadline, timezone.utc).isoformat()
        super().__init__(f"raw.githubusercontent.com HTTP 429, retry after {when}")


def retry_deadline(header):
    """Accept Retry-After in seconds or as an HTTP date."""
    now = time.time()
    value = header.strip()
    if re.fullmatch(r"[0-9]{1,10}", value):
        deadline = now + int(value)
    else:
        try:
            date = parsedate_to_datetime(value)
            if date.tzinfo is None:
                date = date.replace(tzinfo=timezone.utc)
            deadline = date.timestamp()
        except (ValueError, TypeError, OverflowError):
            deadline = now
    # A stale date (or clock skew) must not cause one HTTP 429 per pin.
    return deadline if deadline > now else now + 60


# Each agent process handles one check or audit. Keep its deadline even when
# the filesystem cannot store the cross-process marker.
_local_deadlines = {}


def raw_deadline():
    retry = cache_root("inputs") / "raw-github" / "retry-until"
    local = _local_deadlines.get(retry, 0)
    if local > time.time():
        return local
    if retry.is_symlink() or retry.parent.is_symlink():
        raise ValueError("Unsafe rate limit marker")
    try:
        return retry.stat().st_mtime
    except FileNotFoundError:
        return 0


def open_raw(url):
    """Serialize request admission through response headers, never the body."""
    gate = cache_root("inputs") / "raw-github"
    with locked(gate, create=True, wait=True):
        retry = gate / "retry-until"
        deadline = raw_deadline()
        if deadline > time.time():
            raise RateLimited(deadline)
        try:
            return urlopen(url, timeout=10)
        except HTTPError as exc:
            if exc.code != 429:
                raise
            with exc:
                deadline = retry_deadline((exc.headers or {}).get("Retry-After", ""))
            try:
                retry.touch()
                os.utime(retry, (deadline, deadline))
            except OSError as error:
                _local_deadlines[retry] = deadline
                warn(f"Could not persist HTTP 429 deadline (errno {error.errno}), using process-local backoff")
            raise RateLimited(deadline) from exc


def fill(url, digest, folder, seed, *, evict, protected, on_evict):
    """Called with the exclusive object lock. A competing writer may have finished."""
    data, part, retry = folder / "data", folder / "part", folder / "retry"
    space = folder / "space"
    if any(path.is_symlink() for path in (data, part, retry, space)):
        raise ValueError("Unsafe input cache path")
    if verified(data, digest):
        return
    if evict:
        data.unlink(missing_ok=True)
    temp = prepare_partial(part, evict=evict)
    # The probe and every chunk must use the same cleanup policy.
    allocate = partial(reserve, evict=evict, protected=protected, on_evict=on_evict)
    local = seed is not None and verified(seed, digest)
    archive = not url.startswith("https://raw.githubusercontent.com/")
    if not local:
        # axbuild retries at 2, 6, 14 and 30 seconds. Only a failed transfer restarts backoff.
        backoff = 10 if archive else 60
        if retry.exists() and 0 <= time.time() - retry.stat().st_mtime < backoff:
            raise OSError("Download is in backoff")
        # axbuild retries HTTP 507. Recheck a rejected reservation locally,
        # without downloading the same prefix or evicting valid inputs.
        # Content-Length has not been verified. It must not block a later
        # response indefinitely, even if its value exceeds the entire budget.
        if space.is_file() and 0 <= time.time() - space.stat().st_mtime < SPACE_RETRY_SECONDS:
            hint = space.read_text(encoding="ascii", errors="ignore")
            if re.fullmatch(r"[1-9][0-9]{0,18}", hint):
                allocate(None, int(hint))
            else:
                raise OSError(errno.ENOSPC, "Filesystem allocation in backoff")
        elif disk_headroom(folder) <= 0:
            allocate(None, 1)
    try:
        with temporary_output(temp, buffering=0) as output:
            if local:
                with seed.open("rb") as src:
                    stage(src, output, os.fstat(src.fileno()).st_size, allocate)
            else:
                check_cancelled()
                with (urlopen(url, timeout=45) if archive else open_raw(url)) as src:
                    warn(f"downloading {url.rsplit('/', 1)[-1]} ({digest[:12]})")
                    length = getattr(src, "headers", {}).get("Content-Length")
                    stage(src, output, int(length) if length is not None else None, allocate)
            output.close()
            if not verified(temp, digest):
                raise ValueError("SHA-256 mismatch")
            # A concurrent inventory must count the reservation exactly once.
            with locked(folder.parent, wait=True):
                temp.replace(data)
        retry.unlink(missing_ok=True)
        space.unlink(missing_ok=True)
    except FETCH_ERRORS as exc:
        check_cancelled()
        if not local and getattr(exc, "errno", None) in SPACE_ERRORS:
            # A kernel quota or allocation failure may not be visible in statvfs.
            with suppress(OSError):
                space.write_text(str(exc.size) if isinstance(exc, ReservationError) else "0")
        elif not local and not isinstance(exc, RateLimited):
            retry.touch()
        raise


@contextmanager
def open_blob(url, digest, *, seed=None, evict=True, protected=frozenset(), on_evict=None):
    """Lease a verified blob. Without a URL, only accept a local hit."""
    if not re.fullmatch(DIGEST, digest):
        raise ValueError("Invalid input digest")
    folder = cache_root("inputs-v1") / digest
    data = folder / "data"
    while True:
        # A local-only probe must not wait for another check's network access.
        with locked(folder, create=url is not None, shared=True, wait=url is not None):
            if verified(data, digest):
                # Serialize the touch with inventory() restoring the last-use time.
                with locked(folder.parent, shared=True, wait=True):
                    os.utime(folder)
                with data.open("rb") as stream:
                    yield stream
                return
            if url is None:
                raise FileNotFoundError(data)
            writer = os.open(folder / "writer", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        # Wait without a shared lease. Only one contender queues for exclusive
        # access, and the others can read the replacement concurrently.
        try:
            acquire_lock(writer, fcntl.LOCK_EX)
            if not os.fstat(writer).st_nlink:
                continue
            with locked(folder, create=True, wait=True) as lease:
                if not os.fstat(writer).st_nlink:
                    continue
                fill(url, digest, folder, seed, evict=evict, protected=protected, on_evict=on_evict)
                # flock conversion may briefly drop the directory lock. Keep
                # eviction out until the first reader owns a shared lease.
                with locked(folder.parent, shared=True, wait=True):
                    (folder / "writer").unlink()
                    fcntl.flock(lease, fcntl.LOCK_SH)
                fcntl.flock(writer, fcntl.LOCK_UN)
                with data.open("rb") as stream:
                    yield stream
                return
        finally:
            os.close(writer)
