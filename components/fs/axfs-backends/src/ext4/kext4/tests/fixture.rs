//! Offset partition and deterministic I/O controls for mount tests.

use core::time::Duration;
#[cfg(feature = "host-image-tests")]
use std::{fs::File, os::unix::fs::FileExt, path::PathBuf, process::Command};

use atomic_waker::AtomicWaker;

use super::*;

pub(super) struct Image {
    #[cfg(feature = "host-image-tests")]
    path: PathBuf,
    #[cfg(not(feature = "host-image-tests"))]
    disk: RamDisk,
    pub(super) gate: Arc<IoGate>,
}

impl Image {
    pub(super) fn new(journal: bool) -> Self {
        let gate = IoGate {
            writes: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            fail_next: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            read_lba: AtomicU64::new(u64::MAX),
            blocked: AtomicBool::new(false),
            ready: AtomicWaker::new(),
            resume: ax_block::os::runtime_ops().unwrap().notification(),
            released: ax_block::os::runtime_ops().unwrap().notification(),
        };
        Self::format(journal, Arc::new(gate))
    }

    pub(super) fn mount(&self) -> (Filesystem, FsContext) {
        #[cfg(not(feature = "host-image-tests"))]
        let file = self.disk.clone();
        #[cfg(feature = "host-image-tests")]
        let file = File::options()
            .read(true)
            .write(true)
            .open(&self.path)
            .unwrap();
        let device = Partition {
            disk: file,
            gate: self.gate.clone(),
        };
        let region = BlockRegion::new(8, device.num_blocks() - 8);
        let fs = crate::ext4::mount_test_volume(Box::new(device), region, false, None).unwrap();
        let context = FsContext::new(Mountpoint::new_root(&fs).root_location()).unwrap();
        (fs, context)
    }

    pub(super) fn wait_released(&self) {
        assert!(!self.gate.released.wait_timeout(Duration::from_secs(10)));
    }

    pub(super) fn check_clean_mount(&self) {
        let counts = || {
            (
                self.gate.writes.load(Ordering::Acquire),
                self.gate.flushes.load(Ordering::Acquire),
            )
        };
        let before = counts();
        #[cfg(not(feature = "host-image-tests"))]
        let device = Partition {
            disk: self.disk.clone(),
            gate: self.gate.clone(),
        };
        #[cfg(feature = "host-image-tests")]
        let device = Partition {
            disk: File::open(&self.path).unwrap(),
            gate: self.gate.clone(),
        };
        let region = BlockRegion::new(8, device.num_blocks() - 8);
        let volume = Arc::new(Volume::new(Box::new(device), region).unwrap());
        let ready = wait(ReadyVolume::open(volume, MountMode::CleanReadOnly)).unwrap();
        let fs = ready
            .publish(
                ax_fs_ng::filesystem_domain(),
                ax_fs_ng::block_filesystem::page_cache_host(),
                None,
            )
            .unwrap();
        assert!(fs.is_readonly());
        assert!(fs.root_dir().metadata().is_ok());
        fs.shutdown().unwrap();
        drop(fs);
        self.wait_released();
        assert_eq!(counts(), before);
        #[cfg(feature = "host-image-tests")]
        assert!(
            Command::new("e2fsck")
                .arg("-fn")
                .arg(&self.path)
                .status()
                .unwrap()
                .success()
        );
    }

    #[cfg(not(feature = "host-image-tests"))]
    fn format(journal: bool, gate: Arc<IoGate>) -> Self {
        let mut bytes = formatted_bytes(32 << 20);
        if !journal {
            // This single-group fixture has no backup or metadata checksum.
            // Detach the internal journal but leave its blocks allocated to
            // the reserved inode so the free-space accounting stays intact.
            let sb = &mut bytes[1024..2048];
            assert_eq!(sb[101] & 0x04, 0);
            assert_ne!(sb[92] & 4, 0);
            sb[92] &= !4;
            sb[224..228].fill(0);
        }
        Self {
            disk: Arc::new(std::sync::Mutex::new(bytes)),
            gate,
        }
    }

    #[cfg(feature = "host-image-tests")]
    fn format(journal: bool, gate: Arc<IoGate>) -> Self {
        let path = std::env::temp_dir().join(std::format!("axfs-kext4-{}.img", std::process::id()));
        let file = File::create_new(&path).unwrap();
        let image = Self { path, gate };
        let features = if journal {
            "extent,64bit,huge_file,metadata_csum"
        } else {
            "extent,64bit,huge_file,metadata_csum,^has_journal"
        };
        file.set_len(32 << 20).unwrap();
        assert!(
            Command::new("mke2fs")
                .args(["-q", "-F", "-t", "ext4", "-b", "4096", "-O", features])
                .arg(&image.path)
                .status()
                .unwrap()
                .success()
        );
        image
    }
}

