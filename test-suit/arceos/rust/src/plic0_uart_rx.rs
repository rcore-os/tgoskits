//! Receives host-injected bytes twice through the first of two QEMU PLICs.
//!
//! The dual-PLIC QEMU machine gives PLIC0 the contexts of socket 0 harts and
//! PLIC1 the contexts of socket 1 harts. The NS16550 console is attached to
//! PLIC0, while the boot CPU is chosen by firmware and may belong to socket 1.
//! This case proves that a real UART IRQ is still claimed and dispatched
//! through the PLIC0 endpoint set, that the runtime console did not fall back to
//! polling because the boot CPU had no context in that controller, and that
//! `set_affinity` moves the PLIC0 target to each requested socket0 CPU.

use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use ax_hal::irq::{self, IrqRequest, IrqReturn, ShareMode};
use ax_std::os::arceos::{
    driver::{BindingIrq, BindingIrqSource},
    modules::ax_runtime::{console, serial},
};

pub fn run() -> crate::TestResult {
    let runtime = serial::runtimes()
        .iter()
        .find(|runtime| console::is_active(runtime))
        .expect("PLIC0 routing regression requires an active runtime console");
    assert_eq!(
        runtime.info().name,
        "NS16550 UART",
        "the QEMU case must select the NS16550 console"
    );
    let binding = runtime
        .info()
        .irq
        .clone()
        .expect("serial RX requires a hardware IRQ");
    // The firmware interrupt-parent is the controller instance identity. Do not
    // infer it from domain registration order.
    let firmware_controller = match &binding {
        BindingIrq::Source(BindingIrqSource::FdtInterrupt(spec)) => spec.controller,
        other => panic!("NS16550 must receive a firmware interrupt-parent binding, got {other:?}"),
    };
    let irq = ax_runtime::irq::resolve_binding_irq(binding).expect("resolve NS16550 IRQ");

    let plics = somehal::irq::domains_by_kind(somehal::irq::IrqDomainKind::RiscvPlic);
    assert_eq!(
        plics.len(),
        2,
        "the dual-PLIC case requires exactly two PLIC roots"
    );
    let domain =
        somehal::irq::domain_by_id(irq.domain).expect("serial IRQ domain must be registered");
    assert_eq!(
        domain.owner, firmware_controller,
        "the NS16550 interrupt-parent must own the registered serial IRQ domain"
    );

    let socket0_cpus = [
        someboot::smp::cpu_id_to_idx(0).expect("socket0 hart 0 must be discovered"),
        someboot::smp::cpu_id_to_idx(1).expect("socket0 hart 1 must be discovered"),
    ];
    assert_ne!(
        socket0_cpus[0], socket0_cpus[1],
        "the two socket0 harts must map to distinct logical CPUs"
    );

    let irq_count = Arc::new(AtomicUsize::new(0));
    let irq_cpu_mask = Arc::new(AtomicUsize::new(0));
    let callback_count = Arc::clone(&irq_count);
    let callback_cpu_mask = Arc::clone(&irq_cpu_mask);
    // Shared actions must match the runtime UART handler's hard IRQ mode.
    let observer = IrqRequest::new(move |context| {
        let cpu_bit = 1usize.checked_shl(context.cpu.0 as u32).unwrap_or(0);
        callback_cpu_mask.fetch_or(cpu_bit, Ordering::AcqRel);
        callback_count.fetch_add(1, Ordering::AcqRel);
        // The runtime console handler owns the UART registers and consumes the
        // byte; this observer only records which CPU the PLIC delivered to.
        IrqReturn::Unhandled
    })
    .hard_handler()
    .share_mode(ShareMode::Shared);
    let handle = irq::request_irq(irq, observer).expect("register PLIC0 UART IRQ observer");

    let input = console::take_input().expect("take exclusive console input");
    // Both phases move the real PLIC0 target: the second phase can only land on
    // the new CPU if the controller accepted and applied the affinity change.
    let mut previous_irqs = None;
    for (phase, marker, byte, target) in [
        (1, "PLIC0_SERIAL_RX_READY", b'Z', socket0_cpus[0]),
        (2, "PLIC0_SERIAL_RX_READY_2", b'Y', socket0_cpus[1]),
    ] {
        irq_cpu_mask.store(0, Ordering::Release);
        irq::set_affinity(irq, irq::IrqAffinity::Fixed(irq::CpuId(target))).unwrap_or_else(
            |error| {
                panic!("phase {phase}: retarget PLIC0 to logical CPU {target} failed: {error:?}")
            },
        );

        println!("{marker}");
        let mut items = [serial::RxItem::default(); 16];
        let count = input
            .read(&mut items)
            .expect("blocking console receive through PLIC0");
        assert!(count > 0, "phase {phase} byte was not received");
        let mut wanted = serial::RxItem::default();
        if let serial::RxItem::Byte { byte: actual, .. } = &mut wanted {
            *actual = byte;
        }
        assert_eq!(
            items[0], wanted,
            "unexpected PLIC0 serial payload in phase {phase}"
        );
        let mask = irq_cpu_mask.load(Ordering::Acquire);
        assert_eq!(
            mask,
            1usize << target,
            "phase {phase}: PLIC0 IRQ mask {mask:#b} did not match the fixed target CPU {target}"
        );
        println!("phase {phase}: PLIC0 IRQ mask {mask:#b}, fixed target CPU {target}");
        let irqs = irq_count.load(Ordering::Acquire);
        match previous_irqs {
            None => previous_irqs = Some(irqs),
            Some(first) => {
                // A PLIC only re-arms the source after a successful
                // completion, so the second byte proves the first claim was
                // completed instead of being left claimed.
                assert!(
                    irqs > first,
                    "phase 2 arrived without a new PLIC0 interrupt; the first claim was not \
                     completed"
                );
            }
        }
    }

    // A CPU outside this controller's context table must be rejected instead
    // of silently being applied or falling back to another PLIC.
    let foreign_cpu = (0..someboot::smp::cpu_count())
        .find(|cpu| !socket0_cpus.contains(cpu))
        .expect("the dual-socket topology needs a CPU outside PLIC0");
    match irq::set_affinity(irq, irq::IrqAffinity::Fixed(irq::CpuId(foreign_cpu))) {
        Err(irq::IrqError::InvalidCpu) => {}
        other => panic!("PLIC0 accepted a target CPU {foreign_cpu} without a context: {other:?}"),
    }
    println!("PLIC0 rejected foreign target CPU {foreign_cpu}");
    println!("PLIC0 UART IRQ {irq:?} stayed within socket0 CPUs {socket0_cpus:?}");

    irq::disable_irq(handle).unwrap();
    irq::free_irq(handle).unwrap();
    println!("ARCEOS_RISCV_PLIC0_UART_PASSED");
    Ok(())
}
