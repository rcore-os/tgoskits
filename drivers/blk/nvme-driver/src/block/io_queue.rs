use super::*;

const MAX_PRP_LIST_PAGES: usize = 1;

pub(super) struct NvmeBlockQueue {
    id: usize,
    name: &'static str,
    namespace: Namespace,
    dma: dma_api::DeviceDma,
    page_size: usize,
    max_transfer_bytes: Option<usize>,
    depth: usize,
    queue: NvmeQueue,
    state: NvmeQueueState,
}

pub(super) struct NvmeBlockQueueConfig {
    pub id: usize,
    pub depth: usize,
    pub name: &'static str,
    pub namespace: Namespace,
    /// Clone of the controller capability that covers this IO queue.
    pub dma: dma_api::DeviceDma,
    pub page_size: usize,
    pub max_transfer_bytes: Option<usize>,
}

struct NvmeQueueState {
    slots: Vec<RequestSlot>,
    free_cids: Vec<usize>,
    free_prp_lists: Vec<CoherentArray<u64>>,
    prp_pages: Vec<u64>,
}

struct RequestSlot {
    pending: bool,
    prp_list: Option<CoherentArray<u64>>,
    dma: Option<InFlightDma>,
}

struct PrpMapping {
    prp1: u64,
    prp2: u64,
    prp_list: Option<CoherentArray<u64>>,
}

impl NvmeBlockQueue {
    pub(super) fn new(
        config: NvmeBlockQueueConfig,
        queue: NvmeQueue,
        prp_lists: Vec<CoherentArray<u64>>,
    ) -> Self {
        let NvmeBlockQueueConfig {
            id,
            depth,
            name,
            namespace,
            dma,
            page_size,
            max_transfer_bytes,
        } = config;
        let mut slots = Vec::with_capacity(depth + 1);
        slots.resize_with(depth + 1, || RequestSlot {
            pending: false,
            prp_list: None,
            dma: None,
        });
        Self {
            id,
            name,
            namespace,
            dma,
            page_size,
            max_transfer_bytes,
            depth,
            queue,
            state: NvmeQueueState {
                slots,
                free_cids: (1..=depth).rev().collect(),
                free_prp_lists: prp_lists,
                prp_pages: Vec::with_capacity(page_size / core::mem::size_of::<u64>() + 1),
            },
        }
    }

    fn queue_info(&self) -> QueueInfo {
        QueueInfo {
            id: self.id,
            device: device_info(self.name, self.namespace),
            limits: limits(
                self.dma.info(),
                self.page_size,
                self.max_transfer_bytes,
                self.namespace,
                self.depth,
            ),
        }
    }

    fn stage_next(&mut self, requests: &mut OwnedRequestBatch) -> Result<RequestId, BlkError> {
        let Some(mut request) = requests.pop_front() else {
            return Err(BlkError::InvalidRequest);
        };
        if let Err(error) = validate_owned_request(self.queue_info(), &self.dma, &request) {
            requests.push_front(request);
            return Err(error);
        }

        let Some(cid) = self.state.free_cids.pop() else {
            requests.push_front(request);
            return Err(BlkError::Retry);
        };
        let mapping = match self
            .state
            .build_command(self.namespace, self.page_size, cid, &request)
        {
            Ok(mapping) => mapping,
            Err(error) => {
                self.state.free_cids.push(cid);
                requests.push_front(request);
                return Err(error);
            }
        };

        let dma = request.data.take().map(|dma| {
            // SAFETY: the backing is installed in the command slot before the
            // batch commit transfers ownership to the controller.
            unsafe { dma.into_in_flight() }
        });
        let slot = &mut self.state.slots[cid];
        slot.pending = true;
        slot.prp_list = mapping.prp_list;
        slot.dma = dma;
        self.queue.stage_io_data(mapping.command);
        Ok(RequestId::new(cid))
    }
}

