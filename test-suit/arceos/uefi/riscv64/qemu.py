#!/usr/bin/env python3
"""Boot flat and high-address ArceOS RISC-V kernels through EDK II."""

import argparse
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tempfile

PAGE_SIZE = 4096
PE_FILE_ALIGN = 512
PE_IMAGE_ALIGN = 65536
CMDLINE = "riscv-uefi-smoke=1"
EARLY_UART = "earlycon=uart8250,mmio,0x10000000"
QEMU = "qemu-system-riscv64"


def align_up(value, alignment):
    return (value + alignment - 1) // alignment * alignment


def kernel_symbols(elf, reject_relocation):
    rust_libdir = Path(subprocess.check_output(["rustc", "--print", "target-libdir"], text=True).strip())
    nm = rust_libdir.parent / "bin" / "llvm-nm"
    symbols = {}
    required = {"_head", "_srodata", "efi_pe_entry", "__kernel_code_end"}
    if reject_relocation:
        required.update(("__rela_dyn_begin", "__rela_dyn_end"))
    for line in subprocess.check_output([nm, "--format=posix", elf], text=True).splitlines():
        columns = line.split()
        if columns and columns[0] in required:
            symbols[columns[0]] = int(columns[2], 16)
    if missing := required - symbols.keys():
        raise ValueError(f"RISC-V smoke ELF is missing {', '.join(sorted(missing))}")
    return symbols


def pack_kernel(elf_path, efi_path, load_address, reject_relocation):
    elf = elf_path.read_bytes()
    if elf[:7] != b"\x7fELF\x02\x01\x01" or struct.unpack_from("<HH", elf, 16) != (3, 243):
        raise ValueError("expected a RISC-V ELF64 PIE")
    symbols = kernel_symbols(elf_path, reject_relocation)

    # ELF relative offsets follow the link address. PE ImageBase chooses
    # the physical address at which firmware must place the kernel prefix.
    kernel_base = symbols["_head"]
    link_base = kernel_base - PE_IMAGE_ALIGN
    physical_base = kernel_base if load_address is None else load_address
    image_base = physical_base - PE_IMAGE_ALIGN
    entry = symbols["efi_pe_entry"] - link_base
    data_start = symbols["_srodata"] - link_base
    image_size = align_up(symbols["__kernel_code_end"] - link_base, PAGE_SIZE)
    if not (image_base > 0 and image_base % PE_IMAGE_ALIGN == 0 and data_start % PAGE_SIZE == 0
            and PE_IMAGE_ALIGN <= entry < data_start < image_size < 2**32):
        raise ValueError("invalid RISC-V EFI boot image layout")

    ph_offset = struct.unpack_from("<Q", elf, 32)[0]
    ph_size, ph_count = struct.unpack_from("<HH", elf, 54)
    image = bytearray(image_size)
    initialized_end = data_start
    for index in range(ph_count):
        kind, flags, offset, vaddr, _, file_size, memory_size, _ = struct.unpack_from(
            "<IIQQQQQQ", elf, ph_offset + index * ph_size
        )
        if kind != 1:  # PT_LOAD
            continue
        start = vaddr - link_base
        if (start < PE_IMAGE_ALIGN or start + memory_size > image_size or file_size > memory_size
                or offset + file_size > len(elf) or (flags & 1 and start + memory_size > data_start)):
            raise ValueError("ELF load segment is outside the corresponding PE section")
        image[start:start + file_size] = elf[offset:offset + file_size]
        initialized_end = max(initialized_end, start + file_size)
    if reject_relocation:
        start = symbols["__rela_dyn_begin"] - link_base
        end = symbols["__rela_dyn_end"] - link_base
        if not PE_IMAGE_ALIGN <= start <= end - 24 < end <= initialized_end:
            raise ValueError("the test kernel is missing an initialized ELF64 Rela record")
        # Set r_info to an unsupported relocation type in the first ELF64 Rela.
        struct.pack_into("<Q", image, start + 8, 0xFFFFFFFF)
    file_end = align_up(initialized_end, PE_FILE_ALIGN)

    # PT_LOAD placement and the actual EFI entry remain those of the ELF.
    # The PE carries no firmware relocations because it requires this address.
    image[:2] = b"MZ"
    struct.pack_into("<I", image, 0x3C, 0x40)
    image[0x40:0x44] = b"PE\0\0"
    struct.pack_into("<HHIIIHH", image, 0x44, 0x5064, 2, 0, 0, 0, 160, 0x227)
    struct.pack_into(
        "<HBBIIIIIQII", image, 0x58, 0x20B, 0, 0, data_start - PE_IMAGE_ALIGN,
        file_end - data_start, image_size - file_end, entry, PE_IMAGE_ALIGN,
        image_base, PAGE_SIZE, PE_FILE_ALIGN,
    )
    struct.pack_into("<IIIHH", image, 0x58 + 56, image_size, PE_IMAGE_ALIGN, 0, 10, 0)
    struct.pack_into("<I", image, 0x58 + 108, 6)
    sections = (
        (b".text", PE_IMAGE_ALIGN, data_start - PE_IMAGE_ALIGN, data_start - PE_IMAGE_ALIGN, 0x60000020),
        (b".data", data_start, image_size - data_start, file_end - data_start, 0xC0000040),
    )
    for index, (name, start, size, raw_size, flags) in enumerate(sections):
        struct.pack_into("<8sIIIIIIHHI", image, 0x58 + 160 + index * 40,
                         name, size, start, raw_size, start, 0, 0, 0, 0, flags)
    efi_path.write_bytes(image[:file_end])
    return physical_base, (physical_base - kernel_base) % (1 << 64)


