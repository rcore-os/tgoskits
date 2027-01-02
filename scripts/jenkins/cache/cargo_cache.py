"""Lease host-local Cargo, npm and compiler caches to Jenkins containers."""

import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

import cache
from cache import cache_root, locked

LABEL = "org.tgoskits.jenkins.cargo"
NPM_LABEL = "org.tgoskits.jenkins.npm"
COMPILER_LABEL = "org.tgoskits.jenkins.sccache"
DOWNLOADS = ("git", "registry")
PACKAGE_LOCKS = (".package-cache", ".package-cache-mutate")
SCCACHE = "/usr/local/bin/sccache"
SCCACHE_DIR = "/tmp/jenkins-sccache"
SCCACHE_SIZE = "5G"
# Bound the number of dedicated stores. Other checks share executor slots.
DEDICATED_CHECKS = {
    ("workspace", "std-tests"),
    ("axvisor", "axvisor-qemu-axtest-aarch64"),
    ("axvisor", "axloader-qemu-x86-64"),
}


def shared_downloads_enabled():
    return os.getenv("TGOSKITS_CARGO_SHARED", "true") == "true"


def mark_last_use(path):
    # A stale eviction timestamp must not replace the container's exit status.
    try:
        os.utime(path)
    except OSError as exc:
        print(f"WARNING: Could not update {path.parent.name} last use: {exc}", file=sys.stderr)


@contextmanager
def downloads(workspace, cargo_home):
    root = cache_root("cargo-v1")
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
            mark_last_use(path)


@contextmanager
def npm_downloads(workspace):
    """Share only npm's content cache, never install trees or debug logs."""
    pin = workspace / "kernels/axvisor/web-ui/package-lock.json"
    if not pin.is_file():
        yield []
        return
    root = cache_root("npm-v1")
    if root.is_relative_to(workspace) or pin.resolve() != pin:
        raise ValueError("Unsafe npm cache or lockfile path")
    key = hashlib.sha256(pin.read_bytes()).hexdigest()
    path = root / key
    with locked(path, create=True, shared=True, wait=True):
        data = path / "_cacache"
        data.mkdir(exist_ok=True)
        if data.is_symlink():
            raise ValueError("Unsafe npm cache mount")
        os.utime(path)
        try:
            yield ["--label", f"{NPM_LABEL}={key}",
                   "--mount", f"type=bind,src={data},dst=/tmp/jenkins-npm/_cacache",
                   "-e", "npm_config_cache=/tmp/jenkins-npm", "-e", "npm_config_prefer_offline=true"]
        finally:
            mark_last_use(path)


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
    phase = os.getenv("MATRIX_PHASE")
    check = os.getenv("MATRIX_TEMPLATE") or check
    # Preserve the cache key and lease across the catalog rename.
    arch = re.fullmatch(r"starry-qemu-([a-z0-9-]+)", check)
    if arch:
        check = f"test-starry-{arch[1]}-qemu"
    # A concurrent run may hold the preferred store. Only try this executor's
    # normal slot as a fallback, without waiting or sharing a live server.
    stores = [f"{node}/{executor}"]
    if (phase, check) in DEDICATED_CHECKS:
        stores.insert(0, f"{phase}/{os.environ['CHECK_ID']}")
    elif phase == "starry" and check.endswith("-qemu"):
        stores.insert(0, f"starry/{check}")
    root = cache_root("sccache-v1")
    with ExitStack() as stack:
        try:
            for identity in stores:
                key = hashlib.sha256(identity.encode()).hexdigest()
                path = root / key
                try:
                    stack.enter_context(locked(path, create=True))
                except BlockingIOError:
                    continue
                if not cache.mounted(key, COMPILER_LABEL):
                    break
                stack.close()
            else:
                raise BlockingIOError("all eligible stores are busy")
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
                       "-e", "TGOSKITS_SCCACHE=true", "-e", f"SCCACHE_BASEDIRS={Path.cwd()}"]
            if control := os.getenv("CONTROL_DIR"):
                try:
                    (Path(control) / "sccache-key").write_text(key)
                except OSError as exc:
                    print(f"WARNING: Cannot record sccache key: {exc}", file=sys.stderr)
            yield options
        finally:
            mark_last_use(path)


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


def download_limit_kib():
    return cache.limit_gib("TGOSKITS_CARGO_CACHE_GIB") * 1024**2


def compiler_limit_kib():
    return cache.limit_gib("TGOSKITS_SCCACHE_GIB", default=80) * 1024**2


def npm_limit_kib():
    return cache.limit_gib("TGOSKITS_NPM_CACHE_GIB", default=2) * 1024**2


def sweep_npm(delete):
    return cache.sweep(cache_root("npm-v1"), NPM_LABEL, "[0-9a-f]{64}",
                       ("_cacache",), delete, npm_limit_kib())


def sweep_downloads(delete):
    return cache.sweep(cache_root("cargo-v1"), LABEL, "(?:shared-)?[0-9a-f]{64}",
                       DOWNLOADS + PACKAGE_LOCKS, delete, download_limit_kib())


def sweep_compiler(delete):
    return cache.sweep(cache_root("sccache-v1"), COMPILER_LABEL, "[0-9a-f]{64}",
                       ("data",), delete, compiler_limit_kib())


def maintain(delete=False):
    downloads_ok = sweep_downloads(delete)
    npm_ok = sweep_npm(delete)
    compiler_ok = sweep_compiler(delete)
    return downloads_ok and npm_ok and compiler_ok


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--delete-expired", action="store_true")
    sys.exit(not maintain(parser.parse_args().delete_expired))
