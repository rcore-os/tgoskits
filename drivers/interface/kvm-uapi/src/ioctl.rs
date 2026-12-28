// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
//! Linux `/dev/kvm` `ioctl` command numbers using the `asm-generic` encoding.
//!
//! Direction bits explicitly preserve upstream `include/uapi/linux/kvm.h`
//! historical quirks (for example `KVM_SET_IRQCHIP` uses `_IOR` while
//! `KVM_REINJECT_CONTROL` uses `_IO`).

use core::mem::size_of;

use crate::{irq::*, x86::*};

/// Magic byte assigned to all `/dev/kvm` `ioctl` commands.
pub const KVMIO: u8 = 0xAE;

const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;
const IOC_READ_WRITE: u32 = 3;

/// Encodes a raw `asm-generic` 32-bit `ioctl` command number.
pub const fn ioc(direction: u32, group: u8, number: u8, size: usize) -> u32 {
    (direction << 30) | ((size as u32) << 16) | ((group as u32) << 8) | (number as u32)
}

const fn io(number: u8) -> u32 {
    ioc(IOC_NONE, KVMIO, number, 0)
}

const fn ior<T>(number: u8) -> u32 {
    ioc(IOC_READ, KVMIO, number, size_of::<T>())
}

const fn iow<T>(number: u8) -> u32 {
    ioc(IOC_WRITE, KVMIO, number, size_of::<T>())
}

const fn iowr<T>(number: u8) -> u32 {
    ioc(IOC_READ_WRITE, KVMIO, number, size_of::<T>())
}

// --- System-level ioctls (on /dev/kvm fd) ---

/// Returns `KVM_API_VERSION` (`12`); requires scalar `arg == 0`.
pub const KVM_GET_API_VERSION: u32 = io(0x00);
/// Creates a new virtual machine (scalar `arg` = machine type, `0` on `x86_64`) and returns its anonymous file descriptor.
pub const KVM_CREATE_VM: u32 = io(0x01);
/// Fills `KvmMsrListHeader` and trailing `u32` MSR indices supported for guests.
pub const KVM_GET_MSR_INDEX_LIST: u32 = iowr::<KvmMsrListHeader>(0x02);
/// Queries whether a `KVM_CAP_*` extension (passed as scalar `arg`) is supported on `/dev/kvm` (or on `vm_fd` when `KVM_CAP_CHECK_EXTENSION_VM` is advertised).
pub const KVM_CHECK_EXTENSION: u32 = io(0x03);
/// Returns the byte length of the per-vCPU shared memory region to `mmap` on a `vcpu_fd` (requires scalar `arg == 0`).
pub const KVM_GET_VCPU_MMAP_SIZE: u32 = io(0x04);
/// Fills `KvmCpuid2Header` and trailing `KvmCpuidEntry2` entries supported by hardware.
pub const KVM_GET_SUPPORTED_CPUID: u32 = iowr::<KvmCpuid2Header>(0x05);
/// Fills `KvmCpuid2Header` and trailing `KvmCpuidEntry2` entries emulated in software.
pub const KVM_GET_EMULATED_CPUID: u32 = iowr::<KvmCpuid2Header>(0x09);
/// Fills `KvmMsrListHeader` and trailing `u32` feature MSR indices.
pub const KVM_GET_MSR_FEATURE_INDEX_LIST: u32 = iowr::<KvmMsrListHeader>(0x0a);
/// Queries supported virtual Machine Check Exception capabilities (`u64`) on `/dev/kvm`.
pub const KVM_X86_GET_MCE_CAP_SUPPORTED: u32 = ior::<u64>(0x9d);

// --- VM-level ioctls (on vm_fd) ---

