//! Special devices

#[cfg(feature = "audio")]
mod audio;
mod axivc;
pub(crate) mod card0;
#[cfg(feature = "rknpu")]
pub(crate) mod card1;
// The coherent dma-heap is shared by GPUs and other DMA devices.
mod dmaheap;
mod drm;
mod drm_kapi;
pub mod event;
mod fb;
#[cfg(feature = "sg2002")]
pub mod ion;
mod irq_service;
mod ivc_legacy;
mod kmsg;
#[cfg(feature = "k230-kpu")]
mod kpu;
#[cfg(feature = "dev-log")]
mod log;
pub(crate) mod r#loop;
#[cfg(feature = "memtrack")]
mod memtrack;
#[cfg(feature = "jpeg")]
mod mpp_service;
mod net;
#[cfg(feature = "sg2002")]
mod pinmux;
pub(super) mod pwm;
#[cfg(feature = "rga")]
pub(crate) mod rga;
mod rtc;
#[cfg(feature = "sg2002")]
pub mod tpu;
pub mod tty;

#[cfg(feature = "sg2002-cvi-usb-camera")]
mod cvi_jpu;

#[cfg(feature = "sg2002-cvi-usb-camera")]
mod cvi_usb_camera;

#[cfg(feature = "sg2002-cvi-usb-camera")]
mod cvi_vdec;
#[cfg(feature = "uvc")]
mod uvc_camera;
#[cfg(feature = "uvc")]
pub(crate) mod video;
#[cfg(feature = "uvc")]
mod video_allocator;
#[cfg(feature = "uvc")]
mod video_dir;

use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};

use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{DeviceId, Filesystem, NodeFlags, SpecialNodeKind, VfsError, VfsResult};

use crate::{device::BlockDeviceDriver, sync::Mutex};

#[cfg(feature = "sg2002")]
pub static ION_DEVICE: OnceLock<Arc<ion::IonDevice>> = OnceLock::new();
#[cfg(feature = "dev-log")]
pub use log::bind_dev_log;
use rand::{Rng, SeedableRng, rngs::ChaCha20Rng};

use crate::{
    device::{DeviceDriver, DeviceFamily, DeviceNode},
    pseudofs::{DirMaker, DirSchema, SimpleDir, SimpleFs, SimpleSymlink},
};

const RANDOM_SEED_STEP: u64 = 0x9e37_79b9_7f4a_7c15;

static RANDOM_SEED_COUNTER: AtomicU64 = AtomicU64::new(0xa076_1d64_78bd_642f);

#[cfg(any(feature = "sg2002", feature = "k230-kpu"))]
pub(super) struct IrqRegistration {
    handle: ax_runtime::hal::irq::IrqHandle,
}

#[cfg(any(feature = "sg2002", feature = "k230-kpu"))]
impl IrqRegistration {
    pub(super) const fn new(handle: ax_runtime::hal::irq::IrqHandle) -> Self {
        Self { handle }
    }

    pub(super) fn enable(&self) -> Result<(), ax_runtime::hal::irq::IrqError> {
        ax_runtime::hal::irq::enable_irq(self.handle)
    }
}

#[cfg(any(feature = "sg2002", feature = "k230-kpu"))]
impl Drop for IrqRegistration {
    fn drop(&mut self) {
        let _ = ax_runtime::hal::irq::disable_irq(self.handle);
        let _ = ax_runtime::hal::irq::free_irq(self.handle);
    }
}

#[cfg(any(feature = "sg2002", feature = "k230-kpu"))]
pub(super) fn request_shared_disabled(
    irq: ax_runtime::hal::irq::IrqId,
    handler: impl FnMut(ax_runtime::hal::irq::IrqContext) -> ax_runtime::hal::irq::IrqReturn
    + Send
    + 'static,
) -> Result<IrqRegistration, ax_runtime::hal::irq::IrqError> {
    let request = ax_runtime::hal::irq::IrqRequest::new(handler)
        .share_mode(ax_runtime::hal::irq::ShareMode::Shared)
        .auto_enable(ax_runtime::hal::irq::AutoEnable::No);
    ax_runtime::hal::irq::request_irq(irq, request).map(IrqRegistration::new)
}

