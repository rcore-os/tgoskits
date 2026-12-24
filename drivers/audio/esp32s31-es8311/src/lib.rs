//! Reviewable ES8311 setup and PCM geometry for the ESP32-S31 CoreBoard-1.
//!
//! This is the first Stage 4 slice. It contains no board mapping, interrupt
//! registration, StarryOS device node, network policy, or voice-assistant code.
#![no_std]

#[cfg(test)]
extern crate std;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Playback,
    Capture,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    S16Le,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    pub format: Format,
    pub rate_hz: u32,
    pub channels: u16,
    pub period_frames: u32,
    pub periods: u16,
}

impl Config {
    pub const fn period_bytes(self) -> Option<usize> {
        if self.channels != 1 || self.rate_hz == 0 {
            return None;
        }
        Some(self.period_frames as usize * 2)
    }

    pub const fn buffer_bytes(self) -> Option<usize> {
        match self.period_bytes() {
            Some(period) if self.periods != 0 => Some(period * self.periods as usize),
            _ => None,
        }
    }
}

pub const I2C_ADDRESS: u8 = 0x18;
pub const CHIP_ID_MSB: u8 = 0xfd;
pub const CHIP_ID_LSB: u8 = 0xfe;
pub const CHIP_ID: u16 = 0x8311;
pub const OUTPUT_MUTE: u8 = 0x31;
pub const OUTPUT_MUTED: u8 = 0x60;
pub const OUTPUT_UNMUTED: u8 = 0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegisterWrite {
    pub register: u8,
    pub value: u8,
}

/// Common ES8311 power, clock and serial-format writes from the board
/// prototype. The direction-specific mute write is appended by `configure`.
pub const INITIALIZATION_WRITES: &[RegisterWrite] = &[
    RegisterWrite {
        register: 0x44,
        value: 8,
    },
    RegisterWrite {
        register: 0x44,
        value: 8,
    },
    RegisterWrite {
        register: 0x01,
        value: 0x30,
    },
    RegisterWrite {
        register: 0x02,
        value: 0,
    },
    RegisterWrite {
        register: 0x03,
        value: 0x10,
    },
    RegisterWrite {
        register: 0x04,
        value: 0x20,
    },
    RegisterWrite {
        register: 0x05,
        value: 0,
    },
    RegisterWrite {
        register: 0x06,
        value: 3,
    },
    RegisterWrite {
        register: 0x07,
        value: 0,
    },
    RegisterWrite {
        register: 0x08,
        value: 0xff,
    },
    RegisterWrite {
        register: 0x0b,
        value: 0,
    },
    RegisterWrite {
        register: 0x0c,
        value: 0,
    },
    RegisterWrite {
        register: 0x10,
        value: 0x1f,
    },
    RegisterWrite {
        register: 0x11,
        value: 0x7f,
    },
    RegisterWrite {
        register: 0x00,
        value: 0x80,
    },
    RegisterWrite {
        register: 0x01,
        value: 0x3f,
    },
    RegisterWrite {
        register: 0x09,
        value: 0x0c,
    },
    RegisterWrite {
        register: 0x0a,
        value: 0x0c,
    },
    RegisterWrite {
        register: 0x13,
        value: 0x10,
    },
    RegisterWrite {
        register: 0x1b,
        value: 0x0a,
    },
    RegisterWrite {
        register: 0x1c,
        value: 0x6a,
    },
    RegisterWrite {
        register: 0x17,
        value: 0xbf,
    },
    RegisterWrite {
        register: 0x0e,
        value: 2,
    },
    RegisterWrite {
        register: 0x12,
        value: 0,
    },
    RegisterWrite {
        register: 0x14,
        value: 0x1a,
    },
    RegisterWrite {
        register: 0x0d,
        value: 1,
    },
    RegisterWrite {
        register: 0x15,
        value: 0x40,
    },
    RegisterWrite {
        register: 0x16,
        value: 0x24,
    },
    RegisterWrite {
        register: 0x37,
        value: 8,
    },
    RegisterWrite {
        register: 0x45,
        value: 0,
    },
    RegisterWrite {
        register: 0x32,
        value: 0x9f,
    },
];

pub const PCM_CONFIG: Config = Config {
    format: Format::S16Le,
    rate_hz: 16_000,
    channels: 1,
    period_frames: 400,
    periods: 5,
};
pub const PERIOD_FRAMES: usize = 400;
pub const PERIODS: usize = 5;
pub const PERIOD_BYTES: usize = PERIOD_FRAMES * 2;
pub const WIRE_PERIOD_BYTES: usize = PERIOD_FRAMES * 4;
pub const DESCRIPTOR_BYTES: usize = 16;
pub const DESCRIPTOR_REGION_BYTES: usize = 256;
pub const REQUIRED_SRAM_BYTES: usize = DESCRIPTOR_REGION_BYTES + 2 * PERIODS * WIRE_PERIOD_BYTES;
pub const SRAM_BYTES: usize = 16 * 1024;

const _: () = assert!(PERIOD_BYTES == 800);
const _: () = assert!(PERIOD_BYTES * PERIODS == 4000);
const _: () = assert!(REQUIRED_SRAM_BYTES <= SRAM_BYTES);

pub trait RegisterBus {
    type Error;

    fn read(&mut self, register: u8) -> Result<u8, Self::Error>;
    fn write(&mut self, register: u8, value: u8) -> Result<(), Self::Error>;
}

#[derive(Debug, Eq, PartialEq)]
pub enum Error<E> {
    Bus(E),
    WrongChip {
        expected: u16,
        found: u16,
    },
    RegisterMismatch {
        register: u8,
        expected: u8,
        actual: u8,
    },
}

pub struct Es8311Codec<B> {
    bus: B,
}

