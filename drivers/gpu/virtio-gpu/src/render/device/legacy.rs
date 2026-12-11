//! Compatibility scanout for the managed VirtIO owner.

use alloc::format;

use rdif_display::{OutputId, OutputKind};
use virtio_drivers::{Hal, transport::Transport};

use super::{ResourceKind, VirtIoGpuDevice, map_error, scanout_format};
use crate::{
    Error, Rect,
    legacy_display::{
        DisplayController, DisplayError, DisplayEvent, DisplayState, Framebuffer, Mode, OutputInfo,
        ScanoutBuffer,
    },
    render::{BufferDescriptor, Completion, CompletionStatus, GpuError, PixelFormat, RenderDevice},
};

impl<H: Hal, T: Transport> VirtIoGpuDevice<H, T> {
    fn output_index(&self, id: OutputId) -> Result<usize, DisplayError> {
        let index = id.id() as usize;
        if index < self.outputs.len() {
            Ok(index)
        } else {
            Err(DisplayError::InvalidOutput)
        }
    }

    fn scanout_resource(&self, state: &DisplayState) -> Result<Option<u32>, DisplayError> {
        let Some(framebuffer) = &state.framebuffer else {
            return Ok(None);
        };
        let ScanoutBuffer::Gpu(handle) = &framebuffer.buffer else {
            return Err(DisplayError::Unsupported);
        };
        let resource = self
            .resources
            .get(&handle.id().get())
            .ok_or(DisplayError::Gpu(GpuError::InvalidHandle))?;
        let expected = BufferDescriptor::Image2d {
            width: framebuffer.width,
            height: framebuffer.height,
            stride: framebuffer.stride,
            format: framebuffer.format,
        };
        match resource.kind {
            ResourceKind::TwoD(descriptor) if descriptor == expected => {}
            ResourceKind::ThreeD(desc)
                if desc.width == framebuffer.width
                    && desc.height == framebuffer.height
                    && scanout_format(framebuffer.format)
                        .is_some_and(|expected| desc.format == expected as u32) => {}
            ResourceKind::Blob(desc)
                if u64::try_from(
                    framebuffer
                        .required_len()
                        .ok_or(DisplayError::InvalidState)?,
                )
                .is_ok_and(|needed| needed <= desc.size) => {}
            _ => return Err(DisplayError::InvalidState),
        }
        Ok(Some(resource.id))
    }

    fn rollback_scanout(&mut self, index: usize) -> Result<(), DisplayError> {
        let old = self.states[index]
            .as_ref()
            .and_then(|state| state.framebuffer.clone());
        if let Some(framebuffer) = old {
            let ScanoutBuffer::Gpu(handle) = &framebuffer.buffer else {
                return Err(DisplayError::InvalidState);
            };
            let rect = Rect {
                x: 0,
                y: 0,
                width: framebuffer.width,
                height: framebuffer.height,
            };
            let resource_id = self.resource_id(*handle).map_err(DisplayError::Gpu)?;
            let result = self.bind_scanout(index as u32, resource_id, &framebuffer, rect);
            // The rollback runs after a failed commit; deliver it right away so
            // the device is not left on the rejected binding until the next
            // transaction happens to kick.
            self.raw.ctrl_notify();
            result
        } else {
            let result = self
                .raw
                .set_scanout(Rect::default(), index as u32, 0)
                .map_err(map_display_error);
            self.raw.ctrl_notify();
            result
        }
    }

    fn fail_commit_after_bind(&mut self, index: usize, error: DisplayError) -> DisplayError {
        if self.rollback_scanout(index).is_err() {
            self.mark_lost();
            DisplayError::DeviceLost
        } else {
            error
        }
    }

    fn bind_scanout(
        &mut self,
        output: u32,
        resource_id: u32,
        framebuffer: &Framebuffer,
        rect: Rect,
    ) -> Result<(), DisplayError> {
        let kind = &self
            .resources
            .values()
            .find(|resource| resource.id == resource_id)
            .ok_or(DisplayError::Gpu(GpuError::InvalidHandle))?
            .kind;
        match kind {
            ResourceKind::Blob(_) => self
                .raw
                .set_scanout_blob(
                    rect,
                    output,
                    resource_id,
                    match framebuffer.format {
                        PixelFormat::Xrgb8888 => 2,
                        PixelFormat::Argb8888 => 1,
                        _ => return Err(DisplayError::Unsupported),
                    },
                    framebuffer.stride,
                    u32::try_from(framebuffer.offset).map_err(|_| DisplayError::InvalidState)?,
                )
                .map_err(map_display_error),
            ResourceKind::TwoD(_) | ResourceKind::ThreeD(_) => self
                .raw
                .set_scanout(rect, output, resource_id)
                .map_err(map_display_error),
            ResourceKind::Display2d(_) => Err(DisplayError::Unsupported),
        }
    }
}

impl<H: Hal + 'static, T: Transport + Send + 'static> DisplayController for VirtIoGpuDevice<H, T> {
    fn output_count(&self) -> u32 {
        self.outputs.len() as u32
    }

