//! sysfs — a minimal `/sys` tree shaped for `libudev` enumeration.
//!
//! `libudev_enumerate_scan_devices` walks `/sys/class/<subsystem>/<name>`,
//! then calls `realpath()` on each entry and uses `dirname()` on the
//! result to find the parent device.  That requires each `/sys/class/`
//! entry to be a symlink into `/sys/devices/...` — if the entry is a
//! real directory, `realpath()` stays inside `/sys/class/` and
//! `dirname()` yields the subsystem container, which has no `uevent`
//! and therefore produces an unusable device record.
//!
//! Layout:
//!   - Real device dirs live under `/sys/devices/virtual/<subsystem>/...`.
//!   - `/sys/class/<subsystem>/<name>` are symlinks to the real dirs.
//!   - `/sys/dev/char/<maj>:<min>` symlinks let libudev resolve a fd's
//!     `fstat().st_rdev` to a syspath.  libinput's
//!     `evdev_device_have_same_syspath` requires this.
//!   - `/sys/devices/platform/...` hosts a parent-bus stub so the
//!     `device` symlink from a virtual device has somewhere to resolve to.
//!     Mesa's DRI loader reads PCI vendor/device files from here.
//!
//! Out of scope (deliberately):
//!   - Writeable sysfs knobs (`/sys/kernel/*`, `/sys/module/*`).
//!   - ALSA `sound/` subsystem (separate submission).

use alloc::{
    borrow::{Cow, ToOwned},
    boxed::Box,
    format,
    string::String,
    sync::Arc,
    vec::Vec,
};

#[cfg(feature = "graphics")]
use ax_graphics::render::{BusIdentity, GpuIdentity, PciIdentity};
use axfs_ng_vfs::{Filesystem, MetadataUpdate, NodeOps, OpenAccess, VfsError, VfsResult};

use crate::{
    namespace::{NetNamespace, NetNamespaceView, ROOT_NET_NS},
    sync::RawSpinLock,
};

mod block;
#[cfg(feature = "input")]
mod input;
mod network;
mod uevent;

use super::static_dir::{StaticDir, StaticEntry, make_entry, mode};
#[cfg(any(feature = "graphics", feature = "input", starry_kexec))]
use crate::pseudofs::SimpleSymlink;
use crate::pseudofs::{
    DirMaker, DirSchema, DirectRwFsFileOps, NodeOpsMux, SimpleDir, SimpleDirOps, SimpleFile,
    SimpleFileOps, SimpleFs, SpecialFsFile,
};

macro_rules! sysfs_entry {
    ($name:expr, | $context:ident | $ops:expr) => {
        StaticEntry {
            name: $name,
            make: |$context, reference| {
                let ops: VfsResult<NodeOpsMux> = $ops;
                Ok(make_entry(ops?, reference))
            },
        }
    };
}

fn sysfs_file(fs: Arc<SimpleFs>, ops: impl SimpleFileOps) -> Arc<SimpleFile> {
    let file = SimpleFile::new_regular(fs, ops);
    file.update_metadata(MetadataUpdate {
        mode: Some(mode(0o444)),
        ..Default::default()
    })
    .expect("SimpleFile mode update is infallible");
    file
}

#[cfg(any(feature = "graphics", feature = "input", starry_kexec))]
fn sysfs_link(fs: Arc<SimpleFs>, target: impl SimpleFileOps) -> Arc<SimpleSymlink> {
    let link = SimpleSymlink::new(fs, target);
    link.update_metadata(MetadataUpdate {
        mode: Some(mode(0o777)),
        ..Default::default()
    })
    .expect("SimpleSymlink mode update is infallible");
    link
}

fn sysfs_directory<C: Send + Sync + 'static>(
    fs: &Arc<SimpleFs>,
    context: C,
    entries: &'static [StaticEntry<C>],
) -> DirMaker {
    StaticDir::new_maker(fs, context, entries).expect("valid, distinct sysfs names")
}

/// The DRM major number. Matches Linux's DRM_MAJOR (226).
#[cfg(feature = "graphics")]
const DRM_MAJOR: u32 = 226;
/// Framebuffer major. Matches Linux's FB_MAJOR (29).
#[cfg(feature = "graphics")]
const FB_MAJOR: u32 = 29;
#[cfg(feature = "graphics")]
fn gpu_identity() -> Option<GpuIdentity> {
    let id = ax_graphics::default_render_id()?;
    ax_graphics::registered_gpu_devices()
        .into_iter()
        .find(|(device, _)| *device == id)
        .map(|(_, identity)| identity)
}

#[cfg(feature = "graphics")]
fn card_present() -> bool {
    crate::compat::drm::device().is_some_and(|d| d.primary_minor_index().is_some())
}

#[cfg(feature = "graphics")]
fn gpu_present() -> bool {
    crate::compat::drm::device().is_some_and(|d| d.render_minor_index().is_some())
}

#[cfg(feature = "graphics")]
fn framebuffer_present() -> bool {
    ax_graphics::boot_framebuffer_info().is_ok()
}

/// Build the sysfs filesystem.
pub fn new_sysfs() -> Filesystem {
    new_sysfs_in(ROOT_NET_NS.clone(), false)
}

pub(super) fn new_sysfs_in(
    namespace: Arc<RawSpinLock<NetNamespace>>,
    readonly: bool,
) -> Filesystem {
    let cache = namespace.lock_irqsave().sysfs_cache();
    let mut cache = cache.lock();
    if let Some(filesystem) = cache
        .as_ref()
        .and_then(axfs_ng_vfs::WeakFilesystem::upgrade)
    {
        return filesystem;
    }
    let view = NetNamespaceView::new(namespace);
    // 0x62656572 = sysfs magic.
    let filesystem = SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "sysfs".into(),
        0x62656572,
        move |fs| builder(fs, view),
    );
    let filesystem = super::mount_types::sysfs_instance(filesystem);
    filesystem
        .set_readonly(readonly)
        .expect("unpublished sysfs instance");
    *cache = Some(filesystem.downgrade());
    filesystem
}

