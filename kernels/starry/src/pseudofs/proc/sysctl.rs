//! The /proc/sys tree and its writable controls.

use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;

use ax_lazyinit::LazyInit;
use axfs_ng_vfs::VfsError;

use super::proc_file;
use crate::{
    pseudofs::{
        DirMaker, RwFile, SimpleFile, SimpleFileOperation, SimpleFs,
        static_dir::{StaticDir, StaticEntry, make_entry},
    },
    task::current_user_task,
};

static BOOT_ID: LazyInit<String> = LazyInit::new();
fn boot_id_proc_file(fs: Arc<SimpleFs>) -> Option<Arc<SimpleFile>> {
    // Linux `proc_do_uuid()` draws boot_id from the CRNG. An unseeded CRNG
    // would publish a predictable identifier, so the file stays absent.
    if !crate::random::rng_is_initialized() {
        return None;
    }
    let boot_id = BOOT_ID
        .get_or_init(|| {
            let mut random_bytes = [0; 16];
            crate::random::get_random_bytes(&mut random_bytes);
            format_boot_id(random_bytes)
        })
        .clone();
    Some(proc_file(fs, 0o444, move || Ok(boot_id.clone())))
}

fn format_boot_id(mut random_bytes: [u8; 16]) -> String {
    random_bytes[6] = (random_bytes[6] & 0x0f) | 0x40;
    random_bytes[8] = (random_bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:\
         02x}{:02x}{:02x}\n",
        random_bytes[0],
        random_bytes[1],
        random_bytes[2],
        random_bytes[3],
        random_bytes[4],
        random_bytes[5],
        random_bytes[6],
        random_bytes[7],
        random_bytes[8],
        random_bytes[9],
        random_bytes[10],
        random_bytes[11],
        random_bytes[12],
        random_bytes[13],
        random_bytes[14],
        random_bytes[15],
    )
}
/// Build a writable `/proc/sys/fs/mqueue/*` tunable file over a live atomic.
/// Reads render the current value; writes parse a decimal integer, clamp it to
/// `[min, max]` (as `proc_dointvec_minmax` in ipc/mq_sysctl.c does — an
/// out-of-range value is rejected with `EINVAL`) and store it, so the next
/// `mq_open` sees the change.
///
/// These files are owned by the ipc-namespace root (uid 0) and mode `0644`, and
/// Linux gates writes through `mq_permissions` (ipc/mq_sysctl.c:92): only the
/// owning root gets the write bit, everyone else sees the file read-only. Raising
/// `msg_max`/`msgsize_max` toward the hard ceiling is a system-wide resource
/// change, so the faithful capability is `CAP_SYS_RESOURCE`. Reads stay open to
/// all; an unprivileged write is rejected with `EPERM`.
fn mq_sysctl_file(
    fs: &Arc<SimpleFs>,
    cell: &'static core::sync::atomic::AtomicUsize,
    min: usize,
    max: usize,
) -> Arc<SimpleFile> {
    proc_file(
        fs.clone(),
        0o644,
        RwFile::new(move |req| match req {
            SimpleFileOperation::Read => Ok(Some(
                format!("{}\n", cell.load(Ordering::Relaxed)).into_bytes(),
            )),
            SimpleFileOperation::Write(data) => {
                // A truncating open (`fopen(path, "w")`) writes an empty buffer
                // first; treat it as a no-op rather than a parse error, the way
                // the other writable procfs files here do. Gate the no-op too so
                // a truncating open by an unprivileged writer still fails cleanly.
                if !current_user_task()
                    .as_thread()
                    .cred()
                    .has_cap_sys_resource()
                {
                    return Err(VfsError::OperationNotPermitted);
                }
                let text = core::str::from_utf8(data).map_err(|_| VfsError::InvalidInput)?;
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                let value: usize = trimmed.parse().map_err(|_| VfsError::InvalidInput)?;
                if value < min || value > max {
                    return Err(VfsError::InvalidInput);
                }
                cell.store(value, Ordering::Relaxed);
                Ok(None)
            }
        }),
    )
}

