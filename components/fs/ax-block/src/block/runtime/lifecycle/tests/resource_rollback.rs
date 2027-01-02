use super::*;

pub(super) struct DropTrackedQueue {
    info: QueueInfo,
    drop_event: &'static str,
    log: Arc<std::sync::Mutex<Vec<&'static str>>>,
    shutdown_error: Option<BlkError>,
}

impl DropTrackedQueue {
    pub(super) fn startable(
        id: usize,
        drop_event: &'static str,
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) -> Self {
        Self {
            info: QueueInfo {
                id,
                ..test_queue_info()
            },
            drop_event,
            log,
            shutdown_error: None,
        }
    }

    pub(super) fn shutdown_failure(
        id: usize,
        drop_event: &'static str,
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        error: BlkError,
    ) -> Self {
        Self {
            info: QueueInfo {
                id,
                ..test_queue_info()
            },
            drop_event,
            log,
            shutdown_error: Some(error),
        }
    }

    fn invalid_limits(
        id: usize,
        drop_event: &'static str,
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) -> Self {
        let mut info = QueueInfo {
            id,
            ..test_queue_info()
        };
        info.limits.max_inflight = 0;
        info.limits.max_submit_batch = 0;
        Self {
            info,
            drop_event,
            log,
            shutdown_error: None,
        }
    }
}

impl Drop for DropTrackedQueue {
    fn drop(&mut self) {
        self.log.lock().unwrap().push(self.drop_event);
    }
}

impl HardwareQueue for DropTrackedQueue {
    fn id(&self) -> usize {
        self.info.id
    }

    fn info(&self) -> QueueInfo {
        self.info
    }

    fn dma(&self) -> &DeviceDma {
        test_dma()
    }

    fn submit_batch_owned(
        &mut self,
        _requests: &mut OwnedRequestBatch,
        _sink: &mut dyn SubmissionSink,
    ) -> BatchSubmitResult {
        BatchSubmitResult::new(0, BatchSubmitDisposition::QueueFull)
    }

    fn commit_submissions(&mut self) -> Result<(), BlkError> {
        Ok(())
    }

    fn drain_completions(&mut self, _sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        Ok(())
    }

    fn shutdown(&mut self, _sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        self.shutdown_error.take().map_or(Ok(()), Err)
    }
}

struct DropTrackedHandler {
    log: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl Drop for DropTrackedHandler {
    fn drop(&mut self) {
        self.log.lock().unwrap().push("unregistered_endpoint_drop");
    }
}

impl HardIrqHandler for DropTrackedHandler {
    fn ack(&mut self) -> IrqAck {
        IrqAck::spurious(1)
    }
}

struct RejectedResourceUpdateController {
    bootstrap_queue: Option<LifecycleQueue>,
    emitted_queue: Option<DropTrackedQueue>,
    emitted_handler: Option<DropTrackedHandler>,
    changed_info: DeviceInfo,
    log: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

struct RejectedQueueBatchController {
    bootstrap_queue: Option<LifecycleQueue>,
    emitted_queues: Option<Vec<Box<dyn HardwareQueue>>>,
    log: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl DriverGeneric for RejectedResourceUpdateController {
    fn name(&self) -> &str {
        "rejected-resource-update-controller"
    }
}

impl BlockController for RejectedResourceUpdateController {
    fn device_info(&self) -> DeviceInfo {
        test_queue_info().device
    }

    fn max_io_queues(&self) -> usize {
        2
    }

