use alloc::string::String;

/// Caller-supplied identifier carried into volumes discovered on one disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct DiskId(pub u64);

/// One-based partition number within a disk, or zero for a raw whole disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PartitionId(pub u32);

/// A contiguous volume region expressed in logical block units.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockRegion {
    /// First logical block address of the volume.
    pub start_block: u64,
    /// Number of logical blocks in the volume.
    pub num_blocks: u64,
}

impl BlockRegion {
    /// Creates a volume region from its starting block and block count.
    pub const fn new(start_block: u64, num_blocks: u64) -> Self {
        Self {
            start_block,
            num_blocks,
        }
    }
}

/// Partition-table format that produced a [`BlockVolume`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionTableKind {
    /// Whole-disk fallback used when no partition data volume is available.
    Raw,
    /// Partition discovered from a validated GUID Partition Table.
    Gpt,
    /// Partition discovered from a Master Boot Record or extended chain.
    Mbr,
}

/// Textual partition identifier formatted according to the table kind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PartitionUuid(pub String);

/// Partition name decoded from GPT entry metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PartitionLabel(pub String);

/// Metadata for one volume discovered on a block device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockVolume {
    /// Identifier of the disk that contains this volume.
    pub disk_id: DiskId,
    /// One-based partition number, or zero for a raw whole-disk volume.
    pub partition_id: PartitionId,
    /// Logical block range occupied by the volume.
    pub region: BlockRegion,
    /// Partition-table format from which this volume was discovered.
    pub table_kind: PartitionTableKind,
    /// Whether the partition carries a bootable/active marker.
    pub bootable: bool,
    /// Partition UUID or MBR-derived identifier, when the table provides one.
    pub partuuid: Option<PartitionUuid>,
    /// Decoded partition name, when present.
    pub partlabel: Option<PartitionLabel>,
}
