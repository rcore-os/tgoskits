"""Check the controlled Starry direct-boot environment; never launch a guest.

The reviewed fw_cfg_dma_mem_write calls fw_cfg_dma_transfer synchronously:
descriptor, data copy and status write complete inline in both target ELFs.
https://github.com/qemu/qemu/blob/v11.1.2/hw/nvram/fw_cfg.c#L334-L465
Nix pins the reviewed binaries. Container builds use the repository's
warm-handoff matrix and installation receipts, not a version banner alone.
"""

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys


OPENSBI = "share/qemu/opensbi-riscv64-generic-fw_dynamic.bin"
NIX = json.loads(Path(__file__).with_name("qemu-nix.lock.json").read_text())
NIX_ROOT = Path("/nix/store") / NIX["output"]


def checked_file(root, relative, *, nix):
    path = root / relative
    info = path.stat()
    if (path.resolve(strict=True) != path or not stat.S_ISREG(info.st_mode)
            or not info.st_size or info.st_uid != 0
            or info.st_mode & (0o222 if nix else 0o022)):
        raise ValueError(f"untrusted QEMU package file: {path}")
    if nix:
        verify_digest(path, NIX["sha256"][relative])
    return path


def verify_digest(path, expected):
    with path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    if digest != expected:
        raise ValueError(f"QEMU package SHA-256 mismatch: {path}")


def container_package(name):
    found = shutil.which(name)
    if not found or not re.fullmatch(rf"/opt/qemu-[^/]+/bin/{re.escape(name)}", found):
        raise ValueError(f"{name}: expected the reviewed Nix output or repository "
                         f"container QEMU, found {found!r}")
    # Use the policy in this checkout, not the one in a possibly older image.
    # The checker verifies PATH and digests before probing any QEMU banner.
    checker = Path(__file__).resolve().parents[4] / "tools/containers/check-qemu.sh"
    subprocess.run(["/bin/bash", checker, "--require-warm-handoff"], check=True,
                   stdout=subprocess.DEVNULL, env={"PATH": os.environ["PATH"]})
    return Path(found).parents[1]


def verify_version(executable, version):
    probe = subprocess.run([executable, "--version"], env={}, capture_output=True,
                           timeout=10, check=True)
    if probe.stdout.splitlines()[:1] != [f"QEMU emulator version {version}".encode()]:
        raise ValueError(f"expected QEMU {version} at {executable}")


def resolve(arch):
    if sys.platform != "linux" or arch not in ("aarch64", "riscv64"):
        raise ValueError(f"no reviewed fw_cfg environment for {sys.platform}/{arch}")
    name = f"qemu-system-{arch}"
    # Only a missing output permits falling back to the repository image.
    # Do not ignore broken symlinks or permission errors in an installed pin.
    try:
        NIX_ROOT.lstat()
        nix = True
    except FileNotFoundError:
        nix = False
    if nix:
        root = NIX_ROOT
        checked_file(root, f"bin/{name}", nix=True)
        name = f".{name}-wrapped"
    else:
        root = container_package(name)
    executable = checked_file(root, f"bin/{name}", nix=nix)
    tools = {"executable": str(executable)}
    if arch == "riscv64":
        tools["firmware"] = str(checked_file(root, OPENSBI, nix=nix))
    if nix:
        verify_version(executable, "11.1.2")
    return tools


def check_boot(arch, boot, *, unbound_pci=False):
    if boot["uefi"] or not boot["to_bin"]:
        raise ValueError("expected raw direct boot")
    cmdline = (boot["cmdline"] or "").split()
    roots = [arg for arg in cmdline if arg.startswith("root=")]
    if roots != ["root=/dev/nvme0n1"] or cmdline.count("kexec") != 1:
        raise ValueError("expected a single NVMe root and kexec admission token")

    # Check the effective profile, including runner changes, without rebuilding
    # or overriding argv. Reject duplicate options and extra endpoints.
    arguments = boot["args"]
    if unbound_pci:
        if arch != "riscv64" or arguments[-2:] != ["-device", "pci-testdev"]:
            raise ValueError("expected the unbound RISC-V PCI test endpoint")
        arguments = arguments[:-2]
    args = iter(arguments)
    options = {}
    for key in args:
        if key in options:
            raise ValueError(f"duplicate QEMU option: {key}")
        options[key] = True if key in ("-no-user-config", "-nodefaults", "-no-reboot") else next(args, None)
    drive = options.pop("-drive", "")
    if not re.fullmatch(r"id=nvm,if=none,format=raw,snapshot=on,file=/[^,]+", drive or ""):
        raise ValueError("expected a single isolated raw NVMe drive")
    if arch == "riscv64" and options.pop("-bios", None) != "@firmware@":
        raise ValueError("RISC-V requires package-matched OpenSBI")
    arm = arch == "aarch64"
    if options != {
        "-no-user-config": True, "-nodefaults": True, "-no-reboot": True,
        "-machine": ("virt,gic-version=2,its=off,secure=off,virtualization=off,acpi=off"
                     if arm else "virt,aia=none,acpi=off"),
        "-accel": "tcg", "-cpu": "cortex-a53" if arm else "rv64",
        "-smp": "cpus=1,maxcpus=1", "-m": "512M", "-display": "none",
        "-monitor": "none", "-serial": "stdio", "-nic": "none",
        "-device": "nvme,serial=deadbeef,drive=nvm,max_ioqpairs=64,msix_qsize=65",
    }:
        raise ValueError("expected the controlled single-vCPU virt profile without extra devices or control channels")


if __name__ == "__main__":
    try:
        if len(sys.argv) < 3 or sys.argv[1:-2] not in ([], ["--unbound-pci"]):
            raise ValueError("usage: verify_host.py [--unbound-pci] ARCH BOOT_JSON")
        target, options = sys.argv[-2:]
        check_boot(target, json.loads(options), unbound_pci=len(sys.argv) == 4)
        # Only the foreground xtask service inherits the per-run isolated PATH.
        run = os.environ.get("TG_EXECUTION_DIR")
        if not run or os.environ.get("OSTOOL_SERVICE_DIR") != str(Path(run) / "service"):
            raise ValueError("use cargo xtask with its private foreground QEMU service")
        print(json.dumps(resolve(target)))
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        sys.exit(f"Starry QEMU fw_cfg preflight: {error}")
