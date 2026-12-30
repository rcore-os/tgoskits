#[cfg(any(
    not(any(test, feature = "host-test")),
    feature = "display",
    feature = "input",
    feature = "vsock"
))]
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "display")]
use ax_plat::boot::FirmwareScanout;

// Binding is one-way during bootstrap. These runtimes cannot yet release DMA
// ownership, even if the device is idle when shutdown is requested.
#[cfg(any(
    not(any(test, feature = "host-test")),
    feature = "display",
    feature = "input",
    feature = "vsock"
))]
static UNSUPPORTED_BINDING: AtomicBool = AtomicBool::new(false);

#[cfg(not(any(test, feature = "host-test")))]
pub(crate) fn supports_shutdown() -> bool {
    !UNSUPPORTED_BINDING.load(Ordering::Acquire)
}

pub(crate) fn probe_all_devices() {
    info!("Probe platform devices...");
    if !rdrive::is_initialized() {
        warn!("rdrive is not initialized; skip platform device probe");
        return;
    }
    rdrive::probe_all(false)
        .unwrap_or_else(|err| panic!("failed to probe platform devices: {err:?}"));
}

#[cfg(feature = "display")]
pub(crate) fn inherit_display(resource: &FirmwareScanout) -> bool {
    if cfg!(feature = "hv") && !cfg!(feature = "host-firmware") {
        return false;
    }
    let Some(end) = resource.physical.checked_add(resource.layout.len_bytes()) else {
        return false;
    };
    ax_driver::display::inherit_display(resource.physical..end);
    true
}

