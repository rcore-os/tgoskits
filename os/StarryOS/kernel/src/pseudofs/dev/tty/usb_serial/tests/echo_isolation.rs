//! Deterministic echo generation-isolation and backpressure regressions for
//! USB serial TTYs (driving the real RX -> InputReader -> EchoQueue ->
//! UsbSerialWriter pipeline).

use alloc::{boxed::Box, sync::Arc};
use std::thread;

use axpoll::{IoEvents, PollRegistrar, SharedObserver};

use super::fixture::{
    BulkInAction, FakeBlockingSession, FlagWaker, SequenceProvider, StdThreadSpawner, TestGate,
    disconnect_g1_and_reopen_g2, new_test_usb_echo_fixture, shutdown_rx_worker, staged_user_write,
};
use crate::{
    StarryError,
    device::DeviceDriver,
    pseudofs::dev::tty::terminal::ldisc::{TtyWrite, TxWriteSession, write_tty_output},
};

#[test]
fn usb_echo_unpinned_session_is_rejected_and_cannot_bypass_generation_check() {
    let session = FakeBlockingSession::new(false, []);
    let (mut _ldisc, tty, writer, _backend) = new_test_usb_echo_fixture(
        64,
        SequenceProvider::new([session.clone()]),
        StdThreadSpawner::new(),
    );
    tty.open(false).unwrap();

    assert!(matches!(
        writer.with_tx(TxWriteSession::ANY, |w| w.room()),
        Err(StarryError::Io)
    ));
    assert!(matches!(
        writer.try_write_echo(TxWriteSession::ANY, b"UNPINNED"),
        Err(StarryError::Io)
    ));
    assert!(session.sent().is_empty());
}

/// Echo case 1 (zero progress): G1 TX is completely full while G1 receives RX
/// input under ECHO. G1's echo queues with zero bytes sent. After G1
/// disconnects and G2 reopens (triggering OUT), driving ldisc discards G1's
/// stale echo without sending any G1 bytes to G2, while G2's own echo and user
/// write each appear exactly once.
#[test]
fn usb_echo_zero_progress_backpressure_does_not_leak_to_reopened_g2() {
    let session1 = FakeBlockingSession::new(true, []);
    session1.set_rx_blocked(true);
    let session2 = FakeBlockingSession::new(false, []);
    session2.set_rx_blocked(true);

    let spawner = StdThreadSpawner::with_rx();
    let (mut ldisc, tty, writer, backend) = new_test_usb_echo_fixture(
        32,
        SequenceProvider::new([session1.clone(), session2.clone()]),
        spawner.clone(),
    );

    tty.open(false).unwrap();
    session1.wait_until_entered_bulk_in(1);

    // Fill G1's TX completely (one 32B in-flight chunk + full 32B TX FIFO).
    assert_eq!(write_tty_output(&writer, None, &[b'F'; 32]).unwrap(), 32);
    session1.wait_until_entered_bulk_out(1);
    assert_eq!(write_tty_output(&writer, None, &[b'G'; 32]).unwrap(), 32);
    assert!(!writer.poll_write(), "G1 TX FIFO must be completely full");

    // Feed real G1 RX input through RX worker + InputReader -> EchoQueue.
    session1.push_rx_action(BulkInAction::Data(b"g1_zero\n".to_vec()));
    session1.wait_until_entered_bulk_in(2);
    assert!(ldisc.drive_once());
    assert_eq!(
        ldisc.echo_queue_len(),
        b"g1_zero\r\n".len(),
        "zero-progress G1 echo must remain queued while G1 TX is full"
    );

    // Register an OUT observer to verify G2 open triggers OUT readiness.
    let out_source = writer.tx_poll_source().unwrap();
    let out_woke = FlagWaker::new();
    let out_waker = core::task::Waker::from(out_woke.clone());
    let mut out_reg = PollRegistrar::<SharedObserver>::new(&out_waker);
    unsafe { out_reg.register(out_source.as_ref(), IoEvents::OUT) };

    disconnect_g1_and_reopen_g2(&tty, &backend, &spawner, &session1, &session2);
    assert!(out_woke.is_set(), "reopening G2 must trigger OUT wake");

    // Drive ldisc after OUT wake: stale G1 echo is discarded cleanly.
    assert!(ldisc.drive_once());
    assert_eq!(ldisc.echo_queue_len(), 0);
    assert!(session2.sent().is_empty());

    // G2's own RX echo and an independent G2 user write both appear once.
    session2.push_rx_action(BulkInAction::Data(b"g2_ok\n".to_vec()));
    session2.wait_until_entered_bulk_in(2);
    assert!(ldisc.drive_once());
    assert_eq!(ldisc.echo_queue_len(), 0);
    assert_eq!(staged_user_write(&tty, b"G2_USER").unwrap(), 7);

    let expected = b"g2_ok\r\nG2_USER";
    session2.wait_until_sent_len(expected.len());
    writer.drain().unwrap();
    assert_eq!(session2.sent(), expected);

    shutdown_rx_worker(&session2, &spawner);
}

