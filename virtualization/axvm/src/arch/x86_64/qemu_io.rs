//! QEMU Q35 test machine: map the xHCI, E1000 and optional AHCI BARs and translate DMA.
//! Dedicated outer VM only. The outer OVMF assigns the host BARs before AxVisor.

use std::{
    boxed::Box,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering, fence},
    },
    time::Duration,
};

use axdevice::*;
use axdevice_base::*;
use axvm_types::HostVirtAddr;
use axvmconfig::VirtualDeviceRequest;
use mmio_api::Mmio;

use super::X86TimerHandle;
use crate::{
    AxVmError, AxVmResult, ConfiguredDeviceCatalog, ConfiguredDeviceError,
    ConfiguredModelRegistration, DeviceInstantiationContext,
    config::AxVMConfig,
    guest_memory::MappingLease,
    host::{HostTime, HostTimer, HostTimerAction, default_host, paging::virt_to_phys},
    sync::MutexExt,
};

pub(super) fn requested(config: &AxVMConfig) -> bool {
    config
        .virtual_device_requests()
        .iter()
        .any(|device| PERIPHERALS.iter().any(|p| device.model == p.name))
}

impl super::X86_64Arch {
    pub(crate) fn register_qemu_io(
        catalog: &mut ConfiguredDeviceCatalog,
    ) -> Result<(), ConfiguredDeviceError> {
        for device in PERIPHERALS {
            catalog.register(
                module_path!(),
                ConfiguredModelRegistration {
                    model: device.name,
                    create,
                },
            )?;
        }
        Ok(())
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {}

fn create(
    id: DeviceNodeId,
    request: &VirtualDeviceRequest,
    context: &DeviceInstantiationContext,
) -> Result<DeviceNodeSpec, ConfiguredDeviceError> {
    let invalid = |detail| ConfiguredDeviceError::InvalidOptions {
        device: request.id.clone(),
        model: request.model.clone(),
        detail,
    };
    request
        .deserialize_options::<Options>()
        .map_err(|e| invalid(e.to_string()))?;
    let mut device = PERIPHERALS
        .into_iter()
        .find(|p| request.model == p.name)
        .ok_or_else(|| invalid("unknown Q35 peripheral".into()))?;
    let controller = context
        .default_wired_controller_node()
        .ok_or_else(|| invalid("missing IOAPIC".into()))?;
    device.host = Some(
        context
            .default_pci_host_key()
            .cloned()
            .ok_or_else(|| invalid("missing PCI host".into()))?,
    );
    Ok(DeviceNodeSpec::virtual_device(id, Arc::new(device)).with_dependency(controller.clone()))
}

#[derive(Clone)]
struct Peripheral {
    host: Option<PciHostKey>,
    name: &'static str,
    slot: u8,
    id: u32,
    class: PciClass,
    size: usize,
}

const SATA: Peripheral = Peripheral {
    host: None,
    name: "qemu-ahci",
    slot: 6,
    id: 0x29228086,
    class: PciClass::new(1, 6, 1),
    size: 0x1000,
};

const PERIPHERALS: [Peripheral; 3] = [USB, NIC, SATA];

pub(super) fn has_sata(config: &AxVMConfig) -> bool {
    config
        .virtual_device_requests()
        .iter()
        .any(|device| device.model == SATA.name)
}

const USB: Peripheral = Peripheral {
    host: None,
    name: "qemu-xhci",
    slot: 4,
    id: 0x01941033,
    class: PciClass::new(0x0c, 3, 0x30),
    size: 0x4000,
};
const NIC: Peripheral = Peripheral {
    host: None,
    name: "qemu-e1000",
    slot: 5,
    id: 0x100e8086,
    class: PciClass::new(2, 0, 0),
    size: 0x20000,
};

fn map(base: usize, size: usize) -> DeviceManagerResult<Mmio> {
    axklib::mmio::ioremap(base.into(), size).map_err(|e| DeviceManagerError::ResourceNotFound {
        operation: "map Q35 device",
        resource: std::format!("{base:#x}: {e}"),
    })
}

impl DeviceModel for Peripheral {
    fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
        let mut identity =
            PciEndpointIdentity::new(self.id as u16, (self.id >> 16) as u16, self.class)
                .with_revision(if self.slot == NIC.slot { 3 } else { 0 })
                .with_subsystem_ids(0x1af4, 0x1100);
        let mut requirements = DeviceRequirements::new();
        if self.slot == NIC.slot {
            identity = identity.with_fixed_io_bar(PciBarIndex::new(1)?, 0x6000, 64)?;
            requirements = requirements.with_pio(
                ResourceSlot::new("io")?,
                64,
                64,
                ResourceRequest::Fixed(0x6000),
            )?;
        }
        let function = PciFunctionRequirement::new(
            self.host
                .clone()
                .ok_or_else(|| DeviceManagerError::InvalidConfig {
                    operation: "bind PCI host",
                    detail: self.name.into(),
                })?,
            identity,
        )
        .with_bdf(ResourceRequest::Fixed(PciBdf::new(
            PciSegment::new(0),
            0,
            self.slot,
            0,
        )?))
        .with_bar(PciMemoryBar::new(
            PciBarIndex::new(self.memory_bar())?,
            self.size as u64,
        )?)?
        .with_intx(PciIntxRequirement::new(
            PciIntxPin::A,
            ResourceSlot::new("intx")?,
        ))?;
        requirements.with_pci_function(function)
    }
    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::None
    }
    fn build(&self, context: &mut DeviceBuildContext<'_>) -> DeviceManagerResult<DeviceBundle> {
        let intx = context.irq(&ResourceSlot::new("intx")?)?;
        let config = self.ecam()?;
        let raw = config.read::<u32>(0x10 + 4 * usize::from(self.memory_bar()));
        let base = if self.slot == USB.slot {
            ((config.read::<u32>(0x14) as usize) << 32) | (raw as usize & !15)
        } else {
            raw as usize
        };
        if config.read::<u32>(0) != self.id
            || (self.slot == USB.slot && (base != 0x7000000000 || raw & 15 != 4))
            || (self.slot == NIC.slot && base != 0x81000000)
            || (self.slot == SATA.slot && base != 0x81031000)
        {
            return Err(DeviceManagerError::InvalidConfig {
                operation: "bind Q35 device",
                detail: self.name.into(),
            });
        }
        let mut bundle = DeviceBundle::new();
        if self.slot == USB.slot {
            bundle.provide_service::<DmaKey>(Arc::new(OnceLock::new()))?;
        }
        if self.slot == NIC.slot {
            let (base, length) = context.pio(&ResourceSlot::new("io")?)?;
            if config.read::<u32>(0x14) != u32::from(base) | 1 {
                return Err(DeviceManagerError::InvalidConfig {
                    operation: "bind E1000 port BAR",
                    detail: self.name.into(),
                });
            }
            bundle.add_device(Arc::new(
                super::port::HostPortPassthrough::new(base, length).map_err(|e| {
                    DeviceManagerError::InvalidConfig {
                        operation: "bind E1000 PIO",
                        detail: e.to_string(),
                    }
                })?,
            ));
        }
        let endpoint = Arc::new(Endpoint {
            device: self.clone(),
            intx,
            config: Arc::new(config),
            timer: Mutex::new(None),
            base: base as u64,
            owner: context.node_id(),
            remap: context
                .stage2_remap()
                .ok_or_else(|| DeviceManagerError::InvalidConfig {
                    operation: "bind Q35 BAR",
                    detail: "missing stage-2 update port".into(),
                })?,
            state: Mutex::new(BarState::default()),
        });
        bundle.add_pci_function(endpoint.clone())?;
        bundle.add_lifecycle(endpoint);
        Ok(bundle)
    }
}

