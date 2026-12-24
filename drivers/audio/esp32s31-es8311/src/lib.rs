//! Reviewable ES8311 setup and PCM geometry for the ESP32-S31 CoreBoard-1.
//!
//! This is the first Stage 4 slice. It contains no board mapping, interrupt
//! registration, StarryOS device node, network policy, or voice-assistant code.
#![no_std]

#[cfg(test)]
extern crate std;

/// PCM configuration and sample format are shared with the `rdif-audio`
/// interface so that the codec core has one configuration vocabulary.
pub use rdif_audio::{Config, Format};

/// The seven-bit I2C address used by the ES8311 on the CoreBoard-1.
pub const I2C_ADDRESS: u8 = 0x18;
/// Register containing the most-significant byte of the codec identifier.
pub const CHIP_ID_MSB: u8 = 0xfd;
/// Register containing the least-significant byte of the codec identifier.
pub const CHIP_ID_LSB: u8 = 0xfe;
/// Expected ES8311 codec identifier.
pub const CHIP_ID: u16 = 0x8311;
/// Register controlling the codec output mute state.
pub const OUTPUT_MUTE: u8 = 0x31;
/// Register value that mutes the codec output.
pub const OUTPUT_MUTED: u8 = 0x60;
/// Register value that enables the codec output.
pub const OUTPUT_UNMUTED: u8 = 0;

/// One register write in the codec initialization sequence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegisterWrite {
    /// Codec register address.
    pub register: u8,
    /// Value written to the register.
    pub value: u8,
}

