use alloc::{
    alloc::{alloc_zeroed, dealloc},
    collections::BTreeMap,
    format,
    vec::Vec,
};
use core::{
    alloc::Layout,
    ptr::NonNull,
    sync::atomic::{AtomicU64, Ordering},
};

use arm_gic_driver::v3::{Affinity, GITS_TRANSLATER_OFFSET, Its, ItsCommand, ItsTableType};
use ax_sync::{RawSpinLock, RawSpinLockUnpinnedGuard};
use irq_framework::{HwIrq, IrqError, IrqId};
use rdif_msi::{
    Interface, Msi, MsiAllocation, MsiDeviceId, MsiEventId, MsiMessage, MsiProviderId, MsiRequest,
    MsiVector, MsiVectorIndex,
};
use rdrive::{DeviceId, module_driver, probe::OnProbeError, register::ProbeFdt};
use someboot::DCacheOp;

pub(super) use crate::lpi_domain::LPI_INTID_BASE;
use crate::{
    common::ioremap,
    lpi_domain::{LPI_ID_BITS, LPI_LIMIT, LpiDomain},
};

struct LpiTables {
    property: AlignedMemory,
    _pending: AlignedMemory,
}

// somehal registers one physical GIC. These tables must outlive every ITS,
// including failures after GICR_PROPBASER or GICR_PENDBASER is programmed.
static GIC_LPIS: RawSpinLock<LpiDomain<LpiTables>> = RawSpinLock::new(LpiDomain::new());

fn gic_lpis() -> RawSpinLockUnpinnedGuard<'static, LpiDomain<LpiTables>> {
    // SAFETY: only pre-kernel setup and serialized MSI management use this
    // lock. IRQ delivery uses the route table and never acquires it.
    unsafe { GIC_LPIS.lock_raw() }
}

const LPI_COUNT: usize = 1 << LPI_ID_BITS;
const LPI_PROPERTY_BYTES: usize = LPI_COUNT;
const LPI_PENDING_BYTES_PER_RD: usize = LPI_COUNT / 8;
const LPI_PENDING_ALIGNMENT: usize = 1 << 16;
const LPI_DEFAULT_PRIORITY: u8 = 0xa0;
const COMMAND_QUEUE_ENTRIES: usize = 256;
const MIN_DEVICE_EVENTS: u32 = 32;
const MAX_DEVICE_ID_BITS: u8 = 16;
const DEFAULT_COLLECTION_ID: u16 = 0;
const INVALID_DEVICE_ID: u64 = u64::MAX;

static LPI_OWNER: RawSpinLock<BTreeMap<u32, DeviceId>> = RawSpinLock::new(BTreeMap::new());
static PRIMARY_ITS: AtomicU64 = AtomicU64::new(INVALID_DEVICE_ID);

fn lpi_owners() -> RawSpinLockUnpinnedGuard<'static, BTreeMap<u32, DeviceId>> {
    // SAFETY: ITS management preserves the legacy raw-lock contract and is
    // serialized against same-CPU re-entry by the interrupt-controller path.
    unsafe { LPI_OWNER.lock_raw() }
}

module_driver!(
    name: "GICv3 ITS",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::MSI,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["arm,gic-v3-its"],
            on_probe: probe_its
        }
    ],
);

fn probe_its(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    // Enabling LPIs gives redistributors a persistent reference to RAM.
    // A transient loader using wired IRQs must leave those tables untouched
    // so the next kernel can initialize them from a clean state.
    if someboot::cmdline().is_some_and(|args| {
        args.split_ascii_whitespace()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "irqchip.gicv3_nolpi=1")
    }) {
        return Err(OnProbeError::Unsupported("LPIs disabled by boot policy"));
    }
    let (info, dev) = probe.into_parts();
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no reg", info.node.name())))?;
    let size = reg.size.unwrap_or(GITS_TRANSLATER_OFFSET + 8) as usize;
    let mmio = ioremap(reg.address, size)
        .map_err(|err| OnProbeError::other(format!("failed to map ITS: {err:?}")))?;
    let its = unsafe { Its::new(mmio.as_ptr().into(), reg.address) };

    if !its.supports_physical_lpis() {
        return Err(OnProbeError::Unsupported(
            "GIC ITS does not support physical LPIs",
        ));
    }

    let gicr_phys_base = super::v3::primary_gicr_phys_base()
        .ok_or_else(|| OnProbeError::other("GICv3 redistributor base is not available for ITS"))?;
    let provider_id = dev.descriptor.device_id();
    let provider = GicItsProvider::new(provider_id, its, mmio, gicr_phys_base)?;
    PRIMARY_ITS.store(u64::from(provider_id), Ordering::Release);
    dev.register(Msi::new(MsiProviderId(u64::from(provider_id)), provider));
    Ok(())
}

