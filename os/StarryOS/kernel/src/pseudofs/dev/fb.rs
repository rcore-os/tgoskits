use alloc::sync::Arc;

use ax_display::PixelFormat;
use ax_graphics::{MappableBacking, SharedFramebuffer};
use ax_runtime::hal::cpu::user::user_copy;
use axfs_ng_vfs::{NodeFlags, VfsError, VfsResult};
use dma_api::CpuMemoryType;

use crate::{
    device::DeviceDriver,
    mm::{SharedMapping, VmMutPtr},
};

// Types from https://github.com/Tangzh33/asterinas

#[repr(C)]
#[derive(Default, Debug, Clone, Copy, bytemuck::AnyBitPattern, bytemuck::NoUninit)]
pub struct FrameBufferBitfield {
    /// The beginning of bitfield.
    offset: u32,
    /// The length of bitfield.
    length: u32,
    /// Most significant bit is right(!= 0).
    msb_right: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::AnyBitPattern, bytemuck::NoUninit)]
struct VarScreenInfo {
    pub xres: u32, // Visible resolution
    pub yres: u32,
    pub xres_virtual: u32, // Virtual resolution
    pub yres_virtual: u32,
    pub xoffset: u32, // Offset from virtual to visible
    pub yoffset: u32,
    pub bits_per_pixel: u32, // Guess what
    pub grayscale: u32,      // 0 = color, 1 = grayscale, >1 = FOURCC
    // Add other fields as needed
    pub red: FrameBufferBitfield, // Bitfield in framebuffer memory if true color
    pub green: FrameBufferBitfield, // Else only length is significant
    pub blue: FrameBufferBitfield,
    pub transp: FrameBufferBitfield, // Transparency
    pub nonstd: u32,                 // Non-standard pixel format
    pub activate: u32,               // See FB_ACTIVATE_*
    pub height: u32,                 // Height of picture in mm
    pub width: u32,                  // Width of picture in mm
    pub accel_flags: u32,            // (OBSOLETE) see fb_info.flags
    pub pixclock: u32,               // Pixel clock in ps (pico seconds)
    pub left_margin: u32,            // Time from sync to picture
    pub right_margin: u32,           // Time from picture to sync
    pub upper_margin: u32,           // Time from sync to picture
    pub lower_margin: u32,
    pub hsync_len: u32,     // Length of horizontal sync
    pub vsync_len: u32,     // Length of vertical sync
    pub sync: u32,          // See FB_SYNC_*
    pub vmode: u32,         // See FB_VMODE_*
    pub rotate: u32,        // Angle we rotate counter-clockwise
    pub colorspace: u32,    // Colorspace for FOURCC-based modes
    pub reserved: [u32; 4], // Reserved for future compatibility
}

#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::AnyBitPattern, bytemuck::NoUninit)]
struct FixScreenInfo {
    pub id: [u8; 16],       // Identification string, e.g., "TT Builtin"
    pub smem_start: u64,    // Start of framebuffer memory (physical address)
    pub smem_len: u32,      // Length of framebuffer memory
    pub type_: u32,         // See FB_TYPE_*
    pub type_aux: u32,      // Interleave for interleaved planes
    pub visual: u32,        // See FB_VISUAL_*
    pub xpanstep: u16,      // Zero if no hardware panning
    pub ypanstep: u16,      // Zero if no hardware panning
    pub ywrapstep: u16,     // Zero if no hardware ywrap
    pub _padding0: u16,     // Explicit ABI alignment before line_length
    pub line_length: u32,   // Length of a line in bytes
    pub _padding1: u32,     // Explicit ABI alignment before mmio_start
    pub mmio_start: u64,    // Start of Memory Mapped I/O (physical address)
    pub mmio_len: u32,      // Length of Memory Mapped I/O
    pub accel: u32,         // Indicate to driver which specific chip/card we have
    pub capabilities: u16,  // See FB_CAP_*
    pub reserved: [u16; 2], // Reserved for future compatibility
    pub _padding2: u16,     // Explicit tail bytes in the 64-bit ABI
}

async fn refresh_task() {
    let delay = core::time::Duration::from_secs_f32(1. / 60.);
    loop {
        if ax_display::framebuffer_flush().is_err() {
            warn!("Failed to refresh framebuffer");
        }
        crate::task::future::sleep(delay).await;
    }
}

pub struct FrameBuffer {
    mapping: FrameBufferMapping,
}

