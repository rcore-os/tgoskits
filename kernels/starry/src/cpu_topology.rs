//! Immutable per-CPU topology and cache snapshot sampled once on each CPU.
//!
//! Hardware discovery lives in `ax_cpu::capability` and hardware CPU ID mapping
//! lives in `ax_plat::cpu::hardware_cpu_id`. This module owns the single
//! kernel-wide immutable snapshot and derives sibling masks and symmetric cache
//! sharing sets from it. `pseudofs` only formats these results.

use alloc::{boxed::Box, vec, vec::Vec};

#[cfg(not(all(test, not(axtest))))]
use ax_cpu::capability::CacheLeaves;
use ax_cpu::capability::{CacheLeaf, CacheSharing, CacheType, CpuTopologySample};
use ax_lazyinit::OnceLock;

/// Per-CPU topology identifiers stored in the immutable snapshot.
///
/// `None` means the architecture and firmware did not advertise that level.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuTopologyInfo {
    pub package_id: Option<u32>,
    pub die_id: Option<u32>,
    pub cluster_id: Option<u32>,
    pub core_id: Option<u32>,
    pub thread_id: Option<u32>,
}

impl From<CpuTopologySample> for CpuTopologyInfo {
    fn from(s: CpuTopologySample) -> Self {
        Self {
            package_id: s.package_id,
            die_id: s.die_id,
            cluster_id: s.cluster_id,
            core_id: s.core_id,
            thread_id: s.thread_id,
        }
    }
}

/// Immutable topology and cache record captured for one logical CPU.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CpuSnapshot {
    pub sampled: bool,
    pub hardware_id: Option<usize>,
    pub node_id: Option<u32>,
    pub topology: CpuTopologyInfo,
    pub caches: Vec<CacheLeaf>,
}

/// Fixed-size buffer populated on the target CPU in hard-IRQ context.
#[cfg(not(all(test, not(axtest))))]
struct LocalSample {
    caches: CacheLeaves,
    topology: CpuTopologySample,
}

static SNAPSHOT: OnceLock<Box<[CpuSnapshot]>> = OnceLock::new();

#[cfg(not(all(test, not(axtest))))]
unsafe fn sample_local_cpu(arg: *mut ()) {
    let caches = ax_cpu::capability::discover_cache_leaves();
    let topology = ax_cpu::capability::discover_cpu_topology();
    // SAFETY: caller passes a live `LocalSample` exclusive to this synchronous call.
    unsafe {
        *arg.cast::<LocalSample>() = LocalSample { caches, topology };
    }
}

/// Samples every online CPU's cache and topology registers on that CPU and
/// publishes the immutable snapshot once before `/sys` is mounted.
#[cfg(not(all(test, not(axtest))))]
pub fn init() {
    let total = ax_percpu::cpu_num();
    SNAPSHOT.call_once(|| {
        let mut entries = Vec::with_capacity(total);
        for cpu in 0..total {
            let hardware_id = ax_plat::cpu::hardware_cpu_id(cpu);
            let mut sample = LocalSample {
                caches: CacheLeaves::new(),
                topology: CpuTopologySample::default(),
            };
            // SAFETY: `sample` outlives the synchronous cross-CPU call.
            let ok = unsafe {
                ax_irq::run_on_cpu_sync(
                    ax_irq::CpuId(cpu),
                    sample_local_cpu,
                    (&raw mut sample).cast(),
                )
            }
            .is_ok();
            let (sampled, topology, caches) = if ok {
                (
                    true,
                    CpuTopologyInfo::from(sample.topology),
                    sample.caches.iter().copied().collect(),
                )
            } else {
                (false, CpuTopologyInfo::default(), Vec::new())
            };
            entries.push(CpuSnapshot {
                sampled,
                hardware_id,
                node_id: Some(0),
                topology,
                caches,
            });
        }
        if let Some(dtb) = ax_plat::boot::fdt_bytes() {
            apply_fdt_cpu_map(dtb, &mut entries);
        }
        entries.into_boxed_slice()
    });
}

#[cfg(all(test, not(axtest)))]
pub fn init() {}