const MEMORY_FAMILY: DeviceFamily = DeviceFamily::character(1, "mem");
const PTMX_FAMILY: DeviceFamily = DeviceFamily::character(5, "/dev/ptmx");

type MemoryDevice = (&'static str, DeviceId, Arc<dyn DeviceDriver>);
type BlockNode = (String, DeviceId, Arc<dyn BlockDeviceDriver>);

pub(crate) fn new_devfs(root_mount_device: u64) -> VfsResult<Filesystem> {
    let memory = MEMORY_FAMILY.register();
    let memory_devices: [MemoryDevice; 5] = [
        ("null", memory.device_id(3), Arc::new(Null)),
        ("zero", memory.device_id(5), Arc::new(Zero)),
        ("full", memory.device_id(7), Arc::new(Full)),
        ("random", memory.device_id(8), random_device().clone()),
        ("urandom", memory.device_id(9), random_device().clone()),
    ];
    for (_, id, driver) in &memory_devices {
        crate::device::register_char(*id, driver.clone())?;
    }
    let block_nodes = registered_block_nodes()?;
    Ok(SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "devtmpfs".into(),
        0x01021994,
        move |fs| builder(fs, root_mount_device, memory_devices, block_nodes),
    ))
}

fn registered_block_nodes() -> VfsResult<Vec<BlockNode>> {
    let mut nodes = Vec::new();
    for volume in ax_fs_ng::root::block_device_nodes()? {
        let name = volume
            .path
            .strip_prefix("/dev/")
            .ok_or(VfsError::InvalidData)?
            .to_string();
        let id = match volume.registration_name {
            Some(name) => DeviceFamily::block(volume.device.major(), name)
                .register()
                .device_id(volume.device.minor()),
            None => volume.device,
        };
        nodes.push((
            name,
            id,
            Arc::new(PhysicalBlock(volume)) as Arc<dyn BlockDeviceDriver>,
        ));
    }
    let loop_family = DeviceFamily::block(7, "loop").register();
    for minor in 0..16 {
        let id = loop_family.device_id(minor);
        nodes.push((
            format!("loop{minor}"),
            id,
            Arc::new(r#loop::LoopDevice::new(minor, id)),
        ));
    }
    for (_, id, driver) in &nodes {
        crate::device::register_block(*id, driver.clone())?;
    }
    Ok(nodes)
}

pub(crate) fn init_drm_kapi() {
    drm_kapi::init();
    if let Err(error) = ax_drm::init() {
        warn!("failed to initialize RDIF DRM device: {error}");
    }
}

pub(crate) fn new_devptsfs(options: tty::DevPtsOptions) -> Filesystem {
    SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "devpts".into(),
        0x00001cd1,
        move |fs| {
            let instance = tty::PtsInstance::new(options);
            SimpleDir::new_maker(fs.clone(), Arc::new(tty::PtsDir::new(fs, instance)))
        },
    )
}

struct Null;

impl DeviceDriver for Null {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Ok(0)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Ok(buf.len())
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM | NodeFlags::BLOCKING
    }
}

/// Placeholder root block device. starry has no real block-device backend for
/// the root mount; this node exists only so tools that resolve the root device
/// by scanning /dev (e.g. busybox `rdev`) can find a block node whose `rdev`
/// matches the root filesystem's `st_dev`. Real block I/O is unsupported:
/// read/write return `EIO` rather than silently succeeding, so the node never
/// masquerades as a working disk for `dd`/`blkid`/`fsck`.
struct RootBlk;

/// Mountable physical block device. Raw device I/O is not implemented here.
pub(crate) struct PhysicalBlock(pub ax_fs_ng::root::BlockDeviceNode);

impl BlockDeviceDriver for PhysicalBlock {
    #[cfg(any(feature = "ext4", feature = "fat"))]
    fn mount(
        self: Arc<Self>,
        _source: axfs_ng_vfs::Location,
        kind: ax_fs_ng::BlockFilesystemType,
        readonly: bool,
    ) -> VfsResult<Filesystem> {
        if !readonly && self.0.handle.device_info().read_only {
            return Err(VfsError::PermissionDenied);
        }
        ax_fs_ng::vfs::new_filesystem_from_handle(
            self.0.handle.clone(),
            &self.0.descriptor,
            kind,
            readonly,
        )
    }
}

