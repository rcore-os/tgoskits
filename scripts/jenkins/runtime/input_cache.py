"""Prepare private firmware copies and trusted checks' download services."""

from contextlib import ExitStack, contextmanager, nullcontext, suppress
from datetime import datetime
import errno
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from typing import NamedTuple

import asset_store
import blob_cache as blobs
import cache
from git_reference import git
from blob_cache import FETCH_ERRORS, SPACE_ERRORS, RateLimited, warn
from cache import cache_root, locked

PAGE_BASE = "https://raw.githubusercontent.com/rcore-os/tgosimages/refs/heads/main/registry/"
REGISTRY = PAGE_BASE + "default.toml"
SOCKET = Path("/tmp/jenkins-archive.sock")
FIRMWARE_MANIFEST = Path("drivers/net/aic8800/firmware.sha256")
FIRMWARE_SOCKET = Path("/tmp/jenkins-firmware.sock")
IMAGE_CONFIG = Path("tmp/axbuild/.image.toml")


class FirmwarePin(NamedTuple):
    name: str
    url: str
    digest: str


class FirmwareSnapshot(NamedTuple):
    files: tuple[FirmwarePin, ...]
    protected: frozenset[str] | None
    copy_only: bool
    current: tuple[FirmwarePin, ...]


def control_stamp():
    """Order pinned assets by the original build, never by a delayed child."""
    control = os.getenv("CONTROL_DIR")
    if not control and not os.getenv("AUDIT_SHA"):
        return time.time_ns()
    try:
        value = (Path(control or ".") / "cache-generation-ms").read_text().strip()
    except FileNotFoundError:
        # An older control snapshot may read its pins but cannot supersede newer ones.
        return 0
    if not re.fullmatch(r"[1-9][0-9]{0,12}", value):
        raise ValueError("Invalid Jenkins cache generation")
    return int(value) * 1_000_000


def firmware_manifest(workspace):
    """Read driver pins without running repository code on the agent."""
    source = workspace / FIRMWARE_MANIFEST
    if not source.is_file():
        return ()
    if source.resolve() != source:
        raise ValueError("Unsafe driver manifest")
    rows = source.read_text(encoding="utf-8").splitlines()
    part = r"[a-zA-Z0-9_-][a-zA-Z0-9_.-]*"
    if len(rows) < 2 or not re.fullmatch(
            rf"# https://raw\.githubusercontent\.com/{part}/{part}/[a-f0-9]{{40}}", rows[0]):
        raise ValueError("Invalid AIC8800 firmware manifest")
    base = rows[0][2:]
    files = {}
    for row in rows[1:]:
        digest, _, path = row.partition("  ")
        name = path.rsplit("/", 1)[-1]
        if (not re.fullmatch(rf"(?:{part}/)*{part}\.bin", path) or name in files
                or not re.fullmatch(blobs.DIGEST, digest)):
            raise ValueError("Invalid or duplicate AIC8800 firmware entry")
        files[name] = FirmwarePin(name, f"{base}/{path}", digest)
    return tuple(files.values())


def firmware_snapshot(workspace):
    """Use one manifest for staging and eviction. Never inspect a PR checkout."""
    manifest = ()
    copy_only = os.getenv("CI_EVENT") == "pull_request"
    try:
        if not copy_only:
            manifest = firmware_manifest(workspace)
            # Older drivers may have different pins. Offer verified local copies
            # but leave their normal download fallback intact.
            copy_only = not manifest and (workspace / FIRMWARE_MANIFEST.with_name("build.rs")).is_file()
        control = os.getenv("CONTROL_DIR")
        current = firmware_manifest(Path(control)) if control and control != str(workspace) else manifest
        protected = frozenset(pin.digest for pin in manifest + current)
        return FirmwareSnapshot(current if copy_only else manifest, protected or None, copy_only, current)
    except (OSError, ValueError) as exc:
        warn(f"Keeping complete inputs without reliable firmware pins ({type(exc).__name__})")
        return FirmwareSnapshot((), None, copy_only, ())


