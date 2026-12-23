use crate::{
    FrameAllocator, PageTableEntry, PagingError, PagingResult, PhysAddr, PteConfigOf, TableMeta,
    VirtAddr,
    frame::Frame,
    plan::{FrameCountError, WalkOutcome, WalkPolicy, WalkRange},
};

/// 页表映射配置
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MapConfig<C> {
    /// Page-aligned virtual start address of the mapping.
    pub vaddr: VirtAddr,
    /// Page-aligned physical start address.
    pub paddr: PhysAddr,
    /// Number of bytes to map; a partial final page still consumes one leaf.
    pub size: usize,
    /// Page Table Entry 配置模板
    ///
    /// 所有页表项将使用此配置创建（除了物理地址位）
    pub pte: C,
    /// Whether aligned contiguous ranges may use block descriptors up to
    /// [`TableMeta::MAX_BLOCK_LEVEL`].
    pub allow_huge: bool,
    /// Whether each changed leaf or block is invalidated during the operation.
    pub flush: bool,
}

/// 内部映射递归配置
#[derive(Clone, Copy)]
pub struct MapRecursiveConfig<C> {
    /// Inclusive virtual start address of the remaining mapping range.
    pub start_vaddr: VirtAddr,
    /// Physical address corresponding to `start_vaddr`.
    pub start_paddr: PhysAddr,
    /// Exclusive virtual end address of the mapping range.
    pub end_vaddr: VirtAddr,
    /// Current page-table level, where `1` is a leaf table.
    pub level: usize,
    /// Whether the mapping may use block descriptors when alignment permits.
    pub allow_huge: bool,
    /// Whether installed descriptors are invalidated as they are written.
    pub flush: bool,
    /// PTE configuration copied into every leaf or block descriptor.
    pub pte_template: C,
}

/// 取消映射配置
#[derive(Clone, Copy)]
pub struct UnmapConfig {
    /// Page-aligned virtual start address to unmap.
    pub start_vaddr: VirtAddr,
    /// Number of bytes to unmap, which must be page aligned.
    pub size: usize,
    /// Invalidate each removed leaf immediately. When false, the caller must
    /// invalidate remaining stale leaf translations before reusing their pages.
    /// Detached child tables always require completed invalidation before free,
    /// independent of this flag.
    pub flush: bool,
}

/// 内部取消映射递归配置
#[derive(Clone, Copy)]
pub struct UnmapRecursiveConfig {
    /// Inclusive virtual start address of the remaining unmap range.
    pub start_vaddr: VirtAddr,
    /// Exclusive virtual end address of the remaining unmap range.
    pub end_vaddr: VirtAddr,
    /// Current page-table level, where `1` is a leaf table.
    pub level: usize,
    /// Defers only leaf invalidation; detached-table retirement still flushes.
    pub flush: bool,
    pub(crate) retained_root_entries: Option<(usize, usize)>,
}

impl<C> core::fmt::Debug for MapConfig<C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MapConfig")
            .field("vaddr", &format_args!("{:#x}", self.vaddr.as_usize()))
            .field("paddr", &format_args!("{:#x}", self.paddr.as_usize()))
            .field("size", &format_args!("{:#x}", self.size))
            .field("allow_huge", &self.allow_huge)
            .field("flush", &self.flush)
            .finish()
    }
}

pub(crate) enum MapChunk<C> {
    Leaf {
        vaddr: VirtAddr,
        paddr: PhysAddr,
        huge: bool,
    },
    Table(MapRecursiveConfig<C>),
}

