//! Random operations, with a power loss between any two of them.
//!
//! Each file holds only its own tag and zeros. After every power loss the
//! volume mounts and no file reads the tag of another.

use super::{pending_shrink::drive_journal_progress, *};
use crate::{PreallocationOptions, RangeOperation, XattrNamespace, XattrSetMode, ZeroRangeOptions};

const DEVICE_BYTES: usize = 64 * 1024 * 1024;
const STEPS: usize = 100;
const SEED: u64 = 3;
const LIVE_FILES: usize = 14;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Synchronous,
    Sealed,
    Background,
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

fn mount_over(bytes: Vec<u8>) -> Ext4Result<TestMount> {
    let bytes = Arc::new(Mutex::new(bytes));
    let services = MountServices::new(TestClock, (), NoopObserver);
    Ext4::mount(MemoryDevice { bytes }, services, MountOptions::read_write())
}

fn formatted(block_size: u32) -> TestMount {
    let bytes = Arc::new(Mutex::new(alloc::vec![0; DEVICE_BYTES]));
    let options = MkfsOptions {
        block_size,
        ..MkfsOptions::default()
    };
    let device = format(MemoryDevice { bytes }, TestClock, options).unwrap();
    let services = MountServices::new(TestClock, (), NoopObserver);
    let mut mount = Ext4::mount(device, services, MountOptions::read_write()).unwrap();
    mount.use_shared_device_cache().unwrap();
    mount
}

struct Fuzz {
    mount: TestMount,
    random: Random,
    mode: Mode,
    block_size: u64,
    live: Vec<(u64, InodeNumber)>,
    created: u64,
    sealed: Option<crate::PreparedCommit<MemoryDevice>>,
    trace: alloc::string::String,
}

impl Fuzz {
    fn new(seed: u64, block_size: u32, mode: Mode) -> Self {
        let mut fuzz = Self {
            mount: formatted(block_size),
            random: Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            mode,
            block_size: u64::from(block_size),
            live: Vec::new(),
            created: 0,
            sealed: None,
            trace: alloc::format!("seed {seed}, {block_size} bytes, {mode:?}"),
        };
        if mode == Mode::Background {
            fuzz.mount.enable_background_writeback().unwrap();
        }
        fuzz
    }

    fn run(mut self) {
        for step in 0..STEPS {
            let choice = self.random.below(100);
            self.trace.push_str(&alloc::format!("\n{step}: {choice}"));
            if let Err(error) = self.operate(choice) {
                self.trace.push_str(&alloc::format!(" {error:?}"));
                assert!(
                    self.mount.device.journal_abort_cause().is_none(),
                    "{}",
                    self.trace
                );
                if self.mode == Mode::Background && error.requires_journal_progress() {
                    drive_journal_progress(&mut self.mount);
                }
            }
            if self.random.below(4) == 0 {
                self.lose_power();
            }
            if self.random.below(3) == 0 {
                self.finish_sealed();
            }
        }
        self.finish_sealed();
        assert_own_tags(&mut self.mount, self.created, &self.trace);
    }

    fn operate(&mut self, choice: u64) -> Ext4Result<()> {
        let size = self.block_size;
        let pick = self.random.below(self.live.len().max(1) as u64) as usize;
        let offset = self.random.below(40) * size;
        let length = (1 + self.random.below(8)) * size;
        let ragged = offset + self.random.below(size / 512) * 512;
        let Some(&(serial, number)) = self.live.get(pick) else {
            return self.create();
        };
        let mount = &mut self.mount;
        match choice {
            0..=11 if self.live.len() < LIVE_FILES => self.create(),
            0..=11 => Ok(()),
            12..=44 => {
                let data = tag(serial).repeat(length as usize / 2);
                mount.write_inode(number, offset, &data)
            }
            45..=56 => mount.truncate_inode(number, ragged),
            57..=66 => mount.operate_inode_range(number, ragged, length, RangeOperation::PunchHole),
            67..=70 => {
                let zero = RangeOperation::Zero(ZeroRangeOptions::KEEP_SIZE);
                mount.operate_inode_range(number, ragged, length, zero)
            }
            71..=73 => mount.operate_inode_range(number, offset, length, RangeOperation::Collapse),
            74..=76 => mount.operate_inode_range(number, offset, length, RangeOperation::Insert),
            77..=80 => {
                let options = PreallocationOptions::KEEP_SIZE;
                mount.preallocate_inode(number, offset, length, options)
            }
            81..=90 => self.delete(pick),
            91..=93 => {
                let (value, mode) = ([0xee; 700], XattrSetMode::Upsert);
                mount.set_xattr(number, XattrNamespace::User, b"name", &value, mode)
            }
            94..=95 => mount.remove_xattr(number, XattrNamespace::User, b"name"),
            _ => self.commit(choice),
        }
    }

