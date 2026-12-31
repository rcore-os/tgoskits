//! `/dev/mpp_service` — a Rockchip MPP-compatible node for the RK3588 hardware
//! JPEG decoder.
//!
//! It speaks the subset of the `mpp_service` ioctl ABI that `librockchip_mpp`'s
//! JPEG-decode path uses, so unmodified MPP consumers (`mpi_dec_test -t 8`,
//! gstreamer `mppjpegdec`, ffmpeg `rkmpp`) can drive the decoder. We deliberately
//! expose no `/proc/mpp_service/support_cmd`, so MPP uses its old-kernel command
//! fallback (the exact command set implemented here).
//!
//! The wire ABI + register assembly live in `rockchip-jpeg`'s `mpp` module
//! (host-tested); this node only does `copy_from_user`/`copy_to_user`, dma-buf-fd
//! → device-address resolution (via the `/dev/dma_heap` DmaBufFile), and the
//! hardware run.

use alloc::sync::Arc;
use core::{ffi::c_int, mem::size_of};

use ax_driver::jpeg::{self, ResolvedDmaBuf, mpp, registers};
use axfs_ng_vfs::{DeviceId, VfsError, VfsResult};
use dma_api::{
    DeviceDma, DmaAccessError, DmaAccessPool, DmaDirection, DmaMapping, PublishedBatch, RetireBatchError,
};

use crate::{
    device::{DeviceDriver, DeviceOpen, DeviceOpenAction},
    file::dmabuf::{map_access_error, resolve_contiguous_dmabuf},
    mm::{UserConstPtr, UserPtr},
    sync::Mutex,
};

/// Char-device id for `/dev/mpp_service` (opened by path; id is informational).
pub const MPP_SERVICE_DEVICE_ID: DeviceId = DeviceId::new(0xF1, 0x10);

/// Polled-completion ceiling. A small JPEG decodes in microseconds; this only
/// bounds the failure case (board completion IRQs may not fire).
const DECODE_TIMEOUT_NS: u64 = 100_000_000;
const STOP_CONFIRM_ATTEMPTS: usize = 3;

/// Register values and readback addresses belong to one open file.
#[derive(Default)]
struct TaskState {
    session: mpp::MppSession,
    read_dst: usize,
}

/// One persistent access pool and its published batches belong to a verified
/// JPEG device binding.
struct DeviceEngine {
    dma: DeviceDma,
    pool: DmaAccessPool,
    pending: Option<PublishedBatch>,
    retirement_error: Option<RetireBatchError>,
    quarantined: bool,
}

#[derive(Default)]
pub struct MppService {
    engine: Arc<Mutex<Option<DeviceEngine>>>,
}

impl DeviceDriver for MppService {
    fn open_file(
        &self,
        _current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> crate::StarryResult<DeviceOpenAction> {
        let session = Arc::try_new(MppFile {
            engine: self.engine.clone(),
            state: Mutex::new(TaskState::default()),
        })
        .map_err(|_| crate::StarryError::NoMemory)?;
        let device = DeviceOpen::new(session, flags & linux_raw_sys::general::O_EXCL != 0)?;
        let file = crate::file::File::new_device(file, flags, device)?;
        Ok(DeviceOpenAction::Session(Arc::new(file)))
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Ok(0)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Ok(buf.len())
    }
}

struct MppFile {
    engine: Arc<Mutex<Option<DeviceEngine>>>,
    state: Mutex<TaskState>,
}

impl DeviceDriver for MppFile {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Ok(0)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Ok(buf.len())
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        // Only the V1 request layout is implemented; V2 uses a different record
        // and must not be parsed as V1.
        if cmd != mpp::MPP_IOC_CFG_V1 {
            return Err(VfsError::NotATty);
        }
        if arg == 0 {
            return Err(VfsError::InvalidInput);
        }