impl<C: Copy> MapRecursiveConfig<C> {
    /// Visits each entry touched at this level in address order.
    pub(crate) fn for_each_chunk<T: TableMeta>(
        self,
        mut visit: impl FnMut(MapChunk<C>) -> PagingResult,
    ) -> PagingResult {
        let mut callback_error = None;
        let outcome = crate::plan::for_each_planned_chunk(
            self.level,
            T::PAGE_SIZE,
            T::LEVEL_BITS,
            WalkPolicy {
                max_block_level: T::MAX_BLOCK_LEVEL,
                allow_huge: self.allow_huge,
            },
            WalkRange {
                start_vaddr: self.start_vaddr.as_usize(),
                start_paddr: self.start_paddr.as_usize(),
                end_vaddr: self.end_vaddr.as_usize(),
            },
            &mut callback_error,
            |chunk| {
                if chunk.leaf {
                    visit(MapChunk::Leaf {
                        vaddr: VirtAddr::from_usize(chunk.start_vaddr),
                        paddr: PhysAddr::from_usize(chunk.start_paddr),
                        huge: chunk.huge,
                    })
                } else {
                    visit(MapChunk::Table(Self {
                        start_vaddr: VirtAddr::from_usize(chunk.start_vaddr),
                        start_paddr: PhysAddr::from_usize(chunk.start_paddr),
                        end_vaddr: VirtAddr::from_usize(chunk.table_end_vaddr),
                        level: self.level - 1,
                        allow_huge: self.allow_huge,
                        flush: self.flush,
                        pte_template: self.pte_template,
                    }))
                }
            },
        );
        match outcome {
            WalkOutcome::Complete => Ok(()),
            WalkOutcome::Callback { .. } => match callback_error {
                Some(error) => Err(error),
                None => unreachable!("callback failure without error payload"),
            },
            WalkOutcome::VirtualAddressOverflow { .. } => Err(PagingError::address_overflow(
                "page-table address advance overflow",
            )),
            WalkOutcome::PhysicalAddressOverflow { .. } => Err(PagingError::address_overflow(
                "Physical address advance in map",
            )),
        }
    }

    pub(crate) fn table_frames<T: TableMeta>(self) -> PagingResult<usize> {
        crate::plan::table_frames(
            self.level,
            T::PAGE_SIZE,
            T::LEVEL_BITS,
            WalkPolicy {
                max_block_level: T::MAX_BLOCK_LEVEL,
                allow_huge: self.allow_huge,
            },
            WalkRange {
                start_vaddr: self.start_vaddr.as_usize(),
                start_paddr: self.start_paddr.as_usize(),
                end_vaddr: self.end_vaddr.as_usize(),
            },
        )
        .map_err(|failure| match failure {
            FrameCountError::VirtualAddress { .. } => {
                PagingError::address_overflow("page-table address advance overflow")
            }
            FrameCountError::PhysicalAddress { .. } => {
                PagingError::address_overflow("Physical address advance in map")
            }
            FrameCountError::TooManyFrames { .. } => {
                PagingError::address_overflow("Page-table frame count")
            }
        })
    }
}

