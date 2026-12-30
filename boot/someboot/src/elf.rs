use core::ops::Range;

// RELA 重定位结构 (参考 include/uapi/linux/elf.h)
#[repr(C)]
#[cfg(any(target_pointer_width = "32", test))]
pub struct Rela32 {
    pub r_offset: u32, // 需要重定位的地址
    pub r_info: u32,   // 类型和符号索引
    pub r_addend: i32, // 加数值
}

#[repr(C)]
#[cfg(any(target_pointer_width = "64", test))]
pub struct Rela64 {
    pub r_offset: u64, // 需要重定位的地址
    pub r_info: u64,   // 类型和符号索引
    pub r_addend: i64, // 加数值
}

#[cfg(target_pointer_width = "32")]
pub type Rela = Rela32;
#[cfg(target_pointer_width = "64")]
pub type Rela = Rela64;

const fn relocation_type_raw(r_info: u64, elf64: bool) -> u32 {
    if elf64 {
        r_info as u32
    } else {
        (r_info & 0xFF) as u32
    }
}

const fn relocation_info_matches(r_info: u64, r_type: u32) -> bool {
    r_info == r_type as u64
}

#[cfg(any(target_pointer_width = "32", test))]
impl Rela32 {
    /// ELF32_R_TYPE: the type occupies the low 8 bits of `r_info`.
    #[inline]
    fn r_type_raw(&self) -> u32 {
        relocation_type_raw(u64::from(self.r_info), false)
    }

    /// Whether `r_info` encodes exactly this relocation type with no symbol index.
    #[inline]
    fn r_info_matches(&self, r_type: u32) -> bool {
        relocation_info_matches(u64::from(self.r_info), r_type)
    }
}

#[cfg(any(target_pointer_width = "64", test))]
impl Rela64 {
    /// ELF64_R_TYPE: the type occupies the low 32 bits of `r_info`.
    #[inline]
    fn r_type_raw(&self) -> u32 {
        relocation_type_raw(self.r_info, true)
    }