def pressure_sweep():
    return asset_store.sweep(delete=True, protected=firmware_snapshot(Path.cwd()).protected)


@contextmanager
def serve_socket(sock, respond, *, timeout, threaded=False):
    """Stop local I/O and lock waits before releasing the service's leases."""
    stop = threading.Event()
    active = set()
    guard = threading.Lock()

    class Request(socketserver.StreamRequestHandler):
        def handle(self):
            with guard:
                if stop.is_set():
                    return
                active.add(self.connection)
            token = cache.lock_stop.set(stop)
            try:
                self.connection.settimeout(timeout)
                digest = self.rfile.readline(66).strip().decode("ascii", "replace")
                if not stop.is_set():
                    respond(self, digest)
            except cache.LockCancelled:
                return
            except FETCH_ERRORS as exc:
                if not stop.is_set():
                    warn(str(exc) if isinstance(exc, RateLimited) else
                         f"{sock.name} request failed ({type(exc).__name__})")
            finally:
                cache.lock_stop.reset(token)
                with guard:
                    active.remove(self.connection)

    # ThreadingMixIn joins non-daemon handlers on close. Firmware requests
    # stay serial because they share seekable streams and an ExitStack.
    server_type = socketserver.ThreadingUnixStreamServer if threaded else socketserver.UnixStreamServer
    with server_type(str(sock), Request) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.1,), daemon=True)
        thread.start()
        try:
            yield
        finally:
            with guard:
                stop.set()
                for connection in active:
                    with suppress(OSError):
                        connection.shutdown(socket.SHUT_RDWR)
            server.shutdown()
            thread.join()


def firmware_server(sock, pending, resolve):
    """Only a pinned digest may be requested. The build script verifies the reply."""
    def respond(request, digest):
        if digest in pending:
            request.connection.sendfile(resolve(digest))

    return serve_socket(sock, respond, timeout=10)


@contextmanager
def firmware(manifest, dest=None, *, evict=True, protected=frozenset(), copy_only=False, current=None):
    """Lease firmware for copying, serving a trusted check or warming the host."""
    if not manifest:
        raise FileNotFoundError(FIRMWARE_MANIFEST)
    if dest is not None:
        dest.mkdir()
    legacy = cache_root("inputs") / "aic8800"
    if legacy.is_symlink():
        raise ValueError("Unsafe firmware seed")
    sources = {pin.digest: pin for pin in manifest}
    if current is None:
        current = manifest
    names = {digest: [("firmware", pin.name) for pin in manifest
                      if pin.digest == digest and pin in current] for digest in sources}
    stamp = control_stamp()
    missing, pending = [], set()
    throttled = False
    with ExitStack() as leases:
        def acquire(digest, url=None, **options):
            if copy_only:
                lease = blobs.open_blob(url, digest, **options)
            else:
                lease = asset_store.blob(names[digest], url, digest, stamp=stamp, evict=evict, **options)
            return leases.enter_context(lease)

        # Pin all valid hits before even the first repair can trigger eviction.
        cached = {}
        for digest in sources:
            with suppress(FileNotFoundError, BlockingIOError):
                cached[digest] = acquire(digest)

        def resolve(digest):
            if digest not in cached:
                pin = sources[digest]
                cached[digest] = acquire(digest, pin.url, seed=legacy / pin.name, protected=protected)
            return cached[digest]

        for name, _, digest in manifest:
            try:
                # Only maintenance and explicit socket requests may fetch. A
                # local seed remains usable even when the store cannot grow.
                if dest is None:
                    resolve(digest)
                elif digest in cached:
                    src = cached[digest]
                    src.seek(0)
                    with (dest / name).open("xb") as dst:
                        shutil.copyfileobj(src, dst)
                else:
                    seed = legacy / name
                    if blobs.verified(seed, digest):
                        shutil.copyfile(seed, dest / name)
                        if blobs.verified(dest / name, digest):
                            continue
                        (dest / name).unlink()
                    pending.add(digest)
            except FETCH_ERRORS as exc:
                if dest is not None:
                    (dest / name).unlink(missing_ok=True)
                    pending.add(digest)
                missing.append(name)
                if isinstance(exc, RateLimited):
                    if not throttled:
                        warn(str(exc))
                        throttled = True
                else:
                    warn(f"{name} unavailable ({type(exc).__name__})")
        if copy_only:
            # Only verified copies are needed. Release host files before starting Docker.
            leases.close()
            yield missing
            return
        # Join the server before releasing any leases acquired by its worker.
        with firmware_server(dest.parent / "firmware.sock", pending, resolve) if pending else nullcontext():
            yield missing


