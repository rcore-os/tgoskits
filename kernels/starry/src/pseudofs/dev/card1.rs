use alloc::{borrow::Cow, collections::btree_map::BTreeMap, sync::Arc, vec::Vec};
use core::{convert::TryFrom, mem};

use ax_driver::rknpu::{
    self, RKNPU_CORE0_MASK, RKNPU_CORE1_MASK, RKNPU_CORE2_MASK, RknpuAction, RknpuMemCreate,
    RknpuMemDestroy, RknpuMemMap, RknpuMemSync, RknpuSubmit, RknpuTask,
};
use ax_mm::CpuSync;
use axfs_ng_vfs::{DeviceId, NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Readiness};
use bytemuck::{AnyBitPattern, NoUninit};
use dma_api::{ByteRange, CpuMemoryType};
use linux_raw_sys::general::O_CLOEXEC;

use crate::{
    StarryError, StarryResult,
    compat::drm::DriverVersion,
    device::DeviceDriver,
    file::{
        File as KernelFile, FileLike, IoDst, IoSrc, Kstat, PreparedFileDescriptor, StatfsIdentity,
        dmabuf::{
            DmaBufBacking, DmaBufFile, GemOwner, NpuRegistration, ObjectToken, map_rknpu_error,
            resolve_contiguous_dmabuf,
        },
        prepare_file_like,
    },
    mm::{SharedMapping, vm_load, vm_write_slice},
    pseudofs::dev::drm::{io_size, ioctl_nr, is_driver_ioctl},
    sync::Mutex,
    task::UserTaskRef,
};

const VERSION: DriverVersion = DriverVersion {
    numbers: [0, 9, 8],
    name: c"rknpu",
    date: c"20240828",
    description: c"RKNPU driver",
};

/// Device ID for /dev/dri/card1
pub const CARD1_SYSTEM_DEVICE_ID: DeviceId = DeviceId::new(0xe2, 1);

/// Page shift constant (4KB pages)
const PAGE_SHIFT: u32 = 12;
/// Maximum ioctl command number
const MAX_IOCTL_NR: u32 = 0xcf;
/// Stack data buffer size
const STACK_DATA_SIZE: usize = 128;

/// Storage for DRM ioctl arguments whose ABI contains 64-bit fields or pointers.
#[repr(align(8))]
struct AlignedIoctlData([u8; STACK_DATA_SIZE]);

/// DRM ioctl version command number
const DRM_IOCTL_VERSION_NR: u32 = 0;
/// DRM ioctl get unique command number
const DRM_IOCTL_GET_UNIQUE_NR: u32 = 1;
/// DRM ioctl gem flink command number
const DRM_IOCTL_GEM_FLINK_NR: u32 = 10;
/// DRM ioctl prime handle to fd command number
const DRM_IOCTL_PRIME_HANDLE_TO_FD_NR: u32 = 0x2d;
/// DRM ioctl prime fd to handle command number (import an external dma-buf)
const DRM_IOCTL_PRIME_FD_TO_HANDLE_NR: u32 = 0x2e;

/// RKNPU command types
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RknpuCmd {
    /// Action command
    Action     = 0x00,
    /// Submit command
    Submit     = 0x01,
    /// Memory create command
    MemCreate  = 0x02,
    /// Memory map command
    MemMap     = 0x03,
    /// Memory destroy command
    MemDestroy = 0x04,
    /// Memory sync command
    MemSync    = 0x05,
}

impl TryFrom<u32> for RknpuCmd {
    type Error = ();

    /// Tries to convert a u32 value to an RknpuCmd
    fn try_from(nr: u32) -> Result<Self, Self::Error> {
        match nr {
            0x00 | 0x40 => Ok(RknpuCmd::Action),
            0x01 | 0x41 => Ok(RknpuCmd::Submit),
            0x02 | 0x42 => Ok(RknpuCmd::MemCreate),
            0x03 | 0x43 => Ok(RknpuCmd::MemMap),
            0x04 | 0x44 => Ok(RknpuCmd::MemDestroy),
            0x05 | 0x45 => Ok(RknpuCmd::MemSync),
            _ => {
                warn!("Unknown ioctl nr: {nr:#x}",);
                Err(())
            }
        }
    }
}

/// Represents an RKNPU user action with flags and value
#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern, NoUninit)]
struct RknpuUserAction {
    /// Action flags
    pub flags: u32,
    /// Action value
    pub value: u32,
}

/// DRM card1 device implementation
pub struct Card1;

impl Card1 {
    /// Creates a new /dev/dri/card1 device.
    pub fn new() -> Card1 {
        Self
    }
}

impl Default for Card1 {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceDriver for Card1 {
    fn open_file(
        &self,
        _current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> StarryResult<crate::device::DeviceOpenAction> {
        open_card1_file(file, flags).map(crate::device::DeviceOpenAction::Session)
    }

    /// Reads data from the device (not supported for card1)
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        trace!("dri: read_at called");
        // card1 heap devices are not meant to be read directly
        Err(VfsError::InvalidInput)
    }

    /// Writes data to the device (not supported for card1)
    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        trace!("dri: write_at called");
        // card1 heap devices are not meant to be written directly
        Err(VfsError::InvalidInput)
    }

