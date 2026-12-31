//! One bounded MCU boot and global-interface handshake for the SE3588 SDK.
mod client;
mod queue;
use alloc::vec::Vec;
use core::mem::ManuallyDrop;

pub use client::{Access, ClientJob, ClientQueue, ClientRegion, Properties, TilerHeap};
use dma_api::{ContiguousArray, DeviceDma, DmaDirection, DmaError};
pub use queue::Geometry;
use sha2::{Digest, Sha256};

use crate::{CLEAR, COMMAND, Gpu, RESET_COMPLETED, SOFT_RESET};

const PAGE: usize = 4096;
const SHARED: usize = 0x0400_0000;
const AS0: usize = 0x2400;
const GLOBAL: u32 = 1 << 31;
const PING: u32 = 1 << 8;
const MCU_CONTROL: usize = 0x700;
const MCU_STATUS: usize = 0x704;
const JOB_RAW: usize = 0x1000;
const JOB_CLEAR: usize = 0x1004;
const MMU_RAW: usize = 0x2000;
// CSF signals per-AS page faults in bits 0..15. Bus faults are reported
// through GPU_IRQ_RAWSTAT, not the upper JM bus-error bitmap.
const PAGE_FAULTS: u32 = 0xffff;

// Pin the exact vendor 0.3 image. Its trace/configuration defaults and
// shared interface layout are not portable to other firmware revisions.
const IMAGE: [u8; 32] = [
    0x8e, 0x7c, 0x82, 0x1a, 0x55, 0xca, 0x1c, 0x34, 0x5c, 0xc7, 0x9f, 0x61, 0x24, 0x36, 0x16, 0xdd,
    0x25, 0xfc, 0x35, 0xb8, 0x1f, 0x09, 0x09, 0x46, 0xf3, 0x02, 0x88, 0x6d, 0x67, 0x71, 0x2d, 0xf5,
];

/// CSF interface values returned by a live MCU.
#[derive(Debug)]
pub struct FirmwareInfo {
    /// Global interface version.
    pub version: u32,
    /// Number of command stream groups.
    pub groups: u32,
    /// Pages mapped into AS0.
    pub pages: usize,
    /// Value written by a GPU stream and read back after extraction.
    pub completion: u32,
    /// Distinct words read back from the isolated output page.
    pub verified_words: usize,
    /// Pixels converted and verified per dispatch.
    pub shader_pixels: usize,
    /// Number of verified submissions, including one that crosses the ring end.
    pub shader_batches: u32,
}

/// Firmware bring-up failure.
#[derive(Debug)]
pub enum BootError {
    /// A retained scanout source could not be acquired or retired.
    Source(dma_api::DmaAccessError),
    /// Invalid command, virtual range or mismatched DMA capability.
    InvalidJob,
    /// Isolated application queue did not reach the requested state.
    Client {
        stage: &'static str,
        insert: u32,
        extract: u32,
        ack: u32,
        group: u32,
        fault: u32,
        fatal: u32,
        as_fault: u32,
        address: u64,
        status: [u32; 2],
        tiler: u32,
        shaders: u32,
        endpoints: u32,
        requested: u32,
        pc: u64,
        blocked: u32,
        wait: u32,
        resources: u32,
        scoreboards: u32,
        gpu: u32,
        mmu: u32,
    },
    /// Unrecognized image, invalid section or overlapping mapping.
    Image,
    /// A frame update targeted the same image as its predecessor.
    ScanoutAlias,
    /// DMA allocation failed.
    Dma(DmaError),
    /// GPU cannot accept an AS0 update.
    Busy,
    /// Hardware did not reach the requested state.
    Timeout {
        /// Operation awaiting completion.
        stage: &'static str,
        /// MCU execution state.
        mcu: u32,
        /// GPU raw IRQs.
        gpu: u32,
        /// Job raw IRQs.
        job: u32,
        /// MMU raw IRQs.
        mmu: u32,
        /// AS0 fault status and address.
        fault: [u32; 3],
    },
    /// Unable to confirm reset. Retain DMA storage until system reboot.
    Reset,
    /// The shader or its command stream did not complete.
    Compute {
        /// Published ring write position.
        insert: u32,
        /// Last observed ring read position.
        extract: u32,
        /// Command stream acknowledgement.
        ack: u32,
        /// Recoverable stream fault.
        fault: u32,
        /// Fatal stream fault.
        fatal: u32,
        /// AS1 page fault status.
        as_fault: u32,
        /// AS1 page fault address, low word.
        address: u32,
        /// Powered shader cores.
        shader_ready: u32,
        /// Allocated endpoints.
        endpoints: u32,
        /// Stream stall reason.
        blocked: u32,
        /// Stream interface features and the queue's ACTIVE flag.
        features: u32,
        active: u32,
        /// Group state, resource request and shader power-transition flags.
        group: u32,
        requested: u32,
        transition: u32,
        /// Current instruction and fatal exception payload.
        pc: u32,
        wait: u32,
        resources: u32,
        scoreboards: u32,
        info: [u32; 2],
    },
    /// A shader result or its guard did not match.
    Pixel {
        /// Output word index.
        i: usize,
        /// Reference value.
        expected: u32,
        /// GPU result.
        actual: u32,
    },
    /// A command stream failed to produce the expected completion.
    Stream {
        /// Firmware stream acknowledgement.
        ack: u32,
        /// Number of bytes consumed.
        extract: u32,
        /// Result buffer value.
        value: u32,
        /// Recoverable stream fault.
        fault: u32,
        /// Fatal stream fault.
        fatal: u32,
        /// AS1 fault status.
        as_fault: u32,
    },
}

