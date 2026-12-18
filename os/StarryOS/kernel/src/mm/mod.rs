//! User address space management and user-space memory access.

mod access;
mod aspace;
mod io;
mod layout;
mod loader;
mod shared_mapping;
mod stats;
mod vm_stat;

pub use self::{access::*, aspace::*, io::*, layout::*, loader::*, stats::*, vm_stat::*};

#[cfg(feature = "uaccess-lock-regression")]
mod uaccess_lock_regression;
pub(crate) use shared_mapping::OffsetMode;
pub use shared_mapping::SharedMapping;
#[cfg(all(test, not(axtest)))]
pub(crate) use shared_mapping::device_map_len;
#[cfg(all(test, not(axtest), feature = "rknpu"))]
pub(crate) use shared_mapping::page_capped_device_map_len;
#[cfg(feature = "uaccess-lock-regression")]
pub(crate) use uaccess_lock_regression::*;

/// ESP32-S31 厂商 SBI 缓存扩展（EID 0x09000612，func 4 = ICACHE_SYNC）。
///
/// S31 的 I-cache 会从 PSRAM 重新填充，且不认 `fence.i`；新填充的用户可执行
/// 页必须通过该调用让当前 hart 重新取指。两个 hart 可能同时缺页，所以 ecall
/// 在本地串行化：缓存引擎是共享块。
#[cfg(target_arch = "riscv32")]
pub fn s31_icache_sync(paddr: usize, size: usize) {
    use crate::sync::RawSpinLock;

    static CACHE_LOCK: RawSpinLock<()> = RawSpinLock::new(());

    let _guard = CACHE_LOCK.lock_irqsave();
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") 0x0900_0612usize,
            in("a6") 4usize,
            in("a0") paddr,
            in("a1") size,
            lateout("a0") _,
            lateout("a1") _,
            lateout("a2") _,
            lateout("a3") _,
            lateout("a4") _,
            lateout("a5") _,
        );
    }
}

/// 新鲜可执行页的跨 hart I-cache 同步。
///
/// 厂商扩展只作用于发起调用的 hart，而用户页来自共享页缓存、物理页会被复用；
/// 另一个 hart 可能还留着同一物理页的旧指令行，且因为映射已有效不会再缺页。
/// 填充页的 hart 本地同步后把页物理地址发布到每 CPU 环形队列，另一 hart
/// 在进入用户态前按需同步。
#[cfg(target_arch = "riscv32")]
mod s31_exec_pages {
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

    use super::s31_icache_sync;

    const MAX_CPUS: usize = 4;
    const SLOTS: usize = 1024;

    struct Ring {
        head: AtomicU32,
        tail: AtomicU32,
        lost: AtomicBool,
        pages: [AtomicUsize; SLOTS],
    }

    impl Ring {
        const fn new() -> Self {
            Self {
                head: AtomicU32::new(0),
                tail: AtomicU32::new(0),
                lost: AtomicBool::new(false),
                pages: [const { AtomicUsize::new(0) }; SLOTS],
            }
        }
    }

    static RINGS: [Ring; MAX_CPUS] = [const { Ring::new() }; MAX_CPUS];

    fn cpu_index() -> usize {
        ax_runtime::hal::percpu::this_cpu_id() % MAX_CPUS
    }

    pub fn publish(paddr: usize) {
        s31_icache_sync(paddr & !0xfff, 0x1000);

        let me = cpu_index();
        let ring = &RINGS[me];
        let head = ring.head.load(Ordering::Relaxed);
        let tail = ring.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) as usize >= SLOTS {
            ring.lost.store(true, Ordering::Relaxed);
        } else {
            ring.pages[(head as usize) % SLOTS].store(paddr, Ordering::Relaxed);
        }
        ring.head.store(head.wrapping_add(1), Ordering::Release);
    }

    pub fn drain() {
        let me = cpu_index();
        for (i, ring) in RINGS.iter().enumerate() {
            if i == me {
                continue;
            }
            let head = ring.head.load(Ordering::Acquire);
            let mut tail = ring.tail.load(Ordering::Relaxed);
            while tail != head {
                let paddr = ring.pages[(tail as usize) % SLOTS].load(Ordering::Relaxed);
                s31_icache_sync(paddr & !0xfff, 0x1000);
                tail = tail.wrapping_add(1);
            }
            ring.tail.store(tail, Ordering::Release);
            if ring.lost.swap(false, Ordering::Relaxed) {
                warn!("s31: exec page sync ring overflowed, a page may stay stale");
            }
        }
    }
}

#[cfg(target_arch = "riscv32")]
pub use s31_exec_pages::{drain as sync_exec_pages_from_other_cpus, publish as publish_exec_page};
