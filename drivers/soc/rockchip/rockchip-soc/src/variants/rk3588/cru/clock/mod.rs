//! RK3588 时钟 ID 定义
//!
//! 参考 u-boot: include/dt-bindings/clock/rk3588-cru.h
//!
//! 所有 clkid 值与 Linux/u-boot 定义严格一致，不可随意修改

#![allow(dead_code)]

use crate::clock::ClkId;

// =============================================================================
// 宏定义：批量定义时钟常量
// =============================================================================

/// 批量定义带说明的时钟 ID 常量
///
/// # 语法
/// ```ignore
/// clk_id_group!(
///     "RK3588 PLL output clock ID",
///     PLL_B0PLL = 1,
///     PLL_B1PLL = 2,
/// );
/// ```
macro_rules! clk_id_group {
    ($description:literal, $($name:ident = $value:expr),* $(,)?) => {
        $(
            #[doc = concat!($description, " (`", stringify!($name), "`).")]
            pub const $name: ClkId = ClkId::new($value);
        )*
    };
}

// =============================================================================
// PLL 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 PLL output clock ID from Linux/u-boot `rk3588-cru.h`",
    PLL_B0PLL = 1,
    PLL_B1PLL = 2,
    PLL_LPLL = 3,
    PLL_V0PLL = 4,
    PLL_AUPLL = 5,
    PLL_CPLL = 6,
    PLL_GPLL = 7,
    PLL_NPLL = 8,
    PLL_PPLL = 9,
);

// =============================================================================
// I2C 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 I2C APB clock ID from Linux/u-boot `rk3588-cru.h`",
    PCLK_I2C1 = 133,
    PCLK_I2C2 = 134,
    PCLK_I2C3 = 135,
    PCLK_I2C4 = 136,
    PCLK_I2C5 = 137,
    PCLK_I2C6 = 138,
    PCLK_I2C7 = 139,
    PCLK_I2C8 = 140,
);

clk_id_group!(
    "RK3588 I2C operating clock ID from Linux/u-boot `rk3588-cru.h`",
    CLK_I2C1 = 141,
    CLK_I2C2 = 142,
    CLK_I2C3 = 143,
    CLK_I2C4 = 144,
    CLK_I2C5 = 145,
    CLK_I2C6 = 146,
    CLK_I2C7 = 147,
    CLK_I2C8 = 148,
);

clk_id_group!(
    "RK3588 OTP controller clock ID from Linux/u-boot `rk3588-cru.h`",
    PCLK_OTPC_NS = 149,
    CLK_OTPC_NS = 150,
    CLK_OTPC_ARB = 151,
    CLK_OTPC_AUTO_RD_G = 152,
    CLK_OTP_PHY_G = 153,
);

// PMU I2C (I2C0) 在 PMU CRU 中
clk_id_group!(
    "RK3588 PMU I2C clock ID from Linux/u-boot `rk3588-cru.h`",
    PCLK_I2C0 = 646,
    CLK_I2C0 = 647,
);

// =============================================================================
// UART 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 UART APB clock ID from Linux/u-boot `rk3588-cru.h`",
    PCLK_UART1 = 171,
    PCLK_UART2 = 172,
    PCLK_UART3 = 173,
    PCLK_UART4 = 174,
    PCLK_UART5 = 175,
    PCLK_UART6 = 176,
    PCLK_UART7 = 177,
    PCLK_UART8 = 178,
    PCLK_UART9 = 179,
);

clk_id_group!(
    "RK3588 UART source, fractional, or serial clock ID from Linux/u-boot `rk3588-cru.h`",
    CLK_UART1_SRC = 180,
    CLK_UART1_FRAC = 181,
    CLK_UART1 = 182,
    SCLK_UART1 = 183,
    CLK_UART2_SRC = 184,
    CLK_UART2_FRAC = 185,
    CLK_UART2 = 186,
    SCLK_UART2 = 187,
    CLK_UART3_SRC = 188,
    CLK_UART3_FRAC = 189,
    CLK_UART3 = 190,
    SCLK_UART3 = 191,
    CLK_UART4_SRC = 192,
    CLK_UART4_FRAC = 193,
    CLK_UART4 = 194,
    SCLK_UART4 = 195,
    CLK_UART5_SRC = 196,
    CLK_UART5_FRAC = 197,
    CLK_UART5 = 198,
    SCLK_UART5 = 199,
    CLK_UART6_SRC = 200,
    CLK_UART6_FRAC = 201,
    CLK_UART6 = 202,
    SCLK_UART6 = 203,
    CLK_UART7_SRC = 204,
    CLK_UART7_FRAC = 205,
    CLK_UART7 = 206,
    SCLK_UART7 = 207,
    CLK_UART8_SRC = 208,
    CLK_UART8_FRAC = 209,
    CLK_UART8 = 210,
    SCLK_UART8 = 211,
    CLK_UART9_SRC = 212,
    CLK_UART9_FRAC = 213,
    CLK_UART9 = 214,
    SCLK_UART9 = 215,
);