impl NvmeQueueState {
    fn complete_one(
        &mut self,
        queue_id: usize,
        completion: NvmeCompletion,
        sink: &mut dyn CompletionSink,
    ) -> Result<(), BlkError> {
        let cid = usize::from(completion.command_id);
        let Some(slot) = self.slots.get_mut(cid) else {
            warn!(
                "nvme queue {} returned out-of-range command id {}",
                queue_id, cid
            );
            return Err(BlkError::Io);
        };
        if !slot.pending {
            warn!(
                "nvme queue {} returned completion for free command id {}",
                queue_id, cid
            );
            return Err(BlkError::Io);
        }

        let result = if completion.status.is_success() {
            Ok(())
        } else {
            warn!(
                "nvme queue {} request {} failed: status={:#x}, result={:#x}",
                queue_id, cid, completion.status.0, completion.result
            );
            Err(BlkError::Io)
        };
        let dma = slot.dma.take().map(|dma| {
            // SAFETY: consuming a CQ entry and advancing the CQ head is the
            // controller's terminal ownership handoff for this command id.
            unsafe { dma.complete_after_quiesce() }
        });
        if let Some(prp_list) = slot.prp_list.take() {
            self.free_prp_lists.push(prp_list);
        }
        slot.pending = false;
        self.free_cids.push(cid);
        sink.complete(CompletedRequest::new(RequestId::new(cid), result, dma));
        Ok(())
    }

    fn build_command(
        &mut self,
        namespace: Namespace,
        page_size: usize,
        cid: usize,
        request: &OwnedRequest,
    ) -> Result<BuiltCommand, BlkError> {
        let cid = u16::try_from(cid).map_err(|_| BlkError::InvalidRequest)?;
        match request.op {
            RequestOp::Read | RequestOp::Write => {
                let prp = self.build_prp_mapping(page_size, request)?;
                let command = match request.op {
                    RequestOp::Read => CommandSet::nvm_cmd_read_with_cid(
                        namespace.id,
                        prp.prp1,
                        prp.prp2,
                        request.lba,
                        request.block_count,
                        cid,
                    ),
                    RequestOp::Write => CommandSet::nvm_cmd_write_with_cid(
                        namespace.id,
                        prp.prp1,
                        prp.prp2,
                        request.lba,
                        request.block_count,
                        cid,
                    ),
                    _ => unreachable!(),
                };
                Ok(BuiltCommand {
                    command,
                    prp_list: prp.prp_list,
                })
            }
            RequestOp::Flush => Ok(BuiltCommand {
                command: CommandSet::nvm_cmd_flush_with_cid(namespace.id, cid),
                prp_list: None,
            }),
            RequestOp::WriteZeroes => Err(BlkError::NotSupported),
        }
    }

    fn build_prp_mapping(
        &mut self,
        page_size: usize,
        request: &OwnedRequest,
    ) -> Result<PrpMapping, BlkError> {
        let data = request.data.as_ref().ok_or(BlkError::InvalidRequest)?;
        let list_entries = page_size / core::mem::size_of::<u64>();
        let max_pages = list_entries
            .saturating_mul(MAX_PRP_LIST_PAGES)
            .saturating_add(1);
        let (prp_pages, free_prp_lists) = (&mut self.prp_pages, &mut self.free_prp_lists);
        let mut prps = PrpPageAccumulator::new(prp_pages, max_pages);
        for segment in data.segments() {
            prps.push_segment(segment.addr.as_u64(), segment.len.get(), page_size)?;
        }
        let pages = prps.into_pages();
        let prp1 = *pages.first().ok_or(BlkError::InvalidRequest)?;
        let prp2 = match pages.len() {
            1 => 0,
            2 => pages[1],
            _ => {
                let list_entries = page_size / core::mem::size_of::<u64>();
                if pages.len() - 1 > list_entries * MAX_PRP_LIST_PAGES {
                    return Err(BlkError::InvalidRequest);
                }
                let mut list = free_prp_lists.pop().ok_or(BlkError::Retry)?;
                for entry in 0..list_entries {
                    list.set_cpu(entry, 0);
                }
                for (entry, addr) in pages[1..].iter().copied().enumerate() {
                    list.set_cpu(entry, addr);
                }
                let addr = list.dma_addr().as_u64();
                return Ok(PrpMapping {
                    prp1,
                    prp2: addr,
                    prp_list: Some(list),
                });
            }
        };
        Ok(PrpMapping {
            prp1,
            prp2,
            prp_list: None,
        })
    }
}

impl HardwareQueue for NvmeBlockQueue {
    fn id(&self) -> usize {
        self.id
    }