/// Echo case 2 (partial progress): G1 TX has room for only a prefix of G1's
/// echo, so the prefix commits to G1 while the suffix remains queued in
/// `EchoQueue`. When G1 disconnects and G2 reopens, the remaining G1 suffix is
/// discarded and never reaches G2.
#[test]
fn usb_echo_partial_progress_suffix_does_not_leak_to_reopened_g2() {
    let session1 = FakeBlockingSession::new(true, []);
    session1.set_rx_blocked(true);
    let session2 = FakeBlockingSession::new(false, []);
    session2.set_rx_blocked(true);

    let spawner = StdThreadSpawner::with_rx();
    let (mut ldisc, tty, writer, backend) = new_test_usb_echo_fixture(
        32,
        SequenceProvider::new([session1.clone(), session2.clone()]),
        spawner.clone(),
    );

    tty.open(false).unwrap();
    session1.wait_until_entered_bulk_in(1);

    // Block in-flight chunk (32B), then fill 28/32 bytes of TX FIFO -> 4B free.
    assert_eq!(write_tty_output(&writer, None, &[b'P'; 32]).unwrap(), 32);
    session1.wait_until_entered_bulk_out(1);
    assert_eq!(write_tty_output(&writer, None, &[b'Q'; 28]).unwrap(), 28);

    // G1 RX produces 12-byte echo "g1_partial\r\n": 4 bytes commit to G1,
    // leaving 8 bytes ("artial\r\n") queued under G1's session generation.
    session1.push_rx_action(BulkInAction::Data(b"g1_partial\n".to_vec()));
    session1.wait_until_entered_bulk_in(2);
    assert!(ldisc.drive_once());
    assert_eq!(
        ldisc.echo_queue_len(),
        8,
        "only the uncommitted 8-byte G1 echo suffix must remain queued"
    );

    disconnect_g1_and_reopen_g2(&tty, &backend, &spawner, &session1, &session2);

    // Queue G2 RX before draining so stale G1 suffix sits right ahead of G2 echo.
    session2.push_rx_action(BulkInAction::Data(b"g2_after_partial\n".to_vec()));
    session2.wait_until_entered_bulk_in(2);
    assert!(ldisc.drive_once());
    assert_eq!(ldisc.echo_queue_len(), 0);
    assert_eq!(staged_user_write(&tty, b"USER2").unwrap(), 5);

    let expected = b"g2_after_partial\r\nUSER2";
    session2.wait_until_sent_len(expected.len());
    writer.drain().unwrap();
    assert_eq!(session2.sent(), expected);

    shutdown_rx_worker(&session2, &spawner);
}

