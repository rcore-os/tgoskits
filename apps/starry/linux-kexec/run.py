#!/usr/bin/env python3
"""Manual Linux -> StarryOS kexec handoff runner under apps/starry/linux-kexec."""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

LINUX_VERSION = "7.1"
LINUX_SHA256 = "691f44797fbe790dc8a321604c927087526ad27b6d649925d60f8eed0a2564a0"

ARCH_SPECS = {
    "aarch64": {
        "linux_arch": "arm64",
        "config": "linux-arm64.config",
        "console": "ttyAMA0",
        "qemu_args": ["-machine", "virt", "-cpu", "cortex-a53"],
    },
    "riscv64": {
        "linux_arch": "riscv",
        "config": "linux-riscv64.config",
        "console": "ttyS0",
        "qemu_args": ["-machine", "virt", "-accel", "tcg", "-cpu", "rv64", "-nodefaults"],
    },
}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def cached_linux_image_path(case_dir: Path, arch: str, config_name: str) -> tuple[Path, Path]:
    config_hash = sha256_file(case_dir / config_name)
    cache_base = (
        os.environ.get("TGOS_LINUX_KEXEC_CACHE_DIR")
        or os.environ.get("XDG_CACHE_HOME")
        or str(Path.home() / ".cache")
    )
    cache_dir = Path(cache_base).expanduser().resolve() / "tgos-linux-kexec"
    return cache_dir, cache_dir / f"Image-{LINUX_VERSION}-{arch}-{config_hash}"


def fetch_linux_archive(cache_dir: Path, work_dir: Path) -> Path:
    major = LINUX_VERSION.split(".", 1)[0]
    archive_name = f"linux-{LINUX_VERSION}.tar.xz"
    archive = cache_dir / archive_name
    if archive.is_file() and sha256_file(archive) == LINUX_SHA256:
        return archive
    url = f"https://cdn.kernel.org/pub/linux/kernel/v{major}.x/{archive_name}"
    download = work_dir / f"download-{archive_name}"
    subprocess.run(
        [
            "curl",
            "-fsSL",
            "--retry",
            "3",
            "--connect-timeout",
            "15",
            "--max-time",
            "900",
            url,
            "-o",
            str(download),
        ],
        check=True,
    )
    actual = sha256_file(download)
    if actual != LINUX_SHA256:
        raise RuntimeError(f"SHA-256 mismatch for {url}: expected {LINUX_SHA256}, got {actual}")
    os.replace(download, archive)
    return archive


def resolve_linux_image(case_dir: Path, arch: str, explicit: str | None, build_linux: bool) -> Path:
    override = (explicit or os.environ.get("TGOS_LINUX_KEXEC_IMAGE", "")).strip()
    if override:
        image = Path(override).expanduser().resolve()
        if not image.is_file() or image.stat().st_size == 0:
            raise RuntimeError(f"Linux Image is missing or empty: {image}")
        return image

    spec = ARCH_SPECS[arch]
    cache_dir, cached_image = cached_linux_image_path(case_dir, arch, spec["config"])
    if cached_image.is_file() and cached_image.stat().st_size > 0:
        return cached_image

    if not build_linux:
        raise RuntimeError(
            "No cached Linux Image found and --build-linux was not requested. "
            f"Pass --linux-image <path>, set TGOS_LINUX_KEXEC_IMAGE, or re-run with --build-linux "
            f"(expected cache path: {cached_image})."
        )

    if not shutil.which("bc"):
        raise RuntimeError("Building Linux requires `bc` on PATH")

    cache_dir.mkdir(parents=True, exist_ok=True)
    linux_config = case_dir / spec["config"]
    with tempfile.TemporaryDirectory(prefix=f"{arch}.", dir=cache_dir) as tmp:
        work_dir = Path(tmp)
        archive = fetch_linux_archive(cache_dir, work_dir)
        subprocess.run(["tar", "-xJf", str(archive), "-C", str(work_dir)], check=True)
        src_dir = work_dir / f"linux-{LINUX_VERSION}"
        build_dir = work_dir / "build"
        kbuild = [
            "make",
            "-s",
            "-C",
            str(src_dir),
            f"O={build_dir}",
            f"ARCH={spec['linux_arch']}",
            f"CROSS_COMPILE={arch}-linux-musl-",
        ]
        subprocess.run([*kbuild, f"KCONFIG_ALLCONFIG={linux_config}", "allnoconfig"], check=True)
        dot_config = (build_dir / ".config").read_text()
        if "CONFIG_KEXEC_FILE=y" not in dot_config.splitlines():
            raise RuntimeError(f"{linux_config.name} did not enable CONFIG_KEXEC_FILE")
        subprocess.run([*kbuild, f"-j{os.cpu_count() or 1}", "Image"], check=True)
        built = build_dir / "arch" / spec["linux_arch"] / "boot" / "Image"
        if not built.is_file() or built.stat().st_size == 0:
            raise RuntimeError(f"Missing built Linux Image: {built}")
        os.replace(built, cached_image)
    return cached_image


def xtask_prefix() -> list[str]:
    xtask_bin = os.environ.get("XTASK_BIN", "").strip()
    return [xtask_bin] if xtask_bin else ["cargo", "xtask"]


