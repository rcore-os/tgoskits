// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
//! Wire layout of `struct kvm_run` (`mmap` offset `0` on `vcpu_fd`) and typed
//! `Pod` exit payload views for kernel-private snapshots.

use core::mem::size_of;

use bytemuck::{Pod, Zeroable};

use crate::x86::{KvmRegs, KvmSregs, KvmVcpuEvents};

// --- KVM_EXIT_* reason codes ---

/// Unclassified hardware exit (`KvmExitHw`).
pub const KVM_EXIT_UNKNOWN: u32 = 0;
/// Unhandled guest exception.
pub const KVM_EXIT_EXCEPTION: u32 = 1;
/// x86 port I/O (`IN` / `OUT` / `INS` / `OUTS`) requiring userspace emulation.
pub const KVM_EXIT_IO: u32 = 2;
/// Guest hypercall (`VMMCALL` / `VMCALL`).
pub const KVM_EXIT_HYPERCALL: u32 = 3;
/// Guest debug breakpoint or single-step trap (`KvmExitDebug`).
pub const KVM_EXIT_DEBUG: u32 = 4;
/// Guest executed `HLT` without in-kernel irqchip handling.
pub const KVM_EXIT_HLT: u32 = 5;
/// Memory-mapped I/O read or write requiring userspace emulation (`KvmExitMmio`).
pub const KVM_EXIT_MMIO: u32 = 6;
/// Guest became ready to accept an external interrupt while `request_interrupt_window` was active.
pub const KVM_EXIT_IRQ_WINDOW_OPEN: u32 = 7;
/// Triple fault / guest shutdown reset request.
pub const KVM_EXIT_SHUTDOWN: u32 = 8;
/// Hardware rejected guest entry (`KvmExitFailEntry`).
pub const KVM_EXIT_FAIL_ENTRY: u32 = 9;
/// Signal-interruption exit code constant (on x86, host signal interruption returns `-EINTR` from `KVM_RUN` rather than `0` with this `exit_reason`).
pub const KVM_EXIT_INTR: u32 = 10;
/// Guest TPR access trap.
pub const KVM_EXIT_SET_TPR: u32 = 11;
/// Guest TPR access reporting payload.
pub const KVM_EXIT_TPR_ACCESS: u32 = 12;
/// Guest NMI window or intercept.
pub const KVM_EXIT_NMI: u32 = 16;
/// Unrecoverable emulation or VM-exit error (`KvmExitInternal`).
pub const KVM_EXIT_INTERNAL_ERROR: u32 = 17;
/// Guest poweroff, reset, or crash request (`KvmExitSystemEvent`).
pub const KVM_EXIT_SYSTEM_EVENT: u32 = 24;
/// Guest Local APIC EOI broadcast notification (`KvmExitEoi`).
pub const KVM_EXIT_IOAPIC_EOI: u32 = 26;

// --- KVM_EXIT_IO directions ---

/// Port read (`IN` / `INS`: device -> guest).
pub const KVM_EXIT_IO_IN: u8 = 0;
/// Port write (`OUT` / `OUTS`: guest -> device).
pub const KVM_EXIT_IO_OUT: u8 = 1;

// --- KVM_INTERNAL_ERROR_* suberrors ---

/// Instruction decoding or emulation failed.
pub const KVM_INTERNAL_ERROR_EMULATION: u32 = 1;
/// Unexpected simultaneous exceptions.
pub const KVM_INTERNAL_ERROR_SIMUL_EX: u32 = 2;
/// Unexpected VM-exit while delivering an event.
pub const KVM_INTERNAL_ERROR_DELIVERY_EV: u32 = 3;
/// Unexpected hardware VM-exit code.
pub const KVM_INTERNAL_ERROR_UNEXPECTED_EXIT_REASON: u32 = 4;

// --- KVM_SYSTEM_EVENT_* types ---

/// System poweroff event.
pub const KVM_SYSTEM_EVENT_SHUTDOWN: u32 = 1;
/// System reset event.
pub const KVM_SYSTEM_EVENT_RESET: u32 = 2;
/// System crash event.
pub const KVM_SYSTEM_EVENT_CRASH: u32 = 3;

// --- KVM_SYNC_X86_* register synchronization flags ---

