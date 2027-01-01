//! TPU 设备 OS 适配
//!
//! 将 ioctl 命令翻译为 `Sg2002Tpu` 调用，并通过 fd 解析 Ion buffer
//! 物理/虚拟地址。
//!
//! 异步模型（复刻原 Linux 驱动 `cvi_tpu_interface.c`）：`submit` 只把任务
//! 入队并唤醒常驻 worker 线程后立即返回；worker 线程串行调用
//! [`Sg2002Tpu::run_one`] 跑硬件，等待 TDMA 完成时通过 `IRQ_WQ` 睡眠让出
//! CPU；`wait` 按 `(TaskId, seq_no)` 睡 `DONE_WQ`，被 worker 完成时唤醒。
//!
//! SG2002 默认单核，worker 等硬件时必须真正睡眠让出 CPU，相机前处理才能
//! 与 TPU 推理重叠。
//!
//! # 接口约定（重要）
//!
//! - **`submit` 与 `wait` 必须在同一线程调用。** 完成项以 `(提交 runtime TaskId,
//!   用户 seq_no)` 为匹配键存入全局 `DONE_LIST`；`wait` 用「当前 runtime `TaskId` +
//!   传入 seq_no」检索。换线程 `wait` 会查不到结果而超时。该约束等价于原
//!   Linux 驱动以 `current->pid` 隔离任务的语义，并隔离了不同进程/线程偶然
//!   使用相同 `seq_no` 时的串扰（否则一个 waiter 可能取走他人的完成项）。这里的
//!   `TaskId` 只用于内核设备请求配对，从不作为 Linux TID 暴露。
//! - **`seq_no` 由用户态提供，仅需在「同一线程的在途请求之间」唯一。** 它不是
//!   内核分配的全局令牌；跨线程不保证唯一也无需唯一，因为 `TaskId` 已隔离。
//! - **buffer 生命周期：** `submit` 入队的 [`TpuTask`] 持有底层 Ion buffer 的
//!   `Arc` 强引用，直到结果被 `wait` 取走（或因 `DONE_LIST` 超限被丢弃）。
//!   因此用户在 worker 跑完前 `close(fd)` 不会导致 DMA 物理页被回收
//!   （防 use-after-free）。

use alloc::{collections::VecDeque, string::String, sync::Arc};
use core::{
    sync::atomic::{AtomicBool, AtomicPtr, Ordering},
    time::Duration,
};

use ax_lazyinit::LazyInit;
use ax_memory_addr::PhysAddr;
use ax_std::os::arceos::{
    task as scheduler,
    task::{
        sync::{
            WaitQueue,
            irq::{IrqRegisterResult, IrqWaitCell, IrqWaitRegistration},
        },
        thread::ThreadId,
    },
};
use sg2002_tpu::{
    ion::IonBuffer,
    tpu::{
        Sg2002Tpu,
        error::TpuError,
        types::{
            CVITPU_DMABUF_FLUSH, CVITPU_DMABUF_FLUSH_FD, CVITPU_DMABUF_INVLD,
            CVITPU_DMABUF_INVLD_FD, CVITPU_LOAD_TEE, CVITPU_PIO_MODE, CVITPU_SUBMIT_DMABUF,
            CVITPU_SUBMIT_TEE, CVITPU_UNLOAD_TEE, CVITPU_WAIT_DMABUF, CviCacheOpArg,
            CviSubmitDmaArg, CviWaitDmaArg,
        },
    },
};

use crate::{
    device::DeviceDriver,
    file::{get_file_like, ion::IonBufferFile},
    mm::{UserConstPtr, UserPtr},
    pseudofs::dev::{IrqRegistration, request_shared_disabled},
    sync::RawSpinLock,
};

