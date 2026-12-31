//! First-process selection and initialization.

use alloc::{
    borrow::ToOwned,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};

use ax_cpu::user::UserContext;

use crate::{
    file::{FD_TABLE, FileTable, FileTableScope, PreparedFileTable},
    mm::{MmHandle, load_user_app, new_user_image_builder},
    namespace::NsProxy,
    pseudofs::{self, dev::tty},
    sync::Mutex,
    task::{
        PidReservation, PidReservationKind, Process, ProcessData, ProcessDataInit, ProcessImage,
        ROOT_PID_NS, Tgid, Thread, Tid, TidNumber, UserThreadOptions, new_user_task,
        prepare_user_thread, spawn_alarm_task,
    },
    tracepoint::tracepoint_init,
};

/// Initialize and run initproc.
pub fn init(args: &[String], envs: &[String]) {
    init_candidates(&[args[0].clone()], &args[1..], envs);
}

/// Starts an init candidate on the root already selected during boot.
pub fn init_candidates(paths: &[String], init_args: &[String], envs: &[String]) {
    // Install task-context diagnostics and contention backoff before userspace.
    crate::rdrive_osal::init();
    crate::random::init();

    crate::stop_machine::init();
    crate::trap::init_handlers();
    static_keys::global_init();
    crate::cgroup::init();

    tracepoint_init().expect("Failed to initialize tracepoints");

    crate::ebpf::init_ebpf();
    crate::perf::perf_event_init();
    crate::kmod::init_kmod();

    #[cfg(feature = "boot-splash")]
    ax_runtime::finish_boot_display();

    // DRM uses the same Starry task, fd, user-memory and eventfd services
    // regardless of which GPU backend owns the device.
    #[cfg(feature = "graphics")]
    crate::pseudofs::dev::init_drm();

    ax_runtime::configure_unix_pathnames(|| {
        use ax_runtime::UnixPathContext;
        use axfs_ng_vfs::{CreateAttr, NodePermission, VfsError};

        let task = crate::task::try_current_user_task().map_err(|_| VfsError::BadState)?;
        let fs = crate::file::current_fs_snapshot();
        let Some(current) = task else {
            // Boot-time kernel sockets, including /dev/log, are trusted callers.
            return Ok(UnixPathContext::Kernel(fs));
        };
        let thread = current.as_thread();
        let cred = thread.cred();
        let mode = NodePermission::from_bits_truncate((0o777 & !thread.proc_data.umask()) as _);
        let create_attr = CreateAttr::new(mode, cred.fsuid, cred.fsgid);
        Ok(UnixPathContext::User {
            fs,
            credentials: cred,
            create_attr,
        })
    });
    pseudofs::mount_all().expect("Failed to mount pseudofs");
    crate::file::epoll::start_epoll_notify_worker();
    spawn_alarm_task();
    crate::mm::spawn_reclaimer_task();
    crate::pseudofs::proc::spawn_loadavg_sampler();
    #[cfg(feature = "usb")]
    pseudofs::usbfs::start_event_pump();

    ax_alloc::register_page_reclaim_fn(ax_fs_ng::vfs::page_cache_reclaim);

    let mut selected = None;
    let root_cred = crate::task::Cred::root();
    for candidate in paths {
        let Ok(loc) = crate::file::fs_snapshot(linux_raw_sys::general::AT_FDCWD)
            .and_then(|fs| Ok(fs.resolve(candidate)?))
        else {
            continue;
        };
        let mut builder =
            new_user_image_builder().expect("Failed to create unpublished user address space");
        let mut args = alloc::vec![candidate.clone()];
        args.extend_from_slice(init_args);
        match load_user_app(
            &mut builder,
            loc.clone(),
            candidate,
            &args,
            envs,
            crate::mm::ExecCredentialContext {
                credentials: &root_cred,
                no_new_privileges: false,
            },
        ) {
            Ok(image) => {
                selected = Some((loc, builder, image, args));
                break;
            }
            Err(error) => warn!("Failed to execute init {candidate}: {error:?}"),
        }
    }
    let (loc, image_builder, loaded_image, args) =
        selected.unwrap_or_else(|| panic!("No working init found among candidates: {paths:?}"));
    let path = loc
        .absolute_path()
        .expect("Failed to get executable absolute path");
    let name = loc.name().into_owned();

    let prepared_image = image_builder
        .finish(loaded_image)
        .expect("loaded init image token no longer matches its address space");
    let (uspace, entry_vaddr, ustack_top, auxv, credential_transition) =
        prepared_image.into_parts();

    let uctx = UserContext::new(entry_vaddr.into(), ustack_top, 0);

    // PID 1 must really be 1: the init process is the root of the process
    // hierarchy and userspace (e.g. systemd's `getpid() == 1` system-manager
    // check) relies on it. The scheduler task id is an internal counter that is
    // already past 1 by the time we spawn the user init (kernel helper tasks
    // took the low ids), so we pin the user-visible pid/tid to 1 and leave the
    // scheduler id untouched. `Thread::tid` is already decoupled from the
    // scheduler id (see its field doc), so this only requires the table keys to
    // follow the thread tid rather than `task.id()`.
    const INIT_PID: u32 = 1;
    let reservation = PidReservation::reserve(&ROOT_PID_NS, PidReservationKind::ProcessLeader)
        .expect("failed to reserve init PID identity");
    let pid = reservation
        .number_in(&ROOT_PID_NS)
        .expect("init PID reservation has no root binding")
        .get();
    assert_eq!(pid, INIT_PID);
    let identity = reservation.identity();
    let tid_lease = identity
        .acquire_role::<Tid>()
        .expect("failed to acquire init TID role");
    let tgid_lease = identity
        .acquire_role::<Tgid>()
        .expect("failed to acquire init TGID role");
    let proc = Process::new_init(identity.clone()).expect("failed to prepare init process");
    proc.add_thread(TidNumber::try_from(pid).expect("init TID must be non-zero"));

    // Initial console descriptors do not assign a controlling terminal to
    // PID 1. A userspace session leader claims it with TIOCSCTTY.

    let proc = ProcessData::new(
        proc,
        identity.clone(),
        tgid_lease,
        ProcessDataInit::new(
            ProcessImage::new(
                path.to_string(),
                Arc::new(args.to_vec()),
                Arc::new(envs.to_vec()),
                auxv,
                "/".to_string(),
                "/".to_string(),
            ),
            MmHandle::from_arc(Arc::new(Mutex::new(uspace)))
                .expect("init MM identity must be unique"),
            Arc::default(),
            NsProxy::new_root(),
            None,
            TidNumber::try_from(pid).expect("init TID must be non-zero"),
        ),
    );
    proc.set_dumpable(i32::from(credential_transition.dumpable));
    // SAFE-EXPECT: failing to attach init would violate the kernel's process accounting invariant.
    crate::cgroup::attach_initial_process(&identity)
        .expect("Failed to attach init process to cgroup root");

    let mut scope = scope_local::Scope::new();
    let mut fd_table = FileTable::try_new().expect("init file table allocation failed");
    crate::file::add_stdio(&mut fd_table).expect("Failed to add stdio");
    let prepared_files =
        PreparedFileTable::from_table(fd_table).expect("init file table scope allocation failed");
    *FD_TABLE.scope_mut(&mut scope) = Some(FileTableScope::install(prepared_files));

    let thr = Thread::new(
        identity.clone(),
        tid_lease,
        proc,
        Some(credential_transition.credentials),
        crate::signal::SignalSet::default(),
        scope,
    )
    .expect("failed to prepare init thread state");
    let prepared_task = prepare_user_thread(
        new_user_task(
            uctx,
            0,
            TidNumber::try_from(pid).expect("init TID must be non-zero"),
        ),
        thr,
        UserThreadOptions::new(&name).expect("failed to prepare init thread name"),
    )
    .expect("failed to prepare init task");
    let staged_task = prepared_task.stage().expect("failed to stage init task");
    let published_identity = reservation
        .publish()
        .expect("failed to publish init PID identity");
    debug_assert!(Arc::ptr_eq(&published_identity, &identity));
    staged_task.with_task(|task| task.as_thread().attach_pid_task(task));
    tty::arm_console_irq();
    let task = staged_task.activate();

    // Reap the initial scheduler thread, which may exit while init's peers
    // remain alive. Only do_exit's last-thread owner decides that init died.
    // Userspace owns normal shutdown through reboot(2); the bootstrap thread
    // must neither return nor poll a second process-lifecycle state here.
    let _exit_code = task.join();
    crate::task::future::block_on(core::future::pending::<()>());
}