/// Common ES8311 power, clock and serial-format writes from the board
/// prototype. [`Es8311Codec::configure`] appends the output mute write.
pub const INITIALIZATION_WRITES: &[RegisterWrite] = &[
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

const fn last_initialization_write(register: u8) -> RegisterWrite {
    let mut index = 0;
    let mut found = false;
    let mut result = RegisterWrite { register, value: 0 };
    while index < INITIALIZATION_WRITES.len() {
        let write = INITIALIZATION_WRITES[index];
        if write.register == register {
            result = write;
            found = true;
        }
        index += 1;
    }
    assert!(found);
    result
}

// These registers have stable readback semantics on the prototype codec.
const VERIFIED_CONFIGURATION_WRITES: &[RegisterWrite] = &[
    last_initialization_write(0x09),
    last_initialization_write(0x0a),
    last_initialization_write(0x17),
    last_initialization_write(0x32),
];

/// Fixed PCM geometry supported by this stage of the audio core.
pub const PCM_CONFIG: Config = Config {
    format: Format::S16Le,
    rate_hz: 16_000,
    channels: 1,
    period_frames: 400,
    periods: 5,
};
/// Number of PCM frames in each period.
pub const PERIOD_FRAMES: usize = 400;
/// Number of periods in the PCM ring buffer.
pub const PERIODS: usize = 5;
/// Host-side bytes in one mono S16 PCM period.
pub const PERIOD_BYTES: usize = PERIOD_FRAMES * 2;
/// Wire-side bytes reserved for one period in the DMA layout.
pub const WIRE_PERIOD_BYTES: usize = PERIOD_FRAMES * 4;
/// Bytes occupied by one DMA descriptor.
pub const DESCRIPTOR_BYTES: usize = 16;
/// Bytes reserved for the complete descriptor area.
pub const DESCRIPTOR_REGION_BYTES: usize = 256;
/// SRAM bytes required by descriptors and both DMA directions.
pub const REQUIRED_SRAM_BYTES: usize = DESCRIPTOR_REGION_BYTES + 2 * PERIODS * WIRE_PERIOD_BYTES;
/// SRAM pool available to the fixed audio layout.
pub const SRAM_BYTES: usize = 16 * 1024;

const _: () = assert!(PERIOD_BYTES == 800);
const _: () = assert!(PERIOD_BYTES * PERIODS == 4000);
const _: () = assert!(REQUIRED_SRAM_BYTES <= SRAM_BYTES);

/// Minimal register transport required by [`Es8311Codec`].
pub trait RegisterBus {
    /// Transport-specific error returned by a register operation.
    type Error;

    /// Reads one codec register.
    fn read(&mut self, register: u8) -> Result<u8, Self::Error>;
    /// Writes one codec register.
    fn write(&mut self, register: u8, value: u8) -> Result<(), Self::Error>;
}

/// Errors returned while probing or configuring the codec.
#[derive(Debug, Eq, PartialEq)]
pub enum CodecError<E> {
    /// The register transport failed.
    Bus(#[doc = "Transport-specific error value."] E),
    /// The probed identifier did not match [`CHIP_ID`].
    WrongChip {
        /// Identifier expected by this driver.
        expected: u16,
        /// Identifier returned by the codec.
        found: u16,
    },
    /// A configuration register did not retain the expected value.
    RegisterMismatch {
        /// Register whose value was checked.
        register: u8,
        /// Value expected by the driver.
        expected: u8,
        /// Value read back from the codec.
        actual: u8,
    },
}

/// Board-independent ES8311 register transaction wrapper.
pub struct Es8311Codec<B> {
    bus: B,
}

impl<B: RegisterBus> Es8311Codec<B> {
    /// Probes the codec ID and returns a ready transaction wrapper on success.
    ///
    /// The supplied bus is consumed so that a failed probe cannot be used as a
    /// configured codec accidentally.
    pub fn probe(mut bus: B) -> Result<Self, CodecError<B::Error>> {
        let found = u16::from_be_bytes([
            bus.read(CHIP_ID_MSB).map_err(CodecError::Bus)?,
            bus.read(CHIP_ID_LSB).map_err(CodecError::Bus)?,
        ]);
        if found != CHIP_ID {
            return Err(CodecError::WrongChip {
                expected: CHIP_ID,
                found,
            });
        }
        Ok(Self { bus })
    }

    /// Writes the common initialization sequence and leaves output muted.
    ///
    /// Direction-specific policy belongs to the higher-level `rdif-audio`
    /// control owner. Call [`Self::set_output_muted`] when that owner has
    /// established the required playback state.
    pub fn configure(&mut self) -> Result<(), CodecError<B::Error>> {
        for write in INITIALIZATION_WRITES {
            self.bus
                .write(write.register, write.value)
                .map_err(CodecError::Bus)?;
        }
        self.bus
            .write(OUTPUT_MUTE, OUTPUT_MUTED)
            .map_err(CodecError::Bus)
    }

    /// Sets the codec output mute state.
    pub fn set_output_muted(&mut self, muted: bool) -> Result<(), CodecError<B::Error>> {
        self.bus
            .write(
                OUTPUT_MUTE,
                if muted { OUTPUT_MUTED } else { OUTPUT_UNMUTED },
            )
            .map_err(CodecError::Bus)
    }

    /// Reads back the final value for the stable registers in the initialization table.
    ///
    /// The expected values are derived from the last write in the table, while
    /// the set of registers is limited to those with stable readback semantics.
    pub fn verify_configuration(&mut self) -> Result<(), CodecError<B::Error>> {
        for expected in VERIFIED_CONFIGURATION_WRITES {
            let actual = self.bus.read(expected.register).map_err(CodecError::Bus)?;
            if actual != expected.value {
                return Err(CodecError::RegisterMismatch {
                    register: expected.register,
                    expected: expected.value,
                    actual,
                });
            }
        }
        Ok(())
    }

    /// Returns the underlying register bus.
    pub fn into_inner(self) -> B {
        self.bus
    }
}

/// Returns whether `config` exactly matches the supported fixed PCM geometry.
pub fn accepts_pcm(config: Config) -> bool {
    config.format == PCM_CONFIG.format
        && config.rate_hz == PCM_CONFIG.rate_hz
        && config.channels == PCM_CONFIG.channels
        && config.period_frames == PCM_CONFIG.period_frames
        && config.periods == PCM_CONFIG.periods
}

/// Returns the descriptor byte offset for a period slot and DMA direction.
///
/// `tx = true` selects the playback half of the descriptor area. Returns
/// `None` when `slot` is outside the [`PERIODS`] range.
pub const fn descriptor_offset(tx: bool, slot: usize) -> Option<usize> {
    if slot >= PERIODS {
        return None;
    }
    Some((slot + if tx { PERIODS } else { 0 }) * DESCRIPTOR_BYTES)
}

/// Returns the sample byte offset for a period slot and DMA direction.
///
/// `tx = true` selects the playback half of the sample area. Returns `None`
/// when `slot` is outside the [`PERIODS`] range.
pub const fn sample_offset(tx: bool, slot: usize) -> Option<usize> {
    if slot >= PERIODS {
        return None;
    }
    Some(DESCRIPTOR_REGION_BYTES + (slot + if tx { PERIODS } else { 0 }) * WIRE_PERIOD_BYTES)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, vec::Vec};

    use super::*;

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
        let mut registers = BTreeMap::from([(CHIP_ID_MSB, 0x83), (CHIP_ID_LSB, 0x11)]);
        for write in INITIALIZATION_WRITES {
            registers.insert(write.register, write.value);
        }
        FakeBus {
            registers,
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
            CodecError::WrongChip {
                expected: CHIP_ID,
                found: 0x8310,
            }
        );
    }

    #[test]
    fn configure_mutes_before_dma_and_readback_is_checked() {
        let mut codec = Es8311Codec::probe(bus()).unwrap();
        codec.configure().unwrap();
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
            Err(CodecError::RegisterMismatch {
                register: 0x32,
                expected: 0x9f,
                actual: 0,
            })
        );
    }
}