def checked_images(items):
    if not isinstance(items, list):
        raise ValueError("Invalid image list")
    for item in items:
        if (not isinstance(item, dict) or not all(isinstance(item.get(k), str)
                for k in ("name", "version", "description", "arch", "sha256", "url"))
                or not item["name"] or not item["version"] or not re.fullmatch(blobs.DIGEST, item["sha256"])
                or not re.fullmatch(re.escape(blobs.RELEASE) + r"[\w-][\w.-]*/[\w-][\w.+-]*", item["url"])):
            raise ValueError("Invalid image metadata or source")
        if "released_at" in item and datetime.fromisoformat(str(item["released_at"])).tzinfo is None:
            raise ValueError("Invalid image release time")
    return items


def fetch_registry():
    # Match axbuild's breadth-first traversal and first (name, version) wins.
    queue, entries = [REGISTRY], {}
    for url in queue:
        if len(queue) > 64 or not re.fullmatch(re.escape(PAGE_BASE) + r"[\w-][\w.-]*\.toml", url):
            raise ValueError("Untrusted registry include")
        with blobs.open_raw(url) as response:
            raw = response.read(2**20 + 1)
            cache.check_cancelled()
            if len(raw) > 2**20:
                raise ValueError("Registry page too large")
            page = tomllib.loads(raw.decode())
        if not page.get("images") and not page.get("includes"):
            raise ValueError("Empty registry page")
        for item in checked_images(page.get("images", [])):
            entries.setdefault((item["name"], item["version"]), item)
        if not isinstance(page.get("includes", []), list):
            raise ValueError("Invalid registry includes")
        for ref in page.get("includes", []):
            if not isinstance(ref, dict) or not isinstance(ref.get("url"), str):
                raise ValueError("Invalid registry include")
            if ref["url"] not in queue:
                queue.append(ref["url"])
    if not entries:
        raise ValueError("Empty image registry")
    return [entries[key] for key in sorted(entries)]


def encode(items):
    # Write only the fields consumed by axbuild. JSON string quoting is TOML-compatible here.
    rows = []
    for item in items:
        rows.append("[[images]]")
        for key in ("name", "version", "arch", "description", "sha256", "url", "released_at"):
            if key in item:
                rows.append(f"{key} = {json.dumps(str(item[key]), ensure_ascii=False)}")
    return ("\n".join(rows) + "\n").encode()


class ImageIndex(list):
    """Keep the generation of this snapshot even if a later CI refreshes the registry."""

    def __init__(self, items, path):
        super().__init__(items)
        self.stamp = path.stat().st_mtime_ns