        let mut state = self.state.lock();
        // Walk the chained request records (MULTI_MSG ... LAST_MSG).
        for i in 0..mpp::MAX_MSG_NUM {
            let address = arg
                .checked_add(i * size_of::<mpp::MppRequest>())
                .ok_or(VfsError::InvalidData)?;
            let req = read_request(current, address)?;
            handle_request(current, &mut state, &req, &self.engine)?;
            if req.flag & mpp::flags::LAST_MSG != 0 || req.flag & mpp::flags::MULTI_MSG == 0 {
                return Ok(0);
            }
        }
        Err(VfsError::InvalidInput)
    }
}

fn read_request(current: &crate::task::UserTaskRef, uaddr: usize) -> VfsResult<mpp::MppRequest> {
    // SAFETY: `MppRequest` is a `repr(C)` aggregate of integer fields with no
    // padding, so every possible userspace byte pattern is a valid value.
    unsafe { UserConstPtr::<mpp::MppRequest>::from(uaddr).read_abi(current) }
        .map_err(|_| VfsError::InvalidData)
}

fn handle_request(
    current: &crate::task::UserTaskRef,
    state: &mut TaskState,
    req: &mpp::MppRequest,
    engine: &Mutex<Option<DeviceEngine>>,
) -> VfsResult<()> {
    let data = req.data_ptr as usize;
    match req.cmd {
        mpp::cmd::PROBE_HW_SUPPORT => {
            write_u32_to_user(current, data, mpp::HW_SUPPORT_JPEG_DEC)?;
        }
        mpp::cmd::QUERY_HW_ID => {
            write_u32_to_user(current, data, jpeg::read_id().map_err(map_jpeg_err)?)?;
        }
        mpp::cmd::QUERY_CMD_SUPPORT => {
            // No command-support table is offered; write back 0 (rather than
            // leaving the user buffer untouched) so MPP's capability probe reads a
            // defined value and falls back to the old-kernel command path.
            write_u32_to_user(current, data, 0)?;
        }
        mpp::cmd::INIT_CLIENT_TYPE => {
            let client = UserConstPtr::<u32>::from(data)
                .read(current)
                .map_err(|_| VfsError::InvalidData)?;
            state
                .session
                .init_client_type(client)
                .map_err(|_| VfsError::InvalidInput)?;
        }
        mpp::cmd::SET_REG_WRITE => {
            if req.offset != 0 || req.size as usize != size_of::<[u32; registers::REG_COUNT]>() {
                return Err(VfsError::InvalidInput);
            }
            let words = UserConstPtr::<u32>::from(data)
                .read_slice(current, registers::REG_COUNT)
                .map_err(|_| VfsError::InvalidData)?;
            state.session.set_reg_write(&words);
        }
        mpp::cmd::SET_REG_READ => {
            state.read_dst = data;
            state.session.set_reg_read(req.offset, req.size);
        }
        mpp::cmd::SET_REG_ADDR_OFFSET => {
            let elem = size_of::<mpp::RegOffset>();
            let cnt = req.size as usize / elem;
            if cnt > mpp::MAX_REG_OFFSETS || !(req.size as usize).is_multiple_of(elem) {
                return Err(VfsError::InvalidInput);
            }
            // SAFETY: `RegOffset` is `repr(C)` with exactly two `u32` fields,
            // so every possible userspace byte pattern is a valid value.
            let elems =
                unsafe { UserConstPtr::<mpp::RegOffset>::from(data).read_abi_slice(current, cnt) }
                    .map_err(|_| VfsError::InvalidData)?;
            state
                .session
                .add_reg_offsets(&elems)
                .map_err(|_| VfsError::InvalidInput)?;
        }
        mpp::cmd::POLL_HW_FINISH | mpp::cmd::POLL_HW_IRQ => {
            run_decode(current, state, engine)?;
        }
        mpp::cmd::RESET_SESSION => {
            state.session.reset();
            state.read_dst = 0;
        }
        _ => return Err(VfsError::NotATty),
    }
    Ok(())
}

fn write_u32_to_user(
    current: &crate::task::UserTaskRef,
    uaddr: usize,
    value: u32,
) -> VfsResult<()> {
    UserPtr::<u32>::from(uaddr)
        .write(current, value)
        .map_err(|_| VfsError::InvalidData)
}

