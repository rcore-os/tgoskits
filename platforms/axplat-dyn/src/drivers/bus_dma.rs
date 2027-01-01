//! Platform default DMA bus facts for requesters lacking explicit firmware maps.
//!
//! This module supplies only missing bus-level defaults after `ax-driver` has
//! already walked the real firmware DMA chain (including `dma-mem`
//! interconnects, IOMMU properties, and contradictory coherency flags). It
//! never replaces strict device-specific providers in [`super::direct_dma`] and
//! never blanket-rejects `DmaCoherency::NonCoherent` at provider time:
//! `DirectDma::require_cache_maintenance` enforces cache maintenance only on
//! cacheable write-back/streaming paths so genuine NC mappings remain usable.
//!
//! # Evidence summary
//!
//! - **QEMU AArch64 / RISC-V `virt`**: `hw/arm/virt.c` and `hw/riscv/virt.c`
//!   forward GPEX/platform DMA linearly into guest RAM. Matching requires both
//!   root `compatible` and an enabled `qemu,fw-cfg-mmio` child (not `model`
//!   alone), scoped to root/bus children.
//! - **QEMU LoongArch64 `virt` (ACPI/UEFI)**: `hw/loongarch/virt.c` and
//!   `include/hw/acpi/aml-build.h` emit `BOCHS ` / `BXPC    ` ACPI headers and
//!   expose linear single-node RAM via GPEX. Linux v6.12
//!   `arch/loongarch/kernel/dma.c` only uses `acpi_dma_get_range` without a
//!   multi-node `node_id_offset` shift; high-node RAM (`pa >> 44 != 0`) and
//!   non-QEMU OEM tables are conservatively rejected.
//! - **Rockchip RK3588 / RK3568 / RK3576**: Linux v6.12 `rk3588-base.dtsi`,
//!   `rk3568.dtsi`, v6.15 `rk3576.dtsi`, and repository DTBs place direct SoC
//!   masters under `/` with offset 0 and ARM64's default non-coherent policy
//!   (real `maintain_dcache_to_poc` is present on `aarch64`). The RK3588
//!   vendor tree also places `snps,dwc3` below a clock/reset glue node.
//!   Linux `drivers/usb/dwc3/dwc3-of-simple.c` populates the children of
//!   this wrapper, which does not itself remap DMA.
//! - **Cvitek / Sophgo CV181x / SG2002**: Linux v6.12 `cv18xx.dtsi:55` and
//!   repository DTBs declare `dma-noncoherent` with no `dma-ranges`. Offset 0.
//! - **Canaan K230**: Linux `master` `k230.dtsi:73-74` declares
//!   `dma-noncoherent` and `ranges` under `/soc`. Starry's `k230` target
//!   enables `thead-mae`, supplying both 64B T-Head `dcache.*` maintenance and
//!   `SUPPORTS_UNCACHED_RAM`. Upstream silicon also advertises `zicbom`/`svpbmt`.
//! - **StarFive JH7110 / VisionFive 2**: Linux v6.12 `jh7110.dtsi` omits
//!   `dma-coherent`, `dma-ranges`, and `zicbom`; JH7110 masters are non-coherent
//!   unless routed via a coherent port and use SiFive `ccache` (`sifive,ccache0`
//!   at `0x2010000`) in Linux (`RISCV_NONSTANDARD_CACHE_OPS`). Because
//!   `axplat-dyn` wires `sifive,ccache0` flush maintenance for write-back DMA
//!   (non-cacheable `Svpbmt` RAM remains unavailable), while
//!   `DirectDma::require_cache_maintenance` still gates WB paths whenever no
//!   maintenance controller is initialized.
//! - **Phytium PE2204**: repository `phytiumpi_firefly.dtb` declares
//!   `dma-coherent` on `/soc` with no `dma-ranges`; leave coherency to firmware.
//! - **Loongson 2K1000**: Linux v6.12 `loongson-2k1000.dtsi:101` and
//!   `jl-lsgd2k10.dtb:92` declare `dma-coherent` on the SoC bus (`ls,nbus` /
//!   PCI host) with no `dma-ranges`.
//! - **x86_64 PCI/ACPI**: architectural snooped RAM DMA (offset 0, coherent).
//! - **Unknown platforms (including `bst,a1000b`) and non-QEMU non-x86_64
//!   ACPI**: return [`BusDmaDefaults::default()`].

