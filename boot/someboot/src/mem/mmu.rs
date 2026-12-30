//! Boot-time page-table construction and mapping operations.

use core::ops::Range;

use page_table_generic::{MapConfig, PageTable};
pub use page_table_generic::{PagingError, PagingResult};

use crate::{boot_cell::BootCell, mem::ram::Ram};

/// Page table parameterized by the active architecture and a frame allocator.
pub type ArchPageTable<A> = PageTable<<crate::arch::Arch as crate::ArchTrait>::P, A>;

/// Page-table leaf entry type used by the active architecture.
pub type ArchPte = <<crate::arch::Arch as crate::ArchTrait>::P as page_table_generic::TableMeta>::P;

use super::MemoryCache;

/// Boot-time leaf descriptor attributes interpreted by each architecture.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PteConfig {
    /// Whether the mapping permits readable accesses.
    pub read: bool,
    /// Whether the mapping permits write accesses.
    pub writable: bool,
    /// Whether the mapping permits instruction fetches.
    pub executable: bool,
    /// Whether the mapping is accessible to lower-privilege execution.
    pub lower: bool,
    /// Whether the page-table entry is marked dirty.
    pub dirty: bool,
    /// Whether the mapping is global across address-space switches.
    pub global: bool,
    /// Cacheability attributes applied to the mapped memory.
    pub cache: MemoryCache,
}

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64", test))]
fn riscv_boot_mapping(
    virtual_start: usize,
    physical: core::ops::Range<usize>,
    attr: MemoryCache,
    width: u32,
) -> Result<page_table_generic::MapConfig<PteConfig>, super::NoMapError> {
    let size = physical
        .end
        .checked_sub(physical.start)
        .filter(|&size| size != 0)
        .ok_or(super::NoMapError::InvalidRange)?;
    // Sv32 encodes 34-bit physical addresses; Sv39/Sv48/Sv57 encode 56-bit
    // addresses. Do not accept an endpoint that the format cannot encode.
    let physical_limit = 1u64 << if width == 32 { 34 } else { 56 };
    if physical.end as u64 > physical_limit {
        return Err(super::NoMapError::InvalidRange);
    }
    table_range(virtual_start, size, width, false)?;
    Ok(page_table_generic::MapConfig {
        vaddr: virtual_start.into(),
        paddr: physical.start.into(),
        size,
        pte: PteConfig {
            read: true,
            writable: true,
            executable: attr != MemoryCache::Device,
            cache: attr,
            ..Default::default()
        },
        allow_huge: true,
        flush: false,
    })
}

#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn sv39_boot_mapping(
    virtual_start: usize,
    physical: core::ops::Range<usize>,
    attr: MemoryCache,
) -> Result<page_table_generic::MapConfig<PteConfig>, super::NoMapError> {
    riscv_boot_mapping(virtual_start, physical, attr, 39)
}

#[cfg(any(target_arch = "riscv32", test))]
pub(crate) fn sv32_boot_mapping(
    virtual_start: usize,
    physical: core::ops::Range<usize>,
    attr: MemoryCache,
) -> Result<page_table_generic::MapConfig<PteConfig>, super::NoMapError> {
    riscv_boot_mapping(virtual_start, physical, attr, 32)
}

#[cfg(not(target_arch = "loongarch64"))]
pub(crate) fn apply_mapping_policy(
    pte: &mut PteConfig,
    policy: super::MemoryMapping,
) -> Result<(), super::NoMapError> {
    use super::MemoryMapping;
    let MemoryMapping::Mapped {
        cache,
        writable,
        executable,
    } = policy
    else {
        return Err(super::NoMapError::ReservationConflict);
    };
    pte.cache = cache;
    pte.writable = writable;
    pte.executable = executable;
    Ok(())
}

// The widest backend emits two aliases per inventory record. The extra
// requests cover the image, per-CPU area, and up to two console aliases (or the EFI stack).
const MAX_BOOT_MAPPINGS: usize = 2 * super::MEMORY_MAP_CAPACITY + 2 + 2;
pub(crate) struct MappingInputs<'a> {
    pub(crate) excluded: &'a super::NoMapRegions,
    pub(crate) kernel: Range<usize>,
    pub(crate) kernel_va: usize,
    #[cfg(not(target_arch = "loongarch64"))]
    pub(crate) percpu: Range<usize>,
    #[cfg(any(
        target_arch = "aarch64",
        target_arch = "riscv32",
        target_arch = "riscv64"
    ))]
    pub(crate) uart: Option<&'a super::MemoryDescriptor>,
    #[cfg(target_arch = "loongarch64")]
    pub(crate) native_stack: Option<Range<usize>>,
}

