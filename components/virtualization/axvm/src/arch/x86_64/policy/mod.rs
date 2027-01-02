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

//! AxVM-owned x86 guest boot, event, device and instruction-emulation policy.

use std::vec::Vec;

pub use ax_cpu::virtualization::{ControlMemory, GuestXstate, VcpuControlMemory};

mod decode;
mod pending_event;
mod port_io;
mod runtime;
mod types;

pub use decode::X86ByteRegister;
pub use port_io::{X86PortIoDirection, X86PortIoStringExit};
pub use runtime::{
    X86NestedPagingFormat, X86Vcpu, apic_access_page_addr, apic_access_page_gpa,
    initialize_hardware_support, requires_apic_access_page, selected_nested_paging_format,
};
pub use types::{
    X86AccessFlags, X86AccessWidth, X86EntryFailure, X86GuestPhysAddr, X86GuestVirtAddr,
    X86HostPhysAddr, X86HostVirtAddr, X86MsrAddr, X86NestedPageFaultInfo, X86NestedPagingConfig,
    X86Port, X86VcpuError, X86VcpuResult, X86VmExit,
};

macro_rules! x86_err {
    ($kind:ident) => {
        Err($crate::arch::x86_64::policy::X86VcpuError::$kind)
    };
    ($kind:ident, $msg:expr) => {{
        let _ = &$msg;
        Err($crate::arch::x86_64::policy::X86VcpuError::$kind)
    }};
}

macro_rules! x86_err_type {
    ($kind:ident) => {
        $crate::arch::x86_64::policy::X86VcpuError::$kind
    };
    ($kind:ident, $msg:expr) => {{
        let _ = &$msg;
        $crate::arch::x86_64::policy::X86VcpuError::$kind
    }};
}

/// Maximum number of guest I/O port ranges trapped for one vCPU.
pub const X86_MAX_INTERCEPTED_PORT_RANGES: usize = 16;

/// Guest physical base address of the architectural local APIC window.
pub const X86_LOCAL_APIC_GPA: usize = 0xfee0_0000;

/// Size of the architectural local APIC window.
pub const X86_LOCAL_APIC_SIZE: usize = 0x1000;

/// x86 vCPU creation configuration.
#[derive(Clone, Debug)]
pub struct X86VcpuCreateConfig<R> {
    /// Run-scoped interrupt and timer port owned by this vCPU backend.
    pub runtime: R,
}

impl<R> X86VcpuCreateConfig<R> {
    pub const fn new(runtime: R) -> Self {
        Self { runtime }
    }
}

/// Guest I/O port range that should trap and be handled by the VMM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct X86InterceptedPortRange {
    /// First port in the range.
    pub base: u16,
    /// Number of ports in the range.
    pub length: u16,
}

/// Guest MMIO range that should trap and be routed through the VMM's resolved
/// device runtime instead of the stage-2 page-fault path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X86InterceptedMmioRange {
    /// First guest physical address in the range.
    pub base: X86GuestPhysAddr,
    /// Number of bytes in the range.
    pub size: usize,
}

impl X86InterceptedMmioRange {
    /// Returns whether `addr` falls inside this range.
    pub const fn contains(self, addr: X86GuestPhysAddr) -> bool {
        let base = self.base.as_usize();
        let addr = addr.as_usize();
        addr >= base && addr - base < self.size
    }
}

/// Guest RAM region backing for x86 vCPU helpers.
#[derive(Clone, Copy, Debug)]
pub struct X86GuestMemoryRegion {
    /// Guest physical start address.
    pub gpa: X86GuestPhysAddr,
    /// Host virtual start address backing the guest memory.
    pub hva: X86HostVirtAddr,
    /// Region size in bytes.
    pub size: usize,
}

/// x86 vCPU setup configuration.
#[derive(Clone, Debug)]
pub struct X86VcpuSetupConfig {
    /// I/O port ranges routed through the VM's resolved device runtime.
    pub intercepted_ports: [Option<X86InterceptedPortRange>; X86_MAX_INTERCEPTED_PORT_RANGES],
    /// MMIO ranges routed through the VM's resolved device runtime.
    pub intercepted_mmio: Vec<X86InterceptedMmioRange>,
    /// Guest RAM regions used by the VMX instruction decoder to read guest bytes.
    pub guest_memory_regions: Vec<X86GuestMemoryRegion>,
}

impl Default for X86VcpuSetupConfig {
    fn default() -> Self {
        Self {
            intercepted_ports: [None; X86_MAX_INTERCEPTED_PORT_RANGES],
            intercepted_mmio: Vec::new(),
            guest_memory_regions: Vec::new(),
        }
    }
}

