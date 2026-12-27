"""Assemble a StarryOS UEFI Live ISO."""
import filecmp
import os
from pathlib import Path
import struct
import subprocess
import sys

MIB = 1024**2
CMDLINES = {
    "busybox": "console=ttyS0 rdinit=/init",
    "ubuntu-live": (
        "rw console=ttyS0 systemd.log_target=journal-or-kmsg systemd.log_level=info "
        "systemd.show_status=1 systemd.journald.forward_to_console=1 "
        "systemd.wants=console-getty.service rdinit=/sbin/init "
        "systemd.mask=snapd.service systemd.mask=snapd.socket systemd.mask=snapd.seeded.service"
    ),
}


def read_exact(stream, size):
    data = stream.read(size)
    if len(data) != size:
        raise ValueError("truncated newc entry")
    return data


def pack(profile, arch, work, filename, machine):
    # The image may contain account data from the demo disk.
    os.umask(0o077)
    os.chdir(work)
    Path("kernel.efi").rename(filename)
    with open(filename, "rb") as efi:
        header = read_exact(efi, 64)
        efi.seek(struct.unpack_from("<I", header, 60)[0])
        pe = read_exact(efi, 94)
        if (header[:2] != b"MZ" or pe[:6] != b"PE\0\0" + struct.pack("<H", machine)
                or pe[24:26] != b"\x0b\x02" or pe[92:94] != b"\x0a\0"):
            raise ValueError(f"expected {arch} EFI application")
    Path("cmdline.txt").write_text(CMDLINES[profile] + "\n", encoding="ascii")
    files = [filename, "cmdline.txt", "initramfs.cpio"]
    if Path("kernel.elf").is_file():
        files.append("kernel.elf")
    size = sum(Path(name).stat().st_size for name in files)
    esp = Path("iso/boot/efi.img")
    esp.parent.mkdir(parents=True)
    with esp.open("xb") as image:
        image.truncate(max(64, size // MIB + 40) * MIB)
    run = subprocess.check_call
    run(["mkfs.fat", "-F", "32", "-n", "STARRYEFI", esp])
    run(["mmd", "-i", esp, "::/EFI", "::/EFI/BOOT"])
    run(["mcopy", "-i", esp, *files, "::/EFI/BOOT/"])
    run(["xorriso", "-as", "mkisofs", "-iso-level", "3", "-V", "STARRY_LIVE",
         "-R", "-J", "-efi-boot-part", "--efi-boot-image", "-e", "boot/efi.img",
         "-no-emul-boot", "-o", "disc.iso", "iso"])
    run(["xorriso", "-osirrox", "on", "-indev", "disc.iso", "-extract",
         "/boot/efi.img", "readback.img"])
    for name in files:
        run(["mcopy", "-i", "readback.img", "::/EFI/BOOT/" + name, "readback"])
        if not filecmp.cmp(name, "readback", shallow=False):
            raise ValueError(f"ISO readback mismatch: {name}")
        Path("readback").unlink()


if __name__ == "__main__":
    profile, arch, path, filename, machine = sys.argv[1:]
    pack(profile, arch, Path(path), filename, int(machine))