type MappingRequests = heapless::Vec<BootMappingRequest, MAX_BOOT_MAPPINGS>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MappingPurpose {
    Memory(super::MemoryType),
    #[cfg(target_arch = "loongarch64")]
    FirmwareStack,
    #[cfg(any(
        target_arch = "aarch64",
        target_arch = "riscv32",
        target_arch = "riscv64"
    ))]
    RuntimeDevice,
    #[cfg(any(
        target_arch = "aarch64",
        target_arch = "riscv32",
        target_arch = "riscv64"
    ))]
    Console,
}

impl MappingPurpose {
    fn name(self) -> &'static str {
        match self {
            Self::Memory(kind) => match kind {
                super::MemoryType::Free => "Free",
                super::MemoryType::Ram => "Ram",
                super::MemoryType::Reserved => "Reserved",
                super::MemoryType::FirmwareRuntime => "EFI runtime",
                super::MemoryType::Mmio => "Mmio",
                super::MemoryType::KImage => "KImage",
                super::MemoryType::PerCpuData => "PerCpu",
                super::MemoryType::BootData => "BootData",
                super::MemoryType::ReclaimableInitramfs => "Initramfs",
                super::MemoryType::BootReclaimable => "BootReclaimable",
            },
            #[cfg(target_arch = "loongarch64")]
            Self::FirmwareStack => "EFI stack",
            #[cfg(any(
                target_arch = "aarch64",
                target_arch = "riscv32",
                target_arch = "riscv64"
            ))]
            Self::RuntimeDevice => "EFI runtime MMIO",
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            Self::Console => "Console",
            #[cfg(target_arch = "aarch64")]
            Self::Console => "Debug serial",
        }
    }
}

#[derive(Clone, Copy)]
struct BootMappingRequest {
    purpose: MappingPurpose,
    config: MapConfig<PteConfig>,
    table_address: usize,
}

fn record_boot_mapping(
    requests: &mut MappingRequests,
    purpose: MappingPurpose,
    config: MapConfig<PteConfig>,
) -> Result<(), super::NoMapError> {
    if !config.size.is_multiple_of(crate::consts::PAGE_SIZE) {
        return Err(super::NoMapError::InvalidRange);
    }
    let table_address = boot_table_range(config.vaddr.as_usize(), config.size)?.start;
    requests
        .push(BootMappingRequest {
            purpose,
            config,
            table_address,
        })
        .map_err(|_| super::NoMapError::Capacity)
}

struct MappingWorkspace {
    occupied: bool,
    requests: MappingRequests,
}

static WORKSPACE: BootCell<MappingWorkspace> = BootCell::new(MappingWorkspace {
    occupied: false,
    requests: MappingRequests::new(),
});

/// Exclusive ownership of the boot CPU's mapping request workspace.
#[derive(Debug)]
pub(crate) struct MappingPlan {
    #[cfg(target_arch = "aarch64")]
    secondary: Option<crate::arch::paging::secondary::TransitionPlan>,
}

impl MappingPlan {
    /// # Safety
    /// Only the boot CPU may acquire this workspace, outside fit or install.
    pub(crate) unsafe fn acquire() -> Result<Self, super::NoMapError> {
        // SAFETY: the caller excludes concurrent access and live borrows.
        unsafe {
            WORKSPACE.update(|workspace| {
                if workspace.occupied {
                    return Err(super::NoMapError::MappingPlanBusy);
                }
                workspace.occupied = true;
                Ok(Self {
                    #[cfg(target_arch = "aarch64")]
                    secondary: None,
                })
            })
        }
    }

