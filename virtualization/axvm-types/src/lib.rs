// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Shared base types for AxVM and virtualization capability components.
//!
//! This crate intentionally contains only small value types and aliases. It is
//! not a host capability API and must not depend on any OS-specific crate.

#![no_std]

extern crate alloc;

mod error;

use alloc::string::String;
use core::{
    fmt::{Debug, Formatter, LowerHex, UpperHex},
    num::NonZeroUsize,
};

use ax_memory_addr::{AddrRange, PhysAddr, VirtAddr, def_usize_addr, def_usize_addr_formatter};
pub use error::{VmBackendError, VmBackendResult};

bitflags::bitflags! {
    /// Generic memory mapping permissions and attributes exchanged between
    /// AxVM components.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct MappingFlags: usize {
        /// The memory is readable.
        const READ          = 1 << 0;
        /// The memory is writable.
        const WRITE         = 1 << 1;
        /// The memory is executable.
        const EXECUTE       = 1 << 2;
        /// The memory is user accessible.
        const USER          = 1 << 3;
        /// The memory is device memory.
        const DEVICE        = 1 << 4;
        /// The memory is uncached.
        const UNCACHED      = 1 << 5;
    }
}

impl Debug for MappingFlags {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        Debug::fmt(&self.0, f)
    }
}

/// Virtual machine identifier.
pub type VMId = usize;

/// Virtual CPU identifier within a VM.
pub type VCpuId = usize;

/// Interrupt vector number injected into a guest.
pub type InterruptVector = u8;

/// Interrupt trigger mode.
///
/// Represents the trigger mode of an interrupt in a platform-neutral way.
/// Every architecture adapter must explicitly define where this metadata is
/// consumed, even when its vCPU backend does not distinguish the modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptTriggerMode {
    /// Edge-triggered interrupt.
    EdgeTriggered,
    /// Level-triggered interrupt.
    LevelTriggered,
}

/// Identifier of an interrupt line within a virtual machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqLineId(
    /// Raw VM-local interrupt line identifier.
    pub usize,
);

/// The maximum number of virtual CPUs supported in a virtual machine.
pub const MAX_VCPU_NUM: usize = 64;

/// A set of virtual CPUs.
pub type VCpuSet = ax_cpumask::CpuMask<MAX_VCPU_NUM>;

/// Host virtual address.
pub type HostVirtAddr = VirtAddr;

/// Host physical address.
pub type HostPhysAddr = PhysAddr;

/// Architecture-specific nested paging configuration selected by AxVM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NestedPagingConfig {
    /// Root physical address of the nested page table.
    pub root_paddr: HostPhysAddr,
    /// Number of page-table levels.
    pub levels: usize,
    /// Guest physical address width in bits.
    pub gpa_bits: usize,
    /// Architecture-specific hardware mode encoding.
    pub mode: usize,
}

impl NestedPagingConfig {
    /// Creates a nested paging configuration.
    pub const fn new(
        root_paddr: HostPhysAddr,
        levels: usize,
        gpa_bits: usize,
        mode: usize,
    ) -> Self {
        Self {
            root_paddr,
            levels,
            gpa_bits,
            mode,
        }
    }
}

def_usize_addr! {
    /// Guest virtual address.
    pub type GuestVirtAddr;

    /// Guest physical address.
    pub type GuestPhysAddr;
}

def_usize_addr_formatter! {
    GuestVirtAddr = "GVA:{}";
    GuestPhysAddr = "GPA:{}";
}

/// Guest virtual address range.
pub type GuestVirtAddrRange = AddrRange<GuestVirtAddr>;

/// Guest physical address range.
pub type GuestPhysAddrRange = AddrRange<GuestPhysAddr>;

/// Host physical address range.
pub type PhysAddrRange = AddrRange<PhysAddr>;

/// The width of a guest bus access.
///
/// The term "word" follows the x86 convention and means 16 bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AccessWidth {
    /// 8-bit access.
    Byte,
    /// 16-bit access.
    Word,
    /// 32-bit access.
    Dword,
    /// 64-bit access.
    Qword,
}