    /// Handles ioctl commands for the device
    fn ioctl(&self, _current: &UserTaskRef, _cmd: u32, _arg: usize) -> VfsResult<usize> {
        // A bare device node has no per-open GEM namespace. Opens are wrapped
        // by `Card1File` below, which supplies the Linux `file->private_data`
        // equivalent and owns all handles visible to that open.
        Err(VfsError::NotATty)
    }

    /// Returns the node flags for the device
    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }

    /// The node itself is not mappable because it has no open-file handle
    /// namespace. `Card1File::device_mmap` performs the owned lookup.
    fn shared_mapping(&self, _offset: u64, _length: u64) -> Option<SharedMapping> {
        None
    }
}

fn open_card1_file(file: ax_fs_ng::File, open_flags: u32) -> StarryResult<Arc<dyn FileLike>> {
    Ok(Arc::new(Card1File::new(KernelFile::open_device(
        file, open_flags,
    )?)))
}

struct Card1File {
    epoll_links: crate::file::EpollLinks,
    base: KernelFile,
    owner: GemOwner,
    handles: Mutex<GemHandles>,
    /// Serializes validation/use against handle publication and removal. Never held during user copies.
    operation: Mutex<()>,
}

struct GemHandles {
    entries: BTreeMap<u32, GemEntry>,
    next: u64,
}

#[derive(Clone)]
struct GemEntry {
    registration: NpuRegistration,
    backing: Arc<DmaBufBacking>,
    token: ObjectToken,
    published: bool,
}

enum SubmitFeedback {
    Written,
    Unavailable,
}

const RKNPU_CORE_MASKS: [u32; 3] = [RKNPU_CORE0_MASK, RKNPU_CORE1_MASK, RKNPU_CORE2_MASK];

impl Card1File {
    fn new(base: KernelFile) -> Self {
        Self {
            epoll_links: crate::file::EpollLinks::new(),
            base,
            owner: GemOwner::default(),
            handles: Mutex::new(GemHandles {
                entries: BTreeMap::new(),
                next: 1,
            }),
            operation: Mutex::new(()),
        }
    }
}

impl FileLike for Card1File {
    fn epoll_links(&self) -> Option<&crate::file::EpollLinks> {
        Some(&self.epoll_links)
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        self.base.statfs_identity()
    }

    fn validate_write_access(&self) -> StarryResult {
        self.base.validate_write_access()
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        self.base.read(dst)
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        self.base.write(src)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        self.base.stat()
    }

    fn path(&self) -> Cow<'_, str> {
        self.base.path()
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        if arg == 0 {
            return Err(StarryError::BadAddress);
        }
        let nr = ioctl_nr(cmd);
        debug!("card1: cmd {cmd:#x}, nr {nr:#x}, arg {arg:#x}");
        if is_driver_ioctl(nr) {
            let op = RknpuCmd::try_from(nr).map_err(|_| StarryError::NotATty)?;
            return Ok(self.rknpu_driver_ioctl(current, op, arg)?);
        }

        if nr > MAX_IOCTL_NR {
            return Err(StarryError::NotATty);
        }
        let mut stack_data = AlignedIoctlData([0u8; STACK_DATA_SIZE]);
        let in_size = io_size(cmd) as usize;
        if in_size > stack_data.0.len() {
            return Err(StarryError::InvalidInput);
        }
        copy_from_user(current, &mut stack_data.0[..in_size], arg)?;
        match nr {
            DRM_IOCTL_VERSION_NR => VERSION
                .query(current, &mut stack_data.0)
                .map_err(StarryError::from)?,
            // This platform device has no bus ID. Only unique_len is output.
            DRM_IOCTL_GET_UNIQUE_NR => stack_data.0[..size_of::<usize>()].fill(0),
            DRM_IOCTL_GEM_FLINK_NR => {
                drm_gem_flink_ioctl(&mut stack_data.0[..in_size])?;
            }
            DRM_IOCTL_PRIME_HANDLE_TO_FD_NR => {
                let fd = self.drm_prime_handle_to_fd_ioctl(&mut stack_data.0[..in_size])?;
                copy_to_user(current, arg, &stack_data.0[..in_size])?;
                fd.install();
                return Ok(0);
            }
            DRM_IOCTL_PRIME_FD_TO_HANDLE_NR => {
                let pending = {
                    let _operation = self.operation.lock();
                    self.drm_prime_fd_to_handle_ioctl(&mut stack_data.0[..in_size])?
                };
                copy_to_user(current, arg, &stack_data.0[..in_size])?;
                if let Some(pending) = pending {
                    pending.commit();
                }
                return Ok(0);
            }
            _ => return Err(VfsError::NotATty.into()),
        }
        copy_to_user(current, arg, &stack_data.0[..in_size])?;
        Ok(0)
    }

    fn shared_mapping(&self, offset: u64, _length: u64) -> StarryResult<Option<SharedMapping>> {
        let _operation = self.operation.lock();
        let handle = map_handle_from_offset(offset).ok_or(StarryError::InvalidInput)?;
        let backing = self.gem(handle)?.backing;
        if backing.is_quarantined() {
            return Err(StarryError::Io);
        }
        Ok(Some(backing.gem_mapping()))
    }

    fn open_flags(&self) -> u32 {
        self.base.open_flags()
    }

    fn nonblocking(&self) -> bool {
        self.base.nonblocking()
    }

    fn set_nonblocking(&self, nonblocking: bool) -> StarryResult {
        self.base.set_nonblocking(nonblocking)
    }
}