    pub(crate) fn select(
        &mut self,
        map: super::BootMapView<'_>,
        excluded: &super::NoMapRegions,
        kernel: &Range<usize>,
        fdt: Option<core::alloc::Layout>,
        platform: &super::BootPlatform,
        _uart: Option<&super::MemoryDescriptor>,
    ) -> Result<super::ram::BootAllocations, super::NoMapError> {
        let kernel_va = super::__kimage_va(kernel.start) as usize;
        super::ram::select_boot_allocations(map.iter(), excluded, fdt, platform.cpus, |plan| {
            let inputs = MappingInputs {
                excluded,
                kernel: kernel.clone(),
                kernel_va,
                #[cfg(not(target_arch = "loongarch64"))]
                percpu: plan.percpu.clone(),
                #[cfg(any(
                    target_arch = "aarch64",
                    target_arch = "riscv32",
                    target_arch = "riscv64"
                ))]
                uart: _uart,
                #[cfg(target_arch = "loongarch64")]
                native_stack: platform.inputs.native_stack.clone(),
            };
            #[cfg(target_arch = "aarch64")]
            {
                self.secondary = Some(
                    crate::arch::paging::secondary::plan(&inputs)
                        .map_err(|_| super::NoMapError::InvalidRange)?,
                );
            }
            self.fit(plan, |requests| {
                crate::arch::visit_boot_mappings(map, &inputs, |purpose, mapping| {
                    record_boot_mapping(requests, purpose, mapping)
                })
            })
        })
    }

    fn fit(
        &mut self,
        mut allocations: super::ram::BootAllocations,
        generate: impl FnOnce(&mut MappingRequests) -> Result<(), super::NoMapError>,
    ) -> Result<super::ram::BootAllocations, super::NoMapError> {
        use super::NoMapError;

        // SAFETY: this plan owns the workspace. The generator reads inputs and
        // can append requests only through the supplied closure.
        let frames = unsafe {
            WORKSPACE.update(|workspace| {
                let requests = &mut workspace.requests;
                requests.clear();
                generate(requests)?;
                mapping_frames(requests)
            })
        }?;
        #[cfg(target_arch = "aarch64")]
        let frames = if let Some(plan) = &self.secondary {
            let extra = plan.frames().map_err(|_| NoMapError::InvalidRange)?;
            frames.checked_add(extra).ok_or(NoMapError::InvalidRange)?
        } else {
            frames
        };
        let table_bytes = frames
            .checked_mul(crate::consts::PAGE_SIZE)
            .ok_or(NoMapError::InvalidRange)?;
        let end = allocations
            .tables
            .start
            .checked_add(table_bytes)
            .ok_or(NoMapError::InvalidRange)?;
        if end > allocations.tables.end {
            return Err(NoMapError::Capacity);
        }
        allocations.tables.end = end;
        Ok(allocations)
    }

    /// Checks the actual frozen translation, including aliases that share a root.
    #[cfg(not(target_arch = "loongarch64"))]
    pub(crate) fn maps_range(
        &self,
        va: usize,
        physical: Range<usize>,
        policy: super::MemoryMapping,
    ) -> bool {
        let mut expected = PteConfig::default();
        if apply_mapping_policy(&mut expected, policy).is_err() {
            return false;
        }
        let Some(length) = physical
            .end
            .checked_sub(physical.start)
            .filter(|&len| len != 0)
        else {
            return false;
        };
        let Ok(keys) = boot_table_range(va, length) else {
            return false;
        };
        let requests = WORKSPACE.requests.as_slice();
        let first = requests.partition_point(|r| {
            r.table_address
                .checked_add(r.config.size)
                .is_some_and(|end| end <= keys.start)
        });
        let mut cursor = keys.start;
        for request in &requests[first..] {
            let Some(request_end) = request.table_address.checked_add(request.config.size) else {
                return false;
            };
            let (Some(request_offset), Some(key_offset)) = (
                cursor.checked_sub(request.table_address),
                cursor.checked_sub(keys.start),
            ) else {
                return false;
            };
            let Some(actual) = request.config.paddr.as_usize().checked_add(request_offset) else {
                return false;
            };
            let Some(expected_physical) = physical.start.checked_add(key_offset) else {
                return false;
            };
            if request.table_address > cursor
                || !request.config.pte.read
                || request.config.pte.cache != expected.cache
                || request.config.pte.writable != expected.writable
                || request.config.pte.executable != expected.executable
                || actual != expected_physical
            {
                return false;
            }
            cursor = request_end;
            if cursor >= keys.end {
                return true;
            }
        }
        false
    }

    /// Reuse the frozen EFI runtime aliases without making them global across CR3 switches.
    #[cfg(all(target_arch = "x86_64", efi))]
    pub(crate) fn runtime_aliases(&self) -> impl Iterator<Item = MapConfig<PteConfig>> + '_ {
        WORKSPACE.requests.iter().filter_map(|request| {
            let mut config = request.config;
            if request.purpose != MappingPurpose::Memory(super::MemoryType::FirmwareRuntime)
                || config.vaddr.as_usize() != super::__va(config.paddr.as_usize()) as usize
            {
                return None;
            }
            config.pte.global = false;
            Some(config)
        })
    }

    pub(crate) fn build(self) -> PagingResult<ArchPageTable<Ram>> {
        #[cfg(target_arch = "aarch64")]
        let (plan, secondary) = {
            let mut plan = self;
            let secondary = plan
                .secondary
                .take()
                .expect("selected AArch64 boot mappings");
            (plan, secondary)
        };
        #[cfg(not(target_arch = "aarch64"))]
        let plan = self;
        let mut table = new_boot_table();
        plan.install(&mut table, |request| {
            let config = &request.config;
            crate::console::print_mapping(
                request.purpose.name(),
                config.vaddr.as_usize(),
                config.paddr.as_usize(),
                config.size,
            );
        })?;
        #[cfg(target_arch = "aarch64")]
        secondary.install()?;
        // SAFETY: the boot CPU has finished allocating frames and no
        // runtime consumer has observed the physical inventory yet.
        unsafe {
            super::MEMORY_MAP
                .update(|map| super::finish_table_allocation(map, super::ram::used_range()));
        }
        Ok(table)
    }

    fn install<A: page_table_generic::FrameAllocator>(
        self,
        table: &mut ArchPageTable<A>,
        mut mapped: impl FnMut(&BootMappingRequest),
    ) -> PagingResult {
        for request in WORKSPACE.requests.iter() {
            table.map(&request.config)?;
            mapped(request);
        }
        Ok(())
    }
}

