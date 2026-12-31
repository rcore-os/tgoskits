//! DesignWare HDMI QP in uncompressed RGB TMDS mode. Only the first CTA
//! extension is needed on the fixed 1080p60 output.

use super::{Error, Port, Receiver, masked, update};

const DDC_DONE: u32 = 1;
const DDC_NACK: u32 = 4;
const AVI: u32 = 1 << 13;
const GCP: u32 = 1 << 3;
const VIC: u8 = 16;
const SOURCE_CONFIG: usize = 0x8e0;
const UNPROTECTED_VIDEO: u32 = 1;

fn detailed_timings(descriptors: &[u8]) -> bool {
    descriptors.as_chunks::<18>().0.iter().any(|d| {
        // 148.50 MHz, 1920 + 280 by 1080 + 45, progressive, positive H/V.
        d[..8] == [0x02, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40]
            && d[8..12] == [88, 44, 0x45, 0]
            && d[17] & 0x9e == 0x1e
    })
}

#[derive(Default)]
struct Capabilities {
    mode: bool,
    scdc: bool,
}

fn cta(block: &[u8; 128]) -> Capabilities {
    let end = usize::from(block[2]);
    if block[0] != 2 || !(4..=127).contains(&end) {
        return Capabilities::default();
    }
    let mut caps = Capabilities::default();
    let mut data = &block[4..end];
    while let Some((&header, tail)) = data.split_first() {
        let Some((payload, next)) = tail.split_at_checked(usize::from(header & 31)) else {
            return Capabilities::default();
        };
        match header >> 5 {
            2 => caps.mode |= payload.iter().any(|&v| v & 0x7f == VIC),
            // HF-VSDB and HF-SCDB both put SCDC Present at byte 6
            // including the block header. Never probe unadvertised devices.
            3 if payload.starts_with(&[0xd8, 0x5d, 0xc4]) => {
                caps.scdc |= payload.len() >= 7 && payload[5] & 0x80 != 0;
            }
            7 if payload.first() == Some(&0x79) => {
                caps.scdc |= payload.len() >= 7 && payload[5] & 0x80 != 0;
            }
            _ => {}
        }
        data = next;
    }
    caps.mode |= detailed_timings(&block[end..127]);
    caps
}

