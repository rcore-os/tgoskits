#!/usr/bin/env python3
"""Build and atomically select a self-contained Studio host toolchain."""
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import uuid

ROOT = Path(__file__).resolve().parents[2]
HOME = Path.home()
DATA = Path(os.environ.get("XDG_DATA_HOME", HOME / ".local/share")) / "tgos-studio"
CACHE = Path(os.environ.get("XDG_CACHE_HOME", HOME / ".cache")) / "tgos-studio/build"
WEB = ROOT / "tools/hardware-kit/web"


def main():
    action = sys.argv[1] if len(sys.argv) > 1 else "prepare"
    if action not in ("prepare", "upgrade", "rollback"):
        raise SystemExit("usage: runtime.py prepare|upgrade|rollback [--with-ostool]")
    versions = DATA / "versions"
    versions.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (DATA / "install.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        current = DATA / "current"
        old = current.resolve() if current.is_symlink() else None
        if action == "rollback":
            candidate = (DATA / "previous").resolve(strict=True)
        elif action == "prepare" and old and old.is_dir() and (
            "--with-ostool" not in sys.argv or (old / "tools/ostool").exists()
        ):
            candidate = old
        else:
            candidate = build(versions, "--with-ostool" in sys.argv or
                              bool(old and (old / "tools/ostool").exists()))
        check(candidate)
        if old != candidate:
            if old and old.is_dir():
                select("previous", old)
            select("current", candidate)
        print((candidate / "manifest.json").read_text().strip())


def select(name, target):
    link = DATA / ("." + uuid.uuid4().hex)
    link.symlink_to(target)
    link.replace(DATA / name)


def run(*args, cwd=ROOT, **kwargs):
    kwargs.setdefault("stdout", sys.stderr)
    subprocess.run(args, cwd=cwd, check=True, **kwargs)


def build(versions, devices):
    CACHE.mkdir(mode=0o700, parents=True, exist_ok=True)
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    destination = versions / (revision[:12] + "-" + uuid.uuid4().hex[:8])
    with tempfile.TemporaryDirectory(dir=versions) as stage:
        package = Path(stage)
        web = CACHE / "web"
        if web.exists():
            shutil.rmtree(web)
        shutil.copytree(WEB, web, ignore=shutil.ignore_patterns("dist", "node_modules", "test-results"))
        run("npm", "ci", "--no-audit", "--no-fund", cwd=web)
        run("npm", "run", "build", cwd=web)
        target = CACHE / "target"
        env = dict(os.environ, CARGO_TARGET_DIR=str(target), CARGO_PROFILE_DEV_DEBUG="0",
                   TG_STUDIO_WEB=str(web / "dist"))
        run("cargo", "build", "--locked", "-p", "tg-xtask", "-p", "tg-studio", env=env)
        for name in ("tg-studio", "tg-xtask"):
            shutil.copy2(target / "debug" / name, package / name)
        shutil.copy2(Path(__file__), package / "runtime.py")
        if devices:
            version = next(line.split('"')[1] for line in (ROOT / "Cargo.toml").read_text().splitlines()
                           if line.startswith('ostool = "'))
            override = os.environ.get("TG_STUDIO_OSTOOL")
            cached = Path(override).resolve() if override else CACHE / ("ostool-" + version)
            if override and not cached.is_file():
                raise SystemExit("TG_STUDIO_OSTOOL must point to an executable ostool binary")
            if not cached.is_file():
                run("cargo", "install", "--locked", "--debug", "--version", "="+version,
                    "--root", package, "--bin", "ostool", "ostool", env=env)
                (package / "bin/ostool").replace(cached)
                (package / "bin").rmdir()
            (package / "tools").mkdir()
            shutil.copy2(cached, package / "tools/ostool")
        manifest = dict(format=1, revision=revision, version=destination.name,
                        path=str(destination / "tg-studio"), devices=devices,
                        files=digests(package,devices))
        (package / "manifest.json").write_text(json.dumps(manifest)+"\n")
        check(package)
        package.rename(destination)
    return destination


def digests(package, devices):
    names = ["tg-studio", "tg-xtask", "runtime.py"]
    if devices:
        names.append("tools/ostool")
    result = {}
    for name in names:
        with (package / name).open("rb") as stream:
            digest = hashlib.sha256()
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(block)
            result[name] = digest.hexdigest()
    return result


def check(package):
    manifest = json.loads((package / "manifest.json").read_text())
    if manifest["format"] != 1:
        raise SystemExit("incompatible Studio package")
    if "files" in manifest and manifest["files"] != digests(package,manifest["devices"]):
        raise SystemExit("incomplete Studio package")
    with tempfile.TemporaryDirectory() as work:
        root = Path(work)
        (root / "tools/hardware-kit").mkdir(parents=True)
        env = dict(os.environ, XDG_STATE_HOME=work)
        env.pop("TG_XTASK", None)
        def manage(action):
            output = subprocess.check_output(
                [package / "tg-studio", "studio", action, "--json"], cwd=root, env=env)
            return json.loads(output)
        doctor = manage("doctor")
        if not doctor["assets"] or (manifest["devices"] and not doctor["devices"]):
            raise SystemExit("Studio runtime check failed")
        run(package / "tg-xtask", "config-schema", "qemu", cwd=root,
            env=env, stdout=subprocess.DEVNULL)
        instance = manage("start")
        try:
            client = http.client.HTTPConnection("127.0.0.1", instance["port"], timeout=5)
            client.request("GET", "/identity")
            if client.getresponse().read().decode() != instance["id"]:
                raise SystemExit("Studio workspace identity mismatch")
            client.request("GET", "/")
            if b"/assets/" not in client.getresponse().read():
                raise SystemExit("Studio web assets missing")
            client.close()
        finally:
            manage("stop")


if __name__ == "__main__":
    main()