fn builder(fs: Arc<SimpleFs>, view: NetNamespaceView) -> DirMaker {
    let mut root = DirSchema::new();
    let block = block::BlockTree::new(&fs);
    let network = network::NetworkTree::new(&fs, view);
    root.add("block", block.whole_disks);
    root.add(
        "class",
        sysfs_directory(
            &fs,
            SysfsDirs {
                fs: fs.clone(),
                block: block.class,
                network: network.class,
            },
            CLASS_ENTRIES,
        ),
    );
    root.add("bus", bus_directory(fs.clone()));
    root.add(
        "devices",
        sysfs_directory(
            &fs,
            SysfsDirs {
                fs: fs.clone(),
                block: block.devices,
                network: network.devices,
            },
            DEVICES_ENTRIES,
        ),
    );
    // /sys/dev/{char,block}/<major>:<minor> — symlinks to the real
    // device dirs under /sys/devices/.  libudev's
    // udev_device_new_from_devnum() uses these to map a (char, major,
    // minor) tuple back to a sysfs path.  libinput calls that function
    // when verifying an fd and its udev device refer to the same node.
    root.add("dev", dev_directory(fs.clone(), block.devnum));
    // /sys/firmware — mirrors Linux drivers/base/firmware.c (`firmware_kobj`).
    // Always present; `/sys/firmware/fdt` is added only when the platform
    // supplies a validated boot FDT blob.
    root.add("firmware", firmware_directory(fs.clone()));
    root.add("kernel", {
        let mut kernel = DirSchema::new();
        kernel.add(
            "debug",
            SimpleDir::new_maker(fs.clone(), Arc::new(DirSchema::new())),
        );
        #[cfg(starry_kexec)]
        {
            let mut kexec_dir = DirSchema::new();
            kexec_dir.add("loaded", sysfs_kexec_loaded_file(fs.clone()));
            kernel.add(
                "kexec",
                SimpleDir::new_maker(fs.clone(), Arc::new(kexec_dir)),
            );
            kernel.add(
                "kexec_loaded",
                sysfs_link(fs.clone(), || Ok("kexec/loaded")),
            );
        }
        SimpleDir::new_maker(fs.clone(), Arc::new(kernel))
    });
    // `/sys/fs/cgroup` is the mount point systemd lays its cgroup hierarchy on
    // (it mounts tmpfs then cgroup2 here). On Linux the kernel provides this
    // empty directory inside sysfs; once sysfs is mounted over /sys it shadows
    // the rootfs's own /sys/fs/cgroup, so the mount point must exist here or
    // `mount("/sys/fs/cgroup")` fails with ENOENT.
    root.add("fs", {
        let mut fs_dir = DirSchema::new();
        fs_dir.add(
            "cgroup",
            SimpleDir::new_maker(fs.clone(), Arc::new(DirSchema::new())),
        );
        SimpleDir::new_maker(fs.clone(), Arc::new(fs_dir))
    });
    SimpleDir::new_maker(fs.clone(), Arc::new(root))
}

fn firmware_directory(fs: Arc<SimpleFs>) -> DirMaker {
    firmware_directory_with(fs, ax_plat::boot::fdt_bytes())
}

fn firmware_directory_with(fs: Arc<SimpleFs>, fdt: Option<&'static [u8]>) -> DirMaker {
    let mut firmware = DirSchema::new();
    if let Some(bytes) = fdt {
        firmware.add("fdt", sysfs_fdt_file(fs.clone(), bytes));
    }
    SimpleDir::new_maker(fs, Arc::new(firmware))
}

struct SysfsFdtFile {
    bytes: &'static [u8],
}

impl DirectRwFsFileOps for SysfsFdtFile {
    fn open(&self, access: OpenAccess) -> VfsResult<Option<Self>> {
        // Match Linux kernfs_fop_open(): opening a read-only sysfs binary
        // attribute for writing fails with EACCES even for CAP_DAC_OVERRIDE.
        if access.contains(OpenAccess::WRITE) {
            return Err(VfsError::PermissionDenied);
        }
        Ok(None)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        if offset >= self.bytes.len() as u64 {
            return Ok(0);
        }
        let remaining = &self.bytes[offset as usize..];
        let read = remaining.len().min(buf.len());
        buf[..read].copy_from_slice(&remaining[..read]);
        Ok(read)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::PermissionDenied)
    }
}

fn sysfs_fdt_file(fs: Arc<SimpleFs>, bytes: &'static [u8]) -> Arc<SpecialFsFile<SysfsFdtFile>> {
    // Match Linux drivers/of/fdt.c BIN_ATTR_SIMPLE_ADMIN_RO(fdt):
    // mode 0400, root:root, fixed st_size equal to the DTB totalsize.
    let file = SpecialFsFile::new_regular_with_perm(fs, SysfsFdtFile { bytes }, mode(0o400));
    file.set_fixed_size(bytes.len() as u64);
    file
}

#[cfg(starry_kexec)]
struct SysfsKexecLoadedFile;

#[cfg(starry_kexec)]
impl DirectRwFsFileOps for SysfsKexecLoadedFile {
    fn open(&self, access: OpenAccess) -> VfsResult<Option<Self>> {
        // Match Linux kernfs_fop_open(): opening a read-only sysfs attribute
        // for writing fails with EACCES even for CAP_DAC_OVERRIDE.
        if access.contains(OpenAccess::WRITE) {
            return Err(VfsError::PermissionDenied);
        }
        Ok(None)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let content: &[u8] = if crate::kexec::is_loaded() {
            b"1\n"
        } else {
            b"0\n"
        };
        if offset >= content.len() as u64 {
            return Ok(0);
        }
        let remaining = &content[offset as usize..];
        let read = remaining.len().min(buf.len());
        buf[..read].copy_from_slice(&remaining[..read]);
        Ok(read)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::PermissionDenied)
    }
}