/// Applies `/cpus/cpu-map` overrides from a raw FDT v17 blob when present,
/// following Linux `drivers/base/arch_topology.c:parse_dt_topology()`.
///
/// Works unconditionally on `ax_plat::boot::fdt_bytes()` without depending on
/// the optional `fdt` feature.
fn apply_fdt_cpu_map(dtb: &[u8], entries: &mut [CpuSnapshot]) {
    const FDT_MAGIC: u32 = 0xd00d_feed;
    const FDT_BEGIN_NODE: u32 = 1;
    const FDT_END_NODE: u32 = 2;
    const FDT_PROP: u32 = 3;
    const FDT_NOP: u32 = 4;
    const FDT_END: u32 = 9;

    fn read_be32(buf: &[u8], off: usize) -> Option<u32> {
        let bytes = buf.get(off..off.checked_add(4)?)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_cstr(buf: &[u8], off: usize) -> Option<(&str, usize)> {
        let rest = buf.get(off..)?;
        let len = rest.iter().position(|&b| b == 0)?;
        let s = core::str::from_utf8(&rest[..len]).ok()?;
        let next = off.checked_add((len + 1 + 3) & !3)?;
        Some((s, next))
    }

    fn read_prop_name(strings: &[u8], nameoff: usize) -> Option<&str> {
        let rest = strings.get(nameoff..)?;
        let len = rest.iter().position(|&b| b == 0)?;
        core::str::from_utf8(&rest[..len]).ok()
    }

    fn indexed_name(name: &str, prefix: &str) -> Option<u32> {
        name.strip_prefix(prefix)?.parse::<u32>().ok()
    }

    if dtb.len() < 40 || read_be32(dtb, 0) != Some(FDT_MAGIC) {
        return;
    }
    let Some(off_struct) = read_be32(dtb, 8).map(|v| v as usize) else {
        return;
    };
    let Some(off_strings) = read_be32(dtb, 12).map(|v| v as usize) else {
        return;
    };
    let Some(size_strings) = read_be32(dtb, 32).map(|v| v as usize) else {
        return;
    };
    let Some(size_struct) = read_be32(dtb, 36).map(|v| v as usize) else {
        return;
    };
    let Some(struct_end) = off_struct.checked_add(size_struct) else {
        return;
    };
    let Some(strings_end) = off_strings.checked_add(size_strings) else {
        return;
    };
    let (Some(struct_buf), Some(strings_buf)) = (
        dtb.get(off_struct..struct_end),
        dtb.get(off_strings..strings_end),
    ) else {
        return;
    };

    // Pass 1: collect `(phandle -> logical CPU index)` from `/cpus/cpu*`.
    let mut phandle_to_idx = alloc::collections::BTreeMap::new();
    let mut addr_cells = 1usize;
    let mut depth = 0usize;
    let mut cpus_depth: Option<usize> = None;
    let mut in_cpu_node = false;
    let mut cur_phandle: Option<u32> = None;
    let mut cur_reg: Option<usize> = None;
    let mut pos = 0usize;

    while let Some(tok) = read_be32(struct_buf, pos) {
        pos += 4;
        match tok {
            FDT_BEGIN_NODE => {
                let Some((name, next)) = read_cstr(struct_buf, pos) else {
                    return;
                };
                pos = next;
                depth += 1;
                if depth == 2 && name == "cpus" {
                    cpus_depth = Some(depth);
                } else if cpus_depth.is_some_and(|d| depth == d + 1)
                    && name != "cpu-map"
                    && (name == "cpu" || name.starts_with("cpu@"))
                {
                    in_cpu_node = true;
                    cur_phandle = None;
                    cur_reg = None;
                }
            }
            FDT_END_NODE => {
                if in_cpu_node && cpus_depth.is_some_and(|d| depth == d + 1) {
                    if let (Some(ph), Some(hw_id)) = (cur_phandle, cur_reg)
                        && let Some(idx) = entries.iter().position(|e| e.hardware_id == Some(hw_id))
                    {
                        phandle_to_idx.insert(ph, idx);
                    }
                    in_cpu_node = false;
                }
                if cpus_depth == Some(depth) {
                    cpus_depth = None;
                }
                depth = depth.saturating_sub(1);
            }
            FDT_PROP => {
                let (Some(len), Some(nameoff)) = (
                    read_be32(struct_buf, pos).map(|v| v as usize),
                    read_be32(struct_buf, pos + 4).map(|v| v as usize),
                ) else {
                    return;
                };
                pos += 8;
                let Some(val_end) = pos.checked_add(len) else {
                    return;
                };
                let Some(val) = struct_buf.get(pos..val_end) else {
                    return;
                };
                pos = (val_end + 3) & !3;
                let Some(pname) = read_prop_name(strings_buf, nameoff) else {
                    continue;
                };
                if cpus_depth == Some(depth) && pname == "#address-cells" && len == 4 {
                    if let Some(c) = read_be32(val, 0) {
                        addr_cells = (c as usize).clamp(1, 2);
                    }
                } else if in_cpu_node {
                    if (pname == "phandle" || pname == "linux,phandle") && len == 4 {
                        cur_phandle = read_be32(val, 0);
                    } else if pname == "reg" {
                        cur_reg = if addr_cells == 2 && len >= 8 {
                            let hi = read_be32(val, 0).unwrap_or(0) as u64;
                            let lo = read_be32(val, 4).unwrap_or(0) as u64;
                            Some(((hi << 32) | lo) as usize)
                        } else if len >= 4 {
                            read_be32(val, 0).map(|v| v as usize)
                        } else {
                            None
                        };
                    }
                }
            }
            FDT_NOP => {}
            FDT_END => break,
            _ => return,
        }
    }

    if phandle_to_idx.is_empty() {
        return;
    }

    // Pass 2: walk `/cpus/cpu-map` and apply socket/cluster/core/thread IDs.
    #[derive(Clone, Copy, Default)]
    struct Frame {
        socket: Option<u32>,
        cluster: Option<u32>,
        core: Option<u32>,
        thread: Option<u32>,
    }

    let mut stack: Vec<Frame> = Vec::new();
    let mut depth = 0usize;
    let mut cpus_depth: Option<usize> = None;
    let mut map_depth: Option<usize> = None;
    pos = 0;

    while let Some(tok) = read_be32(struct_buf, pos) {
        pos += 4;
        match tok {
            FDT_BEGIN_NODE => {
                let Some((name, next)) = read_cstr(struct_buf, pos) else {
                    return;
                };
                pos = next;
                depth += 1;
                if depth == 2 && name == "cpus" {
                    cpus_depth = Some(depth);
                } else if cpus_depth.is_some_and(|d| depth == d + 1) && name == "cpu-map" {
                    map_depth = Some(depth);
                    stack.clear();
                    stack.push(Frame::default());
                } else if map_depth.is_some() {
                    let mut frame = stack.last().copied().unwrap_or_default();
                    if let Some(id) = indexed_name(name, "socket") {
                        frame.socket = Some(id);
                    } else if let Some(id) = indexed_name(name, "cluster") {
                        // Match Linux `parse_cluster`: top-level clusters live in package 0.
                        if frame.socket.is_none() {
                            frame.socket = Some(0);
                        }
                        frame.cluster = Some(id);
                    } else if let Some(id) = indexed_name(name, "core") {
                        frame.core = Some(id);
                    } else if let Some(id) = indexed_name(name, "thread") {
                        frame.thread = Some(id);
                    }
                    stack.push(frame);
                }
            }
            FDT_END_NODE => {
                if map_depth.is_some() {
                    stack.pop();
                }
                if map_depth == Some(depth) {
                    map_depth = None;
                }
                if cpus_depth == Some(depth) {
                    cpus_depth = None;
                }
                depth = depth.saturating_sub(1);
            }
            FDT_PROP => {
                let (Some(len), Some(nameoff)) = (
                    read_be32(struct_buf, pos).map(|v| v as usize),
                    read_be32(struct_buf, pos + 4).map(|v| v as usize),
                ) else {
                    return;
                };
                pos += 8;
                let Some(val_end) = pos.checked_add(len) else {
                    return;
                };
                let Some(val) = struct_buf.get(pos..val_end) else {
                    return;
                };
                pos = (val_end + 3) & !3;
                if map_depth.is_some()
                    && len == 4
                    && read_prop_name(strings_buf, nameoff) == Some("cpu")
                    && let Some(ph) = read_be32(val, 0)
                    && let Some(&idx) = phandle_to_idx.get(&ph)
                    && let Some(&frame) = stack.last()
                {
                    let topo = &mut entries[idx].topology;
                    if frame.socket.is_some() {
                        topo.package_id = frame.socket;
                    }
                    if frame.cluster.is_some() {
                        topo.cluster_id = frame.cluster;
                    }
                    if frame.core.is_some() {
                        topo.core_id = frame.core;
                    }
                    if frame.thread.is_some() {
                        topo.thread_id = frame.thread;
                    }
                }
            }
            FDT_NOP => {}
            FDT_END => break,
            _ => return,
        }
    }
}

/// Returns the immutable snapshot slice if initialized.
pub fn snapshot() -> &'static [CpuSnapshot] {
    SNAPSHOT.get().map_or(&[], Box::as_ref)
}

