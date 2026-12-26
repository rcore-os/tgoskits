#!/usr/bin/env python3
"""Check that qemu-x86_64.toml's real QEMU arguments enable KVM."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib

if not os.access("/dev/kvm", os.R_OK | os.W_OK):
    print("SKIP: /dev/kvm is missing or not readable/writable", file=sys.stderr)
    sys.exit(77)

with tempfile.TemporaryDirectory(prefix="selfhost-kvm-") as directory:
    workspace = Path(directory)
    disk = workspace / "target/axbuild/rootfs/rootfs-x86_64-selfhost.img"
    disk.parent.mkdir(parents=True)
    with disk.open("xb") as image:
        image.truncate(16 * 1024 * 1024)
    config = Path(__file__).with_name("qemu-x86_64.toml")
    raw_args = tomllib.loads(config.read_text(encoding="utf-8"))["args"]
    args = [
        arg.replace("${workspace}", directory)
        for arg in raw_args if arg != "-nographic"
    ]
    args += ["-display", "none", "-serial", "none", "-monitor", "none",
             "-qmp", "stdio", "-S"]
    names = ("qmp_capabilities", "query-accelerators", "quit")
    requests = [{"execute": name, "id": name} for name in names]
    result = subprocess.run(
        ["qemu-system-x86_64", *args],
        input="".join(json.dumps(request) + "\n" for request in requests),
        stdout=subprocess.PIPE, text=True, timeout=30, check=True,
    )
    replies = {
        message["id"]: message
        for message in map(json.loads, result.stdout.splitlines())
        if "id" in message
    }
    for name in names:
        reply = replies.get(name)
        if reply is None or "error" in reply or "return" not in reply:
            raise RuntimeError(f"QMP {name} failed or missing: {reply}")
    enabled = replies["query-accelerators"]["return"]["enabled"]
    if enabled != "kvm":
        raise RuntimeError(f"expected enabled accelerator kvm, got {enabled!r}")
    print(f"PASS: enabled={enabled}")