/// Echo case 3 (taken chunk before backend enqueue): `EchoQueue::drain_available`
/// copies G1's head chunk and releases the queue lock, then hits a deterministic
/// barrier BEFORE calling `writer.try_write_echo`. While paused, G1 disconnects,
/// G2 opens, and G2's own echo segment is queued behind G1's segment. Releasing
/// the barrier must reject G1's chunk, drop ONLY G1's segment without blocking
/// or deleting G2's segment, and send G2's echo and user write once.
#[test]
fn usb_echo_taken_chunk_barrier_across_reconnect_drops_only_g1_and_keeps_g2() {
    let session1 = FakeBlockingSession::new(true, []);
    session1.set_rx_blocked(true);
    let session2 = FakeBlockingSession::new(false, []);
    session2.set_rx_blocked(true);

    let spawner = StdThreadSpawner::with_rx();
    let (mut ldisc, tty, writer, backend) = new_test_usb_echo_fixture(
        32,
        SequenceProvider::new([session1.clone(), session2.clone()]),
        spawner.clone(),
    );

    tty.open(false).unwrap();
    let gen1 = backend.current_session_gen_for_test();
    session1.wait_until_entered_bulk_in(1);

    // Stage G1 input into EchoQueue without draining yet (simulating full TX
    // when input arrived, followed by drain picking up the chunk).
    session1.push_rx_action(BulkInAction::Data(b"g1_inflight\n".to_vec()));
    session1.wait_until_entered_bulk_in(2);
    assert!(ldisc.drain_input_only());
    assert_eq!(ldisc.echo_queue_len(), b"g1_inflight\r\n".len());

    // Pause the echo drain thread AFTER taking the G1 chunk out of EchoQueue
    // and releasing the queue lock, right BEFORE `try_write_echo`.
    let echo = ldisc.echo_handle();
    let gen2_holder = Arc::new(std::sync::Mutex::new(0u64));
    let tty_bg = tty.clone();
    let backend_bg = backend.clone();
    let spawner_bg = spawner.clone();
    let s1_bg = session1.clone();
    let s2_bg = session2.clone();
    let gen2_bg = gen2_holder.clone();

    let (tx_g2_ready, rx_g2_ready) = std::sync::mpsc::channel();
    let (tx_enqueued, rx_enqueued) = std::sync::mpsc::channel();

    let hook_gate_enter = TestGate::new();
    let hook_gate_exit = TestGate::new();
    let hook_enter = hook_gate_enter.clone();
    let hook_exit = hook_gate_exit.clone();
    echo.set_before_echo_submit_hook(Some(Box::new(move |session, chunk| {
        assert_eq!(session, TxWriteSession::pinned(gen1));
        assert_eq!(chunk, b"g1_inflight\r\n");
        hook_enter.signal_arrived();
        hook_exit.wait_released();
    })));

    let coord = thread::spawn(move || {
        hook_gate_enter.wait_arrived("echo drain must reach pre-submit barrier with G1 chunk");
        let gen2 = disconnect_g1_and_reopen_g2(&tty_bg, &backend_bg, &spawner_bg, &s1_bg, &s2_bg);
        *gen2_bg.lock().unwrap() = gen2;
        tx_g2_ready.send(gen2).unwrap();
        rx_enqueued.recv().unwrap();
        hook_gate_exit.release();
    });

    // Run `drain_echo_only` on a background thread while the main thread
    // enqueues G2's echo segment right behind the paused G1 segment.
    let echo_drain = echo.clone();
    let drain_thr = thread::spawn(move || assert!(echo_drain.drain_echo_only()));
    let gen2 = rx_g2_ready.recv().unwrap();
    echo.enqueue_echo(TxWriteSession::pinned(gen2), b"g2_queued\r\n");
    tx_enqueued.send(()).unwrap();
    drain_thr.join().unwrap();
    coord.join().unwrap();

    assert_eq!(ldisc.echo_queue_len(), 0);

    // Also verify real G2 RX echo + G2 user write both succeed once.
    session2.push_rx_action(BulkInAction::Data(b"g2_rx\n".to_vec()));
    session2.wait_until_entered_bulk_in(2);
    assert!(ldisc.drive_once());
    assert_eq!(staged_user_write(&tty, b"G2_U").unwrap(), 4);

    let expected = b"g2_queued\r\ng2_rx\r\nG2_U";
    session2.wait_until_sent_len(expected.len());
    writer.drain().unwrap();
    assert_eq!(session2.sent(), expected);

    // Verify concurrent discard_pending() while a chunk is in flight never
    // deletes a newer segment enqueued after the discard.
    let gen2 = *gen2_holder.lock().unwrap();
    echo.enqueue_echo(TxWriteSession::pinned(gen2), b"OLD_SEG");
    let d_enter = TestGate::new();
    let d_exit = TestGate::new();
    let d_enter_h = d_enter.clone();
    let d_exit_h = d_exit.clone();
    echo.set_before_echo_submit_hook(Some(Box::new(move |_, _| {
        d_enter_h.signal_arrived();
        d_exit_h.wait_released();
    })));
    let echo_drain2 = echo.clone();
    let drain_thr2 = thread::spawn(move || assert!(echo_drain2.drain_echo_only()));
    d_enter.wait_arrived("second pre-submit barrier");
    echo.discard_pending_echo();
    echo.enqueue_echo(TxWriteSession::pinned(gen2), b"NEW_AFTER_DISCARD");
    d_exit.release();
    drain_thr2.join().unwrap();
    assert_eq!(ldisc.echo_queue_len(), 0);
    let expected_all = b"g2_queued\r\ng2_rx\r\nG2_UOLD_SEGNEW_AFTER_DISCARD";
    session2.wait_until_sent_len(expected_all.len());
    writer.drain().unwrap();
    assert_eq!(session2.sent(), expected_all);

    shutdown_rx_worker(&session2, &spawner);
}

