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
use core::{mem::ManuallyDrop, num::NonZeroUsize, ptr::NonNull};

use dma_api::{
    DeviceDma, DmaAccessError, DmaDirection, DmaMapping, DmaMappingBacking, DmaSharedMappingBacking,
};
use rdif_base::DriverGeneric;
use rdif_blit::{
    BlitCapabilities, BlitCompletion, BlitDevice, BlitError, BlitOperation, BlitSubmission,
    OperationId, SubmitError,
};

use crate::{
    backend::{RgaBackend, RgaDiag, RgaStatus, rga2::Rga2Backend, rga3::Rga3Backend},
    capabilities::CoreCapabilities,
    legacy::LegacyFlight,
    native_blit::NativeBlit,
};

pub mod backend;
pub mod buffer;
pub mod capabilities;
pub mod error;
pub mod operation;
pub mod selftest;

mod legacy;
mod native_blit;

pub use legacy::LegacyImageOwners;

/// Rockchip RGA hardware generation known by this driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RgaVersion {
    Rga2,
    Rga3,
}

/// Static description for one RGA core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgaCoreConfig {
    pub version: RgaVersion,
    pub core_index: u8,
}

impl RgaCoreConfig {
    pub const fn rga2(core_index: u8) -> Self {
        Self {
            version: RgaVersion::Rga2,
            core_index,
        }
    }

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
    pub base: NonNull<u8>,
    pub size: usize,
    pub irq: Option<usize>,
    pub config: RgaCoreConfig,
}

/// Raw hardware version decoded from the RGA version register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgaHardwareVersion {
    pub raw: u32,
    pub major: u8,
    pub minor: u8,
}

/// Lifecycle state of one RGA core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreState {
    Idle,
    Running,
    Recovering,
    Offline,
}

/// One mapped RGA core: a generation-specific backend plus its lifecycle state.
pub struct RgaCore {
    config: RgaCoreConfig,
    backend: ManuallyDrop<Box<dyn RgaBackend>>,
    caps: CoreCapabilities,
    state: CoreState,
    legacy: Option<LegacyFlight>,
    native: Option<NativeBlit>,
}

impl RgaCore {
    fn new(resource: RgaCoreResource, dma: DeviceDma) -> Self {
        let backend: Box<dyn RgaBackend> = match resource.config.version {
            RgaVersion::Rga2 => Box::new(Rga2Backend::new(resource.base, dma.clone())),
            RgaVersion::Rga3 => Box::new(Rga3Backend::new(resource.base, dma.clone())),
        };
        let version = backend.read_version();
        let caps = CoreCapabilities::detect(resource.config.version, version);
        Self {
            config: resource.config,
            backend: ManuallyDrop::new(backend),
            caps,
            state: CoreState::Idle,
            legacy: None,
            native: None,
        }
    }

    pub fn config(&self) -> RgaCoreConfig {
        self.config
    }

    pub fn capabilities(&self) -> &CoreCapabilities {
        &self.caps
    }

    pub fn state(&self) -> CoreState {
        self.state
    }

    pub fn version(&self) -> RgaHardwareVersion {
        self.caps.version
    }

    pub fn poll_status(&self) -> RgaStatus {
        self.backend.poll()
    }

    /// Read-only engine-state snapshot for diagnostics.
    pub fn diag(&self) -> RgaDiag {
        self.backend.diag()
    }
}

/// Rockchip RGA device containing one or more hardware cores.
pub struct RockchipRga {
    cores: Vec<RgaCore>,
    dma: DeviceDma,
}

impl RockchipRga {
    /// Bind an exclusively owned, powered RGA register window.
    ///
    /// # Safety
    ///
    /// The resources must be distinct, correctly identified, aligned and
    /// accessible device MMIO for the entire binding lifetime. The caller
    /// must prevent competing access to these registers and keep power,
    /// clocks and DMA routing live until hardware access has stopped.
    /// If rebinding a previously used window, the caller must first prove
    /// that no DMA from the previous binding can still reach memory.
    pub unsafe fn new(resources: &[RgaCoreResource], dma: DeviceDma) -> Self {
        let cores = resources
            .iter()
            .copied()
            .map(|r| RgaCore::new(r, dma.clone()))
            .collect();
        Self { cores, dma }
    }

    pub fn core_count(&self) -> usize {
        self.cores.len()
    }

    pub fn core(&self, index: usize) -> Option<&RgaCore> {
        self.cores.get(index)
    }

    pub fn cores(&self) -> &[RgaCore] {
        &self.cores
    }

    pub fn cores_mut(&mut self) -> &mut [RgaCore] {
        &mut self.cores
    }

    pub fn core_mut(&mut self, i: usize) -> Option<&mut RgaCore> {
        self.cores.get_mut(i)
    }

    fn rga2(&self) -> Option<&RgaCore> {
        self.cores
            .iter()
            .find(|core| core.config.version == RgaVersion::Rga2)
    }

    fn rga2_mut(&mut self) -> Option<&mut RgaCore> {
        self.cores
            .iter_mut()
            .find(|core| core.config.version == RgaVersion::Rga2)
    }

    /// Allocate actual DMA storage scoped to the selected RGA2 core.
    ///
    /// CPU accesses use `DmaMapping::with_cpu_bytes`, which excludes the
    /// running device. This does not import or wrap existing CPU aliases.
    pub fn allocate_blit_mapping(
        &mut self,
        len: NonZeroUsize,
        align: usize,
        direction: DmaDirection,
    ) -> core::result::Result<DmaMapping, BlitError> {
        self.native_blit()?
            .allocate(len, align, direction)
            .map_err(native_blit::mapping_error)
    }