#[cfg(starry_kexec)]
fn sysfs_kexec_loaded_file(fs: Arc<SimpleFs>) -> Arc<SpecialFsFile<SysfsKexecLoadedFile>> {
    // Match Linux kernel/kexec_core.c __ATTR_RO(loaded): mode 0444, root:root.
    SpecialFsFile::new_regular_with_perm(fs, SysfsKexecLoadedFile, mode(0o444))
}

fn dev_directory(fs: Arc<SimpleFs>, block: DirMaker) -> DirMaker {
    let mut entries = DirSchema::new();
    #[cfg(any(feature = "graphics", feature = "input"))]
    entries.add(
        "char",
        SimpleDir::new_maker(fs.clone(), Arc::new(DevCharDir { fs: fs.clone() })),
    );
    entries.add("block", block);
    SimpleDir::new_maker(fs, Arc::new(entries))
}

/// `/sys/dev/char/<major>:<minor>` — symlinks to the real device dirs.
#[cfg(any(feature = "graphics", feature = "input"))]
struct DevCharDir {
    fs: Arc<SimpleFs>,
}

#[cfg(any(feature = "graphics", feature = "input"))]
impl SimpleDirOps for DevCharDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let mut v: Vec<Cow<'a, str>> = Vec::new();
        #[cfg(feature = "graphics")]
        if card_present() {
            v.push(Cow::Owned(format!("{DRM_MAJOR}:0")));
        }
        #[cfg(feature = "graphics")]
        if gpu_present() {
            v.push(Cow::Owned(format!("{DRM_MAJOR}:128")));
        }
        #[cfg(feature = "graphics")]
        if framebuffer_present() {
            v.push(Cow::Owned(format!("{FB_MAJOR}:0")));
        }
        #[cfg(feature = "input")]
        for info in input::registered_inputs() {
            v.push(Cow::Owned(format!(
                "{}:{}",
                info.dev_id.major(),
                info.dev_id.minor()
            )));
        }
        Box::new(v.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let (maj, min) = name
            .split_once(':')
            .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
            .ok_or(VfsError::NotFound)?;
        let target = match (maj, min) {
            #[cfg(feature = "graphics")]
            (DRM_MAJOR, 0) if card_present() => "../../devices/virtual/drm/card0".to_owned(),
            #[cfg(feature = "graphics")]
            (DRM_MAJOR, 128) if gpu_present() => "../../devices/virtual/drm/renderD128".to_owned(),
            #[cfg(feature = "graphics")]
            (FB_MAJOR, 0) if framebuffer_present() => {
                "../../devices/virtual/graphics/fb0".to_owned()
            }
            #[cfg(feature = "input")]
            _ => input::event_path(maj, min)?,
            #[cfg(not(feature = "input"))]
            _ => return Err(VfsError::NotFound),
        };
        Ok(sysfs_link(self.fs.clone(), move || Ok(target.clone())).into())
    }
}

// ========================================================================
// /sys/class
// ========================================================================

#[derive(Clone)]
struct SysfsDirs {
    fs: Arc<SimpleFs>,
    block: DirMaker,
    network: DirMaker,
}

const CLASS_ENTRIES: &[StaticEntry<SysfsDirs>] = &[
    sysfs_entry!("block", |ctx| Ok(ctx.block.clone().into())),
    sysfs_entry!("net", |ctx| Ok(ctx.network.clone().into())),
    #[cfg(feature = "graphics")]
    sysfs_entry!("drm", |ctx| Ok(sysfs_directory(
        &ctx.fs,
        ctx.fs.clone(),
        DRM_CLASS
    )
    .into())),
    #[cfg(feature = "graphics")]
    sysfs_entry!("graphics", |ctx| Ok(sysfs_directory(
        &ctx.fs,
        ctx.fs.clone(),
        GRAPHICS_CLASS
    )
    .into())),
    #[cfg(feature = "input")]
    sysfs_entry!("input", |ctx| Ok(input::class(&ctx.fs).into())),
    sysfs_entry!("pwm", |ctx| Ok(
        crate::pseudofs::dev::pwm::pwm_class_dir_maker(ctx.fs.clone()).into()
    )),
];

#[cfg(feature = "graphics")]
const DRM_CLASS: &[StaticEntry<Arc<SimpleFs>>] = &[
    sysfs_entry!("card0", |fs| class_link(fs, card_present(), "drm/card0")),
    sysfs_entry!("renderD128", |fs| class_link(
        fs,
        gpu_present(),
        "drm/renderD128"
    )),
];

#[cfg(feature = "graphics")]
const GRAPHICS_CLASS: &[StaticEntry<Arc<SimpleFs>>] = &[sysfs_entry!("fb0", |fs| class_link(
    fs,
    framebuffer_present(),
    "graphics/fb0"
))];

#[cfg(feature = "graphics")]
fn class_link(fs: &Arc<SimpleFs>, available: bool, device: &'static str) -> VfsResult<NodeOpsMux> {
    if !available {
        return Err(VfsError::NotFound);
    }
    Ok(sysfs_link(fs.clone(), move || {
        Ok(format!("../../devices/virtual/{device}"))
    })
    .into())
}

// ========================================================================
// /sys/bus
// ========================================================================

fn bus_directory(fs: Arc<SimpleFs>) -> DirMaker {
    let mut bus = DirSchema::new();
    bus.add(
        "platform",
        SimpleDir::new_maker(fs.clone(), Arc::new(DirSchema::new())),
    );
    bus.add("event_source", event_source_directory(fs.clone()));
    #[cfg(feature = "usb")]
    if let Some(usb) = super::usbfs::sysfs_directory(fs.clone()) {
        bus.add("usb", usb);
    }
    SimpleDir::new_maker(fs, Arc::new(bus))
}

