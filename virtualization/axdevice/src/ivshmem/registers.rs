//! BAR0 register page state of one ivshmem endpoint.
//!
//! The offsets follow the Jailhouse v2 base order and freeze one AxVisor
//! extension: `Event Status` separates a data doorbell from a peer lifecycle
//! epoch change, and the four `Doorbell Source Bitmap` words name up to 128
//! distinct senders so a polling endpoint can drain per-source work without
//! re-reading the whole state page. The adjacent Common Size and Output Size
//! registers publish the frozen BAR2 geometry in bytes. All registers accept
//! only aligned 32-bit accesses; unknown offsets read as zero and ignore
//! writes.

use super::{
    error::IvshmemError,
    link::{LinkProfile, PeerId},
};

/// Size of the BAR0 register page.
///
/// One full page keeps page-granular register mappings (UIO consumers) from
/// exposing neighbouring BARs; this deviates from the 256-byte QEMU BAR0 on
/// purpose.
pub const REGISTER_PAGE_SIZE: u64 = 0x1000;

/// Offset of the read-only peer ID register.
pub const ID_OFFSET: u64 = 0x00;
/// Offset of the read-only maximum-peer-count register.
pub const MAXIMUM_PEERS_OFFSET: u64 = 0x04;
/// Offset of the read/write notification-enable register; only bit 0 is
/// implemented, other bits read as zero and ignore writes.
pub const INTERRUPT_CONTROL_OFFSET: u64 = 0x08;
/// Offset of the write-only doorbell register (`target << 16 | vector`).
pub const DOORBELL_OFFSET: u64 = 0x0c;
/// Offset of the read/write endpoint state register.
pub const STATE_OFFSET: u64 = 0x10;
/// Offset of the write-one-to-clear event status register.
pub const EVENT_STATUS_OFFSET: u64 = 0x14;
/// Offset of the read-only common-section size register in bytes.
pub const COMMON_SIZE_OFFSET: u64 = 0x18;
/// Offset of the read-only per-peer output-section size register in bytes.
pub const OUTPUT_SIZE_OFFSET: u64 = 0x1c;

/// First read-only doorbell-source bitmap word.
///
/// Four adjacent write-one-to-clear words cover the 128 peer identities of the
/// largest supported profile: bit `source % 32` of word `source / 32` records
/// that `source` rang this endpoint's doorbell at least once since the guest
/// last cleared it.
pub const DOORBELL_SOURCE_BITMAP_OFFSET: u64 = 0x40;
/// Number of 32-bit words in the doorbell-source bitmap (128 sources).
pub const DOORBELL_SOURCE_BITMAP_WORDS: usize = 4;

/// Event-status bit: a data doorbell arrived from another peer.
pub const EVENT_STATUS_DOORBELL: u32 = 1 << 0;
/// Event-status bit: another peer's lifecycle epoch changed.
pub const EVENT_STATUS_PEER_EPOCH: u32 = 1 << 1;

/// Every implemented event-status bit; a guest write clears exactly these.
const EVENT_STATUS_IMPLEMENTED: u32 = EVENT_STATUS_DOORBELL | EVENT_STATUS_PEER_EPOCH;

const INTERRUPT_CONTROL_ENABLE: u32 = 1;

/// Mutable BAR0 register state of one endpoint.
///
/// ID, Maximum Peers, and section geometry come from the frozen link profile
/// and are passed to [`read`](Self::read) so this type stays pure mutable
/// state.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct IvshmemRegisters {
    interrupt_control: u32,
    state: u32,
    event_status: u32,
    /// Per-source doorbell bits, indexed by `source / 32`.
    doorbell_sources: [u32; DOORBELL_SOURCE_BITMAP_WORDS],
}

impl IvshmemRegisters {
    /// Creates power-on registers with notification disabled and no pending
    /// event.
    pub const fn new() -> Self {
        Self {
            interrupt_control: 0,
            state: 0,
            event_status: 0,
            doorbell_sources: [0; DOORBELL_SOURCE_BITMAP_WORDS],
        }
    }

    /// Clears locally mutable registers without touching the shared backing.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Returns whether interrupt notification is enabled for this endpoint.
    pub const fn notifications_enabled(&self) -> bool {
        self.interrupt_control & INTERRUPT_CONTROL_ENABLE != 0
    }

