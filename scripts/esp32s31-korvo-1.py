"""Build, install or boot the ArceOS kernel on an ESP32-S31-Korvo-1."""

import argparse
import hashlib
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import esptool
import serial


WORKSPACE = Path(__file__).resolve().parents[1]
TABLE_OFFSET = 0x8000
KERNEL_OFFSET = 0xE40000
FLASH_END = 0x1000000
SECTOR = 4096
ENTRY = struct.Struct("<HBBII16sI")
BOOT_MARKERS = (
    b"Primary CPU 0 init OK.",
    b"Hello, world!",
    b"LCD scanout: 3 DMA frames with VSYNC",
)


def app_descriptor(elf, name, version):
    """ESP-IDF esp_app_desc_t for the selected application and its debugging ELF."""
    data = bytearray(256)
    struct.pack_into("<I", data, 0, 0xABCD5432)
    for offset, value in ((16, version), (48, name)):
        encoded = value.encode("utf-8")
        if len(encoded) >= 32 or b"\0" in encoded:
            raise ValueError(f"Cannot encode {value!r} in a 32-byte ESP-IDF string")
        struct.pack_into("32s", data, offset, encoded)
    data[144:176] = hashlib.sha256(elf.read_bytes()).digest()
    struct.pack_into("<HB", data, 178, 0xffff, 16)  # Max eFuse revision, log2(64 KiB).
    return data


def package_image(elf, name, version):
    output = elf.with_suffix(".esp.bin")
    with tempfile.TemporaryDirectory(dir=elf.parent) as temp:
        directory = Path(temp)
        image_elf = directory / "app.elf"
        shutil.copyfile(elf, image_elf)
        descriptor = app_descriptor(image_elf, name, version)
        desc = directory / "app.desc"
        desc.write_bytes(descriptor)
        subprocess.run(["rust-objcopy", "--update-section", f".app_descriptor={desc}",
                        str(image_elf)], check=True)
        image = esptool.elf2image(str(image_elf), "esp32s31", flash_size="16MB")
        if image[32:32 + len(descriptor)] != descriptor:
            raise ValueError("ESP-IDF application descriptor is missing from the first segment")
        if len(image) > FLASH_END - KERNEL_OFFSET:
            raise ValueError("Kernel exceeds the application partition")
        packed = directory / "app.bin"
        packed.write_bytes(image)
        packed.replace(output)
    return output


def build():
    config = WORKSPACE / "apps/arceos/build-esp32s31-korvo-1.toml"
    cargo = ["cargo", "xtask", "arceos", "build", "--config", config]
    result = subprocess.run(cargo, cwd=WORKSPACE, check=True,
                            stdout=subprocess.PIPE, text=True)
    print(result.stdout, end="")
    package_name = None
    for line in result.stdout.splitlines():
        if line.startswith("[axbuild] cargo build package="):
            package_name = line.split("=", 1)[1].split()[0]
        if line.startswith("[axbuild] cargo build elf=") and package_name:
            elf = Path(line.split("=", 1)[1])
            metadata = subprocess.check_output(
                ["cargo", "metadata", "--format-version", "1", "--no-deps"],
                cwd=WORKSPACE, text=True)
            for package in json.loads(metadata)["packages"]:
                if package["name"] == package_name:
                    return package_image(elf, package_name, package["version"])
            raise ValueError(f"Built package {package_name!r} is missing from Cargo metadata")
    raise ValueError("axbuild did not report a kernel package and ELF")


def checked_entries(table):
    """Return the entries of an intact MD5-protected table, including foreign layouts."""
    if len(table) != SECTOR:
        return None
    for offset in range(0, SECTOR, ENTRY.size):
        raw = table[offset:offset + ENTRY.size]
        if raw[:2] == b"\xeb\xeb":
            entries = table[:offset]
            if entries and hashlib.md5(entries).digest() == raw[16:]:
                return entries
            return None
        if raw[:2] != b"\xaa\x50":
            return None
    return None


