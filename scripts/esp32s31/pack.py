#!/usr/bin/env python3
"""Pack a built RISC-V kernel ELF into an ESP32-S31 loader payload.

Driven by preset environment:
  AXBUILD_POST_BUILD_ELF          built ELF path (set by axbuild)
  AXBUILD_POST_BUILD_TARGET_DIR   cargo target directory (set by axbuild)
  ESP32S31_PARTITION_SIZE         linux partition size in bytes (default from partition-table.csv)
  ESP32S31_OUT_SUBDIR             output subdirectory below target-dir when
                                  ESP32S31_OUT_DIR is unset (default esp32s31;
                                  the esp32s31 preset sets esp32s31-arceos)
  ESP32S31_OUT_DIR                explicit output directory override
"""

import os
import struct
import subprocess
import sys
import zlib
from pathlib import Path

from layout import (
    IMAGE_LOAD_ADDR,
    IMAGE_SPAN_LIMIT,
    LINUX_OFFSET,
    LINUX_SIZE,
    MANIFEST_SIZE,
)

LOAD = IMAGE_LOAD_ADDR
SPAN_LIMIT = IMAGE_SPAN_LIMIT
LINUX_BASE = LINUX_OFFSET
MANIFEST_MAGIC = 0x455A_4953  # "SIZE"
IMAGE_MAGIC = b"RISCV\0\0\0"
IMAGE_MAGIC2 = 0x0543_5352
VALID_ENTRIES = (0x5000_0000, 0xC000_0000)


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


def run(command: list[str]) -> str:
    return subprocess.run(command, check=True, text=True, capture_output=True).stdout


def llvm_objcopy() -> str:
    host = next(
        line.split(": ", 1)[1]
        for line in run(["rustc", "-vV"]).splitlines()
        if line.startswith("host: ")
    )
    sysroot = Path(run(["rustc", "--print", "sysroot"]).strip())
    return str(sysroot / "lib" / "rustlib" / host / "bin" / "llvm-objcopy")


def main() -> None:
    elf = Path(os.environ["AXBUILD_POST_BUILD_ELF"])
    target_dir = Path(os.environ["AXBUILD_POST_BUILD_TARGET_DIR"])
    partition = int(os.environ.get("ESP32S31_PARTITION_SIZE", hex(LINUX_SIZE)), 0)
    subdir = os.environ.get("ESP32S31_OUT_SUBDIR", "esp32s31")
    out_dir = Path(os.environ.get("ESP32S31_OUT_DIR", target_dir / subdir))
    out_dir.mkdir(parents=True, exist_ok=True)

    if not elf.is_file():
        fail(f"missing ELF {elf}")

    entry = struct.unpack("<I", elf.read_bytes()[0x18:0x1C])[0]
    if entry not in VALID_ENTRIES:
        fail(f"unexpected ELF entry {entry:#x}")

    image = out_dir / "Image"
    subprocess.run(
        [llvm_objcopy(), "-O", "binary", str(elf), str(image)], check=True
    )
    data = image.read_bytes()

    if len(data) < 0x40:
        fail("image is smaller than the RISC-V Image header")
    if data[0x30:0x38] != IMAGE_MAGIC:
        fail("missing RISCV image magic at 0x30")
    if struct.unpack("<I", data[0x38:0x3C])[0] != IMAGE_MAGIC2:
        fail("missing RISC-V image magic2 at 0x38")

    span = struct.unpack("<Q", data[0x10:0x18])[0]
    if span < len(data):
        fail(f"span {span:#x} is smaller than image size {len(data):#x}")
    if LOAD + span > SPAN_LIMIT:
        fail(f"span {span:#x} exceeds the loader limit")
    payload_limit = partition - MANIFEST_SIZE
    if len(data) > payload_limit:
        fail(
            f"image {len(data)} B exceeds the {partition:#x} B linux partition "
            f"payload limit {payload_limit} B (partition minus {MANIFEST_SIZE} B manifest)"
        )

    manifest = struct.pack("<III", MANIFEST_MAGIC, len(data), zlib.crc32(data))
    size = out_dir / "linux.size"
    size.write_bytes(b"\xff" * (MANIFEST_SIZE - len(manifest)) + manifest)

    print(f"payload: {image} ({len(data)} B, crc32={zlib.crc32(data):#010x})")
    print(f"manifest: {size} (linux partition {partition:#x} B)")
    print(f"span: {span:#x}, load: {LOAD:#x}")
    print(
        "flash: "
        f"espflash write-bin -c esp32s31 -p PORT -B 921600 {LINUX_BASE:#x} {image} ; "
        f"espflash write-bin -c esp32s31 -p PORT -B 921600 "
        f"{LINUX_BASE + partition - MANIFEST_SIZE:#x} {size}"
    )


if __name__ == "__main__":
    main()
