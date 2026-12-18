use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use ax_alloc::UsageKind;
use ax_block::{
    BlockError, BlockResult,
    block::runtime::{BlockIrqAction, BlockIrqSource, RdifBlockDevice, RdifBlockGroup},
    os::{
        BlockIrqOutcome, BlockIrqRegistrar, BlockIrqRegistration, BlockNotification,
        BlockRuntimeOps, BlockThread, BlockTimeProvider,
    },
};
use ax_fs_ng::os::{FsPage, FsPageProvider};
use ax_lazyinit::LazyInit;
use ax_task::runtime::RuntimeStatus;
use axfs_ng_vfs::Mountpoint;

use crate::task::{
    sched::{CpuId, CpuSet},
    sync::{
        RawSpinLock,
        irq::{IrqWaitCell, IrqWorkerWaiter},
    },
    thread::{TaskError, ThreadHandle, ThreadId},
};

struct RuntimeTimeProvider;

impl BlockTimeProvider for RuntimeTimeProvider {
    fn wall_time(&self) -> Duration {
        ax_hal::time::wall_time()
    }

    fn monotonic_time(&self) -> Duration {
        ax_hal::time::monotonic_time()
    }
}

struct RuntimePageProvider;

impl FsPageProvider for RuntimePageProvider {
    fn alloc_page(&self) -> axfs_ng_vfs::VfsResult<FsPage> {
        let addr = ax_alloc::global_allocator()
            .alloc_pages(1, ax_fs_ng::os::memory::PAGE_SIZE, UsageKind::PageCache)
            .map_err(|_| axfs_ng_vfs::VfsError::NoMemory)?;
        Ok(unsafe { FsPage::from_raw(addr) })
    }

    fn dealloc_page(&self, page: FsPage) {
        ax_alloc::global_allocator().dealloc_pages(page.addr(), 1, UsageKind::PageCache);
    }

    fn virt_to_phys(&self, vaddr: usize) -> Option<usize> {
        Some(ax_hal::mem::virt_to_phys(ax_hal::mem::VirtAddr::from(vaddr)).as_usize())
    }
}

struct RuntimeNotification {
    event: IrqWaitCell,
    waiter: LazyInit<RuntimeNotificationWaiter>,
}

struct RuntimeNotificationWaiter {
    owner: ThreadId,
    irq: IrqWorkerWaiter,
}

impl RuntimeNotification {
    const fn new() -> Self {
        Self {
            event: IrqWaitCell::new(),
            waiter: LazyInit::new(),
        }
    }

    fn publish(&self) {
        let _result = self.event.notify();
    }

    fn wait_inner(&self, timeout: Option<Duration>) -> bool {
        let current = crate::task::thread::current::current_thread_handle()
            .unwrap_or_else(|error| panic!("block notification has no scheduler thread: {error}"));
        let waiter = self.waiter.get_or_init(|| RuntimeNotificationWaiter {
            owner: current.id(),
            irq: IrqWorkerWaiter::new(current.wake_handle()),
        });
        assert_eq!(
            waiter.owner,
            current.id(),
            "one block notification must be consumed by one fixed service thread"
        );

        match timeout {
            Some(timeout) => waiter
                .irq
                .wait_timeout(&self.event, timeout)
                .unwrap_or_else(|error| panic!("block notification wait failed: {error}")),
            None => {
                waiter
                    .irq
                    .wait(&self.event)
                    .unwrap_or_else(|error| panic!("block notification wait failed: {error}"));
                false
            }
        }
    }
}

impl BlockNotification for RuntimeNotification {
    fn notify(&self) {
        self.publish();
    }

    #[track_caller]
    fn wait(&self) {
        let _timed_out = self.wait_inner(None);
    }

    #[track_caller]
    fn wait_timeout(&self, duration: Duration) -> bool {
        self.wait_inner(Some(duration))
    }
}

struct RuntimeBlockThread {
    // Joining consumes the scheduler handle. This gate protects only the
    // move-out and is always released before the potentially blocking join.
    // No IRQ path observes this state, so masking local IRQs would only widen
    // interrupt latency without adding serialization.
    task: RawSpinLock<Option<ThreadHandle>>,
}

impl BlockThread for RuntimeBlockThread {
    fn join(&self) {
        let Some(task) = self.task.lock().take() else {
            return;
        };
        (task)
            .join()
            .unwrap_or_else(|error| panic!("failed to join block maintenance thread: {error}"));
    }
}

struct RuntimeTaskOps;

