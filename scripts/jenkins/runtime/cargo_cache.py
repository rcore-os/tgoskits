"""Lease host-local Cargo downloads and compiler caches to Jenkins containers."""

import argparse
from contextlib import ExitStack, contextmanager
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

LABEL = "org.tgoskits.jenkins.cargo"
COMPILER_LABEL = "org.tgoskits.jenkins.sccache"
DOWNLOADS = ("git", "registry")
PACKAGE_LOCKS = (".package-cache", ".package-cache-mutate")
ZEPHYR_LABEL = "org.tgoskits.jenkins.zephyr"
RETENTION_DAYS = 14
SCCACHE = "/usr/local/bin/sccache"
SCCACHE_DIR = "/tmp/jenkins-sccache"
SCCACHE_SIZE = "5G"


def cache_root(name="cargo-v1"):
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
        raise ValueError("Unsafe Cargo cache root")
    return root


def shared_downloads_enabled():
    return os.getenv("TGOSKITS_CARGO_SHARED", "true") == "true"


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
                fcntl.flock(fd, mode if wait else mode | fcntl.LOCK_NB)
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


@contextmanager
def downloads(workspace, cargo_home):
    root = cache_root()
    if root.is_relative_to(workspace):
        raise ValueError("Cargo cache must be outside the Jenkins workspace")
    if cargo_home.resolve() != cargo_home or not cargo_home.is_relative_to(workspace):
        raise ValueError("Unsafe Cargo home")
    shared = shared_downloads_enabled()
    if shared:
        pin = workspace / "rust-toolchain.toml"
        if pin.is_symlink() or not pin.is_file():
            raise ValueError("Shared Cargo downloads require the repository toolchain pin")
        key = "shared-" + hashlib.sha256(pin.read_bytes()).hexdigest()
    else:
        key = hashlib.sha256(os.fsencode(workspace)).hexdigest()
    path = root / key
    with locked(path, create=True, shared=shared, wait=True):
        options = ["--label", f"{LABEL}={key}"]
        if shared:
            # Each job has a private Cargo usage database, so it must not GC
            # packages used by other jobs. Maintenance expires idle generations.
            options.extend(["-e", "CARGO_CACHE_AUTO_CLEAN_FREQUENCY=never"])
            print(f"Shared Cargo downloads: {key[:19]}", file=sys.stderr)
        for name in DOWNLOADS + (PACKAGE_LOCKS if shared else ()):
            src, dest = path / name, cargo_home / name
            if name in PACKAGE_LOCKS:
                # Cargo coordinates downloads and mutation via these two inodes.
                # A separate lock in each container would not protect shared data.
                for file in (src, dest):
                    file.parent.mkdir(parents=True, exist_ok=True)
                    try:
                        file.touch(mode=0o600, exist_ok=False)
                    except FileExistsError:
                        pass
                    if file.is_symlink() or not file.is_file():
                        raise ValueError("Invalid Cargo package lock")
            else:
                src.mkdir(exist_ok=True)
                dest.mkdir(parents=True, exist_ok=True)
            if src.is_symlink() or dest.resolve() != dest:
                raise ValueError("Unsafe Cargo cache mount")
            options.extend(["--mount", f"type=bind,src={src},dst={dest}"])
        os.utime(path)
        try:
            yield options
        finally:
            os.utime(path)


def mounted(key, label=LABEL):
    # A Docker container may outlive its launcher after agent failure.
    return bool(subprocess.check_output([
        "docker", "ps", "-aq", "--filter", f"label={label}={key}",
    ], timeout=30).strip())


def compiler_binary():
    if os.getenv("TGOSKITS_SCCACHE", "true") != "true":
        return None
    binary = cache_root("bin") / "sccache"
    if binary.is_file() and not binary.is_symlink() and os.access(binary, os.X_OK):
        return binary
    return None


@contextmanager
def compiler_cache():
    # Each server runs in its own container. A local disk backend must have
    # exactly one live server, even after losing the Jenkins launcher.
    check = os.getenv("CHECK_ID")
    if not check:
        yield []
        return
    node = os.getenv("NODE_NAME")
    executor = os.getenv("EXECUTOR_NUMBER")
    binary = compiler_binary()
    if not node or not executor or not binary:
        print("sccache disabled: check configuration, executable and executor identity", file=sys.stderr)
        yield []
        return
    # Jenkins may assign a long Starry QEMU suite to a different executor
    # on every build. Reuse its host-local cache under the same exclusive lease.
    # Preserve the cache key and lease across the catalog rename.
    arch = re.fullmatch(r"starry-qemu-([a-z0-9-]+)", check)
    if arch:
        check = f"test-starry-{arch[1]}-qemu"
    suite = os.getenv("MATRIX_PHASE") == "starry" and check.endswith("-qemu")
    identity = f"starry/{check}" if suite else f"{node}/{executor}"
    key = hashlib.sha256(identity.encode()).hexdigest()
    path = cache_root("sccache-v1") / key
    with ExitStack() as stack:
        try:
            stack.enter_context(locked(path, create=True))
            if mounted(key, COMPILER_LABEL):
                raise BlockingIOError("container still attached")
            data = path / "data"
            data.mkdir(exist_ok=True)
            if data.is_symlink():
                raise ValueError("Unsafe sccache mount")
            os.utime(path)
        except (OSError, subprocess.SubprocessError) as exc:
            print(f"sccache disabled: {exc}", file=sys.stderr)
            yield []
            return
        try:
            options = ["--label", f"{COMPILER_LABEL}={key}",
                       "--mount", f"type=bind,src={binary},dst={SCCACHE},readonly",
                       "--mount", f"type=bind,src={data},dst={SCCACHE_DIR}",
                       "-e", "TGOSKITS_SCCACHE=true"]
            if suite:
                options.extend(["-e", f"SCCACHE_BASEDIRS={Path.cwd()}"])
            yield options
        finally:
            os.utime(path)


