use alloc::vec::Vec;
use core::{alloc::Layout, mem::ManuallyDrop, ptr::NonNull};

use rdif_iommu::{DmaDomainId, IommuError, IovaWindow, MapPermissions};

use crate::memory::{PhysicalMemory, PhysicalRegion};

/// Page size translated by Rockchip IOMMU v2.
pub const PAGE_SIZE: usize = 4096;

/// Half-open 32-bit IOVA window. Page zero stays reserved for invalid handles.
pub const IOVA_WINDOW: IovaWindow = IovaWindow {
    start: PAGE_SIZE as u64,
    end: 1u64 << 32,
};

const ENTRIES_PER_TABLE: usize = PAGE_SIZE / core::mem::size_of::<u32>();
const TABLE_SHIFT: u64 = 12;
const DTE_INDEX_SHIFT: u64 = 22;
const DTE_INDEX_MASK: usize = ENTRIES_PER_TABLE - 1;
const PTE_INDEX_MASK: usize = ENTRIES_PER_TABLE - 1;
const MAX_PHYS_END: u64 = 1u64 << 40;
const MIN_BANK_BYTES: usize = REG_AUTO_GATING + core::mem::size_of::<u32>();

// Rockchip IOMMU register offsets (each bank covers at least 0x28 bytes).
const REG_DTE_ADDR: usize = 0x00;
const REG_STATUS: usize = 0x04;
const REG_COMMAND: usize = 0x08;
const REG_PAGE_FAULT_ADDR: usize = 0x0c;
const REG_ZAP_ONE_LINE: usize = 0x10;
const REG_INT_RAWSTAT: usize = 0x14;
const REG_INT_CLEAR: usize = 0x18;
const REG_INT_MASK: usize = 0x1c;
const REG_INT_STATUS: usize = 0x20;
const REG_AUTO_GATING: usize = 0x24;

// RK_MMU_STATUS bitfields.
const STATUS_PAGING_ENABLED: u32 = 1 << 0;
const STATUS_PAGE_FAULT_ACTIVE: u32 = 1 << 1;
const STATUS_STALL_ACTIVE: u32 = 1 << 2;
const STATUS_PAGE_FAULT_IS_WRITE: u32 = 1 << 5;

// RK_MMU_COMMAND values.
const CMD_ENABLE_PAGING: u32 = 0;
const CMD_DISABLE_PAGING: u32 = 1;
const CMD_ENABLE_STALL: u32 = 2;
const CMD_DISABLE_STALL: u32 = 3;
const CMD_ZAP_CACHE: u32 = 4;
const CMD_FORCE_RESET: u32 = 6;

// RK_MMU_INT_* bits (INT_MASK is actually IRQ enable: 1 = unmasked).
const IRQ_PAGE_FAULT: u32 = 1 << 0;
const IRQ_BUS_ERROR: u32 = 1 << 1;
const IRQ_MASK: u32 = IRQ_PAGE_FAULT | IRQ_BUS_ERROR;

// RK_MMU_AUTO_GATING workaround bit: avoid lockups during concurrent DTE fetch and zap.
const AUTO_GATING_DISABLE_FETCH_DTE_TIME_LIMIT: u32 = 1 << 31;

// Page-aligned reset probe marker preserved by both v1 and v2 DTE_ADDR layouts.
const DTE_ADDR_DUMMY: u32 = 0xcafe_b000;

// v2 two-level descriptor format (40-bit physical address packed into 32 bits):
//   [31:12] physical address [31:12]
//   [11:8]  physical address [35:32]
//   [7:4]   physical address [39:36]
//   [3]     unused (no remap)
//   [2]     writable (PTE)
//   [1]     readable (PTE)
//   [0]     valid
const V2_LO_ADDR_MASK: u64 = 0xffff_f000;
const V2_HI_MASK1: u64 = 0x0000_000f_0000_0000;
const V2_HI_MASK2: u64 = 0x0000_00f0_0000_0000;
const V2_HI_SHIFT1: u32 = 24;
const V2_HI_SHIFT2: u32 = 32;
const DTE_PT_ADDR_MASK_V2: u32 = 0xffff_fff0;
const DTE_HI_MASK1: u64 = 0x0000_0f00;
const DTE_HI_MASK2: u64 = 0x0000_00f0;
const DTE_PT_VALID: u32 = 1 << 0;
const PTE_PAGE_VALID: u32 = 1 << 0;
const PTE_PAGE_READABLE: u32 = 1 << 1;
const PTE_PAGE_WRITABLE: u32 = 1 << 2;

const POLL_TIMEOUT_NS: u64 = 1_000_000;
const FORCE_RESET_TIMEOUT_NS: u64 = 100_000_000;
const MAX_POLL_ITERATIONS: u32 = 1_000_000;

/// Result of one non-allocating [`RockchipIommu::try_map_pages_with_candidates`] step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MapPagesOutcome {
    /// Range was mapped and invalidated on all banks.
    Mapped,
    /// L2 page table `dte_idx` is missing; allocate one outside the lock and retry.
    NeedsPageTable { dte_idx: usize },
}

/// Validated, page-aligned, 40-bit-encodable L2 page table candidate.
///
/// Can only be constructed through [`allocate_page_table`], so callers cannot
/// pass arbitrary or undersized [`PhysicalRegion`] values into two-phase mapping.
pub struct PageTableCandidate(PhysicalRegion);

/// Allocates and validates one zeroed L2 page table page outside any lock.
pub fn allocate_page_table(
    memory: &'static dyn PhysicalMemory,
) -> Result<PageTableCandidate, IommuError> {
    let table_layout =
        Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| IommuError::InvalidLength)?;
    let pt = memory.allocate(table_layout)?;
    if let Err(error) = encode_dte_v2(pt.physical()) {
        // Not yet linked into any root directory table, so dropping is safe.
        drop(pt);
        return Err(error);
    }
    Ok(PageTableCandidate(pt))
}

/// Snapshot of one Rockchip IOMMU bank's status and fault registers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BankStatus {
    /// Zero-based index of this MMU bank inside the controller.
    pub index: usize,
    /// Raw `RK_MMU_DTE_ADDR` register value.
    pub dte_addr_reg: u32,
    /// Decoded 40-bit root directory table physical address.
    pub decoded_dte_phys: u64,
    /// Raw `RK_MMU_STATUS` register value.
    pub status: u32,
    /// Raw `RK_MMU_INT_RAWSTAT` register value (unmasked).
    pub int_rawstat: u32,
    /// Raw `RK_MMU_INT_STATUS` register value (after mask).
    pub int_status: u32,
    /// Raw `RK_MMU_PAGE_FAULT_ADDR` register value (faulting IOVA).
    pub fault_addr: u32,
}

impl BankStatus {
    /// Returns whether paging translation is currently active on this bank.
    pub const fn paging_enabled(&self) -> bool {
        self.status & STATUS_PAGING_ENABLED != 0
    }

    /// Returns whether the hardware reports an active page fault.
    pub const fn page_fault_active(&self) -> bool {
        self.status & STATUS_PAGE_FAULT_ACTIVE != 0
    }

    /// Returns whether the bank is currently stalled.
    pub const fn stall_active(&self) -> bool {
        self.status & STATUS_STALL_ACTIVE != 0
    }

    /// Returns whether the recorded page fault was a write access.
    pub const fn fault_is_write(&self) -> bool {
        self.status & STATUS_PAGE_FAULT_IS_WRITE != 0
    }

    /// Returns whether a bus read error is latched in `INT_RAWSTAT`.
    pub const fn bus_error(&self) -> bool {
        self.int_rawstat & IRQ_BUS_ERROR != 0
    }