fn run_decode(
    current: &crate::task::UserTaskRef,
    state: &mut TaskState,
    engine: &Mutex<Option<DeviceEngine>>,
) -> VfsResult<()> {
    let dma = jpeg::dma().map_err(map_jpeg_err)?;
    // Declare `fd_mappings` before taking `engine` so any early return (including
    // `StopUnconfirmed`) releases the lock before dropping `DmaMapping` handles.
    let mut fd_mappings = heapless::Vec::<
        (u32, DmaMapping, usize, DmaDirection),
        { registers::ADDR_REG_INDICES.len() },
    >::new();
    let mut engine = engine.lock();
    if engine.is_none() {
        let capacity = core::num::NonZeroUsize::new(registers::ADDR_REG_INDICES.len())
            .ok_or(VfsError::InvalidInput)?;
        let pool = DmaAccessPool::new_with_limits(
            dma.clone(),
            capacity,
            capacity,
            core::num::NonZeroUsize::MIN,
        )
        .map_err(|_| VfsError::NoMemory)?;
        *engine = Some(DeviceEngine {
            dma: dma.clone(),
            pool,
            pending: None,
            retirement_error: None,
            quarantined: false,
        });
    }
    let running = engine.as_mut().ok_or(VfsError::InvalidData)?;
    if !running.dma.same_scope(&dma) || running.quarantined {
        return Err(VfsError::ResourceBusy);
    }

    // Resolve each unique fd once. The dma-buf file caches a persistent mapping
    // per backing, while the batch owns this command's temporary access leases.
    let mut command = state.session.clone();
    for &index in registers::ADDR_REG_INDICES {
        let fd = command.regs()[index];
        if fd == 0 {
            continue;
        }
        let direction = if index == registers::REG_DEC_OUT_BASE {
            DmaDirection::FromDevice
        } else {
            DmaDirection::ToDevice
        };
        if let Some((_, _, _, existing)) = fd_mappings.iter_mut().find(|(known, ..)| *known == fd) {
            if *existing != direction {
                *existing = DmaDirection::Bidirectional;
            }
            continue;
        }
        let file =
            resolve_contiguous_dmabuf(c_int::try_from(fd).map_err(|_| VfsError::InvalidInput)?)
                .ok_or(VfsError::InvalidInput)?;
        let mapping = file.jpeg_mapping(&running.dma).map_err(map_access_error)?;
        // At most one new mapping per address register, even before deduplication.
        fd_mappings
            .push((fd, mapping, file.size(), direction))
            .expect("one slot reserved per JPEG address register");
    }

    let (result, readback) = submit_resolved_decode(
        running,
        &mut command,
        &fd_mappings,
        |dma, regs, readback, before_start| {
            // SAFETY: `submit_resolved_decode` strictly resolved all five
            // required DMA address slots from the prepared batch scoped to
            // `dma`, with full allocation length and matching access
            // directions. `jpeg::run_raw` calls `before_start` to publish the
            // batch into `running.pending` only after locking and verifying the
            // device, immediately before launch, and retains the batch until
            // terminal return or `confirm_stop` succeeds.
            unsafe { jpeg::run_raw(dma, regs, readback, DECODE_TIMEOUT_NS, before_start) }
        },
    )?;
    if matches!(result, Err(jpeg::Error::StopUnconfirmed)) {
        let stopped = confirm_stop_after_timeout(running);
        if stopped {
            if let Err(error) = retire_pending(running) {
                log::error!("mpp: JPEG access retirement failed after confirmed stop: {error:?}");
            }
        } else {
            running.pool.quarantine_backings();
            running.quarantined = true;
            log::error!(
                "mpp: JPEG device quarantined after stop confirmation failed; any published DMA \
                 leases remain retained"
            );
        }
        return Err(VfsError::TimedOut);
    }
    retire_pending(running)?;
    drop(engine);
    result.map_err(map_jpeg_err)?;

    // Copy the requested register window back to the SET_REG_READ destination.
    let (first, count) = state.session.read_window();
    if state.read_dst != 0 && count > 0 && first < registers::REG_COUNT {
        let count = count.min(registers::REG_COUNT - first);
        UserPtr::<u32>::from(state.read_dst)
            .write_slice(current, &readback[first..first + count])
            .map_err(|_| VfsError::InvalidData)?;
    }

    state.session.clear_task();
    state.read_dst = 0;
    Ok(())
}

