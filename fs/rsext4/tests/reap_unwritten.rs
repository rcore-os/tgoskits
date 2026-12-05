//! Reaping a file frees its unwritten extents as well as its written ones.
//!
//! Every test works on an image that mkfs.ext4 made, compares the free block
//! count after the reap or truncation with the count before the file existed, and has e2fsck
//! find nothing to repair.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
};

use rsext4::*;

const BLOCK: u64 = 4096;
const FILE: &[u8] = b"file";
const OTHER: &[u8] = b"other";

struct Image(File);

impl BlockIo for Image {
    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(512, self.0.metadata().unwrap().len() / 512)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn read(&mut self, bytes: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        self.0
            .seek(SeekFrom::Start(sector.raw() * 512))
            .and_then(|_| self.0.read_exact(bytes))
            .map_err(|_| Ext4Error::io())
    }

    fn write(&mut self, bytes: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        self.0
            .seek(SeekFrom::Start(sector.raw() * 512))
            .and_then(|_| self.0.write_all(bytes))
            .map_err(|_| Ext4Error::io())
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

struct TestClock;

impl Clock for TestClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Mount = Ext4<Image, MountedServices<(), NoopObserver>>;

fn run(program: &str, arguments: &[&str], path: &Path) {
    let output = Command::new(program)
        .env("LC_ALL", "C")
        .args(arguments)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{program}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn new_image(name: &str, size: &str, mkfs: &[&str]) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "rsext4-reap-unwritten-{name}-{}.img",
        std::process::id()
    ));
    let _ = fs::remove_file(&path);
    run("truncate", &["-s", size], &path);
    run("mkfs.ext4", &[&["-F", "-q"], mkfs].concat(), &path);
    path
}

fn mount(path: &Path) -> Mount {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    Ext4::mount(
        Image(file),
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap()
}

fn name(bytes: &[u8]) -> FileName<'_> {
    FileName::new(bytes).unwrap()
}

fn create(mount: &mut Mount, bytes: &[u8]) -> InodeNumber {
    mount
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            mount.root_inode(),
            name(bytes),
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number
}

fn unlink(mount: &mut Mount, number: InodeNumber) {
    let outcome = mount.unlink(mount.root_inode(), name(FILE)).unwrap();
    assert_eq!(outcome.inode, number);
    assert!(outcome.requires_reap());
}

/// Fills one file on a 64 MiB image with `fill`, then checks that reaping it
/// gives every block back.
fn assert_reap_frees(case: &str, fill: impl FnOnce(&mut Mount, InodeNumber)) {
    assert_reap_frees_on(new_image(case, "64M", &["-b", "4096"]), fill);
}

fn assert_reap_frees_on(path: PathBuf, fill: impl FnOnce(&mut Mount, InodeNumber)) {
    let mut filesystem = mount(&path);
    let before = filesystem.statfs().free_blocks;
    let number = create(&mut filesystem, FILE);
    fill(&mut filesystem, number);
    filesystem.unmount().unwrap();
    run("e2fsck", &["-fn"], &path);

    let mut filesystem = mount(&path);
    assert!(filesystem.statfs().free_blocks < before);
    unlink(&mut filesystem, number);
    filesystem.reap_unlinked_inode(number).unwrap();
    assert_eq!(filesystem.statfs().free_blocks, before);
    filesystem.unmount().unwrap();
    assert_restored(&path, before);
}

fn assert_restored(path: &Path, free_blocks: u64) {
    run("e2fsck", &["-fn"], path);
    let mut filesystem = mount(path);
    assert_eq!(filesystem.statfs().free_blocks, free_blocks);
    filesystem.unmount().unwrap();
    fs::remove_file(path).unwrap();
}

fn preallocate(mount: &mut Mount, number: InodeNumber, offset: u64, length: u64) {
    mount
        .preallocate_inode(number, offset, length, PreallocationOptions::EXTEND_SIZE)
        .unwrap();
}

#[test]
fn written_blocks_followed_by_unwritten_ones() {
    assert_reap_frees("mixed", |mount, number| {
        mount
            .write_inode(number, 0, &[0x11; 8 * BLOCK as usize])
            .unwrap();
        preallocate(mount, number, 8 * BLOCK, 8 * BLOCK);
    });
}

