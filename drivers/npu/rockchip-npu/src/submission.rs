//! Serialized PC command publication and matched completion.

use alloc::vec::Vec;
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, Ordering},
};

use tock_registers::interfaces::Readable;

use crate::{
    JobMode, RKNPU_CORE_AUTO_MASK, RKNPU_CORE0_MASK, RKNPU_CORE1_MASK, RKNPU_CORE2_MASK,
    RKNPU_MAX_CORES, Rknpu, RknpuError, RknpuTask, SubmitBase, SubmitRef, core_mask_from_index,
    ioctrl::RknpuSubmit,
    registers::{RknpuCore, consts::INT_CLEAR_ALL, pc_register_amount, rknpu_fuzz_status},
};

const RKNN_NPU_CORE_ALL: u32 = 0xffff;
const PC_DMA_FAULTS: u32 = 0x3000;
const NANOS_PER_MILLISECOND: u64 = 1_000_000;
static LOGGED_SUBMIT_CORE_LAYOUT: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
struct CoreSubmitState {
    core_idx: usize,
    task_iter: usize,
    task_end: usize,
    inflight: Option<Chunk>,
}

#[derive(Debug)]
struct Chunk {
    last_task: usize,
    int_mask: u32,
}

pub(super) struct UnfinishedSubmission {
    states: Vec<CoreSubmitState>,
    faulted: bool,
}

#[derive(Clone, Copy)]
struct SubmitDeadline(u64);

impl Rknpu {
    /// Synchronously runs a snapshot of raw PC tasks.
    ///
    /// `before_publish` is called once, after validation and before the first
    /// command write. A callback error prevents submission. If the call times out, only already-published chunks may
    /// still be running. The ABI timeout is in milliseconds.
    ///
    /// # Safety
    /// The caller must authorize the producer and own all DMA accesses before
    /// `before_publish` succeeds. It must retain those accesses, including on
    /// errors, until [`Self::reap_submission`] confirms that none can continue.
    /// Do not service or reset the PC engines concurrently. `clock` must be
    /// monotonic in nanoseconds; neither callback may unwind.
    pub unsafe fn submit_rawio(
        &mut self,
        args: &mut RknpuSubmit,
        tasks: &mut [RknpuTask],
        clock: &mut impl FnMut() -> u64,
        before_publish: impl FnOnce() -> Result<(), RknpuError>,
    ) -> Result<(), RknpuError> {
        self.reap_submission()?;
        let mut states = self.prepare_submission(args, tasks)?;
        let start_ns = clock();
        let deadline = SubmitDeadline::from_timeout(start_ns, args.timeout);
        for state in &states {
            self.clear_pending_interrupts(state.core_idx, deadline, clock)?;
        }

        before_publish()?;
        let result = self.run_chunks(&mut states, args, tasks, deadline, clock);
        if states.iter().any(|state| state.inflight.is_some()) {
            self.unfinished = Some(UnfinishedSubmission {
                states,
                faulted: result != Err(RknpuError::Timeout),
            });
        }

        result?;
        args.task_counter = args.task_number;
        args.hw_elapse_time = i64::try_from(clock().saturating_sub(start_ns)).unwrap_or(i64::MAX);
        Ok(())
    }

    /// Confirms that all published chunks have stopped, without starting any
    /// unpublished work or modifying descriptors from the earlier call.
    ///
    /// A busy return is retryable. A fault has no stop proof: subsequent calls
    /// continue returning an error and the caller must isolate the accesses.
    pub fn reap_submission(&mut self) -> Result<(), RknpuError> {
        let Some(submission) = &mut self.unfinished else {
            return Ok(());
        };
        if submission.faulted {
            return Err(RknpuError::TaskError);
        }
        for state in &mut submission.states {
            if let Err(error) = state.poll(&self.base[state.core_idx]) {
                submission.faulted = true;
                return Err(error);
            }
        }
        if submission
            .states
            .iter()
            .any(|state| state.inflight.is_some())
        {
            return Err(RknpuError::DeviceBusy);
        }
        self.unfinished = None;
        Ok(())
    }