    /// Records one doorbell from `source`.
    ///
    /// The endpoint sets the shared pending bit and the sender's own bitmap
    /// bit, so a guest that only consumes the bitmap still observes the event.
    /// Sources outside the bitmap therefore keep the pending bit but gain no
    /// bitmap entry; the link profile never routes those. A plain write
    /// suffices: the release-order contract requires producers to finish
    /// shared-memory writes before ringing the doorbell, so no register-level
    /// atomic is needed here.
    pub fn record_doorbell(&mut self, source: PeerId) {
        let source = usize::from(source.value());
        let word = source / 32;
        if let Some(bits) = self.doorbell_sources.get_mut(word) {
            *bits |= 1 << (source % 32);
        }
        self.event_status |= EVENT_STATUS_DOORBELL;
    }

    /// Records one peer lifecycle epoch change observed by this endpoint.
    ///
    /// Multiple epoch changes merge into this single bit by design; the state
    /// page epoch table remains the source of truth for which peer changed.
    pub fn record_epoch_change(&mut self) {
        self.event_status |= EVENT_STATUS_PEER_EPOCH;
    }

    /// Reads one aligned Dword of the BAR0 register page.
    ///
    /// A zero output size means section geometry is unavailable, so clients
    /// must not infer section boundaries from the peer count alone.
    pub fn read(
        &self,
        offset: u64,
        peer: PeerId,
        profile: LinkProfile,
    ) -> Result<u32, IvshmemError> {
        Self::validate_access(offset)?;
        Ok(match offset {
            ID_OFFSET => peer.value().into(),
            MAXIMUM_PEERS_OFFSET => profile.max_peers().into(),
            INTERRUPT_CONTROL_OFFSET => self.interrupt_control,
            // The doorbell is write-only by specification.
            DOORBELL_OFFSET => 0,
            STATE_OFFSET => self.state,
            EVENT_STATUS_OFFSET => self.event_status,
            COMMON_SIZE_OFFSET => {
                u32::try_from(profile.common_size()).map_err(|_| IvshmemError::InvalidProfile {
                    detail: "common size does not fit the BAR0 geometry register".into(),
                })?
            }
            OUTPUT_SIZE_OFFSET => {
                u32::try_from(profile.output_size()).map_err(|_| IvshmemError::InvalidProfile {
                    detail: "output size does not fit the BAR0 geometry register".into(),
                })?
            }
            offset => match Self::doorbell_source_word(offset) {
                Some(word) => self.doorbell_sources[word],
                None => 0,
            },
        })
    }

    /// Writes one aligned Dword of the BAR0 register page.
    ///
    /// Doorbell writes never reach this method: the endpoint adapter routes
    /// them through the link before any register lock is taken, so this
    /// state machine only sees the registers it owns.
    pub fn write(&mut self, offset: u64, value: u32) -> Result<(), IvshmemError> {
        Self::validate_access(offset)?;
        match offset {
            INTERRUPT_CONTROL_OFFSET => self.interrupt_control = value & INTERRUPT_CONTROL_ENABLE,
            STATE_OFFSET => self.state = value,
            EVENT_STATUS_OFFSET => self.event_status &= !(value & EVENT_STATUS_IMPLEMENTED),
            // Read-only registers and unknown offsets ignore writes; the
            // doorbell-source words are write-one-to-clear like Event Status.
            offset => {
                if let Some(word) = Self::doorbell_source_word(offset) {
                    self.doorbell_sources[word] &= !value;
                }
            }
        }
        Ok(())
    }

    /// Maps one BAR0 offset to its doorbell-source bitmap word index.
    const fn doorbell_source_word(offset: u64) -> Option<usize> {
        let relative = offset.wrapping_sub(DOORBELL_SOURCE_BITMAP_OFFSET);
        if relative.is_multiple_of(4) && (relative / 4) < DOORBELL_SOURCE_BITMAP_WORDS as u64 {
            Some((relative / 4) as usize)
        } else {
            None
        }
    }