struct Space {
    clients: Vec<client::Channel>,
    stream: queue::Stream,
    tables: Vec<ContiguousArray<u64>>,
    regions: Vec<ContiguousArray<u32>>,
    shared: usize,
    pages: usize,
}

fn table(dma: &DeviceDma) -> Result<ContiguousArray<u64>, BootError> {
    dma.contiguous_array_zero_with_align(512, PAGE, DmaDirection::ToDevice)
        .map_err(BootError::Dma)
}

impl Space {
    fn load(dma: &DeviceDma, image: &[u8], size: Option<Geometry>) -> Result<Self, BootError> {
        if image.len() != 0x43000 || Sha256::digest(image)[..] != IMAGE {
            return Err(BootError::Image);
        }
        let mut space = Self {
            clients: Vec::new(),
            stream: queue::Stream::new(dma, size)?,
            tables: alloc::vec![table(dma)?, table(dma)?, table(dma)?],
            regions: Vec::new(),
            shared: usize::MAX,
            pages: 0,
        };
        // All MCU addresses in the pinned image fit under a single L2 table.
        for level in 0..2 {
            let next = space.tables[level + 1].dma_addr().as_u64();
            space.tables[level].set_cpu(0, next | 0x403);
        }
        let word = |offset: usize| {
            u32::from_le_bytes(image[offset..offset + 4].try_into().unwrap()) as usize
        };
        let mut pos = 20;
        let end = word(16);
        while pos < end {
            let header = word(pos);
            let len = (header >> 8) & 0xff;
            if len < 4 || pos + len > end {
                return Err(BootError::Image);
            }
            let start = pos;
            pos += len;
            if header & 0xff != 0 {
                continue;
            }
            let flags = word(start + 4);
            // Protected regions require a separate secure allocator.
            if flags & 0x20 != 0 {
                continue;
            }
            let va = word(start + 8);
            let size = word(start + 12).checked_sub(va).ok_or(BootError::Image)?;
            let data = image
                .get(word(start + 16)..word(start + 20))
                .ok_or(BootError::Image)?;
            if size == 0
                || (va | size) & (PAGE - 1) != 0
                || va + size > 1 << 30
                || data.len() > size
                || flags & 7 == 7
            {
                return Err(BootError::Image);
            }
            // Reserve disjoint IO pages and suspension storage in AS0 for
            // the fixed display stream and the application groups.
            let size = if va == SHARED {
                client::SHARED_SIZE
            } else {
                size
            };
            let mut buf = dma
                .contiguous_array_zero_with_align::<u32>(
                    size / 4,
                    PAGE,
                    DmaDirection::Bidirectional,
                )
                .map_err(BootError::Dma)?;
            if buf.dma_addr().as_u64() & 0xfff != 0 {
                return Err(BootError::Image);
            }
            let (words, rest) = data.as_chunks::<4>();
            if !rest.is_empty() {
                return Err(BootError::Image);
            }
            for (i, bytes) in words.iter().enumerate() {
                buf.set_cpu(i, u32::from_le_bytes(*bytes));
            }
            if va == SHARED {
                space.shared = space.regions.len();
            }
            // Access flag, L3 page, read-only unless explicitly writable,
            // execute-never unless executable. Shared pages use uncached MAIR 5.
            let attr = 0x403
                | if flags & 2 != 0 { 0x40 } else { 0xc0 }
                | if flags & 4 == 0 { 1 << 54 } else { 0 }
                | if flags & 24 == 8 { 0 } else { 5 << 2 };
            for offset in (0..size).step_by(PAGE) {
                let addr = va + offset;
                let slot = addr >> 21;
                let desc = space.tables[2].read_cpu(slot).ok_or(BootError::Image)?;
                let index = if desc == 0 {
                    let leaf = table(dma)?;
                    space.tables[2].set_cpu(slot, leaf.dma_addr().as_u64() | 0x403);
                    space.tables.push(leaf);
                    space.tables.len() - 1
                } else {
                    space
                        .tables
                        .iter()
                        .position(|t| t.dma_addr().as_u64() == desc & !0xfff)
                        .ok_or(BootError::Image)?
                };
                let leaf = &mut space.tables[index];
                let pte = (addr >> 12) & 511;
                if leaf.read_cpu(pte) != Some(0) {
                    return Err(BootError::Image);
                }
                leaf.set_cpu(pte, (buf.dma_addr().as_u64() + offset as u64) | attr);
                space.pages += 1;
            }
            buf.prepare_for_device(0..size);
            space.regions.push(buf);
        }
        if space.shared >= space.regions.len() {
            return Err(BootError::Image);
        }
        for page in &space.tables {
            page.prepare_for_device(0..PAGE);
        }
        Ok(space)
    }