/// Creates a vCPU with the given scalar `vcpu_id` (`arg`) and returns its file descriptor.
pub const KVM_CREATE_VCPU: u32 = io(0x41);
/// Retrieves and clears the dirty page bitmap for a memory slot (encoded as `_IOW`; writes bitmap to `KvmDirtyLog::dirty_bitmap`).
pub const KVM_GET_DIRTY_LOG: u32 = iow::<KvmDirtyLog>(0x42);
/// Configures the shadow MMU page pool target size (scalar `arg`).
pub const KVM_SET_NR_MMU_PAGES: u32 = io(0x44);
/// Creates, modifies, or deletes a guest physical memory slot.
pub const KVM_SET_USER_MEMORY_REGION: u32 = iow::<KvmUserspaceMemoryRegion>(0x46);
/// Sets the 3-page TSS guest physical address (passed as scalar `arg`) required for legacy VMX real mode.
pub const KVM_SET_TSS_ADDR: u32 = io(0x47);
/// Sets the 1-page identity map address required for legacy VMX real mode.
pub const KVM_SET_IDENTITY_MAP_ADDR: u32 = iow::<u64>(0x48);
/// Instantiates the in-kernel dual 8259A PIC, IOAPIC, and per-vCPU Local APIC routing.
pub const KVM_CREATE_IRQCHIP: u32 = io(0x60);
/// Asserts or deasserts an interrupt line on the in-kernel PIC/IOAPIC.
pub const KVM_IRQ_LINE: u32 = iow::<KvmIrqLevel>(0x61);
/// Reads the state of an in-kernel PIC or IOAPIC (`KvmIrqchip`).
pub const KVM_GET_IRQCHIP: u32 = iowr::<KvmIrqchip>(0x62);
/// Writes the state of an in-kernel PIC or IOAPIC (encoded with `_IOR` in Linux UAPI).
pub const KVM_SET_IRQCHIP: u32 = ior::<KvmIrqchip>(0x63);
/// Instantiates the legacy in-kernel 8254 PIT.
pub const KVM_CREATE_PIT: u32 = io(0x64);
/// Asserts or deasserts an interrupt line and returns delivery status.
pub const KVM_IRQ_LINE_STATUS: u32 = iowr::<KvmIrqLevel>(0x67);
/// Registers a coalesced MMIO zone (`0x67` `_IOW`, distinct from `_IOWR` `KVM_IRQ_LINE_STATUS`).
pub const KVM_REGISTER_COALESCED_MMIO: u32 = iow::<KvmCoalescedMmioZone>(0x67);
/// Unregisters a coalesced MMIO zone.
pub const KVM_UNREGISTER_COALESCED_MMIO: u32 = iow::<KvmCoalescedMmioZone>(0x68);
/// Replaces the VM's GSI interrupt routing table.
pub const KVM_SET_GSI_ROUTING: u32 = iow::<KvmIrqRoutingHeader>(0x6a);
/// Configures PIT interrupt reinjection policy (encoded as `_IO` in Linux UAPI, but `arg` is a userspace pointer to `KvmReinjectControl`).
pub const KVM_REINJECT_CONTROL: u32 = io(0x71);
/// Binds or unbinds an `eventfd` to a guest GSI (`KvmIrqfd`).
pub const KVM_IRQFD: u32 = iow::<KvmIrqfd>(0x76);
/// Instantiates the in-kernel 8254 PIT with `KvmPitConfig`.
pub const KVM_CREATE_PIT2: u32 = iow::<KvmPitConfig>(0x77);
/// Configures the bootstrap processor (BSP) `vcpu_id` (passed as scalar `arg`).
pub const KVM_SET_BOOT_CPU_ID: u32 = io(0x78);
/// Binds or unbinds an `eventfd` to a guest MMIO or PIO doorbell address.
pub const KVM_IOEVENTFD: u32 = iow::<KvmIoeventfd>(0x79);
/// Sets the VM's `kvm-clock` nanosecond offset.
pub const KVM_SET_CLOCK: u32 = iow::<KvmClockData>(0x7b);
/// Reads the VM's `kvm-clock` nanosecond offset.
pub const KVM_GET_CLOCK: u32 = ior::<KvmClockData>(0x7c);
/// Reads the 8254 PIT state (`KvmPitState2`).
pub const KVM_GET_PIT2: u32 = ior::<KvmPitState2>(0x9f);
/// Writes the 8254 PIT state (`KvmPitState2`).
pub const KVM_SET_PIT2: u32 = iow::<KvmPitState2>(0xa0);
/// Directly injects a PCI MSI/MSI-X message (`KvmMsi`; returns `> 0` if delivered, `0` if masked/dropped, or negative errno).
pub const KVM_SIGNAL_MSI: u32 = iow::<KvmMsi>(0xa5);

// --- vCPU-level ioctls (on vcpu_fd) ---

