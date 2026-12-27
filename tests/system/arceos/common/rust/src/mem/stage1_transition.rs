use core::{alloc::Layout, ptr::NonNull};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use ax_memory_addr::{MemoryAddr, VirtAddr};
use ax_mm::paging::MappingFlags;
use ax_percpu::this_cpu_id;
use ax_plat::{
    arch::trap::{PageFaultFlags, set_page_fault_handler},
    mem::{MemRegionFlags, memory_regions, phys_to_virt, virt_to_phys, virtual_address_space},
};
use ax_runtime::kernel_mapping::{
    map_kernel_pages, map_kernel_range, protect_kernel_range, query_kernel_mapping,
    unmap_kernel_range,
};
use ax_std::os::arceos::api::{
    mem::{ax_alloc, ax_dealloc},
    task::{AxCpuMask, ax_set_current_affinity},
};

const PAGE_SIZE: usize = 4096;
const OLD_VALUE: u8 = 0x51;
const REMOTE_WRITE_VALUE: u8 = 0x72;
const STALE_FRAME_VALUE: u8 = 0xb4;
const REPLACEMENT_VALUE: u8 = 0x9d;
#[cfg(target_arch = "loongarch64")]
const EVEN_PAGE_VALUE: u8 = 0x3c;
#[cfg(target_arch = "loongarch64")]
const STALE_ODD_PAGE_VALUE: u8 = 0x6e;
#[cfg(target_arch = "loongarch64")]
const FRESH_ODD_PAGE_VALUE: u8 = 0xa7;
#[cfg(target_arch = "loongarch64")]
const ODD_PAGE_VALUE: u8 = 0xd1;
const PHASE_WAIT_YIELDS: usize = 100_000;
const REMOTE_WRITE_FAULT_IDLE: usize = 0;
const REMOTE_WRITE_FAULT_ARMED: usize = 1;
const REMOTE_WRITE_FAULT_HANDLING: usize = 2;
const REMOTE_WRITE_FAULT_HANDLED: usize = 3;
const REMOTE_WRITE_FAULT_FAILED: usize = 4;

static EXPECTED_WRITE_FAULT_ADDR: AtomicUsize = AtomicUsize::new(0);
static REMOTE_WRITE_FAULT_STATE: AtomicUsize = AtomicUsize::new(REMOTE_WRITE_FAULT_IDLE);
static PREVIOUS_PAGE_FAULT_HANDLER: AtomicUsize = AtomicUsize::new(0);

type PageFaultHandler = fn(VirtAddr, PageFaultFlags) -> bool;

fn delegate_page_fault(vaddr: VirtAddr, flags: PageFaultFlags) -> bool {
    let previous = PREVIOUS_PAGE_FAULT_HANDLER.load(Ordering::Acquire);
    if previous == 0 {
        return false;
    }
    // SAFETY: this atomic only receives the `PageFaultHandler` returned by
    // `set_page_fault_handler`, and the test restores it before clearing the
    // slot.
    let handler = unsafe { core::mem::transmute::<usize, PageFaultHandler>(previous) };
    handler(vaddr, flags)
}

fn handle_remote_write_fault(vaddr: VirtAddr, flags: PageFaultFlags) -> bool {
    if vaddr.as_usize() != EXPECTED_WRITE_FAULT_ADDR.load(Ordering::Acquire)
        || !flags.contains(PageFaultFlags::WRITE)
        || flags.contains(PageFaultFlags::USER)
    {
        return delegate_page_fault(vaddr, flags);
    }
    if REMOTE_WRITE_FAULT_STATE
        .compare_exchange(
            REMOTE_WRITE_FAULT_ARMED,
            REMOTE_WRITE_FAULT_HANDLING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return delegate_page_fault(vaddr, flags);
    }

    let writable = MappingFlags::READ | MappingFlags::WRITE;
    if protect_kernel_range(vaddr.align_down_4k(), PAGE_SIZE, writable).is_err() {
        REMOTE_WRITE_FAULT_STATE.store(REMOTE_WRITE_FAULT_FAILED, Ordering::Release);
        return false;
    }
    REMOTE_WRITE_FAULT_STATE.store(REMOTE_WRITE_FAULT_HANDLED, Ordering::Release);
    true
}