// /sys/bus/event_source/devices/<source>/type — aya reads this to learn the
// dynamic perf_event_type for each event source (kprobe / uprobe / tracepoint).
// Values match `kbpf_basic::perf::PerfTypeId` so the user-supplied number
// dispatches cleanly in `perf_event_open`.
const PERF_EVENT_SOURCES: &[(&str, u32)] = &[
    ("software", 1),   // PERF_TYPE_SOFTWARE
    ("kprobe", 6),     // PerfTypeId::PERF_TYPE_KPROBE
    ("uprobe", 7),     // PerfTypeId::PERF_TYPE_UPROBE
    ("tracepoint", 2), // PERF_TYPE_TRACEPOINT
];

/// The hardware PMU device name advertised under
/// `/sys/bus/event_source/devices/`. The real `perf` tool reads
/// `<this>/type` to learn the dynamic perf type and resolves named events such
/// as `armv8_pmuv3_0/cpu_cycles/` against `<this>/events/` + `<this>/format/`.
/// Only meaningful on aarch64 (ARM PMUv3).
#[cfg(target_arch = "aarch64")]
const ARMV8_PMUV3_DEVICE: &str = "armv8_pmuv3_0";
#[cfg(target_arch = "aarch64")]
const ARMV8_CORTEX_A55_DEVICE: &str = "armv8_cortex_a55";
#[cfg(target_arch = "aarch64")]
const ARMV8_CORTEX_A76_DEVICE: &str = "armv8_cortex_a76";

/// Named ARM PMUv3 event aliases exposed under
/// `/sys/bus/event_source/devices/armv8_pmuv3_0/events/<name>`, each serving
/// `"event=0xNN\n"`. `perf` substitutes the parsed value into the `config` bits
/// declared by `format/event` (`config:0-15`). These are the standard ARMv8
/// PMUv3 event numbers (ARM ARM, `PMU events`). `cpu_cycles` (ARM event `0x11`)
/// is the primary/default event.
#[cfg(target_arch = "aarch64")]
const ARMV8_PMUV3_EVENTS: &[(&str, u16)] = &[
    ("cpu_cycles", 0x11),
    ("instructions", 0x08),
    ("cache_references", 0x04),
    ("cache_misses", 0x03),
    ("l1d_cache", 0x04),
    ("l1d_cache_refill", 0x03),
    ("l1i_cache_refill", 0x01),
    ("branch_instructions", 0x21),
    ("branch_misses", 0x10),
    ("bus_cycles", 0x1d),
    ("br_retired", 0x21),
    ("br_mis_pred", 0x10),
    ("inst_retired", 0x08),
];

fn event_source_directory(fs: Arc<SimpleFs>) -> DirMaker {
    let mut entries = DirSchema::new();
    entries.add(
        "devices",
        SimpleDir::new_maker(
            fs.clone(),
            Arc::new(EventSourceDevicesDir { fs: fs.clone() }),
        ),
    );
    SimpleDir::new_maker(fs, Arc::new(entries))
}

struct EventSourceDevicesDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for EventSourceDevicesDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let devices: Vec<Cow<'a, str>> = PERF_EVENT_SOURCES
            .iter()
            .map(|(name, _)| Cow::Borrowed(*name))
            .collect();
        #[cfg(target_arch = "aarch64")]
        let mut devices = devices;
        #[cfg(target_arch = "aarch64")]
        {
            use crate::perf::event_map::ClusterId;

            if crate::perf::percpu::has_pmu() {
                devices.push(Cow::Borrowed(ARMV8_PMUV3_DEVICE));
            }
            if crate::perf::percpu::has_cluster(ClusterId::CortexA55) {
                devices.push(Cow::Borrowed(ARMV8_CORTEX_A55_DEVICE));
            }
            if crate::perf::percpu::has_cluster(ClusterId::CortexA76) {
                devices.push(Cow::Borrowed(ARMV8_CORTEX_A76_DEVICE));
            }
        }
        Box::new(devices.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        #[cfg(target_arch = "aarch64")]
        if let Some((ty, cluster)) = hw_pmu_source(name) {
            return Ok(NodeOpsMux::Dir(sysfs_directory(
                &fs,
                HwPmuDeviceDir {
                    fs: fs.clone(),
                    ty,
                    cluster,
                },
                HW_PMU_ATTRIBUTES,
            )));
        }
        let ty = PERF_EVENT_SOURCES
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, t)| *t)
            .ok_or(VfsError::NotFound)?;
        Ok(NodeOpsMux::Dir(sysfs_directory(
            &fs,
            EventSourceDeviceDir { fs: fs.clone(), ty },
            EVENT_SOURCE_ATTRIBUTES,
        )))
    }
}

/// `/sys/bus/event_source/devices/armv8_pmuv3_0/` — the ARM PMUv3 CPU PMU,
/// the hardware event source the real `perf` tool drives. Richer than the
/// tracing devices: it exposes `type`, `cpus`, a `format/` describing where the
/// event number lives in `config`, and an `events/` directory of named event
/// aliases. aarch64-only.
#[cfg(target_arch = "aarch64")]
struct HwPmuDeviceDir {
    fs: Arc<SimpleFs>,
    ty: u32,
    cluster: Option<crate::perf::event_map::ClusterId>,
}

#[cfg(target_arch = "aarch64")]
const HW_PMU_ATTRIBUTES: &[StaticEntry<HwPmuDeviceDir>] = &[
    sysfs_entry!("type", |device| {
        let body = format!("{}\n", device.ty);
        Ok(sysfs_file(device.fs.clone(), move || Ok(body.clone())).into())
    }),
    sysfs_entry!("cpus", |device| {
        let cluster = device.cluster;
        Ok(sysfs_file(device.fs.clone(), move || {
            Ok(crate::perf::percpu::cpu_list(cluster))
        })
        .into())
    }),
    sysfs_entry!("format", |device| {
        let fs = &device.fs;
        Ok(sysfs_directory(fs, fs.clone(), HW_PMU_FORMAT).into())
    }),
    sysfs_entry!("events", |device| {
        let fs = &device.fs;
        Ok(SimpleDir::new_maker(
            fs.clone(),
            Arc::new(HwPmuEventsDir {
                fs: fs.clone(),
                cluster: device.cluster,
            }),
        )
        .into())
    }),
];

