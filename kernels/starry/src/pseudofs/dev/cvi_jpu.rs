//! Shared ownership boundary for the single SG2002 JPU engine.

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr};
use dma_api::{DmaConstraints, DmaError};
use sg200x_bsp::soc::TOP_BASE;
use sg200x_jpu::{
    FrameLayout, FrameLayoutError, JpuCreateError, JpuDecodeError, JpuDecoder, JpuMmio, JpuScale,
};

use crate::{StarryError, StarryResult, mm::vm_write_slice, sync::Mutex, task::UserTaskRef};

const JPU_COMPATIBLES: &[&str] = &["cvitek,asic-jpeg"];
const JPU_DMA_ALIGNMENT: usize = 16 * 1024;
const TOP_MMIO_SIZE: usize = 0x4000;

#[derive(Clone, Copy, Debug)]
pub(super) struct DecodedJpuFrame {
    pub layout: FrameLayout,
    pub dma_address: u64,
}

#[derive(Default)]
struct JpuState {
    decoder: Option<JpuDecoder>,
    vdec_owned: bool,
}

impl JpuState {
    fn decoder(&mut self) -> StarryResult<&mut JpuDecoder> {
        if self.decoder.is_none() {
            self.decoder = Some(create_decoder()?);
        }
        self.decoder.as_mut().ok_or(StarryError::Io)
    }
}

/// Serializes the one SG2002 JPU between the legacy camera ioctl and VDEC.
pub(super) struct CviJpu {
    state: Mutex<JpuState>,
}

impl CviJpu {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(JpuState {
                decoder: None,
                vdec_owned: false,
            }),
        }
    }

    pub fn acquire_vdec(&self) -> StarryResult<()> {
        let mut state = self.state.lock();
        if state.vdec_owned {
            return Err(StarryError::ResourceBusy);
        }
        state.decoder()?;
        state.vdec_owned = true;
        Ok(())
    }

    pub fn release_vdec(&self) {
        self.state.lock().vdec_owned = false;
    }

    pub fn decode_camera_to_user(
        &self,
        current: &UserTaskRef,
        jpeg: &[u8],
        destination: *mut u8,
    ) -> StarryResult<usize> {
        let mut state = self.state.lock();
        if state.vdec_owned {
            return Err(crate::StarryError::ResourceBusy);
        }
        let result = state
            .decoder()?
            .decode(jpeg)
            .map_err(|error| map_decode_error(&error))?;
        vm_write_slice(current, destination, result.yuv_data)?;
        Ok(result.yuv_data.len())
    }

    pub fn decode_vdec(&self, jpeg: &[u8], scale: JpuScale) -> StarryResult<DecodedJpuFrame> {
        let mut state = self.state.lock();
        if !state.vdec_owned {
            return Err(StarryError::InvalidInput);
        }
        let result = state
            .decoder()?
            .decode_scaled_yuv420(jpeg, scale)
            .map_err(|error| map_decode_error(&error))?;
        Ok(DecodedJpuFrame {
            layout: result.layout,
            dma_address: u64::from(result.yuv_dma_addr),
        })
    }

    pub fn read_vdec_frame(
        &self,
        frame_len: usize,
        offset: usize,
        destination: &mut [u8],
    ) -> StarryResult<usize> {
        let state = self.state.lock();
        if !state.vdec_owned {
            return Err(StarryError::InvalidInput);
        }
        let decoder = state.decoder.as_ref().ok_or(StarryError::Io)?;
        decoder
            .copy_completed_frame(frame_len, offset, destination)
            .map_err(|error| map_decode_error(&error))
    }
}

fn map_mmio(physical: usize, size: usize) -> StarryResult<usize> {
    ax_mm::iomap(PhysAddr::from_usize(physical), size)
        .map(|address| address.as_usize())
        .map_err(|error| {
            warn!("cvi-jpu: failed to map MMIO at {physical:#x}+{size:#x}: {error:?}");
            StarryError::Io
        })
}

struct JpuResource {
    node_id: rdrive::probe::fdt::NodeId,
    jpeg_base: usize,
    jpeg_size: usize,
    vc_base: usize,
    vc_size: usize,
}