impl X86VcpuSetupConfig {
    /// Adds one device-owned I/O port range to the vCPU intercept list.
    pub fn add_intercepted_port_range(&mut self, base: u16, length: u16) -> X86VcpuResult {
        if length == 0 {
            return Err(X86VcpuError::InvalidInput);
        }
        if base.checked_add(length - 1).is_none() {
            return Err(X86VcpuError::InvalidInput);
        }

        let range = X86InterceptedPortRange { base, length };
        if self.intercepted_ports.contains(&Some(range)) {
            return Ok(());
        }

        if let Some(slot) = self
            .intercepted_ports
            .iter_mut()
            .find(|slot| slot.is_none())
        {
            *slot = Some(range);
            return Ok(());
        }

        Err(X86VcpuError::NoMemory)
    }

    /// Iterates over device-owned I/O port ranges.
    pub fn intercepted_port_ranges(&self) -> impl Iterator<Item = X86InterceptedPortRange> + '_ {
        self.intercepted_ports.iter().filter_map(|range| *range)
    }

    /// Adds one device-owned MMIO range to the vCPU decode allow-list.
    pub fn add_intercepted_mmio_range(
        &mut self,
        base: X86GuestPhysAddr,
        size: usize,
    ) -> X86VcpuResult {
        if size == 0 {
            return Err(X86VcpuError::InvalidInput);
        }
        if base.as_usize().checked_add(size - 1).is_none() {
            return Err(X86VcpuError::InvalidInput);
        }

        let range = X86InterceptedMmioRange { base, size };
        if self.intercepted_mmio.contains(&range) {
            return Ok(());
        }

        self.intercepted_mmio.push(range);
        Ok(())
    }
}

pub mod host;
pub use host::X86HostOps;
fn read_host_msr(register: ax_cpu::registers::Msr) -> u64 {
    // SAFETY: VMX/SVM policy calls this only after selecting the supported
    // backend, for its implemented control MSRs on the bound privileged CPU.
    unsafe { register.read() }
}

const X86_RESET_VECTOR_GPA: usize = 0xffff_fff0;
const X86_RESET_CS_SELECTOR: u16 = 0xf000;
const X86_RESET_CS_BASE: usize = 0xffff_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct X86RealModeEntryState {
    pub(crate) cs_selector: u16,
    pub(crate) cs_base: usize,
    pub(crate) rip: usize,
}

pub(crate) fn x86_real_mode_entry_state(entry: X86GuestPhysAddr) -> X86RealModeEntryState {
    if entry.as_usize() == X86_RESET_VECTOR_GPA {
        return X86RealModeEntryState {
            cs_selector: X86_RESET_CS_SELECTOR,
            cs_base: X86_RESET_CS_BASE,
            rip: X86_RESET_VECTOR_GPA - X86_RESET_CS_BASE,
        };
    }

    X86RealModeEntryState {
        cs_selector: 0,
        cs_base: 0,
        rip: entry.as_usize(),
    }
}

mod svm;
mod vmx;

pub use ax_cpu::registers::GeneralRegisters;

pub(crate) fn host_tsc_frequency_mhz<H: X86HostOps>() -> Option<u32> {
    u32::try_from(host::nanos_to_ticks::<H>(1_000))
        .ok()
        .filter(|&freq| freq > 0)
}

fn walk_guest_page_table_4level(
    cr3: u64,
    gva: usize,
    mut read: impl FnMut(usize) -> X86VcpuResult<u64>,
) -> X86VcpuResult<X86GuestPhysAddr> {
    // Both AxVM backends use all 52 physical address bits in a guest PTE.
    ax_cpu::virtualization::translate_guest_4level(cr3, gva as u64, 52, |gpa| read(gpa as usize))?
        .map(|gpa| X86GuestPhysAddr::from(gpa as usize))
        .ok_or(X86VcpuError::InvalidInput)
}

#[cfg(test)]
mod tests {
    use ax_cpu::virtualization::translate_guest_4level;

    use super::*;

    // A high-half address with distinct indexes at each level.
    const GVA: u64 = 0xffff_8080_8060_4567;

    fn walk(entries: &[u64], bits: u32) -> Result<Option<u64>, u64> {
        translate_guest_4level(0x1018, GVA, bits, |gpa| {
            let index = match gpa {
                0x1808 => 0,
                0x2010 => 1,
                0x3018 => 2,
                0x4020 => 3,
                _ => return Err(gpa),
            };
            entries.get(index).copied().ok_or(gpa)
        })
    }

    #[test]
    fn guest_walk_preserves_4k_frame_and_excludes_large_page_pat() {
        // Bit 7 selects PAT on a 4 KiB page. On larger pages PAT moves to bit 12.
        assert_eq!(
            walk(&[0x2001, 0x3001, 0x4001, 0x9081], 36),
            Ok(Some(0x9567))
        );
        for pat in [0, 1 << 12] {
            assert_eq!(
                walk(&[0x2001, 0x3001, 0x0080_0081 | pat], 36),
                Ok(Some(0x0080_4567))
            );
            assert_eq!(
                walk(&[0x2001, 0x4000_0081 | pat], 36),
                Ok(Some(0x4060_4567))
            );
        }
        let high = (1 << 63) | (1 << 40) | 0x81; // NX is not part of the frame.
        let gpa = walk_guest_page_table_4level(0x1000, GVA as usize, |addr| match addr {
            0x1808 => Ok(0x2001),
            0x2010 => Ok(high),
            _ => Err(X86VcpuError::InvalidInput),
        })
        .unwrap();
        assert_eq!(gpa.as_usize(), (1 << 40) | 0x0060_4567);
        assert_eq!(walk(&[0x2001, high], 36), Ok(None));
    }

