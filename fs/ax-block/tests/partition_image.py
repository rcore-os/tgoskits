"""Deterministic partition images and independent test-side verification."""

import binascii
import pathlib
import struct
import sys
import uuid


SECTOR_SIZE = 512
GPT_ENTRY_COUNT = 128
GPT_CORE_ENTRY_SIZE = 128
GPT_HEADER_SIZE = 92
GPT_SIGNATURE = b"EFI PART"
LINUX_PARTITION_TYPE = uuid.UUID("0fc63daf-8483-4772-8e79-3d69d8477de4").bytes_le
DISK_GUID = uuid.UUID("10203040-5060-7080-90a0-b0c0d0e0f000").bytes_le
EXTENDED_MBR_TYPES = {0x05, 0x0F, 0x85}


def crc32(data):
    return binascii.crc32(data) & 0xFFFFFFFF


def read_at(image, lba, length):
    image.seek(lba * SECTOR_SIZE)
    result = image.read(length)
    if len(result) != length:
        raise ValueError(f"short read at LBA {lba}: expected {length}, got {len(result)}")
    return result


def write_at(image, lba, data):
    image.seek(lba * SECTOR_SIZE)
    image.write(data)


def write_header(image, current, alternate, first, last, entries_lba, count, entry_size, entries):
    header = bytearray(SECTOR_SIZE)
    header[:8] = GPT_SIGNATURE
    struct.pack_into("<IIII", header, 8, 0x00010000, GPT_HEADER_SIZE, 0, 0)
    struct.pack_into("<QQQQ", header, 24, current, alternate, first, last)
    header[56:72] = DISK_GUID
    struct.pack_into(
        "<QIII", header, 72, entries_lba, count, entry_size, crc32(entries)
    )
    struct.pack_into("<I", header, 16, crc32(header[:GPT_HEADER_SIZE]))
    write_at(image, current, header)
    return header


def make_mbr(sectors, protective):
    mbr = bytearray(SECTOR_SIZE)
    if protective:
        entry = 446
        mbr[entry + 4] = 0xEE
        struct.pack_into("<II", mbr, entry + 8, 1, min(sectors - 1, 0xFFFFFFFF))
    mbr[510:512] = b"\x55\xaa"
    return mbr


def create_gpt(path, sectors, entry_size, fields):
    if entry_size not in (128, 256) or len(fields) % 3:
        raise ValueError("GPT entry size must be 128 or 256 and partitions are start/count/name triples")
    if sectors < 128:
        raise ValueError("GPT image is too small")

    entry_blocks = (GPT_ENTRY_COUNT * entry_size + SECTOR_SIZE - 1) // SECTOR_SIZE
    first_usable = 2 + entry_blocks
    backup_entries = sectors - 1 - entry_blocks
    last_usable = backup_entries - 1
    if first_usable > last_usable:
        raise ValueError("GPT metadata leaves no usable partition area")

    entries = bytearray(GPT_ENTRY_COUNT * entry_size)
    for index in range(0, len(fields), 3):
        partition_index = index // 3
        start, count = int(fields[index]), int(fields[index + 1])
        name = fields[index + 2]
        if partition_index >= GPT_ENTRY_COUNT or count <= 0:
            raise ValueError("invalid GPT partition")
        end = start + count - 1
        if start < first_usable or end > last_usable:
            raise ValueError("GPT partition lies outside usable LBAs")
        encoded_name = name.encode("utf-16le")
        if len(encoded_name) > 72:
            raise ValueError("GPT partition label exceeds 36 UTF-16 code units")

        offset = partition_index * entry_size
        entry = memoryview(entries)[offset : offset + entry_size]
        entry[:16] = LINUX_PARTITION_TYPE
        entry[16:32] = uuid.UUID(int=0x102030405060708090A0B0C0D0E0F001 + partition_index).bytes_le
        struct.pack_into("<QQ", entry, 32, start, end)
        entry[56:128] = encoded_name.ljust(72, b"\0")
        if entry_size > GPT_CORE_ENTRY_SIZE and partition_index == 0:
            struct.pack_into("<Q", entry, 48, 4)
            entry[128:] = bytes(range(entry_size - GPT_CORE_ENTRY_SIZE))

    path = pathlib.Path(path)
    with path.open("wb") as image:
        image.truncate(sectors * SECTOR_SIZE)
        write_at(image, 0, make_mbr(sectors, protective=True))
        write_at(image, 2, entries)
        write_header(
            image, 1, sectors - 1, first_usable, last_usable, 2,
            GPT_ENTRY_COUNT, entry_size, entries
        )
        write_at(image, backup_entries, entries)
        write_header(
            image, sectors - 1, 1, first_usable, last_usable, backup_entries,
            GPT_ENTRY_COUNT, entry_size, entries
        )