/// `perf` reads this format to place the event number in config bits 0..=15.
#[cfg(target_arch = "aarch64")]
const HW_PMU_FORMAT: &[StaticEntry<Arc<SimpleFs>>] = &[sysfs_entry!("event", |fs| Ok(sysfs_file(
    fs.clone(),
    || Ok("config:0-15\n")
)
.into()))];

/// `/sys/bus/event_source/devices/armv8_pmuv3_0/events/` — named event aliases.
/// Each file `<name>` serves `"event=0xNN\n"`; `perf` substitutes the value
/// into the `config` bits declared by `format/event` to build the
/// `perf_event_attr`. See [`ARMV8_PMUV3_EVENTS`].
#[cfg(target_arch = "aarch64")]
struct HwPmuEventsDir {
    fs: Arc<SimpleFs>,
    cluster: Option<crate::perf::event_map::ClusterId>,
}

#[cfg(target_arch = "aarch64")]
impl SimpleDirOps for HwPmuEventsDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(
            ARMV8_PMUV3_EVENTS.iter().filter_map(|(name, _)| {
                hw_pmu_alias(self.cluster, name).map(|_| Cow::Borrowed(*name))
            }),
        )
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        let event = hw_pmu_alias(self.cluster, name).ok_or(VfsError::NotFound)?;
        let body = format!("event={event:#04x}\n");
        Ok(sysfs_file(fs, move || Ok(body.clone())).into())
    }
}

#[cfg(target_arch = "aarch64")]
fn hw_pmu_source(name: &str) -> Option<(u32, Option<crate::perf::event_map::ClusterId>)> {
    use crate::perf::{
        event_map::ClusterId,
        hw::{ARMV8_CORTEX_A55_PERF_TYPE, ARMV8_CORTEX_A76_PERF_TYPE, ARMV8_PMUV3_PERF_TYPE},
    };

    match name {
        ARMV8_PMUV3_DEVICE if crate::perf::percpu::has_pmu() => Some((ARMV8_PMUV3_PERF_TYPE, None)),
        ARMV8_CORTEX_A55_DEVICE if crate::perf::percpu::has_cluster(ClusterId::CortexA55) => {
            Some((ARMV8_CORTEX_A55_PERF_TYPE, Some(ClusterId::CortexA55)))
        }
        ARMV8_CORTEX_A76_DEVICE if crate::perf::percpu::has_cluster(ClusterId::CortexA76) => {
            Some((ARMV8_CORTEX_A76_PERF_TYPE, Some(ClusterId::CortexA76)))
        }
        _ => None,
    }
}

#[cfg(target_arch = "aarch64")]
fn hw_pmu_alias(cluster: Option<crate::perf::event_map::ClusterId>, name: &str) -> Option<u16> {
    let declared = ARMV8_PMUV3_EVENTS
        .iter()
        .find(|(declared, _)| *declared == name)
        .map(|(_, event)| *event)?;
    let event = if name == "branch_instructions" {
        crate::perf::percpu::branch_event_for(cluster)?
    } else {
        declared
    };
    crate::perf::percpu::event_supported_on(cluster, event).then_some(event)
}

struct EventSourceDeviceDir {
    fs: Arc<SimpleFs>,
    ty: u32,
}

impl EventSourceDeviceDir {
    /// kprobe (6) / uprobe (7) PMUs support a return-probe variant selected via
    /// the `retprobe` config bit; tracepoint (2) does not.
    fn supports_retprobe(&self) -> bool {
        self.ty == 6 || self.ty == 7
    }
}

const EVENT_SOURCE_ATTRIBUTES: &[StaticEntry<EventSourceDeviceDir>] = &[
    sysfs_entry!("type", |device| {
        let body = format!("{}\n", device.ty);
        Ok(sysfs_file(device.fs.clone(), move || Ok(body.clone())).into())
    }),
    // aya reads `format/retprobe` to learn the bit for kretprobe/uretprobe.
    sysfs_entry!("format", |device| {
        if device.supports_retprobe() {
            Ok(event_source_probe_format(device.fs.clone()).into())
        } else {
            Err(VfsError::NotFound)
        }
    }),
];

fn event_source_probe_format(fs: Arc<SimpleFs>) -> DirMaker {
    let mut entries = DirSchema::new();
    // The return-probe flag occupies bit zero of the perf config word.
    entries.add("retprobe", sysfs_file(fs.clone(), || Ok("config:0\n")));
    SimpleDir::new_maker(fs, Arc::new(entries))
}

// ========================================================================
// /sys/devices
// ========================================================================

const DEVICES_ENTRIES: &[StaticEntry<SysfsDirs>] = &[
    #[cfg(any(feature = "graphics", feature = "input"))]
    sysfs_entry!("platform", |ctx| Ok(SimpleDir::new_maker(
        ctx.fs.clone(),
        Arc::new(PlatformBusDir { fs: ctx.fs.clone() }),
    )
    .into())),
    sysfs_entry!("system", |ctx| Ok(system_directory(ctx.fs.clone()).into())),
    sysfs_entry!("virtual", |ctx| Ok(sysfs_directory(
        &ctx.fs,
        ctx.clone(),
        VIRTUAL_ENTRIES
    )
    .into())),
    #[cfg(target_arch = "aarch64")]
    sysfs_entry!(ARMV8_PMUV3_DEVICE, |ctx| Ok(sysfs_directory(
        &ctx.fs,
        ctx.fs.clone(),
        CPU_PMU_ATTRIBUTES,
    )
    .into())),
];

/// `perf record` uses the raw MIDR_EL1 to choose its microarchitectural event map.
#[cfg(target_arch = "aarch64")]
const CPU_PMU_ATTRIBUTES: &[StaticEntry<Arc<SimpleFs>>] = &[sysfs_entry!("cpuid", |fs| Ok(
    sysfs_file(fs.clone(), || {
        let midr = crate::perf::read_midr_el1();
        Ok(format!("{midr:016x}\n"))
    })
    .into()
))];