/// 一个 TPU 推理任务（OS glue 侧）。
struct TpuTask {
    /// 提交 runtime task identity。与 `seq_no` 组成复合匹配键，隔离跨线程的相同 seq_no
    /// （对应原 Linux 驱动 `node->pid = current->pid` 的隔离语义）。
    task_id: ThreadId,
    /// 序列号，submit / wait 通过 `(task_id, seq_no)` 配对结果。
    seq_no: u32,
    /// 持有底层 Ion buffer 的强引用，保证 worker 跑硬件、结果被取走之前，
    /// 即使用户提前 close fd，物理 DMA 页也不会被回收（防 use-after-free）。
    buffer: Arc<IonBuffer>,
    /// 执行结果（0 成功，-1 失败），由 worker 回填。
    ret: i32,
}

/// 待执行任务队列（对应 Linux `task_list`）。
static TASK_LIST: RawSpinLock<VecDeque<TpuTask>> = RawSpinLock::new(VecDeque::new());
/// 已完成任务队列（对应 Linux `done_list`）。
static DONE_LIST: RawSpinLock<VecDeque<TpuTask>> = RawSpinLock::new(VecDeque::new());
/// `DONE_LIST` 上限。每个滞留完成项持有一个 `Arc<IonBuffer>`，提交后不 wait
/// 的线程会令其无限累积；超限丢弃最旧项以释放 buffer（对应原驱动
/// `DONE_LIST_MAX`）。
const DONE_LIST_MAX: usize = 64;
/// 唤醒 worker 取任务（对应 Linux `task_wait_queue`）。
static TASK_WQ: WaitQueue = WaitQueue::new();
/// 唤醒等待结果的提交者（对应 Linux `done_wait_queue`）。
static DONE_WQ: WaitQueue = WaitQueue::new();
/// Worker 在普通任务上下文完成 park；IRQ 只直接唤醒这个固定 waiter。
static TPU_IRQ_PARK: WaitQueue = WaitQueue::new();
static TPU_IRQ_NOTIFY: IrqWaitCell = IrqWaitCell::new();
static TPU_IRQ_WAITER: LazyInit<TpuIrqWaiter> = LazyInit::new();
/// worker 线程是否已启动（保证只 spawn 一次）。
static WORKER_SPAWNED: AtomicBool = AtomicBool::new(false);
/// 指向唯一 TPU 硬件实例，供注入的 [`tpu_wait_irq`] 读取中断标志。
///
/// SG2002 只有一个 TPU；`Sg2002Tpu` 由 worker 持有的 `Arc` 保活，实际生命
/// 周期与内核同长，这里的裸指针始终有效。
static HW_PTR: AtomicPtr<Sg2002Tpu> = AtomicPtr::new(core::ptr::null_mut());

/// TPU 字符设备
pub struct TpuDevice {
    /// 硬件层
    hw: Arc<Sg2002Tpu>,
    dma: dma_api::DeviceDma,
    resource: TpuResource,
    /// TDMA IRQ action registration.
    irq_registration: Option<IrqRegistration>,
}

const TPU_COMPATIBLES: &[&str] = &["cvitek,tpu"];
const TPU_TDMA_IRQ_NAME: &str = "tdma_irq";
const TPU_DEFAULT_MMIO_SIZE: usize = 0x1000;

/// 等待 TDMA 完成的总超时（约 10 秒）。
const TPU_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
struct TpuResource {
    node_id: rdrive::probe::fdt::NodeId,
    tdma_paddr: usize,
    tdma_size: usize,
    tiu_paddr: usize,
    tiu_size: usize,
    irq: Option<ax_irq::IrqId>,
}

impl TpuResource {
    fn probe() -> Option<Self> {
        let resource = Self::from_fdt();
        if resource.is_none() {
            warn!("[TPU] unique enabled cvitek,tpu node not found or invalid in FDT");
        }
        resource
    }

