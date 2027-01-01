//! Platform default DMA bus facts for requesters lacking explicit firmware maps.
//!
//! This module complements firmware routing (`iommus`, `iommu-map`,
//! `dma-ranges`, `dma-coherent`, `dma-noncoherent`, ACPI `_DMA`/`_CCA`). It
//! never replaces strict device-specific providers in [`super::direct_dma`] and
//! never authorizes unconditional identity mapping or silent degradation when
//! required data-cache maintenance is unavailable.
//!
//! # Evidence summary
//!
//! - **QEMU AArch64 `virt`**: `hw/arm/virt.c` forwards GPEX/platform DMA into
//!   guest RAM (`address_space_memory`) with `dma-coherent`; offset 0.
//! - **QEMU RISC-V `virt`**: `hw/riscv/virt.c` forwards GPEX/platform DMA into
//!   guest RAM without translation or non-coherent cache maintenance.
//! - **Rockchip RK3588 / RK3568 / RK3576**: upstream Linux v6.12
//!   `rk3588-base.dtsi`, `rk3568.dtsi`, and v6.15 `rk3576.dtsi` declare no root
//!   `dma-ranges` or root `dma-coherent`; ARM64 direct SoC masters use offset 0
//!   and default to non-coherent with real `maintain_dcache_to_poc` support.
//!   Explicit per-node `dma-coherent` (for example RK3576 USB) is preserved.
//! - **Cvitek / Sophgo CV181x / SG2002**: upstream Linux v6.12 `cv18xx.dtsi`
//!   line 55 and repository DTBs declare `dma-noncoherent` with no
//!   `dma-ranges`. Offset 0, non-coherent; requires `feature = "thead-mae"`.
//! - **Canaan K230**: upstream Linux `master` `k230.dtsi` lines 73-74 declare
//!   `dma-noncoherent` and `ranges` under `/soc` with no `dma-ranges`.
//!   Offset 0, non-coherent; requires `feature = "thead-mae"` under `someboot`.
//! - **StarFive JH7110 / VisionFive 2**: upstream Linux v6.12 `jh7110.dtsi`
//!   declares no `dma-coherent`, no `dma-ranges`, and no `zicbom`. Direct bus
//!   access defaults to non-coherent, which `somehal`/`someboot` cannot yet
//!   maintain on SiFive U74 cores; non-coherent requesters therefore fail
//!   explicitly instead of degrading to a fence.
//! - **Phytium PE2204**: repository `phytiumpi_firefly.dtb` declares
//!   `dma-coherent` on `/soc` and `arm,smmu-v3` with no `dma-ranges`. This
//!   provider supplies only the allocatable-RAM identity window and leaves
//!   coherency to firmware declarations.
//! - **Loongson 2K1000**: upstream Linux v6.12 `loongson-2k1000.dtsi` line 101
//!   and repository `jl-lsgd2k10.dtb` line 92 declare `dma-coherent` on the SoC
//!   bus with no `dma-ranges`. Coherent identity applies only under that bus.
//! - **x86_64 PCI/ACPI**: architectural snooped RAM DMA uses offset 0 and is
//!   coherent when no IOMMU remaps the requester.
//! - **Unknown platforms & non-x86_64 ACPI**: [`DmaBus::Acpi`] and
//!   [`DmaBus::PciAcpi`] carry no firmware machine identity, so unproven buses
//!   return [`BusDmaDefaults::default()`].

use alloc::{format, string::String};

use ax_driver::platform_dma::{
    BusDmaDefaults, DmaBus, DmaCoherency, install_bus_dma,
};
use rdrive::probe::{OnProbeError, fdt::NodeType, pci::PciAddress};

use super::direct_dma::{declares_compatible, identity_windows, root_of};

/// Proven bus-level defaults for one matched platform and bus.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BusPolicy {
    /// Whether the platform proves offset-0 access over allocatable RAM.
    identity_ram: bool,
    /// Default cache policy when firmware omits `dma-coherent`/`dma-noncoherent`.
    default_coherency: Option<DmaCoherency>,
}

impl BusPolicy {
    const UNPROVEN: Self = Self {
        identity_ram: false,
        default_coherency: None,
    };
}

