extern crate alloc;
extern crate ax_std as std;

use alloc::{vec, vec::Vec};

use ax_driver::audio::{Direction, Error, Finish, StreamInfo};

use crate::audio::{
    AudioRig, find_streams, finish, prepare, shared_stereo_config, start, wait_for_group_progress,
};

fn take_virtio_snd() -> AudioRig {
    let mut devices =
        ax_driver::audio::take_rdif_audio_devices().expect("audio registry transfer failed");
    assert_eq!(
        devices.len(),
        1,
        "QEMU must discover one VirtIO Sound device"
    );
    let (device, binding) = devices.pop().unwrap();
    assert_eq!(device.name(), "virtio-snd");
    AudioRig::take(device, &binding)
}

fn stereo_pair(rig: &AudioRig, direction: Direction) -> Vec<StreamInfo> {
    let streams = find_streams(&rig.streams, direction, 2);
    assert_eq!(
        streams[0].group, streams[1].group,
        "same-direction streams must share one physical VirtIO queue group"
    );
    streams
}

fn make_pcm(first: usize, frames: usize, salt: i32) -> Vec<u8> {
    let mut pcm = vec![0; frames * 4];
    for (offset, samples) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let sample = (((first + offset) as i32 * 113 + salt) % 24_001 - 12_000) as i16;
        samples[..2].copy_from_slice(&sample.to_le_bytes());
        samples[2..].copy_from_slice(&sample.wrapping_neg().to_le_bytes());
    }
    pcm
}

fn write_frames(
    rig: &mut AudioRig,
    stream: &StreamInfo,
    run: ax_driver::audio::Run,
    first: usize,
    frames: usize,
    salt: i32,
) {
    let mut accepted = 0;
    while accepted < frames {
        let amount = (frames - accepted).min(256);
        let mut pcm = make_pcm(first + accepted, amount, salt);
        match rig.group_mut(stream.group).write(run, &pcm) {
            Ok(count) if count > 0 => {
                assert!(
                    count as usize <= amount,
                    "driver accepted beyond submitted frames"
                );
                // The interface promises a copy before a successful return.
                pcm.fill(0);
                accepted += count as usize;
            }
            Ok(_) | Err(Error::Again) => rig.wait_and_service(),
            Err(error) => panic!("VirtIO playback submit failed: {error:?}"),
        }
    }
}

fn read_frames(
    rig: &mut AudioRig,
    stream: &StreamInfo,
    run: ax_driver::audio::Run,
    frames: usize,
    config: ax_driver::audio::Config,
) {
    let mut delivered = 0;
    while delivered < frames {
        let amount = (frames - delivered).min(128);
        let bytes = amount * config.frame_bytes().unwrap();
        let mut pcm = vec![0xa5; bytes + 16];
        match rig.group_mut(stream.group).read(run, &mut pcm[..bytes]) {
            Ok(count) if count > 0 => {
                let valid_bytes = count as usize * config.frame_bytes().unwrap();
                assert!(pcm[..valid_bytes].iter().all(|byte| *byte == 0));
                assert!(
                    pcm[valid_bytes..].iter().all(|byte| *byte == 0xa5),
                    "capture modified bytes outside the returned valid frame range"
                );
                delivered += count as usize;
            }
            Ok(_) | Err(Error::Again) => rig.wait_and_service(),
            Err(error) => panic!("VirtIO capture read failed: {error:?}"),
        }
    }
}