/// Synchronize `KvmSyncRegs::regs`.
pub const KVM_SYNC_X86_REGS: u64 = 1 << 0;
/// Synchronize `KvmSyncRegs::sregs`.
pub const KVM_SYNC_X86_SREGS: u64 = 1 << 1;
/// Synchronize `KvmSyncRegs::events`.
pub const KVM_SYNC_X86_EVENTS: u64 = 1 << 2;
/// Mask of all valid `KVM_SYNC_X86_*` bits.
pub const KVM_SYNC_X86_VALID_FIELDS: u64 =
    KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS | KVM_SYNC_X86_EVENTS;

/// Wire layout of `struct kvm_run` mapped at page `0` of `vcpu_fd` (`2352` bytes).
///
/// # Shared-Page Safety Contract
///
/// `KvmRun` and its `Pod` helper methods operate strictly on **owned,
/// kernel-private snapshots or buffers**. An OS device layer must never form
/// `&KvmRun` or `&mut KvmRun` references directly over pages concurrently mapped
/// writable into userspace:
///
/// - `read_volatile` / `write_volatile` and raw byte copies do not provide Rust
///   memory-model synchronization against concurrent userspace threads or
///   guarantee an atomic multi-field snapshot.
/// - Field ownership across the shared `vcpu_fd` mapping depends on the
///   `KVM_RUN` execution step rather than a fixed byte prefix:
///   1. **Entry sampling & validation**: when `KVM_CAP_IMMEDIATE_EXIT` is
///      supported, sample `immediate_exit` once on `KVM_RUN` entry via audited
///      atomic/synchronization primitives over the shared host mapping without
///      forming `&KvmRun` / `&mut KvmRun` references (a non-zero value prevents
///      continuing guest instruction execution rather than returning before
///      pending completion; asynchronously writing `immediate_exit` alone is
///      not guaranteed to kick an already-running vCPU without host signal
///      delivery, and extra checks at internal re-entry points are optional
///      device-layer policy). Copy entry control and mask inputs
///      (`request_interrupt_window`, and `kvm_valid_regs` / `kvm_dirty_regs`
///      when `KVM_CAP_SYNC_REGS` is supported) into private kernel storage and
///      validate them first, returning `-EINVAL` ahead of any `immediate_exit`
///      `-EINTR` return if either mask sets any bit outside
///      [`KVM_SYNC_X86_VALID_FIELDS`].
///   2. **Dirty-register consumption & applicable `cr8` input**: when the
///      validated `kvm_dirty_regs` mask is non-zero, copy and validate the
///      selected `sync_regs` subsets (`regs`, `sregs`, `events`) in private
///      storage, load them into the vCPU, and clear the consumed bits in shared
///      `kvm_dirty_regs` so subsequent `KVM_RUN` calls do not replay stale
///      state; when in-kernel LAPIC is not active, also read `cr8` to update
///      guest TPR.
///   3. **Pending operation completion**: whether a pending operation from the
///      previous exit exists must be determined from device-owned vCPU state,
///      never inferred from the user-writable shared `exit_reason`. Only a
///      pending read completion (`KVM_EXIT_IO_IN` or read `KVM_EXIT_MMIO`)
///      copies input bytes from the corresponding shared buffer
///      (`KVM_PIO_PAGE_OFFSET` data area or `KvmExitMmio::data`) into private
///      storage for bounds validation before completing the operation once.
///   4. **Continuation check**: if step 3 produces an error or another
///      userspace exit (e.g. multi-chunk PIO), proceed to writeback and return
///      that error or exit first. Only when no earlier error or new userspace
///      exit must be returned, check the entry-sampled `immediate_exit`: if
///      non-zero, do not continue executing guest instructions and take the
///      `-EINTR` return path; otherwise enter guest execution.
///   5. **Path-specific partial writeback**: along the actual return path,
///      write back only the kernel-produced fields valid for that return
///      transition (`exit_reason`, active `exit_payload` bytes, and
///      `KVM_EXIT_IO_OUT` PIO output bytes when returning a userspace exit;
///      common post-run snapshots such as `ready_for_interrupt_injection`,
///      `if_flag`, `flags`, `cr8`, `apic_base`; and the `sync_regs` subsets
///      requested by the entry-validated `kvm_valid_regs` mask when
///      `KVM_CAP_SYNC_REGS` is supported, even when `kvm_dirty_regs` was `0`),
///      without blindly overwriting `request_interrupt_window`,
///      `immediate_exit`, `kvm_valid_regs`, or unowned `sync_regs` and PIO
///      regions.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct KvmRun {
    /// Userspace request to exit as soon as guest interrupts become unmasked.
    pub request_interrupt_window: u8,
    /// Userspace flag sampled once on `KVM_RUN` entry when `KVM_CAP_IMMEDIATE_EXIT` is supported.
    ///
    /// Non-zero prevents continuing guest instruction execution: the normal x86 `KVM_RUN` path
    /// still processes valid pending operations first, and returns `-EINTR` if no earlier error
    /// or new userspace exit needs to be returned. Asynchronously writing this byte alone is not
    /// guaranteed to kick an already-running vCPU (host signal delivery is still required), and
    /// device code must never form Rust references over the active shared mapping.
    pub immediate_exit: u8,
    /// Explicit alignment padding; must remain zeroed in kernel writes.
    pub padding1: [u8; 6],
    /// `KVM_EXIT_*` reason populated by the kernel on exit.
    pub exit_reason: u32,
    /// When userspace owns the PIC (no in-kernel irqchip or split-irqchip mode), non-zero when an external interrupt may be injected immediately via `KVM_INTERRUPT` (always set to `1` by Linux only under full in-kernel irqchip with an in-kernel PIC).
    pub ready_for_interrupt_injection: u8,
    /// Snapshot of guest `RFLAGS.IF` (`1` if interrupts enabled, `0` otherwise).
    pub if_flag: u8,
    /// `KVM_RUN_X86_*` status flags (e.g. SMM state) populated by the kernel on exit.
    pub flags: u16,
    /// Guest `CR8` (Task Priority Register): read by the kernel on `KVM_RUN` entry when in-kernel LAPIC is not active, and written back on exit.
    pub cr8: u64,
    /// Guest `IA32_APIC_BASE` MSR snapshot written back by the kernel on exit.
    pub apic_base: u64,
    /// Fixed 256-byte union storage holding the active `KvmExit*` payload.
    pub exit_payload: [u8; 256],
    /// Userspace-supplied request bitmask of `KVM_SYNC_X86_*` classes validated on `KVM_RUN` entry (`-EINVAL` on bits outside `KVM_SYNC_X86_VALID_FIELDS`) and populated into `sync_regs` on exit.
    pub kvm_valid_regs: u64,
    /// Userspace-supplied bitmask of `KVM_SYNC_X86_*` classes modified in `sync_regs` before `KVM_RUN`; validated on entry (`-EINVAL` on unknown bits) and cleared by the kernel once consumed.
    pub kvm_dirty_regs: u64,
    /// Fixed 2048-byte union storage holding `KvmSyncRegs`.
    pub sync_regs: [u8; 2048],
}