impl Peripheral {
    fn memory_bar(&self) -> u8 {
        if self.slot == SATA.slot { 5 } else { 0 }
    }

    fn ecam(&self) -> DeviceManagerResult<Mmio> {
        map(0xe0000000 + (usize::from(self.slot) << 15), 4096)
    }
}

struct Endpoint {
    intx: IrqLine,
    config: Arc<Mmio>,
    timer: Mutex<Option<X86TimerHandle>>,
    device: Peripheral,
    base: u64,
    owner: DeviceNodeId,
    remap: Arc<dyn Stage2Remap>,
    state: Mutex<BarState>,
}

impl Device for Endpoint {
    fn name(&self) -> &str {
        self.device.name
    }
    fn resources(&self) -> &[Resource] {
        &[]
    }
    fn read(&self, access: &DeviceAccess, _: &mut dyn DeviceContext) -> DeviceResult<u64> {
        Err(DeviceError::OutOfRange {
            addr: access.address(),
        })
    }
    fn write(&self, access: &DeviceAccess, _: u64, _: &mut dyn DeviceContext) -> DeviceResult {
        Err(DeviceError::OutOfRange {
            addr: access.address(),
        })
    }
}

#[derive(Clone, Copy, Default)]
struct BarState {
    gpa: Option<u64>,
    bar_revision: Option<PciBarRevision>,
    command: Option<PciCommandState>,
    mapping: Option<DirectMapping>,
}

