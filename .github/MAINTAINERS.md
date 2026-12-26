# MAINTAINERS

This file is the local source of truth for PR reviewer routing.

Field meanings:

- `M:` maintainer or primary owner
- `R:` reviewer login to request on GitHub
- `F:` path or glob hint
- `K:` keyword or direction hint

## Architecture, Platform, And Drivers

M: @ZR233
R: @ZR233
F: kernels/arceos/
F: kernels/axvisor/
F: components/virtualization/axvm/
F: drivers/
F: components/arch/ax-cpu/
K: `arceos`, `axvisor`, VM, guest boot, driver, VirtIO, PCI, MMIO, DMA, IRQ, USB, camera, robot, platform, boot, SMP, trap/context, architecture, aarch64, loongarch

## CI, Tests, Rootfs, And Repository Workflow

M: @ZCShou
R: @ZCShou
F: .github/
F: tests/system/
F: tools/
F: docs/
F: components/net/
K: CI, tests, `tests/system`, QEMU runner, rootfs, distro, `axbuild`, repo maintenance, docs, release, workflow

## x86 Virtualization, Filesystem, Guest Communication, And Scheduling

M: @Josen-B
R: @Josen-B
F: components/arch/ax-cpu/src/arch/x86_64/virtualization/
F: components/virtualization/axvm/src/arch/x86_64/
F: components/virtualization/x86_vlapic/
F: components/fs/
F: components/runtime/axsched/
K: x86_64 virtualization, VMX, SVM, VMCS, VMCB, Linux/UEFI guest boot, PIT handling, IVC/HVC, guest communication, FreeRTOS/Zephyr guest, host-fs, `axfs-ng-vfs`, `rsext4`, ext4, `axsched`, `BaseScheduler`, FIFO/RR/CFS, `sched-rr`, `sched-cfs`

## SD/MMC, Syscall, And RISC-V

M: @YanLien
R: @YanLien
F: apps/
F: drivers/blk/sdmmc-protocol/
F: drivers/blk/sdmmc-host/
F: drivers/blk/sdhci-host/
F: drivers/blk/dwmmc-host/
F: drivers/blk/cv181x-sdhci/
F: drivers/blk/starfive-jh7110-dwmmc/
F: drivers/ax-driver/src/block/
F: components/compat/ax-posix-api/
F: components/compat/ax-libc/
F: components/arch/ax-cpu/src/arch/riscv64/
F: components/virtualization/axvm/src/arch/riscv64/
F: components/virtualization/riscv_vplic/
F: components/virtualization/riscv-h/
F: tests/system/**/qemu-riscv64.toml
F: tests/system/**/*riscv*
K: SD/MMC, SDHCI, DWMMC, `sdmmc`, `k230-sdhci`, `rockchip-sdhci`, `starfive-jh7110-dwmmc`, `simple-sdmmc`, `mmcblk`, `vmmc-supply`, `vqmmc-supply`, syscall, `sys_*`, `ax_posix_api`, `axlibc`, riscv64, `riscv64gc-unknown-none-elf`, `qemu-riscv64`, `riscv_vplic`, SBI/OpenSBI, guest timer, runtime IPI

## Memory Management, Address Spaces, And Page Tables

M: @bullhh
R: @bullhh
F: components/memory/
F: components/memory/ax-mm/
F: components/memory/ax-alloc/
F: components/virtualization/axaddrspace/
F: components/virtualization/axvm/src/layout.rs
F: components/arch/ax-cpu/src/arch/x86_64/paging/
F: platforms/
K: memory management, address space, page table, paging, `ax-mm`, `axaddrspace`, `page-table-generic`, `ax-memory-set`, `ax-memory-addr`, `axalloc`, `AddrSpace`, `KERNEL_ASPACE`, `PageTable`, `PageTableCursor`, `FrameAllocator`, `PagingHandlerImpl`, `MappingFlags`, `MemRegionFlags`, `Backend::Allocation`, `mmap`, `munmap`, `mprotect`, `brk`, user memory, EPT/NPT, Stage-2, nested page table, `NestedPagingConfig`, GPA/GVA
