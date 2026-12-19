use core::time::Duration;

use axfs_ng_vfs::{DeviceId, Metadata, MetadataUpdate, NodePermission, NodeType, VfsError};
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Timelike, Utc};

use super::{ff, fs::FatFilesystemInner};

const FAT_MIN_YEAR: i32 = 1980;
const FAT_MAX_YEAR: i32 = 2107;

pub fn dos_to_unix(datetime: fatfs::DateTime) -> Duration {
    // let date: NaiveDateTime = date.into();
    let Some(date) = NaiveDate::from_ymd_opt(
        datetime.date.year as _,
        datetime.date.month as _,
        datetime.date.day as _,
    ) else {
        return Duration::default();
    };
    let Some(date) = date.and_hms_milli_opt(
        datetime.time.hour as _,
        datetime.time.min as _,
        datetime.time.sec as _,
        datetime.time.millis as _,
    ) else {
        return Duration::default();
    };
    let Some(datetime) = Utc.from_local_datetime(&date).single() else {
        return Duration::default();
    };
    datetime
        .signed_duration_since(DateTime::UNIX_EPOCH)
        .to_std()
        .unwrap_or_default()
}

pub fn unix_to_dos(datetime: Duration) -> fatfs::DateTime {
    let dt = DateTime::UNIX_EPOCH + datetime;
    let dt = dt.naive_local();
    let year = dt.year().clamp(FAT_MIN_YEAR, FAT_MAX_YEAR) as u16;

    fatfs::DateTime::new(
        fatfs::Date::new(year, dt.month() as _, dt.day() as _),
        fatfs::Time::new(
            dt.hour() as _,
            dt.minute() as _,
            dt.second() as _,
            dt.and_utc().timestamp_subsec_millis() as _,
        ),
    )
}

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
