#!/usr/bin/env python3
"""Validate the StarryOS ESP32-S31 board image over the UART console.

The flow builds the board preset (optional), flashes the Image and manifest
(plus an optional partition table and rootfs), resets the target through the
CP210x DTR/RTS lines, captures the boot log, and runs interactive shell checks
covering the stage-4 acceptance criteria:

1. StarryOS banner and kernel initialization log;
2. ext2 rootfs mount from the flash window and user init marker;
3. CLIC timer operation across the 32-bit tick wrap (13.4 s at 320 MHz);
4. userspace execution and a stable shell after the timer wrap.
"""

import argparse
import fcntl
import os
import re
import select
import shutil
import struct
import subprocess
import sys
import termios
import time
import zlib
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
TARGET_DIR = REPO_ROOT / "target" / "esp32s31-starry"

PARTITION_TABLE_ADDR = 0x8000
IMAGE_ADDR = 0x210000
MANIFEST_ADDR = 0x70F000
ROOTFS_ADDR = 0x710000
MANIFEST_MAGIC = 0x455A_4953
TICK_WRAP_SECONDS = 2**32 / 320_000_000  # 32-bit time CSR at 320 MHz
BOOT_PROMPT = re.compile(rb"(?:^|\r?\n)(?:~|/) # ")

TIOCM_DTR = 0x002
TIOCM_RTS = 0x004
TIOCMSET = 0x5418

FAIL_PATTERNS = [
    re.compile(rb"(?i)\bpanic(?:ked)?\b"),
    re.compile(rb"Unknown trap"),
    re.compile(rb"unsupported RISC-V interrupt cause"),
    re.compile(rb"CLIC input \d+ is not routed"),
    re.compile(rb"No working init found"),
    re.compile(rb"ESP32-S31 ext2 root mount failed"),
    re.compile(rb"RuntimeFailure\(4\)"),
]


class TestFailure(Exception):
    pass


