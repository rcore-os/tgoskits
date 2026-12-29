use std::{fs::File, io::Write, path::Path, process::Command};

use fatfs::{FatType, FsOptions};

pub type FileSystem = fatfs::FileSystem<fatfs::StdIoWrapper<File>>;

/// Exercise both layouts supported by the kernel using the shared filesystem fixtures.
pub fn for_each_volume(check: impl Fn(&Path, FatType)) {
    for (kind, width, kib) in [
        (FatType::Fat16, "16", "2500"),
        (FatType::Fat32, "32", "34000"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        // Fix geometry, cluster size and volume identity for the metadata assertions.
        let output = Command::new("mkfs.vfat")
            .args([
                "-C", "-g", "1/1", "-s", "1", "-F", width, "-i", "12345678", "-n", "TEST",
            ])
            .arg(&path)
            .arg(kib)
            .output()
            .expect("FAT integration tests require mkfs.vfat from dosfstools on PATH");
        assert!(
            output.status.success(),
            "FAT{width} fixture failed with {}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        populate_volume(&path);
        check(&path, kind);
    }
}

// Unmount before the test so reads observe the on-disk directory entries.
fn populate_volume(image: &Path) {
    let disk = File::options().read(true).write(true).open(image).unwrap();
    let volume = FileSystem::new(disk, FsOptions::new()).unwrap();
    // Each row is "dir PATH" or "REPETITIONS PATH TEXT", in directory order.
    for row in include_str!("samples.txt").lines() {
        let mut fields = row.splitn(3, ' ');
        let count = fields.next().unwrap();
        let path = fields.next().expect("sample path");
        if count == "dir" {
            volume.root_dir().create_dir(path).unwrap();
        } else {
            let text = fields.next().expect("sample text");
            let mut file = volume.root_dir().create_file(path).unwrap();
            let content = format!("{text}\n").repeat(count.parse().expect("sample repeat count"));
            file.write_all(content.as_bytes()).unwrap();
            file.flush().unwrap();
        }
    }
    volume.unmount().unwrap();
}
