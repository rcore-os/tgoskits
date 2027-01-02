//! Resource limits.

use core::ops::{Index, IndexMut};

use linux_raw_sys::general::{
    RLIM_NLIMITS, RLIMIT_AS, RLIMIT_CORE, RLIMIT_CPU, RLIMIT_DATA, RLIMIT_FSIZE, RLIMIT_LOCKS,
    RLIMIT_MEMLOCK, RLIMIT_MSGQUEUE, RLIMIT_NOFILE, RLIMIT_NPROC, RLIMIT_RSS, RLIMIT_RTTIME,
    RLIMIT_SIGPENDING, RLIMIT_STACK,
};

/// Default soft `RLIMIT_NOFILE` for a new process (Linux `INR_OPEN_CUR`).
pub const AX_FILE_LIMIT: usize = 1024;

/// System-wide hard ceiling on `RLIMIT_NOFILE` and descriptor table capacity,
/// matching Linux `sysctl_nr_open` (`1024 * 1024`).
pub const NR_OPEN: usize = 1024 * 1024;

/// Default (and hard) `RLIMIT_MSGQUEUE`: the per-user byte ceiling on POSIX
/// message queues, matching Linux `MQ_BYTES_MAX` (`include/uapi/linux/mqueue.h`,
/// 819200) as seeded by `INIT_RLIMITS`.
pub const MQ_BYTES_MAX: u64 = 819200;

/// Linux `MLOCK_LIMIT` from `include/uapi/linux/resource.h`.
pub const MLOCK_LIMIT: u64 = 8 * 1024 * 1024;

/// Default (and hard) `RLIMIT_NPROC`/`RLIMIT_SIGPENDING`.
///
/// Linux seeds both in `fork_init()` (`kernel/fork.c`) as `max_threads/2`
/// after `INIT_RLIMITS` (`include/asm-generic/resource.h`) starts them at
/// `{0, 0}`. StarryOS has no fixed thread cap, so use a finite positive
/// constant: a `{0, 0}` default is read by userspace as "no processes
/// allowed".
pub const AX_NPROC_LIMIT: u64 = 8192;

/// The limit for a specific resource
#[derive(Clone, Copy, Default)]
pub struct Rlimit {
    /// The current limit for the resource (soft)
    pub current: u64,
    /// The maximum limit for the resource (hard)
    pub max: u64,
}

impl Rlimit {
    /// Creates a new `Rlimit` with the specified soft and hard limits.
    pub fn new(soft: u64, hard: u64) -> Self {
        Self {
            current: soft,
            max: hard,
        }
    }
}

impl From<u64> for Rlimit {
    fn from(value: u64) -> Self {
        Self {
            current: value,
            max: value,
        }
    }
}

/// Process resource limits
#[derive(Clone, Copy)]
pub struct Rlimits([Rlimit; RLIM_NLIMITS as usize]);

impl Default for Rlimits {
    fn default() -> Self {
        let mut result = Self(Default::default());
        // Match the Linux default (8 MiB) so applications like PostgreSQL
        // that compute safe recursion/stack-depth limits from getrlimit
        // get a consistent answer. USER_STACK_SIZE is kept in sync so the
        // advertised limit matches the mapped stack VMA.
        result[RLIMIT_STACK] = (crate::config::USER_STACK_SIZE as u64).into();
        // Linux INIT_RLIMITS uses INR_OPEN_CUR and INR_OPEN_MAX respectively.
        result[RLIMIT_NOFILE] = Rlimit::new(AX_FILE_LIMIT as u64, 4096);
        // Linux default: RLIMIT_DATA is unlimited
        result[RLIMIT_DATA] = Rlimit::new(u64::MAX, u64::MAX);
        result[RLIMIT_MEMLOCK] = Rlimit::new(MLOCK_LIMIT, MLOCK_LIMIT);
        // Linux INIT_RLIMITS seeds the per-user POSIX message-queue ceiling.
        result[RLIMIT_MSGQUEUE] = Rlimit::new(MQ_BYTES_MAX, MQ_BYTES_MAX);
        // Linux default: no per-thread realtime CPU watchdog is armed.
        result[RLIMIT_RTTIME] = Rlimit::new(u64::MAX, u64::MAX);
        // Linux `INIT_RLIMITS` (`include/asm-generic/resource.h`): CPU, FSIZE,
        // RSS, AS and LOCKS unlimited; CORE is soft 0 / hard unlimited.
        result[RLIMIT_CPU] = Rlimit::new(u64::MAX, u64::MAX);
        result[RLIMIT_FSIZE] = Rlimit::new(u64::MAX, u64::MAX);
        result[RLIMIT_CORE] = Rlimit::new(0, u64::MAX);
        result[RLIMIT_RSS] = Rlimit::new(u64::MAX, u64::MAX);
        result[RLIMIT_AS] = Rlimit::new(u64::MAX, u64::MAX);
        result[RLIMIT_LOCKS] = Rlimit::new(u64::MAX, u64::MAX);
        // Linux `fork_init()` (`kernel/fork.c`) finishes the job INIT_RLIMITS
        // starts: RLIMIT_NPROC and RLIMIT_SIGPENDING are seeded from `{0, 0}`
        // to `max_threads/2` there. Leaving them at zero reports "no processes
        // allowed" to userspace. RLIMIT_NICE and
        // RLIMIT_RTPRIO stay `{0, 0}`: that is what Linux has, not a gap.
        result[RLIMIT_NPROC] = Rlimit::new(AX_NPROC_LIMIT, AX_NPROC_LIMIT);
        result[RLIMIT_SIGPENDING] = Rlimit::new(AX_NPROC_LIMIT, AX_NPROC_LIMIT);
        result
    }
}

impl Index<u32> for Rlimits {
    type Output = Rlimit;

    fn index(&self, index: u32) -> &Self::Output {
        &self.0[index as usize]
    }
}

impl IndexMut<u32> for Rlimits {
    fn index_mut(&mut self, index: u32) -> &mut Self::Output {
        &mut self.0[index as usize]
    }
}

#[cfg(all(test, not(axtest)))]
fn resource_limit_defaults_hold_for_test() -> bool {
    let mut limits = Rlimits::default();
    let default_nofile = limits[RLIMIT_NOFILE];
    limits[RLIMIT_NOFILE] = Rlimit::new(7, 9);

    limits[RLIMIT_STACK].current == crate::config::USER_STACK_SIZE as u64
        && limits[RLIMIT_STACK].max == crate::config::USER_STACK_SIZE as u64
        && limits[RLIMIT_NPROC].current == AX_NPROC_LIMIT
        && limits[RLIMIT_NPROC].max == AX_NPROC_LIMIT
        && limits[RLIMIT_CORE].current == 0
        && limits[RLIMIT_CORE].max == u64::MAX
        && limits[RLIMIT_DATA].current == u64::MAX
        && limits[RLIMIT_DATA].max == u64::MAX
        && limits[RLIMIT_MEMLOCK].current == MLOCK_LIMIT
        && limits[RLIMIT_MEMLOCK].max == MLOCK_LIMIT
        && default_nofile.current == 1024
        && default_nofile.max == 4096
        && limits[RLIMIT_NOFILE].current == 7
        && limits[RLIMIT_NOFILE].max == 9
        && Rlimit::from(11).current == 11
        && Rlimit::from(11).max == 11
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn resource_limit_defaults_hold() {
        assert!(super::resource_limit_defaults_hold_for_test());
    }
}
