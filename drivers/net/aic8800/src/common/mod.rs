//! Constants and device identities shared by the AIC firmware, protocol,
//! device-state, and optional RDIF adapter modules.

// ============================================================
// SDIO Vendor / Device ID
// ============================================================
/// SDIO vendor ID reported by AIC8801 devices.
pub const VID_AIC8801: u16 = 0x5449;
/// SDIO vendor ID reported by AIC8800DC devices.
pub const VID_AIC8800DC: u16 = 0xc8a1;
/// SDIO vendor ID reported by AIC8800D80 devices.
pub const VID_AIC8800D80: u16 = 0xc8a1;
/// SDIO vendor ID reported by AIC8800D80X2 devices.
pub const VID_AIC8800D80X2: u16 = 0xc8a1;

/// SDIO device ID paired with [`VID_AIC8801`] for AIC8801 devices.
pub const DID_AIC8801: u16 = 0x0145;
/// SDIO device ID paired with [`VID_AIC8800DC`] for AIC8800DC devices.
pub const DID_AIC8800DC: u16 = 0xc08d;
/// SDIO device ID paired with [`VID_AIC8800D80`] for AIC8800D80 devices.
pub const DID_AIC8800D80: u16 = 0x0082;
/// SDIO device ID paired with [`VID_AIC8800D80X2`] for AIC8800D80X2 devices.
pub const DID_AIC8800D80X2: u16 = 0x2082;

// ============================================================
// 芯片版本常量
// ============================================================
/// Revision code for U01 silicon in the low six bits of a revision word.
pub const CHIP_REV_U01: u8 = 1;
/// Revision code for U02 silicon in the low six bits of a revision word.
pub const CHIP_REV_U02: u8 = 3;
/// Revision code for U03 silicon in the low six bits of a revision word.
pub const CHIP_REV_U03: u8 = 7;
/// Revision code for U04 silicon in the low six bits of a revision word.
pub const CHIP_REV_U04: u8 = 7;

/// 芯片版本寄存器地址
pub const CHIP_REV_ADDR: u32 = 0x4050_0000;
/// 芯片版本号高 16 位位移量
pub const CHIP_REV_HIGH_SHIFT: u32 = 16;
/// 芯片版本号掩码 (低 6 位)
pub const CHIP_REV_MASK: u32 = 0x3F;
/// 芯片 ID 高性能标志掩码
pub const CHIP_ID_H_MASK: u32 = 0xC0;
/// 芯片 ID 高性能标志值
pub const CHIP_ID_H_VALUE: u32 = 0xC0;

// ============================================================
// SDIO 功能寄存器 — V1 (AIC8801/DC/DW)
// ============================================================
/// SDIO function block size in bytes used during AIC Wi-Fi startup.
pub const SDIOWIFI_FUNC_BLOCKSIZE: u16 = 512;
/// V1 function-register offset of the byte-mode receive length.
pub const SDIOWIFI_BYTEMODE_LEN_REG: u32 = 0x02;
/// V1 function-register offset for interrupt configuration and status.
pub const SDIOWIFI_INTR_CONFIG_REG: u32 = 0x04;
/// V1 function-register offset for the sleep control/status byte.
pub const SDIOWIFI_SLEEP_REG: u32 = 0x05;
/// V1 function-register offset of the host-to-firmware FIFO.
pub const SDIOWIFI_WR_FIFO_ADDR: u32 = 0x07;
/// V1 function-register offset of the firmware-to-host FIFO.
pub const SDIOWIFI_RD_FIFO_ADDR: u32 = 0x08;
/// V1 function-register offset used to wake the device.
pub const SDIOWIFI_WAKEUP_REG: u32 = 0x09;
/// V1 function-register offset for the transmit flow-control credits.
pub const SDIOWIFI_FLOW_CTRL_REG: u32 = 0x0A;
/// V1 function-register offset used to select block-register access.
pub const SDIOWIFI_REGISTER_BLOCK: u32 = 0x0B;
/// V1 function-register offset that enables byte-mode transfers.
pub const SDIOWIFI_BYTEMODE_ENABLE_REG: u32 = 0x11;
/// V1 function-register offset reporting receive blocks or byte-mode status.
pub const SDIOWIFI_BLOCK_CNT_REG: u32 = 0x12;
/// Seven-bit mask isolating V1 transmit credits in a flow-control byte.
pub const SDIOWIFI_FLOWCTRL_MASK: u8 = 0x7F;