fn with_gic<R>(
    f: impl FnOnce(&mut arm_gic_driver::v3::Gic) -> Result<R, OnProbeError>,
) -> Result<R, OnProbeError> {
    let gic = rdrive::get_one::<rdif_intc::Intc>()
        .ok_or_else(|| OnProbeError::other("GICv3 interrupt controller is not registered"))?;
    let mut gic = gic
        .lock()
        .map_err(|_| OnProbeError::other("failed to lock GICv3 interrupt controller"))?;
    let gic = gic
        .typed_mut::<arm_gic_driver::v3::Gic>()
        .ok_or_else(|| OnProbeError::other("primary interrupt controller is not GICv3"))?;
    f(gic)
}

pub(super) fn set_lpi_enabled(irq: IrqId, enabled: bool) -> Result<(), IrqError> {
    let owner = lpi_owners()
        .get(&irq.hwirq.0)
        .copied()
        .or_else(|| match PRIMARY_ITS.load(Ordering::Acquire) {
            INVALID_DEVICE_ID => None,
            raw => Some(DeviceId::from(raw)),
        })
        .ok_or(IrqError::Unsupported)?;
    let msi = rdrive::get::<Msi>(owner).map_err(|_| IrqError::Unsupported)?;
    let mut msi = msi.try_lock().map_err(|_| IrqError::Busy)?;
    let provider = msi
        .typed_mut::<GicItsProvider>()
        .ok_or(IrqError::Unsupported)?;
    provider.set_lpi_enabled_by_intid(irq.hwirq.0, enabled)
}

pub(super) fn set_lpi_affinity(
    irq: IrqId,
    affinity: crate::irq::IrqAffinity,
) -> Result<(), IrqError> {
    let owner = lpi_owners()
        .get(&irq.hwirq.0)
        .copied()
        .or_else(|| match PRIMARY_ITS.load(Ordering::Acquire) {
            INVALID_DEVICE_ID => None,
            raw => Some(DeviceId::from(raw)),
        })
        .ok_or(IrqError::Unsupported)?;
    let msi = rdrive::get::<Msi>(owner).map_err(|_| IrqError::Unsupported)?;
    let mut msi = msi.try_lock().map_err(|_| IrqError::Busy)?;
    let provider = msi
        .typed_mut::<GicItsProvider>()
        .ok_or(IrqError::Unsupported)?;
    let collection = match affinity {
        crate::irq::IrqAffinity::Any => DEFAULT_COLLECTION_ID,
        crate::irq::IrqAffinity::Fixed { cpu_id } => provider.collection_id_for_cpu(cpu_id)?,
    };
    provider.move_lpi_to_collection(irq.hwirq.0, collection)
}

struct GicItsProvider {
    owner: DeviceId,
    its: Its,
    _mmio: mmio_api::MmioRaw,
    command_queue: CommandQueue,

    devices: BTreeMap<u32, ItsDevice>,
    lpis: BTreeMap<u32, LpiRoute>,
    collection_targets: Vec<u64>,
    gic_domain: irq_framework::IrqDomainId,
    _msi_domain: irq_framework::IrqDomainId,
    msix_domain: irq_framework::IrqDomainId,
    itt_entry_size: usize,
}

