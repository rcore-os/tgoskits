//! Sv32 descriptor physical-address representability on RV32.

use ax_cpu::paging::{DescriptorFlags, PageTableEntry, Pte};
use ax_memory_addr::PhysAddr;

const PHYSICAL_ADDRESS_BITS: u64 = 34;
const PPN_MASK: u64 = (1 << 22) - 1;

fn raw_descriptor(paddr: u64, flags: DescriptorFlags) -> u64 {
    assert!(paddr >> PHYSICAL_ADDRESS_BITS == 0);
    ((((paddr >> 12) & PPN_MASK) << 10) as u32 as u64) | u64::from(flags.bits())
}

pub fn run() -> crate::TestResult {
    let valid = PhysAddr::from_usize(0xffff_f000);
    let leaf = Pte::from_parts(
        valid,
        DescriptorFlags::V | DescriptorFlags::R | DescriptorFlags::W,
    );
    assert_eq!(leaf.paddr(false), valid);
    assert_eq!(leaf.paddr(true), valid);
    assert!(leaf.validate_paddr(false).is_ok());
    assert!(leaf.validate_paddr(true).is_ok());
    let table = Pte::from_parts(valid, DescriptorFlags::V);
    assert_eq!(table.paddr(true), valid);
    assert!(table.validate_paddr(true).is_ok());

    for paddr in [0x1_0000_0000u64, 0x3_ffff_f000u64] {
        for (flags, is_dir) in [
            (
                DescriptorFlags::V | DescriptorFlags::R | DescriptorFlags::W | DescriptorFlags::X,
                false,
            ),
            (DescriptorFlags::V, true),
        ] {
            let pte = Pte::from_bits(raw_descriptor(paddr, flags));
            assert!(pte.try_paddr(is_dir).is_none());
            assert!(pte.validate_paddr(is_dir).is_err());
            assert!(pte.validate_paddr(!is_dir).is_err());
        }
    }
    println!("sv32 physaddr contract OK");
    Ok(())
}