impl Drop for MappingPlan {
    fn drop(&mut self) {
        // SAFETY: the last reference into the workspace is confined to build
        // or fit. Dropping the plan also discards an unsuccessful EFI attempt.
        unsafe {
            WORKSPACE.update(|workspace| {
                workspace.requests.clear();
                workspace.occupied = false;
            });
        }
    }
}

fn boot_table_range(start: usize, size: usize) -> Result<Range<usize>, super::NoMapError> {
    let width = if cfg!(target_arch = "riscv64") {
        39
    } else if cfg!(target_arch = "riscv32") {
        32
    } else {
        48
    };
    table_range(start, size, width, cfg!(target_arch = "aarch64"))
}

fn table_range(
    start: usize,
    size: usize,
    width: u32,
    shared_root: bool,
) -> Result<Range<usize>, super::NoMapError> {
    use super::NoMapError;
    let end = start
        .checked_add(size)
        .filter(|&end| end > start)
        .ok_or(NoMapError::InvalidRange)?;
    if width >= usize::BITS {
        return Ok(start..end);
    }
    let lower_end = 1usize << width;
    if width == 32 {
        // Sv32 uses the full 32-bit virtual-address space without sign extension.
        if start >= lower_end || end > lower_end {
            return Err(NoMapError::InvalidRange);
        }
        return Ok(start..end);
    }
    let upper_start = usize::MAX - lower_end + 1;
    let canonical = if shared_root {
        end <= lower_end || start >= upper_start
    } else {
        end <= lower_end / 2 || start > usize::MAX - lower_end / 2
    };
    if !canonical {
        return Err(NoMapError::InvalidRange);
    }
    let key = start & (lower_end - 1);
    let key_end = key.checked_add(size).ok_or(NoMapError::InvalidRange)?;
    Ok(key..key_end)
}

fn mapping_frames(requests: &mut MappingRequests) -> Result<usize, super::NoMapError> {
    use super::NoMapError;

    requests.sort_unstable_by_key(|request| request.table_address);
    let equivalent = |right: &BootMappingRequest, left: &BootMappingRequest| {
        right.table_address == left.table_address
            && right.purpose == left.purpose
            && right.config.paddr == left.config.paddr
            && right.config.size == left.config.size
            && right.config.pte == left.config.pte
            && right.config.allow_huge == left.config.allow_huge
            && right.config.flush == left.config.flush
    };
    let mut previous = None;
    requests.retain(|request| {
        if previous
            .as_ref()
            .is_some_and(|last| equivalent(request, last))
        {
            return false;
        }
        previous = Some(*request);
        true
    });
    let mut previous_end = 0;
    let mut frames = 1usize;
    for request in requests.iter() {
        if request.table_address < previous_end {
            return Err(NoMapError::ReservationConflict);
        }
        previous_end = request
            .table_address
            .checked_add(request.config.size)
            .ok_or(NoMapError::InvalidRange)?;
        let count = ArchPageTable::<Ram>::mapping_table_frames(&request.config)
            .map_err(|_| NoMapError::InvalidRange)?;
        frames = frames.checked_add(count).ok_or(NoMapError::InvalidRange)?;
    }
    Ok(frames)
}

