extern crate ax_std as std;

use core::sync::atomic::{AtomicUsize, Ordering};

use ax_irq::{
    self as host, AutoEnable, HwIrq, IrqError, IrqId, IrqRequest, IrqReturn, ShareMode,
    riscv64_hv as hv,
};
use ax_plat::irq::ControllerIrqTrigger;
use somehal::irq::{self, ActiveIrq, RiscvExternalIrqClaim};

use crate::guest;

const EXTERNAL: usize = (1usize << 63) | 9;

// QEMU virt leaves source 42 unwired; this test exclusively owns it.
const SOURCE: u32 = 42;

static RECEIVED: AtomicUsize = AtomicUsize::new(0);
static REJECTED: AtomicUsize = AtomicUsize::new(0);
static IRQ_CPU: AtomicUsize = AtomicUsize::new(usize::MAX);
pub(super) fn publish_physical_external_claim(
    token: hv::ExternalClaimToken,
) -> Result<(), hv::ExternalClaimToken> {
    let source = token.irq().hwirq.0;
    if source == 44 {
        REJECTED.fetch_add(1, Ordering::Relaxed);
        return Err(token);
    }
    if source != SOURCE {
        return Err(token);
    }
    guest::accept(token)?;
    IRQ_CPU.store(arceos::percpu::this_cpu_id(), Ordering::Relaxed);
    RECEIVED.fetch_add(1, Ordering::Release);
    Ok(())
}

fn receive(source: u32, mut dispatch: impl FnMut(&mut ActiveIrq)) {
    let began = std::time::Instant::now();
    loop {
        if irq::handle_irq(EXTERNAL, |active| {
            assert_eq!(active.id().hwirq.0, source);
            dispatch(active);
        })
        .is_some()
        {
            return;
        }
        assert!(
            began.elapsed() < std::time::Duration::from_secs(3),
            "MSI claim timeout"
        );
        core::hint::spin_loop();
    }
}

fn detach(source: u32, mut before_mask: impl FnMut()) -> RiscvExternalIrqClaim {
    let mut owner = None;
    receive(source, |active| {
        before_mask();
        assert!(active.forward_external(|claim| {
            assert_eq!(claim.id().hwirq.0, source);
            owner = Some(claim);
            Ok(())
        }));
    });
    owner.unwrap()
}