/// Echo case 4 (RX staged in `InputReader::read_buf[read_range]` before
/// generation switch): `InputReader` pops a batch from G1's RX queue into
/// `read_buf` while `buf_tx` is nearly full, consuming only the first bytes and
/// leaving the rest in `read_range` tagged with G1. After G1 disconnects and G2
/// reopens, draining `buf_rx` lets `InputReader` finish the staged `read_range`;
/// its generated echo inherits G1 and is rejected before reaching G2.
#[test]
fn usb_echo_staged_rx_read_range_keeps_g1_generation_across_reconnect() {
    let session1 = FakeBlockingSession::new(false, []);
    session1.set_rx_blocked(true);
    let session2 = FakeBlockingSession::new(false, []);
    session2.set_rx_blocked(true);

    let spawner = StdThreadSpawner::with_rx();
    let (mut ldisc, tty, writer, backend) = new_test_usb_echo_fixture(
        256,
        SequenceProvider::new([session1.clone(), session2.clone()]),
        spawner.clone(),
    );

    // Switch to non-canonical mode with ECHO enabled so each byte pushes
    // directly into `buf_tx` and fills it deterministically mid-batch.
    let noncanon_echo = crate::pseudofs::dev::tty::terminal::termios::Termios2::default_b115200()
        .with_canonical(false);
    assert!(noncanon_echo.echo());
    *tty.terminal.termios.lock_irqsave() = Arc::new(noncanon_echo);

    tty.open(false).unwrap();
    session1.wait_until_entered_bulk_in(1);

    // Leave exactly 3 bytes free in `buf_tx` so a 10-byte G1 RX batch consumes
    // 3 bytes ("ABC") and leaves 7 bytes ("DEFGHIJ") staged in `read_range`.
    ldisc.fill_rx_ring_leaving(3);
    session1.push_rx_action(BulkInAction::Data(b"ABCDEFGHIJ".to_vec()));
    session1.wait_until_entered_bulk_in(2);

    assert!(ldisc.drive_once());
    assert_eq!(
        ldisc.staged_rx_len(),
        7,
        "remaining 7 bytes of G1 RX batch must stay staged in InputReader::read_range"
    );
    session1.wait_until_sent_len(3);
    writer.drain().unwrap();
    assert_eq!(session1.sent(), b"ABC");

    // Disconnect G1 and reopen G2 while "DEFGHIJ" is still staged in `read_range`.
    disconnect_g1_and_reopen_g2(&tty, &backend, &spawner, &session1, &session2);

    // Drain `buf_rx` so `InputReader` resumes processing the staged G1 slice.
    let _ = ldisc.drain_rx_ring();
    assert!(ldisc.drive_once());
    assert_eq!(ldisc.staged_rx_len(), 0);
    assert_eq!(ldisc.echo_queue_len(), 0);
    assert!(
        session2.sent().is_empty(),
        "echo from G1 staged read_range must never leak into G2, got {:?}",
        session2.sent()
    );

    // Now G2 receives fresh RX input and a user write: both reach G2 once.
    session2.push_rx_action(BulkInAction::Data(b"g2_live".to_vec()));
    session2.wait_until_entered_bulk_in(2);
    assert!(ldisc.drive_once());
    assert_eq!(staged_user_write(&tty, b"_DONE").unwrap(), 5);

    let expected = b"g2_live_DONE";
    session2.wait_until_sent_len(expected.len());
    writer.drain().unwrap();
    assert_eq!(session2.sent(), expected);

    shutdown_rx_worker(&session2, &spawner);
}

