//! HDA 1.0a offsets. Access width is part of the register contract.
pub const GCAP: usize = 0;
pub const GCTL: usize = 8;
pub const STATESTS: usize = 0x0e;
pub const INTCTL: usize = 0x20;
pub const CORB: usize = 0x40;
pub const CORBWP: usize = 0x48;
pub const CORBRP: usize = 0x4a;
pub const CORBCTL: usize = 0x4c;
pub const CORBSIZE: usize = 0x4e;
pub const RIRB: usize = 0x50;
pub const RIRBWP: usize = 0x58;
pub const RINTCNT: usize = 0x5a;
pub const RIRBCTL: usize = 0x5c;
pub const RIRBSTS: usize = 0x5d;
pub const RIRBSIZE: usize = 0x5e;
pub const DPLBASE: usize = 0x70;
#[cfg(feature = "rdif")]
pub const DPUBASE: usize = 0x74;
pub const DP_ENABLE: u32 = 1;

pub const GIE: u32 = 1 << 31;
pub const CIE: u32 = 1 << 30;

#[cfg(feature = "rdif")]
pub use stream::*;

#[cfg(feature = "rdif")]
mod stream {
    pub const INTSTS: usize = 0x24;
    pub const SD_CTL: usize = 0;
    pub const SD_TAG: usize = 2;
    pub const SD_STS: usize = 3;
    pub const SD_LPIB: usize = 4;
    pub const SD_CBL: usize = 8;
    pub const SD_LVI: usize = 0xc;
    pub const SD_FIFOS: usize = 0x10;
    pub const SD_FMT: usize = 0x12;
    pub const SD_BDL: usize = 0x18;

    pub const SRST: u32 = 1;
    pub const RUN: u32 = 2;
    pub const IOC: u32 = 4;
    pub const STREAM_ERRORS: u32 = 0x18;
    pub const STREAM_EVENTS: u32 = IOC | STREAM_ERRORS;
}
