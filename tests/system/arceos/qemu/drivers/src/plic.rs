use ax_irq::{
    self as host_irq, AutoEnable, HwIrq, IrqError, IrqId, IrqRequest, IrqReturn, ShareMode,
};
use ax_plat::irq::ControllerIrqTrigger;
use ax_virtio_rng::Rng;
use ax_virtio_transport::{DeviceType, Interrupt, InterruptStatus};
use somehal::irq::{self, IrqAffinity, IrqDomainKind, rdif_intc::IrqTranslation};

use crate::guest;

pub fn run() {
    // QEMU virt leaves these sources unwired. Using the real controller
    // keeps the host configuration and guest activation paths in this test.
    let domain = irq::unique_domain(IrqDomainKind::RiscvPlic)
        .unwrap()
        .unwrap()
        .id;
    let host = IrqId::new(domain, HwIrq(45));
    let guest = IrqId::new(domain, HwIrq(44));
    let controller = irq::intc_by_domain(domain).unwrap();
    let request = || {
        IrqRequest::new(|_| IrqReturn::Handled)
            .auto_enable(AutoEnable::No)
            .share_mode(ShareMode::Shared)
    };
    {
        let _controller = controller.lock().unwrap();
        assert_eq!(host_irq::request_irq(guest, request()), Err(IrqError::Busy));
    }
    irq::irq_set_enable(guest, false).unwrap();
    controller
        .lock()
        .unwrap()
        .configure(&IrqTranslation::new(host))
        .unwrap();
    let batch = [(guest.hwirq.0, None), (host.hwirq.0, None)];
    assert_eq!(
        guest::activate(domain, &batch, 0).err(),
        Some(IrqError::Busy),
        "a configured host IRQ was assigned to the guest"
    );
    assert_eq!(
        guest::activate(
            domain,
            &[(guest.hwirq.0, Some(ControllerIrqTrigger::EdgeRising))],
            0,
        )
        .err(),
        Some(IrqError::Unsupported),
        "PLIC cannot program an explicit trigger"
    );
    // Duplicate acquisition cannot reach a controller writer. The first
    // reservation is rolled back and the same source is used below.
    let duplicate = (guest.hwirq.0, None);
    assert_eq!(
        guest::activate(domain, &[duplicate, duplicate], 0).err(),
        Some(IrqError::Busy),
        "a group must never open one source twice"
    );

    let dormant = IrqId::new(domain, HwIrq(46));
    let dormant_route = [(dormant.hwirq.0, None)];
    let handle = host_irq::request_irq(dormant, request()).unwrap();
    let second = host_irq::request_irq(dormant, request()).unwrap();
    assert_eq!(
        host_irq::request_irq(dormant, request().share_mode(ShareMode::Exclusive)),
        Err(IrqError::Busy)
    );
    assert_eq!(
        guest::activate(domain, &dormant_route, 0).err(),
        Some(IrqError::Busy),
        "guest took over a registered host IRQ before it was enabled"
    );
    let host_masked = IrqId::new(domain, HwIrq(47));
    let active = host_irq::request_irq(host_masked, request()).unwrap();
    host_irq::enable_irq(active).unwrap();
    host_irq::disable_irq(active).unwrap();
    assert_eq!(
        guest::activate(
            domain,
            &[(guest.hwirq.0, None), (host_masked.hwirq.0, None)],
            0
        )
        .err(),
        Some(IrqError::Busy),
        "a masked host IRQ was assigned to the guest"
    );
    let assigned = guest::activate(domain, &[(guest.hwirq.0, None)], 0)
        .expect("rejected batches must leave their free source available");
    assert_eq!(host_irq::request_irq(guest, request()), Err(IrqError::Busy));
    assert_eq!(irq::irq_set_enable(guest, false), Err(IrqError::Busy));
    assert_eq!(
        irq::irq_set_affinity(guest, IrqAffinity::Fixed(host_irq::CpuId(1))),
        Err(IrqError::Busy)
    );
    assert_eq!(
        controller
            .lock()
            .unwrap()
            .configure(&IrqTranslation::new(guest)),
        Err(IrqError::Busy)
    );
    guest::close(assigned);
    assert_eq!(
        host_irq::request_irq(guest, request()),
        Err(IrqError::Busy),
        "a retired device must reject even a disabled host action"
    );
    assert_eq!(
        host_irq::request_irq(
            guest,
            request().scope(host_irq::IrqScope::PerCpu {
                cpus: host_irq::CpuMask::from_cpu(host_irq::CpuId(0)),
            })
        ),
        Err(IrqError::InvalidIrq),
        "a global source cannot be reclaimed as a dormant CPU-local action"
    );
    host_irq::free_irq(handle).unwrap();
    assert_eq!(
        guest::activate(domain, &dormant_route, 0).err(),
        Some(IrqError::Busy),
        "the remaining shared host action still owns its IRQ"
    );
    host_irq::free_irq(second).unwrap();
    let assigned = guest::activate(domain, &dormant_route, 0)
        .expect("the final action must release an otherwise unclaimed IRQ");
    guest::close(assigned);
    host_irq::free_irq(active).unwrap();
    assert_eq!(
        guest::activate(domain, &[(host_masked.hwirq.0, None)], 0).err(),
        Some(IrqError::Busy),
        "a previously enabled host source cannot be reassigned until reset"
    );
    irq::irq_set_enable(host, true).unwrap();
    irq::irq_set_enable(host, false).unwrap();
    verify_retirement(domain, &controller);
}

