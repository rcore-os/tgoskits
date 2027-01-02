//! Special devices

#[cfg(feature = "audio")]
mod audio;
mod block;
#[cfg(feature = "graphics")]
pub(crate) mod card0;
#[cfg(feature = "rknpu")]
pub(crate) mod card1;
#[cfg(feature = "ivshmem")]
mod ivshmem;
#[cfg(feature = "ivshmem")]
mod ivshmem_session;
// The coherent dma-heap is shared by GPUs and other DMA devices.
#[cfg(feature = "graphics")]
mod dmaheap;
#[cfg(feature = "graphics")]
mod drm;
#[cfg(feature = "graphics")]
pub(crate) mod drm_file;
#[cfg(feature = "graphics")]
mod drm_poll;
#[cfg(feature = "input")]
pub mod event;
#[cfg(feature = "graphics")]
mod fb;
#[cfg(feature = "sg2002")]
pub mod ion;
#[cfg(any(feature = "audio", feature = "input", feature = "k230-kpu", test))]
mod irq_service;
mod kmsg;
#[cfg(feature = "k230-kpu")]
mod kpu;
#[cfg(all(target_arch = "x86_64", feature = "kvm"))]
mod kvm;
#[cfg(feature = "dev-log")]
mod log;
pub(crate) mod r#loop;
#[cfg(feature = "memtrack")]
mod memtrack;
#[cfg(feature = "jpeg")]
mod mpp_service;
mod namespace;
#[cfg(feature = "net")]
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

#[cfg(feature = "sg2002")]
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{
    DeviceId, Filesystem, MetadataUpdate, NodeFlags, NodeOps, NodePermission, SpecialNodeKind,
    VfsError, VfsResult,
};

use crate::device::BlockDeviceDriver;

#[cfg(feature = "sg2002")]
pub static ION_DEVICE: OnceLock<Arc<ion::IonDevice>> = OnceLock::new();
#[cfg(feature = "dev-log")]
pub use log::bind_dev_log;

use crate::{
    device::{DeviceDriver, DeviceFamily, DeviceNode},
    pseudofs::{DirMaker, DirSchema, SimpleDir, SimpleFs, SimpleSymlink},
};

#[cfg(any(feature = "sg2002", feature = "k230-kpu"))]
pub(super) struct IrqRegistration {
    handle: ax_irq::IrqHandle,
}

#[cfg(any(feature = "sg2002", feature = "k230-kpu"))]
impl IrqRegistration {
    pub(super) const fn new(handle: ax_irq::IrqHandle) -> Self {
        Self { handle }
    }

    pub(super) fn enable(&self) -> Result<(), ax_irq::IrqError> {
        ax_irq::enable_irq(self.handle)
    }
}

#[cfg(any(feature = "sg2002", feature = "k230-kpu"))]
impl Drop for IrqRegistration {
    fn drop(&mut self) {
        let _ = ax_irq::disable_irq(self.handle);
        let _ = ax_irq::free_irq(self.handle);
    }
}

#[cfg(any(feature = "sg2002", feature = "k230-kpu"))]
pub(super) fn request_shared_disabled(
    irq: ax_irq::IrqId,
    handler: impl FnMut(ax_irq::IrqContext) -> ax_irq::IrqReturn + Send + 'static,
) -> Result<IrqRegistration, ax_irq::IrqError> {
    let request = ax_irq::IrqRequest::new(handler)
        .share_mode(ax_irq::ShareMode::Shared)
        .auto_enable(ax_irq::AutoEnable::No);
    ax_irq::request_irq(irq, request).map(IrqRegistration::new)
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
        ("random", memory.device_id(8), Arc::new(Random)),
        ("urandom", memory.device_id(9), Arc::new(Urandom)),
    ];
    for (_, id, driver) in &memory_devices {
        crate::device::register_char(*id, driver.clone())?;
    }
    let (block_nodes, loop_control) = registered_block_nodes()?;
    namespace::create(move |fs| {
        builder(
            fs,
            root_mount_device,
            memory_devices,
            block_nodes,
            loop_control,
        )
    })
}

#[cfg(feature = "usb")]
pub(crate) fn sync_device_nodes() {
    namespace::sync();
}

fn seed_devfs(builder: impl FnOnce(Arc<SimpleFs>) -> DirMaker) -> Filesystem {
    SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "device-seed".into(),
        0x01021994,
        builder,
    )
}

fn registered_block_nodes() -> VfsResult<(Vec<BlockNode>, Arc<r#loop::LoopControl>)> {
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
    let loop_control = r#loop::LoopControl::new(DeviceFamily::block(7, "loop").register());
    for (index, id, driver) in loop_control.devices() {
        nodes.push((format!("loop{index}"), id, driver));
    }
    crate::device::register_char(DeviceId::new(10, 237), loop_control.clone())?;
    for (_, id, driver) in &nodes {
        crate::device::register_block(*id, driver.clone())?;
    }
    Ok((nodes, loop_control))
}

#[cfg(feature = "graphics")]
pub(crate) fn init_drm() {
    if let Err(error) = crate::compat::drm::init_device() {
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
        )?
        .with_device(self.0.device)
    }
}

impl DeviceDriver for PhysicalBlock {
    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        block::ioctl(self, current, cmd, arg)
    }

    fn len(&self) -> VfsResult<u64> {
        self.0
            .region
            .num_blocks()
            .checked_mul(self.0.handle.device_info().logical_block_size as u64)
            .ok_or(VfsError::ValueOverflow)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.0.read_at(offset, buf)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::Io)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::BLOCKING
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

