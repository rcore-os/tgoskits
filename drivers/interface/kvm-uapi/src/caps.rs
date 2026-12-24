// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
//! Linux `/dev/kvm` API version, device numbers, `vcpu_fd` `mmap` page offsets,
//! and `KVM_CAP_*` extension identifiers.
//!
//! `KVM_CAP_*` constants describe the frozen Linux capability number space;
//! defining an identifier here does not imply that a given hypervisor backend
//! implements it. Device implementations must answer `KVM_CHECK_EXTENSION` and
//! `KVM_ENABLE_CAP` strictly according to verified backend support.

/// Frozen Linux KVM binary ABI version (`KVM_API_VERSION`).
pub const KVM_API_VERSION: u32 = 12;

/// Linux `misc` character device major number (`10`).
pub const KVM_DEV_MAJOR: u32 = 10;
/// Assigned Linux `misc` minor number for `/dev/kvm` (`232`).
pub const KVM_DEV_MINOR: u32 = 232;

/// Page index inside the `vcpu_fd` `mmap` region used for PIO data buffers.
pub const KVM_PIO_PAGE_OFFSET: usize = 1;
/// Page index inside the `vcpu_fd` `mmap` region reserved for coalesced MMIO.
pub const KVM_COALESCED_MMIO_PAGE_OFFSET: usize = 2;
/// Total number of 4 KiB pages exposed when mapping a `vcpu_fd` (`12 KiB`:
/// page `0` `KvmRun`, page `1` PIO data buffer, page `2` coalesced MMIO ring).
///
/// Backends that have not yet enabled coalesced MMIO still expose the 3-page
/// (`12288`-byte) `KVM_GET_VCPU_MMAP_SIZE` arena while reporting `0` for
/// `KVM_CAP_COALESCED_MMIO` and leaving page `2` zeroed.
pub const KVM_VCPU_MMAP_PAGES: usize = 3;

/// Architectural interrupt vector count on x86 (`256`).
pub const KVM_NR_INTERRUPTS: usize = 256;

// --- KVM_CAP_* capability identifiers ---