    /// Normalizes and validates the core mask before a submission is read.
    /// Callers inspecting task ranges must use the returned mask.
    pub fn normalize_core_mask(&mut self, requested_mask: u32) -> Result<u32, RknpuError> {
        let core_mask = match requested_mask {
            RKNPU_CORE_AUTO_MASK => self.select_auto_core_mask()?,
            RKNN_NPU_CORE_ALL => self.data.core_mask,
            mask if mask & !self.data.core_mask == 0 => mask,
            _ => return Err(RknpuError::InvalidParameter),
        };
        if matches!(
            core_mask,
            RKNPU_CORE0_MASK | RKNPU_CORE1_MASK | RKNPU_CORE2_MASK
        ) || core_mask == RKNPU_CORE0_MASK | RKNPU_CORE1_MASK
            || core_mask == RKNPU_CORE0_MASK | RKNPU_CORE1_MASK | RKNPU_CORE2_MASK
        {
            return Ok(core_mask);
        }
        Err(RknpuError::InvalidParameter)
    }

    fn prepare_submission(
        &mut self,
        args: &RknpuSubmit,
        tasks: &[RknpuTask],
    ) -> Result<Vec<CoreSubmitState>, RknpuError> {
        let core_mask = self.normalize_core_mask(args.core_mask)?;
        let core_count = core_mask.count_ones() as usize;
        let mut states = Vec::new();
        states
            .try_reserve_exact(core_count)
            .map_err(|_| RknpuError::OutOfMemory)?;
        for core_idx in 0..RKNPU_MAX_CORES {
            if core_mask & core_mask_from_index(core_idx) == 0 {
                continue;
            }
            if self.base.get(core_idx).is_none() {
                return Err(RknpuError::InvalidParameter);
            }
            let subcore = args.subcore_task[if core_count == 3 {
                core_idx + 2
            } else {
                core_idx
            }];
            let (start, count) = if subcore.task_number != 0 {
                (subcore.task_start, subcore.task_number)
            } else if core_count == 1 && args.task_number != 0 {
                (args.task_start, args.task_number)
            } else {
                return Err(RknpuError::InvalidParameter);
            };
            let task_iter = start as usize;
            let task_end = task_iter
                .checked_add(count as usize)
                .ok_or(RknpuError::InvalidParameter)?;
            let selected = tasks
                .get(task_iter..task_end)
                .ok_or(RknpuError::InvalidParameter)?;
            for chunk in selected.chunks(self.data.max_submit_number as usize) {
                self.chunk_command(core_idx, args, chunk)?;
            }
            states.push(CoreSubmitState {
                core_idx,
                task_iter,
                task_end,
                inflight: None,
            });
        }
        if !LOGGED_SUBMIT_CORE_LAYOUT.swap(true, Ordering::Relaxed) {
            warn!(
                "rknpu submit: core_mask={core_mask:#x} active_cores={core_count} \
                 subcore_layout={states:?}"
            );
        }
        Ok(states)
    }

    fn clear_pending_interrupts(
        &self,
        core_idx: usize,
        deadline: SubmitDeadline,
        clock: &mut impl FnMut() -> u64,
    ) -> Result<(), RknpuError> {
        let core = &self.base[core_idx];
        core.pc().clean_interrupts();
        mbarrier::mb();
        poll_until_ready(deadline, clock, || {
            Ok((core.pc().interrupt_raw_status.get() & INT_CLEAR_ALL == 0).then_some(()))
        })
    }

    fn run_chunks(
        &mut self,
        states: &mut [CoreSubmitState],
        args: &RknpuSubmit,
        tasks: &mut [RknpuTask],
        deadline: SubmitDeadline,
        clock: &mut impl FnMut() -> u64,
    ) -> Result<(), RknpuError> {
        for state in states.iter_mut() {
            self.submit_next_chunk(state, args, tasks)?;
        }
        loop {
            let mut done = true;
            for state in states.iter_mut() {
                if let Some((last_task, int_status)) = state.poll(&self.base[state.core_idx])? {
                    tasks[last_task].int_status = int_status;
                }
                done &= state.inflight.is_none() && state.task_iter == state.task_end;
            }
            if done {
                return Ok(());
            }
            if deadline.expired(clock()) {
                return Err(RknpuError::Timeout);
            }
            for state in states.iter_mut() {
                if state.inflight.is_none()
                    && state.task_iter < state.task_end
                    && self.base[state.core_idx].pc().interrupt_raw_status.get() & INT_CLEAR_ALL
                        == 0
                {
                    // The previous acknowledgement is visible before the next
                    // command can start, so its completion cannot be reused.
                    self.submit_next_chunk(state, args, tasks)?;
                }
            }
            spin_loop();
        }
    }

