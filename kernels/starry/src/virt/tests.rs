//! A software second stage in the real Starry MM and SMP runtime.

use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};

use ax_cpu::interrupt::irqs_enabled;
use ax_memory_addr::{PAGE_SIZE_4K as PAGE, PhysAddr, VirtAddr};
use ax_mm::paging::MappingFlags as UserFlags;
use ax_percpu::this_cpu_id;
use ax_plat::mem::{phys_to_virt, virt_to_phys};
use axaddrspace::{AddrSpaceError, AddrSpaceResult, MappingFlags, NestedPageTableOps, PageSize};
use axvm_types::GuestPhysAddr;

use super::{
    Backend, CpuSet, GuestTable, HostVm, RetirementFailure, UserRegion, VcpuRunResult, VmExit,
};
use crate::{
    Errno, MmHandle, StarryError, StarryResult,
    mm::{AddrSpace, MappingOperation},
    sync::Mutex,
};

type Entries = [Option<(PhysAddr, MappingFlags)>; 2];

// Two slots deliberately make the third install fail *after* the first
// successful mapping. No global fault-injection state is shared by tests.
struct Table(Box<Entries>);

// SAFETY: each instance owns an independent, empty array. Entries borrow
// user frames and are removed without allocation or callbacks.
unsafe impl GuestTable for Table {
    fn empty() -> StarryResult<Self> {
        Ok(Self(Box::new([None; 2])))
    }
}

impl NestedPageTableOps for Table {
    fn root_paddr(&self) -> PhysAddr {
        virt_to_phys(VirtAddr::from(core::ptr::from_ref(&*self.0) as usize))
    }

    fn levels(&self) -> usize {
        1
    }
    fn alloc_frame(&self) -> Option<PhysAddr> {
        None
    }
    fn dealloc_frame(&self, _: PhysAddr) {
        unreachable!()
    }
    fn phys_to_virt(&self, address: PhysAddr) -> VirtAddr {
        phys_to_virt(address)
    }

    fn map(
        &mut self,
        guest: GuestPhysAddr,
        frame: PhysAddr,
        size: PageSize,
        flags: MappingFlags,
    ) -> AddrSpaceResult {
        self.map_linear(guest, frame, size.into(), flags, false)
    }

    fn unmap(
        &mut self,
        guest: GuestPhysAddr,
    ) -> AddrSpaceResult<(PhysAddr, MappingFlags, PageSize)> {
        let mapping = self.query(guest)?;
        self.0[guest.as_usize() / PAGE] = None;
        Ok(mapping)
    }

    fn map_linear(
        &mut self,
        guest: GuestPhysAddr,
        frame: PhysAddr,
        size: usize,
        flags: MappingFlags,
        _: bool,
    ) -> AddrSpaceResult {
        assert_eq!(size, PAGE);
        let entry = self
            .0
            .get_mut(guest.as_usize() / PAGE)
            .ok_or(AddrSpaceError::MappingState)?;
        assert!(entry.is_none());
        *entry = Some((frame, flags));
        Ok(())
    }

    fn unmap_region(&mut self, guest: GuestPhysAddr, size: usize) -> AddrSpaceResult {
        assert_eq!(size, PAGE);
        self.unmap(guest).map(|_| ())
    }

    fn remap(&mut self, _: GuestPhysAddr, _: PhysAddr, _: MappingFlags) -> bool {
        false
    }
    fn protect_region(&mut self, _: GuestPhysAddr, _: usize, _: MappingFlags) -> bool {
        false
    }

    fn query(&self, guest: GuestPhysAddr) -> AddrSpaceResult<(PhysAddr, MappingFlags, PageSize)> {
        let (frame, flags) = self
            .0
            .get(guest.as_usize() / PAGE)
            .copied()
            .flatten()
            .ok_or(AddrSpaceError::Unmapped { address: guest })?;
        Ok((frame + guest.as_usize() % PAGE, flags, PageSize::Size4K))
    }
}

#[derive(Default)]
struct Cpu {
    home: Option<usize>,
    invalidated: bool,
    retired: Arc<AtomicBool>,
}

impl Backend for Cpu {
    type Error = StarryError;

    fn load(&mut self) -> StarryResult {
        assert!(!irqs_enabled());
        assert!(self.home.replace(this_cpu_id()).is_none());
        self.retired.store(false, Ordering::Release);
        self.invalidated = false;
        Ok(())
    }

    fn invalidate(&mut self) -> StarryResult {
        assert_eq!(self.home, Some(this_cpu_id()));
        self.invalidated = true;
        Ok(())
    }

