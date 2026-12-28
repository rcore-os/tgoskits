//! A small journal workload: how often it rewrites the journal
//! superblock, and what a power cut around each rewrite leaves.
//!
//! Small transactions fill the journal ring several times over. Each time
//! the ring runs short, a checkpoint writes home blocks and then moves the
//! durable log tail in the journal superblock. The first test bounds how
//! many times the workload writes that superblock. The second records every write
//! and cuts power at points around each tail update, then mounts what is
//! left and reads every file back.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    rc::Rc,
};

use rsext4::{
    checksum::jbd2_update_superblock_checksum, endian::DiskFormat, error::Ext4Result,
    jbd2::jbdstruct::JournalSuperBlock, *,
};

const VOLUME_BYTES: usize = 22 << 20;
/// Limit the usable ring within the allocated journal inode so that even
/// a short sequence of real transactions exercises repeated checkpoints.
/// A transaction can claim one third of the ring minus bookkeeping.
/// This leaves room for the 39 credits reserved by file creation.
const JOURNAL_BLOCKS: u32 = 192;
/// The files the workload rewrites in turn.
const FILES: u64 = 3;
/// The write-and-sync steps of the workload.
const STEPS: u64 = 144;
/// Every this many steps, one file is removed and created again.
const RECREATE_EVERY: u64 = FILES * FILE_BLOCKS;
/// The blocks of each file that the workload rewrites.
const FILE_BLOCKS: u64 = 4;
/// The most journal superblock writes allowed per fill of the journal ring,
/// from mount to the last sync. Each due checkpoint empties the ring with
/// one tail update, and the next commit records the new tail, so a fill
/// costs about two writes besides those of mount. The bound allows earlier
/// checkpoints but rejects moving the tail for nearly every transaction.
const MAXIMUM_JOURNAL_SUPERBLOCK_WRITES_PER_RING_FILL: usize = 8;
/// Fail before replaying an excessive number of cuts if the policy regresses.
const MAXIMUM_CUTS: usize = 200;

/// The journal superblock magic and its two block types, version 1 and version 2.
const JOURNAL_MAGIC: [u8; 4] = [0xc0, 0x3b, 0x39, 0x98];
const JOURNAL_SUPERBLOCK_TYPES: [u8; 2] = [3, 4];
/// Byte offset of `s_maxlen` in the journal superblock (big-endian).
const JOURNAL_LENGTH_OFFSET_BYTES: usize = 16;

fn is_journal_superblock(block: &[u8]) -> bool {
    block[..4] == JOURNAL_MAGIC && JOURNAL_SUPERBLOCK_TYPES.contains(&block[7])
}

/// One block write as the device received it, with the number of workload
/// operations finished when it arrived.
struct Write {
    block: usize,
    bytes: Vec<u8>,
    operations_done: usize,
}

struct Storage {
    bytes: Vec<u8>,
    /// Writes since the log was armed, in order; `None` keeps no log.
    log: Option<Vec<Write>>,
    operations_done: usize,
}

#[derive(Clone)]
struct Device(Rc<RefCell<Storage>>);

impl Device {
    fn new(bytes: Vec<u8>) -> Self {
        Self(Rc::new(RefCell::new(Storage {
            bytes,
            log: None,
            operations_done: 0,
        })))
    }
}

impl BlockIo for Device {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        output.copy_from_slice(&self.0.borrow().bytes[start..start + output.len()]);
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let first = sector.as_usize()?;
        let mut storage = self.0.borrow_mut();
        let operations_done = storage.operations_done;
        if let Some(log) = storage.log.as_mut() {
            for (index, block) in input.chunks(BLOCK_SIZE).enumerate() {
                log.push(Write {
                    block: first + index,
                    bytes: block.to_vec(),
                    operations_done,
                });
            }
        }
        let start = first * BLOCK_SIZE;
        storage.bytes[start..start + input.len()].copy_from_slice(input);
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(
            BLOCK_SIZE as u32,
            (self.0.borrow().bytes.len() / BLOCK_SIZE) as u64,
        )
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_600_000_000, 0))
    }
}

type Mounted = Ext4<Device, MountedServices<(), NoopObserver>>;

enum Operation {
    Create(String),
    /// Writes one block of `tag` bytes at file block `block`, then syncs.
    Write {
        name: String,
        block: u64,
        tag: u32,
    },
    Unlink(String),
    Sync,
}

fn file_name(index: u64) -> String {
    format!("j{index}")
}

