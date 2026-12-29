//! USB serial TX backpressure, short transfers, fault reporting, drain, flush,
//! and termios reconfigure serialization tests.

use alloc::{sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use std::thread;

use ax_fs_ng::file::{StagedWritePolicy, write_staged};
use axfs_ng_vfs::VfsError;
use axpoll::{IoEvents, PollRegistrar, SharedObserver};

use super::fixture::{
    BulkOutAction, FakeBlockingSession, FlagWaker, SequenceProvider, SliceSrc, StdThreadSpawner,
    wait_until,
};
use crate::{
    StarryError,
    pseudofs::dev::tty::{
        terminal::{
            ldisc::{TtyWrite, write_tty_output},
            termios::Termios2,
        },
        usb_serial::{USB_SERIAL_TX_CHUNK, new_test_usb_serial_writer},
    },
};

#[test]
fn usb_nonblocking_submit_never_waits_on_bulk_out_and_full_fifo_returns_wouldblock() {
    let session = FakeBlockingSession::new(true, []);
    let provider = SequenceProvider::new([session.clone()]);
    let spawner = StdThreadSpawner::new();
    let (writer, backend) = new_test_usb_serial_writer(512, provider, spawner);
    writer.open().unwrap();

    let chunk0 = alloc::vec![b'0'; 256];
    assert_eq!(write_tty_output(&writer, None, &chunk0).unwrap(), 256);
    session.wait_until_entered_bulk_out(1);
    assert!(backend.has_in_flight_for_test());

    let chunk1 = alloc::vec![b'1'; 256];
    let chunk2 = alloc::vec![b'2'; 256];
    assert_eq!(write_tty_output(&writer, None, &chunk1).unwrap(), 256);
    assert_eq!(write_tty_output(&writer, None, &chunk2).unwrap(), 256);
    assert!(!writer.poll_write());
    assert!(matches!(
        write_tty_output(&writer, None, b"overflow"),
        Err(StarryError::WouldBlock)
    ));

    session.set_blocked(false);
    session.wait_until_sent_len(768);
    writer.drain().unwrap();
    let sent = session.sent();
    assert_eq!(sent.len(), 768);
    assert_eq!(&sent[0..256], &chunk0[..]);
    assert_eq!(&sent[256..512], &chunk1[..]);
    assert_eq!(&sent[512..768], &chunk2[..]);
}

#[test]
fn usb_short_transfer_resumes_offset_without_duplication() {
    let session = FakeBlockingSession::new(
        false,
        [
            BulkOutAction::Short(64),
            BulkOutAction::Short(100),
            BulkOutAction::CompleteAll,
        ],
    );
    let provider = SequenceProvider::new([session.clone()]);
    let (writer, _backend) = new_test_usb_serial_writer(512, provider, StdThreadSpawner::new());
    writer.open().unwrap();

    let payload: Vec<u8> = (0u8..=255).collect();
    assert_eq!(write_tty_output(&writer, None, &payload).unwrap(), 256);
    writer.drain().unwrap();
    assert_eq!(session.sent(), payload);
    assert_eq!(session.bulk_out_calls(), 3);
}

#[test]
fn usb_fail_after_two_256b_chunks_preserves_accepted_count_and_wakes_all_waiters() {
    let session = FakeBlockingSession::new(
        true,
        [
            BulkOutAction::CompleteAll,
            BulkOutAction::CompleteAll,
            BulkOutAction::Error(VfsError::Io),
        ],
    );
    let provider = SequenceProvider::new([session.clone()]);
    let (writer, _backend) = new_test_usb_serial_writer(2048, provider, StdThreadSpawner::new());
    writer.open().unwrap();

    let tx_source = writer.tx_poll_source().unwrap();
    let obs1 = FlagWaker::new();
    let obs2 = FlagWaker::new();
    let w1 = core::task::Waker::from(obs1.clone());
    let w2 = core::task::Waker::from(obs2.clone());
    let mut r1 = PollRegistrar::<SharedObserver>::new(&w1);
    let mut r2 = PollRegistrar::<SharedObserver>::new(&w2);
    unsafe {
        r1.register(
            tx_source.as_ref(),
            IoEvents::OUT | IoEvents::ERR | IoEvents::HUP,
        );
        r2.register(
            tx_source.as_ref(),
            IoEvents::OUT | IoEvents::ERR | IoEvents::HUP,
        );
    }

    let payload: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
    let mut src = SliceSrc {
        bytes: &payload,
        pos: 0,
    };
    let mut scratch = alloc::vec![0u8; 512];
    let accepted = write_staged(
        &mut src,
        &mut scratch,
        StagedWritePolicy::StreamProgressFirst { nonblocking: false },
        |slice| write_tty_output(&writer, None, slice),
    )
    .unwrap();
    assert_eq!(accepted, 1024);

    session.set_blocked(false);
    wait_until(|| writer.tx_faulted(), "fault must be published");

    assert_eq!(session.sent(), &payload[..512]);
    assert!(!writer.poll_write());
    assert!(obs1.is_set());
    assert!(obs2.is_set());
    assert!(matches!(
        write_tty_output(&writer, None, b""),
        Err(StarryError::Io)
    ));
    assert!(matches!(
        write_tty_output(&writer, None, b"more"),
        Err(StarryError::Io)
    ));
    assert!(matches!(writer.drain(), Err(StarryError::Io)));
}

#[test]
fn usb_zero_transfer_triggers_fault_and_wakes_all_waiters() {
    let session = FakeBlockingSession::new(false, [BulkOutAction::Zero]);
    let provider = SequenceProvider::new([session]);
    let (writer, _backend) = new_test_usb_serial_writer(512, provider, StdThreadSpawner::new());
    writer.open().unwrap();

    let tx_source = writer.tx_poll_source().unwrap();
    let obs = FlagWaker::new();
    let w = core::task::Waker::from(obs.clone());
    let mut reg = PollRegistrar::<SharedObserver>::new(&w);
    unsafe {
        reg.register(
            tx_source.as_ref(),
            IoEvents::OUT | IoEvents::ERR | IoEvents::HUP,
        );
    }

    assert_eq!(write_tty_output(&writer, None, b"hello").unwrap(), 5);
    wait_until(|| writer.tx_faulted(), "zero transfer must publish fault");
    assert!(obs.is_set());
    assert!(writer.drain().is_err());
    assert!(write_tty_output(&writer, None, b"x").is_err());
}

#[test]
fn usb_concurrent_enqueue_during_worker_exit_never_strands_bytes() {
    let session = FakeBlockingSession::new(false, []);
    let provider = SequenceProvider::new([session.clone()]);
    let (writer, backend) = new_test_usb_serial_writer(4096, provider, StdThreadSpawner::new());
    writer.open().unwrap();

    let mut expected = Vec::new();
    for round in 0..200u16 {
        let chunk = [(round & 0xff) as u8, ((round >> 8) & 0xff) as u8, b'X'];
        expected.extend_from_slice(&chunk);
        assert_eq!(
            write_tty_output(&writer, None, &chunk).unwrap(),
            chunk.len()
        );
        if round % 7 == 0 {
            thread::yield_now();
        }
    }
    session.wait_until_sent_len(expected.len());
    writer.drain().unwrap();
    assert_eq!(backend.tx_queue_len_for_test(), 0);
    assert_eq!(session.sent(), expected);
}

#[test]
fn usb_drain_waits_for_in_flight_chunk_on_success_and_error() {
    let session_ok = FakeBlockingSession::new(true, []);
    let (writer_ok, backend_ok) = new_test_usb_serial_writer(
        512,
        SequenceProvider::new([session_ok.clone()]),
        StdThreadSpawner::new(),
    );
    writer_ok.open().unwrap();
    assert_eq!(write_tty_output(&writer_ok, None, b"INFLIGHT").unwrap(), 8);
    session_ok.wait_until_entered_bulk_out(1);
    assert_eq!(backend_ok.tx_queue_len_for_test(), 0);
    assert!(backend_ok.has_in_flight_for_test());

    let drain_done = Arc::new(AtomicBool::new(false));
    let drain_done_bg = drain_done.clone();
    let writer_bg = writer_ok.clone();
    let handle = thread::spawn(move || {
        let res = writer_bg.drain();
        drain_done_bg.store(true, Ordering::Release);
        res
    });

    thread::sleep(Duration::from_millis(40));
    assert!(
        !drain_done.load(Ordering::Acquire),
        "drain() must wait for in-flight bulk_out even when tx_queue is empty"
    );
    session_ok.set_blocked(false);
    handle.join().unwrap().unwrap();
    assert_eq!(session_ok.sent(), b"INFLIGHT");

    let session_err = FakeBlockingSession::new(true, [BulkOutAction::Error(VfsError::Io)]);
    let (writer_err, _backend_err) = new_test_usb_serial_writer(
        512,
        SequenceProvider::new([session_err.clone()]),
        StdThreadSpawner::new(),
    );
    writer_err.open().unwrap();
    assert_eq!(write_tty_output(&writer_err, None, b"FAILME").unwrap(), 6);
    session_err.wait_until_entered_bulk_out(1);
    let w_err_bg = writer_err.clone();
    let err_handle = thread::spawn(move || w_err_bg.drain());
    thread::sleep(Duration::from_millis(20));
    session_err.set_blocked(false);
    assert!(matches!(err_handle.join().unwrap(), Err(StarryError::Io)));
}

#[test]
fn usb_flush_and_reconfigure_serialize_with_in_flight_and_pause_queue() {
    let session = FakeBlockingSession::new(true, []);
    let (writer, backend) = new_test_usb_serial_writer(
        1024,
        SequenceProvider::new([session.clone()]),
        StdThreadSpawner::new(),
    );
    writer.open().unwrap();

    let inflight = alloc::vec![b'I'; USB_SERIAL_TX_CHUNK];
    let queued_tail = alloc::vec![b'Q'; 128];
    assert_eq!(
        write_tty_output(&writer, None, &inflight).unwrap(),
        USB_SERIAL_TX_CHUNK
    );
    session.wait_until_entered_bulk_out(1);
    assert_eq!(write_tty_output(&writer, None, &queued_tail).unwrap(), 128);

    let w_flush = writer.clone();
    let flush_thread = thread::spawn(move || w_flush.discard_output());
    wait_until(|| !writer.poll_write(), "flush must pause new submissions");
    assert!(matches!(
        write_tty_output(&writer, None, b"PAUSED"),
        Err(StarryError::WouldBlock)
    ));
    session.set_blocked(false);
    flush_thread.join().unwrap().unwrap();
    assert_eq!(backend.tx_queue_len_for_test(), 0);
    assert_eq!(session.sent(), inflight);

    session.set_blocked(true);
    assert_eq!(
        write_tty_output(&writer, None, b"BEFORE_BAUD").unwrap(),
        11
    );
    session.wait_until_entered_bulk_out(2);

    let old = Termios2::default_b115200();
    let new = Termios2::default_with_baudrate(230_400);
    let published = Arc::new(AtomicBool::new(false));
    let published_bg = published.clone();
    let w_reconf = writer.clone();
    let reconf_thread = thread::spawn(move || {
        w_reconf.update_termios(&old, &new, true, &mut || {
            published_bg.store(true, Ordering::Release);
        })
    });

    wait_until(
        || !writer.poll_write(),
        "update_termios must pause new submissions",
    );
    assert!(matches!(
        write_tty_output(&writer, None, b"BLOCKED_BY_RECONF"),
        Err(StarryError::WouldBlock)
    ));
    let tx_source = writer.tx_poll_source().unwrap();
    let resume_obs = FlagWaker::new();
    let resume_w = core::task::Waker::from(resume_obs.clone());
    let mut resume_reg = PollRegistrar::<SharedObserver>::new(&resume_w);
    unsafe { resume_reg.register(tx_source.as_ref(), IoEvents::OUT) };

    session.set_blocked(false);
    reconf_thread.join().unwrap().unwrap();
    assert!(published.load(Ordering::Acquire));
    assert!(resume_obs.is_set());
    assert_eq!(session.baud_updates(), alloc::vec![230_400]);
    assert!(session.sent().ends_with(b"BEFORE_BAUD"));
    assert!(writer.poll_write());
    assert_eq!(write_tty_output(&writer, None, b"AFTER_BAUD").unwrap(), 10);
    writer.drain().unwrap();
    assert!(session.sent().ends_with(b"AFTER_BAUD"));
}
