//! Owned retirement of regular VirtIO GPU resources.

use alloc::boxed::Box;
use core::fmt;

use virtio_drivers::transport::Transport;

use super::{GuestAccess, Resource, ResourceKind, VirtIoGpuDevice};
use crate::{
    ControlToken, Error, ResetUnconfirmed, VirtIoGpu,
    render::{BufferHandle, GpuError},
};

const MAX_TEARDOWNS: usize = 32;
const TEARDOWN_TIMEOUT_NS: u64 = 5_000_000_000;

/// A retirement request that has not yet been accepted by the device owner.
#[must_use = "an unaccepted request still owns its BAR reservation"]
pub struct ResourceTeardownRequest {
    /// The live resource on the device accepting this request.
    pub resource: BufferHandle,
    /// The actual BAR allocation guard, not an offset or a completion callback.
    ///
    /// `Some` means a blob MAP completed and still needs UNMAP. The guard
    /// prevents reuse of the allocation until dropped. See the safety contract
    /// on [`crate::render::RenderDevice::release_buffer`].
    pub bar_reservation: Option<Box<dyn Send>>,
}

impl fmt::Debug for ResourceTeardownRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResourceTeardownRequest")
            .field("resource", &self.resource)
            .field("has_bar_reservation", &self.bar_reservation.is_some())
            .finish()
    }
}

/// Evidence that the accepted retirement's owners can be released.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceReclaimProof {
    /// The matched successful UNREF response followed any required UNMAP
    /// and DETACH_BACKING responses.
    CommandsCompleted,
    /// Whole-device reset was confirmed by transport status readback.
    DeviceReset,
}

/// The owners of a retired resource, safe to drop outside the device lock.
pub struct ReclaimedResource {
    proof: ResourceReclaimProof,
    _bar_reservation: Option<Box<dyn Send>>,
    _resource: Resource,
}

impl ReclaimedResource {
    /// The evidence that made this retirement reclaimable.
    pub fn proof(&self) -> ResourceReclaimProof {
        self.proof
    }

    #[cfg(test)]
    pub(crate) fn test_backing(&self) -> Option<&dma_api::DmaMapping> {
        self._resource
            .backing
            .as_ref()
            .map(|backing| &backing.mapping)
    }
}

impl fmt::Debug for ReclaimedResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReclaimedResource")
            .field("proof", &self.proof)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum TeardownStep {
    Unmap,
    Detach,
    Unref,
}

enum Progress {
    Ready(TeardownStep),
    Waiting(TeardownStep, ControlToken),
    Reclaimable(ResourceReclaimProof),
}

pub(super) struct Teardown {
    id: BufferHandle,
    pub(super) resource: Resource,
    bar_reservation: Option<Box<dyn Send>>,
    deadline: u64,
    progress: Progress,
}