    fn select_auto_core_mask(&mut self) -> Result<u32, RknpuError> {
        let base_index = self.auto_core_cursor % RKNPU_MAX_CORES;
        self.auto_core_cursor = self.auto_core_cursor.wrapping_add(1);
        for offset in 0..RKNPU_MAX_CORES {
            let mask = core_mask_from_index((base_index + offset) % RKNPU_MAX_CORES);
            if self.data.core_mask & mask != 0 {
                return Ok(mask);
            }
        }
        Err(RknpuError::InvalidParameter)
    }

    fn chunk_command(
        &self,
        core_idx: usize,
        args: &RknpuSubmit,
        tasks: &[RknpuTask],
    ) -> Result<SubmitRef, RknpuError> {
        let first = tasks.first().ok_or(RknpuError::InvalidParameter)?;
        let int_mask = tasks.last().ok_or(RknpuError::InvalidParameter)?.int_mask;
        let task_base_addr =
            u32::try_from(args.task_base_addr).map_err(|_| RknpuError::InvalidParameter)?;
        let regcmd_base_addr =
            u32::try_from(first.regcmd_addr).map_err(|_| RknpuError::InvalidParameter)?;
        if int_mask == 0
            || int_mask != rknpu_fuzz_status(int_mask)
            || !task_base_addr.is_multiple_of(16)
            || !regcmd_base_addr.is_multiple_of(8)
        {
            return Err(RknpuError::InvalidParameter);
        }
        pc_register_amount(&self.data, first.regcfg_amount)?;
        Ok(SubmitRef {
            base: SubmitBase {
                flags: JobMode::from_bits_retain(args.flags),
                task_base_addr,
                core_idx,
                int_mask,
                int_clear: first.int_mask,
                regcfg_amount: first.regcfg_amount,
            },
            task_number: tasks.len(),
            regcmd_base_addr,
        })
    }

    fn submit_next_chunk(
        &mut self,
        state: &mut CoreSubmitState,
        args: &RknpuSubmit,
        tasks: &[RknpuTask],
    ) -> Result<(), RknpuError> {
        let end = state.task_iter
            + (state.task_end - state.task_iter).min(self.data.max_submit_number as usize);
        let job = self.chunk_command(state.core_idx, args, &tasks[state.task_iter..end])?;
        state.inflight = Some(Chunk {
            last_task: end - 1,
            int_mask: job.base.int_mask,
        });
        self.base[state.core_idx].submit_pc(&self.data, &job)?;
        state.task_iter = end;
        Ok(())
    }
}

impl CoreSubmitState {
    fn poll(&mut self, core: &RknpuCore) -> Result<Option<(usize, u32)>, RknpuError> {
        let Some(chunk) = &self.inflight else {
            return Ok(None);
        };
        let masked = core.pc().interrupt_status.get();
        let raw = core.pc().interrupt_raw_status.get();
        let status = rknpu_fuzz_status(masked);
        if (raw | masked) & PC_DMA_FAULTS != 0 {
            warn!(
                "rknpu core {} DMA fault: raw={raw:#x} masked={masked:#x}",
                self.core_idx
            );
            return Err(RknpuError::HardwareFault);
        }
        if status == 0 {
            return Ok(None);
        }
        if status != chunk.int_mask {
            warn!(
                "rknpu core {} status={status:#x}, expected {:#x}",
                self.core_idx, chunk.int_mask
            );
            return Err(RknpuError::TaskError);
        }
        core.pc().clean_interrupts();
        mbarrier::mb();
        let last_task = chunk.last_task;
        self.inflight = None;
        Ok(Some((last_task, status)))
    }
}

impl SubmitDeadline {
    fn from_timeout(start_ns: u64, timeout_ms: u32) -> Self {
        Self(start_ns.saturating_add(u64::from(timeout_ms) * NANOS_PER_MILLISECOND))
    }

    fn expired(self, now_ns: u64) -> bool {
        now_ns >= self.0
    }
}

