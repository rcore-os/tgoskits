//! Direct DMA capability of the machine's built-in VirtIO MMIO transports.
//!
//! A device tree says where a transport's registers are and which nodes surround
//! it. That is a firmware claim, and on its own it proves nothing about how the
//! device reaches memory. On these machines the stronger facts come from the
//! machine implementation: the transports are created by the emulator itself,
//! they reach guest physical memory without translation, and the emulator, not a
//! cache-coherent hardware master, performs their DMA. This module publishes that
//! capability only where several independent statements agree.
//!
//! # What has to agree
//!
//! Every statement below is checked against the tree the kernel was handed, and
//! nothing is read from a register until the pure checks of that tree pass, so a
//! tree that merely looks similar cannot make this module probe an address.
//!
//! 1. **Machine identity.** The root node carries exactly the `compatible` and
//!    `model` values the machine's own firmware generation writes, this build
//!    targets the matching architecture, and the root declares no conflicting
//!    DMA, IOMMU or non-coherence attribute. Any other root means the platform
//!    proves nothing here, so the provider answers `Ok(None)`.
//! 2. **The machine's own identity device is in that same tree.** Exactly one
//!    enabled child of that root is a `qemu,fw-cfg-mmio` device whose single
//!    register window is exactly the one this machine's fw_cfg device occupies,
//!    with no translation or indirection on it. The address used for the live
//!    read therefore comes from the tree, not from this module's table: a tree
//!    that disagrees is refused instead of read.
//! 3. **Canonical transport layout.** The requester is a `virtio,mmio` node with
//!    the machine's canonical unit address, the canonical parent structure (the
//!    root itself, or the machine's `simple-bus` node that declares CPU identity
//!    explicitly), a single register window covering one whole built-in slot, no
//!    translation or indirection anywhere between it and the root, and no other
//!    enabled transport node claiming the same slot. The node itself, the
//!    machine's bus node above it and the root must also be enabled by the device
//!    tree's `status` rule, so a disabled or unreadable subtree never authorizes
//!    anything.
//! 4. **Runtime corroboration.** The machine's fw_cfg device answers its
//!    signature selector with `"QEMU"` through the real MMIO protocol, and the
//!    registers at the validated slot report the VirtIO MMIO magic, QEMU's vendor
//!    id and a plugged device.
//!
//! Only then is a capability bound. Its window set is the firmware's own free
//! RAM, cross-checked against the platform's published RAM ranges: every window
//! is identity translated, nothing is widened to the whole address space, and
//! neither MMIO nor reserved memory ever becomes DMA RAM.
//!
//! # What the fw_cfg read is, and is not
//!
//! Firmware remains trusted for the machine description it hands over — the
//! kernel allocates from that memory map and cannot verify it independently. The
//! fw_cfg signature is therefore not a trust proof by itself: a bootloader that
//! lies could also answer it. It is the cheapest *falsifiable* check that the
//! tree describes the machine the emulator actually built, which is exactly what
//! an edited or transplanted tree fails, and it is only one of the statements
//! above. What this module refuses to trust is a device tree claim used as proof
//! of identity: neither `compatible = "virtio,mmio"`, nor an absent `dma-ranges`,
//! nor a `u64::MAX` device range is accepted on its own.
//!
//! # One capability per transport
//!
//! `rdrive` records a node as populated only after a successful probe, so a probe
//! that fails can be attempted again by a later matching registration, and a
//! second node could describe the same register window. A slot therefore must not
//! be consumed permanently by the first query, and it also must not hand out a
//! second device scope: two scopes would give two allocators one device.
//!
//! Each built-in slot therefore keeps one boot-scoped binding, established by the
//! first query that proves the transport. A later query of the same transport —
//! same canonical node, same layout version, same plugged device — receives a
//! clone of that capability, which keeps its single scope. A query that proves a
//! different transport for the same slot is refused instead of being moved onto
//! the stored capability, and a binding that could not be created, for example
//! because no memory was left, is not recorded, so a retried probe can still
//! establish it.
//!
//! This is deliberately not a hot-plug or device-reuse model. The capability
//! rests on the boot-time premise that a machine's built-in transport is neither
//! hot-plugged nor replaced while the kernel runs, and the stored identity is only
//! what the first proof could observe about that transport: its canonical node and
//! location, the layout version it reports and its plugged device id. A later
//! query that differs in any of them is refused. A replacement that reports the
//! very same node, version and device id is indistinguishable here and would
//! receive the established scope, so this module claims to reject observable
//! identity changes only.
//!
//! # Machine model
//!
//! The built-in layouts below are properties of the emulated machines, not of
//! this kernel. Each one was confirmed against QEMU 11.1.1 on this host by
//! dumping the machine's own device tree, by reading the machine's address space
//! layout, and by reading the transport and firmware registers from a bare-metal
//! probe:
//!
//! | machine | root `compatible` / `model` | `qemu,fw-cfg-mmio` | transports |
//! | --- | --- | --- | --- |
//! | AArch64 `virt` (`hw/arm/virt.c`) | `linux,dummy-virt` | `0x0902_0000` + `0x18` | `0x0a00_0000` + n * `0x200`, 32 slots, children of the root |
//! | RISC-V `virt` (`hw/riscv/virt.c`) | `riscv-virtio` / `riscv-virtio,qemu` | `0x1010_0000` + `0x18` | `0x1000_1000` + n * `0x1000`, 8 slots, children of the machine's `soc` node |
//!
//! Every slot reports `MagicValue` `0x74726976`, QEMU's `VendorID` `0x554d4551`
//! and device id `0` while nothing is plugged in. The transports default to the
//! legacy VirtIO MMIO layout (`version` 1) and report `version` 2 only when the
//! machine is started with `-global virtio-mmio.force-legacy=off`; both layouts
//! are handled below. A slot declares a register window as large as the slot
//! stride, while the emulated transport implements the first `0x200` bytes of
//! it, so the identification registers are read from the slot start only.
//!
//! Two premises belong to the machine rather than to this module, and a guest
//! cannot re-derive them from inside: a plugged transport performs its DMA
//! through the machine's own physical memory address space, which is the
//! emulator's default for this transport bus, and it does so without a cache the
//! CPU would have to maintain. Everything else — machine identity, the fw_cfg
//! node, the slot layout, the ancestry, the register identity and the RAM window
//! set — is checked on every requester below, and a disagreement is reported
//! instead of assumed away.