    fn unload(&mut self) -> StarryResult {
        assert!(!irqs_enabled() && self.invalidated);
        assert_eq!(self.home.take(), Some(this_cpu_id()));
        self.retired.store(true, Ordering::Release);
        Ok(())
    }

    fn retirement_failed(&mut self, failure: RetirementFailure<Self::Error>) -> ! {
        panic!("software backend failed to retire: {failure:?}");
    }
}

fn fixture() -> (MmHandle, [UserRegion; 2]) {
    let user = VirtAddr::from_usize(0x7200_0000);
    let mut mm = AddrSpace::new_empty(user, PAGE).unwrap();
    mm.map(
        user,
        PAGE,
        UserFlags::USER | UserFlags::READ | UserFlags::WRITE,
        false,
        MappingOperation::new_alloc(user, PAGE, "[virt-test]"),
    )
    .unwrap();
    let region = UserRegion {
        guest: GuestPhysAddr::from(0),
        user,
        len: PAGE,
        writable: true,
    };
    let alias = UserRegion {
        guest: GuestPhysAddr::from(PAGE),
        writable: false,
        ..region
    };
    (
        MmHandle::from_arc(Arc::new(Mutex::new(mm))).unwrap(),
        [region, alias],
    )
}

#[axtest::axtest]
fn one_guest_region_crosses_two_user_mappings() {
    let user = VirtAddr::from_usize(0x7260_0000);
    let rights = UserFlags::USER | UserFlags::READ | UserFlags::WRITE;
    let mut space = AddrSpace::new_empty(user, 2 * PAGE).unwrap();
    for (start, label) in [(user, "[first]"), (user + PAGE, "[second]")] {
        space
            .map(
                start,
                PAGE,
                rights,
                true,
                MappingOperation::new_alloc(start, PAGE, label),
            )
            .unwrap();
    }
    assert!(
        !space
            .find_area_snapshot(user)
            .unwrap()
            .contains(user + PAGE)
    );

    let handle = MmHandle::from_arc(Arc::new(Mutex::new(space))).unwrap();
    let pin = handle.pin().unwrap();
    let vm = HostVm::<Table>::new(&pin, enabled_cpus(), 2 * PAGE).unwrap();
    let region = UserRegion {
        guest: GuestPhysAddr::from(0),
        user,
        len: 2 * PAGE,
        writable: true,
    };
    // Reusing the first mapping past its end would reject the second page.
    vm.replace_memory(&pin, &[region]).unwrap();
    assert!(vm.memory.lock().root().is_ok());

    pin.lock()
        .protect(user + PAGE, PAGE, rights - UserFlags::WRITE)
        .unwrap();
    assert!(vm.memory.lock().root().is_err());
    assert!(
        matches!(vm.replace_memory(&pin, &[region]), Err(e) if e.linux_errno() == Errno::EFAULT)
    );
    // A range precheck can reject the request before authorization.
    // Check the boundary under the final MM guard independently.
    let check_denied = |write| {
        let mm = pin.lock_secondary().unwrap();
        let mut resolve = mm.secondary_page_resolver(write);
        assert!(resolve(user).is_ok());
        assert!(matches!(resolve(user + PAGE), Err(e) if e.linux_errno() == Errno::EFAULT));
    };
    check_denied(true);
    let read = UserRegion {
        writable: false,
        ..region
    };
    vm.replace_memory(&pin, &[read]).unwrap();
    assert!(vm.memory.lock().root().is_ok());

    pin.lock().unmap(user + PAGE, PAGE).unwrap();
    assert!(vm.memory.lock().root().is_err());
    check_denied(false);
    drop(vm);
    drop(pin);
    handle.release_user_ref().unwrap().reclaim().unwrap();
}

fn enabled_cpus() -> Arc<CpuSet> {
    let cpus = Arc::new(CpuSet::new());
    for cpu in 0..ax_percpu::cpu_num() {
        assert!(cpus.mark_enabled(cpu));
    }
    cpus
}