    /// Returns whether this bank reports any page fault or bus error.
    pub const fn has_fault(&self) -> bool {
        self.page_fault_active() || (self.int_rawstat & IRQ_MASK != 0)
    }
}

/// Verifies that every provided Rockchip IOMMU bank currently has paging
/// disabled and returns their readback snapshots.
///
/// # Safety
///
/// Each entry in `banks` must point to a distinct, powered, 4-byte-aligned
/// Rockchip IOMMU v2 register bank covering at least `0x28` bytes that stays
/// mapped for the duration of this call.
pub unsafe fn verify_banks_bypassed(banks: &[NonNull<u8>]) -> Result<Vec<BankStatus>, IommuError> {
    validate_bank_pointers(banks)?;
    let mut statuses = Vec::with_capacity(banks.len());
    for (index, &base) in banks.iter().enumerate() {
        let bank = RegBackend::Mmio(base);
        let status = read_bank_status(&bank, index);
        if status.paging_enabled() || status.stall_active() || status.has_fault() {
            return Err(IommuError::Busy);
        }
        statuses.push(status);
    }
    Ok(statuses)
}

/// Rockchip IOMMU v2 controller sharing one 4 KiB two-level page table across
/// one or more hardware MMU banks.
///
/// All mutable operations require `&mut self`; callers serialize access outside
/// hard interrupt context. On failed initialization rollback or failed IOTLB
/// invalidation, the controller enters a quarantined state and retains its page
/// tables so hardware cannot walk reclaimed memory.
pub struct RockchipIommu {
    banks: Vec<RegBackend>,
    memory: &'static dyn PhysicalMemory,
    domain_id: DmaDomainId,
    dt: Option<ManuallyDrop<PhysicalRegion>>,
    pts: Vec<Option<ManuallyDrop<PhysicalRegion>>>,
    enabled: bool,
    quarantined: bool,
    now_ns: fn() -> u64,
}

impl RockchipIommu {
    /// Last physical byte encodable by a v2 page table entry.
    pub const fn physical_limit() -> u64 {
        MAX_PHYS_END - 1
    }

    /// Creates a disabled Rockchip IOMMU v2 controller and allocates its zeroed,
    /// cache-synced root directory table.
    ///
    /// Call [`Self::enable`] to reset, program, and verify paging readback on
    /// all banks before publishing a DMA capability.
    ///
    /// # Safety
    ///
    /// Each pointer in `banks` must denote a distinct, powered, 4-byte-aligned
    /// Rockchip IOMMU v2 register bank covering at least `0x28` bytes. Keep
    /// every bank exclusively mapped and controlled by this instance until it
    /// is safely disabled and dropped; no other driver may reprogram or reset
    /// these banks while bound.
    pub unsafe fn new(
        banks: &[NonNull<u8>],
        domain_id: DmaDomainId,
        memory: &'static dyn PhysicalMemory,
        now_ns: fn() -> u64,
    ) -> Result<Self, IommuError> {
        validate_bank_pointers(banks)?;
        let backends = banks.iter().copied().map(RegBackend::Mmio).collect();
        Self::with_backends(backends, domain_id, memory, now_ns)
    }

    /// Returns the half-open 32-bit IOVA window supported by this controller.
    pub const fn window() -> IovaWindow {
        IOVA_WINDOW
    }

    /// Reports whether this v2 page-table format can faithfully encode
    /// `permissions`.
    ///
    /// Rockchip v2 PTEs carry access bits only; they
    /// cannot encode `NORMAL_NC` or `MMIO` memory attributes, so those requests
    /// are rejected instead of being downgraded to cacheable mappings.
    pub const fn supports_permissions(permissions: MapPermissions) -> bool {
        permissions.is_valid()
            && !permissions.is_mmio()
            && !permissions.requests_normal_nc()
            && (permissions.can_read() || permissions.can_write())
    }

    /// Returns the nonzero translation domain identifier.
    pub const fn domain_id(&self) -> DmaDomainId {
        self.domain_id
    }

    /// Returns the physical base address of the root directory table.
    pub fn root_dte_phys(&self) -> u64 {
        self.dt
            .as_ref()
            .expect("root directory table stays allocated while controller lives")
            .physical()
    }

    /// Returns whether paging has been enabled and verified on all banks.
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns whether an unconfirmed hardware transition quarantined this
    /// controller and its page tables.
    pub const fn is_quarantined(&self) -> bool {
        self.quarantined
    }

    /// Resets every bank, masks shared MMU interrupts (leaving `INT_RAWSTAT`
    /// and `STATUS` available for task-context diagnostics), programs the root
    /// directory table, enables paging, and verifies readback on all banks.
    ///
    /// If any bank fails, every bank touched so far is rolled back to disabled
    /// and reset. If rollback cannot prove paging stopped, the controller is
    /// quarantined so page tables are never freed under live hardware.
    pub fn enable(&mut self) -> Result<Vec<BankStatus>, IommuError> {
        let mut statuses = Vec::new();
        statuses
            .try_reserve_exact(self.banks.len())
            .map_err(|_| IommuError::OutOfMemory)?;
        self.enable_with(|status| statuses.push(status))?;
        Ok(statuses)
    }

    /// Enables every bank and writes readback snapshots into `out` without
    /// allocating.
    ///
    /// Returns the number of snapshots written (at most `out.len()`). On error,
    /// clears every slot written by this call and rolls back touched banks.
    pub fn enable_into(&mut self, out: &mut [Option<BankStatus>]) -> Result<usize, IommuError> {
        let mut written = 0usize;
        if let Err(error) = self.enable_with(|status| {
            if let Some(slot) = out.get_mut(written) {
                *slot = Some(status);
                written += 1;
            }
        }) {
            out[..written].fill(None);
            return Err(error);
        }
        Ok(written)
    }

    fn enable_with(&mut self, mut record: impl FnMut(BankStatus)) -> Result<(), IommuError> {
        if self.quarantined {
            return Err(IommuError::Busy);
        }
        if self.enabled {
            return Err(IommuError::AlreadyBound);
        }
        let dt_phys = self.root_dte_phys();
        let encoded_dte = encode_dte_v2(dt_phys)?;
        let expected_dte_addr = encoded_dte & DTE_PT_ADDR_MASK_V2;

        for index in 0..self.banks.len() {
            if let Err(error) = self.enable_single_bank(index, encoded_dte, expected_dte_addr) {
                self.rollback_banks(index + 1);
                return Err(error);
            }
        }

        let mut invalid = false;
        for (index, bank) in self.banks.iter().enumerate() {
            let status = read_bank_status(bank, index);
            if !status.paging_enabled()
                || status.stall_active()
                || status.has_fault()
                || (status.dte_addr_reg & DTE_PT_ADDR_MASK_V2) != expected_dte_addr
            {
                invalid = true;
            }
            record(status);
        }
        if invalid {
            self.rollback_banks(self.banks.len());
            return Err(IommuError::CommandError(u32::MAX));
        }

        self.enabled = true;
        Ok(())
    }