    fn from_fdt() -> Option<Self> {
        rdrive::with_fdt(|fdt| {
            let mut enabled = fdt
                .find_compatible(TPU_COMPATIBLES)
                .into_iter()
                .filter(|node| {
                    !matches!(
                        node.as_node().status(),
                        Some(rdrive::probe::fdt::Status::Disabled)
                    )
                });
            let node = enabled.next()?;
            if enabled.next().is_some() {
                warn!("[TPU] multiple enabled cvitek,tpu nodes found in FDT");
                return None;
            }
            Self::from_fdt_node(node)
        })
        .flatten()
    }

    fn from_fdt_node(node: rdrive::probe::fdt::NodeType<'_>) -> Option<Self> {
        let mut regs = node.regs().into_iter();
        let tdma = regs.next()?;
        let tiu = regs.next()?;
        let irq = match resolve_named_fdt_irq(&node, TPU_TDMA_IRQ_NAME) {
            Ok(irq) => irq,
            Err(err) => {
                warn!("[TPU] failed to resolve {TPU_TDMA_IRQ_NAME}: {err:?}");
                return None;
            }
        };

        Some(Self {
            node_id: node.id(),
            tdma_paddr: tdma.address as usize,
            tdma_size: tdma.size.unwrap_or(TPU_DEFAULT_MMIO_SIZE as u64) as usize,
            tiu_paddr: tiu.address as usize,
            tiu_size: tiu.size.unwrap_or(TPU_DEFAULT_MMIO_SIZE as u64) as usize,
            irq,
        })
    }
}

fn resolve_named_fdt_irq(
    node: &rdrive::probe::fdt::NodeType<'_>,
    name: &str,
) -> Result<Option<ax_irq::IrqId>, ax_irq::IrqError> {
    let Some(irq) = ax_driver::binding_irq_from_named_fdt_interrupt(node, name)
        .map_err(|_| ax_irq::IrqError::Unsupported)?
    else {
        return Ok(None);
    };
    ax_runtime::irq::resolve_binding_irq(irq).map(Some)
}

fn map_tpu_mmio(resource: TpuResource) -> Option<(*mut u8, *mut u8)> {
    let tdma = match axklib::mem::iomap(PhysAddr::from(resource.tdma_paddr), resource.tdma_size) {
        Ok(vaddr) => vaddr.as_mut_ptr(),
        Err(err) => {
            warn!(
                "[TPU] failed to map TDMA MMIO ({:#x} bytes): {err:?}",
                resource.tdma_size
            );
            return None;
        }
    };
    let tiu = match axklib::mem::iomap(PhysAddr::from(resource.tiu_paddr), resource.tiu_size) {
        Ok(vaddr) => vaddr.as_mut_ptr(),
        Err(err) => {
            warn!(
                "[TPU] failed to map TIU MMIO ({:#x} bytes): {err:?}",
                resource.tiu_size
            );
            return None;
        }
    };
    Some((tdma, tiu))
}

fn register_tpu_irq(irq: Option<ax_irq::IrqId>, hw: &Arc<Sg2002Tpu>) -> Option<IrqRegistration> {
    let Some(irq) = irq else {
        warn!("[TPU] TDMA IRQ not available; execution will use MMIO poll fallback");
        return None;
    };
    let hw = Arc::clone(hw);
    let registration = match request_shared_disabled(irq, move |_| {
        if hw.handle_irq() {
            warn!("[TPU] TDMA IRQ {irq:?} reports error status");
        }
        // Hard IRQ performs one bounded direct wake. Wait-queue fan-out and
        // parking remain in the fixed worker's ordinary task context.
        let _result = TPU_IRQ_NOTIFY.notify();
        ax_irq::IrqReturn::Handled
    }) {
        Ok(registration) => registration,
        Err(err) => {
            warn!("[TPU] failed to register TDMA IRQ {irq:?}: {err:?}");
            return None;
        }
    };
    if let Err(err) = registration.enable() {
        warn!("[TPU] failed to enable TDMA IRQ {irq:?}: {err:?}");
        return None;
    }
    info!("[TPU] TDMA IRQ {irq:?} registered and enabled");
    Some(registration)
}

