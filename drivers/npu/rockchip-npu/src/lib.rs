//! Low-level building blocks for interacting with Rockchip NPUs.
//!
//! The crate keeps the register descriptions and helper types in Rust so that
//! higher-level driver components can avoid hard-coded offsets and rely on type
//! safe accessors instead.
//!
//! DMA address binding, buffer ownership, and scheduling belong to the caller.

#![no_std]

extern crate alloc;
#[macro_use]
extern crate log;

use alloc::vec::Vec;
use core::ptr::NonNull;

mod config;
/// Platform register constants and interrupt descriptors for Rockchip NPUs.
pub mod data;
mod err;
mod job;
pub mod registers;
mod submission;
mod task;

pub use config::*;
pub use err::*;
pub use job::*;
use rdif_base::DriverGeneric;
pub use task::*;
use tock_registers::interfaces::*;
/// Userspace ioctl ABI request types.
pub mod ioctrl;

use crate::{data::RknpuData, registers::RknpuCore};

const VERSION_MAJOR: u32 = 0;
const VERSION_MINOR: u32 = 9;
const VERSION_PATCH: u32 = 8;

/// Action flags for RKNPU operations
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum RknpuAction {
    /// Read the hardware version from the PC version registers.
    GetHwVersion        = 0,
    /// Return the packed driver version (`major * 10000 + minor * 100 + patch`).
    GetDrvVersion       = 1,
    /// Query the NPU clock frequency; currently returns 0.
    GetFreq             = 2,
    /// Request a clock-frequency change; currently a no-op returning 0.
    SetFreq             = 3,
    /// Query the NPU supply voltage; currently returns 0.
    GetVolt             = 4,
    /// Request a voltage change; currently returns [`RknpuError::InternalError`].
    SetVolt             = 5,
    /// Request a device reset; currently a no-op returning 0.
    ActReset            = 6,
    /// Query bandwidth priority; currently returns [`RknpuError::InternalError`].
    GetBwPriority       = 7,
    /// Set bandwidth priority; currently returns [`RknpuError::InternalError`].
    SetBwPriority       = 8,
    /// Query the expected bandwidth; currently returns [`RknpuError::InternalError`].
    GetBwExpect         = 9,
    /// Set the expected bandwidth; currently returns [`RknpuError::InternalError`].
    SetBwExpect         = 10,
    /// Query the bandwidth time window; currently returns [`RknpuError::InternalError`].
    GetBwTw             = 11,
    /// Set the bandwidth time window; currently returns [`RknpuError::InternalError`].
    SetBwTw             = 12,
    /// Clear top-level and per-core read/write amount counters.
    ActClrTotalRwAmount = 13,
    /// Read the device-write amount counter; currently returns 0 when unsupported.
    GetDtWrAmount       = 14,
    /// Read the device-read amount counter; currently returns 0 when unsupported.
    GetDtRdAmount       = 15,
    /// Read the weight-read amount counter; currently returns 0 when unsupported.
    GetWtRdAmount       = 16,
    /// Read total read/write traffic; currently returns 0 when unsupported.
    GetTotalRwAmount    = 17,
    /// Query the platform adapter's bound DMA route.
    GetIommuEn          = 18,
    /// Request a process nice-value change; not applicable here and returns 0.
    SetProcNice         = 19,
    /// Request NPU power-on; currently a no-op returning 0.
    PowerOn             = 20,
    /// Request NPU power-off; currently a no-op returning 0.
    PowerOff            = 21,
    /// Read total internal SRAM size; currently returns 0.
    GetTotalSramSize    = 22,
    /// Return the configured NBUF/SRAM size, truncated to `u32`.
    GetFreeSramSize     = 23,
    /// Query the IOMMU domain ID; currently returns 0.
    GetIommuDomainId    = 24,
    /// Set the IOMMU domain ID; currently returns 0 without applying a change.
    SetIommuDomainId    = 25,
}

/// Top-level Rockchip NPU driver state.
///
/// Tracks the mapped register windows, per-SoC capabilities, and published
/// hardware chunks whose completion has not been observed.
pub struct Rknpu {
    base: Vec<RknpuCore>,
    unfinished: Option<submission::UnfinishedSubmission>,
    data: RknpuData,
    auto_core_cursor: usize,
}