def kernel_table(original):
    """Extend the checked factory layout without moving any existing payload."""
    raw_entries = checked_entries(original)
    if raw_entries is None:
        raise ValueError("Invalid original partition table or checksum")
    entries = bytearray(raw_entries)
    factories = []
    for offset in range(0, len(entries), ENTRY.size):
        _, kind, subtype, start, size, _, _ = ENTRY.unpack_from(entries, offset)
        if start + size > KERNEL_OFFSET:
            raise ValueError("Flash tail overlaps an existing partition")
        if kind == 0:
            if (subtype, start, size) != (0, 0x10000, 0x800000):
                raise ValueError("Unexpected application partition layout")
            factories.append(offset)
        if kind == 1 and subtype == 0:
            raise ValueError("Factory layout already has OTA selection metadata")
    if len(factories) != 1 or len(entries) + 2 * ENTRY.size > SECTOR:
        raise ValueError("No unique factory entry or no space for the new entry")
    entries[factories[0] + 3] = 0x10  # Preserve the original application as ota_0.
    entries.extend(ENTRY.pack(0x50AA, 0, 0, KERNEL_OFFSET, FLASH_END - KERNEL_OFFSET,
                              b"arceos", 0))
    digest = hashlib.md5(entries).digest()
    entries.extend(b"\xeb\xeb" + b"\xff" * 14 + digest)
    return bytes(entries).ljust(SECTOR, b"\xff")


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_record(path, data):
    """Publish a complete recovery record before the next flash operation."""
    temp = path.with_name(path.name + ".tmp")
    with temp.open("wb") as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())
    temp.replace(path)
    sync_directory(path.parent)