pub(super) fn start_init() {
    let options = init_options(ax_plat::boot::bootargs().unwrap_or(""));
    // Preserve early device diagnostics and limit userspace tracing on quiet boots.
    if options.quiet {
        log::set_max_level(log::max_level().min(log::LevelFilter::Warn));
    }
    let mut paths = Vec::new();
    if ax_fs_ng::root::root_kind() == Some(ax_fs_ng::root::RootKind::Memory) {
        paths.push(options.rdinit.unwrap_or_else(|| "/init".to_owned()));
    }
    if let Some(init) = options.init {
        paths.push(init);
    } else {
        paths.extend(DEFAULT_INITS.iter().map(|path| (*path).to_owned()));
    }
    init_candidates(&paths, &options.argv, &options.env);
}

const DEFAULT_INITS: &[&str] = &["/sbin/init", "/etc/init", "/bin/init", "/bin/sh"];

#[derive(Default)]
struct InitOptions {
    quiet: bool,
    rdinit: Option<String>,
    init: Option<String>,
    argv: Vec<String>,
    env: Vec<String>,
}

fn init_options(bootargs: &str) -> InitOptions {
    let mut result = InitOptions {
        env: vec!["HOME=/".to_owned(), "TERM=linux".to_owned()],
        ..InitOptions::default()
    };
    #[cfg(feature = "nixos")]
    result.env.push("container=starry".to_owned());

    let mut after_dashes = false;
    for token in ax_fs_ng::bootargs::tokens(bootargs) {
        if after_dashes {
            result.argv.push(token.to_owned());
        } else if token == "--" {
            after_dashes = true;
        } else if let Some(path) = token.strip_prefix("rdinit=") {
            result.rdinit = Some(path.to_owned());
            result.argv.clear();
        } else if let Some(path) = token.strip_prefix("init=") {
            result.init = Some(path.to_owned());
            result.argv.clear();
        } else if token == "quiet" {
            result.quiet = true;
        } else if token == "kexec"
            || token.starts_with("BOOT_IMAGE=")
            || token
                .split_once('=')
                .map_or(token.as_str(), |(key, _)| key)
                .contains('.')
            || known_kernel_option(&token)
        {
            continue;
        } else if let Some((name, _)) = token.split_once('=') {
            if let Some(existing) = result
                .env
                .iter_mut()
                .find(|entry| entry.split_once('=').is_some_and(|(key, _)| key == name))
            {
                *existing = token.to_owned();
            } else {
                result.env.push(token.to_owned());
            }
        } else {
            result.argv.push(token.to_owned());
        }
    }
    result
}

