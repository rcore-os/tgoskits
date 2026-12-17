//! Thread status fields and CPU mask formatting.

use alloc::{
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use ax_std::os::arceos::task::{
    sched::{CpuId, CpuSet},
    thread::ThreadState,
};
use axfs_ng_vfs::{VfsError, VfsResult};

use super::directory::require_proc_task;
use crate::{
    mm::ProcessMemStats,
    task::{PidView, TgidNumber, TidNumber, UserTaskRef, WeakUserTaskRef},
};

/// Render status using the process owned by this exact task generation.
pub(super) fn render_thread_status(task: &WeakUserTaskRef, view: &PidView) -> VfsResult<String> {
    let task = require_proc_task(task)?;
    let thread = task.as_thread();
    let proc_data = &thread.proc_data;
    let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
    let aspace = aspace.lock();
    let mem = ProcessMemStats::collect(&aspace).map_err(VfsError::from)?;
    let cred = thread.cred();
    let name = task.name();
    let num_threads = proc_data.proc.threads().len() as u32;
    let tracer_pid = proc_data
        .ptrace_tracer_identity()
        .and_then(|identity| view.visible_number(&identity))
        .map(TidNumber::from);
    let ppid = proc_data
        .proc
        .parent()
        .and_then(|parent| view.visible_number(&parent.identity()))
        .map(TgidNumber::from);
    let tgid = view
        .visible_number(&proc_data.identity())
        .map(TgidNumber::from)
        .ok_or(VfsError::NotFound)?;
    let pid = view
        .visible_number(&thread.pid_identity())
        .map(TidNumber::from)
        .ok_or(VfsError::NotFound)?;
    Ok(render_task_status(
        TaskStatusBase {
            name: &name,
            state: task_status_state(&task),
            tgid,
            pid,
            ppid,
            tracer_pid,
            cred: &cred,
            num_threads,
        },
        task.affinity(),
        ax_runtime::hal::cpu_num(),
        &mem,
    ))
}

fn task_status_state(task: &UserTaskRef) -> &'static str {
    match task.state() {
        ThreadState::New | ThreadState::Running | ThreadState::Waking => "R (running)",
        ThreadState::Parking | ThreadState::Blocked => "S (sleeping)",
        ThreadState::Exited => "Z (zombie)",
    }
}

struct TaskStatusBase<'a> {
    name: &'a str,
    state: &'a str,
    tgid: TgidNumber,
    pid: TidNumber,
    ppid: Option<TgidNumber>,
    tracer_pid: Option<TidNumber>,
    cred: &'a crate::task::Cred,
    num_threads: u32,
}

struct TaskStatusFields<'a> {
    base: TaskStatusBase<'a>,
    cpus_allowed: &'a str,
    cpus_allowed_list: &'a str,
    mem: &'a ProcessMemStats,
}

fn render_task_status(
    base: TaskStatusBase<'_>,
    cpumask: CpuSet,
    cpu_num: usize,
    mem: &ProcessMemStats,
) -> String {
    let cpus_allowed = format_cpumask_hex(&cpumask, cpu_num);
    let cpus_allowed_list = format_cpumask_list(&cpumask, cpu_num);

    render_task_status_fields(&TaskStatusFields {
        base,
        cpus_allowed: &cpus_allowed,
        cpus_allowed_list: &cpus_allowed_list,
        mem,
    })
}