impl Readiness for Card1File {
    /// The engine is driven synchronously inside `ioctl`, so the fd is always ready.
    fn poll_ready(&self, _q: &mut axpoll::Query<'_>) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }
}

impl Card1File {
    fn rknpu_driver_ioctl(
        &self,
        current: &UserTaskRef,
        op: RknpuCmd,
        arg: usize,
    ) -> VfsResult<usize> {
        debug!("rknpu_driver_ioctl: op = {:?}", op);
        match op {
            RknpuCmd::Submit => {
                // Check the current caller, including descriptors inherited
                // before a capability drop, before reading any task data.
                if !current.as_thread().cred().has_cap_sys_rawio() {
                    return Err(VfsError::OperationNotPermitted);
                }
                let mut submit_args = RknpuSubmit::default();
                copy_from_user(current, bytemuck::bytes_of_mut(&mut submit_args), arg)?;
                let submit_result = {
                    let _operation = self.operation.lock();
                    self.handle_submit(&mut submit_args)
                };
                let copy_result = copy_to_user(current, arg, bytemuck::bytes_of(&submit_args));
                finish_submit(submit_result, copy_result)?;
            }
            RknpuCmd::MemCreate => {
                let mut request = RknpuMemCreate::default();
                copy_from_user(current, bytemuck::bytes_of_mut(&mut request), arg)?;
                let pending = {
                    let _operation = self.operation.lock();
                    self.create_or_query_gem(&mut request)?
                };
                copy_to_user(current, arg, bytemuck::bytes_of(&request))?;
                if let Some(pending) = pending {
                    pending.commit();
                }
            }
            RknpuCmd::MemMap => {
                let mut mem_map = RknpuMemMap::default();
                copy_from_user(current, bytemuck::bytes_of_mut(&mut mem_map), arg)?;
                {
                    let _operation = self.operation.lock();
                    self.gem(mem_map.handle)?;
                }
                mem_map.offset = (mem_map.handle as u64) << PAGE_SHIFT;
                copy_to_user(current, arg, bytemuck::bytes_of(&mem_map))?;
            }
            RknpuCmd::MemDestroy => {
                let mut mem_destroy = RknpuMemDestroy::default();
                copy_from_user(current, bytemuck::bytes_of_mut(&mut mem_destroy), arg)?;
                let removed = {
                    let _operation = self.operation.lock();
                    self.remove_handle(mem_destroy.handle)?
                };
                drop(removed);
            }
            RknpuCmd::MemSync => {
                let mut mem_sync = RknpuMemSync::default();
                copy_from_user(current, bytemuck::bytes_of_mut(&mut mem_sync), arg)?;
                {
                    let _operation = self.operation.lock();
                    self.sync_gem(&mem_sync)?;
                }
                copy_to_user(current, arg, bytemuck::bytes_of(&mem_sync))?;
            }
            RknpuCmd::Action => {
                let mut action = RknpuUserAction { flags: 0, value: 0 };
                copy_from_user(current, bytemuck::bytes_of_mut(&mut action), arg)?;
                let action_kind = decode_rknpu_action(action.flags)?;
                action.value = {
                    let _operation = self.operation.lock();
                    rknpu::action(action_kind).map_err(map_rknpu_error)?
                };
                copy_to_user(current, arg, bytemuck::bytes_of(&action))?;
            }
        }
        Ok(0)
    }

