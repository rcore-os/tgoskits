//! Mount construction and root entries of procfs.

use alloc::{
    borrow::Cow,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::fmt::Write;

use ax_lazyinit::LazyInit;
use ax_runtime::hal::time::monotonic_time;
use ax_std::os::arceos::task::thread::ThreadState;
use axfs_ng_vfs::{
    DirEntry, Filesystem, MetadataUpdate, NamespaceAccess, NodeOps, OpenAccess, Reference,
    VfsError, VfsResult,
};
use directory::{ProcBinding, ProcDirOps, ProcDirectory, ProcPidRole, parse_number};
use inode::ProcInodes;
use schema::ThreadDirectoryKind;
use symbols::read_kallsyms;
#[cfg(feature = "jpeg")]
use system::read_dt_root_property;
use system::{
    render_cpuinfo, render_diskstats, render_meminfo, render_proc_bus_usb_devices,
    render_proc_net_arp, render_proc_net_dev, render_proc_net_snmp, render_stat, render_vmstat,
};
use task::thread_directory;

#[cfg(axtest_coverage)]
use crate::pseudofs::{RwFile, SimpleFileOperation};
use crate::{
    file::{MountTableFormat, MountTableSource},
    pseudofs::{
        DirMaker, DirSchema, DirectRwFsFileOps, SeqObject, SimpleDir, SimpleDirOps, SimpleFile,
        SimpleFileOps, SimpleFs, SimpleSymlink, SpecialFsFile,
        static_dir::{FIRST_CHILD, make_entry, mode},
    },
    task::{
        PidNamespaceRef, PidNumber, PidView, Process, Tgid, Tid, WeakUserTaskRef, tasks,
        try_current_user_task,
    },
};

mod directory;

#[cfg(all(test, not(axtest)))]
mod host_tests;
mod inode;
mod magic;
mod memory;
mod schema;
mod status;
mod symbols;
mod sysctl;
mod system;
mod task;
#[cfg(all(test, axtest))]
mod tests;
mod user_namespace;

pub(crate) use magic::{ProcTerminal, StarryLinkResolver, starry_link_resolver};
pub use symbols::KALLSYMS;
fn proc_file(fs: Arc<SimpleFs>, mode_bits: u16, ops: impl SimpleFileOps) -> Arc<SimpleFile> {
    let file = SimpleFile::new_regular(fs, ops);
    file.update_metadata(MetadataUpdate {
        mode: Some(mode(mode_bits)),
        ..Default::default()
    })
    .expect("SimpleFile mode update is infallible");
    file
}

fn proc_link(fs: Arc<SimpleFs>, target: impl SimpleFileOps) -> Arc<SimpleSymlink> {
    let link = SimpleSymlink::new(fs, target);
    link.update_metadata(MetadataUpdate {
        mode: Some(mode(0o777)),
        ..Default::default()
    })
    .expect("SimpleSymlink mode update is infallible");
    link
}

fn mount_table_node(
    fs: Arc<SimpleFs>,
    task: Option<WeakUserTaskRef>,
    format: MountTableFormat,
) -> Arc<SimpleFile> {
    let file = SimpleFile::new_regular_with_data(fs, || Ok(""), MountTableSource { task, format });
    file.update_metadata(MetadataUpdate {
        mode: Some(mode(0o444)),
        ..Default::default()
    })
    .expect("SimpleFile mode update is infallible");
    file
}
fn procfs_visible_pid(view: &PidView, proc: &Process) -> Option<u32> {
    view.visible_number(&proc.identity()).map(PidNumber::get)
}
pub fn new_procfs(observer: PidNamespaceRef) -> Filesystem {
    let owner = observer.user_namespace().clone();
    let filesystem = SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "proc".into(),
        0x9fa0,
        move |fs| builder(fs, observer),
    );
    super::mount_types::proc_instance(filesystem, owner)
}
struct ProcRootDir {
    inodes: Arc<ProcInodes>,
    static_nodes: DirSchema,
    observer: PidNamespaceRef,
    view: PidView,
}

impl ProcRootDir {
    /// Published TGID members as ascending namespace-visible numbers.
    fn visible_group_numbers(&self) -> Vec<u32> {
        self.observer
            .published_members()
            .into_iter()
            .filter(|identity| identity.has_role::<Tgid>() && identity.public_process().is_ok())
            .filter_map(|identity| self.view.visible_number(&identity).map(PidNumber::get))
            .collect()
    }
}