// ============================================================
// SDIO 功能寄存器 — V3 (D80/D80X2)
// ============================================================
/// V3 function-register offset of the interrupt-enable bits.
pub const SDIOWIFI_INTR_ENABLE_REG_V3: u32 = 0x00;
/// V3 function-register offset of sleep status, including the ready bit.
pub const SDIOWIFI_SLEEP_REG_V3: u32 = 0x01;
/// V3 function-register offset used to wake the device.
pub const SDIOWIFI_WAKEUP_REG_V3: u32 = 0x02;
/// V3 function-1 register offset for transmit flow-control credits.
pub const SDIOWIFI_FLOW_CTRL_Q1_REG_V3: u32 = 0x03;
/// V3 function-register offset for block-count and other-interrupt status.
pub const SDIOWIFI_MISC_INT_STATUS_REG_V3: u32 = 0x04;
/// V3 function-register offset for the low byte-mode receive length.
pub const SDIOWIFI_BYTEMODE_LEN_REG_V3: u32 = 0x05;
/// V3 function-register offset for the high byte-mode receive length.
pub const SDIOWIFI_BYTEMODE_LEN_MSB_REG_V3: u32 = 0x06;
/// V3 function-register offset that enables byte-mode transfers.
pub const SDIOWIFI_BYTEMODE_ENABLE_REG_V3: u32 = 0x07;
/// V3 function-register offset for miscellaneous device control.
pub const SDIOWIFI_MISC_CTRL_REG_V3: u32 = 0x08;
/// V3 function-2 register offset for transmit flow-control credits.
pub const SDIOWIFI_FLOW_CTRL_Q2_REG_V3: u32 = 0x09;
/// V3 function-register offset for the clock-test result.
pub const SDIOWIFI_CLK_TEST_RESULT_REG_V3: u32 = 0x0A;
/// V3 function-register offset of the firmware-to-host FIFO.
pub const SDIOWIFI_RD_FIFO_ADDR_V3: u32 = 0x0F;
/// V3 function-register offset of the host-to-firmware FIFO.
pub const SDIOWIFI_WR_FIFO_ADDR_V3: u32 = 0x10;

/// V3 芯片唤醒写入值
pub const SDIOWIFI_V3_WAKEUP_VALUE: u8 = 0x11;
/// V3 芯片就绪标志位
pub const SDIOWIFI_V3_SLEEP_READY_BIT: u8 = 0x10;

// ============================================================
// SDIO 帧类型
// ============================================================
// RX aggregates use type 0. The vendor FULLMAC transmit path uses type 1 for
// Ethernet payloads even though the vendor enum only names the RX value.
/// SDIO receive aggregate frame carrying Ethernet data frames.
pub const SDIO_TYPE_DATA: u8 = 0x00;
/// SDIO transmit frame type for Ethernet payload writes.
pub const SDIO_TYPE_DATA_TX: u8 = 0x01;
/// Base SDIO frame type reserved for configuration traffic.
pub const SDIO_TYPE_CFG: u8 = 0x10;
/// SDIO configuration frame carrying a command request or response.
pub const SDIO_TYPE_CFG_CMD_RSP: u8 = 0x11;
/// SDIO configuration frame carrying a data confirmation.
pub const SDIO_TYPE_CFG_DATA_CFM: u8 = 0x12;
/// SDIO configuration frame carrying firmware print output.
pub const SDIO_TYPE_CFG_PRINT: u8 = 0x13;

