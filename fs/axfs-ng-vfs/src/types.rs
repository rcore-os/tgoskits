use core::{fmt::Debug, time::Duration};

/// Filesystem node type.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum NodeType {
    /// Unknown or unrecognized node type.
    Unknown         = 0,
    /// Named pipe (FIFO).
    Fifo            = 0o1,
    /// Character device.
    CharacterDevice = 0o2,
    /// Directory.
    Directory       = 0o4,
    /// Block device.
    BlockDevice     = 0o6,
    /// Regular file.
    RegularFile     = 0o10,
    /// Symbolic link.
    Symlink         = 0o12,
    /// Socket endpoint.
    Socket          = 0o14,
}

impl NodeType {
    /// Returns whether opening this inode requires a device driver.
    pub const fn is_device(self) -> bool {
        matches!(self, Self::CharacterDevice | Self::BlockDevice)
    }
}

impl From<u8> for NodeType {
    fn from(value: u8) -> Self {
        match value {
            0o1 => Self::Fifo,
            0o2 => Self::CharacterDevice,
            0o4 => Self::Directory,
            0o6 => Self::BlockDevice,
            0o10 => Self::RegularFile,
            0o12 => Self::Symlink,
            0o14 => Self::Socket,
            _ => Self::Unknown,
        }
    }
}

bitflags::bitflags! {
    /// Inode permission mode.
    #[derive(Debug, Clone, Copy)]
    pub struct NodePermission: u16 {
        /// Set user ID on execution.
        const SET_UID = 0o4000;
        /// Set group ID on execution.
        const SET_GID = 0o2000;
        /// Sticky bit.
        const STICKY = 0o1000;

        /// Owner has read permission.
        const OWNER_READ = 0o400;
        /// Owner has write permission.
        const OWNER_WRITE = 0o200;
        /// Owner has execute permission.
        const OWNER_EXEC = 0o100;

        /// Group has read permission.
        const GROUP_READ = 0o40;
        /// Group has write permission.
        const GROUP_WRITE = 0o20;
        /// Group has execute permission.
        const GROUP_EXEC = 0o10;

        /// Others have read permission.
        const OTHER_READ = 0o4;
        /// Others have write permission.
        const OTHER_WRITE = 0o2;
        /// Others have execute permission.
        const OTHER_EXEC = 0o1;
    }
}

impl Default for NodePermission {
    fn default() -> Self {
        Self::from_bits_truncate(0o666)
    }
}

/// Validated wall-clock file timestamp relative to the Unix epoch (1970-01-01T00:00:00Z).
///
/// `sec` may be negative for pre-1970 timestamps. `nsec` is always normalized to
/// `0..1_000_000_000`, added forward from `sec` to match POSIX `struct timespec`
/// and Linux `struct timespec64` (for example, `-0.25s` is `sec = -1, nsec = 750_000_000`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct FileTime {
    sec: i64,
    nsec: u32,
}

impl FileTime {
    /// Unix epoch (`1970-01-01T00:00:00Z`).
    pub const ZERO: Self = Self { sec: 0, nsec: 0 };

    /// Number of nanoseconds in one second.
    pub const NANOS_PER_SEC: u32 = 1_000_000_000;

    /// Creates a validated timestamp, returning `None` if `nsec >= 1_000_000_000`.
    pub const fn new(sec: i64, nsec: u32) -> Option<Self> {
        if nsec < Self::NANOS_PER_SEC {
            Some(Self { sec, nsec })
        } else {
            None
        }
    }

    /// Creates a timestamp at an exact whole number of seconds from the Unix epoch.
    pub const fn from_secs(sec: i64) -> Self {
        Self { sec, nsec: 0 }
    }

    /// Converts a non-negative duration since the Unix epoch into a [`FileTime`].
    ///
    /// Returns `None` if `duration.as_secs()` exceeds `i64::MAX`.
    pub const fn try_from_duration(duration: Duration) -> Option<Self> {
        let secs = duration.as_secs();
        if secs > i64::MAX as u64 {
            return None;
        }
        Some(Self {
            sec: secs as i64,
            nsec: duration.subsec_nanos(),
        })
    }

    /// Converts a non-negative wall-clock duration since the Unix epoch into a
    /// [`FileTime`], saturating at `(i64::MAX, 999_999_999)`.
    pub const fn from_duration_saturating(duration: Duration) -> Self {
        match Self::try_from_duration(duration) {
            Some(time) => time,
            None => Self {
                sec: i64::MAX,
                nsec: Self::NANOS_PER_SEC - 1,
            },
        }
    }

    /// Whole seconds relative to the Unix epoch (negative before 1970-01-01).
    pub const fn sec(self) -> i64 {
        self.sec
    }

    /// Normalized sub-second nanoseconds in `0..1_000_000_000`.
    pub const fn nsec(self) -> u32 {
        self.nsec
    }

