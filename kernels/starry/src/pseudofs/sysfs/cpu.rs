//! Sysfs formatting for `/sys/devices/system/cpu/` and `/sys/devices/system/node/`.
//!
//! All hardware cache and topology discovery lives in `ax_cpu::capability` and
//! `crate::cpu_topology`. This module only parses paths and formats values.

use alloc::{borrow::Cow, boxed::Box, format, string::String, sync::Arc, vec::Vec};

use axfs_ng_vfs::{VfsError, VfsResult};

use super::sysfs_file;
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
))]
use crate::cpu_topology::cluster_siblings;
#[cfg(target_arch = "x86_64")]
use crate::cpu_topology::die_siblings;
use crate::{
    cpu_topology::{self, CpuSnapshot, package_siblings, shared_cpus_for_leaf, thread_siblings},
    pseudofs::{DirMaker, DirSchema, NodeOpsMux, SimpleDir, SimpleDirOps, SimpleFs},
};

/// Formats a sorted list of CPU indices as a Linux cpulist (`0`, `0-3`, `0-1,4-5,7`).
pub(super) fn format_cpu_list(cpus: &[usize]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < cpus.len() {
        let start = cpus[i];
        let mut end = start;
        while i + 1 < cpus.len() && cpus[i + 1] == end + 1 {
            i += 1;
            end = cpus[i];
        }
        if !out.is_empty() {
            out.push(',');
        }
        if start == end {
            out.push_str(&format!("{start}"));
        } else {
            out.push_str(&format!("{start}-{end}"));
        }
        i += 1;
    }
    out
}

/// Formats a CPU predicate as a Linux comma-separated 32-bit hex cpumask (`%*pb`),
/// most-significant group first, padding the top group to `ceil(chunksz / 4)` hex digits.
pub(super) fn format_cpu_mask(total_cpus: usize, included: impl Fn(usize) -> bool) -> String {
    let n = total_cpus.max(1);
    let groups = n.div_ceil(32);
    let chunksz = if n.is_multiple_of(32) { 32 } else { n % 32 };
    let top_width = chunksz.div_ceil(4);
    let mut out = String::new();
    for g in (0..groups).rev() {
        let mut word = 0u32;
        let base = g * 32;
        for bit in 0..32 {
            let cpu = base + bit;
            if cpu < n && included(cpu) {
                word |= 1u32 << bit;
            }
        }
        if !out.is_empty() {
            out.push(',');
            out.push_str(&format!("{word:08x}"));
        } else {
            out.push_str(&format!("{word:0top_width$x}"));
        }
    }
    out
}

fn format_id(id: Option<u32>) -> String {
    match id {
        Some(v) => format!("{v}\n"),
        None => String::from("-1\n"),
    }
}

fn format_mask_from_slice(total: usize, cpus: &[usize]) -> String {
    format!("{}\n", format_cpu_mask(total, |c| cpus.contains(&c)))
}

fn format_list_from_slice(cpus: &[usize]) -> String {
    format!("{}\n", format_cpu_list(cpus))
}

/// Returns the bare online-CPU range (`0` or `0-N`) with no trailing newline.
pub(super) fn cpu_range(n: usize) -> String {
    let count = n.max(1);
    if count == 1 {
        String::from("0")
    } else {
        format!("0-{}", count - 1)
    }
}

pub(super) fn cpu_range_string() -> String {
    cpu_range(ax_percpu::cpu_num())
}

pub(super) fn system_directory(fs: Arc<SimpleFs>) -> DirMaker {
    let mut entries = DirSchema::new();
    entries.add(
        "cpu",
        SimpleDir::new_maker(fs.clone(), Arc::new(SystemCpuDir { fs: fs.clone() })),
    );
    entries.add(
        "node",
        SimpleDir::new_maker(fs.clone(), Arc::new(SystemNodeDir { fs: fs.clone() })),
    );
    SimpleDir::new_maker(fs, Arc::new(entries))
}

