"""Boot a preloaded SE3588 display FIT from an idle vendor U-Boot prompt."""

import argparse
import gzip
import re
import secrets
import time
import zlib
from pathlib import Path

import serial

FIT = 0x3800000
# The desktop FIT includes Xfce's icon themes. Its staging area ends
# before the working FDT, leaving the firmware FDT at 0x8300000 intact.
FDT = 0x8000000
KERNEL = 0x400000
RAMDISK = 0xC200000
RAMDISK_END = 0x10000000
FW_SIZE = 0x43000
FB = 0x30000000
WIDTH, HEIGHT = 1200, 1920
PITCH = WIDTH * 4
SIZE = PITCH * HEIGHT


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def observed(marker, line):
    if marker == "HDMI0 receiver status":
        # An optional SCDC read cannot establish that the display is visible.
        return line.strip() in ("receiver: Locked,", "receiver: Unreported,")
    if marker.startswith(('("xfce4-terminal"', '("Thunar"')):
        # Ignore hidden 10x10 helper windows created before the main window.
        return bool(re.search(re.escape(marker) + r"\s+[1-9]\d{2,}x[1-9]\d{2,}", line))
    if marker == "applicationsmenu":
        return line.strip() == marker
    if marker == "Xfce icons loaded":
        return bool(re.fullmatch(r"Xfce icons loaded: [1-9]\d*", line.strip()))
    return marker in line


def payloads(path):
    data = path.read_bytes()
    require(
        data[:4] == bytes.fromhex("d00dfeed") and FIT + len(data) <= FDT,
        "unexpected FIT",
    )
    offsets = {}
    for name, limit in (
        ("starry.bin", FIT - KERNEL),
        ("se.dtb", 0x80000),
        ("ram.cpio", RAMDISK_END - RAMDISK),
    ):
        image = (path.parent / name).read_bytes()
        offset = data.find(image)
        require(
            0 < len(image) < limit
            and offset > 0
            and offset % 4 == 0
            and data.rfind(image) == offset,
            f"invalid FIT component: {name}",
        )
        offsets[name] = FIT + offset, len(image)
    return len(data), zlib.crc32(data), offsets


def check_board(run):
    info = run("bdinfo")
    banks = re.findall(r"-> start\s*= (0x\w+)\s+-> size\s*= (0x\w+)", info)
    require(re.search(r"fdt_blob\s*=\s*0*8300000\b", info), "unexpected firmware FDT")
    run("fdt addr 8300000")
    for start, end in (
        (KERNEL, FDT + 0x80000),
        (RAMDISK, RAMDISK_END),
        (FB, FB + SIZE),
    ):
        require(
            any(
                int(a, 16) <= start and end <= int(a, 16) + int(b, 16) for a, b in banks
            ),
            "unexpected DRAM layout",
        )
    require("Rockchip RK3588 SE3588 Board" in run("fdt print / model"), "wrong board")
    # Only replace the vendor's unscaled, upright RGB565 logo on VP3/Esmart3.
    timing = run("md.l fdd90f48 4")
    require("053d0001 003d04ed 07bd0001 001a079a" in timing, "unexpected DSI timing")
    window = run("md.l fdd91e00 10")
    for line in (
        "fdd91e00: 00000004 0000d0c0 00000002 00000000",
        "fdd91e10: 00000005 edf04000 00000000 00000147",
        "fdd91e20: 010d028d 010d028d 03390111 00000000",
        "fdd91e30: 00000044 00000000 10001000 00000000",
    ):
        require(line in window, "unexpected Esmart3 window")