static BOOT_TABLE: BootCell<Option<ArchPageTable<Ram>>> = BootCell::new(None);

pub(crate) fn new_boot_table() -> ArchPageTable<Ram> {
    ArchPageTable::<Ram>::new(Ram).unwrap_or_else(|error| {
        crate::entry::abort_boot(format_args!(
            "failed to allocate the boot page table: {error}"
        ))
    })
}

/// Creates an architecture page table backed by `allocator`.
///
/// Returns a [`PagingError`] if the root page-table allocation fails.
pub fn new_page_table<A: page_table_generic::FrameAllocator>(
    allocator: A,
) -> Result<ArchPageTable<A>, PagingError> {
    ArchPageTable::<A>::new(allocator)
}

pub(crate) fn set_boot_table(table: ArchPageTable<Ram>) {
    // SAFETY: the primary installs the table before enabling paging or
    // publishing secondary boot metadata.
    unsafe {
        BOOT_TABLE.update(|current| {
            assert!(current.is_none(), "boot page table already installed");
            *current = Some(table);
        });
    }
}

pub(crate) fn boot_table_addr() -> usize {
    BOOT_TABLE
        .as_ref()
        .map_or(0, |table| table.root_paddr().as_usize())
}

/// Checks every page through the address the relocated console will use.
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "riscv32",
    target_arch = "riscv64"
))]
pub(crate) fn verify_uart_mapping(
    table: &ArchPageTable<Ram>,
    region: &super::MemoryDescriptor,
    virt: usize,
) -> PagingResult {
    virt.checked_add(region.size_in_bytes)
        .ok_or_else(|| PagingError::address_overflow("early UART virtual window"))?;
    region
        .physical_start
        .checked_add(region.size_in_bytes)
        .ok_or_else(|| PagingError::address_overflow("early UART physical window"))?;
    for offset in (0..region.size_in_bytes).step_by(crate::consts::PAGE_SIZE) {
        let address = virt
            .checked_add(offset)
            .ok_or_else(|| PagingError::address_overflow("early UART virtual window"))?;
        let expected_physical = region
            .physical_start
            .checked_add(offset)
            .ok_or_else(|| PagingError::address_overflow("early UART physical window"))?;
        let (phys, flags, _) = table.query(address.into())?;
        // RISC-V without the MAE extension relies on the device's PMA.
        let check_device = cfg!(any(target_arch = "aarch64", feature = "thead-mae"));
        if phys.as_usize() != expected_physical
            || !flags.read
            || !flags.writable
            || flags.executable
            || flags.lower
            || (check_device && flags.cache != MemoryCache::Device)
        {
            return Err(PagingError::invalid_range("invalid boot UART page mapping"));
        }
    }
    Ok(())
}

/// Reports whether the calling CPU currently has paging enabled.
pub fn is_mmu_enabled() -> bool {
    <crate::arch::Arch as crate::ArchTrait>::is_mmu_enabled()
}

pub(crate) fn is_kernel_relocated() -> bool {
    <crate::arch::Arch as crate::ArchTrait>::is_kernel_relocated_at(
        is_kernel_relocated as *const () as usize,
    )
}

/// Mapping and unmapping operations on boot page tables.
pub trait PageTableOp {
    /// Maps a virtual address range to a physical address range.
    fn map(&mut self, config: &page_table_generic::MapConfig<PteConfig>) -> PagingResult;

    /// Removes the mapping of `size` bytes starting at `start_vaddr`.
    fn unmap(&mut self, start_vaddr: page_table_generic::VirtAddr, size: usize)
    -> PagingResult<()>;
}

#[cfg(test)]
mod tests {
    use page_table_generic::{MapConfig, TableMeta, VirtAddr};