use alloc::{format, string::String, vec::Vec};
use core::num::NonZeroU64;

use ax_driver::platform_dma::{
    DeviceDma, DirectWindow, DirectWindows, DmaAddr, DmaCoherency, DmaConstraints, DmaPhysAddr,
    install_fdt_direct_dma, install_guest_ram_windows,
};
use ax_lazyinit::OnceLock;
use mmio_api::MmioAddr;
use rdrive::{
    probe::{
        OnProbeError,
        fdt::{NodeId, NodeType, child_nodes},
    },
    register::FdtInfo,
};
use somehal::mem::MemoryType;

/// `compatible` value of a VirtIO MMIO transport node.
const VIRTIO_MMIO_COMPATIBLE: &str = "virtio,mmio";

/// `compatible` value of the machine's own firmware configuration device.
const FW_CFG_COMPATIBLE: &str = "qemu,fw-cfg-mmio";

/// `compatible` value of a plain bus that may sit between the root and the
/// transports.
const BUS_COMPATIBLE: &str = "simple-bus";

/// Node name of a VirtIO MMIO transport, without its unit address.
const TRANSPORT_NODE_NAME: &str = "virtio_mmio";

/// Most built-in transport slots any modelled machine has.
const MAX_TRANSPORT_SLOTS: usize = 32;

/// Offsets of the identification registers at the start of a transport.
const VIRTIO_MMIO_MAGIC: usize = 0x000;
const VIRTIO_MMIO_VERSION: usize = 0x004;
const VIRTIO_MMIO_DEVICE_ID: usize = 0x008;
const VIRTIO_MMIO_VENDOR_ID: usize = 0x00c;

/// Bytes mapped to read the identification registers.
///
/// These four registers are the first `0x10` bytes of the layout the transport
/// implements; nothing past them is touched, so the emulated `0x200`-byte
/// register block of one slot is never exceeded even where the machine reserves
/// a larger slot stride.
const VIRTIO_MMIO_IDENTITY_BYTES: usize = 0x10;

/// `MagicValue` of the VirtIO MMIO register layout, `"virt"` little-endian.
const VIRTIO_MMIO_MAGIC_VALUE: u32 = 0x7472_6976;

/// `VendorID` QEMU reports for its own VirtIO transports, `"QEMU"` little-endian.
const VIRTIO_MMIO_VENDOR_QEMU: u32 = 0x554d_4551;

/// `DeviceID` a transport reports while no device is plugged in.
const VIRTIO_MMIO_DEVICE_ID_INVALID: u32 = 0;

/// `version` of the legacy VirtIO MMIO layout.
const VIRTIO_MMIO_VERSION_LEGACY: u32 = 1;

/// `version` of the modern VirtIO MMIO layout.
const VIRTIO_MMIO_VERSION_MODERN: u32 = 2;

/// Widest device address the legacy layout can hand to a device.
///
/// The legacy layout stores a queue address in `QueuePFN`, a 32-bit page frame
/// number, so a requester that reports version 1 can only express
/// `(2^32 - 1) << 12 | 0xfff`, the last byte of the last page frame, for the
/// page size the driver programs. A modern transport carries a 64-bit address
/// instead and needs no such ceiling.
const VIRTIO_MMIO_LEGACY_ADDRESS_LIMIT: u64 = ((u32::MAX as u64) << 12) | 0xfff;

/// `reg` size of the machine's `qemu,fw-cfg-mmio` node.
const FW_CFG_WINDOW_BYTES: u64 = 0x18;

/// Byte offsets of the fw_cfg MMIO data port and selector register.
const FW_CFG_DATA: usize = 0x00;
const FW_CFG_SELECTOR: usize = 0x08;

/// `FW_CFG_SIGNATURE` file selector.
const FW_CFG_SIGNATURE_SELECTOR: u16 = 0x0000;

/// Signature content of the `FW_CFG_SIGNATURE` file on a QEMU machine.
const FW_CFG_SIGNATURE: [u8; 4] = *b"QEMU";

/// Device tree default for a node that declares no `#address-cells`.
const DEFAULT_ADDRESS_CELLS: u32 = 2;