    fn read(&self, offset: usize) -> u32 {
        let buf = &self.regions[self.shared];
        buf.complete_for_cpu(offset..offset + 4);
        let value = buf.read_cpu(offset / 4).unwrap();
        buf.prepare_for_device(offset..offset + 4);
        value
    }
}

impl Gpu {
    fn replace_root(
        &self,
        base: usize,
        root: u64,
        delay: &mut impl FnMut(),
    ) -> Result<(), BootError> {
        let idle = || self.0.read::<u32>(base + 0x28) & 1 == 0;
        self.wait("AS idle", delay, idle)?;
        // Lock the entire AS, then clean/invalidate caches and translations.
        // FLUSH_MEM includes the matching unlock. No other AS is invalidated.
        self.0.write(base + 0x10, 63u32);
        self.0.write(base + 0x14, 0u32);
        self.0.write(base + 0x18, 2u32);
        self.wait("AS lock", delay, idle)?;
        self.0.write(base + 0x18, 5u32);
        self.wait("AS flush", delay, idle)?;
        self.install_table(base, root, delay)
    }
}

impl Gpu {
    fn wait(
        &self,
        stage: &'static str,
        delay: &mut impl FnMut(),
        mut ready: impl FnMut() -> bool,
    ) -> Result<(), BootError> {
        for _ in 0..200 {
            if self.0.read::<u32>(MMU_RAW) & PAGE_FAULTS != 0
                || self.raw_status() & 3 != 0
                || self.0.read::<u32>(MCU_STATUS) == 3
            {
                break;
            }
            if ready() {
                return Ok(());
            }
            delay();
        }
        Err(BootError::Timeout {
            stage,
            mcu: self.0.read(MCU_STATUS),
            gpu: self.raw_status(),
            job: self.0.read(JOB_RAW),
            mmu: self.0.read(MMU_RAW),
            fault: [
                self.0.read(AS0 + 0x1c),
                self.0.read(AS0 + 0x20),
                self.0.read(AS0 + 0x24),
            ],
        })
    }

