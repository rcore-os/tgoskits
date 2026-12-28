// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
//! Linux x86_64 `/dev/kvm` memory-slot, vCPU register, MSR, CPUID, XSAVE, and
//! paravirtualized clock wire structures.

use bytemuck::{Pod, Zeroable};

// --- Memory region flags ---

/// Track dirty pages in a bitmap for `KVM_GET_DIRTY_LOG`.
pub const KVM_MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;
/// Map guest physical pages read-only; guest writes exit as `KVM_EXIT_MMIO`.
pub const KVM_MEM_READONLY: u32 = 1 << 1;

/// `struct kvm_userspace_memory_region` (`32` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmUserspaceMemoryRegion {
    /// Target memory slot identifier in the low 16 bits (bounded by the device's
    /// `KVM_CAP_NR_MEMSLOTS` limit) and optional address-space ID in the high 16
    /// bits (`0` for the default address space).
    pub slot: u32,
    /// Bitmask of `KVM_MEM_*` flags.
    pub flags: u32,
    /// Page-aligned guest physical start address.
    pub guest_phys_addr: u64,
    /// Page-aligned byte length of the slot (`0` deletes an existing slot).
    pub memory_size: u64,
    /// Page-aligned host userspace virtual address backing this slot (ignored when `memory_size == 0`).
    pub userspace_addr: u64,
}

/// `struct kvm_dirty_log` (`16` bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmDirtyLog {
    /// Input memory slot identifier (low 16 bits slot ID, high 16 bits address-space ID; `0` in the high 16 bits for the default address space).
    pub slot: u32,
    /// Explicit alignment padding.
    pub padding1: u32,
    /// Input userspace virtual address of the destination dirty bitmap buffer written by the kernel.
    pub dirty_bitmap: u64,
}

/// `struct kvm_coalesced_mmio_zone` (`16` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmCoalescedMmioZone {
    /// Guest physical or I/O port start address.
    pub addr: u64,
    /// Byte size of the coalesced region.
    pub size: u32,
    /// Non-zero when `addr` names an x86 I/O port rather than MMIO (requires `KVM_CAP_COALESCED_PIO`; otherwise must be `0`).
    pub pio: u32,
}

/// `struct kvm_coalesced_mmio` (`24` bytes) entry inside the coalesced MMIO ring.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmCoalescedMmio {
    /// Guest physical address or I/O port of this write fragment.
    pub phys_addr: u64,
    /// Valid byte count in `data[..len]` (`1..=8`; may be smaller than the
    /// instruction's full access width when an MMIO write is split across a page boundary).
    pub len: u32,
    /// Non-zero when `phys_addr` names an x86 I/O port rather than MMIO.
    pub pio: u32,
    /// Little-endian write payload bytes (`data[..len]` valid).
    pub data: [u8; 8],
}

/// Fixed 8-byte header of `struct kvm_coalesced_mmio_ring` at `vcpu_fd` page `2`
/// (followed in the 4 KiB page by up to [`KVM_COALESCED_MMIO_MAX`] [`KvmCoalescedMmio`] entries).
///
/// Because this page is concurrently mapped writable into userspace, an OS
/// device layer must never form `&KvmCoalescedMmioRingHeader` or `&mut`
/// references directly over the live shared page, and must access and bounds-check
/// `first` / `last` (`< KVM_COALESCED_MMIO_MAX`) via audited atomic/private-copy
/// operations against concurrent userspace mutation.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmCoalescedMmioRingHeader {
    /// Consumer ring index (`0..KVM_COALESCED_MMIO_MAX`) advanced by userspace.
    pub first: u32,
    /// Producer ring index (`0..KVM_COALESCED_MMIO_MAX`) advanced by the kernel.
    pub last: u32,
}

/// Maximum number of [`KvmCoalescedMmio`] entries that fit in one 4 KiB ring page (`170`).
pub const KVM_COALESCED_MMIO_MAX: usize = (4096
    - core::mem::size_of::<KvmCoalescedMmioRingHeader>())
    / core::mem::size_of::<KvmCoalescedMmio>();

