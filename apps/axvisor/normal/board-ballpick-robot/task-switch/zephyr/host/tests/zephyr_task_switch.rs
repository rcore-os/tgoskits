//! BallPick-Robot interactive Zephyr task-switch board test.

#![cfg_attr(target_os = "none", no_std)]
#![no_main]

use std::{
    collections::VecDeque,
    fs,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use ax_driver as _;
use ax_runtime::console::{self, RxItem};
use ax_std::os::arceos::api::task::{AxCpuMask, ax_set_current_affinity};
use ax_sync::RawSpinLock;
use axvm::{
    AxVmError, AxVmResult, ConfiguredDeviceCatalog, GuestPhysAddr, RtPriority, SchedulePolicy,
    SerialBackend, SerialBackendFactory, StopReason, VmCreatePlan, VmHandle, VmManager,
    boot::{BootImageProvider, boot_firmware_load_gpa, guest_boot_policy, prepare_guest_boot},
    config::{AxVCpuConfig, AxVMConfig, AxVMConfigParams, PhysCpuList, VMImageConfig},
};
use axvmconfig::{GuestConfig, HostDeviceAssignment};

const GUEST_CONFIG: &str = "/guest/builtin/configs/vm-1.toml";
const RX_CAPACITY: usize = 4096;
const TX_CAPACITY: usize = 64 * 1024;
const POLL: Duration = Duration::from_millis(1);
const TIMEOUT: Duration = Duration::from_secs(900);

#[unsafe(no_mangle)]
fn main() {
    let summary = axtest::init()
        .with_filter(&[env!("CARGO_CRATE_NAME")])
        .set_printer(|args| ax_std::print!("{args}"))
        .run_tests();
    if summary.passed != 1 || summary.failed != 0 {
        panic!("AXTEST_SUITE_FAIL expected one passing Zephyr test");
    }
    println!("AXTEST_SUITE_OK");
    ax_std::os::arceos::api::sys::ax_terminate();
}

#[axtest::axtest]
fn run_task_switch() -> axtest::AxTestResult {
    match run() {
        Ok(()) => axtest::AxTestResult::Ok,
        Err(error) => {
            println!("ZEPHYR_TASK_SWITCH_HOST_FAILED {error:#}");
            axtest::AxTestResult::Failed
        }
    }
}

fn run() -> Result<()> {
    ax_set_current_affinity(AxCpuMask::one_shot(0)).context("pin console task to CPU 0")?;
    axvisor::builtin::prepare_root().context("mount the board filesystem with Zephyr images")?;
    axvm::boot::init_guest_boot_resources();

    let bridge = Arc::new(Bridge::new());
    let policy = SchedulePolicy::fifo(RtPriority::new(80)?);
    let plan = prepare_vm(policy, bridge.clone())?;
    let manager = VmManager::new().context("enable host virtualization")?;
    let result = (|| {
        let vm = manager.create(plan)?.wait().context("create Zephyr")?;
        axvm::host::shutdown_filesystems().context("release filesystem for passthrough")?;
        axvm::host::prepare_block_passthrough_device();
        vm.start()?.wait().context("start Zephyr")?;
        let snapshot = vm.snapshot();
        ensure!(
            snapshot.vcpu.len() == 1 && snapshot.vcpu[0].host_base_policy == Some(policy),
            "Zephyr vCPU did not start with FIFO(80)"
        );
        println!("ZEPHYR_TASK_SWITCH_HOST policy=fifo priority=80");
        relay_console(&vm, &bridge)?;
        vm.stop(StopReason::Clean)?.wait().context("stop Zephyr")?;
        Ok(())
    })();
    manager
        .shutdown()
        .with_context(|| format!("release Zephyr VM after {result:?}"))?;
    result
}

struct Images;

impl BootImageProvider for Images {
    fn read_file(&self, path: &str) -> AxVmResult<Vec<u8>> {
        fs::read(path).map_err(|error| AxVmError::Boot {
            operation: "read predeployed Zephyr image",
            detail: format!("{path}: {error}"),
        })
    }
}

fn prepare_vm(policy: SchedulePolicy, bridge: Arc<Bridge>) -> Result<VmCreatePlan> {
    let guest = GuestConfig::from_toml(&fs::read_to_string(GUEST_CONFIG)?)
        .context("parse Zephyr VM configuration")?;
    let machine = axvm::machine::current_machine_profile(guest.base.cpu_num);
    let mut passthrough = guest.devices.unresolved_host_devices();
    if passthrough.is_empty()
        && let Some(path) = machine.default_passthrough_device_path
    {
        passthrough.push(HostDeviceAssignment {
            name: path.into(),
            ..Default::default()
        });
    }
    let mut catalog = ConfiguredDeviceCatalog::new();
    axvm::machine::register_devices(&mut catalog)?;
    let mut config = AxVMConfig::new(AxVMConfigParams {
        id: guest.base.id,
        name: guest.base.name.clone(),
        phys_cpu_ls: PhysCpuList::new(
            guest.base.cpu_num,
            guest.base.phys_cpu_ids.clone(),
            guest.base.phys_cpu_sets.clone(),
        ),
        cpu_config: AxVCpuConfig {
            bsp_entry: GuestPhysAddr::from(guest.kernel.entry_point),
            ap_entry: GuestPhysAddr::from(guest.kernel.entry_point),
        },
        image_config: VMImageConfig {
            kernel_load_gpa: GuestPhysAddr::from(guest.kernel.kernel_load_addr),
            loaded_from_filesystem: true,
            bios_load_gpa: boot_firmware_load_gpa(&guest),
            dtb_load_gpa: guest.kernel.dtb_load_addr.map(GuestPhysAddr::from),
            ramdisk: None,
        },
        pass_through_devices: passthrough,
        guest_profile: guest.base.guest_type,
        memory_regions: guest.kernel.memory_regions.clone(),
        serial_profile: Some(machine.serial),
        serial_backend_factory: Some(Arc::new(ConsoleFactory(bridge))),
        virtual_device_requests: guest.devices.virtual_device_requests().to_vec(),
        virtual_device_catalog: Arc::new(catalog),
        ..Default::default()
    });
    let boot =
        prepare_guest_boot(&mut config, guest, &Images).context("load Zephyr BIN and DTB")?;
    config.set_memory_regions(boot.config().kernel.memory_regions.clone());
    config.set_boot_policy(guest_boot_policy(boot.config(), &Images));
    Ok(VmCreatePlan {
        config,
        boot,
        images: Arc::new(Images),
        vcpu_schedule_policy: policy,
        cpu_freq_backend: None,
        native_power_reservation: None,
    })
}

#[derive(Debug)]
struct ConsoleFactory(Arc<Bridge>);

impl SerialBackendFactory for ConsoleFactory {
    fn create(&self) -> Arc<dyn SerialBackend> {
        self.0.clone()
    }
}

#[derive(Debug)]
struct Bridge(RawSpinLock<Queues>);

#[derive(Debug)]
struct Queues {
    to_guest: VecDeque<u8>,
    from_guest: Vec<u8>,
    overflow: bool,
}

impl Bridge {
    fn new() -> Self {
        Self(RawSpinLock::new_initialized(Queues {
            to_guest: VecDeque::with_capacity(RX_CAPACITY),
            from_guest: Vec::with_capacity(TX_CAPACITY),
            overflow: false,
        }))
    }
}

impl SerialBackend for Bridge {
    fn write(&self, bytes: &[u8]) {
        let mut queues = self.0.lock_irqsave();
        if bytes.len() > TX_CAPACITY - queues.from_guest.len() {
            queues.overflow = true;
        } else {
            queues.from_guest.extend_from_slice(bytes);
        }
    }

    fn read(&self, buffer: &mut [u8]) -> usize {
        let mut queues = self.0.lock_irqsave();
        let len = buffer.len().min(queues.to_guest.len());
        for byte in &mut buffer[..len] {
            *byte = queues.to_guest.pop_front().expect("length checked");
        }
        len
    }
}

fn relay_console(vm: &VmHandle, bridge: &Bridge) -> Result<()> {
    let input = console::take_input().context("open board console input")?;
    let output = console::output().context("open board console output")?;
    let mut rx = [RxItem::default(); 64];
    let mut tx = Vec::with_capacity(TX_CAPACITY);
    let mut line = Vec::new();
    let mut results = Results::default();
    let deadline = Instant::now() + TIMEOUT;

    while Instant::now() < deadline {
        let read = input.try_read(&mut rx);
        {
            let mut queues = bridge.0.lock_irqsave();
            if queues.overflow || read > RX_CAPACITY - queues.to_guest.len() {
                bail!("Zephyr console queue overflow");
            }
            for item in &rx[..read] {
                if let RxItem::Byte { byte, .. } = *item {
                    queues.to_guest.push_back(byte);
                }
            }
            tx.extend_from_slice(&queues.from_guest);
            queues.from_guest.clear();
        }
        if read != 0 {
            vm.notify_devices()?;
        }
        if !tx.is_empty() {
            output
                .write_all(&tx)
                .context("write Zephyr output to board console")?;
            for &byte in &tx {
                if byte == b'\n' {
                    let text = std::str::from_utf8(&line)
                        .unwrap_or_default()
                        .trim_end_matches('\r');
                    if results.observe(text)? {
                        output.drain().context("drain final Zephyr results")?;
                        return Ok(());
                    }
                    line.clear();
                } else {
                    ensure!(line.len() < 4096, "Zephyr console line too long");
                    line.push(byte);
                }
            }
            tx.clear();
        }
        let state = vm.snapshot();
        ensure!(
            state.last_failure.is_none(),
            "Zephyr fault: {:?}",
            state.last_failure
        );
        thread::sleep(POLL);
    }
    bail!("timed out waiting for Zephyr run_task_switch")
}

#[derive(Default)]
struct Results {
    gpio: bool,
    rounds: u64,
    peak: u64,
    pmu_sample: bool,
    timer_sample: bool,
    summary: bool,
}

impl Results {
    fn observe(&mut self, line: &str) -> Result<bool> {
        ensure!(
            !line.starts_with("BENCHER_MEASUREMENT_FAILED")
                && !line.starts_with("BENCHER_GPIO_FAILED")
                && !line.contains("ZEPHYR FATAL ERROR"),
            "{line}"
        );
        if line == "ZEPHYR_TASK_SWITCH_GPIO pin=GPIO3_A0 readback=high-low" {
            self.gpio = true;
        } else if line.starts_with("ZEPHYR_TASK_SWITCH_ROUND ") {
            let min = number(line, "min_cycles")?;
            let avg = number(line, "avg_cycles")?;
            let max = number(line, "max_cycles")?;
            ensure!(
                number(line, "index")? == self.rounds
                    && number(line, "switches")? == 100_000_000
                    && min > 0
                    && min <= avg
                    && avg <= max,
                "invalid Zephyr round: {line}"
            );
            self.rounds += 1;
            self.peak = self.peak.max(max);
        } else if line.starts_with("ZEPHYR_TASK_SWITCH_PEAK counter=pmu ") {
            self.pmu_sample = number(line, "pmu_cycles")? / 2 == self.peak
                && number(line, "timer_ticks")? > 0
                && number(line, "round")? < self.rounds
                && number(line, "pair")? < 50_000_000;
        } else if line.starts_with("ZEPHYR_TASK_SWITCH_PEAK counter=timer ") {
            self.timer_sample = number(line, "pmu_cycles")? > 0
                && number(line, "timer_ticks")? > 0
                && number(line, "round")? < self.rounds
                && number(line, "pair")? < 50_000_000;
        } else if line.starts_with("ZEPHYR_TASK_SWITCH_SUMMARY ") {
            self.summary = number(line, "rounds")? == 10
                && number(line, "samples_per_round")? == 100_000_000
                && number(line, "max_cycles")? == self.peak;
        } else if line == "Bencher end" {
            ensure!(
                self.gpio
                    && self.rounds == 10
                    && self.peak <= 800
                    && self.pmu_sample
                    && self.timer_sample
                    && self.summary,
                "incomplete or invalid Zephyr results"
            );
            return Ok(true);
        }
        Ok(false)
    }
}

fn number(line: &str, name: &str) -> Result<u64> {
    line.split_ascii_whitespace()
        .filter_map(|field| field.split_once('='))
        .find(|(key, _)| *key == name)
        .with_context(|| format!("missing {name} in {line}"))?
        .1
        .parse()
        .with_context(|| format!("invalid {name} in {line}"))
}

axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start_primary(boot: ax_plat::boot::PrimaryBoot) -> ! {
    ax_runtime::start(
        boot,
        ax_runtime::RootPolicy::Deferred,
        ax_std::os::libc_compat::run_main,
    )
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: ax_plat::boot::SecondaryBoot) -> ! {
    ax_runtime::start_secondary(boot)
}
