use core::sync::atomic::AtomicU64;

use crate::{
    IVC_MESSAGE_HEADER_SIZE, IVC_RING_CAPACITY, IVC_SLOT_FRAGMENT_CAPACITY, IVC_SLOT_SIZE,
    IvcMessageError, IvcMessageReceiver, IvcMessageSender, IvcPeerEventWaiter, IvcRegion,
    record_peer_event, region::new_region_for_test,
};

const CHANNEL_KEY: usize = 0x4956_4301;
const PUBLISHER_VM_ID: usize = 1;

#[test]
fn message_boundaries_cover_empty_single_and_multi_slot_payloads() {
    let fragment = IVC_SLOT_FRAGMENT_CAPACITY;
    let ring_payload = fragment * IVC_RING_CAPACITY;
    for length in [
        0,
        1,
        fragment - 1,
        fragment,
        fragment + 1,
        ring_payload,
        ring_payload + 1,
    ] {
        let payload: std::vec::Vec<u8> = (0..length).map(|index| index as u8).collect();
        let received = transfer_one_message(&payload);
        assert_eq!(received, payload, "length {length}");
    }
}

#[test]
fn a_message_larger_than_the_ring_streams_across_many_wraps() {
    let payload: std::vec::Vec<u8> = (0..1024 * 1024)
        .map(|index| (index as u8).wrapping_mul(31))
        .collect();

    let received = transfer_one_message(&payload);

    assert_eq!(received, payload);
}

#[test]
fn exact_fragment_multiples_publish_last_without_an_extra_slot() {
    let region = initialized_region();
    let (mut sender, _publisher_receiver) = unsafe { region.publisher_endpoints() }.into_parts();
    let (_subscriber_sender, mut receiver) = unsafe { region.subscriber_endpoints() }.into_parts();
    let payload = [0x5a; IVC_SLOT_FRAGMENT_CAPACITY * 2];

    sender.start_message(payload.len() as u64).unwrap();
    let sent = sender.try_write(&payload).unwrap();
    assert_eq!(sent.published_slots(), 2);
    assert!(sent.is_complete());

    let mut output = [0u8; IVC_SLOT_FRAGMENT_CAPACITY * 2];
    let received = receiver.try_read(&mut output).unwrap();
    assert_eq!(received.consumed_slots(), 2);
    assert!(received.is_complete());
    assert_eq!(output, payload);
}

#[test]
fn receive_does_not_consume_fragment_when_output_is_too_small() {
    let region = initialized_region();
    let (mut sender, _publisher_receiver) = unsafe { region.publisher_endpoints() }.into_parts();
    let (_subscriber_sender, mut receiver) = unsafe { region.subscriber_endpoints() }.into_parts();
    let expected = [0x5a; IVC_SLOT_FRAGMENT_CAPACITY + 8];

    sender.start_message(expected.len() as u64).unwrap();
    assert!(sender.try_write(&expected).unwrap().is_complete());

    let mut undersized = [0u8; 8];
    assert_eq!(
        receiver.try_read(&mut undersized),
        Err(IvcMessageError::BufferTooSmall {
            required: IVC_SLOT_FRAGMENT_CAPACITY,
            provided: undersized.len(),
        })
    );

    let meta = receiver.peek_message_meta().unwrap().unwrap();
    assert_eq!(meta.len(), expected.len() as u64);
    let mut output = [0u8; IVC_SLOT_FRAGMENT_CAPACITY];
    let first = receiver.try_read(&mut output).unwrap();
    assert_eq!(first.written(), IVC_SLOT_FRAGMENT_CAPACITY);
    assert!(!first.is_complete());
    assert_eq!(output, expected[..IVC_SLOT_FRAGMENT_CAPACITY]);

    let last = receiver.try_read(&mut output).unwrap();
    assert_eq!(last.written(), 8);
    assert!(last.is_complete());
    assert_eq!(&output[..8], &expected[IVC_SLOT_FRAGMENT_CAPACITY..]);
}

#[test]
fn sender_inline_path_zero_fills_the_unused_slot_bytes() {
    use crate::{
        endpoint::{IvcSlotConsumer, IvcSlotProducer},
        ring::{IvcRingDirection, new_ring_for_test},
    };

    let ring = new_ring_for_test();
    ring.initialize(IvcRingDirection::PublisherToSubscriber);
    let mut raw_producer = IvcSlotProducer::new(&ring);
    raw_producer.try_push_slot(&[0xff; IVC_SLOT_SIZE]).unwrap();
    let mut raw_consumer = IvcSlotConsumer::new(&ring);
    let mut stale = [0u8; IVC_SLOT_SIZE];
    assert!(raw_consumer.try_peek_slot(&mut stale).unwrap());
    assert_eq!(stale, [0xff; IVC_SLOT_SIZE]);
    raw_consumer.pop_slot().unwrap();
    drop(raw_producer);

    let mut sender = IvcMessageSender::new(IvcSlotProducer::new(&ring));
    sender.start_message(3).unwrap();
    assert!(sender.try_write(b"abc").unwrap().is_complete());

    let mut slot = [0u8; IVC_SLOT_SIZE];
    assert!(raw_consumer.try_peek_slot(&mut slot).unwrap());
    assert_eq!(
        &slot[IVC_MESSAGE_HEADER_SIZE..IVC_MESSAGE_HEADER_SIZE + 3],
        b"abc"
    );
    assert!(
        slot[IVC_MESSAGE_HEADER_SIZE + 3..]
            .iter()
            .all(|byte| *byte == 0)
    );
}