/// `struct kvm_regs` (`144` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmRegs {
    /// Guest `RAX`.
    pub rax: u64,
    /// Guest `RBX`.
    pub rbx: u64,
    /// Guest `RCX`.
    pub rcx: u64,
    /// Guest `RDX`.
    pub rdx: u64,
    /// Guest `RSI`.
    pub rsi: u64,
    /// Guest `RDI`.
    pub rdi: u64,
    /// Guest `RSP`.
    pub rsp: u64,
    /// Guest `RBP`.
    pub rbp: u64,
    /// Guest `R8`.
    pub r8: u64,
    /// Guest `R9`.
    pub r9: u64,
    /// Guest `R10`.
    pub r10: u64,
    /// Guest `R11`.
    pub r11: u64,
    /// Guest `R12`.
    pub r12: u64,
    /// Guest `R13`.
    pub r13: u64,
    /// Guest `R14`.
    pub r14: u64,
    /// Guest `R15`.
    pub r15: u64,
    /// Guest instruction pointer `RIP`.
    pub rip: u64,
    /// Guest processor flags `RFLAGS`.
    pub rflags: u64,
}

/// `struct kvm_segment` (`24` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmSegment {
    /// Linear base address of the segment.
    pub base: u64,
    /// Effective segment limit in bytes (already scaled when `g != 0`).
    pub limit: u32,
    /// 16-bit segment selector.
    pub selector: u16,
    /// 4-bit descriptor type (`0..=15`).
    pub segment_type: u8,
    /// Segment present bit (`P`).
    pub present: u8,
    /// Descriptor privilege level (`0..=3`).
    pub dpl: u8,
    /// Default operation size / stack pointer size (`D/B`).
    pub db: u8,
    /// Descriptor class (`1` = code/data, `0` = system).
    pub s: u8,
    /// 64-bit code segment flag (`L`).
    pub l: u8,
    /// 4 KiB granularity flag (`G`).
    pub g: u8,
    /// Software-available bit (`AVL`).
    pub avl: u8,
    /// Non-zero when the segment is unusable (e.g. null or not-present selector).
    pub unusable: u8,
    /// Explicit tail padding.
    pub padding: u8,
}

/// `struct kvm_dtable` (`16` bytes) representing `GDTR` or `IDTR`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmDtable {
    /// Linear base address of the descriptor table.
    pub base: u64,
    /// Byte limit (`size - 1`) of the descriptor table.
    pub limit: u16,
    /// Explicit tail padding.
    pub padding: [u16; 3],
}

/// `struct kvm_sregs` (`312` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmSregs {
    /// Code segment `CS`.
    pub cs: KvmSegment,
    /// Data segment `DS`.
    pub ds: KvmSegment,
    /// Extra segment `ES`.
    pub es: KvmSegment,
    /// `FS` segment.
    pub fs: KvmSegment,
    /// `GS` segment.
    pub gs: KvmSegment,
    /// Stack segment `SS`.
    pub ss: KvmSegment,
    /// Task register `TR`.
    pub tr: KvmSegment,
    /// Local descriptor table register `LDTR`.
    pub ldt: KvmSegment,
    /// Global descriptor table register `GDTR`.
    pub gdt: KvmDtable,
    /// Interrupt descriptor table register `IDTR`.
    pub idt: KvmDtable,
    /// Control register `CR0`.
    pub cr0: u64,
    /// Page-fault linear address `CR2`.
    pub cr2: u64,
    /// Page-table root physical address `CR3`.
    pub cr3: u64,
    /// Control register `CR4`.
    pub cr4: u64,
    /// Task Priority Register `CR8`.
    pub cr8: u64,
    /// Extended Feature Enable Register `IA32_EFER`.
    pub efer: u64,
    /// Local APIC base MSR `IA32_APIC_BASE`.
    pub apic_base: u64,
    /// 256-bit pending external interrupt bitmap (used without in-kernel irqchip).
    pub interrupt_bitmap: [u64; 4],
}