    /// Maps a physically contiguous, page-aligned range into the 32-bit IOVA
    /// window, syncs page-table writes for the walker, and invalidates all
    /// banks before returning.
    /// Returns the page-table allocator bound to this controller.
    pub fn memory(&self) -> &'static dyn PhysicalMemory {
        self.memory
    }

    /// Maps a physically contiguous, page-aligned range into the 32-bit IOVA
    /// window, syncs page-table writes for the walker, and invalidates all
    /// banks before returning.
    pub fn map_pages(
        &mut self,
        iova: u64,
        physical: u64,
        len: usize,
        permissions: MapPermissions,
    ) -> Result<(), IommuError> {
        let mut candidates = Vec::new();
        loop {
            match self.try_map_pages_with_candidates(
                iova,
                physical,
                len,
                permissions,
                &mut candidates,
            )? {
                MapPagesOutcome::Mapped => return Ok(()),
                MapPagesOutcome::NeedsPageTable { dte_idx } => {
                    let pt = allocate_page_table(self.memory)?;
                    candidates
                        .try_reserve(1)
                        .map_err(|_| IommuError::OutOfMemory)?;
                    candidates.push((dte_idx, pt));
                }
            }
        }
    }

    /// Attempts to map a range without allocating page-table memory.
    ///
    /// Callers holding a non-sleepable lock can release it when this returns
    /// [`MapPagesOutcome::NeedsPageTable`], allocate a candidate table with
    /// [`allocate_page_table`], push it onto `candidates`, re-acquire the lock,
    /// and retry. No DTE is linked until every missing L2 table in the range
    /// has a candidate, so an OOM or racing error leaves `dt` untouched.
    pub fn try_map_pages_with_candidates(
        &mut self,
        iova: u64,
        physical: u64,
        len: usize,
        permissions: MapPermissions,
        candidates: &mut Vec<(usize, PageTableCandidate)>,
    ) -> Result<MapPagesOutcome, IommuError> {
        self.check_active()?;
        let page_count = validate_range(iova, len)?;
        validate_physical_range(physical, len)?;
        let pte_flags = validate_map_permissions(permissions)?;
        self.ensure_range_unmapped(iova, page_count)?;

        let first_dte = split_iova(iova).0;
        let last_addr = iova + ((page_count - 1) * PAGE_SIZE) as u64;
        let last_dte = split_iova(last_addr).0;
        for (offset, slot) in self.pts[first_dte..=last_dte].iter().enumerate() {
            let dte_idx = first_dte + offset;
            if slot.is_some() {
                continue;
            }
            if !candidates.iter().any(|(idx, _)| *idx == dte_idx) {
                return Ok(MapPagesOutcome::NeedsPageTable { dte_idx });
            }
        }
        // Every missing DTE now has a validated candidate; link them atomically.
        for dte_idx in first_dte..=last_dte {
            if self.pts[dte_idx].is_some() {
                continue;
            }
            let pos = candidates
                .iter()
                .position(|(idx, _)| *idx == dte_idx)
                .expect("verified matching candidate");
            let (_, pt) = candidates.swap_remove(pos);
            self.install_single_pt(dte_idx, pt);
        }

        self.write_ptes(iova, physical, page_count, pte_flags);

        // As in rk_iommu_zap_iova_first_last, only boundary cache lines can
        // overlap a neighbour of this previously unmapped extent. A retired
        // translation was fully invalidated before its IOVA became reusable.
        // No fallible operation may follow publication: a single-page map
        // error promises the caller that its backing is safe to release.
        for bank in &self.banks {
            bank.write(REG_ZAP_ONE_LINE, iova as u32);
            if page_count > 1 {
                bank.write(REG_ZAP_ONE_LINE, (iova + (len - PAGE_SIZE) as u64) as u32);
            }
            let _ = bank.read(REG_STATUS);
        }
        Ok(MapPagesOutcome::Mapped)
    }

    /// Unmaps a mapped range, syncs the cleared PTEs for the walker, and
    /// invalidates all banks before returning success.
    ///
    /// On invalidation failure or timeout, the controller is quarantined and
    /// the caller must quarantine both the IOVA range and backing pages.
    pub fn unmap_and_sync(&mut self, iova: u64, len: usize) -> Result<(), IommuError> {
        self.check_active()?;
        let page_count = validate_range(iova, len)?;
        self.ensure_range_mapped(iova, page_count)?;
        self.clear_ptes(iova, page_count);

        if let Err(error) = self.zap_and_sync(iova, len) {
            self.quarantined = true;
            return Err(error);
        }
        Ok(())
    }

    /// Rejects lost paging, changed roots and faults before accepting more DMA.
    pub fn check_active(&mut self) -> Result<(), IommuError> {
        if !self.enabled || self.quarantined {
            return Err(IommuError::Busy);
        }
        let root = self.root_dte_phys();
        for (index, bank) in self.banks.iter().enumerate() {
            let status = read_bank_status(bank, index);
            if !status.paging_enabled()
                || status.decoded_dte_phys != root
                || status.stall_active()
                || status.has_fault()
            {
                self.quarantined = true;
                return Err(IommuError::CommandError(status.status));
            }
        }
        Ok(())
    }

    /// Reads a non-destructive status and fault snapshot from every bank.
    pub fn bank_statuses(&self) -> Vec<BankStatus> {
        self.banks
            .iter()
            .enumerate()
            .map(|(index, bank)| read_bank_status(bank, index))
            .collect()
    }

    /// Reads bank status snapshots into a caller-provided slice without allocating.
    ///
    /// Returns the number of entries written (at most `out.len()`).
    pub fn fill_bank_statuses(&self, out: &mut [Option<BankStatus>]) -> usize {
        let count = self.banks.len().min(out.len());
        for (slot, (index, bank)) in out[..count].iter_mut().zip(self.banks.iter().enumerate()) {
            *slot = Some(read_bank_status(bank, index));
        }
        count
    }

    /// Reads all faulted banks and clears their latched `INT_CLEAR` bits.
    ///
    /// Does not issue `PAGE_FAULT_DONE` automatically so upper layers can
    /// inspect or reset the NPU core before resuming traffic.
    pub fn ack_fault_irqs(&mut self) -> Vec<BankStatus> {
        let mut faulted = Vec::new();
        for (index, bank) in self.banks.iter().enumerate() {
            let status = read_bank_status(bank, index);
            if status.has_fault() {
                let clear = status.int_rawstat & IRQ_MASK;
                if clear != 0 {
                    bank.write(REG_INT_CLEAR, clear);
                }
                faulted.push(status);
            }
        }
        faulted
    }

    fn with_backends(
        banks: Vec<RegBackend>,
        domain_id: DmaDomainId,
        memory: &'static dyn PhysicalMemory,
        now_ns: fn() -> u64,
    ) -> Result<Self, IommuError> {
        if banks.is_empty() || domain_id.0 == 0 {
            return Err(IommuError::InvalidAddress);
        }
        let table_layout =
            Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).map_err(|_| IommuError::InvalidLength)?;
        let dt = memory.allocate(table_layout)?;
        if let Err(error) = encode_dte_v2(dt.physical()) {
            // `dt` has not been programmed into any bank yet, so dropping it is safe.
            drop(dt);
            return Err(error);
        }
        let mut pts = Vec::with_capacity(ENTRIES_PER_TABLE);
        pts.resize_with(ENTRIES_PER_TABLE, || None);
        Ok(Self {
            banks,
            memory,
            domain_id,
            dt: Some(ManuallyDrop::new(dt)),
            pts,
            enabled: false,
            quarantined: false,
            now_ns,
        })
    }

    fn enable_single_bank(
        &self,
        index: usize,
        encoded_dte: u32,
        expected_dte_addr: u32,
    ) -> Result<(), IommuError> {
        let bank = &self.banks[index];
        self.reset_single_bank(bank)?;

        bank.write(REG_INT_CLEAR, IRQ_MASK);
        // Keep MMU interrupts masked so we do not contend with shared NPU IRQs;
        // INT_RAWSTAT, STATUS, and PAGE_FAULT_ADDR still record faults.
        bank.write(REG_INT_MASK, 0);

        let gating = bank.read(REG_AUTO_GATING);
        bank.write(
            REG_AUTO_GATING,
            gating | AUTO_GATING_DISABLE_FETCH_DTE_TIME_LIMIT,
        );

        bank.write(REG_DTE_ADDR, encoded_dte);
        let readback = bank.read(REG_DTE_ADDR);
        if (readback & DTE_PT_ADDR_MASK_V2) != expected_dte_addr {
            return Err(IommuError::CommandError(readback));
        }

        bank.write(REG_COMMAND, CMD_ZAP_CACHE);
        bank.write(REG_COMMAND, CMD_ENABLE_PAGING);
        self.wait_for(POLL_TIMEOUT_NS, || {
            bank.read(REG_STATUS) & STATUS_PAGING_ENABLED != 0
        })?;
        self.disable_stall(bank)
    }

    fn reset_single_bank(&self, bank: &RegBackend) -> Result<(), IommuError> {
        // Only a bank inherited with paging active can accept ENABLE_STALL.
        if bank.read(REG_STATUS) & STATUS_PAGING_ENABLED != 0 {
            self.enable_stall(bank)?;
        }
        bank.write(REG_COMMAND, CMD_DISABLE_PAGING);
        self.wait_for(POLL_TIMEOUT_NS, || {
            bank.read(REG_STATUS) & STATUS_PAGING_ENABLED == 0
        })?;

        bank.write(REG_DTE_ADDR, DTE_ADDR_DUMMY);
        let marker = bank.read(REG_DTE_ADDR);
        if (marker & 0xffff_f000) != DTE_ADDR_DUMMY {
            return Err(IommuError::CommandError(marker));
        }

        bank.write(REG_COMMAND, CMD_FORCE_RESET);
        self.wait_for(FORCE_RESET_TIMEOUT_NS, || bank.read(REG_DTE_ADDR) == 0)?;

        bank.write(REG_INT_CLEAR, IRQ_MASK);
        bank.write(REG_INT_MASK, 0);
        if bank.read(REG_STATUS) & STATUS_PAGING_ENABLED != 0 {
            return Err(IommuError::CommandTimeout);
        }
        Ok(())
    }

    fn rollback_banks(&mut self, count: usize) {
        let mut unconfirmed = false;
        for index in (0..count).rev() {
            let bank = &self.banks[index];
            bank.write(REG_INT_MASK, 0);
            if self.reset_single_bank(bank).is_err() {
                unconfirmed = true;
            }
        }
        self.enabled = false;
        if unconfirmed {
            self.quarantined = true;
        }
    }

    fn ensure_range_unmapped(&self, iova: u64, page_count: usize) -> Result<(), IommuError> {
        for page_index in 0..page_count {
            let addr = iova + (page_index * PAGE_SIZE) as u64;
            let (dte_idx, pte_idx) = split_iova(addr);
            if let Some(pt) = &self.pts[dte_idx]
                && pt.read_u32(pte_idx) & PTE_PAGE_VALID != 0
            {
                return Err(IommuError::AlreadyMapped);
            }
        }
        Ok(())
    }

    fn ensure_range_mapped(&self, iova: u64, page_count: usize) -> Result<(), IommuError> {
        for page_index in 0..page_count {
            let addr = iova + (page_index * PAGE_SIZE) as u64;
            let (dte_idx, pte_idx) = split_iova(addr);
            let Some(pt) = &self.pts[dte_idx] else {
                return Err(IommuError::NotMapped);
            };
            if pt.read_u32(pte_idx) & PTE_PAGE_VALID == 0 {
                return Err(IommuError::NotMapped);
            }
        }
        Ok(())
    }

    fn install_single_pt(&mut self, dte_idx: usize, pt: PageTableCandidate) {
        let pt = pt.0;
        let dt = self
            .dt
            .as_ref()
            .expect("root directory table stays allocated while controller lives");
        let dte = encode_dte_v2(pt.physical()).expect("validated 40-bit PT address");
        self.pts[dte_idx] = Some(ManuallyDrop::new(pt));
        dt.write_u32_and_sync(dte_idx, dte);
    }

    fn write_ptes(&mut self, iova: u64, physical: u64, page_count: usize, pte_flags: u32) {
        let mut offset = 0usize;
        while offset < page_count {
            let addr = iova + (offset * PAGE_SIZE) as u64;
            let (dte_idx, pte_idx) = split_iova(addr);
            let chunk = (page_count - offset).min(ENTRIES_PER_TABLE - pte_idx);
            let pt = self.pts[dte_idx]
                .as_ref()
                .expect("L2 page table must exist before writing PTEs");
            let chunk_phys = physical + (offset * PAGE_SIZE) as u64;
            pt.write_u32_range_and_sync(pte_idx, chunk, |i| {
                let page_phys = chunk_phys + (i * PAGE_SIZE) as u64;
                encode_pte_v2_unchecked(page_phys, pte_flags)
            });
            offset += chunk;
        }
    }

    fn clear_ptes(&mut self, iova: u64, page_count: usize) {
        let mut offset = 0usize;
        while offset < page_count {
            let addr = iova + (offset * PAGE_SIZE) as u64;
            let (dte_idx, pte_idx) = split_iova(addr);
            let chunk = (page_count - offset).min(ENTRIES_PER_TABLE - pte_idx);
            let pt = self.pts[dte_idx]
                .as_ref()
                .expect("L2 page table must exist before clearing PTEs");
            pt.write_u32_range_and_sync(pte_idx, chunk, |_| 0);
            offset += chunk;
        }
    }

    fn zap_and_sync(&self, iova: u64, len: usize) -> Result<(), IommuError> {
        let page_count = len / PAGE_SIZE;
        let mut stalled = 0usize;
        let result = (|| -> Result<(), IommuError> {
            for index in 0..self.banks.len() {
                let bank = &self.banks[index];
                self.enable_stall(bank)?;
                stalled = index + 1;
            }
            for bank in &self.banks {
                if page_count >= ENTRIES_PER_TABLE {
                    bank.write(REG_COMMAND, CMD_ZAP_CACHE);
                } else {
                    for page in 0..page_count {
                        let line = (iova + (page * PAGE_SIZE) as u64) as u32;
                        bank.write(REG_ZAP_ONE_LINE, line);
                    }
                }
                // Read back STATUS to serialize posted MMIO writes before unstalling.
                let _ = bank.read(REG_STATUS);
            }
            Ok(())
        })();

        let mut unstall_err = None;
        for index in (0..stalled).rev() {
            if let Err(error) = self.disable_stall(&self.banks[index])
                && unstall_err.is_none()
            {
                unstall_err = Some(error);
            }
        }
        result?;
        if let Some(error) = unstall_err {
            return Err(error);
        }
        Ok(())
    }

    fn enable_stall(&self, bank: &RegBackend) -> Result<(), IommuError> {
        let status = bank.read(REG_STATUS);
        if status & STATUS_PAGING_ENABLED == 0
            || status & STATUS_PAGE_FAULT_ACTIVE != 0
            || bank.read(REG_INT_RAWSTAT) & IRQ_MASK != 0
        {
            return Err(IommuError::CommandError(status));
        }
        if status & STATUS_STALL_ACTIVE != 0 {
            return Ok(());
        }
        bank.write(REG_COMMAND, CMD_ENABLE_STALL);
        self.wait_for(POLL_TIMEOUT_NS, || {
            bank.read(REG_STATUS) & STATUS_STALL_ACTIVE != 0
        })
    }

    fn disable_stall(&self, bank: &RegBackend) -> Result<(), IommuError> {
        if bank.read(REG_STATUS) & STATUS_STALL_ACTIVE == 0 {
            return Ok(());
        }
        bank.write(REG_COMMAND, CMD_DISABLE_STALL);
        self.wait_for(POLL_TIMEOUT_NS, || {
            bank.read(REG_STATUS) & STATUS_STALL_ACTIVE == 0
        })
    }

    fn wait_for(&self, timeout_ns: u64, mut ready: impl FnMut() -> bool) -> Result<(), IommuError> {
        let start = (self.now_ns)();
        for _ in 0..MAX_POLL_ITERATIONS {
            if ready() {
                return Ok(());
            }
            if (self.now_ns)().saturating_sub(start) >= timeout_ns {
                return Err(IommuError::CommandTimeout);
            }
            core::hint::spin_loop();
        }
        Err(IommuError::CommandTimeout)
    }
}