/// Echo case 5 (same-generation backpressure relieved): under a single active
/// generation G1, echo hits TX backpressure (partial submit + queued suffix);
/// once hardware drains and wakes OUT, the remaining suffix is delivered to G1
/// in exact order exactly once.
#[test]
fn usb_echo_same_generation_backpressure_delivers_suffix_in_order_once() {
    let session1 = FakeBlockingSession::new(true, []);
    session1.set_rx_blocked(true);

    let spawner = StdThreadSpawner::with_rx();
    let (mut ldisc, tty, writer, _backend) = new_test_usb_echo_fixture(
        32,
        SequenceProvider::new([session1.clone()]),
        spawner.clone(),
    );

    tty.open(false).unwrap();
    session1.wait_until_entered_bulk_in(1);

    // Occupy in-flight (32B) and 28/32B of FIFO -> 4 bytes free.
    assert_eq!(write_tty_output(&writer, None, &[b'A'; 32]).unwrap(), 32);
    session1.wait_until_entered_bulk_out(1);
    assert_eq!(write_tty_output(&writer, None, &[b'B'; 28]).unwrap(), 28);

    // RX produces 14-byte echo "hello_world!\r\n": 4B commit now, 10B queued.
    session1.push_rx_action(BulkInAction::Data(b"hello_world!\n".to_vec()));
    session1.wait_until_entered_bulk_in(2);
    assert!(ldisc.drive_once());
    assert_eq!(ldisc.echo_queue_len(), 10);

    let out_source = writer.tx_poll_source().unwrap();
    let out_woke = FlagWaker::new();
    let out_waker = core::task::Waker::from(out_woke.clone());
    let mut out_reg = PollRegistrar::<SharedObserver>::new(&out_waker);
    unsafe { out_reg.register(out_source.as_ref(), IoEvents::OUT) };

    // Release hardware: TX drains, wakes OUT, and driving ldisc sends the exact
    // remaining suffix once in order.
    session1.set_blocked(false);
    session1.wait_until_sent_len(64);
    assert!(out_woke.is_set(), "draining G1 TX must wake OUT for echo");

    assert!(ldisc.drive_once());
    assert_eq!(ldisc.echo_queue_len(), 0);
    writer.drain().unwrap();

    let mut expected = alloc::vec![b'A'; 32];
    expected.extend_from_slice(&[b'B'; 28]);
    expected.extend_from_slice(b"hello_world!\r\n");
    assert_eq!(session1.sent(), expected);

    shutdown_rx_worker(&session1, &spawner);
}
