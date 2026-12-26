#![cfg(all(feature = "std", feature = "alloc", feature = "lfn"))]

mod common;

use std::{
    fs,
    io::{SeekFrom, prelude::*},
    str,
};

use common::{FileSystem, for_each_volume};
use fatfs::{FatType, FsOptions};

const TEST_TEXT: &str = "Rust is cool!\n";

fn read_only(path: &std::path::Path) -> FileSystem {
    FileSystem::new(fs::File::open(path).unwrap(), FsOptions::new()).unwrap()
}

#[test]
fn root_dir() {
    for_each_volume(|path, _| {
        let fs = read_only(path);
        let root_dir = fs.root_dir();
        let entries = root_dir.iter().map(|r| r.unwrap()).collect::<Vec<_>>();
        let short_names = entries
            .iter()
            .map(|e| e.short_file_name())
            .collect::<Vec<String>>();
        assert_eq!(short_names, ["LONG.TXT", "SHORT.TXT", "A", "VERY-L~1"]);
        let names = entries
            .iter()
            .map(|e| e.file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, ["long.txt", "short.txt", "a", "very-long-dir-name"]);
        // Try read again
        let names2 = root_dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names2, names);
    });
}

#[test]
fn read_seek_short_file() {
    for_each_volume(|path, _| {
        let fs = read_only(path);
        let root_dir = fs.root_dir();
        let mut short_file = root_dir.open_file("short.txt").unwrap();
        let mut buf = Vec::new();
        short_file.read_to_end(&mut buf).unwrap();
        assert_eq!(str::from_utf8(&buf).unwrap(), TEST_TEXT);

        assert_eq!(short_file.seek(SeekFrom::Start(5)).unwrap(), 5);
        let mut buf2 = [0; 5];
        short_file.read_exact(&mut buf2).unwrap();
        assert_eq!(str::from_utf8(&buf2).unwrap(), &TEST_TEXT[5..10]);

        assert_eq!(
            short_file.seek(SeekFrom::Start(1000)).unwrap(),
            TEST_TEXT.len() as u64
        );
        let mut buf2 = [0; 5];
        assert_eq!(short_file.read(&mut buf2).unwrap(), 0);
    });
}

#[test]
fn read_long_file() {
    for_each_volume(|path, _| {
        let fs = read_only(path);
        let root_dir = fs.root_dir();
        let mut long_file = root_dir.open_file("long.txt").unwrap();
        let mut buf = Vec::new();
        long_file.read_to_end(&mut buf).unwrap();
        assert_eq!(str::from_utf8(&buf).unwrap(), TEST_TEXT.repeat(1000));

        assert_eq!(long_file.seek(SeekFrom::Start(2017)).unwrap(), 2017);
        buf.clear();
        let mut buf2 = [0; 10];
        long_file.read_exact(&mut buf2).unwrap();
        assert_eq!(
            str::from_utf8(&buf2).unwrap(),
            &TEST_TEXT.repeat(1000)[2017..2027]
        );
    });
}

#[test]
fn get_dir_by_path() {
    for_each_volume(|path, _| {
        let fs = read_only(path);
        let root_dir = fs.root_dir();
        let dir = root_dir.open_dir("a/long/path/").unwrap();
        let names = dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, [".", "..", "test.txt"]);

        let dir2 = root_dir.open_dir("a/long/path/././.").unwrap();
        let names2 = dir2
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names2, [".", "..", "test.txt"]);

        let root_dir2 = root_dir.open_dir("a/long/path/../../..").unwrap();
        let root_names = root_dir2
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        let root_names2 = root_dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(root_names, root_names2);

        root_dir.open_dir("VERY-L~1").unwrap();
    });
}

#[test]
fn get_file_by_path() {
    for_each_volume(|path, _| {
        let fs = read_only(path);
        let root_dir = fs.root_dir();
        let mut file = root_dir.open_file("a/long/path/test.txt").unwrap();
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(str::from_utf8(&buf).unwrap(), TEST_TEXT);

        let mut file = root_dir
            .open_file("very-long-dir-name/very-long-file-name.txt")
            .unwrap();
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(str::from_utf8(&buf).unwrap(), TEST_TEXT);

        root_dir.open_file("VERY-L~1/VERY-L~1.TXT").unwrap();

        // try opening dir as file
        assert!(root_dir.open_file("a/long/path").is_err());
        // try opening file as dir
        assert!(root_dir.open_dir("a/long/path/test.txt").is_err());
        // try using invalid path containing file as non-last component
        assert!(root_dir.open_file("a/long/path/test.txt/abc").is_err());
        assert!(root_dir.open_dir("a/long/path/test.txt/abc").is_err());
    });
}

#[test]
fn volume_metadata_and_free_space() {
    for_each_volume(|path, kind| {
        // Check the populated image with an independent FAT implementation.
        #[cfg(target_os = "linux")]
        {
            let status = std::process::Command::new("fsck.vfat")
                .arg("-n")
                .arg(path)
                .status()
                .expect("Linux FAT integration tests require fsck.vfat from dosfstools on PATH");
            assert!(status.success(), "fsck.vfat failed for {kind:?}: {status}");
        }

        let fs = read_only(path);
        assert_eq!(fs.fat_type(), kind);
        assert_eq!(fs.volume_id(), 0x1234_5678);
        assert_eq!(fs.volume_label(), "TEST");
        assert_eq!(
            fs.read_volume_label_from_root_dir().unwrap().as_deref(),
            Some("TEST")
        );

        let stats = fs.stats().unwrap();
        assert_eq!(stats.cluster_size(), 512);
        let (total, free) = match kind {
            FatType::Fat16 => (4927, 4892),
            FatType::Fat32 => (66922, 66886),
            FatType::Fat12 => unreachable!(),
        };
        assert_eq!(stats.total_clusters(), total);
        assert_eq!(stats.free_clusters(), free);
    });
}