impl Endpoint {
    fn update(&self, change: impl FnOnce(&mut BarState)) -> DeviceResult {
        let mut state = self.state.lock_unpoisoned();
        let mut next = *state;
        change(&mut next);
        next.mapping = next
            .gpa
            .filter(|_| next.command.is_some_and(|c| c.memory_space_enable()))
            .map(|gpa| {
                DirectMapping::new(
                    gpa,
                    self.base,
                    self.device.size as u64,
                    true,
                    self.device.name,
                )
                .map(|m| m.with_uncached(true))
            })
            .transpose()?;
        if next.mapping != state.mapping {
            let revoke = state.mapping.map(|m| GpaRange::new(m.gpa_base(), m.size()));
            self.remap
                .update(&self.owner, revoke.as_slice(), next.mapping.as_slice())?;
        }
        *state = next;
        Ok(())
    }

    fn arm(&self) -> DeviceResult {
        let mut timer = self.timer.lock_unpoisoned();
        if timer.is_some() {
            return Ok(());
        }
        self.config.write(4, 7u16);
        let irq = self.intx.clone();
        let config = self.config.clone();
        let period = Duration::from_millis(2);
        *timer = Some(
            default_host()
                .register_restartable_timer(
                    default_host().monotonic_time() + period,
                    Box::new(move |now| {
                        if config.read::<u16>(6) & 8 != 0 {
                            let _ = irq.assert();
                        } else {
                            let _ = irq.deassert();
                        }
                        HostTimerAction::Rearm(now + period)
                    }),
                )
                .map_err(|e| DeviceError::InvalidState {
                    operation: "arm PCI status timer",
                    detail: e.to_string(),
                })?,
        );
        Ok(())
    }
}
impl DeviceLifecycle for Endpoint {
    fn stop(&self) -> DeviceManagerResult {
        self.config.write(4, 0x402u16);
        let mut timer = self.timer.lock_unpoisoned();
        if let Some(handle) = *timer {
            default_host().cancel_timer_and_wait(handle).map_err(|e| {
                DeviceManagerError::InvalidState {
                    operation: "cancel PCI status timer",
                    detail: e.to_string(),
                }
            })?;
            *timer = None;
        }
        Ok(())
    }
    fn suspend(&self) -> DeviceManagerResult {
        DeviceLifecycle::stop(self)
    }
    fn reset(&self) -> DeviceManagerResult {
        DeviceLifecycle::stop(self)
    }
    fn resume(&self) -> DeviceManagerResult {
        self.config.write(4, 7u16);
        self.arm()?;
        Ok(())
    }
}
impl PciFunction for Endpoint {
    fn requires_delayed_config_commit(&self) -> bool {
        true
    }
    fn command_changed(
        &self,
        command: PciCommandState,
        _: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        if command.memory_space_enable() {
            self.arm()?;
        }
        self.update(|state| {
            if state
                .command
                .is_none_or(|old| old.revision() < command.revision())
            {
                state.command = Some(command);
            }
        })
    }
    fn notify_bar_assignment(&self, bars: &[BarAssignment]) -> DeviceResult {
        let bar = bars
            .iter()
            .find(|b| b.bar().value() == self.device.memory_bar())
            .ok_or_else(|| DeviceError::InvalidState {
                operation: "bind Q35 BAR",
                detail: "missing memory BAR".into(),
            })?;
        self.update(|s| s.gpa = Some(bar.gpa()))
    }
    fn notify_bar_relocated(
        &self,
        _: PciBarIndex,
        gpa: u64,
        revision: PciBarRevision,
    ) -> DeviceResult {
        self.update(|s| {
            if s.bar_revision.is_none_or(|r| revision > r) {
                s.bar_revision = Some(revision);
                s.gpa = Some(gpa);
            }
        })
    }
    fn direct_mappings(&self) -> Vec<DirectMapping> {
        self.state.lock_unpoisoned().mapping.into_iter().collect()
    }
    fn read_bar(&self, access: PciBarAccess, _: &mut dyn PciEndpointContext) -> DeviceResult<u64> {
        Err(DeviceError::OutOfRange {
            addr: access.offset(),
        })
    }
    fn write_bar(
        &self,
        access: PciBarAccess,
        _: u64,
        _: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        Err(DeviceError::OutOfRange {
            addr: access.offset(),
        })
    }
}

