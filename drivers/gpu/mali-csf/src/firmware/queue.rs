//! One isolated, kernel-authored CSF stream. AS1 maps only the command
//! and completion pages plus a bounded compute workload at fixed addresses.
mod compute;
mod frame;
mod source;
use alloc::vec::Vec;

pub(super) use compute::PIXELS;
use dma_api::ContiguousArray;
pub use frame::Geometry;

use super::{AS0, BootError, DeviceDma, DmaDirection, Gpu, PAGE, Space, table};

const AS1: usize = AS0 + 0x40;
const RING: u32 = 0x10000;
const RESULT: u32 = RING + PAGE as u32;
const COOKIE: u32 = 0x6103588;
// Give each SYNC_SET its own aligned slot. A packed u32 array faults at
// the second destination (RESULT + 4) on G610. Check all padding as well.
const SLOT_BYTES: usize = 64;
const SLOT_WORDS: usize = SLOT_BYTES / size_of::<u32>();
pub(super) const WORDS: usize = 64;
const STREAM_BYTES: usize = WORDS * 3 * size_of::<u64>();
const _: () = assert!(STREAM_BYTES < PAGE && WORDS * SLOT_BYTES <= PAGE);
// Exercise the wrap path during startup, before the first display update.
pub(super) const BATCHES: u32 = 24;
const INSERT: usize = 0xc000;
const EXTRACT: usize = 0xd000;
const SUSPEND: usize = 0xe000;
const GLB_IN: usize = 0x2000;
const GLB_OUT: usize = 0x6000;
const CSG_IN: usize = 0x3000;
const CSG_OUT: usize = 0x7000;
const CS_IN: usize = 0x3400;
const CS_OUT: usize = 0x7200;

pub(super) struct Stream {
    pub(super) frame: Option<frame::Frame>,
    source: Option<source::Source>,
    insert: u32,
    compute: compute::Compute,
    tables: Vec<ContiguousArray<u64>>,
    ring: ContiguousArray<u64>,
    result: ContiguousArray<u32>,
}

impl Stream {
    pub(super) fn new(dma: &DeviceDma, size: Option<Geometry>) -> Result<Self, BootError> {
        let mut tables = alloc::vec![table(dma)?, table(dma)?, table(dma)?, table(dma)?];
        let mut ring = table(dma)?;
        let result = dma
            .contiguous_array_zero_with_align::<u32>(PAGE / 4, PAGE, DmaDirection::Bidirectional)
            .map_err(BootError::Dma)?;
        for level in 0..3 {
            let addr = tables[level + 1].dma_addr().as_u64();
            tables[level].set_cpu(0, addr | 0x403);
        }
        // Uncached, read-only CS instructions and a separate RW/XN result.
        tables[3].set_cpu(
            (RING >> 12) as usize,
            ring.dma_addr().as_u64() | 0x4c3 | (5 << 2),
        );
        tables[3].set_cpu(
            (RESULT >> 12) as usize,
            result.dma_addr().as_u64() | 0x443 | (5 << 2) | (1 << 54),
        );
        // Every destination and value is distinct. Use the original completion
        // cookie for the last word, after all preceding stores in the stream.
        for i in 0..WORDS {
            let base = i * 3;
            ring.set_cpu(
                base,
                (1 << 56) | (u64::from(RESULT) + (i * SLOT_BYTES) as u64),
            );
            ring.set_cpu(
                base + 1,
                (2 << 56) | (2 << 48) | u64::from(Self::expected(i)),
            );
            ring.set_cpu(base + 2, (0x26 << 56) | (2 << 32));
        }
        let compute = compute::Compute::new(dma)?;
        compute.map(&mut tables[3]);
        let frame = size
            .map(|size| frame::Frame::new(dma, &mut tables, size))
            .transpose()?;
        let source = size
            .map(|s| source::Source::new(dma, &tables[2], s.width() * s.height() * 4))
            .transpose()?;
        for page in &tables {
            page.prepare_for_device(0..PAGE);
        }
        ring.prepare_for_device(0..PAGE);
        result.prepare_for_device(0..PAGE);
        Ok(Self {
            frame,
            source,
            insert: STREAM_BYTES as u32,
            compute,
            tables,
            ring,
            result,
        })
    }

    // Only a completed, fully extracted stream may be updated. The counters
    // are byte positions. Only the memory accesses wrap at the ring size.
    fn append(&mut self, commands: [u64; 24]) -> Result<u32, BootError> {
        let start = self.insert as usize % PAGE;
        self.insert = self
            .insert
            .checked_add(size_of_val(&commands) as u32)
            .ok_or(BootError::Busy)?;
        let split = commands.len().min((PAGE - start) / 8);
        for (offset, part) in [(start, &commands[..split]), (0, &commands[split..])] {
            if part.is_empty() {
                continue;
            }
            let range = offset..offset + size_of_val(part);
            self.ring.complete_for_cpu(range.clone());
            for (i, word) in part.iter().enumerate() {
                self.ring.set_cpu(offset / 8 + i, *word);
            }
            self.ring.prepare_for_device(range);
        }
        Ok(self.insert)
    }