    const fn validate_access(offset: u64) -> Result<(), IvshmemError> {
        if offset.is_multiple_of(4) && offset < REGISTER_PAGE_SIZE {
            Ok(())
        } else {
            Err(IvshmemError::InvalidRegisterAccess {
                offset,
                page_size: REGISTER_PAGE_SIZE,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;

    use super::*;

    const PEER: PeerId = PeerId::new(1);
    const PROFILE: LinkProfile = LinkProfile::baseline();

    #[test]
    fn reads_identity_and_geometry_from_the_link_not_from_mutable_state() {
        let registers = IvshmemRegisters::new();
        assert_eq!(registers.read(ID_OFFSET, PEER, PROFILE).unwrap(), 1);
        assert_eq!(
            registers.read(MAXIMUM_PEERS_OFFSET, PEER, PROFILE).unwrap(),
            2
        );
        assert_eq!(
            registers.read(COMMON_SIZE_OFFSET, PEER, PROFILE).unwrap(),
            0
        );
        assert_eq!(
            registers.read(OUTPUT_SIZE_OFFSET, PEER, PROFILE).unwrap(),
            0x7000
        );
        // Identity registers are read-only.
        let mut registers = registers;
        registers.write(ID_OFFSET, 0xffff).unwrap();
        registers.write(MAXIMUM_PEERS_OFFSET, 0xffff).unwrap();
        registers.write(COMMON_SIZE_OFFSET, 0xffff).unwrap();
        registers.write(OUTPUT_SIZE_OFFSET, 0xffff).unwrap();
        assert_eq!(registers.read(ID_OFFSET, PEER, PROFILE).unwrap(), 1);
        assert_eq!(
            registers.read(MAXIMUM_PEERS_OFFSET, PEER, PROFILE).unwrap(),
            2
        );
        assert_eq!(
            registers.read(COMMON_SIZE_OFFSET, PEER, PROFILE).unwrap(),
            0
        );
        assert_eq!(
            registers.read(OUTPUT_SIZE_OFFSET, PEER, PROFILE).unwrap(),
            0x7000
        );
    }

    #[test]
    fn interrupt_control_keeps_only_the_enable_bit() {
        let mut registers = IvshmemRegisters::new();
        registers
            .write(INTERRUPT_CONTROL_OFFSET, 0xffff_ffff)
            .unwrap();
        assert_eq!(
            registers
                .read(INTERRUPT_CONTROL_OFFSET, PEER, PROFILE)
                .unwrap(),
            INTERRUPT_CONTROL_ENABLE
        );
        registers.write(INTERRUPT_CONTROL_OFFSET, 0).unwrap();
        assert_eq!(
            registers
                .read(INTERRUPT_CONTROL_OFFSET, PEER, PROFILE)
                .unwrap(),
            0
        );
    }

    #[test]
    fn state_register_stores_the_full_dword() {
        let mut registers = IvshmemRegisters::new();
        registers.write(STATE_OFFSET, 0xdead_beef).unwrap();
        assert_eq!(
            registers.read(STATE_OFFSET, PEER, PROFILE).unwrap(),
            0xdead_beef
        );
    }

    #[test]
    fn doorbell_reads_zero_and_ignores_writes() {
        let mut registers = IvshmemRegisters::new();
        registers.write(DOORBELL_OFFSET, 0x0001_0002).unwrap();
        assert_eq!(registers.read(DOORBELL_OFFSET, PEER, PROFILE).unwrap(), 0);
        // The ignored doorbell must not leak into neighbour registers.
        assert_eq!(registers.state, 0);
        assert_eq!(registers.interrupt_control, 0);
    }

    #[test]
    fn event_status_starts_clear_and_only_clears_on_write_one() {
        let mut registers = IvshmemRegisters::new();
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            0
        );
        registers.record_doorbell(PeerId::new(0));
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_DOORBELL
        );
        // Writing zero does not clear the pending bit (W1C semantics).
        registers.write(EVENT_STATUS_OFFSET, 0).unwrap();
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_DOORBELL
        );
        registers.write(EVENT_STATUS_OFFSET, 0xffff_ffff).unwrap();
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            0
        );
    }

