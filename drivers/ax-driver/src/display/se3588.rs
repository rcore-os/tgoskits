//! SE3588 HDMI0. Both paths require the exact, reserved 1080p60 aperture.
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use fdt_edit::{Fdt, Phandle};
use mmio_api::MmioRaw;
use rdif_display::OutputKind;
use rdif_pinctrl::{ConfigSetting, PinConfig, PinId, PinctrlDevice};

const FB: u32 = 0x3000_0000;
const SIZE: u32 = 1920 * 1080 * 4;
const HDMI: &str = "/hdmi@fde80000";
const PHY: &str = "/hdmiphy@fed60000";

fn map(base: usize, size: usize) -> Option<MmioRaw> {
    axklib::mmio::ioremap_raw(base.into(), size).ok()
}

fn resources(fdt: &Fdt) -> Option<()> {
    for (path, base, size) in [
        ("/syscon@fd58c000", 0xfd58_c000, 0x1000),
        ("/vop@fdd90000", 0xfdd9_0000, 0x4200),
        (HDMI, 0xfde8_0000, 0x10000),
        (PHY, 0xfed6_0000, 0x2000),
        ("/syscon@fd5a4000", 0xfd5a_4000, 0x2000),
        ("/syscon@fd5a8000", 0xfd5a_8000, 0x100),
        ("/syscon@fd5e0000", 0xfd5e_0000, 0x100),
        ("/clock-controller@fd7c0000", 0xfd7c_0000, 0x5c000),
        ("/power-management@fd8d8000", 0xfd8d_8000, 0x400),
        ("/pinctrl/gpio@fec50000", 0xfec5_0000, 0x100),
    ] {
        let node = fdt.get_by_path(path)?;
        node.as_node()
            .get_property("reg")?
            .get_u32_iter()
            .take(4)
            .eq([0, base, 0, size])
            .then_some(())?;
    }
    for (path, compatible) in [
        ("/vop@fdd90000", "rockchip,rk3588-vop"),
        (HDMI, "rockchip,rk3588-dw-hdmi"),
        (PHY, "rockchip,rk3588-hdptx-phy-hdmi"),
    ] {
        let node = fdt.get_by_path(path)?;
        let n = node.as_node();
        (n.get_property("compatible")?.as_str()? == compatible
            && n.get_property("status")?.as_str()? == "okay")
            .then_some(())?;
    }
    let hdmi = fdt.get_by_path(HDMI)?;
    let phy = fdt.get_by_path(PHY)?;
    let phandle = phy.as_node().get_property("phandle")?.get_u32()?;
    let cru = fdt
        .get_by_path("/clock-controller@fd7c0000")?
        .as_node()
        .get_property("phandle")?
        .get_u32()?;
    (hdmi
        .as_node()
        .get_property("phys")?
        .get_u32_iter()
        .eq([phandle])
        && hdmi
            .as_node()
            .get_property("resets")?
            .get_u32_iter()
            .eq([cru, 0x3d0, cru, 0x49c])
        && phy.as_node().get_property("resets")?.get_u32_iter().eq([
            cru, 0x48e, cru, 0x485, cru, 0xc003b, cru, 0xc003c, cru, 0xc003d, cru, 0x48c, cru,
            0x48d,
        ]))
    .then_some(())
}

fn pins(fdt: &Fdt) -> Option<()> {
    let node = fdt.get_by_path(HDMI)?;
    let hdmi = node.as_node();
    let mut pins = hdmi.get_property("pinctrl-0")?.get_u32_iter();
    for expected in [[4, 17, 5], [1, 5, 5], [4, 15, 5], [4, 16, 5]] {
        let pin = fdt.get_by_phandle(Phandle::from(pins.next()?))?;
        pin.as_node()
            .get_property("rockchip,pins")?
            .get_u32_iter()
            .take(3)
            .eq(expected)
            .then_some(())?;
    }
    let device = rdrive::get_one::<PinctrlDevice>()?;
    let mut ctrl = device.lock().ok()?;
    let line = ctrl
        .fdt_parser()?
        .parse_gpio_line(fdt, hdmi, "enable-gpios")?
        .ok()?;
    if pins.next().is_some()
        || line.bank.raw() != 4
        || line.offset != 9
        || !hdmi
            .get_property("enable-gpios")?
            .get_u32_iter()
            .skip(1)
            .eq([9, 0])
    {
        return None;
    }
    ctrl.apply_fdt_default_state(fdt, hdmi).ok()?;
    let pin = PinId::new(line.bank.raw() * 32 + line.offset);
    for config in [
        PinConfig::OutputValue(true),
        PinConfig::OutputEnable(true),
        PinConfig::OutputValue(true),
    ] {
        ctrl.interface_mut()
            .apply_config(&ConfigSetting::pin(pin, config))
            .ok()?;
    }
    Some(())
}