// PMU UART (UART0) 在 PMU CRU 中
clk_id_group!(
    "RK3588 PMU UART0 clock ID from Linux/u-boot `rk3588-cru.h`",
    CLK_UART0_SRC = 683,
    CLK_UART0_FRAC = 684,
    CLK_UART0 = 685,
    SCLK_UART0 = 686,
    PCLK_UART0 = 687,
);

// =============================================================================
// SPI 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 SPI APB clock ID from Linux/u-boot `rk3588-cru.h`",
    PCLK_SPI0 = 158,
    PCLK_SPI1 = 159,
    PCLK_SPI2 = 160,
    PCLK_SPI3 = 161,
    PCLK_SPI4 = 162,
);

clk_id_group!(
    "RK3588 SPI operating clock ID from Linux/u-boot `rk3588-cru.h`",
    CLK_SPI0 = 163,
    CLK_SPI1 = 164,
    CLK_SPI2 = 165,
    CLK_SPI3 = 166,
    CLK_SPI4 = 167,
);

// =============================================================================
// PWM 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 PWM or capture clock ID from Linux/u-boot `rk3588-cru.h`",
    PCLK_PWM1 = 83,
    CLK_PWM1 = 84,
    CLK_PWM1_CAPTURE = 85,
    PCLK_PWM2 = 86,
    CLK_PWM2 = 87,
    CLK_PWM2_CAPTURE = 88,
    PCLK_PWM3 = 89,
    CLK_PWM3 = 90,
    CLK_PWM3_CAPTURE = 91,
);

// PMU PWM 在 PMU CRU 中
clk_id_group!(
    "RK3588 PMU PWM clock ID from Linux/u-boot `rk3588-cru.h`",
    PCLK_PMU1PWM = 676,
    CLK_PMU1PWM = 677,
    CLK_PMU1PWM_CAPTURE = 678,
);

// =============================================================================
// ADC 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 SARADC clock ID from Linux/u-boot `rk3588-cru.h`",
    PCLK_SARADC = 156,
    CLK_SARADC = 157,
);

clk_id_group!(
    "RK3588 TSADC clock ID from Linux/u-boot `rk3588-cru.h`",
    PCLK_TSADC = 169,
    CLK_TSADC = 170,
);

// =============================================================================
// 根时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 bus or root clock ID from Linux/u-boot `rk3588-cru.h`",
    ACLK_BUS_ROOT = 123,
    ACLK_TOP_ROOT = 270,
    PCLK_TOP_ROOT = 271,
    ACLK_LOW_TOP_ROOT = 272,
    ACLK_CENTER_ROOT = 216,
    ACLK_CENTER_LOW_ROOT = 217,
    HCLK_CENTER_ROOT = 218,
    PCLK_CENTER_ROOT = 219,
);

// =============================================================================
// SDMMC/EMMC/SFC 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 storage controller clock ID from Linux/u-boot `rk3588-cru.h`",
    HCLK_SDIO = 409,
    CCLK_SRC_SDIO = 410,
    SCLK_SDIO_DRV = 704,
    SCLK_SDIO_SAMPLE = 705,
    SCLK_SDMMC_DRV = 706,
    SCLK_SDMMC_SAMPLE = 707,
    HCLK_EMMC = 312,
    ACLK_EMMC = 313,
    CCLK_EMMC = 314,
    BCLK_EMMC = 315,
    TMCLK_EMMC = 316,
    SCLK_SFC = 317,
    HCLK_SFC = 318,
    HCLK_SFC_XIP = 319,
    HCLK_NVM_ROOT = 320,
    ACLK_NVM_ROOT = 321,
);

// =============================================================================
// NPU 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 NPU clock ID from Linux/u-boot `rk3588-cru.h`",
    ACLK_NPU1 = 290,
    HCLK_NPU1 = 291,
    ACLK_NPU2 = 292,
    HCLK_NPU2 = 293,
    HCLK_NPU_CM0_ROOT = 294,
    FCLK_NPU_CM0_CORE = 295,
    CLK_NPU_CM0_RTC = 296,
    PCLK_NPU_PVTM = 297,
    PCLK_NPU_GRF = 298,
    CLK_NPU_PVTM = 299,
    CLK_CORE_NPU_PVTM = 300,
    ACLK_NPU0 = 301,
    HCLK_NPU0 = 302,
    HCLK_NPU_ROOT = 303,
    CLK_NPU_DSU0 = 304,
    PCLK_NPU_ROOT = 305,
    PCLK_NPU_TIMER = 306,
    CLK_NPUTIMER_ROOT = 307,
    CLK_NPUTIMER0 = 308,
    CLK_NPUTIMER1 = 309,
    PCLK_NPU_WDT = 310,
    TCLK_NPU_WDT = 311,
);