def enable_hdmi(run, path):
    code = path.read_bytes()
    require(0 < len(code) <= 0x10000, "bad HDMI helper size")
    info = run("bdinfo")
    require(
        re.search(r"relocaddr\s*= 0xEDC11000\b", info)
        and re.search(r"reloc off\s*= 0xEDA11000\b", info),
        "unexpected relocation",
    )
    banks = re.findall(r"-> start\s*= (0x\w+)\s+-> size\s*= (0x\w+)", info)
    require(
        any(
            int(a, 16) <= 0xC000000 and 0xC010000 <= int(a, 16) + int(b, 16)
            for a, b in banks
        ),
        "HDMI helper outside DRAM",
    )
    require("Nov 26 2026 - 08:53:08" in run("version"), "unexpected firmware")
    require("==> 50543393" in run("crc32 edc13000 bfbc8"), "firmware mismatch")
    for off in range(0, len(code), 8):
        word = int.from_bytes(code[off : off + 8], "little")
        run(f"mw.q {0xC000000 + off:x} {word:x}")
    require(
        f"==> {zlib.crc32(code):08x}" in run(f"crc32 c000000 {len(code):x}"),
        "HDMI helper checksum mismatch",
    )
    run("mw.l 30000000 00233967 1fa400")
    result = run("go c000000")
    require(
        "HDMI 1920x1080 enabled=1" in result
        and "rc = 0x0" in result
        and "hdptx phy lane locked!" in result,
        "HDMI setup failed",
    )
    # RK3588 SYS_GRF_SOC_STATUS1 bit 16 is the live HDMI0 HPD level.
    # PHY lock alone also succeeds on a disconnected output.
    status = run("md.l fd58c384 1")
    level = re.search(r"(?im)^\s*fd58c384:\s+([0-9a-f]{8})\b", status)
    require(level is not None, "cannot read HDMI0 connector state")
    print(
        "HDMI0 HPD:", "connected" if int(level[1], 16) & (1 << 16) else "disconnected"
    )
    state = run("md.l fdd91810 8")
    require(
        "00000001 30000000 00000000 00000780" in state
        and "0437077f 0437077f 00000000" in state
        and "0898002c 00c00840 04650005 00290461" in run("md.l fdd90c48 4")
        and "00008000" in run("md.l fdd90000 1"),
        "unexpected HDMI scanout",
    )


def enable_linkr(run):
    """Bring up the SE3588 host PHY and the board's always-on USB rails."""
    require("0xfc880000" in run("fdt print /usb@fc880000 reg"), "wrong USB port")
    resets = run("fdt print /syscon@fd5dc000/usb2-phy@c000 resets")
    require("0x000c004a" in resets, "unexpected USB reset line")
    pins = 0
    for name, bit in (("1", 17), ("23", 28), ("45", 22), ("67", 10), ("8", 26)):
        desc = run(f"fdt print /vcc5v0-host-{name}")
        require(
            "regulator-always-on" in desc
            and "enable-active-high" in desc
            and f"0x00000107 0x{bit:08x} 0x00000000" in desc,
            "unexpected USB power switch",
        )
        pins |= 1 << bit
    require(
        "0x00000107" in run("fdt print /pinctrl/gpio@fec40000 phandle"),
        "wrong GPIO bank",
    )
    # RK3588 hiword write masks. Exit SIDDQ, pulse the PHY reset, then
    # configure HS voltage, pre-emphasis and controller-driven suspend.
    for addr, value in (
        (0xFD5DC008, 0x20000000),
        (0xFD7F0A10, 0x04000400),
        (0xFD7F0A10, 0x04000000),
        (0xFD5DC004, 0x0F000900),
        (0xFD5DC008, 0x00180010),
        (0xFD5DC008, 0x00040000),
    ):
        run(f"mw.l {addr:x} {value:x}")
    # Set the output latches before switching GPIO3 pins to output mode.
    for base in (0xFEC40000, 0xFEC40008):
        for half in range(2):
            mask = (pins >> (half * 16)) & 0xFFFF
            run(f"mw.l {base + half * 4:x} {mask * 0x10001:x}")
    time.sleep(2)


def firmware_slot(ramdisk):
    """Check both newc archives before touching the board's firmware slot."""
    with ramdisk.open("rb") as stream:
        data = stream.read(FW_SIZE + 4096)
    name = b"lib/firmware/mali_csffw.bin\0"
    pos = data.find(name, 110, 4096)
    header = data[pos - 110 : pos]
    offset = (pos + len(name) + 3) & ~3
    require(
        pos >= 110
        and header.startswith(b"070701")
        and int(header[54:62], 16) == FW_SIZE
        and int(header[94:102], 16) == len(name)
        and data[offset : offset + FW_SIZE] == bytes(FW_SIZE),
        "missing or populated CSF firmware slot",
    )
    # The reserved file is the last entry in the first, 512-byte padded
    # archive. A FIT checksum alone also accepts a prematurely packaged gzip.
    trailer = offset + FW_SIZE + 110
    require(data[trailer : trailer + 11] == b"TRAILER!!!\0", "bad firmware archive")
    start = (trailer + 11 + 511) & ~511
    with ramdisk.open("rb") as stream:
        stream.seek(start)
        try:
            with gzip.GzipFile(fileobj=stream) as archive:
                require(archive.read(6) == b"070701", "missing desktop archive")
                while archive.read(1024 * 1024):
                    pass
        except (EOFError, gzip.BadGzipFile, zlib.error) as exc:
            raise RuntimeError("incomplete or corrupt desktop archive") from exc
    return offset


