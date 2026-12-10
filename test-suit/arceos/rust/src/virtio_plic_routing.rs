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
    let device = axklib::dma::device(queue.info().limits.dma);
    let buffer = CpuDmaBuffer::new_zero(
        &device,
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
    let irq = ax_runtime::irq::resolve_binding_irq(bindings[0].irq.clone())
        .expect("resolve VirtIO block IRQ");

    let socket1_cpus = [
        someboot::smp::cpu_id_to_idx(2).expect("socket1 hart 2 must be discovered"),
        someboot::smp::cpu_id_to_idx(3).expect("socket1 hart 3 must be discovered"),
    ];
    let socket1_cpu_mask = socket1_cpus
        .into_iter()
        .fold(0, |mask, cpu| mask | (1usize << cpu));
    let pending = Arc::new(AtomicBool::new(false));
    let irq_count = Arc::new(AtomicUsize::new(0));
    let irq_cpu_mask = Arc::new(AtomicUsize::new(0));
    let invalid_cpu = Arc::new(AtomicBool::new(false));
    let callback_pending = Arc::clone(&pending);
    let callback_irq_count = Arc::clone(&irq_count);
    let callback_cpu_mask = Arc::clone(&irq_cpu_mask);
    let callback_invalid_cpu = Arc::clone(&invalid_cpu);
    let callback_socket1_cpu_mask = socket1_cpu_mask;
    let mut handler = endpoint.into_handler();
    let handle = axklib::irq::request_shared(irq, move |context| {
        let ack = handler.ack();
        if ack.is_spurious() {
            return axklib::irq::IrqReturn::Unhandled;
        }
        if ack.queues().contains(0) {
            let cpu = context.cpu.0;
            let cpu_bit = 1usize.checked_shl(cpu as u32).unwrap_or(0);
            if cpu_bit != 0 && callback_socket1_cpu_mask & cpu_bit != 0 {
                callback_cpu_mask.fetch_or(cpu_bit, Ordering::AcqRel);
            } else {
                callback_invalid_cpu.store(true, Ordering::Release);
            }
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
    assert!(
        !invalid_cpu.load(Ordering::Acquire),
        "VirtIO IRQ {irq:?} ran outside socket1 logical CPUs {socket1_cpus:?} (callback mask \
         {irq_cpu_mask:#b})"
    );
    assert_ne!(irq_cpu_mask, 0, "no VirtIO IRQ CPU was recorded");
    assert_eq!(
        irq_cpu_mask & !socket1_cpu_mask,
        0,
        "IRQ CPU mask {irq_cpu_mask:#b} exceeded socket1 mask {socket1_cpu_mask:#b}"
    );
    println!("VirtIO IRQ CPU mask {irq_cpu_mask:#b} within socket1 mask {socket1_cpu_mask:#b}");
    println!("ARCEOS_RISCV_PLIC_ROUTE_PASSED");
    Ok(())
}