/// Installs the platform bus-default DMA provider before device probing.
pub(crate) fn install_builtin_bus_dma() {
    // SAFETY: Each matched policy is backed by primary firmware, QEMU, Linux,
    // or architecture evidence documented above. Unproven buses return empty
    // defaults, contradictions return errors, and non-coherent policies reject
    // builds that lack real data-cache maintenance.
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
    let requester = format_fdt_requester(node, pci_addr);
    let explicit = inspect_chain_coherency(node, &requester)?;
    let policy = match_fdt_bus_policy(node, pci_addr.is_some());
    let effective = explicit.or(policy.default_coherency);
    validate_coherency(&requester, effective, has_dma_cache_maintenance())?;

    let windows = if policy.identity_ram {
        Some(identity_windows(&requester)?)
    } else {
        None
    };
    let coherency = if explicit.is_some() {
        None
    } else {
        policy.default_coherency
    };
    Ok(BusDmaDefaults { windows, coherency })
}

fn format_fdt_requester(node: NodeType<'_>, pci_addr: Option<PciAddress>) -> String {
    match pci_addr {
        Some(addr) => format!("{} [pci {addr}]", node.path()),
        None => node.path(),
    }
}

/// Validates that no node on the chain declares both coherency properties and
/// returns the nearest explicit declaration, if any.
fn inspect_chain_coherency(
    start: NodeType<'_>,
    requester: &str,
) -> Result<Option<DmaCoherency>, OnProbeError> {
    let mut nearest = None;
    let mut current = Some(start);
    while let Some(node) = current {
        let props = node.as_node();
        let coherent = props.get_property("dma-coherent").is_some();
        let non_coherent = props.get_property("dma-noncoherent").is_some();
        if coherent && non_coherent {
            return Err(OnProbeError::other(format!(
                "[{requester}] declares both dma-coherent and dma-noncoherent on {}",
                node.path()
            )));
        }
        if nearest.is_none() {
            if coherent {
                nearest = Some(DmaCoherency::Coherent);
            } else if non_coherent {
                nearest = Some(DmaCoherency::NonCoherent);
            }
        }
        current = node.parent();
    }
    Ok(nearest)
}

fn match_fdt_bus_policy(node: NodeType<'_>, is_pci_host: bool) -> BusPolicy {
    let root = root_of(node);
    let model = root
        .as_node()
        .get_property("model")
        .and_then(|property| property.as_str());
    let has_ls2k_bus = has_ancestor_compatible(node, "ls,nbus")
        || has_ancestor_compatible(node, "loongson,ls2k1000-pci")
        || has_ancestor_compatible(node, "loongson,ls2k-pci");
    resolve_bus_policy(
        current_target_arch(),
        model,
        |compatible| declares_compatible(root, compatible),
        has_ls2k_bus,
        is_pci_host,
    )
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

fn has_ancestor_compatible(start: NodeType<'_>, compatible: &str) -> bool {
    let mut current = Some(start);
    while let Some(node) = current {
        if declares_compatible(node, compatible) {
            return true;
        }
        current = node.parent();
    }
    false
}

fn resolve_bus_policy(
    arch: &str,
    root_model: Option<&str>,
    has_root_compatible: impl Fn(&str) -> bool,
    has_ls2k_bus: bool,
    is_pci_host: bool,
) -> BusPolicy {
    match arch {
        "aarch64" => {
            if has_root_compatible("linux,dummy-virt") && root_model == Some("linux,dummy-virt") {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::Coherent),
                }
            } else if has_root_compatible("rockchip,rk3588")
                || has_root_compatible("rockchip,rk3568")
                || has_root_compatible("rockchip,rk3576")
            {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::NonCoherent),
                }
            } else if has_root_compatible("phytium,pe2204") {
                // `/soc` explicitly declares `dma-coherent`; leave coherency
                // to firmware so nodes outside `/soc` are never assumed coherent.
                BusPolicy {
                    identity_ram: true,
                    default_coherency: None,
                }
            } else {
                BusPolicy::UNPROVEN
            }
        }
        "riscv64" => {
            if has_root_compatible("riscv-virtio") && root_model == Some("riscv-virtio,qemu") {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::Coherent),
                }
            } else if has_root_compatible("cvitek,cv181x")
                || has_root_compatible("sophgo,cv1800b")
                || has_root_compatible("sophgo,cv18xx")
                || has_root_compatible("canaan,k230")
                || has_root_compatible("starfive,jh7110")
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
                && (has_ls2k_bus || is_pci_host)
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