// Reserve only this compatibility subset; other Linux options follow the unknown-option path.
fn known_kernel_option(token: &str) -> bool {
    let key = token.split_once('=').map_or(token, |(key, _)| key);
    matches!(
        key,
        "root"
            | "rootfstype"
            | "rootflags"
            | "rootwait"
            | "ro"
            | "rw"
            | "console"
            | "earlycon"
            | "earlyprintk"
            | "keep_bootcon"
            | "loglevel"
            | "splash"
            | "debug"
            | "initcall_debug"
            | "oops"
            | "panic"
            | "mem"
            | "maxcpus"
            | "nr_cpus"
            | "nosmp"
            | "nokaslr"
    )
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn init_parameters_follow_boot_split() {
        let options = init_options(
            "auto root=/dev/sda init=/bin/init quiet nosmp nr_cpus=1 keep_bootcon \
             earlyprintk=serial initcall_debug oops=panic foo=one foo=two -- hi X=1 nosmp",
        );
        assert!(options.quiet);
        assert_eq!(options.init.as_deref(), Some("/bin/init"));
        assert_eq!(options.argv, ["hi", "X=1", "nosmp"]);
        assert!(options.env.contains(&"foo=two".to_owned()));
        assert!(!options.env.contains(&"foo=one".to_owned()));
        assert!(!options.env.iter().any(|entry| entry.starts_with("root=")));
        assert!(
            !options
                .env
                .iter()
                .any(|entry| entry.starts_with("nr_cpus="))
        );
        assert!(
            !options
                .env
                .iter()
                .any(|entry| entry.starts_with("earlyprintk="))
        );
        assert!(!options.env.iter().any(|entry| entry.starts_with("oops=")));
    }

    #[test]
    fn rdinit_resets_previous_arguments() {
        let options = init_options("old rdinit=/early first init=/other second -- third");
        assert_eq!(options.rdinit.as_deref(), Some("/early"));
        assert_eq!(options.init.as_deref(), Some("/other"));
        assert_eq!(options.argv, ["second", "third"]);
    }
}