impl<T: Transport> VirtIoGpuDevice<T> {
    /// Accepts retirement on this owner without issuing a command or waiting.
    ///
    /// A rejection returns the original request (including its reservation);
    /// it does not authorize releasing the reservation. On acceptance the
    /// resource immediately stops resolving through the regular handle table.
    /// The runtime must retain this device, schedule service after admission,
    /// on progress/IRQs and at the deadline, and collect the reclaimed owners.
    /// With transactional display enabled, use its regular service path;
    /// otherwise use [`Self::service_resource_teardowns`].
    ///
    /// # Safety
    ///
    /// Stop new uses (including cached render IDs) and end external CPU,
    /// context and display uses, including GEM/PRIME/VMA users. The accepted
    /// teardown itself waits for outstanding, driver-tracked render work.
    /// A supplied guard must own the exact still-mapped BAR reservation of this
    /// blob on this device, and keep the slot unavailable until it is dropped.
    /// Omit it only if no MAP or UNMAP is outstanding and the resource is not
    /// BAR-mapped. Do not run legacy cleanup for the same resource. After
    /// rejection, retain the guard until acceptance or independent stop proof.
    pub(super) unsafe fn begin_resource_teardown(
        &mut self,
        request: ResourceTeardownRequest,
    ) -> Result<(), (GpuError, ResourceTeardownRequest)> {
        if let Err(error) = self.reserve_teardown(&request) {
            return Err((error, request));
        }
        let deadline = self.raw.ctrl.now_ns().saturating_add(TEARDOWN_TIMEOUT_NS);
        let key = request.resource.id().get();
        let Some(resource) = self.resources.remove(&key) else {
            return Err((GpuError::InvalidHandle, request));
        };
        let id = request.resource;
        let step = if request.bar_reservation.is_some() {
            TeardownStep::Unmap
        } else {
            after_unmap(&resource)
        };
        let in_flight = resource.render_in_flight();
        self.teardowns.push(Teardown {
            id,
            resource,
            bar_reservation: request.bar_reservation,
            deadline,
            progress: Progress::Ready(step),
        });
        if in_flight {
            let live_index = self
                .live_render_epochs
                .iter()
                .position(|&active| active == key)
                .expect("live render epoch");
            self.live_render_epochs.swap_remove(live_index);
            // Partition the existing teardown queue rather than allocate a
            // second index. Keep reaping these epochs on any completion pump,
            // even if the caller is not advancing teardown commands.
            let last = self.teardowns.len() - 1;
            self.teardowns.swap(self.teardown_render_epochs, last);
            self.teardown_render_epochs += 1;
        }
        Ok(())
    }

    pub(super) fn reap_teardown_render_epochs(&mut self) {
        let mut index = 0;
        while index < self.teardown_render_epochs {
            if self.teardowns[index]
                .resource
                .reap_render_epoch(&self.raw, &mut self.render_dma)
            {
                index += 1;
            } else {
                self.teardown_render_epochs -= 1;
                self.teardowns.swap(index, self.teardown_render_epochs);
            }
        }
    }

    fn reserve_teardown(&mut self, request: &ResourceTeardownRequest) -> Result<(), GpuError> {
        if self.lost || !self.raw.teardown_ready() {
            return Err(GpuError::DeviceLost);
        }
        let key = request.resource.id().get();
        let resource = self.resources.get(&key).ok_or(GpuError::InvalidHandle)?;
        if matches!(resource.kind, ResourceKind::Display2d(_))
            || request.bar_reservation.is_some()
                && (!matches!(resource.kind, ResourceKind::Blob(_)) || self.raw.hostmem().is_none())
        {
            return Err(GpuError::InvalidArgument);
        }
        if self.resource_is_held(request.resource) || self.teardowns.len() == MAX_TEARDOWNS {
            return Err(GpuError::Busy);
        }
        self.teardowns
            .try_reserve(1)
            .map_err(|_| GpuError::OutOfMemory)
    }

    pub(super) fn reclaim_one(&mut self) -> Option<ReclaimedResource> {
        let index = self
            .teardowns
            .iter()
            .position(|job| matches!(job.progress, Progress::Reclaimable(_)))?;
        let Progress::Reclaimable(proof) = self.teardowns[index].progress else {
            return None;
        };
        // Reclaimable jobs and the last slot are both outside the active
        // prefix. Confirmed reset empties the prefix before marking jobs.
        debug_assert!(index >= self.teardown_render_epochs);
        let job = self.teardowns.swap_remove(index);
        if let Some(backing) = &job.resource.backing
            && let GuestAccess::Persistent(access) = &backing.access
        {
            // SAFETY: The job is reclaimable only after fenced retirement or
            // confirmed reset. The mapping itself leaves with the owner below.
            unsafe { self.retire_render_access(access) };
        }
        Some(ReclaimedResource {
            proof,
            _bar_reservation: job.bar_reservation,
            _resource: job.resource,
        })
    }

    /// Earliest unfinished retirement deadline on the device's monotonic clock.
    ///
    /// After loss, the runtime schedules any reset readback retries separately.
    pub fn resource_teardown_deadline_ns(&self) -> Option<u64> {
        if self.lost {
            return None;
        }
        self.teardowns
            .iter()
            .filter(|job| !matches!(job.progress, Progress::Reclaimable(_)))
            .map(|job| job.deadline)
            .min()
    }