fn verify_retirement(
    domain: ax_plat::irq::IrqDomainId,
    controller: &rdrive::Device<irq::rdif_intc::Intc>,
) {
    let (address, banks, source, transport, node_id) = rdrive::with_fdt(|tree| {
        let plics = tree.find_compatible(&["riscv,plic0", "sifive,plic-1.0.0"]);
        let plic = plics.first()?;
        let address = plic.regs()[0].address as usize;
        let sources = plic.as_node().get_property("riscv,ndev")?.get_u32()? as usize + 1;
        tree.find_compatible(&["virtio,mmio"])
            .into_iter()
            .find_map(|node| {
                let reg = node.regs().into_iter().next()?;
                let size = reg.size? as usize;
                let mapping = axklib::mmio::ioremap((reg.address as usize).into(), size).ok()?;
                // SAFETY: this fixture exclusively owns the entropy transport
                // from QEMU's DTB. The Device retains its mapping and endpoints.
                let transport = unsafe { ax_virtio_transport::mmio::probe(mapping) }.ok()?;
                if transport.device_type() != DeviceType::EntropySource {
                    return None;
                }
                let source = node.as_node().get_property("interrupts")?.get_u32()?;
                Some((address, sources.div_ceil(32), source, transport, node.id()))
            })
    })
    .unwrap()
    .unwrap();
    let node = rdrive::probe::fdt::node_by_id(node_id).unwrap();
    let dma =
        ax_driver::fdt_device_dma_for_active_node(node, dma_api::DmaConstraints::new(u64::MAX))
            .unwrap();
    // SAFETY: the requester is the same QEMU entropy node that supplied the
    // MMIO window. Its direct DMA path addresses coherent guest RAM.
    let mut rng = unsafe { Rng::new(transport, dma) }.unwrap();
    // The fixture is the only interrupt consumer; no task reads a global ISR
    // as evidence of completion. Every DMA request is reclaimed from its ring.
    let mut interrupt = rng.take_interrupt().unwrap();
    let base = ax_mm::iomap(address.into(), 0x210000).unwrap().as_usize();
    guest::pin_to_boot_cpu();
    let cpu = arceos::percpu::this_cpu_id();
    let mut assigned = guest::activate(domain, &[(source, None)], cpu).unwrap();
    let irq_guard = ax_sync::IrqSaveGuard::new();
    assert_eq!(arceos::percpu::this_cpu_id(), cpu);

    let word = source as usize / 32 * 4;
    let bit = 1 << (source % 32);
    let pending = (base + 0x1000 + word) as *const u32;
    let wait_pending = || {
        let began = std::time::Instant::now();
        // SAFETY: The mapped PLIC pending register is read-only.
        while unsafe { pending.read_volatile() } & bit == 0 {
            assert!(
                began.elapsed() < std::time::Duration::from_secs(3),
                "device did not raise a PLIC interrupt"
            );
            core::hint::spin_loop();
        }
    };
    rng.submit(1).unwrap();
    wait_pending();
    let id = IrqId::new(domain, HwIrq(source));
    assert_eq!(
        ax_plat::irq::handle(
            host_irq::TrapVector((1usize << 63) | 9),
            host_irq::IrqOrigin::Kernel
        ),
        Some(id)
    );
    assert!(!guest::is_empty());
    confirm_entropy_completion(&mut rng, &mut interrupt);

    let device = controller.lock().unwrap();
    let enable_reg = |context: usize| (base + 0x2000 + context * 0x80) as *mut u32;
    // SAFETY: The fixture is the only user of this RNG source and holds the
    // controller device guard. QEMU virt has four M/S contexts for two harts.
    let context = (0..4)
        .find(|&index| unsafe { enable_reg(index).byte_add(word).read_volatile() & bit != 0 })
        .unwrap();
    drop(device);
    let enable = enable_reg(context);
    let claim = (base + 0x200004 + context * 0x1000) as *mut u32;
    let isolate = || {
        let device = controller.lock().unwrap();
        let mut saved = [0; 32];
        // SAFETY: The controller guard excludes updates. Local IRQ exclusion
        // prevents other claims and this source is disabled for other contexts.
        unsafe {
            for (bank, value) in saved[..banks].iter_mut().enumerate() {
                *value = enable.add(bank).read_volatile();
                enable
                    .add(bank)
                    .write_volatile(if bank == word / 4 { bit } else { 0 });
            }
        }
        (device, saved)
    };
    let restore = |saved: [u32; 32]| {
        // SAFETY: The fixture holds the matching device guard for this snapshot.
        unsafe {
            core::arch::asm!("fence o, o", options(nostack));
            for (bank, &value) in saved[..banks].iter().enumerate() {
                enable.add(bank).write_volatile(value);
            }
            core::arch::asm!("fence o, rw", options(nostack));
        }
    };
    let read_claim = || {
        // SAFETY: The fixture isolates the RNG interrupt on this mapped context.
        unsafe {
            core::arch::asm!("fence iorw, iorw", options(nostack));
            claim.read_volatile()
        }
    };
    rng.submit(1).unwrap();
    wait_pending();
    {
        let (_device, saved) = isolate();
        assert_eq!(
            read_claim(),
            0,
            "the first claim completed before retirement"
        );
        restore(saved);
    }
    // Mask while the first real claim still owns its gateway. The port
    // temporarily opens only the original context at priority zero for
    // completion, then restores the mask before returning.
    assigned[0].mask().unwrap();
    assert_eq!(assigned[0].release(), Err(IrqError::Busy));
    assert!(!guest::is_empty());
    guest::complete(&assigned[0]);
    assert!(guest::is_empty());
    for index in 0..4 {
        // SAFETY: Read the original enable bits before isolating the source again.
        assert_eq!(
            unsafe { enable_reg(index).byte_add(word).read_volatile() } & bit,
            0
        );
    }
    let (device, saved) = isolate();
    assert_eq!(
        read_claim(),
        source,
        "retirement left the first hardware claim outstanding"
    );
    confirm_entropy_completion(&mut rng, &mut interrupt);
    assert!(
        guest::is_empty(),
        "the previous completion token was reusable"
    );
    rng.submit(1).unwrap();
    wait_pending();
    assert_eq!(
        read_claim(),
        0,
        "a stale completion released a later hardware claim"
    );
    confirm_entropy_completion(&mut rng, &mut interrupt);
    let finish_claim = || {
        // SAFETY: The fixture owns the current claim in this context.
        unsafe { claim.write_volatile(source) };
    };
    finish_claim();
    assert_eq!(read_claim(), source);
    finish_claim();
    restore(saved);
    drop(device);
    drop(irq_guard);
    guest::close(assigned);
    assert_eq!(
        guest::activate(domain, &[(source, None)], cpu).err(),
        Some(IrqError::Busy)
    );
    drop(interrupt);
    rng.shutdown().unwrap();
}

fn confirm_entropy_completion(rng: &mut Rng, interrupt: &mut Interrupt) {
    assert!(interrupt.ack().contains(InterruptStatus::QUEUE_INTERRUPT));
    assert_eq!(rng.reclaim(&mut [0]).unwrap(), 1);
}