struct OwnedTestFrame {
    pointer: NonNull<u8>,
}

impl OwnedTestFrame {
    fn allocate() -> Self {
        let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).unwrap();
        // SAFETY: this owner releases the allocation with the same layout only
        // after every temporary linear alias has been unmapped.
        let pointer = unsafe { ax_alloc(layout) }.expect("failed to allocate a test frame");
        // SAFETY: the allocation covers one writable page.
        unsafe { pointer.as_ptr().write_bytes(0, PAGE_SIZE) };
        Self { pointer }
    }

    fn paddr(&self) -> ax_memory_addr::PhysAddr {
        virt_to_phys((self.pointer.as_ptr() as usize).into())
    }

    fn write(&self, value: u8) {
        // SAFETY: this owner retains a writable page for its complete lifetime.
        unsafe { self.pointer.as_ptr().write_volatile(value) };
    }
}

impl Drop for OwnedTestFrame {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).unwrap();
        // SAFETY: the pointer was allocated with this exact layout and every
        // test alias is removed before the owner reaches Drop.
        unsafe { ax_dealloc(self.pointer, layout) };
    }
}

fn pin_current_to_cpu(cpu_id: usize) {
    assert!(
        ax_set_current_affinity(AxCpuMask::one_shot(cpu_id)).is_ok(),
        "failed to pin stage-1 test task to CPU {cpu_id}"
    );
    for _ in 0..256 {
        if this_cpu_id() == cpu_id {
            return;
        }
        thread::yield_now();
    }
    assert_eq!(
        this_cpu_id(),
        cpu_id,
        "stage-1 test task did not migrate to CPU {cpu_id}"
    );
}

fn wait_for_phase(phase: &AtomicUsize, expected: usize) {
    for _ in 0..PHASE_WAIT_YIELDS {
        if phase.load(Ordering::Acquire) >= expected {
            return;
        }
        thread::yield_now();
    }
    panic!("remote stage-1 observer did not reach phase {expected}");
}

static TRANSLATION_BACKING: AtomicUsize = AtomicUsize::new(0);

fn handle_unmapped_test_page(vaddr: VirtAddr, flags: PageFaultFlags) -> bool {
    if vaddr.as_usize() != EXPECTED_WRITE_FAULT_ADDR.load(Ordering::Acquire)
        || !flags.contains(PageFaultFlags::WRITE)
        || flags.contains(PageFaultFlags::USER)
        || REMOTE_WRITE_FAULT_STATE.load(Ordering::Acquire) != REMOTE_WRITE_FAULT_ARMED
    {
        return delegate_page_fault(vaddr, flags);
    }
    let frame = ax_memory_addr::PhysAddr::from_usize(TRANSLATION_BACKING.load(Ordering::Acquire));
    if map_kernel_range(
        vaddr.align_down_4k(),
        frame,
        PAGE_SIZE,
        MappingFlags::READ | MappingFlags::WRITE,
    )
    .is_err()
    {
        REMOTE_WRITE_FAULT_STATE.store(REMOTE_WRITE_FAULT_FAILED, Ordering::Release);
        return false;
    }
    REMOTE_WRITE_FAULT_STATE.store(REMOTE_WRITE_FAULT_HANDLED, Ordering::Release);
    true
}