#[rustfmt::skip]
fn render_task_status_fields(status: &TaskStatusFields<'_>) -> String {
    let base = &status.base;
    let groups = SupplementaryGroups(&base.cred.groups);
    // NOTE: `Threads:\t<n>` is REQUIRED by psutil. `Process.num_threads()`
    // does `int(re.compile(br'Threads:\t(\d+)').findall(data)[0])`, which
    // raises an *uncaught* IndexError (not NoSuchProcess/AccessDenied/
    // NotImplementedError, the only exceptions `Process.as_dict()` swallows)
    // when the line is absent. That crashes any psutil/glances `process_iter`.
    // The tab-separated `Uid:`/`Gid:` lines are likewise mandatory for
    // `Process.uids()`/`gids()`, which also index `findall(...)[0]` blindly.
    format!(
        "Name:\t{}\n\
        State:\t{}\n\
        Tgid:\t{}\n\
        Pid:\t{}\n\
        PPid:\t{}\n\
        TracerPid:\t{}\n\
        Uid:\t{}\t{}\t{}\t{}\n\
        Gid:\t{}\t{}\t{}\t{}\n\
        Groups:\t{}\n\
        CapInh:\t{:016x}\n\
        CapPrm:\t{:016x}\n\
        CapEff:\t{:016x}\n\
        CapBnd:\t{:016x}\n\
        CapAmb:\t{:016x}\n\
        Threads:\t{}\n\
        {}\
        Cpus_allowed:\t{}\n\
        Cpus_allowed_list:\t{}\n\
        Mems_allowed:\t1\n\
        Mems_allowed_list:\t0\n\
        voluntary_ctxt_switches:\t0\n\
        nonvoluntary_ctxt_switches:\t0",
        base.name,
        base.state,
        base.tgid.get(),
        base.pid.get(),
        base.ppid.map_or(0, TgidNumber::get),
        base.tracer_pid.map_or(0, TidNumber::get),
        base.cred.uid, base.cred.euid, base.cred.suid, base.cred.fsuid,
        base.cred.gid, base.cred.egid, base.cred.sgid, base.cred.fsgid,
        groups,
        base.cred.cap_inheritable,
        base.cred.cap_permitted,
        base.cred.cap_effective,
        base.cred.cap_bounding,
        base.cred.cap_ambient,
        base.num_threads,
        status.mem.format_status_vm_lines(),
        status.cpus_allowed,
        status.cpus_allowed_list,
    )
}

/// A `/proc/<pid>/status` supplementary-group list, written directly into the
/// status buffer to avoid an additional allocation for large valid group sets.
struct SupplementaryGroups<'a>(&'a [u32]);

impl core::fmt::Display for SupplementaryGroups<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for (index, group) in self.0.iter().enumerate() {
            if index != 0 {
                formatter.write_str(" ")?;
            }
            write!(formatter, "{group}")?;
        }
        Ok(())
    }
}

fn format_cpumask_hex(cpumask: &CpuSet, cpu_num: usize) -> String {
    format_cpu_presence_hex(&collect_cpu_presence(cpumask, cpu_num))
}

fn format_cpu_presence_hex(cpu_presence: &[bool]) -> String {
    let word_count = cpu_presence.len().div_ceil(32).max(1);
    let mut words = vec![0u32; word_count];

    for (cpu, allowed) in cpu_presence.iter().copied().enumerate() {
        if allowed {
            words[cpu / 32] |= 1u32 << (cpu % 32);
        }
    }

    words
        .iter()
        .rev()
        .map(|word| format!("{word:08x}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn format_cpumask_list(cpumask: &CpuSet, cpu_num: usize) -> String {
    format_cpu_presence_list(&collect_cpu_presence(cpumask, cpu_num))
}

fn format_cpu_presence_list(cpu_presence: &[bool]) -> String {
    let mut ranges = Vec::new();
    let mut cpu = 0;

    while cpu < cpu_presence.len() {
        if !cpu_presence[cpu] {
            cpu += 1;
            continue;
        }

        let start = cpu;
        let mut end = cpu;
        while end + 1 < cpu_presence.len() && cpu_presence[end + 1] {
            end += 1;
        }

        ranges.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        cpu = end + 1;
    }

    ranges.join(",")
}

fn collect_cpu_presence(cpus: &CpuSet, cpu_num: usize) -> Vec<bool> {
    let mut cpu_presence = vec![false; cpu_num];

    for (cpu, allowed) in cpu_presence.iter_mut().enumerate() {
        *allowed = cpus.contains(CpuId::new(cpu as u32));
    }

    cpu_presence
}