pub fn run() {
    let mut rig = take_virtio_snd();
    let playback = stereo_pair(&rig, Direction::Playback);
    let capture = stereo_pair(&rig, Direction::Capture);
    let mut all_streams = playback.clone();
    all_streams.extend(capture.iter().cloned());
    assert_eq!(all_streams.len(), 4);
    let config = shared_stereo_config(&all_streams);
    let period = config.period_frames as usize;
    let capture_after_abort = period * (usize::from(config.periods) + 1);

    let mut playback_runs = Vec::with_capacity(2);
    let mut capture_runs = Vec::with_capacity(2);
    let tx_group = playback[0].group;
    let rx_group = capture[0].group;
    let tx_irq_before = rig.group_irq_count(tx_group);
    let rx_irq_before = rig.group_irq_count(rx_group);
    for stream in &playback {
        playback_runs.push(prepare(&mut rig, stream, config));
    }
    for stream in &capture {
        capture_runs.push(prepare(&mut rig, stream, config));
    }
    for run in &playback_runs[..1] {
        start(&mut rig, *run);
    }
    for run in &capture_runs {
        start(&mut rig, *run);
    }

    // Queue data while prepared, start that stream, then cancel before polling
    // its completion. Its generation must stay independent of the shared TX queue.
    write_frames(&mut rig, &playback[1], playback_runs[1], 0, period, 9001);
    start(&mut rig, playback_runs[1]);
    finish(&mut rig, playback_runs[1], Finish::Abort);

    let playback_one_before = rig
        .progress(playback[0].group, playback_runs[0])
        .unwrap()
        .hw_frames;
    let capture_one_before = rig
        .progress(capture[0].group, capture_runs[0])
        .unwrap()
        .hw_frames;
    let capture_two_before = rig
        .progress(capture[1].group, capture_runs[1])
        .unwrap()
        .hw_frames;
    write_frames(&mut rig, &playback[0], playback_runs[0], 0, period, 101);
    read_frames(
        &mut rig,
        &capture[0],
        capture_runs[0],
        capture_after_abort,
        config,
    );
    read_frames(
        &mut rig,
        &capture[1],
        capture_runs[1],
        capture_after_abort,
        config,
    );
    wait_for_group_progress(
        &mut rig,
        playback[0].group,
        playback_runs[0],
        playback_one_before + period as u64,
    );
    assert!(
        rig.progress(capture[0].group, capture_runs[0])
            .unwrap()
            .hw_frames
            >= capture_one_before + period as u64,
        "capture stream 0 stopped with playback stream 1"
    );
    assert!(
        rig.progress(capture[1].group, capture_runs[1])
            .unwrap()
            .hw_frames
            >= capture_two_before + period as u64,
        "capture stream 1 stopped with playback stream 1"
    );

    let reopened = prepare(&mut rig, &playback[1], config);
    start(&mut rig, reopened);
    playback_runs[1] = reopened;

    // Different lengths and payloads make completion routing observable per run.
    // Every queue operation is driven only after its real group IRQ was published.
    for round in 0..8 {
        if round < 3 {
            write_frames(
                &mut rig,
                &playback[0],
                playback_runs[0],
                period + round * 256,
                256,
                101,
            );
        }
        if round < 6 {
            write_frames(
                &mut rig,
                &playback[1],
                playback_runs[1],
                round * 256,
                256,
                9001,
            );
        }
        if round < 4 {
            read_frames(&mut rig, &capture[0], capture_runs[0], 128, config);
        }
        read_frames(&mut rig, &capture[1], capture_runs[1], 128, config);
    }

    finish(&mut rig, playback_runs[0], Finish::Drain);
    finish(&mut rig, playback_runs[1], Finish::Drain);
    let progress0 = rig.progress(tx_group, playback_runs[0]).unwrap();
    let progress1 = rig.progress(tx_group, playback_runs[1]).unwrap();
    assert_eq!(progress0.hw_frames, period as u64 + 768);
    assert_eq!(progress1.hw_frames, 1536);
    assert!(
        rig.group_irq_count(tx_group) > tx_irq_before,
        "TX progress had no real VirtIO IRQ"
    );
    assert!(
        rig.group_irq_count(rx_group) > rx_irq_before,
        "RX progress had no real VirtIO IRQ"
    );
    for run in capture_runs {
        finish(&mut rig, run, Finish::Abort);
    }
    assert!(
        rig.irq_count() > 0,
        "no VirtIO Sound interrupt was acknowledged"
    );
    std::println!(
        "VirtIO Sound: INTx={} TX IRQ={} RX IRQ={} playback frames=[{}, {}], both capture streams \
         advanced past stop",
        rig.irq_count(),
        rig.group_irq_count(tx_group),
        rig.group_irq_count(rx_group),
        progress0.hw_frames,
        progress1.hw_frames
    );
    rig.shutdown();
    std::println!("VIRTIO_SND_SHARED_IRQ_STREAMS_OK");
}