/// 注入给 driver core 的阻塞等待函数：在超时内睡眠等待 TDMA 中断到达。
///
/// 由 worker 线程上下文调用（普通可调度任务），睡眠让出 CPU。TDMA IRQ 仅
/// 直接唤醒固定 worker registration；返回 `true` 表示观察到硬件完成，`false`
/// 表示本轮超时或 registration 不变量被破坏。
fn tpu_wait_irq(timeout_us: u64) -> bool {
    let hw = HW_PTR.load(Ordering::Acquire);
    if hw.is_null() {
        return false;
    }
    // SAFETY: HW_PTR 指向 worker 持有的 Arc 内的实例，生命周期与内核同长。
    let hw = unsafe { &*hw };
    // IrqWaitCell 的 pending/register handshake 覆盖 IRQ-before-register；
    // WaitQueue 的 park generation 再覆盖 wake-before-park。
    let current = scheduler::thread::current::current_thread_handle()
        .unwrap_or_else(|error| panic!("TPU worker has no scheduler thread: {error}"));
    let waiter = TPU_IRQ_WAITER.get_or_init(|| create_tpu_irq_waiter(&current));
    assert_eq!(
        waiter.owner,
        current.id(),
        "TPU IRQ notifications must target the fixed worker thread"
    );
    match TPU_IRQ_NOTIFY.register(&waiter.registration) {
        IrqRegisterResult::ConsumedPending => hw.irq_pending(),
        IrqRegisterResult::Registered(token) | IrqRegisterResult::NotificationInFlight(token) => {
            let _timed_out = TPU_IRQ_PARK
                .wait_timeout_until(Duration::from_micros(timeout_us), || {
                    !token.is_attached() || hw.irq_pending()
                });
            scheduler::sync::irq::quiesce_irq_wait(token)
                .unwrap_or_else(|error| panic!("TPU IRQ waiter could not quiesce: {error}"));
            hw.irq_pending()
        }
        IrqRegisterResult::Occupied => false,
    }
}

struct TpuIrqWaiter {
    owner: ThreadId,
    registration: IrqWaitRegistration,
}

fn create_tpu_irq_waiter(current: &scheduler::thread::ThreadHandle) -> TpuIrqWaiter {
    TpuIrqWaiter {
        owner: current.id(),
        registration: IrqWaitRegistration::new(current.wake_handle()),
    }
}

/// 常驻 worker 线程主循环（对应 Linux `work_thread_main`）。
///
/// 串行取任务、调用 `run_one` 跑硬件、回填结果到 `DONE_LIST` 并唤醒等待者。
/// 单 worker 保证硬件串行访问，无需额外 run 锁。
fn tpu_worker(hw: Arc<Sg2002Tpu>) {
    info!("[TPU] worker thread started");
    loop {
        // 取一个任务；队列空则睡在 TASK_WQ 上让出 CPU。
        // 注意：拿到 guard 后立即在表达式内释放，绝不持锁调用 wait*。
        let mut task = loop {
            if let Some(task) = TASK_LIST.lock_irqsave().pop_front() {
                break task;
            }
            TASK_WQ.wait_until(|| !TASK_LIST.lock_irqsave().is_empty());
        };

        // 跑硬件：内部等待 TDMA 完成时经注入的 tpu_wait_irq 睡眠让出 CPU。
        task.ret = hw
            .run_one_buffer(task.seq_no, &task.buffer)
            .map_or(-1, |_| 0);

        // 入队完成结果并唤醒等待者。若提交线程从不 wait（或 wait 前退出），其
        // 完成项会滞留并攥住 `Arc<IonBuffer>` 永不释放——故对 DONE_LIST 设上限，
        // 超限时丢弃最旧项（连带释放其 buffer 强引用），对应原 Linux 驱动的
        // `cvi_tpu_cleanup_done_list`。
        {
            let mut done = DONE_LIST.lock_irqsave();
            done.push_back(task);
            while done.len() > DONE_LIST_MAX {
                let dropped = done.pop_front();
                if let Some(t) = dropped {
                    warn!(
                        "[TPU] done list full, dropping orphaned result (task_id={:?}, seq_no={})",
                        t.task_id, t.seq_no
                    );
                }
            }
        }
        DONE_WQ.notify_all();
    }
}

