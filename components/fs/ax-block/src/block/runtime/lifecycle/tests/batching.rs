use super::*;

#[test]
fn read_blocks_queues_the_next_bounded_window_before_waiting() {
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    *TEST_IRQ_REGISTRAR.log.lock().unwrap() = Some(log);
    *TEST_IRQ_REGISTRAR.action.lock().unwrap() = None;
    TEST_IRQ_REGISTRAR
        .fail_registration
        .store(false, Ordering::Release);
    set_irq_registrar(&TEST_IRQ_REGISTRAR);

    let counters = Arc::new(BatchingQueueCounters::default());
    let controller = BatchingReadController {
        queue: Some(BatchingReadQueue {
            counters: Arc::clone(&counters),
            reported_info: batching_queue_info(),
            next_id: 0,
            pending: Vec::new(),
            fail_next_drain: false,
            probe: None,
        }),
    };
    let irq = IrqId::new(IrqDomainId(1), HwIrq(12));
    let handle = DeviceRef::start(RdifBlockDevice::new_with_irqs(
        "batching-read",
        [BlockIrqSource { source_id: 0, irq }],
        Box::new(controller),
    ))
    .unwrap();

    let reader = Arc::clone(&handle);
    let (result_tx, result_rx) = mpsc::channel();
    let (waiting, waits) = mpsc::channel();
    let read_thread = thread::spawn(move || {
        crate::block::runtime::test_progress::observe(waiting);
        let mut buffer = vec![0; 8 * 512];
        result_tx.send(reader.read_blocks(0, &mut buffer)).unwrap();
    });
    counters.commits.wait_for(1);
    assert_eq!(counters.submitted.load(Ordering::Acquire), 4);

    waits.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(counters.largest_batch.load(Ordering::Acquire), 4);
    assert_eq!(counters.commits.get(), 1);
    assert_eq!(
        handle
            .inner
            .cpu_channels
            .lock_irqsave()
            .iter()
            .map(|channel| channel.channel.queued_len())
            .sum::<usize>(),
        4
    );
    assert_eq!(counters.submitted.load(Ordering::Acquire), 4);
    assert!(result_rx.try_recv().is_err());
    assert_eq!(
        TEST_IRQ_REGISTRAR.run_registered_action(),
        BlockIrqOutcome::Wake
    );
    counters.commits.wait_for(2);
    assert_eq!(counters.submitted.load(Ordering::Acquire), 8);
    assert_eq!(
        TEST_IRQ_REGISTRAR.run_registered_action(),
        BlockIrqOutcome::Wake
    );
    assert!(
        result_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .is_ok()
    );
    read_thread.join().unwrap();
    assert_eq!(handle.shutdown(), 1);
}

#[cfg(feature = "write-zeroes")]
#[test]
fn fua_write_marks_every_split_request() {
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    *TEST_IRQ_REGISTRAR.log.lock().unwrap() = Some(log);
    *TEST_IRQ_REGISTRAR.action.lock().unwrap() = None;
    TEST_IRQ_REGISTRAR
        .fail_registration
        .store(false, Ordering::Release);
    set_irq_registrar(&TEST_IRQ_REGISTRAR);

    let counters = Arc::new(BatchingQueueCounters::default());
    let controller = BatchingReadController {
        queue: Some(BatchingReadQueue {
            counters: Arc::clone(&counters),
            reported_info: batching_queue_info(),
            next_id: 0,
            pending: Vec::new(),
            fail_next_drain: false,
            probe: None,
        }),
    };
    let irq = IrqId::new(IrqDomainId(1), HwIrq(12));
    let handle = DeviceRef::start(RdifBlockDevice::new_with_irqs(
        "fua-write",
        [BlockIrqSource { source_id: 0, irq }],
        Box::new(controller),
    ))
    .unwrap();
    assert!(handle.supports_fua());

    let writer = Arc::clone(&handle);
    let (result_tx, result_rx) = mpsc::channel();
    let write_thread = thread::spawn(move || {
        let buffer = vec![0x5a; 4 * 512];
        result_tx.send(writer.write_blocks_fua(0, &buffer)).unwrap();
    });
    counters.commits.wait_for(1);
    assert_eq!(counters.submitted.load(Ordering::Acquire), 4);
    assert_eq!(counters.fua_submitted.load(Ordering::Acquire), 4);
    assert_eq!(
        TEST_IRQ_REGISTRAR.run_registered_action(),
        BlockIrqOutcome::Wake
    );
    assert!(
        result_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .is_ok()
    );
    write_thread.join().unwrap();
    assert_eq!(handle.shutdown(), 1);
}

