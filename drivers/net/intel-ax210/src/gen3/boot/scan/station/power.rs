//! API 72 single-station power policy. Firmware owns TIM delivery and wakeup.
use super::{ACTIVATE, BootError};
use crate::gen3::{ScanMode, StationPower};

// Use distinct cache lines after the optional QoS queue configuration at 3328.
// The command ring itself must stay contiguous, including in legacy mode.
pub(super) fn configure(
    policy: StationPower,
    mode: ScanMode,
    interval: u16,
    dtim: Option<(u8, u8)>,
    qos_queue: bool,
    mut submit: impl FnMut((usize, usize), u8, &[u8]) -> Result<(), BootError>,
) -> Result<bool, BootError> {
    if policy != StationPower::Dtim || !mode.persistent() {
        return Ok(false);
    }
    let Some((count, period)) = dtim else {
        return Ok(false);
    };
    if count >= period || interval == 0 {
        return Ok(false);
    }
    // The keepalive must span at least three delivery periods. Convert TU
    // to seconds with one rounding step, including for long beacon periods.
    let micros = 3 * u64::from(interval) * u64::from(period) * 1024;
    let seconds = micros.div_ceil(1_000_000).max(25) as u16;
    let next = ACTIVATE + 1 + usize::from(qos_queue);
    // POWER_TABLE_CMD: permit energy saving, without claiming an external clock.
    submit((next, 3392), 0x77, &[1, 0, 0, 0])?;
    // MAC_PM_POWER_TABLE: MAC 0/color 0. Never skip DTIM or enable U-APSD.
    let mut mac = [0u8; 40];
    mac[4..6].copy_from_slice(&3u16.to_le_bytes());
    mac[6..8].copy_from_slice(&seconds.to_le_bytes());
    mac[8..12].copy_from_slice(&100_000u32.to_le_bytes());
    mac[12..16].copy_from_slice(&100_000u32.to_le_bytes());
    submit((next + 1, 3456), 0xa9, &mac)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_synchronized_stations_program_both_tables_after_the_last_queue() {
        use ScanMode::*;
        use StationPower::*;
        for (policy, mode, timing) in [
            (FirmwareDefault, Station, Some((0, 1))),
            (Dtim, Associate, Some((0, 1))),
            (Dtim, SaeLan, Some((0, 1))),
            (Dtim, Station, None),
            (Dtim, Station, Some((1, 1))),
        ] {
            assert!(
                !configure(policy, mode, 100, timing, false, |_, _, _| unreachable!()).unwrap()
            );
        }
        for (mode, qos, interval, period, keepalive) in [
            (Station, true, 100, 3, 25u16),
            (SaeStation, false, 1000, 10, 31),
            (Station, false, u16::MAX, u8::MAX, 51338),
        ] {
            let mut sent = 0;
            assert!(
                configure(
                    Dtim,
                    mode,
                    interval,
                    Some((0, period)),
                    qos,
                    |(index, offset), cmd, body| {
                        assert_eq!(index, ACTIVATE + 1 + usize::from(qos) + sent);
                        assert!(offset >= 3360 && offset + 8 + body.len() <= crate::gen3::PAGE);
                        match sent {
                            0 => {
                                assert_eq!(cmd, 0x77);
                                assert_eq!(body, [1, 0, 0, 0]);
                            }
                            1 => {
                                assert_eq!(cmd, 0xa9);
                                assert_eq!(body.len(), 40);
                                assert_eq!(&body[..6], &[0, 0, 0, 0, 3, 0]);
                                assert_eq!(body[6..8], keepalive.to_le_bytes());
                                assert_eq!(&body[8..16], &[160, 134, 1, 0, 160, 134, 1, 0]);
                                assert_eq!(&body[16..], &[0; 24]);
                            }
                            _ => unreachable!(),
                        }
                        sent += 1;
                        Ok(())
                    }
                )
                .unwrap()
            );
            assert_eq!(sent, 2);
        }
        for failed in [1, 2] {
            let mut calls = 0;
            let result = configure(Dtim, Station, 100, Some((0, 1)), false, |_, _, _| {
                calls += 1;
                if calls == failed {
                    Err(BootError::Unavailable)
                } else {
                    Ok(())
                }
            });
            assert!(matches!(result, Err(BootError::Unavailable)));
            assert_eq!(calls, failed);
        }
    }
}