@contextmanager
def compiler_server():
    """Start a private server in the check container, never on the agent."""
    # Only a successful host-side lease sets this flag inside the container.
    if os.getenv("TGOSKITS_SCCACHE") != "true" or os.getenv("RUSTC_WRAPPER"):
        yield
        return
    with ExitStack() as stack:
        try:
            # Jenkins artifact transfer may strip executable bits from control files.
            directory = stack.enter_context(tempfile.TemporaryDirectory(prefix="jenkins-rustc-"))
            wrapper = Path(directory) / "rustc_wrapper.py"
            shutil.copyfile(Path(__file__).with_name(wrapper.name), wrapper)
            wrapper.chmod(0o700)
            server = dict(SCCACHE_DIR=SCCACHE_DIR, SCCACHE_CACHE_SIZE=SCCACHE_SIZE,
                          SCCACHE_IDLE_TIMEOUT="0", SCCACHE_IGNORE_SERVER_IO_ERROR="1")
            subprocess.run([SCCACHE, "--start-server"], env={**os.environ, **server},
                           check=True, timeout=20)
        except (OSError, subprocess.SubprocessError) as exc:
            print(f"sccache startup failed, using rustc: {exc}", file=sys.stderr)
            yield
            return
        options = dict(server, RUSTC_WRAPPER=str(wrapper), TGOSKITS_SCCACHE_BIN=SCCACHE,
                       CARGO_INCREMENTAL="0")
        stack.callback(os.environ.update, {k: os.environ[k] for k in options if k in os.environ})
        for key in options.keys() - os.environ.keys():
            stack.callback(os.environ.pop, key, None)
        os.environ.update(options)
        try:
            yield
        finally:
            # The final statistics go to the check log. Never overwrite the check result.
            try:
                subprocess.run([SCCACHE, "--stop-server"], check=True, timeout=10)
            except (OSError, subprocess.SubprocessError) as exc:
                print(f"sccache statistics unavailable: {exc}", file=sys.stderr)


def limit_gib(variable):
    gib = int(os.getenv(variable, "20"))
    if gib < 1:
        raise ValueError(f"{variable} must be a positive integer")
    return gib


def download_limit_kib():
    return limit_gib("TGOSKITS_CARGO_CACHE_GIB") * 1024**2


def usage_kib(path):
    size, *_ = subprocess.check_output(["du", "-sk", "--", path], text=True, timeout=60).split()
    return int(size)


def evict_idle(candidates, *, excess, delete, eligible):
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
        except (BlockingIOError, FileNotFoundError):
            continue
        except (OSError, subprocess.SubprocessError) as exc:
            print(f"WARNING: Cannot reclaim {path.name} ({type(exc).__name__})", file=sys.stderr)
            complete = False
    return complete


def sweep(root, label, pattern, allowed, delete, limit_kib=None):
    print(f"Cache: {root}, retention={RETENTION_DAYS} days, delete={delete}")
    if not root.exists():
        return True

    def managed(path):
        return all(p.name in allowed and not p.is_symlink() for p in path.iterdir())

    # Count only managed downloads. A lease may be acquired between measurement
    # and eviction, so recheck the directory under an exclusive lock below.
    candidates = []
    complete = True
    for path in root.iterdir():
        if not re.fullmatch(pattern, path.name) or path.is_symlink() or not path.is_dir():
            continue
        try:
            if not managed(path):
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
    reclaimed = evict_idle(candidates, delete=delete, excess=total - limit_kib if limit_kib else 0,
                           eligible=lambda path: managed(path) and not mounted(path.name, label))
    return complete and reclaimed


def maintain(delete=False):
    downloads_ok = sweep(cache_root(), LABEL, "(?:shared-)?[0-9a-f]{64}", DOWNLOADS + PACKAGE_LOCKS,
                         delete, download_limit_kib())
    compiler_ok = sweep(cache_root("sccache-v1"), COMPILER_LABEL, "[0-9a-f]{64}", ("data",), delete)
    zephyr_ok = sweep(cache_root("zephyr-v1"), ZEPHYR_LABEL, "[0-9a-f]{40}", ("source", "partial"), delete)
    return downloads_ok and compiler_ok and zephyr_ok


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--delete-expired", action="store_true")
    sys.exit(not maintain(parser.parse_args().delete_expired))
