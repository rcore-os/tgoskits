use core::hint::spin_loop;

use tock_registers::{interfaces::*, register_structs, registers::*};

use crate::{VirtAddr, arch};

/// Byte offset of `GITS_TRANSLATER`, the ITS doorbell used for MSI writes.
pub const GITS_TRANSLATER_OFFSET: u64 = 0x10040;
/// Size in bytes of one `ItsCommand` entry in the ITS command queue.
pub const ITS_COMMAND_SIZE: usize = core::mem::size_of::<ItsCommand>();

register_structs! {
    /// Memory-mapped GICv3 ITS register frame.
    #[allow(non_snake_case)]
    pub ItsRegs {
        /// Control register controlling ITS operation and quiescence.
        (0x0000 => pub CTLR: ReadWrite<u32, CTLR::Register>),
        /// ITS implementer identification register.
        (0x0004 => pub IIDR: ReadOnly<u32>),
        /// ITS type register describing implemented LPI capabilities.
        (0x0008 => pub TYPER: ReadOnly<u64, TYPER::Register>),
        (0x0010 => _rsv0),
        /// ITS multiprocessor-affinity identification register.
        (0x0018 => pub MPIDR: ReadOnly<u64>),
        (0x0020 => _rsv1: [u32; 24]),
        /// Command-queue base address and configuration register.
        (0x0080 => pub CBASER: ReadWrite<u64, CBASER::Register>),
        /// Command-queue write-pointer register.
        (0x0088 => pub CWRITER: ReadWrite<u64, CWRITER::Register>),
        /// Command-queue read-pointer register.
        (0x0090 => pub CREADR: ReadOnly<u64, CREADR::Register>),
        (0x0098 => _rsv2: [u32; 26]),
        /// Table base-address registers for device and collection tables.
        (0x0100 => pub BASER: [ReadWrite<u64, BASER::Register>; 8]),
        (0x0140 => _rsv3: [u32; 16320]),
        /// MSI translation doorbell register.
        (0x10040 => pub TRANSLATER: WriteOnly<u32>),
        (0x10044 => @END),
    }
}

crate::documented_bitfields! [
    @pascal_fields
    u32,
    /// Bitfields for the ITS control register (`GITS_CTLR`).
    pub CTLR [
        /// Enables ITS command processing when set.
        Enabled OFFSET(0) NUMBITS(1) [],
        /// Reports whether the ITS is in implementation-defined mode.
        ImDe OFFSET(1) NUMBITS(1) [],
        /// Identifies this ITS instance in a multi-ITS system.
        ITSNumber OFFSET(4) NUMBITS(4) [],
        /// Set when all queued ITS commands have completed and the ITS is idle.
        Quiescent OFFSET(31) NUMBITS(1) [],
    ],
];

