#!/usr/bin/env python3
"""Build a minimal loadable StarryOS hot-entry ELF for the ABI test."""
import struct
import sys

arch, output, *variants = sys.argv[1:]
variant, = variants or ["target"]
machine = {"aarch64": 183, "riscv64": 243}[arch]
# Must match someboot's VM_LOAD_ADDRESS: hot relocations convert with
# `image_start - VM_LOAD_ADDRESS`, so a different base would be rejected.
base = 0xFFFFFFFF80000000
entry_offset = 0x180
note_offset = 0x300
data_offset = 0x800
rela_offset = data_offset + 0x48
relative = {"aarch64": 1027, "riscv64": 3}[arch]

image = bytearray(0x1200)

# ELF64 ET_DYN with RX text, RW data, PT_NOTE and PT_DYNAMIC.
ident = b"\x7fELF" + bytes([2, 1, 1, 0]) + bytes(8)
header = struct.pack(
    "<16sHHIQQQIHHHHHH",
    ident, 3, machine, 1, base + entry_offset, 64, 0x10C0, 0,
    64, 56, 4, 64, 3, 2,
)
image[:64] = header
phdrs = [
    (1, 5, 0, base, entry_offset + 4, 0x400, 0x1000),  # RX PT_LOAD
    (1, 6, data_offset, base + data_offset, 0x60, 0x800, 0x1000),  # RW PT_LOAD
    (4, 4, note_offset, base + note_offset, 48, 48, 4),  # PT_NOTE
    (2, 4, data_offset, base + data_offset, 0x40, 0x40, 8),  # PT_DYNAMIC
]
for index, (p_type, flags, offset, vaddr, filesz, memsz, align) in enumerate(phdrs):
    struct.pack_into(
        "<IIQQQQQQ", image, 64 + index * 56,
        p_type, flags, offset, vaddr, vaddr, filesz, memsz, align,
    )

# One RELATIVE entry ends exactly at the RW segment's file boundary.
# Its destination is naturally aligned, in the RW segment's zero-filled tail.
dynamic = [(7, base + rela_offset), (8, 24), (9, 24), (0, 0)]
for index, (tag, value) in enumerate(dynamic):
    struct.pack_into("<QQ", image, data_offset + index * 16, tag, value)
struct.pack_into("<QQq", image, rela_offset, base + data_offset + 0x80, relative, 0)

# Only the negative fixture carries the retired, private vendor name.
name = b"StarryOS\x00" if variant == "wrong-name" else b"Someboot\x00"
note = struct.pack("<III", len(name), 24, 0x53544B58)
note += name + bytes((-len(name)) % 4)
note += struct.pack(
    "<IHHHHQI",
    0x4B455843, 1, 24, machine, 1, entry_offset, 1,
)
image[note_offset:note_offset + len(note)] = note

# A single return instruction at the declared entry offset.
image[entry_offset:entry_offset + 4] = (
    b"\x67\x80\x00\x00" if arch == "riscv64" else b"\xc0\x03\x5f\xd6"
)

# .symtab/.strtab declare the unique RELA table via __rela_dyn_begin..end;
# the loader rejects images whose DT_RELA* disagrees with these symbols.
symtab, strtab, shdrs = 0x1000, 0x1080, 0x10C0
image[strtab] = 0
image[strtab + 1:strtab + 17] = b"__rela_dyn_begin"
image[strtab + 17] = 0
image[strtab + 18:strtab + 32] = b"__rela_dyn_end"
image[strtab + 32] = 0
# Linker-defined absolute symbols, not SHN_UNDEF imports.
SHN_ABS = 0xFFF1
struct.pack_into("<IBBHQQ", image, symtab + 24, 1, 0, 0, SHN_ABS, base + rela_offset, 0)
struct.pack_into("<IBBHQQ", image, symtab + 48, 18, 0, 0, SHN_ABS, base + rela_offset + 24, 0)
# Section 1: SHT_SYMTAB linked to section 2 (SHT_STRTAB).
struct.pack_into("<IIQQQQIIQQ", image, shdrs + 64,
                 0, 2, 0, 0, symtab, 72, 2, 0, 8, 24)
# Section 2: SHT_STRTAB.
struct.pack_into("<IIQQQQIIQQ", image, shdrs + 128,
                 0, 3, 0, 0, strtab, 33, 0, 0, 1, 0)

# Each negative fixture changes only the field or bytes under test.
if variant == "wrong-machine":
    struct.pack_into("<H", image, 18, 243 if arch == "aarch64" else 183)
elif variant == "duplicate-note":
    struct.pack_into("<QQ", image, 64 + 2 * 56 + 32, 2 * len(note), 2 * len(note))
    image[note_offset + len(note):note_offset + 2 * len(note)] = note
elif variant == "rela-outside-file":
    struct.pack_into("<Q", image, 64 + 56 + 32, 0x5f)
elif variant == "rela-unaligned-write":
    struct.pack_into("<Q", image, rela_offset, base + data_offset + 0x81)
elif variant == "entry-unaligned":
    struct.pack_into("<Q", image, note_offset + 24 + 12, entry_offset + 1)
elif variant == "entry-truncated":
    struct.pack_into("<Q", image, 64 + 32, entry_offset + 2)
elif variant == "entry-compressed" and arch == "riscv64":
    struct.pack_into("<Q", image, 64 + 32, entry_offset + 2)
    image[entry_offset:entry_offset + 2] = b"\x82\x80"  # C.JR ra
elif variant == "entry-long" and arch == "riscv64":
    image[entry_offset:entry_offset + 2] = b"\x1f\x00"  # 48-bit prefix
elif variant not in ("target", "wrong-name"):
    raise ValueError(f"unknown fixture {variant} for {arch}")

with open(output, "wb") as file:
    file.write(image)
