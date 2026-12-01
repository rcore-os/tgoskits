extern crate alloc;
extern crate ax_std as std;

use alloc::vec;

use ax_driver::audio::{Config, Direction, Finish, Format, StreamInfo};

#[cfg(driver_case = "hda-duplex")]
use crate::audio::wait_for_group_progress;
use crate::audio::{AudioRig, find_streams, finish, prepare, shared_stereo_config, start};

#[cfg(driver_case = "hda-duplex")]
const CAPTURE_SENTINEL: u8 = 0xa5;

fn take_hda() -> AudioRig {
    let mut devices =
        ax_driver::audio::take_rdif_audio_devices().expect("audio registry transfer failed");
    assert_eq!(devices.len(), 1, "QEMU must discover one audio device");
    let (device, binding) = devices.pop().unwrap();
    assert_eq!(device.name(), "intel-hda");
    AudioRig::take(device, &binding)
}

fn hda_streams(rig: &AudioRig) -> (StreamInfo, StreamInfo) {
    let playback = find_streams(&rig.streams, Direction::Playback, 1)
        .into_iter()
        .next()
        .unwrap();
    let capture = find_streams(&rig.streams, Direction::Capture, 1)
        .into_iter()
        .next()
        .unwrap();
    (playback, capture)
}

fn payload(config: Config, first_frame: usize, frames: usize) -> alloc::vec::Vec<u8> {
    assert_eq!(config.format, Format::S16Le);
    assert_eq!(config.channels, 2);
    let mut pcm = vec![0; frames * 4];
    for (frame, samples) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let index = first_frame + frame;
        let left = ((index * 97) % 20_001) as i16 - 10_000;
        samples[..2].copy_from_slice(&left.to_le_bytes());
        samples[2..].copy_from_slice(&(-left).to_le_bytes());
    }
    pcm
}

fn write_all(
    rig: &mut AudioRig,
    group: ax_driver::audio::GroupId,
    run: ax_driver::audio::Run,
    pcm: &mut [u8],
) {
    let frame_bytes = 4;
    let mut accepted = 0usize;
    while accepted < pcm.len() / frame_bytes {
        let offset = accepted * frame_bytes;
        match rig.group_mut(group).write(run, &pcm[offset..]) {
            Ok(frames) if frames > 0 => accepted += frames as usize,
            Ok(_) | Err(ax_driver::audio::Error::Again) => rig.wait_and_service(),
            Err(error) => panic!("audio write failed: {error:?}"),
        }
    }
    // A successful write owns its copy, so caller memory is immediately reusable.
    pcm.fill(0);
}

#[cfg(driver_case = "intel-hda")]
fn exercise_waveform(rig: &mut AudioRig, stream: StreamInfo) {
    const WAVEFORM_FRAMES: usize = 4096;
    let config = shared_stereo_config(core::slice::from_ref(&stream));
    assert_eq!(config.rate_hz, 48_000);
    let period_frames = config.period_frames as usize;
    assert!(period_frames * usize::from(config.periods) >= WAVEFORM_FRAMES);
    let run = prepare(rig, &stream, config);
    let group = stream.group;

    for first in (0..WAVEFORM_FRAMES).step_by(period_frames) {
        let frames = period_frames.min(WAVEFORM_FRAMES - first);
        let mut pcm = payload(config, first, frames);
        write_all(rig, group, run, &mut pcm);
    }
    let group_irq_before_start = rig.group_irq_count(group);
    start(rig, run);
    finish(rig, run, Finish::Drain);
    assert!(rig.group_irq_count(group) > group_irq_before_start);
    assert_eq!(
        rig.progress(group, run).unwrap().hw_frames,
        4096,
        "drain did not confirm every submitted frame"
    );
    assert!(rig.irq_count() > 0, "no PCI INTx was acknowledged");
    std::println!(
        "HDA playback: INTx={} stream_irq={} hw_frames=4096 drained",
        rig.irq_count(),
        rig.group_irq_count(group)
    );
}

#[cfg(driver_case = "hda-duplex")]
fn configure_and_start(
    rig: &mut AudioRig,
    stream: &StreamInfo,
    config: Config,
) -> ax_driver::audio::Run {
    let run = prepare(rig, stream, config);
    start(rig, run);
    run
}