fn workload() -> Vec<Operation> {
    let mut operations: Vec<Operation> = (0..FILES)
        .map(|i| Operation::Create(file_name(i)))
        .collect();
    for step in 0..STEPS {
        operations.push(Operation::Write {
            name: file_name(step % FILES),
            block: (step / FILES) % FILE_BLOCKS,
            tag: u32::try_from(step).unwrap(),
        });
        if step % RECREATE_EVERY == RECREATE_EVERY - 1 {
            let name = file_name((step / RECREATE_EVERY) % FILES);
            operations.push(Operation::Unlink(name.clone()));
            operations.push(Operation::Create(name));
            operations.push(Operation::Sync);
        }
    }
    operations
}

fn block_bytes(tag: u32) -> Vec<u8> {
    tag.to_le_bytes().repeat(BLOCK_SIZE / 4)
}

fn name(raw: &str) -> FileName<'_> {
    FileName::new(raw.as_bytes()).unwrap()
}

fn mount(device: Device) -> Mounted {
    let services = MountServices::new(FixedClock, (), NoopObserver);
    Ext4::mount(device, services, MountOptions::read_write()).unwrap()
}

fn run(fs: &mut Mounted, operation: &Operation) {
    let root = fs.root_inode();
    match operation {
        Operation::Create(file) => {
            fs.create_regular_file(
                MutationContext::new(0, 0, 0, 0),
                root,
                name(file),
                FilePermissions::new(0o644).unwrap(),
            )
            .unwrap();
        }
        Operation::Write {
            name: file,
            block,
            tag,
        } => {
            let inode = fs.lookup_child(root, name(file)).unwrap().unwrap().number;
            fs.write_inode(inode, block * BLOCK_SIZE as u64, &block_bytes(*tag))
                .unwrap();
            fs.sync().unwrap();
        }
        Operation::Unlink(file) => {
            let outcome = fs.unlink(root, name(file)).unwrap();
            if outcome.requires_reap() {
                fs.reap_unlinked_inode(outcome.inode).unwrap();
            }
        }
        Operation::Sync => fs.sync().unwrap(),
    }
}

/// Every file's contents after each prefix of the workload: `states[p]`
/// holds the files after the first `p` operations.
fn model_states(operations: &[Operation]) -> Vec<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let mut states = vec![files.clone()];
    for operation in operations {
        match operation {
            Operation::Create(file) => {
                files.insert(file.clone(), Vec::new());
            }
            Operation::Write { name, block, tag } => {
                let contents: &mut Vec<u8> = files.get_mut(name).unwrap();
                let start = usize::try_from(*block).unwrap() * BLOCK_SIZE;
                if contents.len() < start + BLOCK_SIZE {
                    contents.resize(start + BLOCK_SIZE, 0);
                }
                contents[start..start + BLOCK_SIZE].copy_from_slice(&block_bytes(*tag));
            }
            Operation::Unlink(file) => {
                files.remove(file);
            }
            Operation::Sync => {}
        }
        states.push(files.clone());
    }
    states
}

/// The operations after which the workload synced, so that a power cut
/// after them can never lose them: `synced[p]` is the latest such count at
/// or before `p`.
fn synced_prefixes(operations: &[Operation]) -> Vec<usize> {
    let mut last = 0;
    let mut synced = vec![0];
    for (index, operation) in operations.iter().enumerate() {
        if matches!(operation, Operation::Write { .. } | Operation::Sync) {
            last = index + 1;
        }
        synced.push(last);
    }
    synced
}

/// Formats a volume and returns it with the writes of the whole workload,
/// from mount to the last sync.
fn recorded_workload(operations: &[Operation]) -> (Vec<u8>, Vec<Write>) {
    let device = format(
        Device::new(vec![0; VOLUME_BYTES]),
        FixedClock,
        MkfsOptions::default(),
    )
    .unwrap();
    {
        let mut storage = device.0.borrow_mut();
        let (blocks, _) = storage.bytes.as_chunks_mut::<BLOCK_SIZE>();
        let block = blocks
            .iter_mut()
            .find(|block| is_journal_superblock(block.as_slice()))
            .expect("fresh journal superblock");
        let mut journal = JournalSuperBlock::decode_checked(block).unwrap();
        assert!(journal.s_maxlen >= JOURNAL_BLOCKS);
        journal.s_maxlen = JOURNAL_BLOCKS;
        jbd2_update_superblock_checksum(&mut journal);
        journal.to_disk_bytes(block);
    }
    let pristine = device.0.borrow().bytes.clone();
    device.0.borrow_mut().log = Some(Vec::new());
    let storage = Rc::clone(&device.0);
    let mut fs = mount(device);
    for operation in operations {
        run(&mut fs, operation);
        storage.borrow_mut().operations_done += 1;
    }
    let log = storage.borrow_mut().log.take().unwrap();
    (pristine, log)
}

