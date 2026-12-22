use std::{fs::File, path::Path, process::Command};

use fatfs::FatType;

pub type FileSystem = fatfs::FileSystem<fatfs::StdIoWrapper<File>>;

/// Exercise both layouts supported by the kernel using the shared filesystem fixtures.
pub fn for_each_volume(check: impl Fn(&Path, FatType)) {
    for (width, kind) in [("16", FatType::Fat16), ("32", FatType::Fat32)] {
        eprintln!("Testing FAT{width}");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        let output = Command::new("bash")
            .args(["../ax-fs-ng/resources/make_fs.sh", "--fat", width])
            .arg(&path)
            .output()
            .expect("run the filesystem fixture generator");
        assert!(
            output.status.success(),
            "FAT{width} fixture failed with {}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        check(&path, kind);
    }
}