fn system_directory(fs: Arc<SimpleFs>) -> DirMaker {
    let mut entries = DirSchema::new();
    entries.add(
        "cpu",
        SimpleDir::new_maker(fs.clone(), Arc::new(SystemCpuDir { fs: fs.clone() })),
    );
    SimpleDir::new_maker(fs, Arc::new(entries))
}

/// `/sys/devices/system/cpu/` — enough CPU topology for userspace to size pools.
struct SystemCpuDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for SystemCpuDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let mut names: Vec<Cow<'a, str>> = alloc::vec![
            Cow::Borrowed("online"),
            Cow::Borrowed("possible"),
            Cow::Borrowed("present"),
        ];
        names.extend((0..ax_percpu::cpu_num()).map(|cpu| Cow::Owned(format!("cpu{cpu}"))));
        Box::new(names.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(match name {
            "online" | "possible" | "present" => {
                sysfs_file(fs, || Ok(format!("{}\n", cpu_range_string()))).into()
            }
            _ => {
                let cpu = name
                    .strip_prefix("cpu")
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or(VfsError::NotFound)?;
                if cpu >= ax_percpu::cpu_num() {
                    return Err(VfsError::NotFound);
                }
                NodeOpsMux::Dir(cpu_directory(fs, cpu))
            }
        })
    }
}

fn cpu_directory(fs: Arc<SimpleFs>, cpu: usize) -> DirMaker {
    let mut entries = DirSchema::new();
    entries.add(
        "online",
        sysfs_file(fs.clone(), move || {
            Ok(if cpu < ax_percpu::cpu_num() {
                "1\n"
            } else {
                "0\n"
            })
        }),
    );
    let mut identification = DirSchema::new();
    identification.add(
        "midr_el1",
        sysfs_file(fs.clone(), move || {
            let midr = crate::perf::cpu_midr(cpu);
            Ok(format!("{midr:016x}\n"))
        }),
    );
    let mut regs = DirSchema::new();
    regs.add(
        "identification",
        SimpleDir::new_maker(fs.clone(), Arc::new(identification)),
    );
    entries.add("regs", SimpleDir::new_maker(fs.clone(), Arc::new(regs)));
    SimpleDir::new_maker(fs, Arc::new(entries))
}

fn cpu_range_string() -> String {
    let cpu_num = ax_percpu::cpu_num();
    if cpu_num <= 1 {
        "0\n".to_owned()
    } else {
        format!("0-{}\n", cpu_num - 1)
    }
}

/// `/sys/devices/virtual/` — one subdirectory per subsystem hosting
/// "virtual" (non-bus) devices.
const VIRTUAL_ENTRIES: &[StaticEntry<SysfsDirs>] = &[
    sysfs_entry!("block", |ctx| Ok(ctx.block.clone().into())),
    sysfs_entry!("net", |ctx| Ok(ctx.network.clone().into())),
    #[cfg(feature = "graphics")]
    sysfs_entry!("drm", |ctx| {
        let entries = if gpu_present() {
            &[
                ("card0", (DRM_MAJOR, 0), "dri/card0"),
                ("renderD128", (DRM_MAJOR, 128), "dri/renderD128"),
            ][..]
        } else if card_present() {
            &[("card0", (DRM_MAJOR, 0), "dri/card0")][..]
        } else {
            &[]
        };
        Ok(SimpleDir::new_maker(
            ctx.fs.clone(),
            Arc::new(DeviceContainer::new(ctx.fs.clone(), "drm", entries)),
        )
        .into())
    }),
    #[cfg(feature = "graphics")]
    sysfs_entry!("graphics", |ctx| {
        let entries = if framebuffer_present() {
            &[("fb0", (FB_MAJOR, 0), "fb0")][..]
        } else {
            &[]
        };
        Ok(SimpleDir::new_maker(
            ctx.fs.clone(),
            Arc::new(DeviceContainer::new(ctx.fs.clone(), "graphics", entries)),
        )
        .into())
    }),
    #[cfg(feature = "input")]
    sysfs_entry!("input", |ctx| Ok(input::devices(&ctx.fs).into())),
];

/// Per-subsystem container under `/sys/devices/virtual/<subsystem>/`
/// with a static list of children.
#[cfg(feature = "graphics")]
struct DeviceContainer {
    fs: Arc<SimpleFs>,
    subsystem: &'static str,
    /// (name, (major, minor), devname-in-/dev)
    entries: Vec<(&'static str, (u32, u32), &'static str)>,
}

#[cfg(feature = "graphics")]
impl DeviceContainer {
    fn new(
        fs: Arc<SimpleFs>,
        subsystem: &'static str,
        entries: &[(&'static str, (u32, u32), &'static str)],
    ) -> Self {
        Self {
            fs,
            subsystem,
            entries: entries.to_vec(),
        }
    }
}

#[cfg(feature = "graphics")]
impl SimpleDirOps for DeviceContainer {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(self.entries.iter().map(|(n, ..)| Cow::Borrowed(*n)))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let (_, dev, devname) = *self
            .entries
            .iter()
            .find(|(n, ..)| *n == name)
            .ok_or(VfsError::NotFound)?;
        Ok(NodeOpsMux::Dir(sysfs_directory(
            &self.fs,
            DeviceAttributesDir {
                fs: self.fs.clone(),
                subsystem: self.subsystem,
                name: name.to_owned(),
                dev,
                devname: devname.to_owned(),
                parent_kind: ParentKind::ClassRoot,
            },
            DEVICE_ATTRIBUTES,
        )))
    }
}

/// Where does this device's `device` symlink / parent-chain point?
#[derive(Clone, Copy, Debug)]
#[cfg(any(feature = "graphics", feature = "input"))]
enum ParentKind {
    #[cfg(feature = "graphics")]
    ClassRoot,
    #[cfg(feature = "input")]
    Input(usize),
}

/// The attribute directory for a single device.
#[cfg(any(feature = "graphics", feature = "input"))]
struct DeviceAttributesDir {
    fs: Arc<SimpleFs>,
    subsystem: &'static str,
    name: String,
    dev: (u32, u32),
    devname: String,
    parent_kind: ParentKind,
}

