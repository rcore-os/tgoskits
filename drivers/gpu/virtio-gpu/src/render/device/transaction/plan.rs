//! Pure validation and lowering of display intent into queue work.

use alloc::collections::{BTreeMap, VecDeque};

use dma_api::DmaAccessPool;
use rdif_display::transaction::{
    BlendMode, CommitPolicy, CursorChange, Damage, DisplayError, DisplayTransaction, ImageUseId,
    LayerChange, LayerConfig, Mode, OutputChange, PipelineChange, PipelineConfig, Size,
    SurfaceChange,
};
use rdif_image::FourCc;

use super::{
    CURSOR, ConnectionState, Engine, Image, ImageSource, PRIMARY, Plan, ROUTE, Resource,
    ResourceKind, Step, cursor, image::UploadLease,
};
use crate::{DisplayControl, Rect};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Planning {
    Check,
    Admit,
}

impl Engine {
    pub(super) fn plan(
        &self,
        txn: &DisplayTransaction,
        planning: Planning,
        resources: &BTreeMap<u64, Resource>,
    ) -> Result<Plan, DisplayError> {
        if txn.policy != CommitPolicy::Ordered {
            return Err(DisplayError::Unsupported);
        }
        txn.validate_intent()
            .map_err(|_| DisplayError::InvalidState)?;
        let index = self.transaction_index(txn)?;
        let mut lanes = if txn.outputs.is_empty() && txn.pipelines.is_empty() {
            0
        } else {
            PRIMARY | CURSOR | ROUTE
        };
        for change in &txn.layers {
            lanes |= if change.layer().get().is_multiple_of(2) {
                PRIMARY
            } else {
                CURSOR
            };
        }
        let mut before = self.scanout(index);
        for job in self.pending.iter().filter(|job| job.plan.index == index) {
            if planning == Planning::Admit && job.plan.lanes & lanes != 0 {
                return Err(DisplayError::Busy);
            }
            if planning == Planning::Check {
                // Validation sees accepted intent, not queue pressure.
                // Never reuse the other lane from a job's stale snapshot.
                before.merge(job.plan.lanes, job.plan.target);
            }
        }
        let mut target = before;
        let mut dirty = None;
        let mut cursor_change = None;
        if let Some(change) = txn.outputs.first() {
            target.output.pipeline = match *change {
                OutputChange::Bind { pipeline, .. } if pipeline == before.pipeline.pipeline => {
                    Some(pipeline)
                }
                OutputChange::Bind { .. } => return Err(DisplayError::Unsupported),
                OutputChange::Unbind(_) => None,
            };
        }
        if let Some(change) = txn.pipelines.first() {
            target.pipeline.config = match *change {
                PipelineChange::Disable(_) => PipelineConfig::Disabled,
                PipelineChange::SetMode { mode, .. }
                    if self.topology.pipelines[index].modes.contains(&mode) =>
                {
                    PipelineConfig::Active { mode }
                }
                PipelineChange::SetMode { .. } => return Err(DisplayError::Unsupported),
            };
        }
        if matches!(txn.outputs.first(), Some(OutputChange::Unbind(_)))
            || matches!(txn.pipelines.first(), Some(PipelineChange::Disable(_)))
        {
            if matches!(txn.pipelines.first(), Some(PipelineChange::SetMode { .. }))
                || matches!(txn.outputs.first(), Some(OutputChange::Bind { .. }))
            {
                return Err(DisplayError::InvalidState);
            }
            target.reset_bindings();
        }
        for change in &txn.layers {
            match change {
                LayerChange::Disable(layer) if !layer.get().is_multiple_of(2) => {
                    cursor_change = Some(CursorChange::Hide)
                }
                LayerChange::Disable(_) => target.primary.config = LayerConfig::Disabled,
                LayerChange::Cursor { layer, change } if !layer.get().is_multiple_of(2) => {
                    cursor_change = Some(*change)
                }
                LayerChange::Cursor { .. } => return Err(DisplayError::InvalidState),
                LayerChange::Surface { layer, .. } if !layer.get().is_multiple_of(2) => {
                    return Err(DisplayError::InvalidState);
                }
                LayerChange::Surface {
                    change: SurfaceChange::Set { state, damage },
                    ..
                } => {
                    target.primary.config = LayerConfig::Surface {
                        state: *state,
                        // Filled in only when accepting the validated plan.
                        usage: before.usage().unwrap_or(ImageUseId::new(0)),
                    };
                    dirty = Some(damage);
                }
                LayerChange::Surface { change, .. } => {
                    let LayerConfig::Surface { state, .. } = &mut target.primary.config else {
                        return Err(DisplayError::InvalidState);
                    };
                    match change {
                        SurfaceChange::Refresh(damage) => dirty = Some(damage),
                        SurfaceChange::Geometry(geometry) => state.geometry = *geometry,
                        SurfaceChange::Composition(composition) => state.composition = *composition,
                        SurfaceChange::Set { .. } => unreachable!("handled above"),
                    }
                }
            }
        }
        let mut commands = VecDeque::new();
        let new_use = target.image().is_some() && target.image() != before.image();
        let routed = target.output.pipeline == Some(target.pipeline.pipeline)
            && self.topology.outputs[index].connection == ConnectionState::Connected;
        match (
            target.primary.config,
            target.pipeline.config,
            target.output.pipeline,
        ) {
            (LayerConfig::Disabled, PipelineConfig::Disabled, None) => {}
            (
                LayerConfig::Disabled,
                PipelineConfig::Active {
                    mode: Mode::Virtual(_),
                },
                Some(_),
            ) if routed => {
                // Keeping the virtual route and mode does not program timing.
                // Only the primary image binding needs a hardware change.
            }
            (
                LayerConfig::Surface { state, .. },
                PipelineConfig::Active {
                    mode: Mode::Virtual(mode),
                },
                Some(pipeline),
            ) => {
                if !routed || pipeline != state.pipeline {
                    return Err(DisplayError::InvalidState);
                }
                let image = self
                    .images
                    .get(&state.image)
                    .ok_or(DisplayError::InvalidImage)?;
                let scanout_rect = validate_surface(state, image, mode.size, dirty)?;
                let bind_needed = new_use
                    || before.output != target.output
                    || before.pipeline != target.pipeline
                    || matches!(before.primary.config, LayerConfig::Surface { state: old, .. } if old.geometry != state.geometry);
                let resource = resources
                    .get(&image.resource)
                    .ok_or(DisplayError::InvalidImage)?;
                let resource_id = resource.id;
                let rect = Rect {
                    x: 0,
                    y: 0,
                    width: image.size.width,
                    height: image.size.height,
                };
                let refresh = bind_needed || dirty.is_some_and(|d| !matches!(d, Damage::Unchanged));
                if refresh {
                    let control = DisplayControl::Transfer2d {
                        rect,
                        offset: 0,
                        resource_id,
                    };
                    match image.source {
                        ImageSource::Imported2d { .. } => {
                            commands.push_back(Step::AttachImport {
                                image: *image,
                                resource_id,
                            });
                            commands.push_back(Step::Control(control));
                        }
                        ImageSource::Legacy2d { byte_len } => {
                            commands.push_back(Step::Upload {
                                resource: image.resource,
                                byte_len,
                                control,
                            });
                        }
                        // Rendering already populated these host resources.
                        ImageSource::Texture | ImageSource::Blob { .. } => (),
                    }
                }
                if bind_needed {
                    let scanout_id = index as u32;
                    let bind = match image.source {
                        ImageSource::Blob {
                            format,
                            stride,
                            offset,
                        } => DisplayControl::SetScanoutBlob {
                            rect: scanout_rect,
                            image_width: image.size.width,
                            image_height: image.size.height,
                            scanout_id,
                            resource_id,
                            format,
                            stride,
                            offset,
                        },
                        _ => DisplayControl::SetScanout {
                            rect: scanout_rect,
                            scanout_id,
                            resource_id,
                        },
                    };
                    commands.push_back(Step::Control(bind));
                }
                if refresh {
                    commands.push_back(Step::Control(DisplayControl::Flush { rect, resource_id }));
                    // Some hosts need 2D backing attached at SET_SCANOUT.
                    if matches!(image.source, ImageSource::Imported2d { .. }) {
                        commands.push_back(Step::DetachImport(resource_id));
                    }
                }
            }
            _ => return Err(DisplayError::InvalidState),
        }
        if target.image().is_none() && before.image().is_some() {
            // Keep the old image use until this exact fenced unbind succeeds.
            commands.push_back(Step::Control(DisplayControl::SetScanout {
                rect: Rect::default(),
                scanout_id: index as u32,
                resource_id: 0,
            }));
        }
        cursor::append(
            index,
            cursor_change,
            before,
            &mut target,
            &self.images,
            resources,
            &mut commands,
        )?;
        let mut uploads = [None; 2];
        for (slot, resource) in
            uploads
                .iter_mut()
                .zip(commands.iter().filter_map(|step| match step {
                    Step::Upload { resource, .. } => Some(*resource),
                    Step::AttachImport { image, .. } => Some(image.resource),
                    _ => None,
                }))
        {
            *slot = Some(resource);
            if planning == Planning::Admit
                && self
                    .pending
                    .iter()
                    .any(|job| job.plan.uploads.contains(slot))
            {
                return Err(DisplayError::Busy);
            }
        }
        let old_cursor = cursor::usage(before.cursor);
        let next_cursor = cursor::usage(target.cursor);
        let cursor_changed =
            old_cursor.map(|(image, _)| image) != next_cursor.map(|(image, _)| image);
        Ok(Plan {
            index,
            lanes,
            target,
            commands,
            uploads,
            new_use,
            new_cursor_use: cursor_changed && next_cursor.is_some(),
        })
    }

