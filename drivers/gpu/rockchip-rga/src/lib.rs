//! Low-level building blocks for Rockchip RGA 2D accelerators.
//!
//! `#![no_std]`, OS-independent. Provides per-generation hardware backends behind the
//! [`backend::RgaBackend`] trait: the RGA2 backend programs real copy/fill commands over MMIO
//! using contiguous DMA buffers with the local MMU disabled (direct physical addressing); the
//! RGA3 register layout is unsupported and rejected before MMIO. Higher layers (OS glue,
//! IRQ completion, clock/power management) are the responsibility of the platform crate.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::{boxed::Box, vec::Vec};
use core::{num::NonZeroUsize, ptr::NonNull};

use dma_api::{
    DeviceDma, DmaAccessError, DmaDirection, DmaMapping, DmaMappingBacking, DmaSharedMappingBacking,
};
use rdif_base::DriverGeneric;
use rdif_blit::{
    BlitCapabilities, BlitCompletion, BlitDevice, BlitError, BlitOperation, BlitSubmission,
    OperationId, SubmitError,
};

use crate::{
    backend::{RgaBackend, RgaDiag, RgaStatus, rga2::Rga2Backend},
    capabilities::CoreCapabilities,
    native_blit::NativeBlit,
};

pub mod backend;
pub mod capabilities;
pub mod error;
pub mod operation;

mod native_blit;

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
    backend: Rga2Backend,
    caps: CoreCapabilities,
    state: CoreState,
    native: Option<NativeBlit>,
}

impl RgaCore {
    /// # Safety
    /// The resource must meet the ownership and lifetime requirements of
    /// `RockchipRga::new`.
    unsafe fn new(resource: RgaCoreResource) -> error::Result<Self> {
        if resource.config.version != RgaVersion::Rga2 {
            return Err(error::RgaError::Unsupported);
        }
        if resource.size < backend::rga2::registers::VERSION_INFO + size_of::<u32>()
            || !resource.base.cast::<u32>().is_aligned()
        {
            return Err(error::RgaError::Invalid);
        }
        // SAFETY: the caller owns this powered mapping and the last RGA2
        // register we access fits in the aligned window.
        let backend = unsafe { Rga2Backend::new(resource.base) };
        let version = backend.read_version();
        let caps = CoreCapabilities::detect(resource.config.version, version);
        Ok(Self {
            config: resource.config,
            backend,
            caps,
            state: CoreState::Idle,
            native: None,
        })
    }

    fn reap_timeout(&mut self) {
        if self.state != CoreState::Recovering {
            return;
        }
        let Some(native) = self.native.as_mut() else {
            self.state = CoreState::Offline;
            return;
        };
        match self.backend.poll() {
            RgaStatus::Busy => (),
            RgaStatus::Error => self.state = CoreState::Offline,
            RgaStatus::Done => {
                native_blit::acknowledge_completion(&mut self.backend);
                // SAFETY: the timed-out command was the sole publisher. Its
                // all-finished flag was cleared before launch and no reset or
                // new command can intervene while this core is recovering.
                if unsafe { native.retire_quarantine_after_stop() }.is_ok() {
                    // The closed pool and its old mappings must stay invalid.
                    self.native = None;
                    self.state = CoreState::Idle;
                } else {
                    self.state = CoreState::Offline;
                }
            }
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

    /// Polls the backend once without blocking and returns its completion status.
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
    pub unsafe fn new(resources: &[RgaCoreResource], dma: DeviceDma) -> error::Result<Self> {
        if resources.is_empty() {
            return Err(error::RgaError::Invalid);
        }
        let cores = resources
            .iter()
            .copied()
            .map(|resource| {
                // SAFETY: the caller grants exclusive ownership of each window.
                unsafe { RgaCore::new(resource) }
            })
            .collect::<error::Result<_>>()?;
        Ok(Self { cores, dma })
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
        core.reap_timeout();
        if matches!(core.state, CoreState::Offline | CoreState::Recovering) {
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
        let completion = native.timeout(&mut core.backend, operation)?;
        core.state = match completion.result {
            Ok(()) => CoreState::Idle,
            Err(BlitError::Timeout) => CoreState::Recovering,
            Err(_) => CoreState::Offline,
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
        if let Some(core) = self.rga2_mut()
            && let Some(native) = core.native.as_mut()
        {
            if core.state == CoreState::Recovering {
                core.state = CoreState::Offline;
            }
            // SAFETY: the caller provided a stop proof for this exact core.
            unsafe { native.retire_quarantine_after_stop()? };
        }
        Ok(())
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
        if matches!(core.state, CoreState::Offline | CoreState::Recovering) {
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
        let result = native.submit(&mut core.backend, request);
        if result.is_ok() {
            core.state = CoreState::Running;
        } else if native.quarantined_accesses() != 0 {
            core.state = CoreState::Offline;
        }
        result
    }

    fn service(&mut self, complete: &mut dyn FnMut(BlitCompletion)) {
        let Some(core) = self.rga2_mut() else { return };
        core.reap_timeout();
        if let Some(native) = core.native.as_mut()
            && let Some(completion) = native.service(&mut core.backend)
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
