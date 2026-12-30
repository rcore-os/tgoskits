//! RK806 power button and software power-off on the SE3588 SPI2 bus.
use core::sync::atomic::{AtomicBool, Ordering};

use super::{BusGuard, RK806_CHIP_NAME, RK806_CHIP_VER, valid_rk806_identity};

// BSP drivers/mfd/rk806-core.c and U-Boot drivers/power/pmic/rk8xx_spi.c.
const INT_STS0: u8 = 0x77;
const FALL: u8 = 1;
const RISE: u8 = 2;
const SYS_CFG3: u8 = 0x72;
const DEV_OFF: u8 = 1;
const DEV_SLEEP: u8 = 1 << 4;
const DEV_RESET: u8 = 1 << 5;

pub(super) fn power_key_board() -> bool {
    rdrive::with_fdt(|fdt| {
        let property = |path, name| {
            fdt.get_by_path(path)?
                .as_node()
                .get_property(name)?
                .as_str()
        };
        property("/", "model") == Some("Rockchip RK3588 SE3588 Board")
            && property("/spi@feb20000/rk806single@0", "compatible") == Some("rockchip,rk806")
            && property("/spi@feb20000/rk806single@0/pwrkey", "status") == Some("okay")
    })
    .unwrap_or(false)
}

/// Single task-context consumer of the latched power-key interrupt bits.
pub struct PowerKey {
    pressed: bool,
    irq_taken: bool,
}

impl PowerKey {
    /// Discard the boot press before admitting new events. Only one consumer
    /// may acknowledge these W1C bits during a boot.
    pub fn take() -> Option<Self> {
        static TAKEN: AtomicBool = AtomicBool::new(false);
        if !power_key_board() {
            return None;
        }
        let bus = verified_bus()?;
        // Bus ownership serializes initialization and W1C acknowledgement.
        if TAKEN.load(Ordering::Acquire) {
            return None;
        }
        acknowledge(&bus)?;
        TAKEN.store(true, Ordering::Release);
        Some(Self {
            pressed: false,
            irq_taken: false,
        })
    }

    /// Read both latched edges under the same SPI ownership. A full pulse can
    /// arrive between samples. A release alone never triggers shutdown.
    pub fn poll_release(&mut self) -> Option<bool> {
        let Some(edges) = BusGuard::claim().and_then(|bus| acknowledge(&bus)) else {
            // A missed acknowledgement breaks the press/release sequence.
            self.pressed = false;
            return None;
        };
        self.pressed |= edges & FALL != 0;
        Some(edges & RISE != 0 && core::mem::take(&mut self.pressed))
    }

    /// Request the RK806's normal power-down sequence after storage sync.
    /// A successful transfer alone cannot prove that the rails went down.
    pub fn request_power_off(&mut self) -> bool {
        let Some(bus) = verified_bus() else {
            return false;
        };
        let Some(cfg) = bus.rk806_read(SYS_CFG3) else {
            return false;
        };
        // Never replay a reset, sleep or power-off request.
        cfg & (DEV_OFF | DEV_SLEEP | DEV_RESET) == 0 && bus.rk806_write(SYS_CFG3, cfg | DEV_OFF)
    }
}

fn verified_bus() -> Option<BusGuard> {
    let bus = BusGuard::claim()?;
    valid_rk806_identity(
        bus.rk806_read(RK806_CHIP_NAME)?,
        bus.rk806_read(RK806_CHIP_VER)?,
    )
    .then_some(bus)
}

fn acknowledge(bus: &BusGuard) -> Option<u8> {
    let status = bus.rk806_read(INT_STS0)?;
    if status == 0xff {
        return None;
    }
    let edges = status & (FALL | RISE);
    if edges != 0 && (!bus.rk806_write(INT_STS0, edges) || bus.rk806_read(INT_STS0)? & edges != 0) {
        return None;
    }
    Some(edges)
}

const PIN: u32 = 1 << 7;
const MASK: usize = 0x18;
const INT_MSK0: u8 = 0x78;