fn create_decoder() -> StarryResult<JpuDecoder> {
    let resource = find_unique_jpu_resource()?;
    let node = rdrive::probe::fdt::node_by_id(resource.node_id).ok_or(StarryError::NoSuchDevice)?;
    let dma = ax_driver::fdt_device_dma_for_active_node(
        node,
        DmaConstraints::new(u32::MAX as u64).with_align(JPU_DMA_ALIGNMENT),
    )
    .map_err(|error| {
        warn!("cvi-jpu: failed to bind DMA for cvitek,asic-jpeg: {error:?}");
        StarryError::Io
    })?;
    let mmio = JpuMmio::new(
        map_mmio(resource.jpeg_base, resource.jpeg_size)?,
        map_mmio(TOP_BASE, TOP_MMIO_SIZE)?,
        map_mmio(resource.vc_base, resource.vc_size)?,
    );
    // SAFETY: the mappings above cover the FDT-declared JPU and VC register
    // spans and the documented TOP span for the lifetime of this global
    // service. `CviJpu` is the sole accessor and serializes every decode.
    unsafe { JpuDecoder::new(mmio, dma) }.map_err(map_create_error)
}

fn find_unique_jpu_resource() -> StarryResult<JpuResource> {
    rdrive::with_fdt(|fdt| {
        let mut enabled = fdt
            .find_compatible(JPU_COMPATIBLES)
            .into_iter()
            .filter(|node| {
                !matches!(
                    node.as_node().status(),
                    Some(rdrive::probe::fdt::Status::Disabled)
                )
            });
        let node = enabled.next()?;
        if enabled.next().is_some() {
            warn!("cvi-jpu: multiple enabled cvitek,asic-jpeg nodes found in FDT");
            return None;
        }
        let mut regs = node.regs().into_iter();
        let jpeg = regs.next()?;
        let vc = regs.next()?;
        let jpeg_size = usize::try_from(jpeg.size?).ok()?;
        let vc_size = usize::try_from(vc.size?).ok()?;
        if jpeg_size == 0 || vc_size == 0 {
            return None;
        }
        Some(JpuResource {
            node_id: node.id(),
            jpeg_base: usize::try_from(jpeg.address).ok()?,
            jpeg_size: jpeg_size.next_multiple_of(PAGE_SIZE_4K),
            vc_base: usize::try_from(vc.address).ok()?,
            vc_size: vc_size.next_multiple_of(PAGE_SIZE_4K),
        })
    })
    .flatten()
    .ok_or_else(|| {
        warn!("cvi-jpu: unique enabled cvitek,asic-jpeg node not found or invalid in FDT");
        StarryError::NoSuchDevice
    })
}

fn map_layout_error(_error: FrameLayoutError) -> StarryError {
    StarryError::OperationNotSupported
}

fn map_create_error(error: JpuCreateError) -> StarryError {
    match error {
        JpuCreateError::AlreadyOwned => StarryError::ResourceBusy,
        JpuCreateError::Initialization(message) => {
            warn!("cvi-jpu: initialization failed: {message}");
            StarryError::Io
        }
    }
}

fn map_decode_error(error: &JpuDecodeError) -> StarryError {
    warn!("cvi-jpu: decode failed: {error}");
    match error {
        JpuDecodeError::Layout(error) => map_layout_error(*error),
        JpuDecodeError::Dma(DmaError::NoMemory) => StarryError::NoMemory,
        JpuDecodeError::Dma(DmaError::Unsupported(_)) => StarryError::OperationNotSupported,
        JpuDecodeError::Dma(_) => StarryError::Io,
        JpuDecodeError::Timeout => StarryError::TimedOut,
        JpuDecodeError::Poisoned
        | JpuDecodeError::EmptyStream
        | JpuDecodeError::InvalidJpeg(_)
        | JpuDecodeError::BufferInvariant(_)
        | JpuDecodeError::DmaAddress(_)
        | JpuDecodeError::HardwareSetup(_)
        | JpuDecodeError::DecodeFailed => StarryError::Io,
    }
}
