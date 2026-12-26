//! axloader-owned OTA metadata. someboot transports these opaque bytes.
use super::Slot;

/// OTA slot and generation metadata passed through someboot handoff bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaHandoff {
    /// Slot selected for the next boot.
    pub slot: Slot,
    /// OTA state generation associated with this handoff.
    pub generation: u64,
}

impl OtaHandoff {
    /// Encodes the handoff into nine bytes: one slot byte followed by the
    /// little-endian generation.
    pub fn encode(self) -> [u8; 9] {
        let mut bytes = [0; 9];
        bytes[0] = self.slot as u8;
        bytes[1..].copy_from_slice(&self.generation.to_le_bytes());
        bytes
    }

    /// Decodes exactly nine bytes into an OTA handoff.
    ///
    /// Fails if the input length is not nine bytes or the slot byte is neither
    /// zero (`A`) nor one (`B`).
    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() != 9 {
            return Err("invalid OTA metadata length");
        }
        let slot = match bytes[0] {
            0 => Slot::A,
            1 => Slot::B,
            _ => return Err("invalid OTA metadata slot"),
        };
        Ok(Self {
            slot,
            generation: u64::from_le_bytes(bytes[1..].try_into().unwrap()),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ota_metadata_is_exact_and_application_owned() {
        let value = OtaHandoff {
            slot: Slot::B,
            generation: 17,
        };
        assert_eq!(OtaHandoff::decode(&value.encode()), Ok(value));
        assert!(OtaHandoff::decode(&[2; 9]).is_err());
        assert!(OtaHandoff::decode(&[0; 10]).is_err());
    }
}
