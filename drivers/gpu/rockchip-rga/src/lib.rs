//! Low-level building blocks for Rockchip RGA 2D accelerators.
//!
//! `#![no_std]`, OS-independent. Provides per-generation hardware backends behind the
//! [`backend::RgaBackend`] trait: the RGA2 backend programs real copy/fill commands over MMIO
//! using contiguous DMA buffers with the local MMU disabled (direct physical addressing); the
//! RGA3 backend is a skeleton pending its IOMMU/task-register path. Higher layers (OS glue,
//! IRQ completion, clock/power management) are the responsibility of the platform crate.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::{boxed::Box, vec::Vec};
use core::ptr::NonNull;

use dma_api::DeviceDma;
use rdif_base::DriverGeneric;

use crate::{
    backend::{RgaBackend, RgaDiag, RgaStatus, rga2::Rga2Backend, rga3::Rga3Backend},
    capabilities::CoreCapabilities,
    error::{Result, RgaError},
    operation::RgaOperation,
};

pub mod backend;
pub mod buffer;
pub mod capabilities;
pub mod error;
pub mod librga_abi;
pub mod operation;
pub mod selftest;

/// Rockchip RGA hardware generation known by this driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RgaVersion {
    /// Legacy RGA2 generation programmed through a 32-word command block.
    Rga2,
    /// RGA3 task/register generation; currently a non-submitting skeleton.
    Rga3,
}

/// Static description for one RGA core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgaCoreConfig {
    /// Hardware generation used to select the backend implementation.
    pub version: RgaVersion,
    /// Zero-based index of the core among the platform-provided RGA cores.
    pub core_index: u8,
}

impl RgaCoreConfig {
    /// Creates a configuration for an RGA2 core at `core_index`.
    pub const fn rga2(core_index: u8) -> Self {
        Self {
            version: RgaVersion::Rga2,
            core_index,
        }
    }

    /// Creates a configuration for an RGA3 core at `core_index`.
    pub const fn rga3(core_index: u8) -> Self {
        Self {
            version: RgaVersion::Rga3,
            core_index,
        }
    }
}

/// OS-glue supplied resource for one mapped RGA core.
#[derive(Debug, Clone, Copy)]
pub struct RgaCoreResource {
    /// Non-null base of the mapped MMIO register block, valid for the core's lifetime.
    pub base: NonNull<u8>,
    /// Size of the mapped register block in bytes.
    pub size: usize,
    /// Optional platform interrupt identifier; the polling backend does not consume it.
    pub irq: Option<usize>,
    /// Generation and index identifying the core to construct.
    pub config: RgaCoreConfig,
}

/// Raw hardware version decoded from the RGA version register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgaHardwareVersion {
    /// Raw 32-bit value read from the hardware version register.
    pub raw: u32,
    /// Major version byte decoded from register bits 31:24.
    pub major: u8,
    /// Minor version nibble decoded from register bits 23:20.
    pub minor: u8,
}

/// Lifecycle state of one RGA core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreState {
    /// Ready for a new operation; the initial state and state after clean completion.
    Idle,
    /// An operation has been submitted and awaits completion.
    Running,
    /// A backend reset is in progress.
    Recovering,
    /// Recovery failed; the core cannot accept operations until reset succeeds.
    Offline,
}

/// One mapped RGA core: a generation-specific backend plus its lifecycle state.
pub struct RgaCore {
    config: RgaCoreConfig,
    backend: Box<dyn RgaBackend>,
    caps: CoreCapabilities,
    state: CoreState,
}

impl RgaCore {
    /// Creates a core for `resource`, probes its hardware version, and detects capabilities.
    ///
    /// The backend retains `resource.base` as its MMIO mapping, which must remain valid for the
    /// core's lifetime. The new core starts in [`CoreState::Idle`]; the current polling path does
    /// not consume `resource.irq`.
    pub fn new(resource: RgaCoreResource, dma: DeviceDma) -> Self {
        let backend: Box<dyn RgaBackend> = match resource.config.version {
            RgaVersion::Rga2 => Box::new(Rga2Backend::new(resource.base, dma)),
            RgaVersion::Rga3 => Box::new(Rga3Backend::new(resource.base, dma)),
        };
        let version = backend.read_version();
        let caps = CoreCapabilities::detect(resource.config.version, version);
        Self {
            config: resource.config,
            backend,
            caps,
            state: CoreState::Idle,
        }
    }