impl GicItsProvider {
    fn new(
        owner: DeviceId,
        its: Its,
        mmio: mmio_api::MmioRaw,
        gicr_phys_base: u64,
    ) -> Result<Self, OnProbeError> {
        let gic_domain = crate::irq::domain_by_kind_fast(crate::irq::IrqDomainKind::AArch64Gic)
            .ok_or_else(|| OnProbeError::other("AArch64 GIC IRQ domain is not registered"))?;
        let msi_domain = crate::irq::alloc_child_irq_domain(
            owner,
            gic_domain,
            crate::irq::IrqDomainKind::MsiParent,
        )
        .map_err(|err| {
            OnProbeError::other(format!("failed to allocate ITS MSI IRQ domain: {err:?}"))
        })?;
        let msix_domain = crate::irq::alloc_child_irq_domain(
            owner,
            msi_domain,
            crate::irq::IrqDomainKind::PciMsix,
        )
        .map_err(|err| {
            OnProbeError::other(format!("failed to allocate PCI MSI-X IRQ domain: {err:?}"))
        })?;
        let use_physical_collection_target = its.uses_physical_collection_target();
        let collection_targets = with_gic(|gic| {
            if !gic.supports_lpis() {
                return Err(OnProbeError::Unsupported(
                    "GICv3 distributor does not support LPIs",
                ));
            }
            gic_lpis().initialize(|| {
                let property_table = AlignedMemory::new(LPI_PROPERTY_BYTES, 4096)
                    .ok_or_else(|| OnProbeError::other("failed to allocate LPI property table"))?;
                property_table.fill(LPI_DEFAULT_PRIORITY);
                property_table.clean();

                // PENDBASER encodes bits [51:16]. Align every redistributor's slot,
                // not only the allocation, so smaller tables cannot alias each other.
                let pending_stride = align_up(LPI_PENDING_BYTES_PER_RD, LPI_PENDING_ALIGNMENT);
                let rd_count = gic.redistributor_count().max(1);
                let pending_bytes = pending_stride
                    .checked_mul(rd_count)
                    .ok_or_else(|| OnProbeError::other("LPI pending table size overflow"))?;
                let pending_tables = AlignedMemory::new(pending_bytes, LPI_PENDING_ALIGNMENT)
                    .ok_or_else(|| OnProbeError::other("failed to allocate LPI pending tables"))?;
                pending_tables.clean();

                let tables = LpiTables {
                    property: property_table,
                    _pending: pending_tables,
                };
                if let Err(err) = gic.init_lpi_tables(
                    tables.property.phys(),
                    LPI_ID_BITS,
                    tables._pending.phys(),
                    pending_stride,
                ) {
                    // Some redistributors can already reference this memory.
                    core::mem::forget(tables);
                    return Err(OnProbeError::other(format!(
                        "failed to initialize GICR LPI tables: {err}"
                    )));
                }
                Ok(tables)
            })?;
            let cpu_count = someboot::smp::cpu_count().max(1);
            let mut targets = Vec::with_capacity(cpu_count);
            for cpu_id in 0..cpu_count {
                let hardware_id = super::hardware_cpu_id(cpu_id).map_err(|error| {
                    OnProbeError::other(format!(
                        "failed to resolve hardware ID for logical CPU {cpu_id}: {error:?}"
                    ))
                })?;
                let affinity = Affinity::from_mpidr(hardware_id as u64);
                let target = gic
                    .collection_target_for_affinity(
                        gicr_phys_base,
                        use_physical_collection_target,
                        affinity,
                    )
                    .ok_or_else(|| {
                        OnProbeError::other(format!(
                            "GICv3 redistributor for logical CPU {cpu_id} (MPIDR \
                             {hardware_id:#x}) is not available"
                        ))
                    })?;
                targets.push(target);
            }
            Ok(targets)
        })?;

        its.disable();
        let command_queue = CommandQueue::new(COMMAND_QUEUE_ENTRIES)
            .ok_or_else(|| OnProbeError::other("failed to allocate ITS command queue"))?;
        its.init_command_queue(command_queue.phys(), command_queue.bytes());

        program_baser_table(&its, ItsTableType::Device, MAX_DEVICE_ID_BITS)?;
        let collection_id_bits = collection_targets.len().next_power_of_two().ilog2() as u8;
        program_baser_table(&its, ItsTableType::Collection, collection_id_bits.max(1))?;
        its.enable();

        let mut provider = Self {
            owner,
            its,
            _mmio: mmio,
            command_queue,

            devices: BTreeMap::new(),
            lpis: BTreeMap::new(),
            collection_targets,
            gic_domain,
            _msi_domain: msi_domain,
            msix_domain,
            itt_entry_size: 16,
        };
        provider.itt_entry_size = provider.its.itt_entry_size().max(8);
        for collection_index in 0..provider.collection_targets.len() {
            let collection = u16::try_from(collection_index).map_err(|_| {
                OnProbeError::other("logical CPU count exceeds the ITS collection ID space")
            })?;
            let target = provider.collection_targets[collection_index];
            provider
                .send_command(ItsCommand::mapc(collection, target, true))
                .map_err(|err| OnProbeError::other(format!("failed to send ITS MAPC: {err:?}")))?;
            provider
                .send_command(ItsCommand::sync(target))
                .map_err(|err| OnProbeError::other(format!("failed to send ITS SYNC: {err:?}")))?;
        }
        Ok(provider)
    }

