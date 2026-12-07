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

use axfs_ng_vfs::{Filesystem, VfsError, VfsResult};
use rdif_gpu::{BusIdentity, GpuIdentity};

use crate::{
    namespace::{NetNamespace, NetNamespaceView, ROOT_NET_NS},
    sync::RawSpinLock,
};

mod block;
mod network;
mod uevent;

use crate::pseudofs::{
    DirMaker, DirSchema, NodeOpsMux, SimpleDir, SimpleDirOps, SimpleFile, SimpleFs, SimpleSymlink,
};

/// The DRM major number. Matches Linux's DRM_MAJOR (226).
const DRM_MAJOR: u32 = 226;
/// Framebuffer major. Matches Linux's FB_MAJOR (29).
const FB_MAJOR: u32 = 29;
/// Input-event major. Matches Linux's INPUT_MAJOR (13).
const INPUT_MAJOR: u32 = 13;
/// First minor number for `/dev/input/event*`. Matches Linux's
/// `EVDEV_MINOR_BASE`.
const EVDEV_MINOR_BASE: u32 = 64;

/// Compatibility properties for evdev consumers that start without udev.
/// libinput cross-checks the properties against the device's EVIOCGBIT capabilities.
const EVDEV_TAGS: &[&str] = &["ID_INPUT", "ID_INPUT_KEYBOARD", "ID_INPUT_MOUSE"];

fn gpu_identity() -> Option<GpuIdentity> {
    ax_gpu::identity()
}

fn gpu_present() -> bool {
    ax_gpu::has_gpu()
}

fn framebuffer_present() -> bool {
    ax_display::has_display()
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
    filesystem.set_readonly(readonly);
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
        SimpleDir::new_maker(
            fs.clone(),
            Arc::new(ClassDir {
                fs: fs.clone(),
                block: block.class,
                network: network.class,
            }),
        ),
    );
    root.add("bus", bus_directory(fs.clone()));
    root.add(
        "devices",
        SimpleDir::new_maker(
            fs.clone(),
            Arc::new(DevicesDir {
                fs: fs.clone(),
                block: block.devices,
                network: network.devices,
            }),
        ),
    );
    // /sys/dev/{char,block}/<major>:<minor> — symlinks to the real
    // device dirs under /sys/devices/.  libudev's
    // udev_device_new_from_devnum() uses these to map a (char, major,
    // minor) tuple back to a sysfs path.  libinput calls that function
    // when verifying an fd and its udev device refer to the same node.
    root.add("dev", dev_directory(fs.clone(), block.devnum));
    root.add("kernel", {
        let mut kernel = DirSchema::new();
        kernel.add(
            "debug",
            SimpleDir::new_maker(fs.clone(), Arc::new(DirSchema::new())),
        );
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

fn dev_directory(fs: Arc<SimpleFs>, block: DirMaker) -> DirMaker {
    let mut entries = DirSchema::new();
    entries.add(
        "char",
        SimpleDir::new_maker(fs.clone(), Arc::new(DevCharDir { fs: fs.clone() })),
    );
    entries.add("block", block);
    SimpleDir::new_maker(fs, Arc::new(entries))
}

/// `/sys/dev/char/<major>:<minor>` — symlinks to the real device dirs.
struct DevCharDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for DevCharDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let mut v: Vec<Cow<'a, str>> = Vec::new();
        if gpu_present() {
            v.push(Cow::Owned(format!("{DRM_MAJOR}:0")));
            v.push(Cow::Owned(format!("{DRM_MAJOR}:128")));
        }
        if framebuffer_present() {
            v.push(Cow::Owned(format!("{FB_MAJOR}:0")));
        }
        for i in 0..input_device_count() {
            v.push(Cow::Owned(format!(
                "{INPUT_MAJOR}:{}",
                EVDEV_MINOR_BASE + i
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
            (DRM_MAJOR, 0) if gpu_present() => "../../devices/virtual/drm/card0".to_owned(),
            (DRM_MAJOR, 128) if gpu_present() => "../../devices/virtual/drm/renderD128".to_owned(),
            (FB_MAJOR, 0) if framebuffer_present() => {
                "../../devices/virtual/graphics/fb0".to_owned()
            }
            (INPUT_MAJOR, m)
                if m >= EVDEV_MINOR_BASE && (m - EVDEV_MINOR_BASE) < input_device_count() =>
            {
                let n = m - EVDEV_MINOR_BASE;
                format!("../../devices/virtual/input/input{n}/event{n}")
            }
            _ => return Err(VfsError::NotFound),
        };
        Ok(SimpleSymlink::new(self.fs.clone(), move || Ok(target.clone())).into())
    }
}

// ========================================================================
// /sys/class
// ========================================================================

struct ClassDir {
    fs: Arc<SimpleFs>,
    block: DirMaker,
    network: DirMaker,
}

impl SimpleDirOps for ClassDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let names: &'static [&'static str] = &["block", "drm", "graphics", "input", "net", "pwm"];
        Box::new(names.iter().copied().map(Cow::Borrowed))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(NodeOpsMux::Dir(match name {
            "block" => self.block.clone(),
            "net" => self.network.clone(),
            "drm" => {
                let names = if gpu_present() {
                    &["card0", "renderD128"][..]
                } else {
                    &[]
                };
                SimpleDir::new_maker(
                    fs.clone(),
                    Arc::new(ClassSubsystemDir::new(fs, "drm", names)),
                )
            }
            "graphics" => {
                let names = if framebuffer_present() {
                    &["fb0"][..]
                } else {
                    &[]
                };
                SimpleDir::new_maker(
                    fs.clone(),
                    Arc::new(ClassSubsystemDir::new(fs, "graphics", names)),
                )
            }
            "input" => SimpleDir::new_maker(fs.clone(), Arc::new(InputClassDir { fs })),
            "pwm" => crate::pseudofs::dev::pwm::pwm_class_dir_maker(fs),
            _ => return Err(VfsError::NotFound),
        }))
    }
}