impl KvmRun {
    /// Writes a typed `Pod` exit payload at offset 0 of an owned private
    /// `KvmRun`'s `exit_payload`, zeroing trailing bytes.
    pub fn write_payload<T: Pod>(&mut self, payload: &T) {
        const {
            assert!(size_of::<T>() <= 256);
        }
        self.exit_payload.fill(0);
        let bytes = bytemuck::bytes_of(payload);
        self.exit_payload[..bytes.len()].copy_from_slice(bytes);
    }

    /// Reads a typed `Pod` exit payload from offset 0 of an owned private
    /// `KvmRun`'s `exit_payload`.
    pub fn read_payload<T: Pod>(&self) -> T {
        const {
            assert!(size_of::<T>() <= 256);
        }
        bytemuck::pod_read_unaligned(&self.exit_payload[..size_of::<T>()])
    }

    /// Reads the `KvmSyncRegs` view from an owned private `KvmRun`'s `sync_regs`.
    pub fn read_sync_regs(&self) -> KvmSyncRegs {
        bytemuck::pod_read_unaligned(&self.sync_regs[..size_of::<KvmSyncRegs>()])
    }

    /// Writes `KvmSyncRegs` into an owned private `KvmRun`'s `sync_regs`,
    /// zeroing trailing bytes.
    pub fn write_sync_regs(&mut self, regs: &KvmSyncRegs) {
        self.sync_regs.fill(0);
        let bytes = bytemuck::bytes_of(regs);
        self.sync_regs[..bytes.len()].copy_from_slice(bytes);
    }
}

/// Payload for `KVM_EXIT_UNKNOWN` (`8` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmExitHw {
    /// Raw hardware VM-exit code.
    pub hardware_exit_reason: u64,
}

