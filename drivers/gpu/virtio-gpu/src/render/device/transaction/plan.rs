//! Pure validation and lowering of display intent into queue work.

use alloc::collections::{BTreeMap, VecDeque};

use dma_api::DmaAccessPool;
use rdif_display::transaction::{
    BlendMode, CommitPolicy, CursorChange, Damage, DisplayError, DisplayTransaction,
    ImageCandidate, ImageUseId, LayerChange, LayerConfig, Mode, OutputChange, PipelineChange,
    PipelineConfig, Size, SurfaceChange,
};
use rdif_image::FourCc;

use super::{
    CURSOR, ConnectionState, Engine, Image, ImageSource, PRIMARY, Plan, ROUTE, Resource,
    ResourceKind, Step, cursor, image::UploadLease,
};
use crate::{DisplayControl, Rect};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Planning<'a> {
    Check(&'a [ImageCandidate]),
    Admit,
}

impl Engine {
    pub(super) fn plan(
        &self,
        txn: &DisplayTransaction,
        planning: Planning<'_>,
        resources: &BTreeMap<u64, Resource>,
    ) -> Result<Plan, DisplayError> {
        if txn.policy != CommitPolicy::Ordered {
            return Err(DisplayError::Unsupported);
        }
        txn.validate_intent()
            .map_err(|_| DisplayError::InvalidState)?;
        let index = self.transaction_index(txn)?;
        let mut primary = None;
        let mut cursor_image = None;
        if let Planning::Check(candidates) = planning {
            for candidate in candidates {
                let slot = match txn
                    .layers
                    .iter()
                    .find(|change| change.layer() == candidate.layer)
                {
                    Some(LayerChange::Surface {
                        change: SurfaceChange::Set { .. },
                        ..
                    }) => &mut primary,
                    Some(LayerChange::Cursor {
                        change: CursorChange::Set(_),
                        ..
                    }) => &mut cursor_image,
                    _ => return Err(DisplayError::InvalidImage),
                };
                if slot.is_some() {
                    return Err(DisplayError::InvalidImage);
                }
                let resource = resources
                    .get(&candidate.resource)
                    .ok_or(DisplayError::InvalidImage)?;
                *slot = Some(super::image::resource_image(
                    candidate.resource,
                    resource,
                    &candidate.layout,
                )?);
            }
        }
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
            if matches!(planning, Planning::Check(_)) {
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
        // An unpublished candidate is a different image by construction, so the
        // check exercises the bind path a real commit of it would take.
        let new_use = match (primary.is_some(), target.image()) {
            (true, Some(_)) => true,
            (false, Some(image)) => Some(image) != before.image(),
            (_, None) => false,
        };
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
                let image = match &primary {
                    Some(image) => image,
                    None => self
                        .images
                        .get(&state.image)
                        .ok_or(DisplayError::InvalidImage)?,
                };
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
            |id| cursor_image.or_else(|| self.images.get(&id).copied()),
            self.cursors.get(index),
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
    pub(super) fn reserve_uploads(
        &self,
        resources: &BTreeMap<u64, Resource>,
        pool: &mut DmaAccessPool,
    ) -> Result<[Option<UploadLease>; 2], DisplayError> {
        let mut leases = [None, None];
        for step in &self.commands {
            let result = match *step {
                Step::AttachImport { image, resource_id } => {
                    match (resources.get(&image.resource), image.source) {
                        (
                            Some(Resource {
                                kind: ResourceKind::Display2d(mapping),
                                ..
                            }),
                            ImageSource::Imported2d { byte_len },
                        ) => UploadLease::begin_transient(
                            resource_id,
                            pool,
                            image.resource,
                            mapping,
                            byte_len,
                        ),
                        (
                            Some(Resource {
                                backing: Some(backing),
                                ..
                            }),
                            ImageSource::Legacy2d { byte_len },
                        ) => UploadLease::begin_transient(
                            resource_id,
                            pool,
                            image.resource,
                            &backing.mapping,
                            byte_len,
                        ),
                        _ => Err(DisplayError::InvalidImage),
                    }
                }
                Step::Upload {
                    resource, byte_len, ..
                } => match resources.get(&resource).and_then(|r| r.backing.as_ref()) {
                    Some(backing) => {
                        UploadLease::begin_registered(pool, resource, &backing.mapping, byte_len)
                    }
                    None => Err(DisplayError::InvalidImage),
                },
                _ => continue,
            };
            match result {
                Ok(lease) => {
                    let slot = leases
                        .iter_mut()
                        .find(|slot| slot.is_none())
                        .expect("one primary and one cursor upload at most");
                    *slot = Some(lease);
                }
                Err(error) => {
                    for lease in leases.into_iter().flatten() {
                        // SAFETY: Admission has not yet submitted any work.
                        unsafe { lease.retire(pool) }.expect("reserved upload lease");
                    }
                    return Err(error);
                }
            }
        }
        Ok(leases)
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

#[cfg(test)]
mod candidate_tests {
    use core::num::NonZeroU64;

    use rdif_display::{
        OutputId,
        transaction::{
            BlendMode, CommitPolicy, Composition, Crop, DisplayImageId, DisplayTransaction,
            ImageFormat, ImageLayout, LayerChange, LayerId, Mode, OutputChange, PipelineChange,
            PipelineId, Point, Rect, Size, SurfaceChange, SurfaceGeometry, SurfaceState,
            VirtualMode,
        },
    };
    use rdif_image::{FourCc, PlaneLayout};

    use super::{super::OutputSnapshot, *};
    use crate::render::{BufferDescriptor, PixelFormat};

    const WIDTH: u32 = 64;
    const HEIGHT: u32 = 64;
    /// One more scanout-capable framebuffer than the driver's bounded image
    /// view table holds, so exhausting that table would be visible here.
    const MANY_FRAMEBUFFERS: usize = 72;

    fn engine() -> Engine {
        Engine::new(
            NonZeroU64::new(1).unwrap(),
            &[OutputSnapshot {
                connected: true,
                size: Some((WIDTH, HEIGHT)),
            }],
            Some(100),
        )
    }

    fn resource(id: u32) -> Resource {
        Resource {
            id,
            backing: None,
            kind: ResourceKind::TwoD(BufferDescriptor::Image2d {
                width: WIDTH,
                height: HEIGHT,
                stride: WIDTH * 4,
                format: PixelFormat::Xrgb8888,
            }),
            attached: true,
        }
    }

    #[test]
    fn two_uploads_need_two_display_slots_without_partial_admission() {
        use core::num::NonZeroUsize;

        use dma_api::DmaDirection;

        use super::super::{
            super::{GuestAccess, GuestBacking},
            DISPLAY_LEASE_LIMIT,
        };

        let mut pool =
            DmaAccessPool::new(crate::test_dma::test_dma().unwrap(), DISPLAY_LEASE_LIMIT).unwrap();
        let allocate = |pool: &DmaAccessPool| {
            pool.allocate_mapping(NonZeroUsize::MIN, 1, DmaDirection::ToDevice)
                .unwrap()
        };
        let mut filler = alloc::vec::Vec::new();
        for _ in 1..DISPLAY_LEASE_LIMIT.get() {
            filler.push(
                pool.begin_access(&allocate(&pool), DmaDirection::ToDevice)
                    .unwrap(),
            );
        }
        let (primary, cursor) = (allocate(&pool), allocate(&pool));
        let resources = BTreeMap::from([
            (
                1,
                Resource {
                    kind: ResourceKind::Display2d(primary.clone()),
                    ..resource(1)
                },
            ),
            (
                2,
                Resource {
                    backing: Some(GuestBacking {
                        mapping: cursor.clone(),
                        access: GuestAccess::Commands(None),
                    }),
                    ..resource(2)
                },
            ),
        ]);
        let step = |resource, resource_id, source| Step::AttachImport {
            image: Image {
                resource,
                size: Size {
                    width: 1,
                    height: 1,
                },
                format: ImageFormat::linear(FourCc::ARGB8888),
                source,
            },
            resource_id,
        };
        let plan = Plan {
            index: 0,
            lanes: PRIMARY | CURSOR,
            target: engine().scanout(0),
            commands: VecDeque::from([
                step(1, 1, ImageSource::Imported2d { byte_len: 1 }),
                step(2, 100, ImageSource::Legacy2d { byte_len: 1 }),
            ]),
            uploads: [Some(1), Some(2)],
            new_use: false,
            new_cursor_use: false,
        };
        assert!(matches!(
            plan.reserve_uploads(&resources, &mut pool),
            Err(DisplayError::Busy)
        ));
        assert!(primary.with_cpu_bytes(|_| ()).is_ok());
        assert!(cursor.with_cpu_bytes(|_| ()).is_ok());

        // SAFETY: These reservations never published any addresses or commands.
        unsafe { pool.retire_after_stop(&filler.pop().unwrap()) }.unwrap();
        let uploads = plan.reserve_uploads(&resources, &mut pool).unwrap();
        assert_eq!(pool.records().len(), DISPLAY_LEASE_LIMIT.get());
        let [Some(first), Some(second)] = uploads else {
            panic!("missing upload lease")
        };
        assert_eq!(first.attachment.as_ref().unwrap().0, 1);
        assert_eq!(second.attachment.as_ref().unwrap().0, 100);
        // SAFETY: Neither attachment was submitted.
        unsafe { first.retire(&mut pool) }.unwrap();
        assert!(primary.with_cpu_bytes(|_| ()).is_ok());
        assert!(cursor.with_cpu_bytes(|_| ()).is_err());
        // SAFETY: The cursor attachment was never submitted.
        unsafe { second.retire(&mut pool) }.unwrap();
        assert!(cursor.with_cpu_bytes(|_| ()).is_ok());
        for lease in filler {
            // SAFETY: No filler was ever published.
            unsafe { pool.retire_after_stop(&lease) }.unwrap();
        }
    }

    fn layout() -> ImageLayout {
        ImageLayout {
            size: Size {
                width: WIDTH,
                height: HEIGHT,
            },
            format: ImageFormat::linear(FourCc::XRGB8888),
            planes: alloc::vec![PlaneLayout {
                memory_index: 0,
                offset: 0,
                stride: WIDTH * 4,
            }],
        }
    }

    fn transaction(image: DisplayImageId) -> DisplayTransaction {
        DisplayTransaction {
            outputs: alloc::vec![OutputChange::Bind {
                output: OutputId::new(0),
                pipeline: PipelineId::new(0),
            }],
            pipelines: alloc::vec![PipelineChange::SetMode {
                pipeline: PipelineId::new(0),
                mode: Mode::Virtual(VirtualMode {
                    size: Size {
                        width: WIDTH,
                        height: HEIGHT,
                    },
                    refresh_millihertz: None,
                }),
            }],
            layers: alloc::vec![LayerChange::Surface {
                layer: LayerId::new(0),
                change: SurfaceChange::Set {
                    state: SurfaceState {
                        pipeline: PipelineId::new(0),
                        image,
                        geometry: SurfaceGeometry {
                            source: Crop {
                                x: 0,
                                y: 0,
                                width: WIDTH << 16,
                                height: HEIGHT << 16,
                            },
                            destination: Rect {
                                origin: Point { x: 0, y: 0 },
                                size: Size {
                                    width: WIDTH,
                                    height: HEIGHT,
                                },
                            },
                        },
                        composition: Composition {
                            z_order: 0,
                            alpha: u16::MAX,
                            blend: BlendMode::Opaque,
                        },
                    },
                    damage: Damage::Full,
                },
            }],
            policy: CommitPolicy::Ordered,
        }
    }

    /// Candidate validation runs the commit planner on an unpublished resource.
    /// It must neither register a view nor consume the driver's bounded image
    /// table, so more scanout-capable framebuffers than that table holds can
    /// still be validated. Registering a view is the commit path's job.
    #[test]
    fn candidate_validation_consumes_no_image_view_budget() {
        let engine = engine();
        let mut resources = BTreeMap::new();
        let count = MANY_FRAMEBUFFERS;
        for index in 0..count {
            let key = index as u64 + 1;
            resources.insert(key, resource(index as u32 + 1));
        }
        for index in 0..count {
            let key = index as u64 + 1;
            let candidate = ImageCandidate {
                layer: LayerId::new(0),
                resource: key,
                layout: layout(),
            };
            engine
                .plan(
                    &transaction(DisplayImageId::new(0)),
                    Planning::Check(&[candidate]),
                    &resources,
                )
                .expect("the planner accepts an unpublished scanout resource");
        }
        assert!(
            engine.images.is_empty(),
            "candidate validation registers no view"
        );
        assert!(
            engine.image_jobs.is_empty(),
            "candidate validation queues no image work"
        );
        // Without a candidate the same state still requires a registered view.
        assert_eq!(
            engine
                .plan(
                    &transaction(DisplayImageId::new(0)),
                    Planning::Check(&[]),
                    &resources
                )
                .err(),
            Some(DisplayError::InvalidImage)
        );
    }

    #[test]
    fn primary_and_cursor_candidates_are_bound_to_their_own_layers() {
        let engine = engine();
        let mut cursor = resource(2);
        let ResourceKind::TwoD(BufferDescriptor::Image2d { format, .. }) = &mut cursor.kind else {
            unreachable!()
        };
        *format = PixelFormat::Argb8888;
        let resources = BTreeMap::from([(1, resource(1)), (2, cursor)]);
        let mut txn = transaction(DisplayImageId::new(0));
        let origin = Point { x: 0, y: 0 };
        txn.layers.push(LayerChange::Cursor {
            layer: LayerId::new(1),
            change: CursorChange::Set(rdif_display::transaction::CursorState {
                pipeline: PipelineId::new(0),
                image: DisplayImageId::new(0),
                position: origin,
                hotspot: origin,
            }),
        });
        let mut candidates = [
            ImageCandidate {
                layer: LayerId::new(1),
                resource: 2,
                layout: ImageLayout {
                    format: ImageFormat::linear(FourCc::ARGB8888),
                    ..layout()
                },
            },
            ImageCandidate {
                layer: LayerId::new(0),
                resource: 1,
                layout: layout(),
            },
        ];
        let plan = engine
            .plan(&txn, Planning::Check(&candidates), &resources)
            .unwrap();
        assert_eq!(plan.uploads, [Some(1), Some(2)]);
        // The cursor must never reference client resource 2. Its private
        // copy must be detached before the cursor queue can observe it.
        let mut steps = plan.commands.iter().rev();
        assert!(
            matches!(steps.next(), Some(Step::Cursor(crate::CursorCommand::Update { resource, .. })) if resource.get() == 100)
        );
        assert!(matches!(steps.next(), Some(Step::DetachImport(100))));
        assert!(matches!(
            steps.next(),
            Some(Step::Control(DisplayControl::Transfer2d {
                resource_id: 100,
                ..
            }))
        ));
        assert!(
            matches!(steps.next(), Some(Step::AttachImport { resource_id: 100, image }) if image.resource == 2)
        );
        assert!(matches!(steps.next(), Some(Step::CreateCursor(100))));
        candidates[0].layer = LayerId::new(0);
        assert_eq!(
            engine
                .plan(&txn, Planning::Check(&candidates), &resources)
                .err(),
            Some(DisplayError::InvalidImage)
        );
    }

    /// Unknown resources must be rejected before commit.
    #[test]
    fn candidate_for_an_unknown_resource_is_rejected() {
        let engine = engine();
        let resources = BTreeMap::new();
        let candidate = ImageCandidate {
            layer: LayerId::new(0),
            resource: 1,
            layout: layout(),
        };
        assert_eq!(
            engine
                .plan(
                    &transaction(DisplayImageId::new(0)),
                    Planning::Check(&[candidate]),
                    &resources
                )
                .err(),
            Some(DisplayError::InvalidImage)
        );
    }
}