    /// Adopt an existing zero-copy mapping into the selected RGA2 generation.
    /// This checks the DMA domain, coherency, and address constraints; it does
    /// not publish a command or reserve device access.
    ///
    /// # Safety
    ///
    /// `backing` must satisfy [`DmaMappingBacking`] for the real RGA2 device.
    /// All CPU aliases and other devices that can reach the same storage
    /// must participate in its access gate. A pinned fd, physical address,
    /// or persistent userspace mapping by itself is not a valid provider.
    pub unsafe fn import_blit_mapping(
        &mut self,
        backing: Box<dyn DmaMappingBacking>,
    ) -> core::result::Result<DmaMapping, BlitError> {
        // SAFETY: the caller provides the mapping and exclusion guarantees of
        // DmaMappingBacking for this device. The pool verifies its metadata.
        unsafe { self.native_blit()?.import(backing) }.map_err(native_blit::mapping_error)
    }

    /// Adopt shared bytes into the selected RGA2 generation. This accepts
    /// storage with CPU mappings but does not grant CPU access or start DMA.
    ///
    /// # Safety
    ///
    /// The backing must satisfy [`DmaSharedMappingBacking`] for this exact
    /// core: its device addresses, permissions and cache policy must be
    /// valid, and overlapping device accesses must use its common gate.
    pub unsafe fn import_shared_blit_mapping(
        &mut self,
        backing: Box<dyn DmaSharedMappingBacking>,
    ) -> core::result::Result<DmaMapping, BlitError> {
        // SAFETY: the caller establishes the actual cache and device policy;
        // the pool owns the generation and validates the reported bounds.
        unsafe { self.native_blit()?.import_shared(backing) }.map_err(native_blit::mapping_error)
    }

    fn native_blit(&mut self) -> core::result::Result<&NativeBlit, BlitError> {
        let dma = self.dma.clone();
        let core = self.rga2_mut().ok_or(BlitError::Unsupported)?;
        if core.state == CoreState::Offline {
            return Err(BlitError::Offline);
        }
        if core.native.is_none() {
            core.native = Some(NativeBlit::new(dma)?);
        }
        core.native.as_ref().ok_or(BlitError::Mapping)
    }

    /// Mark an operation whose caller-supplied deadline expired as failed.
    /// Returns the terminal result only once, keeping DMA access quarantined.
    pub fn timeout_blit(&mut self, operation: OperationId) -> Option<BlitCompletion> {
        let core = self.rga2_mut()?;
        let native = core.native.as_mut()?;
        let completion = native.timeout(core.backend.as_mut(), operation)?;
        core.state = if completion.result.is_ok() {
            CoreState::Idle
        } else {
            CoreState::Offline
        };
        Some(completion)
    }

    /// Number of accesses retained without a hardware stop proof.
    pub fn quarantined_blit_accesses(&self) -> usize {
        self.rga2()
            .and_then(|core| core.native.as_ref())
            .map_or(0, NativeBlit::quarantined_accesses)
    }

    /// Release quarantined mapped buffers after a platform-proven stop.
    /// Does not reset, reopen or report success for any operation.
    ///
    /// # Safety
    ///
    /// All DMA from the quarantined RGA2 command (including command fetch
    /// and transactions already on the bus) must have permanently ended.
    /// A software timeout, error status or reset request is not proof.
    pub unsafe fn retire_quarantine_after_stop(
        &mut self,
    ) -> core::result::Result<(), DmaAccessError> {
        if let Some(native) = self.rga2_mut().and_then(|core| core.native.as_mut()) {
            // SAFETY: the caller provided a stop proof for this exact core.
            unsafe { native.retire_quarantine_after_stop()? };
        }
        Ok(())
    }

    pub fn dma(&self) -> &DeviceDma {
        &self.dma
    }
}

impl DriverGeneric for RockchipRga {
    fn name(&self) -> &str {
        "rockchip-rga"
    }
}

impl BlitDevice for RockchipRga {
    fn capabilities(&self) -> BlitCapabilities {
        let supported = self.rga2().is_some();
        BlitCapabilities {
            copy: supported,
            fill: supported,
            transform: supported,
            convert: supported,
        }
    }

    fn check(&self, request: &BlitOperation) -> core::result::Result<(), BlitError> {
        let core = self.rga2().ok_or(BlitError::Unsupported)?;
        if core.state == CoreState::Offline {
            return Err(BlitError::Offline);
        }
        core.native
            .as_ref()
            .ok_or(BlitError::Mapping)?
            .check(request)
    }

    fn submit(&mut self, request: BlitOperation) -> BlitSubmission {
        if let Err(error) = self.check(&request) {
            return Err(SubmitError::Rejected { request, error });
        }
        let Some(core) = self.rga2_mut() else {
            return Err(SubmitError::Rejected {
                request,
                error: BlitError::Unsupported,
            });
        };
        if core.state == CoreState::Running {
            return Err(SubmitError::Busy(request));
        }
        let Some(native) = core.native.as_mut() else {
            return Err(SubmitError::Rejected {
                request,
                error: BlitError::Mapping,
            });
        };
        let result = native.submit(core.backend.as_mut(), request);
        if result.is_ok() {
            core.state = CoreState::Running;
        } else if native.quarantined_accesses() != 0 {
            core.state = CoreState::Offline;
        }
        result
    }

    fn service(&mut self, complete: &mut dyn FnMut(BlitCompletion)) {
        if let Some(core) = self.rga2_mut()
            && let Some(native) = core.native.as_mut()
            && let Some(completion) = native.service(core.backend.as_mut())
        {
            core.state = if completion.result.is_ok() {
                CoreState::Idle
            } else {
                CoreState::Offline
            };
            complete(completion);
        }
    }
}
