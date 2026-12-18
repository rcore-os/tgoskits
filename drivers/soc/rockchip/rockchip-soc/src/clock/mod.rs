use alloc::vec::Vec;

use crate::{Mmio, RstId, SocType};

mod error;
pub mod pll;

pub use error::*;

def_id!(ClkId, u64);

impl From<u32> for ClkId {
    fn from(value: u32) -> Self {
        Self(value as _)
    }
}

/// Hardware reset operations exposed by a Rockchip clock and reset unit.
pub trait ResetOp {
    /// Asserts reset for `id`, holding the selected block in reset.
    fn reset_assert(&mut self, id: RstId);

    /// Deasserts reset for `id`, allowing the selected block to run.
    fn reset_deassert(&mut self, id: RstId);
}

/// Clock-gating and rate-control operations exposed by a Rockchip CRU.
pub trait ClockOp {
    /// 使能时钟
    ///
    /// 清除时钟门控 bit，使时钟输出到外设
    ///
    /// # 参数
    ///
    /// * `id` - 时钟 ID
    ///
    /// # 返回
    ///
    /// 成功返回 Ok(())，失败返回 Err
    ///
    /// # 示例
    ///
    /// ```rust,ignore
    /// cru.clk_enable(CLK_I2C1)?;
    /// ```
    fn clk_enable(&mut self, id: ClkId) -> ClockResult<()>;

    /// 禁止时钟
    ///
    /// 设置时钟门控 bit，停止时钟输出
    ///
    /// # 参数
    ///
    /// * `id` - 时钟 ID
    ///
    /// # 返回
    ///
    /// 成功返回 Ok(())，失败返回 Err
    ///
    /// # 示例
    ///
    /// ```rust,ignore
    /// cru.clk_disable(CLK_I2C1)?;
    /// ```
    fn clk_disable(&mut self, id: ClkId) -> ClockResult<()>;

    /// 检查时钟是否已使能
    ///
    /// # 参数
    ///
    /// * `id` - 时钟 ID
    ///
    /// # 返回
    ///
    /// 返回 true 表示时钟已使能，false 表示已禁止，None 表示不支持
    fn clk_is_enabled(&self, id: ClkId) -> ClockResult<bool>;

    /// 获取时钟频率
    ///
    /// # 参数
    ///
    /// * `id` - 时钟 ID
    ///
    /// # 返回
    ///
    /// 返回时钟频率 (Hz)，如果不支持该时钟则返回错误
    fn clk_get_rate(&self, id: crate::clock::ClkId) -> ClockResult<u64>;

    /// 设置时钟频率
    ///
    /// # 参数
    ///
    /// * `id` - 时钟 ID
    /// * `rate_hz` - 目标频率 (Hz)
    ///
    /// # 返回
    ///
    /// 返回实际设置的频率 (Hz)，如果不支持该时钟则返回错误
    fn clk_set_rate(&mut self, id: crate::clock::ClkId, rate_hz: u64) -> ClockResult<u64>;
}

/// One provider-register write restriction needed for a host-owned clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockMmioWriteProtection {
    /// Reject every write overlapping this byte range.
    Deny {
        /// Byte offset of the protected window in the provider MMIO mapping.
        offset: usize,
        /// Length of the protected window in bytes.
        length: usize,
    },
    /// Strip protected value and write-enable bits from a 32-bit masked write.
    MaskedWrite32 {
        /// Byte offset of the target 32-bit register in the provider MMIO mapping.
        offset: usize,
        /// Low-halfword value bits to strip from writes to protected fields.
        value_mask: u32,
        /// High-halfword write-enable bits to strip so protected fields stay unchanged.
        write_enable_mask: u32,
    },
}

/// Describes immutable provider-MMIO restrictions for an assigned device.
pub trait ClockAssignmentProtection {
    /// Returns the complete provider-register restrictions required to keep
    /// `id` under host ownership.
    fn assignment_mmio_write_protection(&self, id: ClkId) -> Option<Vec<ClockMmioWriteProtection>>;
}