impl Drop for RockchipIommu {
    fn drop(&mut self) {
        if self.enabled || self.quarantined {
            // Hardware may still reference the root directory or L2 tables, so
            // retain them instead of returning them to the allocator.
            return;
        }
        // SAFETY: neither enabled nor quarantined; every bank is proven
        // stopped and holds no reference to these allocations.
        unsafe {
            for slot in &mut self.pts {
                if let Some(mut pt) = slot.take() {
                    ManuallyDrop::drop(&mut pt);
                }
            }
            if let Some(mut dt) = self.dt.take() {
                ManuallyDrop::drop(&mut dt);
            }
        }
    }
}

enum RegBackend {
    Mmio(NonNull<u8>),
    #[cfg(test)]
    Mock(alloc::sync::Arc<tests::MockBank>),
}

// SAFETY: MMIO pointers reference exclusively owned device register windows
// whose accesses are serialized through `&mut RockchipIommu` (or immutable
// diagnostic reads). The `Mock` variant is only present in unit tests.
unsafe impl Send for RegBackend {}
// SAFETY: Same exclusivity/serialization contract as `Send`.
unsafe impl Sync for RegBackend {}

impl RegBackend {
    fn read(&self, offset: usize) -> u32 {
        debug_assert!(
            offset.is_multiple_of(core::mem::size_of::<u32>()) && offset < MIN_BANK_BYTES
        );
        match self {
            Self::Mmio(base) => {
                // SAFETY: caller proved `base` covers at least `MIN_BANK_BYTES`
                // aligned, live Rockchip IOMMU v2 MMIO registers.
                unsafe { base.as_ptr().add(offset).cast::<u32>().read_volatile() }
            }
            #[cfg(test)]
            Self::Mock(mock) => mock.read(offset),
        }
    }