#[test]
#[cfg(feature = "cache")]
fn synchronous_io_drains_submitted_windows_before_returning_error() {
    failed_io_drains_windows(IoScenario::Read);
    failed_io_drains_windows(IoScenario::Ordinary);
    #[cfg(feature = "write-zeroes")]
    {
        failed_io_drains_windows(IoScenario::ZeroDma);
        failed_io_drains_windows(IoScenario::ZeroNative);
    }
}

#[cfg(feature = "cache")]
enum IoScenario {
    Read,
    Ordinary,
    #[cfg(feature = "write-zeroes")]
    ZeroDma,
    #[cfg(feature = "write-zeroes")]
    ZeroNative,
}

/// Reads, writes and range zeroing must join every accepted I/O on failure.
#[cfg(feature = "cache")]
fn failed_io_drains_windows(scenario: IoScenario) {
    let read = matches!(scenario, IoScenario::Read);
    let (zeroes, native) = match scenario {
        IoScenario::Read | IoScenario::Ordinary => (false, false),
        #[cfg(feature = "write-zeroes")]
        IoScenario::ZeroDma => (true, false),
        #[cfg(feature = "write-zeroes")]
        IoScenario::ZeroNative => (true, true),
    };
    let _registrar_guard = lock_test_irq_registrar();
    crate::os::task::install_test_runtime_ops();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    *TEST_IRQ_REGISTRAR.log.lock().unwrap() = Some(log);
    *TEST_IRQ_REGISTRAR.action.lock().unwrap() = None;
    TEST_IRQ_REGISTRAR
        .fail_registration
        .store(false, Ordering::Release);
    set_irq_registrar(&TEST_IRQ_REGISTRAR);

    let counters = Arc::new(BatchingQueueCounters::default());
    let mut info = batching_queue_info();
    if native {
        info.limits.max_write_zeroes_blocks = 4;
    }
    let controller = BatchingReadController {
        queue: Some(BatchingReadQueue {
            counters: Arc::clone(&counters),
            reported_info: info,
            next_id: 0,
            pending: Vec::new(),
            fail_next_drain: true,
            probe: None,
        }),
    };
    let irq = IrqId::new(IrqDomainId(1), HwIrq(13));
    let handle = DeviceRef::start(RdifBlockDevice::new_with_irqs(
        "batching-write-error",
        [BlockIrqSource { source_id: 0, irq }],
        Box::new(controller),
    ))
    .unwrap();

    let writer = Arc::clone(&handle);
    let (result_tx, result_rx) = mpsc::channel();
    let (waiting, waits) = mpsc::channel();
    let write_thread = thread::spawn(move || {
        crate::block::runtime::test_progress::observe(waiting);
        let buffer = vec![0x42; 8 * 512];
        DMA_ALLOCATIONS.set(0);
        let result = if read {
            let descriptor = writer
                .describe_volume(crate::BlockRegion::from_num_blocks(
                    writer.device_info().num_blocks,
                ))
                .unwrap();
            let mut volume = writer
                .open_volume(&descriptor, crate::VolumeAccess::ReadOnly)
                .unwrap();
            crate::BlockDevice::read_block(&mut volume, 0, &mut vec![0; 8 * 512])
        } else {
            match zeroes {
                #[cfg(feature = "write-zeroes")]
                true if native => writer.write_zeroes(&[
                    crate::block::BlockRegion::new(0, 7),
                    crate::block::BlockRegion::new(16, 7),
                ]),
                #[cfg(feature = "write-zeroes")]
                true => writer.write_zeroes(
                    &(0..8)
                        .map(|block| crate::block::BlockRegion::new(block * 2, 1))
                        .collect::<Vec<_>>(),
                ),
                _ => writer.write_blocks(0, &buffer),
            }
        };
        result_tx.send((result, DMA_ALLOCATIONS.get())).unwrap();
    });
    let first_window = if native { 1 } else { 4 };
    counters.commits.wait_for(1);
    waits.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(counters.submitted.load(Ordering::Acquire), first_window);
    assert!(
        result_rx.try_recv().is_err(),
        "I/O must wait for the accepted request's completion IRQ"
    );
    if !native {
        assert_eq!(
            handle
                .inner
                .cpu_channels
                .lock_irqsave()
                .iter()
                .map(|channel| channel.channel.queued_len())
                .sum::<usize>(),
            4
        );
    }
    assert_eq!(
        TEST_IRQ_REGISTRAR.run_registered_action(),
        BlockIrqOutcome::Wake
    );
    if !native {
        counters.commits.wait_for(2);
        waits.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(counters.submitted.load(Ordering::Acquire), 8);
        assert!(
            matches!(result_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "I/O returned while an already submitted window was still in flight"
        );

        assert_eq!(
            TEST_IRQ_REGISTRAR.run_registered_action(),
            BlockIrqOutcome::Wake
        );
    }
    let (result, allocations) = result_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    match result {
        Err(BlockError::Device {
            stage,
            operation,
            lba,
            source,
        }) => {
            assert_eq!(
                stage,
                if native {
                    "complete native zero"
                } else {
                    "complete window"
                }
            );
            assert_eq!(
                operation,
                if native {
                    RequestOp::WriteZeroes
                } else if read {
                    RequestOp::Read
                } else {
                    RequestOp::Write
                }
            );
            assert_eq!(lba, 0);
            assert_eq!(source, BlkError::Io);
        }
        other => panic!("failed completion must propagate from synchronous I/O: {other:?}"),
    }
    let expected_submitted = if native { 1 } else { 8 };
    assert_eq!(
        counters.submitted.load(Ordering::Acquire),
        expected_submitted
    );
    assert_eq!(
        counters.completed.load(Ordering::Acquire),
        expected_submitted,
        "returning an error must leave no accepted I/O live"
    );
    if native {
        assert_eq!(allocations, 0);
        assert_eq!(
            *counters.native_zeroes.lock().unwrap(),
            [(0, 4)],
            "failed native completion must stop before the remaining range"
        );
        assert!(
            counters.writes.lock().unwrap().is_empty(),
            "failed native zeroing must not replay ordinary writes"
        );
    }
    write_thread.join().unwrap();
    assert_eq!(handle.shutdown(), 1);
}

#[cfg(feature = "write-zeroes")]
#[test]
fn zero_ranges_pipeline_across_gaps_and_recycle_completed_dma() {
    for native in [false, true] {
        let _registrar_guard = lock_test_irq_registrar();
        crate::os::task::install_test_runtime_ops();
        *TEST_IRQ_REGISTRAR.log.lock().unwrap() = Some(Arc::new(std::sync::Mutex::new(Vec::new())));
        *TEST_IRQ_REGISTRAR.action.lock().unwrap() = None;
        TEST_IRQ_REGISTRAR
            .fail_registration
            .store(false, Ordering::Release);
        set_irq_registrar(&TEST_IRQ_REGISTRAR);
        let counters = Arc::new(BatchingQueueCounters::default());
        let mut info = batching_queue_info();
        if native {
            info.limits.max_write_zeroes_blocks = 4;
        }
        let handle = DeviceRef::start(RdifBlockDevice::new_with_irqs(
            "batch-zero-ranges",
            [BlockIrqSource {
                source_id: 0,
                irq: IrqId::new(IrqDomainId(1), HwIrq(14)),
            }],
            Box::new(BatchingReadController {
                queue: Some(BatchingReadQueue {
                    counters: Arc::clone(&counters),
                    reported_info: info,
                    next_id: 0,
                    pending: Vec::new(),
                    fail_next_drain: false,
                    probe: None,
                }),
            }),
        ))
        .unwrap();
        // A bad suffix must be rejected before admitting the valid prefix.
        assert!(
            handle
                .write_zeroes(&[
                    crate::block::BlockRegion::new(0, 1),
                    crate::block::BlockRegion::new(32, 1),
                ])
                .is_err()
        );
        assert_eq!(counters.submitted.load(Ordering::Acquire), 0);
        let writer = Arc::clone(&handle);
        let (tx, rx) = mpsc::channel();
        let (waiting, waits) = mpsc::channel();
        let thread = thread::spawn(move || {
            crate::block::runtime::test_progress::observe(waiting);
            let ranges: Vec<_> = if native {
                vec![
                    crate::block::BlockRegion::new(0, 7),
                    crate::block::BlockRegion::new(16, 7),
                ]
            } else {
                (0..16)
                    .map(|block| crate::block::BlockRegion::new(block * 2, 1))
                    .collect()
            };
            DMA_ALLOCATIONS.set(0);
            let result = writer.write_zeroes(&ranges);
            tx.send((result, DMA_ALLOCATIONS.get())).unwrap();
        });
        let requests_per_window = if native { 1 } else { 4 };
        for window in 1..=4 {
            counters.commits.wait_for(window);
            waits.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                counters.submitted.load(Ordering::Acquire),
                window * requests_per_window
            );
            if window == 1 && !native {
                assert_eq!(
                    handle
                        .inner
                        .cpu_channels
                        .lock_irqsave()
                        .iter()
                        .map(|channel| channel.channel.queued_len())
                        .sum::<usize>(),
                    4
                );
                assert!(rx.try_recv().is_err());
            }
            if native {
                assert_eq!(
                    counters.submitted.load(Ordering::Acquire),
                    window,
                    "the next native range must wait for terminal completion"
                );
                assert!(
                    handle
                        .inner
                        .cpu_channels
                        .lock_irqsave()
                        .iter()
                        .all(|channel| channel.channel.queued_len() == 0)
                );
                assert!(
                    rx.try_recv().is_err(),
                    "zeroing returned before its completion IRQ"
                );
            }
            assert_eq!(
                TEST_IRQ_REGISTRAR.run_registered_action(),
                BlockIrqOutcome::Wake
            );
        }
        let (result, allocations) = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        result.unwrap();
        thread.join().unwrap();
        if native {
            assert_eq!(allocations, 0, "native zeroing must bypass DMA preparation");
            assert_eq!(
                *counters.native_zeroes.lock().unwrap(),
                [(0, 4), (4, 3), (16, 4), (20, 3)],
                "native limits must split exact ranges independently of DMA limits"
            );
            assert!(counters.writes.lock().unwrap().is_empty());
            assert_eq!(counters.zero_payloads.load(Ordering::Acquire), 0);
            assert_eq!(counters.peak_pending.load(Ordering::Acquire), 1);
            let stats = handle.io_stats();
            assert_eq!(stats.writes, 4);
            assert_eq!(stats.sectors_written, 14);
            assert_eq!(stats.inflight, 0);
        } else {
            assert_eq!(
                allocations, 8,
                "sixteen requests must use only two windows of fresh DMA backing"
            );
            assert_eq!(
                *counters.writes.lock().unwrap(),
                (0..16).map(|block| block * 2).collect::<Vec<_>>()
            );
            assert_eq!(counters.zero_payloads.load(Ordering::Acquire), 16);
            assert!(counters.native_zeroes.lock().unwrap().is_empty());
        }
        assert_eq!(
            counters.completed.load(Ordering::Acquire),
            counters.submitted.load(Ordering::Acquire)
        );
        assert_eq!(handle.shutdown(), 1);
    }
}

