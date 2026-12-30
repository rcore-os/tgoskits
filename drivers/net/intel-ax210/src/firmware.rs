//! TY/GF API 72 runtime images and SKU-specific calibration data.
//! The device remains responsible for authenticating the image.

use super::{MAC_TYPE_TY, RF_TYPE_GF};

const SEC_RT: u32 = 19;
const CMD_VERSIONS: u32 = 48;
const IML: u32 = 52;
const HW_TYPE: u32 = 58;
const PNVM_SKU: u32 = 64;
const TY_GF: u32 = (MAC_TYPE_TY >> 4) | ((RF_TYPE_GF >> 12) << 16);

/// Borrowed payloads in Gen3 context order. TLV addresses are excluded.
pub struct Runtime<'a> {
    /// Firmware build identifier for API 72.
    pub build: u32,
    /// LONG_GROUP TX notification version, if declared by the image.
    pub tx_response_version: Option<u8>,
    /// Initial machine loader.
    pub loader: &'a [u8],
    /// LMAC, UMAC and paging payloads, respectively.
    pub sections: [Sections<'a>; 3],
}

/// The device has 64 address slots per group.
pub struct Sections<'a> {
    blocks: [&'a [u8]; 64],
    len: usize,
}

impl<'a> Sections<'a> {
    /// Return the populated slots in firmware order.
    pub fn blocks(&self) -> &[&'a [u8]] {
        &self.blocks[..self.len]
    }

    fn push(&mut self, payload: &'a [u8]) -> Result<(), FirmwareError> {
        if payload.is_empty() || self.len == self.blocks.len() {
            return Err(FirmwareError::Layout);
        }
        self.blocks[self.len] = payload;
        self.len += 1;
        Ok(())
    }
}

/// Invalid or incompatible firmware inputs.
#[derive(Debug, thiserror::Error)]
pub enum FirmwareError {
    /// A header, value or aligned record ran past the end of the file.
    #[error("truncated firmware record")]
    Truncated,
    /// Only the TY/GF API 72 format is supported here.
    #[error("unexpected firmware version or hardware type")]
    Incompatible,
    /// The runtime image cannot be described by the Gen3 context.
    #[error("invalid runtime section layout")]
    Layout,
    /// No matching calibration data is present.
    #[error("missing TY/GF PNVM data")]
    Calibration,
}

fn word(bytes: &[u8]) -> Result<u32, FirmwareError> {
    let value = bytes.first_chunk().ok_or(FirmwareError::Truncated)?;
    Ok(u32::from_le_bytes(*value))
}

fn records<'a>(
    mut bytes: &'a [u8],
    mut visit: impl FnMut(u32, &'a [u8]) -> Result<(), FirmwareError>,
) -> Result<(), FirmwareError> {
    while !bytes.is_empty() {
        let (header, rest) = bytes.split_at_checked(8).ok_or(FirmwareError::Truncated)?;
        let size = word(&header[4..])? as usize;
        let aligned = size
            .checked_next_multiple_of(4)
            .ok_or(FirmwareError::Truncated)?;
        let (data, next) = rest
            .split_at_checked(aligned)
            .ok_or(FirmwareError::Truncated)?;
        visit(word(header)?, &data[..size])?;
        bytes = next;
    }
    Ok(())
}

