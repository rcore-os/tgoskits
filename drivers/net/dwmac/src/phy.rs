//! IEEE 802.3 Clause 22 PHY discovery and link resolution over DWMAC MDIO.

use core::time::Duration;

use crate::{Error, registers::Registers};

const MII_BMCR: u8 = 0x00;
const MII_BMSR: u8 = 0x01;
const MII_PHYSID1: u8 = 0x02;
const MII_PHYSID2: u8 = 0x03;
const MII_ADVERTISE: u8 = 0x04;
const MII_LPA: u8 = 0x05;
const MII_CTRL1000: u8 = 0x09;
const MII_STAT1000: u8 = 0x0a;

const BMCR_ANRESTART: u16 = 1 << 9;
const BMCR_ISOLATE: u16 = 1 << 10;
const BMCR_PDOWN: u16 = 1 << 11;
const BMCR_ANENABLE: u16 = 1 << 12;
const BMCR_FULLDPLX: u16 = 1 << 8;
const BMCR_SPEED100: u16 = 1 << 13;
const BMCR_SPEED1000: u16 = 1 << 6;

const BMSR_LSTATUS: u16 = 1 << 2;
const BMSR_ANEGCAPABLE: u16 = 1 << 3;
const BMSR_ANEGCOMPLETE: u16 = 1 << 5;
const BMSR_ESTATEN: u16 = 1 << 8;

const LPA_10HALF: u16 = 1 << 5;
const LPA_10FULL: u16 = 1 << 6;
const LPA_100HALF: u16 = 1 << 7;
const LPA_100FULL: u16 = 1 << 8;

const ADVERTISE_1000HALF: u16 = 1 << 8;
const ADVERTISE_1000FULL: u16 = 1 << 9;
const LPA_1000HALF: u16 = 1 << 10;
const LPA_1000FULL: u16 = 1 << 11;

const LINK_POLL_ATTEMPTS: usize = 120;
const LINK_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Negotiated Ethernet link speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkSpeed {
    /// 10 Mbps operation.
    Mbps10,
    /// 100 Mbps operation.
    Mbps100,
    /// 1000 Mbps operation.
    Mbps1000,
}

impl LinkSpeed {
    /// Returns the RGMII reference clock frequency in hertz for this speed.
    pub const fn rgmii_clock_hz(self) -> u64 {
        match self {
            Self::Mbps10 => 2_500_000,
            Self::Mbps100 => 25_000_000,
            Self::Mbps1000 => 125_000_000,
        }
    }
}

/// Snapshot of resolved PHY link parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkStatus {
    /// Clause 22 MDIO address of the detected PHY.
    pub phy_addr: u8,
    /// 32-bit PHY identifier (`PHYSID1 << 16 | PHYSID2`).
    pub phy_id: u32,
    /// Whether the link is currently reported up.
    pub up: bool,
    /// Active or resolved link speed.
    pub speed: LinkSpeed,
    /// Whether full-duplex operation is active.
    pub full_duplex: bool,
}

/// Raw Clause 22 register snapshot used for link resolution.
#[derive(Debug, Clone, Copy)]
struct C22Regs {
    bmcr: u16,
    bmsr: u16,
    anar: u16,
    lpa: u16,
    ctrl1000: u16,
    stat1000: u16,
}