    #[test]
    fn repeated_doorbells_merge_into_one_pending_bit() {
        let mut registers = IvshmemRegisters::new();
        registers.record_doorbell(PeerId::new(1));
        registers.record_doorbell(PeerId::new(1));
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_DOORBELL
        );
        // Recording after a W1C clear pends the bit again.
        registers
            .write(EVENT_STATUS_OFFSET, EVENT_STATUS_DOORBELL)
            .unwrap();
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            0
        );
        registers.record_doorbell(PeerId::new(1));
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_DOORBELL
        );
    }

    #[test]
    fn doorbell_and_epoch_events_are_independent_status_bits() {
        let mut registers = IvshmemRegisters::new();
        registers.record_epoch_change();
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_PEER_EPOCH
        );
        registers.record_doorbell(PeerId::new(0));
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_PEER_EPOCH | EVENT_STATUS_DOORBELL
        );

        // W1C keeps a bit the guest did not acknowledge.
        registers
            .write(EVENT_STATUS_OFFSET, EVENT_STATUS_DOORBELL)
            .unwrap();
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_PEER_EPOCH
        );
        // Unimplemented status bits are not writable: only defined bits clear.
        registers.write(EVENT_STATUS_OFFSET, 0xffff_fffc).unwrap();
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_PEER_EPOCH
        );
        registers.write(EVENT_STATUS_OFFSET, 0xffff_ffff).unwrap();
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            0
        );
    }

    #[test]
    fn doorbell_sources_name_each_sender_in_its_bitmap_word() {
        let mut registers = IvshmemRegisters::new();
        for offset in [0x40, 0x44, 0x48, 0x4c] {
            assert_eq!(registers.read(offset, PEER, PROFILE).unwrap(), 0);
        }

        // Source 0 lives in word 0 bit 0; source 31 in the same word's top bit;
        // source 32 opens word 1; the largest profile peer (99) fits word 3.
        for source in [0u16, 31, 32, 63, 99] {
            registers.record_doorbell(PeerId::new(source));
        }
        assert_eq!(
            registers
                .read(DOORBELL_SOURCE_BITMAP_OFFSET, PEER, PROFILE)
                .unwrap(),
            1 | (1 << 31)
        );
        assert_eq!(
            registers
                .read(DOORBELL_SOURCE_BITMAP_OFFSET + 4, PEER, PROFILE)
                .unwrap(),
            1 | (1 << 31)
        );
        assert_eq!(
            registers
                .read(DOORBELL_SOURCE_BITMAP_OFFSET + 8, PEER, PROFILE)
                .unwrap(),
            0
        );
        assert_eq!(
            registers
                .read(DOORBELL_SOURCE_BITMAP_OFFSET + 12, PEER, PROFILE)
                .unwrap(),
            1 << (99 % 32)
        );
        // The same doorbell also pends the shared status bit.
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_DOORBELL
        );

        // Each word clears independently and only on write-one.
        registers.write(DOORBELL_SOURCE_BITMAP_OFFSET, 0).unwrap();
        assert_eq!(
            registers
                .read(DOORBELL_SOURCE_BITMAP_OFFSET, PEER, PROFILE)
                .unwrap(),
            1 | (1 << 31)
        );
        registers.write(DOORBELL_SOURCE_BITMAP_OFFSET, 1).unwrap();
        assert_eq!(
            registers
                .read(DOORBELL_SOURCE_BITMAP_OFFSET, PEER, PROFILE)
                .unwrap(),
            1 << 31
        );
        registers
            .write(DOORBELL_SOURCE_BITMAP_OFFSET + 4, 0xffff_ffff)
            .unwrap();
        assert_eq!(
            registers
                .read(DOORBELL_SOURCE_BITMAP_OFFSET + 4, PEER, PROFILE)
                .unwrap(),
            0
        );
        // A cleared bitmap word does not disturb the shared status bit.
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            EVENT_STATUS_DOORBELL
        );
    }

    #[test]
    fn unknown_aligned_offsets_read_zero_and_ignore_writes() {
        let mut registers = IvshmemRegisters::new();
        for offset in [0x20, 0x800, REGISTER_PAGE_SIZE - 4] {
            registers.write(offset, 0xffff).unwrap();
            assert_eq!(registers.read(offset, PEER, PROFILE).unwrap(), 0);
        }
    }

    #[test]
    fn rejects_unaligned_and_out_of_page_accesses() {
        let registers = IvshmemRegisters::new();
        let expected = |offset: u64| IvshmemError::InvalidRegisterAccess {
            offset,
            page_size: REGISTER_PAGE_SIZE,
        };
        for offset in [
            1,
            2,
            3,
            5,
            0x102,
            REGISTER_PAGE_SIZE,
            REGISTER_PAGE_SIZE + 4,
        ] {
            assert_eq!(registers.read(offset, PEER, PROFILE), Err(expected(offset)));
        }
        assert_eq!(
            format!("{}", expected(2)),
            "ivshmem register access at offset 0x2 is not an aligned 32-bit offset inside the \
             0x1000-byte register page"
        );
    }

    #[test]
    fn reset_clears_local_registers_only() {
        let mut registers = IvshmemRegisters::new();
        registers.write(INTERRUPT_CONTROL_OFFSET, 1).unwrap();
        registers.write(STATE_OFFSET, 0x1234).unwrap();
        registers.record_doorbell(PeerId::new(7));
        registers.record_epoch_change();
        registers.reset();
        assert_eq!(registers, IvshmemRegisters::new());
        assert_eq!(
            registers.read(EVENT_STATUS_OFFSET, PEER, PROFILE).unwrap(),
            0
        );
        assert_eq!(
            registers
                .read(DOORBELL_SOURCE_BITMAP_OFFSET, PEER, PROFILE)
                .unwrap(),
            0
        );
    }
}
