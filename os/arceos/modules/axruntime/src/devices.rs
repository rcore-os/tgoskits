#[cfg(any(
    not(any(test, feature = "host-test")),
    feature = "display",
    feature = "input",
    feature = "vsock"
))]
use core::sync::atomic::{AtomicBool, Ordering};

// Binding is one-way during bootstrap. These runtimes cannot yet release DMA
// ownership, even if the device is idle when shutdown is requested.
#[cfg(any(
    not(any(test, feature = "host-test")),
    feature = "display",
    feature = "input",
    feature = "vsock"
))]
static UNSUPPORTED_BINDING: AtomicBool = AtomicBool::new(false);

#[cfg(any(
    not(any(test, feature = "host-test")),
    feature = "display",
    feature = "input",
    feature = "vsock"
))]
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
pub(crate) fn init_gpu() {
    if !rdrive::is_initialized() {
        ax_gpu::init_gpu(core::iter::empty::<ax_gpu::GpuRegistration>());
        return;
    }
    let mut devices = ax_driver::display::take_gpu_devices()
        .unwrap_or_else(|err| panic!("failed to open GPU devices: {err:?}"))
        .into_iter();
    if devices.len() != 0 {
        UNSUPPORTED_BINDING.store(true, Ordering::Release);
    }
    let active = devices.next().map(|device| adapt_gpu_device(device, true));
    let retained = devices.map(|device| adapt_gpu_device(device, false));
    ax_gpu::init_gpu(active.into_iter().chain(retained));
}

#[cfg(feature = "display")]
fn adapt_gpu_device(
    taken: ax_driver::display::TakenGpuDevice,
    resolve_irq: bool,
) -> ax_gpu::GpuRegistration {
    let device = match taken.device {
        ax_driver::display::RegisteredGpuDevice::GpuOnly(device) => {
            ax_gpu::ErasedGpuDevice::GpuOnly(device)
        }
        ax_driver::display::RegisteredGpuDevice::WithDisplay(device) => {
            ax_gpu::ErasedGpuDevice::WithDisplay(device)
        }
    };
    let irq = if resolve_irq {
        taken
            .irq
            .map(crate::irq::resolve_binding_irq)
            .transpose()
            .unwrap_or_else(|err| panic!("failed to resolve GPU IRQ: {err:?}"))
    } else {
        None
    };
    ax_gpu::GpuRegistration {
        device,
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
pub(crate) fn init_net() {
    register_unix_namespace();
    let config = parse_network_config();

    if !rdrive::is_initialized() {
        panic!("network initialization requires the platform device registry");
    }
    let devices = collect_net_devices();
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
fn collect_net_devices() -> alloc::vec::Vec<ax_net::NetworkDeviceInput> {
    let mut devices = alloc::vec::Vec::new();
    for device in rdrive::get_list::<ax_driver::net::PlatformNetDevice>() {
        let taken = ax_driver::net::take_net_device(device)
            .unwrap_or_else(|error| panic!("failed to take network device: {error}"));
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
