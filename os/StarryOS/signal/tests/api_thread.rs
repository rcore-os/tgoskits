use ax_cpu::user::UserContext;
use linux_raw_sys::general::{SS_DISABLE, SS_ONSTACK};
use starry_signal::{
    SignalActionFlags, SignalDisposition, SignalInfo, SignalOSAction, SignalSet, SignalStack, Signo,
};

mod common;
use common::*;

#[test]
fn dequeue_signal() {
    let (proc, thr) = new_test_env();

    // Exercise both pending queues as sigtimedwait would: the signals stay
    // blocked rather than terminating this receiver before the second dequeue.
    let mut blocked = SignalSet::default();
    blocked.add(Signo::SIGINT);
    blocked.add(Signo::SIGTERM);
    thr.set_blocked(blocked);
    let sig1 = SignalInfo::new_user(Signo::SIGINT, 9, 9, 0);
    assert!(!thr.send_signal(sig1, false));

    let sig2 = SignalInfo::new_user(Signo::SIGTERM, 9, 9, 0);
    assert_eq!(proc.send_signal(sig2, false), None);

    let mask = !SignalSet::default();
    assert_eq!(thr.dequeue_signal(&mask).unwrap().signo(), Signo::SIGINT);
    assert_eq!(thr.dequeue_signal(&mask).unwrap().signo(), Signo::SIGTERM);
    assert!(thr.dequeue_signal(&mask).is_none());
}

#[test]
fn exiting_thread_rejects_a_new_signal_without_queuing_it() {
    let (_proc, thr) = new_test_env();
    let signal = SignalInfo::new_user(Signo::SIGUSR1, 0, 1, 0);

    assert!(thr.begin_exit());
    assert!(!thr.send_signal(signal, false));
    assert!(!thr.pending().has(Signo::SIGUSR1));
}

#[test]
fn handle_signal() {
    let (proc, thr) = new_test_env();

    let signo = Signo::SIGTERM;
    let sig = SignalInfo::new_user(signo, 9, 9, 0);

    unsafe extern "C" fn test_handler(_: i32) {}
    proc.actions().lock_irqsave()[signo].disposition = SignalDisposition::Handler(test_handler);

    let initial = UserContext::new(0, initial_sp().into(), 0);

    let mut uctx = initial;
    assert!(thr.send_signal(sig.clone(), false));
    let (_si, result) = thr
        .check_signals(
            &mut vm(),
            &mut uctx,
            None,
            starry_signal::arch::SignalFpState::default,
        )
        .unwrap();

    assert_eq!(result, SignalOSAction::NoFurtherAction);
    assert_eq!(uctx.ip(), test_handler as *const () as usize);
    assert!(uctx.sp() < initial.sp());
    assert_eq!(uctx.arg0(), signo as usize);
}

#[test]
fn block_ignore_send_signal() {
    let (proc, thr) = new_test_env();

    let signo = Signo::SIGINT;
    unsafe extern "C" fn receiver(_: i32) {}
    proc.actions().lock_irqsave()[signo].disposition = SignalDisposition::Handler(receiver);
    let sig = SignalInfo::new_user(signo, 0, 1, 0);
    assert!(thr.send_signal(sig.clone(), false));
    assert_eq!(
        thr.dequeue_signal(&!SignalSet::default()).unwrap().signo(),
        sig.signo()
    );

    proc.actions().lock_irqsave()[signo].disposition = SignalDisposition::Ignore;
    assert!(!thr.send_signal(sig.clone(), false));
    assert!(!thr.pending().has(signo));

    // When a signal is both blocked AND SIG_IGN, POSIX requires it to be
    // queued as pending so that sigtimedwait()/sigwaitinfo() can consume it.
    let mut set = SignalSet::default();
    set.add(signo);
    thr.set_blocked(set);
    assert!(thr.signal_blocked(signo));
    assert!(!thr.send_signal(sig.clone(), false));
    assert!(thr.pending().has(signo));

    // Drain the pending signal before testing the next disposition change.
    assert_eq!(
        thr.dequeue_signal(&!SignalSet::default()).unwrap().signo(),
        signo
    );

    proc.actions().lock_irqsave()[signo].disposition = SignalDisposition::Default;
    assert!(!thr.send_signal(sig.clone(), false));
    assert!(thr.pending().has(signo));

    let empty = SignalSet::default();
    thr.set_blocked(empty);
    assert!(!thr.signal_blocked(signo));
}

#[test]
fn fatal_delivery_preserves_the_original_group_status() {
    for process_directed in [false, true] {
        let (proc, thr) = new_test_env();
        let mut uctx = UserContext::new(0, initial_sp().into(), 0);
        let signal = SignalInfo::new_user(Signo::SIGTERM, 0, 1, 0);
        if process_directed {
            assert_eq!(proc.send_signal(signal, false), Some(TID));
        } else {
            assert!(thr.send_signal(signal, false));
        }
        let (signal, action) = thr
            .check_signals(
                &mut vm(),
                &mut uctx,
                None,
                starry_signal::arch::SignalFpState::default,
            )
            .unwrap();
        assert_eq!(signal.signo(), Signo::SIGKILL);
        assert_eq!(action, SignalOSAction::Terminate);
        assert_eq!(proc.group_exit_status(), Some(Signo::SIGTERM as i32));
        assert!(thr.send_signal(SignalInfo::new_kernel(Signo::SIGKILL), false));
        assert_eq!(proc.group_exit_status(), Some(Signo::SIGTERM as i32));
    }
}

