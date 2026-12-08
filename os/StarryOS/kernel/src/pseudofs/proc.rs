use alloc::{
    borrow::Cow,
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{any::Any, ffi::CStr, fmt::Write, mem::size_of, sync::atomic::Ordering};

use ax_lazyinit::LazyInit;
use ax_memory_addr::{MemoryAddr, VirtAddr};
use ax_runtime::hal::{
    paging::MappingFlags,
    time::{monotonic_time, wall_time},
};
use ax_std::os::arceos::task::{
    sched::{CpuId, CpuSet},
    thread::ThreadState,
};
use axfs_ng_vfs::{
    DeviceId, DirEntry, DirEntrySink, DirNodeOps, DirectoryCursor, DirectoryReadState, Filesystem,
    FilesystemOps, Metadata, MetadataUpdate, NodeOps, NodePermission, NodeType, Reference,
    VfsError, VfsResult, WeakDirEntry, path::ValidatedName,
};
use inherit_methods_macro::inherit_methods;
use kernel_elf_parser::{AuxEntry, AuxType};
use zerocopy::IntoBytes;

use super::{
    proc_magic::{MagicKind, NamespaceEntry, magic_entry, magic_fd_entry},
    static_dir::{
        FIRST_CHILD, StaticDir, StaticEntry, child_reference, make_entry, mode, read_entries,
        set_mode,
    },
};
use crate::{
    file::{FD_TABLE, MountTableFormat, MountTableSource, PidFd},
    mm::{MappingFileInfo, ProcessMemStats},
    pseudofs::{
        DirMaker, DirSchema, DirectRwFsFileOps, RwFile, SeqObject, SimpleDir, SimpleDirOps,
        SimpleFile, SimpleFileOperation, SimpleFileOps, SimpleFs, SimpleFsNode, SimpleSymlink,
        SpecialFsFile,
    },
    sync::Mutex,
    task::{
        Cred, PidIdentity, PidIdentityId, PidNamespaceRef, PidNumber, PidView, Process,
        ProcessData, ROOT_PID_NS, TaskStat, Tgid, TgidNumber, Thread, Tid, TidNumber, UserTaskRef,
        WeakUserTaskRef, current_user_task, get_zombie_cred, tasks, try_current_user_task,
    },
};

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

/// Linux `new_idmap_permitted`: without the capability in the initial user
/// namespace, a writer may map only its own id.
fn may_map_id(
    outside: u32,
    count: u32,
    own_id: impl Fn(&Cred) -> u32,
    privileged: impl Fn(&Cred) -> bool,
) -> bool {
    let writer = current_user_task();
    let thread = writer.as_thread();
    let cred = thread.cred();
    let cred: &Cred = &cred;
    (count == 1 && outside == own_id(cred))
        || (privileged(cred) && thread.proc_data.namespace_snapshot().in_initial_user_ns())
}

fn upgrade_proc_task(task: &WeakUserTaskRef) -> VfsResult<Option<UserTaskRef>> {
    let task = (*task).upgrade().map_err(|_| VfsError::BadState)?;
    // Other kernel users may still hold the exited scheduler object. It is
    // no longer a live proc target once its PID identity detaches the task.
    Ok(task.filter(|task| task.as_thread().pid_identity().live_task().as_ref() == Some(task)))
}

pub(super) fn require_proc_task(task: &WeakUserTaskRef) -> VfsResult<UserTaskRef> {
    upgrade_proc_task(task)?.ok_or(VfsError::NotFound)
}

/// Kernel symbol provider backed by the validated AXBT map copied from
/// initramfs.  Keeping this adapter here preserves Linux-facing kallsyms,
/// kprobe and kmod APIs without embedding a second ELF-derived table.
pub struct KernelSymbols {
    by_name: Vec<KernelEntry>,
    by_address: Vec<usize>,
}

struct KernelEntry {
    address: u64,
    name: String,
    kind: char,
}

impl KernelSymbols {
    pub fn lookup_name(&self, name: &str) -> Option<u64> {
        self.by_name
            .binary_search_by(|entry| entry.name.as_str().cmp(name))
            .ok()
            .map(|index| self.by_name[index].address)
    }

    pub fn dump_all_symbols(&self) -> String {
        let mut output = String::new();
        for &index in &self.by_address {
            let entry = &self.by_name[index];
            let _ = writeln!(
                output,
                "{:016x} {} {}",
                entry.address, entry.kind, entry.name
            );
        }
        output
    }
}

pub static KALLSYMS: LazyInit<KernelSymbols> = LazyInit::new();

static BOOT_ID: LazyInit<String> = LazyInit::new();

fn read_kallsyms() -> KernelSymbols {
    let mut entries = Vec::new();
    if let Some(map) = axbacktrace::kernel_symbol_map() {
        info!("Read target AXKS map, symbols={}", map.len());
        for index in 0..map.len() {
            if let Some(symbol) = map.symbol_at(index) {
                entries.push(KernelEntry {
                    address: symbol.address as u64,
                    name: symbol.name.into(),
                    kind: symbol.kind.as_char(),
                });
            }
        }
    } else if let Some(map) = axbacktrace::symbol_map() {
        // Keep a useful text-only fallback for older bundles.  New bundles
        // carry AXKS so data/BSS/rodata symbols retain their Linux type.
        warn!("Target AXKS map is not installed; /proc/kallsyms is text-only");
        info!(
            "Read target AXBT map as kallsyms fallback, functions={}",
            map.len()
        );
        for index in 0..map.len() {
            if let Some((start, _, symbol)) = map.symbol_at(index) {
                entries.push(KernelEntry {
                    address: start as u64,
                    name: symbol.name.into(),
                    kind: 'T',
                });
            }
        }
    } else {
        warn!("Target AXBT/AXKS map is not installed; /proc/kallsyms is empty");
    }
    entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    let mut by_address = (0..entries.len()).collect::<Vec<_>>();
    by_address.sort_unstable_by_key(|&index| entries[index].address);
    KernelSymbols {
        by_name: entries,
        by_address,
    }
}

fn procfs_visible_pid(view: &PidView, proc: &Process) -> Option<u32> {
    view.visible_number(&proc.identity()).map(PidNumber::get)
}

fn boot_id_proc_file(fs: Arc<SimpleFs>) -> Option<Arc<SimpleFile>> {
    let generated_boot_id = boot_id_from_entropy(ax_runtime::hal::boot::boot_entropy())?;
    let boot_id = BOOT_ID.get_or_init(|| generated_boot_id).clone();
    let file = SimpleFile::new_regular(fs, move || Ok(boot_id.clone()));
    let now = wall_time();
    file.set_attrs(
        NodePermission::from_bits_truncate(0o444),
        0,
        0,
        now,
        now,
        now,
    );
    Some(file)
}

fn boot_id_from_entropy(boot_entropy: Option<[u8; 32]>) -> Option<String> {
    let boot_entropy = boot_entropy?;
    let random_bytes = boot_entropy[..16]
        .try_into()
        .expect("boot entropy contains 16 UUID bytes");
    Some(format_boot_id(random_bytes))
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

fn render_meminfo() -> String {
    let total = ax_runtime::hal::mem::total_ram_size();
    let usages = ax_alloc::global_allocator().usages();
    // Sum all allocator categories to estimate kernel-consumed memory.
    let used = usages.get(ax_alloc::UsageKind::RustHeap)
        + usages.get(ax_alloc::UsageKind::VirtMem)
        + usages.get(ax_alloc::UsageKind::PageCache)
        + usages.get(ax_alloc::UsageKind::PageTable)
        + usages.get(ax_alloc::UsageKind::TaskStack)
        + usages.get(ax_alloc::UsageKind::Dma)
        + usages.get(ax_alloc::UsageKind::Global);
    let cached = usages.get(ax_alloc::UsageKind::PageCache);
    let page_tables = usages.get(ax_alloc::UsageKind::PageTable);
    let anon_pages = usages.get(ax_alloc::UsageKind::VirtMem);
    let free = total.saturating_sub(used);

    let total_kb = total / 1024;
    let free_kb = free / 1024;
    let cached_kb = cached / 1024;
    let available_kb = free_kb + cached_kb;
    let (_, compressed, ..) = crate::mm::swap_usage();
    let swap_total_kb = total / 2 / 1024;
    let swap_free_kb = crate::mm::swap_free_bytes() / 1024;
    let swap_compressed_kb = compressed / 1024;
    let page_tables_kb = page_tables / 1024;
    let anon_pages_kb = anon_pages / 1024;

    format!(
        "MemTotal:       {total_kb:>10} kB\n\
         MemFree:        {free_kb:>10} kB\n\
         MemAvailable:   {available_kb:>10} kB\n\
         Buffers:                 0 kB\n\
         Cached:         {cached_kb:>10} kB\n\
         SwapCached:              0 kB\n\
         SwapTotal:      {swap_total_kb:>10} kB\n\
         SwapFree:       {swap_free_kb:>10} kB\n\
         SwapCompressed: {swap_compressed_kb:>9} kB\n\
         Dirty:                   0 kB\n\
         Writeback:               0 kB\n\
         AnonPages:      {anon_pages_kb:>10} kB\n\
         Mapped:                  0 kB\n\
         Shmem:                   0 kB\n\
         KReclaimable:            0 kB\n\
         Slab:                    0 kB\n\
         SReclaimable:            0 kB\n\
         SUnreclaim:              0 kB\n\
         KernelStack:             0 kB\n\
         PageTables:     {page_tables_kb:>10} kB\n\
         NFS_Unstable:            0 kB\n\
         Bounce:                  0 kB\n\
         WritebackTmp:            0 kB\n\
         CommitLimit:    {total_kb:>10} kB\n\
         Committed_AS:            0 kB\n\
         VmallocTotal:   34359738367 kB\n\
         VmallocUsed:             0 kB\n\
         VmallocChunk:            0 kB\n\
         HugePages_Total:         0\n\
         HugePages_Free:          0\n\
         Hugepagesize:         2048 kB\n"
    )
}

fn render_vmstat() -> String {
    // /proc/vmstat — system-wide virtual-memory statistics (Linux mm/vmstat.c layout: one
    // `name value` pair per line). Only the counters StarryOS genuinely maintains are emitted, with
    // real values (no fabricated fields):
    //   nr_free_pages — current free page count (RAM minus allocator usage), a live gauge.
    //   pgfault       — cumulative page faults serviced by the demand-paging handler (mm/access.rs).
    // node_exporter's vmstat collector reads this file; its default field filter matches `pgfault`,
    // so the counter surfaces as node_vmstat_pgfault. Both values move with real workload, unlike a
    // static stub.
    let total = ax_runtime::hal::mem::total_ram_size();
    let usages = ax_alloc::global_allocator().usages();
    let used = usages.get(ax_alloc::UsageKind::RustHeap)
        + usages.get(ax_alloc::UsageKind::VirtMem)
        + usages.get(ax_alloc::UsageKind::PageCache)
        + usages.get(ax_alloc::UsageKind::PageTable)
        + usages.get(ax_alloc::UsageKind::TaskStack)
        + usages.get(ax_alloc::UsageKind::Dma)
        + usages.get(ax_alloc::UsageKind::Global);
    let free_pages = total.saturating_sub(used) / 4096;
    let pgfault = crate::mm::PAGE_FAULT_COUNT.load(Ordering::Relaxed);
    let (_, _, pswpin, pswpout) = crate::mm::swap_usage();
    format!("nr_free_pages {free_pages}\npgfault {pgfault}\npswpin {pswpin}\npswpout {pswpout}\n")
}

fn render_cpuinfo() -> String {
    let cpu_count = ax_runtime::hal::cpu_num();
    let mut buf = String::new();
    for i in 0..cpu_count {
        render_cpu_entry(&mut buf, i);
    }
    buf
}

/// Read a root-node device-tree property as its raw bytes (NUL-separated,
/// NUL-terminated string list), exactly as Linux exposes under
/// `/proc/device-tree/`. Returns `None` when the FDT is unavailable (non-FDT
/// platform) or the property is missing/empty. Only the JPU/MPP path consumes
/// this, so it is gated on the `jpeg` feature.
#[cfg(feature = "jpeg")]
fn read_dt_root_property(name: &str) -> Option<Vec<u8>> {
    rdrive::with_fdt(|fdt| {
        let root = fdt.get_by_path("/")?;
        let prop = root.as_node().get_property(name)?;
        (!prop.data.is_empty()).then(|| prop.data.clone())
    })
    .flatten()
    .map(|mut bytes| {
        // Real OF always NUL-terminates; guard a malformed blob. Do NOT flatten
        // interior NULs — consumers (e.g. librockchip_mpp) expect raw bytes.
        if bytes.last() != Some(&0) {
            bytes.push(0);
        }
        bytes
    })
}

#[cfg(target_arch = "riscv64")]
fn render_cpu_entry(buf: &mut String, idx: usize) {
    let _ = writeln!(buf, "processor\t: {idx}");
    let _ = writeln!(buf, "hart\t\t: {idx}");
    let _ = writeln!(buf, "isa\t\t: rv64imafdc_zicsr_zifencei");
    let _ = writeln!(buf, "mmu\t\t: sv39");
    let _ = writeln!(buf); // blank line between processors
}

#[cfg(target_arch = "aarch64")]
fn render_cpu_entry(buf: &mut String, idx: usize) {
    // Decode MIDR_EL1 so /proc/cpuinfo reflects the real core (perf and other
    // tools key off implementer/part to identify the microarchitecture). On
    // RK3588 this yields A76 (0x41/0xd0b) and A55 (0x41/0xd05); under QEMU
    // cortex-a53 it reads 0x41/0xd03.
    // `render_cpuinfo()` walks logical CPUs from one caller. Reading MIDR_EL1
    // here would therefore repeat that caller's core type for every stanza on
    // a heterogeneous machine. Perf initializes and caches MIDR on each CPU;
    // use the indexed snapshot just like Linux's per-CPU cpuinfo path.
    let midr = crate::perf::cpu_midr(idx);
    let implementer = (midr >> 24) & 0xff;
    let variant = (midr >> 20) & 0xf;
    let part = (midr >> 4) & 0xfff;
    let revision = midr & 0xf;

    let _ = writeln!(buf, "processor\t: {idx}");
    let _ = writeln!(buf, "BogoMIPS\t: 100.00");
    let _ = writeln!(buf, "CPU implementer\t: {implementer:#04x}");
    let _ = writeln!(buf, "CPU architecture: 8");
    let _ = writeln!(buf, "CPU variant\t: {variant:#x}");
    let _ = writeln!(buf, "CPU part\t: {part:#05x}");
    let _ = writeln!(buf, "CPU revision\t: {revision}");
    let _ = writeln!(buf);
}

#[cfg(target_arch = "x86_64")]
fn render_cpu_entry(buf: &mut String, idx: usize) {
    let _ = writeln!(buf, "processor\t: {idx}");
    let _ = writeln!(buf, "vendor_id\t: GenuineIntel");
    let _ = writeln!(buf, "cpu family\t: 6");
    let _ = writeln!(buf, "model\t\t: 85");
    let _ = writeln!(buf, "model name\t: QEMU Virtual CPU v2.5+");
    let _ = writeln!(buf, "stepping\t: 0");
    let _ = writeln!(
        buf,
        "flags\t\t: fpu de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush \
         mmx fxsr sse sse2 ht syscall nx lm constant_tsc"
    );
    let _ = writeln!(buf);
}

#[cfg(target_arch = "loongarch64")]
fn render_cpu_entry(buf: &mut String, idx: usize) {
    let _ = writeln!(buf, "processor\t\t: {idx}");
    let _ = writeln!(buf, "core id\t\t\t: {idx}");
    let _ = writeln!(buf, "Virtual Machine\t\t: no");
    let _ = writeln!(buf, "Model Name\t\t: QEMU Virtual Machine");
    let _ = writeln!(buf, "ISA\t\t\t: loongarch32 loongarch64");
    let _ = writeln!(
        buf,
        "Feat\t\t\t: cpucfg lam ual fpu lsx lasx crc32 complex crypto lvz"
    );
    let _ = writeln!(buf);
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "x86_64",
    target_arch = "loongarch64"
)))]
fn render_cpu_entry(buf: &mut String, idx: usize) {
    let _ = writeln!(buf, "processor\t: {idx}");
    let _ = writeln!(buf);
}

