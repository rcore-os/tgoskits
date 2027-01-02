use core::{
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};
use std::sync::Arc;

use ax_driver::block::{PlatformBlockDevice, RdifBlockDevice};
use ax_std as std;
use dma_api::{CpuDmaBuffer, DmaDirection};
use rdif_block::{
    CompletedRequest, CompletionSink, HardwareQueue, OwnedRequest, OwnedRequestBatch, RequestFlags,
    RequestId, RequestOp, SubmissionSink,
};

#[derive(Default)]
struct Requests {
    accepted: Option<RequestId>,
    completed: Option<CompletedRequest>,
}

impl SubmissionSink for Requests {
    fn accepted(&mut self, id: RequestId) {
        assert!(self.accepted.replace(id).is_none(), "duplicate acceptance");
    }
}

impl CompletionSink for Requests {
    fn complete(&mut self, request: CompletedRequest) {
        assert!(
            self.completed.replace(request).is_none(),
            "duplicate completion"
        );
    }
}

fn read_request(queue: &dyn HardwareQueue) -> OwnedRequest {
    let buffer = CpuDmaBuffer::new_zero(
        queue.dma(),
        NonZeroUsize::new(512).unwrap(),
        512,
        DmaDirection::FromDevice,
    )
    .unwrap()
    .prepare_for_device();
    OwnedRequest {
        op: RequestOp::Read,
        lba: 0,
        block_count: 1,
        data: Some(buffer),
        flags: RequestFlags::NONE,
    }
}

fn submit(queue: &mut dyn HardwareQueue) -> Requests {
    let mut batch = OwnedRequestBatch::with_capacity(1);
    batch.push_back(read_request(queue));
    let mut sink = Requests::default();
    assert_eq!(
        queue.submit_batch_owned(&mut batch, &mut sink).accepted(),
        1
    );
    assert!(batch.is_empty());
    queue.commit_submissions().unwrap();
    sink
}

pub fn run() -> crate::TestResult {
    let devices = rdrive::get_list::<PlatformBlockDevice>();
    assert_eq!(
        devices.len(),
        1,
        "one test VirtIO-MMIO block device expected"
    );
    let (_, bindings, mut controller) =
        RdifBlockDevice::try_from(devices.into_iter().next().unwrap())
            .unwrap()
            .into_parts();
    let mut update = controller
        .advance(rdif_block::ControllerEvent::Start { target_queues: 1 })
        .unwrap();
    let mut queue = update.take_queues().pop().expect("block queue");
    let endpoint = update
        .take_irq_endpoints()
        .pop()
        .expect("VirtIO block IRQ endpoint");
    // The firmware interrupt-parent is the controller instance identity. Do not
    // infer it from domain registration order.
    let firmware_controller = match &bindings[0].irq {
        ax_driver::BindingIrq::Source(ax_driver::BindingIrqSource::FdtInterrupt(spec)) => {
            spec.controller
        }
        other => panic!("VirtIO block must receive a firmware interrupt-parent binding: {other:?}"),
    };
    let irq = ax_runtime::irq::resolve_binding_irq(bindings[0].irq.clone())
        .expect("resolve VirtIO block IRQ");

    // The dual-PLIC machine must expose two distinct roots; the resolved IRQ
    // domain is validated against the device's firmware interrupt-parent.
    let plics = somehal::irq::domains_by_kind(somehal::irq::IrqDomainKind::RiscvPlic);
    assert_eq!(
        plics.len(),
        2,
        "the dual-PLIC case requires exactly two PLIC roots"
    );
    // The hypervisor passthrough path supports one PLIC only. Prove that a
    // bare source cannot silently select one of two registered controllers.
    assert_eq!(
        somehal::irq::unique_domain(somehal::irq::IrqDomainKind::RiscvPlic),
        Err(somehal::irq::IrqDomainLookupError::Ambiguous),
        "a bare source number must not select one of two PLICs"
    );
    let domain =
        somehal::irq::domain_by_id(irq.domain).expect("VirtIO block IRQ domain must be registered");
    assert_eq!(
        domain.owner, firmware_controller,
        "the VirtIO MMIO interrupt-parent must own the registered block IRQ domain"
    );

    let node1_cpus = [
        someboot::smp::cpu_id_to_idx(2).expect("node1 hart 2 must be discovered"),
        someboot::smp::cpu_id_to_idx(3).expect("node1 hart 3 must be discovered"),
    ];
    let reachable = ax_irq::reachable_cpus(irq).expect("read PLIC targets");
    assert_eq!(
        reachable,
        ax_irq::CpuMask::try_from_cpus(node1_cpus.map(ax_irq::CpuId)).unwrap(),
        "the device controller must only reach the two harts on node 1"
    );
    let node1_cpu_mask = node1_cpus
        .into_iter()
        .fold(0, |mask, cpu| mask | (1usize << cpu));
    let pending = Arc::new(AtomicBool::new(false));
    let irq_count = Arc::new(AtomicUsize::new(0));
    let irq_cpu_mask = Arc::new(AtomicUsize::new(0));
    let callback_pending = Arc::clone(&pending);
    let callback_irq_count = Arc::clone(&irq_count);
    let callback_cpu_mask = Arc::clone(&irq_cpu_mask);
    let mut handler = endpoint.into_handler();
    let handle = axklib::irq::request_shared(irq, move |context| {
        let ack = handler.ack();
        if ack.is_spurious() {
            return axklib::irq::IrqReturn::Unhandled;
        }
        if ack.queues().contains(0) {
            let cpu_bit = 1usize.checked_shl(context.cpu.0 as u32).unwrap_or(0);
            callback_cpu_mask.fetch_or(cpu_bit, Ordering::AcqRel);
            callback_irq_count.fetch_add(1, Ordering::AcqRel);
            callback_pending.store(true, Ordering::Release);
        }
        axklib::irq::IrqReturn::Handled
    })
    .expect("register VirtIO block IRQ");

    for request_index in 0..2 {
        let previous_irq_count = irq_count.load(Ordering::Acquire);
        let mut sink = submit(&mut *queue);
        let started = std::time::Instant::now();
        while sink.completed.is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "missing VirtIO IRQ completion for request {request_index}"
            );
            if pending.swap(false, Ordering::AcqRel) {
                queue.drain_completions(&mut sink).unwrap();
            } else {
                std::thread::yield_now();
            }
        }
        let completion = sink.completed.take().unwrap();
        assert_eq!(Some(completion.id), sink.accepted);
        assert_eq!(completion.result, Ok(()));
        assert!(
            irq_count.load(Ordering::Acquire) > previous_irq_count,
            "request {request_index} completed without a new IRQ"
        );
    }

    axklib::irq::disable(handle).unwrap();
    axklib::irq::free(handle).unwrap();
    let irq_cpu_mask = irq_cpu_mask.load(Ordering::Acquire);
    assert_ne!(irq_cpu_mask, 0, "no VirtIO IRQ CPU was recorded");
    assert_eq!(
        irq_cpu_mask & !node1_cpu_mask,
        0,
        "IRQ CPU mask {irq_cpu_mask:#b} exceeded node1 mask {node1_cpu_mask:#b}"
    );
    println!("VirtIO IRQ CPU mask {irq_cpu_mask:#b} within node1 mask {node1_cpu_mask:#b}");
    println!("ARCEOS_RISCV_PLIC_ROUTE_PASSED");
    Ok(())
}