    /// Boot the trusted MCU image on the GPU's own DMA domain after reset.
    /// With a display geometry, keep the verified stream for display updates.
    /// Otherwise stop the MCU after the self-test. The delay callback sleeps
    /// one millisecond. A failed reset quarantines all mappings until reboot.
    ///
    /// # Safety
    /// The supplied DMA capability must belong to this GPU. The caller must
    /// have completed reset and removed the reset handler. The bus mapping
    /// must remain valid even if shutdown fails and allocations are retained.
    pub unsafe fn start_firmware(
        self,
        dma: &DeviceDma,
        image: &[u8],
        size: Option<Geometry>,
        mut delay: impl FnMut(),
    ) -> Result<(FirmwareInfo, Option<Renderer>), BootError> {
        if self.0.size() < 0x90004
            || self.0.read::<u32>(MCU_STATUS) != 0
            || self.0.read::<u32>(AS0 + 0x28) & 1 != 0
            || self.0.read::<u32>(0x18) & 3 != 3
        {
            return Err(BootError::Busy);
        }
        let mut space = ManuallyDrop::new(Space::load(dma, image, size)?);
        match self.boot(&mut space, &mut delay) {
            Ok(info) if size.is_some() => {
                let mut renderer = Renderer {
                    gpu: self,
                    space,
                    running: true,
                    verified: false,
                };
                if let Err(err) = renderer.check_frame(&mut delay) {
                    // SAFETY: No scanout address has left this constructor.
                    unsafe { renderer.shutdown(delay) }?;
                    return Err(err);
                }
                Ok((info, Some(renderer)))
            }
            result => {
                self.reset(&mut delay)?;
                drop(ManuallyDrop::into_inner(space));
                result.map(|info| (info, None))
            }
        }
    }

    fn reset(&self, delay: &mut impl FnMut()) -> Result<(), BootError> {
        self.0.write(MCU_CONTROL, 0u32);
        for _ in 0..100 {
            if self.0.read::<u32>(MCU_STATUS) == 0 {
                break;
            }
            delay();
        }
        self.0.write(CLEAR, RESET_COMPLETED);
        if self.raw_status() & RESET_COMPLETED == 0 {
            self.0.write(COMMAND, SOFT_RESET);
            for _ in 0..100 {
                if self.raw_status() & RESET_COMPLETED != 0
                    && self.0.read::<u32>(MCU_STATUS) == 0
                    && (0..2 + client::CHANNELS)
                        .all(|id| self.0.read::<u32>(AS0 + 0x40 * id + 0x28) & 1 == 0)
                {
                    self.0.write(CLEAR, RESET_COMPLETED);
                    return Ok(());
                }
                delay();
            }
        }
        Err(BootError::Reset)
    }

    fn boot(&self, space: &mut Space, delay: &mut impl FnMut()) -> Result<FirmwareInfo, BootError> {
        let r = &self.0;
        let l2 = r.read::<u32>(0x120);
        if l2 == 0 {
            return Err(BootError::Busy);
        }
        r.write(0x1a0, l2);
        self.wait("L2", delay, || r.read::<u32>(0x160) == l2)?;
        self.install_table(AS0, space.tables[0].dma_addr().as_u64(), delay)?;
        r.write(JOB_CLEAR, GLOBAL);
        r.write(MCU_CONTROL, 2u32);
        self.wait("MCU", delay, || r.read::<u32>(JOB_RAW) & GLOBAL != 0)?;
        r.write(JOB_CLEAR, GLOBAL);
        let version = space.read(0);
        let groups = space.read(16);
        if version == 0
            || !(3..=31).contains(&groups)
            || space.read(8) != 0x0400_2000
            || space.read(12) != 0x0400_6000
        {
            return Err(BootError::Image);
        }
        // Toggle GLB_REQ.PING relative to GLB_ACK, then ring kernel doorbell 0.
        let expected = (!space.read(0x6000)) & PING;
        let request = (space.read(0x2000) & !PING) | expected;
        let buf = &mut space.regions[space.shared];
        buf.complete_for_cpu(0x2000..0x2004);
        buf.set_cpu(0x2000 / 4, request);
        buf.prepare_for_device(0x2000..0x2004);
        r.write(0x80000, 1u32);
        self.wait("PING", delay, || space.read(0x6000) & PING == expected)?;
        Ok(FirmwareInfo {
            version,
            groups,
            pages: space.pages,
            completion: self.run_stream(space, delay)?,
            verified_words: queue::WORDS,
            shader_pixels: queue::PIXELS,
            shader_batches: queue::BATCHES,
        })
    }

