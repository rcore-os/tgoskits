//! EDID 结构。

/// EDID 数据。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Edid {
    /// Subdevice pad number for subdevice nodes; zero for video nodes.
    pub pad: u32, // [in] pad 编号（subdev 节点专用）
    /// Index of the first 128-byte EDID block to transfer.
    pub start_block: u32, // [in] 起始块号
    /// Number of 128-byte blocks to read or write.
    pub blocks: u32, // [inout] 块数量（每块 128 字节）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 5],
    /// Userspace pointer to the EDID data buffer.
    pub edid: usize, // [in] 指向 EDID 数据缓冲的用户态指针
}
