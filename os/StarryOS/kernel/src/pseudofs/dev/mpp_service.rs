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
//! → physical-address resolution (via the /dev/dma_heap DmaBufFile), and the
//! hardware run.

use alloc::sync::Arc;
use core::{
    ffi::c_int,
    mem::{ManuallyDrop, size_of},
};

use ax_driver::jpeg::{self, ResolvedDmaBuf, mpp, registers};
use axfs_ng_vfs::{DeviceId, VfsError, VfsResult};

use crate::{
    device::{DeviceDriver, DeviceOpen, DeviceOpenAction},
    file::dmabuf::{DmaBufAccess, resolve_contiguous_dmabuf},
    mm::{UserConstPtr, UserPtr},
    sync::Mutex,
};

/// Char-device id for `/dev/mpp_service` (opened by path; id is informational).
pub const MPP_SERVICE_DEVICE_ID: DeviceId = DeviceId::new(0xF1, 0x10);

/// Polled-completion ceiling. A small JPEG decodes in microseconds; this only
/// bounds the failure case (board completion IRQs may not fire).
const DECODE_TIMEOUT_NS: u64 = 100_000_000;

/// Register values and readback addresses belong to one open file.
#[derive(Default)]
struct TaskState {
    session: mpp::MppSession,
    read_dst: usize,
}

/// A close cannot prove DMA has stopped. All opens serialize access to
/// the same engine and any one of them can finish a previous reset.
type Pending = ManuallyDrop<(dma_api::DeviceDma, DmaBufAccess)>;

#[derive(Default)]
pub struct MppService {
    engine: Arc<Mutex<Option<Pending>>>,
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
    engine: Arc<Mutex<Option<Pending>>>,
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

fn write_u32_to_user(
    current: &crate::task::UserTaskRef,
    uaddr: usize,
    value: u32,
) -> VfsResult<()> {
    UserPtr::<u32>::from(uaddr)
        .write(current, value)
        .map_err(|_| VfsError::InvalidData)
}

fn handle_request(
    current: &crate::task::UserTaskRef,
    state: &mut TaskState,
    req: &mpp::MppRequest,
    engine: &Mutex<Option<Pending>>,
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
            let n = registers::REG_COUNT;
            let words = UserConstPtr::<u32>::from(data)
                .read_slice(current, n)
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

fn run_decode(
    current: &crate::task::UserTaskRef,
    state: &mut TaskState,
    engine: &Mutex<Option<Pending>>,
) -> VfsResult<()> {
    let mut running = engine.lock();
    if let Some(pending) = running.as_ref() {
        jpeg::confirm_stop(&pending.0, DECODE_TIMEOUT_NS).map_err(map_jpeg_err)?;
        if let Some(retired) = running.take() {
            drop(ManuallyDrop::into_inner(retired));
        }
    }
    let dma = jpeg::dma().map_err(map_jpeg_err)?;
    let mut access = DmaBufAccess::new(&dma, registers::ADDR_REG_INDICES.len())?;
    // Resolve a snapshot. A rejected submission must never turn device
    // addresses into file descriptors on a subsequent retry.
    let mut command = state.session.clone();
    command
        .resolve_addresses(|fd| {
            let file = resolve_contiguous_dmabuf(c_int::try_from(fd).ok()?)?;
            let address = u32::try_from(access.attach(&file).ok()?).ok()?;
            Some(ResolvedDmaBuf {
                address,
                size: file.size(),
            })
        })
        .map_err(|error| {
            log::debug!("mpp: JPEG submission rejected: {error}");
            VfsError::InvalidInput
        })?;
    let mut readback = [0u32; registers::REG_COUNT];
    let result = jpeg::run_raw(&dma, command.regs(), &mut readback, DECODE_TIMEOUT_NS);
    if matches!(result, Err(jpeg::Error::StopUnconfirmed)) {
        // Keep the access gates and pages pinned while stop is uncertain.
        *running = Some(ManuallyDrop::new((dma, access)));
        return Err(VfsError::TimedOut);
    }
    drop(running);
    drop(access);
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