    fn info(&self) -> QueueInfo {
        self.queue_info()
    }

    fn dma(&self) -> &dma_api::DeviceDma {
        &self.dma
    }

    fn submit_batch_owned(
        &mut self,
        requests: &mut OwnedRequestBatch,
        sink: &mut dyn SubmissionSink,
    ) -> BatchSubmitResult {
        let mut accepted = 0;
        let limit = self.queue_info().limits.max_submit_batch;
        while accepted < limit && !requests.is_empty() {
            match self.stage_next(requests) {
                Ok(id) => {
                    sink.accepted(id);
                    accepted += 1;
                }
                Err(BlkError::Retry) => {
                    return BatchSubmitResult::new(accepted, BatchSubmitDisposition::QueueFull);
                }
                Err(error) => {
                    return BatchSubmitResult::new(accepted, BatchSubmitDisposition::Fatal(error));
                }
            }
        }
        BatchSubmitResult::new(accepted, BatchSubmitDisposition::Continue)
    }

    fn commit_submissions(&mut self) -> Result<(), BlkError> {
        self.queue.commit_io_submissions();
        Ok(())
    }

    fn drain_completions(&mut self, sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        let mut drained = false;
        let mut first_error = None;
        while let Some(completion) = self.queue.take_completion_after_irq() {
            drained = true;
            if let Err(error) = self.state.complete_one(self.id, completion, sink) {
                first_error.get_or_insert(error);
            }
        }
        if drained {
            self.queue.commit_completion_head();
        }
        first_error.map_or(Ok(()), Err)
    }

    fn shutdown(&mut self, sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        for cid in 1..self.state.slots.len() {
            let slot = &mut self.state.slots[cid];
            if !slot.pending {
                continue;
            }
            let dma = slot.dma.take().map(|dma| {
                // SAFETY: the runtime calls queue shutdown only after the
                // controller has confirmed CC.EN=0/CSTS.RDY=0.
                unsafe { dma.complete_after_quiesce() }
            });
            if let Some(prp_list) = slot.prp_list.take() {
                self.state.free_prp_lists.push(prp_list);
            }
            slot.pending = false;
            sink.complete(CompletedRequest::new(
                RequestId::new(cid),
                Err(BlkError::Io),
                dma,
            ));
        }
        self.state.free_cids = (1..=self.depth).rev().collect();
        Ok(())
    }
}

struct BuiltCommand {
    command: CommandSet,
    prp_list: Option<CoherentArray<u64>>,
}

pub(super) fn alloc_prp_lists(nvme: &Nvme, depth: usize) -> NvmeResult<Vec<CoherentArray<u64>>> {
    let mut lists = Vec::with_capacity(depth);
    for _ in 0..depth {
        lists.push(nvme.alloc_prp_list()?);
    }
    Ok(lists)
}

struct PrpPageAccumulator<'a> {
    pages: &'a mut Vec<u64>,
    max_pages: usize,
    last_end: Option<u64>,
    current_page_end: Option<u64>,
}

impl<'a> PrpPageAccumulator<'a> {
    fn new(pages: &'a mut Vec<u64>, max_pages: usize) -> Self {
        pages.clear();
        Self {
            pages,
            max_pages,
            last_end: None,
            current_page_end: None,
        }
    }

