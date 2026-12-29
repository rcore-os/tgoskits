//! USB serial generation isolation, teardown ordering, and user-write barrier tests.

use alloc::{boxed::Box, sync::Arc, vec};
use std::{sync::Mutex as StdMutex, thread};

use ax_fs_ng::file::{StagedWritePolicy, write_staged};
use axfs_ng_vfs::VfsError;
use axpoll::{IoEvents, PollRegistrar, SharedObserver};

use super::fixture::{
    BulkInAction, BulkOutAction, FakeBlockingSession, FlagWaker, SequenceProvider, SliceSrc,
    StdThreadSpawner, TestGate, assert_clean_g2_write_and_drain, disconnect_g1_and_reopen_g2,
    new_test_usb_tty, run_staged_write_with_retry_barrier, shutdown_rx_worker, wait_until,
};
use crate::{
    StarryError, StarryResult,
    device::DeviceDriver,
    pseudofs::dev::tty::{
        terminal::ldisc::{TtyRead, TtyWrite, TxWriteSession, write_tty_output},
        usb_serial::{new_test_usb_serial_pair, new_test_usb_serial_writer},
    },
};

#[test]
fn usb_disconnect_and_reconnect_does_not_replay_committed_prefix() {
    let session1 = FakeBlockingSession::new(true, [BulkOutAction::Error(VfsError::Io)]);
    let session2 = FakeBlockingSession::new(false, []);
    let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
    let (writer, _backend) = new_test_usb_serial_writer(512, provider, StdThreadSpawner::new());
    writer.open().unwrap();

    assert_eq!(write_tty_output(&writer, None, b"OLD_PREFIX").unwrap(), 10);
    session1.wait_until_entered_bulk_out(1);
    assert_eq!(write_tty_output(&writer, None, b"OLD_TAIL").unwrap(), 8);

    session1.set_blocked(false);
    wait_until(|| writer.tx_faulted(), "session1 must fault");
    assert!(session1.sent().is_empty());

    writer.open().unwrap();
    assert!(!writer.tx_faulted());
    assert!(writer.poll_write());
    assert_eq!(write_tty_output(&writer, None, b"FRESH_S2").unwrap(), 8);
    writer.drain().unwrap();
    assert_eq!(session2.sent(), b"FRESH_S2");
}

#[test]
fn usb_late_old_session_error_does_not_corrupt_or_clear_new_session() {
    let session1 = FakeBlockingSession::new(true, [BulkOutAction::Error(VfsError::Io)]);
    let session2 = FakeBlockingSession::new(false, []);
    let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
    let (writer, backend) = new_test_usb_serial_writer(512, provider, StdThreadSpawner::new());
    writer.open().unwrap();
    let gen1 = backend.current_session_gen_for_test();

    assert_eq!(write_tty_output(&writer, None, b"STALE_1").unwrap(), 7);
    session1.wait_until_entered_bulk_out(1);

    backend.trigger_rx_disconnect_for_test(VfsError::Io);
    writer.open().unwrap();
    assert_ne!(backend.current_session_gen_for_test(), gen1);
    assert_eq!(write_tty_output(&writer, None, b"SESSION2_OK").unwrap(), 11);

    backend.inject_late_old_session_failure_for_test(gen1, session1.clone(), StarryError::Io);
    assert!(!writer.tx_faulted());

    session1.set_blocked(false);
    session2.wait_until_sent_len(11);
    writer.drain().unwrap();
    assert!(!writer.tx_faulted());
    assert_eq!(session2.sent(), b"SESSION2_OK");
}