pub(crate) fn probe_and_resolve_link(
    regs: &Registers,
    preferred_addr: Option<u8>,
    csr_code: u32,
    wait_for_link: bool,
    delay: fn(Duration),
) -> Result<LinkStatus, Error> {
    let (phy_addr, phy_id) = discover_phy(regs, preferred_addr, csr_code, delay)?;

    let bmcr = regs.mdio_read_c22(phy_addr, MII_BMCR, csr_code, delay)?;
    if bmcr == u16::MAX {
        return Err(Error::PhyNotFound);
    }
    if bmcr & (BMCR_PDOWN | BMCR_ISOLATE) != 0 {
        let cleared = bmcr & !(BMCR_PDOWN | BMCR_ISOLATE);
        regs.mdio_write_c22(phy_addr, MII_BMCR, cleared, csr_code, delay)?;
    }

    let bmsr = read_bmsr_latched(regs, phy_addr, csr_code, delay)?;
    if bmsr == u16::MAX {
        return Err(Error::PhyNotFound);
    }
    let link_already_up = bmsr & BMSR_LSTATUS != 0;
    if !link_already_up && bmsr & BMSR_ANEGCAPABLE != 0 && wait_for_link {
        let an_bmcr = (bmcr & !(BMCR_PDOWN | BMCR_ISOLATE)) | BMCR_ANENABLE | BMCR_ANRESTART;
        regs.mdio_write_c22(phy_addr, MII_BMCR, an_bmcr, csr_code, delay)?;
    }

    let mut up = link_already_up;
    if !up && wait_for_link {
        for _ in 0..LINK_POLL_ATTEMPTS {
            delay(LINK_POLL_INTERVAL);
            let status = read_bmsr_latched(regs, phy_addr, csr_code, delay)?;
            if status & BMSR_LSTATUS != 0
                && (status & BMSR_ANEGCAPABLE == 0 || status & BMSR_ANEGCOMPLETE != 0)
            {
                up = true;
                break;
            }
        }
    }

    let snapshot = read_c22_regs(regs, phy_addr, csr_code, delay)?;
    if !up {
        log::info!(
            "PHY {phy_addr} has no negotiated link: BMCR={:#06x} BMSR={:#06x} LPA={:#06x} \
             STAT1000={:#06x}",
            snapshot.bmcr,
            snapshot.bmsr,
            snapshot.lpa,
            snapshot.stat1000
        );
    }
    let (speed, full_duplex) = resolve_c22_link(snapshot);
    Ok(LinkStatus {
        phy_addr,
        phy_id,
        up,
        speed,
        full_duplex,
    })
}

fn discover_phy(
    regs: &Registers,
    preferred_addr: Option<u8>,
    csr_code: u32,
    delay: fn(Duration),
) -> Result<(u8, u32), Error> {
    if let Some(addr) = preferred_addr {
        let id = read_phy_id(regs, addr & 0x1f, csr_code, delay)?;
        if is_valid_phy_id(id) {
            return Ok((addr & 0x1f, id));
        }
    }
    for addr in 0..32u8 {
        if preferred_addr == Some(addr) {
            continue;
        }
        let id = read_phy_id(regs, addr, csr_code, delay)?;
        if is_valid_phy_id(id) {
            return Ok((addr, id));
        }
    }
    Err(Error::PhyNotFound)
}

fn read_phy_id(
    regs: &Registers,
    phy_addr: u8,
    csr_code: u32,
    delay: fn(Duration),
) -> Result<u32, Error> {
    let id1 = regs.mdio_read_c22(phy_addr, MII_PHYSID1, csr_code, delay)?;
    let id2 = regs.mdio_read_c22(phy_addr, MII_PHYSID2, csr_code, delay)?;
    Ok((u32::from(id1) << 16) | u32::from(id2))
}

fn read_bmsr_latched(
    regs: &Registers,
    phy_addr: u8,
    csr_code: u32,
    delay: fn(Duration),
) -> Result<u16, Error> {
    // BMSR link status is latched low; the second read reports live link state.
    let _ = regs.mdio_read_c22(phy_addr, MII_BMSR, csr_code, delay)?;
    regs.mdio_read_c22(phy_addr, MII_BMSR, csr_code, delay)
}

fn read_c22_regs(
    regs: &Registers,
    phy_addr: u8,
    csr_code: u32,
    delay: fn(Duration),
) -> Result<C22Regs, Error> {
    let bmcr = regs.mdio_read_c22(phy_addr, MII_BMCR, csr_code, delay)?;
    let bmsr = read_bmsr_latched(regs, phy_addr, csr_code, delay)?;
    let anar = regs.mdio_read_c22(phy_addr, MII_ADVERTISE, csr_code, delay)?;
    let lpa = regs.mdio_read_c22(phy_addr, MII_LPA, csr_code, delay)?;
    let (ctrl1000, stat1000) = if bmsr & BMSR_ESTATEN != 0 {
        (
            regs.mdio_read_c22(phy_addr, MII_CTRL1000, csr_code, delay)?,
            regs.mdio_read_c22(phy_addr, MII_STAT1000, csr_code, delay)?,
        )
    } else {
        (0, 0)
    };
    Ok(C22Regs {
        bmcr,
        bmsr,
        anar,
        lpa,
        ctrl1000,
        stat1000,
    })
}