    #[test]
    fn guest_walk_distinguishes_invalid_mapping_from_read_error() {
        assert_eq!(walk(&[0x2000], 36), Ok(None)); // Not present.
        assert_eq!(walk(&[0x2081], 36), Ok(None)); // PS in PML4.
        assert_eq!(walk(&[0x2001, 0x2081], 36), Ok(None)); // Reserved bit 13.
        assert_eq!(walk(&[0x2001, 0x3001, 0x2081], 36), Ok(None));
        assert_eq!(walk(&[0x2001, (1 << 36) | 1], 36), Ok(None));
        assert_eq!(walk(&[0x2001], 36), Err(0x2010));
        for (root, va) in [(1 << 36, GVA), (0x1000, 1 << 47)] {
            assert_eq!(translate_guest_4level(root, va, 36, Err), Ok(None));
        }
    }

    #[test]
    fn real_mode_entry_keeps_normal_entry_flat() {
        assert_eq!(
            x86_real_mode_entry_state(X86GuestPhysAddr::from(0x8000)),
            X86RealModeEntryState {
                cs_selector: 0,
                cs_base: 0,
                rip: 0x8000,
            }
        );
    }

    #[test]
    fn real_mode_entry_maps_reset_vector_to_reset_cs_state() {
        assert_eq!(
            x86_real_mode_entry_state(X86GuestPhysAddr::from(0xffff_fff0)),
            X86RealModeEntryState {
                cs_selector: 0xf000,
                cs_base: 0xffff_0000,
                rip: 0xfff0,
            }
        );
    }

    #[test]
    fn setup_config_records_intercepted_port_ranges() {
        let mut config = X86VcpuSetupConfig::default();

        config.add_intercepted_port_range(0x6000, 0x80).unwrap();
        config.add_intercepted_port_range(0x6000, 0x80).unwrap();

        let ranges = config
            .intercepted_port_ranges()
            .collect::<std::vec::Vec<_>>();
        assert_eq!(
            ranges,
            std::vec![X86InterceptedPortRange {
                base: 0x6000,
                length: 0x80
            }]
        );
    }

    #[test]
    fn setup_config_rejects_invalid_or_excess_intercepted_port_ranges() {
        let mut config = X86VcpuSetupConfig::default();

        assert!(config.add_intercepted_port_range(0x6000, 0).is_err());
        assert!(config.add_intercepted_port_range(0xfff0, 0x20).is_err());

        for index in 0..X86_MAX_INTERCEPTED_PORT_RANGES {
            config
                .add_intercepted_port_range((0x1000 + index * 0x10) as u16, 1)
                .unwrap();
        }
        assert!(config.add_intercepted_port_range(0x3000, 1).is_err());
    }

    #[test]
    fn setup_config_records_intercepted_mmio_ranges() {
        let mut config = X86VcpuSetupConfig::default();
        let base = X86GuestPhysAddr::from_usize(0x8000_0000);

        config.add_intercepted_mmio_range(base, 0x1000).unwrap();
        config.add_intercepted_mmio_range(base, 0x1000).unwrap();

        let ranges = config.intercepted_mmio;
        assert_eq!(
            ranges,
            std::vec![X86InterceptedMmioRange { base, size: 0x1000 }]
        );
    }

    #[test]
    fn setup_config_rejects_invalid_intercepted_mmio_ranges() {
        let mut config = X86VcpuSetupConfig::default();

        assert!(
            config
                .add_intercepted_mmio_range(X86GuestPhysAddr::from_usize(0x8000_0000), 0)
                .is_err()
        );
        assert!(
            config
                .add_intercepted_mmio_range(X86GuestPhysAddr::from_usize(usize::MAX), 0x1000)
                .is_err()
        );
    }

    #[test]
    fn intercepted_mmio_range_contains_guest_physical_addresses() {
        let range = X86InterceptedMmioRange {
            base: X86GuestPhysAddr::from_usize(0x8000_0000),
            size: 0x1000,
        };

        assert!(range.contains(X86GuestPhysAddr::from_usize(0x8000_0000)));
        assert!(range.contains(X86GuestPhysAddr::from_usize(0x8000_0fff)));
        assert!(!range.contains(X86GuestPhysAddr::from_usize(0x7fff_ffff)));
        assert!(!range.contains(X86GuestPhysAddr::from_usize(0x8000_1000)));
    }
}