#[cfg(feature = "host-image-tests")]
impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(super) async fn prepare_directory(context: &FsContext) -> VfsResult<()> {
    // mke2fs already creates a multi-block lost+found.
    if cfg!(feature = "host-image-tests") {
        return Ok(());
    }
    context
        .create_dir_async(
            "/lost+found",
            NodePermission::from_bits_truncate(0o700),
            0,
            0,
            &AllowAllPolicy,
        )
        .await?;
    context.write_async("/lost+found/seed", b"").await?;
    let source = context.resolve_async("/lost+found/seed").await?;
    for index in 0..16 {
        let path = alloc::format!("/lost+found/{index:0252}");
        context
            .link_async(&source, path.as_str(), &AllowAllPolicy)
            .await?;
    }
    Ok(())
}

#[cfg(not(feature = "host-image-tests"))]
type RamDisk = Arc<std::sync::Mutex<alloc::vec::Vec<u8>>>;

pub(super) fn formatted_bytes(size: usize) -> alloc::vec::Vec<u8> {
    use ::kext4::{
        format::{Formatter, Options},
        io::IoOperation,
    };

    let mut bytes = alloc::vec![0; size];
    let options = Options {
        block_size: 4096,
        inode_size: 256,
        uuid: [1; 16],
    };
    for op in Formatter::new(size as u64, options).unwrap() {
        if let IoOperation::Write { block, data } = op {
            bytes[block as usize * 4096..][..data.len()].copy_from_slice(&data);
        }
    }
    bytes
}

pub(super) struct IoGate {
    writes: AtomicU64,
    pub(super) flushes: AtomicU64,
    pub(super) fail_next: AtomicBool,
    pub(super) armed: AtomicBool,
    pub(super) read_lba: AtomicU64,
    pub(super) blocked: AtomicBool,
    pub(super) ready: AtomicWaker,
    pub(super) resume: Arc<dyn ax_block::os::BlockNotification>,
    released: Arc<dyn ax_block::os::BlockNotification>,
}

impl IoGate {
    fn pause(&self) {
        self.blocked.store(true, Ordering::Release);
        self.ready.wake();
        assert!(!self.resume.wait_timeout(Duration::from_secs(10)));
    }
}

struct Partition {
    #[cfg(not(feature = "host-image-tests"))]
    disk: RamDisk,
    #[cfg(feature = "host-image-tests")]
    disk: File,
    gate: Arc<IoGate>,
}

impl Drop for Partition {
    fn drop(&mut self) {
        self.gate.released.notify();
    }
}

impl BlockDevice for Partition {
    fn name(&self) -> &str {
        "kext4-offset"
    }
    fn block_size(&self) -> usize {
        512
    }
    fn num_blocks(&self) -> u64 {
        8 + (32 << 20) / 512
    }
    fn read_block(&mut self, lba: u64, out: &mut [u8]) -> BlockResult {
        if self
            .gate
            .read_lba
            .compare_exchange(lba, u64::MAX, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.gate.pause();
        }
        #[cfg(not(feature = "host-image-tests"))]
        {
            let offset = (lba - 8) as usize * 512;
            out.copy_from_slice(&self.disk.lock().unwrap()[offset..][..out.len()]);
            Ok(())
        }
        #[cfg(feature = "host-image-tests")]
        self.disk
            .read_exact_at(out, (lba - 8) * 512)
            .map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, lba: u64, data: &[u8]) -> BlockResult {
        self.gate.writes.fetch_add(1, Ordering::Release);
        if self.gate.fail_next.swap(false, Ordering::AcqRel) {
            return Err(BlockError::Io);
        }
        if self.gate.armed.swap(false, Ordering::AcqRel) {
            self.gate.pause();
        }
        #[cfg(not(feature = "host-image-tests"))]
        {
            let offset = (lba - 8) as usize * 512;
            self.disk.lock().unwrap()[offset..][..data.len()].copy_from_slice(data);
            Ok(())
        }
        #[cfg(feature = "host-image-tests")]
        self.disk
            .write_all_at(data, (lba - 8) * 512)
            .map_err(|_| BlockError::Io)
    }
    fn flush(&mut self) -> BlockResult {
        #[cfg(feature = "host-image-tests")]
        self.disk.sync_all().map_err(|_| BlockError::Io)?;
        self.gate.flushes.fetch_add(1, Ordering::Release);
        Ok(())
    }
}