    fn handle_submit(&self, args: &mut RknpuSubmit) -> VfsResult<SubmitFeedback> {
        let core_mask = rknpu::normalize_core_mask(args.core_mask).map_err(map_rknpu_error)?;
        let (first, end) = Self::submit_task_span(args, core_mask)?;
        let task_size = mem::size_of::<RknpuTask>();
        let byte_offset = first.checked_mul(task_size).ok_or(VfsError::BadAddress)?;
        let byte_len = (end - first)
            .checked_mul(task_size)
            .ok_or(VfsError::BadAddress)?;
        let token = ObjectToken::from_abi(args.task_obj_addr).ok_or(VfsError::BadAddress)?;
        let (buffer, relative) = self.resolve_object(token).ok_or(VfsError::BadAddress)?;
        let range = object_range(buffer.size(), relative, byte_offset as u64, byte_len as u64)
            .ok_or(VfsError::BadAddress)?;
        let mut tasks = Self::load_tasks(&buffer, range)?;
        self.validate_submit_dma(args, &tasks, byte_len as u64)?;

        let mut driver_args = *args;
        driver_args.core_mask = core_mask;
        // The driver consumes the owned task snapshot, not the file's token.
        driver_args.task_obj_addr = 0;
        let active_core_count = Self::active_core_count(core_mask);
        let active_subcore_indices = Self::active_subcore_task_indices(core_mask);
        let only_active_subcore_idx = Self::active_subcore_task_indices(core_mask)
            .next()
            .ok_or(VfsError::InvalidData)?;
        if active_core_count == 1
            && driver_args.task_number != 0
            && driver_args.subcore_task[only_active_subcore_idx].task_number == 0
        {
            driver_args.task_start = driver_args
                .task_start
                .checked_sub(first as u32)
                .ok_or(VfsError::InvalidData)?;
        }
        for subcore_idx in active_subcore_indices {
            let subcore = &mut driver_args.subcore_task[subcore_idx];
            if subcore.task_number != 0 {
                subcore.task_start = subcore
                    .task_start
                    .checked_sub(first as u32)
                    .ok_or(VfsError::InvalidData)?;
            }
        }
        // SAFETY: The ioctl entry checked CAP_SYS_RAWIO and trusts its producer for
        // addresses encoded in the raw stream outside the registered buffers.
        // This operation pins the file's handles; the device session retains
        // all reachable registrations until stop, including after timeout.
        // The task array itself is a kernel-owned snapshot.
        unsafe { rknpu::submit_rawio(&mut driver_args, &mut tasks) }.map_err(map_rknpu_error)?;
        self.log_first_completed_command(&tasks);
        args.task_counter = driver_args.task_counter;
        args.hw_elapse_time = driver_args.hw_elapse_time;

        if let Err(error) = Self::write_task_status(&buffer, range, &tasks) {
            warn!("rknpu: completed submission, task status write-back failed: {error:?}");
            return Ok(SubmitFeedback::Unavailable);
        }
        Ok(SubmitFeedback::Written)
    }

    fn submit_task_span(args: &RknpuSubmit, core_mask: u32) -> VfsResult<(usize, usize)> {
        const MAX_TASKS: usize = 4095;
        let mut first = usize::MAX;
        let mut end = 0usize;
        let mut add_range = |start: u32, number: u32| -> VfsResult<()> {
            if number == 0 {
                return Ok(());
            }
            let start = start as usize;
            let range_end = start
                .checked_add(number as usize)
                .ok_or(VfsError::InvalidData)?;
            first = first.min(start);
            end = end.max(range_end);
            Ok(())
        };

        let active_core_count = Self::active_core_count(core_mask);
        for subcore_idx in Self::active_subcore_task_indices(core_mask) {
            let subcore = args
                .subcore_task
                .get(subcore_idx)
                .ok_or(VfsError::InvalidData)?;
            if subcore.task_number != 0 {
                add_range(subcore.task_start, subcore.task_number)?;
            } else if active_core_count == 1 && args.task_number != 0 {
                add_range(args.task_start, args.task_number)?;
            } else {
                return Err(VfsError::InvalidData);
            }
        }
        if first == usize::MAX || end.checked_sub(first).is_none_or(|len| len > MAX_TASKS) {
            return Err(VfsError::InvalidData);
        }
        Ok((first, end))
    }

    fn active_subcore_task_indices(core_mask: u32) -> impl Iterator<Item = usize> {
        let active_core_count = Self::active_core_count(core_mask);
        RKNPU_CORE_MASKS
            .into_iter()
            .enumerate()
            .filter_map(move |(core_idx, core_bit)| {
                (core_mask & core_bit != 0).then_some(if active_core_count == 3 {
                    // This is the layout consumed by rockchip-npu::submit_ioctrl:
                    // three-core submissions use slots 2..=4, while one- and
                    // two-core submissions use the corresponding core slots.
                    core_idx + 2
                } else {
                    core_idx
                })
            })
    }

    fn active_core_count(core_mask: u32) -> usize {
        RKNPU_CORE_MASKS
            .into_iter()
            .filter(|core_bit| core_mask & core_bit != 0)
            .count()
    }

    fn resolve_object(&self, token: ObjectToken) -> Option<(Arc<DmaBufBacking>, usize)> {
        self.handles
            .lock()
            .entries
            .values()
            .filter(|entry| entry.published)
            .find_map(|entry| {
                token
                    .offset_in(entry.token, entry.backing.size())
                    .map(|relative| (entry.backing.clone(), relative))
            })
    }