/// Payload for `KVM_EXIT_FAIL_ENTRY` (`16` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmExitFailEntry {
    /// Hardware reason code explaining why guest entry was rejected.
    pub hardware_entry_failure_reason: u64,
    /// Host or virtual CPU index where entry failed.
    pub cpu: u32,
    /// Explicit tail padding.
    pub pad: u32,
}

/// Payload for `KVM_EXIT_IO` (`16` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmExitIo {
    /// `KVM_EXIT_IO_IN` (`0`) or `KVM_EXIT_IO_OUT` (`1`).
    pub direction: u8,
    /// Access width in bytes (`1`, `2`, or `4`).
    pub size: u8,
    /// Target 16-bit x86 I/O port address.
    pub port: u16,
    /// Number of `size`-byte items transferred in this exit (`1` for scalar PIO; `>= 1` for string PIO, bounded to the current PIO buffer / guest page batch).
    pub count: u32,
    /// Byte offset from the start of `KvmRun` to the PIO data buffer within
    /// the `vcpu_fd` mapping (typically `KVM_PIO_PAGE_OFFSET * PAGE_SIZE`),
    /// populated by the kernel on both `KVM_EXIT_IO_IN` and `KVM_EXIT_IO_OUT` exits.
    ///
    /// At that buffer offset (`size * count` bytes), the kernel writes the
    /// outbound port data on `KVM_EXIT_IO_OUT`, whereas userspace fills the
    /// inbound bytes before the next `KVM_RUN` to complete `KVM_EXIT_IO_IN`
    /// using the device layer's saved I/O context.
    pub data_offset: u64,
}

/// Payload for `KVM_EXIT_MMIO` (`24` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmExitMmio {
    /// Guest physical address of the current MMIO fragment.
    pub phys_addr: u64,
    /// Little-endian fragment bytes (`data[..len]`, `1..=8` valid bytes): written
    /// by the kernel on MMIO write exit (`is_write == 1`) and supplied by
    /// userspace before the next `KVM_RUN` when completing an MMIO read (`is_write == 0`).
    pub data: [u8; 8],
    /// Valid byte count of this MMIO exit fragment (`1..=8`); may be smaller
    /// than the instruction's full access width when an access is split across
    /// a page boundary (e.g. `3` + `1` bytes), and only `data[..len]` is read or written.
    pub len: u32,
    /// `1` for MMIO write, `0` for MMIO read.
    pub is_write: u8,
    /// Explicit tail padding.
    pub pad: [u8; 3],
}

/// Payload for `KVM_EXIT_DEBUG` on x86_64 (`32` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmExitDebug {
    /// Exception vector (`#DB = 1` or `#BP = 3`).
    pub exception: u32,
    /// Explicit alignment padding.
    pub pad: u32,
    /// Guest instruction pointer where the debug trap fired.
    pub pc: u64,
    /// Guest `DR6` status value.
    pub dr6: u64,
    /// Guest `DR7` control value.
    pub dr7: u64,
}

/// Payload for `KVM_EXIT_INTERNAL_ERROR` (`136` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmExitInternal {
    /// `KVM_INTERNAL_ERROR_*` classification.
    pub suberror: u32,
    /// Number of valid elements in `data` (populated when `KVM_CAP_INTERNAL_ERROR_DATA` is supported).
    pub ndata: u32,
    /// Diagnostic words describing the internal error.
    pub data: [u64; 16],
}

/// Payload for `KVM_EXIT_SYSTEM_EVENT` (`136` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmExitSystemEvent {
    /// `KVM_SYSTEM_EVENT_*` event kind.
    pub event_type: u32,
    /// Number of valid elements in `data`.
    pub ndata: u32,
    /// Event flags (`data[0]`) and optional arguments.
    pub data: [u64; 16],
}

/// Payload for `KVM_EXIT_IOAPIC_EOI` (`1` byte).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmExitEoi {
    /// Vector whose level-triggered EOI was broadcast by the Local APIC.
    pub vector: u8,
}

/// Shared x86 register bank embedded in `KvmRun::sync_regs` (`520` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmSyncRegs {
    /// General-purpose registers, `rip`, and `rflags` (`144` bytes).
    pub regs: KvmRegs,
    /// Segment, descriptor-table, and control registers (`312` bytes).
    pub sregs: KvmSregs,
    /// Pending and injected exception/interrupt/NMI events (`64` bytes).
    pub events: KvmVcpuEvents,
}