def registry(*, evict=True):
    folder = cache_root("inputs")
    with locked(folder, create=True, wait=True):
        path, retry = folder / "images.toml", folder / "refresh-failed"
        if path.is_symlink() or retry.is_symlink():
            raise ValueError("Unsafe registry path")
        previous = None
        now = time.time()
        if path.is_file():
            try:
                raw = path.read_bytes()
                if raw.startswith(b"# sha256="):
                    marker, _, raw = raw.partition(b"\n")
                    if marker[9:].decode() != hashlib.sha256(raw).hexdigest():
                        raise ValueError("Cached index checksum mismatch")
                page = tomllib.loads(raw.decode())
                if not page.get("includes"):
                    previous = checked_images(page.get("images"))
            except ValueError:
                warn("Discarding malformed image index")
            updated = path.stat().st_mtime
            if previous and 0 <= now - updated < blobs.DAY:
                return ImageIndex(previous, path)
        if not retry.exists() or not 0 <= now - retry.stat().st_mtime < 300:
            try:
                items = fetch_registry()
                raw = encode(items)
                marker = f"# sha256={hashlib.sha256(raw).hexdigest()}\n".encode()
                if blobs.disk_headroom(folder) < len(marker) + len(raw):
                    raise OSError(errno.ENOSPC, "Insufficient disk space for image index")
                temp = blobs.prepare_partial(folder / "images.part", evict=evict)
                with blobs.temporary_output(temp) as output:
                    output.write(marker)
                    output.write(raw)
                    output.close()
                    temp.replace(path)
                retry.unlink(missing_ok=True)
                return ImageIndex(items, path)
            except FETCH_ERRORS as exc:
                cache.check_cancelled()
                if getattr(exc, "errno", None) in SPACE_ERRORS:
                    raise
                # A slow refresh consumes neither the backoff nor extra index lifetime.
                now = time.time()
                if isinstance(exc, RateLimited):
                    warn(str(exc))
                else:
                    warn(f"Registry refresh failed ({type(exc).__name__})")
                    retry.touch()
                    os.utime(retry, (now, now))
        if previous and 0 <= now - updated < 7 * blobs.DAY:
            warn("Using last validated image index after refresh failure")
            return ImageIndex(previous, path)
        return []


def image_blob(images, digest, *, protected=frozenset()):
    # Match axbuild's max_by(released_at): the last entry wins equal dates.
    latest, requested = {}, set()
    url = None
    for item in images:
        key = ("images", item["arch"], item["name"])
        if item["sha256"] == digest:
            url = item["url"]
            requested.add(key)
        date = item.get("released_at")
        rank = datetime.fromisoformat(str(date)).timestamp() if date else float("-inf")
        if key not in latest or rank >= latest[key][0]:
            latest[key] = rank, item["sha256"]
    if url is None:
        raise ValueError("Unknown image digest")
    keys = [key for key, (_, sha) in latest.items() if sha == digest]
    return asset_store.blob(keys, url, digest, keep=requested, protected=protected,
                            stamp=getattr(images, "stamp", None))


@contextmanager
def archive_server(images, *, protected=frozenset()):
    """Expose only the selected registry's digests over a private per-run socket."""
    index_lock = threading.Lock()
    catalog = encode(images) if images else None

    def snapshot_index():
        # A check may start during a cooldown but need its first image much
        # later. Publish a single immutable catalog for the rest of this check.
        nonlocal catalog, images
        with index_lock:
            if catalog is None:
                items = registry()
                if not items:
                    delay = math.ceil(blobs.raw_deadline() - time.time())
                    return f"RETRY {delay}\n".encode() if delay > 0 else b""
                catalog = encode(items)
                images = items
            return catalog

    def respond(request, digest):
        if digest == "INDEX":
            request.wfile.write(snapshot_index())
            return
        try:
            with image_blob(images, digest, protected=protected) as src:
                request.wfile.write(f"{os.fstat(src.fileno()).st_size}\n".encode())
                request.connection.sendfile(src)
        except OSError as exc:
            if exc.errno not in SPACE_ERRORS:
                raise
            request.wfile.write(b"NO_SPACE\n")

    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "archive.sock"
        with serve_socket(path, respond, timeout=60, threaded=True):
            yield path


ZEPHYR_URL = "https://github.com/zephyrproject-rtos/zephyr"
GUEST_PINS = Path("virtualization/axvm/tests/guests/virq/inputs.toml")


def clean_zephyr(source, rev):
    if not (source / "CMakeLists.txt").is_file() or not (source / ".git").is_dir():
        return False
    try:
        if git(source, "rev-parse", "HEAD") != rev or git(source, "--no-optional-locks", "status", "--porcelain", "--ignored"):
            return False
        git(source, "fsck", "--full", "--no-dangling")
        return True
    except subprocess.CalledProcessError:
        return False