// ============================================================
// 任务 ID
// ============================================================
/// LMAC destination task ID for debug and service messages.
pub const TASK_DBG: u16 = 1;
/// LMAC source task ID that identifies the host driver.
pub const DRV_TASK_ID: u16 = 100;

// ============================================================
// LMAC 消息 ID 计算
// ============================================================
/// Bit shift that places an LMAC task ID in the message-ID field.
pub const LMAC_MSG_ID_SHIFT: u16 = 10;
/// First message ID in the debug task's LMAC message-ID range.
pub const LMAC_FIRST_DBG: u16 = TASK_DBG << LMAC_MSG_ID_SHIFT;

// ============================================================
// Host start app 类型
// ============================================================
/// Firmware boot-mode value requesting automatic application startup.
pub const HOST_START_APP_AUTO: u32 = 1;
/// Firmware boot-mode value for a custom application startup sequence.
pub const HOST_START_APP_CUSTOM: u32 = 2;
/// Firmware boot-mode value that enters a supplied function address.
pub const HOST_START_APP_FNCALL: u32 = 4;
/// Firmware boot-mode value used for a dummy startup request.
pub const HOST_START_APP_DUMMY: u32 = 5;

// ============================================================
// 时钟
// ============================================================
/// SDIO clock frequency in hertz used while starting firmware.
pub const FIRMWARE_START_CLOCK_FREQ: u32 = 400_000;
/// Nominal SDIO clock frequency in hertz for normal device operation.
pub const DEFAULT_CLOCK_FREQ: u32 = 25_000_000;

// ============================================================
// 芯片型号
// ============================================================
/// AIC Wi-Fi chip variants recognized by SDIO identity or profile selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipVariant {
    /// AIC8801 variant; recognized by SDIO ID but without a bundled profile.
    Aic8801,
    /// AIC8800DC variant, backed by the DC startup and firmware profile.
    Aic8800DC,
    /// AIC8800DW variant; no startup or firmware profile is bundled.
    Aic8800DW,
    /// AIC8800D80 variant, backed by the D80 startup and firmware profile.
    Aic8800D80,
    /// AIC8800D80X2 variant; recognized by SDIO ID without a bundled profile.
    Aic8800D80X2,
    /// No known SDIO vendor/device pair matched.
    Unknown,
}

impl ChipVariant {
    /// Classifies an SDIO vendor/device ID pair as a known chip variant.
    ///
    /// Returns [`Self::Unknown`] when the pair does not match a recognized
    /// AIC device.
    pub fn from_vid_did(vid: u16, did: u16) -> Self {
        match (vid, did) {
            (VID_AIC8801, DID_AIC8801) => Self::Aic8801,
            (VID_AIC8800DC, DID_AIC8800DC) => Self::Aic8800DC,
            (VID_AIC8800D80, DID_AIC8800D80) => Self::Aic8800D80,
            (VID_AIC8800D80X2, DID_AIC8800D80X2) => Self::Aic8800D80X2,
            _ => Self::Unknown,
        }
    }
}

/// CRC-8 with polynomial 0x107 (X^8 + X^2 + X + 1)
/// Used by AIC8800D80/D80X2 for SDIO transport header CRC
pub fn crc8_ponl_107(data: &[u8]) -> u8 {
    let mut crc: u8 = 0;
    for &byte in data {
        let mut mask: u8 = 0x80;
        while mask > 0 {
            if crc & 0x80 != 0 {
                crc = crc.wrapping_shl(1) ^ 0x07;
            } else {
                crc = crc.wrapping_shl(1);
            }
            if byte & mask != 0 {
                crc ^= 0x07;
            }
            mask >>= 1;
        }
    }
    crc
}

/// 芯片修订信息
#[derive(Debug, Clone, Copy)]
pub struct ChipRevision {
    /// Revision code extracted from the chip-revision word.
    pub rev: u8,
    /// Whether the high-performance chip-ID value (`0xC0`) is set.
    pub is_chip_id_h: bool,
}