    fn advance(&mut self, event: ControllerEvent) -> Result<ControllerUpdate, BlkError> {
        match event {
            ControllerEvent::Start { .. } => Ok(ControllerUpdate::with_resources(
                ControllerState::Ready,
                vec![Box::new(self.bootstrap_queue.take().ok_or(BlkError::Io)?)],
                Vec::new(),
            )),
            ControllerEvent::OnlineSmp { .. } => Ok(ControllerUpdate::with_resources(
                ControllerState::Ready,
                vec![Box::new(self.emitted_queue.take().ok_or(BlkError::Io)?)],
                vec![IrqEndpoint::new(
                    1,
                    IrqQueueMask::from_queue(1),
                    Box::new(self.emitted_handler.take().ok_or(BlkError::Io)?),
                )],
            )
            .with_device_info(self.changed_info)),
            ControllerEvent::QuiesceIrqs => {
                self.log.lock().unwrap().push("controller_quiesce");
                Ok(ControllerUpdate::state(ControllerState::Ready))
            }
            ControllerEvent::Shutdown | ControllerEvent::Watchdog { .. } => {
                self.log.lock().unwrap().push("controller_shutdown");
                Ok(ControllerUpdate::state(ControllerState::Shutdown))
            }
            _ => Ok(ControllerUpdate::state(ControllerState::Ready)),
        }
    }
}

impl DriverGeneric for RejectedQueueBatchController {
    fn name(&self) -> &str {
        "rejected-queue-batch-controller"
    }
}

impl BlockController for RejectedQueueBatchController {
    fn device_info(&self) -> DeviceInfo {
        test_queue_info().device
    }

    fn max_io_queues(&self) -> usize {
        3
    }