    fn into_pages(self) -> &'a [u64] {
        self.pages.as_slice()
    }

    fn push_segment(&mut self, addr: u64, len: usize, page_size: usize) -> Result<(), BlkError> {
        if !page_size.is_power_of_two() || page_size < core::mem::size_of::<u64>() || len == 0 {
            return Err(BlkError::InvalidRequest);
        }
        let page_size = u64::try_from(page_size).map_err(|_| BlkError::InvalidRequest)?;
        let end = addr
            .checked_add(u64::try_from(len).map_err(|_| BlkError::InvalidRequest)?)
            .ok_or(BlkError::InvalidRequest)?;
        let mut cursor = addr;

        while cursor < end {
            self.ensure_page_entry(cursor, page_size)?;
            let page_end = self.current_page_end.ok_or(BlkError::InvalidRequest)?;
            let chunk_end = page_end.min(end);
            if chunk_end <= cursor {
                return Err(BlkError::InvalidRequest);
            }
            cursor = chunk_end;
            self.last_end = Some(cursor);
        }
        Ok(())
    }

    fn ensure_page_entry(&mut self, cursor: u64, page_size: u64) -> Result<(), BlkError> {
        let Some(last_end) = self.last_end else {
            // Only the very first PRP entry may carry an intra-page offset.
            return self.push_page(cursor, page_size);
        };
        let current_page_end = self.current_page_end.ok_or(BlkError::InvalidRequest)?;
        if last_end != current_page_end {
            // Until the current controller page ends, the next segment must
            // continue seamlessly with no intra-page hole.
            if cursor != last_end {
                return Err(BlkError::InvalidRequest);
            }
            return Ok(());
        }
        // At a completed controller page boundary, the next PRP entry may jump
        // to any lower or higher page-aligned device address in logical order.
        if !cursor.is_multiple_of(page_size) {
            return Err(BlkError::InvalidRequest);
        }
        self.push_page(cursor, page_size)
    }

    fn push_page(&mut self, addr: u64, page_size: u64) -> Result<(), BlkError> {
        if self.pages.len() >= self.max_pages {
            return Err(BlkError::InvalidRequest);
        }
        let page_base = addr / page_size * page_size;
        let page_end = page_base
            .checked_add(page_size)
            .ok_or(BlkError::InvalidRequest)?;
        self.pages.push(addr);
        self.current_page_end = Some(page_end);
        Ok(())
    }
}