#[cfg(feature = "display")]
pub(crate) fn init_gpu(
    inherited: Option<FirmwareScanout>,
    paint: Option<&mut dyn FnMut(&mut ax_graphics::BootPixels<'_>)>,
) -> Option<ax_graphics::BootWriter> {
    let boot_display = if cfg!(feature = "uspace") {
        ax_graphics::BootDisplay::NativeMappable
    } else {
        ax_graphics::BootDisplay::Native
    };
    let devices = if rdrive::is_initialized() {
        ax_driver::display::take_gpu_devices()
            .unwrap_or_else(|err| panic!("failed to open GPU devices: {err:?}"))
    } else {
        alloc::vec::Vec::new()
    };
    if devices.is_empty()
        && let Some(resource) = inherited
    {
        let Some(base) = firmware_mapping(&resource) else {
            warn!("Boot display: firmware mapping unavailable");
            return None;
        };
        if ax_driver::display::claim_firmware_display() {
            // SAFETY: the platform reserved the physical interval. All early stores
            // have ended, no destructive probe was admitted, and the verified
            // direct mapping is permanent. Host firmware excludes passthrough.
            return unsafe {
                ax_graphics::init_firmware_display(base, resource.layout, resource.device, paint)
            }
            .unwrap_or_else(|error| {
                warn!("Boot display registration failed: {error}");
                None
            });
        }
        warn!("Boot display: native probe invalidated the firmware output");
    }
    if !devices.is_empty() {
        UNSUPPORTED_BINDING.store(true, Ordering::Release);
    }
    ax_graphics::init_gpu_with_frame(
        devices.into_iter().map(adapt_gpu_device),
        boot_display,
        paint,
    )
}

#[cfg(feature = "display")]
fn adapt_gpu_device(taken: ax_driver::display::TakenGpuDevice) -> ax_graphics::GpuRegistration {
    let irq = taken
        .irq
        .map(crate::irq::resolve_binding_irq)
        .transpose()
        .unwrap_or_else(|err| panic!("failed to resolve GPU IRQ: {err:?}"));
    ax_graphics::GpuRegistration {
        device: taken.device,
        dma: taken.dma,
        irq,
    }
}

#[cfg(feature = "input")]
pub(crate) fn init_input() {
    if !rdrive::is_initialized() {
        ax_input::init_input(core::iter::empty::<ax_input::ErasedInputDevice>());
        return;
    }
    let devices = ax_driver::input::take_input_devices()
        .unwrap_or_else(|err| panic!("failed to open input devices: {err:?}"))
        .into_iter()
        .map(adapt_input_device);
    ax_input::init_input(devices);
}

#[cfg(feature = "input")]
fn adapt_input_device(taken: ax_driver::input::TakenInputDevice) -> ax_input::ErasedInputDevice {
    UNSUPPORTED_BINDING.store(true, Ordering::Release);
    let name = alloc::string::String::from(taken.device.name());
    let irq = resolve_input_irq(&name, taken.irq)
        .unwrap_or_else(|err| panic!("failed to resolve input IRQ for {name}: {err:?}"));
    ax_input::ErasedInputDevice::new(ax_input::rdif::RdifInputDevice::new_with_irq(
        taken.device,
        irq,
    ))
}

#[cfg(feature = "input")]
fn resolve_input_irq(
    _name: &str,
    irq: Option<ax_driver::BindingIrq>,
) -> Result<Option<irq_framework::IrqId>, irq_framework::IrqError> {
    irq.map(crate::irq::resolve_binding_irq).transpose()
}

#[cfg(feature = "net")]
pub(crate) fn init_net(extra: Option<ax_driver::net::TakenNetDevice>) {
    register_unix_namespace();
    let config = parse_network_config();

    if !rdrive::is_initialized() {
        panic!("network initialization requires the platform device registry");
    }
    let devices = collect_net_devices(extra);
    let active_cpus = crate::task::sched::active_cpu_set()
        .expect("network initialization requires an online scheduler CPU");
    let (runtime, ports) =
        ax_net::NetworkRuntimeBuilder::new(devices, &crate::irq::NET_IRQ_REGISTRAR, active_cpus)
            .build()
            .unwrap_or_else(|error| panic!("failed to initialize network queue runtime: {error}"));
    ax_net::init_network(runtime, ports, config);
}

#[cfg(all(feature = "net", feature = "fs"))]
fn register_unix_namespace() {
    ax_net::unix::register_unix_namespace(crate::unix_ns::AxFsUnixNamespace);
}

#[cfg(all(feature = "net", not(feature = "fs")))]
fn register_unix_namespace() {
    // Path-based Unix sockets require filesystem namespace support.
}

#[cfg(feature = "net")]
fn parse_network_config() -> ax_net::NetworkConfig {
    ax_net::NetworkConfig::default()
}

#[cfg(feature = "net")]
fn collect_net_devices(
    extra: Option<ax_driver::net::TakenNetDevice>,
) -> alloc::vec::Vec<ax_net::NetworkDeviceInput> {
    let mut devices = alloc::vec::Vec::new();
    let platform = rdrive::get_list::<ax_driver::net::PlatformNetDevice>()
        .into_iter()
        .map(|device| {
            ax_driver::net::take_net_device(device)
                .unwrap_or_else(|error| panic!("failed to take network device: {error}"))
        });
    for taken in platform.chain(extra) {
        let name = alloc::string::String::from(taken.name);
        let prepared = rd_net::prepare_device(taken.prepared_device, taken.dma)
            .unwrap_or_else(|error| panic!("failed to prepare network device {name}: {error}"));
        let mut irq_sources = alloc::vec::Vec::with_capacity(taken.irq_sources.len());
        for source in taken.irq_sources {
            let source_id = u16::try_from(source.source_id).unwrap_or_else(|_| {
                panic!(
                    "network device {name} IRQ source {} exceeds the source-id width",
                    source.source_id
                )
            });
            let irq = crate::irq::resolve_binding_irq(source.irq).unwrap_or_else(|error| {
                panic!("failed to resolve network device {name} IRQ source {source_id}: {error:?}")
            });
            irq_sources.push(ax_net::ResolvedNetIrqSource {
                source_id: rd_net::NetIrqSourceId::new(source_id),
                irq,
            });
        }
        devices.push(ax_net::NetworkDeviceInput {
            name,
            device: prepared,
            irq_sources,
            tx_queue_discipline: ax_net::TxQueueDiscipline::Fifo {
                max_frames: core::num::NonZeroUsize::new(64).unwrap(),
            },
        });
    }
    devices
}

#[cfg(feature = "vsock")]
pub(crate) fn init_vsock() {
    if !rdrive::is_initialized() {
        panic!("vsock initialization requires the platform device registry");
    }
    let devices = ax_driver::vsock::take_vsock_devices()
        .unwrap_or_else(|err| panic!("failed to open vsock devices: {err:?}"));
    if !devices.is_empty() {
        UNSUPPORTED_BINDING.store(true, Ordering::Release);
    }
    let mut inputs = alloc::vec::Vec::with_capacity(devices.len());
    for device in devices {
        let irq = crate::irq::resolve_binding_irq(device.irq).unwrap_or_else(|error| {
            panic!(
                "failed to resolve vsock device {} IRQ binding: {error:?}",
                device.name
            )
        });
        inputs.push(ax_net::VsockDeviceInput {
            name: device.name,
            device: device.device,
            irq,
            endpoints: device.endpoints,
        });
    }
    let active_cpus = crate::task::sched::active_cpu_set()
        .expect("vsock initialization requires an online scheduler CPU");
    ax_net::init_vsock(inputs, &crate::irq::NET_IRQ_REGISTRAR, active_cpus)
        .unwrap_or_else(|error| panic!("failed to initialize vsock IRQ runtime: {error}"));
}

#[cfg(feature = "display")]
fn firmware_mapping(resource: &FirmwareScanout) -> Option<ax_memory_addr::VirtAddr> {
    use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr};
    use ax_plat::{arch::paging::MappingFlags, mem::phys_to_virt};

    let phys = PhysAddr::from_usize(resource.physical);
    let first_page = phys.align_down_4k().as_usize();
    let first_va = phys_to_virt(first_page.into());
    let base = phys_to_virt(phys);
    let end = resource.physical.checked_add(resource.layout.len_bytes())?;
    base.as_usize().checked_add(resource.layout.len_bytes())?;
    if first_va
        .as_usize()
        .checked_add(resource.physical - first_page)?
        != base.as_usize()
    {
        return None;
    }
    let space = ax_mm::kernel_aspace().lock_irqsave();
    for address in (first_page..end).step_by(PAGE_SIZE_4K) {
        let page = PhysAddr::from_usize(address);
        let va = phys_to_virt(page);
        if va.as_usize() != first_va.as_usize().checked_add(address - first_page)?
            || !space.contains_range(va, PAGE_SIZE_4K)
            || space.translate(va).ok()? != page
        {
            return None;
        }
        let flags = space.mapping_flags(va).ok()?;
        if !flags.contains(MappingFlags::WRITE)
            || flags.intersects(MappingFlags::DEVICE | MappingFlags::UNCACHED) != resource.device
        {
            return None;
        }
    }
    Some(base)
}