def publish_zephyr(source, partial, rev):
    """Replace only an idle checkout, and only after verifying its replacement."""
    if cache.mounted(rev, asset_store.ZEPHYR_LABEL):
        raise OSError("Zephyr checkout still mounted")
    if blobs.disk_headroom(source.parent) <= 0:
        raise OSError(errno.ENOSPC, "No space for a new Zephyr checkout")
    if partial.exists():
        shutil.rmtree(partial)
    partial.mkdir()
    try:
        git(partial, "init", "-q")
        git(partial, "-c", "http.version=HTTP/1.1", "fetch", "--no-tags",
            "--depth", "1", ZEPHYR_URL, rev)
        git(partial, "checkout", "--detach", "-q", rev)
        if not clean_zephyr(partial, rev):
            raise ValueError("Invalid Zephyr checkout")
        if source.exists():
            shutil.rmtree(source)
        partial.rename(source)
    finally:
        if partial.exists():
            shutil.rmtree(partial)


@contextmanager
def zephyr_source(rev):
    """Serialize publication, then let containers share the validated checkout."""
    root = cache_root("zephyr-v1")
    folder = root / rev
    source, partial = folder / "source", folder / "partial"
    with ExitStack() as lease:
        # Keep concurrent cold starts from queuing as writers behind a long
        # running check. Only setup takes the gate, never the container run.
        with locked(root, create=True, wait=True):
            lease.enter_context(locked(folder, create=True, shared=True, wait=True))
            if any(path.is_symlink() for path in (source, partial, source / ".git")):
                raise ValueError("Unsafe Zephyr path")
            if not clean_zephyr(source, rev):
                lease.close()
                with locked(folder, create=True):
                    publish_zephyr(source, partial, rev)
                lease.enter_context(locked(folder, shared=True, wait=True))
            os.utime(folder)
        yield source


def guest_inputs(workspace, stack, options, protected):
    manifest = workspace / GUEST_PINS
    if not manifest.is_file() or manifest.resolve() != manifest:
        return
    with manifest.open("rb") as stream:
        pins = tomllib.load(stream)
    rev, url, digest = (pins.get(key) for key in ("zephyr", "url", "sha256"))
    if not (all(isinstance(v, str) for v in (rev, url, digest))
            and re.fullmatch("[0-9a-f]{40}", rev) and re.fullmatch(blobs.DIGEST, digest)
            and re.fullmatch(r"https://armkeil\.blob\.core\.windows\.net/developer/Files/downloads/"
                             r"gnu-a/(?:[\w-][\w.-]*/)*[\w-][\w.-]*\.tar\.xz", url)):
        raise ValueError("Invalid guest input pins")
    control = os.getenv("CONTROL_DIR")
    trusted = Path(control) / GUEST_PINS if control else manifest
    current = trusted.is_file() and trusted.read_bytes() == manifest.read_bytes()
    stamp = control_stamp()
    try:
        if cache_root("zephyr-v1").is_relative_to(workspace):
            raise ValueError("Zephyr cache must be outside the workspace")
        source = stack.enter_context(asset_store.publish(
            [("sources", "zephyr")] if current else [], cache_root("zephyr-v1") / rev / "source",
            zephyr_source(rev), stamp=stamp))
        options.extend(["--label", f"{asset_store.ZEPHYR_LABEL}={rev}",
                        "--mount", f"type=bind,src={source},dst=/tmp/jenkins-zephyr,readonly",
                        "-e", "ZEPHYR_BASE=/tmp/jenkins-zephyr"])
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        warn(f"Using guest Git fallback ({type(exc).__name__})")
    try:
        archive = stack.enter_context(asset_store.blob(
            [("toolchains", "arm-gcc")] if current else [], url, digest, keep=[("toolchains", "arm-gcc")],
            protected=protected, stamp=stamp))
        options.extend(["--mount", f"type=bind,src={archive.name},dst=/tmp/jenkins-arm.tar.xz,readonly",
                        "-e", "VIRQ_TOOLCHAIN_ARCHIVE=/tmp/jenkins-arm.tar.xz"])
    except FETCH_ERRORS as exc:
        warn(f"Using guest toolchain fallback ({type(exc).__name__})")


def needs_images(phase, host_only=False):
    return not host_only and phase not in ("static", "workspace", "starry_build", "arceos_host", "axvisor_host", "starry_host")