crate::documented_bitfields! [
    @pascal_fields
    u64,
    /// Bitfields for the ITS type register (`GITS_TYPER`).
    pub TYPER [
        /// Reports whether the ITS supports physical LPIs.
        PhysicalLPIs OFFSET(0) NUMBITS(1) [],
        /// Reports whether the ITS supports virtual LPIs.
        VirtualLPIs OFFSET(1) NUMBITS(1) [],
        /// Number of bytes in each interrupt-translation-table entry, minus one.
        ITTEntrySize OFFSET(4) NUMBITS(4) [],
        /// Encoded number of interrupt/event identifier bits, minus one.
        IDbits OFFSET(8) NUMBITS(5) [],
        /// Encoded number of DeviceID bits, minus one.
        Devbits OFFSET(13) NUMBITS(5) [],
        /// Indicates that collection targets are physical addresses.
        PTA OFFSET(19) NUMBITS(1) [],
        /// Hardware collection count reported by the ITS.
        HCC OFFSET(24) NUMBITS(8) [],
    ],
    /// Bitfields for the command-queue base register (`GITS_CBASER`).
    pub CBASER [
        /// Queue size in 4 KiB pages minus one (values 0..=255 mean 1..=256).
        Size OFFSET(0) NUMBITS(8) [],
        /// Shareability domain applied to command-queue memory accesses.
        Shareability OFFSET(10) NUMBITS(2) [
            /// Access is non-shareable.
            NonShareable = 0,
            /// Access is inner-shareable.
            InnerShareable = 0b01,
            /// Access is outer-shareable.
            OuterShareable = 0b10,
        ],
        /// Command-queue physical base address in 4 KiB units.
        PhysicalAddress OFFSET(12) NUMBITS(40) [],
        /// Outer cacheability attribute for command-queue accesses.
        OuterCache OFFSET(53) NUMBITS(3) [
            /// Command-queue accesses are non-cacheable.
            NonCacheable = 0b001,
            /// Read-allocate, write-allocate, write-back cacheability.
            RaWaWb = 0b111,
        ],
        /// Inner cacheability attribute for command-queue accesses.
        InnerCache OFFSET(59) NUMBITS(3) [
            /// Command-queue accesses are non-cacheable.
            NonCacheable = 0b001,
            /// Read-allocate, write-allocate, write-back cacheability.
            RaWaWb = 0b111,
        ],
        /// Marks the command-queue base register contents as valid.
        Valid OFFSET(63) NUMBITS(1) [],
    ],
    /// Bitfields for the command-queue write-pointer register (`GITS_CWRITER`).
    pub CWRITER [
        /// Retry bit used when re-presenting a command that was not accepted.
        Retry OFFSET(0) NUMBITS(1) [],
        /// Write offset into the command queue in 32-byte command units.
        Offset OFFSET(5) NUMBITS(15) [],
    ],
    /// Bitfields for the command-queue read-pointer register (`GITS_CREADR`).
    pub CREADR [
        /// Indicates that the ITS command-queue reader has stalled.
        Stalled OFFSET(0) NUMBITS(1) [],
        /// Read offset into the command queue in 32-byte command units.
        Offset OFFSET(5) NUMBITS(15) [],
    ],
    /// Bitfields for the ITS table base-address registers (`GITS_BASER<n>`).
    pub BASER [
        /// Table size in 4 KiB pages minus one (values 0..=255 mean 1..=256).
        Size OFFSET(0) NUMBITS(8) [],
        /// Granule size used for indirect table pages.
        PageSize OFFSET(8) NUMBITS(2) [
            /// Indirect table pages are 4 KiB.
            Size4K = 0,
            /// Indirect table pages are 16 KiB.
            Size16K = 1,
            /// Indirect table pages are 64 KiB.
            Size64K = 2,
        ],
        /// Shareability domain applied to table memory accesses.
        Shareability OFFSET(10) NUMBITS(2) [
            /// Access is non-shareable.
            NonShareable = 0,
            /// Access is inner-shareable.
            InnerShareable = 0b01,
            /// Access is outer-shareable.
            OuterShareable = 0b10,
        ],
        /// Table physical base address in 4 KiB units.
        PhysicalAddress OFFSET(12) NUMBITS(36) [],
        /// Number of bytes per table entry, minus one.
        EntrySize OFFSET(48) NUMBITS(5) [],
        /// Outer cacheability attribute for table accesses.
        OuterCache OFFSET(53) NUMBITS(3) [
            /// Table accesses are non-cacheable.
            NonCacheable = 0b001,
            /// Read-allocate, write-allocate, write-back cacheability.
            RaWaWb = 0b111,
        ],
        /// Table kind selected by this base register.
        Type OFFSET(56) NUMBITS(3) [
            /// No table is configured.
            None = 0,
            /// Device translation table.
            Device = 1,
            /// Virtual CPU table.
            Vcpu = 2,
            /// Collection table.
            Collection = 4,
        ],
        /// Inner cacheability attribute for table accesses.
        InnerCache OFFSET(59) NUMBITS(3) [
            /// Table accesses are non-cacheable.
            NonCacheable = 0b001,
            /// Read-allocate, write-allocate, write-back cacheability.
            RaWaWb = 0b111,
        ],
        /// Enables two-level indirect table indexing when set.
        Indirect OFFSET(62) NUMBITS(1) [],
        /// Marks the table base register contents as valid.
        Valid OFFSET(63) NUMBITS(1) [],
    ],
];