pub fn run() -> crate::TestResult {
    let cpu_count = thread::available_parallelism().unwrap().get();
    if cpu_count < 2 {
        return Err("SMP kernel stage-1 transition test requires two CPUs");
    }
    let controller_cpu = 0;
    let remote_cpu = cpu_count - 1;
    pin_current_to_cpu(controller_cpu);

    let kernel_range = virtual_address_space()
        .expect("platform virtual-address layout must be initialized")
        .kernel();
    // The CPU area contains boot stacks and local data. Inspect the leaves
    // installed by the runtime, excluding hardware direct-map windows.
    let cpu_area = memory_regions()
        .find(|region| region.flags.contains(MemRegionFlags::PER_CPU))
        .expect("missing per-CPU memory");
    let start = phys_to_virt(cpu_area.paddr);
    if kernel_range.contains(start) {
        for offset in (0..cpu_area.size).step_by(PAGE_SIZE) {
            let (flags, _) = query_kernel_mapping(start + offset).expect("unmapped per-CPU page");
            assert!(flags.contains(MappingFlags::READ | MappingFlags::WRITE));
            assert!(
                !flags.contains(MappingFlags::EXECUTE),
                "executable per-CPU page"
            );
        }
    }

    let kernel_size = kernel_range.size();
    assert!(
        kernel_size >= 4 * PAGE_SIZE,
        "kernel stage-1 window is too small for the transition test"
    );
    // Keep the test mapping away from the first free kernel-area hole. With
    // paging enabled, runtime task stacks and their guard pages occupy that
    // low-address region and may leave an invalid remote TLB entry behind.
    // Zero-based kernel ranges may extend to `usize::MAX` even though the
    // architecture only accepts canonical addresses, so use a fixed canonical
    // hint there instead of the non-canonical midpoint.
    let mapping_hint = if kernel_range.start.as_usize() == 0 {
        VirtAddr::from_usize(1usize << 30)
    } else {
        kernel_range.start + (kernel_size / 2 / PAGE_SIZE) * PAGE_SIZE
    };
    let flags = MappingFlags::READ | MappingFlags::WRITE;
    let original_frame = OwnedTestFrame::allocate();
    let replacement_frame = OwnedTestFrame::allocate();
    assert_ne!(original_frame.paddr(), replacement_frame.paddr());
    let mapping = map_kernel_pages(mapping_hint, &[original_frame.paddr()], flags)
        .expect("failed to map the original test frame");
    let mapping_ptr = mapping.as_mut_ptr();
    // SAFETY: `mapping` owns a populated writable page until the controller
    // unmaps it after the remote task has stopped accessing this generation.
    unsafe { mapping_ptr.write_volatile(OLD_VALUE) };

    let phase = Arc::new(AtomicUsize::new(0));
    let remote_phase = Arc::clone(&phase);
    let mapping_addr = mapping.as_usize();
    let remote = thread::spawn(move || {
        pin_current_to_cpu(remote_cpu);
        let pointer = mapping_addr as *mut u8;
        // SAFETY: phase 0 keeps the original mapping published and writable.
        assert_eq!(unsafe { pointer.read_volatile() }, OLD_VALUE);
        remote_phase.store(1, Ordering::Release);

        wait_for_phase(&remote_phase, 2);
        // SAFETY: phase 2 deliberately leaves the PTE read-only. A correct
        // remote shootdown therefore enters the temporary fault handler,
        // which restores WRITE before returning and retrying this store.
        unsafe { pointer.write_volatile(REMOTE_WRITE_VALUE) };
        remote_phase.store(3, Ordering::Release);

        wait_for_phase(&remote_phase, 4);
        // SAFETY: phase 4 publishes a replacement mapping at the same VA only
        // after synchronous unmap confirmation and initialization.
        assert_eq!(unsafe { pointer.read_volatile() }, REPLACEMENT_VALUE);
        remote_phase.store(5, Ordering::Release);
    });

    wait_for_phase(&phase, 1);
    protect_kernel_range(mapping, PAGE_SIZE, MappingFlags::READ)
        .expect("failed to remove write permission from the kernel mapping");
    let (protected_flags, protected_page_size) =
        query_kernel_mapping(mapping).expect("failed to query the protected kernel mapping");
    assert_eq!(protected_page_size, PAGE_SIZE);
    assert!(!protected_flags.contains(MappingFlags::WRITE));

    let previous_page_fault_handler = set_page_fault_handler(handle_remote_write_fault);
    PREVIOUS_PAGE_FAULT_HANDLER.store(previous_page_fault_handler as usize, Ordering::Release);
    EXPECTED_WRITE_FAULT_ADDR.store(mapping_addr, Ordering::Release);
    REMOTE_WRITE_FAULT_STATE.store(REMOTE_WRITE_FAULT_ARMED, Ordering::Release);
    phase.store(2, Ordering::Release);

    wait_for_phase(&phase, 3);
    assert_eq!(
        REMOTE_WRITE_FAULT_STATE.load(Ordering::Acquire),
        REMOTE_WRITE_FAULT_HANDLED,
        "the remote store bypassed the read-only PTE through a stale writable TLB entry"
    );
    let replaced_handler = set_page_fault_handler(previous_page_fault_handler);
    assert_eq!(
        replaced_handler as *const () as usize,
        handle_remote_write_fault as *const () as usize
    );
    EXPECTED_WRITE_FAULT_ADDR.store(0, Ordering::Release);
    PREVIOUS_PAGE_FAULT_HANDLER.store(0, Ordering::Release);
    REMOTE_WRITE_FAULT_STATE.store(REMOTE_WRITE_FAULT_IDLE, Ordering::Release);
    // SAFETY: phase 3 follows the remote write and the mapping remains valid.
    assert_eq!(unsafe { mapping_ptr.read_volatile() }, REMOTE_WRITE_VALUE);
    unmap_kernel_range(mapping, PAGE_SIZE)
        .expect("failed to synchronously unmap the original kernel mapping");

    // Retain and overwrite the old physical frame through its allocator-owned
    // direct mapping, then reuse the exact VA with a different owned frame.
    // This makes a stale remote translation observable without relying on any
    // allocator reuse policy.
    original_frame.write(STALE_FRAME_VALUE);
    map_kernel_range(mapping, replacement_frame.paddr(), PAGE_SIZE, flags)
        .expect("failed to remap the released kernel VA");
    // SAFETY: the original VA now aliases `replacement_frame`, which remains
    // owned by this test until after the mapping is removed.
    unsafe { mapping_ptr.write_volatile(REPLACEMENT_VALUE) };
    phase.store(4, Ordering::Release);

    wait_for_phase(&phase, 5);
    remote
        .join()
        .expect("remote stage-1 mapping observer must exit cleanly");
    unmap_kernel_range(mapping, PAGE_SIZE)
        .expect("failed to release the replacement kernel mapping");
    pin_current_to_cpu(controller_cpu);
    // The original alias was synchronously unmapped. Reusing its reserved
    // address now requires translation-fault delivery, not just permission.
    TRANSLATION_BACKING.store(replacement_frame.paddr().as_usize(), Ordering::Release);
    EXPECTED_WRITE_FAULT_ADDR.store(mapping.as_usize(), Ordering::Release);
    REMOTE_WRITE_FAULT_STATE.store(REMOTE_WRITE_FAULT_ARMED, Ordering::Release);
    let previous = set_page_fault_handler(handle_unmapped_test_page);
    PREVIOUS_PAGE_FAULT_HANDLER.store(previous as usize, Ordering::Release);
    // SAFETY: a synchronous hardware fault maps this owned live frame before
    // retry; the frame remains owned and this dedicated kernel mapping test is
    // the sole allocator of aliases in its high-address test window.
    unsafe {
        mapping.as_mut_ptr().write_volatile(0x5a);
    }
    assert_eq!(
        REMOTE_WRITE_FAULT_STATE.load(Ordering::Acquire),
        REMOTE_WRITE_FAULT_HANDLED,
        "unmapped access did not reach the registered translation-fault handler"
    );
    // SAFETY: the successful handler mapped the still-owned replacement page;
    // this controller is its only remaining accessor after the remote join.
    assert_eq!(unsafe { mapping.as_ptr().read_volatile() }, 0x5a);
    set_page_fault_handler(previous);
    PREVIOUS_PAGE_FAULT_HANDLER.store(0, Ordering::Release);
    EXPECTED_WRITE_FAULT_ADDR.store(0, Ordering::Release);
    REMOTE_WRITE_FAULT_STATE.store(REMOTE_WRITE_FAULT_IDLE, Ordering::Release);
    unmap_kernel_range(mapping, PAGE_SIZE).unwrap();
    TRANSLATION_BACKING.store(0, Ordering::Release);
    #[cfg(target_arch = "loongarch64")]
    test_paired_tlb_odd_page_publish(remote_cpu);
    Ok(())
}