    use super::PteConfig;
    use crate::mem::{GB, MB, MemoryDescriptor, MemoryType, ram};

    #[derive(Clone, Copy)]
    struct ThreeLevelPages;

    impl TableMeta for ThreeLevelPages {
        type P = super::ArchPte;

        const PAGE_SIZE: usize = crate::consts::PAGE_SIZE;
        const LEVEL_BITS: &[usize] = &[9, 9, 9];
        const MAX_BLOCK_LEVEL: usize = 1;

        fn flush(_vaddr: Option<VirtAddr>) {}
    }

    #[test]
    fn sv39_boot_mappings_stay_within_one_canonical_half() {
        let half = 1usize << 38;
        let high = usize::MAX - half + 1;
        let page = crate::consts::PAGE_SIZE;
        let mapping =
            |start, len| super::sv39_boot_mapping(start, 0..len, super::MemoryCache::Normal);
        assert!(mapping(half - page, page).is_ok());
        assert!(mapping(high, page).is_ok());
        let device =
            super::sv39_boot_mapping(high + page, page..2 * page, super::MemoryCache::Device)
                .unwrap();
        assert_eq!(device.pte.cache, super::MemoryCache::Device);
        assert!(device.pte.read && device.pte.writable && !device.pte.executable);
        for (start, len) in [
            (half, page),
            (half - page, 2 * page),
            (0, high + page),
            (high - page, page),
        ] {
            assert!(mapping(start, len).is_err());
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn sv32_boot_mappings_check_virtual_and_physical_endpoints() {
        let page = crate::consts::PAGE_SIZE;
        let mapping =
            |va, physical| super::sv32_boot_mapping(va, physical, super::MemoryCache::Normal);
        let high = 0xffff_f000usize;
        let valid = mapping(high, high..high + page).unwrap();
        assert_eq!(valid.vaddr.as_usize(), high);
        assert_eq!(valid.paddr.as_usize(), high);
        assert_eq!(valid.size, page);
        assert!(mapping(0, page..page).is_err());
        assert!(mapping(0, page..0).is_err());
        assert!(mapping(usize::MAX - page + 1, 0..page).is_err());
        assert!(mapping(high, high..high + 2 * page).is_err());
        let last_pa = 0x3_ffff_f000usize;
        assert!(mapping(0, last_pa..last_pa + page).is_ok());
        assert!(mapping(0, last_pa + page..last_pa + 2 * page).is_err());
    }

    #[test]
    fn relocated_kernel_alias_must_leave_identity_mappings_intact() {
        let ram = MapConfig {
            vaddr: (32 * MB).into(),
            paddr: (32 * MB).into(),
            size: 2 * MB,
            pte: PteConfig::default(),
            allow_huge: true,
            flush: false,
        };
        let mut kernel = MapConfig {
            vaddr: (33 * MB).into(),
            paddr: (64 * MB).into(),
            ..ram
        };
        let mut requests = super::MappingRequests::new();
        let purpose = super::MappingPurpose::Memory(MemoryType::Ram);
        super::record_boot_mapping(&mut requests, purpose, kernel).unwrap();
        super::record_boot_mapping(&mut requests, purpose, ram).unwrap();
        assert_eq!(
            super::mapping_frames(&mut requests),
            Err(crate::mem::NoMapError::ReservationConflict)
        );
        requests.clear();
        kernel.vaddr = (34 * MB).into();
        super::record_boot_mapping(&mut requests, purpose, kernel).unwrap();
        super::record_boot_mapping(&mut requests, purpose, ram).unwrap();
        super::record_boot_mapping(&mut requests, purpose, ram).unwrap();
        assert!(super::mapping_frames(&mut requests).is_ok());
        assert_eq!(requests.len(), 2);
        // AArch64 uses both virtual halves with a single boot root.
        let alias = 0xffff_0000_0000_0000 | ram.vaddr.as_usize();
        let key = super::table_range(alias, ram.size, 48, true).unwrap();
        assert_eq!(key.start, ram.vaddr.as_usize());
        requests[1].table_address = key.start;
        assert_eq!(
            super::mapping_frames(&mut requests),
            Err(crate::mem::NoMapError::ReservationConflict)
        );
        assert!(super::table_range(1 << 47, 4096, 48, false).is_err());
    }

    #[test]
    fn frozen_mappings_fit_the_budget_and_survive_input_changes() {
        use core::alloc::Layout;

        use page_table_generic::{FrameAllocator, PhysAddr};

        #[derive(Clone, Copy)]
        struct HostFrames;

        const PAGE: usize = crate::consts::PAGE_SIZE;
        impl FrameAllocator for HostFrames {
            fn alloc_frame(&self) -> Option<PhysAddr> {
                let layout = Layout::from_size_align(PAGE, PAGE).unwrap();
                // SAFETY: every successful allocation backs one aligned table
                // and is returned exactly once by the test page table.
                let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) };
                (!ptr.is_null()).then(|| PhysAddr::from_usize(ptr as usize))
            }

            fn dealloc_frame(&self, frame: PhysAddr) {
                let layout = Layout::from_size_align(PAGE, PAGE).unwrap();
                // SAFETY: the test table releases its own frames after use.
                unsafe { alloc::alloc::dealloc(frame.as_usize() as *mut u8, layout) };
            }

            fn phys_to_virt(&self, frame: PhysAddr) -> *mut u8 {
                frame.as_usize() as *mut u8
            }
        }

        let mut mapping = MapConfig {
            vaddr: (2 * MB).into(),
            paddr: (4 * MB).into(),
            size: 2 * MB,
            pte: PteConfig {
                read: true,
                writable: true,
                ..Default::default()
            },
            allow_huge: true,
            flush: false,
        };
        let adjacent = MapConfig {
            vaddr: (4 * MB).into(),
            paddr: (8 * MB).into(),
            size: PAGE,
            ..mapping
        };
        let frames = 1
            + super::ArchPageTable::<HostFrames>::mapping_table_frames(&mapping).unwrap()
            + super::ArchPageTable::<HostFrames>::mapping_table_frames(&adjacent).unwrap();
        let arena = |pages| ram::BootAllocations {
            fdt: None,
            percpu: 0..PAGE,
            tables: PAGE..(pages + 1) * PAGE,
            cpus: crate::smp::BootCpuLayout::test_layout(PAGE),
        };
        // SAFETY: this is the sole test that acquires the production workspace.
        let acquire = || unsafe { super::MappingPlan::acquire() };
        let mut plan = acquire().unwrap();
        assert!(matches!(
            acquire(),
            Err(crate::mem::NoMapError::MappingPlanBusy)
        ));
        let generate = |requests: &mut super::MappingRequests| {
            let purpose = super::MappingPurpose::Memory(MemoryType::Ram);
            super::record_boot_mapping(requests, purpose, adjacent)?;
            super::record_boot_mapping(requests, purpose, mapping)
        };
        assert!(matches!(
            plan.fit(arena(frames - 1), generate),
            Err(crate::mem::NoMapError::Capacity)
        ));
        // A failed EBS candidate relinquishes all its requests on drop.
        drop(plan);
        let mut plan = acquire().unwrap();
        #[cfg(all(efi, not(target_arch = "loongarch64")))]
        {
            let purpose = super::MappingPurpose::Memory(MemoryType::Ram);
            plan.fit(arena(frames), |requests| {
                super::record_boot_mapping(requests, purpose, mapping)?;
                super::record_boot_mapping(
                    requests,
                    purpose,
                    MapConfig {
                        paddr: (6 * MB).into(),
                        ..adjacent
                    },
                )
            })
            .unwrap();
            assert!(plan.maps_range(
                2 * MB,
                4 * MB..6 * MB + PAGE,
                MemoryType::Free.default_mapping()
            ));
        }
        let chosen = plan.fit(arena(frames), generate).unwrap();
        assert_eq!(chosen.tables.len(), frames * PAGE);
        #[cfg(all(efi, not(target_arch = "loongarch64")))]
        {
            let policy = MemoryType::Free.default_mapping();
            assert!(plan.maps_range(2 * MB + 8, 4 * MB + 8..6 * MB, policy));
            for (cache, writable, executable) in [
                (crate::mem::MemoryCache::Device, true, false),
                (crate::mem::MemoryCache::Normal, false, false),
                (crate::mem::MemoryCache::Normal, true, true),
            ] {
                let mismatch = crate::mem::MemoryMapping::Mapped {
                    cache,
                    writable,
                    executable,
                };
                assert!(!plan.maps_range(2 * MB, 4 * MB..6 * MB, mismatch));
            }
            // Adjacent virtual pages need not be contiguous in physical memory.
            assert!(!plan.maps_range(2 * MB, 4 * MB..6 * MB + 1, policy));
            assert!(!plan.maps_range(4 * MB, 8 * MB..8 * MB + PAGE + 1, policy));
        }
        mapping.paddr = (16 * MB).into();
        let mut table = super::ArchPageTable::new(HostFrames).unwrap();
        let mut installed = alloc::vec::Vec::new();
        plan.install(&mut table, |request| installed.push(request.config.vaddr))
            .unwrap();
        assert!(acquire().is_ok());
        assert_eq!(installed, [mapping.vaddr, adjacent.vaddr]);
        let (physical, flags, _) = table.query(mapping.vaddr).unwrap();
        assert_eq!(flags.cache, mapping.pte.cache);
        assert_eq!(flags.writable, mapping.pte.writable);
        assert_eq!(flags.executable, mapping.pte.executable);
        assert_eq!(physical.as_usize(), 4 * MB);
        assert_ne!(physical, mapping.paddr);
        assert_eq!(table.query(adjacent.vaddr).unwrap().0, adjacent.paddr);
    }