/// Validate runtime section boundaries before allocating device memory.
pub fn runtime(ucode: &[u8]) -> Result<Runtime<'_>, FirmwareError> {
    let (header, body) = ucode.split_at_checked(88).ok_or(FirmwareError::Truncated)?;
    if !header.starts_with(b"\0\0\0\0IWL\n") || word(&header[72..])? != 72 {
        return Err(FirmwareError::Incompatible);
    }
    let mut sections = [const {
        Sections {
            blocks: [&[]; 64],
            len: 0,
        }
    }; 3];
    let mut group = 0;
    let mut matched = false;
    let mut loader = None;
    let mut tx_response_version = None;
    records(body, |kind, data| {
        match kind {
            CMD_VERSIONS => {
                let (versions, tail) = data.as_chunks::<4>();
                if !tail.is_empty() {
                    return Err(FirmwareError::Layout);
                }
                for &[cmd, group, _, notification] in versions {
                    if (cmd, group) == (0x1c, 1)
                        && tx_response_version.replace(notification).is_some()
                    {
                        return Err(FirmwareError::Layout);
                    }
                }
            }
            IML if loader.is_none() && !data.is_empty() => loader = Some(data),
            IML => return Err(FirmwareError::Layout),
            HW_TYPE => {
                if data.len() != 12 || word(data)? != TY_GF {
                    return Err(FirmwareError::Incompatible);
                }
                matched = true;
            }
            SEC_RT => match word(data)? {
                0xffff_cccc if group == 0 => group = 1,
                0xaaaa_bbbb if group == 1 => group = 2,
                0xffff_cccc | 0xaaaa_bbbb => return Err(FirmwareError::Layout),
                _ if data.len() <= 4 + 32 * 1024 => sections[group].push(&data[4..])?,
                _ => return Err(FirmwareError::Layout),
            },
            _ => {}
        }
        Ok(())
    })?;
    if !matched || sections.iter().any(|group| group.blocks().is_empty()) {
        return Err(FirmwareError::Layout);
    }
    Ok(Runtime {
        build: word(&header[76..])?,
        tx_response_version,
        loader: loader.ok_or(FirmwareError::Layout)?,
        sections,
    })
}

/// Count usable TY/GF calibration sections without guessing the device SKU.
pub fn candidates(pnvm: &[u8]) -> Result<usize, FirmwareError> {
    let mut count = 0;
    visit_calibration(pnvm, |_, _| {
        count += 1;
        Ok(())
    })?;
    if count == 0 {
        return Err(FirmwareError::Calibration);
    }
    Ok(count)
}

/// Select the exact SKU supplied by an ALIVE v5 or v6 notification.
/// The returned payloads are concatenated in order for the PNVM transfer.
pub fn calibration<'a>(pnvm: &'a [u8], alive: &[u8]) -> Result<Sections<'a>, FirmwareError> {
    // fw/api/alive.h: status and flags, two 48-byte LMACs, then a 16-byte UMAC.
    if !matches!(alive.len(), 128 | 144) || !alive.starts_with(&0xcafe_u16.to_le_bytes()) {
        return Err(FirmwareError::Incompatible);
    }
    let sku = &alive[116..128];
    if sku == [0; 12] {
        return Err(FirmwareError::Calibration);
    }
    let mut selected = None;
    visit_calibration(pnvm, |id, blocks| {
        if id == sku && selected.replace(blocks).is_some() {
            return Err(FirmwareError::Calibration);
        }
        Ok(())
    })?;
    selected.ok_or(FirmwareError::Calibration)
}

fn visit_calibration<'a>(
    pnvm: &'a [u8],
    mut visit: impl FnMut(&[u8], Sections<'a>) -> Result<(), FirmwareError>,
) -> Result<(), FirmwareError> {
    let empty = || Sections {
        blocks: [&[]; 64],
        len: 0,
    };
    let mut sku = None;
    let mut compatible = false;
    let mut blocks = empty();
    records(pnvm, |kind, data| {
        match kind {
            PNVM_SKU => {
                if data.len() != 12 {
                    return Err(FirmwareError::Calibration);
                }
                if let Some(id) = sku.replace(data)
                    && compatible
                    && !blocks.blocks().is_empty()
                {
                    visit(id, core::mem::replace(&mut blocks, empty()))?;
                } else {
                    blocks = empty();
                }
                compatible = false;
            }
            HW_TYPE if data.len() == 12 => compatible |= word(data)? == TY_GF,
            HW_TYPE => return Err(FirmwareError::Calibration),
            SEC_RT if sku.is_some() && word(data)? != 0xdddd_eeee => {
                blocks.push(&data[4..])?;
            }
            _ => {}
        }
        Ok(())
    })?;
    if let Some(id) = sku
        && compatible
        && !blocks.blocks().is_empty()
    {
        visit(id, blocks)?;
    }
    Ok(())
}