enum FrameBufferMapping {
    Shared(Arc<SharedFramebuffer>),
    Compatibility(Arc<MappableBacking>),
}

impl FrameBufferMapping {
    fn physical(&self) -> ax_memory_addr::PhysAddrRange {
        match self {
            Self::Shared(mapping) => mapping.physical(),
            Self::Compatibility(mapping) => mapping.physical(),
        }
    }
}

/// Node cacheability of storage that a page owner published.
///
/// The owner is the only party that knows which attributes every alias of its
/// bytes carries, so the node reports that attribute instead of deciding one.
fn node_flags(memory_type: CpuMemoryType) -> NodeFlags {
    match memory_type {
        CpuMemoryType::WriteBack => NodeFlags::empty(),
        CpuMemoryType::NonCacheable => NodeFlags::NON_CACHEABLE,
    }
}

impl FrameBuffer {
    pub fn open() -> Option<Self> {
        let mapping = if let Some(shared) = ax_graphics::shared_boot_framebuffer() {
            FrameBufferMapping::Shared(shared)
        } else {
            FrameBufferMapping::Compatibility(ax_display::framebuffer_mapping().ok()?)
        };
        crate::task::kernel_thread_builder("fb-refresh".into())
            .spawn(|| crate::task::future::block_on(refresh_task()))
            .expect("failed to spawn kernel thread");
        Some(Self { mapping })
    }
}
impl DeviceDriver for FrameBuffer {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let off = usize::try_from(offset).map_err(|_| VfsError::InvalidInput)?;
        match &self.mapping {
            FrameBufferMapping::Compatibility(mapping) => {
                mapping.read_at(buf, off).map_err(|_| VfsError::Io)
            }
            FrameBufferMapping::Shared(mapping) => {
                let count = buf.len().min(mapping.physical().size().saturating_sub(off));
                if count == 0 {
                    return Ok(0);
                }
                // SAFETY: the Arc retains a cacheable kernel mapping, and
                // count lies in both buffers. The assembly copy does not
                // borrow the shared pages as Rust references; userspace
                // writes can change contents but cannot invalidate the map.
                let remaining = unsafe {
                    user_copy(buf.as_mut_ptr(), mapping.cpu_address().as_ptr().add(off), count)
                };
                if remaining == 0 { Ok(count) } else { Err(VfsError::Io) }
            }
        }
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        let off = usize::try_from(offset).map_err(|_| VfsError::InvalidInput)?;
        match &self.mapping {
            FrameBufferMapping::Compatibility(mapping) => mapping
                .write_at(buf, off)
                .map_err(|error| match error {
                    ax_graphics::render::GpuError::InvalidArgument => VfsError::StorageFull,
                    _ => VfsError::Io,
                }),
            FrameBufferMapping::Shared(mapping) => {
                if buf.is_empty() {
                    return Ok(0);
                }
                let count = buf.len().min(mapping.physical().size().saturating_sub(off));
                if count == 0 {
                    return Err(VfsError::StorageFull);
                }
                // SAFETY: off..off+count is inside the retained allocation,
                // and buf supplies at least count source bytes. The raw
                // assembly copy uses the shared address without a Rust
                // borrow of the externally accessible storage.
                let remaining = unsafe {
                    user_copy(mapping.cpu_address().as_ptr().add(off), buf.as_ptr(), count)
                };
                if remaining == 0 { Ok(count) } else { Err(VfsError::Io) }
            }
        }
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        match cmd {
            // FBIOGET_VSCREENINFO
            0x4600 => {
                let info = ax_display::framebuffer_info().map_err(|_| VfsError::Io)?;
                let bpp = info.format.bytes_per_pixel() as u32;
                let (red, green, blue, transp) = match info.format {
                    PixelFormat::Rgb565 => ((11, 5), (5, 6), (0, 5), (0, 0)),
                    PixelFormat::Rgb888 => ((16, 8), (8, 8), (0, 8), (0, 0)),
                    PixelFormat::Bgr888 => ((0, 8), (8, 8), (16, 8), (0, 0)),
                    PixelFormat::Xrgb8888 => ((16, 8), (8, 8), (0, 8), (0, 0)),
                    PixelFormat::Argb8888 => ((16, 8), (8, 8), (0, 8), (24, 8)),
                    PixelFormat::Xbgr8888 => ((0, 8), (8, 8), (16, 8), (0, 0)),
                };
                let bitfield = |(offset, length)| FrameBufferBitfield {
                    offset,
                    length,
                    msb_right: 0,
                };
                (arg as *mut VarScreenInfo)
                    .vm_write(
                        current,
                        VarScreenInfo {
                            xres: info.width,
                            yres: info.height,
                            xres_virtual: info.width,
                            yres_virtual: info.height,
                            xoffset: 0,
                            yoffset: 0,
                            bits_per_pixel: bpp * 8,
                            grayscale: 0,
                            red: bitfield(red),
                            green: bitfield(green),
                            blue: bitfield(blue),
                            transp: bitfield(transp),
                            nonstd: 0,
                            activate: 0,
                            height: 0,
                            width: 0,
                            accel_flags: 0,
                            pixclock: 10000000 / info.width * 1000 / info.height,
                            left_margin: (info.width / 8) & 0xf8,
                            right_margin: 32,
                            upper_margin: 16,
                            lower_margin: 4,
                            hsync_len: (info.width / 8) & 0xf8,
                            vsync_len: 4,
                            sync: 0,
                            vmode: 0,
                            rotate: 0,
                            colorspace: 0,
                            reserved: [0; 4],
                        },
                    )
                    .map_err(|error| VfsError::from(crate::StarryError::from(error)))?;
                Ok(0)
            }
            // FBIOPUT_VSCREENINFO
            0x4601 => Ok(0),
            // FBIOGET_FSCREENINFO
            0x4602 => {
                let info = ax_display::framebuffer_info().map_err(|_| VfsError::Io)?;
                let mut id = [0u8; 16];
                if let Some(identity) = ax_graphics::identity() {
                    let name = identity.device_name.as_bytes();
                    let len = name.len().min(id.len() - 1);
                    id[..len].copy_from_slice(&name[..len]);
                }
                let smem_start = self.mapping.physical().start.as_usize() as u64;
                (arg as *mut FixScreenInfo)
                    .vm_write(
                        current,
                        FixScreenInfo {
                            id,
                            smem_start,
                            smem_len: info.fb_size as u32,
                            type_: 0,
                            type_aux: 0,
                            visual: 2, // FB_VISUAL_TRUECOLOR
                            xpanstep: 0,
                            ypanstep: 0,
                            ywrapstep: 0,
                            _padding0: 0,
                            line_length: info.stride as u32,
                            _padding1: 0,
                            mmio_start: 0,
                            mmio_len: 0,
                            accel: 0,
                            capabilities: 0,
                            reserved: [0; 2],
                            _padding2: 0,
                        },
                    )
                    .map_err(|error| VfsError::from(crate::StarryError::from(error)))?;
                Ok(0)
            }
            // FBIOGETCMAP
            0x4604 => Ok(0),
            // FBIOPUTCMAP
            0x4605 => Ok(0),
            // FBIOPAN_DISPLAY
            0x4606 => Err(VfsError::InvalidInput),
            // FBIOBLANK
            0x4611 => Err(VfsError::InvalidInput),
            _ => Err(VfsError::NotATty),
        }
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> Option<SharedMapping> {
        // The advertised window is checked before a path is chosen, so a request
        // outside the node's memory keeps failing the way it always did. The
        // native path below therefore only changes where a legal non-zero offset
        // lands, not whether an illegal one is accepted.
        let end = offset.checked_add(length)?;
        if end > self.mapping.physical().size() as u64 {
            return None;
        }
        match &self.mapping {
            // The native scanout is a page owner, so the plan takes its extent,
            // its window and its cache attributes from that owner and keeps it
            // anchored until the VMA and its TLB entries retire. The requested
            // offset and length reach the plan through the `sys_mmap` placement
            // this call was made from.
            FrameBufferMapping::Shared(mapping) => {
                Some(SharedMapping::write_back_buffer(mapping.shared_buffer()))
            }
            // The compatibility path names a device window that no page owner
            // describes, so it keeps its resolved offsets and uncached attribute.
            FrameBufferMapping::Compatibility(mapping) => Some(SharedMapping::linear(
                mapping.physical(),
                Some(mapping.clone()),
                crate::mm::OffsetMode::Resolved,
                true,
            )),
        }
    }

    fn flags(&self) -> NodeFlags {
        match &self.mapping {
            FrameBufferMapping::Shared(mapping) => {
                node_flags(mapping.shared_buffer().cpu_memory_type())
            }
            FrameBufferMapping::Compatibility(_) => NodeFlags::NON_CACHEABLE,
        }
    }
}