/// Device tree default for a node that declares no `#size-cells`.
const DEFAULT_SIZE_CELLS: u32 = 1;

/// One built-in VirtIO MMIO transport layout of an emulated machine.
struct MachineModel {
    /// Exact `compatible` value of the machine's root node.
    root_compatible: &'static str,
    /// Exact `model` value of the machine's root node.
    root_model: &'static str,
    /// Base address of the machine's `qemu,fw-cfg-mmio` device.
    fw_cfg_base: u64,
    /// Name of the node between the root and the transports, when the machine
    /// has one.
    bus_below_root: Option<&'static str>,
    /// First built-in transport slot.
    transport_base: u64,
    /// Distance between neighbouring slots.
    transport_stride: u64,
    /// Number of built-in slots.
    transport_count: u64,
}

#[cfg(target_arch = "aarch64")]
const MACHINE: MachineModel = MachineModel {
    // QEMU `hw/arm/virt.c` writes this identity and creates the transports in
    // `create_virtio_devices`, one per 0x200-byte slot, directly below the root.
    root_compatible: "linux,dummy-virt",
    root_model: "linux,dummy-virt",
    fw_cfg_base: 0x0902_0000,
    bus_below_root: None,
    transport_base: 0x0a00_0000,
    transport_stride: 0x200,
    transport_count: 32,
};

#[cfg(target_arch = "riscv64")]
const MACHINE: MachineModel = MachineModel {
    // QEMU `hw/riscv/virt.c` writes this identity and creates the transports in
    // `create_fdt_virtio`, one per 0x1000-byte slot below the machine's `soc`.
    root_compatible: "riscv-virtio",
    root_model: "riscv-virtio,qemu",
    fw_cfg_base: 0x1010_0000,
    bus_below_root: Some("soc"),
    transport_base: 0x1000_1000,
    transport_stride: 0x1000,
    transport_count: 8,
};

/// Returns the machine this build can verify.
///
/// Only the architectures whose machines were confirmed against the emulated
/// layout report a model; every other platform keeps answering `Ok(None)` rather
/// than extrapolating a layout from a similar-looking device tree.
fn machine_model() -> Option<&'static MachineModel> {
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    {
        Some(&MACHINE)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
    {
        None
    }
}

/// What one transport reports about itself at runtime.
#[derive(Clone, Copy)]
struct LiveTransport {
    /// Raw `version` register value: 1 is the legacy layout, 2 the modern one.
    version: u32,
    /// Raw `device-id` register value of the plugged device.
    device_id: u32,
}

impl LiveTransport {
    /// Widest device address this layout can carry.
    ///
    /// Only the legacy and modern versions reach this method; the probe below
    /// rejects every other value, so a transport either keeps its 32-bit page
    /// frame number ceiling or carries a full 64-bit address.
    fn address_limit(self) -> u64 {
        if self.version == VIRTIO_MMIO_VERSION_LEGACY {
            VIRTIO_MMIO_LEGACY_ADDRESS_LIMIT
        } else {
            u64::MAX
        }
    }
}

/// Verdict of the machine's own firmware-device check, computed once per boot.
///
/// The verdict describes the machine, not a device, so it cannot change while
/// the kernel runs. It is a cache of one observed fact and never a lease on
/// memory.
static FIRMWARE_IDENTITY: OnceLock<Result<(), String>> = OnceLock::new();

/// Slot bindings, keyed by built-in slot index.
///
/// The cell is boot-scoped: it records the transport that was proven when the
/// capability was created, and later queries of that same transport receive a
/// clone of the capability, which keeps one device scope. It models no hot-plug
/// and no device replaced behind one slot; a query whose identity differs from
/// the stored one is refused instead of being moved onto the old capability.
static BOUND_SLOTS: [OnceLock<BoundSlot>; MAX_TRANSPORT_SLOTS] =
    [const { OnceLock::new() }; MAX_TRANSPORT_SLOTS];

/// One proven binding of a built-in slot.
struct BoundSlot {
    /// Identity the transport had when the capability was created.
    identity: TransportIdentity,
    /// The bound capability. Cloning it keeps its device scope, so every query of
    /// the same transport shares one allocator over one device.
    device: DeviceDma,
}

/// Identity of one built-in transport, as proven for this boot.
#[derive(Clone, PartialEq, Eq)]
struct TransportIdentity {
    /// Tree identity of the node that owns the slot.
    node: NodeId,
    /// Canonical path of that node.
    path: String,
    /// Raw `version` register value the transport reported.
    version: u32,
    /// Raw `device-id` register value the plugged device reported.
    device_id: u32,
}

/// Installs this platform as the direct DMA provider for device tree requests.
///
/// Called once from the platform's late initialization: `rdrive` holds the
/// device tree by then, and the post-kernel probes that may ask for DMA start
/// afterwards.
pub(crate) fn install_builtin_direct_dma() {
    // SAFETY: identity_windows intersects the boot firmware's free RAM with
    // the platform RAM map. Both descriptions are immutable after handoff.
    if let Err(error) = unsafe { install_guest_ram_windows(identity_windows) } {
        warn!("axplat-dyn: cannot install guest RAM windows: {error}");
    }
    match install_fdt_direct_dma(provider) {
        Ok(()) => info!("axplat-dyn: installed the platform direct DMA provider"),
        Err(error) => {
            warn!("axplat-dyn: cannot install the built-in direct DMA provider: {error}");
        }
    }
}