    fn write(&self, offset: usize, value: u32) {
        debug_assert!(
            offset.is_multiple_of(core::mem::size_of::<u32>()) && offset < MIN_BANK_BYTES
        );
        match self {
            Self::Mmio(base) => {
                // SAFETY: caller proved `base` covers at least `MIN_BANK_BYTES`
                // aligned, live Rockchip IOMMU v2 MMIO registers.
                unsafe {
                    base.as_ptr()
                        .add(offset)
                        .cast::<u32>()
                        .write_volatile(value);
                }
            }
            #[cfg(test)]
            Self::Mock(mock) => mock.write(offset, value),
        }
    }
}

fn read_bank_status(bank: &RegBackend, index: usize) -> BankStatus {
    let dte_addr_reg = bank.read(REG_DTE_ADDR);
    BankStatus {
        index,
        dte_addr_reg,
        decoded_dte_phys: decode_dte_v2(dte_addr_reg),
        status: bank.read(REG_STATUS),
        int_rawstat: bank.read(REG_INT_RAWSTAT),
        int_status: bank.read(REG_INT_STATUS),
        fault_addr: bank.read(REG_PAGE_FAULT_ADDR),
    }
}

fn validate_bank_pointers(banks: &[NonNull<u8>]) -> Result<(), IommuError> {
    if banks.is_empty() {
        return Err(IommuError::InvalidAddress);
    }
    for (i, &base) in banks.iter().enumerate() {
        if !base.cast::<u32>().is_aligned() {
            return Err(IommuError::InvalidAddress);
        }
        let addr = base.as_ptr() as usize;
        if addr.checked_add(MIN_BANK_BYTES).is_none() {
            return Err(IommuError::InvalidAddress);
        }
        for &other in &banks[..i] {
            let other_addr = other.as_ptr() as usize;
            if addr < other_addr + MIN_BANK_BYTES && other_addr < addr + MIN_BANK_BYTES {
                return Err(IommuError::InvalidAddress);
            }
        }
    }
    Ok(())
}

fn validate_range(iova: u64, len: usize) -> Result<usize, IommuError> {
    if len == 0 || !len.is_multiple_of(PAGE_SIZE) {
        return Err(IommuError::InvalidLength);
    }
    if !iova.is_multiple_of(PAGE_SIZE as u64) || !IOVA_WINDOW.contains(iova, len) {
        return Err(IommuError::InvalidAddress);
    }
    Ok(len / PAGE_SIZE)
}

fn validate_physical_range(physical: u64, len: usize) -> Result<(), IommuError> {
    if !physical.is_multiple_of(PAGE_SIZE as u64) {
        return Err(IommuError::InvalidAddress);
    }
    match physical.checked_add(len as u64) {
        Some(end) if end <= MAX_PHYS_END => Ok(()),
        _ => Err(IommuError::InvalidAddress),
    }
}

fn validate_map_permissions(permissions: MapPermissions) -> Result<u32, IommuError> {
    if !permissions.is_valid() {
        return Err(IommuError::InvalidPermissions);
    }
    if permissions.is_mmio() || permissions.requests_normal_nc() {
        return Err(IommuError::UnsupportedHardware);
    }
    let mut flags = 0u32;
    if permissions.can_read() {
        flags |= PTE_PAGE_READABLE;
    }
    if permissions.can_write() {
        flags |= PTE_PAGE_WRITABLE;
    }
    if flags == 0 {
        return Err(IommuError::InvalidPermissions);
    }
    Ok(flags | PTE_PAGE_VALID)
}

fn split_iova(iova: u64) -> (usize, usize) {
    let dte_idx = ((iova >> DTE_INDEX_SHIFT) as usize) & DTE_INDEX_MASK;
    let pte_idx = ((iova >> TABLE_SHIFT) as usize) & PTE_INDEX_MASK;
    (dte_idx, pte_idx)
}

fn encode_dte_v2(pt_phys: u64) -> Result<u32, IommuError> {
    if !pt_phys.is_multiple_of(PAGE_SIZE as u64) || pt_phys >= MAX_PHYS_END {
        return Err(IommuError::InvalidAddress);
    }
    let packed = (pt_phys & V2_LO_ADDR_MASK)
        | ((pt_phys & V2_HI_MASK1) >> V2_HI_SHIFT1)
        | ((pt_phys & V2_HI_MASK2) >> V2_HI_SHIFT2);
    Ok(((packed as u32) & DTE_PT_ADDR_MASK_V2) | DTE_PT_VALID)
}

fn decode_dte_v2(dte: u32) -> u64 {
    let raw = dte as u64;
    (raw & V2_LO_ADDR_MASK)
        | ((raw & DTE_HI_MASK1) << V2_HI_SHIFT1)
        | ((raw & DTE_HI_MASK2) << V2_HI_SHIFT2)
}