#[cfg(driver_case = "hda-duplex")]
fn read_silence(
    rig: &mut AudioRig,
    group: ax_driver::audio::GroupId,
    run: ax_driver::audio::Run,
    frames: usize,
    config: Config,
) -> usize {
    let mut completed = 0;
    while completed < frames {
        let requested = (frames - completed).min(config.period_frames as usize / 2);
        let valid_bytes = requested * config.frame_bytes().unwrap();
        let mut pcm = vec![CAPTURE_SENTINEL; valid_bytes + 16];
        match rig.group_mut(group).read(run, &mut pcm[..valid_bytes]) {
            Ok(read) if read > 0 => {
                let bytes = read as usize * config.frame_bytes().unwrap();
                assert!(
                    pcm[..bytes].iter().all(|byte| *byte == 0),
                    "QEMU none backend capture did not deliver digital silence"
                );
                assert!(
                    pcm[bytes..].iter().all(|byte| *byte == CAPTURE_SENTINEL),
                    "capture overwrote bytes beyond the returned valid frame range"
                );
                completed += read as usize;
            }
            Ok(_) | Err(ax_driver::audio::Error::Again) => rig.wait_and_service(),
            Err(error) => panic!("audio capture read failed: {error:?}"),
        }
    }
    completed
}

#[cfg(driver_case = "intel-hda")]
pub fn run() {
    let mut rig = take_hda();
    let (playback, _) = hda_streams(&rig);
    exercise_waveform(&mut rig, playback);
    rig.shutdown();
    std::println!("INTEL_HDA_IRQ_PCM_WAVEFORM_OK");
}

#[cfg(driver_case = "hda-duplex")]
pub fn run_duplex() {
    let mut rig = take_hda();
    let (playback, capture) = hda_streams(&rig);
    let config = shared_stereo_config(&[playback.clone(), capture.clone()]);
    assert_eq!(config.format, Format::S16Le);
    let playback_run = prepare(&mut rig, &playback, config);
    let ring_frames = config.period_frames as usize * usize::from(config.periods);
    let mut pcm = payload(config, 0, ring_frames);
    write_all(&mut rig, playback.group, playback_run, &mut pcm);
    start(&mut rig, playback_run);
    let capture_run = configure_and_start(&mut rig, &capture, config);

    // Keep both streams active while advancing each beyond one complete DMA ring.
    let mut submitted = ring_frames;
    let mut captured = 0usize;
    let target_frames = 2 * ring_frames;
    while captured < target_frames {
        let chunk = (target_frames - captured).min(256);
        let mut pcm = payload(config, submitted, chunk);
        write_all(&mut rig, playback.group, playback_run, &mut pcm);
        submitted += chunk;
        captured += read_silence(&mut rig, capture.group, capture_run, chunk, config);
    }
    let playback_progress =
        wait_for_group_progress(&mut rig, playback.group, playback_run, target_frames as u64);
    let capture_progress = rig
        .progress(capture.group, capture_run)
        .expect("capture progress query failed");
    assert!(playback_progress.hw_frames >= target_frames as u64);
    assert!(capture_progress.hw_frames >= target_frames as u64);
    assert!(
        rig.group_irq_count(capture.group) > 0,
        "capture stream made no progress from an ADC IRQ"
    );

    finish(&mut rig, capture_run, Finish::Abort);
    let playback_before_reopen = rig
        .progress(playback.group, playback_run)
        .unwrap()
        .hw_frames;
    let mut extra = payload(config, submitted, 512);
    write_all(&mut rig, playback.group, playback_run, &mut extra);
    wait_for_group_progress(
        &mut rig,
        playback.group,
        playback_run,
        playback_before_reopen + 512,
    );

    // Reopen only the stopped capture side while playback remains live.
    let reopened_capture = configure_and_start(&mut rig, &capture, config);
    read_silence(&mut rig, capture.group, reopened_capture, 512, config);
    assert!(
        rig.progress(playback.group, playback_run)
            .unwrap()
            .hw_frames
            > playback_before_reopen,
        "playback did not continue while capture was stopped and reopened"
    );
    finish(&mut rig, reopened_capture, Finish::Abort);
    finish(&mut rig, playback_run, Finish::Drain);
    std::println!(
        "HDA duplex: INTx={} playback_irq={} capture_irq={} playback_frames={} capture_frames={} \
         capture_silence={} reopened",
        rig.irq_count(),
        rig.group_irq_count(playback.group),
        rig.group_irq_count(capture.group),
        playback_progress.hw_frames,
        capture_progress.hw_frames,
        captured
    );
    rig.shutdown();
    std::println!("INTEL_HDA_DUPLEX_IRQ_CAPTURE_OK");
}