/// `/sys/class/<subsystem>/<name>` — every entry is a symlink into
/// `/sys/devices/virtual/<subsystem>/...`.
struct ClassSubsystemDir {
    fs: Arc<SimpleFs>,
    subsystem: &'static str,
    names: Vec<&'static str>,
}

impl ClassSubsystemDir {
    fn new(fs: Arc<SimpleFs>, subsystem: &'static str, names: &[&'static str]) -> Self {
        Self {
            fs,
            subsystem,
            names: names.to_vec(),
        }
    }
}

impl SimpleDirOps for ClassSubsystemDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(self.names.iter().copied().map(Cow::Borrowed))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        if !self.names.contains(&name) {
            return Err(VfsError::NotFound);
        }
        let target = format!("../../devices/virtual/{}/{}", self.subsystem, name);
        Ok(SimpleSymlink::new(self.fs.clone(), move || Ok(target.clone())).into())
    }
}

/// `/sys/class/input/event<N>` — symlinks based on how many evdev devices
/// are registered.  Each points at
/// `/sys/devices/virtual/input/input<N>/event<N>` so libinput's walk
/// up through the parent `input<N>` container resolves correctly.
struct InputClassDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for InputClassDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let names: Vec<_> = (0..input_device_count())
            .map(|i| Cow::Owned(format!("event{i}")))
            .collect();
        Box::new(names.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let n = name
            .strip_prefix("event")
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or(VfsError::NotFound)?;
        if n >= input_device_count() {
            return Err(VfsError::NotFound);
        }
        let target = format!("../../devices/virtual/input/input{n}/event{n}");
        Ok(SimpleSymlink::new(self.fs.clone(), move || Ok(target.clone())).into())
    }
}