/// Barrier 1: old TX already selected G1 and failed `bulk_out`, paused right
/// before committing teardown (`fail_session_tx`), while G1's RX finishes
/// tearing down G1 and a concurrent reopen installs G2.
#[test]
fn usb_barrier_stale_tx_fault_before_commit_does_not_disrupt_reopened_g2() {
    let session1 = FakeBlockingSession::new(true, [BulkOutAction::Error(VfsError::Io)]);
    session1.set_rx_blocked(true);
    let session2 = FakeBlockingSession::new(false, []);
    session2.set_rx_blocked(true);

    let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
    let spawner = StdThreadSpawner::with_rx();
    let (mut reader, writer, backend) = new_test_usb_serial_pair(1024, provider, spawner.clone());

    writer.open().unwrap();
    let gen1 = backend.current_session_gen_for_test();
    session1.wait_until_entered_bulk_in(1);
    assert_eq!(spawner.active_rx_workers(), 1);
    assert_eq!(backend.rx_worker_gen_for_test(), Some(gen1));

    let gate = TestGate::new();
    let gate_hook = gate.clone();
    backend.set_before_fail_tx_hook(Some(Box::new(move |gen_id| {
        assert_eq!(gen_id, gen1);
        gate_hook.arrive_and_wait();
    })));

    assert_eq!(write_tty_output(&writer, None, b"G1_FAIL").unwrap(), 7);
    session1.wait_until_entered_bulk_out(1);
    session1.set_blocked(false);
    gate.wait_arrived("G1 TX worker must reach fail barrier");

    session1.push_rx_action(BulkInAction::Error(VfsError::Io));
    wait_until(
        || spawner.active_rx_workers() == 0 && backend.rx_worker_gen_for_test().is_none(),
        "G1 RX teardown must finish without waiting on G1 TX output_lock",
    );

    writer.open().unwrap();
    let gen2 = backend.current_session_gen_for_test();
    assert_ne!(gen2, gen1);
    session2.wait_until_entered_bulk_in(1);
    assert_eq!(spawner.active_rx_workers(), 1);
    assert_eq!(backend.rx_worker_gen_for_test(), Some(gen2));

    session2.push_rx_action(BulkInAction::Data(b"G2_RX_INTACT".to_vec()));
    session2.wait_until_entered_bulk_in(2);

    let in_source = backend.input_source_for_test();
    let out_source = writer.tx_poll_source().unwrap();
    let in_hup_flag = FlagWaker::new();
    let out_hup_flag = FlagWaker::new();
    let w_in = core::task::Waker::from(in_hup_flag.clone());
    let w_out = core::task::Waker::from(out_hup_flag.clone());
    let mut reg_in = PollRegistrar::<SharedObserver>::new(&w_in);
    let mut reg_out = PollRegistrar::<SharedObserver>::new(&w_out);
    unsafe {
        reg_in.register(in_source.as_ref(), IoEvents::ERR | IoEvents::HUP);
        reg_out.register(out_source.as_ref(), IoEvents::ERR | IoEvents::HUP);
    }

    assert_eq!(write_tty_output(&writer, None, b"G2_TX_ONCE").unwrap(), 10);
    gate.release();

    session2.wait_until_sent_len(10);
    writer.drain().unwrap();

    assert!(!writer.tx_faulted());
    assert!(writer.poll_write());
    assert!(
        writer
            .with_tx(TxWriteSession::pinned(gen2), |w| w.room() > 0)
            .unwrap()
    );
    assert_eq!(backend.current_session_gen_for_test(), gen2);
    assert!(!in_hup_flag.is_set());
    assert!(!out_hup_flag.is_set());
    assert_eq!(spawner.active_rx_workers(), 1);
    assert_eq!(backend.rx_worker_gen_for_test(), Some(gen2));
    assert_eq!(session2.sent(), b"G2_TX_ONCE");
    assert_eq!(session2.bulk_out_calls(), 1);

    let mut rx_buf = [0u8; 32];
    let n = reader.read(&mut rx_buf);
    assert_eq!(&rx_buf[..n], b"G2_RX_INTACT");

    shutdown_rx_worker(&session2, &spawner);
}