    /// Whether `r_info` encodes exactly this relocation type with no symbol index.
    #[inline]
    fn r_info_matches(&self, r_type: u32) -> bool {
        relocation_info_matches(self.r_info, r_type)
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) mod hot {
    use core::ops::Range;

    use crate::{arch::relocate, boot_resources::PhysicalRange, kexec};

    /// Check the image before calling the statically selected relocation pass.
    /// No function pointer or GOT entry is available at physical entry.
    ///
    /// # Safety
    /// The boot CPU must have exclusive access to the image with translation off.
    /// `window_paddr` must name a readable, immutable two-page handoff window.
    /// `image` and `rela` must be PC-relative addresses from the same image that
    /// `relocate::try_apply` relocates without accessing globals or the GOT.
    #[inline(always)]
    pub(crate) unsafe fn apply(window_paddr: usize, image: usize, rela: Range<usize>) -> usize {
        let empty = rela.start == rela.end;
        // SAFETY: the physical entry supplies the live linker addresses and
        // keeps the handoff window readable and immutable through this check.
        if let Err(error) = unsafe { kexec::precheck_hot_relocations(window_paddr, image, rela) } {
            return error as usize;
        }
        if empty {
            return 0;
        }
        usize::from(!relocate::try_apply())
    }

    /// Restore link-time values once the final mapping is available. Cold boots
    /// and unrepresentable ranges use the architecture's linker-based reset.
    ///
    /// # Safety
    /// The boot CPU must still exclusively own the image and its writable
    /// destinations. The published record, if any, must describe the same
    /// immutable table already validated and applied with `r_type`.
    pub(crate) unsafe fn reset(r_type: u32, sync: impl FnOnce()) {
        let Some(record) = kexec::record() else {
            return relocate::reset();
        };
        if record.rela.len == 0 {
            return;
        }
        let Some(table) = mapped_rela(&record.rela) else {
            return relocate::reset();
        };
        // SAFETY: this is the live alias of the prechecked, unchanged table.
        // Its validated targets are writable at their linked addresses now.
        unsafe { super::reset(table.start as *mut u8, table.end as *const u8, r_type) };
        sync();
    }

    fn mapped_rela(rela: &PhysicalRange) -> Option<Range<usize>> {
        let start = usize::try_from(rela.start).ok()?;
        let len = usize::try_from(rela.len).ok()?;
        let start = crate::mem::phys_to_virt(start) as usize;
        Some(start..start.checked_add(len)?)
    }
}

/// Validates the complete linker table before applying any relative relocation.
/// Returns `false` without writing when a record violates the image bounds.
///
/// # Safety
/// `start..end` must refer to readable initialized storage in the live image.
/// `writable` must be the image's exclusively owned writable storage, obtained
/// from running linker addresses, not from uploaded ELF metadata. The table
/// and destinations must remain stable and exclusively owned until return.
/// In particular, `writable` must exclude the active stack and boot record.
#[must_use]
pub unsafe fn apply_reloc(
    load_offset: i128,
    start: *mut u8,
    end: *const u8,
    r_type: u32,
    writable: Range<usize>,
) -> bool {
    let table = start as usize..end as usize;
    let Some(bytes) = table.end.checked_sub(table.start) else {
        return false;
    };
    if writable.start > writable.end
        || !table.start.is_multiple_of(align_of::<Rela>())
        || !bytes.is_multiple_of(size_of::<Rela>())
        || bytes > isize::MAX as usize
    {
        return false;
    }
    if bytes == 0 {
        return true;
    }
    // SAFETY: the caller supplies live readable table storage; the checks
    // above establish alignment, complete records and a representable length.
    let relocations =
        unsafe { core::slice::from_raw_parts(start.cast::<Rela>(), bytes / size_of::<Rela>()) };

    for reloc in relocations {
        if reloc.r_type_raw() == 0 {
            continue;
        }
        let Ok(target) = usize::try_from(reloc.r_offset as i128 + load_offset) else {
            return false;
        };
        let Some(target_end) = target.checked_add(size_of::<usize>()) else {
            return false;
        };
        if !reloc.r_info_matches(r_type)
            || !target.is_multiple_of(align_of::<usize>())
            || target < writable.start
            || target_end > writable.end
            || target < table.end && table.start < target_end
        {
            return false;
        }
    }

    for reloc in relocations {
        if reloc.r_type_raw() == r_type {
            let addr = (reloc.r_offset as i128 + load_offset) as usize as *mut usize;
            let val = (reloc.r_addend as i128 + load_offset) as usize;
            // SAFETY: the complete first pass proved this aligned write lies
            // in caller-owned storage and cannot alter any table record.
            unsafe { *addr = val };
        }
    }
    true
}

/// 应用 .rela.dyn 重定位
/// # Safety
/// 此函数操作裸指针，调用者必须确保传入的指针范围有效且指向合法的 RELA 重定位表。
pub unsafe fn reset(start: *mut u8, end: *const u8, r_type: u32) {
    let num_entries = (end as usize - start as usize) / size_of::<Rela>();
    let relocations = unsafe { core::slice::from_raw_parts_mut(start as *mut Rela, num_entries) };
    for reloc in relocations {
        if reloc.r_type_raw() == r_type {
            let addr = reloc.r_offset as usize as *mut usize;
            unsafe { addr.write_volatile(reloc.r_addend as u64 as usize) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relocation_application_is_bounded_and_validates_before_writing() {
        let mut destination = [0usize; 2];
        let mut outside = 0usize;
        let base = destination.as_mut_ptr() as usize;
        let mut records = [
            Rela {
                r_offset: base as _,
                r_info: 3,
                r_addend: 123,
            },
            Rela {
                r_offset: (&raw mut outside) as usize as _,
                r_info: 3,
                r_addend: 456,
            },
        ];
        let start = records.as_mut_ptr().cast::<u8>();
        let end = start.wrapping_add(size_of_val(&records));
        // SAFETY: The complete table and both potential write destinations
        // are live, uniquely owned allocations. The second destination is
        // deliberately outside the image's declared writable range.
        let applied =
            unsafe { apply_reloc(0, start, end, 3, base..base + size_of_val(&destination)) };
        assert!(!applied);
        assert_eq!(
            destination, [0; 2],
            "invalid tables must not partially apply"
        );
        assert_eq!(outside, 0, "writes must stay inside the image");

        records[1].r_offset = (base + size_of::<usize>()) as _;
        // SAFETY: the same owned table now targets only destination's words.
        assert!(unsafe { apply_reloc(0, start, end, 3, base..base + size_of_val(&destination)) });
        assert_eq!(destination, [123, 456]);

        #[cfg(target_pointer_width = "64")]
        let rejected_infos = [4u64, (1u64 << 32) | 3];
        #[cfg(target_pointer_width = "32")]
        let rejected_infos = [4u64, (1u64 << 24) | 3];
        for info in rejected_infos {
            destination = [0; 2];
            records[1].r_info = info as _;
            // SAFETY: the table and storage are unchanged; unsupported types
            // and symbol references must fail before the first valid write.
            assert!(!unsafe {
                apply_reloc(0, start, end, 3, base..base + size_of_val(&destination))
            });
            assert_eq!(destination, [0; 2]);
        }

        records[0].r_info = 0;
        records[1].r_info = 3;
        records[1].r_offset = start as usize as _;
        // SAFETY: the table is owned writable storage. Even when it is within
        // the permitted allocation, relocation must not overwrite records.
        assert!(!unsafe { apply_reloc(0, start, end, 3, start as usize..end as usize) });
        assert_eq!(records[0].r_offset as usize, base);
    }

    #[test]
    fn elf32_relative_relocation_encoding_matches_the_abi() {
        assert_eq!(size_of::<Rela32>(), 12);
        let relative = Rela32 {
            r_offset: 0x1000,
            r_info: 3,
            r_addend: 42,
        };
        assert_eq!(relative.r_type_raw(), 3);
        assert!(relative.r_info_matches(3));

        let symbol_reference = Rela32 {
            r_offset: 0x1000,
            r_info: 0x103,
            r_addend: 42,
        };
        assert_eq!(symbol_reference.r_type_raw(), 3);
        assert!(!symbol_reference.r_info_matches(3));
    }

    #[cfg(all(
        target_os = "linux",
        target_pointer_width = "64",
        target_endian = "little"
    ))]
    mod load_bias;
}
