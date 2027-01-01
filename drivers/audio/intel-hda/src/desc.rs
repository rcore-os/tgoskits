//! BDL and command wire formats, stereo 16-bit PCM at 48000 Hz.
pub const FORMAT: u16 = 0x11;

#[cfg(feature = "rdif")]
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct BufferDescriptor {
    pub address: u64,
    pub length: u32,
    pub flags: u32,
}

#[cfg(feature = "rdif")]
const _: () = {
    use core::mem::{align_of, offset_of, size_of};
    assert!(size_of::<BufferDescriptor>() == 16);
    assert!(align_of::<BufferDescriptor>() == align_of::<u64>());
    assert!(offset_of!(BufferDescriptor, address) == 0);
    assert!(offset_of!(BufferDescriptor, length) == 8);
    assert!(offset_of!(BufferDescriptor, flags) == 12);
};
pub const fn verb(codec: u8, node: u8, operation: u16, payload: u16) -> u32 {
    ((codec as u32) << 28) | ((node as u32) << 20) | ((operation as u32) << 8) | payload as u32
}