impl TpuDevice {
    pub fn probe() -> Option<Self> {
        let resource = TpuResource::probe()?;
        let node = rdrive::probe::fdt::node_by_id(resource.node_id)?;
        let dma = match ax_driver::fdt_device_dma_for_active_node(
            node,
            sg2002_tpu::tpu::tpu_dma_constraints(),
        ) {
            Ok(dma) => dma,
            Err(err) => {
                warn!("[TPU] failed to bind DMA for cvitek,tpu: {err:?}");
                return None;
            }
        };
        let hw = {
            let (tdma, tiu) = map_tpu_mmio(resource)?;
            Arc::new(unsafe { Sg2002Tpu::with_dma(tdma, tiu, dma.clone()) })
        };
        Some(Self::setup(hw, dma, resource))
    }

    /// Returns the DMA capability bound to the SG2002 TPU requester.
    pub fn dma(&self) -> &dma_api::DeviceDma {
        &self.dma
    }

    /// 公共初始化：注入等待函数、注册中断、启动 worker 线程。
    fn setup(hw: Arc<Sg2002Tpu>, dma: dma_api::DeviceDma, resource: TpuResource) -> Self {
        hw.set_wait_irq_fn(tpu_wait_irq);
        if let Err(err) = hw.init() {
            warn!("[TPU] init failed: {:?}", err);
        }
        let irq_registration = register_tpu_irq(resource.irq, &hw);
        info!(
            "[TPU] resource tdma_size={:#x} tiu_size={:#x} irq={:?} irq_wait={} source=fdt",
            resource.tdma_size,
            resource.tiu_size,
            resource.irq,
            irq_registration.is_some(),
        );

        // 发布硬件指针供 tpu_wait_irq 读取中断标志，并启动唯一 worker 线程。
        if WORKER_SPAWNED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            HW_PTR.store(Arc::as_ptr(&hw) as *mut Sg2002Tpu, Ordering::Release);
            let worker_hw = hw.clone();
            crate::task::kernel_thread_builder(String::from("tpu-worker"))
                .spawn(move || tpu_worker(worker_hw))
                .expect("failed to spawn kernel thread");
        }