    fn create(&mut self) -> Ext4Result<()> {
        let name = alloc::format!("{}", self.created);
        let permissions = FilePermissions::new(0o600).unwrap();
        let context = MutationContext::new(0, 0, 0, 0);
        let root = self.mount.root_inode();
        let name = FileName::new(name.as_bytes()).unwrap();
        let number = self
            .mount
            .create_regular_file(context, root, name, permissions)?
            .number;
        self.live.push((self.created, number));
        self.created += 1;
        Ok(())
    }

    fn delete(&mut self, pick: usize) -> Ext4Result<()> {
        let (serial, number) = self.live[pick];
        let name = alloc::format!("{serial}");
        let root = self.mount.root_inode();
        let _ = self
            .mount
            .unlink(root, FileName::new(name.as_bytes()).unwrap())?;
        self.live.swap_remove(pick);
        self.mount.reap_unlinked_inode(number)
    }

    fn commit(&mut self, choice: u64) -> Ext4Result<()> {
        if self.sealed.is_some() {
            return Ok(());
        }
        if self.mode == Mode::Background {
            drive_journal_progress(&mut self.mount);
            return Ok(());
        }
        if self.mode == Mode::Sealed && choice > 96 {
            self.sealed = Some(self.mount.prepare_sync()?);
            return Ok(());
        }
        self.mount.sync()
    }

    fn finish_sealed(&mut self) {
        if let Some(sealed) = self.sealed.take() {
            let mut receipt = sealed.execute();
            self.mount.finish_sync(&mut receipt).unwrap();
        }
    }

    fn lose_power(&mut self) {
        let mut bytes = alloc::vec![0; DEVICE_BYTES];
        let blocks = (DEVICE_BYTES as u64 / self.block_size) as u32;
        self.mount
            .device
            .read_blocks_uncached(&mut bytes, crate::bmalloc::AbsoluteBN::new(0), blocks)
            .unwrap();
        let mut after = mount_over(bytes)
            .unwrap_or_else(|error| panic!("{error:?} on mount after {}", self.trace));
        assert_own_tags(&mut after, self.created, &self.trace);
    }
}

fn tag(serial: u64) -> [u8; 2] {
    [(serial % 251) as u8 + 1, (serial / 251) as u8 + 1]
}

fn assert_own_tags(mount: &mut TestMount, created: u64, trace: &str) {
    let root = mount.root_inode();
    let mut buffer = alloc::vec![0; 80 * 4096];
    for serial in 0..created {
        let name = alloc::format!("{serial}");
        let name = FileName::new(name.as_bytes()).unwrap();
        let Some(number) = mount.lookup_child_number(root, name).unwrap() else {
            continue;
        };
        let read = mount
            .read_inode(number, 0, &mut buffer)
            .unwrap_or_else(|error| panic!("{error:?} reading {serial} after {trace}"));
        for pair in buffer[..read & !1].chunks(2) {
            assert!(
                pair == [0, 0] || pair == tag(serial),
                "file {serial} reads {pair:?} after {trace}"
            );
        }
    }
}

fn fuzz(block_size: u32, mode: Mode) {
    Fuzz::new(SEED, block_size, mode).run();
}

#[test]
fn synchronous_commits_survive_random_power_losses() {
    fuzz(1024, Mode::Synchronous);
    fuzz(4096, Mode::Synchronous);
}

#[test]
fn sealed_commits_survive_random_power_losses() {
    fuzz(1024, Mode::Sealed);
    fuzz(4096, Mode::Sealed);
}

#[test]
fn background_commits_survive_random_power_losses() {
    fuzz(1024, Mode::Background);
    fuzz(4096, Mode::Background);
}