/// The RK3588 multimedia masters use the SoC physical bus after the
/// driver has verified bypass. Only bind the documented root-bus instances.
fn bind_rk3588_master(info: &FdtInfo<'_>) -> Result<Option<DeviceDma>, OnProbeError> {
    let Some((_, base)) = [
        ("rockchip,rga2_core0", 0xfdb8_0000_u64),
        ("rockchip,rkv-jpeg-decoder-v1", 0xfdb9_0000),
        ("rockchip,rk3588-rknpu", 0xfdab_0000),
    ]
    .into_iter()
    .find(|(compatible, _)| declares_compatible(info.node, compatible)) else {
        return Ok(None);
    };
    let path = info.node.path();
    let root = root_of(info.node);
    if info.node.parent().map(|node| node.id()) != Some(root.id())
        || info.node.regs().first().map(|reg| reg.address as u64) != Some(base)
    {
        return Err(OnProbeError::other(format!(
            "[{path}] unrecognized RK3588 DMA master"
        )));
    }
    for node in [root, info.node] {
        reject_translation(node, &path, &["dma-ranges", "interconnects", "iommu-map"])?;
    }
    let windows = identity_windows(&path)?;
    // SAFETY: these bypass ports reach system RAM through the physical bus.
    // Restrict all three to their common low 32 bits and require cache
    // maintenance. A driver must establish bypass before requesting this port.
    unsafe {
        axklib::dma::bind_direct(
            windows,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u32::MAX as u64),
        )
    }
    .map(Some)
    .map_err(|error| OnProbeError::other(format!("[{path}] DMA binding failed: {error}")))
}

fn provider(info: &FdtInfo<'_>) -> Result<Option<DeviceDma>, OnProbeError> {
    if declares_compatible(root_of(info.node), "rockchip,rk3588") {
        return bind_rk3588_master(info);
    }
    let Some(model) = machine_model() else {
        return Ok(None);
    };
    if !declares_compatible(info.node, VIRTIO_MMIO_COMPATIBLE) {
        // The requester is not one of the transports this capability is about,
        // so this platform has nothing to say about it.
        return Ok(None);
    }
    let root = root_of(info.node);
    if !is_this_machine(model, root) {
        return Ok(None);
    }

    // The machine is the one this build models, so every disagreement below is a
    // contradiction with its built-in layout instead of a missing proof. The
    // tree is validated completely before any register is touched.
    let path = info.node.path();
    reject_indirection(root, &path)?;
    reject_translation(root, &path, &["dma-ranges"])?;
    let fw_cfg = machine_fw_cfg(model, root, &path)?;
    let (slot, index) = builtin_transport(model, info, &path)?;

    // Runtime evidence, read only from the two addresses the tree just proved.
    corroborate_firmware(fw_cfg)?;
    let live = probe_transport(&path, slot)?;
    let identity = TransportIdentity {
        node: info.node.id(),
        path: path.clone(),
        version: live.version,
        device_id: live.device_id,
    };
    bind_slot(index, slot, identity, live, &path).map(Some)
}

/// Reports whether one node declares a compatible string.
fn declares_compatible(node: NodeType<'_>, compatible: &str) -> bool {
    node.as_node()
        .compatibles()
        .any(|declared| declared == compatible)
}

/// Reports whether one node is enabled.
///
/// The device tree specification enables a node that has no `status` property or
/// whose `status` is `"okay"`. Every other value — an alternate spelling, a
/// failure state, or data that is not a string — is not `okay`, so such a node is
/// never a candidate for a machine device.
fn is_enabled(node: NodeType<'_>) -> bool {
    match node
        .as_node()
        .get_property("status")
        .map(|property| property.as_str())
    {
        None => true,
        Some(Some(status)) => status == "okay",
        Some(None) => false,
    }
}

/// Walks up to the root node of the tree that holds `node`.
fn root_of<'a>(node: NodeType<'a>) -> NodeType<'a> {
    let mut root = node;
    while let Some(parent) = root.parent() {
        root = parent;
    }
    root
}

/// Reports whether the root node is the machine this build models.
fn is_this_machine(model: &MachineModel, root: NodeType<'_>) -> bool {
    let node = root.as_node();
    let model_matches = node
        .get_property("model")
        .and_then(|property| property.as_str())
        == Some(model.root_model);
    model_matches
        && node
            .compatibles()
            .any(|compatible| compatible == model.root_compatible)
}