/// `/sys/devices/system/cpu/`
struct SystemCpuDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for SystemCpuDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let mut names: Vec<Cow<'a, str>> = alloc::vec![
            Cow::Borrowed("online"),
            Cow::Borrowed("possible"),
            Cow::Borrowed("present"),
        ];
        names.extend((0..ax_percpu::cpu_num()).map(|cpu| Cow::Owned(format!("cpu{cpu}"))));
        Box::new(names.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(match name {
            "online" | "possible" | "present" => {
                sysfs_file(fs, || Ok(format!("{}\n", cpu_range_string()))).into()
            }
            _ => {
                let cpu = name
                    .strip_prefix("cpu")
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or(VfsError::NotFound)?;
                if cpu >= ax_percpu::cpu_num() {
                    return Err(VfsError::NotFound);
                }
                NodeOpsMux::Dir(cpu_directory(fs, cpu))
            }
        })
    }
}

fn cpu_directory(fs: Arc<SimpleFs>, cpu: usize) -> DirMaker {
    let mut entries = DirSchema::new();
    entries.add(
        "online",
        sysfs_file(fs.clone(), move || {
            Ok(if cpu < ax_percpu::cpu_num() {
                "1\n"
            } else {
                "0\n"
            })
        }),
    );
    let mut identification = DirSchema::new();
    identification.add(
        "midr_el1",
        sysfs_file(fs.clone(), move || {
            let midr = crate::perf::cpu_midr(cpu);
            Ok(format!("{midr:016x}\n"))
        }),
    );
    let mut regs = DirSchema::new();
    regs.add(
        "identification",
        SimpleDir::new_maker(fs.clone(), Arc::new(identification)),
    );
    entries.add("regs", SimpleDir::new_maker(fs.clone(), Arc::new(regs)));
    entries.add(
        "topology",
        SimpleDir::new_maker(
            fs.clone(),
            Arc::new(CpuTopologyDir {
                fs: fs.clone(),
                cpu,
            }),
        ),
    );
    if !cpu_topology::caches_of(cpu).is_empty() {
        entries.add(
            "cache",
            SimpleDir::new_maker(
                fs.clone(),
                Arc::new(CpuCacheDir {
                    fs: fs.clone(),
                    cpu,
                }),
            ),
        );
    }
    SimpleDir::new_maker(fs, Arc::new(entries))
}

/// `/sys/devices/system/cpu/cpuN/topology/`
struct CpuTopologyDir {
    fs: Arc<SimpleFs>,
    cpu: usize,
}

impl SimpleDirOps for CpuTopologyDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        #[cfg_attr(target_arch = "loongarch64", allow(unused_mut))]
        let mut names: Vec<Cow<'a, str>> = alloc::vec![
            Cow::Borrowed("physical_package_id"),
            Cow::Borrowed("core_id"),
            Cow::Borrowed("core_cpus"),
            Cow::Borrowed("core_cpus_list"),
            Cow::Borrowed("thread_siblings"),
            Cow::Borrowed("thread_siblings_list"),
            Cow::Borrowed("package_cpus"),
            Cow::Borrowed("package_cpus_list"),
            Cow::Borrowed("core_siblings"),
            Cow::Borrowed("core_siblings_list"),
        ];
        #[cfg(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        ))]
        {
            names.push(Cow::Borrowed("cluster_id"));
            names.push(Cow::Borrowed("cluster_cpus"));
            names.push(Cow::Borrowed("cluster_cpus_list"));
        }
        #[cfg(target_arch = "x86_64")]
        {
            names.push(Cow::Borrowed("die_id"));
            names.push(Cow::Borrowed("die_cpus"));
            names.push(Cow::Borrowed("die_cpus_list"));
        }
        Box::new(names.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let cpu = self.cpu;
        let snap: &[CpuSnapshot] = cpu_topology::snapshot();
        let topo = cpu_topology::topology_of(cpu);
        let total = ax_percpu::cpu_num();

        let content = match name {
            "physical_package_id" => format_id(topo.package_id),
            "core_id" => format_id(topo.core_id),
            "core_cpus" | "thread_siblings" => {
                format_mask_from_slice(total, &thread_siblings(snap, cpu))
            }
            "core_cpus_list" | "thread_siblings_list" => {
                format_list_from_slice(&thread_siblings(snap, cpu))
            }
            "package_cpus" | "core_siblings" => {
                format_mask_from_slice(total, &package_siblings(snap, cpu))
            }
            "package_cpus_list" | "core_siblings_list" => {
                format_list_from_slice(&package_siblings(snap, cpu))
            }
            #[cfg(any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "riscv64"
            ))]
            "cluster_id" => format_id(topo.cluster_id),
            #[cfg(any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "riscv64"
            ))]
            "cluster_cpus" => format_mask_from_slice(total, &cluster_siblings(snap, cpu)),
            #[cfg(any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "riscv64"
            ))]
            "cluster_cpus_list" => format_list_from_slice(&cluster_siblings(snap, cpu)),
            #[cfg(target_arch = "x86_64")]
            "die_id" => format_id(topo.die_id),
            #[cfg(target_arch = "x86_64")]
            "die_cpus" => format_mask_from_slice(total, &die_siblings(snap, cpu)),
            #[cfg(target_arch = "x86_64")]
            "die_cpus_list" => format_list_from_slice(&die_siblings(snap, cpu)),
            _ => return Err(VfsError::NotFound),
        };
        Ok(sysfs_file(self.fs.clone(), move || Ok(content.clone())).into())
    }
}

