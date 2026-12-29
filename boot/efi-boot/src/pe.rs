#![allow(dead_code)]

/// Major version of the Linux x86 EFI stub header protocol.
pub const LINUX_EFISTUB_MAJOR_VERSION: usize = 0x3;
/// Minor version of the Linux x86 EFI stub header protocol.
pub const LINUX_EFISTUB_MINOR_VERSION: usize = 0x0;

/// Magic value identifying the Linux x86 PE/COFF header extension.
pub const LINUX_PE_MAGIC: usize = 0x818223cd;

/// DOS/PE header signature (`MZ` in little-endian order).
pub const IMAGE_DOS_SIGNATURE: usize = 0x5A4D;

/// PE header signature (`PE\0\0` in little-endian order).
pub const IMAGE_NT_SIGNATURE: usize = 0x00004550;

// IMAGE_FILE 标志位常量
/// Indicates that relocation information was stripped from the image.
pub const IMAGE_FILE_RELOCS_STRIPPED: u16 = 0x0001; // Relocation info stripped from file
/// Indicates that the image is executable with no unresolved external references.
pub const IMAGE_FILE_EXECUTABLE_IMAGE: u16 = 0x0002; // File is executable (i.e. no unresolved external references)
/// Indicates that line-number information was stripped from the image.
pub const IMAGE_FILE_LINE_NUMS_STRIPPED: u16 = 0x0004; // Line numbers stripped from file
/// Indicates that local symbols were stripped from the image.
pub const IMAGE_FILE_LOCAL_SYMS_STRIPPED: u16 = 0x0008; // Local symbols stripped from file
/// Requests aggressive working-set trimming for the image.
pub const IMAGE_FILE_AGGRESSIVE_WS_TRIM: u16 = 0x0010; // Aggressively trim working set
/// Indicates that the image can be loaded above the 2 GiB address boundary.
pub const IMAGE_FILE_LARGE_ADDRESS_AWARE: u16 = 0x0020; // App can handle >2gb addresses (image can be loaded at address above 2GB)
/// Indicates a 16-bit word machine.
pub const IMAGE_FILE_16BIT_MACHINE: u16 = 0x0040; // 16 bit word machine
/// Indicates that low-order bytes of the machine word are reversed.
pub const IMAGE_FILE_BYTES_REVERSED_LO: u16 = 0x0080; // Bytes of machine word are reversed (should be set together with IMAGE_FILE_BYTES_REVERSED_HI)
/// Indicates a 32-bit word machine.
pub const IMAGE_FILE_32BIT_MACHINE: u16 = 0x0100; // 32 bit word machine
/// Indicates that debugging information was stripped into a `.DBG` file.
pub const IMAGE_FILE_DEBUG_STRIPPED: u16 = 0x0200; // Debugging info stripped from file in .DBG file
/// Requests loading from swap when the image is on removable media.
pub const IMAGE_FILE_REMOVABLE_RUN_FROM_SWAP: u16 = 0x0400; // If Image is on removable media, copy and run from the swap file
/// Requests loading from swap when the image is accessed over a network.
pub const IMAGE_FILE_NET_RUN_FROM_SWAP: u16 = 0x0800; // If Image is on Net, copy and run from the swap file
/// Identifies a system kernel-mode image that cannot load in user mode.
pub const IMAGE_FILE_SYSTEM: u16 = 0x1000; // System kernel-mode file (can't be loaded in user-mode)
/// Indicates that the image is a dynamic-link library.
pub const IMAGE_FILE_DLL: u16 = 0x2000; // File is a DLL
/// Indicates that the image must run only on a uniprocessor system.
pub const IMAGE_FILE_UP_SYSTEM_ONLY: u16 = 0x4000; // File should only be run on a UP (uniprocessor) machine
/// Indicates that high-order bytes of the machine word are reversed.
pub const IMAGE_FILE_BYTES_REVERSED_HI: u16 = 0x8000; // Bytes of machine word are reversed (should be set together with IMAGE_FILE_BYTES_REVERSED_LO)

/// Extensible Firmware Interface (EFI) application
pub const IMAGE_SUBSYSTEM_EFI_APPLICATION: usize = 10;

/// COFF machine type for 64-bit x86 images.
pub const IMAGE_FILE_MACHINE_AMD64: usize = 0x8664;
/// COFF machine type for 64-bit LoongArch images.
pub const IMAGE_FILE_MACHINE_LOONGARCH64: usize = 0x6264;