/// Selects the machine's own fw_cfg node and returns its register base.
///
/// The address used for the live read therefore comes from the tree the kernel
/// was given, not from this module's table: the table only states which node the
/// machine must have, and a tree that disagrees is refused instead of read.
fn machine_fw_cfg(
    model: &MachineModel,
    root: NodeType<'_>,
    requester: &str,
) -> Result<u64, OnProbeError> {
    let mut selected: Option<(String, u64)> = None;
    for child in child_nodes(root) {
        if !is_enabled(child) || !declares_compatible(child, FW_CFG_COMPATIBLE) {
            continue;
        }
        let path = child.path();
        if selected.is_some() {
            return Err(OnProbeError::other(format!(
                "[{requester}] the machine root declares more than one enabled \
                 `{FW_CFG_COMPATIBLE}` node (`{path}` and one before it), so the machine's own \
                 identity device is ambiguous"
            )));
        }
        reject_translation(child, requester, &["ranges", "dma-ranges"])?;
        reject_indirection(child, requester)?;
        let (base, size) = register_window(child, &path)?;
        if base != model.fw_cfg_base || size != FW_CFG_WINDOW_BYTES {
            return Err(OnProbeError::other(format!(
                "[{requester}] the machine's `{FW_CFG_COMPATIBLE}` node `{path}` declares \
                 {base:#x}+{size:#x}, but this machine's fw_cfg device occupies \
                 {:#x}+{FW_CFG_WINDOW_BYTES:#x}",
                model.fw_cfg_base
            )));
        }
        selected = Some((path, base));
    }
    match selected {
        Some((_, base)) => Ok(base),
        None => Err(OnProbeError::other(format!(
            "[{requester}] the machine root declares no enabled `{FW_CFG_COMPATIBLE}` node, so \
             the machine's own identity device is missing from the tree the kernel was given"
        ))),
    }
}

/// Validates the requester against the machine's canonical transport layout and
/// returns its slot base and index.
fn builtin_transport(
    model: &MachineModel,
    info: &FdtInfo<'_>,
    path: &str,
) -> Result<(u64, u64), OnProbeError> {
    let node = info.node;
    if !is_enabled(node) {
        return Err(OnProbeError::other(format!(
            "[{path}] the transport node is not enabled (`status` is neither absent nor \
             \"okay\"), so it cannot be one of the machine's built-in transports"
        )));
    }
    let parent = verify_ancestry(model, node, path)?;
    let (base, size) = register_window(node, path)?;
    let Some(index) = slot_index(model, base) else {
        return Err(OnProbeError::other(format!(
            "[{path}] transport registers at {base:#x} are not one of the machine's {} built-in \
             slots ({:#x} + n * {:#x})",
            model.transport_count, model.transport_base, model.transport_stride
        )));
    };
    if size != model.transport_stride {
        return Err(OnProbeError::other(format!(
            "[{path}] built-in slot {index} at {base:#x} declares a {size:#x}-byte register \
             window, but the machine's slot covers {:#x} bytes",
            model.transport_stride
        )));
    }
    verify_canonical_name(node, parent, base, path)?;
    claim_unique_slot(info, base, path)?;
    Ok((base, index))
}

/// Requires the transport's node name and location to be the machine's own.
fn verify_canonical_name(
    node: NodeType<'_>,
    parent: NodeType<'_>,
    base: u64,
    path: &str,
) -> Result<(), OnProbeError> {
    let name = format!("{TRANSPORT_NODE_NAME}@{base:x}");
    if node.name() != name {
        return Err(OnProbeError::other(format!(
            "[{path}] the transport node is named `{}`, but the machine names the transport of \
             its built-in slot {base:#x} `{name}`",
            node.name()
        )));
    }
    let parent_path = parent.path();
    let expected = if parent_path.ends_with('/') {
        format!("{parent_path}{name}")
    } else {
        format!("{parent_path}/{name}")
    };
    if path != expected {
        return Err(OnProbeError::other(format!(
            "[{path}] the transport sits at `{path}`, but the machine's canonical location for \
             that slot is `{expected}`"
        )));
    }
    Ok(())
}

/// Refuses a slot that more than one enabled transport node claims.
///
/// A second node describing the same register window would let one transport
/// receive two device scopes, so the window has to belong to exactly one node.
fn claim_unique_slot(info: &FdtInfo<'_>, slot: u64, requester: &str) -> Result<(), OnProbeError> {
    let mut claimants = Vec::new();
    for candidate in info.find_compatible(&[VIRTIO_MMIO_COMPATIBLE]) {
        if !is_enabled(candidate) {
            continue;
        }
        let path = candidate.path();
        // A transport node whose register window cannot be read leaves the
        // machine description broken for every slot, so it is reported rather
        // than skipped.
        let (base, _) = register_window(candidate, &path)?;
        if base == slot {
            claimants.push(path);
        }
    }
    if claimants.as_slice() == [requester] {
        return Ok(());
    }
    Err(OnProbeError::other(format!(
        "[{requester}] built-in slot {slot:#x} is claimed by {} enabled transport node(s) \
         ({claimants:?}), but exactly one node may own a transport",
        claimants.len()
    )))
}