    fn load_tasks(buffer: &DmaBufBacking, range: ByteRange) -> VfsResult<Vec<RknpuTask>> {
        let task_size = mem::size_of::<RknpuTask>();
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(range.len())
            .map_err(|_| VfsError::NoMemory)?;
        bytes.resize(range.len(), 0);
        buffer.cpu_bytes()?.read_into(range.offset(), &mut bytes)?;

        let mut tasks = Vec::new();
        tasks
            .try_reserve_exact(bytes.len() / task_size)
            .map_err(|_| VfsError::NoMemory)?;
        for bytes in bytes.chunks_exact(task_size) {
            // SAFETY: RknpuTask is packed, contains only integers and the
            // kernel-owned source contains a complete initialized descriptor.
            let task = unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<RknpuTask>()) };
            tasks.push(task);
        }
        Ok(tasks)
    }

    fn validate_submit_dma(
        &self,
        args: &RknpuSubmit,
        tasks: &[RknpuTask],
        task_bytes: u64,
    ) -> VfsResult<()> {
        let handles = self.handles.lock();
        let contains = |address, length| {
            handles
                .entries
                .values()
                .filter(|entry| entry.published)
                .any(|entry| {
                    range_contains(
                        entry.registration.dma_addr().as_u64(),
                        entry.registration.len(),
                        address,
                        length,
                    )
                })
        };
        if args.task_base_addr != 0
            && !task_base_addr_is_valid(
                args.task_base_addr,
                contains(args.task_base_addr, task_bytes),
            )
        {
            return Err(VfsError::BadAddress);
        }
        for task in tasks {
            let command_bytes = (task.regcfg_amount as u64)
                .checked_mul(mem::size_of::<u64>() as u64)
                .ok_or(VfsError::InvalidData)?;
            if command_bytes == 0 {
                return Err(VfsError::InvalidData);
            }
            if task.regcmd_addr > u32::MAX as u64 || !contains(task.regcmd_addr, command_bytes) {
                return Err(VfsError::BadAddress);
            }
        }
        Ok(())
    }

    fn log_first_completed_command(&self, tasks: &[RknpuTask]) {
        use core::sync::atomic::{AtomicBool, Ordering};
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if LOGGED.load(Ordering::Relaxed) || tasks.is_empty() {
            return;
        }
        let command = tasks[0].regcmd_addr;
        let entry = self
            .handles
            .lock()
            .entries
            .values()
            .filter(|entry| entry.published)
            .find(|entry| {
                range_contains(
                    entry.registration.dma_addr().as_u64(),
                    entry.registration.len(),
                    command,
                    1,
                )
            })
            .cloned();
        if let Some(entry) = entry
            && let Some(differs) = entry
                .backing
                .dma_differs_from_phys(entry.registration.dma_addr(), command)
            && !LOGGED.swap(true, Ordering::Relaxed)
        {
            info!("rknpu: completed command dma_ne_pa={differs}");
        }
    }

    fn write_task_status(
        buffer: &DmaBufBacking,
        range: ByteRange,
        tasks: &[RknpuTask],
    ) -> VfsResult {
        // Do not overwrite shared descriptors with the snapshot. Hold the CPU
        // gate for all feedback fields to exclude concurrent gated DMA.
        let mut bytes = buffer.cpu_bytes()?;
        for (index, task) in tasks.iter().enumerate() {
            let offset = range.offset()
                + index * mem::size_of::<RknpuTask>()
                + mem::offset_of!(RknpuTask, int_status);
            bytes.write(offset, &task.int_status.to_ne_bytes())?;
        }
        Ok(())
    }

    /// Rockchip's MEM_CREATE also resolves a handle obtained through PRIME.
    /// Lookup keeps both the exporting owner's quota and the existing mapping.
    fn create_or_query_gem(
        &self,
        request: &mut RknpuMemCreate,
    ) -> VfsResult<Option<PendingGem<'_>>> {
        let (entry, pending) = if request.handle == 0 {
            const CACHEABLE: u32 = 1 << 1;
            const WRITE_COMBINE: u32 = 1 << 2;
            let memory_type = match request.flags & (CACHEABLE | WRITE_COMBINE) {
                CACHEABLE => CpuMemoryType::WriteBack,
                0 | WRITE_COMBINE => CpuMemoryType::NonCacheable,
                _ => return Err(VfsError::InvalidInput),
            };
            let size = usize::try_from(request.size).map_err(|_| VfsError::InvalidInput)?;
            let dma = rknpu::dma().map_err(map_rknpu_error)?;
            let backing = DmaBufBacking::for_npu(&self.owner, &dma, size, memory_type)?;
            let (entry, rollback) = self.install_gem(backing, &mut request.handle)?;
            (entry, Some(rollback))
        } else {
            (self.gem(request.handle)?, None)
        };
        request.size = entry.backing.size() as u64;
        // These buffers are backed by system RAM, without on-chip SRAM.
        request.sram_size = 0;
        request.obj_addr = entry.token.to_abi();
        request.dma_addr = entry.registration.dma_addr().as_u64();
        Ok(pending)
    }

    fn install_gem(
        &self,
        backing: Arc<DmaBufBacking>,
        handle: &mut u32,
    ) -> VfsResult<(GemEntry, PendingGem<'_>)> {
        let (token, registration) = backing.register_npu()?;
        let entry = GemEntry {
            registration,
            backing,
            token,
            published: false,
        };
        let mut handles = self.handles.lock();
        *handle = u32::try_from(handles.next).map_err(|_| VfsError::NoMemory)?;
        handles.next += 1;
        handles.entries.insert(*handle, entry.clone());
        Ok((
            entry,
            PendingGem {
                file: self,
                handle: *handle,
                committed: false,
            },
        ))
    }

    fn gem(&self, handle: u32) -> VfsResult<GemEntry> {
        self.handles
            .lock()
            .entries
            .get(&handle)
            .filter(|entry| entry.published)
            .cloned()
            .ok_or(VfsError::InvalidInput)
    }

    fn remove_handle(&self, handle: u32) -> VfsResult<GemEntry> {
        let mut handles = self.handles.lock();
        if !handles
            .entries
            .get(&handle)
            .is_some_and(|entry| entry.published)
        {
            return Err(VfsError::InvalidInput);
        }
        // Return the detached entry so it is dropped outside both locks.
        handles
            .entries
            .remove(&handle)
            .ok_or(VfsError::InvalidInput)
    }

    fn sync_gem(&self, request: &RknpuMemSync) -> VfsResult {
        let (to_device, from_device) = decode_mem_sync_flags(request.flags)?;
        let token = ObjectToken::from_abi(request.obj_addr).ok_or(VfsError::InvalidInput)?;
        let (buffer, relative) = self.resolve_object(token).ok_or(VfsError::InvalidInput)?;
        if buffer.is_quarantined() {
            return Err(VfsError::Io);
        }
        let range = object_range(buffer.size(), relative, request.offset, request.size)
            .ok_or(VfsError::InvalidInput)?;
        if to_device {
            buffer.sync_range(CpuSync::PublishCpuWrites, range)?;
        }
        if from_device {
            buffer.sync_range(CpuSync::AcquireDeviceWrites, range)?;
        }
        Ok(())
    }

    fn drm_prime_handle_to_fd_ioctl(&self, data: &mut [u8]) -> VfsResult<PreparedFileDescriptor> {
        if data.len() < mem::size_of::<DrmPrimeHande>() {
            return Err(VfsError::InvalidInput);
        }
        let data = unsafe { &mut *(data.as_mut_ptr() as *mut DrmPrimeHande) };
        let backing = self
            .gem(data.handle)
            .map_err(|_| VfsError::NotFound)?
            .backing;
        // Match `MEM_CREATE` read-write exposure: userspace mappers (including
        // librockchip_mpp) gate PROT_WRITE on `F_GETFL & O_RDWR`. Each export
        // creates a fresh open file description with its own CPU access session
        // sharing the same backing and reservation object.
        let exported: Arc<dyn FileLike> = Arc::try_new(DmaBufFile::from_backing(
            backing,
            linux_raw_sys::general::O_RDWR,
        ))
        .map_err(|_| VfsError::NoMemory)?;
        let fd = prepare_file_like(|| Ok(exported), prime_fd_cloexec(data.flags))
            .map_err(|_| VfsError::NoMemory)?;
        data.fd = fd.fd();
        Ok(fd)
    }

    fn drm_prime_fd_to_handle_ioctl(&self, data: &mut [u8]) -> VfsResult<Option<PendingGem<'_>>> {
        if data.len() < mem::size_of::<DrmPrimeHande>() {
            return Err(VfsError::InvalidInput);
        }
        let req = unsafe { &mut *(data.as_mut_ptr() as *mut DrmPrimeHande) };
        let file = resolve_contiguous_dmabuf(req.fd).ok_or(VfsError::InvalidInput)?;
        // Retain only the shared backing so closing the importing fd still drops
        // its DmaBufFile and finalizes any active CPU access session.
        let backing = file.backing();
        drop(file);
        if backing.is_quarantined() {
            return Err(VfsError::Io);
        }
        // Match Linux `drm_gem_prime_fd_to_handle`: re-importing the same
        // dma-buf on one open file returns its existing local handle without
        // arming a rollback guard that could destroy it on copy-out failure.
        if let Some(existing) = self.find_local_handle_for_owner(backing.owner_key())? {
            req.handle = existing;
            return Ok(None);
        }
        let (_, rollback) = self.install_gem(backing, &mut req.handle)?;
        Ok(Some(rollback))
    }

    fn find_local_handle_for_owner(&self, owner_key: usize) -> VfsResult<Option<u32>> {
        let handles = self.handles.lock();
        match handles
            .entries
            .iter()
            .find(|(_, entry)| entry.backing.owner_key() == owner_key)
        {
            Some((&handle, entry)) if entry.published => Ok(Some(handle)),
            // A concurrent copy-out either publishes this entry or removes it.
            // Do not return the pending number or install a duplicate.
            Some(_) => Err(VfsError::ResourceBusy),
            None => Ok(None),
        }
    }
}

