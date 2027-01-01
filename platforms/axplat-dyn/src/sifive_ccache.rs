//! SiFive composable cache (`sifive,ccache0`) maintenance for StarFive JH7110.
//!
//! Linux v6.12 describes the JH7110 L2 cache controller in
//! `arch/riscv/boot/dts/starfive/jh7110.dtsi` as:
//! - `compatible = "starfive,jh7110-ccache", "sifive,ccache0", "cache"`
//! - `reg = <0x0 0x2010000 0x0 0x4000>`
//! - `cache-block-size = <64>` (cross-checked against `CONFIG` offset `0x00`)
//!
//! This controller provides explicit L2 flush maintenance via `FLUSH64` at
//! offset `0x200` (matching Linux `drivers/cache/sifive_ccache.c`), which cleans
//! and invalidates cache lines to DRAM and satisfies write-back DMA ownership
//! transitions. It does NOT provide non-cacheable (NC) RAM mappings or `Svpbmt`.
//!
//! `starfive,jh7100-ccache` is intentionally rejected because Linux flags it
//! with `QUIRK_NONSTANDARD_CACHE_OPS`.

use ax_lazyinit::OnceLock;
use mmio_api::MmioAddr;
use rdrive::probe::fdt::NodeType;
use someboot::mem::{MemoryCache, MemoryDescriptor, MemoryMapping};

const SIFIVE_CCACHE_CONFIG: usize = 0x00;
const SIFIVE_CCACHE_FLUSH64: usize = 0x200;
const MIN_REG_BYTES: u64 = (SIFIVE_CCACHE_FLUSH64 + core::mem::size_of::<u64>()) as u64;
const DEFAULT_ADDRESS_CELLS: u32 = 2;
const DEFAULT_SIZE_CELLS: u32 = 1;
const MIN_LINE_LOG2: u32 = 3; // 8 bytes
const MAX_LINE_LOG2: u32 = 12; // 4096 bytes
const PAGE_SIZE_4K: usize = 4096;

#[derive(Clone, Copy)]
struct CcacheController {
    base_va: usize,
    line_size: usize,
}

static CONTROLLER: OnceLock<CcacheController> = OnceLock::new();

/// Probes the FDT for a unique, enabled SiFive `ccache0` controller and maps it.
///
/// Leaves maintenance unavailable if no supported controller is present or any
/// hardware/DT invariant fails validation.
pub(crate) fn init_from_fdt() {
    if CONTROLLER.get().is_some() {
        return;
    }
    let Some(fdt) = rdrive::fdt_ref() else {
        return;
    };
    match init_controller_from_fdt(fdt) {
        Ok(Some(controller)) => {
            let _ = CONTROLLER.call_once(|| controller);
            info!(
                "axplat-dyn: sifive-ccache initialized (line_size={})",
                controller.line_size
            );
        }
        Ok(None) => {}
        Err(reason) => {
            warn!("axplat-dyn: sifive-ccache unavailable: {reason}");
        }
    }
}

/// Reports whether a validated SiFive `ccache0` controller is ready for DMA maintenance.
pub(crate) fn is_ready() -> bool {
    CONTROLLER.get().is_some()
}

/// Flushes (cleans and invalidates) the virtual range through `ccache0` when initialized.
///
/// Returns `true` if `ccache0` handled the range, or `false` if no controller was
/// initialized so the caller can fall back to the default fence-only path.
///
/// Matches Linux `drivers/cache/sifive_ccache.c`: `FLUSH64` performs a unified
/// clean-and-invalidate of each physical cache line covering the range, ordered
/// by full I/O-and-memory fences before and after every write.
pub(crate) fn flush_range(vaddr: usize, size: usize) -> bool {
    let Some(controller) = CONTROLLER.get() else {
        return false;
    };
    if size == 0 {
        return true;
    }
    flush_virtual_range(*controller, vaddr, size);
    true
}

