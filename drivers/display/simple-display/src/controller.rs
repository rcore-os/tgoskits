//! Fixed primary and optional independent cursor. Validate before writing.
mod cursor;
mod validation;

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::num::NonZeroU64;

use cursor::CURSOR;
use rdif_display::{OutputId, OutputKind, transaction::*};
use rdif_image::{FourCc, RowPadding};

use super::SimpleDisplay;

const OUTPUT: OutputId = OutputId::new(1);
const PIPE: PipelineId = PipelineId::new(1);
const PRIMARY: LayerId = LayerId::new(1);

pub(super) struct View {
    id: DisplayImageId,
    layer: LayerId,
    image: Arc<dyn CpuImage>,
    offset: usize,
    pitch: usize,
}

impl View {
    fn source(&self) -> Source<'_> {
        Source {
            image: self.image.as_ref(),
            offset: self.offset,
            pitch: self.pitch,
        }
    }

    pub(super) fn read(&self, x: usize, y: usize) -> u32 {
        self.image.read_pixel(self.offset + y * self.pitch + x)
    }
}

/// Selection made after the optional presenter consumes a transaction.
pub enum Presentation {
    /// The alternate primary handled the complete update.
    Presented,
    /// The original aperture is active. Update the requested damage.
    Cpu,
    /// Retire the alternate primary and rebuild the original aperture in full.
    Fallback,
}

/// An optional synchronous primary. It receives validated damage and owns
/// any alternate scanout storage until the controller stops using it.
pub trait Presenter: Send {
    /// On return, all source reads are finished. CPU fallback requires
    /// confirmation that the original aperture is active again.
    fn present(
        &mut self,
        source: Option<Source<'_>>,
        damage: &[Rect],
    ) -> Result<Presentation, DisplayError>;

    /// Fixed size of an independently positioned, premultiplied ARGB plane.
    /// A presenter advertising a cursor must keep it usable in CPU fallback.
    fn cursor_size(&self) -> Option<Size> {
        None
    }

    /// Copy the new shape, move the existing shape or stop its scanout.
    /// Positions are the top left of the image, including any offscreen
    /// portion. The caller retains no obligation to keep source data stable.
    fn cursor(&mut self, _update: CursorUpdate<'_>) -> Result<(), DisplayError> {
        Err(DisplayError::Unsupported)
    }
}

/// One cursor update, independent of the primary's damage.
pub enum CursorUpdate<'a> {
    /// Copy all pixels before returning. The caller has applied the hotspot.
    Set(Source<'a>, Point),
    /// Reposition the copied pixels without rereading the client buffer.
    Move(Point),
    /// Stop showing the current cursor image.
    Hide,
}

/// A validated XRGB8888 primary or ARGB8888 cursor. Pitch and offset are in pixels.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub image: &'a dyn CpuImage,
    pub offset: usize,
    pub pitch: usize,
}

/// Single-output controller over a permanently reserved platform aperture.
pub struct FixedOutput {
    target: SimpleDisplay,
    presenter: Option<Box<dyn Presenter>>,
    clean: Option<fn(usize, usize)>,
    topology: DisplayTopology,
    state: DisplayState,
    views: Vec<View>,
    retired: Vec<ImageUseId>,
    serial: u64,
    stopped: bool,
    lost: bool,
    failure: Option<Completion<CommitId, DisplayError>>,
    cpu_only: bool,
}

impl FixedOutput {
    /// The optional callback cleans the supplied virtual address range after writes.
    pub fn new(target: SimpleDisplay, clean: Option<fn(usize, usize)>) -> Self {
        Self::with_kind(target, clean, OutputKind::Unknown)
    }