#[test]
fn sender_accepts_input_in_multiple_calls_and_rejects_excess_input() {
    let region = initialized_region();
    let (mut sender, _publisher_receiver) = unsafe { region.publisher_endpoints() }.into_parts();
    let (_subscriber_sender, mut receiver) = unsafe { region.subscriber_endpoints() }.into_parts();

    sender.start_message(5).unwrap();
    assert_eq!(
        sender.try_write(b"abcdef"),
        Err(IvcMessageError::InputExceedsRemaining {
            remaining: 5,
            provided: 6,
        })
    );
    assert_eq!(sender.try_write(b"ab").unwrap().consumed(), 2);
    assert!(sender.try_write(b"cde").unwrap().is_complete());

    let mut output = [0u8; IVC_SLOT_FRAGMENT_CAPACITY];
    let received = receiver.try_read(&mut output).unwrap();
    assert!(received.is_complete());
    assert_eq!(&output[..received.written()], b"abcde");
}

#[test]
fn abort_terminates_a_partial_message_and_allows_the_next_message() {
    let region = initialized_region();
    let (mut sender, _publisher_receiver) = unsafe { region.publisher_endpoints() }.into_parts();
    let (_subscriber_sender, mut receiver) = unsafe { region.subscriber_endpoints() }.into_parts();

    sender.start_message(80).unwrap();
    sender.try_write(&[0x11; 40]).unwrap();
    sender.try_abort().unwrap();

    let mut output = [0u8; 80];
    let partial = receiver.try_read(&mut output).unwrap();
    assert_eq!(partial.written(), 40);
    assert!(!partial.is_complete());
    assert!(receiver.complete_message_available().unwrap());
    assert_eq!(
        receiver.try_read(&mut output),
        Err(IvcMessageError::TransferAborted)
    );

    sender.start_message(2).unwrap();
    assert!(sender.try_write(b"ok").unwrap().is_complete());
    let received = receiver.try_read(&mut output).unwrap();
    assert!(received.is_complete());
    assert_eq!(&output[..received.written()], b"ok");
}

#[test]
fn malformed_frame_is_reported_and_not_silently_consumed() {
    use crate::{
        endpoint::{IvcSlotConsumer, IvcSlotProducer},
        ring::{IvcRingDirection, new_ring_for_test},
    };

    let ring = new_ring_for_test();
    ring.initialize(IvcRingDirection::PublisherToSubscriber);
    let mut raw_producer = IvcSlotProducer::new(&ring);
    let mut receiver = IvcMessageReceiver::new(IvcSlotConsumer::new(&ring));
    let slot = [0u8; IVC_SLOT_SIZE];
    raw_producer.try_push_slot(&slot).unwrap();

    let expected = IvcMessageError::UnsupportedVersion { version: 0 };
    assert!(receiver.can_receive());
    assert_eq!(receiver.complete_message_available(), Err(expected));
    assert_eq!(receiver.try_discard(), Err(expected));
    assert_eq!(raw_producer.available_slots(), Ok(IVC_RING_CAPACITY - 1));
    assert_eq!(receiver.peek_message_meta(), Err(expected));
    assert!(receiver.can_receive());
}

#[test]
fn oversized_fragment_header_is_rejected_without_advancing_the_ring_head() {
    use crate::{
        endpoint::{IvcSlotConsumer, IvcSlotProducer},
        ring::{IvcRingDirection, new_ring_for_test},
    };

    let ring = new_ring_for_test();
    ring.initialize(IvcRingDirection::PublisherToSubscriber);
    let mut raw_producer = IvcSlotProducer::new(&ring);
    let mut receiver = IvcMessageReceiver::new(IvcSlotConsumer::new(&ring));
    let mut slot = [0u8; IVC_SLOT_SIZE];
    slot[0] = 1;
    slot[1] = 0b11;
    slot[2..4].copy_from_slice(&(IVC_MESSAGE_HEADER_SIZE as u16).to_le_bytes());
    slot[4..8].copy_from_slice(&((IVC_SLOT_FRAGMENT_CAPACITY + 1) as u32).to_le_bytes());
    slot[8..16].copy_from_slice(&1u64.to_le_bytes());
    slot[16..24].copy_from_slice(&1u64.to_le_bytes());
    raw_producer.try_push_slot(&slot).unwrap();

    let expected = IvcMessageError::FragmentTooLarge {
        length: IVC_SLOT_FRAGMENT_CAPACITY + 1,
        capacity: IVC_SLOT_FRAGMENT_CAPACITY,
    };
    assert_eq!(receiver.complete_message_available(), Err(expected));
    assert_eq!(receiver.try_discard(), Err(expected));
    assert_eq!(raw_producer.available_slots(), Ok(IVC_RING_CAPACITY - 1));
    assert_eq!(receiver.peek_message_meta(), Err(expected));
}