fn encode_pte_v2_unchecked(page_phys: u64, pte_flags: u32) -> u32 {
    let packed = (page_phys & V2_LO_ADDR_MASK)
        | ((page_phys & V2_HI_MASK1) >> V2_HI_SHIFT1)
        | ((page_phys & V2_HI_MASK2) >> V2_HI_SHIFT2);
    ((packed as u32) & DTE_PT_ADDR_MASK_V2) | pte_flags
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, sync::Arc};
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

    use super::*;

    struct MockMemory {
        next_phys: AtomicU64,
        alloc_count: AtomicUsize,
        free_count: AtomicUsize,
        sync_count: AtomicUsize,
        sync_bytes: AtomicUsize,
        fail_after: AtomicUsize,
    }

    impl MockMemory {
        fn new(start_phys: u64, fail_after: usize) -> &'static Self {
            Box::leak(Box::new(Self {
                next_phys: AtomicU64::new(start_phys),
                alloc_count: AtomicUsize::new(0),
                free_count: AtomicUsize::new(0),
                sync_count: AtomicUsize::new(0),
                sync_bytes: AtomicUsize::new(0),
                fail_after: AtomicUsize::new(fail_after),
            }))
        }
    }

    #[repr(C, align(4096))]
    struct PageBuf([u8; PAGE_SIZE]);

    // SAFETY: unit-test backing allocates distinct page-aligned heap pages and
    // records every `sync_for_device` and `deallocate` call.
    unsafe impl PhysicalMemory for MockMemory {
        fn allocate(&'static self, layout: Layout) -> Result<PhysicalRegion, IommuError> {
            assert_eq!(layout.size(), PAGE_SIZE);
            assert_eq!(layout.align(), PAGE_SIZE);
            let idx = self.alloc_count.load(Ordering::SeqCst);
            if idx >= self.fail_after.load(Ordering::SeqCst) {
                return Err(IommuError::OutOfMemory);
            }
            self.alloc_count.fetch_add(1, Ordering::SeqCst);
            let physical = self.next_phys.fetch_add(PAGE_SIZE as u64, Ordering::SeqCst);
            let boxed = Box::new(PageBuf([0xaa; PAGE_SIZE]));
            let ptr = NonNull::new(Box::into_raw(boxed).cast::<u8>()).unwrap();
            // SAFETY: `ptr` is uniquely owned and `PAGE_SIZE` bytes, aligned to 4096.
            Ok(unsafe { PhysicalRegion::new(ptr, physical, layout, self) })
        }

        fn sync_for_device(&self, _ptr: NonNull<u8>, len: usize) {
            self.sync_count.fetch_add(1, Ordering::SeqCst);
            self.sync_bytes.fetch_add(len, Ordering::SeqCst);
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, _physical: u64, layout: Layout) {
            assert_eq!(layout.size(), PAGE_SIZE);
            self.free_count.fetch_add(1, Ordering::SeqCst);
            // SAFETY: matches `Box::into_raw(Box::new(PageBuf(...)))` in `allocate`.
            unsafe { drop(Box::from_raw(ptr.as_ptr().cast::<PageBuf>())) };
        }
    }

    static MOCK_TIME_NS: AtomicU64 = AtomicU64::new(0);

    fn mock_now() -> u64 {
        MOCK_TIME_NS.fetch_add(100_000, Ordering::SeqCst)
    }

    const MAX_RECORDED_ZAPS: usize = 8;

    pub(super) struct MockBank {
        memory: &'static MockMemory,
        dte_addr: AtomicU32,
        status: AtomicU32,
        int_rawstat: AtomicU32,
        int_mask: AtomicU32,
        auto_gating: AtomicU32,
        fault_addr: AtomicU32,
        zap_lines: [AtomicU32; MAX_RECORDED_ZAPS],
        zap_count: AtomicUsize,
        zap_all_count: AtomicUsize,
        reset_count: AtomicUsize,
        fail_enable: AtomicBool,
        fail_stall: AtomicBool,
        fail_reset: AtomicBool,
        syncs_seen_at_enable: AtomicUsize,
        syncs_seen_at_zap: AtomicUsize,
    }

    impl MockBank {
        fn new(memory: &'static MockMemory) -> Arc<Self> {
            Arc::new(Self {
                memory,
                dte_addr: AtomicU32::new(0),
                status: AtomicU32::new(0),
                int_rawstat: AtomicU32::new(0),
                int_mask: AtomicU32::new(IRQ_MASK),
                auto_gating: AtomicU32::new(0x0000_0001),
                fault_addr: AtomicU32::new(0),
                zap_lines: core::array::from_fn(|_| AtomicU32::new(0)),
                zap_count: AtomicUsize::new(0),
                zap_all_count: AtomicUsize::new(0),
                reset_count: AtomicUsize::new(0),
                fail_enable: AtomicBool::new(false),
                fail_stall: AtomicBool::new(false),
                fail_reset: AtomicBool::new(false),
                syncs_seen_at_enable: AtomicUsize::new(0),
                syncs_seen_at_zap: AtomicUsize::new(0),
            })
        }

        fn recorded_zaps(&self) -> Vec<u32> {
            let count = self.zap_count.load(Ordering::SeqCst).min(MAX_RECORDED_ZAPS);
            (0..count)
                .map(|i| self.zap_lines[i].load(Ordering::SeqCst))
                .collect()
        }

        pub(super) fn read(&self, offset: usize) -> u32 {
            match offset {
                REG_DTE_ADDR => self.dte_addr.load(Ordering::SeqCst),
                REG_STATUS => self.status.load(Ordering::SeqCst),
                REG_PAGE_FAULT_ADDR => self.fault_addr.load(Ordering::SeqCst),
                REG_INT_RAWSTAT => self.int_rawstat.load(Ordering::SeqCst),
                REG_INT_MASK => self.int_mask.load(Ordering::SeqCst),
                REG_INT_STATUS => {
                    self.int_rawstat.load(Ordering::SeqCst) & self.int_mask.load(Ordering::SeqCst)
                }
                REG_AUTO_GATING => self.auto_gating.load(Ordering::SeqCst),
                _ => 0,
            }
        }

        pub(super) fn write(&self, offset: usize, value: u32) {
            match offset {
                REG_DTE_ADDR => {
                    // Hardware preserves [31:4] on v2 and ignores [3:0].
                    self.dte_addr
                        .store(value & DTE_PT_ADDR_MASK_V2, Ordering::SeqCst);
                }
                REG_COMMAND => match value {
                    CMD_ENABLE_PAGING => {
                        self.syncs_seen_at_enable.store(
                            self.memory.sync_count.load(Ordering::SeqCst),
                            Ordering::SeqCst,
                        );
                        if !self.fail_enable.load(Ordering::SeqCst) {
                            self.status
                                .fetch_or(STATUS_PAGING_ENABLED, Ordering::SeqCst);
                        }
                    }
                    CMD_DISABLE_PAGING => {
                        if self.read(REG_STATUS) & STATUS_PAGING_ENABLED != 0 {
                            assert_ne!(self.read(REG_STATUS) & STATUS_STALL_ACTIVE, 0);
                        }
                        if !self.fail_reset.load(Ordering::SeqCst) {
                            self.status
                                .fetch_and(!STATUS_PAGING_ENABLED, Ordering::SeqCst);
                        }
                    }
                    CMD_ENABLE_STALL => {
                        if !self.fail_stall.load(Ordering::SeqCst) {
                            self.status.fetch_or(STATUS_STALL_ACTIVE, Ordering::SeqCst);
                        }
                    }
                    CMD_DISABLE_STALL => {
                        self.status
                            .fetch_and(!STATUS_STALL_ACTIVE, Ordering::SeqCst);
                    }
                    CMD_ZAP_CACHE => {
                        self.syncs_seen_at_zap.store(
                            self.memory.sync_count.load(Ordering::SeqCst),
                            Ordering::SeqCst,
                        );
                        self.zap_all_count.fetch_add(1, Ordering::SeqCst);
                    }
                    CMD_FORCE_RESET => {
                        self.reset_count.fetch_add(1, Ordering::SeqCst);
                        if !self.fail_reset.load(Ordering::SeqCst) {
                            self.dte_addr.store(0, Ordering::SeqCst);
                            self.status.store(0, Ordering::SeqCst);
                        }
                    }
                    _ => {}
                },
                REG_ZAP_ONE_LINE => {
                    self.syncs_seen_at_zap.store(
                        self.memory.sync_count.load(Ordering::SeqCst),
                        Ordering::SeqCst,
                    );
                    let idx = self.zap_count.fetch_add(1, Ordering::SeqCst);
                    if idx < MAX_RECORDED_ZAPS {
                        self.zap_lines[idx].store(value, Ordering::SeqCst);
                    }
                }
                REG_INT_CLEAR => {
                    self.int_rawstat.fetch_and(!value, Ordering::SeqCst);
                }
                REG_INT_MASK => {
                    self.int_mask.store(value, Ordering::SeqCst);
                }
                REG_AUTO_GATING => {
                    self.auto_gating.store(value, Ordering::SeqCst);
                }
                _ => {}
            }
        }
    }

    fn four_banks(memory: &'static MockMemory) -> (Vec<Arc<MockBank>>, Vec<RegBackend>) {
        let mocks: Vec<_> = (0..4).map(|_| MockBank::new(memory)).collect();
        let backends = mocks.iter().cloned().map(RegBackend::Mock).collect();
        (mocks, backends)
    }

    #[test]
    fn v2_descriptors_round_trip_40bit_physical_addresses_and_reject_overflow() {
        let samples = [
            0x0000_0000_0010_0000_u64,
            0x0000_0000_ffff_f000_u64,
            0x0000_0001_2345_6000_u64,
            0x0000_000f_abcd_e000_u64,
            0x0000_00ff_ffff_f000_u64,
        ];
        for phys in samples {
            let dte = encode_dte_v2(phys).expect("40-bit aligned PA must encode");
            assert_eq!(dte & DTE_PT_VALID, DTE_PT_VALID);
            assert_eq!(decode_dte_v2(dte), phys);

            let flags = validate_map_permissions(MapPermissions::READ | MapPermissions::WRITE)
                .expect("RW must be supported");
            let pte = encode_pte_v2_unchecked(phys, flags);
            assert_eq!(decode_dte_v2(pte), phys);
            assert_eq!(pte & PTE_PAGE_VALID, PTE_PAGE_VALID);
            assert_eq!(pte & PTE_PAGE_READABLE, PTE_PAGE_READABLE);
            assert_eq!(pte & PTE_PAGE_WRITABLE, PTE_PAGE_WRITABLE);
        }

        assert_eq!(encode_dte_v2(1u64 << 40), Err(IommuError::InvalidAddress));
        assert_eq!(encode_dte_v2(0x1001), Err(IommuError::InvalidAddress));
    }

    #[test]
    fn permissions_reject_normal_nc_mmio_and_empty() {
        assert!(RockchipIommu::supports_permissions(MapPermissions::READ));
        assert!(RockchipIommu::supports_permissions(MapPermissions::WRITE));
        assert!(RockchipIommu::supports_permissions(
            MapPermissions::READ | MapPermissions::WRITE
        ));
        assert!(!RockchipIommu::supports_permissions(
            MapPermissions::READ | MapPermissions::WRITE | MapPermissions::NORMAL_NC
        ));
        assert!(!RockchipIommu::supports_permissions(
            MapPermissions::WRITE | MapPermissions::MMIO
        ));
        assert!(!RockchipIommu::supports_permissions(
            MapPermissions::MMIO | MapPermissions::NORMAL_NC
        ));

        assert_eq!(
            validate_map_permissions(MapPermissions::READ | MapPermissions::NORMAL_NC),
            Err(IommuError::UnsupportedHardware)
        );
        assert_eq!(
            validate_map_permissions(MapPermissions::WRITE | MapPermissions::MMIO),
            Err(IommuError::UnsupportedHardware)
        );
        assert_eq!(
            validate_map_permissions(MapPermissions::MMIO | MapPermissions::NORMAL_NC),
            Err(IommuError::InvalidPermissions)
        );
    }

    #[test]
    fn enable_syncs_dt_masks_irqs_and_maps_above_4gib() {
        let mem = MockMemory::new(0x0000_0001_2000_0000, usize::MAX);
        let (mocks, backends) = four_banks(mem);
        let mut iommu =
            RockchipIommu::with_backends(backends, DmaDomainId(1), mem, mock_now).unwrap();
        // Simulate a bank inherited with paging enabled from the boot loader.
        mocks[1]
            .status
            .store(STATUS_PAGING_ENABLED, Ordering::SeqCst);
        let statuses = iommu.enable().expect("all four banks must enable");
        assert_eq!(statuses.len(), 4);
        for (idx, status) in statuses.iter().enumerate() {
            assert!(status.paging_enabled());
            assert_eq!(status.decoded_dte_phys, 0x0000_0001_2000_0000);
            assert_eq!(mocks[idx].read(REG_INT_MASK), 0);
            assert!(mocks[idx].syncs_seen_at_enable.load(Ordering::SeqCst) >= 1);
            assert_ne!(
                mocks[idx].read(REG_AUTO_GATING) & AUTO_GATING_DISABLE_FETCH_DTE_TIME_LIMIT,
                0
            );
        }

        let syncs_before_map = mem.sync_count.load(Ordering::SeqCst);
        iommu
            .map_pages(
                0x0040_2000,
                0x0000_0002_3456_7000,
                PAGE_SIZE * 2,
                MapPermissions::READ | MapPermissions::WRITE,
            )
            .expect("40-bit PA map must succeed");
        assert!(mem.sync_count.load(Ordering::SeqCst) >= syncs_before_map + 3);
        for mock in &mocks {
            assert_eq!(mock.recorded_zaps().as_slice(), &[0x0040_2000, 0x0040_3000]);
            assert!(mock.syncs_seen_at_zap.load(Ordering::SeqCst) >= syncs_before_map + 3);
            assert_eq!(mock.read(REG_STATUS) & STATUS_STALL_ACTIVE, 0);
        }

        // Duplicate mapping must be rejected without touching existing tables.
        assert_eq!(
            iommu.map_pages(
                0x0040_3000,
                0x0000_0002_3456_9000,
                PAGE_SIZE,
                MapPermissions::READ,
            ),
            Err(IommuError::AlreadyMapped)
        );
        assert_eq!(
            iommu.unmap_and_sync(0x0040_4000, PAGE_SIZE),
            Err(IommuError::NotMapped)
        );
        assert_eq!(
            iommu.map_pages(0, 0x0000_0002_3456_a000, PAGE_SIZE, MapPermissions::READ),
            Err(IommuError::InvalidAddress)
        );
        assert_eq!(
            iommu.map_pages(
                0x1000,
                0x0000_00ff_ffff_f000,
                PAGE_SIZE * 2,
                MapPermissions::READ
            ),
            Err(IommuError::InvalidAddress)
        );

        iommu
            .unmap_and_sync(0x0040_2000, PAGE_SIZE * 2)
            .expect("unmap must succeed");
        // Enabled domain retains tables on drop rather than freeing live roots.
        drop(iommu);
        assert_eq!(mem.free_count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn multi_pt_oom_rolls_back_without_linking_dtes_or_leaking() {
        // Allow root DT (alloc 0) + first L2 PT (alloc 1), fail second L2 PT (alloc 2).
        let mem = MockMemory::new(0x0000_0001_2800_0000, 2);
        let (_, backends) = four_banks(mem);
        let mut iommu =
            RockchipIommu::with_backends(backends, DmaDomainId(1), mem, mock_now).unwrap();
        iommu.enable().unwrap();

        // Spans DTE 0 (0x003f_f000) and DTE 1 (0x0040_0000).
        assert_eq!(
            iommu.map_pages(
                0x003f_f000,
                0x0000_0001_2900_0000,
                PAGE_SIZE * 2,
                MapPermissions::READ | MapPermissions::WRITE,
            ),
            Err(IommuError::OutOfMemory)
        );
        assert_eq!(mem.alloc_count.load(Ordering::SeqCst), 2);
        assert_eq!(mem.free_count.load(Ordering::SeqCst), 1);
        assert!(!iommu.is_quarantined());
        assert!(iommu.pts[0].is_none());
        assert!(iommu.pts[1].is_none());
        let dt = iommu.dt.as_ref().unwrap();
        assert_eq!(dt.read_u32(0), 0);
        assert_eq!(dt.read_u32(1), 0);
    }

    #[test]
    fn partial_enable_failure_rolls_back_earlier_banks() {
        let mem = MockMemory::new(0x0000_0001_3000_0000, usize::MAX);
        let (mocks, backends) = four_banks(mem);
        mocks[2].fail_enable.store(true, Ordering::SeqCst);

        let mut iommu =
            RockchipIommu::with_backends(backends, DmaDomainId(1), mem, mock_now).unwrap();
        assert_eq!(iommu.enable(), Err(IommuError::CommandTimeout));
        assert!(!iommu.is_enabled());
        assert!(!iommu.is_quarantined());
        for mock in &mocks[..3] {
            assert_eq!(mock.read(REG_STATUS) & STATUS_PAGING_ENABLED, 0);
            assert_eq!(mock.read(REG_DTE_ADDR), 0);
        }
        drop(iommu);
        assert_eq!(mem.free_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unmap_timeout_quarantines_domain_and_retains_page_tables() {
        let mem = MockMemory::new(0x0000_0001_4000_0000, usize::MAX);
        let (mocks, backends) = four_banks(mem);
        let mut iommu =
            RockchipIommu::with_backends(backends, DmaDomainId(1), mem, mock_now).unwrap();
        iommu.enable().unwrap();
        iommu
            .map_pages(
                0x1000,
                0x0000_0001_5000_0000,
                PAGE_SIZE,
                MapPermissions::READ | MapPermissions::WRITE,
            )
            .unwrap();

        mocks[3].fail_stall.store(true, Ordering::SeqCst);
        assert_eq!(
            iommu.unmap_and_sync(0x1000, PAGE_SIZE),
            Err(IommuError::CommandTimeout)
        );
        assert!(iommu.is_quarantined());
        assert_eq!(
            iommu.map_pages(
                0x2000,
                0x0000_0001_5000_1000,
                PAGE_SIZE,
                MapPermissions::READ
            ),
            Err(IommuError::Busy)
        );
        // Earlier banks that stalled before bank 3 timed out must be unstalled.
        for mock in &mocks[..3] {
            assert_eq!(mock.read(REG_STATUS) & STATUS_STALL_ACTIVE, 0);
        }
        drop(iommu);
        assert_eq!(mem.free_count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn fault_snapshot_decodes_access_and_clears_rawstat() {
        let mem = MockMemory::new(0x0000_0001_6000_0000, usize::MAX);
        let (mocks, backends) = four_banks(mem);
        let mut iommu =
            RockchipIommu::with_backends(backends, DmaDomainId(1), mem, mock_now).unwrap();
        iommu.enable().unwrap();

        mocks[1].status.store(
            STATUS_PAGING_ENABLED | STATUS_PAGE_FAULT_ACTIVE | STATUS_PAGE_FAULT_IS_WRITE,
            Ordering::SeqCst,
        );
        mocks[1]
            .int_rawstat
            .store(IRQ_PAGE_FAULT | IRQ_BUS_ERROR, Ordering::SeqCst);
        mocks[1].fault_addr.store(0x00ab_c000, Ordering::SeqCst);

        assert!(iommu.check_active().is_err());
        assert!(iommu.is_quarantined());
        let faulted = iommu.ack_fault_irqs();
        assert_eq!(faulted.len(), 1);
        let f = faulted[0];
        assert_eq!(f.index, 1);
        assert!(f.page_fault_active());
        assert!(f.fault_is_write());
        assert!(f.bus_error());
        assert_eq!(f.fault_addr, 0x00ab_c000);
        assert_eq!(mocks[1].read(REG_INT_RAWSTAT), 0);
    }

    #[test]
    fn two_phase_map_pages_allocates_outside_lock_and_drops_stale_candidate() {
        let mem = MockMemory::new(0x0000_0001_7000_0000, usize::MAX);
        let (_mocks, backends) = four_banks(mem);
        let mut iommu =
            RockchipIommu::with_backends(backends, DmaDomainId(1), mem, mock_now).unwrap();
        iommu.enable().unwrap();
        let allocs_after_init = mem.alloc_count.load(Ordering::SeqCst);

        // First call requests DTE 0 without allocating inside the controller.
        let mut candidates = Vec::new();
        assert_eq!(
            iommu.try_map_pages_with_candidates(
                0x1000,
                0x0000_0001_8000_0000,
                PAGE_SIZE,
                MapPermissions::READ,
                &mut candidates,
            ),
            Ok(MapPagesOutcome::NeedsPageTable { dte_idx: 0 })
        );
        assert_eq!(mem.alloc_count.load(Ordering::SeqCst), allocs_after_init);

        // Allocate outside, race a mapping at 0x1000, then retry: candidate is rejected and freed.
        candidates.push((0, allocate_page_table(iommu.memory()).unwrap()));
        iommu
            .map_pages(
                0x1000,
                0x0000_0001_8000_1000,
                PAGE_SIZE,
                MapPermissions::READ,
            )
            .unwrap();
        assert!(
            iommu
                .try_map_pages_with_candidates(
                    0x1000,
                    0x0000_0001_8000_0000,
                    PAGE_SIZE,
                    MapPermissions::READ,
                    &mut candidates,
                )
                .is_err()
        );
        let frees_before_drop = mem.free_count.load(Ordering::SeqCst);
        candidates.clear();
        assert_eq!(mem.free_count.load(Ordering::SeqCst), frees_before_drop + 1);

        // A two-page range crossing DTE 0 -> DTE 1 maps via out-of-lock allocation.
        let cross_iova = ((ENTRIES_PER_TABLE - 1) * PAGE_SIZE) as u64;
        assert_eq!(
            iommu.try_map_pages_with_candidates(
                cross_iova,
                0x0000_0001_8000_2000,
                2 * PAGE_SIZE,
                MapPermissions::READ | MapPermissions::WRITE,
                &mut candidates,
            ),
            Ok(MapPagesOutcome::NeedsPageTable { dte_idx: 1 })
        );
        candidates.push((1, allocate_page_table(iommu.memory()).unwrap()));
        assert_eq!(
            iommu.try_map_pages_with_candidates(
                cross_iova,
                0x0000_0001_8000_2000,
                2 * PAGE_SIZE,
                MapPermissions::READ | MapPermissions::WRITE,
                &mut candidates,
            ),
            Ok(MapPagesOutcome::Mapped)
        );
        assert!(candidates.is_empty());

        // An unencodable (>40-bit) L2 PT address fails allocation without linking
        // any DTE or leaking the already-allocated earlier candidate.
        let bad_mem = MockMemory::new(0x0000_0100_0000_0000, usize::MAX);
        assert!(allocate_page_table(bad_mem).is_err());
        assert_eq!(bad_mem.alloc_count.load(Ordering::SeqCst), 1);
        assert_eq!(bad_mem.free_count.load(Ordering::SeqCst), 1);

        let mut snapshots = [None; 4];
        assert_eq!(iommu.fill_bank_statuses(&mut snapshots), 4);
        assert!(snapshots.iter().all(|slot| slot.is_some()));
    }
}