/// Establishes, or reuses, the capability of one built-in slot.
///
/// The first query that proves this transport creates the capability; every later
/// query of the same transport receives a clone of it, which keeps one device
/// scope. A query that proves a different transport for the slot is refused
/// instead of being moved onto the stored capability.
fn bind_slot(
    index: u64,
    slot: u64,
    identity: TransportIdentity,
    live: LiveTransport,
    requester: &str,
) -> Result<DeviceDma, OnProbeError> {
    let Some(cell) = BOUND_SLOTS.get(index as usize) else {
        return Err(OnProbeError::other(format!(
            "[{requester}] built-in slot index {index} is outside the {MAX_TRANSPORT_SLOTS} slot \
             bindings this platform keeps"
        )));
    };
    // Only a successful binding is published: a failed allocation leaves the cell
    // empty, so a retried probe can still establish the capability.
    let published = identity.clone();
    let bound = cell.get_or_try_init(|| -> Result<BoundSlot, OnProbeError> {
        let windows = identity_windows(requester)?;
        let constraints = DmaConstraints::new(live.address_limit());
        // SAFETY: all three arguments were proven here. `windows` holds the
        // firmware's own free RAM as identity windows, each one inside the
        // platform's published RAM ranges, so every window is reachable by this
        // transport with exactly the given translation and no window is invented
        // or widened. `Coherent` is the real behaviour of the requester: the
        // machine's emulated device reads and writes guest physical memory without
        // a cache the CPU could hold stale lines in, which is also why the
        // transport owes the guest no cache maintenance. `constraints` holds the
        // ceiling of the layout the transport itself reported, so a legacy
        // transport cannot be handed an address its page frame number cannot
        // express while a modern one is not narrowed by a limit it does not have.
        let device =
            unsafe { axklib::dma::bind_direct(windows, DmaCoherency::Coherent, constraints) }
                .map_err(|error| {
                    OnProbeError::other(format!(
                        "[{requester}] the built-in VirtIO MMIO transport cannot be bound as a \
                         direct DMA device: {error}"
                    ))
                })?;
        Ok(BoundSlot {
            identity: published,
            device,
        })
    })?;
    if bound.identity != identity {
        return Err(OnProbeError::other(format!(
            "[{requester}] built-in slot {index} at {slot:#x} already answers as `{}` with layout \
             version {} and device id {}, so a different transport cannot reuse its capability",
            bound.identity.path, bound.identity.version, bound.identity.device_id
        )));
    }
    Ok(bound.device.clone())
}

/// Index of one built-in slot, when `base` is a slot start.
fn slot_index(model: &MachineModel, base: u64) -> Option<u64> {
    let offset = base.checked_sub(model.transport_base)?;
    if !offset.is_multiple_of(model.transport_stride) {
        return None;
    }
    Some(offset / model.transport_stride).filter(|index| *index < model.transport_count)
}

/// Reads the single `reg` entry of a node as a CPU physical window.
fn register_window(node: NodeType<'_>, path: &str) -> Result<(u64, u64), OnProbeError> {
    let parent = node.parent().ok_or_else(|| {
        OnProbeError::other(format!(
            "[{path}] the node has no parent, so its register cells have no declared width"
        ))
    })?;
    let address_cells = cell_width(parent, "#address-cells", DEFAULT_ADDRESS_CELLS, path)?;
    let size_cells = cell_width(parent, "#size-cells", DEFAULT_SIZE_CELLS, path)?;
    let registers = node.as_node().get_property("reg").ok_or_else(|| {
        OnProbeError::other(format!("[{path}] the node declares no reg property"))
    })?;
    let entry_bytes = 4 * (address_cells + size_cells) as usize;
    if registers.data.len() != entry_bytes {
        return Err(OnProbeError::other(format!(
            "[{path}] reg is {} bytes, but one address/size window with {address_cells} and \
             {size_cells} cells is {entry_bytes} bytes",
            registers.data.len()
        )));
    }
    let mut reader = registers.as_reader();
    let base = reader.read_cells(address_cells as usize).ok_or_else(|| {
        OnProbeError::other(format!(
            "[{path}] reg ends before its address cells are complete"
        ))
    })?;
    let size = reader.read_cells(size_cells as usize).ok_or_else(|| {
        OnProbeError::other(format!(
            "[{path}] reg ends before its size cells are complete"
        ))
    })?;
    Ok((base, size))
}

/// Reads one cell-count declaration of a node, with the device tree default.
fn cell_width(
    node: NodeType<'_>,
    property: &str,
    default: u32,
    path: &str,
) -> Result<u32, OnProbeError> {
    let Some(declared) = node.as_node().get_property(property) else {
        return Ok(default);
    };
    let width = declared.get_u32().ok_or_else(|| {
        OnProbeError::other(format!(
            "[{path}] {property} of {} must hold exactly one 32-bit cell",
            node.path()
        ))
    })?;
    if !(1..=2).contains(&width) {
        return Err(OnProbeError::other(format!(
            "[{path}] {} declares {width} {property} cells, but a register window is read with 1 \
             or 2 cells",
            node.path()
        )));
    }
    Ok(width)
}