def create_mbr(path, sectors, fields):
    if len(fields) % 2:
        raise ValueError("DOS partitions are start/count pairs")
    mbr = make_mbr(sectors, protective=False)
    for index in range(0, len(fields), 2):
        start, count = int(fields[index]), int(fields[index + 1])
        slot = index // 2
        if slot >= 4 or start <= 0 or count <= 0 or start + count > sectors:
            raise ValueError("invalid DOS partition")
        entry = 446 + slot * 16
        mbr[entry + 4] = 0x83
        struct.pack_into("<II", mbr, entry + 8, start, count)
    with pathlib.Path(path).open("wb") as image:
        image.truncate(sectors * SECTOR_SIZE)
        write_at(image, 0, mbr)


def read_gpt_copy(image, position, sectors):
    header = bytearray(read_at(image, position, SECTOR_SIZE))
    if header[:8] != GPT_SIGNATURE:
        raise ValueError(f"missing GPT signature at LBA {position}")
    revision, header_size, expected_crc, reserved = struct.unpack_from("<IIII", header, 8)
    if revision != 0x00010000 or not GPT_HEADER_SIZE <= header_size <= SECTOR_SIZE or reserved:
        raise ValueError(f"invalid GPT header at LBA {position}")
    header[16:20] = b"\0" * 4
    if crc32(header[:header_size]) != expected_crc:
        raise ValueError(f"invalid GPT header CRC at LBA {position}")
    struct.pack_into("<I", header, 16, expected_crc)

    current, alternate, first, last = struct.unpack_from("<QQQQ", header, 24)
    entries_lba = struct.unpack_from("<Q", header, 72)[0]
    count, entry_size, expected_entries_crc = struct.unpack_from("<III", header, 80)
    entry_factor = entry_size // GPT_CORE_ENTRY_SIZE
    if (
        current != position or alternate >= sectors or alternate == current
        or first < 3 or first > last or last >= sectors or count == 0
        or entry_size < GPT_CORE_ENTRY_SIZE or entry_size % GPT_CORE_ENTRY_SIZE
        or entry_factor & (entry_factor - 1)
    ):
        raise ValueError(f"invalid GPT geometry at LBA {position}")
    entry_bytes = count * entry_size
    entry_blocks = (entry_bytes + SECTOR_SIZE - 1) // SECTOR_SIZE
    end = entries_lba + entry_blocks
    if end > sectors:
        raise ValueError(f"GPT entry array exceeds image at LBA {position}")
    if current == 1:
        if entries_lba < 2 or end > first or alternate - entry_blocks <= last:
            raise ValueError("invalid primary GPT metadata placement")
    elif alternate != 1 or entries_lba <= last or end > current:
        raise ValueError("invalid backup GPT metadata placement")

    entries = read_at(image, entries_lba, entry_bytes)
    if crc32(entries) != expected_entries_crc:
        raise ValueError(f"invalid GPT entry-array CRC at LBA {position}")
    occupied = []
    identities = set()
    for offset in range(0, entry_bytes, entry_size):
        entry = entries[offset : offset + entry_size]
        if entry[:16] == bytes(16):
            continue
        identity = entry[16:32]
        start, part_last = struct.unpack_from("<QQ", entry, 32)
        if (
            identity == bytes(16) or identity in identities
            or start < first or part_last > last or start > part_last
        ):
            raise ValueError(f"invalid partition entry in GPT at LBA {position}")
        identities.add(identity)
        occupied.append((start, part_last))
    occupied.sort()
    if any(left[1] >= right[0] for left, right in zip(occupied, occupied[1:])):
        raise ValueError(f"overlapping GPT partitions at LBA {position}")
    return header, entries


def verify_gpt(path):
    with pathlib.Path(path).open("rb") as image:
        length = image.seek(0, 2)
        if length == 0 or length % SECTOR_SIZE:
            raise ValueError("GPT image length is not a whole number of sectors")
        sectors = length // SECTOR_SIZE
        tail = sectors - 1
        primary, primary_entries = read_gpt_copy(image, 1, sectors)
        backup, backup_entries = read_gpt_copy(image, tail, sectors)
        if (
            struct.unpack_from("<Q", primary, 32)[0] != tail
            or struct.unpack_from("<Q", backup, 32)[0] != 1
            or primary_entries != backup_entries
        ):
            raise ValueError("primary and physical-tail GPT copies disagree")
        for start, end in ((8, 12), (12, 16), (40, 72), (80, 92)):
            if primary[start:end] != backup[start:end]:
                raise ValueError("primary and backup GPT metadata disagree")

        mbr = read_at(image, 0, SECTOR_SIZE)
        nonempty = [
            mbr[446 + index * 16 : 446 + (index + 1) * 16]
            for index in range(4)
            if mbr[446 + index * 16 + 4] != 0
        ]
        if (
            mbr[510:512] != b"\x55\xaa" or len(nonempty) != 1
            or nonempty[0][4] != 0xEE
            or struct.unpack_from("<I", nonempty[0], 8)[0] != 1
            or struct.unpack_from("<I", nonempty[0], 12)[0] != min(tail, 0xFFFFFFFF)
        ):
            raise ValueError("protective MBR does not cover the current disk")