#[test]
fn transfer_plan_matches_dma_scatter_and_device_narrowing() {
    let base = test_dma_info();
    let caps = base.constraints();
    let wide = caps.with_max_segment_size(4096);
    let small = caps.with_max_segment_size(2048);
    let boundary = caps.with_boundary(2048);
    let single = caps.with_max_segments(NonZeroUsize::MIN);
    let uneven = caps.with_max_segment_size(6144);

    // The planner must only emit chunks that the same queue can allocate.
    // Exercise both the advertised and the stricter bound-device limits.
    for (declared, bound, expected) in [
        (small, caps, [2048, 2048]),
        (boundary, caps, [2048, 2048]),
        (uneven, caps, [8192, 2048]),
        (wide, small, [2048, 2048]),
        (wide, boundary, [2048, 2048]),
        (wide, single, [4096, 4096]),
        (wide, caps.with_align(8192), [4096, 4096]),
    ] {
        let dma = DeviceDma::new(base.with_constraints(bound), &TEST_DMA_OP);
        let mut limits = QueueLimits::simple(512, base);
        // `simple` deliberately restricts DMA to one logical block.
        limits.dma = base.with_constraints(declared.with_align(512));
        limits.max_blocks_per_request = 64;
        limits.max_segments = 2;
        let info = QueueInfo {
            id: 0,
            device: DeviceInfo::new(64, 512),
            limits,
        };
        let mut plan =
            io::transfer_plan(&dma, info, 0, expected.iter().sum(), RequestOp::Read).unwrap();
        for bytes in expected {
            let chunk = plan.next().expect("missing split request");
            assert_eq!(chunk.byte_len, bytes);
            let data = crate::block::runtime::dma::prepare_read(&dma, limits, bytes).unwrap();
            assert!(data.segments().len() <= 2);
            for segment in data.segments() {
                for constraint in [declared, bound] {
                    assert!(segment.len.get() <= constraint.max_segment_size.unwrap_or(usize::MAX));
                    if let Some(period) = constraint.boundary {
                        let start = segment.addr.as_u64();
                        let end = start + segment.len.get() as u64 - 1;
                        assert_eq!(start / period as u64, end / period as u64);
                    }
                }
            }
        }
        assert!(plan.next().is_none());
        #[cfg(feature = "write-zeroes")]
        if expected[0] == 2048 {
            assert_eq!(
                io::transfer_planner(&dma, info, 65536)
                    .unwrap()
                    .chunk_size(),
                2048
            );
        }
    }
}