fn finish_submit(result: VfsResult<SubmitFeedback>, copy: VfsResult) -> VfsResult {
    match (result?, copy) {
        (SubmitFeedback::Written, Ok(())) => Ok(()),
        // Hardware already ran. Neither a busy backing nor a bad copy-out
        // pointer is a reason to invite replay of the same raw command.
        _ => Err(VfsError::Io),
    }
}

fn decode_rknpu_action(raw: u32) -> VfsResult<RknpuAction> {
    let action = match raw {
        0 => RknpuAction::GetHwVersion,
        1 => RknpuAction::GetDrvVersion,
        2 => RknpuAction::GetFreq,
        3 => RknpuAction::SetFreq,
        4 => RknpuAction::GetVolt,
        5 => RknpuAction::SetVolt,
        6 => RknpuAction::ActReset,
        7 => RknpuAction::GetBwPriority,
        8 => RknpuAction::SetBwPriority,
        9 => RknpuAction::GetBwExpect,
        10 => RknpuAction::SetBwExpect,
        11 => RknpuAction::GetBwTw,
        12 => RknpuAction::SetBwTw,
        13 => RknpuAction::ActClrTotalRwAmount,
        14 => RknpuAction::GetDtWrAmount,
        15 => RknpuAction::GetDtRdAmount,
        16 => RknpuAction::GetWtRdAmount,
        17 => RknpuAction::GetTotalRwAmount,
        18 => RknpuAction::GetIommuEn,
        19 => RknpuAction::SetProcNice,
        20 => RknpuAction::PowerOn,
        21 => RknpuAction::PowerOff,
        22 => RknpuAction::GetTotalSramSize,
        23 => RknpuAction::GetFreeSramSize,
        24 => RknpuAction::GetIommuDomainId,
        25 => RknpuAction::SetIommuDomainId,
        _ => return Err(VfsError::InvalidInput),
    };
    Ok(action)
}

