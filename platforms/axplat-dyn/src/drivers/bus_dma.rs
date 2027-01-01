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
//!   (real `maintain_dcache_to_poc` is present on `aarch64`).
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
use core::mem::size_of;

use ax_driver::platform_dma::{BusDmaDefaults, DmaBus, DmaCoherency, install_bus_dma};
use rdrive::probe::{
    OnProbeError,
    fdt::{NodeType, child_nodes},
    pci::PciAddress,
};

use super::direct_dma::{declares_compatible, identity_windows, is_enabled, root_of};

const FW_CFG_COMPATIBLE: &str = "qemu,fw-cfg-mmio";
const ACPI_RSDP_SIGNATURE: &[u8; 8] = b"RSD PTR ";
const ACPI_XSDT_SIGNATURE: &[u8; 4] = b"XSDT";
const ACPI_RSDT_SIGNATURE: &[u8; 4] = b"RSDT";
const ACPI_FADT_SIGNATURE: &[u8; 4] = b"FACP";
const QEMU_ACPI_OEM_ID: &[u8; 6] = b"BOCHS ";
const QEMU_ACPI_OEM_TABLE_ID: &[u8; 8] = b"BXPC    ";
const ACPI_SDT_HEADER_LEN: usize = 36;
const ACPI_MAX_TABLE_LEN: usize = 1 << 20;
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
    on_root_or_simple_bus: bool,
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
    let on_root_or_simple_bus = is_pci_host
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
        on_root_or_simple_bus,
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
            if has_root_compatible("linux,dummy-virt")
                && scope.has_fw_cfg_child
                && scope.on_root_or_simple_bus
            {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::Coherent),
                }
            } else if scope.on_root_or_simple_bus
                && (has_root_compatible("rockchip,rk3588")
                    || has_root_compatible("rockchip,rk3568")
                    || has_root_compatible("rockchip,rk3576"))
            {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::NonCoherent),
                }
            } else if scope.on_root_or_simple_bus && has_root_compatible("phytium,pe2204") {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: None,
                }
            } else {
                BusPolicy::UNPROVEN
            }
        }
        "riscv64" => {
            if has_root_compatible("riscv-virtio")
                && scope.has_fw_cfg_child
                && scope.on_root_or_simple_bus
            {
                BusPolicy {
                    identity_ram: true,
                    default_coherency: Some(DmaCoherency::Coherent),
                }
            } else if scope.on_root_or_simple_bus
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
    let is_qemu_acpi = somehal::rsdp_addr_phys().is_some_and(|rsdp| {
        // SAFETY: `somehal::rsdp_addr_phys` points at the retained firmware
        // RSDP mapped via `someboot::mem::phys_to_virt`.
        unsafe { is_qemu_acpi_tables(rsdp, |addr| someboot::mem::phys_to_virt(addr).cast_const()) }
    });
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

/// Checks whether the ACPI root table and FADT both carry QEMU's default OEM
/// identity (`BOCHS ` / `BXPC    `) with valid checksums.
///
/// # Safety
/// `to_virt` must map the firmware RSDP, its RSDT/XSDT, and the referenced FADT
/// as readable, immutable memory for their declared lengths.
unsafe fn is_qemu_acpi_tables(rsdp_phys: usize, to_virt: impl Fn(usize) -> *const u8) -> bool {
    if rsdp_phys == 0 {
        return false;
    }
    let Some((root_phys, entry_size)) = (unsafe { read_rsdp_root(rsdp_phys, &to_virt) }) else {
        return false;
    };
    let expected_sig = if entry_size == 8 {
        ACPI_XSDT_SIGNATURE
    } else {
        ACPI_RSDT_SIGNATURE
    };
    let Some(root_bytes) = (unsafe { read_validated_sdt(root_phys, expected_sig, &to_virt) })
    else {
        return false;
    };
    if !has_qemu_oem(root_bytes) {
        return false;
    }
    let entries = &root_bytes[ACPI_SDT_HEADER_LEN..];
    if !entries.len().is_multiple_of(entry_size) {
        return false;
    }
    for chunk in entries.chunks_exact(entry_size) {
        let addr = if entry_size == 8 {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(chunk);
            u64::from_le_bytes(buf) as usize
        } else {
            let mut buf = [0u8; 4];
            buf.copy_from_slice(chunk);
            u32::from_le_bytes(buf) as usize
        };
        if let Some(fadt_bytes) =
            unsafe { read_validated_sdt(addr, ACPI_FADT_SIGNATURE, &to_virt) }
        {
            return has_qemu_oem(fadt_bytes);
        }
    }
    false
}

unsafe fn read_rsdp_root(
    rsdp_phys: usize,
    to_virt: &impl Fn(usize) -> *const u8,
) -> Option<(usize, usize)> {
    let base = to_virt(rsdp_phys);
    if base.is_null() {
        return None;
    }
    let prefix = unsafe { core::slice::from_raw_parts(base, 20) };
    if &prefix[..8] != ACPI_RSDP_SIGNATURE || !valid_checksum(prefix) {
        return None;
    }
    let revision = prefix[15];
    if revision >= 2 {
        let ext = unsafe { core::slice::from_raw_parts(base, 36) };
        let length = u32::from_le_bytes(ext[20..24].try_into().ok()?) as usize;
        if length < 36 || length > ACPI_MAX_TABLE_LEN {
            return None;
        }
        let full = unsafe { core::slice::from_raw_parts(base, length) };
        if !valid_checksum(full) {
            return None;
        }
        let xsdt = u64::from_le_bytes(ext[24..32].try_into().ok()?);
        if xsdt != 0 {
            return usize::try_from(xsdt).ok().map(|addr| (addr, 8));
        }
    }
    let rsdt = u32::from_le_bytes(prefix[16..20].try_into().ok()?) as usize;
    (rsdt != 0).then_some((rsdt, size_of::<u32>()))
}

unsafe fn read_validated_sdt<'a>(
    phys: usize,
    expected_sig: &[u8; 4],
    to_virt: &impl Fn(usize) -> *const u8,
) -> Option<&'a [u8]> {
    if phys == 0 {
        return None;
    }
    let base = to_virt(phys);
    if base.is_null() {
        return None;
    }
    let header = unsafe { core::slice::from_raw_parts(base, ACPI_SDT_HEADER_LEN) };
    if &header[..4] != expected_sig {
        return None;
    }
    let length = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
    if !(ACPI_SDT_HEADER_LEN..=ACPI_MAX_TABLE_LEN).contains(&length) {
        return None;
    }
    // Check address arithmetic cannot wrap before forming slice.
    let _ = phys.checked_add(length - 1)?;
    let table = unsafe { core::slice::from_raw_parts(base, length) };
    valid_checksum(table).then_some(table)
}