def firmware_paths():
    directories = subprocess.check_output([QEMU, "-L", "help"], text=True).splitlines()
    for directory in map(Path, directories):
        for stem in ("edk2-riscv", "edk2-riscv64"):
            code = directory / f"{stem}-code.fd"
            variables = directory / f"{stem}-vars.fd"
            if code.is_file() and variables.is_file():
                return code, variables
    raise FileNotFoundError("QEMU data directories do not contain RISC-V EDK II CODE and VARS")


def test_boot(kernel, initramfs, artifact_dir, load_address, reject_relocation=False):
    artifact_dir.mkdir(parents=True, exist_ok=True)
    run_dir = Path(tempfile.mkdtemp(prefix="run-", dir=artifact_dir)).resolve()
    print(f"RISC-V UEFI QEMU artifacts: {run_dir}", flush=True)
    esp = run_dir / "esp"
    boot_dir = esp / "EFI/BOOT"
    boot_dir.mkdir(parents=True)
    physical_base, load_offset = pack_kernel(
        kernel, boot_dir / "BOOTRISCV64.EFI", load_address, reject_relocation
    )
    if load_address is not None and load_offset == 0:
        raise ValueError("the high-address test requires a nonzero kernel load offset")
    cmdline = CMDLINE if load_address is None else f"{CMDLINE} {EARLY_UART}"
    (boot_dir / "cmdline.txt").write_text(f"{cmdline}\n", encoding="ascii")
    if load_address is None:
        shutil.copyfile(initramfs, boot_dir / "initramfs.cpio")
    if reject_relocation:
        # The EFI shell takes over on return from the rejected image and powers
        # off QEMU. The test also checks the status reported by the boot manager.
        (esp / "startup.nsh").write_bytes(b"reset -s\r\n")
    code, variables = firmware_paths()
    vars_copy = run_dir / "vars.fd"
    shutil.copyfile(variables, vars_copy)
    command = [
        QEMU, "-machine", "virt,acpi=off", "-m", "1G", "-smp", "1", "-display", "none",
        "-serial", "stdio", "-monitor", "none", "-nic", "none", "-no-reboot",
        "-drive", f"if=pflash,format=raw,unit=0,readonly=on,file={code}",
        "-drive", f"if=pflash,format=raw,unit=1,file={vars_copy}",
        "-drive", f"id=esp,if=none,format=raw,readonly=on,file=fat:ro:{esp}",
        "-device", "virtio-blk-pci,drive=esp",
    ]
    serial = run_dir / "serial.log"
    expected_lines = (
        "RISC-V64 UEFI kernel entry.",
        "Exiting UEFI boot services...",
        f"VM Load @PA:{physical_base:#x}",
        f"VM Load Offset: {load_offset:#x}",
    )
    if load_address is None:
        expected_lines += (
            "BOOT_RESOURCES_PASSED",
            f"HOST_CMDLINE: {CMDLINE}",
            "HOST_INITRAMFS_PASSED",
            "Hello, world!",
        )
    else:
        expected_lines += (
            "EARLY_UART_REBOUND phys=0x10000000 virt=0xffffffc010000000 len=0x7",
            "UEFI_RUNTIME_SERVICES_PASSED",
        )
    try:
        with serial.open("wb") as output:
            subprocess.run(command, stdout=output, stderr=subprocess.STDOUT, timeout=90, check=True)
        log = serial.read_text(errors="replace")
        if reject_relocation:
            if not re.search(
                r'BdsDxe: failed to start Boot[0-9a-fA-F]{4}\s+"UEFI Misc Device"'
                r"[^\n]*(?:\n[^\n]*)?: Load Error", log,
            ) or "RISC-V64 UEFI kernel entry." in log:
                raise RuntimeError("firmware did not report Load Error from the test image")
            print("Firmware received Load Error from the kernel entry")
            return
        lines = log.splitlines()
        if load_address is not None:
            aliases = re.findall(
                r"^Console\s+: \[(0x[0-9a-f]+), .*? -> \[0x0*10000000, 0x0*10001000\)",
                log, re.MULTILINE,
            )
            if {int(addr, 16) for addr in aliases} != {0x10000000, 0xffffffc010000000}:
                raise RuntimeError("missing early UART identity or direct mapping")
        lines = iter(lines)
        for expected in expected_lines:
            if not any(line.strip() == expected for line in lines):
                raise RuntimeError(f"missing ordered kernel marker {expected!r}")
            print(expected)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired, RuntimeError) as error:
        tail = "\n".join(serial.read_text(errors="replace").splitlines()[-100:])
        raise RuntimeError(f"{error}\nLast serial lines from {serial}:\n{tail}") from error


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kernel", type=Path)
    parser.add_argument("initramfs", type=Path)
    parser.add_argument("artifact_dir", type=Path)
    parser.add_argument("--load-address", type=lambda value: int(value, 0),
                        help="physical kernel start for the high-address runtime test")
    args = parser.parse_args()
    try:
        test_boot(args.kernel, args.initramfs, args.artifact_dir, args.load_address)
        if args.load_address is not None:
            test_boot(args.kernel, args.initramfs, args.artifact_dir, args.load_address,
                      reject_relocation=True)
    except (OSError, ValueError, RuntimeError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