#[axtest::axtest]
fn aliases_survive_failed_replacement_and_retire_with_the_process() {
    let (handle, regions) = fixture();
    let pin = handle.pin().unwrap();
    let cpus = Arc::new(CpuSet::new());
    let vm = HostVm::<Table>::new(&pin, cpus.clone(), 4 * PAGE).unwrap();
    // Equal virtual addresses in a second MM convey no authorization.
    let (other, _) = fixture();
    let foreign = other.pin().unwrap();
    assert!(vm.replace_memory(&foreign, &regions).is_err());
    assert!(vm.begin_run(&foreign).is_err());
    drop(foreign);
    other.release_user_ref().unwrap().reclaim().unwrap();

    vm.replace_memory(&pin, &regions).unwrap();
    let mut runner = vm.begin_run(&pin).unwrap();
    assert!(matches!(vm.begin_run(&pin), Err(e) if e.linux_errno() == Errno::EBUSY));
    let mut cpu = Cpu::default();
    let attempt = runner.run_once::<_, ()>(&mut cpu, |_, _, _| unreachable!());
    assert!(matches!(attempt, Err(e) if e.linux_errno() == Errno::ENODEV));
    for id in 0..ax_percpu::cpu_num() {
        assert!(cpus.mark_enabled(id));
    }

    let old = vm.memory.lock().root().unwrap();
    let move_onto_first = UserRegion {
        guest: regions[0].guest,
        ..regions[1]
    };
    assert!(
        matches!(vm.replace_memory(&pin, &[regions[0], move_onto_first]),
        Err(e) if e.linux_errno() == Errno::EEXIST)
    );
    let unsupported = UserRegion {
        guest: GuestPhysAddr::from(2 * PAGE),
        ..regions[1]
    };
    assert!(vm.replace_memory(&pin, &[regions[0], unsupported]).is_err());

    vm.kick();
    let cancelled = runner
        .run_once::<_, ()>(&mut cpu, |_, _, _| unreachable!())
        .unwrap();
    assert!(matches!(cancelled, VcpuRunResult::ExitRequested));
    assert!(cpu.retired.load(Ordering::Acquire));
    let irqs = irqs_enabled();
    let failed = runner.run_once::<_, ()>(&mut cpu, |_, _, _| Err(Errno::EIO.into()));
    assert!(matches!(failed, Err(e) if e.linux_errno() == Errno::EIO));
    assert!(cpu.retired.load(Ordering::Acquire));
    assert_eq!(irqs_enabled(), irqs);
    let exit = runner
        .run_once(&mut cpu, |_, root, _| {
            assert_eq!(root, old);
            // SAFETY: Table::root_paddr identifies the boxed two-entry array in
            // the direct map. MM admission excludes changes until run_once ends.
            let entries = unsafe { &*phys_to_virt(root).as_ptr().cast::<Entries>() };
            let (first, write) = entries[0].unwrap();
            let (second, read) = entries[1].unwrap();
            let ram = MappingFlags::READ | MappingFlags::EXECUTE | MappingFlags::USER;
            assert_eq!(write, ram | MappingFlags::WRITE);
            assert_eq!(read, ram);
            // SAFETY: these are the first bytes of two leased normal RAM pages
            // in a private test MM. No other task accesses their contents.
            let byte = unsafe {
                phys_to_virt(first).as_mut_ptr().write_volatile(0x5a);
                phys_to_virt(second).as_ptr().read_volatile()
            };
            Ok(VmExit::Arch(byte))
        })
        .unwrap();
    assert!(matches!(exit, VcpuRunResult::VmExit(VmExit::Arch(0x5a))));
    assert_eq!(irqs_enabled(), irqs);
    vm.replace_memory(&pin, &[]).unwrap();
    assert!(
        matches!(runner.run_once::<_, ()>(&mut cpu, |_, _, _| unreachable!()),
        Err(e) if e.linux_errno() == Errno::EAGAIN)
    );
    vm.replace_memory(&pin, &regions).unwrap();
    let lease = pin
        .lock()
        .secondary_page(regions[0].user, true)
        .unwrap()
        .mapping_lease();
    assert!(handle.release_user_ref().is_none());
    assert!(vm.memory.lock().root().is_err());
    assert!(
        runner
            .run_once::<_, ()>(&mut cpu, |_, _, _| unreachable!())
            .is_err()
    );
    assert!(vm.replace_memory(&pin, &regions).is_err());
    // The last pin queues this MM for the normal reaper. Do not run the
    // system-wide reaper on address spaces owned by unrelated tests.
    assert_eq!(handle.state(), crate::MmState::Retiring);
    assert!(lease.upgrade().is_some());
    drop(runner);
    drop(pin);
    assert_eq!(handle.state(), crate::MmState::Retired);
    assert!(handle.pin().is_err());
}

mod revocation;

