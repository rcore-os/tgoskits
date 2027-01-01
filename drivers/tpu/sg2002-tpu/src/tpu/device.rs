//! TPU 设备抽象（硬件层）
//!
//! 提供与 OS 解耦的高层 API，调用方负责将 fd / ioctl 解析为
//! `(seq_no, vaddr, paddr)` 后再调用本模块。

use core::{
    cell::Cell,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use ax_sync::RawSpinLock;
use dma_api::DeviceDma;

use super::{
    TDMA_PHYS_BASE, TIU_PHYS_BASE, TPU_DMA_ALIGN, TPU_DMA_MAX_ADDR,
    error::TpuError,
    platform::{TiuIrqCallback, TpuRuntimeState, WaitIrqFn},
    tdma::TdmaRegs,
    tiu::TiuRegs,
};
use crate::ion::IonBuffer;

/// TPU 设备状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TpuState {
    /// 未初始化
    Uninitialized,
    /// 空闲
    Idle,
    /// 运行中
    Running,
    /// 已挂起
    Suspended,
}

/// TPU 任务提交路径
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TpuSubmitPath {
    /// 普通描述符模式
    DesNormal = 0,
}

/// TPU 设备内部状态
struct TpuDeviceInner {
    /// TDMA 寄存器
    tdma: TdmaRegs,
    /// TIU 寄存器
    tiu: TiuRegs,
    /// 设备状态
    state: TpuState,
    /// 运行时状态
    runtime: TpuRuntimeState,
    /// TIU 中断回调
    tiu_irq_callback: Option<TiuIrqCallback>,
}

/// SG2002 TPU 设备（仅硬件层）
pub struct Sg2002Tpu {
    /// TDMA 寄存器基地址
    tdma_vaddr: *mut u8,
    /// TIU 寄存器基地址
    tiu_vaddr: *mut u8,
    /// Real device DMA capability bound to the `cvitek,tpu` node.
    dma: Option<DeviceDma>,
    /// 内部状态 (使用自旋锁保护)
    inner: RawSpinLock<TpuDeviceInner>,
    /// 序列号计数器
    seq_counter: AtomicU32,
    /// TDMA 中断到达标志
    irq_pending: AtomicBool,
    /// 外部 IRQ handler 命中次数
    irq_handler_hits: AtomicU64,
    /// MMIO 轮询兜底命中次数
    poll_fallback_hits: AtomicU64,
    /// 是否已经提示过兜底路径
    fallback_warned: AtomicBool,
    /// 注入的阻塞等待函数指针（0 表示未注入，退化为忙等自旋）。
    wait_fn: AtomicUsize,
}

/// 等待 TDMA 完成时每轮睡眠让出的时长（微秒）。
///
/// `run_one` 每隔该间隔被唤醒检查一次中断标志/硬件状态；注入了阻塞等待
/// 函数后这段时间睡眠让出 CPU，而非空转自旋。
const WAIT_POLL_INTERVAL_US: u64 = 100;

/// 等待 TDMA 完成的总超时（约 10 秒），以轮询间隔为步长。
const WAIT_TOTAL_STEPS: u64 = 10_000_000 / WAIT_POLL_INTERVAL_US;

impl Sg2002Tpu {
    /// 创建未初始化的 TPU 设备
    ///
    /// 使用默认物理地址，需要提供虚拟地址偏移
    ///
    /// # Safety
    /// 调用者必须确保偏移计算后的虚拟地址有效
    pub unsafe fn new() -> Self {
        let virt_offset = 0xffff_ffc0_0000_0000u64 as isize;
        let tdma_vaddr = (TDMA_PHYS_BASE as isize + virt_offset) as *mut u8;
        let tiu_vaddr = (TIU_PHYS_BASE as isize + virt_offset) as *mut u8;

        unsafe { Self::from_vaddr(tdma_vaddr, tiu_vaddr) }
    }

    /// Creates a TPU device bound to the requester's [`DeviceDma`] capability.
    ///
    /// # Safety
    ///
    /// Callers must ensure `tdma_vaddr` and `tiu_vaddr` map the TPU MMIO windows.
    pub unsafe fn with_dma(tdma_vaddr: *mut u8, tiu_vaddr: *mut u8, dma: DeviceDma) -> Self {
        // SAFETY: Caller upholds the MMIO mapping contract.
        let mut dev = unsafe { Self::from_vaddr(tdma_vaddr, tiu_vaddr) };
        dev.dma = Some(dma);
        dev
    }