fn render_stat() -> VfsResult<String> {
    let up = monotonic_time();
    let cpu_count = ax_runtime::hal::cpu_num() as u64;
    // Total CPU-time budget in jiffies across all CPUs (USER_HZ = 100).
    let up_jiffies = up.as_secs() * 100 + (up.subsec_millis() / 10) as u64;
    let total_budget = up_jiffies.saturating_mul(cpu_count);

    // Single snapshot: aggregate CPU time and count task states together
    // to avoid holding the task-table lock twice and getting inconsistent data.
    let all_tasks = tasks();
    let mut user_ms: u128 = 0;
    let mut sys_ms: u128 = 0;
    let mut procs_running: u64 = 0;
    let mut procs_blocked: u64 = 0;
    for task in &all_tasks {
        let (u, s) = crate::task::task_cpu_time(task);
        user_ms += u.as_millis();
        sys_ms += s.as_millis();
        match task.state() {
            ThreadState::New | ThreadState::Running | ThreadState::Waking => procs_running += 1,
            ThreadState::Parking | ThreadState::Blocked => procs_blocked += 1,
            ThreadState::Exited => {}
        }
    }
    let task_count = all_tasks.len() as u64;
    // 1 jiffy = 10 ms
    let user_jiffies = (user_ms / 10) as u64;
    let sys_jiffies = (sys_ms / 10) as u64;
    let idle_jiffies = total_budget
        .saturating_sub(user_jiffies)
        .saturating_sub(sys_jiffies);
    let procs_running = procs_running.max(1); // at least the current task

    // btime = Unix boot timestamp = wall_clock_now − monotonic_uptime.
    let btime = wall_time().as_secs().saturating_sub(up.as_secs());

    // Per-CPU lines: divide aggregate time evenly (no per-CPU tracking yet).
    let per_cpu_user = user_jiffies / cpu_count;
    let per_cpu_sys = sys_jiffies / cpu_count;
    let per_cpu_idle = idle_jiffies / cpu_count;

    let irq_total = ax_runtime::diagnostics::timer_irq_count();

    let mut buf = format!("cpu  {user_jiffies} 0 {sys_jiffies} {idle_jiffies} 0 0 0 0 0 0\n");
    for i in 0..cpu_count {
        let _ = writeln!(
            buf,
            "cpu{i} {per_cpu_user} 0 {per_cpu_sys} {per_cpu_idle} 0 0 0 0 0 0"
        );
    }
    let _ = writeln!(buf, "intr {irq_total}");
    let _ = writeln!(buf, "ctxt 0");
    let _ = writeln!(buf, "btime {btime}");
    let _ = writeln!(buf, "processes {task_count}");
    let _ = writeln!(buf, "procs_running {procs_running}");
    let _ = writeln!(buf, "procs_blocked {procs_blocked}");
    let _ = writeln!(buf, "softirq 0 0 0 0 0 0 0 0 0 0 0");
    Ok(buf)
}