    fn expected(i: usize) -> u32 {
        COOKIE ^ (WORDS - 1 - i) as u32
    }

    fn verified(&self) -> bool {
        let end = WORDS * SLOT_BYTES;
        self.result.complete_for_cpu(0..end);
        let valid = (0..WORDS).all(|i| {
            let base = i * SLOT_WORDS;
            self.result.read_cpu(base) == Some(Self::expected(i))
                && (1..SLOT_WORDS).all(|j| self.result.read_cpu(base + j) == Some(0))
        });
        self.result.prepare_for_device(0..end);
        valid
    }

    fn value(&self) -> u32 {
        self.result.complete_for_cpu(0..4);
        let value = self.result.read_cpu(0).unwrap();
        self.result.prepare_for_device(0..4);
        value
    }
}

impl Space {
    pub(super) fn write(&mut self, offset: usize, value: u32) {
        let buf = &mut self.regions[self.shared];
        buf.complete_for_cpu(offset..offset + 4);
        buf.set_cpu(offset / 4, value);
        buf.prepare_for_device(offset..offset + 4);
    }

    fn notify_group(&mut self, gpu: &Gpu) {
        self.write(GLB_IN + 8, self.read(GLB_OUT + 8) ^ 1);
        gpu.0.write(0x80000, 1u32);
    }
}

impl Gpu {
    pub(super) fn run_stream(
        &self,
        space: &mut Space,
        delay: &mut impl FnMut(),
    ) -> Result<u32, BootError> {
        // Check the live firmware layout before writing any group input.
        for (field, expected) in [
            (0x1004, CSG_IN),
            (0x1008, CSG_OUT),
            (0x1044, CS_IN),
            (0x1048, CS_OUT),
        ] {
            if space.read(field) as usize != super::SHARED + expected {
                return Err(BootError::Image);
            }
        }
        if space.read(0x100c) as usize > super::client::INSERT - SUSPEND
            || space.read(0x1014) == 0
            || space.stream.value() != 0
            || space.stream.ring.bytes_len() != PAGE
        {
            return Err(BootError::Image);
        }
        self.install_table(AS1, space.stream.tables[0].dma_addr().as_u64(), delay)?;
        let shaders = self.0.read::<u32>(0x100);
        // Host-managed shader power: explicitly disable the MCU's power-off
        // timer and publish the endpoint mask in the same global handshake.
        space.write(GLB_IN + 0x14, 0);
        space.write(GLB_IN + 0x18, shaders);
        let flags = (1 << 2) | (1 << 3);
        let alloc = !space.read(GLB_OUT) & flags;
        space.write(GLB_IN, (space.read(GLB_IN) & !flags) | alloc);
        self.0.write(0x80000, 1u32);
        self.wait("allocation", delay, || space.read(GLB_OUT) & flags == alloc)?;
        self.0.write(0x180, shaders);
        self.wait("shader power", delay, || {
            self.0.read::<u32>(0x200) & shaders == 0
                && self.0.read::<u32>(0x140) & shaders == shaders
        })?;
        // CS0 input and output belong to the MCU address space. The ring
        // address is interpreted through the group's separate address space.
        space.write(INSERT, STREAM_BYTES as u32);
        space.write(CS_IN + 0x10, RING);
        space.write(CS_IN + 0x18, PAGE as u32);
        space.write(CS_IN + 0x30, (super::SHARED + INSERT) as u32);
        space.write(CS_IN + 0x38, (super::SHARED + EXTRACT) as u32);
        space.write(CS_IN + 4, 1 << 8);
        space.write(CS_IN + 0xc, u32::MAX);
        space.write(CS_IN, 0x1501);
        space.write(CSG_IN + 8, space.read(CSG_OUT + 8) ^ 1);
        space.write(CSG_IN + 0x20, shaders);
        space.write(CSG_IN + 0x34, 1);
        space.write(CSG_IN + 0x40, (super::SHARED + SUSPEND) as u32);
        space.write(CSG_IN + 0x50, 1);
        space.write(CSG_IN + 4, u32::MAX);
        space.write(CSG_IN, 1 | ((space.read(CSG_OUT) ^ 16) & 16));
        space.notify_group(self);
        self.wait("CSG start", delay, || space.read(CSG_OUT) & 7 == 1)?;
        if self
            .wait("extract", delay, || {
                space.read(EXTRACT) == STREAM_BYTES as u32 && space.stream.verified()
            })
            .is_err()
        {
            return Err(BootError::Stream {
                ack: space.read(CS_OUT),
                extract: space.read(EXTRACT),
                value: space.stream.value(),
                fault: space.read(CS_OUT + 0x80),
                fatal: space.read(CS_OUT + 0x84),
                as_fault: self.0.read(AS1 + 0x1c),
            });
        }
        for pass in 0..BATCHES {
            space.stream.compute.seed(pass);
            let fence = self.dispatch(space, compute::PROBE_UNIFORMS, 1, delay)?;
            space.stream.compute.verify(pass, fence)?;
        }
        if space.stream.frame.is_none() {
            self.terminate(space, delay)?;
        }
        Ok(COOKIE)
    }

