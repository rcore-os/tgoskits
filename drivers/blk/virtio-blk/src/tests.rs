use core::{assert_matches, sync::atomic::Ordering};

use ax_virtio_transport::{ACCESS_PLATFORM, VERSION_1};
use rdif_block::{BatchSubmitDisposition, OwnedRequestBatch};

use super::{
    test_support::{DRIVER_OK, FEATURES_OK, FakeDevice, Recorded, WindowDma},
    *,
};

#[test]
fn setup_waits_for_reset_and_applies_only_the_modern_feature_handshake() {
    for legacy in [false, true] {
        let (device, log) = FakeDevice {
            legacy,
            // A legacy device may ignore FEATURES_OK.
            refuse_features: legacy,
            initial_reset_reads: 3,
            ..FakeDevice::default()
        }
        .device();
        let (dma, _) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
        // SAFETY: This fake device has no DMA outside this test.
        let block = unsafe { Block::new(device, dma) }.unwrap();
        let state = log.lock().unwrap();
        assert_eq!(
            state
                .status_writes
                .iter()
                .filter(|&&value| value == 0)
                .count(),
            1
        );
        assert!(state.status_reads > 3);
        assert_eq!(state.dropped_status_writes, 0);
        assert!(state.programmed.is_some());
        assert!(
            state
                .status_writes
                .iter()
                .any(|value| value & DRIVER_OK != 0)
        );
        assert_eq!(
            state
                .status_writes
                .iter()
                .any(|value| value & FEATURES_OK != 0),
            !legacy
        );
        drop(state);
        drop(block);
    }
}

#[test]
fn a_failed_initial_reset_or_negotiation_exposes_no_dma() {
    for (config, error) in [
        (
            FakeDevice {
                initial_reset_reads: usize::MAX,
                ..FakeDevice::default()
            },
            Error::ResetTimeout,
        ),
        (
            FakeDevice {
                refuse_features: true,
                ..FakeDevice::default()
            },
            Error::FeaturesRejected,
        ),
        (
            FakeDevice {
                features: VERSION_1 | ACCESS_PLATFORM,
                ..FakeDevice::default()
            },
            Error::Unsupported,
        ),
    ] {
        let (device, log) = config.device();
        let (dma, backend) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
        // SAFETY: This fake device has no DMA outside this test.
        assert_eq!(unsafe { Block::new(device, dma) }.err(), Some(error));
        assert_eq!(backend.allocations.load(Ordering::Relaxed), 0);
        assert!(log.lock().unwrap().programmed.is_none());
    }
}

#[test]
fn failed_driver_ok_retains_published_rings_without_a_stop_proof() {
    for (stop_reset_reads, expected_live, expected_error) in [
        (0, false, Error::IoError),
        (usize::MAX, true, Error::ResetTimeout),
    ] {
        let (device, log) = FakeDevice {
            refuse_ready: true,
            stop_reset_reads,
            ..FakeDevice::default()
        }
        .device();
        let (dma, backend) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
        // SAFETY: This fake device has no DMA outside this test.
        assert_eq!(
            unsafe { Block::new(device, dma) }.err(),
            Some(expected_error)
        );
        assert!(log.lock().unwrap().programmed.is_some());
        assert_eq!(backend.live.load(Ordering::Relaxed) != 0, expected_live);
    }
}

#[test]
fn stop_seals_the_queue_before_reset_and_retries_without_reissuing_reset() {
    let (device, log) = FakeDevice {
        stop_reset_reads: 3,
        ..FakeDevice::default()
    }
    .device();
    let (dma, backend) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
    // SAFETY: This fake device has no DMA outside this test.
    let mut block = unsafe { Block::new(device, dma) }.unwrap();
    let mut update = block
        .advance(ControllerEvent::Start { target_queues: 1 })
        .unwrap();
    let mut queue = update.take_queues().pop().unwrap();
    let lifecycle = Arc::clone(&block.lifecycle);
    let operation = lifecycle.enter().unwrap();
    let before = log.lock().unwrap().status_writes.len();
    assert_matches!(
        block
            .advance(ControllerEvent::Shutdown)
            .unwrap()
            .controller_state(),
        ControllerState::RegisterPending { .. }
    );
    assert_eq!(log.lock().unwrap().status_writes.len(), before);
    drop(operation);
    let mut requests = OwnedRequestBatch::with_capacity(0);
    let mut sink = Recorded::default();
    assert_eq!(
        queue
            .submit_batch_owned(&mut requests, &mut sink)
            .disposition(),
        BatchSubmitDisposition::Fatal(BlkError::Io)
    );
    for _ in 0..3 {
        let state = block
            .advance(ControllerEvent::RegisterRetry)
            .unwrap()
            .controller_state();
        assert_matches!(state, ControllerState::RegisterPending { .. });
        assert_eq!(queue.shutdown(&mut sink), Err(BlkError::TimedOut));
        assert!(backend.live.load(Ordering::Relaxed) > 0);
    }
    let state = block
        .advance(ControllerEvent::RegisterRetry)
        .unwrap()
        .controller_state();
    assert_eq!(state, ControllerState::Shutdown);
    assert_eq!(log.lock().unwrap().status_writes.len(), before + 1);
    queue.shutdown(&mut sink).unwrap();
    assert_eq!(backend.live.load(Ordering::Relaxed), 0);
}