fn wait(expected: usize) {
    let began = std::time::Instant::now();
    while RECEIVED.load(Ordering::Acquire) < expected {
        if began.elapsed() >= std::time::Duration::from_secs(3) {
            panic!("APLIC IRQ not delivered");
        }
        std::thread::yield_now();
    }
    assert_eq!(RECEIVED.load(Ordering::Acquire), expected);
    assert_eq!(
        IRQ_CPU.load(Ordering::Acquire),
        1,
        "APLIC targeted the wrong CPU"
    );
}
pub fn run() {
    assert_eq!(arceos::percpu::cpu_num(), 2);
    guest::pin_to_boot_cpu();
    let (address, controller, other_controller) = rdrive::with_fdt(|tree| {
        let mut controllers = tree.find_compatible(&["riscv,aplic"]);
        let index = controllers
            .iter()
            .position(|node| {
                node.as_node()
                    .get_property("msi-parent")
                    .and_then(|p| p.get_u32())
                    .and_then(|ph| tree.get_by_phandle(rdrive::Phandle::from(ph)))
                    .and_then(|p| p.as_node().get_property("interrupts-extended"))
                    .and_then(|p| p.get_u32_iter().nth(1))
                    == Some(9)
            })
            .unwrap();
        let active = controllers.swap_remove(index);
        let node = active.as_node();
        let other = controllers
            .iter()
            .find_map(|node| node.as_node().get_property("phandle")?.get_u32())
            .unwrap_or_else(|| node.get_property("msi-parent").unwrap().get_u32().unwrap());
        (
            active.regs()[0].address as usize,
            node.get_property("phandle").unwrap().get_u32().unwrap(),
            other,
        )
    })
    .unwrap();
    let base = ax_mm::iomap(address.into(), 0x4000).unwrap();
    let inject = |source: u32| {
        // SAFETY: this fixture exclusively owns sources 42 through 45; the retained 16 KiB
        // mapping contains its aligned APLIC SETIPNUM command register.
        unsafe {
            core::arch::asm!("fence iorw, iorw", options(nostack));
            ((base.as_usize() + 0x2000) as *mut u32).write_volatile(source);
            core::arch::asm!("fence iorw, iorw", options(nostack));
        }
    };
    let enabled = |source: u32| {
        // SAFETY: The source SETIE word is aligned and inside the retained APLIC map.
        unsafe {
            ((base.as_usize() + 0x1e00 + (source as usize / 32) * 4) as *const u32).read_volatile()
                & (1 << (source % 32))
                != 0
        }
    };
    let target = |source: u32| {
        // SAFETY: sources 42 through 45 have aligned TARGET registers inside
        // the retained APLIC map. This observation does not change ownership.
        unsafe { ((base.as_usize() + 0x3000 + source as usize * 4) as *const u32).read_volatile() }
    };
    let domain = irq::unique_domain(irq::IrqDomainKind::RiscvAplic)
        .unwrap()
        .unwrap()
        .id;
    let host_irq = IrqId::new(domain, HwIrq(45));
    let affinity = |cpu_id| irq::IrqAffinity::Fixed(host::CpuId(cpu_id));
    let edge = Some(ControllerIrqTrigger::EdgeRising);
    assert_eq!(
        hv::resolve_guest_external_irq(controller, SOURCE),
        Ok(IrqId::new(domain, HwIrq(SOURCE)))
    );
    assert_ne!(controller, other_controller);
    assert_eq!(
        hv::resolve_guest_external_irq(other_controller, SOURCE),
        Err(IrqError::Unsupported),
        "the same source number on a different firmware controller must be rejected"
    );
    assert_eq!(
        guest::activate(host::CPU_LOCAL_IRQ_DOMAIN, &[(SOURCE, edge)], 0).err(),
        Some(IrqError::Unsupported)
    );
    assert!(!enabled(SOURCE));
    let activate = |source, cpu| guest::activate(domain, &[(source, edge)], cpu);
    somehal::irq::intc_by_domain(domain)
        .unwrap()
        .lock()
        .unwrap()
        .configure(&somehal::irq::rdif_intc::IrqTranslation::with_trigger(
            host_irq,
            somehal::irq::rdif_intc::Trigger::EdgeRising,
        ))
        .unwrap();
    assert_eq!(
        activate(45, 0).err(),
        Some(IrqError::Busy),
        "a guest took over a configured host source before its first enable"
    );
    // Initial placement is free until delivery first opens.
    somehal::irq::irq_set_affinity(host_irq, affinity(1)).unwrap();
    somehal::irq::irq_set_affinity(host_irq, affinity(0)).unwrap();
    {
        let _irq = ax_sync::IrqSaveGuard::new();
        somehal::irq::irq_set_enable(host_irq, true).unwrap();
        let original_target = target(45);
        inject(45);
        // Masking the APLIC cannot withdraw an MSI already sent to CPU0.
        somehal::irq::irq_set_enable(host_irq, false).unwrap();
        assert_eq!(
            somehal::irq::irq_set_affinity(host_irq, affinity(1)),
            Err(IrqError::Busy),
            "masked source migrated with an old MSI outstanding"
        );
        assert_eq!(target(45), original_target);
        somehal::irq::irq_set_affinity(host_irq, somehal::irq::IrqAffinity::Any).unwrap();
        assert_eq!(
            activate(45, 0).err(),
            Some(IrqError::Busy),
            "a guest took ownership of a masked host source on the same CPU"
        );
        assert!(!enabled(45));
        somehal::irq::irq_set_enable(host_irq, true).unwrap();
        receive(45, |active| assert_eq!(active.id(), host_irq));
        somehal::irq::irq_set_enable(host_irq, false).unwrap();
        assert_eq!(
            somehal::irq::irq_set_affinity(host_irq, affinity(1)),
            Err(IrqError::Busy),
            "completing one MSI does not establish migration quiescence"
        );
        assert_eq!(
            activate(45, 1).err(),
            Some(IrqError::Busy),
            "guest activation migrated a previously opened host source"
        );
        assert_eq!(target(45), original_target);
    }
    let dormant = IrqId::new(domain, HwIrq(43));
    let request = || {
        IrqRequest::new(|_| IrqReturn::Handled)
            .share_mode(ShareMode::Shared)
            .auto_enable(AutoEnable::No)
    };
    let first = host::request_irq(dormant, request()).unwrap();
    let last = host::request_irq(dormant, request()).unwrap();
    assert_eq!(
        host::request_irq(dormant, request().share_mode(ShareMode::Exclusive)),
        Err(IrqError::Busy)
    );
    host::free_irq(first).unwrap();
    assert_eq!(activate(43, 0).err(), Some(IrqError::Busy));
    host::free_irq(last).unwrap();
    assert_eq!(
        guest::activate(domain, &[(43, edge), (45, edge)], 0).err(),
        Some(IrqError::Busy)
    );
    assert!(!enabled(43), "a rejected batch opened a free source");
    let mut pair = guest::activate(domain, &[(43, edge), (44, edge)], 0)
        .expect("a rejected batch must leave its free sources available");
    // Exercise ownership through real supervisor MSI claims. IRQ exclusion
    // prevents the runtime dispatcher from taking these CPU0-targeted sources.
    {
        let _irq = ax_sync::IrqSaveGuard::new();
        let claim = |source| {
            inject(source);
            detach(source, || {})
        };
        // Queue a second MSI between the destructive IMSIC read and masking.
        inject(43);
        let first = detach(43, || {
            inject(43);
            let top: usize;
            // SAFETY: CPU0 owns its initialized supervisor file with IRQs
            // disabled. Reading stopei without a write observes the MSI.
            unsafe { core::arch::asm!("csrr {}, 0x15c", out(reg) top, options(nostack)) };
            assert_eq!((top >> 16) & 0x7ff, 43);
        });
        assert!(!enabled(43));
        assert!(irq::handle_irq(EXTERNAL, |_| panic!("masked MSI escaped")).is_none());
        assert!(first.complete().is_ok());
        // No third injection: the second edge must survive the first EOI.
        assert!(detach(43, || {}).complete().is_ok());
        assert!(irq::handle_irq(EXTERNAL, |_| panic!("duplicate MSI")).is_none());
        drop(claim(43));
        assert!(enabled(43), "dropping a claim did not complete rollback");

        let slot = hv::HostClaimSlot::new();
        let id = IrqId::new(domain, HwIrq(43));
        let mut binding = slot.acquire(id, host::CpuId(0)).unwrap();
        let held = slot.issue_claim(id, claim(43)).ok().unwrap();
        assert!(!enabled(43));
        let other = claim(44);
        let hv::ClaimRejection::Unclaimed(rejected) =
            slot.issue_claim(other.id(), other).unwrap_err()
        else {
            panic!("a different source cannot quarantine this slot");
        };
        assert_eq!(rejected.id(), IrqId::new(domain, HwIrq(44)));
        assert!(!enabled(44));
        drop(rejected);
        assert!(enabled(44), "rejected claim lost its completion owner");
        assert!(!enabled(43), "slot collision completed the stored claim");
        // A real device claim in a different issuing slot still cannot
        // authorize completion through the platform's unique slot array.
        assert!(!hv::valid_guest_external_claim(&held));
        let (held, error) =
            hv::complete_guest_external_claim(held, &mut || panic!("foreign completion"))
                .unwrap_err()
                .into_parts();
        assert_eq!(error, IrqError::InvalidIrq);
        assert!(!enabled(43));
        slot.complete_claim(held, RiscvExternalIrqClaim::complete)
            .unwrap();
        assert!(enabled(43));
        let fresh = slot.issue_claim(id, claim(43)).ok().unwrap();
        assert!(!enabled(43));
        slot.complete_claim(fresh, RiscvExternalIrqClaim::complete)
            .unwrap();
        assert!(enabled(43));
        slot.release(&mut binding).unwrap();
        pair[0].mask().unwrap();
        // The sink rejects 44. Dispatch must finish it locally and leave no
        // completion for a guest that did not accept the claim.
        inject(44);
        assert_eq!(
            ax_plat::irq::handle(
                host::TrapVector((1usize << 63) | 9),
                host::IrqOrigin::Kernel
            ),
            Some(IrqId::new(domain, HwIrq(44)))
        );
        assert_eq!(REJECTED.load(Ordering::Relaxed), 1);
        assert!(enabled(44));
        assert!(guest::is_empty(), "rejected claim remained with the sink");
        // Stop can retire after the IMSIC claim and before ingress detaches it.
        inject(44);
        let late = detach(44, || pair[1].mask().unwrap());
        pair[1].synchronize().unwrap();
        assert_eq!(pair[1].release(), Err(IrqError::Busy));
        assert!(late.complete().is_ok());
        assert!(!enabled(44));
    }
    guest::close(pair);
    let irq = IrqId::new(domain, HwIrq(SOURCE));
    somehal::irq::irq_set_enable(irq, false).unwrap();
    let mut assigned =
        activate(SOURCE, 1).expect("masking an unclaimed APLIC line must leave it available");
    assert_eq!(
        somehal::irq::irq_set_enable(irq, false),
        Err(IrqError::Busy)
    );
    assert!(enabled(SOURCE));
    // Only guest completion can unmask a deferred source.
    inject(SOURCE);
    wait(1);
    assert!(!enabled(SOURCE));
    assert_eq!(somehal::irq::irq_set_enable(irq, true), Err(IrqError::Busy));
    assert!(!enabled(SOURCE), "enable bypassed a deferred completion");
    // An edge latched while masked must be delivered immediately on unmask.
    inject(SOURCE);
    guest::complete(&assigned[0]);
    wait(2);
    assert!(!enabled(SOURCE));
    guest::complete(&assigned[0]);
    assert!(guest::is_empty(), "completion consumed twice");
    assert!(enabled(SOURCE));
    // A late EOI consumes its claim but cannot revive a retired source.
    inject(SOURCE);
    wait(3);
    assigned[0].mask().unwrap();
    guest::complete(&assigned[0]);
    assert!(!enabled(SOURCE), "old EOI undid source retirement");
    assert_eq!(somehal::irq::irq_set_enable(irq, true), Err(IrqError::Busy));
    guest::close(assigned);
    assert_eq!(host::request_irq(irq, request()), Err(IrqError::Busy));
    assert_eq!(activate(SOURCE, 1).err(), Some(IrqError::Busy));
    std::println!("APLIC_DEFERRED_STATE_OK");
}