/// Builds an integer sysctl whose owning resource limit is not implemented.
///
/// Do not acknowledge writes until PID allocation and VMA admission consume
/// these settings. Returning `EOPNOTSUPP` keeps procfs from reporting a limit
/// that the kernel does not enforce.
fn unsupported_limit_sysctl_file(fs: &Arc<SimpleFs>, value: &'static str) -> Arc<SimpleFile> {
    proc_file(
        fs.clone(),
        0o644,
        RwFile::new(move |operation| match operation {
            SimpleFileOperation::Read => Ok(Some(value)),
            SimpleFileOperation::Write(_) => Err(VfsError::OperationNotSupported),
        }),
    )
}
#[derive(Clone, Copy)]
enum UtsNameField {
    Hostname,
    Domainname,
}

/// /proc/sys/kernel/{hostname,domainname} backed by the caller's UTS
/// namespace. systemd's service mount-namespace setup chases both paths for
/// ProtectHostname units; ENOENT there aborts every such service start (e.g.
/// systemd-udevd crash-loops and stalls boot).
fn uts_name_proc_file(fs: &Arc<SimpleFs>, field: UtsNameField) -> Arc<SimpleFile> {
    proc_file(
        fs.clone(),
        0o644,
        RwFile::new(move |req| match req {
            SimpleFileOperation::Read => {
                let name = {
                    let task = current_user_task();
                    let nsproxy = task.as_thread().proc_data.namespace_snapshot();
                    let uts_namespace = nsproxy.uts_ns.lock_irqsave();
                    match field {
                        UtsNameField::Hostname => uts_namespace.nodename,
                        UtsNameField::Domainname => uts_namespace.domainname,
                    }
                };
                let name_len = name
                    .iter()
                    .position(|&byte| byte == 0)
                    .unwrap_or(name.len());
                let mut output = Vec::with_capacity(name_len + 1);
                output.extend(name[..name_len].iter().map(|byte| byte.to_ne_bytes()[0]));
                output.push(b'\n');
                Ok(Some(output))
            }
            SimpleFileOperation::Write(data) => {
                if data.is_empty() {
                    return Ok(None);
                }
                let name = data.strip_suffix(b"\n").unwrap_or(data);
                if name.len() > 64 || name.iter().any(|byte| matches!(byte, 0 | b'\n')) {
                    return Err(VfsError::InvalidInput);
                }

                if current_user_task().as_thread().cred().euid != 0 {
                    return Err(VfsError::OperationNotPermitted);
                }

                let mut padded = [0; 65];
                for (slot, byte) in padded.iter_mut().zip(name) {
                    *slot = *byte as _;
                }
                let task = current_user_task();
                let update = task.as_thread().proc_data.namespace_update();
                let snapshot = update.snapshot();
                let mut uts_namespace = snapshot.uts_ns.lock_irqsave();
                match field {
                    UtsNameField::Hostname => uts_namespace.nodename = padded,
                    UtsNameField::Domainname => uts_namespace.domainname = padded,
                }
                Ok(None)
            }
        }),
    )
}

type SysctlEntry = StaticEntry<Arc<SimpleFs>>;

macro_rules! sysctl_entry {
    ($name:expr, | $fs:ident | $ops:expr) => {
        StaticEntry {
            name: $name,
            make: |$fs, reference| Ok(make_entry(($ops).into(), reference)),
        }
    };
}

macro_rules! sysctl_readonly {
    ($name:literal, $text:literal) => {
        sysctl_entry!($name, |fs| proc_file(fs.clone(), 0o444, || Ok($text)))
    };
}

fn sysctl_dir(fs: &Arc<SimpleFs>, table: &'static [SysctlEntry]) -> DirMaker {
    StaticDir::new_maker(fs, fs.clone(), table).expect("valid, distinct sysctl names")
}