/// Kind of lookup table selected by a `GITS_BASER` register.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ItsTableType {
    /// Device translation table mapping DeviceIDs to interrupt translation tables.
    Device,
    /// Collection table mapping collection IDs to PE targets.
    Collection,
}

impl ItsTableType {
    const fn baser_value(self) -> u64 {
        match self {
            Self::Device => 1,
            Self::Collection => 4,
        }
    }
}

/// One 32-byte little-endian command for the GICv3 ITS command queue.
#[repr(C, align(32))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ItsCommand {
    raw: [u64; 4],
}

impl ItsCommand {
    /// Returns the four command words in little-endian byte order for queue storage.
    pub const fn raw(self) -> [u64; 4] {
        self.raw
    }

    /// Encodes a MAPD command mapping `device_id` to the ITT at `itt_phys`.
    ///
    /// `event_count` is rounded up to a power of two with a minimum of two
    /// entries before encoding the ITT size field.
    pub fn mapd(device_id: u32, itt_phys: u64, event_count: u32, valid: bool) -> Self {
        let mut cmd = Self::opcode(0x08);
        cmd.encode_device(device_id);
        cmd.encode_size(itt_size_field(event_count));
        cmd.encode_itt(itt_phys);
        cmd.encode_valid(valid);
        cmd.le()
    }

    /// Encodes a MAPC command mapping `collection` to `target_address`.
    ///
    /// When `valid` is `false`, the command invalidates the collection entry.
    pub fn mapc(collection: u16, target_address: u64, valid: bool) -> Self {
        let mut cmd = Self::opcode(0x09);
        cmd.encode_collection(collection);
        cmd.encode_target(target_address);
        cmd.encode_valid(valid);
        cmd.le()
    }

    /// Encodes a MAPTI command mapping a device/event pair to `physical_id` in `collection`.
    pub fn mapti(device_id: u32, event_id: u32, physical_id: u32, collection: u16) -> Self {
        let mut cmd = Self::opcode(0x0a);
        cmd.encode_device(device_id);
        cmd.encode_event(event_id);
        cmd.encode_physical(physical_id);
        cmd.encode_collection(collection);
        cmd.le()
    }

    /// Encodes a MOVI command that retargets a device/event pair to `collection`.
    pub fn movi(device_id: u32, event_id: u32, collection: u16) -> Self {
        let mut cmd = Self::opcode(0x01);
        cmd.encode_device(device_id);
        cmd.encode_event(event_id);
        cmd.encode_collection(collection);
        cmd.le()
    }

    /// Encodes an INV command invalidating translations for a device/event pair.
    pub fn inv(device_id: u32, event_id: u32) -> Self {
        let mut cmd = Self::opcode(0x0c);
        cmd.encode_device(device_id);
        cmd.encode_event(event_id);
        cmd.le()
    }

    /// Encodes a SYNC command targeting the redistributor at `target_address`.
    pub fn sync(target_address: u64) -> Self {
        let mut cmd = Self::opcode(0x05);
        cmd.encode_target(target_address);
        cmd.le()
    }

    const fn opcode(opcode: u8) -> Self {
        Self {
            raw: [opcode as u64, 0, 0, 0],
        }
    }

    fn encode_device(&mut self, device_id: u32) {
        self.raw[0] |= u64::from(device_id) << 32;
    }

    fn encode_event(&mut self, event_id: u32) {
        self.raw[1] |= u64::from(event_id);
    }

    fn encode_physical(&mut self, physical_id: u32) {
        self.raw[1] |= u64::from(physical_id) << 32;
    }

    fn encode_size(&mut self, size: u8) {
        self.raw[1] |= u64::from(size) & 0x1f;
    }

    fn encode_itt(&mut self, itt_phys: u64) {
        self.raw[2] |= ((itt_phys >> 8) & ((1 << 44) - 1)) << 8;
    }