def update_gpt_copy(image, position, sectors, mutation):
    header, entries = read_gpt_copy(image, position, sectors)
    count, entry_size = struct.unpack_from("<II", header, 80)
    index = mutation[1] - 1
    if not 0 <= index < count:
        raise ValueError("GPT partition number is out of range")
    entries = bytearray(entries)
    offset = index * entry_size
    entry = memoryview(entries)[offset : offset + entry_size]
    if entry[:16] == bytes(16):
        raise ValueError("cannot edit an unused GPT partition")
    if mutation[0] == "partuuid":
        entry[16:32] = uuid.UUID(mutation[2]).bytes_le
    elif mutation[0] == "partlabel":
        encoded = mutation[2].encode("utf-16le")
        if len(encoded) > 72:
            raise ValueError("GPT partition label exceeds 36 UTF-16 code units")
        entry[56:128] = encoded.ljust(72, b"\0")
    elif mutation[0] == "small-root":
        struct.pack_into("<Q", entry, 40, 6143)
    else:
        raise ValueError(f"unsupported GPT mutation: {mutation[0]}")

    entries_lba = struct.unpack_from("<Q", header, 72)[0]
    write_at(image, entries_lba, entries)
    struct.pack_into("<I", header, 88, crc32(entries))
    header[16:20] = b"\0" * 4
    header_size = struct.unpack_from("<I", header, 12)[0]
    struct.pack_into("<I", header, 16, crc32(header[:header_size]))
    write_at(image, position, header)


def mutate_gpt(path, mutation):
    with pathlib.Path(path).open("r+b") as image:
        length = image.seek(0, 2)
        if length == 0 or length % SECTOR_SIZE:
            raise ValueError("GPT image length is not a whole number of sectors")
        sectors = length // SECTOR_SIZE
        primary, _ = read_gpt_copy(image, 1, sectors)
        backup_lba = struct.unpack_from("<Q", primary, 32)[0]
        update_gpt_copy(image, 1, sectors, mutation)
        update_gpt_copy(image, backup_lba, sectors, mutation)


def add_stale_tail_backup(path):
    with pathlib.Path(path).open("r+b") as image:
        length = image.seek(0, 2)
        if length == 0 or length % SECTOR_SIZE:
            raise ValueError("GPT image length is not a whole number of sectors")
        sectors = length // SECTOR_SIZE
        primary, entries = read_gpt_copy(image, 1, sectors)
        old_tail = struct.unpack_from("<Q", primary, 32)[0]
        old_backup, _ = read_gpt_copy(image, old_tail, sectors)
        first_usable = struct.unpack_from("<Q", old_backup, 40)[0]
        entry_blocks = (len(entries) + SECTOR_SIZE - 1) // SECTOR_SIZE
        tail = sectors - 1
        entries_lba = tail - entry_blocks
        if entries_lba <= struct.unpack_from("<Q", primary, 48)[0]:
            raise ValueError("no room for a stale physical-tail GPT copy")

        header = bytearray(old_backup)
        header[56] ^= 1
        struct.pack_into("<QQ", header, 24, tail, 1)
        struct.pack_into("<Q", header, 40, first_usable)
        struct.pack_into("<Q", header, 48, entries_lba - 1)
        struct.pack_into("<Q", header, 72, entries_lba)
        struct.pack_into("<I", header, 88, crc32(entries))
        header[16:20] = b"\0" * 4
        header_size = struct.unpack_from("<I", header, 12)[0]
        struct.pack_into("<I", header, 16, crc32(header[:header_size]))
        write_at(image, entries_lba, entries)
        write_at(image, tail, header)