fn validate_coherency(
    requester: &str,
    effective: Option<DmaCoherency>,
    has_maintenance: bool,
) -> Result<(), OnProbeError> {
    if effective == Some(DmaCoherency::NonCoherent) && !has_maintenance {
        return Err(OnProbeError::other(format!(
            "[{requester}] requires non-coherent DMA cache maintenance, \
             but this build's somehal/someboot backend only emits a fence"
        )));
    }
    Ok(())
}

/// Mirrors `ax_plat::mem::MemIf::has_dma_cache_maintenance` for this platform.
fn has_dma_cache_maintenance() -> bool {
    cfg!(any(
        target_arch = "aarch64",
        all(target_arch = "riscv64", feature = "thead-mae")
    ))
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
    resolve_acpi_policy(current_target_arch(), &requester)
}

fn resolve_acpi_policy(arch: &str, requester: &str) -> Result<BusDmaDefaults, OnProbeError> {
    match arch {
        // x86_64 PCI/ACPI system-RAM DMA is architecturally cache-coherent and
        // identity-addressed when no IOMMU remaps the requester.
        "x86_64" => Ok(BusDmaDefaults {
            windows: Some(identity_windows(requester)?),
            coherency: Some(DmaCoherency::Coherent),
        }),
        // Non-x86_64 ACPI calls carry no OEM/table machine identity yet, so
        // this provider refuses to fabricate identity windows or coherency.
        _ => Ok(BusDmaDefaults::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_unverified_boards_stay_unproven() {
        assert_eq!(
            resolve_bus_policy(
                "aarch64",
                Some("BST A1000B FAD-A"),
                |c| c == "bst,a1000b",
                false,
                false,
            ),
            BusPolicy::UNPROVEN
        );
        assert_eq!(
            resolve_bus_policy(
                "riscv64",
                Some("Unknown Board"),
                |c| c == "vendor,unknown",
                false,
                false,
            ),
            BusPolicy::UNPROVEN
        );
        assert_eq!(
            resolve_bus_policy(
                "aarch64",
                Some("linux,dummy-virt"),
                |c| c == "riscv-virtio",
                false,
                false,
            ),
            BusPolicy::UNPROVEN
        );
    }

    #[test]
    fn ls2k1000_requires_soc_or_pci_bus_scope() {
        assert_eq!(
            resolve_bus_policy(
                "loongarch64",
                Some("LS2K1000-DP-V10"),
                |c| c == "loongson,ls2k",
                false,
                false,
            ),
            BusPolicy::UNPROVEN
        );
        assert_eq!(
            resolve_bus_policy(
                "loongarch64",
                Some("LS2K1000-DP-V10"),
                |c| c == "loongson,ls2k",
                true,
                false,
            ),
            BusPolicy {
                identity_ram: true,
                default_coherency: Some(DmaCoherency::Coherent),
            }
        );
    }

    #[test]
    fn non_coherent_without_maintenance_is_rejected() {
        assert!(validate_coherency("/soc/mmc", Some(DmaCoherency::NonCoherent), false).is_err());
        assert!(validate_coherency("/soc/mmc", Some(DmaCoherency::NonCoherent), true).is_ok());
        assert!(validate_coherency("/soc/usb", Some(DmaCoherency::Coherent), false).is_ok());
        assert!(validate_coherency("/soc/unknown", None, false).is_ok());
    }

    #[test]
    fn phytium_pe2204_leaves_coherency_to_firmware() {
        assert_eq!(
            resolve_bus_policy(
                "aarch64",
                Some("Phytium Pi Board"),
                |c| c == "phytium,pe2204",
                false,
                false,
            ),
            BusPolicy {
                identity_ram: true,
                default_coherency: None,
            }
        );
    }

    #[test]
    fn jh7110_and_k230_and_cv181x_default_non_coherent() {
        for compat in ["starfive,jh7110", "canaan,k230", "cvitek,cv181x"] {
            assert_eq!(
                resolve_bus_policy("riscv64", None, |c| c == compat, false, false),
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::NonCoherent),
                }
            );
        }
    }
}
