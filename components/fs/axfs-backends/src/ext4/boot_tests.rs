//! Host-image coverage of the GPT-to-ext4 growth sequence and device preflight.
//! These tests exercise the shared device helper, not boot-time root selection
//! or the mount registry. Linux e2fsck independently checks the resulting ext4.

use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use ax_block::{
    BlockDevice as FsBlockDevice, BlockError, BlockResult,
    block::BlockRegion,
    volume::{DeviceReader as VolumeReader, DiskId, PartitionTableKind, VolumeScan, scan_volumes},
};
use ax_fs_ng::{
    block_error_to_vfs_error,
    root::{RootSelector, host_test::RootObservation},
};
use axfs_ng_vfs::{Mountpoint, VfsError};
#[cfg(feature = "rsext4")]
use rsext4::{endian::DiskFormat, superblock::Ext4Superblock};

use super::{
    Ext4Backend,
    probe::{read_filesystem_bytes, read_uuid},
};

fn filesystem_geometry(bytes: &[u8]) -> (u64, u64) {
    #[cfg(not(feature = "rsext4"))]
    {
        let sb = ::kext4::Ext4DiskSuperblock::decode(bytes).unwrap();
        (sb.blocks_count(), u64::from(sb.block_size()))
    }
    #[cfg(feature = "rsext4")]
    {
        let sb = Ext4Superblock::from_disk_bytes(bytes);
        (sb.blocks_count(), sb.block_size())
    }
}

/// Counts actual device operations across independent views of one fixture.
#[derive(Default)]
struct IoTrace {
    /// Number of sector writes requested by the growth path.
    writes: AtomicUsize,
    /// Number of durability barriers requested by the growth path.
    flushes: AtomicUsize,
    /// One injected table-write failure; subsequent filesystem I/O can recover.
    fail_next_write: AtomicBool,
    /// Absolute one-based write to fail after a durable GPT backup.
    fail_write_at: AtomicUsize,
}

/// File-backed whole disk whose advertised capabilities exercise growth skips.
struct Image {
    /// Open file used by this device view for positional block I/O.
    file: File,
    /// Source image path used to create a fresh independent I/O view.
    path: PathBuf,
    /// Advertised read-only capability checked before any growth operation.
    readonly: bool,
    /// Advertised flush capability; false makes automatic growth ineligible.
    flush: bool,
    /// Shared counters include writes and barriers from forked mount views.
    trace: Arc<IoTrace>,
}

impl Image {
    /// Opens `path` as a writable image advertising durable flush support.
    fn open(path: PathBuf) -> Self {
        Self {
            file: OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap(),
            path,
            readonly: false,
            flush: true,
            trace: Arc::default(),
        }
    }
}

impl FsBlockDevice for Image {
    /// Returns a stable diagnostic name for the fixture device.
    fn name(&self) -> &str {
        "root-grow-image"
    }
    /// Returns current file length in 512-byte sectors.
    fn num_blocks(&self) -> u64 {
        self.file.metadata().unwrap().len() / 512
    }
    /// Returns the fixed 512-byte logical sector size.
    fn block_size(&self) -> usize {
        512
    }
    /// Exposes the injected read-only flag to the production preflight.
    fn is_read_only(&self) -> bool {
        self.readonly
    }
    /// Exposes the injected durability capability to the production preflight.
    fn supports_flush(&self) -> bool {
        self.flush
    }
    /// Reads one sector at LBA `block` into `output`, forwarding file errors.
    fn read_block(&mut self, block: u64, output: &mut [u8]) -> BlockResult {
        self.file
            .seek(SeekFrom::Start(block * 512))
            .and_then(|_| self.file.read_exact(output))
            .map_err(|_| BlockError::InvalidState)
    }
    /// Writes one-sector `input` at LBA `block`; eligibility is checked by the
    /// growth helper before this fixture's writable file can be used.
    fn write_block(&mut self, block: u64, input: &[u8]) -> BlockResult {
        let write = self.trace.writes.fetch_add(1, Ordering::Relaxed) + 1;
        if self.trace.fail_next_write.swap(false, Ordering::Relaxed)
            || self.trace.fail_write_at.load(Ordering::Relaxed) == write
        {
            return Err(BlockError::Io);
        }
        self.file
            .seek(SeekFrom::Start(block * 512))
            .and_then(|_| self.file.write_all(input))
            .map_err(|_| BlockError::InvalidState)
    }
    /// Synchronizes file contents and propagates host durability failures.
    fn flush(&mut self) -> BlockResult {
        self.trace.flushes.fetch_add(1, Ordering::Relaxed);
        self.file.sync_all().map_err(|_| BlockError::InvalidState)
    }
    /// Reopens the same image with default capabilities and an independent
    /// cursor; capability skips must not issue I/O through the forked view.
    fn fork_io(&self) -> BlockResult<Box<dyn FsBlockDevice>> {
        let mut view = Self::open(self.path.clone());
        view.trace = self.trace.clone();
        view.readonly = self.readonly;
        if self.readonly {
            view.file = File::open(&self.path).unwrap();
        }
        view.flush = self.flush;
        Ok(Box::new(view))
    }
}

