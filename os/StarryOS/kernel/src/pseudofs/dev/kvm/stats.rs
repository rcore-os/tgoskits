//! Optional `/dev/kvm` latency and VM-exit accounting (`kvm-stats` feature).
//!
//! When the feature is disabled every hook compiles to an empty inline
//! function, so production builds carry no counters or timestamps. When it is
//! enabled each vCPU prints one summary block on teardown and the VM prints the
//! global timer/irqfd/MSI counters, which lets nested-virtualization latency be
//! attributed to guest execution, in-kernel exit handling, userspace (QEMU)
//! round trips, halt sleeps, or wakeup delivery.

#[cfg(feature = "kvm-stats")]
mod imp {
    use alloc::string::String;
    use core::{
        fmt::Write,
        sync::atomic::{AtomicU64, Ordering},
    };

    use ax_cpu::virtualization::SvmExitCode;
    use ax_runtime::hal::time::monotonic_time;
    use kvm_uapi::{KVM_EXIT_HLT, KVM_EXIT_INTR, KVM_EXIT_IO, KVM_EXIT_MMIO};

    const BUCKETS: usize = 16;

    /// Log2 microsecond histogram: bucket 0 is `< 1 us`, bucket `i` covers
    /// `[2^(i-1), 2^i) us`, and the last bucket collects everything larger.
    struct Hist([AtomicU64; BUCKETS]);

    impl Hist {
        const fn new() -> Self {
            Self([const { AtomicU64::new(0) }; BUCKETS])
        }

        fn record(&self, ns: u64) {
            let us = ns / 1000;
            let idx = ((u64::BITS - us.leading_zeros()) as usize).min(BUCKETS - 1);
            self.0[idx].fetch_add(1, Ordering::Relaxed);
        }

        fn render(&self, name: &str, out: &mut String) {
            let _ = write!(out, " {name}[");
            let mut first = true;
            for (idx, slot) in self.0.iter().enumerate() {
                let count = slot.load(Ordering::Relaxed);
                if count == 0 {
                    continue;
                }
                if !first {
                    out.push(' ');
                }
                first = false;
                if idx == 0 {
                    let _ = write!(out, "<1us:{count}");
                } else if idx == BUCKETS - 1 {
                    let _ = write!(out, ">={}us:{count}", 1u64 << (idx - 1));
                } else {
                    let _ = write!(out, "{}us:{count}", 1u64 << (idx - 1));
                }
            }
            out.push(']');
        }
    }

    const EXIT_NAMES: [&str; 9] = [
        "intr", "vintr", "hlt", "ioio", "npf", "msr", "cpuid", "other", "invalid",
    ];
    const USER_NAMES: [&str; 5] = ["io", "mmio", "hlt", "intr", "other"];

    fn exit_index(code: Result<SvmExitCode, u64>) -> usize {
        match code {
            Ok(SvmExitCode::Intr) => 0,
            Ok(SvmExitCode::Vintr) => 1,
            Ok(SvmExitCode::Hlt) => 2,
            Ok(SvmExitCode::Ioio) => 3,
            Ok(SvmExitCode::Npf) => 4,
            Ok(SvmExitCode::Msr) => 5,
            Ok(SvmExitCode::Cpuid) => 6,
            Ok(_) => 7,
            Err(_) => 8,
        }
    }

    fn user_index(reason: u32) -> usize {
        match reason {
            KVM_EXIT_IO => 0,
            KVM_EXIT_MMIO => 1,
            KVM_EXIT_HLT => 2,
            KVM_EXIT_INTR => 3,
            _ => 4,
        }
    }

    pub(crate) fn now_ns() -> u64 {
        monotonic_time().as_nanos().min(u64::MAX as u128) as u64
    }

    /// Per-vCPU counters. Timestamps use `0` as "not pending".
    pub(crate) struct VcpuStats {
        vmruns: AtomicU64,
        guest_ns: AtomicU64,
        exits: [AtomicU64; EXIT_NAMES.len()],
        user_exits: [AtomicU64; USER_NAMES.len()],
        kicks: AtomicU64,
        guest_ipis: AtomicU64,
        kick_sleeping_ns: AtomicU64,
        kick_running_ns: AtomicU64,
        last_exit_ns: AtomicU64,
        user_exit_ns: AtomicU64,
        kick_to_entry_sleeping: Hist,
        kick_to_entry_running: Hist,
        exit_to_reentry: Hist,
        guest_slice: Hist,
        halt_sleep: Hist,
        userspace_rtt: Hist,
    }