    /// Returns whole seconds elapsed from `earlier` to `self`, or `None` if
    /// `self < earlier`.
    pub const fn checked_elapsed_secs_since(self, earlier: Self) -> Option<u64> {
        let mut secs = (self.sec as i128) - (earlier.sec as i128);
        if self.nsec < earlier.nsec {
            secs -= 1;
        }
        if secs < 0 {
            None
        } else if secs > u64::MAX as i128 {
            Some(u64::MAX)
        } else {
            Some(secs as u64)
        }
    }
}

impl TryFrom<Duration> for FileTime {
    type Error = crate::VfsError;

    fn try_from(duration: Duration) -> Result<Self, Self::Error> {
        Self::try_from_duration(duration).ok_or(crate::VfsError::InvalidInput)
    }
}

/// Selector for an explicit file timestamp update (`utimens`-style operations).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TimeUpdate {
    /// Leave this timestamp unchanged (`UTIME_OMIT`).
    #[default]
    Omit,
    /// Set this timestamp to the current wall clock (`UTIME_NOW`).
    Now,
    /// Set this timestamp to an explicit value.
    Set(FileTime),
}

impl TimeUpdate {
    /// Returns whether this selector leaves the timestamp unchanged.
    pub const fn is_omit(self) -> bool {
        matches!(self, Self::Omit)
    }

    /// Resolves this selector against a single sampled wall clock `now`.
    pub const fn resolve(self, now: FileTime) -> Option<FileTime> {
        match self {
            Self::Omit => None,
            Self::Now => Some(now),
            Self::Set(time) => Some(time),
        }
    }
}

/// Filesystem node metadata.
#[derive(Clone, Debug)]
pub struct Metadata {
    /// ID of device containing file
    pub device: u64,
    /// Inode number
    pub inode: u64,
    /// Number of hard links
    pub nlink: u64,
    /// Permission mode
    pub mode: NodePermission,
    /// Node type
    pub node_type: NodeType,
    /// User ID of owner
    pub uid: u32,
    /// Group ID of owner
    pub gid: u32,
    /// Total size in bytes
    pub size: u64,
    /// Block size for filesystem I/O
    pub block_size: u64,
    /// Number of 512B blocks allocated
    pub blocks: u64,
    /// Device ID (if special file)
    pub rdev: DeviceId,

    /// Time of last access
    pub atime: FileTime,
    /// Time of last modification
    pub mtime: FileTime,
    /// Time of last status change
    pub ctime: FileTime,
}

/// Filesystem node metadata update.
///
/// Each field uses `None` to preserve the existing value and `Some(value)` to
/// apply an explicit replacement. Backends must not implicitly synthesize
/// timestamps (such as `ctime`) for omitted (`None`) fields.
///
/// Backends persist every requested field supported by their underlying format
/// at that format's native range and granularity. Format-level limitations
/// (for example, FAT lacking native Unix permissions, ownership, `ctime`, and
/// root-directory timestamps, or clamping timestamps to DOS range/precision)
/// are documented by the respective backend; backends must not forge an
/// unsupported field by overwriting an unrelated timestamp such as creation
/// time.
#[derive(Default, Clone, Debug)]
pub struct MetadataUpdate {
    /// Permission mode
    pub mode: Option<NodePermission>,
    /// The owner (uid, gid)
    pub owner: Option<(u32, u32)>,
    /// Time of last access
    pub atime: Option<FileTime>,
    /// Time of last modification
    pub mtime: Option<FileTime>,
    /// Time of last status change
    pub ctime: Option<FileTime>,
}

/// Device Id
#[derive(Default, Clone, PartialEq, Eq, PartialOrd, Ord, Copy)]
pub struct DeviceId(pub u64);

impl DeviceId {
    /// Encodes `major` and `minor` into the Linux-compatible 64-bit device ID layout.
    pub const fn new(major: u32, minor: u32) -> Self {
        let major = major as u64;
        let minor = minor as u64;
        Self(
            (major & 0xffff_f000) << 32
                | (major & 0x0000_0fff) << 8
                | (minor & 0xffff_ff00) << 12
                | (minor & 0x0000_00ff),
        )
    }

    /// Extracts the device major number.
    pub const fn major(&self) -> u32 {
        ((self.0 >> 32) & 0xffff_f000 | (self.0 >> 8) & 0x0000_0fff) as u32
    }

    /// Extracts the device minor number.
    pub const fn minor(&self) -> u32 {
        ((self.0 >> 12) & 0xffff_ff00 | self.0 & 0x0000_00ff) as u32
    }
}

impl Debug for DeviceId {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.debug_struct("DeviceId")
            .field("major", &self.major())
            .field("minor", &self.minor())
            .finish()
    }
}