def build_starry_image(repo_root: Path, arch: str) -> Path:
    env = os.environ.copy()
    env["AXBUILD_NO_SNAPSHOT"] = "1"
    proc = subprocess.run(
        [*xtask_prefix(), "starry", "build", "--arch", arch, "--preset", f"qemu-{arch}", "--smp", "1"],
        cwd=repo_root,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        check=False,
    )
    sys.stdout.write(proc.stdout)
    if proc.returncode != 0:
        raise RuntimeError(f"Starry build for {arch} failed with exit code {proc.returncode}")
    match = re.search(r"^\[axbuild\] starry artifact elf=(.+)$", proc.stdout, re.MULTILINE)
    if not match:
        raise RuntimeError(f"Could not locate built Starry ELF in xtask output for {arch}")
    starry_bin = Path(match.group(1).strip()).with_suffix(".bin")
    if not starry_bin.is_file() or starry_bin.stat().st_size == 0:
        raise RuntimeError(f"Missing Starry Image for {arch}: {starry_bin}")
    return starry_bin


def verify_serial_log(serial_log: str) -> None:
    phase = 0
    for raw_line in serial_log.splitlines():
        line = raw_line.rstrip("\r")
        if line.startswith(("LINUX_KEXEC_FAILED:", "STARRY_LINUX_KEXEC_FAILED:")):
            raise RuntimeError(f"kexec failure marker observed: {line}")
        if "ARCEOS_PANIC_EMERGENCY" in line or "Kernel panic" in line:
            raise RuntimeError(f"kernel panic observed: {line}")
        if line == "LINUX_KEXEC_LOADED":
            if phase != 0:
                raise RuntimeError("LINUX_KEXEC_LOADED appeared out of order or more than once")
            phase = 1
        elif line == "STARRY_LINUX_KEXEC_PASSED":
            if phase != 1:
                raise RuntimeError("STARRY_LINUX_KEXEC_PASSED appeared out of order or more than once")
            phase = 2
    if phase != 2:
        raise RuntimeError(
            "Expected LINUX_KEXEC_LOADED followed by STARRY_LINUX_KEXEC_PASSED exactly once"
        )


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arch", choices=sorted(ARCH_SPECS), required=True)
    parser.add_argument(
        "--linux-image",
        help="Path to a prebuilt Linux Image with CONFIG_KEXEC_FILE=y (overrides TGOS_LINUX_KEXEC_IMAGE)",
    )
    parser.add_argument(
        "--build-linux",
        action="store_true",
        help="Download and build Linux 7.1 into the local cache if no cached Image exists",
    )
    parser.add_argument("--timeout", type=int, default=30, help="QEMU timeout in seconds")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    case_dir = Path(__file__).resolve().parent
    repo_root = case_dir.parents[2]
    spec = ARCH_SPECS[args.arch]

    linux_image = resolve_linux_image(case_dir, args.arch, args.linux_image, args.build_linux)
    starry_bin = build_starry_image(repo_root, args.arch)

    cc = [f"{args.arch}-linux-musl-gcc", "-static", "-O2", "-Wall", "-Wextra", "-Werror"]
    with tempfile.TemporaryDirectory(prefix="starry-linux-kexec-") as tmp:
        work = Path(tmp)
        linux_root = work / "linux"
        starry_root = work / "starry"
        linux_root.mkdir()
        starry_root.mkdir()

        shutil.copy2(starry_bin, linux_root / "starry.bin")
        subprocess.run(
            [*cc, f'-DCONSOLE="{spec["console"]}"', str(case_dir / "linux-init.c"), "-o", str(linux_root / "init")],
            check=True,
        )
        subprocess.run(
            [*cc, str(case_dir / "starry-init.c"), "-o", str(starry_root / "init")],
            check=True,
        )
        (starry_root / "handoff-token").write_text("read from the second initramfs\n")

        subprocess.run(
            [*xtask_prefix(), "image", "pack-initramfs", str(starry_root), str(linux_root / "starry.cpio")],
            cwd=repo_root,
            check=True,
        )
        linux_cpio = work / "linux.cpio"
        subprocess.run(
            [*xtask_prefix(), "image", "pack-initramfs", str(linux_root), str(linux_cpio)],
            cwd=repo_root,
            check=True,
        )

        qemu_cmd = [
            f"qemu-system-{args.arch}",
            *spec["qemu_args"],
            "-smp",
            "1",
            "-m",
            "512M",
            "-display",
            "none",
            "-monitor",
            "none",
            "-serial",
            "stdio",
            "-nic",
            "none",
            "-no-reboot",
            "-kernel",
            str(linux_image),
            "-initrd",
            str(linux_cpio),
            "-append",
            f"earlycon console={spec['console']} rdinit=/init panic=1",
        ]
        try:
            result = subprocess.run(
                qemu_cmd,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=args.timeout,
                check=False,
            )
        except subprocess.TimeoutExpired as error:
            for stream, output in ((sys.stdout, error.stdout), (sys.stderr, error.stderr)):
                if isinstance(output, bytes):
                    output = output.decode(errors="replace")
                if output is not None:
                    stream.write(output)
                    stream.flush()
            raise
        sys.stdout.write(result.stdout)
        if result.returncode != 0:
            raise RuntimeError(f"QEMU exited with status {result.returncode}")
        verify_serial_log(result.stdout)
    return 0


if __name__ == "__main__":
    sys.exit(main())