fn poll_until_ready<T>(
    deadline: SubmitDeadline,
    clock: &mut impl FnMut() -> u64,
    mut poll: impl FnMut() -> Result<Option<T>, RknpuError>,
) -> Result<T, RknpuError> {
    loop {
        if let Some(value) = poll()? {
            return Ok(value);
        }
        if deadline.expired(clock()) {
            return Err(RknpuError::Timeout);
        }
        spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use core::{cell::UnsafeCell, ptr::NonNull};

    use super::*;
    use crate::{RknpuConfig, RknpuType, ioctrl::RknpuSubcoreTask};

    const PC_CMD_ADDR: usize = 0x10;
    const PC_MASKED_STATUS: usize = 0x28;
    const PC_RAW_STATUS: usize = 0x2c;
    const EXPECTED_COMPLETION: u32 = 0x3;

    #[test]
    fn invalid_later_chunk_is_rejected_before_any_publication() {
        let mmio = FakeCore::new();
        let mut npu = fake_npu(&[&mmio]);
        npu.data.max_submit_number = 1;
        let mut args = submit_args();
        args.task_number = 2;
        let mut tasks = [task(0x2000), task(1 << 32)];
        // SAFETY: the fixture only updates private RAM, never starts real DMA.
        let result = unsafe {
            npu.submit_rawio(&mut args, &mut tasks, &mut || 0, || {
                panic!("an invalid task list must not be published")
            })
        };
        assert_eq!(result, Err(RknpuError::InvalidParameter));
        assert_eq!(mmio.read(PC_CMD_ADDR), 0);

        tasks[1] = task(0x4000);
        // SAFETY: the callback rejects publication; the fixture uses private RAM.
        let result = unsafe {
            npu.submit_rawio(&mut args, &mut tasks, &mut || 0, || {
                Err(RknpuError::HardwareFault)
            })
        };
        assert_eq!(result, Err(RknpuError::HardwareFault));
        assert_eq!(mmio.read(PC_CMD_ADDR), 0);
    }

    #[test]
    fn completion_after_seven_milliseconds_is_within_abi_timeout() {
        let mmio = FakeCore::new();
        let mut npu = fake_npu(&[&mmio]);
        let mut args = submit_args();
        args.timeout = 6_000;
        let mut tasks = [task(0x2000)];
        let mut first = true;
        let mut clock = || {
            if core::mem::take(&mut first) {
                return 0;
            }
            assert_eq!(mmio.read(PC_CMD_ADDR), 0x2000);
            mmio.write(PC_MASKED_STATUS, EXPECTED_COMPLETION);
            7 * NANOS_PER_MILLISECOND
        };
        // SAFETY: no real commands can run on the fixture.
        unsafe { npu.submit_rawio(&mut args, &mut tasks, &mut clock, || Ok(())) }.unwrap();
        assert_eq!(args.hw_elapse_time, (7 * NANOS_PER_MILLISECOND) as i64);
        let status = tasks[0].int_status;
        assert_eq!(status, EXPECTED_COMPLETION);
    }

    #[test]
    fn already_visible_completion_wins_at_deadline() {
        let mmio = FakeCore::new();
        let mut npu = fake_npu(&[&mmio]);
        let mut args = submit_args();
        let mut tasks = [task(0x2000)];
        let mut sample = 0;
        let mut clock = || {
            sample += 1;
            match sample {
                1 => 0,
                2 => {
                    mmio.write(PC_MASKED_STATUS, EXPECTED_COMPLETION);
                    NANOS_PER_MILLISECOND - 1
                }
                _ => NANOS_PER_MILLISECOND,
            }
        };
        // SAFETY: no real commands can run on the fixture.
        unsafe { npu.submit_rawio(&mut args, &mut tasks, &mut clock, || Ok(())) }.unwrap();
        assert_eq!(args.hw_elapse_time, NANOS_PER_MILLISECOND as i64);
    }

    #[test]
    fn late_completion_requires_all_published_cores_and_never_starts_pending_chunks() {
        let core0 = FakeCore::new();
        let core1 = FakeCore::new();
        let mut npu = fake_npu(&[&core0, &core1]);
        npu.data.max_submit_number = 1;
        let mut args = submit_args();
        args.core_mask = RKNPU_CORE0_MASK | RKNPU_CORE1_MASK;
        args.subcore_task[0] = RknpuSubcoreTask {
            task_start: 0,
            task_number: 2,
        };
        args.subcore_task[1] = RknpuSubcoreTask {
            task_start: 2,
            task_number: 1,
        };
        let mut tasks = [task(0x2000), task(0x3000), task(0x4000)];
        let mut first = true;
        let mut clock = || {
            if core::mem::take(&mut first) {
                0
            } else {
                NANOS_PER_MILLISECOND
            }
        };

        // SAFETY: no real commands can run on the fixture.
        let result = unsafe {
            npu.submit_rawio(&mut args, &mut tasks, &mut clock, || {
                assert_eq!(core0.read(PC_CMD_ADDR), 0);
                assert_eq!(core1.read(PC_CMD_ADDR), 0);
                Ok(())
            })
        };
        assert_eq!(result, Err(RknpuError::Timeout));
        assert_eq!(core0.read(PC_CMD_ADDR), 0x2000);
        assert_eq!(core1.read(PC_CMD_ADDR), 0x4000);
        assert_eq!(npu.reap_submission(), Err(RknpuError::DeviceBusy));

        core1.write(PC_MASKED_STATUS, EXPECTED_COMPLETION);
        assert_eq!(npu.reap_submission(), Err(RknpuError::DeviceBusy));
        core0.write(PC_MASKED_STATUS, EXPECTED_COMPLETION);
        assert_eq!(npu.reap_submission(), Ok(()));
        assert_eq!(core0.read(PC_CMD_ADDR), 0x2000);
    }

    #[test]
    fn dma_fault_is_not_stop_evidence_even_with_matching_completion_bits() {
        let mmio = FakeCore::new();
        let mut npu = fake_npu(&[&mmio]);
        let mut args = submit_args();
        let mut tasks = [task(0x2000)];
        let mut first = true;
        let mut clock = || {
            if core::mem::take(&mut first) {
                return 0;
            }
            mmio.write(PC_RAW_STATUS, PC_DMA_FAULTS);
            mmio.write(PC_MASKED_STATUS, EXPECTED_COMPLETION);
            0
        };
        // SAFETY: no real commands can run on the fixture.
        let result = unsafe { npu.submit_rawio(&mut args, &mut tasks, &mut clock, || Ok(())) };
        assert_eq!(result, Err(RknpuError::HardwareFault));
        mmio.write(PC_RAW_STATUS, 0);
        assert_eq!(npu.reap_submission(), Err(RknpuError::TaskError));
    }

    fn fake_npu(mmio: &[&FakeCore]) -> Rknpu {
        let bases: Vec<_> = mmio
            .iter()
            .map(|core| NonNull::new(core.0.get().cast()).unwrap())
            .collect();
        // SAFETY: each fixture window is separate and aligned, and the caller
        // retains the windows while the driver accesses their registers.
        unsafe {
            Rknpu::new(
                &bases,
                RknpuConfig {
                    rknpu_type: RknpuType::Rk3588,
                },
            )
        }
        .unwrap()
    }

    fn submit_args() -> RknpuSubmit {
        RknpuSubmit {
            flags: JobMode::PC.bits(),
            core_mask: RKNPU_CORE0_MASK,
            task_base_addr: 0x1000,
            timeout: 1,
            task_number: 1,
            ..Default::default()
        }
    }

    fn task(regcmd_addr: u64) -> RknpuTask {
        RknpuTask {
            regcmd_addr,
            regcfg_amount: 16,
            int_mask: EXPECTED_COMPLETION,
            ..Default::default()
        }
    }

    struct FakeCore(Box<UnsafeCell<[u32; 0x10000 / 4]>>);

    impl FakeCore {
        fn new() -> Self {
            Self(Box::new(UnsafeCell::new([0; 0x10000 / 4])))
        }

        fn read(&self, offset: usize) -> u32 {
            // SAFETY: these private fixture registers are aligned, within the
            // buffer, and accessed only on the submitting test thread.
            unsafe { self.0.get().cast::<u32>().add(offset / 4).read_volatile() }
        }

        fn write(&self, offset: usize, value: u32) {
            // SAFETY: as for read(); no register accessor remains borrowed.
            unsafe {
                self.0
                    .get()
                    .cast::<u32>()
                    .add(offset / 4)
                    .write_volatile(value)
            }
        }
    }
}