impl Port<'_> {
    pub(super) fn connected(&self) -> bool {
        self.sys.read::<u32>(0x384) & (1 << 16) != 0
    }

    fn ddc_read(&self, device: u8, reg: u8) -> Result<u8, Error> {
        let address = (u32::from(device) << 5) | (u32::from(reg) << 12);
        self.tx.write(0xf4, address);
        self.tx.write(0xf4, address | 4);
        for _ in 0..400 {
            (self.delay_us)(50);
            let status = self.tx.read::<u32>(0x3020) & (DDC_DONE | DDC_NACK);
            if status != 0 {
                self.tx.write(0x3028, status);
                self.tx.write(0xf4, address);
                if status & DDC_NACK != 0 {
                    return Err(Error::DdcNack);
                }
                return Ok(self.tx.read::<u32>(0x10c) as u8);
            }
        }
        self.tx.write(0xf4, address);
        Err(Error::DdcTimeout)
    }

    fn edid_block(&self, offset: u8) -> Result<[u8; 128], Error> {
        let mut bytes = [0; 128];
        for (i, value) in bytes.iter_mut().enumerate() {
            *value = self.ddc_read(0x50, offset + i as u8)?;
        }
        if bytes.iter().copied().fold(0u8, u8::wrapping_add) != 0 {
            return Err(Error::InvalidEdid);
        }
        Ok(bytes)
    }

    fn check_mode(&self) -> Result<bool, Error> {
        let base = self.edid_block(0)?;
        if base[..8] != [0, 255, 255, 255, 255, 255, 255, 0] {
            return Err(Error::InvalidEdid);
        }
        let base_mode = detailed_timings(&base[54..126]);
        let extension = match base[126] {
            0 => Capabilities::default(),
            _ => match self.edid_block(128) {
                Ok(block) => cta(&block),
                Err(_) if base_mode => Capabilities::default(),
                Err(e) => return Err(e),
            },
        };
        (base_mode || extension.mode)
            .then_some(extension.scdc)
            .ok_or(Error::UnsupportedMode)
    }

    pub(super) fn sink(&self) -> Result<bool, Error> {
        // VO1_CON3 selects HDMI0 and the external DDC inputs. CON9 grants
        // the port to the transmitter. HPD is routed via SYS_GRF_SOC_CON7.
        masked(self.vo1, 0x0c, 0x2e00, 0x2e00);
        masked(self.sys, 0x31c, 0x3000, 0x3000);
        masked(self.vo1, 0x24, 1 << 10, 1 << 10);
        for _ in 0..500 {
            if self.connected() {
                break;
            }
            (self.delay_us)(1000);
        }
        if !self.connected() {
            return Err(Error::Disconnected);
        }
        self.tx.write(0x3014, 0u32);
        self.tx.write(0x3024, 0u32);
        self.tx.write(0x80, 428_571_429u32);
        self.tx.write(0xec, 1u32);
        self.tx.write(0xe4, 0x085c_085cu32);
        self.with_ddc(|| self.check_mode())
    }

    fn with_ddc<T>(&self, read: impl FnOnce() -> T) -> T {
        self.tx.write(0x3028, DDC_DONE | DDC_NACK);
        self.tx.write(0x3024, DDC_DONE | DDC_NACK);
        let result = read();
        self.tx.write(0x3024, 0u32);
        self.tx.write(0xec, 1u32);
        self.tx.write(0x3028, DDC_DONE | DDC_NACK);
        result
    }

    pub(super) fn receiver(&self, scdc: bool) -> Receiver {
        if !scdc {
            return Receiver::Unreported;
        }
        // SCDC STATUS_FLAGS_0 reports TMDS clock detection and the
        // three independent channel locks. Allow receiver acquisition.
        self.with_ddc(|| {
            let mut flags = 0;
            for _ in 0..25 {
                let Ok(status) = self.ddc_read(0x54, 0x40) else {
                    return Receiver::ReadFailed;
                };
                flags = status & 15;
                if flags == 15 {
                    return Receiver::Locked;
                }
                (self.delay_us)(20_000);
            }
            Receiver::Unlocked(flags)
        })
    }

    pub(super) fn rgb(&self) {
        masked(self.vo1, 0x10, 1, 0);
        masked(self.vo1, 0x0c, 0x10ff, 0);
        // Select the direct video path for our own, unprotected framebuffer.
        // The plain TMDS source has no content protection engine or session.
        update(self.tx, SOURCE_CONFIG, UNPROTECTED_VIDEO, UNPROTECTED_VIDEO);
        update(self.tx, 0x968, 0x111, 0);
        update(self.tx, 0x864, 0x300, 0x200);
        self.tx.write(0x160, 0u32);
        self.tx.write(0x960, 0u32);
        update(self.tx, 0x44, 1 << 6, 0);

        // AVI InfoFrame (v2, 13 payload bytes), RGB full range, 16:9.
        // The packet scheduler supplies the type. Include it in the checksum.
        let mut packet = [
            0x82u8, 2, 13, 0, 0x10, 0x28, 8, VIC, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        packet[3] = packet.iter().copied().fold(0u8, u8::wrapping_sub);
        self.tx.write(0xbe0, (2u32 << 8) | (13 << 16));
        for (i, word) in packet[3..].as_chunks::<4>().0.iter().enumerate() {
            self.tx.write(0xbe4 + 4 * i, u32::from_le_bytes(*word));
        }
        update(self.tx, 0xa9c, 1 << 12, 0);
        self.tx.write(0xaa8, AVI);
    }

    pub(super) fn unmute(&self) -> Result<(), Error> {
        (self.delay_us)(50_000);
        if !self.connected() {
            return Err(Error::Disconnected);
        }
        let status = self.tx.read::<u32>(0xb0);
        if status & 0x2a != 0 {
            return Err(Error::MissingClock(status));
        }
        self.tx.write(0xaac, 2u32);
        self.tx.write(0xaa8, AVI | GCP);
        Ok(())
    }
}