class SerialPort:
    def __init__(self, port, baud):
        self.fd = os.open(port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        attrs = termios.tcgetattr(self.fd)
        attrs[0] = 0
        attrs[1] = 0
        attrs[2] = termios.CS8 | termios.CREAD | termios.CLOCAL
        attrs[3] = 0
        speed = getattr(termios, f"B{baud}")
        attrs[4] = speed
        attrs[5] = speed
        attrs[6][termios.VMIN] = 0
        attrs[6][termios.VTIME] = 0
        termios.tcsetattr(self.fd, termios.TCSANOW, attrs)
        termios.tcflush(self.fd, termios.TCIFLUSH)
        self.capture = bytearray()
        self.log_file = None

    def close(self):
        os.close(self.fd)

    def _set_modem_lines(self, dtr, rts):
        bits = (TIOCM_DTR if dtr else 0) | (TIOCM_RTS if rts else 0)
        fcntl.ioctl(self.fd, TIOCMSET, struct.pack("I", bits))

    def reset(self):
        # Normal boot: keep IO0 high (DTR deasserted) and pulse EN through RTS.
        self._set_modem_lines(False, True)
        time.sleep(0.15)
        self._set_modem_lines(False, False)

    def _store(self, data):
        self.capture += data
        if self.log_file is not None:
            self.log_file.write(data)
            self.log_file.flush()

    def read_until(self, marker, timeout):
        deadline = time.monotonic() + timeout
        buf = bytearray()
        while time.monotonic() < deadline:
            ready, _, _ = select.select([self.fd], [], [], 0.05)
            if not ready:
                continue
            try:
                data = os.read(self.fd, 4096)
            except BlockingIOError:
                continue
            if not data:
                continue
            buf += data
            self._store(data)
            check_failures(bytes(self.capture))
            if isinstance(marker, re.Pattern):
                if marker.search(buf):
                    return bytes(buf)
            elif marker in buf:
                return bytes(buf)
        return None

    def command(self, line, timeout):
        os.write(self.fd, line.encode() + b"\n")
        output = self.read_until(b"~ # ", timeout)
        if output is None:
            raise TestFailure(
                f"shell command {line!r} did not return to the prompt within {timeout}s"
            )
        return output


def verify_manifest(image, manifest):
    data = image.read_bytes()
    raw = manifest.read_bytes()
    if len(raw) < 12:
        raise TestFailure(f"manifest {manifest} is shorter than 12 bytes")
    magic, size, crc = struct.unpack("<III", raw[-12:])
    if magic != MANIFEST_MAGIC:
        raise TestFailure(f"manifest magic is {magic:#x}, expected {MANIFEST_MAGIC:#x}")
    if size != len(data):
        raise TestFailure(
            f"manifest sizes {size} B but {image} is {len(data)} B; rebuild with "
            "`cargo xtask starry build --preset esp32s31`"
        )
    if crc != zlib.crc32(data):
        raise TestFailure(
            f"manifest CRC {crc:#x} does not match {image}; rebuild with "
            "`cargo xtask starry build --preset esp32s31`"
        )


def flash_bin(espflash, port, baud, address, path):
    cmd = [
        espflash,
        "write-bin",
        "-c",
        "esp32s31",
        "-p",
        port,
        "-B",
        str(baud),
        f"{address:#x}",
        str(path),
    ]
    print(f"flash {path} @ {address:#x}", flush=True)
    subprocess.run(cmd, check=True, stdin=subprocess.DEVNULL)


def require_pattern(capture, pattern, description):
    if not isinstance(pattern, bytes):
        pattern = pattern.encode()
    if pattern not in capture:
        raise TestFailure(f"missing {description}: {pattern.decode(errors='replace')!r}")


def find_line(text, pattern):
    match = re.search(pattern, text, re.MULTILINE)
    if not match:
        return None
    return match


def parse_uptime(output):
    match = find_line(output.decode("utf-8", "replace"), r"^(\d+\.\d+)\s+(\d+\.\d+)\s*$")
    if not match:
        raise TestFailure("could not parse /proc/uptime output")
    return float(match.group(1))


def check_failures(capture):
    for pattern in FAIL_PATTERNS:
        match = pattern.search(capture)
        if match:
            line_start = capture.rfind(b"\n", 0, match.start()) + 1
            line_end = capture.find(b"\n", match.end())
            if line_end < 0:
                line_end = len(capture)
            line = capture[line_start:line_end].decode("utf-8", "replace").strip()
            raise TestFailure(f"failure pattern {pattern.pattern!r} matched: {line}")


def run(args):
    image = Path(args.image).expanduser().resolve()
    manifest = Path(args.manifest).expanduser().resolve()
    rootfs = Path(args.rootfs).expanduser().resolve() if args.rootfs else None
    partition_table = (
        Path(args.partition_table).expanduser().resolve() if args.partition_table else None
    )
    log_path = Path(args.log).expanduser().resolve()
    espflash = args.espflash or shutil.which("espflash") or str(
        Path.home() / ".cargo" / "bin" / "espflash"
    )

    if args.build:
        subprocess.run(
            ["cargo", "xtask", "starry", "build", "--preset", "esp32s31"],
            cwd=REPO_ROOT,
            check=True,
        )

    if not args.no_flash:
        for path, label in (
            (image, "Image"),
            (manifest, "linux.size"),
            (rootfs, "rootfs"),
            (partition_table, "partition table"),
        ):
            if path is not None and not path.is_file():
                raise TestFailure(f"missing {label} {path}")
        if rootfs is None:
            print("warning: no --rootfs given; assuming the board already holds an ext2 rootfs")
        verify_manifest(image, manifest)

        if partition_table is not None:
            flash_bin(espflash, args.port, args.flash_baud, PARTITION_TABLE_ADDR, partition_table)
        if rootfs is not None:
            flash_bin(espflash, args.port, args.flash_baud, ROOTFS_ADDR, rootfs)
        flash_bin(espflash, args.port, args.flash_baud, IMAGE_ADDR, image)
        # The loader validates the manifest written last.
        flash_bin(espflash, args.port, args.flash_baud, MANIFEST_ADDR, manifest)

    log_path.parent.mkdir(parents=True, exist_ok=True)
    serial = SerialPort(args.port, args.baud)
    log_fd = open(log_path, "wb")
    serial.log_file = log_fd
    try:
        serial.reset()
        boot = serial.read_until(BOOT_PROMPT, args.boot_timeout)
        if boot is None:
            raise TestFailure(f"no user shell prompt within {args.boot_timeout}s after reset")
        print(f"boot: prompt reached in {len(serial.capture)} captured bytes", flush=True)

        require_pattern(boot, b"arch = riscv32", "StarryOS RV32 banner")
        require_pattern(boot, b"platform = ESP32-S31", "ESP32-S31 platform banner")
        require_pattern(boot, b"Logging is enabled.", "kernel bootstrap log")
        require_pattern(boot, b"Primary CPU 0 init OK.", "kernel initialization completion")
        require_pattern(boot, b"host initramfs unpacked", "built-in initramfs")
        require_pattern(
            boot, b"ESP32-S31 ext2 root mounted read-only", "ext2 rootfs mount"
        )
        require_pattern(
            boot, b"STARRY_RV32_BOARD_INIT_PASSED", "user init marker"
        )
        print("boot: banner, initramfs, ext2 root, init marker OK", flush=True)

        shell_out = serial.command("echo STARRY_RV32_SHELL_OK", args.command_timeout)
        shell_text = shell_out.decode("utf-8", "replace")
        if not re.search(r"(?m)^STARRY_RV32_SHELL_OK\s*$", shell_text):
            raise TestFailure("shell echo marker not found in output")
        print("shell: builtin echo OK", flush=True)

        uptime_out = serial.command("cat /proc/uptime", args.command_timeout)
        first_uptime = parse_uptime(uptime_out)
        print(f"timer: first uptime {first_uptime:.2f}s; waiting past tick wrap", flush=True)
        time.sleep(args.wrap_wait)
        uptime_out = serial.command("cat /proc/uptime", args.command_timeout)
        second_uptime = parse_uptime(uptime_out)
        if second_uptime < first_uptime + args.wrap_wait - 3.0:
            raise TestFailure(
                f"uptime did not advance across wait: {first_uptime:.2f}s -> {second_uptime:.2f}s"
            )
        if second_uptime <= TICK_WRAP_SECONDS:
            raise TestFailure(
                f"uptime {second_uptime:.2f}s did not pass the 32-bit tick wrap "
                f"({TICK_WRAP_SECONDS:.2f}s)"
            )
        print(
            f"timer: uptime advanced to {second_uptime:.2f}s past the "
            f"{TICK_WRAP_SECONDS:.2f}s tick wrap",
            flush=True,
        )

        uname_out = serial.command("uname -a", args.command_timeout)
        uname_text = uname_out.decode("utf-8", "replace")
        if "Linux starry" not in uname_text or "riscv32" not in uname_text:
            raise TestFailure("uname -a output missing Linux starry riscv32")
        print("userspace: dynamic BusyBox uname OK after tick wrap", flush=True)

        stable_out = serial.command("echo STARRY_RV32_BOARD_STABLE_OK", args.command_timeout)
        if not re.search(
            r"(?m)^STARRY_RV32_BOARD_STABLE_OK\s*$",
            stable_out.decode("utf-8", "replace"),
        ):
            raise TestFailure("stable shell marker not found after userspace command")
        print("stability: shell responsive after userspace command", flush=True)

        print(f"PASS: board validation log saved to {log_path}", flush=True)
    finally:
        log_fd.close()
        serial.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", default="/dev/ttyUSB0", help="serial device")
    parser.add_argument("--baud", type=int, default=115200, help="console baud rate")
    parser.add_argument(
        "--flash-baud", type=int, default=921600, help="espflash write baud rate"
    )
    parser.add_argument("--espflash", default=None, help="espflash executable")
    parser.add_argument(
        "--image",
        default=str(TARGET_DIR / "Image"),
        help="kernel image built by the esp32s31 preset",
    )
    parser.add_argument(
        "--manifest",
        default=str(TARGET_DIR / "linux.size"),
        help="loader manifest built by the esp32s31 preset",
    )
    parser.add_argument("--rootfs", default=None, help="ext2 rootfs image to flash")
    parser.add_argument(
        "--partition-table", default=None, help="partition table to flash at 0x8000"
    )
    parser.add_argument(
        "--build",
        action="store_true",
        help="run `cargo xtask starry build --preset esp32s31` first",
    )
    parser.add_argument(
        "--no-flash",
        action="store_true",
        help="skip flashing and only reset and validate the running image",
    )
    parser.add_argument(
        "--log",
        default=str(TARGET_DIR / "board-test.log"),
        help="path for the raw serial capture",
    )
    parser.add_argument("--boot-timeout", type=float, default=60.0)
    parser.add_argument("--command-timeout", type=float, default=40.0)
    parser.add_argument(
        "--wrap-wait",
        type=float,
        default=8.0,
        help="seconds to wait between uptime samples to cross the tick wrap",
    )
    args = parser.parse_args()
    try:
        run(args)
    except (TestFailure, subprocess.CalledProcessError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