fn input_device_count() -> u32 {
    crate::pseudofs::dev::event::input_device_count()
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
            return Ok(NodeOpsMux::Dir(SimpleDir::new_maker(
                fs.clone(),
                Arc::new(HwPmuDeviceDir { fs, ty, cluster }),
            )));
        }
        let ty = PERF_EVENT_SOURCES
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, t)| *t)
            .ok_or(VfsError::NotFound)?;
        Ok(NodeOpsMux::Dir(SimpleDir::new_maker(
            fs.clone(),
            Arc::new(EventSourceDeviceDir { fs: fs.clone(), ty }),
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
impl SimpleDirOps for HwPmuDeviceDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(
            ["type", "cpus", "format", "events"]
                .into_iter()
                .map(Cow::Borrowed),
        )
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        match name {
            // The dynamic perf type `perf` puts in `perf_event_attr.type`; the
            // dispatcher routes it to the hardware-PMU backend.
            "type" => {
                let body = format!("{}\n", self.ty);
                Ok(SimpleFile::new_regular(fs, move || Ok(body.clone())).into())
            }
            "cpus" => {
                let cluster = self.cluster;
                Ok(
                    SimpleFile::new_regular(fs, move || Ok(crate::perf::percpu::cpu_list(cluster)))
                        .into(),
                )
            }
            "format" => Ok(NodeOpsMux::Dir(SimpleDir::new_maker(
                fs.clone(),
                Arc::new(HwPmuFormatDir { fs }),
            ))),
            "events" => Ok(NodeOpsMux::Dir(SimpleDir::new_maker(
                fs.clone(),
                Arc::new(HwPmuEventsDir {
                    fs,
                    cluster: self.cluster,
                }),
            ))),
            _ => Err(VfsError::NotFound),
        }
    }
}

/// `/sys/bus/event_source/devices/armv8_pmuv3_0/format/` — declares the bit
/// layout of `perf_event_attr.config`. `perf` parses `event=config:0-15` to
/// learn that the event number it looks up under `events/` belongs in bits
/// `0..=15` of `config`, exactly where [`crate::perf::hw::perf_event_open_hw`]
/// reads it (`config & 0xFFFF`).
#[cfg(target_arch = "aarch64")]
struct HwPmuFormatDir {
    fs: Arc<SimpleFs>,
}

#[cfg(target_arch = "aarch64")]
impl SimpleDirOps for HwPmuFormatDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(["event"].into_iter().map(Cow::Borrowed))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        match name {
            "event" => Ok(SimpleFile::new_regular(fs, || Ok("config:0-15\n".to_owned())).into()),
            _ => Err(VfsError::NotFound),
        }
    }
}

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
        Ok(SimpleFile::new_regular(fs, move || Ok(body.clone())).into())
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

impl SimpleDirOps for EventSourceDeviceDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        if self.supports_retprobe() {
            Box::new(["type", "format"].into_iter().map(Cow::Borrowed))
        } else {
            Box::new(["type"].into_iter().map(Cow::Borrowed))
        }
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        match name {
            "type" => {
                let body = format!("{}\n", self.ty);
                Ok(SimpleFile::new_regular(fs, move || Ok(body.clone())).into())
            }
            // `/sys/bus/event_source/devices/<k|u>probe/format/` — aya reads
            // `format/retprobe` to learn which `config` bit selects the
            // return-probe variant before `perf_event_open` for a kretprobe /
            // uretprobe.
            "format" if self.supports_retprobe() => {
                Ok(NodeOpsMux::Dir(event_source_probe_format(fs)))
            }
            _ => Err(VfsError::NotFound),
        }
    }
}

fn event_source_probe_format(fs: Arc<SimpleFs>) -> DirMaker {
    let mut entries = DirSchema::new();
    // The return-probe flag occupies bit zero of the perf config word.
    entries.add(
        "retprobe",
        SimpleFile::new_regular(fs.clone(), || Ok("config:0\n")),
    );
    SimpleDir::new_maker(fs, Arc::new(entries))
}

// ========================================================================
// /sys/devices
// ========================================================================

struct DevicesDir {
    fs: Arc<SimpleFs>,
    block: DirMaker,
    network: DirMaker,
}