/// Returns the topology record for `cpu`, defaulting to unknown (`None`).
pub fn topology_of(cpu: usize) -> CpuTopologyInfo {
    snapshot().get(cpu).map(|s| s.topology).unwrap_or_default()
}

/// Returns the cache leaves captured on `cpu`.
pub fn caches_of(cpu: usize) -> &'static [CacheLeaf] {
    snapshot().get(cpu).map_or(&[], |s| s.caches.as_slice())
}

/// Returns CPUs sharing the same physical core (SMT thread siblings).
///
/// When `package_id` or `core_id` is unknown, returns only `[cpu]`.
pub fn thread_siblings(snapshot: &[CpuSnapshot], cpu: usize) -> Vec<usize> {
    let Some(owner) = snapshot.get(cpu) else {
        return vec![cpu];
    };
    let (Some(pkg), Some(core)) = (owner.topology.package_id, owner.topology.core_id) else {
        return vec![cpu];
    };
    snapshot
        .iter()
        .enumerate()
        .filter_map(|(i, other)| {
            let die_eq = other.topology.die_id == owner.topology.die_id;
            let cluster_eq = other.topology.cluster_id == owner.topology.cluster_id;
            (i == cpu
                || (other.topology.package_id == Some(pkg)
                    && die_eq
                    && cluster_eq
                    && other.topology.core_id == Some(core)))
            .then_some(i)
        })
        .collect()
}