fn read_files(fs: &mut Mounted) -> BTreeMap<String, Vec<u8>> {
    let root = fs.root_inode();
    let mut files = BTreeMap::new();
    for index in 0..FILES {
        let file = file_name(index);
        let Some(info) = fs.lookup_child(root, name(&file)).unwrap() else {
            continue;
        };
        let mut contents = vec![0; usize::try_from(info.size).unwrap()];
        let copied = fs.read_inode(info.number, 0, &mut contents).unwrap();
        assert_eq!(copied, contents.len(), "{file}: short read");
        files.insert(file, contents);
    }
    files
}

#[test]
fn journal_superblock_writes_stay_few_while_the_ring_wraps() {
    let operations = workload();
    let (_, log) = recorded_workload(&operations);
    let superblock_writes = log
        .iter()
        .filter(|w| is_journal_superblock(&w.bytes))
        .count();
    let ring = journal_ring(&log);
    let journal_length = ring.len() + 1;
    let journal_writes = log.iter().filter(|w| ring.contains(&w.block)).count();
    assert!(
        journal_writes > 2 * journal_length,
        "the workload must wrap the ring: {journal_writes} writes, ring of {journal_length}"
    );
    let ring_fills = journal_writes.div_ceil(journal_length);
    let maximum = MAXIMUM_JOURNAL_SUPERBLOCK_WRITES_PER_RING_FILL * ring_fills;
    assert!(
        superblock_writes <= maximum,
        "{superblock_writes} journal superblock writes over {journal_writes} journal writes \
         ({ring_fills} ring fills); at most {maximum} allowed"
    );
}

/// The journal's log blocks, after its superblock, as the first journal
/// superblock write records them.
fn journal_ring(log: &[Write]) -> Range<usize> {
    let superblock = log
        .iter()
        .find(|w| is_journal_superblock(&w.bytes))
        .unwrap();
    let length = u32::from_be_bytes(
        superblock.bytes[JOURNAL_LENGTH_OFFSET_BYTES..JOURNAL_LENGTH_OFFSET_BYTES + 4]
            .try_into()
            .unwrap(),
    );
    superblock.block + 1..superblock.block + usize::try_from(length).unwrap()
}

/// The write counts at which the power-cut test stops the device. Around
/// every journal superblock write, those of mount included, it takes every
/// count from the last log write before it to just after it: for a tail
/// update, every prefix of its checkpoint, home blocks and the update
/// itself. Elsewhere it takes a sparse sample.
fn cut_points(log: &[Write]) -> Vec<usize> {
    const SAMPLE_EVERY: usize = 31;
    let ring = journal_ring(log);
    let mut cuts = BTreeSet::new();
    let mut last_log_write = 0;
    for (index, write) in log.iter().enumerate() {
        if ring.contains(&write.block) {
            last_log_write = index;
        } else if is_journal_superblock(&write.bytes) {
            cuts.extend(last_log_write..=index + 1);
        }
    }
    cuts.extend((0..=log.len()).step_by(SAMPLE_EVERY));
    cuts.into_iter().collect()
}

#[test]
fn power_cut_around_journal_tail_updates_keeps_every_synced_file() {
    let operations = workload();
    let states = model_states(&operations);
    let synced = synced_prefixes(&operations);
    let (pristine, log) = recorded_workload(&operations);
    let cuts = cut_points(&log);
    assert!(
        cuts.len() <= MAXIMUM_CUTS,
        "{} cut points exceed the cap of {MAXIMUM_CUTS}: the workload rewrites the journal \
         superblock too often, see journal_superblock_writes_stay_few_while_the_ring_wraps",
        cuts.len()
    );
    let mut image = pristine;
    let mut landed = 0;
    for cut in cuts {
        for write in &log[landed..cut] {
            let start = write.block * BLOCK_SIZE;
            image[start..start + BLOCK_SIZE].copy_from_slice(&write.bytes);
        }
        landed = cut;
        // `done` operations had returned when the device stopped; the next
        // one may have taken effect too.
        let done = log.get(cut).map_or(operations.len(), |w| w.operations_done);
        let mut fs = mount(Device::new(image.clone()));
        let files = read_files(&mut fs);
        let newest = (done + 1).min(operations.len());
        assert!(
            (synced[done]..=newest).any(|p| states[p] == files),
            "cut after {cut} of {} writes: the files match no state from operation {} to {newest}",
            log.len(),
            synced[done],
        );
    }
}