fn init_controller_from_fdt(fdt: &rdrive::Fdt) -> Result<Option<CcacheController>, &'static str> {
    let Some(node) = find_unique_controller(fdt)? else {
        return Ok(None);
    };
    let (base, size) = parse_reg_window(node)?;
    validate_reg_window(base, size, somehal::mem::memory_map())?;
    let dt_line_size = parse_cache_block_size(node)?;
    let size_usize = usize::try_from(size).map_err(|_| "reg size overflows usize")?;
    let mmio = axklib::mmio::ioremap_raw(MmioAddr::from(base), size_usize)
        .map_err(|_| "ioremap_raw failed for ccache registers")?;
    let raw_cfg = mmio.read::<u32>(SIFIVE_CCACHE_CONFIG);
    let line_size = decode_ccache_config(raw_cfg, dt_line_size)?;
    // Keep the controller permanently mapped for the lifetime of `CONTROLLER`.
    // `KlibMmio::iounmap` is a no-op; extracting the base VA via `as_ptr` is
    // valid because the mapping is never retired while `is_ready()` is true.
    let base_va = mmio.as_ptr() as usize;
    Ok(Some(CcacheController { base_va, line_size }))
}

fn find_unique_controller<'a>(fdt: &'a rdrive::Fdt) -> Result<Option<NodeType<'a>>, &'static str> {
    let mut found = None;
    for node in fdt.all_nodes() {
        let compatibles = node.as_node().compatibles();
        if !compatible_is_supported(compatibles) {
            continue;
        }
        if !crate::drivers::is_enabled(node) {
            continue;
        }
        if found.replace(node).is_some() {
            return Err("multiple enabled sifive-ccache nodes found");
        }
    }
    Ok(found)
}

fn compatible_is_supported<'a>(compatibles: impl Iterator<Item = &'a str>) -> bool {
    let mut has_supported = false;
    for compatible in compatibles {
        if compatible == "starfive,jh7100-ccache" {
            return false;
        }
        if matches!(compatible, "starfive,jh7110-ccache" | "sifive,ccache0") {
            has_supported = true;
        }
    }
    has_supported
}