#[cfg(any(feature = "graphics", feature = "input"))]
const DEVICE_ATTRIBUTES: &[StaticEntry<DeviceAttributesDir>] = &[
    sysfs_entry!("uevent", |device| {
        let (major, minor) = device.dev;
        let devname = device.devname.clone();
        let subsystem = device.subsystem;
        let mut body = alloc::vec![
            format!("MAJOR={major}"),
            format!("MINOR={minor}"),
            format!("DEVNAME={devname}"),
            format!("SUBSYSTEM={subsystem}"),
        ];
        #[cfg(feature = "graphics")]
        if subsystem == "drm" {
            body.push("DEVTYPE=drm_minor".to_owned());
            if let Some(identity) = gpu_identity() {
                body.push(format!("DRIVER={}", identity.driver_name));
            }
        }
        let path = match device.parent_kind {
            #[cfg(feature = "graphics")]
            ParentKind::ClassRoot => format!("/devices/virtual/{subsystem}/{}", device.name),
            #[cfg(feature = "input")]
            ParentKind::Input(index) => {
                input::add_tags(&mut body, &input::registered_inputs()[index]);
                format!("/devices/virtual/input/input{index}/{}", device.name)
            }
        };
        Ok(uevent::UeventFile::new_node(device.fs.clone(), path, subsystem, body).into())
    }),
    sysfs_entry!("dev", |device| {
        let (major, minor) = device.dev;
        Ok(sysfs_file(device.fs.clone(), move || Ok(format!("{major}:{minor}\n"))).into())
    }),
    sysfs_entry!("name", |device| {
        let body = format!("{}\n", device.name);
        Ok(sysfs_file(device.fs.clone(), move || Ok(body.clone())).into())
    }),
    sysfs_entry!("subsystem", |device| {
        // /sys/class/<subsystem>, relative from the real devpath.
        // ClassRoot   depth: devices/virtual/<subsystem>/<name>          → 3 ups.
        // Input depth: devices/virtual/input/inputN/eventN         → 4 ups.
        let ups = match device.parent_kind {
            #[cfg(feature = "graphics")]
            ParentKind::ClassRoot => "../../../..",
            #[cfg(feature = "input")]
            ParentKind::Input(_) => "../../../../..",
        };
        let target = format!("{}/class/{}", ups, device.subsystem);
        Ok(sysfs_link(device.fs.clone(), move || Ok(target.clone())).into())
    }),
    sysfs_entry!("device", |device| {
        // Point DRM and framebuffer nodes to their bound GPU. The
        // parent exports the identity Mesa uses to select a driver.
        let target = match (device.parent_kind, device.subsystem) {
            #[cfg(feature = "graphics")]
            (ParentKind::ClassRoot, "drm") | (ParentKind::ClassRoot, "graphics") => {
                let identity = gpu_identity().ok_or(VfsError::NotFound)?;
                format!("../../../../devices/platform/{}", identity.device_name)
            }
            _ => "..".to_owned(),
        };
        Ok(sysfs_link(device.fs.clone(), move || Ok(target.clone())).into())
    }),
];

// ========================================================================
// /sys/devices/platform — parent-bus stubs.
// ========================================================================

#[cfg(any(feature = "graphics", feature = "input"))]
struct PlatformBusDir {
    fs: Arc<SimpleFs>,
}

#[cfg(any(feature = "graphics", feature = "input"))]
impl SimpleDirOps for PlatformBusDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let names = [
            #[cfg(feature = "input")]
            Some(Cow::Borrowed("virtio-input")),
            #[cfg(feature = "graphics")]
            gpu_identity().map(|identity| Cow::Owned(identity.device_name)),
        ];
        Box::new(names.into_iter().flatten())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        #[cfg(feature = "graphics")]
        let identity = gpu_identity().filter(|identity| identity.device_name == name);

        #[cfg(all(feature = "graphics", feature = "input"))]
        let driver = match identity.as_ref() {
            Some(identity) => identity.driver_name.clone(),
            None if name == "virtio-input" => name.to_owned(),
            None => return Err(VfsError::NotFound),
        };
        #[cfg(all(feature = "graphics", not(feature = "input")))]
        let driver = identity
            .as_ref()
            .ok_or(VfsError::NotFound)?
            .driver_name
            .clone();
        #[cfg(not(feature = "graphics"))]
        let driver = if name == "virtio-input" {
            name.to_owned()
        } else {
            return Err(VfsError::NotFound);
        };
        Ok(NodeOpsMux::Dir(sysfs_directory(
            &self.fs,
            PlatformDeviceDir {
                fs: self.fs.clone(),
                driver,
                #[cfg(feature = "graphics")]
                identity,
            },
            PLATFORM_ATTRIBUTES,
        )))
    }
}

#[cfg(any(feature = "graphics", feature = "input"))]
struct PlatformDeviceDir {
    fs: Arc<SimpleFs>,
    driver: String,
    #[cfg(feature = "graphics")]
    identity: Option<GpuIdentity>,
}