/// `struct kvm_fpu` (`416` bytes) in `FXSAVE`-compatible layout.
///
/// [`KvmFpu::default`] returns an all-zero wire structure; architectural x87
/// and SSE power-on reset values (`fcw = 0x037f`, `mxcsr = 0x1f80`) belong to
/// the hypervisor's runtime vCPU initialization policy.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct KvmFpu {
    /// Eight 80-bit x87 registers padded to 16 bytes each (`128` bytes).
    pub fpr: [[u8; 16]; 8],
    /// x87 FPU control word.
    pub fcw: u16,
    /// x87 FPU status word.
    pub fsw: u16,
    /// Abridged `FXSAVE` x87 tag byte.
    pub ftwx: u8,
    /// Explicit alignment padding.
    pub pad1: u8,
    /// Last x87 non-control instruction opcode.
    pub last_opcode: u16,
    /// Last x87 instruction pointer (`offset 136`).
    pub last_ip: u64,
    /// Last x87 data operand pointer (`offset 144`).
    pub last_dp: u64,
    /// Sixteen 128-bit `XMM0..XMM15` registers (`offset 152`, `256` bytes).
    pub xmm: [[u8; 16]; 16],
    /// SSE control/status register `MXCSR` (`offset 408`).
    pub mxcsr: u32,
    /// Explicit tail padding.
    pub pad2: u32,
}

impl Default for KvmFpu {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// `struct kvm_xsave` (`4096` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct KvmXsave {
    /// Raw 4096-byte Intel/AMD `XSAVE` state area (`1024` 32-bit words).
    pub region: [u32; 1024],
}

impl Default for KvmXsave {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// Maximum number of extended control registers carried in `KvmXcrs`.
pub const KVM_MAX_XCRS: usize = 16;

/// `struct kvm_xcr` (`16` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmXcr {
    /// Extended control register index (e.g. `0` for `XCR0`).
    pub xcr: u32,
    /// Reserved; must be zero.
    pub reserved: u32,
    /// 64-bit value of the extended control register.
    pub value: u64,
}

/// `struct kvm_xcrs` (`392` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmXcrs {
    /// Number of valid entries in `xcrs` (`0..=KVM_MAX_XCRS`).
    pub nr_xcrs: u32,
    /// Reserved flags; must be zero.
    pub flags: u32,
    /// Extended control register entries (`256` bytes).
    pub xcrs: [KvmXcr; KVM_MAX_XCRS],
    /// Reserved tail padding (`128` bytes).
    pub padding: [u64; 16],
}

/// `struct kvm_msr_entry` (`16` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmMsrEntry {
    /// Input architectural or model-specific 32-bit MSR index.
    pub index: u32,
    /// Reserved; must be zero.
    pub reserved: u32,
    /// 64-bit MSR value (output on `KVM_GET_MSRS`, input on `KVM_SET_MSRS`).
    pub data: u64,
}

/// Fixed 8-byte header of `struct kvm_msrs` (followed in userspace by `nmsrs` `KvmMsrEntry`s).
///
/// Both `KVM_GET_MSRS` and `KVM_SET_MSRS` read `nmsrs` as input and return the
/// number of entries successfully processed (`0..=nmsrs`, stopping at the first
/// unsupported or rejected MSR) as the positive `ioctl` return value.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmMsrsHeader {
    /// Input number of `KvmMsrEntry` items following this header.
    pub nmsrs: u32,
    /// Explicit alignment padding before `entries[]`.
    pub pad: u32,
}

/// Fixed 4-byte header of `struct kvm_msr_list` (followed in userspace by `nmsrs` `u32` indices).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmMsrListHeader {
    /// Entry capacity on input; required/populated MSR count written back on output (including `-E2BIG`).
    pub nmsrs: u32,
}

/// `index` (`ECX` subleaf) is significant when matching this CPUID leaf.
pub const KVM_CPUID_FLAG_SIGNIFCANT_INDEX: u32 = 1 << 0;
/// Leaf returns stateful sequential values across repeated calls.
pub const KVM_CPUID_FLAG_STATEFUL_FUNC: u32 = 1 << 1;
/// Advance stateful leaf cursor on read.
pub const KVM_CPUID_FLAG_STATE_READ_NEXT: u32 = 1 << 2;

