// SPDX-License-Identifier: GPL-2.0-or-later
// Register sequences derived from the CVITEK ADC/I2S drivers:
// Copyright 2020 CVITEK Inc.; Copyright 2018 CVITEK (author: EthanChen).
use crate::{Error, Mmio, io_fence};

const PLL_G2_UPDATING_MIPIMPLL_APLL0: u32 = 3;
const SYNTH_FULL_RATE: u32 = 1;
const APLL_SYNTH_ENABLE: u32 = 1 << 2;
const PLL_RATE_FIELDS: u32 = (0x7f << 17) | (0x7f << 8) | 0x7f;

/// Read-only snapshot of the firmware clock configuration used by SG2002 capture.
#[derive(Clone, Copy, Debug)]
pub struct AudioClockRegisters {
    /// Reference oscillator frequency in hertz.
    pub oscillator_hz: u32,
    /// Raw CRG PLL G2 status register value, including update-in-progress bits.
    pub pll_g2_status: u32,
    /// Raw MIPI M-PLL control and status register value.
    pub mipimpll_csr: u32,
    /// Raw audio PLL0 control and status register value.
    pub apll0_csr: u32,
    /// Raw PLL G2 synthesizer control register value.
    pub pll_g2_synth_control: u32,
    /// Raw audio PLL synthesizer control register value.
    pub apll_synth_control: u32,
    /// Raw audio PLL synthesizer configuration-set register value.
    pub apll_synth_set: u32,
    /// Raw SDMA AUD0 clock divider and gate register value.
    pub sdma_aud0_divider: u32,
    /// Raw SDMA AUD3 clock divider and gate register value.
    pub sdma_aud3_divider: u32,
}

impl AudioClockRegisters {
    pub(super) fn divider(self, rate: u32) -> Option<u32> {
        if self.pll_g2_status & PLL_G2_UPDATING_MIPIMPLL_APLL0 != 0 {
            return None;
        }
        let source = match rate {
            16_000 => 16_384_000,
            48_000 => 24_576_000,
            _ => return None,
        };
        audio_divider(
            self.oscillator_hz,
            self.mipimpll_csr,
            self.apll0_csr,
            self.pll_g2_synth_control,
            self.apll_synth_set,
            source,
        )
    }
}

pub(super) struct Frontend {
    adc: Mmio,
    dac: Mmio,
    mclk: Mmio,
    crg: Mmio,
    oscillator_hz: u32,
}

impl Frontend {
    pub fn new(
        adc: Mmio,
        dac: Mmio,
        mclk: Mmio,
        aiao: Mmio,
        crg: Mmio,
        reset: Mmio,
        oscillator_hz: u32,
    ) -> Self {
        // Shared gate/bypass/reset RMWs happen only during serialized platform
        // probing. Runtime touches dedicated audio dividers and ADC registers.
        update(&crg, 0x004, 0, (1 << 1) | (1 << 2) | (1 << 5));
        update(&crg, 0x030, (1 << 11) | (1 << 14), 0);
        update(&reset, 8, 1 << 29, 0);
        io_fence();
        update(&reset, 8, 0, 1 << 29);
        for offset in [0, 4, 8] {
            update(&aiao, offset, 7, 4);
        }
        update(&aiao, 0x60, 0, 1); // Subsystem IRQ gate for I2S0.
        Self {
            adc,
            dac,
            mclk,
            crg,
            oscillator_hz,
        }
    }

    pub fn clock_registers(&self) -> AudioClockRegisters {
        AudioClockRegisters {
            oscillator_hz: self.oscillator_hz,
            pll_g2_status: self.crg.read(0x804),
            mipimpll_csr: self.crg.read(0x808),
            apll0_csr: self.crg.read(0x80c),
            pll_g2_synth_control: self.crg.read(0x840),
            apll_synth_control: self.crg.read(0x850),
            apll_synth_set: self.crg.read(0x854),
            sdma_aud0_divider: self.crg.read(0x98),
            sdma_aud3_divider: self.crg.read(0xa4),
        }
    }

    pub fn begin_prepare(&self, i2s: &Mmio, rate: u32) -> Result<(), Error> {
        self.disable();
        let div = self
            .clock_registers()
            .divider(rate)
            .ok_or(Error::Unsupported)?;
        for offset in [0x98, 0xa4] {
            update(&self.crg, offset, 0x00ff_0308, (div << 16) | 8);
        }
        let (mclk_div, cic, sck, delay, ctune) = if rate == 16_000 {
            (1, 2, 15, 0x21, 8)
        } else {
            (2, 0, 3, 0x19, 12)
        };
        update(&self.mclk, 0x64, 0xffff, mclk_div);
        update(&self.mclk, 0x60, 1, (1 << 7) | (1 << 8));
        update(&self.dac, 0x20, 1, 0); // ADC gain-ratio ECO is in DAC ANA0.
        // Keep the reset DC-blocking filter. SINGLE is for differential analog
        // input, not the mono PCM format; the board uses single-ended left input.
        update(&self.adc, 4, 0xf, 0x100 | cic);
        update(&self.adc, 0x0c, 0x00ff_ff00, (sck << 8) | (delay << 16));
        update(&self.adc, 0x1c, 0xf00, ctune << 8);
        update(&self.adc, 0x18, 0x30003, 0); // Single-ended, unmuted microphone input.
        self.set_capture_gain();
        i2s.write(0x00, 0x84u32); // Slave RX, positive sample edge, hardware DMA.
        i2s.write(0x04, 15u32 | (1 << 13) | (15 << 16));
        i2s.write(0x08, (15u32 << 8) | (15 << 16));
        i2s.write(0x0c, 1u32);
        i2s.write(0x10, 2u32); // Packed 16-bit words in memory.
        i2s.write(0x28, 7u32 | (7 << 16) | (31 << 24));
        update(i2s, 0x60, 1, 1 << 8);
        self.adc.write(0, self.adc.read::<u32>(0) | 3);
        // ADC supplies BCLK; resetting I2S before enabling ADC cannot complete.
        i2s.write(0x30, 1u32);
        i2s.write(0x30, 0u32);
        i2s.write(0x1c, 1u32);
        Ok(())
    }