/// Runs host `program` with `args` and fails with captured output on nonzero exit.
fn command(program: &str, args: &[&str]) {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{program}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Runs the independent partition-image fixture tool and reports its errors.
fn partition_image_tool(args: &[&str]) {
    let helper =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ax-block/tests/partition_image.py");
    let output = Command::new("python3")
        .arg(helper)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The production helper returns the live owner; the fixture explicitly
/// unmounts that same owner so Linux can check the resulting clean image.
fn grow_image(
    disk: &mut dyn FsBlockDevice,
    disk_index: usize,
    index: Option<usize>,
) -> axfs_ng_vfs::VfsResult<Option<VolumeScan>> {
    let expected = RootObservation::new(disk, disk_index, index, false)?;
    grow_observed_image(disk, &expected, None)
}

fn grow_observed_image(
    disk: &mut dyn FsBlockDevice,
    expected: &RootObservation,
    selector: Option<&RootSelector>,
) -> axfs_ng_vfs::VfsResult<Option<VolumeScan>> {
    expected.grow(
        disk.fork_io().map_err(block_error_to_vfs_error)?,
        selector,
        &Ext4Backend,
    )
}

/// Grows only the root tail, skips read-only/no-flush devices, and verifies other
/// partition identity, ext4 contents and a repeated run using Linux host tools.
/// A fresh read-only backend also verifies persisted namespace-specific xattrs.
#[test]
fn root_growth_preserves_other_partitions_and_ext4_contents() {
    #[cfg(not(feature = "rsext4"))]
    ax_block::os::task::install_test_runtime_ops();
    super::test_register_ext4();
    // Cover both a usable partial group and a tail too small for metadata.
    for (table, disk_bytes) in [
        ("gpt", 128 * 1024 * 1024),
        ("gpt", 130 * 1024 * 1024 + 4096 + 33 * 512),
        ("dos", 128 * 1024 * 1024),
    ] {
        let directory =
            std::env::temp_dir().join(format!("axfs-root-growth-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let disk_path = directory.join("disk.img");
        let root_path = directory.join("root.img");
        File::create(&root_path)
            .unwrap()
            .set_len(48 * 1024 * 1024)
            .unwrap();
        command(
            "mkfs.ext4",
            &[
                "-q",
                "-F",
                "-b",
                "4096",
                "-g",
                "1024",
                root_path.to_str().unwrap(),
            ],
        );
        let payload = directory.join("keep");
        fs::write(&payload, b"preserved-root-payload").unwrap();
        command(
            "debugfs",
            &[
                "-w",
                "-R",
                &format!("write {} /keep", payload.display()),
                root_path.to_str().unwrap(),
            ],
        );
        let capability = directory.join("capability");
        // A valid revision-2 capability value with no capabilities granted.
        let capability_value = [0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        fs::write(&capability, capability_value).unwrap();
        for script in [
            "ea_set /keep user.capability user-metadata".to_string(),
            format!(
                "ea_set -f {} /keep security.capability",
                capability.display()
            ),
            format!("write {} /without-attrs", payload.display()),
        ] {
            command(
                "debugfs",
                &["-w", "-R", &script, root_path.to_str().unwrap()],
            );
        }
        if table == "gpt" && disk_bytes == 128 * 1024 * 1024 {
            // Whole-device ext4 growth must not depend on any partition table.
            let raw_path = directory.join("raw.img");
            fs::copy(&root_path, &raw_path).unwrap();
            let mut raw = Image::open(raw_path.clone());
            raw.file.set_len(96 * 1024 * 1024).unwrap();
            let scan = grow_image(&mut raw, 4, None).unwrap().unwrap();
            assert_eq!(scan.volumes[0].table_kind, PartitionTableKind::Raw);
            command("e2fsck", &["-fn", raw_path.to_str().unwrap()]);
            let output = Command::new("debugfs")
                .args(["-R", "cat /keep"])
                .arg(&raw_path)
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, b"preserved-root-payload");
            let capacity = raw.num_blocks();
            let superblock =
                read_filesystem_bytes(&mut raw, BlockRegion::from_num_blocks(capacity), 1024, 1024)
                    .unwrap();
            let (blocks, block_size) = filesystem_geometry(&superblock);
            assert_eq!(blocks * block_size, 96 * 1024 * 1024);
        }
        if table == "gpt" {
            partition_image_tool(&[
                "create-gpt",
                disk_path.to_str().unwrap(),
                "131072",
                "128",
                "2048",
                "2048",
                "boot",
                "4096",
                "98304",
                "rootfs",
            ]);
        } else {
            partition_image_tool(&[
                "create-mbr",
                disk_path.to_str().unwrap(),
                "131072",
                "2048",
                "2048",
                "4096",
                "98304",
            ]);
        }
        let mut disk = Image::open(disk_path.clone());
        disk.file.seek(SeekFrom::Start(2048 * 512)).unwrap();
        disk.file.write_all(&[0x5a; 512]).unwrap();
        disk.file.seek(SeekFrom::Start(4096 * 512)).unwrap();
        std::io::copy(&mut File::open(&root_path).unwrap(), &mut disk.file).unwrap();
        disk.file.set_len(disk_bytes).unwrap();
        let original = scan_volumes(&mut VolumeReader::new(&mut disk), DiskId(3)).unwrap();
        let output = Command::new("blkid")
            .args(["-p", "-s", "UUID", "-o", "value"])
            .arg(&root_path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let expected_uuid = String::from_utf8(output.stdout).unwrap().trim().to_string();
        let region = original.volumes[1].region;
        assert_eq!(
            read_uuid(
                &mut disk,
                BlockRegion::new(region.start_block, region.num_blocks),
            )
            .unwrap()
            .as_deref(),
            Some(expected_uuid.as_str())
        );
        if table == "gpt" && disk_bytes == 128 * 1024 * 1024 {
            let saved = fs::read(&disk_path).unwrap();
            for change in ["partuuid", "partlabel", "uuid"] {
                let expected = RootObservation::new(&mut disk, 3, Some(1), true).unwrap();
                let selector = match change {
                    "partuuid" => RootSelector::PartUuid(expected.part_uuid().unwrap().into()),
                    "partlabel" => RootSelector::PartLabel("rootfs".into()),
                    _ => RootSelector::FsUuid(expected_uuid.clone()),
                };
                assert!(expected.matches(&selector));
                assert!(expected.validate(&mut disk, &original, &selector).is_ok());
                match change {
                    "partuuid" => partition_image_tool(&[
                        "set-gpt-guid",
                        disk_path.to_str().unwrap(),
                        "2",
                        "11111111-2222-3333-4444-555555555555",
                    ]),
                    "partlabel" => partition_image_tool(&[
                        "set-gpt-label",
                        disk_path.to_str().unwrap(),
                        "2",
                        "replacement",
                    ]),
                    _ => {
                        let replacement = directory.join("replacement.img");
                        fs::copy(&root_path, &replacement).unwrap();
                        command(
                            "tune2fs",
                            &[
                                "-U",
                                "11111111-2222-3333-4444-555555555555",
                                replacement.to_str().unwrap(),
                            ],
                        );
                        disk.file
                            .seek(SeekFrom::Start(region.start_block * 512))
                            .unwrap();
                        std::io::copy(&mut File::open(&replacement).unwrap(), &mut disk.file)
                            .unwrap();
                    }
                }
                let writes = disk.trace.writes.load(Ordering::Relaxed);
                let flushes = disk.trace.flushes.load(Ordering::Relaxed);
                assert!(
                    grow_observed_image(&mut disk, &expected, Some(&selector)).is_err(),
                    "{change}: a replaced root must fail before growth or publication"
                );
                // Metadata identity is pinned for default selection too, even
                // when the new volume would still win the same rootfs slot.
                if change != "uuid" {
                    assert!(grow_observed_image(&mut disk, &expected, None).is_err());
                }
                // The same read-only validation protects ordinary-mount fallback.
                assert!(expected.refresh(&mut disk, &selector).is_err());
                assert_eq!(disk.trace.writes.load(Ordering::Relaxed), writes);
                assert_eq!(disk.trace.flushes.load(Ordering::Relaxed), flushes);
                disk.file.seek(SeekFrom::Start(0)).unwrap();
                disk.file.write_all(&saved).unwrap();
            }
        }
        // Automatic growth skips missing capabilities before changing metadata.
        let before = fs::read(&disk_path).unwrap();
        disk.readonly = true;
        assert!(grow_image(&mut disk, 3, Some(1)).unwrap().is_none());
        disk.readonly = false;
        disk.flush = false;
        assert!(grow_image(&mut disk, 3, Some(1)).unwrap().is_none());
        assert_eq!(fs::read(&disk_path).unwrap(), before);
        disk.flush = true;
        // Failure of the optional partition stage must not reject a root
        // that its independent normal recovery can still mount.
        disk.trace.fail_next_write.store(true, Ordering::Relaxed);
        let unchanged = grow_image(&mut disk, 3, Some(1)).unwrap().unwrap();
        assert_eq!(unchanged.volumes, original.volumes);
        if table == "gpt" {
            // A durable enlarged backup with the old valid primary must
            // remain retryable through the maintenance capability boundary.
            let mut header = [0; 512];
            disk.file.seek(SeekFrom::Start(512)).unwrap();
            disk.file.read_exact(&mut header).unwrap();
            let count = u32::from_le_bytes(header[80..84].try_into().unwrap());
            let size = u32::from_le_bytes(header[84..88].try_into().unwrap());
            let entries = (u64::from(count) * u64::from(size)).div_ceil(512) as usize;
            let cut = disk.trace.writes.load(Ordering::Relaxed) + entries + 2;
            disk.trace.fail_write_at.store(cut, Ordering::Relaxed);
            let interrupted = grow_image(&mut disk, 3, Some(1)).unwrap().unwrap();
            assert_eq!(interrupted.volumes, original.volumes);
            disk.trace.fail_write_at.store(0, Ordering::Relaxed);
        }
        let mut before_mount_count = [0u8; 2];
        disk.file
            .seek(SeekFrom::Start(4096 * 512 + 1024 + 52))
            .unwrap();
        disk.file.read_exact(&mut before_mount_count).unwrap();
        let scan = grow_image(&mut disk, 3, Some(1)).unwrap().unwrap();
        let mut after_mount_count = [0u8; 2];
        disk.file
            .seek(SeekFrom::Start(4096 * 512 + 1024 + 52))
            .unwrap();
        disk.file.read_exact(&mut after_mount_count).unwrap();
        assert_eq!(
            u16::from_le_bytes(after_mount_count),
            u16::from_le_bytes(before_mount_count) + 1,
            "GPT planning and ext4 growth must recover through one mount session",
        );
        assert_eq!(scan.volumes[0], original.volumes[0]);
        assert_eq!(scan.volumes[1].partuuid, original.volumes[1].partuuid);
        assert!(scan.volumes[1].region.num_blocks > original.volumes[1].region.num_blocks);
        let verifier = if table == "gpt" {
            "verify-gpt"
        } else {
            "verify-mbr"
        };
        partition_image_tool(&[verifier, disk_path.to_str().unwrap()]);
        disk.file.seek(SeekFrom::Start(2048 * 512)).unwrap();
        let mut marker = [0; 512];
        disk.file.read_exact(&mut marker).unwrap();
        assert_eq!(marker, [0x5a; 512]);
        let region = scan.volumes[1].region;
        // The second device ends one filesystem block into a new group, too
        // small for its metadata. Growth must keep the complete-group prefix.
        if disk_bytes != 128 * 1024 * 1024 {
            let raw = read_filesystem_bytes(
                &mut disk,
                BlockRegion::new(region.start_block, region.num_blocks),
                1024,
                1024,
            )
            .unwrap();
            let (blocks, _) = filesystem_geometry(&raw);
            assert_eq!(blocks, 32 * 1024);
            assert_eq!(region.num_blocks * 512 / 4096, blocks + 1);
        }
        // Recreate the interruption between GPT publication and ext4 growth:
        // equal GPT bounds must not treat the old filesystem as complete.
        disk.file
            .seek(SeekFrom::Start(region.start_block * 512))
            .unwrap();
        std::io::copy(&mut File::open(&root_path).unwrap(), &mut disk.file).unwrap();
        assert_eq!(
            grow_image(&mut disk, 3, Some(1)).unwrap().unwrap().volumes,
            scan.volumes
        );
        assert_eq!(
            read_uuid(
                &mut disk,
                BlockRegion::new(region.start_block, region.num_blocks),
            )
            .unwrap()
            .as_deref(),
            Some(expected_uuid.as_str())
        );
        disk.file
            .seek(SeekFrom::Start(region.start_block * 512))
            .unwrap();
        let mut extracted = File::create(&root_path).unwrap();
        std::io::copy(
            &mut (&mut disk.file).take(region.num_blocks * 512),
            &mut extracted,
        )
        .unwrap();
        command("e2fsck", &["-fn", root_path.to_str().unwrap()]);
        let output = Command::new("debugfs")
            .args(["-R", "cat /keep"])
            .arg(&root_path)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"preserved-root-payload");
        assert_readonly_xattrs(&root_path, &capability_value);
        // A repeated boot still recovers once, but preserves
        // committed geometry rather than publishing duplicate growth.
        let completed = fs::read(&disk_path).unwrap();
        assert_eq!(
            grow_image(&mut disk, 3, Some(1)).unwrap().unwrap().volumes,
            scan.volumes
        );
        if table == "gpt" {
            // A complete filesystem must not prevent repair of an invalid GPT copy.
            disk.file.seek(SeekFrom::Start(512 + 16)).unwrap();
            let mut checksum = [0];
            disk.file.read_exact(&mut checksum).unwrap();
            checksum[0] ^= 1;
            disk.file.seek(SeekFrom::Start(512 + 16)).unwrap();
            disk.file.write_all(&checksum).unwrap();
            assert_eq!(
                grow_image(&mut disk, 3, Some(1)).unwrap().unwrap().volumes,
                scan.volumes
            );
            assert!(
                fs::read(&disk_path).unwrap()[..4096 * 512] == completed[..4096 * 512],
                "GPT repair must preserve partition identity and the sibling partition"
            );
        }
        fs::remove_dir_all(directory).unwrap();
    }
}

/// Reads actual Linux-created on-disk entries through a fresh VFS mount.
fn assert_readonly_xattrs(path: &Path, capability: &[u8]) {
    let before = fs::read(path).unwrap();
    let mut source = Image::open(path.to_path_buf());
    source.file = File::open(path).unwrap();
    source.readonly = true;
    let trace = source.trace.clone();
    let blocks = source.num_blocks();
    std::println!("EXT4_READONLY_XATTR_IMAGE: {}", path.display());
    {
        let filesystem = super::mount_test_volume(
            Box::new(source),
            BlockRegion::from_num_blocks(blocks),
            true,
            None,
        )
        .unwrap();
        let root = Mountpoint::new_root(&filesystem).root_location();
        let file = root.lookup_no_follow("keep").unwrap();
        assert_eq!(
            file.get_xattr(b"user.capability").unwrap(),
            b"user-metadata"
        );
        assert_eq!(file.get_xattr(b"security.capability").unwrap(), capability);
        let plain = root.lookup_no_follow("without-attrs").unwrap();
        assert_eq!(
            plain.get_xattr(b"security.capability"),
            Err(VfsError::DataMissing)
        );
        assert_eq!(
            file.get_xattr(b"trusted.capability"),
            Err(VfsError::OperationNotSupported)
        );
        assert_eq!(file.get_xattr(b"security."), Err(VfsError::InvalidInput));
        assert_eq!(file.list_xattrs().unwrap(), [b"user.capability".to_vec()]);
    }
    assert_eq!(
        trace.writes.load(Ordering::Relaxed),
        0,
        "xattr reads wrote the source image"
    );
    assert_eq!(
        fs::read(path).unwrap(),
        before,
        "xattr reads changed on-disk bytes"
    );
}
