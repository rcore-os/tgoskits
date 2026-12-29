//! Cross-CPU withdrawal while the pinned owner is in guest mode.

use alloc::{string::ToString, sync::Arc};
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_irq::IrqError;
use ax_percpu::this_cpu_id;
use ax_std::os::arceos::task as scheduler;
use ax_time::monotonic_time_nanos;

use super::{
    Cpu, Errno, HostVm, PAGE, Table, UserFlags, VcpuRunResult, VmExit, enabled_cpus, fixture,
};

fn affinity(cpu: usize) -> scheduler::sched::CpuSet {
    let mut mask = scheduler::sched::CpuSet::empty(ax_percpu::cpu_num());
    assert!(mask.insert(scheduler::sched::CpuId::new(cpu as u32)));
    mask
}

struct RestoreAffinity(scheduler::sched::CpuSet);

impl Drop for RestoreAffinity {
    fn drop(&mut self) {
        scheduler::thread::current::set_current_thread_affinity(self.0.clone()).unwrap();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    Writer,
    RetryWriter,
    RetryKick,
    OwnerExit,
    Refused,
    Exhausted,
}

fn wait_for(reason: &str, mut ready: impl FnMut() -> bool) {
    let deadline = monotonic_time_nanos() + 10_000_000_000;
    while !ready() {
        assert!(monotonic_time_nanos() < deadline, "{reason}");
        spin_loop();
    }
}

#[axtest::axtest]
fn writer_waits_for_unload_before_revoking_a_running_guest() {
    let count = ax_percpu::cpu_num();
    assert!(count >= 2, "concurrent MM revocation needs two CPUs");
    let current = scheduler::thread::current::current_thread_id().unwrap();
    let _restore = RestoreAffinity(
        scheduler::thread::ThreadHandle::lookup(current)
            .unwrap()
            .affinity()
            .unwrap(),
    );
    let home = this_cpu_id();
    scheduler::thread::current::set_current_thread_affinity(affinity(home)).unwrap();
    for trigger in [
        Trigger::Writer,
        Trigger::RetryWriter,
        Trigger::RetryKick,
        Trigger::OwnerExit,
        Trigger::Refused,
        Trigger::Exhausted,
    ] {
        revoke_while_running(trigger, home, (home + 1) % count);
    }
}

#[derive(Default)]
struct Rendezvous {
    entered: AtomicBool,
    cancelled: AtomicBool,
    independent_exit: AtomicBool,
}

fn revoke_while_running(trigger: Trigger, home: usize, remote: usize) {
    let (handle, regions) = fixture();
    let pin = handle.pin().unwrap();
    let vm = HostVm::<Table>::new(&pin, enabled_cpus(), 2 * PAGE).unwrap();
    vm.replace_memory(&pin, &regions).unwrap();
    if matches!(trigger, Trigger::RetryWriter | Trigger::RetryKick) {
        vm.execution.reject_next_ipi();
    }
    let mut runner = vm.begin_run(&pin).unwrap();
    let mut cpu = Cpu::default();
    let retired = cpu.retired.clone();
    let events = Arc::new(Rendezvous::default());
    let signal = events.clone();
    let execution = vm.execution.clone();
    let memory = vm.memory.clone();
    let original_root = memory.lock().root().unwrap();
    let writer = handle.pin().unwrap();
    let user = regions[0].user;
    let read = UserFlags::USER | UserFlags::READ;
    let peer = ax_std::os::arceos::thread::builder("virt-revoke".to_string())
        .stack_size(256 * 1024)
        .affinity(affinity(remote))
        .spawn(move || {
            wait_for("guest never entered", || {
                signal.entered.load(Ordering::Acquire) || signal.cancelled.load(Ordering::Acquire)
            });
            if signal.cancelled.load(Ordering::Acquire) {
                return;
            }
            match trigger {
                Trigger::Writer | Trigger::RetryWriter => {}
                Trigger::RetryKick => execution.kick(),
                Trigger::OwnerExit | Trigger::Refused | Trigger::Exhausted => {
                    let mut attempts = 0;
                    let result = execution.probe_notification(|target| {
                        assert_eq!(target, home);
                        attempts += 1;
                        if trigger == Trigger::Exhausted {
                            assert!(attempts <= 3, "unbounded retry");
                            return Err(IrqError::Busy);
                        }
                        assert_eq!(attempts, 1, "stale or permanent retry");
                        // A second kick racing the first sender cannot claim
                        // its notification, even if the first send fails.
                        execution.kick();
                        assert!(execution.notified_cpu().is_none());
                        if trigger == Trigger::Refused {
                            return Err(IrqError::Unsupported);
                        }
                        signal.independent_exit.store(true, Ordering::Release);
                        wait_for("owner did not unload", || retired.load(Ordering::Acquire));
                        Err(IrqError::Busy)
                    });
                    if trigger == Trigger::OwnerExit {
                        assert_eq!(attempts, 1);
                        result.unwrap();
                    } else {
                        let (expected, reason) = if trigger == Trigger::Refused {
                            (1, IrqError::Unsupported)
                        } else {
                            (3, IrqError::Busy)
                        };
                        assert_eq!(attempts, expected);
                        assert_eq!(result, Err((home, reason)));
                        // Inspect the fatal result before the host panic policy.
                        // No guard can escape while hardware still owns the root.
                        assert!(writer.try_lock().is_none());
                        assert!(!retired.load(Ordering::Acquire));
                        assert_eq!(memory.lock().root().unwrap(), original_root);
                        signal.independent_exit.store(true, Ordering::Release);
                    }
                }
            }
            let mut mm = writer.lock();
            assert!(retired.load(Ordering::Acquire), "MM acquired before unload");
            mm.protect(user, PAGE, read).unwrap();
        })
        .unwrap();
    let exit = runner.run_once(&mut cpu, |_, _, resume| {
        events.entered.store(true, Ordering::Release);
        if matches!(
            trigger,
            Trigger::OwnerExit | Trigger::Refused | Trigger::Exhausted
        ) {
            wait_for("missing independent exit", || {
                events.independent_exit.load(Ordering::Acquire)
            });
            assert!(vm.execution.notified_cpu().is_none());
        } else {
            wait_for("missing target CPU notification", || {
                vm.execution.notified_cpu().is_some()
            });
            assert_eq!(vm.execution.notified_cpu(), Some(this_cpu_id()));
        }
        assert!(!resume(), "writer did not cancel reentry");
        Ok(VmExit::<()>::Interrupt)
    });
    if !events.entered.load(Ordering::Acquire) {
        events.cancelled.store(true, Ordering::Release);
    }
    peer.join().unwrap();
    assert!(matches!(exit, Ok(VcpuRunResult::VmExit(VmExit::Interrupt))));
    let sends = match trigger {
        Trigger::Writer => 1,
        Trigger::RetryWriter | Trigger::RetryKick => 2,
        Trigger::OwnerExit | Trigger::Refused | Trigger::Exhausted => 0,
    };
    assert_eq!(vm.execution.attempts(), sends);
    assert!(vm.memory.lock().root().is_err());
    if trigger != Trigger::Writer {
        drop(runner);
        drop(vm);
        drop(pin);
        handle.release_user_ref().unwrap().reclaim().unwrap();
        return;
    }
    assert!(
        matches!(vm.replace_memory(&pin, &regions), Err(e) if e.linux_errno() == Errno::EFAULT)
    );
    pin.lock()
        .protect(user, PAGE, read | UserFlags::WRITE)
        .unwrap();
    vm.replace_memory(&pin, &regions).unwrap();
    assert!(matches!(
        runner.run_once(&mut cpu, |_, _, _| Ok(VmExit::<()>::Halt)),
        Ok(VcpuRunResult::VmExit(VmExit::Halt))
    ));
    drop(runner);

    // Unmap must also retire an idle VM in the same address space.
    let idle = HostVm::<Table>::new(&pin, vm.cpus.clone(), 2 * PAGE).unwrap();
    idle.replace_memory(&pin, &regions).unwrap();
    let mut mm = pin.lock();
    let lease = mm.secondary_page(user, true).unwrap().mapping_lease();
    mm.unmap(user, PAGE).unwrap();
    assert!(vm.memory.lock().root().is_err());
    assert!(idle.memory.lock().root().is_err());
    assert!(lease.upgrade().is_some());
    drop(mm);
    assert!(lease.upgrade().is_none());
    drop(pin);
    handle.release_user_ref().unwrap().reclaim().unwrap();
}