// =============================================================================
// RGA 时钟 ID
// =============================================================================

// RGA2 bus clocks (gate positions in CLKGATE_CON45, see gate.rs). PR-1 brings up RGA2 only;
// the RGA3 core clock ids (ACLK_RGA3_0=442/HCLK_RGA3_0=441/CLK_RGA3_0_CORE=443,
// ACLK_RGA3_1=394/HCLK_RGA3_1=393/CLK_RGA3_1_CORE=395) are deferred with the RGA3 bring-up.
clk_id_group!(
    "RK3588 RGA2 clock ID from Linux/u-boot `rk3588-cru.h`",
    HCLK_RGA2 = 438,
    ACLK_RGA2 = 439,
    CLK_RGA2_CORE = 440,
);

// =============================================================================
// GMAC 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 GMAC clock ID from Linux/u-boot `rk3588-cru.h`",
    CLK_GMAC0_PTP_REF = 322,
    CLK_GMAC1_PTP_REF = 323,
    CLK_GMAC_125M = 324,
    CLK_GMAC_50M = 325,
);

// =============================================================================
// PCIe/PHP 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 PCIe/PHP clock ID from Linux/u-boot `rk3588-cru.h`",
    ACLK_PHP_GIC_ITS = 326,
    ACLK_MMU_PCIE = 327,
    ACLK_MMU_PHP = 328,
    ACLK_PCIE_4L_DBI = 329,
    ACLK_PCIE_2L_DBI = 330,
    ACLK_PCIE_1L0_DBI = 331,
    ACLK_PCIE_1L1_DBI = 332,
    ACLK_PCIE_1L2_DBI = 333,
    ACLK_PCIE_4L_MSTR = 334,
    ACLK_PCIE_2L_MSTR = 335,
    ACLK_PCIE_1L0_MSTR = 336,
    ACLK_PCIE_1L1_MSTR = 337,
    ACLK_PCIE_1L2_MSTR = 338,
    ACLK_PCIE_4L_SLV = 339,
    ACLK_PCIE_2L_SLV = 340,
    ACLK_PCIE_1L0_SLV = 341,
    ACLK_PCIE_1L1_SLV = 342,
    ACLK_PCIE_1L2_SLV = 343,
    PCLK_PCIE_4L = 344,
    PCLK_PCIE_2L = 345,
    PCLK_PCIE_1L0 = 347,
    PCLK_PCIE_1L1 = 348,
    PCLK_PCIE_1L2 = 349,
    CLK_PCIE_AUX0 = 350,
    CLK_PCIE_AUX1 = 351,
    CLK_PCIE_AUX2 = 352,
    CLK_PCIE_AUX3 = 353,
    CLK_PCIE_AUX4 = 354,
    CLK_PIPEPHY0_REF = 355,
    CLK_PIPEPHY1_REF = 356,
    CLK_PIPEPHY2_REF = 357,
    PCLK_PHP_ROOT = 358,
    ACLK_PCIE_ROOT = 361,
    ACLK_PHP_ROOT = 362,
    ACLK_PCIE_BRIDGE = 363,
);

// =============================================================================
// USB 时钟 ID
// =============================================================================

clk_id_group!(
    "RK3588 USB3OTG2 and pipe clock ID from Linux/u-boot `rk3588-cru.h`",
    ACLK_USB3OTG2 = 375,
    SUSPEND_CLK_USB3OTG2 = 376,
    REF_CLK_USB3OTG2 = 377,
    CLK_UTMI_OTG2 = 378,
    CLK_PIPEPHY0_PIPE_G = 379,
    CLK_PIPEPHY1_PIPE_G = 380,
    CLK_PIPEPHY2_PIPE_G = 381,
    CLK_PIPEPHY0_PIPE_ASIC_G = 382,
    CLK_PIPEPHY1_PIPE_ASIC_G = 383,
    CLK_PIPEPHY2_PIPE_ASIC_G = 384,
    CLK_PIPEPHY2_PIPE_U3_G = 385,
    CLK_PCIE1L2_PIPE = 386,
    CLK_PCIE4L_PIPE = 387,
    CLK_PCIE2L_PIPE = 388,
    PCLK_PCIE_COMBO_PIPE_PHY0 = 389,
    PCLK_PCIE_COMBO_PIPE_PHY1 = 390,
    PCLK_PCIE_COMBO_PIPE_PHY2 = 391,
    PCLK_PCIE_COMBO_PIPE_PHY = 392,
);