    fn transaction_index(&self, txn: &DisplayTransaction) -> Result<usize, DisplayError> {
        let mut index = None;
        let mut select = |i: Option<usize>| {
            let i = i.ok_or(DisplayError::InvalidObject)?;
            if index.is_some_and(|previous| previous != i) {
                return Err(DisplayError::Unsupported);
            }
            index = Some(i);
            Ok(())
        };
        for change in &txn.outputs {
            select(
                self.confirmed
                    .outputs
                    .iter()
                    .position(|s| s.output == change.output()),
            )?;
        }
        for change in &txn.pipelines {
            select(
                self.confirmed
                    .pipelines
                    .iter()
                    .position(|s| s.pipeline == change.pipeline()),
            )?;
        }
        for change in &txn.layers {
            select(
                self.confirmed
                    .layers
                    .iter()
                    .find(|s| s.layer == change.layer())
                    .map(|s| (s.layer.get() / 2) as usize),
            )?;
        }
        index.ok_or(DisplayError::InvalidState)
    }
}

impl Plan {
    pub(super) fn reserve_upload(
        &self,
        resources: &BTreeMap<u64, Resource>,
        pool: Option<&mut DmaAccessPool>,
    ) -> Result<Option<UploadLease>, DisplayError> {
        let Some(image) = self.commands.iter().find_map(|step| match step {
            Step::AttachImport { image, .. } => Some(image),
            _ => None,
        }) else {
            return Ok(None);
        };
        let Some(Resource {
            kind: ResourceKind::Display2d(mapping),
            ..
        }) = resources.get(&image.resource)
        else {
            return Err(DisplayError::InvalidImage);
        };
        let ImageSource::Imported2d { byte_len } = image.source else {
            return Err(DisplayError::InvalidImage);
        };
        UploadLease::begin(pool.ok_or(DisplayError::Unsupported)?, mapping, byte_len).map(Some)
    }
}