pub(super) struct DmaKey;
impl ServiceKey for DmaKey {
    type Service = OnceLock<Domain>;
    const NAME: &'static str = "q35-dma";
    const CARDINALITY: ServiceCardinality = ServiceCardinality::Single;
}

#[repr(align(4096))]
struct Page([u64; 512]);
impl Page {
    fn address(&self) -> u64 {
        virt_to_phys(HostVirtAddr::from_usize(self as *const Self as usize)).as_usize() as u64
    }
}

// Q35 has one VT-d root shared by all bus-zero devices. Claim it before
// constructing either endpoint and release it only after DMA is quiescent.
static CLAIMED: AtomicBool = AtomicBool::new(false);
pub(super) struct Claim;

impl Claim {
    pub(super) fn acquire() -> AxVmResult<Self> {
        if !matches!(
            raw_cpuid::CpuId::new()
                .get_hypervisor_info()
                .map(|info| info.identify()),
            Some(raw_cpuid::Hypervisor::KVM)
        ) {
            return Err(AxVmError::invalid_config("Q35 I/O requires QEMU/KVM"));
        }
        CLAIMED
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| AxVmError::invalid_config("Q35 I/O already assigned"))?;
        Ok(Self)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        CLAIMED.store(false, Ordering::Release);
    }
}

pub(super) struct Domain {
    iommu: Mmio,
    pci: Vec<Mmio>,
    _ram: MappingLease,
    _tables: [Box<Page>; 5],
    _claim: Claim,
}

const TE: u32 = 1 << 31;
const SRTP: u32 = 1 << 30;
const GCMD: usize = 0x18;
const GSTS: usize = 0x1c;

pub(super) fn install(
    claim: Claim,
    sata: bool,
    service: &OnceLock<Domain>,
    leases: &[MappingLease],
) -> AxVmResult {
    let ram = leases
        .first()
        .filter(|l| {
            l.range.start.as_usize() == 0
                && l.range.length == 0x80000000
                && l.host.as_usize().is_multiple_of(0x200000)
        })
        .ok_or_else(|| AxVmError::invalid_config("Q35 DMA requires 2 GiB contiguous RAM"))?;
    let iommu = map(0xfed90000, 4096)?;
    if iommu.read::<u32>(0) != 0x10 || iommu.read::<u32>(GSTS) & TE != 0 {
        return Err(AxVmError::invalid_config("expected idle QEMU VT-d"));
    }
    let mut pci = Vec::with_capacity(PERIPHERALS.len());
    let mut tables: [Box<Page>; 5] = core::array::from_fn(|_| Box::new(Page([0; 512])));
    // Legacy root, bus-zero contexts, 39-bit second-level walk, two directories.
    tables[0].0[0] = tables[1].address() | 1;
    for device in PERIPHERALS {
        if device.slot == SATA.slot && !sata {
            continue;
        }
        pci.push(device.ecam()?);
        let entry = usize::from(device.slot) * 16;
        tables[1].0[entry] = tables[2].address() | 1;
        tables[1].0[entry + 1] = 0x101;
    }
    // Keep the outer Q35 SATA controller (00:1f.2) in the host address space.
    tables[1].0[500] = 9;
    tables[1].0[501] = 1;
    for i in 0..2 {
        tables[2].0[i] = tables[3 + i].address() | 3;
        for (j, entry) in tables[3 + i].0.iter_mut().enumerate() {
            *entry = (ram.host.as_usize() + ((i * 512 + j) << 21)) as u64 | 0x83;
        }
    }
    for config in &pci {
        config.write(4, 0x402u16);
    }
    fence(Ordering::SeqCst);
    iommu.write(0x20, tables[0].address());
    iommu.write(GCMD, SRTP);
    if iommu.read::<u32>(GSTS) & SRTP == 0 {
        return Err(AxVmError::invalid_config("QEMU VT-d root rejected"));
    }
    iommu.write(GCMD, TE);
    if iommu.read::<u32>(GSTS) & TE == 0 {
        return Err(AxVmError::invalid_config("QEMU VT-d disabled"));
    }
    for config in &pci {
        config.write(4, 7u16);
    }
    service
        .set(Domain {
            iommu,
            pci,
            _ram: ram.clone(),
            _tables: tables,
            _claim: claim,
        })
        .map_err(|_| AxVmError::invalid_config("Q35 DMA already active"))?;
    info!("Q35 VT-d enabled for USB and Ethernet, AHCI={sata}");
    Ok(())
}

impl Drop for Domain {
    fn drop(&mut self) {
        for config in &self.pci {
            config.write(4, 0x402u16);
        }
        self.iommu.write(GCMD, 0u32);
    }
}
