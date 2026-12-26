use super::*;

impl Ext4Inode {
    /// Bit mask selecting the inode file-type bits in `i_mode`.
    pub const S_IFMT: u16 = 0xF000;
    /// File type for a Unix-domain socket inode.
    pub const S_IFSOCK: u16 = 0xC000;
    /// File type for a symbolic-link inode.
    pub const S_IFLNK: u16 = 0xA000;
    /// File type for a regular-file inode.
    pub const S_IFREG: u16 = 0x8000;
    /// File type for a block-device inode.
    pub const S_IFBLK: u16 = 0x6000;
    /// File type for a directory inode.
    pub const S_IFDIR: u16 = 0x4000;
    /// File type for a character-device inode.
    pub const S_IFCHR: u16 = 0x2000;
    /// File type for a FIFO inode.
    pub const S_IFIFO: u16 = 0x1000;
}

impl Ext4Inode {
    /// Set-user-ID permission bit.
    pub const S_ISUID: u16 = 0x0800;
    /// Set-group-ID permission bit.
    pub const S_ISGID: u16 = 0x0400;
    /// Sticky-directory permission bit.
    pub const S_ISVTX: u16 = 0x0200;
    /// Combined read, write, and execute bits for the file owner.
    pub const S_IRWXU: u16 = 0x01C0;
    /// Read-permission bit for the file owner.
    pub const S_IRUSR: u16 = 0x0100;
    /// Write-permission bit for the file owner.
    pub const S_IWUSR: u16 = 0x0080;
    /// Execute-permission bit for the file owner.
    pub const S_IXUSR: u16 = 0x0040;
    /// Combined read, write, and execute bits for the file's group.
    pub const S_IRWXG: u16 = 0x0038;
    /// Read-permission bit for the file's group.
    pub const S_IRGRP: u16 = 0x0020;
    /// Write-permission bit for the file's group.
    pub const S_IWGRP: u16 = 0x0010;
    /// Execute-permission bit for the file's group.
    pub const S_IXGRP: u16 = 0x0008;
    /// Combined read, write, and execute bits for other users.
    pub const S_IRWXO: u16 = 0x0007;
    /// Read-permission bit for other users.
    pub const S_IROTH: u16 = 0x0004;
    /// Write-permission bit for other users.
    pub const S_IWOTH: u16 = 0x0002;
    /// Execute-permission bit for other users.
    pub const S_IXOTH: u16 = 0x0001;
}