/// `/sys/devices/system/cpu/cpuN/cache/`
struct CpuCacheDir {
    fs: Arc<SimpleFs>,
    cpu: usize,
}

impl SimpleDirOps for CpuCacheDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let count = cpu_topology::caches_of(self.cpu).len();
        Box::new((0..count).map(|idx| Cow::Owned(format!("index{idx}"))))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let idx = name
            .strip_prefix("index")
            .and_then(|s| s.parse::<usize>().ok())
            .ok_or(VfsError::NotFound)?;
        if idx >= cpu_topology::caches_of(self.cpu).len() {
            return Err(VfsError::NotFound);
        }
        Ok(NodeOpsMux::Dir(SimpleDir::new_maker(
            self.fs.clone(),
            Arc::new(CpuCacheIndexDir {
                fs: self.fs.clone(),
                cpu: self.cpu,
                index: idx,
            }),
        )))
    }
}

/// `/sys/devices/system/cpu/cpuN/cache/indexK/`
struct CpuCacheIndexDir {
    fs: Arc<SimpleFs>,
    cpu: usize,
    index: usize,
}

impl SimpleDirOps for CpuCacheIndexDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let Some(leaf) = cpu_topology::caches_of(self.cpu).get(self.index) else {
            return Box::new(core::iter::empty());
        };
        let mut names: Vec<Cow<'a, str>> =
            alloc::vec![Cow::Borrowed("level"), Cow::Borrowed("type")];
        if shared_cpus_for_leaf(cpu_topology::snapshot(), self.cpu, self.index).is_some() {
            names.push(Cow::Borrowed("shared_cpu_map"));
            names.push(Cow::Borrowed("shared_cpu_list"));
        }
        if leaf.line_size.is_some() {
            names.push(Cow::Borrowed("coherency_line_size"));
        }
        if leaf.ways.is_some() {
            names.push(Cow::Borrowed("ways_of_associativity"));
        }
        if leaf.sets.is_some() {
            names.push(Cow::Borrowed("number_of_sets"));
        }
        if leaf.size.is_some() {
            names.push(Cow::Borrowed("size"));
        }
        if leaf.partition.is_some() {
            names.push(Cow::Borrowed("physical_line_partition"));
        }
        Box::new(names.into_iter())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let leaf = cpu_topology::caches_of(self.cpu)
            .get(self.index)
            .ok_or(VfsError::NotFound)?;
        let total = ax_percpu::cpu_num();
        let content = match name {
            "level" => format!("{}\n", leaf.level),
            "type" => format!("{}\n", leaf.cache_type.as_str()),
            "shared_cpu_map" => {
                let sharers = shared_cpus_for_leaf(cpu_topology::snapshot(), self.cpu, self.index)
                    .ok_or(VfsError::NotFound)?;
                format_mask_from_slice(total, &sharers)
            }
            "shared_cpu_list" => {
                let sharers = shared_cpus_for_leaf(cpu_topology::snapshot(), self.cpu, self.index)
                    .ok_or(VfsError::NotFound)?;
                format_list_from_slice(&sharers)
            }
            "coherency_line_size" => format!("{}\n", leaf.line_size.ok_or(VfsError::NotFound)?),
            "ways_of_associativity" => format!("{}\n", leaf.ways.ok_or(VfsError::NotFound)?),
            "number_of_sets" => format!("{}\n", leaf.sets.ok_or(VfsError::NotFound)?),
            "size" => format!("{}K\n", leaf.size.ok_or(VfsError::NotFound)? / 1024),
            "physical_line_partition" => format!("{}\n", leaf.partition.ok_or(VfsError::NotFound)?),
            _ => return Err(VfsError::NotFound),
        };
        Ok(sysfs_file(self.fs.clone(), move || Ok(content.clone())).into())
    }
}