    /// Returns the DMA capability bound to this TPU, if configured.
    pub fn dma(&self) -> Option<&DeviceDma> {
        self.dma.as_ref()
    }

    /// Verifies that `buffer` belongs to this TPU's DMA scope and satisfies its
    /// alignment and 32-bit addressing limits.
    pub fn check_buffer(&self, buffer: &IonBuffer) -> Result<(), TpuError> {
        let Some(dma) = self.dma.as_ref() else {
            return Err(TpuError::NotInitialized);
        };
        if !buffer.belongs_to(dma) {
            return Err(TpuError::InvalidDmabuf);
        }
        let len = buffer.mapped_len();
        if len == 0 {
            return Err(TpuError::InvalidDmabuf);
        }
        let addr = buffer.dma_addr().as_u64();
        if (addr & (TPU_DMA_ALIGN as u64 - 1)) != 0 {
            return Err(TpuError::DmabufNotAligned);
        }
        let last = addr
            .checked_add((len - 1) as u64)
            .ok_or(TpuError::InvalidDmabuf)?;
        if last > TPU_DMA_MAX_ADDR {
            return Err(TpuError::InvalidDmabuf);
        }
        Ok(())
    }

    /// Verifies that a user-supplied cache-op range lies inside `buffer`.
    pub fn check_cache_op_range(
        &self,
        buffer: &IonBuffer,
        paddr: u64,
        size: u64,
    ) -> Result<(), TpuError> {
        self.check_buffer(buffer)?;
        let len = buffer.mapped_len() as u64;
        if paddr == 0 {
            return if size <= len {
                Ok(())
            } else {
                Err(TpuError::InvalidDmabuf)
            };
        }
        let start = buffer.dma_addr().as_u64();
        let buf_end = start.checked_add(len).ok_or(TpuError::InvalidDmabuf)?;
        let op_end = paddr.checked_add(size).ok_or(TpuError::InvalidDmabuf)?;
        if paddr < start || op_end > buf_end {
            return Err(TpuError::InvalidDmabuf);
        }
        Ok(())
    }

    /// Orders CPU accesses on a validated non-cacheable ION buffer before DMA.
    pub fn sync_buffer_for_device(&self, buffer: &IonBuffer) -> Result<(), TpuError> {
        self.check_buffer(buffer)?;
        // `IonBuffer` is backed exclusively by non-cacheable `CoherentArray`
        // storage, so an ordering barrier suffices without cache-line cleaning.
        #[cfg(target_arch = "riscv64")]
        unsafe {
            core::arch::asm!("fence iorw, iorw");
        }
        Ok(())
    }

    /// Orders DMA completion before CPU reads of a validated non-cacheable ION buffer.
    pub fn sync_buffer_for_cpu(&self, buffer: &IonBuffer) -> Result<(), TpuError> {
        self.check_buffer(buffer)?;
        #[cfg(target_arch = "riscv64")]
        unsafe {
            core::arch::asm!("fence iorw, iorw");
        }
        Ok(())
    }

    /// 使用指定的虚拟地址创建 TPU 设备
    ///
    /// # Safety
    /// 调用者必须确保虚拟地址有效
    pub unsafe fn from_vaddr(tdma_vaddr: *mut u8, tiu_vaddr: *mut u8) -> Self {
        Self {
            tdma_vaddr,
            tiu_vaddr,
            dma: None,
            inner: RawSpinLock::new_initialized(TpuDeviceInner {
                tdma: unsafe { TdmaRegs::new(tdma_vaddr) },
                tiu: unsafe { TiuRegs::new(tiu_vaddr) },
                state: TpuState::Uninitialized,
                runtime: TpuRuntimeState::default(),
                tiu_irq_callback: None,
            }),
            seq_counter: AtomicU32::new(0),
            irq_pending: AtomicBool::new(false),
            irq_handler_hits: AtomicU64::new(0),
            poll_fallback_hits: AtomicU64::new(0),
            fallback_warned: AtomicBool::new(false),
            wait_fn: AtomicUsize::new(0),
        }
    }