impl TryFrom<usize> for AccessWidth {
    type Error = ();

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Byte),
            2 => Ok(Self::Word),
            4 => Ok(Self::Dword),
            8 => Ok(Self::Qword),
            _ => Err(()),
        }
    }
}

impl From<AccessWidth> for usize {
    fn from(width: AccessWidth) -> usize {
        match width {
            AccessWidth::Byte => 1,
            AccessWidth::Word => 2,
            AccessWidth::Dword => 4,
            AccessWidth::Qword => 8,
        }
    }
}

impl AccessWidth {
    /// Returns the size of this access in bytes.
    pub fn size(&self) -> usize {
        (*self).into()
    }

    /// Returns the bit range covered by this access.
    pub fn bits_range(&self) -> core::ops::Range<usize> {
        match self {
            AccessWidth::Byte => 0..8,
            AccessWidth::Word => 0..16,
            AccessWidth::Dword => 0..32,
            AccessWidth::Qword => 0..64,
        }
    }
}

/// The port number of an x86 I/O operation.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Port(
    /// Raw 16-bit x86 I/O port number.
    pub u16,
);

impl Port {
    /// Creates a new [`Port`].
    pub const fn new(port: u16) -> Self {
        Self(port)
    }

    /// Returns the raw port number.
    pub const fn number(&self) -> u16 {
        self.0
    }
}

impl LowerHex for Port {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "Port({:#x})", self.0)
    }
}

impl UpperHex for Port {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "Port({:#X})", self.0)
    }
}

impl Debug for Port {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "Port({})", self.0)
    }
}

/// A system register address.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct SysRegAddr(
    /// Raw system-register identifier, such as an x86 MSR number or AArch64 encoding.
    pub usize,
);

impl SysRegAddr {
    /// Creates a new [`SysRegAddr`].
    pub const fn new(addr: usize) -> Self {
        Self(addr)
    }

    /// Returns the raw register address.
    pub const fn addr(&self) -> usize {
        self.0
    }
}

impl From<usize> for SysRegAddr {
    fn from(value: usize) -> Self {
        Self(value)
    }
}

impl LowerHex for SysRegAddr {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "SysRegAddr({:#x})", self.0)
    }
}

impl UpperHex for SysRegAddr {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "SysRegAddr({:#X})", self.0)
    }
}

impl Debug for SysRegAddr {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "SysRegAddr({})", self.0)
    }
}

/// Information about a nested guest page-table fault.
#[derive(Debug)]
pub struct NestedPageFaultInfo {
    /// Access type that caused the nested page fault.
    pub access_flags: MappingFlags,
    /// Guest physical address that caused the nested page fault.
    pub fault_guest_paddr: GuestPhysAddr,
}