/// Returns CPUs sharing the same cluster within the same package.
///
/// When `package_id` or `cluster_id` is unknown, returns only `[cpu]`.
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64",
    all(test, not(axtest))
))]
pub fn cluster_siblings(snapshot: &[CpuSnapshot], cpu: usize) -> Vec<usize> {
    let Some(owner) = snapshot.get(cpu) else {
        return vec![cpu];
    };
    let (Some(pkg), Some(cluster)) = (owner.topology.package_id, owner.topology.cluster_id) else {
        return vec![cpu];
    };
    snapshot
        .iter()
        .enumerate()
        .filter_map(|(i, other)| {
            (i == cpu
                || (other.topology.package_id == Some(pkg)
                    && other.topology.cluster_id == Some(cluster)))
            .then_some(i)
        })
        .collect()
}

/// Returns CPUs sharing the same die within the same package.
///
/// When `package_id` or `die_id` is unknown, returns only `[cpu]`.
#[cfg(any(target_arch = "x86_64", all(test, not(axtest))))]
pub fn die_siblings(snapshot: &[CpuSnapshot], cpu: usize) -> Vec<usize> {
    let Some(owner) = snapshot.get(cpu) else {
        return vec![cpu];
    };
    let (Some(pkg), Some(die)) = (owner.topology.package_id, owner.topology.die_id) else {
        return vec![cpu];
    };
    snapshot
        .iter()
        .enumerate()
        .filter_map(|(i, other)| {
            (i == cpu
                || (other.topology.package_id == Some(pkg) && other.topology.die_id == Some(die)))
            .then_some(i)
        })
        .collect()
}

/// Returns CPUs sharing the same physical package (socket).
///
/// When `package_id` is unknown, returns only `[cpu]`.
pub fn package_siblings(snapshot: &[CpuSnapshot], cpu: usize) -> Vec<usize> {
    let Some(owner) = snapshot.get(cpu) else {
        return vec![cpu];
    };
    let Some(pkg) = owner.topology.package_id else {
        return vec![cpu];
    };
    snapshot
        .iter()
        .enumerate()
        .filter_map(|(i, other)| (i == cpu || other.topology.package_id == Some(pkg)).then_some(i))
        .collect()
}