def save_original(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists():
        if path.read_bytes() != data:
            raise ValueError(f"Board data differs from its saved backup at {path}")
    else:
        write_record(path, data)


def interrupted_table(live, original, managed, intent):
    if len(live) != SECTOR or not intent.is_file() or intent.read_bytes() != managed:
        return False
    # Only an erased sector or a written prefix of our own transaction is known.
    prefix = live.rstrip(b"\xff")
    if not (managed.startswith(prefix) or original.startswith(prefix)):
        return False
    if not prefix:
        return True
    # An erased end entry after one or more entries also terminates a valid
    # checksum-free table. Even an exact prefix is ambiguous in that case.
    for offset in range(0, SECTOR, ENTRY.size):
        magic = live[offset:offset + 2]
        if magic != b"\xaa\x50":
            return magic != b"\xff\xff" and checked_entries(live) is None
    return False


def write_table(stub, target, managed, intent):
    # Either direction uses the same pair of known tables. An interrupted
    # restore can therefore retry even if it interrupted a prior install.
    write_record(intent, managed)
    esptool.write_flash(stub, [(TABLE_OFFSET, target)])
    if esptool.read_flash(stub, TABLE_OFFSET, SECTOR) != target:
        raise ValueError("Partition table failed readback")
    intent.unlink()
    sync_directory(intent.parent)


def read_slot_image(path):
    blob = path.read_bytes()
    if not 0 < len(blob) <= FLASH_END - KERNEL_OFFSET:
        raise ValueError("Invalid application image size")
    return blob.ljust((len(blob) + SECTOR - 1) // SECTOR * SECTOR, b"\xff")


def check_slot(tail, confirmed, pending):
    """Only sectors covered by an in-flight write may contain mixed data."""
    if len(confirmed) > len(tail):
        raise ValueError("Invalid saved slot length")
    old = confirmed.ljust(len(tail), b"\xff")
    if tail == old or tail == b"\xff" * len(tail):
        return
    if pending is not None:
        if (tail[len(pending):] == old[len(pending):] and
                all(byte in (a, b, 0xff) for byte, a, b in zip(tail, old, pending))):
            return
    raise ValueError("Target region differs from the saved ArceOS image")


def finish_slot_write(stub, sectors, tail, record, intent):
    if tail[:len(sectors)] != sectors:
        # esptool verifies the programmed image before returning.
        esptool.write_flash(stub, [(KERNEL_OFFSET, sectors)])
    result = sectors + tail[len(sectors):]
    write_record(record, result.rstrip(b"\xff"))
    intent.unlink()
    sync_directory(intent.parent)
    return result


def program(chip, action, image):
    if chip.secure_download_mode or chip.get_secure_boot_enabled() or chip.get_flash_encryption_enabled():
        raise ValueError("This image requires an unencrypted development board with unsigned boot")
    state_root = Path(os.environ.get("XDG_STATE_HOME", Path.home() / ".local/state"))
    state = state_root / "tgoskits/esp32s31" / bytes(chip.read_mac()).hex()
    backup = state / "factory-partitions.bin"
    previous_image = state / "arceos-slot.bin"
    table_intent = state / "partition-table.pending"
    stub = esptool.run_stub(chip)
    stub.change_baud(921600)
    esptool.attach_flash(stub)
    if esptool.detect_flash_size(stub) != "16MB":
        raise ValueError("The board recipe requires 16 MiB of flash")
    live = esptool.read_flash(stub, TABLE_OFFSET, SECTOR)
    if action == "restore" and not backup.is_file():
        raise ValueError("Cannot restore without the board's original partition table")
    original = backup.read_bytes() if backup.exists() else live
    managed = kernel_table(original)
    if action == "restore":
        if live == original:
            if table_intent.exists():
                table_intent.unlink()
                sync_directory(state)
            return
        if live != managed and not interrupted_table(live, original, managed, table_intent):
            raise ValueError("Refusing to replace an unrecognized partition table")
        write_table(stub, original, managed, table_intent)
        return

    if live not in (original, managed):
        if not interrupted_table(live, original, managed, table_intent):
            raise ValueError("Partition table differs from the factory and managed layouts")
        write_table(stub, original, managed, table_intent)
        live = original
    tail = esptool.read_flash(stub, KERNEL_OFFSET, FLASH_END - KERNEL_OFFSET)
    if len(tail) != FLASH_END - KERNEL_OFFSET:
        raise ValueError("Incomplete application slot readback")
    slot_intent = state / "arceos-slot.pending"
    pending = read_slot_image(slot_intent) if slot_intent.is_file() else None
    if live == original:
        if not backup.is_file() and tail.rstrip(b"\xff"):
            raise ValueError("Target region contains data of unknown origin")
        confirmed = previous_image.read_bytes() if previous_image.is_file() else b""
        check_slot(tail, confirmed, pending)
        save_original(backup, original)
        if pending is None and confirmed and not tail.rstrip(b"\xff"):
            # The slot was independently erased after a factory restore.
            write_record(previous_image, b"")

    blob = read_slot_image(image)
    if pending is not None:
        tail = finish_slot_write(stub, pending, tail, previous_image, slot_intent)
    if blob != pending:
        write_record(slot_intent, blob)
        finish_slot_write(stub, blob, tail, previous_image, slot_intent)
    if live != managed:
        write_table(stub, managed, managed, table_intent)
    elif table_intent.exists():
        table_intent.unlink()
        sync_directory(state)
    print(f"Factory partition table backup: {backup}")


def boot_log(port):
    sys.stdout.flush()
    deadline = time.monotonic() + 8
    log = bytearray()
    while time.monotonic() < deadline:
        data = port.read(2048)
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()
        log.extend(data)
        if b"ARCEOS_PANIC" in log:
            break
        if all(marker in log for marker in BOOT_MARKERS):
            return
    raise SystemExit("Boot did not reach the kernel, Hello World and LCD checks")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["build", "install", "boot", "restore"])
    parser.add_argument("--port", default="/dev/ttyUSB0")
    args = parser.parse_args()
    image = build() if args.action in ("build", "install") else None
    if args.action == "build":
        print(image)
        return
    with serial.Serial(args.port, 115200, timeout=0.2, exclusive=True) as port:
        with esptool.detect_chip(port) as chip:
            try:
                if chip.CHIP_NAME != "ESP32-S31":
                    raise ValueError(f"Expected ESP32-S31, found {chip.CHIP_NAME}")
                if args.action in ("install", "restore"):
                    program(chip, args.action, image)
            finally:
                port.baudrate = 115200
                port.timeout = 0.2
                chip.hard_reset()
            if args.action != "restore":
                boot_log(port)


if __name__ == "__main__":
    main()
