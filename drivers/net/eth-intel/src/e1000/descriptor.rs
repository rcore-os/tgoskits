#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
pub struct TxDesc {
    pub addr: u64,
    pub length: u16,
    pub cso: u8,
    pub cmd: u8,
    pub status: u8,
    pub css: u8,
    pub special: u16,
}

impl TxDesc {
    pub const CMD_EOP: u8 = 1 << 0;
    pub const CMD_IFCS: u8 = 1 << 1;
    pub const CMD_RS: u8 = 1 << 3;

    pub const STATUS_DD: u8 = 1 << 0;

    pub fn new(addr: u64, length: u16) -> Self {
        Self {
            addr,
            length,
            cso: 0,
            cmd: Self::CMD_EOP | Self::CMD_IFCS | Self::CMD_RS,
            status: 0,
            css: 0,
            special: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
pub struct RxDesc {
    pub addr: u64,
    pub length: u16,
    pub checksum: u16,
    pub status: u8,
    pub errors: u8,
    pub special: u16,
}

impl RxDesc {
    pub const STATUS_DD: u8 = 1 << 0;

    pub fn new(addr: u64) -> Self {
        Self {
            addr,
            length: 0,
            checksum: 0,
            status: 0,
            errors: 0,
            special: 0,
        }
    }
}

const _: () = {
    use core::mem::{align_of, offset_of, size_of};
    assert!(size_of::<TxDesc>() == 16);
    assert!(align_of::<TxDesc>() == align_of::<u64>());
    assert!(offset_of!(TxDesc, addr) == 0);
    assert!(offset_of!(TxDesc, length) == 8);
    assert!(offset_of!(TxDesc, cso) == 10);
    assert!(offset_of!(TxDesc, cmd) == 11);
    assert!(offset_of!(TxDesc, status) == 12);
    assert!(offset_of!(TxDesc, css) == 13);
    assert!(offset_of!(TxDesc, special) == 14);

    assert!(size_of::<RxDesc>() == 16);
    assert!(align_of::<RxDesc>() == align_of::<u64>());
    assert!(offset_of!(RxDesc, addr) == 0);
    assert!(offset_of!(RxDesc, length) == 8);
    assert!(offset_of!(RxDesc, checksum) == 10);
    assert!(offset_of!(RxDesc, status) == 12);
    assert!(offset_of!(RxDesc, errors) == 13);
    assert!(offset_of!(RxDesc, special) == 14);
};