impl Rknpu {
    /// Creates a new RKNPU interface from a raw MMIO base address.
    ///
    /// # Safety
    ///
    /// Each base must denote a distinct, powered, aligned register window for
    /// the configured NPU. Keep it exclusively mapped for this device and its
    /// interrupt handlers until all accesses have stopped. No other publisher
    /// may start commands or reset the cores during that time. There must be
    /// no outstanding work from a previous owner of the cores.
    ///
    /// # Errors
    ///
    /// Returns [`RknpuError::InvalidParameter`] when `base_addrs` is empty or
    /// contains an unaligned register window.
    pub unsafe fn new(base_addrs: &[NonNull<u8>], config: RknpuConfig) -> Result<Self, RknpuError> {
        if base_addrs.is_empty()
            || base_addrs
                .iter()
                .any(|base| !base.cast::<u32>().is_aligned())
        {
            return Err(RknpuError::InvalidParameter);
        }
        let data = RknpuData::new(config.rknpu_type);

        Ok(Self {
            unfinished: None,
            base: base_addrs
                .iter()
                // SAFETY: each window has the lifetime and exclusive access
                // required by this constructor.
                .map(|&addr| unsafe { RknpuCore::new(addr) })
                .collect(),
            data,
            auto_core_cursor: 0,
        })
    }

    /// Execute an RKNPU action based on the provided action request
    ///
    /// This function mirrors the Linux driver's rknpu_action implementation,
    /// providing a Rust-safe interface for hardware operations.
    pub fn action(&mut self, action: RknpuAction) -> Result<u32, RknpuError> {
        match action {
            RknpuAction::GetHwVersion => {
                let val = self.get_hw_version();
                Ok(val)
            }
            RknpuAction::GetDrvVersion => Ok(version(VERSION_MAJOR, VERSION_MINOR, VERSION_PATCH)),
            RknpuAction::GetFreq => {
                // TODO FPGA频率获取
                Ok(0)
            }
            RknpuAction::SetFreq => {
                // 频率设置 - 需要时钟管理
                Ok(0)
            }
            RknpuAction::GetVolt => {
                // TODO FPGA电压获取
                Ok(0)
            }
            RknpuAction::SetVolt => Err(RknpuError::InternalError),
            RknpuAction::ActReset => {
                // TODO FPGA复位操作
                Ok(0)
            }
            RknpuAction::GetBwPriority => {
                // 带宽优先级获取
                Err(RknpuError::InternalError)
            }
            RknpuAction::SetBwPriority => {
                // 带宽优先级设置
                log::warn!("SetBwPriority operation not yet implemented");
                Err(RknpuError::InternalError)
            }
            RknpuAction::GetBwExpect => {
                // 带宽期望值获取
                Err(RknpuError::InternalError)
            }
            RknpuAction::SetBwExpect => {
                // 带宽期望值设置
                log::warn!("SetBwExpect operation not yet implemented");
                Err(RknpuError::InternalError)
            }
            RknpuAction::GetBwTw => {
                // 带宽时间窗口获取
                Err(RknpuError::InternalError)
            }
            RknpuAction::SetBwTw => {
                // 带宽时间窗口设置
                Err(RknpuError::InternalError)
            }
            RknpuAction::ActClrTotalRwAmount => {
                // 清除读写总量统计
                self.clear_rw_amount()?;
                Ok(0)
            }
            RknpuAction::GetDtWrAmount => {
                // 获取设备写数据量
                warn!("Get rw_amount is not supported on this device!");
                Ok(0)
            }
            RknpuAction::GetDtRdAmount => {
                // 获取设备读数据量
                warn!("Get rw_amount is not supported on this device!");
                Ok(0)
            }
            RknpuAction::GetWtRdAmount => {
                // 获取等待读数据量
                warn!("Get rw_amount is not supported on this device!");
                Ok(0)
            }
            RknpuAction::GetTotalRwAmount => {
                // 获取总读写数据量
                warn!("Get rw_amount is not supported on this device!");
                Ok(0)
            }
            RknpuAction::GetIommuEn => Err(RknpuError::NotSupported),
            RknpuAction::SetProcNice => {
                // 设置进程优先级 - 在内核空间不适用
                log::warn!("SetProcNice operation not applicable in bare metal context");
                Ok(0)
            }
            RknpuAction::PowerOn => {
                // 电源开启
                log::warn!("PowerOn operation not yet implemented");
                Ok(0)
            }
            RknpuAction::PowerOff => {
                // 电源关闭
                log::warn!("PowerOff operation not yet implemented");
                Ok(0)
            }
            RknpuAction::GetTotalSramSize => {
                // 获取总SRAM大小
                Ok(0)
            }
            RknpuAction::GetFreeSramSize => Ok(self.data.nbuf_size as u32),
            RknpuAction::GetIommuDomainId => {
                // 获取IOMMU域ID - 需要IOMMU管理
                log::warn!("GetIommuDomainId operation not yet implemented");
                Ok(0)
            }
            RknpuAction::SetIommuDomainId => {
                // 设置IOMMU域ID - 需要IOMMU管理
                // log::warn!("SetIommuDomainId operation not yet implemented");
                Ok(0)
            }
        }
    }