/// Barrier 2: G1's RX worker has taken G1 out of the session slot into
/// `Closing(G1)` and dropped G1 outside locks, paused before finalizing
/// `Closing(G1) -> Detached`.
#[test]
fn usb_barrier_closing_rejects_reopen_until_rx_cleanup_commits_then_g2_succeeds() {
    let session1 = FakeBlockingSession::new(false, []);
    session1.set_rx_blocked(true);
    let session2 = FakeBlockingSession::new(false, []);
    session2.set_rx_blocked(true);

    let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
    let spawner = StdThreadSpawner::with_rx();
    let (mut reader, writer, backend) = new_test_usb_serial_pair(1024, provider, spawner.clone());

    writer.open().unwrap();
    let gen1 = backend.current_session_gen_for_test();
    session1.wait_until_entered_bulk_in(1);
    assert_eq!(spawner.active_rx_workers(), 1);

    session1.push_rx_action(BulkInAction::Data(b"STALE_G1_RX".to_vec()));
    session1.wait_until_entered_bulk_in(2);

    let gate = TestGate::new();
    let gate_hook = gate.clone();
    backend.set_after_take_closing_hook(Some(Box::new(move |gen_id| {
        assert_eq!(gen_id, gen1);
        gate_hook.arrive_and_wait();
    })));

    session1.push_rx_action(BulkInAction::Error(VfsError::Io));
    gate.wait_arrived("G1 RX worker must reach Closing barrier");

    assert!(matches!(writer.open(), Err(StarryError::ResourceBusy)));
    assert!(writer.tx_faulted());
    assert!(!writer.poll_write());
    assert_eq!(spawner.active_rx_workers(), 1);
    assert_eq!(backend.rx_worker_gen_for_test(), Some(gen1));

    gate.release();
    wait_until(
        || spawner.active_rx_workers() == 0 && backend.rx_worker_gen_for_test().is_none(),
        "G1 RX worker must finish Closing -> Detached",
    );

    writer.open().unwrap();
    let gen2 = backend.current_session_gen_for_test();
    assert_ne!(gen2, gen1);
    session2.wait_until_entered_bulk_in(1);
    assert_eq!(spawner.active_rx_workers(), 1);
    assert_eq!(backend.rx_worker_gen_for_test(), Some(gen2));

    let in_source = backend.input_source_for_test();
    let out_source = writer.tx_poll_source().unwrap();
    let in_hup_flag = FlagWaker::new();
    let out_hup_flag = FlagWaker::new();
    let w_in = core::task::Waker::from(in_hup_flag.clone());
    let w_out = core::task::Waker::from(out_hup_flag.clone());
    let mut reg_in = PollRegistrar::<SharedObserver>::new(&w_in);
    let mut reg_out = PollRegistrar::<SharedObserver>::new(&w_out);
    unsafe {
        reg_in.register(in_source.as_ref(), IoEvents::ERR | IoEvents::HUP);
        reg_out.register(out_source.as_ref(), IoEvents::ERR | IoEvents::HUP);
    }

    session2.push_rx_action(BulkInAction::Data(b"FRESH_G2_RX".to_vec()));
    session2.wait_until_entered_bulk_in(2);
    let mut rx_buf = [0u8; 32];
    let n = reader.read(&mut rx_buf);
    assert_eq!(&rx_buf[..n], b"FRESH_G2_RX");

    assert_eq!(write_tty_output(&writer, None, b"G2_TX_CLEAN").unwrap(), 11);
    session2.wait_until_sent_len(11);
    writer.drain().unwrap();

    assert!(!writer.tx_faulted());
    assert!(writer.poll_write());
    assert!(!in_hup_flag.is_set());
    assert!(!out_hup_flag.is_set());
    assert_eq!(spawner.active_rx_workers(), 1);
    assert_eq!(backend.rx_worker_gen_for_test(), Some(gen2));
    assert_eq!(session2.sent(), b"G2_TX_CLEAN");
    assert_eq!(session2.bulk_out_calls(), 1);

    shutdown_rx_worker(&session2, &spawner);
}