impl SimpleDirOps for DevicesDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        #[cfg(target_arch = "aarch64")]
        let pmu = core::iter::once(Cow::Borrowed(ARMV8_PMUV3_DEVICE));
        #[cfg(not(target_arch = "aarch64"))]
        let pmu = core::iter::empty();
        Box::new(
            ["platform", "system", "virtual"]
                .into_iter()
                .map(Cow::Borrowed)
                .chain(pmu),
        )
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(NodeOpsMux::Dir(match name {
            "platform" => SimpleDir::new_maker(fs.clone(), Arc::new(PlatformBusDir { fs })),
            "system" => system_directory(fs.clone()),
            "virtual" => SimpleDir::new_maker(
                fs.clone(),
                Arc::new(VirtualDir {
                    fs,
                    block: self.block.clone(),
                    network: self.network.clone(),
                }),
            ),
            #[cfg(target_arch = "aarch64")]
            ARMV8_PMUV3_DEVICE => SimpleDir::new_maker(fs.clone(), Arc::new(PmuDeviceDir { fs })),
            _ => return Err(VfsError::NotFound),
        }))
    }
}

/// `/sys/devices/armv8_pmuv3_0/` — the ARM CPU PMU device node.
///
/// `perf record` reads `cpuid` (the raw MIDR_EL1, hex-encoded) to select the
/// right `pmu-events` JSON map for the detected CPU microarchitecture.
#[cfg(target_arch = "aarch64")]
struct PmuDeviceDir {
    fs: Arc<SimpleFs>,
}