fn validate_surface(
    state: rdif_display::transaction::SurfaceState,
    image: &Image,
    mode: Size,
    damage: Option<&Damage>,
) -> Result<Rect, DisplayError> {
    let geometry = state.geometry;
    if !matches!(image.format.fourcc, FourCc::XRGB8888 | FourCc::ARGB8888)
        || (geometry.source.x | geometry.source.y) & 0xffff != 0
        || geometry.source.width != mode.width << 16
        || geometry.source.height != mode.height << 16
        || geometry.destination.origin.x != 0
        || geometry.destination.origin.y != 0
        || geometry.destination.size != mode
        || state.composition.blend != BlendMode::Opaque
        || state.composition.alpha != u16::MAX
        || state.composition.z_order != 0
    {
        return Err(DisplayError::Unsupported);
    }
    let x = geometry.source.x >> 16;
    let y = geometry.source.y >> 16;
    if x.checked_add(mode.width)
        .is_none_or(|end| end > image.size.width)
        || y.checked_add(mode.height)
            .is_none_or(|end| end > image.size.height)
    {
        return Err(DisplayError::InvalidState);
    }
    if let Some(Damage::Regions(regions)) = damage {
        for rect in regions {
            if rect.origin.x < 0
                || rect.origin.y < 0
                || rect.size.width == 0
                || rect.size.height == 0
                || rect.end().is_none_or(|end| {
                    end.x as u32 > image.size.width || end.y as u32 > image.size.height
                })
            {
                return Err(DisplayError::InvalidState);
            }
        }
    }
    Ok(Rect {
        x,
        y,
        width: mode.width,
        height: mode.height,
    })
}