    #[test]
    fn boot_page_table_frames_fit_the_selected_ram_bank() {
        let page = crate::consts::PAGE_SIZE;
        let mapping = MapConfig {
            vaddr: (GB - page).into(),
            paddr: (GB - page).into(),
            size: 2 * page,
            pte: PteConfig::default(),
            allow_huge: true,
            flush: false,
        };
        // The root is separate. This mapping straddles a boundary at each of
        // the two lower levels and requires four new child tables.
        let frames = 1
            + page_table_generic::PageTable::<ThreeLevelPages, super::Ram>::mapping_table_frames(
                &mapping,
            )
            .unwrap();
        let first = 32 * MB..42 * MB;
        let second = 64 * MB..96 * MB;
        let third = 128 * MB..160 * MB;
        let payload = first.len() - page;
        let map = [first.clone(), second.clone(), third]
            .map(|range| MemoryDescriptor::new_with_range(range, MemoryType::Free));
        let fdt = core::alloc::Layout::from_size_align(payload - page, page).unwrap();
        let cpus = crate::smp::BootCpuLayout::test_layout(page);
        let select = |map: &[MemoryDescriptor]| {
            let mut candidates = 0;
            let selected = ram::select_boot_allocations(
                map,
                &crate::mem::NoMapRegions::default(),
                Some(fdt),
                cpus,
                |plan| {
                    candidates += 1;
                    (plan.tables.len() >= frames * page)
                        .then_some(plan)
                        .ok_or(crate::mem::NoMapError::Capacity)
                },
            );
            (selected, candidates)
        };
        let (selected, candidates) = select(&map);
        let selected = selected.unwrap();
        assert_eq!(selected.fdt.as_ref().unwrap().start, second.start);
        assert_eq!(candidates, 2);
        assert!(select(&map[..1]).0.is_err());
        assert_eq!(frames, 5);

        let mut inventory = super::super::MemoryMap::new();
        inventory.extend(map);
        while inventory.len() < inventory.capacity() - 6 {
            let start = 256 * MB + inventory.len() * page;
            inventory
                .push(MemoryDescriptor::new_with_range(
                    start..start + page,
                    MemoryType::Reserved,
                ))
                .unwrap();
        }
        selected.validate(&inventory).unwrap();
        inventory
            .push(MemoryDescriptor::new_with_range(
                GB..GB + page,
                MemoryType::Reserved,
            ))
            .unwrap();
        assert_eq!(
            selected.validate(&inventory),
            Err(crate::mem::NoMapError::Capacity)
        );
        inventory.pop();
        selected.claim_data(&mut inventory);
        assert!(selected.validate(&inventory).is_err());
        let used = selected.tables.start..selected.tables.start + frames * page;
        super::super::finish_table_allocation(&mut inventory, used.clone());
        for (range, kind) in [
            (second.start..selected.percpu.start, MemoryType::BootData),
            (selected.percpu, MemoryType::PerCpuData),
            (used.clone(), MemoryType::BootData),
            (used.end..selected.tables.end, MemoryType::Free),
        ] {
            assert!(super::super::covers_range(&inventory, &range, kind));
        }
    }
}
