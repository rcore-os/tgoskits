//! The MCU may select a fixed shader and bounded groups of scanlines only.
//! No display address, code, or descriptor ever comes from a client.

use alloc::vec::Vec;
use core::ops::Range;

use super::{BootError, ContiguousArray, DeviceDma, DmaDirection, PAGE, table};

pub(super) const SRC: usize = 0x20_0000;
const DST: usize = 0xc0_0000;
const SPAN: usize = DST - SRC;
const BUFFERS: usize = 2;
const UNIFORMS: usize = 0x2_0000;
pub(super) const READ: u64 = 0x4c3 | (5 << 2) | (1 << 54);
const WRITE: u64 = 0x443 | (5 << 2) | (1 << 54);
pub(super) const TABLE_SPAN: usize = 512 * PAGE;
const ARG_SIZE: usize = 64;
const GROUP_PIXELS: usize = 256;

/// Row geometry for one linear XRGB8888 primary.
#[derive(Clone, Copy, Debug)]
pub struct Geometry {
    width: usize,
    height: usize,
    rows: usize,
}

impl Geometry {
    /// Each dispatch processes complete groups of 256 pixels. Each image
    /// occupies full, private pages. No masked writes outside the surface.
    pub fn new(width: usize, height: usize) -> Option<Self> {
        let bytes = width.checked_mul(height)?.checked_mul(4)?;
        if bytes == 0 || bytes > SPAN || !bytes.is_multiple_of(PAGE) {
            return None;
        }
        let rows = GROUP_PIXELS / (1 << width.trailing_zeros().min(8));
        if !height.is_multiple_of(rows)
            || height / rows > (TABLE_SPAN - UNIFORMS) / ARG_SIZE / BUFFERS
        {
            return None;
        }
        Some(Self {
            width,
            height,
            rows,
        })
    }

    pub fn width(self) -> usize {
        self.width
    }

    pub fn height(self) -> usize {
        self.height
    }

    /// Number of complete scanlines a shader invocation will cover.
    pub fn dispatched_rows(self, rows: Range<usize>) -> Option<Range<usize>> {
        if rows.is_empty() || rows.end > self.height {
            return None;
        }
        Some(rows.start / self.rows * self.rows..rows.end.next_multiple_of(self.rows))
    }
}

pub(in crate::firmware) struct Frame {
    pub(in crate::firmware) size: Geometry,
    input: ContiguousArray<u32>,
    output: [ContiguousArray<u32>; BUFFERS],
    // The current image belongs to the display. The other image is one
    // update behind, so it needs both the previous and the incoming damage.
    front: usize,
    previous: Range<usize>,
    _uniforms: ContiguousArray<u64>,
}

