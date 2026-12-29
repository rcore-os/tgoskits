//! Byte output for QEMU's ISA debug console at its default I/O port.

const PORT: u16 = 0xe9;

/// Sends bytes unchanged. The device provides no delivery acknowledgement.
///
/// # Safety
///
/// The caller must have I/O privilege and exclusive access to an ISA debug
/// console mapped at port 0xe9 for the duration of this call.
pub unsafe fn write(bytes: &[u8]) {
    for &byte in bytes {
        // SAFETY: The caller reserves this port for byte-wide debug output
        // and maintains I/O privilege throughout the loop.
        unsafe { x86::io::outb(PORT, byte) };
    }
}