clk_id_group!(
    "RK3588 USB host/OTG clock ID from Linux/u-boot `rk3588-cru.h`",
    ACLK_USB_ROOT = 411,
    HCLK_USB_ROOT = 412,
    HCLK_HOST0 = 413,
    HCLK_HOST_ARB0 = 414,
    HCLK_HOST1 = 415,
    HCLK_HOST_ARB1 = 416,
    ACLK_USB3OTG0 = 417,
    SUSPEND_CLK_USB3OTG0 = 418,
    REF_CLK_USB3OTG0 = 419,
    ACLK_USB3OTG1 = 420,
    SUSPEND_CLK_USB3OTG1 = 421,
    REF_CLK_USB3OTG1 = 422,
    UTMI_OHCI_CLK48_HOST0 = 423,
    UTMI_OHCI_CLK48_HOST1 = 424,
);

clk_id_group!(
    "RK3588 USB core or DisplayPort PHY clock ID from Linux/u-boot `rk3588-cru.h`",
    ACLK_USB = 611,
    HCLK_USB = 612,
    PCLK_USBDPPHY0 = 617,
    PCLK_USBDPPHY1 = 618,
    USBDP_PHY0_IMMORTAL = 639,
    USBDP_PHY1_IMMORTAL = 640,
);

clk_id_group!(
    "RK3588 USB/pipe PHY reference clock ID from Linux/u-boot `rk3588-cru.h`",
    CLK_USB2PHY_HDPTXRXPHY_REF = 693,
    CLK_USBDPPHY_MIPIDCPPHY_REF = 694,
    CLK_REF_PIPE_PHY0_OSC_SRC = 695,
    CLK_REF_PIPE_PHY1_OSC_SRC = 696,
    CLK_REF_PIPE_PHY2_OSC_SRC = 697,
    CLK_REF_PIPE_PHY0_PLL_SRC = 698,
    CLK_REF_PIPE_PHY1_PLL_SRC = 699,
    CLK_REF_PIPE_PHY2_PLL_SRC = 700,
    CLK_REF_PIPE_PHY0 = 701,
    CLK_REF_PIPE_PHY1 = 702,
    CLK_REF_PIPE_PHY2 = 703,
);
clk_id_group!(
    "RK3588 PCIe1 pipe clock ID from Linux/u-boot `rk3588-cru.h`",
    CLK_PCIE1L0_PIPE = 708,
    CLK_PCIE1L1_PIPE = 709,
);

// =============================================================================
// JPEG 解码器 (VDPU) 时钟 ID
//
// 注意：436/437 是本 crate 内部使用的合成 ClkId（仅作为 gate 表的查找键），并非
// RK3588 设备树绑定编号。规范的 ACLK/HCLK_JPEG_DECODER = 421/422 在本文件中已被
// 既有的 USB3OTG1 条目占用（SUSPEND_CLK_USB3OTG1=421, REF_CLK_USB3OTG1=422），
// 故改用未占用的 436/437 作键。实际硬件门控由 gate.rs 中经核对的
// CLKGATE_CON(45) bit 2/3 选择，与此键值无关。
// =============================================================================
clk_id_group!(
    "Synthetic RK3588 JPEG decoder gate lookup key; not an rk3588-cru.h binding",
    ACLK_JPEG_DECODER = 436,
    HCLK_JPEG_DECODER = 437,
);

/// USB host 3.0 compatibility alias for `PCLK_PHP_ROOT`.
pub const PCLK_PHP_USBHOST3_0: ClkId = PCLK_PHP_ROOT;
/// USB host 3.0 compatibility alias for `CLK_PIPEPHY2_PIPE_U3_G`.
pub const CLK_PIPE_USBHOST3_0: ClkId = CLK_PIPEPHY2_PIPE_U3_G;
/// USB OTG0 compatibility alias for `REF_CLK_USB3OTG0`.
pub const CLK_REF_USB3OTG0: ClkId = REF_CLK_USB3OTG0;
/// USB OTG0 compatibility alias for `SUSPEND_CLK_USB3OTG0`.
pub const CLK_SUSPEND_USB3OTG0: ClkId = SUSPEND_CLK_USB3OTG0;
/// USB OTG1 compatibility alias for `REF_CLK_USB3OTG1`.
pub const CLK_REF_USB3OTG1: ClkId = REF_CLK_USB3OTG1;
/// USB OTG1 compatibility alias for `SUSPEND_CLK_USB3OTG1`.
pub const CLK_SUSPEND_USB3OTG1: ClkId = SUSPEND_CLK_USB3OTG1;
/// USB host 3.0 compatibility alias for `ACLK_USB3OTG2`.
pub const ACLK_USBHOST3_0: ClkId = ACLK_USB3OTG2;
/// USB host 3.0 compatibility alias for `SUSPEND_CLK_USB3OTG2`.
pub const CLK_SUSPEND_USBHOST3_0: ClkId = SUSPEND_CLK_USB3OTG2;
/// USB host 3.0 compatibility alias for `REF_CLK_USB3OTG2`.
pub const CLK_REF_USBHOST3_0: ClkId = REF_CLK_USB3OTG2;
/// USB host 3.0 compatibility alias for `CLK_UTMI_OTG2`.
pub const CLK_UTMI_USBHOST3_0: ClkId = CLK_UTMI_OTG2;
/// USB host 0 compatibility alias for `HCLK_HOST0`.
pub const CLK_USBHOST0: ClkId = HCLK_HOST0;
/// USB host 0 arbiter compatibility alias for `HCLK_HOST_ARB0`.
pub const CLK_USBHOST0_ARB: ClkId = HCLK_HOST_ARB0;
/// USB host 1 compatibility alias for `HCLK_HOST1`.
pub const CLK_USBHOST1: ClkId = HCLK_HOST1;
/// USB host 1 arbiter compatibility alias for `HCLK_HOST_ARB1`.
pub const CLK_USBHOST1_ARB: ClkId = HCLK_HOST_ARB1;