    fn encode_target(&mut self, target_address: u64) {
        self.raw[2] |= ((target_address >> 16) & ((1 << 36) - 1)) << 16;
    }

    fn encode_collection(&mut self, collection: u16) {
        self.raw[2] |= u64::from(collection);
    }

    fn encode_valid(&mut self, valid: bool) {
        self.raw[2] |= u64::from(valid) << 63;
    }

    fn le(mut self) -> Self {
        for word in &mut self.raw {
            *word = word.to_le();
        }
        self
    }
}

/// Returns the MAPD ITT size encoding for `event_count` entries.
///
/// The count is rounded up to a power of two with a minimum of two, then
/// encoded as `log2(entries) - 1`.
pub fn itt_size_field(event_count: u32) -> u8 {
    let entries = event_count.next_power_of_two();
    let entries = if entries < 2 { 2 } else { entries };
    entries.ilog2().saturating_sub(1) as u8
}

/// Driver view of a mapped GICv3 ITS register frame and its physical base.
pub struct Its {
    base: VirtAddr,
    phys_base: u64,
}

unsafe impl Send for Its {}

impl Its {
    /// Creates a driver for a mapped GICv3 ITS register frame.
    ///
    /// # Safety
    ///
    /// `base` must be a valid mapping of a GICv3 ITS register frame, and
    /// `phys_base` must be the matching physical address used in MSI messages.
    pub const unsafe fn new(base: VirtAddr, phys_base: u64) -> Self {
        Self { base, phys_base }
    }

    /// Returns the physical base address of the ITS register frame.
    pub const fn phys_base(&self) -> u64 {
        self.phys_base
    }

    /// Returns the physical address of the `GITS_TRANSLATER` MSI doorbell.
    pub const fn translater_address(&self) -> u64 {
        self.phys_base + GITS_TRANSLATER_OFFSET
    }

    /// Returns the raw `GITS_TYPER` capability word.
    pub fn typer(&self) -> u64 {
        self.regs().TYPER.get()
    }

    /// Returns the interrupt/event ID width reported by `GITS_TYPER.IDbits` plus one.
    pub fn id_bits(&self) -> u8 {
        self.regs().TYPER.read(TYPER::IDbits) as u8 + 1
    }

    /// Returns the supported DeviceID width (`GITS_TYPER.Devbits` plus one).
    pub fn dev_bits(&self) -> u8 {
        self.regs().TYPER.read(TYPER::Devbits) as u8 + 1
    }

    /// Returns the architectural ITT entry size in bytes.
    pub fn itt_entry_size(&self) -> usize {
        self.regs().TYPER.read(TYPER::ITTEntrySize) as usize + 1
    }

    /// Returns whether the ITS advertises physical LPI support.
    pub fn supports_physical_lpis(&self) -> bool {
        self.regs().TYPER.is_set(TYPER::PhysicalLPIs)
    }

    /// Returns whether collection targets are physical redistributor addresses.
    pub fn uses_physical_collection_target(&self) -> bool {
        self.regs().TYPER.is_set(TYPER::PTA)
    }

    /// Returns the table type configured in `GITS_BASER[index]`.
    ///
    /// Returns `None` for unimplemented or reserved type encodings and panics
    /// when `index` is at least eight.
    pub fn baser_type(&self, index: usize) -> Option<ItsTableType> {
        match self.regs().BASER[index].read(BASER::Type) {
            1 => Some(ItsTableType::Device),
            4 => Some(ItsTableType::Collection),
            _ => None,
        }
    }

    /// Returns the entry size in bytes configured in `GITS_BASER[index]`.
    ///
    /// Panics when `index` is at least eight.
    pub fn baser_entry_size(&self, index: usize) -> usize {
        self.regs().BASER[index].read(BASER::EntrySize) as usize + 1
    }

