//! Owned exits shared by the x86 backends. No caller needs a live
//! hardware register or user address to interpret an exit after unbinding.

use axvm_types::{AccessWidth, GuestPhysAddr, MappingFlags, Port};

#[derive(Clone, Copy, Debug)]
pub struct MmioReadExit {
    pub addr: GuestPhysAddr,
    pub width: AccessWidth,
    pub reg: usize,
    pub reg_width: AccessWidth,
    pub signed_ext: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct MmioWriteExit {
    pub addr: GuestPhysAddr,
    pub width: AccessWidth,
    pub data: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct IoReadExit {
    pub port: Port,
    pub width: AccessWidth,
}

#[derive(Clone, Copy, Debug)]
pub struct IoWriteExit {
    pub port: Port,
    pub width: AccessWidth,
    pub data: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct NestedPageFaultExit {
    pub addr: GuestPhysAddr,
    pub access_flags: MappingFlags,
}

/// A captured guest exit. The host handles devices after hardware retirement.
/// An I/O continuation advances the instruction only when service succeeds.
/// Architecture-specific operations retain their typed payload in `Arch`.
#[derive(Debug)]
pub enum VmExit<A> {
    Hypercall { nr: u64, args: [u64; 6] },
    PortIoRead { exit: IoReadExit, next_rip: u64 },
    PortIoWrite { exit: IoWriteExit, next_rip: u64 },
    MmioRead { exit: MmioReadExit, next_rip: u64 },
    MmioWrite { exit: MmioWriteExit, next_rip: u64 },
    NestedPageFault(NestedPageFaultExit),
    PreemptionTimer,
    InterruptEnd(Option<u8>),
    Interrupt,
    Halt,
    Shutdown,
    FailEntry(usize),
    Nothing,
    Arch(A),
}