    fn ensure_device(&mut self, device: MsiDeviceId, required_events: u32) -> Result<(), IrqError> {
        if let Some(state) = self.devices.get(&device.0) {
            return if required_events <= state.event_capacity {
                Ok(())
            } else {
                Err(IrqError::NoMemory)
            };
        }
        let event_capacity = required_events.max(MIN_DEVICE_EVENTS).next_power_of_two();
        let itt_bytes = self.itt_entry_size * event_capacity as usize;
        let itt = AlignedMemory::new(itt_bytes, 256).ok_or(IrqError::NoMemory)?;
        itt.clean();
        self.send_command(ItsCommand::mapd(device.0, itt.phys(), event_capacity, true))?;
        self.send_command(ItsCommand::sync(self.default_collection_target()?))?;
        self.devices.insert(
            device.0,
            ItsDevice {
                _itt: itt,
                event_capacity,
                next_event: 0,
            },
        );
        Ok(())
    }

    fn send_command(&mut self, command: ItsCommand) -> Result<(), IrqError> {
        self.command_queue.push(&self.its, command)
    }

    fn set_lpi_enabled_by_intid(&mut self, intid: u32, enabled: bool) -> Result<(), IrqError> {
        let route = *self.lpis.get(&intid).ok_or(IrqError::InvalidIrq)?;
        self.set_property_enabled(intid, enabled)?;
        self.send_command(ItsCommand::inv(route.device.0, route.event.0))?;
        self.send_command(ItsCommand::sync(self.collection_target(route.collection)?))
    }

    fn move_lpi_to_collection(&mut self, intid: u32, collection: u16) -> Result<(), IrqError> {
        let target = self.collection_target(collection)?;
        let route = *self.lpis.get(&intid).ok_or(IrqError::InvalidIrq)?;
        if route.collection == collection {
            return Ok(());
        }
        self.send_command(ItsCommand::movi(route.device.0, route.event.0, collection))?;
        self.send_command(ItsCommand::sync(target))?;
        self.lpis
            .get_mut(&intid)
            .ok_or(IrqError::InvalidIrq)?
            .collection = collection;
        Ok(())
    }

    fn collection_id_for_cpu(&self, cpu_id: usize) -> Result<u16, IrqError> {
        let collection = u16::try_from(cpu_id).map_err(|_| IrqError::InvalidCpu)?;
        self.collection_target(collection)?;
        Ok(collection)
    }

    fn default_collection_target(&self) -> Result<u64, IrqError> {
        self.collection_target(DEFAULT_COLLECTION_ID)
    }

    fn collection_target(&self, collection: u16) -> Result<u64, IrqError> {
        self.collection_targets
            .get(usize::from(collection))
            .copied()
            .ok_or(IrqError::InvalidCpu)
    }