fn map_jpeg_err(err: jpeg::Error) -> VfsError {
    match err {
        jpeg::Error::Timeout | jpeg::Error::StopUnconfirmed => VfsError::TimedOut,
        _ => VfsError::InvalidData,
    }
}

fn confirm_stop_after_timeout(engine: &DeviceEngine) -> bool {
    for attempt in 1..=STOP_CONFIRM_ATTEMPTS {
        match jpeg::confirm_stop(&engine.dma, DECODE_TIMEOUT_NS) {
            Ok(()) => return true,
            Err(error) => {
                log::warn!(
                    "mpp: JPEG stop confirmation attempt {attempt}/{STOP_CONFIRM_ATTEMPTS} \
                     failed: {error:?}"
                );
            }
        }
    }
    false
}

fn submit_resolved_decode<F>(
    engine: &mut DeviceEngine,
    command: &mut mpp::MppSession,
    fd_mappings: &[(u32, DmaMapping, usize, DmaDirection)],
    submit: F,
) -> VfsResult<(Result<(), jpeg::Error>, [u32; registers::REG_COUNT])>
where
    F: FnOnce(
        &dma_api::DeviceDma,
        &[u32; registers::REG_COUNT],
        &mut [u32; registers::REG_COUNT],
        &mut dyn FnMut() -> Result<(), jpeg::Error>,
    ) -> Result<(), jpeg::Error>,
{
    if fd_mappings.is_empty() {
        return Err(VfsError::InvalidInput);
    }
    let prepared = engine
        .pool
        .prepare_batch_iter(
            fd_mappings
                .iter()
                .map(|(_, mapping, _, direction)| (mapping, *direction)),
        )
        .map_err(map_access_error)?;
    command
        .resolve_addresses_strict(|fd| {
            let (index, (_, _, size, _)) = fd_mappings
                .iter()
                .enumerate()
                .find(|(_, (known, ..))| *known == fd)?;
            let [segment] = prepared.segments(index).ok()? else {
                return None;
            };
            if segment.len.get() != *size {
                return None;
            }
            let address = u32::try_from(segment.addr.as_u64()).ok()?;
            Some(ResolvedDmaBuf {
                address,
                size: *size,
            })
        })
        .map_err(|error| {
            log::debug!("mpp: JPEG submission rejected: {error}");
            VfsError::InvalidInput
        })?;
    let mut prepared = Some(prepared);
    let mut publish_error = None;
    let pending = &mut engine.pending;
    let mut readback = [0u32; registers::REG_COUNT];
    let result = {
        let mut publish = || -> Result<(), jpeg::Error> {
            let Some(batch) = prepared.take() else {
                publish_error = Some(DmaAccessError::InvalidArgument("batch already published"));
                return Err(jpeg::Error::Busy);
            };
            match batch.publish() {
                Ok(published) => {
                    *pending = Some(published);
                    Ok(())
                }
                Err(error) => {
                    publish_error = Some(error);
                    Err(jpeg::Error::Busy)
                }
            }
        };
        submit(&engine.dma, command.regs(), &mut readback, &mut publish)
    };
    // Any batch not handed to hardware rolls back as unpublished without CPU sync.
    drop(prepared);
    if let Some(error) = publish_error {
        return Err(map_access_error(error));
    }
    Ok((result, readback))
}

fn retire_pending(engine: &mut DeviceEngine) -> VfsResult<()> {
    if let Some(error) = &engine.retirement_error {
        return Err(retirement_errno(error.error()));
    }
    let Some(batch) = engine.pending.take() else {
        return Ok(());
    };
    // SAFETY: run_raw returns without StopUnconfirmed only after a terminal
    // result or confirmed recovery reset, or before hardware submission. The
    // timeout path calls this only after confirm_stop returns successfully.
    if let Err(error) = unsafe { engine.pool.retire_batch_after_stop(batch) } {
        engine.pool.quarantine_backings();
        engine.quarantined = true;
        log::error!("mpp: JPEG DMA batch retirement failed: {}", error.error());
        // Batch validation rejects ownership or generation, not hardware stop.
        // Preserve the original token and cause rather than claiming release.
        let errno = retirement_errno(error.error());
        engine.retirement_error = Some(error);
        return Err(errno);
    }
    Ok(())
}