/// Barrier 3a (partial progress): G1 accepts a prefix until its TX queue is
/// full, disconnects, and G2 reopens before the blocked writer retries.
#[test]
fn usb_barrier_blocked_write_partial_progress_does_not_leak_suffix_to_reopened_g2() {
    let session1 = FakeBlockingSession::new(true, []);
    session1.set_rx_blocked(true);
    let session2 = FakeBlockingSession::new(false, []);
    session2.set_rx_blocked(true);

    let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
    let spawner = StdThreadSpawner::with_rx();
    let (tty, writer, backend) = new_test_usb_tty(128, provider, spawner.clone());

    tty.open(false).unwrap();
    session1.wait_until_entered_bulk_in(1);

    let retry_gate = TestGate::new();
    let payload = vec![b'A'; 320];
    let writer_handle = {
        let tty = tty.clone();
        let tx_source = writer.tx_poll_source().unwrap();
        let gate = retry_gate.clone();
        thread::spawn(move || run_staged_write_with_retry_barrier(tty, tx_source, payload, gate))
    };

    session1.wait_until_entered_bulk_out(1);
    retry_gate.wait_arrived("blocked write must reach full-queue retry barrier on G1");

    disconnect_g1_and_reopen_g2(&tty, &backend, &spawner, &session1, &session2);
    retry_gate.release();

    let committed = writer_handle
        .join()
        .unwrap()
        .expect("partial-progress write must return G1 prefix via StreamProgressFirst");
    assert!(committed > 0 && committed < 320);
    assert!(session2.sent().is_empty());
    assert_eq!(session2.bulk_out_calls(), 0);

    assert_clean_g2_write_and_drain(&tty, &writer, &session2, b"G2_FRESH_WRITE");
    shutdown_rx_worker(&session2, &spawner);
}

/// Barrier 3b (zero progress): G1's TX queue is already full when a new write
/// session starts, disconnects, and G2 reopens before retry.
#[test]
fn usb_barrier_blocked_write_zero_progress_errors_after_g1_disconnect_and_g2_reopen() {
    let session1 = FakeBlockingSession::new(true, []);
    session1.set_rx_blocked(true);
    let session2 = FakeBlockingSession::new(false, []);
    session2.set_rx_blocked(true);

    let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
    let spawner = StdThreadSpawner::with_rx();
    let (tty, writer, backend) = new_test_usb_tty(64, provider, spawner.clone());

    tty.open(false).unwrap();
    session1.wait_until_entered_bulk_in(1);

    assert_eq!(write_tty_output(&writer, None, &[b'P'; 64]).unwrap(), 64);
    session1.wait_until_entered_bulk_out(1);
    assert_eq!(write_tty_output(&writer, None, &[b'Q'; 64]).unwrap(), 64);
    assert!(!writer.poll_write());

    let retry_gate = TestGate::new();
    let writer_handle = {
        let tty = tty.clone();
        let tx_source = writer.tx_poll_source().unwrap();
        let gate = retry_gate.clone();
        thread::spawn(move || {
            run_staged_write_with_retry_barrier(tty, tx_source, b"STALE_ZERO".to_vec(), gate)
        })
    };

    retry_gate.wait_arrived("zero-progress write must reach full-queue retry barrier on G1");

    disconnect_g1_and_reopen_g2(&tty, &backend, &spawner, &session1, &session2);
    retry_gate.release();

    let err = writer_handle
        .join()
        .unwrap()
        .expect_err("zero-progress write across G1->G2 must fail with Io");
    assert!(matches!(
        err,
        StarryError::Vfs(VfsError::Io) | StarryError::Io
    ));
    assert!(session2.sent().is_empty());
    assert_eq!(session2.bulk_out_calls(), 0);

    assert_clean_g2_write_and_drain(&tty, &writer, &session2, b"G2_ONLY_NEW");
    shutdown_rx_worker(&session2, &spawner);
}