        Self {
            hw,
            dma,
            resource,
            irq_registration,
        }
    }

    /// 提交 DMA buffer 任务：解析 fd → 入队 → 唤醒 worker → 立即返回。
    fn submit_dmabuf(
        &self,
        current: &crate::task::UserTaskRef,
        arg: usize,
    ) -> Result<usize, TpuError> {
        // SAFETY: the ioctl record contains only integer fields. Copy it into
        // kernel storage so no user reference survives validation or blocking.
        let submit_arg = unsafe { UserConstPtr::<CviSubmitDmaArg>::from(arg).read_abi(current) }
            .map_err(|_| TpuError::InvalidDmabuf)?;

        debug!(
            "[TPU] submit dmabuf: fd={}, seq_no={}",
            submit_arg.fd, submit_arg.seq_no
        );
        if self.irq_registration.is_none() {
            warn!("[TPU] TDMA IRQ {:?} not registered", self.resource.irq);
        }

        let buffer = self.lookup_ion_buffer(submit_arg.fd)?;
        debug!(
            "[TPU] dmabuf info: handle={}, size={}",
            buffer.handle.as_u32(),
            buffer.size
        );

        let task = TpuTask {
            task_id: current.id(),
            seq_no: submit_arg.seq_no,
            buffer,
            ret: 0,
        };

        // 入队并唤醒 worker，随后立即返回（submit 不等推理）。
        TASK_LIST.lock_irqsave().push_back(task);
        TASK_WQ.notify_one();

        Ok(0)
    }

    /// 等待 DMA buffer 完成：按 `(TaskId, seq_no)` 睡 `DONE_WQ`，被 worker 唤醒后
    /// 取结果。用调用 runtime task identity 与用户 seq_no 组成复合键，隔离跨线程的相同
    /// seq_no——否则两个进程都从 seq 0 开始会互相取走对方的完成项。
    fn wait_dmabuf(
        &self,
        current: &crate::task::UserTaskRef,
        arg: usize,
    ) -> Result<usize, TpuError> {
        // SAFETY: the ioctl record contains only integer fields. In particular,
        // do not retain a mutable user reference while the wait queue sleeps.
        let wait_arg = unsafe { UserConstPtr::<CviWaitDmaArg>::from(arg).read_abi(current) }
            .map_err(|_| TpuError::InvalidDmabuf)?;
        let seq_no = wait_arg.seq_no;
        let task_id = current.id();

        // 睡在 DONE_WQ 上直到对应 (TaskId, seq_no) 出现在完成队列（或超时）。
        // wait_timeout_until 睡前复检谓词，等价 Linux wait_event。
        let timed_out = DONE_WQ.wait_timeout_until(TPU_WAIT_TIMEOUT, || {
            DONE_LIST
                .lock_irqsave()
                .iter()
                .any(|t| t.task_id == task_id && t.seq_no == seq_no)
        });

        // 取出该任务结果（即使超时也再查一次，处理临界完成）。
        let found = {
            let mut done = DONE_LIST.lock_irqsave();
            done.iter()
                .position(|t| t.task_id == task_id && t.seq_no == seq_no)
                .map(|idx| done.remove(idx).unwrap())
        };

        let (ret, result) = match found {
            Some(task) => {
                if task.ret != 0 {
                    (task.ret, Err(TpuError::Timeout))
                } else {
                    (task.ret, Ok(0))
                }
            }
            None => {
                warn!(
                    "[TPU] wait dmabuf: (task_id={task_id:?}, seq_no={seq_no}) not found \
                     (timed_out={timed_out})"
                );
                (-1, Err(TpuError::Timeout))
            }
        };
        UserPtr::<i32>::from(arg + core::mem::offset_of!(CviWaitDmaArg, ret))
            .write(current, ret)
            .map_err(|_| TpuError::InvalidDmabuf)?;
        result
    }

    /// Synchronizes a bound DMA buffer range before device access.
    fn cache_flush(
        &self,
        current: &crate::task::UserTaskRef,
        arg: usize,
    ) -> Result<usize, TpuError> {
        self.sync_cache_op(current, arg, true)
    }

    /// Synchronizes a bound DMA buffer range after device access.
    fn cache_invalidate(
        &self,
        current: &crate::task::UserTaskRef,
        arg: usize,
    ) -> Result<usize, TpuError> {
        self.sync_cache_op(current, arg, false)
    }

    /// Resolves and synchronizes a `CviCacheOpArg` range.
    ///
    /// Upstream `cvi_tpu_interface.c` ignores `dma_fd` and passes only
    /// `(paddr, size)`. When `dma_fd < 0`, match the requested range against a
    /// live registered ION buffer owned by this TPU instead of accepting an
    /// arbitrary address.
    fn sync_cache_op(
        &self,
        current: &crate::task::UserTaskRef,
        arg: usize,
        for_device: bool,
    ) -> Result<usize, TpuError> {
        // SAFETY: the ioctl record contains only integer fields.
        let op_arg = unsafe { UserConstPtr::<CviCacheOpArg>::from(arg).read_abi(current) }
            .map_err(|_| TpuError::InvalidDmabuf)?;
        let buffer = if op_arg.dma_fd >= 0 {
            self.lookup_ion_buffer(op_arg.dma_fd)?
        } else {
            let buffer = crate::pseudofs::dev::ion::global_ion_buffer_manager()
                .find_by_dma_range(op_arg.paddr, op_arg.size)
                .ok_or(TpuError::InvalidDmabuf)?;
            self.hw.check_buffer(&buffer)?;
            buffer
        };
        self.hw
            .check_cache_op_range(&buffer, op_arg.paddr, op_arg.size)?;
        if for_device {
            self.hw.sync_buffer_for_device(&buffer)?;
        } else {
            self.hw.sync_buffer_for_cpu(&buffer)?;
        }
        Ok(0)
    }

    /// Synchronizes a bound DMA buffer by fd before device access.
    fn dmabuf_flush_fd(&self, arg: usize) -> Result<usize, TpuError> {
        let fd = arg as i32;
        debug!("TPU dmabuf flush fd: {}", fd);
        let buffer = self.lookup_ion_buffer(fd)?;
        self.hw.sync_buffer_for_device(&buffer)?;
        Ok(0)
    }

    /// Synchronizes a bound DMA buffer by fd after device access.
    fn dmabuf_invld_fd(&self, arg: usize) -> Result<usize, TpuError> {
        let fd = arg as i32;
        debug!("TPU dmabuf invalidate fd: {}", fd);
        let buffer = self.lookup_ion_buffer(fd)?;
        self.hw.sync_buffer_for_cpu(&buffer)?;
        Ok(0)
    }

    /// Resolves `fd` to an [`IonBuffer`] owned by this TPU's DMA capability.
    fn lookup_ion_buffer(&self, fd: i32) -> Result<Arc<IonBuffer>, TpuError> {
        let file = get_file_like(fd).map_err(|err| {
            error!("[TPU] failed to get file for fd={}: {:?}", fd, err);
            TpuError::InvalidDmabuf
        })?;
        let ion_file: Arc<IonBufferFile> = file.downcast_arc::<IonBufferFile>().map_err(|_| {
            error!("[TPU] fd={} is not an IonBufferFile", fd);
            TpuError::InvalidDmabuf
        })?;
        let buffer = ion_file.buffer().clone();
        self.hw.check_buffer(&buffer)?;
        Ok(buffer)
    }
}