// =============================================================================
// 辅助函数：时钟类型判断和外设编号提取
// =============================================================================

/// 判断时钟 ID 是否为 PLL
pub fn is_pll_clk(clk_id: ClkId) -> bool {
    (PLL_B0PLL..=PLL_PPLL).contains(&clk_id)
}

/// 判断时钟 ID 是否为 I2C
pub fn is_i2c_clk(clk_id: ClkId) -> bool {
    // PMU I2C0: PCLK_I2C0, CLK_I2C0
    // I2C1-8: PCLK_I2C1-8, CLK_I2C1-8
    (PCLK_I2C0..=CLK_I2C0).contains(&clk_id) || (PCLK_I2C1..=CLK_I2C8).contains(&clk_id)
}

/// 判断时钟 ID 是否为 UART
pub fn is_uart_clk(clk_id: ClkId) -> bool {
    (CLK_UART0_SRC..= PCLK_UART0).contains(&clk_id)      // UART0 (PMU)
        || ( PCLK_UART1..= SCLK_UART9).contains(&clk_id) // UART1-9
}

/// 判断时钟 ID 是否为 SPI
pub fn is_spi_clk(clk_id: ClkId) -> bool {
    (PCLK_SPI0..=CLK_SPI4).contains(&clk_id)
}

/// 判断时钟 ID 是否为 PWM
pub fn is_pwm_clk(clk_id: ClkId) -> bool {
    // PWM1-3: 83-91, PMU1PWM: 676-678
    (PCLK_PWM1..=CLK_PWM3_CAPTURE).contains(&clk_id)
        || (PCLK_PMU1PWM..=CLK_PMU1PWM_CAPTURE).contains(&clk_id)
}

/// 判断时钟 ID 是否为 ADC
pub fn is_adc_clk(clk_id: ClkId) -> bool {
    // SARADC: 156-157, TSADC: 169-170
    (PCLK_SARADC..=CLK_SARADC).contains(&clk_id) || (PCLK_TSADC..=CLK_TSADC).contains(&clk_id)
}

/// 判断时钟 ID 是否为 MMC/EMMC/SDIO/SFC
pub fn is_mmc_clk(clk_id: ClkId) -> bool {
    matches!(
        clk_id,
        HCLK_SDIO
            | HCLK_EMMC
            | ACLK_EMMC
            | CCLK_EMMC
            | BCLK_EMMC
            | TMCLK_EMMC
            | SCLK_SFC
            | HCLK_SFC
            | HCLK_SFC_XIP
            | HCLK_NVM_ROOT
            | ACLK_NVM_ROOT
            | CCLK_SRC_SDIO
            | SCLK_SDIO_DRV
            | SCLK_SDIO_SAMPLE
            | SCLK_SDMMC_DRV
            | SCLK_SDMMC_SAMPLE
    )
}

/// 判断时钟 ID 是否为 NPU
pub fn is_npu_clk(clk_id: ClkId) -> bool {
    (ACLK_NPU1..=TCLK_NPU_WDT).contains(&clk_id)
}

