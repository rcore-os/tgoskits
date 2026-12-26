use heapless::Vec;

use crate::{FrameAllocator, PageTableEntry, PageTableRef, TableMeta, VirtAddr, frame::Frame};

/// Maximum stack depth for page table walker
const MAX_WALK_DEPTH: usize = 8;

/// 页表项信息，包含原PTE对象
#[derive(Debug, Clone, Copy)]
pub struct PteInfo<P: PageTableEntry> {
    /// 页表级别（1=叶子页表，数字越大级别越高）
    pub level: usize,
    /// 此页表项对应的虚拟地址
    pub vaddr: VirtAddr,
    /// 此页表项是否为最终映射（叶子级别或大页）
    /// - true: 有效的叶子级别映射或大页映射
    /// - false: 无效项或中间级别的页表指针
    pub is_final_mapping: bool,
    /// 原页表项对象
    pub pte: P,
}

/// 页表遍历配置
#[derive(Debug, Clone, Copy)]
pub struct WalkConfig {
    /// 起始虚拟地址（包含）
    pub start_vaddr: VirtAddr,
    /// 结束虚拟地址（不包含）
    pub end_vaddr: VirtAddr,
}

/// 页表遍历迭代器
pub struct PageTableWalker<'a, T: TableMeta, A: FrameAllocator> {
    _phantom: core::marker::PhantomData<&'a ()>,
    config: WalkConfig,
    // 内部状态管理 - 使用heapless::Vec
    stack: Vec<WalkState<T, A>, MAX_WALK_DEPTH>,
    finished: bool,
    skip_unused: bool,
}

/// 遍历状态
#[derive(Clone, Copy)]
struct WalkState<T: TableMeta, A: FrameAllocator> {
    frame: Frame<T, A>,
    level: usize,
    index: usize,
    base_vaddr: VirtAddr,
    end_index: usize,
    contains_end: bool,
}

impl<'a, T: TableMeta, A: FrameAllocator> PageTableWalker<'a, T, A> {
    /// 创建新的页表遍历器
    pub fn new(page_table: &'a PageTableRef<T, A>, config: WalkConfig) -> Self {
        let mut walker = Self {
            _phantom: core::marker::PhantomData,
            config,
            stack: Vec::new(),
            finished: false,
            skip_unused: false,
        };

        // 初始化栈，从根页表开始
        if walker.config.start_vaddr < walker.config.end_vaddr {
            let root_state = WalkState {
                frame: page_table.root.clone(),
                level: Frame::<T, A>::table_levels(),
                index: Frame::<T, A>::virt_to_index(
                    walker.config.start_vaddr,
                    Frame::<T, A>::table_levels(),
                ),
                base_vaddr: VirtAddr::from_usize(0),
                end_index: page_table.root.len(),
                contains_end: false,
            };
            walker.stack.push(root_state).ok(); // 栈容量足够时一定成功
        } else {
            walker.finished = true;
        }

        walker
    }

    pub(crate) fn new_occupied(page_table: &'a PageTableRef<T, A>, config: WalkConfig) -> Self {
        let mut walker = Self::new(page_table, config);
        walker.skip_unused = true;
        if let Some(root) = walker.stack.last_mut() {
            root.end_index = Frame::<T, A>::virt_to_index(config.end_vaddr - 1, root.level) + 1;
            root.contains_end = true;
        }
        walker
    }

    /// 查找下一个页表项（遍历所有项）
    fn find_next_entry(&mut self) -> Option<PteInfo<T::P>> {
        loop {
            if self.finished {
                return None;
            }

            if self.stack.is_empty() {
                self.finished = true;
                return None;
            }

            let state = self.stack.last_mut().unwrap();

            // 检查当前级别是否还有更多条目
            if state.index >= state.end_index {
                self.stack.pop();
                continue;
            }

            // 获取页表项
            let entries = state.frame.as_slice();
            let pte = entries[state.index];
            state.index += 1;

            if self.skip_unused && pte.unused() {
                continue;
            }

            // 获取当前条目的虚拟地址 - 重建完整的虚拟地址
            let current_vaddr = T::canonicalize_vaddr(Frame::<T, A>::reconstruct_vaddr(
                state.index - 1,
                state.level,
                state.base_vaddr,
            ));

            // A range may begin inside an entry owned by an upper-level page
            // table. Compare the represented interval rather than only the
            // entry base, otherwise the walker skips the child table that
            // contains `start_vaddr` and has to fall back to a full-tree walk.
            let entry_end = current_vaddr
                .as_usize()
                .saturating_add(Frame::<T, A>::level_size(state.level));
            if entry_end <= self.config.start_vaddr.as_usize() {
                continue;
            }

            if current_vaddr >= self.config.end_vaddr {
                self.finished = true;
                return None;
            }

            // 判断是否为最终映射
            // - 无效项：不是最终映射
            // - 有效且是大页：是最终映射
            // - 有效且在叶子级别（level == 1）：是最终映射
            // - 有效但在中间级别且不是大页：不是最终映射（页表指针）
            let is_dir = state.level > 1;
            let is_huge = pte.huge(is_dir);
            let is_final_mapping = pte.present() && (is_huge || state.level == 1);

            // 如果是有效的子页表项（中间级别的页表指针），需要深入下一级
            if pte.present() && !is_huge && state.level > 1 {
                let child_frame = Frame::from_paddr(pte.paddr(true), state.frame.allocator.clone());

                // 计算子页表的基地址：当前条目的虚拟地址就是子页表覆盖的地址范围起点
                let child_base_vaddr = current_vaddr;
                let contains_end = state.contains_end
                    && state.index - 1
                        == Frame::<T, A>::virt_to_index(self.config.end_vaddr - 1, state.level);
                let end_index = if contains_end {
                    Frame::<T, A>::virt_to_index(self.config.end_vaddr - 1, state.level - 1) + 1
                } else {
                    child_frame.len()
                };

                // 创建子页表状态并压入栈中
                let child_state = WalkState {
                    frame: child_frame,
                    level: state.level - 1,
                    index: if current_vaddr < self.config.start_vaddr {
                        Frame::<T, A>::virt_to_index(self.config.start_vaddr, state.level - 1)
                    } else {
                        0
                    },
                    base_vaddr: child_base_vaddr,
                    end_index,
                    contains_end,
                };

                // 先返回当前中间级别的页表项，然后压入子页表状态
                let level = state.level;
                let vaddr = current_vaddr;

                self.stack.push(child_state).ok();

                return Some(PteInfo {
                    level,
                    vaddr,
                    pte,
                    is_final_mapping,
                });
            }

            // 返回页表项信息（无效项、叶子级别或大页）
            return Some(PteInfo {
                level: state.level,
                vaddr: current_vaddr,
                pte,
                is_final_mapping,
            });
        }
    }
}

impl<'a, T: TableMeta, A: FrameAllocator> Iterator for PageTableWalker<'a, T, A> {
    type Item = PteInfo<T::P>;

    fn next(&mut self) -> Option<Self::Item> {
        self.find_next_entry()
    }
}