#[test]
fn opposite_ring_directions_deliver_independent_messages() {
    let region = initialized_region();
    let (mut publisher_sender, mut publisher_receiver) =
        unsafe { region.publisher_endpoints() }.into_parts();
    let (mut subscriber_sender, mut subscriber_receiver) =
        unsafe { region.subscriber_endpoints() }.into_parts();

    publisher_sender.start_message(7).unwrap();
    subscriber_sender.start_message(10).unwrap();
    assert!(
        publisher_sender
            .try_write(b"request")
            .unwrap()
            .is_complete()
    );
    assert!(
        subscriber_sender
            .try_write(b"reply-data")
            .unwrap()
            .is_complete()
    );

    let mut output = [0u8; IVC_SLOT_FRAGMENT_CAPACITY];
    let reply = publisher_receiver.try_read(&mut output).unwrap();
    assert_eq!(&output[..reply.written()], b"reply-data");
    let request = subscriber_receiver.try_read(&mut output).unwrap();
    assert_eq!(&output[..request.written()], b"request");
}

#[test]
fn peer_event_waiter_observes_recorded_irq_events_once() {
    let counter = AtomicU64::new(0);
    let waiter = IvcPeerEventWaiter::new(true, &counter);

    assert!(!waiter.observe_peer_event());
    record_peer_event(&counter);
    assert!(waiter.observe_peer_event());
    assert!(!waiter.observe_peer_event());
}

#[test]
fn spsc_message_endpoints_deliver_all_messages_across_threads() {
    use std::{boxed::Box, thread};

    const MESSAGES: u64 = 100_000;

    let region = Box::leak(Box::new(new_region(PUBLISHER_VM_ID, CHANNEL_KEY)));
    // SAFETY: this test-private region has not been shared and has no endpoints
    // attached while it is initialized.
    unsafe { region.initialize() };
    let region: &'static IvcRegion = region;
    let (mut sender, _publisher_receiver) = unsafe { region.publisher_endpoints() }.into_parts();
    let (_subscriber_sender, mut receiver) = unsafe { region.subscriber_endpoints() }.into_parts();

    let sender_thread = thread::spawn(move || {
        for value in 0..MESSAGES {
            sender.start_message(8).unwrap();
            let payload = value.to_le_bytes();
            while !sender.try_write(&payload).unwrap().is_complete() {
                thread::yield_now();
            }
        }
    });

    let mut expected = 0u64;
    let mut output = [0u8; IVC_SLOT_FRAGMENT_CAPACITY];
    while expected < MESSAGES {
        match receiver.try_read(&mut output) {
            Ok(progress) if progress.is_complete() => {
                let value = u64::from_le_bytes(output[..8].try_into().unwrap());
                assert_eq!(value, expected);
                expected += 1;
            }
            Ok(_) => thread::yield_now(),
            Err(error) => panic!("receive failed: {error:?}"),
        }
    }
    sender_thread.join().expect("sender thread panicked");
}

fn transfer_one_message(payload: &[u8]) -> std::vec::Vec<u8> {
    let region = initialized_region();
    let (mut sender, _publisher_receiver) = unsafe { region.publisher_endpoints() }.into_parts();
    let (_subscriber_sender, mut receiver) = unsafe { region.subscriber_endpoints() }.into_parts();
    assert_eq!(sender.available_slots(), IVC_RING_CAPACITY);
    assert!(!receiver.can_receive());
    assert!(!receiver.complete_message_available().unwrap());
    sender.start_message(payload.len() as u64).unwrap();

    let mut sent = 0;
    let mut send_complete = false;
    let mut receive_complete = false;
    let mut received = std::vec::Vec::with_capacity(payload.len());
    let mut output = [0u8; IVC_SLOT_FRAGMENT_CAPACITY * 4];
    while !send_complete || !receive_complete {
        if !send_complete {
            let progress = sender.try_write(&payload[sent..]).unwrap();
            sent += progress.consumed();
            send_complete = progress.is_complete();
            assert!(receiver.can_receive());
            assert_eq!(
                receiver.complete_message_available(),
                if send_complete {
                    Ok(true)
                } else {
                    Err(IvcMessageError::StreamingRequired)
                }
            );
        }
        if !receive_complete {
            let progress = receiver.try_read(&mut output).unwrap();
            received.extend_from_slice(&output[..progress.written()]);
            receive_complete = progress.is_complete();
        }
    }
    assert_eq!(sent, payload.len());
    assert_eq!(sender.available_slots(), IVC_RING_CAPACITY);
    assert!(!receiver.can_receive());
    assert!(!receiver.complete_message_available().unwrap());
    received
}

fn initialized_region() -> IvcRegion {
    let region = new_region(PUBLISHER_VM_ID, CHANNEL_KEY);
    // SAFETY: this helper returns a fresh private region before any endpoint is
    // attached or the region is shared.
    unsafe { region.initialize() };
    region
}

fn new_region(publisher_id: usize, key: usize) -> IvcRegion {
    new_region_for_test(publisher_id, key)
}