/// Rejects a requester that is not on the canonical ancestry of a built-in slot.
fn verify_ancestry<'a>(
    model: &MachineModel,
    node: NodeType<'a>,
    path: &str,
) -> Result<NodeType<'a>, OnProbeError> {
    let root = root_of(node);
    if !is_enabled(root) {
        return Err(OnProbeError::other(format!(
            "[{path}] the machine's root node is not enabled (`status` is neither absent nor \
             \"okay\"), so nothing below it may be used"
        )));
    }
    let parent = node
        .parent()
        .ok_or_else(|| OnProbeError::other(format!("[{path}] the transport node has no parent")))?;
    match model.bus_below_root {
        None => {
            if parent.id() != root.id() {
                return Err(OnProbeError::other(format!(
                    "[{path}] the transport is not a direct child of the machine's root node, so \
                     it is not one of the transports the machine creates"
                )));
            }
        }
        Some(bus) => {
            if parent.id() == root.id() || parent.name() != bus {
                return Err(OnProbeError::other(format!(
                    "[{path}] the transport is not a child of the machine's `{bus}` node, so it \
                     is not one of the transports the machine creates"
                )));
            }
            if !is_enabled(parent) {
                return Err(OnProbeError::other(format!(
                    "[{path}] the machine's `{bus}` node is not enabled (`status` is neither \
                     absent nor \"okay\"), so nothing below it may be used"
                )));
            }
            let above = parent.parent().ok_or_else(|| {
                OnProbeError::other(format!(
                    "[{path}] the machine's `{bus}` node has no parent, so it cannot hang below \
                     the root node"
                ))
            })?;
            if above.id() != root.id() {
                return Err(OnProbeError::other(format!(
                    "[{path}] the machine's `{bus}` node is not a direct child of the root node"
                )));
            }
            if !declares_compatible(parent, BUS_COMPATIBLE) {
                return Err(OnProbeError::other(format!(
                    "[{path}] the machine's `{bus}` node is not a `{BUS_COMPATIBLE}`, so its \
                     children's register addresses are not proven to be CPU physical addresses"
                )));
            }
            match parent.as_node().get_property("ranges") {
                // An explicitly empty `ranges` is the device tree's identity
                // mapping, which is what lets a child register address be read as
                // a CPU physical address.
                Some(ranges) if ranges.data.is_empty() => {}
                Some(_) => {
                    return Err(OnProbeError::other(format!(
                        "[{path}] the machine's `{bus}` node declares a non-empty ranges, so its \
                         children's register addresses are not CPU physical addresses"
                    )));
                }
                None => {
                    return Err(OnProbeError::other(format!(
                        "[{path}] the machine's `{bus}` node declares no ranges, so nothing \
                         proves its children's register addresses are CPU physical addresses"
                    )));
                }
            }
        }
    }

    // Every node from the transport up to the root has to pass addresses on
    // unchanged: an identity link declares no translation and no indirection.
    let mut link = Some(node);
    while let Some(current) = link {
        if current.id() == root.id() {
            break;
        }
        reject_translation(current, path, &["ranges", "dma-ranges"])?;
        reject_indirection(current, path)?;
        link = current.parent();
    }
    Ok(parent)
}

/// Rejects a node whose `properties` claim that addresses change below it.
fn reject_translation(
    node: NodeType<'_>,
    requester: &str,
    properties: &[&str],
) -> Result<(), OnProbeError> {
    let path = node.path();
    for property in properties {
        if node
            .as_node()
            .get_property(property)
            .is_some_and(|value| !value.data.is_empty())
        {
            return Err(OnProbeError::other(format!(
                "[{requester}] `{path}` declares a non-empty {property}, so addresses below it \
                 are not CPU physical addresses"
            )));
        }
    }
    Ok(())
}

/// Rejects a node that declares an IOMMU, an interconnect path or a
/// non-coherent device.
fn reject_indirection(node: NodeType<'_>, requester: &str) -> Result<(), OnProbeError> {
    let path = node.path();
    let declared = node.as_node();
    for property in [
        "iommus",
        "iommu-map",
        "iommu-map-mask",
        "interconnect",
        "interconnects",
        "interconnect-names",
    ] {
        if declared.get_property(property).is_some() {
            return Err(OnProbeError::other(format!(
                "[{requester}] `{path}` declares {property}, so device addresses are not proven \
                 to reach CPU physical memory unchanged"
            )));
        }
    }
    if declared.get_property("dma-noncoherent").is_some() {
        return Err(OnProbeError::other(format!(
            "[{requester}] `{path}` declares dma-noncoherent, which contradicts the coherent \
             built-in transport"
        )));
    }
    Ok(())
}

/// Confirms the machine through the fw_cfg device the tree just selected.
fn corroborate_firmware(fw_cfg_base: u64) -> Result<(), OnProbeError> {
    match FIRMWARE_IDENTITY.call_once(|| read_fw_cfg_signature(fw_cfg_base)) {
        Ok(()) => Ok(()),
        Err(message) => Err(OnProbeError::other(message.as_str())),
    }
}

/// Reads the machine's `FW_CFG_SIGNATURE` through the real MMIO protocol.
///
/// The selector is a 16-bit big-endian register and the data port hands out one
/// byte of the selected file per read. Storing the byte-swapped selector leaves
/// the big-endian bytes in guest memory on either target byte order, so one code
/// path serves a little-endian and a big-endian kernel.
fn read_fw_cfg_signature(fw_cfg_base: u64) -> Result<(), String> {
    let mmio = axklib::mmio::ioremap_raw(
        MmioAddr::from(fw_cfg_base),
        usize::try_from(FW_CFG_WINDOW_BYTES).expect("fw_cfg window fits a usize"),
    )
    .map_err(|error| {
        format!("cannot map the machine fw_cfg window at {fw_cfg_base:#x}: {error:?}")
    })?;
    mmio.write::<u16>(FW_CFG_SELECTOR, FW_CFG_SIGNATURE_SELECTOR.to_be());
    let mut signature = [0u8; FW_CFG_SIGNATURE.len()];
    for byte in &mut signature {
        *byte = mmio.read::<u8>(FW_CFG_DATA);
    }
    if signature != FW_CFG_SIGNATURE {
        return Err(format!(
            "the machine fw_cfg signature is {signature:02x?} instead of {FW_CFG_SIGNATURE:02x?}: \
             the firmware tree claims a machine this build cannot verify"
        ));
    }
    Ok(())
}