impl<T, A> Frame<T, A>
where
    T: TableMeta,
    A: FrameAllocator,
{
    /// Maps a range beginning at this table level.
    pub fn map_range_recursive(
        &mut self,
        config: MapRecursiveConfig<PteConfigOf<T>>,
    ) -> PagingResult<()> {
        config.for_each_chunk::<T>(|chunk| match chunk {
            MapChunk::Leaf { vaddr, paddr, huge } => {
                let index = Self::virt_to_index(vaddr, config.level);
                let entry = &mut self.as_slice_mut()[index];
                if !entry.unused() {
                    return Err(PagingError::mapping_conflict(vaddr, entry.paddr(huge)));
                }
                *entry = T::P::new_page(paddr, config.pte_template, huge);

                if config.flush {
                    T::flush(Some(vaddr));
                }
                Ok(())
            }
            MapChunk::Table(child) => {
                let index = Self::virt_to_index(child.start_vaddr, config.level);
                let entry = self.as_slice()[index];
                let allocator = self.allocator.clone();
                let mut frame = if entry.unused() {
                    let frame = Self::new(allocator)?;
                    self.as_slice_mut()[index] = T::P::new_table(frame.paddr);
                    frame
                } else {
                    if entry.huge(true) {
                        return Err(PagingError::mapping_conflict(
                            child.start_vaddr,
                            entry.paddr(true),
                        ));
                    }
                    if !entry.present() {
                        return Err(PagingError::hierarchy_error(
                            "Non-present intermediate entry is not a leaf",
                        ));
                    }
                    Self::from_paddr(entry.paddr(true), allocator)
                };
                frame.map_range_recursive(child)
            }
        })
    }

    /// Recursively clears leaf mappings.
    ///
    /// Returns whether this frame is empty and can be reclaimed by its caller.
    /// This is the existing generic page-table contract used by stage-2 and
    /// single-owner domains. Stage-1 owners that require remote shootdown
    /// confirmation use `PageTableRef::unmap_page_deferred` instead.
    pub fn unmap_range_recursive(&mut self, config: UnmapRecursiveConfig) -> PagingResult<bool> {
        let mut vaddr = config.start_vaddr;
        let mut can_reclaim = true;
        let allocator = self.allocator.clone();

        while vaddr < config.end_vaddr {
            let index = Self::virt_to_index(vaddr, config.level);
            let level_size = Self::level_size(config.level);
            let remaining_size = config.end_vaddr - vaddr;

            let entries = self.as_slice_mut();
            let pte_ref = &mut entries[index];

            // An invalid leaf can still retain its physical address. Treat it
            // as occupied state and clear it instead of skipping it.
            if pte_ref.unused() {
                vaddr = checked_advance(vaddr, level_size.min(remaining_size))?;
                continue;
            }

            if !pte_ref.present() {
                pte_ref.clear();
                if config.flush {
                    T::flush(Some(vaddr));
                }
                vaddr = checked_advance(vaddr, level_size.min(remaining_size))?;
                continue;
            }

            // 如果是叶子级别或者是大页，直接清除
            let is_huge = pte_ref.huge(config.level > 1);
            if config.level == 1 || is_huge {
                // 清除页表项
                pte_ref.clear();

                // 刷新TLB
                if config.flush {
                    T::flush(Some(vaddr));
                }

                vaddr = checked_advance(vaddr, if is_huge { level_size } else { T::PAGE_SIZE })?;
                continue;
            }

            // 中间级别：递归处理子页表
            // 需要在修改pte_ref之前获取所需信息
            let child_paddr = pte_ref.paddr(true);

            // 计算当前页表条目对应的范围结束地址
            let entry_base = (vaddr.as_usize() / level_size)
                .checked_mul(level_size)
                .ok_or_else(|| {
                    PagingError::address_overflow(
                        "Page-table entry base overflow in unmap_range_recursive",
                    )
                })?;
            let current_entry_end = match entry_base.checked_add(level_size) {
                Some(end) => end,
                None if config.end_vaddr.as_usize() > entry_base => config.end_vaddr.as_usize(),
                None => {
                    return Err(PagingError::address_overflow(
                        "Page-table entry end overflow in unmap_range_recursive",
                    ));
                }
            };
            let next_level_vaddr =
                VirtAddr::from_usize(current_entry_end.min(config.end_vaddr.as_usize()));

            {
                let mut child_frame: Frame<T, A> =
                    Frame::from_paddr(child_paddr, allocator.clone());
                let child_config = UnmapRecursiveConfig {
                    start_vaddr: vaddr,
                    end_vaddr: next_level_vaddr,
                    level: config.level - 1,
                    flush: config.flush,
                    retained_root_entries: None,
                };

                let child_can_reclaim = child_frame.unmap_range_recursive(child_config)?;

                if child_can_reclaim
                    && config
                        .retained_root_entries
                        .is_some_and(|(start, end)| start <= index && index < end)
                {
                    can_reclaim = false;
                } else if child_can_reclaim {
                    // 子页表完全为空，可以回收
                    // 清除指向子页表的PTE
                    pte_ref.clear();
                    // Descriptor unlink must become visible and invalidated
                    // within the metadata flush domain before allocator reuse,
                    // even when leaf flushes are deferred.
                    T::flush_batch(core::slice::from_ref(&vaddr));
                    allocator.dealloc_frame(child_paddr);
                } else {
                    can_reclaim = false;
                }
            }

            vaddr = next_level_vaddr;
        }

        if can_reclaim {
            can_reclaim = self.as_slice().iter().all(PageTableEntry::unused);
        }
        Ok(can_reclaim)
    }
}

fn checked_advance(address: VirtAddr, amount: usize) -> PagingResult<VirtAddr> {
    address
        .as_usize()
        .checked_add(amount)
        .map(VirtAddr::from_usize)
        .ok_or_else(|| PagingError::address_overflow("page-table address advance overflow"))
}