fn render_proc_net_arp() -> String {
    let mut entries = ax_net::arp_entries();
    entries.sort_by(|a, b| {
        a.device
            .cmp(&b.device)
            .then_with(|| a.ip_addr.cmp(&b.ip_addr))
    });

    let mut buf = "IP address       HW type     Flags       HW address            Mask     \
                   Device\n"
        .to_string();
    for entry in entries {
        let ip = entry.ip_addr;
        let mac = entry.hw_addr;
        let ip_addr = format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
        let _ = writeln!(
            buf,
            "{:<16} 0x{:<8x} 0x{:<8x} {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}     *        {}",
            ip_addr,
            entry.hw_type,
            entry.flags,
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5],
            entry.device
        );
    }
    buf
}

fn render_proc_net_dev() -> String {
    let stats = ax_net::net_dev_stats();
    render_proc_net_dev_from_stats(&stats)
}

fn render_proc_net_dev_from_stats(stats: &[ax_net::NetDevStats]) -> String {
    // Header matches Linux dev_seq_show() in net/core/net-procfs.c exactly.
    let mut buf = "Inter-|   Receive                                                |  Transmit\n \
                   face |bytes    packets errs drop fifo frame compressed multicast|bytes    \
                   packets errs drop fifo colls carrier compressed\n"
        .to_string();
    for st in stats {
        // Format matches Linux dev_seq_printf_stats(): 17 fixed-width columns.
        // Hardware-only fields (fifo, frame, compressed, multicast, colls,
        // carrier) stay at 0 — QEMU virtio has no hardware event source for them.
        writeln!(
            buf,
            "{:>6}: {:>7} {:>7} {:>4} {:>4} {:>4} {:>5} {:>10} {:>9} {:>8} {:>7} {:>4} {:>4} \
             {:>4} {:>5} {:>7} {:>10}",
            st.name,
            st.rx_bytes,
            st.rx_packets,
            st.rx_errors,
            st.rx_dropped,
            0u64, // fifo — hardware only
            0u64, // frame — rx_length+over+crc+frame aggregate, hardware only
            0u64, // compressed — hardware only
            0u64, // multicast — hardware only
            st.tx_bytes,
            st.tx_packets,
            st.tx_errors,
            st.tx_dropped,
            0u64, // fifo — hardware only
            0u64, // colls — hardware only
            0u64, // carrier — aborted+carrier+window+heartbeat aggregate, hw only
            0u64, // compressed — hardware only
        )
        .expect("write to String cannot fail");
    }
    buf
}

fn render_proc_net_snmp() -> String {
    // Smoltcp 0.13.1 does not expose per-protocol cumulative counters
    // (retransmits, out-of-order, etc.) through its public socket API.
    // This file exists for Linux compatibility and reports zero counters;
    // real values will be populated when the necessary infrastructure is
    // added to the network stack.
    //
    // TCP header/data layout matches Linux snmp4_tcp_list (net/ipv4/proc.c).
    // UDP header/data layout matches Linux snmp4_udp_list including the
    // MemErrors field added in Linux 4.2.
    let mut buf = String::new();
    writeln!(
        buf,
        "Tcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails \
         EstabResets CurrEstab InSegs OutSegs RetransSegs InErrs OutRsts InCsumErrors"
    )
    .expect("write to String cannot fail");
    writeln!(buf, "Tcp: 1 200 120000 -1 0 0 0 0 0 0 0 0 0 0 0")
        .expect("write to String cannot fail");
    writeln!(
        buf,
        "Udp: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors SndbufErrors InCsumErrors \
         IgnoredMulti MemErrors"
    )
    .expect("write to String cannot fail");
    writeln!(buf, "Udp: 0 0 0 0 0 0 0 0 0").expect("write to String cannot fail");
    buf
}

fn render_diskstats() -> String {
    // Linux diskstats columns, in milliseconds and 512-byte sectors. This row
    // describes the selected physical root disk. Discard and merge are not
    // implemented; flush and all supported I/O timing fields are measured.
    let Some((identity, stats)) = ax_fs_ng::root::root_block_stats() else {
        return String::new();
    };
    render_diskstats_row(&identity, &stats)
}

fn render_diskstats_row(
    identity: &ax_fs_ng::root::RootBlockIdentity,
    stats: &ax_block::BlockIoStats,
) -> String {
    format!(
        "{} {} {} {} 0 {} {} {} 0 {} {} {} {} {} 0 0 0 0 {} {}\n",
        identity.major,
        identity.minor,
        identity.name,
        stats.reads,
        stats.sectors_read,
        stats.read_ns / 1_000_000,
        stats.writes,
        stats.sectors_written,
        stats.write_ns / 1_000_000,
        stats.inflight,
        stats.busy_ns / 1_000_000,
        stats.weighted_ns / 1_000_000,
        stats.flushes,
        stats.flush_ns / 1_000_000,
    )
}

fn render_proc_bus_usb_devices() -> String {
    let mut snapshots = crate::pseudofs::usbfs::usb_device_snapshots();
    snapshots.sort_by_key(|snapshot| (snapshot.bus_num, snapshot.device_num));
    render_proc_bus_usb_devices_from_snapshots(&snapshots)
}

fn render_proc_bus_usb_devices_from_snapshots(
    snapshots: &[crate::pseudofs::usbfs::UsbDeviceSnapshotInfo],
) -> String {
    let mut out = String::new();
    for snapshot in snapshots {
        render_proc_bus_usb_device(snapshot, &mut out);
    }
    out
}

fn render_proc_bus_usb_device(
    snapshot: &crate::pseudofs::usbfs::UsbDeviceSnapshotInfo,
    out: &mut String,
) {
    let blob = &snapshot.descriptor_blob;
    if blob.len() < 18 || descriptor_u8(blob, 0) < 18 || descriptor_u8(blob, 1) != 0x01 {
        return;
    }

    let device_class = descriptor_u8(blob, 4);
    let device_subclass = descriptor_u8(blob, 5);
    let device_protocol = descriptor_u8(blob, 6);
    let max_packet_size = descriptor_u8(blob, 7);
    let vendor_id = descriptor_u16(blob, 8);
    let product_id = descriptor_u16(blob, 10);
    let device_version = descriptor_u16(blob, 12);
    let config_count = descriptor_u8(blob, 17);
    let max_child_count = if device_class == 0x09 { 1 } else { 0 };

    let _ = writeln!(
        out,
        "T:  Bus={:02} Lev=00 Prnt=00 Port=00 Cnt=00 Dev#={:3} Spd=480  MxCh={:2}",
        snapshot.bus_num, snapshot.device_num, max_child_count
    );
    let _ = writeln!(
        out,
        "D:  Ver={} Cls={:02x}({:<5}) Sub={:02x} Prot={:02x} MxPS={:2} #Cfgs={:3}",
        usb_bcd(descriptor_u16(blob, 2)),
        device_class,
        usb_class_label(device_class),
        device_subclass,
        device_protocol,
        max_packet_size,
        config_count
    );
    let _ = writeln!(
        out,
        "P:  Vendor={:04x} ProdID={:04x} Rev={}",
        vendor_id,
        product_id,
        usb_bcd(device_version)
    );
    let _ = writeln!(out);

    let mut offset = 18usize;
    while offset + 2 <= blob.len() {
        let len = descriptor_u8(blob, offset) as usize;
        let ty = descriptor_u8(blob, offset + 1);
        if len == 0 {
            break;
        }
        if ty != 0x02 || len < 9 || offset + len > blob.len() {
            offset = offset.saturating_add(len);
            continue;
        }

        let total = descriptor_u16(blob, offset + 2) as usize;
        let config_end = offset.saturating_add(total).min(blob.len());
        let active = descriptor_u8(blob, offset + 5);
        let _ = writeln!(
            out,
            "C:* #Ifs={:2} Cfg#={:2} Atr={:02x} MxPwr={:3}mA",
            descriptor_u8(blob, offset + 4),
            active,
            descriptor_u8(blob, offset + 7),
            u16::from(descriptor_u8(blob, offset + 8)) * 2
        );

        let mut desc = offset + len;
        while desc + 2 <= config_end {
            let desc_len = descriptor_u8(blob, desc) as usize;
            let desc_ty = descriptor_u8(blob, desc + 1);
            if desc_len == 0 || desc + desc_len > config_end {
                break;
            }
            match desc_ty {
                0x04 if desc_len >= 9 => {
                    render_proc_bus_usb_interface(&blob[desc..desc + desc_len], out);
                }
                0x05 if desc_len >= 7 => {
                    render_proc_bus_usb_endpoint(&blob[desc..desc + desc_len], out);
                }
                _ => {}
            }
            desc += desc_len;
        }

        let _ = writeln!(out);
        offset = config_end.max(offset + len);
    }
}

