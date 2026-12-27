//! VirtualAllocator——实现 VbMemOps 的 vmalloc 风格内核页分配器。
//!
//! 对齐 Linux `vb2_vmalloc`：**虚拟连续、物理离散**——借助 ax-mm 的
//! [`KernelVirtualAllocation`] 在内核地址空间（`axmm::kernel_aspace`）取得
//! 连续虚拟段，并由同一 owner 逐页持有真实散页 backing（长时运行的系统
//! 不易因碎片而失败）。布局完全内聚：`alloc` 时计算 UAPI mmap 偏移
//! （stride）；[`MemPlane`] 的私有句柄即虚拟段基址（`as_ptr()` 暴露 CPU
//! 直写地址）。供 vivid 及 CPU 搬运场景（uvc 拼帧）。
//!
//! 帧的生命周期不在本模块自管：`Drop` 只把范围标记为 `Retiring`，由 Starry
//! 的可睡回收线程（`mm::spawn_reclaimer_task`）完成页表失效、跨核 TLB 刷新
//! 与帧归还的有界批次。因此部分安装失败、VMA 保留的最后一份引用和正常
//! `release` 都走同一条可失败的回收路径，不在只读上下文里归还物理帧。

use alloc::{sync::Arc, vec, vec::Vec};
use core::{any::Any, ptr::NonNull};

use ax_alloc::UsageKind;
use ax_media::{
    V4l2Error,
    videobuffer::{MemPlane, VbMemOps},
};
use ax_memory_addr::{PAGE_SIZE_4K, align_up_4k};
use ax_mm::{KernelVirtualAllocation, KernelVirtualAllocationLayout};
use ax_runtime::hal::paging::MappingFlags;

/// 一个已分配 buffer 的虚拟段所有权与用户映射物理索引。
struct AllocEntry {
    /// 虚拟段及其散页 backing 的唯一所有者。`Drop` 只发布 `Retiring`，
    /// 真正的页表失效、TLB 刷新和帧归还在回收线程中完成。
    allocation: KernelVirtualAllocation,
    /// 虚拟页序的物理地址，仅供用户映射使用。它不持有资源：帧由
    /// `allocation` 拥有，本向量只描述这些帧被映射到哪里。
    pages: Vec<usize>,
}

impl AllocEntry {
    /// 虚拟段基址（与 [`MemPlane::as_ptr`] 一致——CPU 直写地址）。
    fn base_vaddr(&self) -> usize {
        self.allocation.usable_range().start.as_usize()
    }
}

/// 用于 V4L2 buffer 内存的 vmalloc 风格 allocator。
///
/// 分配流程（每次 `alloc`）：用页对齐的 plane 大小和同一 usage 构造
/// [`KernelVirtualAllocationLayout`]（页对齐、无 guard 页、READ|WRITE），
/// 由 ax-mm 预留虚拟段、逐页取得物理帧并安装映射（虚拟连续、物理离散）。
/// `mmap` 偏移按 stride（页对齐 plane 大小）在 alloc 时计算，buffer 间不重叠。
pub struct VirtualAllocator {
    entries: ax_sync::Mutex<Vec<Arc<AllocEntry>>>,
}

impl VirtualAllocator {
    pub fn new() -> Self {
        Self {
            entries: ax_sync::Mutex::new_initialized(Vec::new()),
        }
    }
}

impl Default for VirtualAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl VbMemOps for VirtualAllocator {
    fn alloc(&self, sizes: &[u32]) -> Result<Vec<MemPlane>, V4l2Error> {
        if sizes.len() != 1 || sizes[0] == 0 {
            return Err(V4l2Error::InvalidArgument);
        }
        // 记录页对齐后的实际大小：用户态 mmap 的 length 是页对齐的，
        // 若记录未对齐的 size 会导致 mmap 越界检查（offset+length>end）
        // 误拒绝（Linux vb2 的 plane.length 同样是页对齐值）。
        let aligned = align_up_4k(sizes[0] as usize);
        // 仅取登记数量用于 UAPI 偏移编码，不跨锁持有。
        let buf_index = self.entries.lock().len();
        let Ok(layout) = KernelVirtualAllocationLayout::new(
            aligned,
            MappingFlags::READ | MappingFlags::WRITE,
            UsageKind::VirtMem,
        ) else {
            return Err(V4l2Error::InvalidArgument);
        };
        // 帧分配、虚拟段预留与逐页安装都在 ax-mm 内完成，期间不持有
        // entries 锁；安装中途失败的 token 已经持有整个预留范围，失败
        // 路径同样经 Drop → Retiring → 回收线程释放，不泄漏也不早退。
        let Ok(allocation) = KernelVirtualAllocation::allocate(layout) else {
            return Err(V4l2Error::NoMemory);
        };
        let page_count = aligned / PAGE_SIZE_4K;
        // 回访回调运行在 IRQ 关闭且已持有地址空间锁的上下文，不能分配
        // 内存也不能重入，因此容量在进入回调前一次预留。
        let mut pages = Vec::new();
        if pages.try_reserve_exact(page_count).is_err() {
            return Err(V4l2Error::NoMemory);
        }
        match allocation.visit_backing_frames(|frame, size| {
            if size != PAGE_SIZE_4K || pages.len() >= page_count {
                return Err(());
            }
            pages.push(frame.as_usize());
            Ok(())
        }) {
            Ok(Ok(())) => {}
            // 帧集合与请求不一致是分配器状态错误，不是内存不足。
            Ok(Err(())) => return Err(V4l2Error::Io),
            Err(_) => return Err(V4l2Error::NoMemory),
        }
        if pages.len() != page_count {
            return Err(V4l2Error::Io);
        }
        let Some(ptr) = NonNull::new(allocation.usable_range().start.as_mut_ptr()) else {
            return Err(V4l2Error::NoMemory);
        };
        self.entries
            .lock()
            .push(Arc::new(AllocEntry { allocation, pages }));
        Ok(vec![MemPlane::new(
            ptr,
            buf_index * aligned,
            aligned as u32,
        )])
    }

    fn release(&self, planes: &[MemPlane]) {
        for plane in planes {
            let entry = {
                let mut entries = self.entries.lock();
                let Some(pos) = entries
                    .iter()
                    .position(|entry| entry.base_vaddr() == plane.addr())
                else {
                    continue;
                };
                entries.swap_remove(pos)
            };
            // The VMA can retain another Arc; the last owner publishes the
            // range for the Starry MM reclaimer instead of retiring it here.
            drop(entry);
        }
    }

    fn mmap(&self, plane: &MemPlane) -> Option<(Vec<usize>, Arc<dyn Any + Send + Sync>)> {
        let entry = self
            .entries
            .lock()
            .iter()
            .find(|entry| entry.base_vaddr() == plane.addr())?
            .clone();
        Some((entry.pages.clone(), entry))
    }
}