fn has_matching_leaf(
    cpu: &CpuSnapshot,
    level: u32,
    cache_type: CacheType,
    predicate: impl Fn(CacheSharing) -> bool,
) -> bool {
    cpu.caches
        .iter()
        .any(|l| l.level == level && l.cache_type == cache_type && predicate(l.sharing))
}

/// Returns the symmetric set of CPUs sharing `snapshot[cpu].caches[leaf_idx]`.
///
/// Returns `None` when the architecture did not report a reliable sharing scope
/// (so sysfs omits `shared_cpu_map`/`shared_cpu_list` rather than fabricating).
pub fn shared_cpus_for_leaf(
    snapshot: &[CpuSnapshot],
    cpu: usize,
    leaf_idx: usize,
) -> Option<Vec<usize>> {
    let owner = snapshot.get(cpu)?;
    let leaf = owner.caches.get(leaf_idx)?;
    if !owner.sampled {
        return None;
    }

    let level = leaf.level;
    let ctype = leaf.cache_type;

    match leaf.sharing {
        CacheSharing::Private => Some(vec![cpu]),
        CacheSharing::IdShift { shift } => {
            let owner_hw = owner.hardware_id?;
            let owner_group = owner_hw >> shift;
            Some(
                snapshot
                    .iter()
                    .enumerate()
                    .filter_map(|(i, other)| {
                        let joins = i == cpu
                            || (other.sampled
                                && other
                                    .hardware_id
                                    .is_some_and(|hw| (hw >> shift) == owner_group)
                                && has_matching_leaf(other, level, ctype, |s| {
                                    s == CacheSharing::IdShift { shift }
                                }));
                        joins.then_some(i)
                    })
                    .collect(),
            )
        }
        CacheSharing::SameNode => {
            let owner_node = owner.node_id?;
            Some(
                snapshot
                    .iter()
                    .enumerate()
                    .filter_map(|(i, other)| {
                        let joins = i == cpu
                            || (other.sampled
                                && other.node_id == Some(owner_node)
                                && has_matching_leaf(other, level, ctype, |s| {
                                    s == CacheSharing::SameNode
                                }));
                        joins.then_some(i)
                    })
                    .collect(),
            )
        }
        CacheSharing::Unspecified => {
            if level == 1 {
                let smt = thread_siblings(snapshot, cpu);
                Some(
                    smt.into_iter()
                        .filter(|&i| {
                            i == cpu
                                || snapshot.get(i).is_some_and(|other| {
                                    other.sampled
                                        && has_matching_leaf(other, 1, ctype, |s| {
                                            matches!(
                                                s,
                                                CacheSharing::Unspecified | CacheSharing::Private
                                            )
                                        })
                                })
                        })
                        .collect(),
                )
            } else {
                // Without architectural/firmware sharing info, do not fabricate
                // L2+/L3 as system-wide or owner-only.
                None
            }
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    fn leaf(level: u32, cache_type: CacheType, sharing: CacheSharing) -> CacheLeaf {
        CacheLeaf {
            level,
            cache_type,
            size: Some(32768),
            line_size: Some(64),
            sets: Some(64),
            ways: Some(8),
            partition: Some(1),
            sharing,
        }
    }

    fn cpu(
        hw_id: usize,
        node: Option<u32>,
        pkg: Option<u32>,
        die: Option<u32>,
        cluster: Option<u32>,
        core: Option<u32>,
        caches: Vec<CacheLeaf>,
    ) -> CpuSnapshot {
        CpuSnapshot {
            sampled: true,
            hardware_id: Some(hw_id),
            node_id: node,
            topology: CpuTopologyInfo {
                package_id: pkg,
                die_id: die,
                cluster_id: cluster,
                core_id: core,
                thread_id: None,
            },
            caches,
        }
    }

    #[test]
    fn smt_and_multi_package_topology_masks_share_one_owner() {
        // 2 sockets x 2 cores x 2 threads
        let snap = vec![
            cpu(0, Some(0), Some(0), Some(0), Some(0), Some(0), vec![]),
            cpu(1, Some(0), Some(0), Some(0), Some(0), Some(0), vec![]),
            cpu(2, Some(0), Some(0), Some(0), Some(1), Some(1), vec![]),
            cpu(3, Some(0), Some(0), Some(0), Some(1), Some(1), vec![]),
            cpu(4, Some(1), Some(1), Some(0), Some(0), Some(0), vec![]),
            cpu(5, Some(1), Some(1), Some(0), Some(0), Some(0), vec![]),
        ];

        assert_eq!(thread_siblings(&snap, 0), [0, 1]);
        assert_eq!(thread_siblings(&snap, 1), [0, 1]);
        assert_eq!(thread_siblings(&snap, 4), [4, 5]);
        assert_eq!(cluster_siblings(&snap, 0), [0, 1]);
        assert_eq!(cluster_siblings(&snap, 2), [2, 3]);
        assert_eq!(die_siblings(&snap, 0), [0, 1, 2, 3]);
        assert_eq!(die_siblings(&snap, 4), [4, 5]);
        assert_eq!(package_siblings(&snap, 0), [0, 1, 2, 3]);
        assert_eq!(package_siblings(&snap, 5), [4, 5]);
    }

    #[test]
    fn unknown_topology_reports_only_self() {
        let snap = vec![
            cpu(0, Some(0), None, None, None, None, vec![]),
            cpu(1, Some(0), None, None, None, None, vec![]),
        ];
        assert_eq!(thread_siblings(&snap, 0), [0]);
        assert_eq!(cluster_siblings(&snap, 0), [0]);
        assert_eq!(die_siblings(&snap, 0), [0]);
        assert_eq!(package_siblings(&snap, 1), [1]);
    }

    #[test]
    fn private_l2_and_same_node_l3_are_distinct_and_symmetric() {
        let l1 = leaf(1, CacheType::Data, CacheSharing::Private);
        let l2_priv = leaf(2, CacheType::Unified, CacheSharing::Private);
        let l3_node = leaf(3, CacheType::Unified, CacheSharing::SameNode);

        // Two nodes, 2 CPUs each.
        let snap = vec![
            cpu(
                0,
                Some(0),
                None,
                None,
                None,
                None,
                vec![l1, l2_priv, l3_node],
            ),
            cpu(
                1,
                Some(0),
                None,
                None,
                None,
                None,
                vec![l1, l2_priv, l3_node],
            ),
            cpu(
                2,
                Some(1),
                None,
                None,
                None,
                None,
                vec![l1, l2_priv, l3_node],
            ),
            cpu(
                3,
                Some(1),
                None,
                None,
                None,
                None,
                vec![l1, l2_priv, l3_node],
            ),
        ];

        assert_eq!(shared_cpus_for_leaf(&snap, 0, 1), Some(vec![0]));
        assert_eq!(shared_cpus_for_leaf(&snap, 1, 1), Some(vec![1]));
        assert_eq!(shared_cpus_for_leaf(&snap, 0, 2), Some(vec![0, 1]));
        assert_eq!(shared_cpus_for_leaf(&snap, 2, 2), Some(vec![2, 3]));
    }

    #[test]
    fn missing_or_mismatched_leaf_excludes_sibling() {
        let l3_u = leaf(3, CacheType::Unified, CacheSharing::SameNode);
        let l3_d = leaf(3, CacheType::Data, CacheSharing::SameNode);

        let snap = vec![
            cpu(0, Some(0), None, None, None, None, vec![l3_u]),
            cpu(1, Some(0), None, None, None, None, vec![]),
            cpu(2, Some(0), None, None, None, None, vec![l3_d]),
            cpu(3, Some(0), None, None, None, None, vec![l3_u]),
        ];

        assert_eq!(shared_cpus_for_leaf(&snap, 0, 0), Some(vec![0, 3]));
        assert_eq!(shared_cpus_for_leaf(&snap, 3, 0), Some(vec![0, 3]));
        assert_eq!(shared_cpus_for_leaf(&snap, 2, 0), Some(vec![2]));
    }

    #[test]
    fn x86_id_shift_handles_smt_and_non_contiguous_apic_ids() {
        let l1 = leaf(1, CacheType::Data, CacheSharing::IdShift { shift: 1 });
        let l3 = leaf(3, CacheType::Unified, CacheSharing::IdShift { shift: 2 });

        let snap = vec![
            cpu(0, Some(0), Some(0), Some(0), None, Some(0), vec![l1, l3]),
            cpu(1, Some(0), Some(0), Some(0), None, Some(0), vec![l1, l3]),
            cpu(4, Some(0), Some(0), Some(0), None, Some(1), vec![l1, l3]),
            cpu(5, Some(0), Some(0), Some(0), None, Some(1), vec![l1, l3]),
        ];

        assert_eq!(shared_cpus_for_leaf(&snap, 0, 0), Some(vec![0, 1]));
        assert_eq!(shared_cpus_for_leaf(&snap, 2, 0), Some(vec![2, 3]));
        assert_eq!(shared_cpus_for_leaf(&snap, 0, 1), Some(vec![0, 1]));
        assert_eq!(shared_cpus_for_leaf(&snap, 2, 1), Some(vec![2, 3]));
    }

    #[test]
    fn unspecified_l2_is_omitted_while_l1_follows_thread_siblings() {
        let l1 = leaf(1, CacheType::Data, CacheSharing::Unspecified);
        let l2 = leaf(2, CacheType::Unified, CacheSharing::Unspecified);

        let snap = vec![
            cpu(0, Some(0), Some(0), None, None, Some(0), vec![l1, l2]),
            cpu(1, Some(0), Some(0), None, None, Some(0), vec![l1, l2]),
            cpu(2, Some(0), Some(0), None, None, Some(1), vec![l1, l2]),
        ];

        assert_eq!(shared_cpus_for_leaf(&snap, 0, 0), Some(vec![0, 1]));
        assert_eq!(shared_cpus_for_leaf(&snap, 2, 0), Some(vec![2]));
        assert_eq!(shared_cpus_for_leaf(&snap, 0, 1), None);
    }

    #[test]
    fn fdt_cpu_map_populates_clusters_and_siblings() {
        let mut strings = Vec::new();
        let mut str_off = |name: &str| -> u32 {
            let off = strings.len() as u32;
            strings.extend_from_slice(name.as_bytes());
            strings.push(0);
            off
        };
        let o_addr_cells = str_off("#address-cells");
        let o_reg = str_off("reg");
        let o_phandle = str_off("phandle");
        let o_cpu = str_off("cpu");

        let mut st = Vec::new();
        let push_u32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_be_bytes());
        let begin = |v: &mut Vec<u8>, name: &str| {
            push_u32(v, 1);
            v.extend_from_slice(name.as_bytes());
            v.push(0);
            while !v.len().is_multiple_of(4) {
                v.push(0);
            }
        };
        let end = |v: &mut Vec<u8>| push_u32(v, 2);
        let prop_u32 = |v: &mut Vec<u8>, nameoff: u32, val: u32| {
            push_u32(v, 3);
            push_u32(v, 4);
            push_u32(v, nameoff);
            push_u32(v, val);
        };

        // Build /cpus with 4 CPUs (phandles 1..=4, hardware IDs 0, 1, 256, 257)
        // and /cpus/cpu-map with cluster0(core0,core1) + cluster1(core0,core1).
        begin(&mut st, "");
        begin(&mut st, "cpus");
        prop_u32(&mut st, o_addr_cells, 1);
        for (idx, hw) in [0u32, 1, 0x100, 0x101].into_iter().enumerate() {
            begin(&mut st, &alloc::format!("cpu@{hw:x}"));
            prop_u32(&mut st, o_reg, hw);
            prop_u32(&mut st, o_phandle, (idx + 1) as u32);
            end(&mut st);
        }
        begin(&mut st, "cpu-map");
        for cluster in 0..2u32 {
            begin(&mut st, &alloc::format!("cluster{cluster}"));
            for core in 0..2u32 {
                begin(&mut st, &alloc::format!("core{core}"));
                prop_u32(&mut st, o_cpu, cluster * 2 + core + 1);
                end(&mut st);
            }
            end(&mut st);
        }
        end(&mut st);
        end(&mut st);
        end(&mut st);
        push_u32(&mut st, 9);

        let off_struct = 40u32;
        let off_strings = off_struct + st.len() as u32;
        let totalsize = off_strings + strings.len() as u32;
        let mut dtb = Vec::new();
        for w in [
            0xd00d_feedu32,
            totalsize,
            off_struct,
            off_strings,
            0,
            17,
            16,
            0,
            strings.len() as u32,
            st.len() as u32,
        ] {
            push_u32(&mut dtb, w);
        }
        dtb.extend_from_slice(&st);
        dtb.extend_from_slice(&strings);

        let mut entries = vec![
            cpu(0, Some(0), None, None, None, None, vec![]),
            cpu(1, Some(0), None, None, None, None, vec![]),
            cpu(0x100, Some(0), None, None, None, None, vec![]),
            cpu(0x101, Some(0), None, None, None, None, vec![]),
        ];
        apply_fdt_cpu_map(&dtb, &mut entries);

        assert_eq!(entries[0].topology.package_id, Some(0));
        assert_eq!(entries[0].topology.cluster_id, Some(0));
        assert_eq!(entries[0].topology.core_id, Some(0));
        assert_eq!(entries[2].topology.package_id, Some(0));
        assert_eq!(entries[2].topology.cluster_id, Some(1));
        assert_eq!(entries[2].topology.core_id, Some(0));
        assert_eq!(cluster_siblings(&entries, 0), [0, 1]);
        assert_eq!(cluster_siblings(&entries, 2), [2, 3]);
        assert_eq!(package_siblings(&entries, 0), [0, 1, 2, 3]);
    }

    #[test]
    fn thread_siblings_and_l1_sharing_distinguish_clusters() {
        let l1 = CacheLeaf {
            level: 1,
            cache_type: CacheType::Data,
            size: Some(32 * 1024),
            line_size: Some(64),
            sets: Some(128),
            ways: Some(4),
            partition: Some(1),
            sharing: CacheSharing::Unspecified,
        };
        let mut snap = Vec::new();
        for cluster in 0..2u32 {
            for core in 0..4u32 {
                let hw = (cluster as usize) * 0x100 + core as usize;
                snap.push(cpu(
                    hw,
                    Some(0),
                    Some(0),
                    None,
                    Some(cluster),
                    Some(core),
                    vec![l1],
                ));
            }
        }
        assert_eq!(thread_siblings(&snap, 0), vec![0]);
        assert_eq!(thread_siblings(&snap, 4), vec![4]);
        assert_eq!(shared_cpus_for_leaf(&snap, 0, 0), Some(vec![0]));
        assert_eq!(shared_cpus_for_leaf(&snap, 4, 0), Some(vec![4]));
        assert_eq!(cluster_siblings(&snap, 0), vec![0, 1, 2, 3]);
        assert_eq!(cluster_siblings(&snap, 4), vec![4, 5, 6, 7]);
    }

    #[test]
    fn id_shift_groups_smt_and_shared_l3() {
        let l1 = CacheLeaf {
            level: 1,
            cache_type: CacheType::Data,
            size: Some(32 * 1024),
            line_size: Some(64),
            sets: Some(64),
            ways: Some(8),
            partition: Some(1),
            sharing: CacheSharing::IdShift { shift: 1 },
        };
        let l3 = CacheLeaf {
            level: 3,
            cache_type: CacheType::Unified,
            size: Some(4 * 1024 * 1024),
            line_size: Some(64),
            sets: Some(4096),
            ways: Some(16),
            partition: Some(1),
            sharing: CacheSharing::IdShift { shift: 2 },
        };
        let snap = vec![
            cpu(0, Some(0), Some(0), Some(0), None, Some(0), vec![l1, l3]),
            cpu(1, Some(0), Some(0), Some(0), None, Some(0), vec![l1, l3]),
            cpu(2, Some(0), Some(0), Some(0), None, Some(1), vec![l1, l3]),
            cpu(3, Some(0), Some(0), Some(0), None, Some(1), vec![l1, l3]),
        ];
        assert_eq!(shared_cpus_for_leaf(&snap, 0, 0), Some(vec![0, 1]));
        assert_eq!(shared_cpus_for_leaf(&snap, 2, 0), Some(vec![2, 3]));
        assert_eq!(shared_cpus_for_leaf(&snap, 0, 1), Some(vec![0, 1, 2, 3]));
        assert_eq!(shared_cpus_for_leaf(&snap, 3, 1), Some(vec![0, 1, 2, 3]));
    }
}