#[test]
fn check_signals_with_reports_restartable_delivery() {
    let (proc, thr) = new_test_env();

    let mut uctx = UserContext::new(0, initial_sp().into(), 0);
    let signo = Signo::SIGTERM;
    let sig = SignalInfo::new_user(signo, 0, 1, 0);
    unsafe extern "C" fn test_handler(_: i32) {}

    {
        let actions_arc = proc.actions();
        let mut actions = actions_arc.lock_irqsave();
        actions[signo].disposition = SignalDisposition::Handler(test_handler);
        actions[signo].flags = SignalActionFlags::RESTART;
    }

    assert!(thr.send_signal(sig, false));
    let mut observed = None;
    let (si, os_action) = thr
        .check_signals_with(
            &mut vm(),
            &mut uctx,
            None,
            |_, delivered, restartable| {
                observed = Some((delivered.signo(), restartable));
            },
            starry_signal::arch::SignalFpState::default,
        )
        .unwrap();

    assert_eq!(si.signo(), signo);
    assert_eq!(os_action, SignalOSAction::NoFurtherAction);
    assert_eq!(observed, Some((signo, true)));
}

#[test]
fn restore() {
    let (proc, thr) = new_test_env();

    let signo = Signo::SIGTERM;
    let sig = SignalInfo::new_user(signo, 0, 1, 0);

    unsafe extern "C" fn test_handler(_: i32) {}
    proc.actions().lock_irqsave()[signo].disposition = SignalDisposition::Handler(test_handler);

    let initial = UserContext::new(0x219, initial_sp().into(), 0);

    let mut uctx = initial;
    assert!(thr.send_signal(sig.clone(), false));
    let (_si, action) = thr
        .check_signals(
            &mut vm(),
            &mut uctx,
            None,
            starry_signal::arch::SignalFpState::default,
        )
        .unwrap();
    assert_eq!(action, SignalOSAction::NoFurtherAction);

    prepare_restore_context(&mut uctx);
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    let return_status = {
        #[cfg(target_arch = "riscv64")]
        {
            use ax_cpu::registers::sstatus::XLEN;

            // A child cloned in the handler returns through the inherited signal frame.
            assert_eq!(initial.sstatus.uxl(), XLEN::XLEN64);
            uctx.sstatus.set_uxl(XLEN::XLEN32);
            assert!(!uctx.has_interruptible_user_return_mode());
            uctx.sstatus.set_sie(true);
        }
        #[cfg(target_arch = "riscv32")]
        {
            use ax_cpu::registers::sstatus::SPP;

            // A child cloned in the handler returns through the inherited signal frame.
            assert!(uctx.has_interruptible_user_return_mode());
            uctx.sstatus.set_spp(SPP::Supervisor);
            assert!(!uctx.has_interruptible_user_return_mode());
            uctx.sstatus.set_spie(false);
            assert!(!uctx.has_interruptible_user_return_mode());
            uctx.sstatus.set_spp(SPP::User);
            uctx.sstatus.set_sie(true);
        }
        uctx.prepare_clone_child_return_state();
        assert!(uctx.has_interruptible_user_return_mode());

        // Distinguish the live kernel state from the saved frame.
        uctx.sstatus.set_sum(false);
        uctx.sstatus.bits()
    };
    #[cfg(target_arch = "riscv32")]
    let return_status = {
        // A child cloned in the handler returns through the inherited signal frame.
        assert!(uctx.has_interruptible_user_return_mode());
        uctx.sstatus.set_sie(true);
        assert!(!uctx.has_interruptible_user_return_mode());
        uctx.prepare_clone_child_return_state();
        assert!(!uctx.sstatus.sie());
        assert!(uctx.has_interruptible_user_return_mode());

        // Distinguish the live kernel state from the saved frame.
        uctx.sstatus.set_sum(false);
        uctx.sstatus.bits()
    };
    thr.restore(&mut vm(), &mut uctx).unwrap();

    assert_eq!(uctx.ip(), initial.ip());
    assert_eq!(uctx.sp(), initial.sp());
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    assert_eq!(uctx.sstatus.bits(), return_status);
}

#[test]
fn sigaltstack_reports_active_until_restore() {
    let (proc, thr) = new_test_env();

    let alt_size = 0x4000;
    let alt_top = initial_sp();
    let alt_base = alt_top - alt_size;
    thr.set_stack(SignalStack {
        sp: alt_base,
        flags: 0,
        #[cfg(target_pointer_width = "64")]
        __padding: 0,
        size: alt_size,
    });

    let signo = Signo::SIGTERM;
    unsafe extern "C" fn test_handler(_: i32) {}
    {
        let actions_arc = proc.actions();
        let mut actions = actions_arc.lock_irqsave();
        actions[signo].disposition = SignalDisposition::Handler(test_handler);
        actions[signo].flags = SignalActionFlags::ONSTACK;
    }

    let mut uctx = UserContext::new(0x219, initial_sp().into(), 0);
    assert!(thr.send_signal(SignalInfo::new_user(signo, 0, 1, 0), false));
    let (_si, action) = thr
        .check_signals(
            &mut vm(),
            &mut uctx,
            None,
            starry_signal::arch::SignalFpState::default,
        )
        .unwrap();

    assert_eq!(action, SignalOSAction::NoFurtherAction);
    assert!(uctx.sp() >= alt_base);
    assert!(uctx.sp() < alt_top);
    assert_ne!(thr.stack().flags & SS_ONSTACK, 0);

    prepare_restore_context(&mut uctx);
    thr.restore(&mut vm(), &mut uctx).unwrap();

    assert_eq!(thr.stack().flags & SS_ONSTACK, 0);
    assert_eq!(thr.stack().flags & SS_DISABLE, 0);
}
