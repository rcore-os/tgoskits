#!/usr/bin/env python3
"""Prepare the Linux Image and nested initramfs archives for Linux -> StarryOS kexec."""

from __future__ import annotations

import hashlib
import os
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

LINUX_VERSION = "7.1"
LINUX_SHA256 = "691f44797fbe790dc8a321604c927087526ad27b6d649925d60f8eed0a2564a0"
BC_VERSION = "1.07.1"
BC_SHA256 = "62adfca89b0a1c0164c2cdca59ca210c1d44c3ffc46daf9931cf4942664cb02a"

ARCH_SPECS = {
    "aarch64": ("arm64", "linux-arm64.config", "ttyAMA0"),
    "riscv64": ("riscv", "linux-riscv64.config", "ttyS0"),
}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fetch(url: str, expected_sha256: str, cache_dir: Path, work_dir: Path) -> Path:
    archive = cache_dir / url.rsplit("/", 1)[-1]
    if archive.is_file() and sha256_file(archive) == expected_sha256:
        return archive
    download = work_dir / f"download-{archive.name}"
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
    if actual != expected_sha256:
        raise RuntimeError(
            f"SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual}"
        )
    os.replace(download, archive)
    return archive


def prepare_bc(cache_dir: Path, work_dir: Path, env: dict[str, str]) -> None:
    if not env.get("TGOS_FORCE_BC_FALLBACK") and shutil.which("bc", path=env.get("PATH")):
        return
    print(f"building GNU bc {BC_VERSION}", flush=True)
    archive = fetch(
        f"https://ftp.gnu.org/gnu/bc/bc-{BC_VERSION}.tar.gz",
        BC_SHA256,
        cache_dir,
        work_dir,
    )
    subprocess.run(["tar", "-xzf", str(archive), "-C", str(work_dir)], check=True)
    bc_dir = work_dir / f"bc-{BC_VERSION}"
    subprocess.run(["./configure", "--quiet"], cwd=bc_dir, check=True, env=env)
    subprocess.run(["make", "-s", "-C", "lib"], cwd=bc_dir, check=True, env=env)
    if not shutil.which("ed", path=env.get("PATH")):
        fix_script = bc_dir / "bc/fix-libmath_h"
        fix_script.write_text(
            "#!/bin/sh\n"
            "set -e\n"
            "sed -i '$d; s/.*/\"&\",/; 1s/^/{/' libmath.h\n"
            "sed -i '$s/,$/,0}/' libmath.h\n"
        )
        fix_script.chmod(0o755)
    subprocess.run(["make", "-s", "-C", "bc", "bc"], cwd=bc_dir, check=True, env=env)
    env["PATH"] = f"{bc_dir / 'bc'}:{env.get('PATH', '')}"


def prepare_linux_image(case_dir: Path, arch: str, linux_arch: str, config_name: str) -> Path:
    override = os.environ.get("TGOS_LINUX_KEXEC_IMAGE", "").strip()
    if override:
        image = Path(override).resolve()
        if not image.is_file() or image.stat().st_size == 0:
            raise RuntimeError(f"TGOS_LINUX_KEXEC_IMAGE is missing or empty: {image}")
        return image

    linux_config = case_dir / config_name
    config_hash = sha256_file(linux_config)
    cache_base = (
        os.environ.get("TGOS_LINUX_KEXEC_CACHE_DIR")
        or os.environ.get("RUNNER_TEMP")
        or os.environ.get("XDG_CACHE_HOME")
        or str(Path.home() / ".cache")
    )
    cache_dir = Path(cache_base).expanduser().resolve() / "tgos-linux-kexec"
    cache_dir.mkdir(parents=True, exist_ok=True)
    linux_image = cache_dir / f"Image-{LINUX_VERSION}-{arch}-{config_hash}"

    force_bc = bool(os.environ.get("TGOS_FORCE_BC_FALLBACK"))
    if linux_image.is_file() and linux_image.stat().st_size > 0 and not force_bc:
        return linux_image

    with tempfile.TemporaryDirectory(prefix=f"{arch}.", dir=cache_dir) as tmp:
        work_dir = Path(tmp)
        env = os.environ.copy()
        major = LINUX_VERSION.split(".", 1)[0]
        archive = fetch(
            f"https://cdn.kernel.org/pub/linux/kernel/v{major}.x/linux-{LINUX_VERSION}.tar.xz",
            LINUX_SHA256,
            cache_dir,
            work_dir,
        )
        subprocess.run(["tar", "-xJf", str(archive), "-C", str(work_dir)], check=True)
        prepare_bc(cache_dir, work_dir, env)

        build_dir = work_dir / "build"
        src_dir = work_dir / f"linux-{LINUX_VERSION}"
        kbuild = [
            "make",
            "-s",
            "-C",
            str(src_dir),
            f"O={build_dir}",
            f"ARCH={linux_arch}",
            f"CROSS_COMPILE={arch}-linux-musl-",
        ]
        subprocess.run(
            [*kbuild, f"KCONFIG_ALLCONFIG={linux_config}", "allnoconfig"],
            check=True,
            env=env,
        )
        dot_config = (build_dir / ".config").read_text()
        if "CONFIG_KEXEC_FILE=y" not in dot_config.splitlines():
            raise RuntimeError(f"{config_name} did not enable CONFIG_KEXEC_FILE")
        subprocess.run([*kbuild, f"-j{os.cpu_count() or 1}", "Image"], check=True, env=env)
        built = build_dir / "arch" / linux_arch / "boot" / "Image"
        if not built.is_file() or built.stat().st_size == 0:
            raise RuntimeError(f"Missing Linux Image: {built}")
        os.replace(built, linux_image)
    return linux_image