fn task_base_addr_is_valid(address: u64, dma_range_valid: bool) -> bool {
    address == 0 || (address <= u32::MAX as u64 && dma_range_valid)
}

/// Return whether `[address, address + length)` is fully contained in a GEM
/// buffer. All arithmetic is checked because both values originate in ioctl
/// data and are later programmed into a device-visible address register.
fn range_contains(base: u64, size: usize, address: u64, length: u64) -> bool {
    let Some(buffer_end) = base.checked_add(size as u64) else {
        return false;
    };
    let Some(end) = address.checked_add(length) else {
        return false;
    };
    address >= base && end <= buffer_end
}

struct PendingGem<'a> {
    file: &'a Card1File,
    handle: u32,
    committed: bool,
}

impl PendingGem<'_> {
    fn commit(mut self) {
        let _operation = self.file.operation.lock();
        let mut handles = self.file.handles.lock();
        let entry = handles
            .entries
            .get_mut(&self.handle)
            .expect("pending GEM lost before copy-out");
        entry.published = true;
        self.committed = true;
    }
}

impl Drop for PendingGem<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let removed = {
                let _operation = self.file.operation.lock();
                self.file.handles.lock().entries.remove(&self.handle)
            };
            debug_assert!(removed.is_some_and(|entry| !entry.published));
        }
    }
}

fn prime_fd_cloexec(flags: u32) -> bool {
    flags & O_CLOEXEC != 0
}

fn map_handle_from_offset(offset: u64) -> Option<u32> {
    if offset & ((1 << PAGE_SHIFT) - 1) != 0 {
        return None;
    }
    let handle = u32::try_from(offset >> PAGE_SHIFT).ok()?;
    (handle != 0).then_some(handle)
}

/// Copies data from user space to a kernel-owned byte slice.
fn copy_from_user(current: &UserTaskRef, dst: &mut [u8], src: usize) -> Result<(), VfsError> {
    let bytes = vm_load(current, src as *const u8, dst.len()).map_err(|err| {
        warn!("[rknpu]: copy_from_user failed: {err:?}");
        VfsError::BadAddress
    })?;
    dst.copy_from_slice(&bytes);
    Ok(())
}

/// Copies a kernel-owned byte slice to user space.
fn copy_to_user(current: &UserTaskRef, dst: usize, src: &[u8]) -> Result<(), VfsError> {
    vm_write_slice(current, dst as *mut u8, src).map_err(|err| {
        warn!("[rknpu]: copy_to_user failed: {err:?}");
        VfsError::BadAddress
    })
}

/// DRM_IOCTL_GEM_FLINK ioctl argument type
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmGemFlink {
    /// GEM handle
    handle: u32,
    /// GEM name
    name: u32,
}

/// Handles DRM GEM flink ioctl command
fn drm_gem_flink_ioctl(data: &mut [u8]) -> VfsResult<usize> {
    if data.len() < mem::size_of::<DrmGemFlink>() {
        return Err(VfsError::InvalidInput);
    }
    let data = unsafe { &mut *(data.as_mut_ptr() as *mut DrmGemFlink) };
    info!("drm_gem_flink_ioctl called: {:#?}", data);
    Err(VfsError::NotFound)
}

/// DRM prime handle structure
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct DrmPrimeHande {
    /// Handle
    handle: u32,
    /// Flags
    flags: u32,
    /// File descriptor
    fd: i32,
}

/// Resolves a request `(offset, len)` relative to an object token offset.
///
/// A zero length selects all remaining bytes from the resolved start to `size`.
/// Returns `None` on overflow or when the resulting interval exceeds `size`.
fn decode_mem_sync_flags(flags: u32) -> VfsResult<(bool, bool)> {
    const TO_DEVICE: u32 = 1 << 0;
    const FROM_DEVICE: u32 = 1 << 1;

    if flags == 0 || flags & !(TO_DEVICE | FROM_DEVICE) != 0 {
        return Err(VfsError::InvalidInput);
    }
    Ok((flags & TO_DEVICE != 0, flags & FROM_DEVICE != 0))
}

fn object_range(size: usize, relative: usize, offset: u64, len: u64) -> Option<ByteRange> {
    let offset = usize::try_from(offset).ok()?;
    let start = relative.checked_add(offset)?;
    let remaining = size.checked_sub(start)?;
    let len = if len == 0 {
        remaining
    } else {
        usize::try_from(len).ok()?
    };
    ByteRange::new(start, len, size).ok()
}

#[cfg(all(test, not(axtest)))]
mod tests {