fn render_proc_bus_usb_interface(desc: &[u8], out: &mut String) {
    let class = descriptor_u8(desc, 5);
    let _ = writeln!(
        out,
        "I:* If#={:2} Alt={:2} #EPs={:2} Cls={:02x}({:<5}) Sub={:02x} Prot={:02x} Driver={}",
        descriptor_u8(desc, 2),
        descriptor_u8(desc, 3),
        descriptor_u8(desc, 4),
        class,
        usb_class_label(class),
        descriptor_u8(desc, 6),
        descriptor_u8(desc, 7),
        if class == 0x09 { "hub" } else { "(none)" }
    );
}

fn render_proc_bus_usb_endpoint(desc: &[u8], out: &mut String) {
    let address = descriptor_u8(desc, 2);
    let attributes = descriptor_u8(desc, 3);
    let max_packet_size = descriptor_u16(desc, 4) & 0x07ff;
    let _ = writeln!(
        out,
        "E:  Ad={:02x}({}) Atr={:02x}({:<5}) MxPS={:4} Ivl={}ms",
        address,
        if address & 0x80 != 0 { "I" } else { "O" },
        attributes,
        usb_endpoint_type_label(attributes & 0x03),
        max_packet_size,
        descriptor_u8(desc, 6)
    );
}

fn descriptor_u8(blob: &[u8], offset: usize) -> u8 {
    blob.get(offset).copied().unwrap_or_default()
}

fn descriptor_u16(blob: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([descriptor_u8(blob, offset), descriptor_u8(blob, offset + 1)])
}

fn usb_bcd(value: u16) -> String {
    format!(
        "{:2x}.{:x}{:x}",
        (value >> 8) & 0xff,
        (value >> 4) & 0x0f,
        value & 0x0f
    )
}

fn usb_class_label(class: u8) -> &'static str {
    match class {
        0x00 => ">ifc",
        0x03 => "HID",
        0x08 => "stor.",
        0x09 => "hub",
        0x0e => "video",
        0xe0 => "wlcon",
        0xef => "misc",
        0xff => "vend.",
        _ => "unk.",
    }
}

fn usb_endpoint_type_label(ty: u8) -> &'static str {
    match ty {
        0 => "Ctrl",
        1 => "Isoc",
        2 => "Bulk",
        3 => "Int.",
        _ => "Unk.",
    }
}

// Keep these monotonic inode numbers separate from SimpleFs's low slab IDs.
const FIRST_DYNAMIC_INODE: u64 = 1 << 62;
const INODE_PRUNE_INTERVAL: u64 = 64;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ProcInodeKind {
    Process,
    Thread,
    TaskDirectory,
    Fd(ThreadDirectoryKind, usize),
}

struct LiveProcInode {
    pid: Weak<PidIdentity>,
    slot: Option<Weak<()>>,
    inode: u64,
}

pub(super) struct ProcInodes {
    state: Mutex<ProcInodeState>,
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct ProcInodeKey {
    pid: PidIdentityId,
    kind: ProcInodeKind,
    // The map's weak reference prevents address reuse while this key exists.
    slot: Option<usize>,
}

struct ProcInodeState {
    next: u64,
    live: BTreeMap<ProcInodeKey, LiveProcInode>,
}

impl ProcInodes {
    fn new() -> Self {
        Self {
            state: Mutex::new(ProcInodeState {
                next: FIRST_DYNAMIC_INODE,
                live: BTreeMap::new(),
            }),
        }
    }

    pub(super) fn inode(
        &self,
        pid: &Arc<PidIdentity>,
        kind: ProcInodeKind,
        slot: Option<&Arc<()>>,
    ) -> VfsResult<u64> {
        // Keep old and new installations distinct, even if a lookup that
        // sampled the old slot completes after a lookup of the replacement.
        let key = ProcInodeKey {
            pid: pid.id(),
            kind,
            slot: slot.map(|slot| Arc::as_ptr(slot) as usize),
        };
        let mut state = self.state.lock();
        if let Some(entry) = state.live.get(&key) {
            return Ok(entry.inode);
        }
        let inode = state.next;
        state.next = inode.checked_add(1).ok_or(VfsError::ValueOverflow)?;
        // Only weak identities are kept. Amortize the sweep over new entries
        // so large live directories do not scan the map on every lookup.
        if inode.is_multiple_of(INODE_PRUNE_INTERVAL) {
            state.live.retain(|_, entry| {
                entry.pid.strong_count() != 0
                    && entry
                        .slot
                        .as_ref()
                        .is_none_or(|slot| slot.strong_count() != 0)
            });
        }
        state.live.insert(
            key,
            LiveProcInode {
                pid: Arc::downgrade(pid),
                slot: slot.map(Arc::downgrade),
                inode,
            },
        );
        Ok(inode)
    }
}

// The wrappers share an inode number, not a dentry or the metadata from an
// earlier lookup. Enumeration and stat both use this inode number.
pub(super) struct ProcNode {
    node: SimpleFsNode,
    inode: Option<u64>,
}

impl ProcNode {
    pub(super) fn new(
        fs: Arc<SimpleFs>,
        node_type: NodeType,
        bits: u16,
        inode: Option<u64>,
    ) -> Self {
        Self {
            node: SimpleFsNode::new(fs, node_type, mode(bits)),
            inode,
        }
    }
}

#[inherit_methods(from = "self.node")]
impl NodeOps for ProcNode {
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;
    fn filesystem(&self) -> &dyn FilesystemOps;
    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn inode(&self) -> u64 {
        self.inode.unwrap_or_else(|| self.node.inode())
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.node.metadata()?;
        metadata.inode = self.inode();
        Ok(metadata)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

pub fn new_procfs(observer: PidNamespaceRef) -> Filesystem {
    SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "proc".into(),
        0x9fa0,
        move |fs| builder(fs, observer),
    )
}

trait ProcDirOps: Send + Sync + 'static {
    fn children(&self) -> Vec<(u64, Cow<'_, str>)>;
    fn lookup_child(&self, name: &str, reference: Reference) -> VfsResult<DirEntry>;

    fn is_cacheable(&self) -> bool {
        false
    }

    fn is_cacheable_child(&self, _name: &str) -> bool {
        false
    }
}

struct ProcDirectory<C> {
    node: ProcNode,
    this: WeakDirEntry,
    ops: Arc<C>,
}

impl<C: ProcDirOps> ProcDirectory<C> {
    fn maker(fs: Arc<SimpleFs>, bits: u16, ops: C) -> DirMaker {
        Self::maker_with_inode(fs, bits, ops, None)
    }

    fn maker_with_inode(fs: Arc<SimpleFs>, bits: u16, ops: C, inode: Option<u64>) -> DirMaker {
        let ops = Arc::new(ops);
        Arc::new(move |this| {
            Arc::new(Self {
                node: ProcNode::new(fs.clone(), NodeType::Directory, bits, inode),
                this,
                ops: ops.clone(),
            })
        })
    }
}

#[inherit_methods(from = "self.node")]
impl<C: ProcDirOps> NodeOps for ProcDirectory<C> {
    fn inode(&self) -> u64;
    fn metadata(&self) -> VfsResult<Metadata>;
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;
    fn filesystem(&self) -> &dyn FilesystemOps;
    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl<C: ProcDirOps> DirNodeOps for ProcDirectory<C> {
    fn lookup(&self, name: ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = name.as_str();
        self.ops
            .lookup_child(name, child_reference(&self.this, name)?)
    }

    fn is_cacheable(&self) -> bool {
        self.ops.is_cacheable()
    }

    fn is_cacheable_child(&self, name: &str) -> bool {
        self.ops.is_cacheable_child(name)
    }

    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        read_entries(&self.this, self.ops.children().into_iter(), cursor, sink)
    }

    fn open_directory_read_state(&self) -> VfsResult<Box<dyn DirectoryReadState>> {
        // A cursor is a name's numeric slot, not its index in a snapshot.
        // No snapshot or task reference is retained across reads or seeks.
        Ok(Box::new(()))
    }

    fn read_dir_with_state(
        &self,
        _state: &mut dyn DirectoryReadState,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.read_dir(cursor, sink)
    }

