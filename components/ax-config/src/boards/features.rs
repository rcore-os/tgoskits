/// Cargo feature fragment enabling Rockchip RK3588 CPU frequency control.
pub static RK3588_CPUFREQ: &[&str] = &["ax-driver/rk3588-cpufreq"];
/// Cargo feature fragment enabling Rockchip SDHCI and DesignWare MMC drivers.
pub static SDHCI_DWMMC: &[&str] = &["ax-driver/rockchip-sdhci", "ax-driver/rockchip-dwmmc"];