/// 判断时钟 ID 是否为 USB
///
/// USB 时钟包括：
/// - 可配置频率时钟：ACLK_USB_ROOT, HCLK_USB_ROOT, CLK_UTMI_OTG2,
///   PCLK_PHP_USBHOST3_0, ACLK_USB, HCLK_USB
/// - 固定频率门控时钟：其他所有 USB 时钟
pub fn is_usb_clk(clk_id: ClkId) -> bool {
    // 可配置频率时钟
    let configurable = matches!(
        clk_id,
        ACLK_USB_ROOT
            | HCLK_USB_ROOT
            | CLK_UTMI_OTG2
            | PCLK_PHP_USBHOST3_0
            | CLK_USB2PHY_HDPTXRXPHY_REF
            | CLK_USBDPPHY_MIPIDCPPHY_REF
            | ACLK_USB
            | HCLK_USB
    );

    // 固定频率门控时钟
    let gates = matches!(
        clk_id,
        ACLK_USB3OTG2
            | SUSPEND_CLK_USB3OTG2
            | REF_CLK_USB3OTG2
            | ACLK_USB3OTG0
            | SUSPEND_CLK_USB3OTG0
            | REF_CLK_USB3OTG0
            | ACLK_USB3OTG1
            | SUSPEND_CLK_USB3OTG1
            | REF_CLK_USB3OTG1
            | HCLK_HOST0
            | HCLK_HOST_ARB0
            | HCLK_HOST1
            | HCLK_HOST_ARB1
            | CLK_PIPE_USBHOST3_0
            | PCLK_USBDPPHY0
            | PCLK_USBDPPHY1
            | USBDP_PHY0_IMMORTAL
            | USBDP_PHY1_IMMORTAL
    );

    configurable || gates
}

/// 判断时钟 ID 是否为 PCIe/PHP 相关时钟
pub fn is_pcie_clk(clk_id: ClkId) -> bool {
    let gates = matches!(
        clk_id,
        ACLK_PHP_GIC_ITS
            | ACLK_MMU_PCIE
            | ACLK_MMU_PHP
            | ACLK_PCIE_4L_DBI
            | ACLK_PCIE_2L_DBI
            | ACLK_PCIE_1L0_DBI
            | ACLK_PCIE_1L1_DBI
            | ACLK_PCIE_1L2_DBI
            | ACLK_PCIE_4L_MSTR
            | ACLK_PCIE_2L_MSTR
            | ACLK_PCIE_1L0_MSTR
            | ACLK_PCIE_1L1_MSTR
            | ACLK_PCIE_1L2_MSTR
            | ACLK_PCIE_4L_SLV
            | ACLK_PCIE_2L_SLV
            | ACLK_PCIE_1L0_SLV
            | ACLK_PCIE_1L1_SLV
            | ACLK_PCIE_1L2_SLV
            | PCLK_PCIE_4L
            | PCLK_PCIE_2L
            | PCLK_PCIE_1L0
            | PCLK_PCIE_1L1
            | PCLK_PCIE_1L2
            | CLK_PCIE_AUX0
            | CLK_PCIE_AUX1
            | CLK_PCIE_AUX2
            | CLK_PCIE_AUX3
            | CLK_PCIE_AUX4
            | CLK_PIPEPHY0_REF
            | CLK_PIPEPHY1_REF
            | CLK_PIPEPHY2_REF
            | PCLK_PHP_ROOT
            | ACLK_PCIE_ROOT
            | ACLK_PHP_ROOT
            | ACLK_PCIE_BRIDGE
            | CLK_PCIE4L_PIPE
            | CLK_PCIE2L_PIPE
            | CLK_PIPEPHY0_PIPE_G
            | CLK_PIPEPHY1_PIPE_G
            | CLK_PIPEPHY2_PIPE_G
            | CLK_PIPEPHY0_PIPE_ASIC_G
            | CLK_PIPEPHY1_PIPE_ASIC_G
            | CLK_PIPEPHY2_PIPE_ASIC_G
            | CLK_PCIE1L2_PIPE
            | CLK_PCIE1L0_PIPE
            | CLK_PCIE1L1_PIPE
            | PCLK_PCIE_COMBO_PIPE_PHY0
            | PCLK_PCIE_COMBO_PIPE_PHY1
            | PCLK_PCIE_COMBO_PIPE_PHY2
            | PCLK_PCIE_COMBO_PIPE_PHY
            | CLK_REF_PIPE_PHY0_OSC_SRC
            | CLK_REF_PIPE_PHY1_OSC_SRC
            | CLK_REF_PIPE_PHY2_OSC_SRC
            | CLK_REF_PIPE_PHY0_PLL_SRC
            | CLK_REF_PIPE_PHY1_PLL_SRC
            | CLK_REF_PIPE_PHY2_PLL_SRC
            | CLK_REF_PIPE_PHY0
            | CLK_REF_PIPE_PHY1
            | CLK_REF_PIPE_PHY2
    );

    gates
}