    /// Returns the static generation and index configuration copied from the resource.
    pub fn config(&self) -> RgaCoreConfig {
        self.config
    }

    /// Returns the capability snapshot detected during construction.
    pub fn capabilities(&self) -> &CoreCapabilities {
        &self.caps
    }

    /// Returns the current lifecycle state of the core.
    pub fn state(&self) -> CoreState {
        self.state
    }

    /// Returns the decoded hardware version captured during construction.
    pub fn version(&self) -> RgaHardwareVersion {
        self.caps.version
    }

    /// Start a validated op (non-blocking). Caller then polls `poll_status()`.
    pub fn start(&mut self, op: &RgaOperation) -> Result<()> {
        if self.state != CoreState::Idle {
            return Err(RgaError::Busy);
        }
        op.validate()?;
        self.backend.supports(op)?;
        self.backend.submit(op)?;
        self.state = CoreState::Running;
        Ok(())
    }

    /// Polls the backend once without blocking and returns its completion status.
    pub fn poll_status(&self) -> RgaStatus {
        self.backend.poll()
    }

    /// Read-only engine-state snapshot for diagnostics.
    pub fn diag(&self) -> RgaDiag {
        self.backend.diag()
    }

    /// Call after `poll_status()` reports Done/Error.
    pub fn finish(&mut self) {
        self.backend.ack();
        self.state = CoreState::Idle;
    }

    /// Resets the core through its backend and updates the lifecycle state.
    ///
    /// On success the core returns to [`CoreState::Idle`]. If the reset fails, the core becomes
    /// [`CoreState::Offline`] and the backend error is returned.
    pub fn recover(&mut self) -> Result<()> {
        self.state = CoreState::Recovering;
        let r = self.backend.reset();
        self.state = if r.is_ok() {
            CoreState::Idle
        } else {
            CoreState::Offline
        };
        r
    }
}

/// Rockchip RGA device containing one or more hardware cores.
pub struct RockchipRga {
    cores: Vec<RgaCore>,
    dma: DeviceDma,
}

impl RockchipRga {
    /// Constructs an RGA device from the supplied core resources and DMA context.
    ///
    /// Each resource is probed immediately to determine its hardware version and capabilities.
    pub fn new(resources: &[RgaCoreResource], dma: DeviceDma) -> Self {
        let cores = resources
            .iter()
            .copied()
            .map(|r| RgaCore::new(r, dma.clone()))
            .collect();
        Self { cores, dma }
    }

    /// Returns the number of cores owned by this device.
    pub fn core_count(&self) -> usize {
        self.cores.len()
    }

    /// Returns the core at `index`, or `None` when `index` is out of range.
    pub fn core(&self, index: usize) -> Option<&RgaCore> {
        self.cores.get(index)
    }

    /// Returns all cores in the order supplied to [`Self::new`].
    pub fn cores(&self) -> &[RgaCore] {
        &self.cores
    }

    /// Returns all cores mutably, allowing a caller to select an idle core and start an operation.
    pub fn cores_mut(&mut self) -> &mut [RgaCore] {
        &mut self.cores
    }

    /// Returns the core at index `i` mutably, or `None` when `i` is out of range.
    pub fn core_mut(&mut self, i: usize) -> Option<&mut RgaCore> {
        self.cores.get_mut(i)
    }

    /// Returns the shared DMA allocator context used by this device.
    pub fn dma(&self) -> &DeviceDma {
        &self.dma
    }
}

impl DriverGeneric for RockchipRga {
    fn name(&self) -> &str {
        "rockchip-rga"
    }
}