const SYSCTL_ROOT: &[SysctlEntry] = &[
    sysctl_entry!("kernel", |fs| sysctl_dir(fs, SYSCTL_KERNEL)),
    sysctl_entry!("vm", |fs| sysctl_dir(fs, SYSCTL_VM)),
    sysctl_entry!("fs", |fs| sysctl_dir(fs, SYSCTL_FS)),
    sysctl_entry!("net", |fs| sysctl_dir(fs, SYSCTL_NET)),
    sysctl_entry!("user", |fs| sysctl_dir(fs, SYSCTL_USER)),
];

/// Builds the read-only `/proc/sys/kernel/ngroups_max` file. The text is
/// formatted at read time from `NGROUPS_MAX`, the same constant
/// `sys_setgroups` enforces, so the published limit cannot drift from the
/// real one. Mode `0o444` matches Linux's read-only exposure of this table
/// entry on kernels where `ngroups_max` is not runtime-tunable.
fn ngroups_max_proc_file(fs: &Arc<SimpleFs>) -> Arc<SimpleFile> {
    proc_file(fs.clone(), 0o444, || {
        Ok(format!("{}\n", crate::syscall::NGROUPS_MAX))
    })
}

const SYSCTL_KERNEL: &[SysctlEntry] = &[
    sysctl_entry!("pid_max", |fs| unsupported_limit_sysctl_file(fs, "32768\n")),
    sysctl_entry!("ngroups_max", |fs| ngroups_max_proc_file(fs)),
    sysctl_readonly!("osrelease", "6.6.0-starry\n"),
    sysctl_readonly!("ostype", "Linux\n"),
    sysctl_entry!("hostname", |fs| uts_name_proc_file(
        fs,
        UtsNameField::Hostname
    )),
    sysctl_entry!("domainname", |fs| uts_name_proc_file(
        fs,
        UtsNameField::Domainname
    )),
    sysctl_entry!("random", |fs| sysctl_dir(fs, SYSCTL_RANDOM)),
    sysctl_readonly!("perf_event_paranoid", "-1\n"),
    sysctl_readonly!("perf_event_mlock_kb", "516\n"),
    sysctl_readonly!("perf_event_max_sample_rate", "100000\n"),
];

const SYSCTL_RANDOM: &[SysctlEntry] = &[StaticEntry {
    name: "boot_id",
    make: |fs, reference| {
        let file = boot_id_proc_file(fs.clone()).ok_or(VfsError::NotFound)?;
        Ok(make_entry(file.into(), reference))
    },
}];

const SYSCTL_VM: &[SysctlEntry] = &[
    sysctl_readonly!("overcommit_memory", "0\n"),
    sysctl_entry!("max_map_count", |fs| unsupported_limit_sysctl_file(
        fs, "65530\n"
    )),
];

const SYSCTL_FS: &[SysctlEntry] = &[
    sysctl_readonly!("file-max", "1048576\n"),
    sysctl_readonly!("nr_open", "1048576\n"),
    sysctl_entry!("mqueue", |fs| sysctl_dir(fs, SYSCTL_MQUEUE)),
];

use crate::ipc::mqueue::{
    MQ_HARD_MSG_MAX, MQ_HARD_MSGSIZE_MAX, MQ_MIN_MSG_MAX, MQ_MIN_MSGSIZE_MAX, MQ_MSG_DEFAULT,
    MQ_MSG_MAX, MQ_MSGSIZE_DEFAULT, MQ_MSGSIZE_MAX, MQ_QUEUES_MAX,
};