fn power(fdt: &Fdt, cru: &MmioRaw, pmu_cru: &MmioRaw) -> Option<()> {
    let domains = rdrive::probe::fdt::power_domain_lines(fdt.get_by_path(HDMI)?).ok()?;
    let [domain] = domains.as_slice() else {
        return None;
    };
    if domain.id().raw() != 26 {
        return None;
    }
    // Gate enables use hiword masks. Preserve the shared reference rate.
    for (index, mask) in [
        (17, 0x10u32),
        (59, 0x1015),
        (60, 0x800),
        (61, 1),
        (72, 0x20),
        (73, 0x1000),
    ] {
        let reg = 0x800 + index * 4;
        cru.write(reg, mask << 16);
        if cru.read::<u32>(reg) & mask != 0 {
            return None;
        }
    }
    pmu_cru.write(0x810, 1u32 << 23);
    domain.power_on().ok()?;
    // Never touch a dark VOP or VO1 bus. VOP is shared with the DSI panel.
    let pmu = map(0xfd8d_8000, 0x400)?;
    let repaired = pmu.read::<u32>(0x290);
    let idle = pmu.read::<u32>(0x118) | pmu.read::<u32>(0x120);
    log::info!("SE3588 HDMI0 power repair={repaired:#x} idle={idle:#x}");
    (repaired & 0x5_0000 == 0x5_0000 && idle & 0x1_6000 == 0).then_some(())
}

/// # Safety
/// Called only at the exclusive boot display handoff. The sealed physical
/// aperture stays reserved and initialized for as long as the VOP may read it.
pub(super) unsafe fn configure() -> Option<OutputKind> {
    static CLAIMED: AtomicBool = AtomicBool::new(false);
    let Some(fdt) = rdrive::with_fdt(Clone::clone) else {
        return Some(OutputKind::Unknown);
    };
    let Some(fb) = fdt.get_by_path("/chosen/framebuffer@30000000") else {
        return Some(OutputKind::Unknown);
    };
    let scanout = fb.as_node();
    let native = scanout.get_property("starry,hdmi0-native");
    let active = scanout.get_property("starry,hdmi0-active");
    if native.is_none() && active.is_none() {
        return Some(OutputKind::Unknown);
    }
    if native.is_some() == active.is_some()
        || native.or(active)?.get_u32()? != 1
        || fdt
            .get_by_path("/")?
            .as_node()
            .get_property("model")?
            .as_str()?
            != "Rockchip RK3588 SE3588 Board"
        || scanout.get_property("compatible")?.as_str()? != "simple-framebuffer"
        || scanout.get_property("format")?.as_str()? != "x8r8g8b8"
        || scanout.get_property("width")?.get_u32()? != 1920
        || scanout.get_property("height")?.get_u32()? != 1080
        || scanout.get_property("stride")?.get_u32()? != 7680
        || !scanout
            .get_property("reg")?
            .get_u32_iter()
            .eq([0, FB, 0, SIZE])
        || !super::sealed_aperture(FB as usize..(FB + SIZE) as usize)
    {
        return None;
    }
    resources(&fdt)?;
    if CLAIMED.swap(true, Ordering::AcqRel) {
        return None;
    }
    let sys = map(0xfd58_c000, 0x1000)?;
    let vop = map(0xfdd9_0000, 0x2000)?;
    if native.is_some() {
        let cru = map(0xfd7c_0000, 0x1000)?;
        let pmu_cru = map(0xfd7f_0000, 0x1000)?;
        power(&fdt, &cru, &pmu_cru)?;
        pins(&fdt)?;
        let mut port = rk3588_hdmi::Port {
            sys: &sys,
            cru: &cru,
            pmu_cru: &pmu_cru,
            vop: &vop,
            vo1: &map(0xfd5a_8000, 0x100)?,
            vop_grf: &map(0xfd5a_4000, 0x1000)?,
            phy_grf: &map(0xfd5e_0000, 0x100)?,
            phy: &map(0xfed6_0000, 0x2000)?,
            tx: &map(0xfde8_0000, 0x4000)?,
            delay_us: |us| axklib::time::busy_wait(Duration::from_micros(u64::from(us))),
        };
        // SAFETY: The one-shot boot claim and verified FDT match the active
        // domain, aligned register ranges and pinned, initialized VOP bus
        // aperture. Only this caller programs port 0 during bootstrap.
        match unsafe { port.start(FB) } {
            Ok(link) => log::info!("SE3588 native HDMI0 EDID 1080p60 frames=2 {link:#x?}"),
            Err(error) => {
                log::warn!("SE3588 native HDMI0 failed {error:#x?}");
                return None;
            }
        }
    }
    let hpd = sys.read::<u32>(0x384) & (1 << 16) != 0;
    let active = vop.read::<u32>(0x1810) & 1 != 0
        && vop.read::<u32>(0x1814) == FB
        && vop.read::<u32>(0x181c) == 1920
        && vop.read::<u32>(0x1820) == 0x0437_077f
        && vop.read::<u32>(0xc48) == 0x0898_002c
        && vop.read::<u32>(0xc50) == 0x0465_0005;
    log::info!("SE3588 HDMI0 HPD={hpd} VOP2 VP0 scanout={active}");
    (hpd && active).then_some(OutputKind::Hdmi)
}