/// `struct kvm_cpuid_entry2` (`40` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmCpuidEntry2 {
    /// CPUID leaf (`EAX` input).
    pub function: u32,
    /// CPUID subleaf (`ECX` input when `KVM_CPUID_FLAG_SIGNIFCANT_INDEX` is set).
    pub index: u32,
    /// Bitmask of `KVM_CPUID_FLAG_*`.
    pub flags: u32,
    /// Returned `EAX`.
    pub eax: u32,
    /// Returned `EBX`.
    pub ebx: u32,
    /// Returned `ECX`.
    pub ecx: u32,
    /// Returned `EDX`.
    pub edx: u32,
    /// Explicit tail padding.
    pub padding: [u32; 3],
}

/// Fixed 8-byte header of `struct kvm_cpuid2` (followed in userspace by `nent` `KvmCpuidEntry2`s).
///
/// Note that in Linux `KVM_GET_SUPPORTED_CPUID`, `KVM_GET_EMULATED_CPUID`, and
/// `KVM_GET_CPUID2` return `-E2BIG` without modifying `nent` when the supplied
/// capacity is too small, whereas `KVM_GET_MSR_INDEX_LIST` and
/// `KVM_GET_MSR_FEATURE_INDEX_LIST` write the required count back to
/// [`KvmMsrListHeader::nmsrs`] before returning `-E2BIG`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmCpuid2Header {
    /// Entry count on `KVM_SET_CPUID2` input, or capacity on `KVM_GET_*_CPUID*` input and populated entry count on `0` output.
    pub nent: u32,
    /// Explicit alignment padding.
    pub padding: u32,
}

// --- Multiprocessing (MP) states ---

/// vCPU is actively executing or ready to execute instructions.
pub const KVM_MP_STATE_RUNNABLE: u32 = 0;
/// Application Processor (AP) waiting for initial `INIT-SIPI-SIPI` sequence.
pub const KVM_MP_STATE_UNINITIALIZED: u32 = 1;
/// AP received `INIT` IPI and is waiting for a `STARTUP` (`SIPI`) vector.
pub const KVM_MP_STATE_INIT_RECEIVED: u32 = 2;
/// vCPU executed `HLT` with interrupts enabled and is waiting for an interrupt.
pub const KVM_MP_STATE_HALTED: u32 = 3;
/// AP latched a `SIPI` vector and will transition to real-mode entry.
pub const KVM_MP_STATE_SIPI_RECEIVED: u32 = 4;

/// `struct kvm_mp_state` (`4` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmMpState {
    /// One of the `KVM_MP_STATE_*` constants.
    pub mp_state: u32,
}

// --- vCPU event serialization ---

/// `nmi.pending` field is valid on `KVM_SET_VCPU_EVENTS`.
pub const KVM_VCPUEVENT_VALID_NMI_PENDING: u32 = 1 << 0;
/// `sipi_vector` field is valid on `KVM_SET_VCPU_EVENTS`.
pub const KVM_VCPUEVENT_VALID_SIPI_VECTOR: u32 = 1 << 1;
/// `interrupt.shadow` field is valid on `KVM_SET_VCPU_EVENTS`.
pub const KVM_VCPUEVENT_VALID_SHADOW: u32 = 1 << 2;
/// `smi` sub-structure is valid on `KVM_SET_VCPU_EVENTS`.
pub const KVM_VCPUEVENT_VALID_SMM: u32 = 1 << 3;
/// `exception_has_payload` and `exception_payload` are valid.
pub const KVM_VCPUEVENT_VALID_PAYLOAD: u32 = 1 << 4;
/// `triple_fault` sub-structure is valid.
pub const KVM_VCPUEVENT_VALID_TRIPLE_FAULT: u32 = 1 << 5;

/// Interrupt shadow induced by `MOV SS` or `POP SS`.
pub const KVM_X86_SHADOW_INT_MOV_SS: u8 = 0x01;
/// Interrupt shadow induced by `STI`.
pub const KVM_X86_SHADOW_INT_STI: u8 = 0x02;

