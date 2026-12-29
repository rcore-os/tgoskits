//! Small in-process volumes exercise FAT mutations without external filesystem tools.
#![cfg(all(feature = "std", feature = "alloc", feature = "lfn"))]

use std::io::{Cursor, Read, Seek, Write};

use fatfs::{FatType, FileSystem, FormatVolumeOptions, FsOptions, StdIoWrapper};

#[test]
fn directory_and_file_updates_survive_remount() {
    // FAT32 needs at least 65525 data clusters. Only metadata and the written
    // clusters touch memory in this zero-filled logical address range.
    for (kind, mib) in [
        (FatType::Fat12, 1),
        (FatType::Fat16, 4),
        (FatType::Fat32, 33),
    ] {
        let mut disk = Cursor::new(vec![0u8; mib * 1024 * 1024]);
        let opts = FormatVolumeOptions::new()
            .fat_type(kind)
            .bytes_per_cluster(512)
            .volume_id(1234)
            .volume_label(*b"TEST       ");
        fatfs::format_volume(&mut StdIoWrapper::new(&mut disk), opts).unwrap();
        disk.rewind().unwrap();
        let fs = FileSystem::new(StdIoWrapper::new(&mut disk), FsOptions::new()).unwrap();
        let free = fs.stats().unwrap().free_clusters();
        let bytes = [0xa5; 513];
        {
            let root = fs.root_dir();
            let dir = root.create_dir("long directory name").unwrap();
            let mut file = dir.create_file("data").unwrap();
            file.write_all(&bytes).unwrap();
            drop(file);
            dir.rename("data", &root, "renamed file").unwrap();
            assert!(dir.open_file("data").is_err());
        }
        fs.unmount().unwrap();
        disk.rewind().unwrap();
        let fs = FileSystem::new(StdIoWrapper::new(&mut disk), FsOptions::new()).unwrap();
        assert_eq!(fs.fat_type(), kind);
        assert_eq!(fs.volume_id(), 1234);
        assert_eq!(
            fs.read_volume_label_from_root_dir().unwrap().as_deref(),
            Some("TEST")
        );
        assert_eq!(fs.stats().unwrap().free_clusters(), free - 3);
        {
            let root = fs.root_dir();
            let mut file = root.open_file("renamed file").unwrap();
            let mut read = Vec::new();
            file.read_to_end(&mut read).unwrap();
            assert_eq!(read, bytes);
            drop(file);
            root.remove("renamed file").unwrap();
            root.remove("long directory name").unwrap();
        }
        assert_eq!(fs.stats().unwrap().free_clusters(), free);
        fs.unmount().unwrap();
    }
}