/// Legacy/common normalized VM event.
///
/// New AxVM architecture backends should expose their raw VM-exit type through
/// [`VmArchVcpuOps::Exit`] and handle it inside their `axvm::arch` module.
/// This enum remains for compatibility and as a transitional normalized event
/// shape for backends that have not split out an architecture-owned exit enum.
#[non_exhaustive]
#[derive(Debug)]
pub enum VmExit {
    /// A guest instruction triggered a hypercall to the hypervisor.
    Hypercall {
        /// Hypercall number.
        nr: u64,
        /// Hypercall arguments.
        args: [u64; 6],
    },
    /// The guest performed an MMIO read.
    MmioRead {
        /// Guest physical address being read.
        addr: GuestPhysAddr,
        /// Access width.
        width: AccessWidth,
        /// Destination guest register.
        reg: usize,
        /// Destination register width.
        reg_width: AccessWidth,
        /// Whether the value should be sign-extended.
        signed_ext: bool,
    },
    /// The guest performed an MMIO write.
    MmioWrite {
        /// Guest physical address being written.
        addr: GuestPhysAddr,
        /// Access width.
        width: AccessWidth,
        /// Value written by the guest.
        data: u64,
    },
    /// The guest performed a system register read.
    SysRegRead {
        /// System register address.
        addr: SysRegAddr,
        /// Destination guest register.
        reg: usize,
    },
    /// The guest performed a system register write.
    SysRegWrite {
        /// System register address.
        addr: SysRegAddr,
        /// Value written by the guest.
        value: u64,
    },
    /// The guest performed an x86 port I/O read.
    IoRead {
        /// Port number.
        port: Port,
        /// Access width.
        width: AccessWidth,
    },
    /// The guest performed an x86 port I/O write.
    IoWrite {
        /// Port number.
        port: Port,
        /// Access width.
        width: AccessWidth,
        /// Value written by the guest.
        data: u64,
    },
    /// An external interrupt was delivered to the vCPU.
    ExternalInterrupt {
        /// Interrupt vector number.
        vector: u64,
    },
    /// A nested page fault occurred during guest execution.
    NestedPageFault {
        /// Guest physical address that caused the fault.
        addr: GuestPhysAddr,
        /// Access type that caused the fault.
        access_flags: MappingFlags,
    },
    /// The guest halted.
    Halt,
    /// The guest reached an idle instruction.
    Idle,
    /// The guest requested secondary CPU startup.
    CpuUp {
        /// Target CPU identifier in the architecture namespace.
        target_cpu: u64,
        /// Secondary entry point.
        entry_point: GuestPhysAddr,
        /// Secondary boot argument.
        arg: u64,
    },
    /// The guest powered down one vCPU.
    CpuDown {
        /// Architecture power-state payload.
        _state: u64,
    },
    /// The guest requested VM shutdown.
    SystemDown,
    /// No VMM action is required.
    Nothing,
    /// Hardware virtualization preemption timer expired.
    PreemptionTimer,
    /// The guest completed interrupt service with EOI.
    InterruptEnd {
        /// EOI vector, when available.
        vector: Option<u8>,
    },
    /// VM entry failed.
    FailEntry {
        /// Architecture-specific failure code.
        hardware_entry_failure_reason: u64,
    },
    /// The guest requested an IPI.
    SendIPI {
        /// Target CPU identifier in the architecture namespace.
        target_cpu: u64,
        /// Auxiliary target selector.
        target_cpu_aux: u64,
        /// Whether to broadcast to all CPUs except the sender.
        send_to_all: bool,
        /// Whether to target the current vCPU.
        send_to_self: bool,
        /// IPI vector.
        vector: u64,
    },
}

/// Architecture-specific vCPU operations consumed by AxVM.
pub trait VmArchVcpuOps: Sized {
    /// Architecture-specific creation configuration.
    type CreateConfig;
    /// Architecture-specific setup configuration.
    type SetupConfig;
    /// Architecture-specific VM-exit type returned by [`Self::run`].
    type Exit: Debug;

    /// Creates a new architecture-specific vCPU.
    fn new(vm_id: VMId, vcpu_id: VCpuId, config: Self::CreateConfig) -> VmBackendResult<Self>;

    /// Returns the guest-visible MPIDR encoded in a vCPU create config, if any.
    fn guest_mpidr_from_create_config(_config: &Self::CreateConfig) -> Option<u64> {
        None
    }

    /// Sets the guest entry point.
    fn set_entry(&mut self, entry: GuestPhysAddr) -> VmBackendResult;
    /// Sets the nested page table selected by AxVM.
    fn set_nested_page_table(&mut self, config: NestedPagingConfig) -> VmBackendResult;
    /// Completes architecture-specific setup.
    fn setup(&mut self, config: Self::SetupConfig) -> VmBackendResult;
    /// Runs the vCPU until an architecture-specific VM exit.
    ///
    /// The caller pins the backend and masks local IRQs across this call. Guest
    /// execution must still allow host interrupts to force an exit independently
    /// of the guest interrupt mask. Before returning, restore the host trap
    /// environment and complete any acknowledged host IRQ on this CPU (or
    /// transfer its token to the interrupt controller's retained route). Leave
    /// unacknowledged sources pending for normal host IRQ entry when the caller
    /// restores IRQs. The returned exit must not require replaying a host IRQ
    /// snapshot after the backend is unloaded.
    fn run(&mut self) -> VmBackendResult<Self::Exit>;

