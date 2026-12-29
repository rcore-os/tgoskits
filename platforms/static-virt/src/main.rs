#![no_std]
#![no_main]

use core::{num::NonZeroU32, ptr::NonNull};

use arceos::{cpu_local, percpu, platform};

#[cfg(target_arch = "arm")]
mod armv7;
#[cfg(all(target_arch = "arm", feature = "armv7-paging"))]
mod armv7_paging;
#[cfg(all(not(target_arch = "arm"), feature = "armv7-paging"))]
compile_error!("armv7-paging selects the ARMv7-A short-descriptor boot provider");
mod board;
mod interrupts;
mod timer;
mod uart;

struct Machine;

#[platform::export]
impl platform::Platform for Machine {
    type Boot = board::VirtBoard;
    type Memory = board::VirtBoard;
    type Console = uart::Pl011;
    type Timer = timer::PhysicalTimer;
    type Interrupts = interrupts::GicV2;
    type Power = board::VirtBoard;
    type CpuTopology = board::VirtBoard;
    type Initialization = board::VirtBoard;
    type Info = board::VirtBoard;
}

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(include_str!("aarch64.S"), options(raw));
#[cfg(target_arch = "arm")]
core::arch::global_asm!(include_str!("armv7.S"), options(raw));

#[repr(align(4096))]
struct CpuAreaStorage([u8; 64 * 1024]);
static mut CPU_AREA: CpuAreaStorage = CpuAreaStorage([0; 64 * 1024]);

#[unsafe(no_mangle)]
extern "C" fn static_virt_boot(arg: usize) -> ! {
    board::initialize(arg);
    #[cfg(all(target_arch = "arm", feature = "armv7-paging"))]
    // SAFETY: the boot CPU runs on the retained stack with local interrupts
    // masked. The new root maps the current code, stack, and board devices.
    unsafe {
        armv7_paging::activate_boot_tables();
    }
    // SAFETY: entry admits only the boot CPU before any runtime accesses.
    let base = unsafe { &raw mut CPU_AREA.0 };
    let region = percpu::PerCpuRegion::new(
        NonNull::new(base.cast::<u8>()).expect("static CPU area"),
        core::mem::size_of::<CpuAreaStorage>(),
        NonZeroU32::MIN,
    );
    // SAFETY: CPU zero exclusively owns this permanent static storage and
    // the boot assembly has masked interrupts and cleared the zero range.
    unsafe { percpu::initialize_layout(region) }.expect("initialize boot CPU area");
    let area = percpu::area(percpu::CpuIndex::from_u32(0).unwrap()).unwrap();
    // SAFETY: the assembly has left CPU zero offline with local IRQs masked.
    unsafe { cpu_local::install_cpu_area(area.cpu_area().unwrap()) }.expect("bind boot CPU area");
    // SAFETY: this is the unique boot CPU, with its live stack and CPU area.
    let boot = unsafe { platform::boot::PrimaryBoot::new(0, arg) };
    arceos::Kernel::<Machine>::new(boot).run(kernel_main)
}

fn kernel_main() {
    let worker = arceos::thread::builder("static-virt-timer".into())
        .spawn(timer_worker)
        .expect("spawn timer worker");
    assert_eq!(worker.join().expect("join timer worker"), 0);
    platform::console::write_text_bytes(b"static virt: timer wake and task switch completed\n");
}

fn timer_worker() {
    use core::time::Duration;

    let duration = Duration::from_millis(25);
    let deadline = arceos::time::monotonic_time() + duration;
    arceos::task::thread::current::sleep(duration);
    assert!(
        arceos::time::monotonic_time() >= deadline,
        "timer worker woke before its deadline"
    );
}
