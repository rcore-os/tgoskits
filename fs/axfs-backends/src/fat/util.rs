use axfs_ng_vfs::{
    DeviceId, FileTime, Metadata, MetadataUpdate, NodePermission, NodeType, VfsError,
};
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Timelike, Utc};

use super::{ff, fs::FatFilesystemInner};

const FAT_MIN_YEAR: i32 = 1980;
const FAT_MAX_YEAR: i32 = 2107;

pub fn dos_to_unix(datetime: fatfs::DateTime) -> FileTime {
    let Some(date) = NaiveDate::from_ymd_opt(
        datetime.date.year as _,
        datetime.date.month as _,
        datetime.date.day as _,
    ) else {
        return FileTime::ZERO;
    };
    let Some(date) = date.and_hms_milli_opt(
        datetime.time.hour as _,
        datetime.time.min as _,
        datetime.time.sec as _,
        datetime.time.millis as _,
    ) else {
        return FileTime::ZERO;
    };
    let Some(datetime) = Utc.from_local_datetime(&date).single() else {
        return FileTime::ZERO;
    };
    FileTime::new(datetime.timestamp(), datetime.timestamp_subsec_nanos()).unwrap_or(FileTime::ZERO)
}

pub fn unix_to_dos(datetime: FileTime) -> fatfs::DateTime {
    let Some(dt) = DateTime::from_timestamp(datetime.sec(), datetime.nsec()) else {
        return if datetime.sec() < 0 {
            fatfs::DateTime::new(
                fatfs::Date::new(FAT_MIN_YEAR as u16, 1, 1),
                fatfs::Time::new(0, 0, 0, 0),
            )
        } else {
            fatfs::DateTime::new(
                fatfs::Date::new(FAT_MAX_YEAR as u16, 12, 31),
                fatfs::Time::new(23, 59, 58, 0),
            )
        };
    };
    let dt = dt.naive_utc();
    if dt.year() < FAT_MIN_YEAR {
        return fatfs::DateTime::new(
            fatfs::Date::new(FAT_MIN_YEAR as u16, 1, 1),
            fatfs::Time::new(0, 0, 0, 0),
        );
    }
    if dt.year() > FAT_MAX_YEAR {
        return fatfs::DateTime::new(
            fatfs::Date::new(FAT_MAX_YEAR as u16, 12, 31),
            fatfs::Time::new(23, 59, 58, 0),
        );
    }

    fatfs::DateTime::new(
        fatfs::Date::new(dt.year() as u16, dt.month() as _, dt.day() as _),
        fatfs::Time::new(
            dt.hour() as _,
            dt.minute() as _,
            dt.second() as _,
            (datetime.nsec() / 1_000_000) as _,
        ),
    )
}

/// Decodes a FAT directory entry's DOS metadata into VFS [`Metadata`].
///
/// FAT format limitations:
/// - No native Unix permissions, ownership (`uid`/`gid`), or `ctime` exist on
///   disk; `mode` reports the default permission mask and `uid`/`gid` are `0`.
/// - `atime` has 1-day UTC date granularity (`00:00:00Z`), `mtime` has 2-second
///   granularity, and both clamp to `1980-01-01..=2107-12-31T23:59:58Z`.
/// - `ctime` is reported from the DOS creation timestamp as a read-only
///   approximation; [`update_file_metadata`] never mutates `created` to forge a
///   POSIX `ctime`.
pub fn file_metadata(
    fs: &FatFilesystemInner,
    file: &ff::File,
    node_type: NodeType,
    inode: u64,
) -> Metadata {
    let size = file.size().unwrap_or(0) as u64;
    let block_size = fs.inner.bytes_per_sector();
    Metadata {
        inode,
        device: 0,
        nlink: 1,
        mode: NodePermission::default(),
        node_type,
        uid: 0,
        gid: 0,
        size,
        block_size: block_size as _,
        // TODO: The correct block count should be obtained from
        // `file.extents()`. However it would be costly. This implementation
        // would be enough for now.
        blocks: size / block_size as u64,
        rdev: DeviceId::default(),
        atime: dos_to_unix(fatfs::DateTime::new(
            file.accessed(),
            fatfs::Time::new(0, 0, 0, 0),
        )),
        mtime: dos_to_unix(file.modified()),
        ctime: dos_to_unix(file.created()),
    }
}

pub fn restore_file_timestamps(
    file: &mut ff::File,
    accessed: Option<fatfs::Date>,
    modified: Option<fatfs::DateTime>,
) {
    if let Some(accessed) = accessed {
        #[allow(deprecated)]
        file.set_accessed(accessed);
    }
    if let Some(modified) = modified {
        #[allow(deprecated)]
        file.set_modified(modified);
    }
}

/// Applies the FAT-representable timestamp fields (`atime`, `mtime`) from
/// `update`, preserving omitted (`None`) fields.
///
/// Unsupported POSIX fields (`mode`, `owner`, `ctime`) are intentionally not
/// persisted: in particular, DOS `created` is never overwritten to fake `ctime`.
pub fn update_file_metadata(file: &mut ff::File, update: MetadataUpdate) {
    restore_file_timestamps(
        file,
        update.atime.map(|atime| unix_to_dos(atime).date),
        update.mtime.map(unix_to_dos),
    );
}

pub fn into_vfs_err<E>(err: fatfs::Error<E>) -> VfsError {
    use fatfs::Error::*;
    match err {
        AlreadyExists => VfsError::AlreadyExists,
        CorruptedFileSystem => VfsError::InvalidData,
        DirectoryIsNotEmpty => VfsError::DirectoryNotEmpty,
        InvalidFileNameLength => VfsError::NameTooLong,
        InvalidInput => VfsError::InvalidInput,
        UnsupportedFileNameCharacter => VfsError::InvalidData,
        NotEnoughSpace => VfsError::StorageFull,
        NotFound => VfsError::NotFound,
        UnexpectedEof | WriteZero => VfsError::Io,
        _ => VfsError::Io,
    }
}