    impl VcpuStats {
        pub(crate) const fn new() -> Self {
            Self {
                vmruns: AtomicU64::new(0),
                guest_ns: AtomicU64::new(0),
                exits: [const { AtomicU64::new(0) }; EXIT_NAMES.len()],
                user_exits: [const { AtomicU64::new(0) }; USER_NAMES.len()],
                kicks: AtomicU64::new(0),
                guest_ipis: AtomicU64::new(0),
                kick_sleeping_ns: AtomicU64::new(0),
                kick_running_ns: AtomicU64::new(0),
                last_exit_ns: AtomicU64::new(0),
                user_exit_ns: AtomicU64::new(0),
                kick_to_entry_sleeping: Hist::new(),
                kick_to_entry_running: Hist::new(),
                exit_to_reentry: Hist::new(),
                guest_slice: Hist::new(),
                halt_sleep: Hist::new(),
                userspace_rtt: Hist::new(),
            }
        }

        /// Records the first kick since the last guest entry.
        pub(crate) fn note_kick(&self, target_running: bool) {
            self.kicks.fetch_add(1, Ordering::Relaxed);
            let slot = if target_running {
                &self.kick_running_ns
            } else {
                &self.kick_sleeping_ns
            };
            let _ = slot.compare_exchange(0, now_ns(), Ordering::Relaxed, Ordering::Relaxed);
        }

        pub(crate) fn note_guest_ipi(&self) {
            self.guest_ipis.fetch_add(1, Ordering::Relaxed);
        }

        /// Called right before `VMRUN`; returns the entry timestamp.
        pub(crate) fn note_entry(&self) -> u64 {
            let now = now_ns();
            let sleeping = self.kick_sleeping_ns.swap(0, Ordering::Relaxed);
            if sleeping != 0 {
                self.kick_to_entry_sleeping
                    .record(now.saturating_sub(sleeping));
            }
            let running = self.kick_running_ns.swap(0, Ordering::Relaxed);
            if running != 0 {
                self.kick_to_entry_running
                    .record(now.saturating_sub(running));
            }
            let last_exit = self.last_exit_ns.swap(0, Ordering::Relaxed);
            if last_exit != 0 {
                self.exit_to_reentry.record(now.saturating_sub(last_exit));
            }
            now
        }

        /// Called right after `#VMEXIT`.
        pub(crate) fn note_exit(&self, entry_ns: u64, code: Result<SvmExitCode, u64>) {
            let now = now_ns();
            let slice = now.saturating_sub(entry_ns);
            self.vmruns.fetch_add(1, Ordering::Relaxed);
            self.guest_ns.fetch_add(slice, Ordering::Relaxed);
            self.guest_slice.record(slice);
            self.exits[exit_index(code)].fetch_add(1, Ordering::Relaxed);
            self.last_exit_ns.store(now, Ordering::Relaxed);
        }

        pub(crate) fn note_halt_sleep(&self, start_ns: u64) {
            self.halt_sleep.record(now_ns().saturating_sub(start_ns));
            // Halt sleeps are accounted separately from exit handling.
            self.last_exit_ns.store(0, Ordering::Relaxed);
        }

        pub(crate) fn note_user_exit(&self, reason: u32) {
            self.user_exits[user_index(reason)].fetch_add(1, Ordering::Relaxed);
            self.user_exit_ns.store(now_ns(), Ordering::Relaxed);
            self.last_exit_ns.store(0, Ordering::Relaxed);
        }

        pub(crate) fn note_run_ioctl(&self) {
            let left = self.user_exit_ns.swap(0, Ordering::Relaxed);
            if left != 0 {
                self.userspace_rtt.record(now_ns().saturating_sub(left));
            }
        }