    /// 注册 TIU 中断回调。
    ///
    /// 回调将在检测到 TIU BD 中断标志时被调用。
    pub fn register_tiu_irq_callback(&self, callback: TiuIrqCallback) {
        let mut inner = self.inner.lock();
        inner.tiu_irq_callback = Some(callback);
    }

    /// 清除 TIU 中断回调。
    pub fn clear_tiu_irq_callback(&self) {
        let mut inner = self.inner.lock();
        inner.tiu_irq_callback = None;
    }

    /// 注册阻塞等待函数（由 OS glue 注入，见 [`WaitIrqFn`]）。
    ///
    /// 注入后 `run_one` 等待 TDMA 完成时会调用它睡眠让出 CPU，而非忙等自旋；
    /// 未注入时退化为 `spin_loop`。
    pub fn set_wait_irq_fn(&self, wait_fn: WaitIrqFn) {
        self.wait_fn.store(wait_fn as usize, Ordering::Release);
    }

    /// 阻塞等待 TDMA 中断到达，最多等待 `timeout_us` 微秒。
    ///
    /// 注入了等待函数则睡眠让出 CPU 等待，否则忙等自旋一轮。
    /// 返回 `true` 表示中断已到达，`false` 表示超时（或自旋兜底一轮后未到）。
    fn wait_irq_blocking(&self, timeout_us: u64) -> bool {
        let raw = self.wait_fn.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: `wait_fn` 仅由 `set_wait_irq_fn` 写入一个合法的 `WaitIrqFn`
            // 函数指针，非零即有效。
            let wait: WaitIrqFn = unsafe { core::mem::transmute::<usize, WaitIrqFn>(raw) };
            wait(timeout_us)
        } else {
            core::hint::spin_loop();
            self.irq_pending.load(Ordering::Acquire)
        }
    }

    /// 查询中断标志是否已置位（只读，不清除）。
    ///
    /// 供 OS glue 注入的等待函数用作 `WaitQueue` 谓词。
    pub fn irq_pending(&self) -> bool {
        self.irq_pending.load(Ordering::Acquire)
    }

    /// 初始化 TPU 设备 (probe)
    pub fn init(&self) -> Result<(), TpuError> {
        let mut inner = self.inner.lock();

        // 重置命令 ID
        super::platform::resync_cmd_id(&inner.tdma, &inner.tiu);

        inner.state = TpuState::Idle;
        inner.runtime = TpuRuntimeState::default();

        info!("TPU device initialized");
        Ok(())
    }

    /// 获取设备状态
    pub fn state(&self) -> TpuState {
        self.inner.lock().state
    }

    /// 检查设备是否就绪
    pub fn is_ready(&self) -> bool {
        self.inner.lock().state == TpuState::Idle
    }

    /// 处理 TDMA 中断
    ///
    /// 应该在你的 OS 中断处理程序中调用此函数
    ///
    /// 返回是否有错误发生
    pub fn handle_irq(&self) -> bool {
        let tdma = unsafe { TdmaRegs::new(self.tdma_vaddr) };
        let reg_value = tdma.read(super::tdma::TDMA_INT_MASK);
        let int_status = (reg_value >> 16) & !super::tdma::TDMA_MASK_INIT;
        if int_status == 0 {
            return false;
        }
        let has_error =
            int_status != super::tdma::TDMA_INT_EOD && int_status != super::tdma::TDMA_INT_EOPMU;
        tdma.clear_interrupt();
        self.irq_handler_hits.fetch_add(1, Ordering::AcqRel);
        self.irq_pending.store(true, Ordering::Release);
        has_error
    }

    /// 返回中断统计：(外部 IRQ 命中次数, MMIO 轮询兜底次数)。
    pub fn irq_stats(&self) -> (u64, u64) {
        (
            self.irq_handler_hits.load(Ordering::Acquire),
            self.poll_fallback_hits.load(Ordering::Acquire),
        )
    }

    /// 获取下一个序列号
    pub fn next_seq_no(&self) -> u32 {
        self.seq_counter.fetch_add(1, Ordering::SeqCst)
    }

    /// 阻塞执行一次推理。**由 OS glue 的 worker 线程调用**。
    ///
    /// 调用方需先将 ioctl 中的 fd 解析为 `(vaddr, paddr)`。本函数会一直阻塞
    /// 到该 dmabuf 推理完成（内部可能多段 fire→等中断→检查），其间等待硬件
    /// 时通过注入的 [`WaitIrqFn`] 睡眠让出 CPU。
    ///
    /// 不在等待硬件期间持有 `inner` 自旋锁：依赖单 worker 串行访问硬件这一
    /// 前提，寄存器从 `tdma_vaddr`/`tiu_vaddr` 局部重建（同 `handle_irq`），
    /// 运行时状态放栈上，仅在状态翻转/读回调时短暂持锁。
    /// Runs one validated ION buffer owned by this TPU's DMA capability.
    pub fn run_one_buffer(&self, seq_no: u32, buffer: &IonBuffer) -> Result<(), TpuError> {
        self.check_buffer(buffer)?;
        self.run_one_with_len(
            seq_no,
            buffer.cpu_ptr().as_ptr() as usize,
            buffer.dma_addr().as_u64(),
            Some(buffer.mapped_len()),
        )
    }

    pub fn run_one(
        &self,
        seq_no: u32,
        dmabuf_vaddr: usize,
        dmabuf_paddr: u64,
    ) -> Result<(), TpuError> {
        self.run_one_with_len(seq_no, dmabuf_vaddr, dmabuf_paddr, None)
    }

    fn run_one_with_len(
        &self,
        seq_no: u32,
        dmabuf_vaddr: usize,
        dmabuf_paddr: u64,
        dmabuf_len: Option<usize>,
    ) -> Result<(), TpuError> {
        debug!(
            "[TPU] run_one: seq_no={}, vaddr=0x{:x}, paddr=0x{:x}",
            seq_no, dmabuf_vaddr, dmabuf_paddr
        );

        // 仅短暂持锁：校验/翻转状态并取出 TIU 回调，随后立即释放，
        // 不在等待硬件期间持锁（否则 worker 无法睡眠让出 CPU）。
        let tiu_irq_callback = {
            let mut inner = self.inner.lock();
            if inner.state != TpuState::Idle && inner.state != TpuState::Uninitialized {
                return Err(TpuError::NotInitialized);
            }
            inner.state = TpuState::Running;
            inner.tiu_irq_callback
        };

        // 寄存器为纯 MMIO vaddr 包装，单 worker 串行访问，无需持锁重建。
        let tdma = unsafe { TdmaRegs::new(self.tdma_vaddr) };
        let tiu = unsafe { TiuRegs::new(self.tiu_vaddr) };

        // 运行时状态放栈上：worker 是唯一访问者，避免借用 vs 锁的张力。
        let mut runtime = TpuRuntimeState {
            current_seq_no: seq_no,
            tiu_irq_callback,
            ..TpuRuntimeState::default()
        };

        // 简化版超时检查 (使用 Cell 实现内部可变性)
        let timeout_counter = Cell::new(0u64);
        let timeout_limit = 10_000_000_000u64; // 大约 10 秒
        self.irq_pending.store(false, Ordering::Release);
        let tdma_irq_poll = unsafe { TdmaRegs::new(self.tdma_vaddr) };

        let wait_irq = || -> Result<(), TpuError> {
            // 优先等待外部 IRQ：每轮睡眠 `WAIT_POLL_INTERVAL_US` 让出 CPU，
            // 醒来后检查中断标志；并保留直接读 TDMA 状态寄存器的 MMIO 兜底。
            let mut steps = 0u64;
            while steps < WAIT_TOTAL_STEPS {
                if self.irq_pending.swap(false, Ordering::AcqRel) {
                    return Ok(());
                }

                // 兜底：若外部 IRQ 未投递到内核，直接读取 TDMA 中断状态寄存器。
                let int_status = tdma_irq_poll.get_int_status();
                if int_status == super::tdma::TDMA_INT_EOD
                    || int_status == super::tdma::TDMA_INT_EOPMU
                {
                    tdma_irq_poll.clear_interrupt();
                    self.poll_fallback_hits.fetch_add(1, Ordering::AcqRel);
                    if self
                        .fallback_warned
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        warn!("[TPU] external IRQ path not observed yet, using MMIO poll fallback");
                    }
                    return Ok(());
                }

                // 睡眠让出 CPU 一轮；若注入的等待函数报告 IRQ 已到达则下一轮
                // 立即被 swap 命中返回。
                self.wait_irq_blocking(WAIT_POLL_INTERVAL_US);
                steps += 1;
            }
            Err(TpuError::Timeout)
        };

        let timeout_checker = || -> bool {
            let next = timeout_counter.get().saturating_add(1);
            timeout_counter.set(next);
            next > timeout_limit
        };

        let result = unsafe {
            super::platform::run_dmabuf_with_len(
                &tdma,
                &tiu,
                dmabuf_vaddr as *const u8,
                dmabuf_paddr,
                dmabuf_len,
                &mut runtime,
                wait_irq,
                timeout_checker,
            )
        };

        {
            let mut inner = self.inner.lock();
            inner.runtime = runtime;
            inner.state = TpuState::Idle;
        }

        if let Err(e) = &result {
            error!("TPU run_one failed: seq_no={}, err={:?}", seq_no, e);
        }
        result
    }

    /// Refuses cache maintenance on an unverified raw physical address.
    ///
    /// Call [`Self::sync_buffer_for_device`] with a bound [`IonBuffer`] instead
    /// of relying on a bare barrier over an unchecked user address.
    pub fn cache_flush_paddr(&self, paddr: u64, size: u64) -> Result<(), TpuError> {
        debug!(
            "Refusing unverified TPU cache flush: paddr=0x{:x}, size={}",
            paddr, size
        );
        Err(TpuError::InvalidDmabuf)
    }

    /// Refuses cache invalidation on an unverified raw physical address.
    ///
    /// Call [`Self::sync_buffer_for_cpu`] with a bound [`IonBuffer`] instead
    /// of relying on a bare barrier over an unchecked user address.
    pub fn cache_invalidate_paddr(&self, paddr: u64, size: u64) -> Result<(), TpuError> {
        debug!(
            "Refusing unverified TPU cache invalidate: paddr=0x{:x}, size={}",
            paddr, size
        );
        Err(TpuError::InvalidDmabuf)
    }

    /// 挂起 TPU
    pub fn suspend(&self) -> Result<(), TpuError> {
        let mut inner = self.inner.lock();

        if inner.state == TpuState::Suspended {
            return Ok(());
        }

        // 使用指针避免同时借用
        let tdma = &inner.tdma as *const TdmaRegs;
        let tiu = &inner.tiu as *const TiuRegs;
        let reg_backup = &mut inner.runtime.reg_backup;
        unsafe {
            super::platform::backup_registers(&*tdma, &*tiu, reg_backup);
        }
        inner.state = TpuState::Suspended;

        info!("TPU suspended");
        Ok(())
    }

    /// 恢复 TPU
    pub fn resume(&self) -> Result<(), TpuError> {
        let mut inner = self.inner.lock();

        if inner.state != TpuState::Suspended {
            return Err(TpuError::NotInitialized);
        }

        // 使用指针避免同时借用
        let tdma = &inner.tdma as *const TdmaRegs;
        let tiu = &inner.tiu as *const TiuRegs;
        let reg_backup = &inner.runtime.reg_backup;
        unsafe {
            super::platform::restore_registers(&*tdma, &*tiu, reg_backup);
        }
        inner.state = TpuState::Idle;

        info!("TPU resumed");
        Ok(())
    }

    /// 重置 TPU
    pub fn reset(&self) {
        let mut inner = self.inner.lock();
        super::platform::resync_cmd_id(&inner.tdma, &inner.tiu);
        inner.runtime = TpuRuntimeState::default();
        inner.state = TpuState::Idle;

        info!("TPU reset");
    }
}

