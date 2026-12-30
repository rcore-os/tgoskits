//! Real UART input across initial placement, migration and failed migration.
//! Firmware can elect a boot hart on either side of the two-controller machine.

use std::{
    println,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ax_driver::{BindingIrq, BindingIrqSource};
use ax_irq as irq;
use ax_irq::{
    CpuId, CpuMask, IrqAffinity, IrqError, IrqHandle, IrqPlacement, IrqRequest, IrqReturn,
    ShareMode,
};
use ax_runtime::{
    console,
    serial::{RxFlag, RxItem, SerialRuntimeHandle},
};

pub fn run() -> crate::TestResult {
    let uart = ax_runtime::serial::runtimes()
        .iter()
        .find(|port| console::is_active(port))
        .expect("dual-PLIC machine requires an interrupt-driven console");
    let id = uart.irq_id().expect("console must own a hardware IRQ");
    let targets = uart_targets(uart);
    let initial = targets[0].min(targets[1]);
    let next = targets.into_iter().find(|&cpu| cpu != initial).unwrap();
    let foreign = logical_cpu(2);

    // Read the controller before registering the observer. The first byte
    // must arrive using the driver's untouched registration decision.
    let original = somehal::irq::global_state(id).unwrap();
    assert!(original.enabled);
    assert_eq!(original.affinity, IrqAffinity::Fixed(initial));
    let samples = Arc::new(Delivery::default());
    let observer = irq::request_irq(id, samples.observer()).unwrap();
    assert_eq!(somehal::irq::global_state(id), Ok(original));
    let input = console::take_input().expect("take the console input subscription");
    let check = |marker, byte, cpu| samples.receive(uart, observer, &input, marker, byte, cpu);

    check("PLIC0_SERIAL_RX_READY", b'Z', initial);
    uart.set_irq_cpu(Some(next))
        .expect("migrate the UART producer");
    check("PLIC0_SERIAL_RX_READY_2", b'Y', next);
    assert_eq!(uart.set_irq_cpu(Some(foreign)), Err(IrqError::InvalidCpu));
    check("PLIC0_SERIAL_RX_READY_3", b'X', next);

    drop(input);
    uart.set_irq_cpu(None)
        .expect("restore the worker preference");
    irq::free_irq(observer).expect("drain and detach the observer");
    assert_eq!(somehal::irq::global_state(id), Ok(original));
    Ok(())
}

fn uart_targets(uart: &SerialRuntimeHandle) -> [CpuId; 2] {
    let Some(BindingIrq::Source(BindingIrqSource::FdtInterrupt(spec))) = &uart.info().irq else {
        panic!("UART needs a firmware interrupt-parent");
    };
    let id = uart.irq_id().unwrap();
    let domain = somehal::irq::domain_by_id(id.domain).unwrap();
    assert_eq!(domain.owner, spec.controller);
    assert_eq!(domain.kind, somehal::irq::IrqDomainKind::RiscvPlic);
    assert_eq!(somehal::irq::domains_by_kind(domain.kind).len(), 2);
    // Logical CPU zero is the primary, not necessarily hardware hart zero.
    // Both harts in socket zero are eligible. With an unreachable primary
    // and no housekeeping policy, the lowest logical index wins.
    let targets = [logical_cpu(0), logical_cpu(1)];
    assert_eq!(irq::reachable_cpus(id), CpuMask::try_from_cpus(targets));
    targets
}

fn logical_cpu(hart: usize) -> CpuId {
    CpuId(someboot::smp::cpu_id_to_idx(hart).expect("missing socket hart"))
}

#[derive(Default)]
struct Delivery {
    count: AtomicUsize,
    cpus: AtomicUsize,
}

impl Delivery {
    fn observer(self: &Arc<Self>) -> IrqRequest {
        let samples = self.clone();
        IrqRequest::new(move |ctx| {
            samples
                .cpus
                .fetch_or(1usize << ctx.cpu.0, Ordering::Relaxed);
            samples.count.fetch_add(1, Ordering::Release);
            // The runtime handler is the sole reader of the UART registers.
            IrqReturn::Unhandled
        })
        .hard_handler()
        .share_mode(ShareMode::Shared)
        .placement(IrqPlacement::Default)
    }

    fn receive(
        &self,
        uart: &SerialRuntimeHandle,
        observer: IrqHandle,
        input: &console::TaskConsoleInput,
        marker: &str,
        byte: u8,
        cpu: CpuId,
    ) {
        let expected = IrqAffinity::Fixed(cpu);
        assert_eq!(irq::irq_affinity(observer), Ok(expected));
        // Drain the preceding phase before resetting the shared-line observer.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !uart.log_mailbox_empty_for_test() {
            assert!(Instant::now() < deadline, "stalled UART output");
            thread::sleep(Duration::from_millis(1));
        }
        uart.task_output().wait_idle().unwrap();
        irq::synchronize_irq(observer).unwrap();
        uart.take_retry_rx_byte_for_test();
        let before = self.count.load(Ordering::Acquire);
        let rx = uart.rx_irq_count();
        self.cpus.store(0, Ordering::Release);
        println!("{marker}");
        let mut items = [RxItem::default(); 2];
        assert_eq!(input.read(&mut items).unwrap(), 1);
        assert_eq!(
            items[0],
            RxItem::Byte {
                byte,
                flag: RxFlag::Normal
            }
        );
        assert_eq!(input.try_read(&mut items), 0, "extra input after {marker}");
        irq::synchronize_irq(observer).unwrap();
        let delta = self.count.load(Ordering::Acquire) - before;
        let received = uart.rx_irq_count() - rx;
        // The READY write can still hold the register gate on a different
        // CPU. In that case require the worker to recover this exact byte.
        let retried = uart.take_retry_rx_byte_for_test();
        let mask = self.cpus.load(Ordering::Acquire);
        let hardware = somehal::irq::global_state(observer.irq()).unwrap();
        assert!(
            delta > 0 && (received > 0 || retried == Some(byte)),
            "no fresh UART RX interrupt for {marker}"
        );
        assert_eq!(mask, 1usize << cpu.0, "wrong producer for {marker}");
        assert_eq!(irq::irq_affinity(observer), Ok(expected));
        assert_eq!(hardware.affinity, expected);
        assert!(hardware.enabled);
        println!(
            "UART byte={byte:#x} irq_delta={delta} rx_delta={received} retry={retried:?} \
             mask={mask:#b} target={expected:?}"
        );
    }
}