    fn set_property_enabled(&self, intid: u32, enabled: bool) -> Result<(), IrqError> {
        let offset = intid
            .checked_sub(LPI_INTID_BASE)
            .ok_or(IrqError::InvalidIrq)? as usize;
        if intid >= LPI_LIMIT {
            return Err(IrqError::InvalidIrq);
        }
        let state = gic_lpis();
        let table = &state.tables().ok_or(IrqError::InvalidIrq)?.property;
        let value = LPI_DEFAULT_PRIORITY | u8::from(enabled);
        // SAFETY: the shared GIC lock protects the checked property byte
        // until its update has been cleaned to the point of coherency.
        unsafe { table.ptr().as_ptr().add(offset).write_volatile(value) };
        table.clean_range(offset, 1);
        Ok(())
    }
}

impl rdif_msi::DriverGeneric for GicItsProvider {
    fn name(&self) -> &str {
        "gic-v3-its"
    }
}

impl Interface for GicItsProvider {
    fn allocate_vectors(&mut self, request: &MsiRequest) -> Result<Vec<MsiVector>, IrqError> {
        let count = request.vector_count;
        if count == 0 {
            return Err(IrqError::InvalidIrq);
        }
        let device = request.device;
        let next_event = self
            .devices
            .get(&device.0)
            .map(|state| state.next_event)
            .unwrap_or(0);
        let required_events = next_event
            .checked_add(u32::from(count))
            .ok_or(IrqError::NoMemory)?;
        self.ensure_device(device, required_events)?;

        let first = gic_lpis().reserve(count).ok_or(IrqError::NoMemory)?;
        let mut vectors = Vec::with_capacity(usize::from(count));
        for index in 0..count {
            let state = self
                .devices
                .get_mut(&device.0)
                .ok_or(IrqError::InvalidIrq)?;
            let event = MsiEventId(state.next_event);
            state.next_event += 1;
            let lpi = first + u32::from(index);
            self.set_property_enabled(lpi, false)?;
            self.send_command(ItsCommand::mapti(
                device.0,
                event.0,
                lpi,
                DEFAULT_COLLECTION_ID,
            ))?;
            let parent_irq = IrqId::new(self.gic_domain, HwIrq(lpi));
            let leaf_irq = IrqId::new(self.msix_domain, HwIrq(lpi - LPI_INTID_BASE));
            crate::irq::map_irq_route(parent_irq, leaf_irq)?;
            self.lpis.insert(
                lpi,
                LpiRoute {
                    device,
                    event,
                    leaf_irq,
                    collection: DEFAULT_COLLECTION_ID,
                },
            );
            lpi_owners().insert(lpi, self.owner);
            vectors.push(MsiVector::with_parent(
                MsiVectorIndex(index),
                event,
                leaf_irq,
                parent_irq,
            ));
        }
        self.send_command(ItsCommand::sync(self.default_collection_target()?))?;
        Ok(vectors)
    }

    fn compose_message(&self, vector: &MsiVector) -> Result<MsiMessage, IrqError> {
        Ok(MsiMessage::new(
            self.its.translater_address(),
            vector.event.0,
        ))
    }

    fn set_vector_enabled(&mut self, vector: &MsiVector, enabled: bool) -> Result<(), IrqError> {
        self.set_lpi_enabled_by_intid(vector.parent_irq.hwirq.0, enabled)
    }

    fn set_vector_affinity(
        &mut self,
        vector: &MsiVector,
        affinity: irq_framework::IrqAffinity,
    ) -> Result<(), IrqError> {
        let collection = match affinity {
            irq_framework::IrqAffinity::Any => DEFAULT_COLLECTION_ID,
            irq_framework::IrqAffinity::Fixed(cpu_id) => self.collection_id_for_cpu(cpu_id.0)?,
        };
        self.move_lpi_to_collection(vector.parent_irq.hwirq.0, collection)
    }

    fn free_vectors(&mut self, allocation: MsiAllocation) -> Result<(), IrqError> {
        for vector in allocation.vectors() {
            let intid = vector.parent_irq.hwirq.0;
            let route = *self.lpis.get(&intid).ok_or(IrqError::InvalidIrq)?;
            if route.leaf_irq != vector.irq {
                return Err(IrqError::InvalidIrq);
            }
            self.set_lpi_enabled_by_intid(intid, false)?;
            crate::irq::unmap_irq_route(vector.parent_irq, vector.irq)?;
            self.lpis.remove(&intid);
            lpi_owners().remove(&intid);
        }
        Ok(())
    }
}

