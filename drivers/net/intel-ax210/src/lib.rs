//! Intel AX210 identification using the always-accessible PCIe CSR window.
#![no_std]

pub mod firmware;
pub mod gen3;

pub use mmio_api::Mmio;

const CSR_GP_CNTRL: usize = 0x024;
const CSR_HW_REV: usize = 0x028;
const CSR_HW_RF_ID: usize = 0x09c;
const HW_RF_KILL_SW: u32 = 1 << 27;
const MAC_TYPE_TY: u32 = 0x420;
const RF_TYPE_GF: u32 = 0x10d000;

/// Minimum BAR0 span required for the identification registers.
pub const CSR_BYTES: usize = CSR_HW_RF_ID + size_of::<u32>();

/// A snapshot of the discrete TY MAC and GF radio before firmware startup.
#[derive(Debug)]
pub struct Identity {
    /// Raw CSR_HW_REV, including silicon stepping.
    pub revision: u32,
    /// Raw CSR_HW_RF_ID, including RF stepping and options.
    pub radio: u32,
    /// True if the hardware switch inhibits radio operation.
    pub rf_kill: bool,
}

/// Reasons why a PCI candidate cannot be identified as a TY/GF device.
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    /// BAR0 must cover the complete aligned register window.
    #[error("invalid BAR0 mapping")]
    InvalidBar,
    /// An inaccessible endpoint can return all bits set.
    #[error("device unavailable during CSR read")]
    Unavailable,
    /// The PCI identifier alone does not select the radio firmware.
    #[error("unsupported MAC/RF combination {revision:#x}/{radio:#x}")]
    Unsupported { revision: u32, radio: u32 },
}

/// Returns whether this endpoint can be an AX210. Confirm with [`identify`].
pub const fn matches_pci(vendor: u16, device: u16) -> bool {
    vendor == 0x8086 && device == 0x2725
}

/// Reads only non-destructive identification and switch registers in BAR0.
/// The caller keeps PCI memory decoding enabled throughout the call.
pub fn identify(bar: &Mmio) -> Result<Identity, ProbeError> {
    if bar.size() < CSR_BYTES || !bar.as_ptr().cast::<u32>().is_aligned() {
        return Err(ProbeError::InvalidBar);
    }
    let read = |offset| u32::from_le(bar.read::<u32>(offset));
    let revision = read(CSR_HW_REV);
    let radio = read(CSR_HW_RF_ID);
    let control = read(CSR_GP_CNTRL);
    if [revision, radio, control].contains(&u32::MAX) {
        return Err(ProbeError::Unavailable);
    }
    // iwl-csr.h: MAC type occupies bits 15:4 and RF type bits 23:12.
    if revision & 0xfff0 != MAC_TYPE_TY || radio & 0xfff000 != RF_TYPE_GF {
        return Err(ProbeError::Unsupported { revision, radio });
    }
    Ok(Identity {
        revision,
        radio,
        rf_kill: control & HW_RF_KILL_SW == 0,
    })
}