#[cfg(target_arch = "aarch64")]
impl SimpleDirOps for PmuDeviceDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(["cpuid"].into_iter().map(Cow::Borrowed))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        match name {
            "cpuid" => Ok(SimpleFile::new_regular(self.fs.clone(), || {
                // perf reads this to identify the CPU core and select a
                // microarchitectural event map. Format is the raw MIDR_EL1
                // as hex (no 0x prefix) — perf's filename__read_str reads
                // until EOF and compares bytewise.
                let midr = crate::perf::read_midr_el1();
                Ok(alloc::format!("{midr:016x}\n"))
            })
            .into()),
            _ => Err(VfsError::NotFound),
        }
    }
}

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
        names.extend((0..ax_runtime::hal::cpu_num()).map(|cpu| Cow::Owned(format!("cpu{cpu}"))));
        Box::new(names.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(match name {
            "online" | "possible" | "present" => {
                SimpleFile::new_regular(fs, || Ok(format!("{}\n", cpu_range_string()))).into()
            }
            _ => {
                let cpu = name
                    .strip_prefix("cpu")
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or(VfsError::NotFound)?;
                if cpu >= ax_runtime::hal::cpu_num() {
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
        SimpleFile::new_regular(fs.clone(), move || {
            Ok(if cpu < ax_runtime::hal::cpu_num() {
                "1\n"
            } else {
                "0\n"
            })
        }),
    );
    let mut identification = DirSchema::new();
    identification.add(
        "midr_el1",
        SimpleFile::new_regular(fs.clone(), move || {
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
    let cpu_num = ax_runtime::hal::cpu_num();
    if cpu_num <= 1 {
        "0\n".to_owned()
    } else {
        format!("0-{}\n", cpu_num - 1)
    }
}

/// `/sys/devices/virtual/` — one subdirectory per subsystem hosting
/// "virtual" (non-bus) devices.
struct VirtualDir {
    fs: Arc<SimpleFs>,
    block: DirMaker,
    network: DirMaker,
}

impl SimpleDirOps for VirtualDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(
            ["block", "drm", "graphics", "input", "net"]
                .into_iter()
                .map(Cow::Borrowed),
        )
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(NodeOpsMux::Dir(match name {
            "block" => self.block.clone(),
            "net" => self.network.clone(),
            "drm" => {
                let entries = if gpu_present() {
                    &[
                        ("card0", (DRM_MAJOR, 0), "dri/card0"),
                        ("renderD128", (DRM_MAJOR, 128), "dri/renderD128"),
                    ][..]
                } else {
                    &[]
                };
                SimpleDir::new_maker(
                    fs.clone(),
                    Arc::new(DeviceContainer::new(fs, "drm", entries)),
                )
            }
            "graphics" => {
                let entries = if framebuffer_present() {
                    &[("fb0", (FB_MAJOR, 0), "fb0")][..]
                } else {
                    &[]
                };
                SimpleDir::new_maker(
                    fs.clone(),
                    Arc::new(DeviceContainer::new(fs, "graphics", entries)),
                )
            }
            "input" => SimpleDir::new_maker(fs.clone(), Arc::new(InputDevicesDir { fs })),
            _ => return Err(VfsError::NotFound),
        }))
    }
}

/// Per-subsystem container under `/sys/devices/virtual/<subsystem>/`
/// with a static list of children.
struct DeviceContainer {
    fs: Arc<SimpleFs>,
    subsystem: &'static str,
    /// (name, (major, minor), devname-in-/dev)
    entries: Vec<(&'static str, (u32, u32), &'static str)>,
}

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
        Ok(NodeOpsMux::Dir(SimpleDir::new_maker(
            self.fs.clone(),
            Arc::new(DeviceAttributesDir {
                fs: self.fs.clone(),
                subsystem: self.subsystem,
                name: name.to_owned(),
                dev,
                devname: devname.to_owned(),
                parent_kind: ParentKind::ClassRoot,
            }),
        )))
    }
}

/// `/sys/devices/virtual/input/` — one `input<N>` parent per evdev
/// device, with an `event<N>` child underneath.  Matches Linux's
/// nesting so `udev_device_get_parent()` on an event node returns the
/// `inputN` container.
struct InputDevicesDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for InputDevicesDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let names: Vec<_> = (0..input_device_count())
            .map(|i| Cow::Owned(format!("input{i}")))
            .collect();
        Box::new(names.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let n = name
            .strip_prefix("input")
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or(VfsError::NotFound)?;
        if n >= input_device_count() {
            return Err(VfsError::NotFound);
        }
        Ok(NodeOpsMux::Dir(SimpleDir::new_maker(
            self.fs.clone(),
            Arc::new(InputParentDir {
                fs: self.fs.clone(),
                index: n,
            }),
        )))
    }
}

/// `/sys/devices/virtual/input/input<N>/` — the parent container for an
/// evdev device.  Holds its own `uevent` + `subsystem` so `udevadm info`
/// can walk through it, plus the `event<N>` child dir.
struct InputParentDir {
    fs: Arc<SimpleFs>,
    index: u32,
}

impl SimpleDirOps for InputParentDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let event = format!("event{}", self.index);
        Box::new(
            [
                Cow::Borrowed("uevent"),
                Cow::Borrowed("name"),
                Cow::Borrowed("subsystem"),
                Cow::Owned(event),
            ]
            .into_iter(),
        )
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        let n = self.index;
        Ok(match name {
            "uevent" => {
                let mut body = alloc::vec![
                    "PRODUCT=0/0/0/0".to_owned(),
                    format!("NAME=\"starry-input{n}\""),
                ];
                body.extend(EVDEV_TAGS.iter().map(|tag| format!("{tag}=1")));
                uevent::UeventFile::new_node(
                    fs,
                    format!("/devices/virtual/input/input{n}"),
                    "input",
                    body,
                )
                .into()
            }
            "name" => {
                let body = format!("starry-input{n}\n");
                SimpleFile::new_regular(fs, move || Ok(body.clone())).into()
            }
            "subsystem" => {
                SimpleSymlink::new(fs, || Ok("../../../../class/input".to_owned())).into()
            }
            _ if name == format!("event{n}") => NodeOpsMux::Dir(SimpleDir::new_maker(
                self.fs.clone(),
                Arc::new(DeviceAttributesDir {
                    fs: self.fs.clone(),
                    subsystem: "input",
                    name: name.to_owned(),
                    dev: (INPUT_MAJOR, EVDEV_MINOR_BASE + n),
                    devname: format!("input/event{n}"),
                    parent_kind: ParentKind::InputInputN,
                }),
            )),
            _ => return Err(VfsError::NotFound),
        })
    }
}