use alloc::format;

use ax_driver::platform_dma::{BusDmaDefaults, DmaBus, DmaCoherency, install_bus_dma};
use rdrive::probe::{
    OnProbeError,
    fdt::{NodeType, child_nodes},
    pci::PciAddress,
};

use super::direct_dma::{declares_compatible, identity_windows, is_enabled, root_of};

const FW_CFG_COMPATIBLE: &str = "qemu,fw-cfg-mmio";
const LOONGARCH_NODE_ID_SHIFT: u64 = 44;

/// Proven bus-level defaults for one matched platform and bus scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BusPolicy {
    identity_ram: bool,
    default_coherency: Option<DmaCoherency>,
}

impl BusPolicy {
    const UNPROVEN: Self = Self {
        identity_ram: false,
        default_coherency: None,
    };
}

/// FDT bus facts extracted without duplicating `dma-mem` parent walks.
#[derive(Clone, Copy)]
struct FdtBusScope<'a> {
    arch: &'a str,
    is_pci_host: bool,
    on_soc_bus: bool,
    on_ls2k_bus: bool,
    has_fw_cfg_child: bool,
}

/// Installs the platform bus-default DMA provider before device probing.
pub(crate) fn install_builtin_bus_dma() {
    // SAFETY: Each matched policy is backed by primary firmware, QEMU, Linux,
    // or architecture evidence documented above. Unproven buses return empty
    // defaults; cache maintenance for write-back paths is enforced by
    // `DirectDma::require_cache_maintenance`.
    match unsafe { install_bus_dma(provider) } {
        Ok(()) => info!("axplat-dyn: installed the platform bus DMA defaults provider"),
        Err(error) => {
            warn!("axplat-dyn: cannot install the platform bus DMA defaults provider: {error}");
        }
    }
}

fn provider(bus: DmaBus<'_>) -> Result<BusDmaDefaults, OnProbeError> {
    match bus {
        DmaBus::Fdt(node) => fdt_bus_defaults(node, None),
        DmaBus::PciFdt(host, pci_addr) => fdt_bus_defaults(host, Some(pci_addr)),
        DmaBus::Acpi(path) => acpi_bus_defaults(path, None),
        DmaBus::PciAcpi(pci_addr, aml_available) => {
            acpi_bus_defaults("pci", Some((pci_addr, aml_available)))
        }
    }
}

fn fdt_bus_defaults(
    node: NodeType<'_>,
    pci_addr: Option<PciAddress>,
) -> Result<BusDmaDefaults, OnProbeError> {
    let requester = match pci_addr {
        Some(addr) => format!("{} [pci {addr}]", node.path()),
        None => node.path(),
    };
    let root = root_of(node);
    let is_pci_host = pci_addr.is_some();
    let parent = node.parent();
    let on_soc_bus = is_pci_host
        || parent.is_none_or(|p| {
            p.id() == root.id()
                || declares_compatible(p, "simple-bus")
                || declares_compatible(p, "qemu,platform")
        });
    let on_ls2k_bus = is_pci_host
        || declares_compatible(node, "ls,nbus")
        || declares_compatible(node, "loongson,ls2k1000-pci")
        || declares_compatible(node, "loongson,ls2k-pci")
        || parent.is_some_and(|p| {
            declares_compatible(p, "ls,nbus")
                || declares_compatible(p, "loongson,ls2k1000-pci")
                || declares_compatible(p, "loongson,ls2k-pci")
        });
    let scope = FdtBusScope {
        arch: current_target_arch(),
        is_pci_host,
        on_soc_bus: on_soc_bus || is_rk3588_dwc3_child(root, node),
        on_ls2k_bus,
        has_fw_cfg_child: has_qemu_fw_cfg_child(root),
    };
    let policy = resolve_fdt_bus_policy(scope, |compatible| declares_compatible(root, compatible));
    let windows = if policy.identity_ram {
        Some(identity_windows(&requester)?)
    } else {
        None
    };
    Ok(BusDmaDefaults {
        windows,
        coherency: policy.default_coherency,
    })
}