// 实现 Send 和 Sync
unsafe impl Send for Sg2002Tpu {}
unsafe impl Sync for Sg2002Tpu {}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::{
        alloc::Layout,
        num::NonZeroUsize,
        ptr::NonNull,
    };

    use dma_api::{
        DeviceDma, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency,
        DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle,
        DmaStreaming,
    };

    use self::std::alloc::{alloc, dealloc};
    use super::{Sg2002Tpu, TpuError};
    use crate::{
        ion::{IonHeapManager, IonHeapType},
        tpu::tpu_dma_constraints,
    };

    struct FixedAddrDma(u64);

    static OWNER_BACKEND: FixedAddrDma = FixedAddrDma(0x8000_0000);
    static HIGH_ADDR_BACKEND: FixedAddrDma = FixedAddrDma(1u64 << 32);
    static UNALIGNED_BACKEND: FixedAddrDma = FixedAddrDma(0x8000_0100);

    unsafe impl DmaAllocation for FixedAddrDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn dealloc_contiguous(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
            Ok(())
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            // SAFETY: layout is validated by dma-api.
            let ptr = NonNull::new(unsafe { alloc(layout) }).ok_or(DmaError::NoMemory)?;
            // SAFETY: handle owns allocation until dealloc_coherent.
            Ok(unsafe { DmaAllocHandle::new(ptr, ptr, self.0.into(), layout) })
        }

        unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            // SAFETY: handle retains original allocation and layout.
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
            Ok(())
        }
    }

    unsafe impl DmaStreaming for FixedAddrDma {
        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            _addr: NonNull<u8>,
            _size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    impl DmaBinding for FixedAddrDma {}
    impl DmaCache for FixedAddrDma {}

    #[test]
    fn tpu_rejects_foreign_high_unaligned_and_raw_cache_ops() {
        let info = DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            tpu_dma_constraints(),
        );
        let tpu_dma = DeviceDma::new(info, &OWNER_BACKEND);
        let foreign_dma = DeviceDma::new(info, &OWNER_BACKEND);
        let tpu = unsafe { Sg2002Tpu::with_dma(core::ptr::null_mut(), core::ptr::null_mut(), tpu_dma.clone()) };

        let own_buf = IonHeapManager::new(tpu_dma)
            .alloc_buffer(64, 4096, IonHeapType::DmaCoherent)
            .unwrap();
        let foreign_buf = IonHeapManager::new(foreign_dma)
            .alloc_buffer(64, 4096, IonHeapType::DmaCoherent)
            .unwrap();

        assert_eq!(tpu.check_buffer(&own_buf), Ok(()));
        assert_eq!(tpu.check_buffer(&foreign_buf), Err(TpuError::InvalidDmabuf));
        assert_eq!(
            tpu.check_cache_op_range(&own_buf, 0x8000_0000, 4096),
            Ok(())
        );
        assert_eq!(
            tpu.check_cache_op_range(&own_buf, 0x8000_0000, 4097),
            Err(TpuError::InvalidDmabuf)
        );
        assert_eq!(
            tpu.check_cache_op_range(&own_buf, 0x7fff_f000, 64),
            Err(TpuError::InvalidDmabuf)
        );
        assert_eq!(
            tpu.cache_flush_paddr(0x8000_0000, 4096),
            Err(TpuError::InvalidDmabuf)
        );
        assert_eq!(
            tpu.cache_invalidate_paddr(0x8000_0000, 4096),
            Err(TpuError::InvalidDmabuf)
        );

        let high_dma = DeviceDma::new(info, &HIGH_ADDR_BACKEND);
        let high_tpu = unsafe { Sg2002Tpu::with_dma(core::ptr::null_mut(), core::ptr::null_mut(), high_dma.clone()) };
        let high_buf = IonHeapManager::new(high_dma)
            .alloc_buffer(64, 4096, IonHeapType::DmaCoherent)
            .unwrap();
        assert_eq!(high_tpu.check_buffer(&high_buf), Err(TpuError::InvalidDmabuf));

        let unaligned_dma = DeviceDma::new(info, &UNALIGNED_BACKEND);
        let unaligned_tpu = unsafe {
            Sg2002Tpu::with_dma(core::ptr::null_mut(), core::ptr::null_mut(), unaligned_dma.clone())
        };
        let unaligned_buf = IonHeapManager::new(unaligned_dma)
            .alloc_buffer(64, 4096, IonHeapType::DmaCoherent)
            .unwrap();
        assert_eq!(
            unaligned_tpu.check_buffer(&unaligned_buf),
            Err(TpuError::DmabufNotAligned)
        );
    }
}