/// Where does this device's `device` symlink / parent-chain point?
#[derive(Clone, Copy, Debug)]
enum ParentKind {
    ClassRoot,
    InputInputN,
}

/// The attribute directory for a single device.
struct DeviceAttributesDir {
    fs: Arc<SimpleFs>,
    subsystem: &'static str,
    name: String,
    dev: (u32, u32),
    devname: String,
    parent_kind: ParentKind,
}

impl SimpleDirOps for DeviceAttributesDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(
            ["uevent", "dev", "name", "subsystem", "device"]
                .into_iter()
                .map(Cow::Borrowed),
        )
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(match name {
            "uevent" => {
                let (major, minor) = self.dev;
                let devname = self.devname.clone();
                let subsystem = self.subsystem;
                let mut body = alloc::vec![
                    format!("MAJOR={major}"),
                    format!("MINOR={minor}"),
                    format!("DEVNAME={devname}"),
                    format!("SUBSYSTEM={subsystem}"),
                ];
                if subsystem == "drm" {
                    body.push("DEVTYPE=drm_minor".to_owned());
                    if let Some(identity) = gpu_identity() {
                        body.push(format!("DRIVER={}", identity.driver_name));
                    }
                }
                if subsystem == "input" && devname.starts_with("input/event") {
                    body.extend(EVDEV_TAGS.iter().map(|tag| format!("{tag}=1")));
                }
                let path = match self.parent_kind {
                    ParentKind::ClassRoot => format!("/devices/virtual/{subsystem}/{}", self.name),
                    ParentKind::InputInputN => format!(
                        "/devices/virtual/input/input{}/{}",
                        minor - EVDEV_MINOR_BASE,
                        self.name
                    ),
                };
                uevent::UeventFile::new_node(fs, path, subsystem, body).into()
            }
            "dev" => {
                let (major, minor) = self.dev;
                SimpleFile::new_regular(fs, move || Ok(format!("{major}:{minor}\n"))).into()
            }
            "name" => {
                let body = format!("{}\n", self.name);
                SimpleFile::new_regular(fs, move || Ok(body.clone())).into()
            }
            "subsystem" => {
                // /sys/class/<subsystem>, relative from the real devpath.
                // ClassRoot   depth: devices/virtual/<subsystem>/<name>          → 3 ups.
                // InputInputN depth: devices/virtual/input/inputN/eventN         → 4 ups.
                let ups = match self.parent_kind {
                    ParentKind::ClassRoot => "../../../..",
                    ParentKind::InputInputN => "../../../../..",
                };
                let target = format!("{}/class/{}", ups, self.subsystem);
                SimpleSymlink::new(fs, move || Ok(target.clone())).into()
            }
            "device" => {
                // Point DRM and framebuffer nodes to their bound GPU. The
                // parent exports the identity Mesa uses to select a driver.
                let target = match (self.parent_kind, self.subsystem) {
                    (ParentKind::ClassRoot, "drm") | (ParentKind::ClassRoot, "graphics") => {
                        let identity = gpu_identity().ok_or(VfsError::NotFound)?;
                        format!("../../../../devices/platform/{}", identity.device_name)
                    }
                    (ParentKind::ClassRoot, _) => "..".to_owned(),
                    (ParentKind::InputInputN, _) => "..".to_owned(),
                };
                SimpleSymlink::new(fs, move || Ok(target.clone())).into()
            }
            _ => return Err(VfsError::NotFound),
        })
    }
}

// ========================================================================
// /sys/devices/platform — parent-bus stubs.
// ========================================================================