// The wrapper is not a generic `simple-bus`. Do not extend this default to
// arbitrary nested masters or infer a DMA window from ordinary `ranges`.
fn is_rk3588_dwc3_child(root: NodeType<'_>, node: NodeType<'_>) -> bool {
    declares_compatible(root, "rockchip,rk3588")
        && declares_compatible(node, "snps,dwc3")
        && node.parent().is_some_and(|glue| {
            is_enabled(glue)
                && declares_compatible(glue, "rockchip,rk3588-dwc3")
                && glue.parent().is_some_and(|parent| parent.id() == root.id())
        })
}

fn has_qemu_fw_cfg_child(root: NodeType<'_>) -> bool {
    child_nodes(root)
        .into_iter()
        .any(|child| is_enabled(child) && declares_compatible(child, FW_CFG_COMPATIBLE))
}

fn resolve_fdt_bus_policy(
    scope: FdtBusScope<'_>,
    has_root_compatible: impl Fn(&str) -> bool,
) -> BusPolicy {
    match scope.arch {
        "aarch64" => {
            if has_root_compatible("linux,dummy-virt") && scope.has_fw_cfg_child && scope.on_soc_bus
            {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::Coherent),
                }
            } else if scope.on_soc_bus
                && (has_root_compatible("rockchip,rk3588")
                    || has_root_compatible("rockchip,rk3568")
                    || has_root_compatible("rockchip,rk3576"))
            {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::NonCoherent),
                }
            } else if scope.on_soc_bus && has_root_compatible("phytium,pe2204") {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: None,
                }
            } else {
                BusPolicy::UNPROVEN
            }
        }
        "riscv64" => {
            if has_root_compatible("riscv-virtio") && scope.has_fw_cfg_child && scope.on_soc_bus {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::Coherent),
                }
            } else if scope.on_soc_bus
                && (has_root_compatible("cvitek,cv181x")
                    || has_root_compatible("sophgo,cv1800b")
                    || has_root_compatible("sophgo,cv18xx")
                    || has_root_compatible("canaan,k230")
                    || has_root_compatible("starfive,jh7110"))
            {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::NonCoherent),
                }
            } else {
                BusPolicy::UNPROVEN
            }
        }
        "loongarch64" => {
            if (has_root_compatible("loongson,ls2k")
                || has_root_compatible("loongson,loongson-2k1000"))
                && (scope.on_ls2k_bus || scope.is_pci_host)
            {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::Coherent),
                }
            } else {
                BusPolicy::UNPROVEN
            }
        }
        _ => BusPolicy::UNPROVEN,
    }
}

fn acpi_bus_defaults(
    bus_label: &str,
    pci_addr: Option<(PciAddress, bool)>,
) -> Result<BusDmaDefaults, OnProbeError> {
    let requester = match pci_addr {
        Some((addr, aml_available)) => {
            format!("acpi:{bus_label} [pci {addr}, aml={aml_available}]")
        }
        None => format!("acpi:{bus_label}"),
    };
    let is_qemu_acpi = cfg!(target_arch = "loongarch64")
        && rdrive::probe::acpi::with_acpi(|system| system.dma_platform_oem()).flatten()
            == Some((*b"BOCHS ", *b"BXPC    "));
    let single_node_ram = is_single_node_linear_ram(ax_plat::mem::phys_ram_ranges());
    let policy = resolve_acpi_policy(current_target_arch(), is_qemu_acpi, single_node_ram);
    let windows = if policy.identity_ram {
        Some(identity_windows(&requester)?)
    } else {
        None
    };
    Ok(BusDmaDefaults {
        windows,
        coherency: policy.default_coherency,
    })
}

fn resolve_acpi_policy(arch: &str, is_qemu_acpi: bool, single_node_ram: bool) -> BusPolicy {
    match arch {
        // x86_64 PCI/ACPI system-RAM DMA is architecturally cache-coherent and
        // identity-addressed when no IOMMU remaps the requester.
        "x86_64" => BusPolicy {
            identity_ram: true,
            default_coherency: Some(DmaCoherency::Coherent),
        },
        // QEMU LoongArch64 `virt` uses GPEX linear DMA over single-node RAM
        // with no Loongson `node_id_offset` bits in `[47:44]`.
        "loongarch64" if is_qemu_acpi && single_node_ram => BusPolicy {
            identity_ram: true,
            default_coherency: Some(DmaCoherency::Coherent),
        },
        _ => BusPolicy::UNPROVEN,
    }
}