    /// Bind a fixed scanout to the connector identified by the platform.
    pub fn with_kind(
        target: SimpleDisplay,
        clean: Option<fn(usize, usize)>,
        kind: OutputKind,
    ) -> Self {
        let size = target.layout().size();
        let mode = Mode::Virtual(VirtualMode {
            size,
            refresh_millihertz: None,
        });
        let topology = DisplayTopology {
            outputs: vec![OutputInfo {
                id: OUTPUT,
                connection: ConnectionState::Connected,
                kind,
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
            presenter: None,
            clean,
            topology,
            state,
            views: Vec::new(),
            retired: Vec::new(),
            serial: 0,
            stopped: false,
            lost: false,
            failure: None,
            cpu_only: false,
        }
    }
    /// Install a platform presenter before importing images or committing.
    ///
    /// # Panics
    /// Panics on a second installation or after the controller was used.
    pub fn with_presenter(mut self, presenter: Box<dyn Presenter>) -> Self {
        assert!(self.presenter.is_none() && self.serial == 0 && !self.stopped);
        if let Some(size) = presenter.cursor_size()
            && size.width > 0
            && size.height > 0
        {
            self.add_cursor(size);
        }
        self.presenter = Some(presenter);
        self
    }

    /// Whether a commit still has completion or retirement events to deliver.
    pub fn pending(&self) -> bool {
        self.failure.is_some() || !self.retired.is_empty()
    }
    /// Revoke access before dropping the retained source images.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.presenter = None;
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

    fn update(&mut self, t: &DisplayTransaction) -> Result<Submission<CommitId>, DisplayError> {
        self.validate(t, &[])?;
        // No allocation or sequence exhaustion after we touch either plane.
        self.retired
            .try_reserve(t.layers.len())
            .map_err(|_| DisplayError::OutOfMemory)?;
        let serial = self.next()?;
        let cursor = t.layers.iter().find_map(cursor::change);
        let shape = if matches!(cursor, Some(CursorChange::Set(_))) {
            self.next()?
        } else {
            serial
        };
        let primary = t.layers.iter().find(|change| change.layer() == PRIMARY);
        let result = (|| {
            if let Some(command) = cursor {
                self.update_cursor(command, shape)?;
            }
            if let Some(change) = primary {
                self.update_primary(change, serial)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            // A latch may have reached the display. Never return it as an
            // unaccepted transaction, even if the first plane failed.
            self.lost = true;
            let operation = OperationId {
                // One permanent aperture per owner, with no reset support.
                device: NonZeroU64::MIN,
                generation: NonZeroU64::MIN,
                sequence: NonZeroU64::new(serial).expect("serial starts at one"),
            };
            self.failure = Some(Completion {
                operation,
                result: Err(error),
            });
            return Ok(Submission::Pending(operation));
        }
        Ok(Submission::Complete(CommitId::new(serial)))
    }

    fn update_primary(&mut self, change: &LayerChange, serial: u64) -> Result<(), DisplayError> {
        let old = self.state.layers[0].config;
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
        let retiring = if let LayerConfig::Surface { usage, .. } = old
            && old != config
        {
            Some(usage)
        } else {
            None
        };
        let source = match config {
            LayerConfig::Surface { state, .. } => self.views.iter().find(|v| v.id == state.image),
            _ => None,
        };
        let mut regions = match damage {
            Damage::Unchanged => &[][..],
            Damage::Full => core::slice::from_ref(&full),
            Damage::Regions(r) => r.as_slice(),
        };
        if !regions.is_empty()
            && !self.cpu_only
            && let Some(presenter) = self.presenter.as_mut()
        {
            let view = source.map(View::source);
            match presenter.present(view, regions)? {
                Presentation::Presented => regions = &[],
                Presentation::Cpu => {}
                // The alternate primary was retired. The previous CPU image
                // may be older than damage, so rebuild the whole aperture.
                Presentation::Fallback => {
                    self.cpu_only = true;
                    regions = core::slice::from_ref(&full);
                }
            }
        }
        for &region in regions {
            self.target.blit(rdif_blit::Surface {
                image: source,
                rect: region,
            });
            if let Some(clean) = self.clean {
                let pitch = self.target.layout().stride();
                clean(
                    self.target.base + region.origin.y as usize * pitch,
                    region.size.height as usize * pitch,
                );
            }
        }
        if let Some(usage) = retiring {
            self.retired.push(usage);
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
        Ok(())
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
        if self.stopped || self.lost {
            return Err(DisplayError::DeviceLost);
        }
        let layer = self.layout(layout, image.byte_len() as u64)?;
        self.views
            .try_reserve(1)
            .map_err(|_| DisplayError::OutOfMemory)?;
        let id = DisplayImageId::new(self.next()?);
        let plane = layout.planes[0];
        self.views.push(View {
            id,
            layer,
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
        if self.state.layers.iter().any(|l| match l.config {
            LayerConfig::Surface { state, .. } => state.image == id,
            LayerConfig::Cursor { state, .. } => state.image == id,
            LayerConfig::Disabled => false,
        }) {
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
            .map_err(|error| SubmitError::Rejected { request, error })
    }
    fn service(&mut self, sink: &mut dyn DisplayEventSink) -> Result<(), DisplayError> {
        if let Some(completion) = self.failure.take() {
            sink.publish(DisplayEvent::CommitCompleted(completion));
        }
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

    struct Pointer(Arc<AtomicUsize>);

    impl Presenter for Pointer {
        fn present(
            &mut self,
            _: Option<super::Source<'_>>,
            _: &[Rect],
        ) -> Result<Presentation, DisplayError> {
            // The alternate primary may retire before the first pointer
            // update. Its independent cursor must remain installed.
            Ok(Presentation::Fallback)
        }

        fn cursor_size(&self) -> Option<Size> {
            Some(Size {
                width: 2,
                height: 2,
            })
        }

        fn cursor(&mut self, update: CursorUpdate<'_>) -> Result<(), DisplayError> {
            let step = self.0.fetch_add(1, Ordering::Relaxed);
            match (step, update) {
                (0, CursorUpdate::Set(view, Point { x: 0, y: 1 })) => {
                    assert_eq!(view.image.read_pixel(view.offset + view.pitch), 5);
                }
                (1, CursorUpdate::Move(Point { x: -1, y: 0 })) | (2, CursorUpdate::Hide) => {}
                _ => panic!("unexpected cursor transition"),
            }
            Ok(())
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
        let pointer = Arc::new(AtomicUsize::new(0));
        let mut controller =
            FixedOutput::new(target, None).with_presenter(Box::new(Pointer(pointer.clone())));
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
        let cursor = controller
            .topology()
            .layers
            .iter()
            .find(|l| matches!(l.capabilities, LayerCapabilities::Cursor(_)))
            .unwrap()
            .id;
        let mut cursor_layout = layout.clone();
        cursor_layout.format = ImageFormat::linear(FourCc::ARGB8888);
        let shape = controller
            .import_cpu_image(source.clone(), &cursor_layout)
            .unwrap();
        let set = |image| LayerChange::Cursor {
            layer: cursor,
            change: CursorChange::Set(CursorState {
                pipeline: PIPE,
                image,
                position: Point { x: 0, y: 1 },
                hotspot: Point { x: 0, y: 0 },
            }),
        };
        t.outputs.clear();
        t.pipelines.clear();
        // A modeset can supply both unpublished images in either order.
        // Validation must not consume a slot or publish a partial update.
        t.layers.push(set(shape));
        let mut candidates = [
            ImageCandidate {
                layer: cursor,
                resource: 8,
                layout: cursor_layout,
            },
            ImageCandidate {
                layer: PRIMARY,
                resource: 9,
                layout: layout.clone(),
            },
        ];
        controller.check(&t, &candidates).unwrap();
        candidates[0].layer = PRIMARY;
        assert!(controller.check(&t, &candidates).is_err());
        t.layers[0] = LayerChange::Surface {
            layer: PRIMARY,
            change: SurfaceChange::Refresh(Damage::Regions(vec![bad])),
        };
        t.layers.reverse();
        assert_eq!(controller.update(&t), Err(DisplayError::InvalidState));
        t.layers = vec![set(next)];
        assert_eq!(controller.update(&t), Err(DisplayError::InvalidImage));
        assert_eq!(pointer.load(Ordering::Relaxed), 0);
        t.layers[0] = set(shape);
        controller.update(&t).unwrap();
        assert!(matches!(
            controller.release_image(shape),
            Err(DisplayError::Busy)
        ));
        let reads = source.0.load(Ordering::Relaxed);
        t.layers[0] = LayerChange::Cursor {
            layer: cursor,
            change: CursorChange::Move(Point { x: -1, y: 0 }),
        };
        controller.update(&t).unwrap();
        t.layers[0] = LayerChange::Cursor {
            layer: cursor,
            change: CursorChange::Hide,
        };
        controller.update(&t).unwrap();
        assert_eq!(pointer.load(Ordering::Relaxed), 3);
        assert_eq!(source.0.load(Ordering::Relaxed), reads);
        assert!(matches!(
            controller.release_image(shape),
            Ok(Submission::Complete(()))
        ));
    }

    #[test]
    fn failed_latch_is_accepted_once_and_prevents_replay() {
        struct Latch;
        impl Presenter for Latch {
            fn present(
                &mut self,
                _: Option<super::Source<'_>>,
                _: &[Rect],
            ) -> Result<Presentation, DisplayError> {
                Err(DisplayError::DeviceLost)
            }
        }
        #[derive(Default)]
        struct Sink(Vec<DisplayEvent>);
        impl DisplayEventSink for Sink {
            fn publish(&mut self, event: DisplayEvent) {
                self.0.push(event);
            }
        }

        let mut pixel = 0_u32;
        let size = Size {
            width: 1,
            height: 1,
        };
        let layout = Scanout::new(size, 4, FourCc::XRGB8888, 4).unwrap();
        // SAFETY: The aligned stack pixel outlives the exclusive controller.
        let target =
            unsafe { SimpleDisplay::new(core::ptr::addr_of_mut!(pixel) as usize, layout) }.unwrap();
        let mut controller = FixedOutput::new(target, None).with_presenter(Box::new(Latch));
        let t = DisplayTransaction {
            outputs: vec![],
            pipelines: vec![],
            layers: vec![LayerChange::Disable(PRIMARY)],
            policy: CommitPolicy::Ordered,
        };
        let Ok(Submission::Pending(operation)) = controller.submit(t.clone()) else {
            panic!("an attempted latch must retain its completion");
        };
        assert!(controller.pending());
        assert_eq!(controller.check(&t, &[]), Err(DisplayError::DeviceLost));
        let mut sink = Sink::default();
        controller.service(&mut sink).unwrap();
        controller.service(&mut sink).unwrap();
        assert!(!controller.pending());
        assert_eq!(
            sink.0,
            [DisplayEvent::CommitCompleted(Completion {
                operation,
                result: Err(DisplayError::DeviceLost),
            })]
        );
    }
}