    /// Runs a backend that may consume a local exit and enter the guest again.
    ///
    /// Each extra entry requires a fresh successful admission check. All
    /// entries share the caller's pin, IRQ mask and guest-mode publication.
    fn run_with_reentry(
        &mut self,
        _can_reenter: impl FnMut() -> bool,
    ) -> VmBackendResult<Self::Exit> {
        self.run()
    }

    /// Binds the vCPU to the current physical CPU.
    fn bind(&mut self) -> VmBackendResult;
    /// Unbinds the vCPU from the current physical CPU.
    fn unbind(&mut self) -> VmBackendResult;
    /// Sets a general-purpose register.
    fn set_gpr(&mut self, reg: usize, val: usize);
    /// Decodes an architecture-specific memory fault as a legacy normalized
    /// MMIO event when possible.
    ///
    /// This is kept as a transition helper for backends that still route
    /// device faults through [`VmExit`]. New raw vCPU exits should use
    /// [`Self::Exit`] and be handled in the architecture-local AxVM adapter.
    fn decode_mmio_fault(
        &mut self,
        _fault_addr: GuestPhysAddr,
        _access_flags: MappingFlags,
    ) -> Option<VmExit> {
        None
    }
    /// Injects an interrupt into the vCPU.
    fn inject_interrupt(&mut self, vector: usize) -> VmBackendResult;
    /// Injects an interrupt with trigger-mode metadata.
    ///
    /// The compatibility default delegates edge-triggered interrupts to
    /// [`Self::inject_interrupt`]. Backends must override this method to
    /// support level-triggered injection.
    fn inject_interrupt_with_trigger(
        &mut self,
        vector: usize,
        trigger: InterruptTriggerMode,
    ) -> VmBackendResult {
        match trigger {
            InterruptTriggerMode::EdgeTriggered => self.inject_interrupt(vector),
            InterruptTriggerMode::LevelTriggered => Err(VmBackendError::Unsupported),
        }
    }
    /// Processes a guest EOI and returns an external EOI vector when needed.
    fn handle_eoi(&mut self) -> Option<u8> {
        None
    }
    /// Sets the guest return value.
    fn set_return_value(&mut self, val: usize);
}

/// Architecture-specific per-CPU virtualization state consumed by AxVM.
pub trait VmArchPerCpuOps: Sized {
    /// Creates a new per-CPU state.
    fn new(cpu_id: usize) -> VmBackendResult<Self>;
    /// Whether virtualization is enabled on the current CPU.
    fn is_enabled(&self) -> bool;
    /// Enables virtualization on the current CPU.
    fn hardware_enable(&mut self) -> VmBackendResult;
    /// Disables virtualization on the current CPU.
    fn hardware_disable(&mut self) -> VmBackendResult;
    /// Returns the max guest page table levels supported by this architecture.
    fn max_guest_page_table_levels(&self) -> usize {
        4
    }
    /// Returns the guest physical address width supported by this CPU.
    fn guest_phys_addr_bits(&self) -> usize {
        match self.max_guest_page_table_levels() {
            0..=3 => 39,
            _ => 48,
        }
    }
    /// Returns the architectural counter frequency recorded on this CPU.
    ///
    /// Architectures without an ARM-style shared counter return `None`.
    fn timer_frequency_hz(&self) -> Option<u64> {
        None
    }
}

/// Execution state of an AxVM-owned vCPU wrapper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmVcpuState {
    /// Invalid state.
    Invalid  = 0,
    /// Initial state after vCPU creation.
    Created  = 1,
    /// vCPU is initialized and free.
    Free     = 2,
    /// vCPU is bound and ready to run.
    Ready    = 3,
    /// vCPU is currently running.
    Running  = 4,
    /// vCPU is blocked.
    Blocked  = 5,
    /// vCPU is reserved by PSCI CPU_ON and not yet runnable.
    Starting = 6,
}