impl DeviceDriver for TpuDevice {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> axfs_ng_vfs::VfsResult<usize> {
        Ok(0)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> axfs_ng_vfs::VfsResult<usize> {
        Ok(0)
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> axfs_ng_vfs::VfsResult<usize> {
        debug!("TPU ioctl: cmd=0x{:x}, arg=0x{:x}", cmd, arg);

        let result = match cmd {
            CVITPU_SUBMIT_DMABUF => self.submit_dmabuf(current, arg),
            CVITPU_DMABUF_FLUSH_FD => self.dmabuf_flush_fd(arg),
            CVITPU_DMABUF_INVLD_FD => self.dmabuf_invld_fd(arg),
            CVITPU_DMABUF_FLUSH => self.cache_flush(current, arg),
            CVITPU_DMABUF_INVLD => self.cache_invalidate(current, arg),
            CVITPU_WAIT_DMABUF => self.wait_dmabuf(current, arg),
            CVITPU_PIO_MODE => {
                warn!("TPU PIO mode not implemented");
                Ok(0)
            }
            CVITPU_LOAD_TEE | CVITPU_SUBMIT_TEE | CVITPU_UNLOAD_TEE => {
                warn!("TPU TEE operations not supported");
                Err(TpuError::NotInitialized)
            }
            _ => {
                warn!("Unknown TPU ioctl command: 0x{:x}", cmd);
                Err(TpuError::NotInitialized)
            }
        };

        match result {
            Ok(v) => Ok(v),
            Err(e) => {
                error!("TPU ioctl error: {:?}", e);
                Err(crate::StarryError::from(e).into())
            }
        }
    }
}