impl Frame {
    pub(super) fn new(
        dma: &DeviceDma,
        tables: &mut Vec<ContiguousArray<u64>>,
        size: Geometry,
    ) -> Result<Self, BootError> {
        let len = size.width * size.height;
        let input = dma
            .contiguous_array_zero_with_align::<u32>(len, PAGE, DmaDirection::ToDevice)
            .map_err(BootError::Dma)?;
        let allocate = || {
            dma.contiguous_array_zero_with_align::<u32>(len, PAGE, DmaDirection::Bidirectional)
                .map_err(BootError::Dma)
        };
        let output = [allocate()?, allocate()?];
        let bands = size.height / size.rows;
        let mut uniforms = dma
            .contiguous_array_zero_with_align::<u64>(
                (bands * ARG_SIZE * BUFFERS).next_multiple_of(PAGE) / 8,
                PAGE,
                DmaDirection::ToDevice,
            )
            .map_err(BootError::Dma)?;
        for i in 0..bands * BUFFERS {
            let offset = size.width * size.rows * 4 * (i % bands);
            let slot = i * ARG_SIZE / 8;
            uniforms.set_cpu(slot, (SRC + offset) as u64);
            uniforms.set_cpu(slot + 1, (DST + SPAN * (i / bands) + offset) as u64);
            uniforms.set_cpu(slot + 2, 0x00ff_ffff);
        }
        let uniform_addr = uniforms.dma_addr().as_u64();
        for off in (0..uniforms.bytes_len()).step_by(PAGE) {
            tables[3].set_cpu((UNIFORMS + off) / PAGE, (uniform_addr + off as u64) | READ);
        }
        for (va, buffer, flags) in [
            (SRC, &input, READ),
            (DST, &output[0], WRITE),
            (DST + SPAN, &output[1], WRITE),
        ] {
            let bus = buffer.dma_addr().as_u64();
            for off in (0..buffer.bytes_len()).step_by(TABLE_SPAN) {
                let mut leaf = table(dma)?;
                let next = leaf.dma_addr().as_u64();
                let slot = (va + off) / TABLE_SPAN;
                if tables[2].read_cpu(slot) != Some(0) {
                    return Err(BootError::Image);
                }
                tables[2].set_cpu(slot, next | 0x403);
                let count = (buffer.bytes_len() - off).min(TABLE_SPAN) / PAGE;
                for page in 0..count {
                    leaf.set_cpu(page, (bus + (off + page * PAGE) as u64) | flags);
                }
                tables.push(leaf);
            }
        }
        uniforms.prepare_for_device(0..uniforms.bytes_len());
        for target in &output {
            target.prepare_for_device(0..target.bytes_len());
        }
        Ok(Self {
            size,
            input,
            output,
            front: 0,
            previous: 0..size.height,
            _uniforms: uniforms,
        })
    }

    pub(in crate::firmware) fn stage(
        &mut self,
        rows: Range<usize>,
        update: impl FnOnce(&mut [u32]),
    ) -> Result<(u32, u32, Range<usize>), BootError> {
        let dispatch = self.dispatch(rows.clone())?;
        let stride = self.size.width;
        self.input.write_with_cpu(rows.end * stride, |pixels| {
            update(&mut pixels[rows.start * stride..]);
        });
        self.input
            .prepare_for_device(dispatch.2.start * stride * 4..dispatch.2.end * stride * 4);
        Ok(dispatch)
    }

    pub(super) fn dispatch(
        &mut self,
        rows: Range<usize>,
    ) -> Result<(u32, u32, Range<usize>), BootError> {
        if rows.is_empty() || rows.end > self.size.height {
            return Err(BootError::Image);
        }
        let update_rows = rows.start.min(self.previous.start)..rows.end.max(self.previous.end);
        let group = self
            .size
            .dispatched_rows(update_rows)
            .ok_or(BootError::Image)?;
        let stride = self.size.width;
        let back = self.front ^ 1;
        let start = (back * self.size.height + group.start) / self.size.rows;
        self.previous = rows;
        Ok((
            (UNIFORMS + start * ARG_SIZE) as u32,
            (group.len() * stride / GROUP_PIXELS) as u32,
            group,
        ))
    }

    pub(in crate::firmware) fn finish(&mut self, group: Range<usize>) {
        let pitch = self.size.width * 4;
        self.input
            .complete_for_cpu(group.start * pitch..group.end * pitch);
        self.swap();
    }

    pub(super) fn swap(&mut self) {
        self.front ^= 1;
    }

    pub(in crate::firmware) fn bus(&self) -> dma_api::DmaAddr {
        self.output[self.front].dma_addr()
    }

    // Called before attaching scanout. Verify the entire shader result using
    // the retained CPU staging bytes and the actual device-written target.
    pub(in crate::firmware) fn verify(&self) -> Result<(), BootError> {
        let output = &self.output[self.front];
        output.complete_for_cpu(0..output.bytes_len());
        for (i, (&source, &actual)) in self
            .input
            .as_slice_cpu()
            .iter()
            .zip(output.as_slice_cpu())
            .enumerate()
        {
            let expected = source & 0x00ff_ffff;
            if actual != expected {
                return Err(BootError::Pixel {
                    i,
                    expected,
                    actual,
                });
            }
        }
        output.prepare_for_device(0..output.bytes_len());
        Ok(())
    }
}