def pack_newc_cpio(source_dir: Path, output_path: Path) -> None:
    def align4(size: int) -> bytes:
        rem = size % 4
        return b"\0" * ((4 - rem) % 4)

    def write_entry(stream, ino: int, mode: int, name: bytes, data: bytes) -> None:
        name_z = name + b"\0"
        header = (
            f"070701"
            f"{ino:08x}{mode:08x}{0:08x}{0:08x}"
            f"{1:08x}{0:08x}{len(data):08x}"
            f"{0:08x}{0:08x}{0:08x}{0:08x}"
            f"{len(name_z):08x}{0:08x}"
        ).encode("ascii")
        stream.write(header)
        stream.write(name_z)
        stream.write(align4(len(header) + len(name_z)))
        stream.write(data)
        stream.write(align4(len(data)))

    entries = sorted(p for p in source_dir.rglob("*") if p.is_file() or p.is_dir())
    with output_path.open("wb") as stream:
        for ino, path in enumerate(entries, start=1):
            rel = path.relative_to(source_dir).as_posix().encode("utf-8")
            if path.is_dir():
                write_entry(stream, ino, stat.S_IFDIR | 0o755, rel, b"")
            else:
                mode = stat.S_IFREG | (0o755 if os.access(path, os.X_OK) else 0o644)
                write_entry(stream, ino, mode, rel, path.read_bytes())
        write_entry(stream, 0, 0, b"TRAILER!!!", b"")


def main() -> int:
    arch = os.environ.get("AXBUILD_ARCH", "").strip()
    if arch not in ARCH_SPECS:
        raise RuntimeError(f"Unsupported AXBUILD_ARCH={arch!r}; expected one of {sorted(ARCH_SPECS)}")
    linux_arch, config_name, console = ARCH_SPECS[arch]

    target_dir = Path(os.environ["AXBUILD_TARGET_DIR"]).resolve()
    starry_elf = Path(os.environ["AXBUILD_STARRY_ELF"]).resolve()
    starry_bin = starry_elf.with_suffix(".bin")
    if not starry_bin.is_file() or starry_bin.stat().st_size == 0:
        raise RuntimeError(f"Missing Starry Image for {arch}: {starry_bin}")

    case_dir = Path(__file__).resolve().parent
    out_dir = target_dir / "axbuild" / "linux-kexec" / arch
    out_dir.mkdir(parents=True, exist_ok=True)

    linux_image = prepare_linux_image(case_dir, arch, linux_arch, config_name)
    staged_image = out_dir / "Image"
    if staged_image.is_symlink() or staged_image.exists():
        staged_image.unlink()
    try:
        staged_image.symlink_to(linux_image)
    except OSError:
        shutil.copy2(linux_image, staged_image)

    cc = [f"{arch}-linux-musl-gcc", "-static", "-O2", "-Wall", "-Wextra", "-Werror"]
    with tempfile.TemporaryDirectory(prefix="starry-linux-kexec-") as tmp:
        work = Path(tmp)
        linux_root = work / "linux"
        starry_root = work / "starry"
        linux_root.mkdir()
        starry_root.mkdir()

        shutil.copy2(starry_bin, linux_root / "starry.bin")
        subprocess.run(
            [*cc, f'-DCONSOLE="{console}"', str(case_dir / "linux-init.c"), "-o", str(linux_root / "init")],
            check=True,
        )
        subprocess.run(
            [*cc, str(case_dir / "starry-init.c"), "-o", str(starry_root / "init")],
            check=True,
        )
        (starry_root / "handoff-token").write_text("read from the second initramfs\n")
        pack_newc_cpio(starry_root, linux_root / "starry.cpio")
        pack_newc_cpio(linux_root, out_dir / "linux.cpio")

    return 0


if __name__ == "__main__":
    sys.exit(main())