pub(super) fn limits(
    dma: dma_api::DmaDeviceInfo,
    page_size: usize,
    controller_max_transfer_bytes: Option<usize>,
    namespace: Namespace,
    max_inflight: usize,
) -> QueueLimits {
    let lba_size = namespace.lba_size.max(1);
    let prp_entries = page_size / core::mem::size_of::<u64>();
    let prp_capacity_bytes =
        page_size.saturating_mul(prp_entries.saturating_mul(MAX_PRP_LIST_PAGES));
    let max_bytes = controller_max_transfer_bytes.map_or(prp_capacity_bytes, |max_transfer| {
        prp_capacity_bytes.min(max_transfer)
    });
    let max_blocks = max_bytes
        .checked_div(lba_size)
        .unwrap_or_default()
        .min(u16::MAX as usize + 1) as u32;
    let max_bytes = (max_blocks as usize).saturating_mul(lba_size);
    let prp_max_pages = prp_entries
        .saturating_mul(MAX_PRP_LIST_PAGES)
        .saturating_add(1);
    let current = dma.constraints();
    let max_segments = current
        .max_segments
        .map_or(prp_max_pages, |limit| limit.get().min(prp_max_pages))
        .max(1);
    let mut queue_constraints = dma_api::DmaConstraints::new(u64::MAX)
        .with_align(lba_size)
        .with_max_segment_size(max_bytes);
    if let Some(max_segments) = core::num::NonZeroUsize::new(max_segments) {
        queue_constraints = queue_constraints.with_max_segments(max_segments);
    }
    let dma = dma.with_constraints(current.intersect(queue_constraints));
    QueueLimits {
        dma,
        dma_length_alignment: lba_size,
        max_inflight: max_inflight.max(1),
        max_submit_batch: max_inflight.max(1),
        max_blocks_per_request: max_blocks,
        max_write_zeroes_blocks: 0,
        max_segments,
        supported_flags: RequestFlags::NONE,
        supports_flush: true,
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use dma_api::CoherentArray;
    use rdif_block::{
        BlkError, CompletedRequest, CompletionSink, DeviceInfo, OwnedRequest, RequestFlags,
        RequestOp, validate_owned_request_shape,
    };

    use super::{MAX_PRP_LIST_PAGES, NvmeQueueState, PrpPageAccumulator, RequestSlot, limits};
    use crate::{Namespace, queue::NvmeCompletion};

    #[derive(Default)]
    struct RecordingSink {
        completions: usize,
    }

    impl CompletionSink for RecordingSink {
        fn complete(&mut self, _request: CompletedRequest) {
            self.completions += 1;
        }
    }

    fn empty_queue_state(depth: usize) -> NvmeQueueState {
        let mut slots = Vec::with_capacity(depth + 1);
        slots.resize_with(depth + 1, || RequestSlot {
            pending: false,
            prp_list: None,
            dma: None,
        });
        NvmeQueueState {
            slots,
            free_cids: (1..=depth).rev().collect(),
            free_prp_lists: Vec::<CoherentArray<u64>>::new(),
            prp_pages: Vec::new(),
        }
    }

    #[test]
    fn invalid_completion_id_fails_the_queue_instead_of_being_silently_dropped() {
        let mut state = empty_queue_state(1);
        let mut sink = RecordingSink::default();

        let free_cid = NvmeCompletion {
            command_id: 1,
            ..NvmeCompletion::default()
        };
        assert_eq!(
            state.complete_one(0, free_cid, &mut sink),
            Err(BlkError::Io)
        );
        let out_of_range = NvmeCompletion {
            command_id: 2,
            ..NvmeCompletion::default()
        };
        assert_eq!(
            state.complete_one(0, out_of_range, &mut sink),
            Err(BlkError::Io)
        );
        assert_eq!(sink.completions, 0);
    }

    #[test]
    fn queue_limits_enforce_lba_alignment_and_controller_transfer_limit() {
        let namespace = Namespace {
            id: 1,
            lba_size: 512,
            lba_count: 1024,
            metadata_size: 0,
        };
        let limits = limits(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                dma_api::DmaConstraints::new(u64::MAX)
                    .with_align(1024)
                    .with_boundary(1024 * 1024)
                    .with_max_segment_size(256 * 1024),
            ),
            4096,
            Some(512 * 1024),
            namespace,
            8,
        );

        assert_eq!(limits.dma.coherency(), dma_api::DmaCoherency::Coherent);
        assert_eq!(limits.dma.constraints().align, 1024);
        assert_eq!(limits.dma.constraints().boundary, Some(1024 * 1024));
        assert_eq!(limits.dma_length_alignment, 512);
        assert_eq!(limits.max_blocks_per_request, 1024);
        assert_eq!(limits.dma.constraints().max_segment_size, Some(256 * 1024));
        assert_eq!(
            limits.max_segments,
            4096 / core::mem::size_of::<u64>() * MAX_PRP_LIST_PAGES + 1
        );
        assert_eq!(limits.max_submit_batch, 8);
        assert!(limits.supports_flush);
    }

    #[test]
    fn request_limits_respect_controller_and_prp_capacities() {
        let namespace = Namespace {
            id: 1,
            lba_size: 16 * 1024,
            lba_count: 1024,
            metadata_size: 0,
        };
        let controller_limits = limits(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                dma_api::DmaConstraints::new(u64::MAX),
            ),
            4096,
            Some(8 * 1024),
            namespace,
            8,
        );
        let request = OwnedRequest {
            op: RequestOp::Read,
            lba: 0,
            block_count: 1,
            data: None,
            flags: RequestFlags::NONE,
        };

        assert_eq!(controller_limits.max_blocks_per_request, 0);
        assert_eq!(
            validate_owned_request_shape(
                DeviceInfo::new(namespace.lba_count, namespace.lba_size),
                controller_limits,
                &request,
            ),
            Err(BlkError::InvalidBlockIndex(0))
        );

        let namespace = Namespace {
            id: 1,
            lba_size: 512,
            lba_count: 1024 * 1024,
            metadata_size: 0,
        };
        let page_size = 4096;
        let prp_limits = limits(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                dma_api::DmaConstraints::new(u64::MAX),
            ),
            page_size,
            None,
            namespace,
            8,
        );
        let max_request_bytes = prp_limits.max_blocks_per_request as usize * namespace.lba_size;
        let list_entries = page_size / core::mem::size_of::<u64>();
        let page_count = {
            let mut pages = Vec::new();
            let mut accumulator =
                PrpPageAccumulator::new(&mut pages, list_entries * MAX_PRP_LIST_PAGES + 1);
            assert_eq!(
                accumulator.push_segment(0x1e00, max_request_bytes, page_size),
                Ok(())
            );
            accumulator.into_pages().len()
        };

        assert!(page_count - 1 <= list_entries * MAX_PRP_LIST_PAGES);
        assert!(max_request_bytes <= page_size * list_entries * MAX_PRP_LIST_PAGES);
    }

    #[test]
    fn prp_pages_split_at_controller_page_boundaries() {
        let mut scratch = Vec::new();
        let mut pages = PrpPageAccumulator::new(
            &mut scratch,
            4096 / core::mem::size_of::<u64>() * MAX_PRP_LIST_PAGES + 1,
        );

        pages.push_segment(0x1800, 4096, 4096).unwrap();

        assert_eq!(pages.into_pages(), [0x1800, 0x2000]);
    }

    #[test]
    fn prp_pages_coalesce_contiguous_split_segments() {
        let mut scratch = Vec::new();
        let mut pages = PrpPageAccumulator::new(
            &mut scratch,
            4096 / core::mem::size_of::<u64>() * MAX_PRP_LIST_PAGES + 1,
        );

        pages.push_segment(0x1000, 4096, 4096).unwrap();
        pages.push_segment(0x2000, 2048, 4096).unwrap();
        pages.push_segment(0x2800, 2048, 4096).unwrap();

        assert_eq!(pages.into_pages(), [0x1000, 0x2000]);
    }

    #[test]
    fn prp_pages_reject_unaligned_non_contiguous_segment() {
        let mut scratch = Vec::new();
        let mut pages = PrpPageAccumulator::new(
            &mut scratch,
            4096 / core::mem::size_of::<u64>() * MAX_PRP_LIST_PAGES + 1,
        );

        pages.push_segment(0x1000, 2048, 4096).unwrap();

        assert!(pages.push_segment(0x2800, 512, 4096).is_err());
    }

    #[test]
    fn prp_pages_allow_descending_cross_page_jumps_in_logical_order() {
        let mut scratch = Vec::new();
        let max_pages = 4096 / core::mem::size_of::<u64>() * MAX_PRP_LIST_PAGES + 1;
        let mut pages = PrpPageAccumulator::new(&mut scratch, max_pages);

        pages.push_segment(0x5800, 2048, 4096).unwrap();
        pages.push_segment(0x2000, 4096, 4096).unwrap();
        pages.push_segment(0x1000, 4096, 4096).unwrap();

        assert_eq!(pages.into_pages(), [0x5800, 0x2000, 0x1000]);
    }

    #[test]
    fn prp_pages_reject_intra_page_holes_and_capacity_overflow() {
        let mut scratch = Vec::new();
        let max_pages = 4096 / core::mem::size_of::<u64>() * MAX_PRP_LIST_PAGES + 1;

        for (first, second) in [
            ((0x1000, 2048), (0x1a00, 512)),
            ((0x1000, 2048), (0x2000, 2048)),
            ((0x5000, 2048), (0x2000, 2048)),
            ((0x1000, 2048), (0x1000, 2048)),
        ] {
            let mut pages = PrpPageAccumulator::new(&mut scratch, max_pages);
            pages.push_segment(first.0, first.1, 4096).unwrap();
            assert_eq!(
                pages.push_segment(second.0, second.1, 4096),
                Err(BlkError::InvalidRequest),
                "hole or overlap {first:?} -> {second:?} must be rejected"
            );
        }

        let mut pages = PrpPageAccumulator::new(&mut scratch, max_pages);
        for index in 0..max_pages {
            let addr = ((max_pages - index) as u64) * 4096;
            pages.push_segment(addr, 4096, 4096).unwrap();
        }
        assert_eq!(pages.into_pages().len(), max_pages);

        let mut overflow = PrpPageAccumulator::new(&mut scratch, max_pages);
        for index in 0..max_pages {
            overflow
                .push_segment((index as u64 + 1) * 4096, 4096, 4096)
                .unwrap();
        }
        assert_eq!(
            overflow.push_segment(0x90_0000, 4096, 4096),
            Err(BlkError::InvalidRequest)
        );
    }

    #[test]
    fn queue_limits_narrow_max_segments_with_device_constraints() {
        let namespace = Namespace {
            id: 1,
            lba_size: 4096,
            lba_count: 1024,
            metadata_size: 0,
        };
        let limits = limits(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                dma_api::DmaConstraints::new(u64::MAX)
                    .with_max_segments(core::num::NonZeroUsize::new(8).unwrap()),
            ),
            4096,
            None,
            namespace,
            4,
        );
        assert_eq!(limits.max_segments, 8);
        assert_eq!(
            limits.dma.constraints().max_segments,
            core::num::NonZeroUsize::new(8)
        );
    }

    #[test]
    fn build_prp_mapping_retries_without_losing_data_when_prp_list_pool_is_empty() {
        use alloc::{
            alloc::{alloc_zeroed, dealloc},
            boxed::Box,
        };
        use core::{
            alloc::Layout,
            num::NonZeroUsize,
            ptr::NonNull,
            sync::atomic::{AtomicUsize, Ordering},
        };

        struct ThreeAddrDma(AtomicUsize);
        unsafe impl dma_api::DmaAllocation for ThreeAddrDma {
            fn page_size(&self) -> usize {
                4096
            }
            unsafe fn alloc_contiguous(
                &self,
                _constraints: dma_api::DmaConstraints,
                layout: Layout,
            ) -> Result<dma_api::DmaAllocHandle, dma_api::DmaError> {
                const ADDRS: [u64; 3] = [0x9000, 0x5000, 0x2000];
                let addr = ADDRS[self.0.fetch_add(1, Ordering::Relaxed)];
                let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })
                    .ok_or(dma_api::DmaError::NoMemory)?;
                Ok(unsafe {
                    dma_api::DmaAllocHandle::new(ptr, ptr, dma_api::DmaAddr::from(addr), layout)
                })
            }
            unsafe fn dealloc_contiguous(
                &self,
                handle: dma_api::DmaAllocHandle,
            ) -> Result<(), dma_api::DmaError> {
                unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
                Ok(())
            }
            unsafe fn alloc_coherent(
                &self,
                _constraints: dma_api::DmaConstraints,
                _layout: Layout,
            ) -> Result<dma_api::DmaAllocHandle, dma_api::DmaError> {
                Err(dma_api::DmaError::NoMemory)
            }
            unsafe fn dealloc_coherent(
                &self,
                _handle: dma_api::DmaAllocHandle,
            ) -> Result<(), dma_api::DmaError> {
                Ok(())
            }
        }
        unsafe impl dma_api::DmaStreaming for ThreeAddrDma {
            unsafe fn map_streaming(
                &self,
                _constraints: dma_api::DmaConstraints,
                _addr: NonNull<u8>,
                _size: NonZeroUsize,
                _direction: dma_api::DmaDirection,
            ) -> Result<dma_api::DmaMapHandle, dma_api::DmaError> {
                Err(dma_api::DmaError::NoMemory)
            }
            unsafe fn unmap_streaming(
                &self,
                _handle: dma_api::DmaMapHandle,
            ) -> Result<(), dma_api::DmaError> {
                Ok(())
            }
        }
        impl dma_api::DmaBinding for ThreeAddrDma {}
        impl dma_api::DmaCache for ThreeAddrDma {}

        let op = Box::leak(Box::new(ThreeAddrDma(AtomicUsize::new(0))));
        let dma = dma_api::DeviceDma::new(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                dma_api::DmaConstraints::new(u64::MAX).with_align(4096),
            ),
            op,
        );
        let page = NonZeroUsize::new(4096).unwrap();
        let buffers = alloc::vec![
            dma_api::CpuDmaBuffer::new_zero(&dma, page, 4096, dma_api::DmaDirection::ToDevice)
                .unwrap(),
            dma_api::CpuDmaBuffer::new_zero(&dma, page, 4096, dma_api::DmaDirection::ToDevice)
                .unwrap(),
            dma_api::CpuDmaBuffer::new_zero(&dma, page, 4096, dma_api::DmaDirection::ToDevice)
                .unwrap(),
        ];
        let prepared = dma_api::PreparedDma::prepare_scatter(
            &dma,
            dma_api::DmaDirection::ToDevice,
            buffers,
            NonZeroUsize::new(3).unwrap(),
        )
        .unwrap();
        let request = OwnedRequest {
            op: RequestOp::Write,
            lba: 0,
            block_count: 3,
            data: Some(prepared),
            flags: RequestFlags::NONE,
        };
        let mut state = empty_queue_state(1);

        // Two-page descending works without any PRP list; three pages require a list.
        assert!(matches!(
            state.build_prp_mapping(4096, &request),
            Err(BlkError::Retry)
        ));
        assert_eq!(request.data.as_ref().unwrap().segments().len(), 3);
    }
}