#[test]
fn only_preallocated_blocks() {
    assert_reap_frees("preallocated", |mount, number| {
        preallocate(mount, number, 0, 16 * BLOCK);
    });
}

#[test]
fn blocks_preallocated_past_the_end_of_the_file() {
    for (case, written) in [("past-end-empty", 0), ("past-end-written", 3000)] {
        assert_reap_frees(case, |mount, number| {
            mount.write_inode(number, 0, &vec![0x11; written]).unwrap();
            mount
                .preallocate_inode(number, 0, 16 * BLOCK, PreallocationOptions::KEEP_SIZE)
                .unwrap();
            assert_eq!(mount.inode(number).unwrap().size, written as u64);
        });
    }
}

#[test]
fn unwritten_extents_in_external_leaves() {
    assert_reap_frees("leaves", |mount, number| {
        for block in 0..400 {
            preallocate(mount, number, 2 * block * BLOCK, BLOCK);
        }
        mount
            .write_inode(number, 100 * BLOCK, &[0x11; BLOCK as usize])
            .unwrap();
    });
}

/// More block groups than the fixed part of a reap reserves credits for.
#[test]
fn preallocated_blocks_in_many_groups() {
    let mkfs = [
        "-b",
        "1024",
        "-g",
        "256",
        "-N",
        "1024",
        "-O",
        "^resize_inode",
        "-J",
        "size=4",
    ];
    assert_reap_frees_on(new_image("groups", "40M", &mkfs), |mount, number| {
        preallocate(mount, number, 0, 24 << 20);
    });
}

#[test]
fn orphan_recovery_at_mount() {
    let path = new_image("orphan", "64M", &["-b", "4096"]);
    let mut filesystem = mount(&path);
    let before = filesystem.statfs().free_blocks;
    let number = create(&mut filesystem, FILE);
    filesystem.write_inode(number, 0, &[0x11; 5000]).unwrap();
    preallocate(&mut filesystem, number, 8 * BLOCK, 8 * BLOCK);
    unlink(&mut filesystem, number);
    // Dropping the mount leaves the unlinked inode on the orphan chain.
    filesystem.sync().unwrap();
    drop(filesystem);

    let mut filesystem = mount(&path);
    assert_eq!(filesystem.statfs().free_blocks, before);
    filesystem.unmount().unwrap();
    assert_restored(&path, before);
}

#[test]
fn a_file_replaced_by_a_rename() {
    let path = new_image("rename", "64M", &["-b", "4096"]);
    let mut filesystem = mount(&path);
    let before = filesystem.statfs().free_blocks;
    let number = create(&mut filesystem, FILE);
    preallocate(&mut filesystem, number, 0, 16 * BLOCK);
    create(&mut filesystem, OTHER);
    let root = filesystem.root_inode();
    let outcome = filesystem
        .rename(root, name(OTHER), root, name(FILE), RenameOptions::REPLACE)
        .unwrap();
    assert!(outcome.replaced.unwrap().requires_reap());
    filesystem.reap_unlinked_inode(number).unwrap();
    assert_eq!(filesystem.statfs().free_blocks, before);
    filesystem.unmount().unwrap();
    assert_restored(&path, before);
}

#[test]
fn truncation_to_nothing() {
    let path = new_image("truncate", "64M", &["-b", "4096"]);
    let mut filesystem = mount(&path);
    let before = filesystem.statfs().free_blocks;
    let number = create(&mut filesystem, FILE);
    filesystem.write_inode(number, 0, &[0x11; 5000]).unwrap();
    preallocate(&mut filesystem, number, 8 * BLOCK, 8 * BLOCK);
    filesystem
        .preallocate_inode(
            number,
            32 * BLOCK,
            8 * BLOCK,
            PreallocationOptions::KEEP_SIZE,
        )
        .unwrap();
    filesystem.truncate_inode(number, 0).unwrap();
    filesystem.unmount().unwrap();
    assert_restored(&path, before);
}
