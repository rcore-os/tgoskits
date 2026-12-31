//! Cursor layer state. Only shape replacement reads the client image.
use super::*;

pub(super) const CURSOR: LayerId = LayerId::new(2);

pub(super) fn change(layer: &LayerChange) -> Option<CursorChange> {
    match layer {
        LayerChange::Cursor {
            layer: CURSOR,
            change,
        } => Some(*change),
        LayerChange::Disable(CURSOR) => Some(CursorChange::Hide),
        _ => None,
    }
}

impl FixedOutput {
    pub(super) fn add_cursor(&mut self, size: Size) {
        self.topology.layers.push(LayerInfo {
            id: CURSOR,
            possible_pipelines: vec![PIPE],
            capabilities: LayerCapabilities::Cursor(CursorCapabilities {
                formats: vec![ImageFormat::linear(FourCc::ARGB8888)],
                width: size.width..=size.width,
                height: size.height..=size.height,
                hotspot: false,
                placement: CursorPlacement::OutputRelative,
                independent_updates: true,
            }),
        });
        self.state.layers.push(LayerState {
            layer: CURSOR,
            config: LayerConfig::Disabled,
        });
    }

    pub(super) fn cursor_size(&self) -> Option<Size> {
        let LayerCapabilities::Cursor(caps) = &self.topology.layers.get(1)?.capabilities else {
            return None;
        };
        Some(Size {
            width: *caps.width.end(),
            height: *caps.height.end(),
        })
    }

    pub(super) fn check_cursor(
        &self,
        change: CursorChange,
        candidates: &[ImageCandidate],
        matched: &mut usize,
    ) -> Result<bool, DisplayError> {
        let size = self.cursor_size().ok_or(DisplayError::Unsupported)?;
        match change {
            CursorChange::Set(state) => {
                // The caller already supplies the image's top-left point.
                if state.pipeline != PIPE
                    || state.hotspot.x < 0
                    || state.hotspot.y < 0
                    || state.hotspot.x as u32 >= size.width
                    || state.hotspot.y as u32 >= size.height
                {
                    return Err(DisplayError::InvalidState);
                }
                self.check_image(CURSOR, state.image, candidates, matched)?;
                Ok(true)
            }
            CursorChange::Move(_) => match self.state.layers[1].config {
                LayerConfig::Cursor { .. } => Ok(true),
                _ => Err(DisplayError::InvalidState),
            },
            CursorChange::Hide => Ok(false),
        }
    }

    pub(super) fn update_cursor(
        &mut self,
        change: CursorChange,
        serial: u64,
    ) -> Result<(), DisplayError> {
        let old = self.state.layers[1].config;
        let (config, command) = match change {
            CursorChange::Set(state) => {
                let usage = ImageUseId::new(serial);
                let view = self
                    .views
                    .iter()
                    .find(|v| v.id == state.image)
                    .ok_or(DisplayError::InvalidImage)?;
                (
                    LayerConfig::Cursor { state, usage },
                    CursorUpdate::Set(view.source(), state.position),
                )
            }
            CursorChange::Move(position) => {
                let LayerConfig::Cursor { mut state, usage } = old else {
                    return Err(DisplayError::InvalidState);
                };
                state.position = position;
                (
                    LayerConfig::Cursor { state, usage },
                    CursorUpdate::Move(position),
                )
            }
            CursorChange::Hide if old == LayerConfig::Disabled => return Ok(()),
            CursorChange::Hide => (LayerConfig::Disabled, CursorUpdate::Hide),
        };
        self.presenter
            .as_mut()
            .ok_or(DisplayError::DeviceLost)?
            .cursor(command)?;
        if !matches!(change, CursorChange::Move(_))
            && let LayerConfig::Cursor { usage, .. } = old
        {
            self.retired.push(usage);
        }
        self.state.layers[1].config = config;
        Ok(())
    }
}