static ONLINE_BLOCK_CPUS: AtomicUsize = AtomicUsize::new(1);

impl BlockRuntimeOps for RuntimeTaskOps {
    fn current_cpu(&self) -> usize {
        ax_hal::percpu::this_cpu_id()
    }

    fn online_cpu_count(&self) -> usize {
        ONLINE_BLOCK_CPUS.load(Ordering::Acquire)
    }

    fn can_block(&self) -> bool {
        crate::task::thread::current::current_thread_id().is_ok()
            && !crate::guard::in_atomic_context()
    }

    fn notification(&self) -> Arc<dyn BlockNotification> {
        Arc::new(RuntimeNotification::new())
    }

    fn spawn_pinned(
        &self,
        name: String,
        cpu: usize,
        entry: Box<dyn FnOnce() + Send + 'static>,
    ) -> BlockResult<Box<dyn BlockThread>> {
        if cpu >= ax_hal::cpu_num() {
            return Err(BlockError::InvalidRequest);
        }
        let cpu = u32::try_from(cpu).map_err(|_| BlockError::InvalidRequest)?;
        let mut affinity = CpuSet::empty(ax_hal::cpu_num());
        if !affinity.insert(CpuId::new(cpu)) {
            return Err(BlockError::InvalidRequest);
        }
        let task = crate::thread::builder(name)
            .stack_size(crate::runtime_default_task_stack_size())
            .affinity(affinity)
            .spawn(entry)
            .map_err(task_error_to_block_error)?;
        Ok(Box::new(RuntimeBlockThread {
            task: RawSpinLock::new(Some(task)),
        }))
    }
}

fn task_error_to_block_error(error: TaskError) -> BlockError {
    match error {
        TaskError::InvalidConfiguration
        | TaskError::InvalidCpuCount(_)
        | TaskError::InvalidCpu(_)
        | TaskError::InvalidNice(_)
        | TaskError::InvalidRtPriority(_)
        | TaskError::InvalidRoundRobinQuantum
        | TaskError::InvalidDeadline { .. }
        | TaskError::UnsupportedDeadlineFlags(_) => BlockError::InvalidRequest,
        // Linux kthread_create_on_node() reports task-object allocation and
        // kernel-thread capacity failures as ENOMEM to kernel worker callers.
        TaskError::TimerCapacity | TaskError::ThreadCapacity => BlockError::NoMemory,
        TaskError::RuntimeFailure(status) if status == RuntimeStatus::NoMemory as u32 => {
            BlockError::NoMemory
        }
        TaskError::CpuOffline(_)
        | TaskError::CpuNotQuiescent(_)
        | TaskError::LastOnlineCpu(_)
        | TaskError::DeadlineAdmission
        | TaskError::DeadlineAffinity
        | TaskError::ActiveTimerAffinity
        | TaskError::ThreadBusy => BlockError::ResourceBusy,
        TaskError::StaleThreadId => BlockError::NotFound,
        TaskError::UnsafeContext
        | TaskError::NotInitialized
        | TaskError::InvalidRuntimeHandle
        | TaskError::CpuOwnerBorrowed
        | TaskError::CpuOwnerMismatch { .. }
        | TaskError::ExecutorOwnerMismatch { .. }
        | TaskError::CpuAlreadyOnline(_)
        | TaskError::InvalidTransition { .. }
        | TaskError::AlreadyQueued
        | TaskError::NotReady
        | TaskError::NotExited
        | TaskError::NoRunnableThread
        | TaskError::InvalidPiState
        | TaskError::InvalidPiWaitState(_)
        | TaskError::PiCycle
        | TaskError::PiChainLimit { .. }
        | TaskError::RuntimeFailure(_) => BlockError::InvalidState,
    }
}

struct RuntimeBlockIrqRegistrar;

struct RuntimeBlockIrqRegistration {
    name: String,
    handle: ax_hal::irq::IrqHandle,
}

impl BlockIrqRegistration for RuntimeBlockIrqRegistration {
    fn enable(&self) -> BlockResult {
        ax_hal::irq::enable_irq(self.handle)?;
        Ok(())
    }

