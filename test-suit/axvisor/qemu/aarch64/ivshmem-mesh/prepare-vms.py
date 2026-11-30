#!/usr/bin/env python3
"""Generate the 99-peer VM manifests for ivshmem-mesh."""

import os
from pathlib import Path


PEER_COUNT = 99
MAX_PEERS = PEER_COUNT
KERNEL_SUFFIX = "aarch64-unknown-linux-musl/release/arceos-ivc-publisher.bin"
# 99 guests consume about 3.2 GiB, leaving the QEMU 8 GiB budget for the
# hypervisor, page tables, console state, and the per-guest ivshmem mappings.
GUEST_MEMORY_SIZE = 0x0200_0000
# Ninety-eight outputs of 16 KiB each occupy 0x188000 bytes.
IVSHMEM_OUTPUT_SIZE = 0x188000

DISABLED_DEVICES = """\
disabled = [
  { path = "/virtio_mmio@a003000" },
  { path = "/virtio_mmio@a003200" },
  { path = "/virtio_mmio@a003400" },
  { path = "/virtio_mmio@a003600" },
  { path = "/virtio_mmio@a003800" },
  { path = "/virtio_mmio@a003a00" },
  { path = "/virtio_mmio@a003c00" },
  { path = "/virtio_mmio@a003e00" },
  { path = "/pcie@10000000" },
]"""


def vm_manifest(vm_id: int, peer_id: int, kernel_path: Path) -> str:
    return f"""\
[base]
id = {vm_id}
name = "arceos-ivshmem-mesh-peer-{peer_id}"
guest_type = "virtualized"
cpu_num = 1
phys_cpu_ids = [{peer_id % 4}]

[kernel]
entry_point = 0x8020_0000
kernel_path = "{kernel_path}"
kernel_load_addr = 0x8020_0000
dtb_load_addr = 0x8000_0000
cmdline = "axvisor.ivc_case=arceos-ivshmem-mesh"
memory_regions = [
  [0x8000_0000, {GUEST_MEMORY_SIZE:#x}, 0x7, 0],
]

[devices]
{DISABLED_DEVICES}

[[devices.virtual]]
id = "ivshmem0"
model = "ivshmem-pci"
link_id = 8
peer_id = {peer_id}
max_peers = {MAX_PEERS}
common_size = 0
output_size = {IVSHMEM_OUTPUT_SIZE:#x}
message_lanes = true
bar2_cache = "write-back"
"""


def write_atomic(path: Path, contents: str) -> None:
    temporary = path.with_suffix(path.suffix + ".tmp")
    temporary.write_text(contents, encoding="utf-8")
    temporary.replace(path)


def main() -> None:
    target_dir = Path(os.environ["AXBUILD_TARGET_DIR"])
    vm_dir = target_dir / "axbuild/axvisor/qemu/aarch64/ivshmem-mesh/generated/vms"
    vm_dir.mkdir(parents=True, exist_ok=True)
    kernel_path = target_dir / KERNEL_SUFFIX
    for peer_id in range(PEER_COUNT):
        write_atomic(
            vm_dir / f"peer-{peer_id}.toml",
            vm_manifest(peer_id + 1, peer_id, kernel_path),
        )


if __name__ == "__main__":
    main()