/// 获取 I2C 编号 (0-8)
///
/// # 返回
///
/// 返回 I2C 编号，如果不是 I2C 时钟则返回 None
pub fn get_i2c_num(clk_id: ClkId) -> Option<u32> {
    // I2C0 (PMU): PCLK_I2C0, CLK_I2C0
    if (PCLK_I2C0..=CLK_I2C0).contains(&clk_id) {
        Some(0)
    }
    // I2C1-8: PCLK 和 CLK 交替出现
    else if (PCLK_I2C1..=CLK_I2C8).contains(&clk_id) {
        match clk_id {
            CLK_I2C1 | PCLK_I2C1 => Some(1),
            CLK_I2C2 | PCLK_I2C2 => Some(2),
            CLK_I2C3 | PCLK_I2C3 => Some(3),
            CLK_I2C4 | PCLK_I2C4 => Some(4),
            CLK_I2C5 | PCLK_I2C5 => Some(5),
            CLK_I2C6 | PCLK_I2C6 => Some(6),
            CLK_I2C7 | PCLK_I2C7 => Some(7),
            CLK_I2C8 | PCLK_I2C8 => Some(8),
            _ => None,
        }
    } else {
        None
    }
}

/// 获取 UART 编号 (0-9)
///
/// # 返回
///
/// 返回 UART 编号，如果不是 UART 时钟则返回 None
pub fn get_uart_num(clk_id: ClkId) -> Option<u32> {
    if (CLK_UART0_SRC..=PCLK_UART0).contains(&clk_id) {
        Some(0) // UART0 (PMU)
    } else if (PCLK_UART1..=SCLK_UART1).contains(&clk_id) {
        Some(1) // UART1
    } else if (CLK_UART2_SRC..=SCLK_UART2).contains(&clk_id) {
        Some(2) // UART2
    } else if (CLK_UART3_SRC..=SCLK_UART3).contains(&clk_id) {
        Some(3) // UART3
    } else if (CLK_UART4_SRC..=SCLK_UART4).contains(&clk_id) {
        Some(4) // UART4
    } else if (CLK_UART5_SRC..=SCLK_UART5).contains(&clk_id) {
        Some(5) // UART5
    } else if (CLK_UART6_SRC..=SCLK_UART6).contains(&clk_id) {
        Some(6) // UART6
    } else if (CLK_UART7_SRC..=SCLK_UART7).contains(&clk_id) {
        Some(7) // UART7
    } else if (CLK_UART8_SRC..=SCLK_UART8).contains(&clk_id) {
        Some(8) // UART8
    } else if (CLK_UART9_SRC..=SCLK_UART9).contains(&clk_id) {
        Some(9) // UART9
    } else {
        None
    }
}

/// 获取 SPI 编号 (0-4)
///
/// # 返回
///
/// 返回 SPI 编号，如果不是 SPI 时钟则返回 None
pub fn get_spi_num(clk_id: ClkId) -> Option<u32> {
    // SPI0-4: PCLK 和 CLK 交替出现
    if (PCLK_SPI0..=CLK_SPI4).contains(&clk_id) {
        match clk_id {
            PCLK_SPI0 | CLK_SPI0 => Some(0),
            PCLK_SPI1 | CLK_SPI1 => Some(1),
            PCLK_SPI2 | CLK_SPI2 => Some(2),
            PCLK_SPI3 | CLK_SPI3 => Some(3),
            PCLK_SPI4 | CLK_SPI4 => Some(4),
            _ => None,
        }
    } else {
        None
    }
}

