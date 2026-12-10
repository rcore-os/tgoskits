use alloc::{
    collections::{BTreeMap, VecDeque},
    vec,
};
use core::num::NonZeroU32;

use rdif_display::transaction::{
    CursorCapabilities, CursorChange, CursorPlacement, DisplayError, DisplayImageId, ImageFormat,
    ImageUseId, LayerCapabilities, LayerConfig, LayerId, LayerInfo, LayerState, PipelineConfig,
    PipelineId, Point, Size,
};
use rdif_image::FourCc;

use super::{Image, ImageSource, Resource, Scanout, Step};
use crate::{CursorCommand, DisplayControl, Rect};

const SIDE: u32 = 64;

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
    images: &BTreeMap<DisplayImageId, Image>,
    resources: &BTreeMap<u64, Resource>,
    steps: &mut VecDeque<Step>,
) -> Result<(), DisplayError> {
    let active = matches!(target.pipeline.config, PipelineConfig::Active { .. });
    let scanout = index as u32;
    let before_usage = usage(before.cursor);
    if let Some(change) = change {
        let layer = target.cursor.as_mut().ok_or(DisplayError::InvalidObject)?;
        match change {
            CursorChange::Set(state) => {
                if !active || state.pipeline != target.pipeline.pipeline {
                    return Err(DisplayError::InvalidState);
                }
                let image = *images.get(&state.image).ok_or(DisplayError::InvalidImage)?;
                if image.format != ImageFormat::linear(FourCc::ARGB8888)
                    || image.size
                        != (Size {
                            width: SIDE,
                            height: SIDE,
                        })
                {
                    return Err(DisplayError::Unsupported);
                }
                let ImageSource::Legacy2d { byte_len } = image.source else {
                    return Err(DisplayError::Unsupported);
                };
                let resource = resource_id(image, resources)?;
                let hotspot = hotspot(state.hotspot)?;
                steps.push_back(Step::Upload {
                    resource: image.resource,
                    byte_len,
                    control: DisplayControl::Transfer2d {
                        rect: Rect {
                            x: 0,
                            y: 0,
                            width: SIDE,
                            height: SIDE,
                        },
                        offset: 0,
                        resource_id: resource.get(),
                    },
                });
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
                    let image = *images.get(&state.image).ok_or(DisplayError::InvalidImage)?;
                    let resource = resource_id(image, resources)?;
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

fn resource_id(
    image: Image,
    resources: &BTreeMap<u64, Resource>,
) -> Result<NonZeroU32, DisplayError> {
    let resource = resources
        .get(&image.resource)
        .ok_or(DisplayError::InvalidImage)?;
    NonZeroU32::new(resource.id).ok_or(DisplayError::InvalidImage)
}