/// Barrier 3c (pre-lock contention across G1->G2): Writer B captures G1 before
/// waiting on `write_lock`; G1 disconnects and G2 reopens before B acquires the
/// lock, so B's first commit fails with `Io` without leaking into G2.
#[test]
fn usb_barrier_write_waiting_on_write_lock_during_g1_disconnect_and_g2_reopen_errors_without_leaking()
{
    let session1 = FakeBlockingSession::new(true, []);
    session1.set_rx_blocked(true);
    let session2 = FakeBlockingSession::new(false, []);
    session2.set_rx_blocked(true);

    let provider = SequenceProvider::new([session1.clone(), session2.clone()]);
    let spawner = StdThreadSpawner::with_rx();
    let (tty, writer, backend) = new_test_usb_tty(64, provider, spawner.clone());

    tty.open(false).unwrap();
    let gen1 = backend.current_session_gen_for_test();
    session1.wait_until_entered_bulk_in(1);

    let sim_write_lock = Arc::new(StdMutex::new(()));
    let a_holding_gate = TestGate::new();
    let b_waiting_gate = TestGate::new();

    let writer_a = {
        let tty = tty.clone();
        let sim_lock = sim_write_lock.clone();
        let a_gate = a_holding_gate.clone();
        thread::spawn(move || {
            let mut run_a = || -> StarryResult<usize> {
                assert_eq!(tty.write_at(&[b'A'; 64], 0).unwrap(), 64);
                a_gate.arrive_and_wait();
                let err = tty
                    .write_at(b"A_SUFFIX", 0)
                    .expect_err("A's stale retry must fail after G2 reopen");
                assert_eq!(err, VfsError::Io);
                Ok(64)
            };
            tty.run_write_session_with_lock_for_test(|| Ok(sim_lock.lock().unwrap()), &mut run_a)
        })
    };

    session1.wait_until_entered_bulk_out(1);
    a_holding_gate.wait_arrived("Writer A must hold write_lock on G1");

    let mut unused_run = || -> StarryResult<usize> { unreachable!("lock acquisition failed") };
    assert!(matches!(
        tty.run_write_session_with_lock_for_test::<()>(
            || Err(StarryError::WouldBlock),
            &mut unused_run,
        ),
        Err(StarryError::WouldBlock)
    ));
    assert_eq!(
        tty.active_write_session_for_test(),
        TxWriteSession::pinned(gen1)
    );

    let writer_b = {
        let tty = tty.clone();
        let sim_lock = sim_write_lock.clone();
        let b_gate = b_waiting_gate.clone();
        thread::spawn(move || {
            let mut run_b = || -> StarryResult<usize> {
                let mut src = SliceSrc {
                    bytes: b"B_WHOLE_COMMAND_FOR_G1",
                    pos: 0,
                };
                let mut scratch = [0u8; 64];
                write_staged(
                    &mut src,
                    &mut scratch,
                    StagedWritePolicy::StreamProgressFirst { nonblocking: false },
                    |slice| tty.write_at(slice, 0).map_err(StarryError::from),
                )
            };
            tty.run_write_session_with_lock_for_test(
                || {
                    b_gate.signal_arrived();
                    let guard = sim_lock.lock().unwrap();
                    b_gate.wait_released();
                    Ok(guard)
                },
                &mut run_b,
            )
        })
    };

    b_waiting_gate.wait_arrived("Writer B must capture G1 before waiting on write_lock");

    disconnect_g1_and_reopen_g2(&tty, &backend, &spawner, &session1, &session2);
    a_holding_gate.release();
    b_waiting_gate.release();

    assert_eq!(writer_a.join().unwrap().unwrap(), 64);

    let b_err = writer_b
        .join()
        .unwrap()
        .expect_err("Writer B captured G1 before lock wait and must fail with Io under G2");
    assert!(matches!(
        b_err,
        StarryError::Vfs(VfsError::Io) | StarryError::Io
    ));
    assert_eq!(tty.active_write_session_for_test(), TxWriteSession::ANY);
    assert!(session2.sent().is_empty());
    assert_eq!(session2.bulk_out_calls(), 0);

    let mut run_c = || -> StarryResult<usize> {
        let mut src = SliceSrc {
            bytes: b"G2_INDEPENDENT",
            pos: 0,
        };
        let mut scratch = [0u8; 32];
        write_staged(
            &mut src,
            &mut scratch,
            StagedWritePolicy::StreamProgressFirst { nonblocking: false },
            |slice| tty.write_at(slice, 0).map_err(StarryError::from),
        )
    };
    assert_eq!(
        tty.run_write_session_with_lock_for_test(|| Ok(sim_write_lock.lock().unwrap()), &mut run_c)
            .unwrap(),
        14
    );
    session2.wait_until_sent_len(14);
    writer.drain().unwrap();
    assert_eq!(session2.sent(), b"G2_INDEPENDENT");
    assert_eq!(session2.bulk_out_calls(), 1);

    shutdown_rx_worker(&session2, &spawner);
}