fn parse_reg_window(node: NodeType<'_>) -> Result<(u64, u64), &'static str> {
    let parent = node.parent().ok_or("ccache node has no parent")?;
    let addr_cells = read_cell_width(parent, "#address-cells", DEFAULT_ADDRESS_CELLS)?;
    let size_cells = read_cell_width(parent, "#size-cells", DEFAULT_SIZE_CELLS)?;
    let reg = node
        .as_node()
        .get_property("reg")
        .ok_or("ccache node missing reg property")?;
    let entry_bytes = 4 * (addr_cells + size_cells) as usize;
    if reg.data.len() != entry_bytes {
        return Err("ccache reg property does not contain exactly one window");
    }
    let mut reader = reg.as_reader();
    let base = reader
        .read_cells(addr_cells as usize)
        .ok_or("truncated ccache reg base")?;
    let size = reader
        .read_cells(size_cells as usize)
        .ok_or("truncated ccache reg size")?;
    Ok((base, size))
}

fn read_cell_width(node: NodeType<'_>, property: &str, default: u32) -> Result<u32, &'static str> {
    let Some(prop) = node.as_node().get_property(property) else {
        return Ok(default);
    };
    let width = prop.get_u32().ok_or("invalid cell width property")?;
    if !(1..=2).contains(&width) {
        return Err("unsupported cell width for ccache reg window");
    }
    Ok(width)
}

fn validate_reg_window(
    base: u64,
    size: u64,
    memory_map: &[MemoryDescriptor],
) -> Result<(), &'static str> {
    if size < MIN_REG_BYTES {
        return Err("ccache reg window too small for CONFIG and FLUSH64");
    }
    if !base.is_multiple_of(core::mem::size_of::<u64>() as u64) {
        return Err("ccache reg base is not 8-byte aligned");
    }
    let end = base
        .checked_add(size)
        .ok_or("ccache reg window overflows")?;
    for descriptor in memory_map {
        if descriptor.mapping.cache() != Some(MemoryCache::Normal) {
            continue;
        }
        let d_start = descriptor.physical_start as u64;
        let d_end = d_start
            .checked_add(descriptor.size_in_bytes as u64)
            .ok_or("memory map descriptor overflows")?;
        if base < d_end && d_start < end {
            return Err("ccache reg window overlaps normal RAM");
        }
    }
    Ok(())
}

fn parse_cache_block_size(node: NodeType<'_>) -> Result<Option<usize>, &'static str> {
    let Some(prop) = node.as_node().get_property("cache-block-size") else {
        return Ok(None);
    };
    let value = prop.get_u32().ok_or("invalid cache-block-size property")?;
    let size = usize::try_from(value).map_err(|_| "cache-block-size overflows usize")?;
    if !is_valid_line_size(size) {
        return Err("unsupported cache-block-size value");
    }
    Ok(Some(size))
}

fn decode_ccache_config(raw_cfg: u32, dt_line_size: Option<usize>) -> Result<usize, &'static str> {
    let banks = raw_cfg & 0xff;
    let ways = (raw_cfg >> 8) & 0xff;
    let blks_log2 = (raw_cfg >> 24) & 0xff;
    if banks == 0 || ways == 0 {
        return Err("ccache CONFIG reports zero banks or ways");
    }
    if !(MIN_LINE_LOG2..=MAX_LINE_LOG2).contains(&blks_log2) {
        return Err("ccache CONFIG reports unsupported cache line size");
    }
    let hw_line_size = 1usize << blks_log2;
    if let Some(dt_size) = dt_line_size
        && dt_size != hw_line_size
    {
        return Err("ccache CONFIG line size disagrees with cache-block-size");
    }
    Ok(hw_line_size)
}

fn is_valid_line_size(size: usize) -> bool {
    size.is_power_of_two()
        && ((1usize << MIN_LINE_LOG2)..=(1usize << MAX_LINE_LOG2)).contains(&size)
}

fn flush_virtual_range(controller: CcacheController, start_va: usize, size: usize) {
    let _ = start_va
        .checked_add(size)
        .expect("sifive-ccache: DMA virtual range overflows");
    let memory_map = somehal::mem::memory_map();
    let mut current_va = start_va;
    let mut remaining = size;
    // Order prior CPU memory accesses before the first L2 flush command.
    io_barrier();
    while remaining != 0 {
        // DMA pages use the stable boot map. Never walk a live, possibly
        // changing page-table root or dereference a firmware-provided PTE.
        let pa = someboot::mem::try_virt_to_phys(current_va as *const u8)
            .expect("sifive-ccache: DMA buffer outside boot RAM") as u64;
        let chunk = remaining.min(PAGE_SIZE_4K - current_va % PAGE_SIZE_4K);
        assert!(
            is_cacheable_phys_range(pa, chunk as u64, memory_map),
            "sifive-ccache: DMA buffer outside normal RAM"
        );
        flush_phys_lines(controller.base_va, controller.line_size, pa, chunk as u64);
        current_va = current_va
            .checked_add(chunk)
            .expect("sifive-ccache: virtual cursor overflows");
        remaining -= chunk;
    }
}

fn is_cacheable_phys_range(start: u64, len: u64, memory_map: &[MemoryDescriptor]) -> bool {
    let Some(end) = start.checked_add(len) else {
        return false;
    };
    let mut cursor = start;
    while cursor < end {
        let mut advanced = false;
        for descriptor in memory_map {
            let MemoryMapping::Mapped {
                cache: MemoryCache::Normal,
                ..
            } = descriptor.mapping
            else {
                continue;
            };
            let d_start = descriptor.physical_start as u64;
            let Some(d_end) = d_start.checked_add(descriptor.size_in_bytes as u64) else {
                return false;
            };
            if cursor >= d_start && cursor < d_end {
                cursor = d_end.min(end);
                advanced = true;
                break;
            }
        }
        if !advanced {
            return false;
        }
    }
    true
}

fn flush_phys_lines(base_va: usize, line_size: usize, pa: u64, len: u64) {
    let (start_line, end) = align_flush_range(pa, len, line_size)
        .expect("sifive-ccache: physical flush range overflows");
    let flush64_ptr = (base_va + SIFIVE_CCACHE_FLUSH64) as *mut u64;
    let step = line_size as u64;
    let mut line = start_line;
    while line < end {
        // SAFETY: `base_va` maps the validated `sifive,ccache0` register window
        // (`size >= 0x208`), and `line` is `line_size`-aligned inside normal RAM.
        unsafe { core::ptr::write_volatile(flush64_ptr, line) };
        io_barrier();
        let Some(next) = line.checked_add(step) else {
            break;
        };
        line = next;
    }
}

fn align_flush_range(pa: u64, len: u64, line_size: usize) -> Option<(u64, u64)> {
    if len == 0 || !is_valid_line_size(line_size) {
        return None;
    }
    let mask = line_size as u64 - 1;
    let start_line = pa & !mask;
    let end = pa.checked_add(len)?;
    Some((start_line, end))
}

#[inline]
fn io_barrier() {
    // Matches Linux `mb()` in `drivers/cache/sifive_ccache.c`.
    // SAFETY: ordering fence has no memory or register side effects beyond ordering.
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack, preserves_flags)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatible_filter_rejects_jh7100_quirk() {
        assert!(compatible_is_supported(
            ["starfive,jh7110-ccache", "sifive,ccache0", "cache"].into_iter()
        ));
        assert!(compatible_is_supported(["sifive,ccache0"].into_iter()));
        assert!(!compatible_is_supported(
            ["starfive,jh7100-ccache", "sifive,ccache0"].into_iter()
        ));
        assert!(!compatible_is_supported(["cache"].into_iter()));
    }

    #[test]
    fn config_decoder_checks_hw_and_dt_line_size() {
        // 4 banks, 16 ways, 11 set bits (2048 sets), 6 block bits (64B line)
        let jh7110_cfg = 4u32 | (16u32 << 8) | (11u32 << 16) | (6u32 << 24);
        assert_eq!(decode_ccache_config(jh7110_cfg, Some(64)), Ok(64));
        assert_eq!(decode_ccache_config(jh7110_cfg, None), Ok(64));
        assert!(decode_ccache_config(jh7110_cfg, Some(32)).is_err());
        assert!(decode_ccache_config(0, None).is_err());
        assert!(decode_ccache_config(4u32 | (16u32 << 8) | (2u32 << 24), None).is_err());
    }

    #[test]
    fn reg_window_validator_rejects_short_unaligned_and_overlapping_ram() {
        let ram = [MemoryDescriptor {
            physical_start: 0x4000_0000,
            size_in_bytes: 0x1000_0000,
            memory_type: someboot::mem::MemoryType::Free,
            mapping: MemoryMapping::Mapped {
                cache: MemoryCache::Normal,
                writable: true,
                executable: false,
            },
        }];
        assert!(is_cacheable_phys_range(0x4fff_fff0, 16, &ram));
        assert!(!is_cacheable_phys_range(0x4fff_fff0, 17, &ram));
        assert!(!is_cacheable_phys_range(u64::MAX, 2, &ram));
        assert!(validate_reg_window(0x0201_0000, 0x4000, &ram).is_ok());
        assert!(validate_reg_window(0x0201_0000, 0x200, &ram).is_err());
        assert!(validate_reg_window(0x0201_0004, 0x4000, &ram).is_err());
        assert!(validate_reg_window(0x4000_1000, 0x4000, &ram).is_err());
        assert!(validate_reg_window(u64::MAX - 0x100, 0x4000, &ram).is_err());
    }

    #[test]
    fn align_flush_range_handles_partial_and_overflow() {
        assert_eq!(
            align_flush_range(0x8000_0010, 0x20, 64),
            Some((0x8000_0000, 0x8000_0030))
        );
        assert_eq!(
            align_flush_range(0x8000_0020, 0x40, 64),
            Some((0x8000_0000, 0x8000_0060))
        );
        assert_eq!(align_flush_range(u64::MAX - 3, 8, 64), None);
        assert_eq!(align_flush_range(0x8000_0000, 0, 64), None);
    }
}