const SYSCTL_MQUEUE: &[SysctlEntry] = &[
    sysctl_entry!("queues_max", |fs| mq_sysctl_file(
        fs,
        &MQ_QUEUES_MAX,
        0,
        i32::MAX as usize
    )),
    sysctl_entry!("msg_max", |fs| mq_sysctl_file(
        fs,
        &MQ_MSG_MAX,
        MQ_MIN_MSG_MAX,
        MQ_HARD_MSG_MAX
    )),
    sysctl_entry!("msgsize_max", |fs| mq_sysctl_file(
        fs,
        &MQ_MSGSIZE_MAX,
        MQ_MIN_MSGSIZE_MAX,
        MQ_HARD_MSGSIZE_MAX
    )),
    sysctl_entry!("msg_default", |fs| mq_sysctl_file(
        fs,
        &MQ_MSG_DEFAULT,
        MQ_MIN_MSG_MAX,
        MQ_HARD_MSG_MAX
    )),
    sysctl_entry!("msgsize_default", |fs| mq_sysctl_file(
        fs,
        &MQ_MSGSIZE_DEFAULT,
        MQ_MIN_MSGSIZE_MAX,
        MQ_HARD_MSGSIZE_MAX
    )),
];

fn ping_group_range(fs: &Arc<SimpleFs>) -> Arc<SimpleFile> {
    let network = crate::namespace::NetNamespaceView::current();
    proc_file(
        fs.clone(),
        0o644,
        RwFile::new(move |req| {
            let task = current_user_task();
            let cred = task.as_thread().cred();
            match req {
                SimpleFileOperation::Read => {
                    let (low, high) = network.ping_groups();
                    let (first, last) = {
                        let ns = cred.user_namespace().lock_irqsave();
                        (
                            ns.project_kernel_gid(low).unwrap_or(65534),
                            ns.project_kernel_gid(high).unwrap_or(65534),
                        )
                    };
                    Ok(Some(format!("{first}\t{last}\n").into_bytes()))
                }
                SimpleFileOperation::Write(data) => {
                    if !cred.has_cap_in(&network.owner(), linux_raw_sys::general::CAP_NET_ADMIN) {
                        return Err(VfsError::OperationNotPermitted);
                    }
                    if data.is_empty() {
                        return Ok(None);
                    }
                    let mut words = core::str::from_utf8(data)
                        .map_err(|_| VfsError::InvalidInput)?
                        .split_ascii_whitespace();
                    let mut gid = || {
                        let value = words
                            .next()
                            .and_then(|s| s.parse::<u32>().ok())
                            .filter(|&v| v != u32::MAX)
                            .ok_or(VfsError::InvalidInput)?;
                        cred.user_namespace()
                            .lock_irqsave()
                            .to_kernel_gid(value)
                            .ok_or(VfsError::InvalidInput)
                    };
                    let first = gid()?;
                    let last = gid()?;
                    if words.next().is_some() {
                        return Err(VfsError::InvalidInput);
                    }
                    network.set_ping_groups(first, last);
                    Ok(None)
                }
            }
        }),
    )
}

const SYSCTL_NET: &[SysctlEntry] = &[
    sysctl_entry!("core", |fs| sysctl_dir(fs, SYSCTL_NET_CORE)),
    sysctl_entry!("ipv4", |fs| sysctl_dir(fs, SYSCTL_NET_IPV4)),
];
const SYSCTL_NET_IPV4: &[SysctlEntry] =
    &[sysctl_entry!("ping_group_range", |fs| ping_group_range(fs))];
const SYSCTL_NET_CORE: &[SysctlEntry] = &[sysctl_readonly!("somaxconn", "4096\n")];

const SYSCTL_USER: &[SysctlEntry] = &[
    sysctl_readonly!("max_user_namespaces", "65536\n"),
    sysctl_readonly!("max_mnt_namespaces", "65536\n"),
    sysctl_readonly!("max_pid_namespaces", "65536\n"),
    sysctl_readonly!("max_net_namespaces", "65536\n"),
    sysctl_readonly!("max_uts_namespaces", "65536\n"),
    sysctl_readonly!("max_ipc_namespaces", "65536\n"),
    sysctl_readonly!("max_cgroup_namespaces", "65536\n"),
];

pub(super) fn root(fs: &Arc<SimpleFs>) -> DirMaker {
    sysctl_dir(fs, SYSCTL_ROOT)
}