    fn install_table(
        &self,
        base: usize,
        root: u64,
        delay: &mut impl FnMut(),
    ) -> Result<(), BootError> {
        let r = &self.0;
        // 4 KiB AArch64 descriptors, write-back page walks, read allocate.
        r.write(base + 0x30, 0x4200_0006u32);
        r.write(base + 0x34, 0u32);
        r.write(base, root as u32);
        r.write(base + 4, (root >> 32) as u32);
        r.write(base + 8, 0x88u32);
        r.write(base + 12, 0x4c00u32);
        r.write(base + 0x18, 1u32);
        self.wait("AS update", delay, || {
            r.read::<u32>(base + 0x28) & 1 == 0 && r.read::<u32>(base) == root as u32
        })?;
        Ok(())
    }
}

/// A verified compute stream, owned by one display task at a time.
/// Only a successful shutdown can release its mappings. A dropped or
/// unwound stream leaves DMA pinned, including an externally scanned frame.
#[must_use]
pub struct Renderer {
    gpu: Gpu,
    space: ManuallyDrop<Space>,
    running: bool,
    verified: bool,
}

impl Renderer {
    fn check_frame(&mut self, delay: &mut impl FnMut()) -> Result<(), BootError> {
        let size = self.geometry();
        // Use a nonuniform pattern across all page-table boundaries. Both
        // destinations must preserve the last update when their turn returns.
        let (first, _) = self.render(
            0..size.height(),
            |pixels| {
                for (i, value) in pixels.iter_mut().enumerate() {
                    *value = (i as u32).wrapping_mul(0x1f12_3bb5) ^ 0xa545_8d8f;
                }
            },
            &mut *delay,
        )?;
        let (second, _) = self.render(
            size.height() - 1..size.height(),
            |pixels| pixels.fill(0xff15_3588),
            &mut *delay,
        )?;
        if first == second {
            return Err(BootError::ScanoutAlias);
        }
        self.space
            .stream
            .frame
            .as_ref()
            .ok_or(BootError::Image)?
            .verify()?;
        let near_end = size.height().saturating_sub(3);
        let (third, _) = self.render(
            near_end..near_end + 1,
            |pixels| pixels.fill(0xff03_6812),
            delay,
        )?;
        if second == third {
            return Err(BootError::ScanoutAlias);
        }
        self.space
            .stream
            .frame
            .as_ref()
            .ok_or(BootError::Image)?
            .verify()
    }

    /// The dimensions fixed at page-table installation.
    pub fn geometry(&self) -> Geometry {
        self.space
            .stream
            .frame
            .as_ref()
            .expect("display frame")
            .size
    }

    /// Process an update synchronously. The closure receives the input rows
    /// only while they are CPU-owned. The caller preserves pixels outside
    /// its damage areas. The first update must cover the complete display.
    /// Returns the new scanout address and the number of rows processed,
    /// including damage carried over from the other image. The display
    /// owner must retire the previous flip before requesting another one.
    /// An error permanently closes this queue to new submissions.
    pub fn render(
        &mut self,
        rows: core::ops::Range<usize>,
        update: impl FnOnce(&mut [u32]),
        mut delay: impl FnMut(),
    ) -> Result<(dma_api::DmaAddr, usize), BootError> {
        if !self.running {
            return Err(BootError::Busy);
        }
        self.running = false;
        if !self.verified && rows != (0..self.geometry().height()) {
            return Err(BootError::Image);
        }
        let frame = self.space.stream.frame.as_mut().ok_or(BootError::Image)?;
        let (uniforms, groups, dispatched) = frame.stage(rows, update)?;
        self.gpu
            .dispatch(&mut self.space, uniforms, groups, &mut delay)?;
        let frame = self.space.stream.frame.as_mut().ok_or(BootError::Image)?;
        let count = dispatched.len();
        frame.finish(dispatched);
        if !self.verified {
            frame.verify()?;
            self.verified = true;
        }
        self.running = true;
        Ok((frame.bus(), count))
    }

    /// Terminate the group and reset the GPU before releasing any DMA pages.
    ///
    /// # Safety
    /// Every external reader of the returned display bus address must have
    /// stopped. In particular, a pending page flip does not prove retirement.
    pub unsafe fn shutdown(mut self, mut delay: impl FnMut()) -> Result<(), BootError> {
        let result = self.gpu.terminate(&mut self.space, &mut delay);
        self.gpu.reset(&mut delay)?;
        // SAFETY: reset confirmed the MCU stopped and all AS walks are idle.
        unsafe { self.space.stream.retire_source()? };
        drop(ManuallyDrop::into_inner(self.space));
        result
    }
}
