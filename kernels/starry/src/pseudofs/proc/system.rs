//! System-wide proc reports for memory, CPUs, networking and devices.

use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::{fmt::Write, sync::atomic::Ordering};

use ax_plat::mem::{MemRegionFlags, PhysMemRegion};
use ax_std::os::arceos::task::thread::ThreadState;
use ax_time::{monotonic_time, wall_time};
use axfs_ng_vfs::{OpenAccess, VfsError, VfsResult};

use crate::{
    namespace::NetNamespaceView,
    pseudofs::DirectRwFsFileOps,
    sync::Mutex,
    task::{tasks, try_current_user_task},
};

pub(super) struct ProcIomemFile {
    show_addresses: bool,
    snapshot: Mutex<Option<Vec<u8>>>,
}

impl ProcIomemFile {
    pub(super) fn new() -> Self {
        Self {
            show_addresses: false,
            snapshot: Mutex::new(None),
        }
    }
}

impl DirectRwFsFileOps for ProcIomemFile {
    fn open(&self, _access: OpenAccess) -> VfsResult<Option<Self>> {
        // Match Linux kernel/resource.c r_show():
        // `file_ns_capable(m->file, &init_user_ns, CAP_SYS_ADMIN)` evaluates the
        // opener's credentials against the initial user namespace.
        let show_addresses = try_current_user_task()
            .map_err(|_| VfsError::BadState)?
            .is_some_and(|task| task.as_thread().cred().has_cap_sys_admin());
        Ok(Some(Self {
            show_addresses,
            snapshot: Mutex::new(None),
        }))
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let mut snapshot = self.snapshot.lock();
        if snapshot.is_none() || offset == 0 {
            let content = render_iomem(self.show_addresses);
            *snapshot = Some(content.into_bytes());
        }
        let data = snapshot.as_ref().unwrap();
        if offset >= data.len() as u64 {
            return Ok(0);
        }
        let remaining = &data[offset as usize..];
        let read = remaining.len().min(buf.len());
        buf[..read].copy_from_slice(&remaining[..read]);
        Ok(read)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        // Linux pde_write returns EIO for an open writer without a proc_write callback.
        Err(VfsError::Io)
    }
}

pub(super) fn render_iomem(show_addresses: bool) -> String {
    render_iomem_from_regions(ax_plat::mem::phys_memory_regions(), show_addresses)
}

pub(super) fn render_iomem_from_regions(regions: &[PhysMemRegion], show_addresses: bool) -> String {
    let mut output = String::new();
    for region in regions {
        if region.size == 0 {
            continue;
        }
        let start = region.paddr.as_usize() as u64;
        let Some(end) = start.checked_add((region.size - 1) as u64) else {
            continue;
        };
        let label = iomem_region_label(region);
        let (disp_start, disp_end) = if show_addresses { (start, end) } else { (0, 0) };
        // Match Linux kernel/resource.c r_show() width=8 (`%08llx-%08llx : %s\n`).
        let _ = writeln!(output, "{disp_start:08x}-{disp_end:08x} : {label}");
    }
    output
}

fn iomem_region_label(region: &PhysMemRegion) -> &'static str {
    if region.flags.contains(MemRegionFlags::FREE)
        && !region
            .flags
            .intersects(MemRegionFlags::DEVICE | MemRegionFlags::NO_MAP)
    {
        "System RAM"
    } else if !region.name.is_empty() {
        region.name
    } else if region.flags.contains(MemRegionFlags::DEVICE) {
        "mmio"
    } else {
        "reserved"
    }
}