/// Publishes the odd half of a LoongArch TLB page pair from another CPU.
///
/// LoongArch caches both halves of an 8 KiB-aligned page pair in one TLB entry.
/// A CPU that touched only the even page keeps a cached entry whose odd half is
/// invalid. Publishing the odd page on a second CPU only flushes that second
/// CPU's own TLB, so the first CPU keeps the stale half-entry unless the
/// publisher also requests a cross-CPU shootdown.
#[cfg(target_arch = "loongarch64")]
fn test_paired_tlb_odd_page_publish(remote_cpu: usize) {
    let kernel_range = virtual_address_space()
        .expect("platform virtual-address layout must be initialized")
        .kernel();
    let flags = MappingFlags::READ | MappingFlags::WRITE;
    let frames = [
        OwnedTestFrame::allocate(),
        OwnedTestFrame::allocate(),
        OwnedTestFrame::allocate(),
    ];
    let fresh_frame = OwnedTestFrame::allocate();
    let pages = [frames[0].paddr(), frames[1].paddr(), frames[2].paddr()];
    let hint = if kernel_range.start.as_usize() == 0 {
        VirtAddr::from_usize(1usize << 30)
    } else {
        kernel_range.start + (kernel_range.size() / 2 / PAGE_SIZE) * PAGE_SIZE
    };
    // Three pages always contain one 8 KiB-aligned pair, because
    // `map_kernel_pages` only promises 4 KiB alignment.
    let reserved = map_kernel_pages(hint, &pages, flags)
        .expect("failed to reserve the paired-TLB test window");
    let even_va = if reserved.as_usize() % (2 * PAGE_SIZE) == 0 {
        reserved
    } else {
        reserved + PAGE_SIZE
    };
    let odd_va = even_va + PAGE_SIZE;
    let even_frame = if even_va == reserved {
        &frames[0]
    } else {
        &frames[1]
    };
    even_frame.write(EVEN_PAGE_VALUE);
    // The odd slot is republished with an independent frame, so a stale
    // half-entry resolves to observable wrong data instead of the same
    // physical page.
    let stale_frame = if even_va == reserved {
        &frames[1]
    } else {
        &frames[2]
    };
    stale_frame.write(STALE_ODD_PAGE_VALUE);
    fresh_frame.write(FRESH_ODD_PAGE_VALUE);

    // Leave the odd half unmapped, so the remote CPU caches `(even valid,
    // odd invalid)` when it reads the even page.
    unmap_kernel_range(odd_va, PAGE_SIZE).expect("failed to release the odd test page");

    let phase = Arc::new(AtomicUsize::new(0));
    let remote_phase = Arc::clone(&phase);
    let even_addr = even_va.as_usize();
    let odd_addr = odd_va.as_usize();
    let remote = thread::spawn(move || {
        pin_current_to_cpu(remote_cpu);
        let even_pointer = even_addr as *mut u8;
        // SAFETY: the controller keeps `even_va` mapped for the whole test.
        assert_eq!(unsafe { even_pointer.read_volatile() }, EVEN_PAGE_VALUE);
        remote_phase.store(1, Ordering::Release);

        wait_for_phase(&remote_phase, 2);
        let odd_pointer = odd_addr as *mut u8;
        // SAFETY: the controller published `odd_va` before phase 2 and keeps
        // it mapped until the remote task has stopped using it.
        assert_eq!(
            unsafe { odd_pointer.read_volatile() },
            FRESH_ODD_PAGE_VALUE,
            "the remote CPU still resolves the odd page through its cached TLB pair"
        );
        unsafe { odd_pointer.write_volatile(ODD_PAGE_VALUE) };
        assert_eq!(unsafe { odd_pointer.read_volatile() }, ODD_PAGE_VALUE);
        remote_phase.store(3, Ordering::Release);
    });

    wait_for_phase(&phase, 1);
    let published = map_kernel_pages(odd_va, &[fresh_frame.paddr()], flags)
        .expect("failed to publish the odd test page");
    assert_eq!(
        published, odd_va,
        "the odd page must be published into the cached TLB pair"
    );
    phase.store(2, Ordering::Release);

    wait_for_phase(&phase, 3);
    remote
        .join()
        .expect("remote paired-TLB observer must exit cleanly");
    for offset in [0, PAGE_SIZE, 2 * PAGE_SIZE] {
        unmap_kernel_range(reserved + offset, PAGE_SIZE)
            .expect("failed to release the paired-TLB test window");
    }
    println!("memtest: LoongArch paired TLB odd page publish OK");
}