struct PlatformBusDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for PlatformBusDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let mut names = alloc::vec![Cow::Borrowed("virtio-input")];
        if let Some(identity) = gpu_identity() {
            names.push(Cow::Owned(identity.device_name));
        }
        Box::new(names.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let identity = gpu_identity().filter(|identity| identity.device_name == name);
        let driver = match (name, identity.as_ref()) {
            (_, Some(identity)) => identity.driver_name.clone(),
            ("virtio-input", None) => "virtio-input".to_owned(),
            _ => return Err(VfsError::NotFound),
        };
        Ok(NodeOpsMux::Dir(SimpleDir::new_maker(
            self.fs.clone(),
            Arc::new(PlatformDeviceDir {
                fs: self.fs.clone(),
                driver,
                identity,
            }),
        )))
    }
}

struct PlatformDeviceDir {
    fs: Arc<SimpleFs>,
    driver: String,
    identity: Option<GpuIdentity>,
}

impl SimpleDirOps for PlatformDeviceDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let mut names: Vec<&'static str> = alloc::vec!["uevent", "subsystem"];
        if let Some(identity) = &self.identity {
            names.push("drm");
            if matches!(&identity.bus, BusIdentity::Pci(_)) {
                names.extend_from_slice(&[
                    "vendor",
                    "device",
                    "subsystem_vendor",
                    "subsystem_device",
                    "revision",
                    "class",
                ]);
            }
        }
        Box::new(names.into_iter().map(Cow::Borrowed))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(match name {
            "uevent" => {
                let driver = self.driver.clone();
                let modalias = self
                    .identity
                    .as_ref()
                    .and_then(|identity| identity.modalias.clone());
                SimpleFile::new_regular(fs, move || {
                    let mut body = format!("DRIVER={driver}\nSUBSYSTEM=platform\n");
                    if let Some(modalias) = &modalias {
                        body.push_str("MODALIAS=");
                        body.push_str(modalias);
                        body.push('\n');
                    }
                    Ok(body)
                })
                .into()
            }
            "subsystem" => SimpleSymlink::new(fs, || Ok("../../../bus/platform".to_owned())).into(),
            "vendor" | "device" | "subsystem_vendor" | "subsystem_device" | "revision"
            | "class" => {
                let pci = match self.identity.as_ref().map(|identity| &identity.bus) {
                    Some(BusIdentity::Pci(pci)) => pci,
                    _ => return Err(VfsError::NotFound),
                };
                let value = match name {
                    "vendor" => format!("0x{:04x}\n", pci.vendor),
                    "device" => format!("0x{:04x}\n", pci.device),
                    "subsystem_vendor" => format!("0x{:04x}\n", pci.subsystem_vendor),
                    "subsystem_device" => format!("0x{:04x}\n", pci.subsystem_device),
                    "revision" => format!("0x{:02x}\n", pci.revision),
                    "class" => format!("0x{:06x}\n", pci.class),
                    _ => unreachable!(),
                };
                SimpleFile::new_regular(fs, move || Ok(value.clone())).into()
            }
            // libdrm `drmNodeIsDRM` stat's `/sys/dev/char/<maj>:<min>/device/drm`
            // to decide a node is a DRM node. Without this dir, drmGetDevice2
            // fails with -EINVAL → EGL device enumeration empty → gbm device
            // creation fails.
            "drm" if self.identity.is_some() => platform_drm_directory(fs).into(),
            _ => return Err(VfsError::NotFound),
        })
    }
}

/// DRM children of the currently bound GPU's sysfs parent.
fn platform_drm_directory(fs: Arc<SimpleFs>) -> DirMaker {
    let mut entries = DirSchema::new();
    for (name, target) in [
        ("card0", "../../../virtual/drm/card0"),
        ("renderD128", "../../../virtual/drm/renderD128"),
    ] {
        entries.add(
            name,
            SimpleSymlink::new(fs.clone(), move || Ok(target.to_owned())),
        );
    }
    SimpleDir::new_maker(fs, Arc::new(entries))
}