/// Rockchip clock and reset unit selected at runtime by SoC variant.
pub enum Cru {
    /// RK3568 CRU implementation for clock, reset, and assignment protection.
    Rk3568(crate::variants::rk3568::cru::Cru),
    /// RK3576 CRU implementation for clock, reset, and assignment protection.
    Rk3576(crate::variants::rk3576::cru::Cru),
    /// RK3588 CRU implementation for clock, reset, and assignment protection.
    Rk3588(crate::variants::rk3588::cru::Cru),
}

impl Cru {
    /// `base`: reg property
    /// `sys_grf`: "rockchip,grf"
    pub fn new(ty: SocType, base: Mmio, sys_grf: Mmio) -> Self {
        match ty {
            SocType::Rk3568 => Cru::Rk3568(crate::variants::rk3568::cru::Cru::new(base, sys_grf)),
            SocType::Rk3576 => Cru::Rk3576(crate::variants::rk3576::cru::Cru::new(base, sys_grf)),
            SocType::Rk3588 => Cru::Rk3588(crate::variants::rk3588::cru::Cru::new(base, sys_grf)),
        }
    }
}

impl ResetOp for Cru {
    fn reset_assert(&mut self, id: RstId) {
        match self {
            Self::Rk3568(cru) => cru.reset_assert(id),
            Self::Rk3576(cru) => cru.reset_assert(id),
            Self::Rk3588(cru) => cru.reset_assert(id),
        }
    }

    fn reset_deassert(&mut self, id: RstId) {
        match self {
            Self::Rk3568(cru) => cru.reset_deassert(id),
            Self::Rk3576(cru) => cru.reset_deassert(id),
            Self::Rk3588(cru) => cru.reset_deassert(id),
        }
    }
}

impl ClockOp for Cru {
    fn clk_enable(&mut self, id: ClkId) -> ClockResult<()> {
        match self {
            Self::Rk3568(cru) => cru.clk_enable(id),
            Self::Rk3576(cru) => cru.clk_enable(id),
            Self::Rk3588(cru) => cru.clk_enable(id),
        }
    }

    fn clk_disable(&mut self, id: ClkId) -> ClockResult<()> {
        match self {
            Self::Rk3568(cru) => cru.clk_disable(id),
            Self::Rk3576(cru) => cru.clk_disable(id),
            Self::Rk3588(cru) => cru.clk_disable(id),
        }
    }

    fn clk_is_enabled(&self, id: ClkId) -> ClockResult<bool> {
        match self {
            Self::Rk3568(cru) => cru.clk_is_enabled(id),
            Self::Rk3576(cru) => cru.clk_is_enabled(id),
            Self::Rk3588(cru) => cru.clk_is_enabled(id),
        }
    }

    fn clk_get_rate(&self, id: ClkId) -> ClockResult<u64> {
        match self {
            Self::Rk3568(cru) => cru.clk_get_rate(id),
            Self::Rk3576(cru) => cru.clk_get_rate(id),
            Self::Rk3588(cru) => cru.clk_get_rate(id),
        }
    }

    fn clk_set_rate(&mut self, id: ClkId, rate_hz: u64) -> ClockResult<u64> {
        match self {
            Self::Rk3568(cru) => cru.clk_set_rate(id, rate_hz),
            Self::Rk3576(cru) => cru.clk_set_rate(id, rate_hz),
            Self::Rk3588(cru) => cru.clk_set_rate(id, rate_hz),
        }
    }
}

impl ClockAssignmentProtection for Cru {
    fn assignment_mmio_write_protection(&self, id: ClkId) -> Option<Vec<ClockMmioWriteProtection>> {
        match self {
            Self::Rk3568(cru) => cru.assignment_mmio_write_protection(id),
            Self::Rk3576(cru) => cru.assignment_mmio_write_protection(id),
            Self::Rk3588(cru) => cru.assignment_mmio_write_protection(id),
        }
    }
}