/// `/dev/random`: `random_read_iter()`. O_NONBLOCK readers take EAGAIN from
/// `read_at` until the CRNG is ready; the others have been through
/// `wait_readable` first.
struct Random;

impl DeviceDriver for Random {
    fn read_at(&self, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        if !crate::random::rng_is_initialized() {
            return Err(VfsError::WouldBlock);
        }
        crate::random::get_random_bytes(buf);
        Ok(buf.len())
    }

    fn wait_readable(&self, task: &crate::task::UserTaskRef) -> crate::StarryResult {
        crate::random::wait_for_random_bytes(task)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        crate::random::write_pool(buf);
        Ok(buf.len())
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        Ok(crate::random::random_ioctl(current, cmd, arg)?)
    }

    fn as_readiness(&self) -> Option<&dyn axpoll::Readiness> {
        Some(&crate::random::RandomReady)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}

/// `/dev/urandom`: reads never wait. Linux `urandom_fops` has no poll hook,
/// so it keeps the default always-ready mask.
struct Urandom;

impl DeviceDriver for Urandom {
    fn read_at(&self, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        crate::random::urandom_read(buf);
        Ok(buf.len())
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        crate::random::write_pool(buf);
        Ok(buf.len())
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        Ok(crate::random::random_ioctl(current, cmd, arg)?)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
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
    loop_control: Arc<r#loop::LoopControl>,
) -> DirMaker {
    let mut root = DirSchema::new();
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
        let node = DeviceNode::new(fs.clone(), SpecialNodeKind::BlockDevice, id, driver);
        node.update_metadata(MetadataUpdate {
            mode: Some(NodePermission::from_bits_truncate(0o600)),
            ..Default::default()
        })
        .expect("block node metadata");
        root.add(name, node.into_ops());
    }
    #[cfg(feature = "graphics")]
    if let Some(framebuffer) = fb::FrameBuffer::open() {
        root.add(
            "fb0",
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                DeviceFamily::character(29, "fb").register().device_id(0),
                Arc::new(framebuffer),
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
    #[cfg(feature = "local-terminal")]
    for (number, driver) in tty::local::devices() {
        root.add(
            format!("tty{number}"),
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                DeviceFamily::character(4, "tty")
                    .register()
                    .device_id(number),
                driver,
            )
            .into_ops(),
        );
    }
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
    #[cfg(feature = "usb")]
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
    #[cfg(all(target_arch = "x86_64", feature = "kvm"))]
    if let Some(device) = kvm::Kvm::probe() {
        root.add(
            "kvm",
            DeviceNode::new(
                fs.clone(),
                SpecialNodeKind::CharacterDevice,
                DeviceId::new(kvm_uapi::KVM_DEV_MAJOR, kvm_uapi::KVM_DEV_MINOR),
                Arc::new(device),
            )
            .into_ops(),
        );
    }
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

    #[cfg(feature = "ivshmem")]
    ivshmem::register_devices(&mut root, fs.clone());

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
                Arc::new(mpp_service::MppService::default()),
            )
            .into_ops(),
        );
    }

    #[cfg(feature = "graphics")]
    if ax_graphics::has_gpu() || cfg!(any(feature = "jpeg", feature = "rknpu", feature = "rga")) {
        let mut dma_heap_dir = DirSchema::new();
        for (name, heap) in dmaheap::HEAPS {
            dma_heap_dir.add(
                *name,
                DeviceNode::new(
                    fs.clone(),
                    SpecialNodeKind::CharacterDevice,
                    dmaheap::DMA_HEAP_DEVICE_ID,
                    Arc::new(*heap),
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
    #[cfg(feature = "net")]
    root.add(
        "net",
        SimpleDir::new_maker(fs.clone(), Arc::new(net::net_dir(fs.clone()))),
    );

    #[cfg(feature = "graphics")]
    let mut dri_dir = DirSchema::new();
    #[cfg(feature = "graphics")]
    if let Some(drm) = crate::compat::drm::device() {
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
    #[cfg(feature = "graphics")]
    root.add("dri", SimpleDir::new_maker(fs.clone(), Arc::new(dri_dir)));

    let control = DeviceNode::new(
        fs.clone(),
        SpecialNodeKind::CharacterDevice,
        DeviceId::new(10, 237),
        loop_control,
    );
    control
        .update_metadata(MetadataUpdate {
            mode: Some(NodePermission::from_bits_truncate(0o600)),
            ..Default::default()
        })
        .expect("loop control metadata");
    root.add("loop-control", control.into_ops());

    #[cfg(feature = "input")]
    root.add(
        "input",
        SimpleDir::new_maker(fs.clone(), Arc::new(event::input_devices(fs.clone()))),
    );

    #[cfg(feature = "sg2002")]
    {
        if let Some(tpu) = tpu::TpuDevice::probe() {
            let ion_device = Arc::new(ion::IonDevice::new(tpu.dma().clone()));
            ION_DEVICE.call_once(|| ion_device.clone());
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
        } else {
            warn!("[ION] skipping /dev/ion because SG2002 TPU DMA capability is unavailable");
        }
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
    SimpleDir::new_maker(fs, Arc::new(root))
}

fn descriptor_symlink(fs: Arc<SimpleFs>, target: &'static str) -> Arc<SimpleSymlink> {
    SimpleSymlink::new(fs, move || Ok(target))
}