/// In-kernel PIC, IOAPIC, and Local APIC creation (`KVM_CREATE_IRQCHIP`).
pub const KVM_CAP_IRQCHIP: u32 = 0;
/// Intercepts guest `HLT` instructions in kernel mode.
pub const KVM_CAP_HLT: u32 = 1;
/// Shadow MMU cache control hint.
pub const KVM_CAP_MMU_SHADOW_CACHE_CONTROL: u32 = 2;
/// Supports `KVM_SET_USER_MEMORY_REGION`.
pub const KVM_CAP_USER_MEMORY: u32 = 3;
/// Supports `KVM_SET_TSS_ADDR`.
pub const KVM_CAP_SET_TSS_ADDR: u32 = 4;
/// Supports `KVM_SET_VAPIC_ADDR` and TPR reporting.
pub const KVM_CAP_VAPIC: u32 = 6;
/// Supports `KVM_GET_SUPPORTED_CPUID` and `KVM_SET_CPUID2`.
pub const KVM_CAP_EXT_CPUID: u32 = 7;
/// Supports `kvm-clock` paravirtualized clock MSRs.
pub const KVM_CAP_CLOCKSOURCE: u32 = 8;
/// Recommended maximum vCPU count per VM.
pub const KVM_CAP_NR_VCPUS: u32 = 9;
/// Maximum user memory slots per VM.
pub const KVM_CAP_NR_MEMSLOTS: u32 = 10;
/// Legacy PIT creation (`KVM_CREATE_PIT`).
pub const KVM_CAP_PIT: u32 = 11;
/// No artificial I/O port delay required.
pub const KVM_CAP_NOP_IO_DELAY: u32 = 12;
/// Supports `KVM_GET_MP_STATE` and `KVM_SET_MP_STATE`.
pub const KVM_CAP_MP_STATE: u32 = 14;
/// Supports `KVM_REGISTER_COALESCED_MMIO`.
pub const KVM_CAP_COALESCED_MMIO: u32 = 15;
/// Host mapping updates synchronize with guest MMU.
pub const KVM_CAP_SYNC_MMU: u32 = 16;
/// Memory slot deletion with `memory_size == 0` works reliably.
pub const KVM_CAP_DESTROY_MEMORY_REGION_WORKS: u32 = 21;
/// Supports `KVM_NMI` user-space NMI injection.
pub const KVM_CAP_USER_NMI: u32 = 22;
/// Supports `KVM_SET_GUEST_DEBUG`.
pub const KVM_CAP_SET_GUEST_DEBUG: u32 = 23;
/// Supports `KVM_REINJECT_CONTROL`.
pub const KVM_CAP_REINJECT_CONTROL: u32 = 24;
/// Supports `KVM_SET_GSI_ROUTING`.
pub const KVM_CAP_IRQ_ROUTING: u32 = 25;
/// Supports `KVM_IRQ_LINE_STATUS`.
pub const KVM_CAP_IRQ_INJECT_STATUS: u32 = 26;
/// Adjacent user memory regions may be joined seamlessly.
pub const KVM_CAP_JOIN_MEMORY_REGIONS_WORKS: u32 = 30;
/// Supports x86 Machine Check Exception configuration (`KVM_X86_SETUP_MCE`).
pub const KVM_CAP_MCE: u32 = 31;
/// Supports `KVM_IRQFD`.
pub const KVM_CAP_IRQFD: u32 = 32;
/// Supports `KVM_CREATE_PIT2`.
pub const KVM_CAP_PIT2: u32 = 33;
/// Supports `KVM_SET_BOOT_CPU_ID`.
pub const KVM_CAP_SET_BOOT_CPU_ID: u32 = 34;
/// Supports `KVM_GET_PIT2` and `KVM_SET_PIT2`.
pub const KVM_CAP_PIT_STATE2: u32 = 35;
/// Supports `KVM_IOEVENTFD`.
pub const KVM_CAP_IOEVENTFD: u32 = 36;
/// Supports `KVM_SET_IDENTITY_MAP_ADDR`.
pub const KVM_CAP_SET_IDENTITY_MAP_ADDR: u32 = 37;
/// Supports `KVM_SET_CLOCK` and `KVM_GET_CLOCK`.
pub const KVM_CAP_ADJUST_CLOCK: u32 = 39;
/// Populates `KvmExitInternal::ndata` and `data` on internal errors.
pub const KVM_CAP_INTERNAL_ERROR_DATA: u32 = 40;
/// Supports `KVM_GET_VCPU_EVENTS` and `KVM_SET_VCPU_EVENTS`.
pub const KVM_CAP_VCPU_EVENTS: u32 = 41;
/// Supports interrupt shadow reporting in `KvmVcpuEvents`.
pub const KVM_CAP_INTR_SHADOW: u32 = 49;
/// Supports `KVM_GET_DEBUGREGS` and `KVM_SET_DEBUGREGS`.
pub const KVM_CAP_DEBUGREGS: u32 = 50;
/// Hardware single-stepping remains robust across instruction emulation.
pub const KVM_CAP_X86_ROBUST_SINGLESTEP: u32 = 51;
/// Supports `KVM_ENABLE_CAP` on vCPU fds.
pub const KVM_CAP_ENABLE_CAP: u32 = 54;
/// Supports `KVM_GET_XSAVE` and `KVM_SET_XSAVE` (`4096`-byte buffer).
pub const KVM_CAP_XSAVE: u32 = 55;
/// Supports `KVM_GET_XCRS` and `KVM_SET_XCRS`.
pub const KVM_CAP_XCRS: u32 = 56;
/// Supports `KVM_SET_TSC_KHZ`.
pub const KVM_CAP_TSC_CONTROL: u32 = 60;
/// Supports `KVM_GET_TSC_KHZ`.
pub const KVM_CAP_GET_TSC_KHZ: u32 = 61;
/// Hard limit on vCPUs per VM.
pub const KVM_CAP_MAX_VCPUS: u32 = 66;
/// Supports APIC TSC-deadline timer mode.
pub const KVM_CAP_TSC_DEADLINE_TIMER: u32 = 72;
/// Supports `kvm_valid_regs` / `kvm_dirty_regs` in `KvmRun`.
pub const KVM_CAP_SYNC_REGS: u32 = 74;
/// Supports PCI 2.3 interrupt masking semantics.
pub const KVM_CAP_PCI_2_3: u32 = 75;
/// Supports `KVM_KVMCLOCK_CTRL`.
pub const KVM_CAP_KVMCLOCK_CTRL: u32 = 76;
/// Supports `KVM_SIGNAL_MSI`.
pub const KVM_CAP_SIGNAL_MSI: u32 = 77;
/// Supports `KVM_MEM_READONLY` user memory regions.
pub const KVM_CAP_READONLY_MEM: u32 = 81;
/// Supports `KVM_IRQFD_FLAG_RESAMPLE`.
pub const KVM_CAP_IRQFD_RESAMPLE: u32 = 82;
/// Supports `KVM_GET_EMULATED_CPUID`.
pub const KVM_CAP_EXT_EMUL_CPUID: u32 = 95;
/// IOAPIC polarity bit is ignored by in-kernel emulation.
pub const KVM_CAP_IOAPIC_POLARITY_IGNORED: u32 = 97;
/// Supports `KVM_ENABLE_CAP` on VM fds.
pub const KVM_CAP_ENABLE_CAP_VM: u32 = 98;
/// Supports zero-length wildcard `KVM_IOEVENTFD`.
pub const KVM_CAP_IOEVENTFD_NO_LENGTH: u32 = 100;
/// Supports `KVM_CHECK_EXTENSION` directly on VM fds.
pub const KVM_CAP_CHECK_EXTENSION_VM: u32 = 105;
/// Supports any valid access width (`0, 1, 2, 4, 8`) on `KVM_IOEVENTFD`.
pub const KVM_CAP_IOEVENTFD_ANY_LENGTH: u32 = 122;
/// Maximum allowed `vcpu_id` value.
pub const KVM_CAP_MAX_VCPU_ID: u32 = 128;
/// Supports `kvm_run.immediate_exit` fast signal exit.
pub const KVM_CAP_IMMEDIATE_EXIT: u32 = 136;
/// Supports `KVM_GET_MSR_FEATURE_INDEX_LIST`.
pub const KVM_CAP_GET_MSR_FEATURES: u32 = 153;
/// Supports `KvmVcpuEvents::exception_payload`.
pub const KVM_CAP_EXCEPTION_PAYLOAD: u32 = 164;