def prepare(
    run, package, hdmi=None, linkr=False, ubuntu_ramdisk=None, *, native_hdmi=False
):
    require(not (hdmi and native_hdmi), "conflicting HDMI owners")
    check_board(run)
    length, crc, offsets = package
    require(
        f"==> {crc:08x}" in run(f"crc32 {FIT:x} {length:x}"), "FIT checksum mismatch"
    )
    width, height = (1920, 1080) if hdmi or native_hdmi else (WIDTH, HEIGHT)
    pitch = width * 4
    size_bytes = pitch * height
    if ubuntu_ramdisk is not None:
        slot = firmware_slot(ubuntu_ramdisk)
        require(slot + FW_SIZE <= offsets["ram.cpio"][1], "CSF slot outside initramfs")
    if linkr:
        enable_linkr(run)
    if hdmi:
        enable_hdmi(run, hdmi)
    elif native_hdmi:
        # Require a cold HDMI0 route. Initialize only RAM, without running
        # the firmware helper or programming VOP/HDPTX/DW-HDMI registers.
        for addr, mask in ((0xFDD90028, 0xC), (0xFDD91810, 1)):
            state = run(f"md.l {addr:x} 1")
            word = re.search(rf"(?im)^\s*{addr:x}:\s+([0-9a-f]{{8}})\b", state)
            require(word and not (int(word[1], 16) & mask), "HDMI0 already active")
        run(f"mw.l {FB:x} 0 {size_bytes // 4:x}")
    for name, dest in (("starry.bin", KERNEL), ("ram.cpio", RAMDISK)):
        addr, size = offsets[name]
        run(f"cp.b {addr:x} {dest:x} {size:x}")
        comparison = run(f"cmp.b {addr:x} {dest:x} {size:x}")
        require(f"Total of {size} byte" in comparison, "copy verification failed")
    if ubuntu_ramdisk is not None:
        run("mmc dev 0")
        run("mmc rescan")
        dest = RAMDISK + slot
        reply = run(
            f"ext4load mmc 0:6 {dest:x} /usr/lib/firmware/mali_csffw.bin {FW_SIZE:x}"
        )
        require(
            f"{FW_SIZE} bytes read" in reply
            and "==> 2ce038dd" in run(f"crc32 {dest:x} {FW_SIZE:x}"),
            "board firmware does not match the SE3588 SDK",
        )
    run(f"fdt move {offsets['se.dtb'][0]:x} {FDT:x} 80000")
    run("setenv bootargs earlycon=uart8250,mmio32,0xfeb50000 rdinit=/init")
    if ubuntu_ramdisk is not None:
        # Supply fresh boot entropy over the exclusive console, never in the FIT.
        run(f"fdt set /chosen rng-seed [{secrets.token_bytes(32).hex(' ')}]")
    for key in ("address", "size"):
        run(f'fdt set /chosen "#{key}-cells" <2>')
    node = f"framebuffer@{FB:x}"
    run(f"fdt mknode /chosen {node}")
    for key, value in (
        ("compatible", "simple-framebuffer"),
        ("reg", f"<0 0x{FB:x} 0 0x{size_bytes:x}>"),
        ("width", f"<{width}>"),
        ("height", f"<{height}>"),
        ("stride", f"<{pitch}>"),
        ("format", "x8r8g8b8"),
    ):
        run(f"fdt set /chosen/{node} {key} {value}")
    if hdmi:
        run(f"fdt set /chosen/{node} starry,hdmi0-active <1>")
    elif native_hdmi:
        run(f"fdt set /chosen/{node} starry,hdmi0-native <1>")
    desc = run(f"fdt print /chosen/{node}")
    require(
        "x8r8g8b8" in desc
        and "simple-framebuffer" in desc
        and (not native_hdmi or "starry,hdmi0-native" in desc)
        and all(f"0x{v:08x}" in desc for v in (FB, size_bytes, width, height, pitch)),
        "bad handoff",
    )
    if not (hdmi or native_hdmi):
        enable_dsi(run)
    return f"booti {KERNEL:x} {RAMDISK:x}:{offsets['ram.cpio'][1]:x} {FDT:x}"


