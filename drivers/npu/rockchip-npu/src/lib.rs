//! Low-level building blocks for interacting with Rockchip NPUs.
//!
//! The crate keeps the register descriptions and helper types in Rust so that
//! higher-level driver components can avoid hard-coded offsets and rely on type
//! safe accessors instead.
//!
//! This implementation provides a minimal device layer with OSAL abstractions
//! for platform-independent hardware operations.

#![no_std]

extern crate alloc;
#[macro_use]
extern crate log;

use alloc::sync::Arc;
use core::{
    ops::{Deref, DerefMut},
    ptr::NonNull,
};

mod config;
/// Platform register constants and interrupt descriptors for Rockchip NPUs.
pub mod data;
mod err;
mod gem;
mod job;
mod osal;
pub mod registers;
mod task;

use alloc::vec::Vec;

pub use config::*;
use dma_api::DeviceDma;
pub use err::*;
pub use gem::*;
pub use job::*;
pub use osal::*;
use rdif_base::DriverGeneric;
pub use task::*;
use tock_registers::interfaces::*;
/// Userspace ioctl ABI request types and validated submission entry points.
pub mod ioctrl;

use crate::{data::RknpuData, registers::RknpuCore};

const VERSION_MAJOR: u32 = 0;
const VERSION_MINOR: u32 = 9;
const VERSION_PATCH: u32 = 8;

const fn version(major: u32, minor: u32, patch: u32) -> u32 {
    major * 10000 + minor * 100 + patch
}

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
    /// Return 1 when IOMMU-backed submissions are enabled, otherwise 0.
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
/// The device owns the mapped core register windows, per-SoC capability data,
/// DMA capability, and the shared GEM buffer pool.
pub struct Rknpu {
    base: Vec<RknpuCore>,
    unfinished: Option<ioctrl::UnfinishedSubmission>,
    #[allow(dead_code)]
    config: RknpuConfig,
    data: RknpuData,
    dma: DeviceDma,
    pub(crate) gem: GemPool,
    pub(crate) auto_core_cursor: usize,
}