pub(super) fn render_meminfo() -> String {
    let total = ax_plat::mem::total_ram_size();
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

pub(super) fn render_vmstat() -> String {
    // /proc/vmstat — system-wide virtual-memory statistics (Linux mm/vmstat.c layout: one
    // `name value` pair per line). Only the counters Starry genuinely maintains are emitted, with
    // real values (no fabricated fields):
    //   nr_free_pages — current free page count (RAM minus allocator usage), a live gauge.
    //   pgfault       — cumulative page faults serviced by the demand-paging handler (mm/access.rs).
    // node_exporter's vmstat collector reads this file; its default field filter matches `pgfault`,
    // so the counter surfaces as node_vmstat_pgfault. Both values move with real workload, unlike a
    // static stub.
    let total = ax_plat::mem::total_ram_size();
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

pub(super) fn render_cpuinfo() -> String {
    let cpu_count = ax_percpu::cpu_num();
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
pub(super) fn read_dt_root_property(name: &str) -> Option<Vec<u8>> {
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

pub(super) fn render_stat() -> VfsResult<String> {
    let up = monotonic_time();
    let cpu_count = ax_percpu::cpu_num() as u64;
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

pub(super) fn render_proc_net_arp(network: &NetNamespaceView) -> String {
    let mut entries = network.runtime().arp_entries();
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

pub(super) fn render_proc_net_dev(network: &NetNamespaceView) -> String {
    let stats = network.runtime().net_dev_stats();
    render_proc_net_dev_from_stats(&stats)
}

fn render_proc_net_dev_from_stats(stats: &[ax_net_runtime::NetDevStats]) -> String {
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

pub(super) fn render_proc_net_snmp(network: &NetNamespaceView) -> String {
    let stats = network.runtime().snmp_stats();
    // Linux net/ipv4/proc.c prints the named legacy ICMP counters in
    // protocol order, then nonzero message types in numeric order.
    const ICMP: [(&str, u16); 11] = [
        ("DestUnreachs", 3),
        ("TimeExcds", 11),
        ("ParmProbs", 12),
        ("SrcQuenchs", 4),
        ("Redirects", 5),
        ("Echos", 8),
        ("EchoReps", 0),
        ("Timestamps", 13),
        ("TimestampReps", 14),
        ("AddrMasks", 17),
        ("AddrMaskReps", 18),
    ];
    let mut buf = String::from(
        "Ip: Forwarding DefaultTTL InReceives InHdrErrors InAddrErrors ForwDatagrams \
         InUnknownProtos InDiscards InDelivers OutRequests OutDiscards OutNoRoutes ReasmTimeout \
         ReasmReqds ReasmOKs ReasmFails FragOKs FragFails FragCreates OutTransmits\n",
    );
    // This host does not forward IP packets. RFC 1213 encodes disabled as 2.
    writeln!(
        buf,
        "Ip: 2 64 {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
        stats.ip_in_receives,
        stats.ip_in_hdr_errors,
        stats.ip_in_addr_errors,
        stats.ip_forw_datagrams,
        stats.ip_in_unknown_protos,
        stats.ip_in_discards,
        stats.ip_in_delivers,
        stats.ip_out_requests,
        stats.ip_out_discards,
        stats.ip_out_no_routes,
        stats.ip_reasm_timeout,
        stats.ip_reasm_reqds,
        stats.ip_reasm_oks,
        stats.ip_reasm_fails,
        stats.ip_frag_oks,
        stats.ip_frag_fails,
        stats.ip_frag_creates,
        stats.ip_out_transmits
    )
    .expect("write to String cannot fail");
    buf.push_str("Icmp: InMsgs InErrors InCsumErrors");
    for (name, _) in ICMP {
        write!(buf, " In{name}").unwrap();
    }
    buf.push_str(" OutMsgs OutErrors OutRateLimitGlobal OutRateLimitHost");
    for (name, _) in ICMP {
        write!(buf, " Out{name}").unwrap();
    }
    write!(
        buf,
        "\nIcmp: {} {} {}",
        stats.icmp_in_msgs, stats.icmp_in_errors, stats.icmp_in_csum_errors
    )
    .unwrap();
    for (_, kind) in ICMP {
        write!(
            buf,
            " {}",
            stats.icmp_types.get(&kind).copied().unwrap_or(0)
        )
        .unwrap();
    }
    write!(
        buf,
        " {} {} {} {}",
        stats.icmp_out_msgs,
        stats.icmp_out_errors,
        stats.icmp_out_rate_limit_global,
        stats.icmp_out_rate_limit_host
    )
    .unwrap();
    for (_, kind) in ICMP {
        write!(
            buf,
            " {}",
            stats.icmp_types.get(&(kind | 256)).copied().unwrap_or(0)
        )
        .unwrap();
    }
    buf.push('\n');
    let mut types = stats
        .icmp_types
        .into_iter()
        .filter(|(_, value)| *value != 0)
        .peekable();
    while types.peek().is_some() {
        buf.push_str("IcmpMsg:");
        let mut values = [0; 16];
        for value in &mut values {
            let Some((key, count)) = types.next() else {
                break;
            };
            *value = count;
            let direction = if key < 256 { "In" } else { "Out" };
            write!(buf, " {direction}Type{}", key & 255).unwrap();
        }
        buf.push_str("\nIcmpMsg:");
        for count in values.into_iter().take_while(|&n| n != 0) {
            write!(buf, " {count}").unwrap();
        }
        buf.push('\n');
    }
    writeln!(
        buf,
        "Tcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails \
         EstabResets CurrEstab InSegs OutSegs RetransSegs InErrs OutRsts InCsumErrors"
    )
    .expect("write to String cannot fail");
    writeln!(
        buf,
        "Tcp: 1 200 120000 -1 {} {} {} {} {} {} {} {} {} {} {}",
        stats.tcp_active_opens,
        stats.tcp_passive_opens,
        stats.tcp_attempt_fails,
        stats.tcp_estab_resets,
        stats.tcp_curr_estab,
        stats.tcp_in_segs,
        stats.tcp_out_segs,
        stats.tcp_retrans_segs,
        stats.tcp_in_errs,
        stats.tcp_out_rsts,
        stats.tcp_in_csum_errors,
    )
    .expect("write to String cannot fail");
    writeln!(
        buf,
        "Udp: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors SndbufErrors InCsumErrors \
         IgnoredMulti MemErrors"
    )
    .expect("write to String cannot fail");
    writeln!(
        buf,
        "Udp: {} {} {} {} {} {} {} {} {}",
        stats.udp_in_datagrams,
        stats.udp_no_ports,
        stats.udp_in_errors,
        stats.udp_out_datagrams,
        stats.udp_rcvbuf_errors,
        stats.udp_sndbuf_errors,
        stats.udp_in_csum_errors,
        stats.udp_ignored_multi,
        stats.udp_mem_errors,
    )
    .expect("write to String cannot fail");
    buf
}

pub(super) fn render_diskstats() -> String {
    // Linux diskstats columns, in milliseconds and 512-byte sectors. This row
    // describes the selected physical root disk. Discard and merge are not
    // implemented; flush and all supported I/O timing fields are measured.
    let Some((identity, stats)) = ax_fs_ng::root::root_block_stats() else {
        return String::new();
    };
    render_diskstats_row(&identity, &stats)
}

pub(super) fn render_diskstats_row(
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

#[cfg(feature = "usb")]
pub(super) fn render_proc_bus_usb_devices() -> String {
    let mut snapshots = crate::pseudofs::usbfs::usb_device_snapshots();
    snapshots.sort_by_key(|snapshot| (snapshot.bus_num, snapshot.device_num));
    render_proc_bus_usb_devices_from_snapshots(&snapshots)
}

#[cfg(feature = "usb")]
fn render_proc_bus_usb_devices_from_snapshots(
    snapshots: &[crate::pseudofs::usbfs::UsbDeviceSnapshotInfo],
) -> String {
    let mut out = String::new();
    for snapshot in snapshots {
        render_proc_bus_usb_device(snapshot, &mut out);
    }
    out
}

#[cfg(feature = "usb")]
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

#[cfg(feature = "usb")]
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

#[cfg(feature = "usb")]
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

#[cfg(feature = "usb")]
fn descriptor_u8(blob: &[u8], offset: usize) -> u8 {
    blob.get(offset).copied().unwrap_or_default()
}

#[cfg(feature = "usb")]
fn descriptor_u16(blob: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([descriptor_u8(blob, offset), descriptor_u8(blob, offset + 1)])
}

#[cfg(feature = "usb")]
fn usb_bcd(value: u16) -> String {
    format!(
        "{:2x}.{:x}{:x}",
        (value >> 8) & 0xff,
        (value >> 4) & 0x0f,
        value & 0x0f
    )
}

#[cfg(feature = "usb")]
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

#[cfg(feature = "usb")]
fn usb_endpoint_type_label(ty: u8) -> &'static str {
    match ty {
        0 => "Ctrl",
        1 => "Isoc",
        2 => "Bulk",
        3 => "Int.",
        _ => "Unk.",
    }
}