const fn is_valid_phy_id(id: u32) -> bool {
    id != 0 && id != u32::MAX && (id >> 16) != 0xffff
}

const fn resolve_c22_link(regs: C22Regs) -> (LinkSpeed, bool) {
    if regs.bmcr & BMCR_ANENABLE != 0 && regs.bmsr & BMSR_ANEGCOMPLETE != 0 {
        if regs.bmsr & BMSR_ESTATEN != 0 {
            if regs.ctrl1000 & ADVERTISE_1000FULL != 0 && regs.stat1000 & LPA_1000FULL != 0 {
                return (LinkSpeed::Mbps1000, true);
            }
            if regs.ctrl1000 & ADVERTISE_1000HALF != 0 && regs.stat1000 & LPA_1000HALF != 0 {
                return (LinkSpeed::Mbps1000, false);
            }
        }
        let common = regs.anar & regs.lpa;
        if common & LPA_100FULL != 0 {
            return (LinkSpeed::Mbps100, true);
        }
        if common & LPA_100HALF != 0 {
            return (LinkSpeed::Mbps100, false);
        }
        if common & LPA_10FULL != 0 {
            return (LinkSpeed::Mbps10, true);
        }
        if common & LPA_10HALF != 0 {
            return (LinkSpeed::Mbps10, false);
        }
    }

    let speed = if regs.bmcr & BMCR_SPEED1000 != 0 {
        LinkSpeed::Mbps1000
    } else if regs.bmcr & BMCR_SPEED100 != 0 {
        LinkSpeed::Mbps100
    } else {
        LinkSpeed::Mbps10
    };
    let full_duplex = regs.bmcr & BMCR_FULLDPLX != 0;
    (speed, full_duplex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_phy_id_rejects_empty_and_floating_bus_values() {
        assert!(!is_valid_phy_id(0));
        assert!(!is_valid_phy_id(u32::MAX));
        assert!(!is_valid_phy_id(0xffff_0000));
        assert!(is_valid_phy_id(0x001c_c916)); // RTL8211F
    }

    #[test]
    fn c22_link_resolution_prefers_highest_common_advertised_mode() {
        let gig_fd = resolve_c22_link(C22Regs {
            bmcr: BMCR_ANENABLE,
            bmsr: BMSR_LSTATUS | BMSR_ANEGCOMPLETE | BMSR_ESTATEN,
            anar: LPA_100FULL | LPA_10FULL,
            lpa: LPA_100FULL | LPA_10FULL,
            ctrl1000: ADVERTISE_1000FULL | ADVERTISE_1000HALF,
            stat1000: LPA_1000FULL | LPA_1000HALF,
        });
        assert_eq!(gig_fd, (LinkSpeed::Mbps1000, true));

        let fast_hd = resolve_c22_link(C22Regs {
            bmcr: BMCR_ANENABLE,
            bmsr: BMSR_LSTATUS | BMSR_ANEGCOMPLETE | BMSR_ESTATEN,
            anar: LPA_100HALF | LPA_10FULL,
            lpa: LPA_100HALF | LPA_10FULL,
            ctrl1000: ADVERTISE_1000FULL,
            stat1000: 0,
        });
        assert_eq!(fast_hd, (LinkSpeed::Mbps100, false));

        let forced = resolve_c22_link(C22Regs {
            bmcr: BMCR_SPEED100 | BMCR_FULLDPLX,
            bmsr: BMSR_LSTATUS,
            anar: 0,
            lpa: 0,
            ctrl1000: 0,
            stat1000: 0,
        });
        assert_eq!(forced, (LinkSpeed::Mbps100, true));
    }

    #[test]
    fn rgmii_clocks_match_ieee_rates() {
        assert_eq!(LinkSpeed::Mbps10.rgmii_clock_hz(), 2_500_000);
        assert_eq!(LinkSpeed::Mbps100.rgmii_clock_hz(), 25_000_000);
        assert_eq!(LinkSpeed::Mbps1000.rgmii_clock_hz(), 125_000_000);
    }
}