    /// Returns the combined hardware version read from core 0's PC registers.
    pub fn get_hw_version(&self) -> u32 {
        self.base[0].version()
    }

    /// Clears top-level and optional per-core read/write amount counters.
    ///
    /// Returns `Ok(())` without hardware writes when the SoC does not provide
    /// a top-level amount block.
    pub fn clear_rw_amount(&mut self) -> Result<(), RknpuError> {
        let Some(amount_top) = self.data.amount_top else {
            warn!("RKNPU does not support read/write amount statistics");
            return Ok(());
        };

        if self.data.pc_dma_ctrl > 0 {
            let pc_data_addr = self.base[0].pc().base_address.get();
            unsafe {
                self.base[0]
                    .offset_ptr::<u32>(pc_data_addr as usize)
                    .write_volatile(1);
                self.base[0]
                    .offset_ptr::<u32>(amount_top.offset_clr_all as usize)
                    .write_volatile(0x80000101);
                self.base[0]
                    .offset_ptr::<u32>(amount_top.offset_clr_all as usize)
                    .write_volatile(0x00000101);
                if let Some(amount_core) = self.data.amount_core {
                    self.base[0]
                        .offset_ptr::<u32>(amount_core.offset_clr_all as usize)
                        .write_volatile(0x80000101);
                    self.base[0]
                        .offset_ptr::<u32>(amount_core.offset_clr_all as usize)
                        .write_volatile(0x00000101);
                }
            };
        } else {
            unsafe {
                self.base[0]
                    .offset_ptr::<u32>(amount_top.offset_clr_all as usize)
                    .write_volatile(0x80000101);
                self.base[0]
                    .offset_ptr::<u32>(amount_top.offset_clr_all as usize)
                    .write_volatile(0x00000101);
                if let Some(amount_core) = self.data.amount_core {
                    self.base[0]
                        .offset_ptr::<u32>(amount_core.offset_clr_all as usize)
                        .write_volatile(0x80000101);
                    self.base[0]
                        .offset_ptr::<u32>(amount_core.offset_clr_all as usize)
                        .write_volatile(0x00000101);
                }
            }
        }

        Ok(())
    }

    /// Reads, clears, and normalizes core 0's pending PC interrupt status.
    /// Do not use this while polling a raw submission's completion.
    pub fn handle_interrupt0(&mut self) -> u32 {
        self.base[0].handle_interrupt()
    }

    /// Creates an interrupt handler bound to mapped core `core_idx`.
    /// Do not service it while the raw submission path owns PC completion.
    ///
    /// # Panics
    ///
    /// Panics if `core_idx` is not a mapped core index.
    pub fn new_irq_handler(&self, core_idx: usize) -> RknpuIrqHandler {
        RknpuIrqHandler(self.base[core_idx].clone())
    }
}

const fn version(major: u32, minor: u32, patch: u32) -> u32 {
    major * 10000 + minor * 100 + patch
}

/// Sendable interrupt-servicing handle for one mapped NPU core.
///
/// The handle performs MMIO accesses without taking exclusive ownership of the
/// core. Do not acknowledge the status of a raw polling submission with this
/// handle, including after the submitter timed out.
pub struct RknpuIrqHandler(RknpuCore);

unsafe impl Send for RknpuIrqHandler {}
unsafe impl Sync for RknpuIrqHandler {}

impl RknpuIrqHandler {
    /// Reads, clears, and returns the normalized pending interrupt status.
    pub fn handle(&self) -> u32 {
        self.0.handle_interrupt()
    }
}

impl DriverGeneric for Rknpu {
    fn name(&self) -> &str {
        "rockchip-npu"
    }
}