    use super::*;

    #[test]
    fn completed_submission_with_missing_feedback_is_not_retryable() {
        assert!(finish_submit(Ok(SubmitFeedback::Written), Ok(())).is_ok());
        assert!(matches!(
            finish_submit(Ok(SubmitFeedback::Unavailable), Ok(())),
            Err(VfsError::Io)
        ));
        assert!(matches!(
            finish_submit(Ok(SubmitFeedback::Written), Err(VfsError::BadAddress)),
            Err(VfsError::Io)
        ));
        assert!(matches!(
            finish_submit(Err(VfsError::ResourceBusy), Ok(())),
            Err(VfsError::ResourceBusy)
        ));
    }

    #[test]
    fn prime_export_honors_cloexec_flag() {
        assert!(prime_fd_cloexec(linux_raw_sys::general::O_CLOEXEC as u32));
        assert!(!prime_fd_cloexec(0));
    }

    #[test]
    fn mem_map_offset_decodes_to_handle() {
        assert_eq!(map_handle_from_offset(0x1000), Some(1));
        assert_eq!(map_handle_from_offset(0x2000), Some(2));
        assert_eq!(map_handle_from_offset(0), None);
        assert_eq!(map_handle_from_offset(0x1001), None);
    }

    #[test]
    fn dma_range_requires_full_containment() {
        assert!(range_contains(0x1000, 0x1000, 0x1800, 0x800));
        assert!(!range_contains(0x1000, 0x1000, 0x2000, 1));
        assert!(!range_contains(0x1000, 0x1000, 0x3000, 1));
    }

    #[test]
    fn dma_range_rejects_integer_wraparound() {
        assert!(!range_contains(u64::MAX - 1, 4, u64::MAX - 1, 4));
        assert!(!range_contains(0x1000, 0x1000, u64::MAX - 1, 4));
    }

    #[test]
    fn submit_task_span_rejects_empty_and_unbounded_ranges() {
        assert!(Card1File::submit_task_span(&RknpuSubmit::default(), RKNPU_CORE0_MASK).is_err());

        let mut args = RknpuSubmit {
            task_start: u32::MAX,
            task_number: u32::MAX,
            ..RknpuSubmit::default()
        };
        assert!(Card1File::submit_task_span(&args, RKNPU_CORE0_MASK).is_err());

        args.task_start = 0;
        args.task_number = 4096;
        assert!(Card1File::submit_task_span(&args, RKNPU_CORE0_MASK).is_err());
    }

    #[test]
    fn submit_task_span_ignores_unselected_subcore_slots() {
        let mut args = RknpuSubmit {
            task_start: 17,
            task_number: 1,
            core_mask: RKNPU_CORE0_MASK,
            ..RknpuSubmit::default()
        };
        args.subcore_task[1].task_start = u32::MAX;
        args.subcore_task[1].task_number = u32::MAX;
        args.subcore_task[4].task_start = u32::MAX;
        args.subcore_task[4].task_number = u32::MAX;

        assert_eq!(
            Card1File::submit_task_span(&args, RKNPU_CORE0_MASK).unwrap(),
            (17, 18)
        );
    }

    #[test]
    fn zero_task_base_addr_is_valid_abi_input() {
        assert!(task_base_addr_is_valid(0, false));
        assert!(!task_base_addr_is_valid(1, false));
        assert!(task_base_addr_is_valid(1, true));
    }

    #[test]
    fn object_range_resolves_interior_tokens_and_checks_the_requested_tail() {
        let base = 0x10000;
        let size = 0x1000;
        let base_token = ObjectToken::from_abi(base).unwrap();
        let inside = ObjectToken::from_abi(base + 0x40)
            .unwrap()
            .offset_in(base_token, size)
            .unwrap();
        let tail = object_range(size, inside, 0x80, 0).unwrap();
        assert_eq!(tail.offset(), 0xc0);
        assert_eq!(tail.len(), size - 0xc0);
        assert!(object_range(size, inside, 0x80, (size - 0xc0 + 1) as u64).is_none());
        assert!(object_range(size, inside, u64::MAX, 0).is_none());
        assert!(
            ObjectToken::from_abi(base + size as u64)
                .unwrap()
                .offset_in(base_token, size)
                .is_none()
        );
        assert!(
            ObjectToken::from_abi(base - 1)
                .unwrap()
                .offset_in(base_token, size)
                .is_none()
        );
        assert!(ObjectToken::from_abi(0).is_none());
        assert!(ObjectToken::from_abi(u64::MAX).is_none());
    }

    #[test]
    fn mem_sync_flags_reject_empty_and_unknown_bits() {
        assert_eq!(decode_mem_sync_flags(0), Err(VfsError::InvalidInput));
        assert_eq!(decode_mem_sync_flags(1), Ok((true, false)));
        assert_eq!(decode_mem_sync_flags(2), Ok((false, true)));
        assert_eq!(decode_mem_sync_flags(3), Ok((true, true)));
        assert_eq!(decode_mem_sync_flags(4), Err(VfsError::InvalidInput));
        assert_eq!(decode_mem_sync_flags(1 | 8), Err(VfsError::InvalidInput));
    }
}