impl DeviceDriver for PhysicalBlock {
    fn len(&self) -> VfsResult<u64> {
        Ok(self.0.region.num_blocks() * self.0.handle.device_info().logical_block_size as u64)
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::Io)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::Io)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }
}

impl DeviceDriver for RootBlk {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::Io)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::Io)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }
}

struct Zero;

impl DeviceDriver for Zero {
    fn read_at(&self, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        buf.fill(0);
        Ok(buf.len())
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Ok(buf.len())
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}

fn random_device() -> &'static Arc<Random> {
    static SOURCE: OnceLock<Arc<Random>> = OnceLock::new();
    SOURCE.call_once(|| Arc::new(Random::new()))
}

/// Supplies the kernel's random stream independently of the caller's mounts.
pub(crate) fn fill_random_bytes(buf: &mut [u8]) {
    random_device().fill(buf);
}

struct Random {
    state: Mutex<RandomState>,
}

impl Random {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(RandomState::new(random_seed())),
        }
    }

    fn fill(&self, buf: &mut [u8]) {
        self.state.lock().fill_bytes(buf);
    }

    #[cfg(all(test, axtest))]
    fn new_with_seed_for_test(seed: [u8; 32]) -> Self {
        Self {
            state: Mutex::new(RandomState::new(seed)),
        }
    }
}

struct RandomState {
    rng: ChaCha20Rng,
    reseed_count: u64,
}

impl RandomState {
    fn new(seed: [u8; 32]) -> Self {
        Self {
            rng: ChaCha20Rng::from_seed(seed),
            reseed_count: 0,
        }
    }

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        self.rng.fill_bytes(buf);
    }

    fn mix_entropy(&mut self, entropy: &[u8]) {
        self.mix_entropy_at(entropy, time_entropy());
    }

    fn mix_entropy_at(&mut self, entropy: &[u8], time_entropy: u64) {
        let mut seed = [0; 32];
        self.rng.fill_bytes(&mut seed);

        self.reseed_count = self.reseed_count.wrapping_add(1);
        fold_seed_word(&mut seed, entropy.len() as u64);
        fold_seed_word(&mut seed, self.reseed_count);
        fold_seed_word(&mut seed, time_entropy);

        for (idx, byte) in entropy.iter().copied().enumerate() {
            let seed_idx = idx % seed.len();
            seed[seed_idx] ^= byte.rotate_left((idx & 7) as u32);
        }

        self.rng = ChaCha20Rng::from_seed(seed);
    }
}