    fn advance(&mut self, event: ControllerEvent) -> Result<ControllerUpdate, BlkError> {
        match event {
            ControllerEvent::Start { .. } => Ok(ControllerUpdate::with_resources(
                ControllerState::Ready,
                vec![Box::new(self.bootstrap_queue.take().ok_or(BlkError::Io)?)],
                Vec::new(),
            )),
            ControllerEvent::OnlineSmp { .. } => Ok(ControllerUpdate::with_resources(
                ControllerState::Ready,
                self.emitted_queues.take().ok_or(BlkError::Io)?,
                Vec::new(),
            )),
            ControllerEvent::QuiesceIrqs => {
                self.log.lock().unwrap().push("controller_quiesce");
                Ok(ControllerUpdate::state(ControllerState::Ready))
            }
            ControllerEvent::Shutdown | ControllerEvent::Watchdog { .. } => {
                self.log.lock().unwrap().push("controller_shutdown");
                Ok(ControllerUpdate::state(ControllerState::Shutdown))
            }
            _ => Ok(ControllerUpdate::state(ControllerState::Ready)),
        }
    }
}

#[test]
fn rejected_device_info_update_keeps_emitted_queue_until_controller_shutdown() {
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    *TEST_IRQ_REGISTRAR.log.lock().unwrap() = Some(Arc::clone(&log));
    *TEST_IRQ_REGISTRAR.action.lock().unwrap() = None;
    TEST_IRQ_REGISTRAR
        .fail_registration
        .store(false, Ordering::Release);
    TEST_IRQ_REGISTRAR
        .fail_enable_at
        .store(usize::MAX, Ordering::Release);
    TEST_IRQ_FAIL_SYNCHRONIZE.store(false, Ordering::Release);
    set_irq_registrar(&TEST_IRQ_REGISTRAR);
    let initial_info = test_queue_info().device;
    let changed_info = DeviceInfo {
        num_blocks: initial_info.num_blocks + 1,
        ..initial_info
    };
    let controller = RejectedResourceUpdateController {
        bootstrap_queue: Some(LifecycleQueue {
            log: Arc::clone(&log),
        }),
        emitted_queue: Some(DropTrackedQueue::startable(
            1,
            "emitted_queue_drop",
            Arc::clone(&log),
        )),
        emitted_handler: Some(DropTrackedHandler {
            log: Arc::clone(&log),
        }),
        changed_info,
        log: Arc::clone(&log),
    };
    let irq = IrqId::new(IrqDomainId(1), HwIrq(12));
    let handle = DeviceRef::start(RdifBlockDevice::new_with_irqs(
        "rejected-resource-update",
        [BlockIrqSource { source_id: 1, irq }],
        Box::new(controller),
    ))
    .unwrap();

    assert_eq!(handle.online_smp(), Err(BlkError::InvalidRequest));
    assert_eq!(handle.device_info().num_blocks, initial_info.num_blocks);

    let log = log.lock().unwrap();
    let controller = log_position(&log, "controller_shutdown");
    let queue = log_position(&log, "emitted_queue_drop");
    assert!(log.contains(&"unregistered_endpoint_drop"));
    assert!(controller < queue);
}

fn assert_rejected_queue_batch_is_retained(
    log: Arc<std::sync::Mutex<Vec<&'static str>>>,
    emitted_queues: Vec<Box<dyn HardwareQueue>>,
    expected_drop_events: &[&str],
) {
    crate::os::task::install_test_runtime_ops();
    let controller = RejectedQueueBatchController {
        bootstrap_queue: Some(LifecycleQueue {
            log: Arc::clone(&log),
        }),
        emitted_queues: Some(emitted_queues),
        log: Arc::clone(&log),
    };
    let handle = DeviceRef::start(RdifBlockDevice::new_with_irqs(
        "rejected-queue-batch",
        [],
        Box::new(controller),
    ))
    .unwrap();

    assert_eq!(handle.online_smp(), Err(BlkError::InvalidRequest));

    let log = log.lock().unwrap();
    let controller_shutdown = log_position(&log, "controller_shutdown");
    for event in expected_drop_events {
        assert!(
            controller_shutdown < log_position(&log, event),
            "queue event {event} occurred before controller shutdown: {log:?}"
        );
    }
}

#[test]
fn duplicate_queue_update_keeps_current_and_trailing_queues_until_controller_shutdown() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    assert_rejected_queue_batch_is_retained(
        Arc::clone(&log),
        vec![
            Box::new(DropTrackedQueue::startable(
                0,
                "duplicate_queue_drop",
                Arc::clone(&log),
            )),
            Box::new(DropTrackedQueue::startable(
                1,
                "trailing_queue_drop",
                Arc::clone(&log),
            )),
        ],
        &["duplicate_queue_drop", "trailing_queue_drop"],
    );
}

#[test]
fn failed_hctx_start_keeps_current_and_trailing_queues_until_controller_shutdown() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    assert_rejected_queue_batch_is_retained(
        Arc::clone(&log),
        vec![
            Box::new(DropTrackedQueue::invalid_limits(
                1,
                "invalid_queue_drop",
                Arc::clone(&log),
            )),
            Box::new(DropTrackedQueue::startable(
                2,
                "trailing_queue_drop",
                Arc::clone(&log),
            )),
        ],
        &["invalid_queue_drop", "trailing_queue_drop"],
    );
}

#[test]
fn multi_segment_submission_error_returns_all_parts_without_accounting_sg_io() {
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    *TEST_IRQ_REGISTRAR.log.lock().unwrap() = Some(log);
    *TEST_IRQ_REGISTRAR.action.lock().unwrap() = None;
    TEST_IRQ_REGISTRAR
        .fail_registration
        .store(false, Ordering::Release);
    set_irq_registrar(&TEST_IRQ_REGISTRAR);

    let irq = IrqId::new(IrqDomainId(1), HwIrq(18));
    let info = sg_rollback_queue_info();
    let controller = SgRollbackController {
        info,
        queue: Some(SgRollbackQueue { info }),
    };
    let handle = DeviceRef::start(RdifBlockDevice::new_with_irqs(
        "sg-rollback",
        [BlockIrqSource { source_id: 0, irq }],
        Box::new(controller),
    ))
    .unwrap();

    let payload = (0..64 * 1024)
        .map(|index| (index / 16384 + 0x21) as u8)
        .collect::<Vec<_>>();
    #[cfg(any(feature = "cache", axtest))]
    let prepared =
        match crate::block::runtime::dma::prepare_write(test_dma(), info.limits, &payload) {
            Ok(prepared) => prepared,
            Err(error) => panic!("expected multi-segment write payload: {error:?}"),
        };
    #[cfg(not(any(feature = "cache", axtest)))]
    let prepared =
        match crate::block::runtime::dma::prepare_read(test_dma(), info.limits, payload.len()) {
            Ok(prepared) => prepared,
            Err(error) => panic!("expected multi-segment read payload: {error:?}"),
        };
    assert_eq!(prepared.part_count(), 4);
    assert_eq!(prepared.segments().len(), 4);

    // Direction mismatch forces rejection before hardware enqueue.
    #[cfg(any(feature = "cache", axtest))]
    let bad_op = RequestOp::Read;
    #[cfg(not(any(feature = "cache", axtest)))]
    let bad_op = RequestOp::Write;
    let mut batch = OwnedRequestBatch::with_capacity(1);
    batch.push_back(OwnedRequest {
        op: bad_op,
        lba: 0,
        block_count: (payload.len() / info.device.logical_block_size) as u32,
        data: Some(prepared),
        flags: RequestFlags::NONE,
    });
    let error = match handle.submit_batch_owned_retained(batch, None) {
        Ok(_) => panic!("direction mismatch must reject before submission"),
        Err(error) => error,
    };
    assert_eq!(error.error, BlkError::InvalidRequest);
    let mut returned = error.into_batch();
    let request = returned.pop_front().expect("request returned on rejection");
    assert!(returned.is_empty());
    let data = request.data.expect("DMA ownership returned on rejection");
    assert_eq!(data.part_count(), 4);
    assert_eq!(data.segments().len(), 4);
    let parts = data.into_cpu_buffers();
    assert_eq!(parts.len(), 4);
    #[cfg(any(feature = "cache", axtest))]
    for (index, part) in parts.iter().enumerate() {
        let start = index * 16 * 1024;
        assert_eq!(part.as_slice_cpu(), &payload[start..start + 16 * 1024]);
    }
    let stats = handle.io_stats();
    assert_eq!((stats.sg_reads, stats.sg_writes), (0, 0));
    let _ = handle.shutdown();
}

struct SgRollbackQueue {
    info: QueueInfo,
}

impl HardwareQueue for SgRollbackQueue {
    fn id(&self) -> usize {
        self.info.id
    }

