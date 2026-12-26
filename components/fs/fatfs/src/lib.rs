//! FAT12, FAT16 and FAT32 filesystems for seekable storage.
//!
//! Host applications can pass standard files directly to [FileSystem::new].
//! Use [StdIoWrapper] to format storage with the `std` feature.
//!
//! ```rust
//! # #[cfg(all(feature = "std", feature = "lfn"))]
//! # fn main() -> std::io::Result<()> {
//! let mut disk = std::io::Cursor::new(vec![0; 1024 * 1024]);
//! fatfs::format_volume(
//!     &mut fatfs::StdIoWrapper::new(&mut disk),
//!     fatfs::FormatVolumeOptions::new(),
//! )?;
//! disk.set_position(0);
//! let fs = fatfs::FileSystem::new(disk, fatfs::FsOptions::new())?;
//! fs.root_dir().create_dir("documents")?;
//! fs.unmount()?;
//! # Ok(())
//! # }
//! # #[cfg(not(all(feature = "std", feature = "lfn")))]
//! # fn main() {}
//! ```

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(all(not(feature = "std"), feature = "alloc"))]
extern crate alloc;
#[cfg(all(test, not(feature = "std")))]
extern crate std;

#[macro_use]
mod log_macros;

mod boot_sector;
mod dir;
mod dir_entry;
mod error;
mod file;
mod fs;
mod io;
mod table;
mod time;

pub use crate::{dir::*, dir_entry::*, error::*, file::*, fs::*, io::*, time::*};
