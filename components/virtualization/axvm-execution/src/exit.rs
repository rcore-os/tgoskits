//! Owned exits shared by the x86 backends. No caller needs a live
//! hardware register or user address to interpret an exit after unbinding.

use axvm_types::{AccessWidth, GuestPhysAddr, MappingFlags, Port};

/// A memory-mapped device read and the guest register that receives the result.
#[derive(Clone, Copy, Debug)]
pub struct MmioReadExit {
    /// Guest physical address of the first byte to read.
    pub addr: GuestPhysAddr,
    /// Width of the device access, which may be narrower than the destination.
    pub width: AccessWidth,
    /// Index of the destination guest general-purpose register.
    pub reg: usize,
    /// Destination register width used to mask an unsigned result.
    pub reg_width: AccessWidth,
    /// Whether to sign-extend the value from the device access width.
    pub signed_ext: bool,
}

/// A guest write to a memory-mapped device.
#[derive(Clone, Copy, Debug)]
pub struct MmioWriteExit {
    /// Guest physical address of the first byte to write.
    pub addr: GuestPhysAddr,
    /// Width of the device write.
    pub width: AccessWidth,
    /// Guest value to write, with the payload in the low bits selected by `width`.
    pub data: u64,
}

/// A scalar x86 `IN` instruction awaiting a value from an I/O port.
#[derive(Clone, Copy, Debug)]
pub struct IoReadExit {
    /// 16-bit I/O port number selected by the guest.
    pub port: Port,
    /// Size of the port read (1, 2, or 4 bytes).
    pub width: AccessWidth,
}

/// A scalar x86 `OUT` instruction awaiting a write to an I/O port.
#[derive(Clone, Copy, Debug)]
pub struct IoWriteExit {
    /// 16-bit I/O port number selected by the guest.
    pub port: Port,
    /// Size of the port write (1, 2, or 4 bytes).
    pub width: AccessWidth,
    /// Value from the low `width` bytes of the guest accumulator.
    pub data: u64,
}

/// A guest access that faulted during second-stage address translation.
#[derive(Clone, Copy, Debug)]
pub struct NestedPageFaultExit {
    /// Guest physical address that triggered the fault.
    pub addr: GuestPhysAddr,
    /// Read, write, or execute access attempted by the guest.
    pub access_flags: MappingFlags,
}

/// A captured guest exit. The host handles devices after hardware retirement.
/// An I/O continuation advances the instruction only when service succeeds.
/// Architecture-specific operations retain their typed payload in `Arch`.
///
/// `F` preserves the backend's entry-failure details without prescribing a
/// vendor-specific recovery policy. Numeric reason codes remain the default.
#[derive(Debug)]
pub enum VmExit<A, F = usize> {
    /// The guest invoked a hypercall.
    Hypercall {
        /// Hypercall number supplied by the guest.
        nr: u64,
        /// Guest arguments in hypercall ABI order.
        args: [u64; 6],
    },
    /// The guest requested a scalar port read.
    PortIoRead {
        /// Port and operand width for the read.
        exit: IoReadExit,
        /// Guest instruction pointer to install on reentry only after the read succeeds.
        next_rip: u64,
    },
    /// The guest requested a scalar port write.
    PortIoWrite {
        /// Port, operand width, and value for the write.
        exit: IoWriteExit,
        /// Guest instruction pointer to install on reentry only after the write succeeds.
        next_rip: u64,
    },
    /// The guest requested a memory-mapped device read.
    MmioRead {
        /// Device access and register writeback information.
        exit: MmioReadExit,
        /// Guest instruction pointer to install on reentry only after the read succeeds.
        next_rip: u64,
    },
    /// The guest requested a memory-mapped device write.
    MmioWrite {
        /// Device address, access width, and value for the write.
        exit: MmioWriteExit,
        /// Guest instruction pointer to install on reentry only after the write succeeds.
        next_rip: u64,
    },
    /// Second-stage translation faulted at the reported guest physical address.
    NestedPageFault(NestedPageFaultExit),
    /// The preemption timer expired or the backend requested a timer poll.
    PreemptionTimer,
    /// The guest issued an end-of-interrupt notification, optionally identifying
    /// the vector whose completion must be propagated to the I/O APIC.
    InterruptEnd(Option<u8>),
    /// An interrupt caused an exit without a pending device completion.
    Interrupt,
    /// The guest halted this vCPU until a wakeup event.
    Halt,
    /// The guest entered a shutdown state and the host should stop the VM.
    Shutdown,
    /// Guest entry failed with the backend-specific reason in the payload.
    FailEntry(F),
    /// The backend needs no further exit handling before reentry.
    Nothing,
    /// A backend-specific exit with its typed payload, such as string I/O or MSR access.
    Arch(A),
}