    pub fn poll_prepare(&self, i2s: &Mmio) -> Result<bool, Error> {
        let status = i2s.read::<u32>(0x40);
        if status == u32::MAX {
            return Err(Error::Device);
        }
        if status & (1 << 23) == 0 {
            return Ok(false);
        }
        i2s.write(0x1c, 0u32);
        Ok(true)
    }

    pub fn cancel_prepare(&self, i2s: &Mmio) {
        i2s.write(0x1c, 0u32);
        self.disable();
    }

    pub fn disable(&self) {
        update(&self.adc, 0, 3, 0);
    }

    fn set_capture_gain(&self) {
        // Preserve the source driver's default of 20 steps (40 dB).
        update(&self.adc, 0x10, 0xffff, 0xa800);
    }
}

fn update(mmio: &Mmio, offset: usize, clear: u32, set: u32) {
    mmio.write(offset, (mmio.read::<u32>(offset) & !clear) | set);
}

fn pll_rate(parent: u64, csr: u32) -> Option<u64> {
    let pre = u64::from(csr & 0x7f);
    let post = u64::from((csr >> 8) & 0x7f);
    parent
        .checked_mul(u64::from((csr >> 17) & 0x7f))?
        .checked_div(pre * post)
}

fn audio_divider(
    oscillator: u32,
    mipi: u32,
    apll: u32,
    synth_control: u32,
    synth_set: u32,
    source: u32,
) -> Option<u32> {
    let oscillator = u64::from(oscillator);
    let reference = if synth_control & APLL_SYNTH_ENABLE == 0 {
        oscillator
    } else {
        let parent = pll_rate(oscillator, mipi)?;
        let full_rate = synth_control & SYNTH_FULL_RATE != 0;
        if full_rate
            && parent == 900_000_000
            && synth_set == 614_440_960
            && matches!(apll & PLL_RATE_FIELDS, 0x0012_0201 | 0x0020_0201)
        {
            // The Sophgo SG200x FSBL programs this value in both ND and OD
            // and specifies 98.304 MHz nominal. The programmed reference
            // is about 66.7 ppm below nominal. Use the firmware's nominal
            // reference solely to pick the corresponding audio divisor.
            98_304_000
        } else {
            let synth_clock = if full_rate { parent } else { parent / 2 };
            synth_clock
                .checked_mul(1 << 26)?
                .checked_div(u64::from(synth_set))?
        }
    };
    let rate = pll_rate(reference, apll)?;
    let divisor = rate.checked_div(u64::from(source))?;
    (rate.is_multiple_of(u64::from(source)) && (1..=255).contains(&divisor))
        .then_some(divisor as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dividers_follow_both_firmware_pll_profiles_without_reprogramming_pll() {
        for (apll, expected) in [(0x0012_8201, [27, 18]), (0x0020_8201, [48, 32])] {
            for synth_set in [614_400_000, 614_440_960] {
                for (source, div) in [16_384_000, 24_576_000].into_iter().zip(expected) {
                    assert_eq!(
                        audio_divider(25_000_000, 0x0548_8101, apll, 0x3f, synth_set, source),
                        Some(div),
                    );
                }
            }
        }
        for (oscillator_hz, apll, synth_control, synth_set) in [
            (24_000_000, 0x0012_8201, 0x3f, 614_440_960),
            (25_000_000, 0x0010_8201, 0x3f, 614_440_960),
            (25_000_000, 0x0012_8201, 0x3b, 614_400_000),
            (25_000_000, 0x0012_8201, 0x3f, 614_440_961),
            (25_000_000, 0x0012_8201, 0x3f, 0),
        ] {
            assert_eq!(
                audio_divider(
                    oscillator_hz,
                    0x0548_8101,
                    apll,
                    synth_control,
                    synth_set,
                    16_384_000
                ),
                None
            );
        }
        // In integer mode the APLL takes its reference directly from XTAL.
        assert_eq!(
            audio_divider(24_576_000, 0, (18 << 17) | 0x101, 0, 0, 16_384_000),
            Some(27)
        );
    }
}