    pub(super) fn terminate(
        &self,
        space: &mut Space,
        delay: &mut impl FnMut(),
    ) -> Result<(), BootError> {
        space.write(CSG_IN, space.read(CSG_IN) & !7);
        space.notify_group(self);
        self.wait("CSG terminate", delay, || space.read(CSG_OUT) & 7 == 0)
    }

    pub(super) fn dispatch(
        &self,
        space: &mut Space,
        uniforms: u32,
        groups: u32,
        delay: &mut impl FnMut(),
    ) -> Result<u32, BootError> {
        // A new fence on every dispatch rejects stale writes even after wrap.
        let fence = space.stream.insert;
        let end = space
            .stream
            .append(compute::dispatch(uniforms, groups, fence))?;
        space.write(INSERT, end);
        // CS_CONFIG assigns doorbell 1 to this stream.
        self.0.write(0x90000, 1u32);
        if self
            .wait("compute", delay, || {
                space.read(EXTRACT) == end && space.stream.compute.completed(fence)
            })
            .is_err()
        {
            // Ask the MCU for a synchronized snapshot. CS status fields are
            // not live and otherwise still describe the previous handshake.
            let status = !space.read(CSG_OUT) & 32;
            space.write(CSG_IN, (space.read(CSG_IN) & !32) | status);
            space.notify_group(self);
            let _ = self.wait("CS status", delay, || space.read(CSG_OUT) & 32 == status);
            return Err(BootError::Compute {
                insert: end,
                extract: space.read(EXTRACT),
                ack: space.read(CS_OUT),
                fault: space.read(CS_OUT + 0x80),
                fatal: space.read(CS_OUT + 0x84),
                as_fault: self.0.read(AS1 + 0x1c),
                address: self.0.read(AS1 + 0x20),
                shader_ready: self.0.read(0x140),
                endpoints: space.read(CSG_OUT + 0x10),
                blocked: space.read(CS_OUT + 0x60),
                features: space.read(0x1040),
                active: space.read(EXTRACT + 8),
                group: space.read(CSG_OUT),
                requested: space.read(CSG_OUT + 0x14),
                transition: self.0.read(0x200),
                pc: space.read(CS_OUT + 0x40),
                wait: space.read(CS_OUT + 0x48),
                resources: space.read(CS_OUT + 0x4c),
                scoreboards: space.read(CS_OUT + 0x5c),
                info: [space.read(CS_OUT + 0x90), space.read(CS_OUT + 0x94)],
            });
        }
        Ok(fence)
    }
}

impl Stream {
    /// # Safety
    /// The alternate AS1 root must be retired or the device stopped.
    pub(super) unsafe fn retire_source(&mut self) -> Result<(), BootError> {
        if let Some(source) = &mut self.source {
            // SAFETY: the caller established that AS1 cannot access this lease.
            unsafe { source.retire()? };
        }
        Ok(())
    }
}

impl super::Renderer {
    /// Dispatch the fixed presentation shader over a retained linear buffer.
    /// Its pixels are mapped read-only and non-executable for this job only.
    /// The display owner retires the previous page flip before every call.
    pub fn render_dma(
        &mut self,
        rows: core::ops::Range<usize>,
        mapping: &dma_api::DmaMapping,
        mut delay: impl FnMut(),
    ) -> Result<(dma_api::DmaAddr, usize), BootError> {
        if !self.running || !self.verified {
            return Err(BootError::Busy);
        }
        let space = &mut *self.space;
        let stream = &mut space.stream;
        let private = stream.tables[0].dma_addr().as_u64();
        let frame = stream.frame.as_mut().ok_or(BootError::Image)?;
        let source = stream.source.as_mut().ok_or(BootError::Image)?;
        let (uniforms, groups, dispatched) = frame.dispatch(rows)?;
        let root = source.prepare(mapping)?;
        // Until the private root is back in place, any error must retain
        // the external read lease and prevent both streams from restarting.
        self.running = false;
        self.gpu.replace_root(AS1, root, &mut delay)?;
        self.gpu.dispatch(space, uniforms, groups, &mut delay)?;
        self.gpu.replace_root(AS1, private, &mut delay)?;
        // SAFETY: the kernel shader completed and all translations from
        // this read-only job were flushed before restoring the private root.
        unsafe { space.stream.retire_source()? };
        let frame = space.stream.frame.as_mut().ok_or(BootError::Image)?;
        frame.swap();
        self.running = true;
        Ok((frame.bus(), dispatched.len()))
    }
}