impl Rknpu {
    /// Creates a new RKNPU interface from a raw MMIO base address.
    ///
    /// # Safety
    ///
    /// Each base must denote a distinct, powered, aligned register window for
    /// the configured NPU. Keep it exclusively mapped for this device and its
    /// interrupt handlers until all accesses have stopped. No other publisher
    /// may start commands or reset the cores during that time.
    ///
    /// # Errors
    ///
    /// Returns [`RknpuError::InvalidParameter`] when `base_addrs` is empty or
    /// contains an unaligned register window. Both direct and translated DMA
    /// domains are accepted; neither enables untrusted user submission because
    /// a single device domain does not isolate processes.
    pub unsafe fn new(
        base_addrs: &[NonNull<u8>],
        config: RknpuConfig,
        dma: DeviceDma,
    ) -> Result<Self, RknpuError> {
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
            config,
            dma: dma.clone(),
            gem: GemPool::new(dma),
            auto_core_cursor: 0,
        })
    }

    /// Returns the DMA capability used by this device and its GEM pool.
    pub fn dma(&self) -> &DeviceDma {
        &self.dma
    }

    /// Synchronizes a GEM buffer range for CPU or device access.
    ///
    /// Delegates to [`GemPool::sync`] using the address, offset, size, and
    /// direction flags in `args`.
    pub fn mem_sync(&mut self, args: &mut ioctrl::RknpuMemSync) -> Result<(), RknpuError> {
        self.reap_submission()?;
        self.gem.sync(args)
    }

    /// Imports a GEM buffer after confirming no unretired submission remains.
    pub fn import_gem<M: 'static>(
        &mut self,
        owner: Arc<dyn GemImport<M>>,
        mapper: Option<&M>,
    ) -> Result<(u32, GemBufferInfo), RknpuError> {
        self.reap_submission()?;
        self.gem.import(owner, mapper)
    }

    /// Destroys a GEM handle after confirming no unretired submission remains.
    ///
    /// Returns the final shared mapping when this call removed the last handle
    /// so platform glue may drop/unmap it outside the device lock.
    pub fn destroy_gem(&mut self, handle: u32) -> Result<Option<Arc<dyn GemMapped>>, RknpuError> {
        self.reap_submission()?;
        Ok(self.gem.destroy_taking_mapping(handle))
    }

    /// Initializes per-open device state; currently a no-op returning `Ok(())`.
    pub fn open(&mut self) -> Result<(), RknpuError> {
        Ok(())
    }

    #[allow(dead_code)]
    fn dma_bit_mask(&self) -> u64 {
        self.data.dma_mask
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
            RknpuAction::GetIommuEn => {
                // 获取IOMMU启用状态
                Ok(if self.is_iommu_enabled() { 1 } else { 0 })
            }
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

    /// Returns whether the bound `DeviceDma` uses a translated IOMMU domain.
    pub fn is_iommu_enabled(&self) -> bool {
        matches!(
            self.dma.info().domain(),
            dma_api::DmaDomainId::Translated(_)
        )
    }

    /// Returns whether untrusted user-controlled task submission is supported.
    ///
    /// A single shared device domain does not isolate processes or confine
    /// raw command streams to the submitting open file's handles, so callers
    /// must continue enforcing `CAP_SYS_RAWIO` and submitting through
    /// [`Self::submit_rawio`].
    pub fn user_submit_supported(&self) -> bool {
        false
    }

    /// Compatibility no-op. Only the domain bound at probe controls translation.
    pub fn set_iommu_enabled(&mut self, _enabled: bool) {}

    // pub fn commit_job(&mut self, job: &mut RknpuJob) -> Result<(), RknpuError> {
    //     self.job_commit(job)
    // }

    // fn job_commit(&mut self, job: &mut RknpuJob) -> Result<(), RknpuError> {
    //     const CORE0_1_MASK: u32 = RKNPU_CORE0_MASK | RKNPU_CORE1_MASK;
    //     const CORE0_1_2_MASK: u32 = RKNPU_CORE0_MASK | RKNPU_CORE1_MASK | RKNPU_CORE2_MASK;

    //     match job.args.core_mask {
    //         RKNPU_CORE0_MASK => self.sub_core_submit(job, 0)?,
    //         RKNPU_CORE1_MASK => self.sub_core_submit(job, 1)?,
    //         RKNPU_CORE2_MASK => self.sub_core_submit(job, 2)?,
    //         CORE0_1_MASK => {
    //             self.sub_core_submit(job, 0)?;
    //             self.sub_core_submit(job, 1)?;
    //         }
    //         CORE0_1_2_MASK => {
    //             self.sub_core_submit(job, 0)?;
    //             self.sub_core_submit(job, 1)?;
    //             self.sub_core_submit(job, 2)?;
    //         }
    //         _ => {
    //             error!("Invalid core mask: 0x{:x}", job.args.core_mask);
    //         }
    //     }

    //     Ok(())
    // }

    /// Submits a prepared register-command job to core 0 in PC mode.
    ///
    /// # Panics
    ///
    /// Panics if `job.tasks.len()` exceeds the platform `max_submit_number`.
    pub fn submit(&mut self, job: &mut Submit) -> Result<(), RknpuError> {
        self.reap_submission()?;
        self.base[0].submit(&self.data, job)
    }

    /// Reads, clears, and normalizes core 0's pending PC interrupt status.
    pub fn handle_interrupt0(&mut self) -> u32 {
        self.base[0].handle_interrupt()
    }

    /// Creates an interrupt handler bound to mapped core `core_idx`.
    ///
    /// # Panics
    ///
    /// Panics if `core_idx` is not a mapped core index.
    pub fn new_irq_handler(&self, core_idx: usize) -> RknpuIrqHandler {
        RknpuIrqHandler(self.base[core_idx].clone())
    }
}

/// Sendable interrupt-servicing handle for one mapped NPU core.
///
/// The handle performs MMIO accesses without taking exclusive ownership of the
/// core, so platform glue must serialize interrupt handling with submissions.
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

impl Deref for Rknpu {
    type Target = GemPool;

    fn deref(&self) -> &Self::Target {
        &self.gem
    }
}

impl DerefMut for Rknpu {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.gem
    }
}