/// GPIO0_A7 is the active-low RK806 interrupt on SE3588. Only this bit
/// belongs to the key worker. Other bank members may share the GIC action.
pub struct PowerKeyIrq(mmio_api::Mmio);

impl PowerKey {
    /// Resolve the GPIO bank's upstream interrupt before changing either mask.
    pub fn interrupt(&mut self) -> Option<(crate::BindingIrq, PowerKeyIrq)> {
        if self.irq_taken {
            return None;
        }
        let upstream = rdrive::with_fdt(|fdt| {
            let gpio = fdt.get_by_path("/pinctrl/gpio@fd8a0000")?;
            let pmic = fdt.get_by_path("/spi@feb20000/rk806single@0")?;
            let pin = pmic.interrupts().into_iter().next()?;
            if pin.specifier.as_slice() != [7, 8]
                || gpio.as_node().phandle()? != pin.interrupt_parent
                || !gpio.as_node().get_property("reg")?.get_u32_iter().eq([
                    0,
                    0xfd8a_0000,
                    0,
                    0x100,
                ])
            {
                return None;
            }
            gpio.interrupts().into_iter().next()
        })
        .flatten()
        .or_else(|| {
            log::warn!("RK806 missing GPIO0_A7 route");
            None
        })?;
        let parent = rdrive::fdt_phandle_to_device_id(upstream.interrupt_parent).or_else(|| {
            log::warn!("RK806 GPIO0 parent unavailable");
            None
        })?;
        let binding =
            crate::binding_resolver::binding_irq_from_fdt_interrupt(parent, upstream.specifier)
                .inspect_err(|e| log::warn!("RK806 GPIO0 binding: {e:?}"))
                .ok()?;
        let line = PowerKeyIrq(
            axklib::mmio::ioremap(0xfd8a_0000usize.into(), 0x100)
                .inspect_err(|e| log::warn!("RK806 GPIO0 map: {e:?}"))
                .ok()?,
        );
        // U-Boot installs both RK8xx power-key actions before bootm. Its
        // enabled pin is inherited by this board's sole PMIC consumer.
        // The upper write mask leaves all unrelated GPIO0 actions intact.
        log::info!(
            "RK806 GPIO0_A7 handoff enabled={} masked={} high={}",
            line.bit(0x10),
            line.bit(MASK),
            line.bit(0x70)
        );
        line.mask();
        line.set(0x08, false); // input
        line.set(0x30, false); // no both-edge detection
        line.set(0x20, false); // level
        line.set(0x28, false); // active low
        line.set(0x60, true); // clear stale edge latch
        line.set(0x10, true);
        self.irq_taken = true;
        Some((binding, line))
    }

    /// Unmask just the two PMIC sources after installing the bank action.
    pub fn enable_edges(&mut self) -> Option<()> {
        let bus = verified_bus()?;
        let mask = bus.rk806_read(INT_MSK0)?;
        let value = mask & !(FALL | RISE);
        (bus.rk806_write(INT_MSK0, value) && bus.rk806_read(INT_MSK0)? == value).then_some(())
    }
}

impl PowerKeyIrq {
    fn bit(&self, offset: usize) -> bool {
        u32::from_le(self.0.read(offset)) & PIN != 0
    }
    fn set(&self, offset: usize, on: bool) {
        // GPIO v2 uses the upper half as a per-pin write enable.
        self.0
            .write(offset, ((PIN << 16) | if on { PIN } else { 0 }).to_le());
    }
    /// Mask the asserted level until the task clears the latched PMIC bits.
    pub fn handle(&self) -> bool {
        if !self.bit(0x50) {
            return false;
        }
        self.mask();
        self.set(0x60, true);
        true
    }
    /// Stop this pin without touching any other source in the bank.
    pub fn mask(&self) {
        self.set(MASK, true);
    }
    /// Unmask only when the PMIC has released the shared line.
    pub fn rearm(&self) -> bool {
        if !self.bit(0x70) {
            return false;
        }
        self.set(MASK, false);
        true
    }
}