impl DeviceDriver for Random {
    fn read_at(&self, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        self.fill(buf);
        Ok(buf.len())
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        self.state.lock().mix_entropy(buf);
        Ok(buf.len())
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}

fn random_seed() -> [u8; 32] {
    // This counter only perturbs seeds created in the same timer tick; it does
    // not publish state to other threads.
    let counter = RANDOM_SEED_COUNTER.fetch_add(RANDOM_SEED_STEP, Ordering::Relaxed);
    let stack_addr = &counter as *const u64 as usize as u64;
    let mut state = time_entropy() ^ counter ^ stack_addr.rotate_left(17);
    let mut seed = [0; 32];

    for chunk in seed.as_chunks_mut::<{ core::mem::size_of::<u64>() }>().0 {
        state = splitmix64(state.wrapping_add(RANDOM_SEED_STEP));
        chunk.copy_from_slice(&state.to_le_bytes());
    }

    seed
}

fn time_entropy() -> u64 {
    ax_runtime::hal::time::monotonic_time_nanos()
}

fn fold_seed_word(seed: &mut [u8; 32], word: u64) {
    let mixed = splitmix64(word);
    for (idx, byte) in mixed.to_le_bytes().into_iter().enumerate() {
        let seed_idx = idx * 4 % seed.len();
        seed[seed_idx] ^= byte;
    }
}

fn splitmix64(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

#[cfg(all(test, axtest))]
fn random_write_mixes_entropy_for_test() -> bool {
    let seed = *b"0123456789abcdef0123456789abcdef";
    let baseline = Random::new_with_seed_for_test(seed);
    let mixed = Random::new_with_seed_for_test(seed);
    let mut discarded = [0; 32];
    let mut baseline_next = [0; 32];
    let mut mixed_next = [0; 32];

    if baseline.read_at(&mut discarded, 0) != Ok(discarded.len()) {
        return false;
    }
    if mixed.read_at(&mut discarded, 0) != Ok(discarded.len()) {
        return false;
    }
    if mixed.write_at(b"caller entropy", 0) != Ok(14) {
        return false;
    }
    if baseline.read_at(&mut baseline_next, 0) != Ok(baseline_next.len()) {
        return false;
    }
    if mixed.read_at(&mut mixed_next, 0) != Ok(mixed_next.len()) {
        return false;
    }

    baseline_next != mixed_next
        && splitmix64_determinism_rules_hold()
        && fold_seed_word_xors_into_byte_indices()
}

#[cfg(test)]
fn splitmix64_determinism_rules_hold() -> bool {
    // splitmix64 is a pure bijection: the same input always yields the same
    // 64-bit output (deterministic PRNG), and distinct inputs yield distinct
    // outputs (no fixed-point within a small sample).
    let a = splitmix64(0);
    let b = splitmix64(1);
    let c = splitmix64(0xffff_ffff_ffff_ffff);
    a == splitmix64(0)
        && b == splitmix64(1)
        && c == splitmix64(0xffff_ffff_ffff_ffff)
        && a != b
        && b != c
        && a != c
}

#[cfg(test)]
fn fold_seed_word_xors_into_byte_indices() -> bool {
    // fold_seed_word XORs splitmix64(word) into seed[idx*4 % 32]. Repeatedly
    // folding the same word twice must cancel out (XOR is its own inverse).
    let mut seed = [0u8; 32];
    let snapshot_before = seed;
    fold_seed_word(&mut seed, 0x1234_5678_9abc_def0);
    let mutated = seed;
    // Folding again with the same word must restore the original bytes.
    fold_seed_word(&mut seed, 0x1234_5678_9abc_def0);
    let cancelled = seed == snapshot_before;
    // The mutated seed must be different from the all-zero baseline at least at
    // one byte (proves fold_seed_word actually wrote something).
    let mutated_differs_from_zero = mutated.iter().any(|byte| *byte != 0);
    // Folding word 0 affects byte indices {0, 4, 8, 12, 16, 20, 24, 28}.
    let affected_indices = [0, 4, 8, 12, 16, 20, 24, 28];
    let affected_bytes_differ = affected_indices
        .iter()
        .any(|&idx| mutated.get(idx).copied() != snapshot_before.get(idx).copied());
    cancelled && mutated_differs_from_zero && affected_bytes_differ
}

struct Full;

impl DeviceDriver for Full {
    fn read_at(&self, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        buf.fill(0);
        Ok(buf.len())
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::StorageFull)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}

struct CpuDmaLatency;

impl DeviceDriver for CpuDmaLatency {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Ok(buf.len())
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }
}

fn builder(
    fs: Arc<SimpleFs>,
    root_mount_device: u64,
    memory_devices: impl IntoIterator<Item = MemoryDevice>,
    block_nodes: Vec<BlockNode>,
) -> DirMaker {
    let mut root = DirSchema::new();
    let pts_instance = tty::PtsInstance::new(tty::DevPtsOptions::root());
    #[cfg(feature = "audio")]
    if let Some(snd) = audio::devices(fs.clone()) {
        root.add("snd", SimpleDir::new_maker(fs.clone(), Arc::new(snd)));
    }

    // Linux environments conventionally expose descriptor paths through
    // these links into procfs (proc_pid_fd(5)). Bash process substitution and
    // the generated NixOS stage-2 initializer rely on the dynamic /dev/fd/N
    // form before systemd can perform any additional /dev setup.
    root.add("fd", descriptor_symlink(fs.clone(), "/proc/self/fd"));
    root.add("stdin", descriptor_symlink(fs.clone(), "/proc/self/fd/0"));
    root.add("stdout", descriptor_symlink(fs.clone(), "/proc/self/fd/1"));
    root.add("stderr", descriptor_symlink(fs.clone(), "/proc/self/fd/2"));
    for (name, id, driver) in memory_devices {
        root.add(
            name,
            DeviceNode::new(fs.clone(), SpecialNodeKind::CharacterDevice, id, driver).into_ops(),
        );
    }
    // Root block device node. Its rdev must equal the root filesystem's st_dev
    // so that tools resolving the root device by scanning /dev (e.g. busybox
    // `rdev`, which stats "/" then looks for a block node with a matching
    // `st_rdev`) can find it. Disk roots use their Linux device number; a
    // memory root keeps the synthetic mount device assigned by the VFS.
    let root_name = ax_fs_ng::root::root_block_identity()
        .map_or(alloc::borrow::Cow::Borrowed("blk0"), |identity| {
            identity.name
        });
    if !block_nodes
        .iter()
        .any(|(name, ..)| name.as_str() == root_name.as_ref())
    {
        root.add(
            root_name.as_ref(),
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::BlockDevice,
                DeviceId(root_mount_device),
                Arc::new(RootBlk),
            )
            .into_ops(),
        );
    }
    for (name, id, driver) in block_nodes {
        root.add(
            name,
            DeviceNode::new(fs.clone(), SpecialNodeKind::BlockDevice, id, driver).into_ops(),
        );
    }
    if ax_display::has_display() {
        root.add(
            "fb0",
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                DeviceFamily::character(29, "fb").register().device_id(0),
                Arc::new(fb::FrameBuffer::new()),
            )
            .into_ops(),
        );
    }

    root.add(
        "tty",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            DeviceFamily::character(5, "/dev/tty")
                .register()
                .device_id(0),
            Arc::new(tty::CurrentTty),
        )
        .into_ops(),
    );
    for entry in tty::serial_tty_entries() {
        let number = entry.number();
        let minor = u32::try_from(64 + number).unwrap_or(u32::MAX);
        root.add(
            format!("ttyS{number}"),
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                DeviceFamily::character(4, "ttyS")
                    .register()
                    .device_id(minor),
                entry.tty(),
            )
            .into_ops(),
        );
    }
    root.add(
        "console",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            DeviceFamily::character(5, "/dev/console")
                .register()
                .device_id(1),
            tty::console_device(),
        )
        .into_ops(),
    );
    root.add_dynamic("ttyUSB0", {
        let fs = fs.clone();
        move || {
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                DeviceId::new(188, 0),
                tty::usb_serial_tty(0).expect("ttyUSB0 slot must exist"),
            )
            .into_ops()
        }
    });

    root.add(
        "ptmx",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            PTMX_FAMILY.register().device_id(2),
            Arc::new(tty::Ptmx::Devfs),
        )
        .into_ops(),
    );
    root.add(
        "pts",
        SimpleDir::new_maker(
            fs.clone(),
            Arc::new(tty::PtsDir::new(fs.clone(), pts_instance)),
        ),
    );
    #[cfg(feature = "dev-log")]
    root.add(
        "log",
        crate::pseudofs::NodeOpsMux::Special(
            Arc::new(crate::pseudofs::SimpleFsNode::new(
                fs.clone(),
                axfs_ng_vfs::NodeType::Socket,
                axfs_ng_vfs::NodePermission::default(),
            )),
            SpecialNodeKind::Socket,
        ),
    );

    #[cfg(feature = "memtrack")]
    root.add(
        "memtrack",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            DeviceId::new(114, 514),
            Arc::new(memtrack::MemTrack),
        )
        .into_ops(),
    );

    root.add(
        "cpu_dma_latency",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            DeviceId::new(10, 1024),
            Arc::new(CpuDmaLatency),
        )
        .into_ops(),
    );
    // /dev/kmsg — standard char major 1, minor 11 (LANANA memory-device major,
    // same group as null/zero/random above).
    root.add(
        "kmsg",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            MEMORY_FAMILY.register().device_id(11),
            Arc::new(kmsg::Kmsg),
        )
        .into_ops(),
    );
    root.add(
        "rtc0",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            rtc::register_device(),
            Arc::new(rtc::Rtc),
        )
        .into_ops(),
    );

    axivc::register_devices(&mut root, fs.clone());

    #[cfg(feature = "k230-kpu")]
    {
        if let Some(kpu_device) = kpu::KpuDevice::probe().map(Arc::new) {
            root.add(
                "kpu",
                DeviceNode::new(
                    fs.clone(),
                    SpecialNodeKind::CharacterDevice,
                    kpu::KPU_DEVICE_ID,
                    kpu_device.clone(),
                )
                .into_ops(),
            );
            root.add(
                "kpu0",
                DeviceNode::new(
                    fs.clone(),
                    SpecialNodeKind::CharacterDevice,
                    kpu::KPU_DEVICE_ID,
                    kpu_device,
                )
                .into_ops(),
            );
        }
    }

    // /dev/mpp_service — Rockchip MPP-compatible JPEG decoder node. Registered
    // unconditionally under `jpeg`; the node itself reports an error if the
    // hardware was not probed.
    #[cfg(feature = "jpeg")]
    {
        root.add(
            "mpp_service",
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                mpp_service::MPP_SERVICE_DEVICE_ID,
                Arc::new(mpp_service::MppService::new()),
            )
            .into_ops(),
        );
    }

    // /dev/dma_heap — the real contiguous, DMA-coherent allocator that the
    // accelerators and GPUs share buffers from. Every heap name maps to the
    // same allocator. GPU PRIME import also accepts these direct-domain pages.
    if ax_gpu::has_gpu() || cfg!(any(feature = "jpeg", feature = "rknpu", feature = "rga")) {
        let mut dma_heap_dir = DirSchema::new();
        for name in dmaheap::HEAP_NAMES {
            dma_heap_dir.add(
                *name,
                DeviceNode::new(
                    fs.clone(),
                    SpecialNodeKind::CharacterDevice,
                    dmaheap::DMA_HEAP_DEVICE_ID,
                    Arc::new(dmaheap::DmaHeap),
                )
                .into_ops(),
            );
        }
        root.add(
            "dma_heap",
            SimpleDir::new_maker(fs.clone(), Arc::new(dma_heap_dir)),
        );
    }

    // This is mounted to a tmpfs in `new_procfs`
    root.add(
        "shm",
        SimpleDir::new_maker(fs.clone(), Arc::new(DirSchema::new())),
    );
    // Mount point for mqueuefs; `mount_all` mounts it at `/dev/mqueue`.
    root.add(
        "mqueue",
        SimpleDir::new_maker(fs.clone(), Arc::new(DirSchema::new())),
    );
    root.add(
        "net",
        SimpleDir::new_maker(fs.clone(), Arc::new(net::net_dir(fs.clone()))),
    );
    if let Some(usb) = super::usbfs::devtmpfs_directory(fs.clone()) {
        let mut bus_dir = DirSchema::new();
        bus_dir.add("usb", usb);
        root.add("bus", SimpleDir::new_maker(fs.clone(), Arc::new(bus_dir)));
    }

    let mut dri_dir = DirSchema::new();
    if let Some(drm) = ax_drm::device() {
        let dri_card0 = Arc::new(card0::Card0::new(drm.clone()));
        if let Some(index) = drm.primary_minor_index() {
            // The RKNPU companion retains its pre-existing /dev/dri/card1
            // identity (226:1); never shadow it if a future core allocation
            // happens to choose that same minor.
            #[cfg(feature = "rknpu")]
            let conflicts_with_rknpu = index == card1::CARD1_SYSTEM_DEVICE_ID.minor();
            #[cfg(not(feature = "rknpu"))]
            let conflicts_with_rknpu = false;
            if conflicts_with_rknpu {
                warn!("shared DRM primary minor {index} conflicts with RKNPU card1; node omitted");
            } else {
                dri_dir.add(
                    format!("card{index}"),
                    DeviceNode::new(
                        fs.clone(),
                        SpecialNodeKind::CharacterDevice,
                        DeviceFamily::character(226, "drm")
                            .register()
                            .device_id(index),
                        dri_card0.clone(),
                    )
                    .into_ops(),
                );
            }
        }
        if let Some(index) = drm.render_minor_index() {
            #[cfg(feature = "rknpu")]
            let conflicts_with_rknpu = index == card1::CARD1_SYSTEM_DEVICE_ID.minor();
            #[cfg(not(feature = "rknpu"))]
            let conflicts_with_rknpu = false;
            if conflicts_with_rknpu {
                warn!("shared DRM render minor {index} conflicts with RKNPU card1; node omitted");
            } else {
                dri_dir.add(
                    format!("renderD{index}"),
                    DeviceNode::new(
                        fs.clone(),
                        SpecialNodeKind::CharacterDevice,
                        DeviceFamily::character(226, "drm")
                            .register()
                            .device_id(index),
                        dri_card0,
                    )
                    .into_ops(),
                );
            }
        }
    }

    #[cfg(feature = "rga")]
    root.add(
        "rga",
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            DeviceId::new(252, 16), // CONFIRM ON BOARD: real /dev/rga major/minor
            Arc::new(rga::RgaDevice::new()),
        )
        .into_ops(),
    );

    #[cfg(feature = "rknpu")]
    {
        // RockChip-specific NPU companion card (DRM card1). The contiguous
        // `/dev/dma_heap` it allocates from is registered above under the shared
        // accelerator gate.
        dri_dir.add(
            "card1",
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                card1::CARD1_SYSTEM_DEVICE_ID,
                Arc::new(card1::Card1::new()),
            )
            .into_ops(),
        );
    }
    root.add("dri", SimpleDir::new_maker(fs.clone(), Arc::new(dri_dir)));

    // Input devices
    root.add(
        "input",
        SimpleDir::new_maker(fs.clone(), Arc::new(event::input_devices(fs.clone()))),
    );

    #[cfg(feature = "sg2002")]
    {
        if let Some(tpu) = tpu::TpuDevice::probe() {
            root.add(
                "cvi-tpu0",
                DeviceNode::new(
                    fs.clone(),
                    SpecialNodeKind::CharacterDevice,
                    DeviceId::new(240, 0),
                    Arc::new(tpu),
                )
                .into_ops(),
            );
        }
        let ion_device = Arc::new(ion::IonDevice::new());
        ION_DEVICE.call_once(|| ion_device.clone());
        root.add(
            "ion",
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                DeviceId::new(10, 56),
                ion_device,
            )
            .into_ops(),
        );
        root.add(
            "pinmux",
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                DeviceId::new(1, 1),
                Arc::new(pinmux::PinmuxDev),
            )
            .into_ops(),
        );
        #[cfg(feature = "sg2002-cvi-usb-camera")]
        {
            let jpu = Arc::new(cvi_jpu::CviJpu::new());
            root.add(
                "cvi-usb-camera0",
                DeviceNode::new(
                    fs.clone(),
                    SpecialNodeKind::CharacterDevice,
                    DeviceId::new(10, 202),
                    Arc::new(cvi_usb_camera::CviCamera::new(jpu.clone())),
                )
                .into_ops(),
            );
            root.add(
                "cvi_vc_dec0",
                DeviceNode::new(
                    fs.clone(),
                    SpecialNodeKind::CharacterDevice,
                    DeviceId::new(10, 203),
                    Arc::new(cvi_vdec::CviVdec::new(jpu)),
                )
                .into_ops(),
            );
        }
    }
    #[cfg(feature = "uvc")]
    {
        SimpleDir::new_maker(fs.clone(), Arc::new(video_dir::UvcDevRoot::new(root, fs)))
    }

    #[cfg(not(feature = "uvc"))]
    {
        SimpleDir::new_maker(fs, Arc::new(root))
    }
}

fn descriptor_symlink(fs: Arc<SimpleFs>, target: &'static str) -> Arc<SimpleSymlink> {
    SimpleSymlink::new(fs, move || Ok(target))
}

#[cfg(all(test, axtest))]
mod tests {
    #[axtest::axtest]
    fn random_write_mixes_entropy() {
        assert!(super::random_write_mixes_entropy_for_test());
    }
}

#[cfg(all(test, not(axtest)))]
mod host_tests {
    #[test]
    fn splitmix64_is_deterministic() {
        assert!(super::splitmix64_determinism_rules_hold());
    }

    #[test]
    fn fold_seed_word_uses_the_expected_byte_indices() {
        assert!(super::fold_seed_word_xors_into_byte_indices());
    }
}