    /// Programs the ITS command queue with a 4 KiB-granular physical buffer.
    ///
    /// `queue_bytes` is rounded up to 4 KiB pages and clamped to 1..=256
    /// pages. The write pointer is reset to zero and a DSB is issued after
    /// programming `GITS_CBASER`; the caller controls when the ITS is enabled.
    pub fn init_command_queue(&self, queue_phys: u64, queue_bytes: usize) {
        let pages = queue_bytes.div_ceil(4096).clamp(1, 256);
        self.regs().CWRITER.set(0);
        self.regs().CBASER.write(
            CBASER::Valid::SET
                + CBASER::Size.val((pages - 1) as u64)
                + CBASER::PhysicalAddress.val(queue_phys >> 12)
                + CBASER::Shareability::InnerShareable
                + CBASER::InnerCache::RaWaWb
                + CBASER::OuterCache::RaWaWb,
        );
        arch::dsb();
    }

    /// Writes a raw value to `GITS_BASER[index]` and issues a DSB.
    ///
    /// Panics when `index` is at least eight. Software must stop the ITS
    /// before changing an active table base.
    pub fn program_baser(&self, index: usize, value: u64) {
        self.regs().BASER[index].set(value);
        arch::dsb();
    }

    /// Builds a `GITS_BASER` value for a 4 KiB-granular table at `phys`.
    ///
    /// `bytes` is rounded up to 4 KiB pages and clamped to 1..=256 pages. The
    /// result selects inner-shareable, read/write allocate write-back cache
    /// attributes, encodes `entry_size` as `entry_size.saturating_sub(1)`,
    /// and writes `table_type` into the Type field.
    pub fn baser_value(
        table_type: ItsTableType,
        phys: u64,
        bytes: usize,
        entry_size: usize,
    ) -> u64 {
        let pages = bytes.div_ceil(4096).clamp(1, 256);
        (BASER::Valid::SET
            + BASER::Size.val((pages - 1) as u64)
            + BASER::PageSize::Size4K
            + BASER::PhysicalAddress.val(phys >> 12)
            + BASER::Shareability::InnerShareable
            + BASER::InnerCache::RaWaWb
            + BASER::OuterCache::RaWaWb
            + BASER::EntrySize.val(entry_size.saturating_sub(1) as u64))
        .value
            | (table_type.baser_value() << 56)
    }

    /// Enables ITS command processing and synchronizes the instruction stream.
    pub fn enable(&self) {
        self.regs().CTLR.modify(CTLR::Enabled::SET);
        arch::isb();
    }

    /// Disables command processing and waits until the ITS reports quiescent.
    ///
    /// This method spins indefinitely if the hardware never enters the
    /// quiescent state.
    pub fn disable(&self) {
        self.regs().CTLR.modify(CTLR::Enabled::CLEAR);
        arch::isb();
        while !self.regs().CTLR.is_set(CTLR::Quiescent) {
            spin_loop();
        }
    }

    /// Sets the command-queue write offset from a byte offset and issues a DSB.
    ///
    /// The offset is encoded in 32-byte command units, so `byte_offset` is
    /// rounded down to the containing command slot. The caller must keep the
    /// offset within the programmed queue.
    pub fn write_cwriter(&self, byte_offset: usize) {
        self.regs()
            .CWRITER
            .write(CWRITER::Offset.val((byte_offset >> 5) as u64));
        arch::dsb();
    }

    /// Returns the command-queue read offset in bytes.
    pub fn creadr_offset(&self) -> usize {
        (self.regs().CREADR.read(CREADR::Offset) as usize) << 5
    }

    fn regs(&self) -> &ItsRegs {
        unsafe { &*self.base.as_ptr() }
    }
}

#[cfg(test)]
mod tests {
    use super::ItsCommand;

    #[test]
    fn movi_encodes_device_event_and_collection() {
        assert_eq!(
            ItsCommand::movi(0x1234, 0x5678, 0x9abc).raw(),
            [
                (0x01 | (0x1234_u64 << 32)).to_le(),
                0x5678_u64.to_le(),
                0x9abc_u64.to_le(),
                0,
            ]
        );
    }
}