    /// Services accepted retirements in task context on an owner without a
    /// transactional display service loop. Does not sleep, wait for a command,
    /// or run the legacy blocking reset path.
    ///
    /// A failed reset readback leaves all uncertain work retained. Retry from
    /// task context after releasing the device lock, not in a locked loop.
    pub(super) fn service_resource_teardowns(&mut self) -> Result<(), ResetUnconfirmed> {
        if !self
            .teardowns
            .iter()
            .any(|job| !matches!(job.progress, Progress::Reclaimable(_)))
        {
            return Ok(());
        }
        if !self.lost {
            self.raw.ctrl_notify();
            self.lost = !self.raw.teardown_ready() || self.raw.pump_completions().is_err();
            self.reap_render_completions();
            advance(&mut self.teardowns, &mut self.raw, &mut self.lost);
        }
        if self.lost {
            self.try_stop_dma()?;
        }
        Ok(())
    }

    // Called only after the shared transport has confirmed whole-device stop.
    pub(super) fn confirm_resource_teardown_stop(&mut self) {
        self.retire_render_dma_after_reset();
        for job in &mut self.teardowns {
            if let Progress::Waiting(_, token) = job.progress {
                let _ = self.raw.take_display_result(token);
            }
            if !matches!(job.progress, Progress::Reclaimable(_)) {
                job.progress = Progress::Reclaimable(ResourceReclaimProof::DeviceReset);
            }
        }
    }
}

// Shared with display service, which already pumps controlq and handles
// device-wide stop. No guard destructor runs during advancement.
pub(super) fn advance<T: Transport>(
    teardowns: &mut [Teardown],
    raw: &mut VirtIoGpu<T>,
    lost: &mut bool,
) {
    if teardowns.is_empty() || *lost {
        return;
    }
    if !raw.teardown_ready() {
        *lost = true;
        return;
    }
    for job in teardowns {
        if let Err(error) = job.advance(raw) {
            log::warn!(
                "virtio-gpu: retirement {:?}: {error}; retaining owners",
                job.id
            );
            *lost = true;
            return;
        }
    }
    raw.ctrl_notify();
}

impl Teardown {
    fn advance<T: Transport>(&mut self, raw: &mut VirtIoGpu<T>) -> Result<(), Error> {
        let step = match self.progress {
            Progress::Reclaimable(_) => return Ok(()),
            Progress::Ready(step) => step,
            Progress::Waiting(step, token) => match raw.take_display_result(token)? {
                None if raw.ctrl.now_ns() >= self.deadline => return Err(Error::TimedOut),
                None => return Ok(()),
                Some(()) => match step {
                    TeardownStep::Unmap => after_unmap(&self.resource),
                    TeardownStep::Detach => TeardownStep::Unref,
                    TeardownStep::Unref => {
                        self.progress =
                            Progress::Reclaimable(ResourceReclaimProof::CommandsCompleted);
                        return Ok(());
                    }
                },
            },
        };
        self.progress = Progress::Ready(step);
        if raw.ctrl.now_ns() >= self.deadline {
            return Err(Error::TimedOut);
        }
        // A conservative render attachment can still be leased after the
        // caller stopped using this handle. Do not detach it underneath a
        // command; the normal teardown timeout can still force a reset.
        if self.resource.render_in_flight() {
            return Ok(());
        }
        match raw.enqueue_teardown(self.resource.id, step) {
            Ok(token) => self.progress = Progress::Waiting(step, token),
            Err(Error::QueueBusy) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

fn after_unmap(resource: &Resource) -> TeardownStep {
    // Blob guest ranges are supplied by CREATE_BLOB, not a separate
    // RESOURCE_ATTACH_BACKING. Keep them owned through successful UNREF.
    if resource.attached {
        TeardownStep::Detach
    } else {
        TeardownStep::Unref
    }
}