    fn directory_end_cursor(&self) -> VfsResult<DirectoryCursor> {
        Ok(DirectoryCursor::new(
            self.ops
                .children()
                .last()
                .map_or(FIRST_CHILD, |(cookie, _)| cookie + 1),
        ))
    }
}

fn numeric_children(
    numbers: impl Iterator<Item = u32>,
    base: u64,
) -> Vec<(u64, Cow<'static, str>)> {
    let mut names: Vec<_> = numbers
        .map(|number| (base + u64::from(number), Cow::Owned(number.to_string())))
        .collect();
    names.sort_unstable_by_key(|(cookie, _)| *cookie);
    names
}

fn parse_number(name: &str) -> VfsResult<u32> {
    if (name.starts_with('0') && name.len() > 1) || !name.as_bytes().iter().all(u8::is_ascii_digit)
    {
        return Err(VfsError::NotFound);
    }
    name.parse().map_err(|_| VfsError::NotFound)
}

struct ProcessTaskDir {
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    process: Weak<Process>,
    view: PidView,
}

impl ProcDirOps for ProcessTaskDir {
    fn children(&self) -> Vec<(u64, Cow<'_, str>)> {
        let Some(process) = self.process.upgrade() else {
            return Vec::new();
        };
        numeric_children(
            process.threads().into_iter().filter_map(|tid| {
                let identity = ROOT_PID_NS.lookup(tid.into())?;
                let task = identity.live_task()?;
                Arc::ptr_eq(&task.as_thread().proc_data.proc, &process)
                    .then(|| self.view.visible_number(&identity).map(PidNumber::get))
                    .flatten()
            }),
            FIRST_CHILD,
        )
    }

