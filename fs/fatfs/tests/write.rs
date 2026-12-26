#![cfg(all(feature = "std", feature = "alloc", feature = "lfn"))]

mod common;

use std::{
    fs,
    io::{self, prelude::*},
    path::Path,
    str,
};

use common::{FileSystem, for_each_volume};
use fatfs::FsOptions;

const TEST_STR: &str = "Hi there Rust programmer!\n";
const TEST_STR2: &str = "Rust is cool!\n";

fn open_filesystem_rw(path: &Path) -> FileSystem {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    FileSystem::new(file, FsOptions::new().update_accessed_date(true)).unwrap()
}

#[test]
fn write_short_file() {
    for_each_volume(|path, _| {
        let fs = open_filesystem_rw(path);
        let root_dir = fs.root_dir();
        let mut file = root_dir.open_file("short.txt").expect("open file");
        file.truncate().unwrap();
        file.write_all(TEST_STR.as_bytes()).unwrap();
        file.seek(io::SeekFrom::Start(0)).unwrap();
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(TEST_STR, str::from_utf8(&buf).unwrap());
    });
}

#[test]
fn write_long_file() {
    for_each_volume(|path, _| {
        let fs = open_filesystem_rw(path);
        let root_dir = fs.root_dir();
        let mut file = root_dir.open_file("long.txt").expect("open file");
        file.truncate().unwrap();
        let test_str = TEST_STR.repeat(1000);
        file.write_all(test_str.as_bytes()).unwrap();
        file.seek(io::SeekFrom::Start(0)).unwrap();
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(test_str, str::from_utf8(&buf).unwrap());
        file.seek(io::SeekFrom::Start(1234)).unwrap();
        file.truncate().unwrap();
        file.seek(io::SeekFrom::Start(0)).unwrap();
        buf.clear();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(&test_str[..1234], str::from_utf8(&buf).unwrap());
    });
}

#[test]
fn remove() {
    for_each_volume(|path, _| {
        let fs = open_filesystem_rw(path);
        let root_dir = fs.root_dir();
        assert!(root_dir.remove("a/long/path").is_err());
        let dir = root_dir.open_dir("a/long/path").unwrap();
        let mut names = dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, [".", "..", "test.txt"]);
        root_dir.remove("a/long/path/test.txt").unwrap();
        names = dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, [".", ".."]);
        assert!(root_dir.remove("a/long/path").is_ok());

        names = root_dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, ["long.txt", "short.txt", "a", "very-long-dir-name"]);
        root_dir.remove("long.txt").unwrap();
        names = root_dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, ["short.txt", "a", "very-long-dir-name"]);
    });
}

#[test]
fn create_file() {
    for_each_volume(|path, _| {
        let fs = open_filesystem_rw(path);
        let root_dir = fs.root_dir();
        let dir = root_dir.open_dir("a/long/path").unwrap();
        let mut names = dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, [".", "..", "test.txt"]);
        {
            // test some invalid names
            assert!(root_dir.create_file("a/long/path/:").is_err());
            assert!(root_dir.create_file("a/long/path/\0").is_err());
            // create file
            let mut file = root_dir
                .create_file("a/long/path/new-file-with-long-name.txt")
                .unwrap();
            file.write_all(TEST_STR.as_bytes()).unwrap();
        }
        // check for dir entry
        names = dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(
            names,
            [".", "..", "test.txt", "new-file-with-long-name.txt"]
        );
        names = dir
            .iter()
            .map(|r| r.unwrap().short_file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, [".", "..", "TEST.TXT", "NEW-FI~1.TXT"]);
        {
            // check contents
            let mut file = root_dir
                .open_file("a/long/path/new-file-with-long-name.txt")
                .unwrap();
            let mut content = String::new();
            file.read_to_string(&mut content).unwrap();
            assert_eq!(&content, &TEST_STR);
        }
        // Create enough entries to allocate next cluster
        for i in 0..512 / 32 {
            let name = format!("test{}", i);
            dir.create_file(&name).unwrap();
        }
        names = dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names.len(), 4 + 512 / 32);
        // check creating existing file opens it
        {
            let mut file = root_dir
                .create_file("a/long/path/new-file-with-long-name.txt")
                .unwrap();
            let mut content = String::new();
            file.read_to_string(&mut content).unwrap();
            assert_eq!(&content, &TEST_STR);
        }
        // check using create_file with existing directory fails
        assert!(root_dir.create_file("a").is_err());
    });
}