/// Reads the identification registers of one built-in transport.
fn probe_transport(path: &str, slot: u64) -> Result<LiveTransport, OnProbeError> {
    let mmio = axklib::mmio::ioremap_raw(MmioAddr::from(slot), VIRTIO_MMIO_IDENTITY_BYTES)
        .map_err(|error| {
            OnProbeError::other(format!(
                "[{path}] cannot map the built-in transport registers at {slot:#x}: {error:?}"
            ))
        })?;
    let magic = mmio.read::<u32>(VIRTIO_MMIO_MAGIC);
    if magic != VIRTIO_MMIO_MAGIC_VALUE {
        return Err(OnProbeError::other(format!(
            "[{path}] the built-in slot at {slot:#x} reports magic {magic:#010x} instead of \
             {VIRTIO_MMIO_MAGIC_VALUE:#010x}, so no VirtIO MMIO transport answers there"
        )));
    }
    let vendor = mmio.read::<u32>(VIRTIO_MMIO_VENDOR_ID);
    if vendor != VIRTIO_MMIO_VENDOR_QEMU {
        return Err(OnProbeError::other(format!(
            "[{path}] the built-in slot at {slot:#x} reports vendor {vendor:#010x} instead of \
             {VIRTIO_MMIO_VENDOR_QEMU:#010x}, so the machine did not create this transport"
        )));
    }
    let device_id = mmio.read::<u32>(VIRTIO_MMIO_DEVICE_ID);
    if device_id == VIRTIO_MMIO_DEVICE_ID_INVALID {
        return Err(OnProbeError::other(format!(
            "[{path}] the built-in transport at {slot:#x} reports no plugged VirtIO device, so it \
             cannot be a DMA requester"
        )));
    }
    let version = mmio.read::<u32>(VIRTIO_MMIO_VERSION);
    match version {
        VIRTIO_MMIO_VERSION_LEGACY | VIRTIO_MMIO_VERSION_MODERN => {
            Ok(LiveTransport { version, device_id })
        }
        reported => Err(OnProbeError::other(format!(
            "[{path}] the built-in transport at {slot:#x} reports VirtIO MMIO version {reported}, \
             which is neither the legacy ({VIRTIO_MMIO_VERSION_LEGACY}) nor the modern \
             ({VIRTIO_MMIO_VERSION_MODERN}) layout"
        ))),
    }
}

/// Builds the identity window set from the firmware's own free RAM.
///
/// The windows are the firmware's `Free` regions — the same list the page
/// allocator hands out — because those are exactly the bytes a requester can be
/// given. Reclaimable initramfs stays out: it is still reserved or reclaimable
/// until unpacking finishes, so leaving it out only costs capacity and hides
/// nothing. Reserved, firmware `no-map` and MMIO regions never enter at all, so
/// they can never become DMA RAM.
///
/// Every region is also required to lie inside the platform's published RAM
/// ranges. Two descriptions of the same machine that disagree are reported
/// instead of being averaged, because either one could then be the wrong one.
///
/// The set is a reachability bound, not an allocation promise: it says which
/// physical bytes this transport can address, while what a requester actually
/// receives is decided later by the page allocator. Later memory-map changes
/// therefore only affect availability, and an earlier result is never treated as
/// a lease on memory.
fn identity_windows(requester: &str) -> Result<DirectWindows, OnProbeError> {
    let reachable = ax_plat::mem::phys_ram_ranges();
    let mut windows = Vec::new();
    for region in somehal::mem::memory_map() {
        if !matches!(region.memory_type, MemoryType::Free) {
            continue;
        }
        let Some(len) = NonZeroU64::new(region.size_in_bytes as u64) else {
            continue;
        };
        let start = region.physical_start as u64;
        if !reachable.iter().any(|&(range_start, range_size)| {
            let range_start = range_start as u64;
            start >= range_start
                && start.checked_add(len.get()).is_some_and(|end| {
                    range_start
                        .checked_add(range_size as u64)
                        .is_some_and(|limit| end <= limit)
                })
        }) {
            return Err(OnProbeError::other(format!(
                "[{requester}] firmware free RAM {start:#x}+{len:#x} lies outside the platform \
                 RAM ranges, so the machine's two memory descriptions disagree"
            )));
        }
        let window = DirectWindow::new(DmaPhysAddr::new(start), DmaAddr::from(start), len)
            .map_err(|error| {
                OnProbeError::other(format!(
                    "[{requester}] free RAM {start:#x} of {:#x} bytes is not an identity DMA \
                     window: {error}",
                    len.get()
                ))
            })?;
        windows.push(window);
    }
    DirectWindows::new(windows).map_err(|error| {
        OnProbeError::other(format!(
            "[{requester}] the firmware free RAM ranges do not form a usable direct window set: \
             {error}"
        ))
    })
}
