//! A truncate to the current size frees the blocks preallocated past it.
//!
//! Every test works on an image that mkfs.ext4 made, and the tests that free
//! blocks have e2fsck find nothing to repair.

use std::{cell::RefCell, fs, path::PathBuf, process::Command, rc::Rc};

use rsext4::*;

const BLOCK: u64 = 4096;
const SECTOR: usize = 512;

struct Storage {
    bytes: Vec<u8>,
    /// Writes that still reach the medium; `None` means no power cut is armed.
    writes_before_cut: Option<usize>,
}

#[derive(Clone)]
struct Disk(Rc<RefCell<Storage>>);

impl Disk {
    fn new(bytes: Vec<u8>) -> Self {
        Self(Rc::new(RefCell::new(Storage {
            bytes,
            writes_before_cut: None,
        })))
    }
}

impl BlockIo for Disk {
    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(SECTOR as u32, (self.0.borrow().bytes.len() / SECTOR) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn read(&mut self, bytes: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.raw() as usize * SECTOR;
        bytes.copy_from_slice(&self.0.borrow().bytes[start..start + bytes.len()]);
        Ok(())
    }

    fn write(&mut self, bytes: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let mut storage = self.0.borrow_mut();
        match &mut storage.writes_before_cut {
            Some(0) => return Err(Ext4Error::io()),
            Some(remaining) => *remaining -= 1,
            None => {}
        }
        let start = sector.raw() as usize * SECTOR;
        storage.bytes[start..start + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn flush(&mut self) -> Ext4Result<()> {
        if self.0.borrow().writes_before_cut == Some(0) {
            return Err(Ext4Error::io());
        }
        Ok(())
    }
}

struct TestClock;

impl Clock for TestClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Mount = Ext4<Disk, MountedServices<(), NoopObserver>>;

fn mount(disk: &Disk, options: MountOptions) -> Mount {
    Ext4::mount(
        disk.clone(),
        MountServices::new(TestClock, (), NoopObserver),
        options,
    )
    .unwrap()
}

fn writable(disk: &Disk) -> Mount {
    mount(disk, MountOptions::read_write())
}

fn temporary(case: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "rsext4-truncate-same-size-{case}-{}.img",
        std::process::id()
    ))
}

fn run(command: &mut Command) {
    let output = command.env("LC_ALL", "C").output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn new_disk(case: &str) -> Disk {
    let path = temporary(case);
    fs::write(&path, vec![0; 16 << 20]).unwrap();
    let mut mkfs = Command::new("mkfs.ext4");
    run(mkfs.args(["-F", "-q", "-b", "4096"]).arg(&path));
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(path).unwrap();
    Disk::new(bytes)
}

fn check(case: &str, disk: &Disk) {
    let path = temporary(case);
    fs::write(&path, &disk.0.borrow().bytes).unwrap();
    run(Command::new("e2fsck").arg("-fn").arg(&path));
    fs::remove_file(path).unwrap();
}

/// A disk with one file of `size` bytes and 16 blocks preallocated from its
/// start. Returns the free blocks before the preallocation.
fn preallocated(case: &str, size: usize) -> (Disk, InodeNumber, u64) {
    let disk = new_disk(case);
    let mut filesystem = writable(&disk);
    let number = filesystem
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            filesystem.root_inode(),
            FileName::new(b"file").unwrap(),
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number;
    filesystem
        .write_inode(number, 0, &vec![0x11; size])
        .unwrap();
    let free = filesystem.statfs().free_blocks;
    filesystem
        .preallocate_inode(number, 0, 16 * BLOCK, PreallocationOptions::KEEP_SIZE)
        .unwrap();
    assert!(filesystem.statfs().free_blocks < free);
    filesystem.unmount().unwrap();
    (disk, number, free)
}

fn assert_contents(filesystem: &mut Mount, number: InodeNumber, size: usize) {
    assert_eq!(filesystem.inode(number).unwrap().size, size as u64);
    let mut bytes = vec![0; size];
    assert_eq!(filesystem.read_inode(number, 0, &mut bytes).unwrap(), size);
    assert!(bytes.iter().all(|byte| *byte == 0x11));
}

#[test]
fn preallocated_blocks_are_freed() {
    for size in [0, 1, 3000, 4096, 9000] {
        let case = format!("freed-{size}");
        let (disk, number, free) = preallocated(&case, size);
        let mut filesystem = writable(&disk);
        filesystem.truncate_inode(number, size as u64).unwrap();
        assert_eq!(filesystem.statfs().free_blocks, free);
        assert_contents(&mut filesystem, number, size);
        filesystem.unmount().unwrap();
        check(&case, &disk);
    }
}

#[test]
fn a_second_truncate_reaches_the_disk_with_nothing() {
    let (disk, number, _) = preallocated("idle", 3000);
    let mut filesystem = writable(&disk);
    filesystem.truncate_inode(number, 3000).unwrap();
    filesystem.sync().unwrap();
    let before = disk.0.borrow().bytes.clone();
    filesystem.truncate_inode(number, 3000).unwrap();
    filesystem.sync().unwrap();
    assert!(disk.0.borrow().bytes == before);
    filesystem.unmount().unwrap();
    check("idle", &disk);
}

#[test]
fn a_read_only_mount_refuses() {
    let (disk, number, _) = preallocated("read-only", 3000);
    let before = disk.0.borrow().bytes.clone();
    let mut filesystem = mount(&disk, MountOptions::read_only_no_journal_replay());
    assert_eq!(
        filesystem.truncate_inode(number, 3000).unwrap_err().kind(),
        Ext4ErrorKind::ReadOnly
    );
    assert_contents(&mut filesystem, number, 3000);
    drop(filesystem);
    assert!(disk.0.borrow().bytes == before);
}

/// Cuts power after every write of the truncate and the sync that follows.
#[test]
fn a_power_cut_at_every_write_keeps_the_contents() {
    let (image, number, free) = preallocated("cut", 3000);
    let image = image.0.borrow().bytes.clone();
    let mut cuts = 0..;
    loop {
        let cut = cuts.next().unwrap();
        let disk = Disk::new(image.clone());
        let mut filesystem = writable(&disk);
        disk.0.borrow_mut().writes_before_cut = Some(cut);
        let done = filesystem
            .truncate_inode(number, 3000)
            .and_then(|()| filesystem.sync())
            .is_ok();
        drop(filesystem);
        disk.0.borrow_mut().writes_before_cut = None;

        let mut filesystem = writable(&disk);
        assert_contents(&mut filesystem, number, 3000);
        let left = filesystem.statfs().free_blocks;
        assert!(left == free || left == free - 15, "cut {cut}: {left}");
        assert!(
            !done || left == free,
            "cut {cut}: a synced truncate is lost"
        );
        filesystem.truncate_inode(number, 3000).unwrap();
        assert_eq!(filesystem.statfs().free_blocks, free);
        filesystem.unmount().unwrap();
        check("cut", &disk);
        if done {
            break;
        }
    }
    assert!(cuts.start > 3, "the cuts reached no transaction");
}