#[test]
fn create_dir() {
    for_each_volume(|path, _| {
        let fs = open_filesystem_rw(path);
        let root_dir = fs.root_dir();
        let parent_dir = root_dir.open_dir("a/long/path").unwrap();
        let mut names = parent_dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, [".", "..", "test.txt"]);
        {
            let subdir = root_dir
                .create_dir("a/long/path/new-dir-with-long-name")
                .unwrap();
            names = subdir
                .iter()
                .map(|r| r.unwrap().file_name())
                .collect::<Vec<String>>();
            assert_eq!(names, [".", ".."]);
        }
        // check if new entry is visible in parent
        names = parent_dir
            .iter()
            .map(|r| r.unwrap().file_name())
            .collect::<Vec<String>>();
        assert_eq!(names, [".", "..", "test.txt", "new-dir-with-long-name"]);
        {
            // Check if new directory can be opened and read
            let subdir = root_dir
                .open_dir("a/long/path/new-dir-with-long-name")
                .unwrap();
            names = subdir
                .iter()
                .map(|r| r.unwrap().file_name())
                .collect::<Vec<String>>();
            assert_eq!(names, [".", ".."]);
        }
        // Check if '.' is alias for new directory
        {
            let subdir = root_dir
                .open_dir("a/long/path/new-dir-with-long-name/.")
                .unwrap();
            names = subdir
                .iter()
                .map(|r| r.unwrap().file_name())
                .collect::<Vec<String>>();
            assert_eq!(names, [".", ".."]);
        }
        // Check if '..' is alias for parent directory
        {
            let subdir = root_dir
                .open_dir("a/long/path/new-dir-with-long-name/..")
                .unwrap();
            names = subdir
                .iter()
                .map(|r| r.unwrap().file_name())
                .collect::<Vec<String>>();
            assert_eq!(names, [".", "..", "test.txt", "new-dir-with-long-name"]);
        }
        // check if creating existing directory returns it
        {
            let subdir = root_dir.create_dir("a").unwrap();
            names = subdir
                .iter()
                .map(|r| r.unwrap().file_name())
                .collect::<Vec<String>>();
            assert_eq!(names, [".", "..", "long"]);
        }
        // check short names validity after create_dir
        {
            let subdir = root_dir.create_dir("test").unwrap();
            names = subdir
                .iter()
                .map(|r| r.unwrap().short_file_name())
                .collect::<Vec<String>>();
            assert_eq!(names, [".", ".."]);
        }

        // check using create_dir with existing file fails
        assert!(root_dir.create_dir("a/long/path/test.txt").is_err());
    });
}

#[test]
fn rename_file() {
    for_each_volume(|path, _| {
        let fs = open_filesystem_rw(path);
        let root_dir = fs.root_dir();
        let parent_dir = root_dir.open_dir("a/long/path").unwrap();
        let entries = parent_dir.iter().map(|r| r.unwrap()).collect::<Vec<_>>();
        let names = entries.iter().map(|r| r.file_name()).collect::<Vec<_>>();
        assert_eq!(names, [".", "..", "test.txt"]);
        assert_eq!(entries[2].len(), 14);
        let stats = fs.stats().unwrap();

        parent_dir
            .rename("test.txt", &parent_dir, "new-long-name.txt")
            .unwrap();
        let entries = parent_dir.iter().map(|r| r.unwrap()).collect::<Vec<_>>();
        let names = entries.iter().map(|r| r.file_name()).collect::<Vec<_>>();
        assert_eq!(names, [".", "..", "new-long-name.txt"]);
        assert_eq!(entries[2].len(), TEST_STR2.len() as u64);
        let mut file = parent_dir.open_file("new-long-name.txt").unwrap();
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(str::from_utf8(&buf).unwrap(), TEST_STR2);

        parent_dir
            .rename("new-long-name.txt", &root_dir, "moved-file.txt")
            .unwrap();
        let entries = root_dir.iter().map(|r| r.unwrap()).collect::<Vec<_>>();
        let names = entries.iter().map(|r| r.file_name()).collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "long.txt",
                "short.txt",
                "a",
                "very-long-dir-name",
                "moved-file.txt"
            ]
        );
        assert_eq!(entries[4].len(), TEST_STR2.len() as u64);
        let mut file = root_dir.open_file("moved-file.txt").unwrap();
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(str::from_utf8(&buf).unwrap(), TEST_STR2);

        assert!(
            root_dir
                .rename("moved-file.txt", &root_dir, "short.txt")
                .is_err()
        );
        let entries = root_dir.iter().map(|r| r.unwrap()).collect::<Vec<_>>();
        let names = entries.iter().map(|r| r.file_name()).collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "long.txt",
                "short.txt",
                "a",
                "very-long-dir-name",
                "moved-file.txt"
            ]
        );

        assert!(
            root_dir
                .rename("moved-file.txt", &root_dir, "moved-file.txt")
                .is_ok()
        );

        let new_stats = fs.stats().unwrap();
        assert_eq!(new_stats.free_clusters(), stats.free_clusters());
    });
}

#[test]
fn dirty_flag() {
    for_each_volume(|tmp_path, _| {
        // A modification must mark the mounted volume dirty.
        let fs = open_filesystem_rw(tmp_path);
        let status_flags = fs.read_status_flags().unwrap();
        assert!(!status_flags.dirty());
        assert!(!status_flags.io_error());
        fs.root_dir().create_file("abc.txt").unwrap();
        // Take a snapshot before unmount so the original file can be closed normally.
        let snapshot = tempfile::NamedTempFile::new().unwrap();
        fs::copy(tmp_path, snapshot.path()).unwrap();
        drop(fs);
        let tmp_path = snapshot.path();
        // Check if volume is dirty now
        let fs = open_filesystem_rw(tmp_path);
        let status_flags = fs.read_status_flags().unwrap();
        assert!(status_flags.dirty());
        assert!(!status_flags.io_error());
        fs.unmount().unwrap();
        // Make sure remounting does not clear the dirty flag
        let fs = open_filesystem_rw(tmp_path);
        let status_flags = fs.read_status_flags().unwrap();
        assert!(status_flags.dirty());
        assert!(!status_flags.io_error());
    });
}

#[test]
fn multiple_files_in_directory() {
    for_each_volume(|path, _| {
        let fs = open_filesystem_rw(path);
        let dir = fs.root_dir().create_dir("/TMP").unwrap();
        for i in 0..8 {
            let name = format!("T{}.TXT", i);
            let mut file = dir.create_file(&name).unwrap();
            file.write_all(TEST_STR.as_bytes()).unwrap();
            file.flush().unwrap();

            let file = dir
                .iter()
                .map(|r| r.unwrap())
                .find(|e| e.file_name() == name)
                .unwrap();

            assert_eq!(
                TEST_STR.len() as u64,
                file.len(),
                "Wrong file len on iteration {}",
                i
            );
        }
    });
}
