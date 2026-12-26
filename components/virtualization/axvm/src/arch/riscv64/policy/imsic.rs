//! Exclusive use of file 1 during a pinned hardware binding. The doorbell
//! traps, so no producer can race capture or write to an unloaded file.
use core::arch::asm;

use super::{RiscvVcpuError, RiscvVcpuResult};

#[derive(Default)]
pub(super) struct File {
    pub cpu: usize,
    banks: usize,
    delivery: usize,
    threshold: usize,
    enabled: [usize; 4],
    pending: [usize; 4],
}

impl File {
    // HGEIP may lag a change to the file. After unload the saved banks
    // are authoritative, including across an entry-free bind/unbind.
    pub(super) fn ready(&self) -> bool {
        self.delivery == 1
            && (0..self.banks).any(|bank| {
                let mut bits = self.enabled[bank] & self.pending[bank];
                if bank == 0 {
                    bits &= !1;
                }
                bits != 0
                    && (self.threshold == 0
                        || bank * 64 + (bits.trailing_zeros() as usize) < self.threshold)
            })
    }

    pub(super) fn new(file: super::super::GuestImsic) -> Self {
        Self {
            cpu: file.cpu,
            banks: file.banks(),
            ..Self::default()
        }
    }
    /// # Safety
    /// The caller owns the pinned hart and the loaded VS bank. All other
    /// bindings have retired and host firmware exposes a validated VS file.
    pub unsafe fn exchange(&mut self) -> RiscvVcpuResult {
        self.access(|file| {
            // Disable delivery until all banks belong to the new owner.
            let delivery = swap(0x70, 0);
            file.threshold = swap(0x72, file.threshold);
            for i in 0..file.banks {
                file.enabled[i] = swap(0xc0 + 2 * i, file.enabled[i]);
                file.pending[i] = swap(0x80 + 2 * i, file.pending[i]);
            }
            swap(0x70, file.delivery);
            file.delivery = delivery;
        })
    }

    pub(super) fn post(&mut self, words: [usize; 4]) -> RiscvVcpuResult {
        if words == [0; 4] {
            return Ok(());
        }
        self.access(|file| {
            for (i, bits) in words.into_iter().take(file.banks).enumerate() {
                if bits != 0 {
                    // SAFETY: access selected this binding's file. CSRRS
                    // preserves any identity already pending in hardware.
                    unsafe {
                        asm!("csrw 0x250, {}", "csrs 0x251, {}",
                            in(reg) 0x80 + 2 * i, in(reg) bits, options(nostack));
                    }
                }
            }
        })
    }

    fn access(&mut self, operation: impl FnOnce(&mut Self)) -> RiscvVcpuResult {
        let _guard = ax_std::os::arceos::guard::PreemptIrqSaveGuard::new();
        let old: usize;
        let actual: usize;
        let selector: usize;
        // SAFETY: only the pinned backend calls this while owning the VS
        // bank. Check WARL readback before touching indirect registers.
        unsafe {
            asm!("csrr {}, hstatus",out(reg) old,options(nostack));
            asm!("csrw hstatus, {}", "csrr {}, hstatus",in(reg) (old & !(63<<12)) | (1<<12),out(reg) actual,options(nostack));
            if (actual >> 12) & 63 != 1 {
                asm!("csrw hstatus, {}",in(reg) old,options(nostack));
                return Err(RiscvVcpuError::Unsupported);
            }
            asm!("csrr {}, 0x250",out(reg) selector,options(nostack));
        }
        operation(self);
        // SAFETY: restore the interrupted HS selector and VGEIN before
        // allowing local interrupts again.
        unsafe {
            asm!("csrw 0x250, {}", "csrw hstatus, {}",in(reg) selector,in(reg) old,options(nostack))
        };
        Ok(())
    }
}

fn swap(selector: usize, mut value: usize) -> usize {
    // SAFETY: only called from exchange's IRQ-masked selected-file scope.
    unsafe {
        asm!("csrw 0x250, {}", "csrrw {v}, 0x251, {v}", in(reg) selector, v=inout(reg) value,options(nostack))
    };
    value
}

#[cfg(all(feature = "aia-runtime-test", not(feature = "host-test")))]
mod hardware_tests;