/// Rejects physical RAM ranges that carry multi-node Loongson node-ID bits.
fn is_single_node_linear_ram(ranges: impl Iterator<Item = (usize, usize)>) -> bool {
    let mut saw_any = false;
    for (start, size) in ranges {
        if size == 0 {
            continue;
        }
        let start = start as u64;
        let Some(last) = start.checked_add(size as u64 - 1) else {
            return false;
        };
        if (start >> LOONGARCH_NODE_ID_SHIFT) != 0 || (last >> LOONGARCH_NODE_ID_SHIFT) != 0 {
            return false;
        }
        saw_any = true;
    }
    saw_any
}

fn current_target_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "riscv64") {
        "riscv64"
    } else if cfg!(target_arch = "loongarch64") {
        "loongarch64"
    } else if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_scope(arch: &'static str) -> FdtBusScope<'static> {
        FdtBusScope {
            arch,
            is_pci_host: false,
            on_soc_bus: true,
            on_ls2k_bus: false,
            has_fw_cfg_child: false,
        }
    }

    #[test]
    fn qemu_requires_fw_cfg_and_bus_scope_not_model_only() {
        let no_fw_cfg = base_scope("aarch64");
        assert_eq!(
            resolve_fdt_bus_policy(no_fw_cfg, |c| c == "linux,dummy-virt"),
            BusPolicy::UNPROVEN
        );
        let with_fw_cfg = FdtBusScope {
            has_fw_cfg_child: true,
            ..no_fw_cfg
        };
        assert_eq!(
            resolve_fdt_bus_policy(with_fw_cfg, |c| c == "linux,dummy-virt"),
            BusPolicy {
                identity_ram: true,
                default_coherency: Some(DmaCoherency::Coherent),
            }
        );
        let off_bus = FdtBusScope {
            on_soc_bus: false,
            ..with_fw_cfg
        };
        assert_eq!(
            resolve_fdt_bus_policy(off_bus, |c| c == "linux,dummy-virt"),
            BusPolicy::UNPROVEN
        );
    }

    #[test]
    fn loongarch_acpi_accepts_only_qemu_single_node_linear_ram() {
        assert_eq!(
            resolve_acpi_policy("loongarch64", true, true),
            BusPolicy {
                identity_ram: true,
                default_coherency: Some(DmaCoherency::Coherent),
            }
        );
        assert_eq!(
            resolve_acpi_policy("loongarch64", false, true),
            BusPolicy::UNPROVEN
        );
        assert_eq!(
            resolve_acpi_policy("loongarch64", true, false),
            BusPolicy::UNPROVEN
        );
        assert!(is_single_node_linear_ram(
            [(0x9000_0000, 0x2000_0000)].into_iter()
        ));
        assert!(!is_single_node_linear_ram([(1 << 44, 0x1000)].into_iter()));
        assert!(!is_single_node_linear_ram([].into_iter()));
    }

    #[test]
    fn soc_defaults_stay_scoped_and_unknown_unproven() {
        let fdt = rdrive::probe::fdt::Fdt::from_bytes(include_bytes!(
            "../../boards/orangepi-5-plus/hardware/orangepi-5-plus.dtb"
        ))
        .unwrap();
        let mut active = 0;
        for node in fdt.all_nodes().filter(|node| is_enabled(*node)) {
            if is_rk3588_dwc3_child(root_of(node), node) {
                active += 1;
            }
        }
        assert_eq!(active, 2);
        assert_eq!(
            resolve_fdt_bus_policy(base_scope("aarch64"), |c| c == "bst,a1000b"),
            BusPolicy::UNPROVEN
        );
        assert_eq!(
            resolve_fdt_bus_policy(base_scope("riscv64"), |c| c == "starfive,jh7110"),
            BusPolicy {
                identity_ram: true,
                default_coherency: Some(DmaCoherency::NonCoherent),
            }
        );
        assert_eq!(
            resolve_fdt_bus_policy(
                FdtBusScope {
                    on_soc_bus: false,
                    ..base_scope("aarch64")
                },
                |c| c == "rockchip,rk3588"
            ),
            BusPolicy::UNPROVEN
        );
    }
}
