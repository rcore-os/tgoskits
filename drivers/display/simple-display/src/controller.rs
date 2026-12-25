//! Fixed primary plane. All validation and allocation precedes the first store.
use alloc::{sync::Arc, vec, vec::Vec};

use rdif_display::{OutputId, OutputKind, transaction::*};
use rdif_image::{FourCc, RowPadding};

use super::SimpleDisplay;

const OUTPUT: OutputId = OutputId::new(1);
const PIPE: PipelineId = PipelineId::new(1);
const PRIMARY: LayerId = LayerId::new(1);

struct View {
    id: DisplayImageId,
    image: Arc<dyn CpuImage>,
    offset: usize,
    pitch: usize,
}

/// Single-output controller over a permanently reserved platform aperture.
pub struct FixedOutput {
    target: SimpleDisplay,
    clean: Option<fn(usize, usize)>,
    topology: DisplayTopology,
    state: DisplayState,
    views: Vec<View>,
    retired: Vec<ImageUseId>,
    serial: u64,
    stopped: bool,
}

impl FixedOutput {
    /// The optional callback cleans the supplied virtual address range after writes.
    pub fn new(target: SimpleDisplay, clean: Option<fn(usize, usize)>) -> Self {
        let size = target.layout().size();
        let mode = Mode::Virtual(VirtualMode {
            size,
            refresh_millihertz: None,
        });
        let topology = DisplayTopology {
            outputs: vec![OutputInfo {
                id: OUTPUT,
                connection: ConnectionState::Connected,
                kind: OutputKind::Unknown,
                modes: vec![ModeInfo {
                    mode,
                    preferred: true,
                }],
                possible_pipelines: vec![PIPE],
            }],
            pipelines: vec![PipelineInfo {
                id: PIPE,
                modes: vec![mode],
                presentation: PresentationCapability::None,
            }],
            layers: vec![LayerInfo {
                id: PRIMARY,
                possible_pipelines: vec![PIPE],
                capabilities: LayerCapabilities::Primary(SurfaceCapabilities {
                    formats: vec![ImageFormat::linear(FourCc::XRGB8888)],
                    source_width: size.width..=size.width,
                    source_height: size.height..=size.height,
                    destination_width: size.width..=size.width,
                    destination_height: size.height..=size.height,
                    scaling: false,
                    blending: vec![BlendMode::Opaque],
                }),
            }],
        };
        let state = DisplayState {
            outputs: vec![OutputState {
                output: OUTPUT,
                pipeline: None,
            }],
            pipelines: vec![PipelineState {
                pipeline: PIPE,
                config: PipelineConfig::Disabled,
            }],
            layers: vec![LayerState {
                layer: PRIMARY,
                config: LayerConfig::Disabled,
            }],
        };
        Self {
            target,
            clean,
            topology,
            state,
            views: Vec::new(),
            retired: Vec::new(),
            serial: 0,
            stopped: false,
        }
    }
    /// Whether a synchronous commit still has retirement events to deliver.
    pub fn pending(&self) -> bool {
        !self.retired.is_empty()
    }
    /// Revoke access before dropping the retained source images.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.views.clear();
    }
    /// Whether all writes have ceased.
    pub fn stopped(&self) -> bool {
        self.stopped
    }

    fn next(&mut self) -> Result<u64, DisplayError> {
        self.serial = self.serial.checked_add(1).ok_or(DisplayError::DeviceLost)?;
        Ok(self.serial)
    }
    fn layout(&self, layout: &ImageLayout, len: u64) -> Result<(), DisplayError> {
        if layout.size != self.target.layout().size()
            || layout.format != ImageFormat::linear(FourCc::XRGB8888)
        {
            return Err(DisplayError::Unsupported);
        }
        layout
            .validate_linear(&[len], RowPadding::VisibleExtent)
            .map_err(|_| DisplayError::InvalidImage)?;
        let plane = layout.planes[0];
        if !plane.offset.is_multiple_of(4) || !plane.stride.is_multiple_of(4) {
            return Err(DisplayError::InvalidImage);
        }
        Ok(())
    }
    fn full(&self) -> Rect {
        Rect {
            origin: Point { x: 0, y: 0 },
            size: self.target.layout().size(),
        }
    }
    fn validate(
        &self,
        t: &DisplayTransaction,
        candidates: &[ImageCandidate],
    ) -> Result<(), DisplayError> {
        use DisplayError::{InvalidObject, InvalidState, Unsupported};
        if self.stopped {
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
        let mut candidate = candidates;
        let full = self.full();
        for change in &t.layers {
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
                    match candidate {
                        [c] if c.layer == PRIMARY => {
                            self.layout(&c.layout, usize::MAX as u64)?;
                            candidate = &[];
                        }
                        [] if self.views.iter().any(|v| v.id == state.image) => {}
                        _ => return Err(DisplayError::InvalidImage),
                    }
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
        if !candidate.is_empty() || connected != active || visible != active {
            return Err(InvalidState);
        }
        Ok(())
    }
    fn update(&mut self, t: &DisplayTransaction) -> Result<CommitId, DisplayError> {
        self.validate(t, &[])?;
        let old = self.state.layers[0].config;
        let serial = self.next()?;
        let Some(change) = t.layers.first() else {
            return Ok(CommitId::new(serial));
        };
        let full = self.full();
        let (config, damage) = match change {
            LayerChange::Disable(_) => (LayerConfig::Disabled, &Damage::Full),
            LayerChange::Surface {
                change: SurfaceChange::Set { state, damage },
                ..
            } => {
                let same = if let LayerConfig::Surface { state: prev, .. } = old {
                    let before = self.views.iter().find(|v| v.id == prev.image);
                    let after = self.views.iter().find(|v| v.id == state.image);
                    before.zip(after).is_some_and(|(a, b)| {
                        Arc::ptr_eq(&a.image, &b.image)
                            && a.offset == b.offset
                            && a.pitch == b.pitch
                    })
                } else {
                    false
                };
                (
                    LayerConfig::Surface {
                        state: *state,
                        usage: ImageUseId::new(serial),
                    },
                    if same { damage } else { &Damage::Full },
                )
            }
            LayerChange::Surface {
                change: SurfaceChange::Refresh(damage),
                ..
            } => (old, damage),
            _ => return Err(DisplayError::Unsupported),
        };
        if let LayerConfig::Surface { usage, .. } = old
            && old != config
        {
            self.retired
                .try_reserve(1)
                .map_err(|_| DisplayError::OutOfMemory)?;
            self.retired.push(usage);
        }
        let source = match config {
            LayerConfig::Surface { state, .. } => self.views.iter().find(|v| v.id == state.image),
            _ => None,
        };
        let size = full.size;
        let regions = match damage {
            Damage::Unchanged => &[][..],
            Damage::Full => core::slice::from_ref(&full),
            Damage::Regions(r) => r.as_slice(),
        };
        for &region in regions {
            self.target.blit(region, |i| {
                source.map_or(0, |v| {
                    v.image.read_pixel(
                        v.offset + i / size.width as usize * v.pitch + i % size.width as usize,
                    )
                })
            });
            if let Some(clean) = self.clean {
                let pitch = self.target.layout().stride();
                clean(
                    self.target.base + region.origin.y as usize * pitch,
                    region.size.height as usize * pitch,
                );
            }
        }
        self.state.layers[0].config = config;
        self.state.outputs[0].pipeline = source.map(|_| PIPE);
        self.state.pipelines[0].config = if source.is_some() {
            PipelineConfig::Active {
                mode: self.topology.pipelines[0].modes[0],
            }
        } else {
            PipelineConfig::Disabled
        };
        Ok(CommitId::new(serial))
    }
}

impl rdif_base::DriverGeneric for FixedOutput {
    fn name(&self) -> &str {
        "simple-display"
    }
}
impl DisplayController for FixedOutput {
    fn topology(&self) -> &DisplayTopology {
        &self.topology
    }
    fn state(&self) -> &DisplayState {
        &self.state
    }
    fn import_cpu_image(
        &mut self,
        image: Arc<dyn CpuImage>,
        layout: &ImageLayout,
    ) -> Result<DisplayImageId, DisplayError> {
        if self.stopped {
            return Err(DisplayError::DeviceLost);
        }
        self.layout(layout, image.byte_len() as u64)?;
        self.views
            .try_reserve(1)
            .map_err(|_| DisplayError::OutOfMemory)?;
        let id = DisplayImageId::new(self.next()?);
        let plane = layout.planes[0];
        self.views.push(View {
            id,
            image,
            offset: plane.offset as usize / 4,
            pitch: plane.stride as usize / 4,
        });
        Ok(id)
    }
    fn import_image(
        &mut self,
        request: ImageMapping,
    ) -> Result<Submission<DisplayImageId>, SubmitError<ImageMapping, DisplayError>> {
        Err(SubmitError::Rejected {
            request,
            error: DisplayError::Unsupported,
        })
    }
    fn release_image(&mut self, id: DisplayImageId) -> Result<Submission<()>, DisplayError> {
        if matches!(self.state.layers[0].config,LayerConfig::Surface{state,..} if state.image==id) {
            return Err(DisplayError::Busy);
        }
        let index = self
            .views
            .iter()
            .position(|v| v.id == id)
            .ok_or(DisplayError::InvalidImage)?;
        self.views.swap_remove(index);
        Ok(Submission::Complete(()))
    }
    fn check(&self, t: &DisplayTransaction, c: &[ImageCandidate]) -> Result<(), DisplayError> {
        self.validate(t, c)
    }
    fn submit(
        &mut self,
        request: DisplayTransaction,
    ) -> Result<Submission<CommitId>, SubmitError<DisplayTransaction, DisplayError>> {
        self.update(&request)
            .map(Submission::Complete)
            .map_err(|error| SubmitError::Rejected { request, error })
    }
    fn service(&mut self, sink: &mut dyn DisplayEventSink) -> Result<(), DisplayError> {
        for usage in self.retired.drain(..) {
            sink.publish(DisplayEvent::Retired(usage))
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::Scanout;

    struct Source(AtomicUsize);
    impl CpuImage for Source {
        fn byte_len(&self) -> usize {
            24
        }
        fn read_pixel(&self, i: usize) -> u32 {
            self.0.fetch_add(1, Ordering::Relaxed);
            (i + 1) as u32
        }
    }

    #[test]
    fn replacement_and_damage_preserve_padding_and_reject_partial_updates() {
        let mut pixels = [42u32; 6];
        let size = Size {
            width: 2,
            height: 2,
        };
        let scanout = Scanout::new(size, 12, FourCc::XRGB8888, 24).unwrap();
        // SAFETY: the controller is dropped before this aligned allocation,
        // and no other writer accesses it during any transaction.
        let target = unsafe { SimpleDisplay::new(pixels.as_mut_ptr() as usize, scanout) }.unwrap();
        let mut controller = FixedOutput::new(target, None);
        let layout = ImageLayout {
            size,
            format: ImageFormat::linear(FourCc::XRGB8888),
            planes: vec![rdif_image::PlaneLayout {
                memory_index: 0,
                offset: 4,
                stride: 12,
            }],
        };
        let source = Arc::new(Source(AtomicUsize::new(0)));
        let image = controller
            .import_cpu_image(source.clone(), &layout)
            .unwrap();
        let mode = controller.topology().pipelines[0].modes[0];
        let state = SurfaceState {
            image,
            pipeline: PIPE,
            geometry: SurfaceGeometry {
                source: Crop {
                    x: 0,
                    y: 0,
                    width: 2 << 16,
                    height: 2 << 16,
                },
                destination: controller.full(),
            },
            composition: Composition {
                z_order: 0,
                alpha: u16::MAX,
                blend: BlendMode::Opaque,
            },
        };
        let mut t = DisplayTransaction {
            outputs: vec![OutputChange::Bind {
                output: OUTPUT,
                pipeline: PIPE,
            }],
            pipelines: vec![PipelineChange::SetMode {
                pipeline: PIPE,
                mode,
            }],
            layers: vec![LayerChange::Surface {
                layer: PRIMARY,
                change: SurfaceChange::Set {
                    state,
                    damage: Damage::Unchanged,
                },
            }],
            policy: CommitPolicy::Ordered,
        };
        controller.update(&t).unwrap();
        assert_eq!(pixels, [2, 3, 42, 5, 6, 42]);
        assert_eq!(source.0.swap(0, Ordering::Relaxed), 4);
        assert!(matches!(
            controller.release_image(image),
            Err(DisplayError::Busy)
        ));
        let rect = Rect {
            origin: Point { x: 1, y: 1 },
            size: Size {
                width: 1,
                height: 1,
            },
        };
        let bad = Rect {
            origin: Point { x: 2, y: 1 },
            ..rect
        };
        t.layers[0] = LayerChange::Surface {
            layer: PRIMARY,
            change: SurfaceChange::Refresh(Damage::Regions(vec![rect, bad])),
        };
        assert_eq!(controller.update(&t), Err(DisplayError::InvalidState));
        assert_eq!(source.0.load(Ordering::Relaxed), 0);
        let next = controller
            .import_cpu_image(source.clone(), &layout)
            .unwrap();
        t.layers[0] = LayerChange::Surface {
            layer: PRIMARY,
            change: SurfaceChange::Set {
                state: SurfaceState {
                    image: next,
                    ..state
                },
                damage: Damage::Regions(vec![rect]),
            },
        };
        controller.update(&t).unwrap();
        assert_eq!(source.0.load(Ordering::Relaxed), 1);
        assert!(controller.pending());
        assert!(matches!(
            controller.release_image(image),
            Ok(Submission::Complete(()))
        ));
    }
}
