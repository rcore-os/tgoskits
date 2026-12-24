//! 调试寄存器结构。

use bitflags::bitflags;

/// 芯片匹配类型 — `V4L2_CHIP_MATCH_*`。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChipMatch(
    /// Raw `V4L2_CHIP_MATCH_*` chip-matching selector.
    pub u32,
);

impl ChipMatch {
    /// Match a chip identifier on the bridge device.
    pub const BRIDGE: Self = Self(0);
    /// Match a subdevice by its subdevice index.
    pub const SUBDEV: Self = Self(4);
}

impl ChipMatch {
    /// 尝试将原始 `u32` 转换为 [`ChipMatch`]。
    pub fn try_from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::BRIDGE,
            4 => Self::SUBDEV,
            _ => return None,
        })
    }
}

/// 芯片匹配值联合。
#[repr(C)]
#[derive(Clone, Copy)]
pub union DbgMatchValue {
    /// Numeric chip address used when the match type selects an address.
    pub addr: u32,
    /// Null-terminated driver or chip name bytes.
    pub name: [u8; 32],
}

impl core::fmt::Debug for DbgMatchValue {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // 拷贝到局部变量以避免对 packed 结构字段的未对齐引用。
        let addr = unsafe { self.addr };
        f.debug_tuple("DbgMatchValue").field(&addr).finish()
    }
}

/// 芯片匹配信息。
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct DbgMatch {
    /// Matching strategy used to identify the target chip.
    pub ty: ChipMatch, // [in] 匹配类型
    /// Address or name selected by `ty`.
    pub value: DbgMatchValue,
}

impl core::fmt::Debug for DbgMatch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // 拷贝到局部变量以避免对 packed 结构字段的未对齐引用。
        let ty = self.ty;
        let addr = unsafe { self.value.addr };
        f.debug_struct("DbgMatch")
            .field("ty", &ty)
            .field("addr", &addr)
            .finish()
    }
}

/// 调试寄存器访问。
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct DbgRegister {
    /// Chip selector identifying the target device.
    pub match_: DbgMatch, // [in] 芯片匹配
    /// Register width, in bytes.
    pub size: u32, // [in] 寄存器大小（字节）
    /// Register address or offset within the chip.
    pub reg: u64, // [in] 寄存器地址
    /// Register value returned by a read or supplied to a write.
    pub val: u64, // [inout] 寄存器值
}

bitflags! {
    /// 芯片标志 — `V4L2_CHIP_FL_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ChipFlags: u32 {
        /// Register reads are permitted.
        const READABLE  = 1 << 0;
        /// Register writes are permitted.
        const WRITABLE  = 1 << 1;
    }
}

/// 芯片信息。
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct DbgChipInfo {
    /// Chip selector used to identify the reported device.
    pub match_: DbgMatch, // [in] 芯片匹配
    /// Null-terminated chip or driver name.
    pub name: [u8; 32], // [out] 芯片名称
    /// Register-access capabilities of the chip.
    pub flags: ChipFlags, // [out] 芯片能力
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 32],
}