/// Exception sub-struct of `KvmVcpuEvents` (`8` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmVcpuExceptionState {
    /// Non-zero if an exception is currently queued for hardware injection.
    pub injected: u8,
    /// Architectural exception vector (`0..32`).
    pub nr: u8,
    /// Non-zero if the exception pushes a hardware error code.
    pub has_error_code: u8,
    /// Non-zero if the exception is pending (not yet injected).
    pub pending: u8,
    /// 32-bit architectural exception error code.
    pub error_code: u32,
}

/// External/software interrupt sub-struct of `KvmVcpuEvents` (`4` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmVcpuInterruptState {
    /// Non-zero if an interrupt vector is queued for hardware injection.
    pub injected: u8,
    /// 8-bit interrupt vector (`0..=255`).
    pub nr: u8,
    /// Non-zero if generated by a software `INT n` instruction.
    pub soft: u8,
    /// Bitmask of `KVM_X86_SHADOW_INT_*`.
    pub shadow: u8,
}

/// NMI sub-struct of `KvmVcpuEvents` (`4` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmVcpuNmiState {
    /// Non-zero if an NMI is currently being injected.
    pub injected: u8,
    /// Number of pending NMIs awaiting delivery.
    pub pending: u8,
    /// Non-zero if NMI blocking is active (waiting for `IRET`).
    pub masked: u8,
    /// Explicit alignment padding.
    pub pad: u8,
}

/// SMI sub-struct of `KvmVcpuEvents` (`4` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmVcpuSmiState {
    /// Non-zero if vCPU is executing in System Management Mode.
    pub smm: u8,
    /// Non-zero if an SMI is pending.
    pub pending: u8,
    /// Non-zero if SMM was entered while NMI blocking was active.
    pub smm_inside_nmi: u8,
    /// Latched `INIT` signal held while in SMM.
    pub latched_init: u8,
}

/// `struct kvm_vcpu_events` (`64` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct KvmVcpuEvents {
    /// Exception delivery state (`offset 0`).
    pub exception: KvmVcpuExceptionState,
    /// Interrupt delivery state (`offset 8`).
    pub interrupt: KvmVcpuInterruptState,
    /// NMI delivery state (`offset 12`).
    pub nmi: KvmVcpuNmiState,
    /// Legacy `SIPI` vector (`offset 16`).
    pub sipi_vector: u32,
    /// Bitmask of `KVM_VCPUEVENT_VALID_*` (`offset 20`; reports populated optional fields on `KVM_GET_VCPU_EVENTS` output and selects restored optional fields on `KVM_SET_VCPU_EVENTS` input).
    pub flags: u32,
    /// SMM state (`offset 24`).
    pub smi: KvmVcpuSmiState,
    /// Pending triple-fault flag (`offset 28`).
    pub triple_fault_pending: u8,
    /// Reserved compatibility bytes (`offset 29..55`).
    pub reserved: [u8; 26],
    /// Non-zero if `exception_payload` carries e.g. a `#PF` `CR2` (`offset 55`).
    pub exception_has_payload: u8,
    /// Architectural payload such as `CR2` or `DR6` (`offset 56`).
    pub exception_payload: u64,
}

impl Default for KvmVcpuEvents {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// `struct kvm_debugregs` (`128` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmDebugregs {
    /// Hardware breakpoint linear addresses `DR0..DR3`.
    pub db: [u64; 4],
    /// Debug status register `DR6`.
    pub dr6: u64,
    /// Debug control register `DR7`.
    pub dr7: u64,
    /// Reserved flags; must be zero.
    pub flags: u64,
    /// Reserved compatibility words.
    pub reserved: [u64; 9],
}

/// Enable guest debugging controls on the vCPU.
pub const KVM_GUESTDBG_ENABLE: u32 = 0x0000_0001;
/// Trap after each guest instruction (`RFLAGS.TF`).
pub const KVM_GUESTDBG_SINGLESTEP: u32 = 0x0000_0002;
/// Intercept guest `#BP` (`INT3`) into `KVM_EXIT_DEBUG`.
pub const KVM_GUESTDBG_USE_SW_BP: u32 = 0x0001_0000;
/// Use host-configured `DR0..DR3`/`DR7` hardware breakpoints.
pub const KVM_GUESTDBG_USE_HW_BP: u32 = 0x0002_0000;

