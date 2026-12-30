mod binding;
#[cfg(any(feature = "realtek-rtl8125", feature = "virtio-net"))]
pub(crate) mod interrupts;

#[cfg(feature = "aic8800-wifi")]
pub mod aic8800;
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