fn has_qemu_oem(sdt_bytes: &[u8]) -> bool {
    sdt_bytes.len() >= ACPI_SDT_HEADER_LEN
        && &sdt_bytes[10..16] == QEMU_ACPI_OEM_ID
        && &sdt_bytes[16..24] == QEMU_ACPI_OEM_TABLE_ID
}

fn valid_checksum(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)) == 0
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

    fn checksum(bytes: &[u8]) -> u8 {
        bytes.iter().fold(0u8, |sum, &b| sum.wrapping_sub(b))
    }

    fn base_scope(arch: &'static str) -> FdtBusScope<'static> {
        FdtBusScope {
            arch,
            is_pci_host: false,
            on_root_or_simple_bus: true,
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
            on_root_or_simple_bus: false,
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
        assert!(is_single_node_linear_ram([(0x9000_0000, 0x2000_0000)].into_iter()));
        assert!(!is_single_node_linear_ram([(1 << 44, 0x1000)].into_iter()));
        assert!(!is_single_node_linear_ram([].into_iter()));
    }

    #[test]
    fn qemu_acpi_header_check_rejects_foreign_oem() {
        let mut fadt = [0u8; 36];
        fadt[..4].copy_from_slice(ACPI_FADT_SIGNATURE);
        fadt[4..8].copy_from_slice(&36u32.to_le_bytes());
        fadt[10..16].copy_from_slice(QEMU_ACPI_OEM_ID);
        fadt[16..24].copy_from_slice(QEMU_ACPI_OEM_TABLE_ID);
        fadt[9] = checksum(&fadt);

        let mut xsdt = [0u8; 44];
        xsdt[..4].copy_from_slice(ACPI_XSDT_SIGNATURE);
        xsdt[4..8].copy_from_slice(&44u32.to_le_bytes());
        xsdt[10..16].copy_from_slice(QEMU_ACPI_OEM_ID);
        xsdt[16..24].copy_from_slice(QEMU_ACPI_OEM_TABLE_ID);
        xsdt[36..44].copy_from_slice(&(fadt.as_ptr() as u64).to_le_bytes());
        xsdt[9] = checksum(&xsdt);

        let mut rsdp = [0u8; 36];
        rsdp[..8].copy_from_slice(ACPI_RSDP_SIGNATURE);
        rsdp[15] = 2;
        rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
        rsdp[24..32].copy_from_slice(&(xsdt.as_ptr() as u64).to_le_bytes());
        rsdp[8] = checksum(&rsdp[..20]);
        rsdp[32] = checksum(&rsdp);

        assert!(unsafe { is_qemu_acpi_tables(rsdp.as_ptr() as usize, |a| a as *const u8) });

        fadt[10..16].copy_from_slice(b"LOONGS");
        fadt[9] = 0;
        fadt[9] = checksum(&fadt);
        assert!(!unsafe { is_qemu_acpi_tables(rsdp.as_ptr() as usize, |a| a as *const u8) });
    }

    #[test]
    fn soc_defaults_stay_scoped_and_unknown_unproven() {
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
                    on_root_or_simple_bus: false,
                    ..base_scope("aarch64")
                },
                |c| c == "rockchip,rk3588"
            ),
            BusPolicy::UNPROVEN
        );
    }
}