    fn lookup_child(&self, name: &str, reference: Reference) -> VfsResult<DirEntry> {
        let process = self.process.upgrade().ok_or(VfsError::NotFound)?;
        let tid = TidNumber::try_from(parse_number(name)?).map_err(|_| VfsError::NotFound)?;
        let identity = self
            .view
            .resolve_thread(tid)
            .map_err(|_| VfsError::NotFound)?;
        let task = identity.live_task().ok_or(VfsError::NotFound)?;
        if !Arc::ptr_eq(&task.as_thread().proc_data.proc, &process) {
            return Err(VfsError::NotFound);
        }
        thread_directory(
            self.fs.clone(),
            self.inodes.clone(),
            Some(&task),
            &process,
            ThreadDirectoryKind::Thread,
            self.view.clone(),
            reference,
        )
    }
}

/// Render status using the process owned by this exact task generation.
fn render_thread_status(task: &WeakUserTaskRef, view: &PidView) -> VfsResult<String> {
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

/// The /proc/[pid]/fd directory
struct ThreadFdDir {
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    task: WeakUserTaskRef,
    kind: ThreadDirectoryKind,
}

fn fd_children(task: &WeakUserTaskRef) -> Vec<(u64, Cow<'static, str>)> {
    let Ok(Some(task)) = upgrade_proc_task(task) else {
        return Vec::new();
    };
    let table = task.as_thread().clone_scope_item(&FD_TABLE);
    let fds: Vec<_> = table
        .read()
        .ids()
        .filter_map(|id| u32::try_from(id).ok())
        .collect();
    numeric_children(fds.into_iter(), FIRST_CHILD)
}

impl ProcDirOps for ThreadFdDir {
    fn children(&self) -> Vec<(u64, Cow<'_, str>)> {
        fd_children(&self.task)
    }

    fn lookup_child(&self, name: &str, reference: Reference) -> VfsResult<DirEntry> {
        magic_fd_entry(
            self.fs.clone(),
            &self.inodes,
            self.task,
            self.kind,
            parse_number(name)? as usize,
            reference,
        )
    }
}

/// The /proc/[pid]/fdinfo directory.
struct ThreadFdInfoDir {
    fs: Arc<SimpleFs>,
    task: WeakUserTaskRef,
}

impl ProcDirOps for ThreadFdInfoDir {
    fn children(&self) -> Vec<(u64, Cow<'_, str>)> {
        fd_children(&self.task)
    }

    fn lookup_child(&self, name: &str, reference: Reference) -> VfsResult<DirEntry> {
        let fs = self.fs.clone();
        let task = require_proc_task(&self.task)?;
        let fd = parse_number(name)? as usize;
        let fd_table = task.as_thread().clone_scope_item(&FD_TABLE);
        let pidfd = fd_table
            .read()
            .get(fd)
            .ok_or(VfsError::NotFound)?
            .inner
            .downcast_ref::<PidFd>()
            .map(PidFd::identity);
        // Linux exposes these fields for pidfds. systemd uses `Pid:` to recover
        // the child PID after pidfd_spawn(), with `NSpid:` as a namespace-aware
        // fallback. Other descriptor kinds still have an fdinfo entry, even
        // though StarryOS does not yet expose their type-specific fields.
        let cred = task.as_thread().cred();
        let owner = (cred.euid, cred.egid);
        let Some(identity) = pidfd else {
            let entry = make_entry(proc_file(fs, 0o400, || Ok(Vec::new())).into(), reference);
            set_mode(&entry, 0o400, owner)?;
            return Ok(entry);
        };

        let view = PidView::new(task.as_thread().active_pid_namespace());
        let file = proc_file(fs, 0o400, move || {
            // Linux pidfd_show_fdinfo reports the PID while PIDTYPE_PID is
            // attached, including a zombie that has not been reaped yet.
            let pids: Vec<i32> = if !identity.has_role::<Tid>() {
                vec![-1]
            } else {
                view.nspid_chain(&identity)
                    .map(|pids| pids.into_iter().map(|pid| pid.get() as i32).collect())
                    .unwrap_or_else(|| vec![0])
            };
            let pid = pids[0];
            let nspid = pids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            Ok(format!("Pid:\t{pid}\nNSpid:\t{nspid}\n").into_bytes())
        });
        let entry = make_entry(file.into(), reference);
        set_mode(&entry, 0o400, owner)?;
        Ok(entry)
    }
}

/// Namespace entries carry the namespace reference selected during lookup.
struct NsDir {
    fs: Arc<SimpleFs>,
    task: WeakUserTaskRef,
}

impl ProcDirOps for NsDir {
    fn children(&self) -> Vec<(u64, Cow<'_, str>)> {
        use strum::IntoEnumIterator;
        NamespaceEntry::iter()
            .enumerate()
            .map(|(index, entry)| (FIRST_CHILD + index as u64, Cow::Borrowed(entry.into())))
            .collect()
    }

    fn lookup_child(&self, name: &str, reference: Reference) -> VfsResult<DirEntry> {
        let kind = name
            .parse::<NamespaceEntry>()
            .map_err(|_| VfsError::NotFound)?;
        magic_entry(
            self.fs.clone(),
            self.task,
            MagicKind::Namespace(kind),
            reference,
        )
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ThreadDirectoryKind {
    Process,
    Thread,
}

struct ThreadDir {
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    task: Option<WeakUserTaskRef>,
    process: Weak<Process>,
    kind: ThreadDirectoryKind,
    view: PidView,
}

fn proc_directory_owner(task: Option<&UserTaskRef>, process: &Process) -> (u32, u32) {
    task.map(|task| task.as_thread().cred())
        .or_else(|| get_zombie_cred(process))
        .map_or((0, 0), |cred| (cred.euid, cred.egid))
}

fn thread_directory(
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    task: Option<&UserTaskRef>,
    process: &Arc<Process>,
    kind: ThreadDirectoryKind,
    view: PidView,
    reference: Reference,
) -> VfsResult<DirEntry> {
    let owner = proc_directory_owner(task, process);
    let (pid, inode_kind) = match kind {
        ThreadDirectoryKind::Process => (process.identity(), ProcInodeKind::Process),
        ThreadDirectoryKind::Thread => (
            task.ok_or(VfsError::NotFound)?.as_thread().pid_identity(),
            ProcInodeKind::Thread,
        ),
    };
    let inode = inodes.inode(&pid, inode_kind, None)?;
    let directory = ThreadDir {
        fs: fs.clone(),
        inodes,
        task: task.map(UserTaskRef::downgrade),
        process: Arc::downgrade(process),
        kind,
        view,
    };
    let entry = make_entry(
        ProcDirectory::maker_with_inode(fs, 0o555, directory, Some(inode)).into(),
        reference,
    );
    set_mode(&entry, 0o555, owner)?;
    Ok(entry)
}

fn render_thread_maps(task: &WeakUserTaskRef) -> VfsResult<String> {
    let mut output = String::new();

    let task = match upgrade_proc_task(task) {
        Ok(Some(task)) => task,
        Ok(None) => return Ok(output),
        Err(error) => return Err(error),
    };

    let aspace = task
        .as_thread()
        .proc_data
        .pin_aspace()
        .map_err(VfsError::from)?;
    let mm = aspace.lock();

    for area in mm.vma_inspection_records().map_err(VfsError::from)? {
        let start = area.start();
        let end = area.end();
        let bi = area.file_info().clone();
        let MappingFileInfo {
            path,
            offset: file_offset,
            inode,
            dev,
            shared: is_shared,
        } = bi;

        let flag_end = if is_shared { 's' } else { 'p' };
        let flags = area.reported_flags();
        let perms = {
            let r = if flags.contains(MappingFlags::READ) {
                'r'
            } else {
                '-'
            };
            let w = if flags.contains(MappingFlags::WRITE) {
                'w'
            } else {
                '-'
            };
            let x = if flags.contains(MappingFlags::EXECUTE) {
                'x'
            } else {
                '-'
            };
            format!("{}{}{}{}", r, w, x, flag_end)
        };
        const ADDR_HEX_WIDTH: usize = core::mem::size_of::<usize>() * 2;
        const MAPS_COL_WIDTH: usize = 25 + core::mem::size_of::<usize>() * 6 - 1;
        let mut writer = SeqWriter::new(&mut output);

        let dev = dev.map(DeviceId).map(|dev| (dev.major(), dev.minor()));

        write!(
            &mut writer,
            "{:0width$x}-{:0width$x} {} {:08x} {:02x}:{:02x} {}",
            start.as_usize(),
            end.as_usize(),
            perms,
            file_offset.unwrap_or(0),
            dev.map(|(major, _)| major).unwrap_or(0),
            dev.map(|(_, minor)| minor).unwrap_or(0),
            inode.unwrap_or(0),
            width = ADDR_HEX_WIDTH,
        )
        .map_err(|_| VfsError::InvalidInput)?;
        writer.pad_to(MAPS_COL_WIDTH)?;
        if !path.is_empty() {
            writer.write_str(&path)?;
        }
        writer.newline()?;
    }

    Ok(output)
}

/// Render `/proc/[pid]/statm` (process memory in pages).
///
/// Fields (Linux order): `size resident shared text lib data dirty`.
/// psutil's `Process.memory_info()` parses the first 7 ints and computes
/// `memory_percent` from them; the file MUST exist and be parseable, or
/// psutil raises an *uncaught* `FileNotFoundError` (only NoSuchProcess /
/// AccessDenied / ZombieProcess / NotImplementedError are swallowed by
/// `Process.as_dict()`), crashing any `process_iter` (glances / top-likes).
///
/// `size` (VSS) is summed exactly from the mapped areas. `resident` (RSS) comes
/// from incremental address-space counters. `shared` is resident file + shmem
/// pages (Linux `MM_FILEPAGES + MM_SHMEMPAGES`), not VSS or mapcount. `lib`/
/// `dirty` are 0 (Linux also reports 0 for `lib`/`dirty` since 2.6); `text` and
/// `data` are derived from the areas' executable / writable flags.
fn render_thread_statm(task: &WeakUserTaskRef) -> VfsResult<String> {
    let Some(task) = upgrade_proc_task(task)? else {
        return Ok("0 0 0 0 0 0 0\n".into());
    };
    let proc_data = &task.as_thread().proc_data;
    let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
    let mm = aspace.lock();
    Ok(ProcessMemStats::collect(&mm)
        .map_err(VfsError::from)?
        .format_statm())
}

fn render_thread_stat(task: &WeakUserTaskRef, view: &PidView) -> VfsResult<Vec<u8>> {
    let task = require_proc_task(task)?;
    let proc_data = &task.as_thread().proc_data;
    let mut stat = TaskStat::from_thread(&task)?;
    let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
    let mm = aspace.lock();
    let mem = ProcessMemStats::collect(&mm).map_err(VfsError::from)?;
    stat.vsize = mem.vsize_bytes();
    stat.rss = mem.rss_pages();
    stat.start_code = mem.start_code;
    stat.end_code = mem.end_code;
    stat.start_stack = mem.start_stack;
    let (start_data, end_data) = mm.executable_data_bounds();
    stat.start_data = start_data as u64;
    stat.end_data = end_data as u64;
    stat.start_brk = mm.heap_start() as u64;
    let thread = task.as_thread();
    stat.pid = view
        .visible_number(&thread.pid_identity())
        .ok_or(VfsError::NotFound)?
        .get();
    stat.ppid = proc_data
        .proc
        .parent()
        .and_then(|parent| view.visible_number(&parent.identity()))
        .map_or(0, PidNumber::get);
    let group = proc_data.proc.group();
    stat.pgrp = view
        .visible_number(&group.identity())
        .ok_or(VfsError::NotFound)?
        .get();
    stat.session = view
        .visible_number(&group.session().identity())
        .ok_or(VfsError::NotFound)?
        .get();
    Ok(format!("{stat}").into_bytes())
}

fn render_thread_auxv(task: &UserTaskRef) -> Vec<u8> {
    let mut entries = task.as_thread().proc_data.auxv().to_vec();
    entries.push(AuxEntry::new(AuxType::NULL, 0));
    let mut bytes = Vec::with_capacity(entries.len() * size_of::<AuxEntry>());
    for entry in entries {
        bytes.extend_from_slice(entry.as_bytes());
    }
    bytes
}

struct ProcMemFile {
    task: WeakUserTaskRef,
}

impl ProcMemFile {
    fn check_access(proc_data: &Arc<ProcessData>) -> VfsResult<()> {
        let current_task = current_user_task();
        let current_proc = &current_task.as_thread().proc_data;
        if Arc::ptr_eq(current_proc, proc_data) {
            return Ok(());
        }

        let is_tracer = (proc_data.is_ptrace_traceme() || proc_data.is_ptrace_attached())
            && proc_data
                .ptrace_tracer_identity()
                .is_some_and(|tracer| Arc::ptr_eq(&tracer, &current_proc.identity()))
            && proc_data.ptrace_stop_signo().is_some();
        if is_tracer {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }

    fn populate_remote_range(
        proc_data: &ProcessData,
        addr: usize,
        len: usize,
        flags: MappingFlags,
    ) -> VfsResult<()> {
        if len == 0 {
            return Ok(());
        }
        let start = VirtAddr::from_usize(addr);
        let end = VirtAddr::from_usize(addr.checked_add(len).ok_or(VfsError::BadAddress)?);
        let page_start = start.align_down_4k();
        let page_end = end.align_up_4k();
        let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
        let mut aspace = aspace.lock();
        Ok(aspace.populate_area(page_start, page_end - page_start, flags)?)
    }
}

impl DirectRwFsFileOps for ProcMemFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let task = require_proc_task(&self.task)?;
        let proc_data = &task.as_thread().proc_data;
        Self::check_access(proc_data)?;
        if buf.is_empty() {
            return Ok(0);
        }
        let addr = usize::try_from(offset).map_err(|_| VfsError::BadAddress)?;
        Self::populate_remote_range(proc_data, addr, buf.len(), MappingFlags::READ)?;
        let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
        let aspace = aspace.lock();
        aspace.read(VirtAddr::from_usize(addr), buf)?;
        Ok(buf.len())
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        let task = require_proc_task(&self.task)?;
        let proc_data = &task.as_thread().proc_data;
        Self::check_access(proc_data)?;
        if buf.is_empty() {
            return Ok(0);
        }
        let addr = usize::try_from(offset).map_err(|_| VfsError::BadAddress)?;
        Self::populate_remote_range(proc_data, addr, buf.len(), MappingFlags::WRITE)?;
        let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
        let mut aspace = aspace.lock();
        aspace.write(VirtAddr::from_usize(addr), buf)?;
        drop(aspace);
        ax_cpu::cache::flush_icache_all();
        Ok(buf.len())
    }
}

#[derive(Clone, Copy, strum::EnumIter, strum::EnumString, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
enum ThreadEntry {
    Stat,
    Statm,
    Status,
    OomScoreAdj,
    Maps,
    Mem,
    Auxv,
    Mounts,
    Mountinfo,
    Cmdline,
    Comm,
    Exe,
    Environ,
    Root,
    Cwd,
    Fd,
    Fdinfo,
    UidMap,
    GidMap,
    Setgroups,
    Cgroup,
    Ns,
}

impl ThreadEntry {
    fn mode(self) -> u16 {
        match self {
            Self::Environ | Self::Auxv => 0o400,
            Self::Mem => 0o600,
            Self::Comm | Self::OomScoreAdj | Self::UidMap | Self::GidMap | Self::Setgroups => 0o644,
            Self::Fd | Self::Fdinfo => 0o500,
            Self::Ns => 0o511,
            Self::Exe | Self::Root | Self::Cwd => 0o777,
            Self::Stat
            | Self::Statm
            | Self::Status
            | Self::Maps
            | Self::Mounts
            | Self::Mountinfo
            | Self::Cmdline
            | Self::Cgroup => 0o444,
        }
    }
}

/// The TGID table has the group-only `task` entry followed by the TID table.
const TASK_ENTRY: &str = "task";

impl ProcDirOps for ThreadDir {
    fn children(&self) -> Vec<(u64, Cow<'_, str>)> {
        use strum::IntoEnumIterator;
        let group = matches!(self.kind, ThreadDirectoryKind::Process);
        group
            .then_some(TASK_ENTRY)
            .into_iter()
            .chain(ThreadEntry::iter().map(Into::into))
            .enumerate()
            .map(|(index, name)| (FIRST_CHILD + index as u64, Cow::Borrowed(name)))
            .collect()
    }

    fn lookup_child(&self, name: &str, reference: Reference) -> VfsResult<DirEntry> {
        let fs = self.fs.clone();
        if matches!(self.kind, ThreadDirectoryKind::Process) && name == TASK_ENTRY {
            let process = self.process.upgrade().ok_or(VfsError::NotFound)?;
            let pid = process.identity();
            let owner = proc_directory_owner(pid.live_task().as_ref(), &process);
            let inode = self
                .inodes
                .inode(&pid, ProcInodeKind::TaskDirectory, None)?;
            let entry = make_entry(
                ProcDirectory::maker_with_inode(
                    fs.clone(),
                    0o555,
                    ProcessTaskDir {
                        fs,
                        inodes: self.inodes.clone(),
                        process: self.process.clone(),
                        view: self.view.clone(),
                    },
                    Some(inode),
                )
                .into(),
                reference,
            );
            set_mode(&entry, 0o555, owner)?;
            return Ok(entry);
        }
        let task_ref = self.task.ok_or(VfsError::NotFound)?;
        let task = require_proc_task(&task_ref)?;
        let cred = task.as_thread().cred();
        let owner = (cred.euid, cred.egid);
        let entry = name
            .parse::<ThreadEntry>()
            .map_err(|_| VfsError::NotFound)?;
        let bits = entry.mode();
        let ops = match entry {
            ThreadEntry::Stat => {
                let view = self.view.clone();
                SimpleFile::new_regular(fs, move || render_thread_stat(&task_ref, &view)).into()
            }
            ThreadEntry::Statm => {
                SimpleFile::new_regular(fs, move || render_thread_statm(&task_ref)).into()
            }
            ThreadEntry::Status => {
                let view = self.view.clone();
                SimpleFile::new_regular(fs, move || render_thread_status(&task_ref, &view)).into()
            }
            ThreadEntry::OomScoreAdj => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => Ok(Some(
                        require_proc_task(&task_ref)?
                            .as_thread()
                            .oom_score_adj()
                            .to_string()
                            .into_bytes(),
                    )),
                    SimpleFileOperation::Write(data) => {
                        if !data.is_empty() {
                            let value = str::from_utf8(data)
                                .ok()
                                .and_then(|it| it.trim_ascii_end().parse::<i32>().ok())
                                .filter(|value| (-1000..=1000).contains(value))
                                .ok_or(VfsError::InvalidInput)?;
                            require_proc_task(&task_ref)?
                                .as_thread()
                                .set_oom_score_adj(value);
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::Maps => {
                let seq = SeqObject::new(move || render_thread_maps(&task_ref));
                SpecialFsFile::new_regular_with_perm(fs.clone(), seq, mode(bits)).into()
            }
            ThreadEntry::Mem => {
                SpecialFsFile::new_regular_with_perm(fs, ProcMemFile { task: task_ref }, mode(bits))
                    .into()
            }
            ThreadEntry::Auxv => SimpleFile::new_regular(fs, move || {
                Ok(render_thread_auxv(&require_proc_task(&task_ref)?))
            })
            .into(),
            ThreadEntry::Mounts => {
                mount_table_node(fs, Some(task_ref), MountTableFormat::Mounts).into()
            }
            ThreadEntry::Mountinfo => {
                mount_table_node(fs, Some(task_ref), MountTableFormat::MountInfo).into()
            }
            ThreadEntry::Cmdline => SimpleFile::new_regular(fs, move || {
                let task = require_proc_task(&task_ref)?;
                let cmdline = task.as_thread().proc_data.cmdline();
                let mut buf = Vec::new();
                for arg in cmdline.iter() {
                    buf.extend_from_slice(arg.as_bytes());
                    buf.push(0);
                }
                Ok(buf)
            })
            .into(),
            ThreadEntry::Comm => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        // `/proc/<pid>/comm` must return only the name plus one
                        // trailing newline, with no NUL padding: musl's
                        // pthread_getname_np() reads the file into a 16-byte buffer
                        // and strips just the final byte, so any padding would leave
                        // the newline inside the read-back name and break Envoy's
                        // thread setName() round-trip assertion.
                        let task = require_proc_task(&task_ref)?;
                        let name = task.name();
                        let copy_len = name.len().min(15);
                        let mut bytes = Vec::with_capacity(copy_len + 1);
                        bytes.extend_from_slice(&name.as_bytes()[..copy_len]);
                        bytes.push(b'\n');
                        Ok(Some(bytes))
                    }
                    SimpleFileOperation::Write(data) => {
                        if !data.is_empty() {
                            let mut input = [0; 16];
                            let copy_len = data.len().min(15);
                            input[..copy_len].copy_from_slice(&data[..copy_len]);
                            require_proc_task(&task_ref)?.set_name(
                                CStr::from_bytes_until_nul(&input)
                                    .map_err(|_| VfsError::InvalidInput)?
                                    .to_str()
                                    .map_err(|_| VfsError::InvalidInput)?,
                            );
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::Exe => return magic_entry(fs, task_ref, MagicKind::Exe, reference),
            ThreadEntry::Environ => SimpleFile::new_regular(fs, move || {
                let task = require_proc_task(&task_ref)?;
                let envp = task.as_thread().proc_data.envp();
                let mut buf = Vec::new();
                for env in envp.iter() {
                    buf.extend_from_slice(env.as_bytes());
                    buf.push(0);
                }
                Ok(buf)
            })
            .into(),
            ThreadEntry::Root => return magic_entry(fs, task_ref, MagicKind::Root, reference),
            ThreadEntry::Cwd => return magic_entry(fs, task_ref, MagicKind::Cwd, reference),
            ThreadEntry::Fd => ProcDirectory::maker(
                fs.clone(),
                bits,
                ThreadFdDir {
                    fs,
                    inodes: self.inodes.clone(),
                    task: task_ref,
                    kind: self.kind,
                },
            )
            .into(),
            ThreadEntry::Fdinfo => {
                ProcDirectory::maker(fs.clone(), bits, ThreadFdInfoDir { fs, task: task_ref })
                    .into()
            }
            ThreadEntry::UidMap => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        let task = require_proc_task(&task_ref)?;
                        let thr = task.as_thread();
                        let cred = thr.cred();
                        let content = if thr.uid_map_written() || cred.euid != 65534 {
                            format!("         0  {:>10} 4294967295\n", cred.uid)
                        } else {
                            "\n".to_string()
                        };
                        Ok(Some(content.into_bytes()))
                    }
                    SimpleFileOperation::Write(data) => {
                        let input =
                            core::str::from_utf8(data).map_err(|_| VfsError::InvalidInput)?;
                        // Linux uid_map format: <lower_uid> <upper_uid> <count>
                        // Maps UIDs in the parent namespace (lower_uid..lower_uid+count)
                        // to UIDs in this namespace (upper_uid..upper_uid+count).
                        //
                        // StarryOS simplified semantics: we do not maintain namespace
                        // UID mappings; instead we directly set the thread's credentials
                        // to the upper_uid value (the UID this namespace wants to see).
                        // For the common `0 0 1` case (map root to root) this is correct.
                        // For non-trivial mappings this is an intentional simplification
                        // — StarryOS does not implement full user namespacing.
                        let parts: Vec<&str> = input.split_whitespace().collect();
                        if parts.len() >= 3 {
                            let _mapped: u32 =
                                parts[0].parse().map_err(|_| VfsError::InvalidInput)?;
                            let orig: u32 = parts[1].parse().map_err(|_| VfsError::InvalidInput)?;
                            let count: u32 =
                                parts[2].parse().map_err(|_| VfsError::InvalidInput)?;
                            if !may_map_id(orig, count, |cred| cred.euid, Cred::has_cap_setuid) {
                                return Err(VfsError::OperationNotPermitted);
                            }
                            let task = require_proc_task(&task_ref)?;
                            let thr = task.as_thread();
                            let mut cred = (*thr.cred()).clone();
                            cred.uid = orig;
                            cred.euid = orig;
                            cred.suid = orig;
                            cred.fsuid = orig;
                            if orig == 0 {
                                let mask = Cred::cap_mask();
                                cred.cap_permitted = mask;
                                cred.cap_effective = mask;
                                cred.cap_bounding = mask;
                            } else {
                                cred.cap_permitted = 0;
                                cred.cap_effective = 0;
                                cred.cap_ambient = 0;
                            }
                            cred.sanitize_capabilities();
                            Thread::set_cred(thr, cred);
                            thr.set_uid_map_written(true);
                            // Mark the user namespace as UID-mapped so
                            // getuid/geteuid/getresuid return the mapped
                            // value instead of 65534 (nobody).
                            let proc_data = &thr.proc_data;
                            let update = proc_data.namespace_update();
                            let nsproxy = update.snapshot();
                            nsproxy.user_ns.lock_irqsave().uid_mapped = true;
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::GidMap => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        let task = require_proc_task(&task_ref)?;
                        let thr = task.as_thread();
                        let cred = thr.cred();
                        let content = if thr.gid_map_written() || cred.egid != 65534 {
                            format!("         0  {:>10} 4294967295\n", cred.gid)
                        } else {
                            "\n".to_string()
                        };
                        Ok(Some(content.into_bytes()))
                    }
                    SimpleFileOperation::Write(data) => {
                        let input =
                            core::str::from_utf8(data).map_err(|_| VfsError::InvalidInput)?;
                        // Linux gid_map format: <lower_gid> <upper_gid> <count>
                        // Same simplified semantics as uid_map above.
                        //
                        // StarryOS does not maintain namespace GID mappings;
                        // it directly sets the thread's credentials to upper_gid.
                        let parts: Vec<&str> = input.split_whitespace().collect();
                        if parts.len() >= 3 {
                            let _mapped: u32 =
                                parts[0].parse().map_err(|_| VfsError::InvalidInput)?;
                            let orig: u32 = parts[1].parse().map_err(|_| VfsError::InvalidInput)?;
                            let count: u32 =
                                parts[2].parse().map_err(|_| VfsError::InvalidInput)?;
                            if !may_map_id(orig, count, |cred| cred.egid, Cred::has_cap_setgid) {
                                return Err(VfsError::OperationNotPermitted);
                            }
                            let task = require_proc_task(&task_ref)?;
                            let thr = task.as_thread();
                            let mut cred = (*thr.cred()).clone();
                            cred.gid = orig;
                            cred.egid = orig;
                            cred.sgid = orig;
                            cred.fsgid = orig;
                            cred.sanitize_capabilities();
                            Thread::set_cred(thr, cred);
                            thr.set_gid_map_written(true);
                            let proc_data = &thr.proc_data;
                            let update = proc_data.namespace_update();
                            let nsproxy = update.snapshot();
                            nsproxy.user_ns.lock_irqsave().gid_mapped = true;
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::Setgroups => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        let task = require_proc_task(&task_ref)?;
                        let thr = task.as_thread();
                        let content = if thr.setgroups_deny() {
                            "deny\n"
                        } else {
                            "allow\n"
                        };
                        Ok(Some(content.as_bytes().to_vec()))
                    }
                    SimpleFileOperation::Write(data) => {
                        let input = core::str::from_utf8(data)
                            .map_err(|_| VfsError::InvalidInput)?
                            .trim();
                        if input == "deny" {
                            require_proc_task(&task_ref)?
                                .as_thread()
                                .set_setgroups_deny(true);
                        } else if input == "allow" {
                            require_proc_task(&task_ref)?
                                .as_thread()
                                .set_setgroups_deny(false);
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::Cgroup => SimpleFile::new_regular(fs, move || {
                let reader = current_user_task();
                let reader_cgroup_ns = reader
                    .as_thread()
                    .proc_data
                    .namespace_snapshot()
                    .cgroup_ns
                    .clone();
                let reader_root = reader_cgroup_ns.lock().root();
                let task = require_proc_task(&task_ref)?;
                let target_membership = task.as_thread().proc_data.cgroup_node();
                let path = crate::cgroup::relative_path(&reader_root, &target_membership);
                Ok(format!("0::{path}\n"))
            })
            .into(),
            ThreadEntry::Ns => {
                ProcDirectory::maker(fs.clone(), bits, NsDir { fs, task: task_ref }).into()
            }
        };
        let entry = make_entry(ops, reference);
        set_mode(&entry, bits, owner)?;
        Ok(entry)
    }
}

struct ProcRootDir {
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    static_nodes: DirSchema,
    observer: PidNamespaceRef,
    view: PidView,
}

impl ProcDirOps for ProcRootDir {
    fn children(&self) -> Vec<(u64, Cow<'_, str>)> {
        let mut names: Vec<_> = self
            .static_nodes
            .child_names()
            .enumerate()
            .map(|(index, name)| (FIRST_CHILD + index as u64, name))
            .collect();
        let base = FIRST_CHILD + names.len() as u64;
        names.extend(numeric_children(
            self.observer
                .published_members()
                .into_iter()
                .filter(|identity| identity.has_role::<Tgid>() && identity.public_process().is_ok())
                .filter_map(|identity| self.view.visible_number(&identity).map(PidNumber::get)),
            base,
        ));
        names
    }

    fn lookup_child(&self, name: &str, reference: Reference) -> VfsResult<DirEntry> {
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
        if identity.has_role::<Tgid>() {
            let process = identity.public_process().map_err(|_| VfsError::NotFound)?;
            return thread_directory(
                self.fs.clone(),
                self.inodes.clone(),
                identity.live_task().as_ref(),
                &process,
                ThreadDirectoryKind::Process,
                self.view.clone(),
                reference,
            );
        }
        if !identity.has_role::<Tid>() {
            return Err(VfsError::NotFound);
        }
        let task = identity.live_task().ok_or(VfsError::NotFound)?;
        thread_directory(
            self.fs.clone(),
            self.inodes.clone(),
            Some(&task),
            &task.as_thread().proc_data.proc,
            ThreadDirectoryKind::Thread,
            self.view.clone(),
            reference,
        )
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

#[cfg(axtest_coverage)]
fn print_starry_test_coverage(arguments: core::fmt::Arguments<'_>) {
    ax_print!("{arguments}");
}

#[cfg(axtest_coverage)]
fn dump_starry_test_coverage() {
    axtest::set_printer(print_starry_test_coverage);
    axtest::dump_coverage();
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

const SYSCTL_KERNEL: &[SysctlEntry] = &[
    sysctl_entry!("pid_max", |fs| unsupported_limit_sysctl_file(fs, "32768\n")),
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

const SYSCTL_NET: &[SysctlEntry] = &[sysctl_entry!("core", |fs| sysctl_dir(fs, SYSCTL_NET_CORE))];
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

fn builder(fs: Arc<SimpleFs>, observer: PidNamespaceRef) -> DirMaker {
    let view = PidView::new(observer.clone());
    let mut root = DirSchema::new();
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
            for filesystem in ax_fs_ng::filesystem_domain().filesystem_types().list() {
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

    root.add("sys", sysctl_dir(&fs, SYSCTL_ROOT));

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
        let seq_obj = SeqObject::new(|| Ok(ALL_SYMS.as_str()));
        SpecialFsFile::new_regular_with_perm(
            fs.clone(),
            seq_obj,
            NodePermission::from_bits_truncate(0o444),
        )
    });

    ProcDirectory::maker(
        fs.clone(),
        0o555,
        ProcRootDir {
            fs,
            inodes: Arc::new(ProcInodes::new()),
            static_nodes: root,
            observer,
            view,
        },
    )
}

pub struct SeqWriter<W: core::fmt::Write> {
    inner: W,
    col: usize,
}

impl<W: core::fmt::Write> SeqWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner, col: 0 }
    }
}

impl<W: core::fmt::Write> SeqWriter<W> {
    fn write_str(&mut self, s: &str) -> VfsResult<()> {
        self.col += s.len();
        self.inner.write_str(s).map_err(|_| VfsError::Io)?;
        Ok(())
    }

    #[allow(unused)]
    fn write_char(&mut self, c: char) -> VfsResult<()> {
        self.col += c.len_utf8();
        self.inner.write_char(c).map_err(|_| VfsError::Io)?;
        Ok(())
    }

    fn pad_to(&mut self, target: usize) -> VfsResult<()> {
        if self.col < target {
            let pad = target - self.col;
            for _ in 0..pad {
                self.inner.write_char(' ').map_err(|_| VfsError::Io)?;
            }
            self.col = target;
        }
        Ok(())
    }

    fn newline(&mut self) -> VfsResult<()> {
        self.inner.write_char('\n').map_err(|_| VfsError::Io)?;
        self.col = 0;
        Ok(())
    }
}

impl<W: core::fmt::Write> core::fmt::Write for SeqWriter<W> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.write_str(s).map_err(|_| core::fmt::Error)
    }
}

#[cfg(all(test, axtest))]
fn proc_mountinfo_lines_match_linux_layout() -> bool {
    let ctx_arc = ax_fs_ng::vfs::current_fs_context();
    let ctx = ctx_arc.lock();
    let text =
        crate::pseudofs::proc_mountinfo::render_mountinfo(ctx.mount_namespace(), ctx.root_dir());
    !text.is_empty()
        && text.lines().any(|line| line.contains(" / / "))
        && text.lines().all(|line| {
            let Some((pre_separator, post_separator)) = line.split_once(" - ") else {
                return false;
            };
            pre_separator.split_whitespace().count() >= 6
                && post_separator.split_whitespace().count() >= 3
        })
}

#[cfg(all(test, axtest))]
mod tests {
    #[axtest::axtest]
    fn diskstats_row_preserves_linux_columns_and_truncates_milliseconds() {
        let identity = ax_fs_ng::root::RootBlockIdentity {
            name: "sample0".into(),
            major: 253,
            minor: 7,
        };
        let stats = ax_block::BlockIoStats {
            reads: 11,
            sectors_read: 17,
            read_ns: 999_999,
            writes: 23,
            sectors_written: 29,
            write_ns: 1_999_999,
            flushes: 31,
            flush_ns: 5_999_999,
            failed_requests: 37,
            inflight: 3,
            busy_ns: 8_000_000,
            weighted_ns: 13_999_999,
        };
        // Linux v6.12 block/genhd.c: diskstats_show. Keep identity, all 17
        // counters, unsupported merge/discard slots, and the final newline.
        // Distinct times include a sub-millisecond value and fractional parts.
        assert_eq!(
            super::render_diskstats_row(&identity, &stats),
            "253 7 sample0 11 0 17 0 23 0 29 1 3 8 13 0 0 0 0 31 5\n"
        );
    }

    #[axtest::axtest]
    fn proc_mountinfo_lines_match_linux_layout() {
        assert!(super::proc_mountinfo_lines_match_linux_layout());
    }
}
