use alloc::{collections::VecDeque, vec};
use core::num::NonZeroU32;

use rdif_display::transaction::{
    CursorCapabilities, CursorChange, CursorPlacement, DisplayError, DisplayImageId, ImageFormat,
    ImageUseId, LayerCapabilities, LayerConfig, LayerId, LayerInfo, LayerState, PipelineConfig,
    PipelineId, Point, Size,
};
use rdif_image::FourCc;

use super::{Image, ImageSource, Scanout, Step};
use crate::{CursorCommand, DisplayControl, Rect};

pub(super) const SIDE: u32 = 64;

/// One host-only image per output, retained until device reset. A used
/// descriptor only releases the command, never the referenced host image.
pub(super) struct Slot {
    resource: NonZeroU32,
    pub(super) created: bool,
}

impl Slot {
    pub(super) fn new(id: u32) -> Self {
        Self {
            resource: NonZeroU32::new(id).expect("reserved wire ID"),
            created: false,
        }
    }
}

pub(super) fn layer(index: usize) -> (LayerInfo, LayerState) {
    let id = LayerId::new(index as u64 * 2 + 1);
    (
        LayerInfo {
            id,
            possible_pipelines: vec![PipelineId::new(index as u64)],
            capabilities: LayerCapabilities::Cursor(CursorCapabilities {
                formats: vec![ImageFormat::linear(FourCc::ARGB8888)],
                width: SIDE..=SIDE,
                height: SIDE..=SIDE,
                hotspot: true,
                placement: CursorPlacement::OutputRelative,
                independent_updates: true,
            }),
        },
        LayerState {
            layer: id,
            config: LayerConfig::Disabled,
        },
    )
}

pub(super) fn usage(layer: Option<LayerState>) -> Option<(DisplayImageId, ImageUseId)> {
    match layer?.config {
        LayerConfig::Cursor { state, usage } => Some((state.image, usage)),
        _ => None,
    }
}

pub(super) fn append(
    index: usize,
    change: Option<CursorChange>,
    before: Scanout,
    target: &mut Scanout,
    lookup: impl Fn(DisplayImageId) -> Option<Image>,
    slot: Option<&Slot>,
    steps: &mut VecDeque<Step>,
) -> Result<(), DisplayError> {
    let active = matches!(target.pipeline.config, PipelineConfig::Active { .. });
    let scanout = index as u32;
    let before_usage = usage(before.cursor);
    if let Some(change) = change {
        let slot = slot.ok_or(DisplayError::InvalidObject)?;
        let resource = slot.resource;
        let layer = target.cursor.as_mut().ok_or(DisplayError::InvalidObject)?;
        match change {
            CursorChange::Set(state) => {
                if !active || state.pipeline != target.pipeline.pipeline {
                    return Err(DisplayError::InvalidState);
                }
                let image = lookup(state.image).ok_or(DisplayError::InvalidImage)?;
                if image.format != ImageFormat::linear(FourCc::ARGB8888)
                    || image.size
                        != (Size {
                            width: SIDE,
                            height: SIDE,
                        })
                {
                    return Err(DisplayError::Unsupported);
                }
                let ImageSource::Legacy2d { .. } = image.source else {
                    return Err(DisplayError::Unsupported);
                };
                let hotspot = hotspot(state.hotspot)?;
                if !slot.created {
                    steps.push_back(Step::CreateCursor(resource.get()));
                }
                steps.push_back(Step::AttachImport {
                    image,
                    resource_id: resource.get(),
                });
                steps.push_back(Step::Control(DisplayControl::Transfer2d {
                    rect: Rect {
                        x: 0,
                        y: 0,
                        width: SIDE,
                        height: SIDE,
                    },
                    offset: 0,
                    resource_id: resource.get(),
                }));
                steps.push_back(Step::DetachImport(resource.get()));
                steps.push_back(Step::Cursor(CursorCommand::Update {
                    scanout,
                    resource,
                    position: [state.position.x, state.position.y],
                    hotspot,
                }));
                layer.config = LayerConfig::Cursor {
                    state,
                    usage: before_usage.map_or(ImageUseId::new(0), |(_, usage)| usage),
                };
            }
            CursorChange::Move(point) => {
                if let LayerConfig::Cursor { state, .. } = &mut layer.config {
                    if !active {
                        return Err(DisplayError::InvalidState);
                    }

                    steps.push_back(Step::Cursor(CursorCommand::Move {
                        scanout,
                        resource,
                        position: [point.x, point.y],
                    }));
                    state.position = point;
                }
            }
            CursorChange::Hide => layer.config = LayerConfig::Disabled,
        }
    }
    if before_usage.is_some() && usage(target.cursor).is_none() {
        // A scanout disable must hide its cursor first, even when the
        // caller did not explicitly include a cursor change.
        steps.push_front(Step::Cursor(CursorCommand::Hide { scanout }));
    }
    Ok(())
}

fn hotspot(point: Point) -> Result<[u32; 2], DisplayError> {
    if !(0..SIDE as i32).contains(&point.x) || !(0..SIDE as i32).contains(&point.y) {
        return Err(DisplayError::InvalidState);
    }
    Ok([point.x as u32, point.y as u32])
}