// =============================================================================
// 单元测试
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clk_id_values_match_uboot() {
        // PLL
        assert_eq!(PLL_GPLL.value(), 7);
        assert_eq!(PLL_CPLL.value(), 6);

        // I2C
        assert_eq!(CLK_I2C0.value(), 647, "CLK_I2C0 should match u-boot (647)");
        assert_eq!(CLK_I2C1.value(), 141, "CLK_I2C1 should match u-boot (141)");
        assert_eq!(
            PCLK_I2C0.value(),
            646,
            "PCLK_I2C0 should match u-boot (646)"
        );
        assert_eq!(
            PCLK_I2C1.value(),
            133,
            "PCLK_I2C1 should match u-boot (133)"
        );

        // UART
        assert_eq!(
            CLK_UART0.value(),
            685,
            "CLK_UART0 should match u-boot (685)"
        );
        assert_eq!(
            CLK_UART1.value(),
            182,
            "CLK_UART1 should match u-boot (182)"
        );
        assert_eq!(
            PCLK_UART0.value(),
            687,
            "PCLK_UART0 should match u-boot (687)"
        );
        assert_eq!(
            PCLK_UART1.value(),
            171,
            "PCLK_UART1 should match u-boot (171)"
        );
        assert_eq!(
            SCLK_UART0.value(),
            686,
            "SCLK_UART0 should match u-boot (686)"
        );
        assert_eq!(
            SCLK_UART1.value(),
            183,
            "SCLK_UART1 should match u-boot (183)"
        );

        // SPI
        assert_eq!(CLK_SPI0.value(), 163, "CLK_SPI0 should match u-boot (163)");
        assert_eq!(
            PCLK_SPI0.value(),
            158,
            "PCLK_SPI0 should match u-boot (158)"
        );

        // PWM
        assert_eq!(CLK_PWM1.value(), 84, "CLK_PWM1 should match u-boot (84)");
        assert_eq!(
            CLK_PMU1PWM.value(),
            677,
            "CLK_PMU1PWM should match u-boot (677)"
        );

        // ADC
        assert_eq!(
            CLK_SARADC.value(),
            157,
            "CLK_SARADC should match u-boot (157)"
        );
        assert_eq!(
            CLK_TSADC.value(),
            170,
            "CLK_TSADC should match u-boot (170)"
        );
    }

    #[test]
    fn test_is_pll_clk() {
        assert!(is_pll_clk(PLL_GPLL));
        assert!(is_pll_clk(PLL_CPLL));
        assert!(!is_pll_clk(CLK_I2C1));
    }

    #[test]
    fn test_is_i2c_clk() {
        assert!(is_i2c_clk(CLK_I2C1));
        assert!(is_i2c_clk(CLK_I2C8));
        assert!(is_i2c_clk(PCLK_I2C0));
        assert!(!is_i2c_clk(CLK_UART0));
    }

    #[test]
    fn test_is_uart_clk() {
        assert!(is_uart_clk(CLK_UART0));
        assert!(is_uart_clk(CLK_UART9));
        assert!(is_uart_clk(PCLK_UART1));
        assert!(is_uart_clk(SCLK_UART4));
        assert!(!is_uart_clk(CLK_I2C1));
    }

    #[test]
    fn test_is_spi_clk() {
        assert!(is_spi_clk(CLK_SPI0));
        assert!(is_spi_clk(PCLK_SPI4));
        assert!(!is_spi_clk(CLK_UART0));
    }

    #[test]
    fn test_is_pwm_clk() {
        assert!(is_pwm_clk(CLK_PWM1));
        assert!(is_pwm_clk(CLK_PMU1PWM));
        assert!(!is_pwm_clk(CLK_UART0));
    }

    #[test]
    fn test_get_i2c_num() {
        assert_eq!(get_i2c_num(CLK_I2C1), Some(1));
        assert_eq!(get_i2c_num(CLK_I2C8), Some(8));
        assert_eq!(get_i2c_num(PCLK_I2C0), Some(0));
        assert_eq!(get_i2c_num(CLK_UART0), None);
    }

    #[test]
    fn test_get_uart_num() {
        assert_eq!(get_uart_num(CLK_UART0), Some(0));
        assert_eq!(get_uart_num(CLK_UART9), Some(9));
        assert_eq!(get_uart_num(PCLK_UART1), Some(1));
        assert_eq!(get_uart_num(SCLK_UART4), Some(4));
        assert_eq!(get_uart_num(CLK_I2C1), None);
    }

    #[test]
    fn test_get_uart_num_with_boundaries() {
        // 测试每个 UART 的边界时钟
        // UART0 (PMU)
        assert_eq!(get_uart_num(CLK_UART0_SRC), Some(0));
        assert_eq!(get_uart_num(PCLK_UART0), Some(0));

        // UART1
        assert_eq!(get_uart_num(PCLK_UART1), Some(1));
        assert_eq!(get_uart_num(SCLK_UART1), Some(1));

        // UART2
        assert_eq!(get_uart_num(CLK_UART2_SRC), Some(2));
        assert_eq!(get_uart_num(SCLK_UART2), Some(2));

        // UART3
        assert_eq!(get_uart_num(CLK_UART3_SRC), Some(3));
        assert_eq!(get_uart_num(SCLK_UART3), Some(3));

        // UART4
        assert_eq!(get_uart_num(CLK_UART4_SRC), Some(4));
        assert_eq!(get_uart_num(SCLK_UART4), Some(4));

        // UART5
        assert_eq!(get_uart_num(CLK_UART5_SRC), Some(5));
        assert_eq!(get_uart_num(SCLK_UART5), Some(5));

        // UART6
        assert_eq!(get_uart_num(CLK_UART6_SRC), Some(6));
        assert_eq!(get_uart_num(SCLK_UART6), Some(6));

        // UART7
        assert_eq!(get_uart_num(CLK_UART7_SRC), Some(7));
        assert_eq!(get_uart_num(SCLK_UART7), Some(7));

        // UART8
        assert_eq!(get_uart_num(CLK_UART8_SRC), Some(8));
        assert_eq!(get_uart_num(SCLK_UART8), Some(8));

        // UART9
        assert_eq!(get_uart_num(CLK_UART9_SRC), Some(9));
        assert_eq!(get_uart_num(SCLK_UART9), Some(9));
    }

    #[test]
    fn test_get_spi_num() {
        assert_eq!(get_spi_num(CLK_SPI0), Some(0));
        assert_eq!(get_spi_num(CLK_SPI4), Some(4));
        assert_eq!(get_spi_num(PCLK_SPI2), Some(2));
        assert_eq!(get_spi_num(CLK_UART0), None);
    }
}