def conflict_backup(path):
    with pathlib.Path(path).open("r+b") as image:
        length = image.seek(0, 2)
        sectors = length // SECTOR_SIZE
        primary, _ = read_gpt_copy(image, 1, sectors)
        backup_lba = struct.unpack_from("<Q", primary, 32)[0]
        backup = bytearray(read_at(image, backup_lba, SECTOR_SIZE))
        backup[56] ^= 1
        backup[16:20] = b"\0" * 4
        header_size = struct.unpack_from("<I", backup, 12)[0]
        struct.pack_into("<I", backup, 16, crc32(backup[:header_size]))
        write_at(image, backup_lba, backup)


def mbr_entry(sector, slot):
    offset = 446 + slot * 16
    entry = sector[offset : offset + 16]
    return entry[4], *struct.unpack_from("<II", entry, 8)


def verify_mbr(path):
    with pathlib.Path(path).open("rb") as image:
        length = image.seek(0, 2)
        if length == 0 or length % SECTOR_SIZE:
            raise ValueError("DOS image length is not a whole number of sectors")
        sectors = length // SECTOR_SIZE
        mbr = read_at(image, 0, SECTOR_SIZE)
        if mbr[510:512] != b"\x55\xaa":
            raise ValueError("missing DOS MBR signature")
        primary = [mbr_entry(mbr, slot) for slot in range(4)]
        extended = [(kind, start, count) for kind, start, count in primary if kind in EXTENDED_MBR_TYPES]
        if len(extended) > 1:
            raise ValueError("multiple DOS extended containers")

        ranges = []
        for kind, start, count in primary:
            if kind == 0:
                if start or count:
                    raise ValueError("empty DOS MBR entry has a nonzero extent")
                continue
            if count == 0 or start + count > sectors:
                raise ValueError("DOS MBR partition exceeds image bounds")
            if kind not in EXTENDED_MBR_TYPES:
                ranges.append((start, start + count))

        ebr_lbas = []
        if extended:
            _, base, container_size = extended[0]
            container_end = base + container_size
            if base == 0 or container_size == 0 or container_end > sectors:
                raise ValueError("invalid DOS extended-container bounds")
            if any(start < container_end and base < end for start, end in ranges):
                raise ValueError("DOS primary data partition overlaps the extended container")
            current = base
            visited = set()
            while True:
                if current in visited or not base <= current < container_end:
                    raise ValueError("invalid or cyclic DOS EBR chain")
                visited.add(current)
                ebr_lbas.append(current)
                ebr = read_at(image, current, SECTOR_SIZE)
                if ebr[510:512] != b"\x55\xaa":
                    raise ValueError(f"missing EBR signature at LBA {current}")
                logical_type, relative_start, logical_size = mbr_entry(ebr, 0)
                logical_start = current + relative_start
                logical_end = logical_start + logical_size
                if (
                    logical_type == 0 or logical_type in EXTENDED_MBR_TYPES
                    or relative_start == 0 or logical_size == 0
                    or logical_start < base or logical_end > container_end
                ):
                    raise ValueError(f"invalid logical partition at EBR {current}")
                ranges.append((logical_start, logical_end))

                link_type, link_start, link_size = mbr_entry(ebr, 1)
                if link_type == 0:
                    if link_start or link_size:
                        raise ValueError("empty EBR link has a nonzero extent")
                    break
                next_ebr = base + link_start
                if (
                    link_type not in EXTENDED_MBR_TYPES or link_start == 0
                    or link_size == 0 or next_ebr < base
                    or next_ebr + link_size > container_end
                ):
                    raise ValueError(f"invalid EBR link at LBA {current}")
                current = next_ebr

        ranges.sort()
        if any(left[1] > right[0] for left, right in zip(ranges, ranges[1:])):
            raise ValueError("overlapping DOS partitions")
        if any(start <= ebr < end for ebr in ebr_lbas for start, end in ranges):
            raise ValueError("an EBR sector is covered by a data partition")


def main(args):
    action = args[0]
    if action == "create-gpt":
        create_gpt(args[1], int(args[2]), int(args[3]), args[4:])
    elif action == "create-mbr":
        create_mbr(args[1], int(args[2]), args[3:])
    elif action in ("set-gpt-guid", "set-gpt-label"):
        mutation = ("partuuid" if action.endswith("guid") else "partlabel", int(args[2]), args[3])
        mutate_gpt(args[1], mutation)
    elif action == "stale-tail":
        add_stale_tail_backup(args[1])
    elif action == "small-root":
        mutate_gpt(args[1], ("small-root", 1, ""))
    elif action == "conflict-backup":
        conflict_backup(args[1])
    elif action == "verify-gpt":
        verify_gpt(args[1])
    elif action == "verify-mbr":
        verify_mbr(args[1])
    else:
        raise ValueError(f"unknown partition image action: {action}")


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except (IndexError, OSError, ValueError, AssertionError, struct.error) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
