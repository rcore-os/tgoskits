//! Projects advertised PCM tuples onto ALSA masks and interval envelopes.

use alsa_pcm_uapi::{HwParams, Interval, Mask};
use rdif_audio::{Config, Format};

use crate::{StarryError, StarryResult};

const OPEN_MIN: u32 = 1;
const OPEN_MAX: u32 = 2;
const INTEGER: u32 = 4;
const RATE: usize = 3;
const INTERLEAVED: u32 = 1 << 3;

pub(super) fn refine(params: &mut HwParams, configs: &[Config]) -> StarryResult {
    negotiate(params, configs, false).map(|_| ())
}

pub(super) fn configure(params: &mut HwParams, configs: &[Config]) -> StarryResult<Config> {
    negotiate(params, configs, true)
}

fn negotiate(params: &mut HwParams, configs: &[Config], select: bool) -> StarryResult<Config> {
    if params.flags & !1 != 0
        || params.masks[0].bits[0] & INTERLEAVED == 0
        || params.masks[2].bits[0] & 1 == 0
        || params.intervals.iter().any(|i| {
            i.flags & !(OPEN_MIN | OPEN_MAX | INTEGER) != 0
                || i.min > i.max
                || (i.min == i.max && i.flags & (OPEN_MIN | OPEN_MAX) != 0)
        })
    {
        return Err(StarryError::InvalidInput);
    }

    let mut selected = None;
    let mut selected_values = [point(0); 12];
    let mut envelope = [point(0); 12];
    let mut formats = [0; 8];
    let mut sample_bits = None;
    for &config in configs {
        let Some((format, values)) = geometry(config) else {
            continue;
        };
        let (word, bit) = mask_position(format);
        if params.masks[1].bits[word] & bit == 0
            || !params
                .intervals
                .iter()
                .zip(values)
                .all(|(req, value)| admits(*req, value))
        {
            continue;
        }
        let bits = significant_bits(config.format);
        sample_bits = Some(sample_bits.map_or(bits, |old| if old == bits { old } else { 0 }));
        if selected.is_none() {
            envelope = values;
        } else {
            for (bound, value) in envelope.iter_mut().zip(values) {
                *bound = hull(*bound, value);
            }
        }
        formats[word] |= bit;
        // Linux chooses low format/rate/period time and then a large buffer.
        let key = (
            format,
            config.channels,
            config.rate_hz,
            config.period_frames,
            core::cmp::Reverse(config.periods),
        );
        if selected.is_none_or(|(previous, _)| key < previous) {
            selected = Some((key, config));
            selected_values = values;
        }
    }
    let ((format, ..), config) = selected.ok_or(StarryError::InvalidInput)?;
    let (formats, values, msbits) = if select {
        let (word, bit) = mask_position(format);
        let mut mask = [0; 8];
        mask[word] = bit;
        (mask, selected_values, significant_bits(config.format))
    } else {
        (formats, envelope, sample_bits.unwrap_or(0))
    };
    publish(
        params,
        [
            [INTERLEAVED, 0, 0, 0, 0, 0, 0, 0],
            formats,
            [1, 0, 0, 0, 0, 0, 0, 0],
        ],
        values,
        msbits,
    );
    Ok(config)
}

pub(super) fn geometry(config: Config) -> Option<(usize, [Interval; 12])> {
    let format = match config.format {
        Format::S16Le => 2,
        Format::S24In32LsbLe => 6,
        Format::S32Le => 10,
        Format::F32Le => 14,
        Format::S24PackedLe => 32,
        _ => return None,
    };
    let period_bytes = u32::try_from(config.period_bytes()?).ok()?;
    let buffer_bytes = u32::try_from(config.buffer_bytes()?).ok()?;
    let frames = config
        .period_frames
        .checked_mul(u32::from(config.periods))?;
    let values = [
        point((config.format.sample_bytes() * 8) as u32),
        point((config.frame_bytes()? * 8) as u32),
        point(u32::from(config.channels)),
        point(config.rate_hz),
        time(config.period_frames, config.rate_hz)?,
        point(config.period_frames),
        point(period_bytes),
        point(u32::from(config.periods)),
        time(frames, config.rate_hz)?,
        point(frames),
        point(buffer_bytes),
        point(0), // Obsolete TICK_TIME.
    ];
    Some((format, values))
}

fn mask_position(format: usize) -> (usize, u32) {
    (format / 32, 1 << (format % 32))
}

fn significant_bits(format: Format) -> u32 {
    match format {
        Format::S24In32LsbLe | Format::S24PackedLe => 24,
        _ => (format.sample_bytes() * 8) as u32,
    }
}

fn point(value: u32) -> Interval {
    Interval {
        min: value,
        max: value,
        flags: INTEGER,
    }
}

fn time(frames: u32, rate: u32) -> Option<Interval> {
    let numerator = u64::from(frames) * 1_000_000;
    let min = u32::try_from(numerator / u64::from(rate)).ok()?;
    if numerator.is_multiple_of(u64::from(rate)) {
        Some(point(min))
    } else {
        // ALSA represents fractional microseconds by an open (floor, ceil) interval.
        Some(Interval {
            min,
            max: min.checked_add(1)?,
            flags: OPEN_MIN | OPEN_MAX,
        })
    }
}

fn admits(request: Interval, value: Interval) -> bool {
    (request.flags & INTEGER == 0 || value.flags & INTEGER != 0)
        && (request.min < value.min
            || (request.min == value.min
                && (request.flags & OPEN_MIN == 0 || value.flags & OPEN_MIN != 0)))
        && (request.max > value.max
            || (request.max == value.max
                && (request.flags & OPEN_MAX == 0 || value.flags & OPEN_MAX != 0)))
}

fn hull(a: Interval, b: Interval) -> Interval {
    let min = a.min.min(b.min);
    let max = a.max.max(b.max);
    let open_min =
        (a.min != min || a.flags & OPEN_MIN != 0) && (b.min != min || b.flags & OPEN_MIN != 0);
    let open_max =
        (a.max != max || a.flags & OPEN_MAX != 0) && (b.max != max || b.flags & OPEN_MAX != 0);
    Interval {
        min,
        max,
        flags: u32::from(open_min) | (u32::from(open_max) << 1) | (a.flags & b.flags & INTEGER),
    }
}

fn publish(params: &mut HwParams, masks: [[u32; 8]; 3], intervals: [Interval; 12], msbits: u32) {
    for (index, bits) in masks.into_iter().enumerate() {
        let mask = Mask { bits };
        if params.masks[index].bits != mask.bits {
            params.cmask |= 1 << index;
            params.masks[index] = mask;
        }
    }
    for (index, (old, new)) in params.intervals.iter_mut().zip(intervals).enumerate() {
        if (old.min, old.max, old.flags) != (new.min, new.max, new.flags) {
            params.cmask |= 1 << (index + 8);
            *old = new;
        }
    }
    params.rmask = 0;
    params.info = 0x100; // INTERLEAVED.
    params.msbits = msbits;
    let rate = intervals[RATE];
    params.rate_num = if rate.min == rate.max { rate.min } else { 0 };
    params.rate_den = u32::from(rate.min == rate.max);
    params.fifo_size = 0;
}