/// A part of `AxVMConfig`, which represents guest VM type.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum VMType {
    /// Host VM, used for boot from Linux like Jailhouse do, named "type1.5".
    VMTHostVM = 0,
    /// Guest RTOS, generally a simple guest OS with most of the resource passthrough.
    #[default]
    VMTRTOS   = 1,
    /// Guest Linux, generally a full-featured guest OS with complicated device emulation requirements.
    VMTLinux  = 2,
}

impl From<usize> for VMType {
    fn from(value: usize) -> Self {
        match value {
            0 => Self::VMTHostVM,
            1 => Self::VMTRTOS,
            2 => Self::VMTLinux,
            _ => Self::default(),
        }
    }
}

impl From<VMType> for usize {
    fn from(value: VMType) -> Self {
        value as usize
    }
}

/// Identifier of one named RAM region a platform owner can assign.
///
/// The name carries no address and proves nothing by itself: a platform
/// provider must recognize the name and sign a lease for the bytes behind it
/// before any guest can reach them.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RamRegionId(String);

impl RamRegionId {
    /// Wraps a provider-recognized region name.
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    /// Returns the region name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Placement constraints for one guest RAM allocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageConstraints {
    alignment: usize,
    physical_range: Option<PhysAddrRange>,
}

impl PageConstraints {
    /// Builds constraints from a byte alignment and an optional half-open range.
    pub const fn new(alignment: usize, physical_range: Option<PhysAddrRange>) -> Self {
        Self {
            alignment,
            physical_range,
        }
    }

    /// Builds constraints from raw half-open bounds.
    ///
    /// The bounds are kept as given; a malformed range is rejected when the
    /// request that carries them is validated.
    pub fn from_bounds(alignment: usize, physical_range: Option<(usize, usize)>) -> Self {
        Self {
            alignment,
            physical_range: physical_range.map(|(start, end)| PhysAddrRange {
                start: PhysAddr::from_usize(start),
                end: PhysAddr::from_usize(end),
            }),
        }
    }

    /// Required byte alignment of the allocation.
    pub const fn alignment(&self) -> usize {
        self.alignment
    }

    /// Half-open host physical range the whole allocation must fit in.
    pub const fn physical_range(&self) -> Option<PhysAddrRange> {
        self.physical_range
    }
}

/// Where the host bytes of one guest RAM region come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RamSource {
    /// The host provider allocates the bytes that satisfy these constraints.
    Allocate {
        /// Placement the provider must satisfy.
        constraints: PageConstraints,
    },
    /// A platform owner assigns bytes behind a named region.
    ///
    /// The name alone is not authorization evidence. Until a real provider
    /// signs a lease for it, a request in this form is rejected instead of
    /// being mapped.
    Assigned {
        /// Provider-recognized region name.
        region: RamRegionId,
    },
}

/// Where the guest physical address of one RAM region comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestPlacement {
    /// The guest physical address is configured.
    Fixed(
        /// Configured guest physical address of the region's first byte.
        GuestPhysAddr,
    ),
    /// The guest physical address is the host physical address the provider
    /// really served, never an address derived from the host virtual view.
    Identity,
}

/// Permissions one guest RAM region grants to the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestPermissions {
    read: bool,
    write: bool,
    execute: bool,
}

impl GuestPermissions {
    /// Builds one permission set.
    pub const fn new(read: bool, write: bool, execute: bool) -> Self {
        Self {
            read,
            write,
            execute,
        }
    }

    /// Read, write and execute, the configured default.
    pub const fn read_write_execute() -> Self {
        Self::new(true, true, true)
    }

    /// Whether the guest may read the region.
    pub const fn read(&self) -> bool {
        self.read
    }

    /// Whether the guest may write the region.
    pub const fn write(&self) -> bool {
        self.write
    }

    /// Whether the guest may execute from the region.
    pub const fn execute(&self) -> bool {
        self.execute
    }
}

impl Default for GuestPermissions {
    fn default() -> Self {
        Self::read_write_execute()
    }
}