        pub(crate) fn report(&self, vm_id: usize, vcpu_id: u32) {
            let mut out = String::new();
            let _ = write!(
                out,
                "KVM_STATS vm={vm_id} vcpu={vcpu_id} vmruns={} guest_ms={} kicks={} guest_ipis={} \
                 exits[",
                self.vmruns.load(Ordering::Relaxed),
                self.guest_ns.load(Ordering::Relaxed) / 1_000_000,
                self.kicks.load(Ordering::Relaxed),
                self.guest_ipis.load(Ordering::Relaxed),
            );
            for (name, slot) in EXIT_NAMES.iter().zip(&self.exits) {
                let _ = write!(out, "{name}={} ", slot.load(Ordering::Relaxed));
            }
            out.push_str("] user_exits[");
            for (name, slot) in USER_NAMES.iter().zip(&self.user_exits) {
                let _ = write!(out, "{name}={} ", slot.load(Ordering::Relaxed));
            }
            out.push(']');
            warn!("{out}");

            let mut out = String::new();
            let _ = write!(out, "KVM_STATS vm={vm_id} vcpu={vcpu_id}");
            self.kick_to_entry_sleeping
                .render("kick_to_entry_sleeping", &mut out);
            self.kick_to_entry_running
                .render("kick_to_entry_running", &mut out);
            warn!("{out}");

            let mut out = String::new();
            let _ = write!(out, "KVM_STATS vm={vm_id} vcpu={vcpu_id}");
            self.exit_to_reentry.render("exit_to_reentry", &mut out);
            self.userspace_rtt.render("userspace_rtt", &mut out);
            warn!("{out}");

            let mut out = String::new();
            let _ = write!(out, "KVM_STATS vm={vm_id} vcpu={vcpu_id}");
            self.halt_sleep.render("halt_sleep", &mut out);
            self.guest_slice.render("guest_slice", &mut out);
            warn!("{out}");
        }
    }

    static TIMER_LATENESS: Hist = Hist::new();
    static TIMER_FIRES: AtomicU64 = AtomicU64::new(0);
    static IRQFD_FIRES: AtomicU64 = AtomicU64::new(0);
    static MSI_DELIVERIES: AtomicU64 = AtomicU64::new(0);

    pub(crate) fn note_timer_fire(deadline_ns: u64, fire_ns: u64) {
        TIMER_FIRES.fetch_add(1, Ordering::Relaxed);
        TIMER_LATENESS.record(fire_ns.saturating_sub(deadline_ns));
    }

    pub(crate) fn note_irqfd_fire() {
        IRQFD_FIRES.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_msi() {
        MSI_DELIVERIES.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn report_global(vm_id: usize) {
        let mut out = String::new();
        let _ = write!(
            out,
            "KVM_STATS vm={vm_id} global timer_fires={} irqfd_fires={} msi={}",
            TIMER_FIRES.load(Ordering::Relaxed),
            IRQFD_FIRES.load(Ordering::Relaxed),
            MSI_DELIVERIES.load(Ordering::Relaxed),
        );
        TIMER_LATENESS.render("timer_lateness", &mut out);
        warn!("{out}");
    }
}

#[cfg(not(feature = "kvm-stats"))]
mod imp {
    use ax_cpu::virtualization::SvmExitCode;

    #[inline(always)]
    pub(crate) fn now_ns() -> u64 {
        0
    }

    /// Zero-sized placeholder when `kvm-stats` is disabled.
    pub(crate) struct VcpuStats;

    impl VcpuStats {
        #[inline(always)]
        pub(crate) const fn new() -> Self {
            Self
        }
        #[inline(always)]
        pub(crate) fn note_kick(&self, _target_running: bool) {}
        #[inline(always)]
        pub(crate) fn note_guest_ipi(&self) {}
        #[inline(always)]
        pub(crate) fn note_entry(&self) -> u64 {
            0
        }
        #[inline(always)]
        pub(crate) fn note_exit(&self, _entry_ns: u64, _code: Result<SvmExitCode, u64>) {}
        #[inline(always)]
        pub(crate) fn note_halt_sleep(&self, _start_ns: u64) {}
        #[inline(always)]
        pub(crate) fn note_user_exit(&self, _reason: u32) {}
        #[inline(always)]
        pub(crate) fn note_run_ioctl(&self) {}
        #[inline(always)]
        pub(crate) fn report(&self, _vm_id: usize, _vcpu_id: u32) {}
    }

    #[inline(always)]
    pub(crate) fn note_timer_fire(_deadline_ns: u64, _fire_ns: u64) {}
    #[inline(always)]
    pub(crate) fn note_irqfd_fire() {}
    #[inline(always)]
    pub(crate) fn note_msi() {}
    #[inline(always)]
    pub(crate) fn report_global(_vm_id: usize) {}
}

pub(crate) use imp::*;
