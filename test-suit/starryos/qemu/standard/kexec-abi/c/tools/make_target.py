#!/usr/bin/env python3
"""Build a minimal loadable StarryOS hot-entry ELF for the ABI test."""
import struct
import sys

arch, output = sys.argv[1], sys.argv[2]
machine = {"aarch64": 183, "riscv64": 243}[arch]
base = 0x1000
entry_offset = 0x100
note_offset = 0x300
rela_vaddr = base + 0x800

image = bytearray(0x1000)

# ELF64 header: ET_DYN, one RX PT_LOAD, PT_NOTE and PT_DYNAMIC.
ident = b"\x7fELF" + bytes([2, 1, 1, 0]) + bytes(8)
header = struct.pack(
    "<16sHHIQQQIHHHHHH",
    ident, 3, machine, 1, base + entry_offset, 64, 0, 0,
    64, 56, 3, 0, 0, 0,
)
image[:64] = header
phdrs = [
    (1, 5, 0, base, 0x1000, 0x1000, 0x1000),       # PT_LOAD
    (4, 4, note_offset, base + 0x300, 48, 48, 4),  # PT_NOTE
    (2, 4, 0x200, base + 0x200, 0x40, 0x40, 8),    # PT_DYNAMIC
]
for index, (p_type, flags, offset, vaddr, filesz, memsz, align) in enumerate(phdrs):
    struct.pack_into(
        "<IIQQQQQQ", image, 64 + index * 56,
        p_type, flags, offset, vaddr, vaddr, filesz, memsz, align,
    )

# Dynamic entries select an empty RELA table.
dynamic = [(7, rela_vaddr), (8, 0), (9, 24), (0, 0)]
for index, (tag, value) in enumerate(dynamic):
    struct.pack_into("<QQ", image, 0x200 + index * 16, tag, value)

# One PT_NOTE descriptor with the StarryOS hot-entry magic.
name = b"StarryOS\x00"
note = struct.pack("<III", len(name), 24, 0x53544B58)
note += name + bytes((-len(name)) % 4)
note += struct.pack(
    "<IHHHHQI",
    0x4B455843, 1, 24, machine, 1, entry_offset, 1,
)
image[note_offset:note_offset + len(note)] = note

# A single return instruction at the declared entry offset.
image[entry_offset:entry_offset + 4] = (
    b"\x82\x80\x00\x00" if arch == "riscv64" else b"\xc0\x03\x5f\xd6"
)
with open(output, "wb") as file:
    file.write(image)