/// CPU access contract for a guest RAM allocation while the guest runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GuestRamAccess {
    /// A trusted guest shares write-back RAM with host software devices.
    #[default]
    HostShared,
    /// The guest controls cache attributes after the host withdraws its mapping.
    GuestExclusive,
}

/// One guest RAM region described by source and placement, which stay
/// orthogonal: an allocation may be placed at a configured GPA, and an assigned
/// region may be identity placed, without either choice implying the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestRamRequest {
    access: GuestRamAccess,
    size: NonZeroUsize,
    source: RamSource,
    placement: GuestPlacement,
    permissions: GuestPermissions,
}

impl GuestRamRequest {
    /// Requests ordinary read/write/execute RAM at a fixed guest address.
    pub fn fixed(gpa: usize, size: usize) -> Result<Self, GuestRamRequestError> {
        Self::try_new(
            NonZeroUsize::new(size).ok_or(GuestRamRequestError::EmptyRegion)?,
            RamSource::Allocate {
                constraints: PageConstraints::new(0x20_0000, None),
            },
            GuestPlacement::Fixed(gpa.into()),
            GuestPermissions::default(),
        )
    }

    /// Returns a fixed guest interval. Construction already checked its end.
    pub fn fixed_range(&self) -> Option<(u64, u64)> {
        let start = self.fixed_gpa()?.as_usize();
        Some((start as u64, (start + self.size_bytes()) as u64))
    }

    /// Validates and builds one guest RAM request.
    ///
    /// An allocation must name a page alignment and a non-empty half-open range
    /// wide enough for the request, and an assigned region must name a
    /// non-empty region. A fixed placement must not overflow its address, and a
    /// permission set must grant at least one access.
    pub fn try_new(
        size: NonZeroUsize,
        source: RamSource,
        placement: GuestPlacement,
        permissions: GuestPermissions,
    ) -> Result<Self, GuestRamRequestError> {
        const PAGE_SIZE: usize = 4096;

        match &source {
            RamSource::Allocate { constraints } => {
                let alignment = constraints.alignment();
                if alignment == 0 {
                    return Err(GuestRamRequestError::ZeroAlignment);
                }
                if !alignment.is_power_of_two() {
                    return Err(GuestRamRequestError::AlignmentNotPowerOfTwo);
                }
                if alignment < PAGE_SIZE {
                    return Err(GuestRamRequestError::AlignmentBelowPage);
                }
                if let Some(range) = constraints.physical_range() {
                    if range.start >= range.end {
                        return Err(GuestRamRequestError::EmptyPhysicalRange);
                    }
                    if !range.start.as_usize().is_multiple_of(PAGE_SIZE)
                        || !range.end.as_usize().is_multiple_of(PAGE_SIZE)
                    {
                        return Err(GuestRamRequestError::PhysicalRangeNotPageAligned);
                    }
                    if range.end.as_usize() - range.start.as_usize() < size.get() {
                        return Err(GuestRamRequestError::PhysicalRangeTooSmall);
                    }
                }
            }
            RamSource::Assigned { region } => {
                if region.as_str().is_empty() {
                    return Err(GuestRamRequestError::EmptyRegionId);
                }
            }
        }

        if let GuestPlacement::Fixed(gpa) = placement
            && gpa.as_usize().checked_add(size.get()).is_none()
        {
            return Err(GuestRamRequestError::FixedAddressOverflow);
        }

        if !permissions.read() && !permissions.write() && !permissions.execute() {
            return Err(GuestRamRequestError::NoPermission);
        }

        Ok(Self {
            size,
            source,
            placement,
            permissions,
            access: GuestRamAccess::HostShared,
        })
    }

    /// Selects the required access contract independently of physical placement.
    #[must_use]
    pub const fn with_access(mut self, access: GuestRamAccess) -> Self {
        self.access = access;
        self
    }

    /// Contract the host must establish before admitting a vCPU.
    pub const fn access(&self) -> GuestRamAccess {
        self.access
    }

