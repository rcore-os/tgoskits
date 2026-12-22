use std::{
    fs::{self, File},
    io::Write,
    path::Path,
    process::Command,
};

use fatfs::{FatType, FsOptions};

pub type FileSystem = fatfs::FileSystem<fatfs::StdIoWrapper<File>>;

/// Exercise both layouts supported by the kernel using the shared filesystem fixtures.
pub fn for_each_volume(check: impl Fn(&Path, FatType)) {
    for (width, kind) in [("16", FatType::Fat16), ("32", FatType::Fat32)] {
        eprintln!("Testing FAT{width}");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        let output = Command::new("bash")
            .args(["../ax-fs-ng/resources/make_fs.sh", "--prepare-fat", width])
            .arg(dir.path())
            .output()
            .expect("run the filesystem fixture generator");
        assert!(
            output.status.success(),
            "FAT{width} fixture failed with {}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        populate_volume(dir.path(), &path);
        check(&path, kind);
    }
}

// Unmount before the test so reads observe the on-disk directory entries.
fn populate_volume(dir: &Path, image: &Path) {
    let disk = File::options().read(true).write(true).open(image).unwrap();
    let volume = FileSystem::new(disk, FsOptions::new()).unwrap();
    let files = dir.join("files");
    for name in fs::read_to_string(dir.join("entries")).unwrap().lines() {
        let source = files.join(name);
        if source.is_dir() {
            volume.root_dir().create_dir(name).unwrap();
        } else {
            let mut file = volume.root_dir().create_file(name).unwrap();
            file.write_all(&fs::read(source).unwrap()).unwrap();
            file.flush().unwrap();
        }
    }
    volume.unmount().unwrap();
}