def enable_dsi(run):
    # Stride is in 32-bit words. Commit only VP3 using its write mask.
    run(f"mw.l {FB:x} 00233967 {SIZE // 4:x}")
    extent = (HEIGHT - 1) << 16 | (WIDTH - 1)
    for reg, value in (
        (0x1E10, 1),
        (0x1E14, FB),
        (0x1E1C, PITCH // 4),
        (0x1E20, extent),
        (0x1E24, extent),
        (0x1E28, 0),
        (0, 0x88008),
    ):
        run(f"mw.l {0xFDD90000 + reg:x} {value:x}")
    state = run("md.l fdd91e10 8")
    require(
        "00000001 30000000 00000000 000004b0" in state
        and "077f04af 077f04af 00000000" in state
        and "00008000" in run("md.l fdd90000 1"),
        "scanout not latched",
    )


def startup_markers(ubuntu, linkr, native_hdmi, glamor=False, check_drag=False):
    """Match the selected boot path and board-side desktop activity."""
    pending = (
        {
            f'libinput: configuring device "Linkr {name}"'
            for name in ("Keyboard", "Absolute Mouse", "Relative Mouse")
        }
        if linkr
        else {"SE3588 FB READBACK OK"}
    )
    if ubuntu:
        pending = {
            "Mali-G610 id=",
            "SE3588 Mali-G610 soft reset IRQ OK",
            "SE3588 CSF ping and stream OK",
            "verified_words: 0x40,",
            "shader_pixels: 0x100,",
            "shader_batches: 0x18,",
            "SE3588 Mali-G610 XRGB full and partial OK 1920x1080",
            "SE3588 Mali-G610 VOP2 primary active 1920x1080 buffers=2",
            "SE3588 Mali display frames=8 ",
            "SE3588 HDMI0 HPD=true VOP2 VP0 scanout=true",
            "Output HDMI-1 connected",
            "Output HDMI-1 using initial mode 1920x1080",
            'PRETTY_NAME="Ubuntu 22.04',
            "dimensions:    1920x1080 pixels",
            "_NET_SUPPORTING_WM_CHECK(WINDOW): window id #",
            '("xfce4-panel" "Xfce4-panel")  1920x',
            '("xfdesktop" "Xfdesktop")  1920x1080',
            '("xfce4-terminal" "Xfce4-terminal")',
            '("Thunar" "Thunar")',
            'string "org.xfce.SessionManager"',
            'string "org.xfce.SettingsDaemon"',
            "applicationsmenu",
            "Xfce icons loaded",
            "Xfce compositor active",
            "System bus ready",
            "Greeter: signed in uid=1000 gid=1000",
            'string "org.freedesktop.Notifications"',
            'string "org.freedesktop.thumbnails.Thumbnailer1"',
            'string "org.xfce.Panel"',
            'Adding extended input device "Linkr Keyboard"',
            'Adding extended input device "Linkr Absolute Mouse"',
            'Adding extended input device "Linkr Relative Mouse"',
        }
    if glamor:
        pending.update(
            {
                "SE3588 Mali-G610 application queues OK",
                "Mali-G610 GLES context switch OK",
                "glamor X acceleration enabled on Mali-G610 (Panfrost)",
                "SE3588 Mali GBM direct read 1920x1080",
            }
        )
    if native_hdmi:
        pending.add("SE3588 native HDMI0 EDID 1080p60 frames=2")
        pending.add("HDMI0 receiver status")
        if ubuntu:
            pending.add("SE3588 VOP2 cursor ready 64x64 ARGB8888")
            pending.add("SE3588 VOP2 cursor visible")
    if check_drag:
        pending.add("DRAG passed")
        if native_hdmi:
            pending.add("SE3588 VOP2 cursor moves=64 ")
    return pending


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port")
    parser.add_argument("fit", type=Path)
    parser.add_argument(
        "--boot", action="store_true", help="apply display handoff and boot"
    )
    owners = parser.add_mutually_exclusive_group()
    owners.add_argument(
        "--native-hdmi", action="store_true", help="initialize HDMI0 in StarryOS"
    )
    owners.add_argument(
        "--hdmi", type=Path, help="use trusted vendor HDMI helper binary"
    )
    parser.add_argument(
        "--linkr", action="store_true", help="enable the Linkr USB port"
    )
    parser.add_argument(
        "--ubuntu", action="store_true", help="enable Linkr and check Ubuntu X11/Xfce"
    )
    parser.add_argument(
        "--glamor",
        action="store_true",
        help="also require Mali GLES and Xorg acceleration",
    )
    parser.add_argument(
        "--check-drag", action="store_true", help="require the opt-in Xfce drag test"
    )
    args = parser.parse_args()
    if (args.glamor or args.check_drag) and not args.ubuntu:
        parser.error("--glamor and --check-drag require --ubuntu")
    native_hdmi = args.native_hdmi or (args.ubuntu and not args.hdmi)
    package = payloads(args.fit)
    with serial.Serial(args.port, 1500000, timeout=0.1, exclusive=True) as uart:

        def send(command):
            for byte in (command + "\r").encode():
                uart.write(bytes([byte]))
                time.sleep(0.002)

        def run(command):
            send(command)
            reply = uart.read_until(b"\n=> ", size=8192)
            deadline = time.monotonic() + 8
            while (
                not reply.endswith(b"\n=> ")
                and time.monotonic() < deadline
                and len(reply) < 8192
            ):
                reply += uart.read_until(b"\n=> ", size=8192 - len(reply))
            text = reply.decode(errors="replace").replace("\r", "")
            if "rng-seed" not in command:
                print(text, flush=True)
            else:
                command = "set boot entropy"
            require(
                text.endswith("\n=> ")
                and not re.search(
                    r"error|failed|unknown command|^usage:|not found|not the same|FDT_ERR|bad magic",
                    text,
                    re.I | re.M,
                ),
                f"U-Boot command failed: {command}",
            )
            return text

        run("version")
        if not args.boot:
            check_board(run)
            return
        ramdisk = args.fit.parent / "ram.cpio" if args.ubuntu else None
        send(
            prepare(
                run,
                package,
                args.hdmi,
                args.linkr or args.ubuntu,
                ramdisk,
                native_hdmi=native_hdmi,
            )
        )
        deadline = time.monotonic() + (260 if args.ubuntu else 85)
        pending = startup_markers(
            args.ubuntu, args.linkr, native_hdmi, args.glamor, args.check_drag
        )
        while time.monotonic() < deadline:
            line = uart.readline().decode(errors="replace")
            print(line, end="", flush=True)
            if native_hdmi and line.strip().startswith(
                ("receiver: Unlocked(", "receiver: ReadFailed,")
            ):
                raise SystemExit(f"HDMI0 receiver lock not confirmed: {line.strip()}")
            pending = {marker for marker in pending if not observed(marker, line)}
            if not pending:
                if native_hdmi:
                    print(
                        "Board checks passed. Confirm the actual image on the HDMI receiver."
                    )
                return
            if any(
                word in line
                for word in (
                    "SE3588 FB FAILED",
                    "SE3588 native HDMI0 failed",
                    "SE3588 CSF failed",
                    "SE3588 Mali frame failed",
                    "SE3588 Mali scanout failed",
                    "SE3588 VOP2 cursor failed",
                    "Mali GLES check failed",
                    "Xorg Mali acceleration failed",
                    "Fatal server error:",
                    "Panthor device error",
                    "Xfce desktop check failed",
                    "Xfce startup incomplete",
                    "Xfce session failed",
                    "DRAG failed",
                    "Please RESET",
                    "panicked",
                    "SE3588 login:",
                )
            ):
                break
        raise SystemExit(f"Missing startup markers: {sorted(pending)}")


if __name__ == "__main__":
    main()