impl ProcDirOps for ProcRootDir {
    fn children_after(&self, after: u64, limit: usize) -> VfsResult<Vec<(u64, Cow<'_, str>)>> {
        // The static schema is immutable; slice it in place, no full list.
        let static_len = self.static_nodes.child_names().count() as u64;
        let mut batch: Vec<_> = self
            .static_nodes
            .child_names()
            .enumerate()
            .skip(after.saturating_sub(FIRST_CHILD - 1) as usize)
            .take(limit)
            .map(|(index, name)| (FIRST_CHILD + index as u64, name))
            .collect();
        if batch.len() < limit {
            let base = FIRST_CHILD + static_len;
            let mut numbers = self.visible_group_numbers();
            numbers.sort_unstable();
            let after_number = after.checked_sub(base);
            let start = numbers.partition_point(|&number| {
                after_number.is_some_and(|boundary| u64::from(number) <= boundary)
            });
            batch.extend(
                numbers[start..]
                    .iter()
                    .take(limit - batch.len())
                    .map(|&number| (base + u64::from(number), Cow::Owned(number.to_string()))),
            );
        }
        Ok(batch)
    }

    fn end_cookie(&self) -> u64 {
        let base = FIRST_CHILD + self.static_nodes.child_names().count() as u64;
        self.visible_group_numbers()
            .iter()
            .max()
            .map_or(base, |&max| base + u64::from(max) + 1)
    }