/// `struct kvm_guest_debug` (`72` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmGuestDebug {
    /// Bitmask of `KVM_GUESTDBG_*` control flags.
    pub control: u32,
    /// Explicit alignment padding.
    pub pad: u32,
    /// Shadow `DR0..DR7` hardware debug register values.
    pub debugreg: [u64; 8],
}

/// `struct kvm_x86_mce` (`64` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmX86Mce {
    /// `IA32_MCi_STATUS`.
    pub status: u64,
    /// `IA32_MCi_ADDR`.
    pub addr: u64,
    /// `IA32_MCi_MISC`.
    pub misc: u64,
    /// `IA32_MCG_STATUS`.
    pub mcg_status: u64,
    /// Target MCE bank index.
    pub bank: u8,
    /// Explicit alignment padding.
    pub pad1: [u8; 7],
    /// Reserved tail padding.
    pub pad2: [u64; 3],
}

/// Guest TSC is stable across all vCPUs (`KVM_GET_CLOCK` return flag).
pub const KVM_CLOCK_TSC_STABLE: u32 = 2;

/// `struct kvm_clock_data` (`48` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmClockData {
    /// Guest `kvm-clock` elapsed nanoseconds.
    pub clock: u64,
    /// Bitmask of `KVM_CLOCK_*` flags (`KVM_CLOCK_TSC_STABLE` is reported on `KVM_GET_CLOCK` output and rejected on `KVM_SET_CLOCK` input).
    pub flags: u32,
    /// Explicit alignment padding.
    pub pad0: u32,
    /// Optional host realtime clock snapshot.
    pub realtime: u64,
    /// Optional host TSC snapshot.
    pub host_tsc: u64,
    /// Reserved tail padding.
    pub pad: [u32; 4],
}

/// `struct kvm_translation` (`24` bytes) for `KVM_TRANSLATE`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmTranslation {
    /// Input guest linear (virtual) address.
    pub linear_address: u64,
    /// Output guest physical address when `valid != 0`.
    pub physical_address: u64,
    /// Output: `1` if translation succeeded, `0` otherwise.
    pub valid: u8,
    /// Output: `1` if the translated page is writable.
    pub writeable: u8,
    /// Output: `1` if the translated page permits ring-3 access.
    pub usermode: u8,
    /// Explicit tail padding.
    pub pad: [u8; 5],
}

/// `struct kvm_interrupt` (`4` bytes) for `KVM_INTERRUPT`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmInterrupt {
    /// 8-bit external interrupt vector (`0..=255`) stored in a `u32`.
    pub irq: u32,
}

/// `struct kvm_vapic_addr` (`8` bytes) for `KVM_SET_VAPIC_ADDR`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmVapicAddr {
    /// Guest physical address of the VAPIC assist page.
    pub vapic_addr: u64,
}

/// Fixed 4-byte header of `struct kvm_signal_mask` (followed by `len` sigset bytes;
/// pass a null pointer `arg == 0` to `KVM_SET_SIGNAL_MASK` to clear a custom mask).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmSignalMaskHeader {
    /// Byte length of the trailing kernel `sigset_t` (`8` on `x86_64`; non-matching lengths return `-EINVAL`).
    pub len: u32,
}

/// `struct kvm_enable_cap` (`104` bytes) for `KVM_ENABLE_CAP`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct KvmEnableCap {
    /// `KVM_CAP_*` identifier to enable.
    pub cap: u32,
    /// Capability-specific flags; must be zero unless specified.
    pub flags: u32,
    /// Up to four capability-specific arguments.
    pub args: [u64; 4],
    /// Explicit tail padding (`64` bytes).
    pub pad: [u8; 64],
}

impl Default for KvmEnableCap {
    fn default() -> Self {
        Self::zeroed()
    }
}
