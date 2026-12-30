//! Static stage-one page-table and translation hardware contracts.

use ax_memory_addr::{PhysAddr, VirtAddr};
pub use page_table_generic::{MappingFlags, PagingResult};

/// Immutable geometry of the image's stage-one page tables.
///
/// Kernel page-table implementations use 4 KiB frames and native-word
/// descriptors. Index widths are ordered from the root through the leaf.
#[derive(Clone, Copy, Debug)]
pub struct StageOneGeometry {
    /// Index widths from the root table to the final page level.
    pub level_bits: &'static [usize],
    /// Highest level permitting a block mapping, counting the leaf as level one.
    pub max_block_level: usize,
    /// Whether to reject addresses outside the width covered by the table.
    pub strict_address_width: bool,
}

/// Encoder and decoder for one native-word stage-one descriptor.
///
/// # Safety
/// The implementation must describe the same hardware format as the installed
/// translation roots. Zero must be an unused descriptor, and all geometry
/// must remain invariant after boot.
#[trait_ffi::def_extern_trait(mod_path = "arch::paging")]
pub unsafe trait StageOneDescriptors {
    /// Returns the geometry of the linked processor backend.
    fn geometry() -> StageOneGeometry;
    /// Sign-extends or otherwise canonicalizes an address from table indexes.
    fn canonicalize_vaddr(addr: VirtAddr) -> VirtAddr;
    /// Encodes a leaf or block descriptor.
    fn new_page(addr: PhysAddr, flags: MappingFlags, huge: bool) -> usize;
    /// Encodes a child table descriptor.
    fn new_table(addr: PhysAddr) -> usize;
    /// Decodes a descriptor's physical address.
    fn paddr(raw: usize, is_dir: bool) -> PhysAddr;
    /// Validates that a foreign descriptor's physical address is representable.
    fn validate_paddr(raw: usize, is_dir: bool) -> PagingResult {
        let _ = Self::paddr(raw, is_dir);
        Ok(())
    }
    /// Decodes the abstract mapping permissions and memory attributes.
    fn config(raw: usize, is_dir: bool) -> MappingFlags;
    /// Tests whether a descriptor participates in a hardware page walk.
    fn present(raw: usize) -> bool;
    /// Tests whether the descriptor structurally represents a block leaf.
    fn huge(raw: usize, is_dir: bool) -> bool;
    /// Tests whether a descriptor is wholly unused.
    fn unused(raw: usize) -> bool;
    /// Determines whether complete invalidation must precede replacement.
    fn requires_break_before_make(previous: usize, next: usize, is_dir: bool) -> bool;
}

/// Orders and invalidates stage-one descriptors written through the kernel table.
#[trait_ffi::def_extern_trait(mod_path = "arch::paging")]
pub trait StageOneInvalidation {
    /// Completes a local invalidation of one address or the entire table.
    fn flush(addr: Option<VirtAddr>);
    /// Completes a batch that can include directory changes.
    fn flush_batch(addrs: &[VirtAddr]);
    /// Completes a batch restricted to leaves.
    fn flush_leaf_batch(addrs: &[VirtAddr]);
    /// Checks the platform's required break-before-make domain before mutation.
    fn prepare_break_before_make() -> PagingResult;
    /// Completes break-before-make invalidation before a replacement is installed.
    fn flush_before_make(addr: VirtAddr, page_size: usize) -> PagingResult;
    /// Confirms publication of the entire replacement range after installation.
    fn flush_after_make(addr: VirtAddr, page_size: usize) -> PagingResult;
    /// Completes publication of an individually replaced leaf.
    fn complete_replaced_leaf(addr: VirtAddr);
    /// Publishes a new mapping before it can be used by a local page walk.
    fn publish_new_mapping(addr: VirtAddr);
}

/// Controls subsequent execution through the processor's active kernel table.
#[trait_ffi::def_extern_trait(mod_path = "arch::paging")]
pub trait KernelMmu {
    /// Returns the active kernel page-table root.
    fn read_kernel_page_table() -> PhysAddr;

    /// Sets a live kernel root without implicit invalidation.
    ///
    /// # Safety
    /// The caller retains the new root and all live mappings, and must complete
    /// the architecture's invalidation before retiring the old translations.
    unsafe fn write_kernel_page_table(root: PhysAddr);

    /// Invalidates a single address or the entire local translation cache.
    fn flush_tlb(addr: Option<VirtAddr>);

    /// Invalidates all local translations intersecting a range.
    fn flush_tlb_range(start: VirtAddr, size: usize);

    /// Returns the number of translation tags visible on this CPU, including
    /// reserved tag zero.
    ///
    /// The count is a power of two. A backend with no allocatable tags returns
    /// one, selecting the runtime's full-flush mode.
    fn address_space_tag_capacity() -> u32;

    /// Publishes a fault-installed leaf before retrying the local access.
    fn update_mmu_cache(addr: VirtAddr);

    /// Synchronizes the local instruction cache after code writes are published.
    fn flush_icache_all();
}

/// Processor-visible state of an activated user address space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HardwareAddressSpace {
    root: PhysAddr,
    tag: u16,
}

impl HardwareAddressSpace {
    /// Packages a page-table root and tag without activating either.
    pub const fn new(root: PhysAddr, tag: u16) -> Self {
        Self { root, tag }
    }

    /// Returns the physical address of the live table's root.
    pub const fn root(self) -> PhysAddr {
        self.root
    }

    /// Returns the hardware tag, with zero reserved for untagged installation.
    pub const fn hardware_tag(self) -> u16 {
        self.tag
    }
}

/// Processor operations for activating and retiring user translation roots.
#[trait_ffi::def_extern_trait(mod_path = "arch::paging")]
pub trait UserMmu {
    /// Returns the kernel root to use after withdrawing the last user mapping.
    fn offline_root() -> PhysAddr;

    /// Returns the currently loaded user page-table root.
    fn read_user_page_table() -> PhysAddr;

    /// Installs an address space with the specified root and hardware tag.
    ///
    /// # Safety
    /// The caller retains the active-mm lease and masks IRQs through the
    /// hardware transfer. `same_space` must reflect the retained software
    /// identity and the caller's ownership of all corresponding live mappings.
    unsafe fn install_address_space(
        next: HardwareAddressSpace,
        current_root: PhysAddr,
        same_space: bool,
    );

    /// Writes an untagged root and completes the required local invalidation.
    ///
    /// # Safety
    /// The caller must own the IRQ-masked address-space transaction and keep
    /// all live translations and page-table storage valid through the switch.
    unsafe fn install_untagged_root(root: PhysAddr);

    /// Enters kernel execution using the backend's lazy translation policy.
    ///
    /// Returns whether a hardware root write was performed.
    ///
    /// # Safety
    /// The caller masks IRQs and retains any active-mm lease through the
    /// transition. `has_active_mm` describes that lease on the calling CPU.
    unsafe fn enter_lazy_kernel_address_space(has_active_mm: bool) -> bool;

    /// Invalidates all locally retained user translations before lease release.
    fn flush_user_tlb();
}