    fn lookup_child(
        &self,
        name: &str,
        reference: Reference,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<DirEntry> {
        match self.static_nodes.lookup_child(name) {
            Ok(ops) => return Ok(make_entry(ops, reference)),
            Err(VfsError::NotFound) => {}
            Err(error) => return Err(error),
        }

        let number = PidNumber::try_from(parse_number(name)?).map_err(|_| VfsError::NotFound)?;
        let identity = self
            .view
            .resolve_identity(number)
            .map_err(|_| VfsError::NotFound)?;
        let task = identity.live_task();
        access.defer_drop(task.clone());
        let (process, kind, role) = if identity.has_role::<Tgid>() {
            (
                identity.public_process().map_err(|_| VfsError::NotFound)?,
                ThreadDirectoryKind::Process,
                ProcPidRole::Group,
            )
        } else if identity.has_role::<Tid>() {
            let thread_task = task.as_ref().ok_or(VfsError::NotFound)?;
            (
                thread_task.as_thread().proc_data.proc.clone(),
                ThreadDirectoryKind::Thread,
                ProcPidRole::RootThread(thread_task.downgrade()),
            )
        } else {
            return Err(VfsError::NotFound);
        };
        access.defer_drop(process.clone());
        let entry = thread_directory(
            self.inodes.clone(),
            task.as_ref(),
            &process,
            kind,
            self.view.clone(),
            reference,
        )?;
        ProcBinding::Pid(self.view.clone(), number, Arc::downgrade(&identity), role).attach(&entry);
        Ok(entry)
    }

    fn is_cacheable(&self) -> bool {
        true
    }

    fn is_cacheable_child(&self, name: &str) -> bool {
        // The static schema is immutable; never let a PID/TID become a positive dentry.
        self.static_nodes.child_names().any(|entry| entry == name)
    }
}

fn current_proc_link(view: &PidView, thread_self: bool) -> VfsResult<String> {
    let task = try_current_user_task()
        .map_err(|_| VfsError::BadState)?
        .ok_or(VfsError::NotFound)?;
    let thread = task.as_thread();
    let tgid = procfs_visible_pid(view, &thread.proc_data.proc).ok_or(VfsError::NotFound)?;
    if thread_self {
        let tid = view
            .visible_number(&thread.pid_identity())
            .ok_or(VfsError::NotFound)?
            .get();
        Ok(format!("{tgid}/task/{tid}"))
    } else {
        Ok(tgid.to_string())
    }
}
#[cfg(axtest_coverage)]
fn print_starry_test_coverage(arguments: core::fmt::Arguments<'_>) {
    ax_print!("{arguments}");
}

#[cfg(axtest_coverage)]
fn dump_starry_test_coverage() {
    axtest::set_printer(print_starry_test_coverage);
    axtest::dump_coverage();
}
fn builder(fs: Arc<SimpleFs>, observer: PidNamespaceRef) -> DirMaker {
    let view = PidView::new(observer.clone());
    let mut root = DirSchema::new();
    root.add("devices", proc_sequence(fs.clone(), render_devices));
    let self_view = view.clone();
    root.add(
        "self",
        proc_link(fs.clone(), move || current_proc_link(&self_view, false)),
    );
    let thread_view = view.clone();
    root.add(
        "thread-self",
        proc_link(fs.clone(), move || current_proc_link(&thread_view, true)),
    );
    // Test-only control plane for serializing LLVM coverage into guest memory.
    // Production builds do not compile this procfs entry.
    #[cfg(axtest_coverage)]
    root.add(
        "starry-test-coverage",
        proc_file(
            fs.clone(),
            0o200,
            RwFile::new(|operation| match operation {
                SimpleFileOperation::Read => Ok(Some(Vec::new())),
                SimpleFileOperation::Write(_) => {
                    dump_starry_test_coverage();
                    Ok(None)
                }
            }),
        ),
    );
    // /proc/cmdline — the kernel command line plus one trailing newline.
    // systemd's PID 1 environment fixup reads it unconditionally and freezes
    // with "Failed to fix up PID 1 environment" when it is missing.
    root.add(
        "cmdline",
        proc_file(fs.clone(), 0o444, || {
            let cmdline = ax_runtime::hal::boot::bootargs().unwrap_or("");
            Ok(format!("{cmdline}\n"))
        }),
    );
    root.add("mounts", proc_link(fs.clone(), || Ok("self/mounts")));
    root.add(
        "mountinfo",
        mount_table_node(fs.clone(), None, MountTableFormat::MountInfo),
    );
    // /proc/filesystems — list of registered filesystem types. Tools like
    // `mount`/`findmnt` and some container runtimes read it to decide what they
    // can mount; absence (ENOENT) made those probes fail.
    root.add(
        "filesystems",
        proc_file(fs.clone(), 0o444, || {
            let mut output = String::new();
            for filesystem in super::mount_types::registry().list() {
                if !filesystem.requires_block() {
                    output.push_str("nodev");
                }
                output.push('\t');
                output.push_str(filesystem.name());
                output.push('\n');
            }
            Ok(output)
        }),
    );
    root.add(
        "version",
        proc_file(fs.clone(), 0o444, || Ok(crate::namespace::version_banner())),
    );
    root.add("stat", proc_file(fs.clone(), 0o444, render_stat));
    root.add(
        "diskstats",
        proc_file(fs.clone(), 0o444, || Ok(render_diskstats())),
    );
    root.add(
        "meminfo",
        proc_file(fs.clone(), 0o444, || Ok(render_meminfo())),
    );
    root.add(
        "vmstat",
        proc_file(fs.clone(), 0o444, || Ok(render_vmstat())),
    );
    root.add(
        "cpuinfo",
        proc_file(fs.clone(), 0o444, || Ok(render_cpuinfo())),
    );
    root.add(
        "uptime",
        proc_file(fs.clone(), 0o444, || {
            let up = monotonic_time();
            let secs = up.as_secs();
            let cs = up.subsec_millis() / 10;
            // Approximate total idle as uptime × cpu_count (no per-CPU idle accounting yet).
            let idle_secs = secs.saturating_mul(ax_runtime::hal::cpu_num() as u64);
            Ok(format!("{secs}.{cs:02} {idle_secs}.00\n"))
        }),
    );
    root.add(
        "loadavg",
        proc_file(fs.clone(), 0o444, || {
            let all_tasks = tasks();
            let running = all_tasks
                .iter()
                .filter(|task| {
                    matches!(
                        task.state(),
                        ThreadState::New | ThreadState::Running | ThreadState::Waking
                    )
                })
                .count();
            let total = all_tasks.len();
            Ok(format!("0.00 0.00 0.00 {running}/{total} 1\n"))
        }),
    );
    root.add(
        "meminfo2",
        proc_file(fs.clone(), 0o444, || {
            let allocator = ax_alloc::global_allocator();
            Ok(format!("{:?}\n", allocator.usages()))
        }),
    );
    root.add(
        "instret",
        proc_file(fs.clone(), 0o444, || {
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            {
                Ok(format!("{}\n", riscv::register::instret::read64()))
            }
            #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
            {
                Ok("0\n".to_string())
            }
        }),
    );
    root.add(
        "interrupts",
        proc_file(fs.clone(), 0o444, || {
            Ok(format!("0: {}", ax_runtime::diagnostics::timer_irq_count()))
        }),
    );

    root.add("sys", sysctl::root(&fs));

    root.add("net", {
        let mut net = DirSchema::new();

        net.add(
            "arp",
            SimpleFile::new_regular(fs.clone(), || Ok(render_proc_net_arp())),
        );
        net.add(
            "dev",
            SimpleFile::new_regular(fs.clone(), || Ok(render_proc_net_dev())),
        );
        net.add(
            "snmp",
            SimpleFile::new_regular(fs.clone(), || Ok(render_proc_net_snmp())),
        );
        SimpleDir::new_maker(fs.clone(), Arc::new(net))
    });

    root.add("bus", {
        let mut bus = DirSchema::new();
        bus.add("usb", {
            let mut usb = DirSchema::new();
            usb.add(
                "devices",
                proc_file(fs.clone(), 0o444, || Ok(render_proc_bus_usb_devices())),
            );
            SimpleDir::new_maker(fs.clone(), Arc::new(usb))
        });
        SimpleDir::new_maker(fs.clone(), Arc::new(bus))
    });

    // /proc/device-tree/{compatible,model} — minimal Open Firmware view from the
    // live FDT, so SoC-detecting userspace (e.g. librockchip_mpp's read_soc_name)
    // can identify the chip. Built only for the JPU/MPP path (`jpeg` feature) and
    // only when a real FDT actually provides the values; the raw bytes are exposed
    // verbatim and never fabricated on non-FDT platforms. A full FDT mirror is
    // unnecessary (only MPP reads device-tree; librga/rknn use their own nodes).
    #[cfg(feature = "jpeg")]
    if let Some(compatible) = read_dt_root_property("compatible") {
        root.add("device-tree", {
            let mut dt = DirSchema::new();
            dt.add(
                "compatible",
                proc_file(fs.clone(), 0o444, move || Ok(compatible.clone())),
            );
            if let Some(model) = read_dt_root_property("model") {
                dt.add(
                    "model",
                    proc_file(fs.clone(), 0o444, move || Ok(model.clone())),
                );
            }
            SimpleDir::new_maker(fs.clone(), Arc::new(dt))
        });
    }

    root.add("dynamic_debug", {
        let mut dynamic_debug = DirSchema::new();

        dynamic_debug.add(
            "control",
            super::dyn_debug::create_dyn_debug_control_file(fs.clone()),
        );

        SimpleDir::new_maker(fs.clone(), Arc::new(dynamic_debug))
    });

    static ALL_SYMS: LazyInit<String> = LazyInit::new();

    KALLSYMS.get_or_init(read_kallsyms);

    root.add("kallsyms", {
        ALL_SYMS.get_or_init(|| KALLSYMS.dump_all_symbols());
        proc_sequence(fs.clone(), || Ok(ALL_SYMS.as_str()))
    });

    ProcDirectory::maker(
        fs.clone(),
        0o555,
        ProcRootDir {
            inodes: Arc::new(ProcInodes::new(fs)),
            static_nodes: root,
            observer,
            view,
        },
    )
}

fn proc_sequence(
    fs: Arc<SimpleFs>,
    source: impl SimpleFileOps,
) -> Arc<SpecialFsFile<ProcSequence>> {
    SpecialFsFile::new_regular_with_perm(fs, ProcSequence(SeqObject::new(source)), mode(0o444))
}

struct ProcSequence(SeqObject);

impl DirectRwFsFileOps for ProcSequence {
    fn open(&self, access: OpenAccess) -> VfsResult<Option<Self>> {
        let Some(inner) = self.0.open(access)? else {
            return Ok(None);
        };
        Ok(Some(Self(inner)))
    }

    fn supports_seek_end(&self) -> bool {
        self.0.supports_seek_end()
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.0.read_at(buf, offset)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        // Linux pde_write returns EIO for an open writer without a proc_write callback.
        Err(VfsError::Io)
    }
}

fn render_devices() -> VfsResult<String> {
    use crate::device::DeviceFamilyKind;

    let families = crate::device::registered_families();
    let mut output = String::new();
    for (kind, heading) in [
        (DeviceFamilyKind::Character, "Character devices:"),
        (DeviceFamilyKind::Block, "\nBlock devices:"),
    ] {
        writeln!(output, "{heading}").map_err(|_| VfsError::Io)?;
        for family in families.iter().filter(|family| family.kind == kind) {
            writeln!(output, "{:3} {}", family.major, family.name).map_err(|_| VfsError::Io)?;
        }
    }
    Ok(output)
}
