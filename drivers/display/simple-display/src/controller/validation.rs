//! Validate every binding and byte extent before updating either plane.
use super::*;

impl FixedOutput {
    pub(super) fn layout(&self, layout: &ImageLayout, len: u64) -> Result<LayerId, DisplayError> {
        let layer = if layout.size == self.target.layout().size()
            && layout.format == ImageFormat::linear(FourCc::XRGB8888)
        {
            PRIMARY
        } else if Some(layout.size) == self.cursor_size()
            && layout.format == ImageFormat::linear(FourCc::ARGB8888)
        {
            CURSOR
        } else {
            return Err(DisplayError::Unsupported);
        };
        layout
            .validate_linear(&[len], RowPadding::VisibleExtent)
            .map_err(|_| DisplayError::InvalidImage)?;
        let plane = layout.planes[0];
        if !plane.offset.is_multiple_of(4) || !plane.stride.is_multiple_of(4) {
            return Err(DisplayError::InvalidImage);
        }
        Ok(layer)
    }

    pub(super) fn check_image(
        &self,
        layer: LayerId,
        id: DisplayImageId,
        candidates: &[ImageCandidate],
        matched: &mut usize,
    ) -> Result<(), DisplayError> {
        if let Some(candidate) = candidates.iter().find(|c| c.layer == layer) {
            if self.layout(&candidate.layout, usize::MAX as u64)? != layer {
                return Err(DisplayError::InvalidImage);
            }
            *matched += 1;
        } else if !self
            .views
            .iter()
            .any(|view| view.id == id && view.layer == layer)
        {
            return Err(DisplayError::InvalidImage);
        }
        Ok(())
    }
    pub(super) fn full(&self) -> Rect {
        Rect {
            origin: Point { x: 0, y: 0 },
            size: self.target.layout().size(),
        }
    }
    pub(super) fn validate(
        &self,
        t: &DisplayTransaction,
        candidates: &[ImageCandidate],
    ) -> Result<(), DisplayError> {
        use DisplayError::{InvalidObject, InvalidState, Unsupported};
        if self.stopped || self.lost {
            return Err(DisplayError::DeviceLost);
        }
        t.validate_intent().map_err(|_| InvalidState)?;
        if t.policy != CommitPolicy::Ordered {
            return Err(Unsupported);
        }
        let mut connected = self.state.outputs[0].pipeline.is_some();
        for change in &t.outputs {
            connected = match change {
                OutputChange::Bind {
                    output: OUTPUT,
                    pipeline: PIPE,
                } => true,
                OutputChange::Unbind(OUTPUT) => false,
                _ => return Err(InvalidObject),
            };
        }
        let mut active = matches!(
            self.state.pipelines[0].config,
            PipelineConfig::Active { .. }
        );
        for change in &t.pipelines {
            active = match change {
                PipelineChange::SetMode {
                    pipeline: PIPE,
                    mode,
                } if *mode == self.topology.pipelines[0].modes[0] => true,
                PipelineChange::Disable(PIPE) => false,
                _ => return Err(Unsupported),
            };
        }
        let mut visible = matches!(self.state.layers[0].config, LayerConfig::Surface { .. });
        let mut pointing = self
            .state
            .layers
            .get(1)
            .is_some_and(|l| matches!(l.config, LayerConfig::Cursor { .. }));
        let mut matched = 0;
        let full = self.full();
        for change in &t.layers {
            if let Some(command) = cursor::change(change) {
                pointing = self.check_cursor(command, candidates, &mut matched)?;
                continue;
            }
            let damage = match change {
                LayerChange::Disable(PRIMARY) => {
                    visible = false;
                    continue;
                }
                LayerChange::Surface {
                    layer: PRIMARY,
                    change: SurfaceChange::Set { state, damage },
                } => {
                    if state.pipeline != PIPE
                        || state.geometry.destination != full
                        || state.geometry.source
                            != (Crop {
                                x: 0,
                                y: 0,
                                width: full.size.width.checked_mul(65536).ok_or(Unsupported)?,
                                height: full.size.height.checked_mul(65536).ok_or(Unsupported)?,
                            })
                        || state.composition
                            != (Composition {
                                z_order: 0,
                                alpha: u16::MAX,
                                blend: BlendMode::Opaque,
                            })
                    {
                        return Err(Unsupported);
                    }
                    self.check_image(PRIMARY, state.image, candidates, &mut matched)?;
                    visible = true;
                    damage
                }
                LayerChange::Surface {
                    layer: PRIMARY,
                    change: SurfaceChange::Refresh(d),
                } if visible => d,
                _ => return Err(Unsupported),
            };
            if let Damage::Regions(rects) = damage {
                for r in rects {
                    let end = r.end().ok_or(InvalidState)?;
                    if r.origin.x < 0
                        || r.origin.y < 0
                        || end.x as u32 > full.size.width
                        || end.y as u32 > full.size.height
                    {
                        return Err(InvalidState);
                    }
                }
            }
        }
        if matched != candidates.len()
            || connected != active
            || visible != active
            || (pointing && !active)
        {
            return Err(InvalidState);
        }
        Ok(())
    }
}
