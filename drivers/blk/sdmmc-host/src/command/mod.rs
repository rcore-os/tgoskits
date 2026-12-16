use crate::data::DataDirection;

/// SD/SDIO/MMC command packet submitted on the CMD line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Command {
    /// Command index placed in the CMD line packet.
    pub index: u8,
    /// 32-bit command argument sent after the command index.
    pub argument: u32,
    /// Response format expected from the card.
    pub response: ResponseType,
}

impl Command {
    /// Creates a command packet with the supplied index, argument, and response.
    pub const fn new(index: u8, argument: u32, response: ResponseType) -> Self {
        Self {
            index,
            argument,
            response,
        }
    }

    /// Returns the command index.
    pub const fn index(self) -> u8 {
        self.index
    }

    /// Returns the 32-bit command argument.
    pub const fn argument(self) -> u32 {
        self.argument
    }

    /// Returns a copy of this command with a different expected response.
    pub const fn with_response(self, response: ResponseType) -> Self {
        Self { response, ..self }
    }

    /// Direction of the data phase that follows this command when it is
    /// unambiguous from the command index alone.
    ///
    /// SDIO CMD53 carries its direction in the argument; CMD6 is also
    /// overloaded between ACMD6 and SWITCH_FUNC, so both return `None`.
    pub const fn data_direction(&self) -> Option<DataDirection> {
        match self.index {
            17 | 18 => Some(DataDirection::Read),
            24 | 25 => Some(DataDirection::Write),
            _ => None,
        }
    }

    /// Size in bytes of the data block when fixed by the command index.
    pub const fn data_block_size(&self) -> Option<u32> {
        match self.index {
            17 | 18 | 24 | 25 => Some(512),
            _ => None,
        }
    }

    /// Compute the SD SPI-mode CRC7 for this command packet.
    pub fn crc7(&self) -> u8 {
        let mut crc: u8 = 0;
        let token: u8 = 0x40 | (self.index & 0x3F);
        crc = crc7_update(crc, token);
        for byte in self.argument.to_be_bytes() {
            crc = crc7_update(crc, byte);
        }
        (crc << 1) | 1
    }

    /// Build the 6-byte SD SPI command packet.
    pub fn to_spi_bytes(&self) -> [u8; 6] {
        let crc = self.crc7();
        let token = 0x40 | (self.index & 0x3F);
        let arg = self.argument.to_be_bytes();
        [token, arg[0], arg[1], arg[2], arg[3], crc]
    }
}

fn crc7_update(crc: u8, byte: u8) -> u8 {
    let mut crc = crc;
    let mut data = byte;
    for _ in 0..8 {
        crc <<= 1;
        if (crc ^ data) & 0x80 != 0 {
            crc ^= 0x89;
        }
        data <<= 1;
    }
    crc
}

/// Command response shape expected from the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResponseType {
    /// The command has no response phase.
    None,
    /// 48-bit R1 response carrying card status with CRC7.
    R1,
    /// R1 response followed by busy signaling on DAT0.
    R1b,
    /// 136-bit R2 response carrying CID or CSD with CRC7.
    R2,
    /// 48-bit R3 response carrying OCR without CRC.
    R3,
    /// 48-bit R4 response carrying SDIO OCR without CRC.
    R4,
    /// 48-bit R5 response carrying SDIO status with CRC7.
    R5,
    /// 48-bit R6 response carrying the relative card address with CRC7.
    R6,
    /// 48-bit R7 response carrying interface-condition status with CRC7.
    R7,
}

/// Raw response words harvested by a host controller.
///
/// ABI:
///
/// - 48-bit responses store their response payload in `words[0]`.
/// - R2/CID/CSD responses store four 32-bit words in most-significant-word
///   first order.
/// - Each word is the big-endian value of the corresponding response bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawResponse {
    /// Response format associated with the captured words.
    pub ty: ResponseType,
    /// Raw response words; word zero carries a 48-bit payload.
    pub words: [u32; 4],
}

impl RawResponse {
    /// Creates a raw response from its format and four captured words.
    pub const fn new(ty: ResponseType, words: [u32; 4]) -> Self {
        Self { ty, words }
    }

    /// Creates an empty response with all words zeroed.
    pub const fn empty() -> Self {
        Self {
            ty: ResponseType::None,
            words: [0; 4],
        }
    }
}
