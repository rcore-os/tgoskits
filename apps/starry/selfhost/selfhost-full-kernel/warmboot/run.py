#!/usr/bin/env python3
"""Stage a self-built warm boot or verify a completed, isolated VM run."""

import argparse
import json
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent


def compile_static(source, output):
    subprocess.run([
        "x86_64-linux-musl-gcc", "-static", "-O2", "-Wall", "-Wextra", "-Werror",
        source, "-o", output,
    ], check=True)


def prepare(run):
    # Earlier runners ignore arguments and unconditionally start a full build.
    publisher = HERE.parent / "guest-selfbuild.sh"
    if "--publish-only" not in publisher.read_text():
        raise ValueError("selfhost requires the --publish-only interface")
    run.mkdir(mode=0o700)
    assets = run / "assets"
    assets.mkdir()
    identity = secrets.token_hex(16)
    (run / "expected").write_text(identity)
    (assets / "boot-id").write_text(identity)
    shutil.copyfile(HERE / "guest.sh", assets / "guest.sh")
    shutil.copyfile(publisher, assets / publisher.name)
    compile_static(HERE / "transfer.c", assets / "transfer")
    with tempfile.TemporaryDirectory(dir=run) as tmp:
        root = Path(tmp)
        (root / "tmp").mkdir()
        shutil.copyfile(assets / "boot-id", root / "boot-id")
        compile_static(HERE.parents[2] / "nested-qemu/init.c", root / "init")
        subprocess.run([
            "cargo", "xtask", "image", "pack-initramfs", root, assets / "init.cpio",
        ], check=True)


def check(run):
    identity = (run / "expected").read_text()
    if not re.fullmatch("[0-9a-f]{32}", identity):
        raise ValueError("invalid run identity")
    if (run / "rc").read_text().strip() != "0":
        raise ValueError("QEMU failed")
    lifecycle = []
    with (run / "qmp.jsonl").open() as stream:
        for line in stream:
            reply = json.loads(line)
            if not isinstance(reply, dict) or "error" in reply:
                raise ValueError("invalid QMP response")
            event = reply.get("event")
            if event == "SHUTDOWN":
                data = reply.get("data", {})
                if not isinstance(data, dict) or not (
                    data.get("reason") == "guest-shutdown" and data.get("guest") is True
                ):
                    raise ValueError("expected guest shutdown")
            if event in ("RESUME", "STOP", "RESET", "SHUTDOWN"):
                lifecycle.append(event)
    if lifecycle != ["RESUME", "SHUTDOWN"]:
        raise ValueError(f"expected one uninterrupted VM, saw {lifecycle}")

    observed = []
    with (run / "serial.log").open(errors="replace") as stream:
        for line in stream:
            line = line.rstrip()
            if "panicked at" in line or "ARCEOS_PANIC_EMERGENCY" in line:
                raise ValueError("kernel panic")
            if line.startswith("Boot at "):
                observed.append("boot")
            elif line.startswith(("SELFHOST_WARM_", "NESTED_INIT_")):
                observed.append(line)
    expected = [
        "boot",
        f"SELFHOST_WARM_BUILD {identity}",
        f"SELFHOST_WARM_PUBLISHED {identity}",
        f"SELFHOST_WARM_TRANSFER {identity}",
        "boot",
        f"SELFHOST_WARM_KERNEL {identity}",
        "NESTED_INIT_STARTED",
        f"NESTED_INIT_OK arch=x86_64 pid=1 child=42 boot={identity}",
    ]
    for want, got in zip(expected, observed):
        if want != got:
            raise ValueError(f"expected {want!r}, got {got!r}")
    if len(observed) != len(expected):
        raise ValueError(f"incomplete or duplicate boot sequence: {observed!r}")
    print(f"SELFHOST_WARM_PASS {identity}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("prepare", "check"))
    parser.add_argument("run", type=Path)
    args = parser.parse_args()
    try:
        (prepare if args.action == "prepare" else check)(args.run.resolve())
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        sys.exit(f"selfhost warm boot: {exc}")