#[cfg(any(feature = "graphics", feature = "input"))]
const PLATFORM_ATTRIBUTES: &[StaticEntry<PlatformDeviceDir>] = &[
    sysfs_entry!("uevent", |device| {
        let driver = device.driver.clone();
        #[cfg(feature = "graphics")]
        let modalias = device
            .identity
            .as_ref()
            .and_then(|identity| identity.modalias.clone());
        Ok(sysfs_file(device.fs.clone(), move || {
            #[cfg(feature = "graphics")]
            if let Some(modalias) = &modalias {
                return Ok(format!(
                    "DRIVER={driver}\nSUBSYSTEM=platform\nMODALIAS={modalias}\n"
                ));
            }
            Ok(format!("DRIVER={driver}\nSUBSYSTEM=platform\n"))
        })
        .into())
    }),
    sysfs_entry!("subsystem", |device| Ok(sysfs_link(
        device.fs.clone(),
        || Ok("../../../bus/platform"),
    )
    .into())),
    // libdrm stats this directory to recognize that the device is DRM.
    #[cfg(feature = "graphics")]
    sysfs_entry!("drm", |device| {
        if device.identity.is_some() {
            Ok(platform_drm_directory(device.fs.clone()).into())
        } else {
            Err(VfsError::NotFound)
        }
    }),
    #[cfg(feature = "graphics")]
    sysfs_entry!("vendor", |device| pci_attribute(device, |pci| format!(
        "0x{:04x}\n",
        pci.vendor
    ))),
    #[cfg(feature = "graphics")]
    sysfs_entry!("device", |device| pci_attribute(device, |pci| format!(
        "0x{:04x}\n",
        pci.device
    ))),
    #[cfg(feature = "graphics")]
    sysfs_entry!("subsystem_vendor", |device| pci_attribute(
        device,
        |pci| format!("0x{:04x}\n", pci.subsystem_vendor)
    )),
    #[cfg(feature = "graphics")]
    sysfs_entry!("subsystem_device", |device| pci_attribute(
        device,
        |pci| format!("0x{:04x}\n", pci.subsystem_device)
    )),
    #[cfg(feature = "graphics")]
    sysfs_entry!("revision", |device| pci_attribute(device, |pci| format!(
        "0x{:02x}\n",
        pci.revision
    ))),
    #[cfg(feature = "graphics")]
    sysfs_entry!("class", |device| pci_attribute(device, |pci| format!(
        "0x{:06x}\n",
        pci.class
    ))),
];

#[cfg(feature = "graphics")]
fn pci_attribute(
    device: &PlatformDeviceDir,
    render: impl FnOnce(&PciIdentity) -> String,
) -> VfsResult<NodeOpsMux> {
    let Some(BusIdentity::Pci(pci)) = device.identity.as_ref().map(|identity| &identity.bus) else {
        return Err(VfsError::NotFound);
    };
    let body = render(pci);
    Ok(sysfs_file(device.fs.clone(), move || Ok(body.clone())).into())
}

/// DRM children of the currently bound GPU's sysfs parent.
#[cfg(feature = "graphics")]
fn platform_drm_directory(fs: Arc<SimpleFs>) -> DirMaker {
    let mut entries = DirSchema::new();
    for (name, target) in [
        ("card0", "../../../virtual/drm/card0"),
        ("renderD128", "../../../virtual/drm/renderD128"),
    ] {
        entries.add(name, sysfs_link(fs.clone(), move || Ok(target.to_owned())));
    }
    SimpleDir::new_maker(fs, Arc::new(entries))
}

#[cfg(all(test, not(axtest)))]
mod host_tests {
    use alloc::{vec, vec::Vec};

    use axfs_ng_vfs::{Mountpoint, OpenAccess, VfsDomain, VfsError};

    use super::{SimpleFs, firmware_directory_with};

    static SAMPLE_FDT: &[u8] = &[
        0xd0, 0x0d, 0xfe, 0xed, 0x00, 0x00, 0x00, 0x28, // magic + totalsize (40)
        0x00, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00, 0x28, // off_dt_struct + off_dt_strings
        0x00, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00, 0x11, // off_mem_rsvmap + version
        0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, // last_comp_version + boot_cpuid
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // size_dt_strings + size_dt_struct
    ];

    #[test]
    fn sysfs_firmware_exposes_admin_readonly_fdt_when_present() {
        let domain = VfsDomain::new();
        let fs = SimpleFs::new_with(&domain, "sysfs-fdt".into(), 0x6265_6572, |fs| {
            firmware_directory_with(fs, Some(SAMPLE_FDT))
        });
        let root = Mountpoint::new_root(&fs).root_location();
        let read = domain.read_namespace();
        let entry = root.lookup_no_follow_in(read.access(), "fdt").unwrap();
        let metadata = entry.metadata().unwrap();
        assert_eq!(metadata.mode.bits(), 0o400);
        assert_eq!(metadata.uid, 0);
        assert_eq!(metadata.gid, 0);
        assert_eq!(metadata.size, SAMPLE_FDT.len() as u64);

        let file = entry.entry().as_file().unwrap();
        assert_eq!(file.len().unwrap(), SAMPLE_FDT.len() as u64);
        assert!(matches!(
            file.open(OpenAccess::WRITE),
            Err(VfsError::PermissionDenied)
        ));
        assert!(matches!(
            file.open(OpenAccess::READ | OpenAccess::WRITE),
            Err(VfsError::PermissionDenied)
        ));
        assert!(file.open(OpenAccess::READ).unwrap().is_none());

        let mut head = [0u8; 8];
        assert_eq!(file.read_at(&mut head, 0).unwrap(), 8);
        assert_eq!(&head, &SAMPLE_FDT[..8]);

        let mut tail = vec![0u8; SAMPLE_FDT.len()];
        assert_eq!(file.read_at(&mut tail, 8).unwrap(), SAMPLE_FDT.len() - 8);
        assert_eq!(&tail[..SAMPLE_FDT.len() - 8], &SAMPLE_FDT[8..]);
        assert_eq!(file.read_at(&mut head, SAMPLE_FDT.len() as u64).unwrap(), 0);

        let mut empty = Vec::new();
        assert_eq!(file.read_at(&mut empty, 0).unwrap(), 0);
        assert!(matches!(
            file.write_at(b"x", 0),
            Err(VfsError::PermissionDenied)
        ));
    }

    #[test]
    fn sysfs_firmware_omits_fdt_when_platform_has_none() {
        let domain = VfsDomain::new();
        let fs = SimpleFs::new_with(&domain, "sysfs-no-fdt".into(), 0x6265_6572, |fs| {
            firmware_directory_with(fs, None)
        });
        let root = Mountpoint::new_root(&fs).root_location();
        let read = domain.read_namespace();
        assert!(matches!(
            root.lookup_no_follow_in(read.access(), "fdt"),
            Err(VfsError::NotFound)
        ));
    }
}
