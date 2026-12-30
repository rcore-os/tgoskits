//! One boot-time sample from the SE3588 TRNGv1, using the clock and reset
//! state left by firmware. Do not change global SCMI or reset configuration.
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use zeroize::Zeroizing;

/// Read a fresh 256-bit block for one station connection. Fail closed if
/// firmware did not leave the hardware seeded, accessible and idle.
pub fn se3588_entropy() -> Option<Zeroizing<[u8; 32]>> {
    static CLAIMED: AtomicBool = AtomicBool::new(false);
    let matches = rdrive::with_fdt(|fdt| {
        let root = fdt.get_by_path("/")?;
        let node = fdt.get_by_path("/rng@fe378000")?;
        let rng = node.as_node();
        Some(
            root.as_node().get_property("model")?.as_str()? == "Rockchip RK3588 SE3588 Board"
                && rng.get_property("compatible")?.as_str()? == "rockchip,trngv1"
                && rng.get_property("status")?.as_str()? == "okay"
                && rng
                    .get_property("reg")?
                    .get_u32_iter()
                    .eq([0, 0xfe37_8000, 0, 0x200]),
        )
    })
    .flatten()?;
    if !matches || CLAIMED.swap(true, Ordering::AcqRel) {
        return None;
    }
    let regs = axklib::mmio::ioremap(0xfe37_8000usize.into(), 0x200).ok()?;
    let read = |offset| u32::from_le(regs.read(offset));
    let write = |offset, value: u32| regs.write(offset, value.to_le());
    let ready = |offset, mask, value| {
        for _ in 0..1000 {
            let state = read(offset);
            if state == u32::MAX {
                return false;
            }
            if state & mask == value {
                return true;
            }
            axklib::time::busy_wait(Duration::from_micros(1));
        }
        false
    };
    // BSP drivers/char/hw_random/rockchip-rng.c, trng_v1_init/read.
    if read(0xf0) != 0x46bc || !ready(4, 0xc000_0200, 0x200) {
        return None;
    }
    write(0x14, 1);
    if read(0x14) & 1 != 0 {
        return None;
    }
    let previous = read(8);
    write(8, 8);
    write(0, 1);
    let mut block = Zeroizing::new([0u8; 32]);
    let done = ready(0x14, 1, 1);
    if done {
        for (index, part) in block.chunks_exact_mut(4).enumerate() {
            part.copy_from_slice(&read(0x20 + index * 4).to_le_bytes());
        }
        write(0x14, 1);
    }
    write(0, 0);
    write(8, previous);
    (done && block.iter().any(|byte| *byte != block[0])).then_some(block)
}
