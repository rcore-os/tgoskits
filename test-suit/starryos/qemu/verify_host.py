"""Check the controlled Starry direct-boot environment; never launch a guest.

The reviewed fw_cfg_dma_mem_write calls fw_cfg_dma_transfer synchronously:
descriptor, data copy and status write complete inline in both target ELFs.
https://github.com/qemu/qemu/blob/v11.1.2/hw/nvram/fw_cfg.c#L334-L465
11.1.1 has byte-identical hw/nvram/fw_cfg.c. A version banner alone does not
establish this property. Review it again before accepting a different package.
"""

import hashlib
import json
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
    # container/Dockerfile verifies the upstream source tarball. Compiled
    # outputs are not bit-reproducible across container rebuilds.
    found = shutil.which(name)
    if found:
        candidate = Path(found).resolve(strict=True)
        for version in ("11.1.1", "11.1.2"):
            root = Path(f"/opt/qemu-{version}")
            if candidate == root / "bin" / name:
                return root, version
    raise ValueError(f"{name}: expected the reviewed Nix output or repository "
                     f"container QEMU 11.1.1/11.1.2, found {found!r}")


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
        root, version = NIX_ROOT, "11.1.2"
        checked_file(root, f"bin/{name}", nix=True)
        name = f".{name}-wrapped"
    else:
        root, version = container_package(name)
    executable = checked_file(root, f"bin/{name}", nix=nix)
    tools = {"executable": str(executable)}
    if arch == "riscv64":
        tools["firmware"] = str(checked_file(root, OPENSBI, nix=nix))
    verify_version(executable, version)
    return tools


def check_boot(arch, boot):
    if boot["uefi"] or not boot["to_bin"]:
        raise ValueError("expected raw direct boot")
    roots = [arg for arg in (boot["cmdline"] or "").split() if arg.startswith("root=")]
    if roots != ["root=/dev/nvme0n1"]:
        raise ValueError("expected a single NVMe root")

    # Check the effective profile, including runner changes, without rebuilding
    # or overriding argv. Reject duplicate options and extra endpoints.
    args = iter(boot["args"])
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
        if len(sys.argv) not in (2, 3):
            raise ValueError("usage: verify_host.py ARCH [BOOT_JSON]")
        target = sys.argv[1]
        if len(sys.argv) == 3:
            check_boot(target, json.loads(sys.argv[2]))
        print(json.dumps(resolve(target)))
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        sys.exit(f"Starry QEMU fw_cfg preflight: {error}")
