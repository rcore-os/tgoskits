include!(concat!(env!("OUT_DIR"), "/defines.rs"));

#[cfg(any(uspace, hv))]
pub const PAGE_OFFSET: usize = 0xffff_ffc0_0000_0000;
#[cfg(not(any(uspace, hv)))]
pub const PAGE_OFFSET: usize = 0;
