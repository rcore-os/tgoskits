#![allow(dead_code)]

include!(concat!(env!("OUT_DIR"), "/defines.rs"));

pub const PABITS: usize = 48;

pub(super) const TO_PHYS_MASK: usize = (1 << PABITS) - 1;

/// DMW translation keeps only the low PALEN bits. The boot ABI can encode
/// at most PABITS of them, regardless of the page walker's VA width.
pub(crate) fn dmw_contains(physical: &core::ops::Range<usize>) -> bool {
    !physical.is_empty() && physical.end <= 1usize << loongArch64::cpu::get_palen().min(PABITS)
}

/// Check the full firmware alias before stripping its segment. An unknown
/// prefix must never turn an out-of-range resource into a low physical one.
pub(super) fn physical_alias(address: usize, size: usize) -> Option<usize> {
    match address & !TO_PHYS_MASK {
        0 | 0x2000_0000_0000_0000 | CSR_DMW0_BASE | CSR_DMW1_BASE | CSR_DMW2_BASE => {
            let start = to_phys(address);
            dmw_contains(&(start..start.checked_add(size)?)).then_some(start)
        }
        _ => None,
    }
}

pub const fn to_phys(addr: usize) -> usize {
    addr & TO_PHYS_MASK
}

pub const fn to_cache(addr: usize) -> usize {
    to_phys(addr) | CACHE_BASE
}

pub const fn to_uncache(addr: usize) -> usize {
    to_phys(addr) | UNCACHE_BASE
}

/// Returns the first page-table-backed kernel address for one CPU VA length.
///
/// LoongArch DMW addresses occupy XKPRANGE and bypass the page walker. Linux
/// therefore starts `vmalloc` from `0 - (1 << cpu_vabits)` in XKVRANGE rather
/// than from the cached DMW `PAGE_OFFSET`. Linux's `cpu_vabits` is the raw
/// CPUCFG index of the sign bit, while `loongArch64::cpu::get_valen()` returns
/// the address length and has already added one.
pub const fn vm_map_base(virtual_address_length: usize) -> Option<usize> {
    if virtual_address_length == 0 || virtual_address_length > usize::BITS as usize {
        return None;
    }
    Some(0usize.wrapping_sub(1usize << (virtual_address_length - 1)))
}

pub const DMW_DA_BITS: usize = PABITS;
pub const CSR_DMW0_PLV0: usize = 1 << 0;
pub const CSR_DMW0_VSEG: usize = 0x8000;
pub const CSR_DMW0_BASE: usize = CSR_DMW0_VSEG << DMW_DA_BITS;
pub const CSR_DMW0_INIT: usize = CSR_DMW0_BASE | CSR_DMW0_PLV0;

pub const CSR_DMW1_PLV0: usize = 1 << 0;
pub const CSR_DMW1_MAT: usize = 1 << 4;
pub const CSR_DMW1_VSEG: usize = 0x9000;
pub const CSR_DMW1_BASE: usize = CSR_DMW1_VSEG << DMW_DA_BITS;
pub const CSR_DMW1_INIT: usize = CSR_DMW1_BASE | CSR_DMW1_PLV0 | CSR_DMW1_MAT;

pub const CSR_DMW2_PLV0: usize = 1 << 0;
pub const CSR_DMW2_MAT: usize = 2 << 4;
pub const CSR_DMW2_VSEG: usize = 0xa000;
pub const CSR_DMW2_BASE: usize = CSR_DMW2_VSEG << DMW_DA_BITS;
pub const CSR_DMW2_INIT: usize = CSR_DMW2_BASE | CSR_DMW2_PLV0 | CSR_DMW2_MAT;

pub const UNCACHE_BASE: usize = CSR_DMW0_BASE;
pub const CACHE_BASE: usize = CSR_DMW1_BASE;
pub const IO_BASE: usize = UNCACHE_BASE;
pub const PAGE_OFFSET: usize = CACHE_BASE;