def build_inputs(workspace, phase):
    """Planning has no check phase and needs no build inputs."""
    if not phase:
        return nullcontext([])
    guest = phase == "axvisor" and os.getenv("MATRIX_VIRQ") == "true"
    images = needs_images(phase, os.getenv("MATRIX_HOST_ONLY") == "true")
    return mount_inputs(workspace, images=images, guest=guest)


@contextmanager
def mount_inputs(workspace, *, images, guest=False):
    """Only trusted checks may ask the host to download missing inputs."""
    isolated = os.getenv("CI_EVENT") == "pull_request"
    if any(cache_root(key).is_relative_to(workspace) for key in ("inputs", "inputs-v1")):
        raise ValueError("Build inputs must be outside the workspace")
    # Snapshot once before the container can modify the checkout. The download
    # threads use these pins even after the private firmware copy is complete.
    snapshot = firmware_snapshot(workspace)
    if isolated and not snapshot.files:
        yield []
        return
    # Only a build that actually needs missing firmware should fail. Keep it
    # from bypassing the host's download locks, disk budget and retry deadline.
    offline = not snapshot.copy_only
    options = []
    with ExitStack() as stack:
        try:
            dest = Path(stack.enter_context(tempfile.TemporaryDirectory())) / "aic8800"
            # Hold pins for the lifetime of a trusted check's download services.
            stack.enter_context(firmware(snapshot.files, dest, protected=snapshot.protected,
                                         copy_only=snapshot.copy_only, current=snapshot.current))
            if dest.is_dir() and any(dest.iterdir()):
                options.extend(["--mount", f"type=bind,src={dest},dst=/tmp/aic8800,readonly",
                                "-e", "AIC8800_FIRMWARE_DIR=/tmp/aic8800"])
            firmware_sock = dest.parent / "firmware.sock"
            if not snapshot.copy_only and firmware_sock.is_socket():
                options.extend(["--mount", f"type=bind,src={firmware_sock},dst={FIRMWARE_SOCKET},readonly",
                                "-e", f"AIC8800_FIRMWARE_SOCKET={FIRMWARE_SOCKET}"])
        except FETCH_ERRORS as exc:
            # Never bypass disk pressure or an invalid manifest with a direct download.
            if snapshot.files and getattr(exc, "errno", None) not in SPACE_ERRORS:
                offline = False
            mode = "keeping offline mode" if offline else "using driver fallback"
            warn(f"Firmware staging failed, {mode} ({type(exc).__name__})")
        if offline:
            options.extend(["-e", "AIC8800_FIRMWARE_OFFLINE=1"])
        if guest and not isolated:
            guest_inputs(workspace, stack, options, snapshot.protected)
        if not isolated and images and not (workspace / IMAGE_CONFIG).exists():
            try:
                items = registry()
                if items or blobs.raw_deadline() > time.time():
                    sock = stack.enter_context(archive_server(items, protected=snapshot.protected))
                    options.extend(["--mount", f"type=bind,src={sock},dst={SOCKET},readonly"])
            except FETCH_ERRORS as exc:
                if getattr(exc, "errno", None) in SPACE_ERRORS:
                    raise
                warn(f"Using default image registry ({type(exc).__name__})")
        yield options


def maintain(delete=False):
    """Report missing inputs independently of the cleanup outcome."""
    try:
        with firmware(firmware_manifest(Path.cwd()), evict=delete) as missing:
            healthy = asset_store.sweep(delete=delete)
    except FETCH_ERRORS as exc:
        healthy = False
        warn(f"Firmware audit failed ({type(exc).__name__})")
        missing = [str(FIRMWARE_MANIFEST)]
    try:
        images = registry(evict=delete)
    except FETCH_ERRORS as exc:
        warn(f"Registry audit failed ({type(exc).__name__})")
        images = []
    if not images:
        missing.append("images.toml")
    if missing:
        warn("Missing build inputs: " + ", ".join(missing))
    return healthy and not missing


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--delete-expired", action="store_true")
    sys.exit(not maintain(parser.parse_args().delete_expired))