impl<B: RegisterBus> Es8311Codec<B> {
    pub fn probe(mut bus: B) -> Result<Self, Error<B::Error>> {
        let found = u16::from_be_bytes([
            bus.read(CHIP_ID_MSB).map_err(Error::Bus)?,
            bus.read(CHIP_ID_LSB).map_err(Error::Bus)?,
        ]);
        if found != CHIP_ID {
            return Err(Error::WrongChip {
                expected: CHIP_ID,
                found,
            });
        }
        Ok(Self { bus })
    }

    pub fn configure(&mut self, _direction: Direction) -> Result<(), Error<B::Error>> {
        for write in INITIALIZATION_WRITES {
            self.bus
                .write(write.register, write.value)
                .map_err(Error::Bus)?;
        }
        self.bus
            .write(OUTPUT_MUTE, OUTPUT_MUTED)
            .map_err(Error::Bus)
    }

    pub fn set_output_muted(&mut self, muted: bool) -> Result<(), Error<B::Error>> {
        self.bus
            .write(
                OUTPUT_MUTE,
                if muted { OUTPUT_MUTED } else { OUTPUT_UNMUTED },
            )
            .map_err(Error::Bus)
    }

    pub fn verify_configuration(&mut self) -> Result<(), Error<B::Error>> {
        for expected in [
            RegisterWrite {
                register: 0x09,
                value: 0x0c,
            },
            RegisterWrite {
                register: 0x0a,
                value: 0x0c,
            },
            RegisterWrite {
                register: 0x17,
                value: 0xbf,
            },
            RegisterWrite {
                register: 0x32,
                value: 0x9f,
            },
        ] {
            let actual = self.bus.read(expected.register).map_err(Error::Bus)?;
            if actual != expected.value {
                return Err(Error::RegisterMismatch {
                    register: expected.register,
                    expected: expected.value,
                    actual,
                });
            }
        }
        Ok(())
    }

    pub fn into_inner(self) -> B {
        self.bus
    }
}

pub fn accepts_pcm(config: Config) -> bool {
    config.format == PCM_CONFIG.format
        && config.rate_hz == PCM_CONFIG.rate_hz
        && config.channels == PCM_CONFIG.channels
        && config.period_frames == PCM_CONFIG.period_frames
        && config.periods == PCM_CONFIG.periods
}

pub const fn descriptor_offset(tx: bool, slot: usize) -> Option<usize> {
    if slot >= PERIODS {
        return None;
    }
    Some((slot + if tx { PERIODS } else { 0 }) * DESCRIPTOR_BYTES)
}

pub const fn sample_offset(tx: bool, slot: usize) -> Option<usize> {
    if slot >= PERIODS {
        return None;
    }
    Some(DESCRIPTOR_REGION_BYTES + (slot + if tx { PERIODS } else { 0 }) * WIRE_PERIOD_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, vec::Vec};

    #[derive(Default)]
    struct FakeBus {
        registers: BTreeMap<u8, u8>,
        writes: Vec<RegisterWrite>,
    }

    impl RegisterBus for FakeBus {
        type Error = &'static str;

        fn read(&mut self, register: u8) -> Result<u8, Self::Error> {
            Ok(self.registers.get(&register).copied().unwrap_or_default())
        }

        fn write(&mut self, register: u8, value: u8) -> Result<(), Self::Error> {
            self.registers.insert(register, value);
            self.writes.push(RegisterWrite { register, value });
            Ok(())
        }
    }

    fn bus() -> FakeBus {
        FakeBus {
            registers: BTreeMap::from([
                (CHIP_ID_MSB, 0x83),
                (CHIP_ID_LSB, 0x11),
                (0x09, 0x0c),
                (0x0a, 0x0c),
                (0x17, 0xbf),
                (0x32, 0x9f),
            ]),
            ..Default::default()
        }
    }

    #[test]
    fn fixed_geometry_fits_the_sram_pool() {
        assert!(accepts_pcm(PCM_CONFIG));
        assert_eq!(PERIOD_BYTES, 800);
        assert_eq!(WIRE_PERIOD_BYTES, 1600);
        assert_eq!(REQUIRED_SRAM_BYTES, 16_256);
        assert_eq!(descriptor_offset(false, 0), Some(0));
        assert_eq!(descriptor_offset(true, 4), Some(144));
        assert_eq!(sample_offset(false, 0), Some(256));
        assert_eq!(sample_offset(true, 4), Some(14_656));
    }

    #[test]
    fn probe_checks_the_codec_id() {
        let mut wrong = bus();
        wrong.registers.insert(CHIP_ID_LSB, 0x10);
        let error = match Es8311Codec::probe(wrong) {
            Err(error) => error,
            Ok(_) => panic!("unexpected codec ID accepted"),
        };
        assert_eq!(
            error,
            Error::WrongChip {
                expected: CHIP_ID,
                found: 0x8310,
            }
        );
    }

    #[test]
    fn configure_mutes_before_dma_and_readback_is_checked() {
        let mut codec = Es8311Codec::probe(bus()).unwrap();
        codec.configure(Direction::Playback).unwrap();
        assert_eq!(
            codec.into_inner().writes.last(),
            Some(&RegisterWrite {
                register: OUTPUT_MUTE,
                value: OUTPUT_MUTED,
            })
        );

        let mut codec = Es8311Codec::probe(bus()).unwrap();
        codec.verify_configuration().unwrap();
        let mut bus = codec.into_inner();
        bus.registers.insert(0x32, 0);
        let mut codec = Es8311Codec { bus };
        assert_eq!(
            codec.verify_configuration(),
            Err(Error::RegisterMismatch {
                register: 0x32,
                expected: 0x9f,
                actual: 0,
            })
        );
    }
}