    fn info(&self) -> QueueInfo {
        self.info
    }

    fn dma(&self) -> &DeviceDma {
        test_dma()
    }

    fn submit_batch_owned(
        &mut self,
        _requests: &mut OwnedRequestBatch,
        _sink: &mut dyn SubmissionSink,
    ) -> BatchSubmitResult {
        BatchSubmitResult::new(0, BatchSubmitDisposition::QueueFull)
    }

    fn commit_submissions(&mut self) -> Result<(), BlkError> {
        Ok(())
    }

    fn drain_completions(&mut self, _sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        Ok(())
    }

    fn shutdown(&mut self, _sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        Ok(())
    }
}

struct SgRollbackController {
    info: QueueInfo,
    queue: Option<SgRollbackQueue>,
}

impl DriverGeneric for SgRollbackController {
    fn name(&self) -> &str {
        "sg-rollback"
    }
}

impl BlockController for SgRollbackController {
    fn device_info(&self) -> DeviceInfo {
        self.info.device
    }

    fn max_io_queues(&self) -> usize {
        1
    }

    fn advance(&mut self, event: ControllerEvent) -> Result<ControllerUpdate, BlkError> {
        match event {
            ControllerEvent::Start { .. } => Ok(ControllerUpdate::with_resources(
                ControllerState::Ready,
                vec![Box::new(self.queue.take().ok_or(BlkError::Io)?)],
                Vec::new(),
            )),
            ControllerEvent::Shutdown | ControllerEvent::Watchdog { .. } => {
                Ok(ControllerUpdate::state(ControllerState::Shutdown))
            }
            _ => Ok(ControllerUpdate::state(ControllerState::Ready)),
        }
    }
}

fn sg_rollback_queue_info() -> QueueInfo {
    let mut limits = QueueLimits::simple(512, test_dma_info());
    limits.dma = limits.dma.with_constraints(dma_api::DmaConstraints {
        max_segment_size: Some(64 * 1024),
        max_segments: Some(NonZeroUsize::new(4).unwrap()),
        ..limits.dma.constraints()
    });
    limits.dma_length_alignment = 512;
    limits.max_inflight = 4;
    limits.max_submit_batch = 4;
    limits.max_blocks_per_request = 256;
    limits.max_segments = 4;
    limits.supports_flush = true;
    QueueInfo {
        id: 0,
        device: DeviceInfo::new(256, 512),
        limits,
    }
}