/// Runs a vCPU (completing any pending operation and executing guest instructions until a userspace-visible exit, `immediate_exit` gate, or signal; requires scalar `arg == 0`).
pub const KVM_RUN: u32 = io(0x80);
/// Reads general-purpose registers, `rip`, and `rflags` (`KvmRegs`).
pub const KVM_GET_REGS: u32 = ior::<KvmRegs>(0x81);
/// Writes general-purpose registers, `rip`, and `rflags` (`KvmRegs`).
pub const KVM_SET_REGS: u32 = iow::<KvmRegs>(0x82);
/// Reads segment, descriptor-table, and control registers (`KvmSregs`).
pub const KVM_GET_SREGS: u32 = ior::<KvmSregs>(0x83);
/// Writes segment, descriptor-table, and control registers (`KvmSregs`).
pub const KVM_SET_SREGS: u32 = iow::<KvmSregs>(0x84);
/// Translates a guest linear address through the vCPU's current paging tables.
pub const KVM_TRANSLATE: u32 = iowr::<KvmTranslation>(0x85);
/// Queues an external interrupt vector when not using in-kernel irqchip.
pub const KVM_INTERRUPT: u32 = iow::<KvmInterrupt>(0x86);
/// Reads a batch of guest MSRs (`KvmMsrsHeader` + `KvmMsrEntry` array) on `vcpu_fd`,
/// or feature MSRs on `/dev/kvm` when `KVM_CAP_GET_MSR_FEATURES` is advertised.
pub const KVM_GET_MSRS: u32 = iowr::<KvmMsrsHeader>(0x88);
/// Writes a batch of guest MSRs (`KvmMsrsHeader` + `KvmMsrEntry` array).
pub const KVM_SET_MSRS: u32 = iow::<KvmMsrsHeader>(0x89);
/// Configures the signal mask active during `KVM_RUN` (`KvmSignalMaskHeader` + `sigset_t`, or `arg == 0` to clear the custom mask).
pub const KVM_SET_SIGNAL_MASK: u32 = iow::<KvmSignalMaskHeader>(0x8b);
/// Reads legacy x87/SSE state (`KvmFpu`).
pub const KVM_GET_FPU: u32 = ior::<KvmFpu>(0x8c);
/// Writes legacy x87/SSE state (`KvmFpu`).
pub const KVM_SET_FPU: u32 = iow::<KvmFpu>(0x8d);
/// Reads the 1024-byte Local APIC register page (`KvmLapicState`).
pub const KVM_GET_LAPIC: u32 = ior::<KvmLapicState>(0x8e);
/// Writes the 1024-byte Local APIC register page (`KvmLapicState`).
pub const KVM_SET_LAPIC: u32 = iow::<KvmLapicState>(0x8f);
/// Configures the guest CPUID table (`KvmCpuid2Header` + `KvmCpuidEntry2` array).
pub const KVM_SET_CPUID2: u32 = iow::<KvmCpuid2Header>(0x90);
/// Reads the configured guest CPUID table.
pub const KVM_GET_CPUID2: u32 = iowr::<KvmCpuid2Header>(0x91);
/// Configures the guest physical VAPIC assist page address.
pub const KVM_SET_VAPIC_ADDR: u32 = iow::<KvmVapicAddr>(0x93);
/// Reads the vCPU multiprocessing state (`KvmMpState`).
pub const KVM_GET_MP_STATE: u32 = ior::<KvmMpState>(0x98);
/// Writes the vCPU multiprocessing state (`KvmMpState`).
pub const KVM_SET_MP_STATE: u32 = iow::<KvmMpState>(0x99);
/// Queues a non-maskable interrupt on the vCPU.
pub const KVM_NMI: u32 = io(0x9a);
/// Configures guest single-step and hardware breakpoint debugging.
pub const KVM_SET_GUEST_DEBUG: u32 = iow::<KvmGuestDebug>(0x9b);
/// Configures virtual Machine Check Exception banks (`u64` `mcg_cap`).
pub const KVM_X86_SETUP_MCE: u32 = iow::<u64>(0x9c);
/// Injects a virtual Machine Check Exception (`KvmX86Mce`).
pub const KVM_X86_SET_MCE: u32 = iow::<KvmX86Mce>(0x9e);
/// Reads pending/injected exception, interrupt, NMI, and SIPI state (`KvmVcpuEvents`).
pub const KVM_GET_VCPU_EVENTS: u32 = ior::<KvmVcpuEvents>(0x9f);
/// Writes pending/injected exception, interrupt, NMI, and SIPI state (`KvmVcpuEvents`).
pub const KVM_SET_VCPU_EVENTS: u32 = iow::<KvmVcpuEvents>(0xa0);
/// Reads architectural debug registers `DR0..DR7` (`KvmDebugregs`).
pub const KVM_GET_DEBUGREGS: u32 = ior::<KvmDebugregs>(0xa1);
/// Writes architectural debug registers `DR0..DR7` (`KvmDebugregs`).
pub const KVM_SET_DEBUGREGS: u32 = iow::<KvmDebugregs>(0xa2);
/// Selectively enables an optional capability (`KvmEnableCap`) on `vcpu_fd`,
/// or on `vm_fd` when `KVM_CAP_ENABLE_CAP_VM` is advertised.
pub const KVM_ENABLE_CAP: u32 = iow::<KvmEnableCap>(0xa3);
/// Configures the guest virtual TSC frequency in kHz (passed as scalar `arg` on `vcpu_fd`, or on `vm_fd` when `KVM_CAP_VM_TSC_CONTROL` is advertised).
pub const KVM_SET_TSC_KHZ: u32 = io(0xa2);
/// Queries the guest virtual TSC frequency in kHz on `vcpu_fd` (returned as positive `ioctl` result).
pub const KVM_GET_TSC_KHZ: u32 = io(0xa3);
/// Reads the 4096-byte `XSAVE` area (`KvmXsave`).
pub const KVM_GET_XSAVE: u32 = ior::<KvmXsave>(0xa4);
/// Writes the 4096-byte `XSAVE` area (`KvmXsave`).
pub const KVM_SET_XSAVE: u32 = iow::<KvmXsave>(0xa5);
/// Reads extended control registers such as `XCR0` (`KvmXcrs`).
pub const KVM_GET_XCRS: u32 = ior::<KvmXcrs>(0xa6);
/// Writes extended control registers such as `XCR0` (`KvmXcrs`).
pub const KVM_SET_XCRS: u32 = iow::<KvmXcrs>(0xa7);
/// Notifies the guest `kvm-clock` that the vCPU was paused by the host.
pub const KVM_KVMCLOCK_CTRL: u32 = io(0xad);
/// Queues a System Management Interrupt on the vCPU.
pub const KVM_SMI: u32 = io(0xb7);