    fn disable_and_synchronize(&self) -> BlockResult {
        match ax_hal::irq::disable_irq(self.handle) {
            Ok(()) | Err(ax_hal::irq::IrqError::NotFound) => {}
            Err(error) => return Err(error.into()),
        }
        match ax_hal::irq::synchronize_irq(self.handle) {
            Ok(()) | Err(ax_hal::irq::IrqError::NotFound) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for RuntimeBlockIrqRegistration {
    fn drop(&mut self) {
        if let Err(error) = ax_hal::irq::free_irq(self.handle) {
            warn!(
                "failed to free block IRQ registration {}: {error:?}",
                self.name
            );
        }
    }
}

impl BlockIrqRegistrar for RuntimeBlockIrqRegistrar {
    fn register(
        &self,
        name: String,
        irq: irq_framework::IrqId,
        cpu: usize,
        mut action: BlockIrqAction,
    ) -> BlockResult<Box<dyn BlockIrqRegistration>> {
        let request = ax_hal::irq::IrqRequest::new(move |_context| match action.run() {
            BlockIrqOutcome::Unhandled => ax_hal::irq::IrqReturn::Unhandled,
            BlockIrqOutcome::Handled => ax_hal::irq::IrqReturn::Handled,
            BlockIrqOutcome::Wake => ax_hal::irq::IrqReturn::Wake,
        })
        .execution(ax_hal::irq::IrqExecution::NonReentrant)
        .share_mode(ax_hal::irq::ShareMode::Shared)
        .auto_enable(ax_hal::irq::AutoEnable::No)
        .affinity(ax_hal::irq::IrqAffinity::Fixed(ax_hal::irq::CpuId(cpu)));
        let handle = ax_hal::irq::request_irq(irq, request)?;
        Ok(Box::new(RuntimeBlockIrqRegistration { name, handle }))
    }
}

static TIME_PROVIDER: RuntimeTimeProvider = RuntimeTimeProvider;
static PAGE_PROVIDER: RuntimePageProvider = RuntimePageProvider;
static TASK_OPS: RuntimeTaskOps = RuntimeTaskOps;
static IRQ_REGISTRAR: RuntimeBlockIrqRegistrar = RuntimeBlockIrqRegistrar;

#[cfg(has_builtin_initramfs)]
const BUILTIN_INITRAMFS: &[u8] = include_bytes!(env!("AX_BUILTIN_INITRAMFS"));
#[cfg(not(has_builtin_initramfs))]
const BUILTIN_INITRAMFS: &[u8] = &[];

pub(super) fn init(bootargs: Option<&str>) {
    #[cfg(feature = "ext4fs")]
    axfs_backends::ext4::register_ext4().expect("register the ext4 backend before disk discovery");

    #[cfg(feature = "fatfs")]
    axfs_backends::register_vfat().expect("register the VFAT backend before disk discovery");

    ONLINE_BLOCK_CPUS.store(1, Ordering::Release);
    ax_block::os::install_dma_device_resolver(ax_driver::dma_device_for_info);
    ax_fs_ng::os::install(
        &TIME_PROVIDER,
        &PAGE_PROVIDER,
        &TASK_OPS,
        axklib::dma::op(),
        irq_registrar(),
        None,
    );
    let archive = ax_hal::boot::take_initramfs_range();
    let memory = (archive.is_some() || !BUILTIN_INITRAMFS.is_empty()).then(|| {
        let external = archive.as_ref().map(|owner| owner.bytes());
        let (fs, report) = ax_fs_ng::initramfs::unpack_sources(
            axfs_backends::memory::ramfs(),
            &[BUILTIN_INITRAMFS, external.unwrap_or(&[])],
        )
        .unwrap_or_else(|error| panic!("host initramfs unpack failed: {error:?}"));
        info!("host initramfs unpacked: {report:?}");

        // The archive pages are reclaimed immediately after this closure.  Copy
        // the target-side map into an owned allocation before releasing them so
        // panic paths never borrow initramfs memory.  Missing maps are expected
        // for early or address-only builds and retain the raw fallback.
        let context = ax_fs_ng::vfs::FsContext::new(Mountpoint::new_root(&fs).root_location())
            .expect("unpublished initramfs root must be live");
        for path in ["/symbols/kernel.axbt", "/boot/symbols/kernel.axbt"] {
            match context.read(path) {
                Ok(bytes) => {
                    match axbacktrace::install_symbol_map_owned(bytes.into_boxed_slice()) {
                        Ok(()) => info!("installed target backtrace map from {path}"),
                        Err(error) => warn!("ignored target backtrace map {path}: {error:?}"),
                    }
                    break;
                }
                Err(axfs_ng_vfs::VfsError::NotFound) => {}
                Err(error) => warn!("failed to read target backtrace map {path}: {error:?}"),
            }
        }
        for path in ["/symbols/kernel.axks", "/boot/symbols/kernel.axks"] {
            match context.read(path) {
                Ok(bytes) => {
                    match axbacktrace::install_kernel_symbol_map_owned(bytes.into_boxed_slice()) {
                        Ok(()) => info!("installed kernel symbol map from {path}"),
                        Err(error) => warn!("ignored kernel symbol map {path}: {error:?}"),
                    }
                    break;
                }
                Err(axfs_ng_vfs::VfsError::NotFound) => {}
                Err(error) => warn!("failed to read kernel symbol map {path}: {error:?}"),
            }
        }
        fs
    });
    #[cfg(target_arch = "riscv32")]
    let memory = memory.or_else(mount_esp32s31_psram_rootfs);
    if let Some(range) = archive {
        release_archive_pages(range);
    }
    #[cfg(feature = "starry-init")]
    let early_init = Some(
        ax_fs_ng::bootargs::tokens(bootargs.unwrap_or(""))
            .into_iter()
            .take_while(|arg| arg != "--")
            .filter_map(|arg| arg.strip_prefix("rdinit=").map(String::from))
            .last()
            .unwrap_or_else(|| "/init".into()),
    );
    #[cfg(not(feature = "starry-init"))]
    let early_init: Option<String> = None;
    // Starry enables VFAT for explicit mounts. Its automatic root and volume
    // discovery remains ext4, including on systems booted from a FAT ESP.
    let automatic_filesystems = if cfg!(feature = "starry-init") {
        ax_fs_ng::root::AutomaticFilesystems::Only(ax_fs_ng::BlockFilesystemType::new("ext4"))
    } else {
        ax_fs_ng::root::AutomaticFilesystems::All
    };
    let kind = ax_fs_ng::root::init_root_from_rdif_sources(
        take_rdif_block_devices(),
        take_rdif_block_groups(),
        bootargs,
        match memory {
            Some(archive) => ax_fs_ng::root::BootMemory::Archive(archive),
            None => ax_fs_ng::root::BootMemory::Empty(axfs_backends::memory::ramfs()),
        },
        early_init.as_deref(),
        ax_fs_ng::root::RootInitPolicy {
            defer: cfg!(feature = "deferred-rootfs"),
            automatic_filesystems,
        },
    );
    info!("host root selected: {kind:?}");
}

/// 加载器把 ext2 根盘放在 PSRAM 0x5090_0000（与 someboot 的 BOARD_INITRAMFS 一致）。
/// RV32 直接以物理内存块设备挂载 ext4，不经过 IRQ/DMA 驱动的 rdif-block 运行时。
#[cfg(target_arch = "riscv32")]
const ESP32S31_ROOTFS_BASE: usize = 0x5090_0000;
#[cfg(target_arch = "riscv32")]
const ESP32S31_ROOTFS_SIZE: usize = 0x1ff_000;
#[cfg(target_arch = "riscv32")]
const ESP32S31_ROOTFS_BLOCK_SIZE: usize = 512;

#[cfg(target_arch = "riscv32")]
struct Esp32s31PhysRootDisk {
    base: usize,
    len: usize,
}

#[cfg(target_arch = "riscv32")]
impl Esp32s31PhysRootDisk {
    fn offset(&self, block_id: u64, len: usize) -> Option<usize> {
        let offset = usize::try_from(block_id)
            .ok()?
            .checked_mul(ESP32S31_ROOTFS_BLOCK_SIZE)?;
        let end = offset.checked_add(len)?;
        (end <= self.len).then_some(offset)
    }
}

#[cfg(target_arch = "riscv32")]
impl ax_block::BlockDevice for Esp32s31PhysRootDisk {
    fn name(&self) -> &str {
        "esp32s31-psram-rootfs"
    }

    fn num_blocks(&self) -> u64 {
        (self.len / ESP32S31_ROOTFS_BLOCK_SIZE) as u64
    }

    fn block_size(&self) -> usize {
        ESP32S31_ROOTFS_BLOCK_SIZE
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> BlockResult {
        let offset = self
            .offset(block_id, buf.len())
            .ok_or(BlockError::InvalidRequest)?;
        // SAFETY: the loader reserved this direct-mapped PSRAM range and the
        // bounds above validate the complete request.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.base + offset) as *const u8,
                buf.as_mut_ptr(),
                buf.len(),
            );
        }
        Ok(())
    }

    fn fork_io(&self) -> BlockResult<Box<dyn ax_block::BlockDevice>> {
        Ok(Box::new(Self {
            base: self.base,
            len: self.len,
        }))
    }

    fn write_block(&mut self, block_id: u64, buf: &[u8]) -> BlockResult {
        let offset = self
            .offset(block_id, buf.len())
            .ok_or(BlockError::InvalidRequest)?;
        // SAFETY: the loader reserved this direct-mapped PSRAM range and the
        // bounds above validate the complete request.
        unsafe {
            core::ptr::copy_nonoverlapping(
                buf.as_ptr(),
                (self.base + offset) as *mut u8,
                buf.len(),
            );
        }
        Ok(())
    }

    fn flush(&mut self) -> BlockResult {
        Ok(())
    }
}

#[cfg(target_arch = "riscv32")]
fn mount_esp32s31_psram_rootfs() -> Option<axfs_ng_vfs::Filesystem> {
    let disk = Esp32s31PhysRootDisk {
        base: ESP32S31_ROOTFS_BASE,
        len: ESP32S31_ROOTFS_SIZE,
    };
    let blocks = (ESP32S31_ROOTFS_SIZE / ESP32S31_ROOTFS_BLOCK_SIZE) as u64;
    match axfs_backends::ext4::mount_device(
        Box::new(disk),
        ax_block::BlockRegion::from_num_blocks(blocks),
        false,
    ) {
        Ok(fs) => {
            info!(
                "mounted esp32s31 psram rootfs: paddr={:#x} size={:#x}",
                ESP32S31_ROOTFS_BASE, ESP32S31_ROOTFS_SIZE
            );
            Some(fs)
        }
        Err(error) => {
            warn!("failed to mount esp32s31 psram rootfs: {error:?}");
            None
        }
    }
}

fn release_archive_pages(archive: ax_hal::boot::Initramfs) {
    let Some(reclaim) = archive.finish() else {
        return;
    };
    let range = reclaim.range();
    let address = ax_hal::mem::phys_to_virt(ax_hal::mem::PhysAddr::from(range.start.as_usize()));
    // SAFETY: finish consumed the unique archive owner; all byte borrows have
    // ended and these complete pages were excluded from boot allocator regions.
    let managed = unsafe { ax_alloc::global_add_memory_compact(address.as_usize(), range.size()) }
        .expect("failed to reclaim host initramfs pages");
    if managed != 0 {
        // SAFETY: the complete range was transferred successfully above.
        unsafe { reclaim.complete() };
    }
    if managed == 0 {
        warn!("host initramfs pages retained: compact allocator metadata does not fit");
    }
    info!(
        "host initramfs reclaimed {managed} of {} complete archive bytes",
        range.size()
    );
}

#[cfg(all(feature = "smp", feature = "ipi"))]
pub(super) fn online_smp() {
    ONLINE_BLOCK_CPUS.store(ax_hal::cpu_num().max(1), Ordering::Release);
    if let Err(error) = ax_block::block::runtime::online_smp() {
        panic!("failed to expand block runtime after SMP online: {error}");
    }
}

fn irq_registrar() -> Option<&'static dyn BlockIrqRegistrar> {
    Some(&IRQ_REGISTRAR)
}

fn take_rdif_block_devices() -> Vec<RdifBlockDevice> {
    ax_driver::block::take_rdif_block_devices()
        .into_iter()
        .map(|block| {
            let (name, bindings, controller) = block.into_parts();
            let irqs = resolve_block_irqs(bindings);
            RdifBlockDevice::new_with_irqs(name, irqs, controller)
        })
        .collect()
}

fn take_rdif_block_groups() -> Vec<RdifBlockGroup> {
    ax_driver::block::take_rdif_block_groups()
        .into_iter()
        .map(|group| {
            let (name, bindings, controller) = group.into_parts();
            let irqs = resolve_block_irqs(bindings);
            RdifBlockGroup::new_with_irqs(name, irqs, controller)
        })
        .collect()
}

fn resolve_block_irqs(bindings: Vec<ax_driver::BindingIrqBinding>) -> Vec<BlockIrqSource> {
    bindings
        .into_iter()
        .filter_map(|source| {
            resolve_block_irq(source.irq).map(|irq| BlockIrqSource {
                source_id: source.source_id,
                irq,
            })
        })
        .collect()
}

fn resolve_block_irq(irq: ax_driver::BindingIrq) -> Option<irq_framework::IrqId> {
    match crate::irq::resolve_binding_irq(irq) {
        Ok(id) => Some(id),
        Err(error) => {
            warn!("failed to resolve block IRQ: {error:?}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_worker_thread_capacity_matches_linux_kthread_enomem() {
        assert_eq!(
            task_error_to_block_error(TaskError::ThreadCapacity),
            BlockError::NoMemory
        );
    }
}