#[axtest::axtest]
fn failed_update_after_cow_restores_authorized_layout() {
    let (handle, [write, read]) = fixture();
    let pin = handle.pin().unwrap();
    let vm = HostVm::<Table>::new(&pin, enabled_cpus(), 4 * PAGE).unwrap();
    vm.replace_memory(&pin, &[read]).unwrap();
    let zero = pin
        .lock()
        .secondary_page(read.user, false)
        .unwrap()
        .physical();
    let unsupported = UserRegion {
        guest: GuestPhysAddr::from(2 * PAGE),
        ..read
    };
    assert!(vm.replace_memory(&pin, &[write, unsupported]).is_err());
    // Installing the first candidate broke COW. The old GPA must still
    // read the current private page without gaining write permission.
    let private = pin
        .lock()
        .secondary_page(read.user, true)
        .unwrap()
        .physical();
    assert_ne!(zero, private);
    let mut runner = vm.begin_run(&pin).unwrap();
    let exit = runner.run_once(&mut Cpu::default(), |_, root, _| {
        // SAFETY: the private Table is live and immutable until unload.
        let entries = unsafe { &*phys_to_virt(root).as_ptr().cast::<Entries>() };
        assert!(entries[0].is_none());
        let (frame, flags) = entries[1].unwrap();
        assert_eq!(frame, private);
        assert_eq!(
            flags,
            MappingFlags::READ | MappingFlags::EXECUTE | MappingFlags::USER
        );
        Ok(VmExit::<()>::Halt)
    });
    assert!(
        matches!(exit, Ok(VcpuRunResult::VmExit(VmExit::Halt))),
        "lost prior layout"
    );
    // With no live runner we can reclaim exactly this MM synchronously.
    // The restored read-only alias must not keep its private page alive.
    let lease = pin
        .lock()
        .secondary_page(read.user, false)
        .unwrap()
        .mapping_lease();
    drop(runner);
    drop(pin);
    let permit = handle.release_user_ref().unwrap();
    assert!(vm.memory.lock().root().is_err());
    permit.reclaim().unwrap();
    assert_eq!(handle.state(), crate::MmState::Freed);
    assert!(lease.upgrade().is_none());
}

#[axtest::axtest]
fn prefault_stops_at_the_end_of_a_resident_huge_leaf() {
    use ax_memory_addr::PAGE_SIZE_2M;
    use ax_plat::arch::trap::PageFaultFlags;

    use crate::mm::HugePageAdvice;

    let start = VirtAddr::from_usize(0x7240_0000);
    let next = start + PAGE_SIZE_2M;
    let rights = UserFlags::USER | UserFlags::READ | UserFlags::WRITE;
    let len = PAGE_SIZE_2M + PAGE;
    let mut mm = AddrSpace::new_empty(start, len).unwrap();
    mm.map(
        start,
        len,
        rights,
        false,
        MappingOperation::new_alloc(start, PAGE, "[virt-huge]"),
    )
    .unwrap();
    mm.advise_huge_pages(start, len, HugePageAdvice::Prefer)
        .unwrap();

    let handle = MmHandle::from_arc(Arc::new(Mutex::new(mm))).unwrap();
    let pin = handle.pin().unwrap();
    // One VMA spans the boundary, so clipping at the VMA end alone fails.
    assert!(pin.handle_page_fault(start, PageFaultFlags::WRITE | PageFaultFlags::USER));
    assert_eq!(
        pin.lock().secondary_prefault_end(start + PAGE, rights),
        Some(next)
    );
    assert!(pin.lock().query_mapping(next).is_none());

    let vm = HostVm::<Table>::new(&pin, enabled_cpus(), 2 * PAGE).unwrap();
    // Starting in the last 4 KiB leaves just one page in the first leaf.
    // Advancing by a full 2 MiB would skip the required fault at next.
    let region = UserRegion {
        guest: GuestPhysAddr::from(0),
        user: next - PAGE,
        len: 2 * PAGE,
        writable: true,
    };
    vm.replace_memory(&pin, &[region]).unwrap();
    assert!(pin.lock().secondary_page(next, true).is_ok());
    assert!(vm.memory.lock().root().is_ok());

    // Splitting the borrowed leaf must still revoke the installed root.
    pin.lock()
        .protect(region.user, PAGE, rights - UserFlags::WRITE)
        .unwrap();
    assert!(vm.memory.lock().root().is_err());
    assert!(
        matches!(vm.replace_memory(&pin, &[region]), Err(e) if e.linux_errno() == Errno::EFAULT)
    );
    drop(vm);
    drop(pin);
    handle.release_user_ref().unwrap().reclaim().unwrap();
}