fn retirement_errno(error: &DmaAccessError) -> VfsError {
    // Keep the Linux errno mapping while borrowing the retained failure cause.
    match error {
        DmaAccessError::Dma(dma_api::DmaError::NoMemory) => VfsError::NoMemory,
        DmaAccessError::Dma(dma_api::DmaError::NoIova) | DmaAccessError::IdExhausted => {
            VfsError::StorageFull
        }
        DmaAccessError::Dma(dma_api::DmaError::MappingFailed | dma_api::DmaError::UnmapFailed)
        | DmaAccessError::Closed
        | DmaAccessError::Quarantined
        | DmaAccessError::RetirementFailed => VfsError::Io,
        DmaAccessError::Busy | DmaAccessError::Full => VfsError::ResourceBusy,
        DmaAccessError::Unsupported(_)
        | DmaAccessError::Dma(dma_api::DmaError::Unsupported(_))
        | DmaAccessError::CpuAccessUnsupported => {
            VfsError::OperationNotSupported
        }
        _ => VfsError::InvalidInput,
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::vec;
    use core::{
        num::{NonZeroU64, NonZeroUsize},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use dma_api::{
        CpuAccessModel, CpuMemoryType, DmaAddr, DmaAllocation, DmaBinding, DmaCache, DmaCoherency,
        DmaConstraints, DmaDeviceInfo, DmaDomainId, DmaMappingBacking, DmaMemoryAccess, DmaSegment,
        DmaStreaming,
    };

    use super::*;

    #[test]
    fn empty_address_submission_never_invokes_hardware() {
        let mut engine = new_test_engine();
        let mut command = mpp::MppSession::new();
        command.set_reg_write(&[0u32; registers::REG_COUNT]);
        let mut called = false;
        let outcome = submit_resolved_decode(&mut engine, &mut command, &[], |_, _, _, _| {
            called = true;
            Ok(())
        });
        assert_eq!(outcome, Err(VfsError::InvalidInput));
        assert!(!called);
        assert!(engine.pending.is_none());
    }

    #[test]
    fn busy_device_leaves_batch_unpublished_and_rolls_back() {
        let mut engine = new_test_engine();
        let storage = TestStorage::new(4096, 0x1000_0000);
        let mapping = import_test_mapping(&engine, &storage);
        let fd_mappings = [(5u32, mapping, 4096, DmaDirection::Bidirectional)];
        let mut command = valid_session(5);

        let outcome = submit_resolved_decode(
            &mut engine,
            &mut command,
            &fd_mappings,
            |_, _, _, _before_start| Err(jpeg::Error::Busy),
        );
        assert_eq!(
            outcome,
            Ok((Err(jpeg::Error::Busy), [0u32; registers::REG_COUNT]))
        );
        assert!(engine.pending.is_none());
        let stats = engine.pool.stats();
        assert_eq!(stats.published_batches, 0);
        assert_eq!(stats.retired_batches, 0);
        assert_eq!(stats.cancelled_batches, 1);
        assert_eq!(stats.active_batches, 0);
        assert_eq!(stats.active_leases, 0);
        assert_eq!(stats.cancelled_leases, 1);
        assert_eq!(stats.retired_leases, 0);
        assert_eq!(storage.to_cpu_syncs(), 0);
    }

    #[test]
    fn cross_pool_quarantine_before_start_rejects_launch_and_rolls_back() {
        let mut engine = new_test_engine();
        let storage = TestStorage::new(4096, 0x1000_0000);
        let mapping = import_test_mapping(&engine, &storage);
        let quarantine = mapping.quarantine_handle();
        let fd_mappings = [(5u32, mapping, 4096, DmaDirection::Bidirectional)];
        let mut command = valid_session(5);
        let mut launched = false;

        let outcome = submit_resolved_decode(
            &mut engine,
            &mut command,
            &fd_mappings,
            |_, _, _, before_start| {
                quarantine.quarantine();
                before_start()?;
                launched = true;
                Ok(())
            },
        );
        assert_eq!(outcome, Err(VfsError::Io));
        assert!(!launched);
        assert!(engine.pending.is_none());
        let stats = engine.pool.stats();
        assert_eq!(stats.published_batches, 0);
        assert_eq!(stats.retired_batches, 0);
        assert_eq!(stats.cancelled_batches, 1);
        assert_eq!(stats.active_batches, 0);
        assert_eq!(stats.active_leases, 0);
        assert_eq!(stats.cancelled_leases, 1);
        assert_eq!(stats.retired_leases, 0);
        assert_eq!(storage.to_cpu_syncs(), 0);
    }

    #[test]
    fn rejected_retirement_retains_cause_and_recoverable_batch() {
        let mut owner = new_test_engine();
        let mut other = new_test_engine();
        let storage = TestStorage::new(4096, 0x1000_0000);
        let mapping = import_test_mapping(&owner, &storage);
        let batch = owner
            .pool
            .prepare_batch(&[(&mapping, DmaDirection::Bidirectional)])
            .unwrap()
            .publish()
            .unwrap();
        other.pending = Some(batch);

        // The model batch was never handed to hardware, so it is stopped.
        assert_eq!(retire_pending(&mut other), Err(VfsError::InvalidInput));
        assert_eq!(retire_pending(&mut other), Err(VfsError::InvalidInput));
        assert!(other.quarantined);
        assert_eq!(owner.pool.stats().active_leases, 1);
        assert_eq!(owner.pool.stats().retired_batches, 0);
        assert_eq!(storage.to_cpu_syncs(), 0);
        assert!(matches!(
            storage.gate.try_cpu_access(),
            Err(DmaAccessError::Busy)
        ));
        let error = other.retirement_error.take().unwrap();
        assert!(matches!(error.error(), DmaAccessError::WrongOwner));
        let (reason, batch) = error.into_parts();
        assert!(matches!(reason, DmaAccessError::WrongOwner));
        // SAFETY: this model batch was never submitted to hardware.
        unsafe { owner.pool.retire_batch_after_stop(batch) }.unwrap();
        assert_eq!(owner.pool.stats().active_leases, 0);
        assert_eq!(owner.pool.stats().retired_batches, 1);
        assert_eq!(storage.to_cpu_syncs(), 1);
        assert!(storage.gate.try_cpu_access().is_ok());
    }

    fn new_test_engine() -> DeviceEngine {
        let info = DmaDeviceInfo::new(
            DmaDomainId::Translated(NonZeroU64::new(1).unwrap()),
            DmaCoherency::Coherent,
            DmaConstraints::new(u32::MAX as u64),
        );
        let dma = DeviceDma::new_shared(info, Arc::new(DummyOp)).unwrap();
        let pool = DmaAccessPool::new(dma.clone(), NonZeroUsize::new(5).unwrap()).unwrap();
        DeviceEngine {
            dma,
            pool,
            pending: None,
            retirement_error: None,
            quarantined: false,
        }
    }

    fn import_test_mapping(engine: &DeviceEngine, storage: &Arc<TestStorage>) -> DmaMapping {
        let backing = alloc::boxed::Box::new(TestBacking {
            device: engine.dma.clone(),
            storage: Arc::clone(storage),
        });
        // SAFETY: `TestBacking` retains a stable backing allocation scoped to `engine.dma`.
        unsafe { engine.pool.import_mapping(backing) }.unwrap()
    }

    fn valid_session(fd: u32) -> mpp::MppSession {
        let mut command = mpp::MppSession::new();
        let mut words = [0u32; registers::REG_COUNT];
        words[registers::REG_PIC_SIZE] = 15 | (15 << 16);
        words[registers::REG_PIC_FMT] = registers::JPEG_MODE_420;
        words[registers::REG_HOR_VIRSTRIDE] = 1 | (1 << 16);
        words[registers::REG_Y_VIRSTRIDE] = 16 << 4;
        words[registers::REG_TABLE_LEN] = 0;
        words[registers::REG_STRM_LEN] = 16;
        for &idx in registers::ADDR_REG_INDICES {
            words[idx] = fd;
        }
        command.set_reg_write(&words);
        command
    }

    struct TestStorage {
        _bytes: alloc::vec::Vec<u8>,
        segment: DmaSegment,
        gate: Arc<DmaMemoryAccess>,
        to_cpu: AtomicUsize,
    }

    impl TestStorage {
        fn new(len: usize, addr: u64) -> Arc<Self> {
            Arc::new(Self {
                _bytes: vec![0u8; len],
                segment: DmaSegment::new(DmaAddr::from(addr), NonZeroUsize::new(len).unwrap()),
                gate: Arc::new(DmaMemoryAccess::default()),
                to_cpu: AtomicUsize::new(0),
            })
        }

        fn to_cpu_syncs(&self) -> usize {
            self.to_cpu.load(Ordering::Relaxed)
        }
    }

    struct TestBacking {
        device: DeviceDma,
        storage: Arc<TestStorage>,
    }

    // SAFETY: Retains the backing storage and shared gate for the mapping's lifetime
    // without exposing mutable references to its bytes.
    unsafe impl DmaMappingBacking for TestBacking {
        fn device(&self) -> &DeviceDma {
            &self.device
        }
        fn cpu_memory_type(&self) -> CpuMemoryType {
            CpuMemoryType::WriteBack
        }
        fn access_model(&self) -> CpuAccessModel {
            CpuAccessModel::SharedBytes
        }
        fn direction(&self) -> DmaDirection {
            DmaDirection::Bidirectional
        }
        fn segments(&self) -> &[DmaSegment] {
            core::slice::from_ref(&self.storage.segment)
        }
        fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
            &self.storage.gate
        }
        unsafe fn sync_for_device(&self, _: DmaDirection) {}
        unsafe fn sync_for_cpu(&self, _: DmaDirection) {
            self.storage.to_cpu.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct DummyOp;
    unsafe impl DmaAllocation for DummyOp {
        fn page_size(&self) -> usize {
            4096
        }
        unsafe fn alloc_contiguous(
            &self,
            _: DmaConstraints,
            _: core::alloc::Layout,
        ) -> Result<dma_api::DmaAllocHandle, dma_api::DmaError> {
            Err(dma_api::DmaError::NoMemory)
        }
        unsafe fn dealloc_contiguous(
            &self,
            _: dma_api::DmaAllocHandle,
        ) -> Result<(), dma_api::DmaError> {
            Ok(())
        }
        unsafe fn alloc_coherent(
            &self,
            _: DmaConstraints,
            _: core::alloc::Layout,
        ) -> Result<dma_api::DmaAllocHandle, dma_api::DmaError> {
            Err(dma_api::DmaError::NoMemory)
        }
        unsafe fn dealloc_coherent(
            &self,
            _: dma_api::DmaAllocHandle,
        ) -> Result<(), dma_api::DmaError> {
            Err(dma_api::DmaError::CoherentReleaseFailed)
        }
    }
    unsafe impl DmaStreaming for DummyOp {
        unsafe fn map_streaming(
            &self,
            _: DmaConstraints,
            _: core::ptr::NonNull<u8>,
            _: NonZeroUsize,
            _: DmaDirection,
        ) -> Result<dma_api::DmaMapHandle, dma_api::DmaError> {
            Err(dma_api::DmaError::MappingFailed)
        }
        unsafe fn unmap_streaming(
            &self,
            _: dma_api::DmaMapHandle,
        ) -> Result<(), dma_api::DmaError> {
            Ok(())
        }
    }
    impl DmaBinding for DummyOp {
        fn domain_id(&self) -> DmaDomainId {
            DmaDomainId::Translated(NonZeroU64::new(1).unwrap())
        }
    }
    impl DmaCache for DummyOp {}
}
