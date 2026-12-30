mod binding;
#[cfg(any(feature = "aic8800-wifi", feature = "intel-ax210-startup"))]
mod startup_config;

#[cfg(feature = "aic8800-wifi")]
pub mod aic8800;
#[cfg(feature = "intel-ax210-probe")]
pub mod ax210;
#[cfg(any(feature = "ax210-pcap", test))]
pub mod ax210_pcap;
#[cfg(any(feature = "intel-ax210-probe", test))]
mod ax210_tx;
#[cfg(feature = "fxmac")]
/// Cadence FXMAC FDT network controller support.
pub mod fxmac;
#[cfg(feature = "intel-net")]
/// Intel E1000 PCI Ethernet controller support.
pub mod intel;
#[cfg(feature = "ls2k1000-gmac")]
/// Loongson LS2K1000 GMAC network controller support.
pub mod loongson_gmac;
#[cfg(feature = "motorcomm-yt6801")]
/// Motorcomm YT6801 PCIe Ethernet controller support.
pub mod motorcomm;
#[cfg(feature = "realtek-rtl8125")]
/// Realtek RTL8125 PCIe Ethernet controller support.
pub mod realtek;
#[cfg(feature = "rk3568-gmac")]
/// Rockchip RK3568 DWMAC 4.20a FDT Ethernet controller support.
pub mod rk3568_gmac;

pub use binding::*;

// Shared by station status and Radiotap. The current scan plan has no 6 GHz channels.
#[cfg(any(feature = "ax210-pcap", test))]
fn ax210_frequency_mhz(channel: u8) -> Option<u16> {
    let base = match channel {
        1..=13 => 2407,
        36 | 40 | 44 | 48 | 149 | 153 | 157 | 161 | 165 => 5000,
        _ => return None,
    };
    Some(base + 5 * u16::from(channel))
}