/// `/sys/devices/system/node/`
struct SystemNodeDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for SystemNodeDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(
            [
                "online",
                "possible",
                "has_cpu",
                "has_normal_memory",
                "node0",
            ]
            .into_iter()
            .map(Cow::Borrowed),
        )
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(match name {
            "online" | "possible" | "has_cpu" | "has_normal_memory" => {
                sysfs_file(fs, || Ok("0\n")).into()
            }
            "node0" => NodeOpsMux::Dir(SimpleDir::new_maker(
                fs.clone(),
                Arc::new(SystemNodeEntryDir { fs }),
            )),
            _ => return Err(VfsError::NotFound),
        })
    }
}

/// `/sys/devices/system/node/node0/`
struct SystemNodeEntryDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for SystemNodeEntryDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(
            ["cpulist", "cpumap", "meminfo"]
                .into_iter()
                .map(Cow::Borrowed),
        )
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let fs = self.fs.clone();
        Ok(match name {
            "cpulist" => sysfs_file(fs, || Ok(format!("{}\n", cpu_range_string()))).into(),
            "cpumap" => sysfs_file(fs, || {
                Ok(format!(
                    "{}\n",
                    format_cpu_mask(ax_percpu::cpu_num(), |_| true)
                ))
            })
            .into(),
            "meminfo" => sysfs_file(fs, || Ok(render_node_meminfo())).into(),
            _ => return Err(VfsError::NotFound),
        })
    }
}

fn render_node_meminfo() -> String {
    let total = ax_plat::mem::total_ram_size();
    let usages = ax_alloc::global_allocator().usages();
    let used = crate::pseudofs::allocator_used_bytes(&usages);
    let free = total.saturating_sub(used);

    let total_kb = total / 1024;
    let free_kb = free / 1024;
    let used_kb = total_kb.saturating_sub(free_kb);

    format!(
        "Node 0 MemTotal:       {total_kb:>10} kB\nNode 0 MemFree:        {free_kb:>10} kB\nNode \
         0 MemUsed:        {used_kb:>10} kB\n"
    )
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn cpu_list_collapses_runs_into_ranges() {
        assert_eq!(format_cpu_list(&[]), "");
        assert_eq!(format_cpu_list(&[3]), "3");
        assert_eq!(format_cpu_list(&[0, 1]), "0-1");
        assert_eq!(format_cpu_list(&[0, 1, 2, 3]), "0-3");
        assert_eq!(format_cpu_list(&[0, 1, 4, 5, 7]), "0-1,4-5,7");
    }

    #[test]
    fn cpu_mask_groups_32_bits_with_leading_zeros() {
        assert_eq!(format_cpu_mask(1, |c| c == 0), "1");
        assert_eq!(format_cpu_mask(4, |_| true), "f");
        assert_eq!(format_cpu_mask(4, |c| c == 2), "4");
        assert_eq!(format_cpu_mask(8, |c| c == 0), "01");
        assert_eq!(format_cpu_mask(32, |c| c == 0), "00000001");
        assert_eq!(format_cpu_mask(33, |c| c == 32), "1,00000000");
        assert_eq!(format_cpu_mask(64, |c| c == 0), "00000000,00000001");
        assert_eq!(
            format_cpu_mask(65, |c| c == 0 || c == 64),
            "1,00000000,00000001"
        );
    }

    #[test]
    fn cpu_range_has_single_trailing_newline_when_rendered() {
        for n in [0usize, 1, 2, 4, 64, 65] {
            let range = cpu_range(n);
            assert!(!range.contains('\n'));
            let rendered = format!("{range}\n");
            assert!(rendered.ends_with('\n') && !rendered.ends_with("\n\n"));
            assert_eq!(rendered.matches('\n').count(), 1);
        }
        assert_eq!(format!("{}\n", cpu_range(1)), "0\n");
        assert_eq!(format!("{}\n", cpu_range(4)), "0-3\n");
    }
}
