#!/usr/bin/env python3
"""ESP32-S31 flash partition layout derived from partition-table.csv."""

from pathlib import Path

PARTITION_TABLE_ADDR = 0x8000
MANIFEST_SIZE = 4096
IMAGE_LOAD_ADDR = 0x5000_0000
IMAGE_SPAN_LIMIT = 0x50E8_0000


def _load_partitions():
    partitions = {}
    path = Path(__file__).with_name("partition-table.csv")
    for raw in path.read_text().splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        fields = [field.strip() for field in line.split(",")]
        name, _type, _subtype, offset, size = fields[:5]
        partitions[name] = (int(offset, 0), int(size, 0))
    return partitions


PARTITIONS = _load_partitions()
LINUX_OFFSET, LINUX_SIZE = PARTITIONS["linux"]
MANIFEST_OFFSET = LINUX_OFFSET + LINUX_SIZE - MANIFEST_SIZE
ROOTFS_OFFSET, ROOTFS_SIZE = PARTITIONS["rootfs"]

if __name__ == "__main__":
    import sys

    print(hex(globals()[sys.argv[1]]))