    /// Bytes the guest sees for this region.
    pub const fn size_bytes(&self) -> usize {
        self.size.get()
    }

    /// Configured size.
    pub const fn size(&self) -> NonZeroUsize {
        self.size
    }

    /// Where the host bytes come from.
    pub const fn source(&self) -> &RamSource {
        &self.source
    }

    /// Where the guest physical address comes from.
    pub const fn placement(&self) -> GuestPlacement {
        self.placement
    }

    /// Configured GPA of a fixed placement.
    pub const fn fixed_gpa(&self) -> Option<GuestPhysAddr> {
        match self.placement {
            GuestPlacement::Fixed(gpa) => Some(gpa),
            GuestPlacement::Identity => None,
        }
    }

    /// Permissions granted to the guest.
    pub const fn permissions(&self) -> GuestPermissions {
        self.permissions
    }
}

/// Rejection reason of one guest RAM request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestRamRequestError {
    /// The region contains no bytes.
    EmptyRegion,
    /// Allocation alignment is zero.
    ZeroAlignment,
    /// Allocation alignment is not a power of two.
    AlignmentNotPowerOfTwo,
    /// Allocation alignment is smaller than one base page.
    AlignmentBelowPage,
    /// The physical range is empty or inverted.
    EmptyPhysicalRange,
    /// A physical range bound is not page aligned.
    PhysicalRangeNotPageAligned,
    /// The physical range is narrower than the request.
    PhysicalRangeTooSmall,
    /// The assigned region name is empty.
    EmptyRegionId,
    /// A fixed placement overflows the address space.
    FixedAddressOverflow,
    /// The request grants no access at all.
    NoPermission,
}

impl core::fmt::Display for GuestRamRequestError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> core::fmt::Result {
        let text = match self {
            Self::EmptyRegion => "guest RAM size must be non-zero",
            Self::ZeroAlignment => "guest RAM alignment must not be zero",
            Self::AlignmentNotPowerOfTwo => "guest RAM alignment must be a power of two",
            Self::AlignmentBelowPage => "guest RAM alignment must cover at least one base page",
            Self::EmptyPhysicalRange => "guest RAM physical range must not be empty",
            Self::PhysicalRangeNotPageAligned => {
                "guest RAM physical range bounds must be page aligned"
            }
            Self::PhysicalRangeTooSmall => {
                "guest RAM physical range is narrower than the requested size"
            }
            Self::EmptyRegionId => "assigned guest RAM requires a non-empty region name",
            Self::FixedAddressOverflow => "fixed guest RAM address overflows the address space",
            Self::NoPermission => "guest RAM must grant at least one access",
        };
        formatter.write_str(text)
    }
}

/// One host-firmware device assignment normalized before VM planning.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HostDeviceAssignment {
    /// Stable firmware path or architecture-owned assignment name.
    pub name: String,
    /// The base GPA (Guest Physical Address) of the device.
    pub base_gpa: usize,
    /// The base HPA (Host Physical Address) of the device.
    pub base_hpa: usize,
    /// The address length of the device.
    pub length: usize,
}

/// One architecture-owned host address assignment without a firmware node.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HostAddressAssignment {
    /// The base GPA (Guest Physical Address).
    pub base_gpa: usize,
    /// The address length.
    pub length: usize,
}

/// A guest physical address range reserved from default passthrough mapping.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReservedAddressConfig {
    /// The base GPA (Guest Physical Address).
    pub base_gpa: usize,
    /// The address length.
    pub length: usize,
}

/// One architecture-owned host I/O port assignment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HostPortAssignment {
    /// The first host I/O port number.
    pub base: u16,
    /// The number of ports in this range.
    pub length: u16,
}

/// Describes how a guest VM should enter its boot image.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum VMBootProtocol {
    /// Enter the configured kernel entry directly without a firmware image.
    #[default]
    Direct,
    /// Use the legacy x86 axvm-bios/multiboot trampoline.
    Multiboot,
    /// Load an external UEFI firmware image and enter it without multiboot patching.
    Uefi,
}