    fn output(&self, id: OutputId) -> Result<OutputInfo, DisplayError> {
        let index = self.output_index(id)?;
        let output = self.outputs[index];
        let mode = output.size.map(|(width, height)| Mode {
            width,
            height,
            refresh_millihz: 0,
        });
        Ok(OutputInfo {
            id,
            name: format!("Virtual-{}", index + 1),
            kind: OutputKind::Virtual,
            connected: output.connected,
            physical_size_mm: None,
            modes: mode.into_iter().collect(),
            preferred_mode: mode,
            formats: alloc::vec![PixelFormat::Xrgb8888, PixelFormat::Argb8888],
        })
    }

    fn current_state(&self, id: OutputId) -> Result<Option<DisplayState>, DisplayError> {
        Ok(self.states[self.output_index(id)?].clone())
    }

    fn check(&self, state: &DisplayState) -> Result<(), DisplayError> {
        if self.transactions.is_some() {
            return Err(DisplayError::Unsupported);
        }
        if self.lost || self.raw.is_reset() {
            return Err(DisplayError::DeviceLost);
        }
        let index = self.output_index(state.output)?;
        if state.framebuffer.is_none() {
            return if state.mode.is_none() && state.damage.is_empty() {
                Ok(())
            } else {
                Err(DisplayError::InvalidState)
            };
        }
        let framebuffer = state.framebuffer.as_ref().unwrap();
        let mode = state.mode.ok_or(DisplayError::InvalidState)?;
        if !self.outputs[index].connected
            || self.outputs[index].size != Some((mode.width, mode.height))
            || mode.refresh_millihz != 0
            || mode.width != framebuffer.width
            || mode.height != framebuffer.height
            || !matches!(
                framebuffer.format,
                PixelFormat::Xrgb8888 | PixelFormat::Argb8888
            )
            || framebuffer.required_len().is_none()
        {
            return Err(DisplayError::InvalidState);
        }
        self.scanout_resource(state)?;
        let ScanoutBuffer::Gpu(handle) = &framebuffer.buffer else {
            return Err(DisplayError::Unsupported);
        };
        if matches!(
            self.resources[&handle.id().get()].kind,
            ResourceKind::TwoD(_) | ResourceKind::ThreeD(_)
        ) && (framebuffer.offset != 0
            || framebuffer.stride
                != framebuffer
                    .width
                    .checked_mul(4)
                    .ok_or(DisplayError::InvalidState)?)
        {
            return Err(DisplayError::InvalidState);
        }
        for damage in &state.damage {
            if damage.width == 0
                || damage.height == 0
                || damage
                    .x
                    .checked_add(damage.width)
                    .is_none_or(|end| end > mode.width)
                || damage
                    .y
                    .checked_add(damage.height)
                    .is_none_or(|end| end > mode.height)
            {
                return Err(DisplayError::InvalidState);
            }
        }
        Ok(())
    }

    fn commit(&mut self, state: &DisplayState) -> Result<Completion, DisplayError> {
        self.check(state)?;
        let index = self.output_index(state.output)?;
        let Some(framebuffer) = &state.framebuffer else {
            if let Err(error) = self.raw.set_scanout(Rect::default(), index as u32, 0) {
                return Err(self.fail_commit_after_bind(index, map_display_error(error)));
            }
            self.states[index] = Some(state.clone());
            // Deliver the scanout-off batch: nothing else is queued behind it.
            self.raw.ctrl_notify();
            return Ok(Completion::Complete);
        };
        let resource_id = self
            .scanout_resource(state)?
            .ok_or(DisplayError::InvalidState)?;
        let ScanoutBuffer::Gpu(handle) = &framebuffer.buffer else {
            return Err(DisplayError::Unsupported);
        };
        let kind = &self.resources[&handle.id().get()].kind;
        let full = Rect {
            x: 0,
            y: 0,
            width: framebuffer.width,
            height: framebuffer.height,
        };
        // Only guest-backed 2D resources need a host transfer. Virgl 3D and
        // blob resources are already populated by their rendering commands.
        if matches!(kind, ResourceKind::TwoD(_)) {
            let required = framebuffer
                .required_len()
                .ok_or(DisplayError::InvalidState)?;
            if let Some(backing) = &self.resources[&handle.id().get()].backing {
                backing
                    .sync_for_device(0..required)
                    .map_err(DisplayError::Gpu)?;
            }
            self.raw
                .transfer_to_host_2d(full, 0, resource_id)
                .map_err(map_display_error)?;
        }
        if let Err(error) = self.bind_scanout(index as u32, resource_id, framebuffer, full) {
            return Err(self.fail_commit_after_bind(index, error));
        }
        if let Err(error) = self.raw.resource_flush(full, resource_id) {
            return Err(self.fail_commit_after_bind(index, map_display_error(error)));
        }
        self.states[index] = Some(state.clone());
        // The whole page-flip transaction (transfer, bind, flush) is
        // fire-and-forget; one boundary notify delivers it — Linux
        // `virtio_gpu_notify()` at the end of the atomic commit.
        self.raw.ctrl_notify();
        Ok(Completion::Complete)
    }

    fn commit_status(&mut self, completion: Completion) -> Result<CompletionStatus, DisplayError> {
        <Self as RenderDevice>::completion_status(self, completion).map_err(DisplayError::Gpu)
    }

    fn poll_event(&mut self) -> Option<DisplayEvent> {
        self.events.pop_front()
    }
}

fn map_display_error(error: Error) -> DisplayError {
    match error {
        Error::DeviceLost => DisplayError::DeviceLost,
        error => DisplayError::Gpu(map_error(error)),
    }
}