struct ItsDevice {
    _itt: AlignedMemory,
    event_capacity: u32,
    next_event: u32,
}

#[derive(Clone, Copy)]
struct LpiRoute {
    device: MsiDeviceId,
    event: MsiEventId,
    leaf_irq: IrqId,
    collection: u16,
}

struct CommandQueue {
    mem: AlignedMemory,
    entries: usize,
    write_index: usize,
}

impl CommandQueue {
    fn new(entries: usize) -> Option<Self> {
        let mem = AlignedMemory::new(
            entries.checked_mul(core::mem::size_of::<ItsCommand>())?,
            4096,
        )?;
        Some(Self {
            mem,
            entries,
            write_index: 0,
        })
    }

    fn bytes(&self) -> usize {
        self.mem.len()
    }

    fn phys(&self) -> u64 {
        self.mem.phys()
    }

    fn push(&mut self, its: &Its, command: ItsCommand) -> Result<(), IrqError> {
        let next = (self.write_index + 1) % self.entries;
        let next_offset = next * core::mem::size_of::<ItsCommand>();
        let mut retries = 0;
        while its.creadr_offset() == next_offset {
            retries += 1;
            if retries > 1_000_000 {
                return Err(IrqError::Timeout);
            }
            core::hint::spin_loop();
        }

        let offset = self.write_index * core::mem::size_of::<ItsCommand>();
        unsafe {
            self.mem
                .ptr()
                .as_ptr()
                .add(offset)
                .cast::<ItsCommand>()
                .write_volatile(command);
        }
        self.mem
            .clean_range(offset, core::mem::size_of::<ItsCommand>());
        self.write_index = next;
        its.write_cwriter(next_offset);

        retries = 0;
        while its.creadr_offset() != next_offset {
            retries += 1;
            if retries > 1_000_000 {
                return Err(IrqError::Timeout);
            }
            core::hint::spin_loop();
        }
        Ok(())
    }
}

struct AlignedMemory {
    ptr: NonNull<u8>,
    len: usize,
    layout: Layout,
}

unsafe impl Send for AlignedMemory {}

impl AlignedMemory {
    fn new(len: usize, align: usize) -> Option<Self> {
        let len = len.max(1);
        let layout = Layout::from_size_align(len, align).ok()?;
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })?;
        Some(Self { ptr, len, layout })
    }

    fn ptr(&self) -> NonNull<u8> {
        self.ptr
    }

    fn len(&self) -> usize {
        self.len
    }

    fn phys(&self) -> u64 {
        someboot::mem::virt_to_phys(self.ptr.as_ptr()) as u64
    }

    fn fill(&self, value: u8) {
        unsafe { core::ptr::write_bytes(self.ptr.as_ptr(), value, self.len) };
    }

    fn clean(&self) {
        self.clean_range(0, self.len);
    }

    fn clean_range(&self, offset: usize, len: usize) {
        if offset >= self.len {
            return;
        }
        let len = len.min(self.len - offset);
        someboot::mem::dcache_range(
            DCacheOp::Clean,
            unsafe { self.ptr.as_ptr().add(offset) },
            len,
        );
    }
}

impl Drop for AlignedMemory {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

fn program_baser_table(
    its: &Its,
    table_type: ItsTableType,
    max_entries_log2: u8,
) -> Result<(), OnProbeError> {
    for index in 0..8 {
        if its.baser_type(index) != Some(table_type) {
            continue;
        }
        let entry_size = its.baser_entry_size(index).max(8);
        let entries = 1usize << usize::from(max_entries_log2);
        let bytes = entry_size
            .checked_mul(entries)
            .ok_or_else(|| OnProbeError::other("ITS BASER table size overflow"))?;
        let table = AlignedMemory::new(bytes, 4096)
            .ok_or_else(|| OnProbeError::other("failed to allocate ITS BASER table"))?;
        table.clean();
        its.program_baser(
            index,
            Its::baser_value(table_type, table.phys(), table.len(), entry_size),
        );
        core::mem::forget(table);
        return Ok(());
    }
    Err(OnProbeError::Unsupported(
        "required ITS BASER table is not implemented",
    ))
}

const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}
