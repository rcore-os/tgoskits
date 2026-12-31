//! Isolated application queues, independent of AS0 (firmware) and AS1 (display).
//! The MCU's ring control pages stay in AS0. Each group has its own MMU root.

mod memory;
mod submission;

use alloc::{sync::Weak, vec::Vec};

pub use memory::{Access, ClientRegion, TilerHeap};
pub use submission::{ClientJob, ClientQueue};

use super::{
    AS0, BootError, ContiguousArray, DeviceDma, DmaDirection, Gpu, PAGE, Renderer, SHARED, Space,
    table,
};

// Group zero and address spaces zero and one are reserved. Each
// subsequent group owns a distinct doorbell, ring, and suspension area.
pub(super) const CHANNELS: usize = 2;
pub(super) const INSERT: usize = 0x40000;
pub(super) const SHARED_SIZE: usize = INSERT * (1 + CHANNELS);
const RING: u64 = 1 << 47;
const RING_SIZE: usize = 64 * 1024;
const STATUS: u64 = RING + RING_SIZE as u64;
const PROBE: u64 = STATUS + PAGE as u64;
const MARKER: u32 = 0x35880610;
const READ: u64 = 0x4c3 | (5 << 2);
const WRITE: u64 = 0x443 | (5 << 2);
const XN: u64 = 1 << 54;

#[derive(Clone, Copy)]
struct Interface {
    index: usize,
    group_in: usize,
    group_out: usize,
    cs_in: usize,
    cs_out: usize,
    scratch: u64,
    wait_all: u64,
}

impl Interface {
    fn asid(self) -> usize {
        self.index + 2
    }

    fn registers(self) -> usize {
        AS0 + self.asid() * 0x40
    }

    fn insert(self) -> usize {
        INSERT * (self.index + 1)
    }

    fn extract(self) -> usize {
        self.insert() + PAGE
    }

    fn ring(self, gpu: &Gpu) {
        gpu.0.write(0x80000 + self.asid() * 0x10000, 1u32);
    }

    fn discover(space: &Space, index: usize) -> Result<Self, BootError> {
        let stride = space.read(20) as usize;
        if !(0x80..=0xf00).contains(&stride) || !stride.is_multiple_of(4) {
            return Err(BootError::Image);
        }
        let group = 0x1000 + stride * (index + 1);
        if space.read(0x10) as usize <= index + 1 || group + 0x4c > 0x2000 {
            return Err(BootError::Image);
        }
        let get = |off, min, max| {
            let addr = space.read(group + off) as usize;
            if !(SHARED + min..=SHARED + max).contains(&addr) || !addr.is_multiple_of(64) {
                return Err(BootError::Image);
            }
            Ok(addr - SHARED)
        };
        let features = space.read(group + 0x40);
        let registers = u64::from((features & 255) + 1);
        let scoreboards = (features >> 8) & 255;
        if registers < 8 || !registers.is_multiple_of(2) || !(1..=16).contains(&scoreboards) {
            return Err(BootError::Image);
        }
        let iface = Self {
            index,
            scratch: registers - 4,
            wait_all: (1u64 << scoreboards) - 1,
            group_in: get(4, 0x3080, 0x5f80)?,
            group_out: get(8, 0x7040, 0xbfc0)?,
            cs_in: get(0x44, 0x3480, 0x5f80)?,
            cs_out: get(0x48, 0x7300, 0xbf00)?,
        };
        if space.read(group + 0xc) as usize > INSERT - 2 * PAGE
            || space.read(group + 0x14) == 0
            || iface.group_in + 0x80 > iface.cs_in
            || iface.group_out + 0x40 > iface.cs_out
        {
            return Err(BootError::Image);
        }
        Ok(iface)
    }
}

pub(super) struct Channel {
    iface: Interface,
    tables: Vec<ContiguousArray<u64>>,
    ring: ContiguousArray<u64>,
    status: ContiguousArray<u32>,
    _probe: ContiguousArray<u64>,
    insert: u32,
    ready: bool,
    owner: Option<Weak<()>>,
    active: Option<(memory::ClientMap, ClientJob)>,
}

impl Channel {
    fn new(dma: &DeviceDma, iface: Interface) -> Result<Self, BootError> {
        let mut tables = alloc::vec![table(dma)?, table(dma)?, table(dma)?, table(dma)?];
        let ring = dma
            .contiguous_array_zero_with_align::<u64>(RING_SIZE / 8, PAGE, DmaDirection::ToDevice)
            .map_err(BootError::Dma)?;
        let status = dma
            .contiguous_array_zero_with_align::<u32>(PAGE / 4, PAGE, DmaDirection::Bidirectional)
            .map_err(BootError::Dma)?;
        let mut probe = table(dma)?;
        // A separate nested stream tests CALL and the entire second address
        // space before this queue accepts any rendering work.
        probe.set_cpu(0, (1 << 56) | (STATUS + 64));
        probe.set_cpu(1, (2 << 56) | (2 << 48) | u64::from(MARKER));
        probe.set_cpu(2, (0x26 << 56) | (2 << 32) | 1);
        probe.set_cpu(3, (3 << 56) | (1 << 16));
        for level in 0..3 {
            let addr = tables[level + 1].dma_addr().as_u64();
            let index = ((RING >> (39 - 9 * level)) & 511) as usize;
            tables[level].set_cpu(index, addr | 0x403);
        }
        let leaf = &mut tables[3];
        for off in (0..RING_SIZE).step_by(PAGE) {
            leaf.set_cpu(
                off / PAGE,
                (ring.dma_addr().as_u64() + off as u64) | READ | XN,
            );
        }
        leaf.set_cpu(RING_SIZE / PAGE, status.dma_addr().as_u64() | WRITE | XN);
        leaf.set_cpu(RING_SIZE / PAGE + 1, probe.dma_addr().as_u64() | READ | XN);
        for page in &tables {
            page.prepare_for_device(0..PAGE);
        }
        ring.prepare_for_device(0..RING_SIZE);
        status.prepare_for_device(0..PAGE);
        probe.prepare_for_device(0..PAGE);
        Ok(Self {
            iface,
            tables,
            ring,
            status,
            _probe: probe,
            insert: 0,
            ready: false,
            owner: None,
            active: None,
        })
    }

    fn read_status(&self, offset: usize) -> [u32; 2] {
        self.status.complete_for_cpu(offset..offset + 8);
        let result = [
            self.status.read_cpu(offset / 4).unwrap(),
            self.status.read_cpu(offset / 4 + 1).unwrap(),
        ];
        self.status.prepare_for_device(offset..offset + 8);
        result
    }

    // Emit the cache flush, CALL and completion outside the called stream.
    // Use only the last four command registers reserved by the CSF ABI.
    fn append(&mut self, va: u64, size: u32, flush: u32) -> Result<u32, BootError> {
        let start = self.insert as usize % RING_SIZE;
        let next = self.insert.checked_add(128).ok_or(BootError::Busy)?;
        let addr = self.iface.scratch;
        let val = addr + 2;
        let address = |v: u64| (1 << 56) | (addr << 48) | v;
        let value = |v: u32| (2 << 56) | (val << 48) | u64::from(v);
        let wait = (3 << 56) | (1 << 16);
        let words = [
            value(flush),
            (36 << 56) | (val << 40) | 0x233,
            address(va),
            value(size),
            wait,
            (32 << 56) | (addr << 40) | (val << 32),
            (3 << 56) | (self.iface.wait_all << 16),
            value(0),
            (36 << 56) | (val << 40) | 0x211,
            wait,
            address(STATUS),
            value(next),
            (0x26 << 56) | (addr << 40) | (val << 32) | 1,
            wait,
            47 << 56,
            0,
        ];
        self.ring.complete_for_cpu(start..start + 128);
        for (i, v) in words.into_iter().enumerate() {
            self.ring.set_cpu(start / 8 + i, v);
        }
        self.ring.prepare_for_device(start..start + 128);
        self.insert = next;
        Ok(next)
    }
}

impl Space {
    fn client_error(&self, iface: Interface, gpu: &Gpu, stage: &'static str) -> BootError {
        let c = &self.clients[iface.index];
        let out = c.iface.cs_out;
        BootError::Client {
            stage,
            insert: c.insert,
            extract: self.read(iface.extract()),
            ack: self.read(out),
            group: self.read(c.iface.group_out),
            fault: self.read(out + 0x80),
            fatal: self.read(out + 0x84),
            as_fault: gpu.0.read(iface.registers() + 0x1c),
            address: u64::from(gpu.0.read::<u32>(iface.registers() + 0x20))
                | (u64::from(gpu.0.read::<u32>(iface.registers() + 0x24)) << 32),
            status: c.read_status(0),
            tiler: gpu.0.read(0x150),
            shaders: gpu.0.read(0x140),
            endpoints: self.read(c.iface.group_out + 0x10),
            requested: self.read(c.iface.group_out + 0x14),
            pc: u64::from(self.read(out + 0x40)) | (u64::from(self.read(out + 0x44)) << 32),
            blocked: self.read(out + 0x60),
            wait: self.read(out + 0x48),
            resources: self.read(out + 0x4c),
            scoreboards: self.read(out + 0x5c),
            gpu: gpu.raw_status(),
            mmu: gpu.0.read(super::MMU_RAW),
        }
    }

    fn notify_client(&mut self, iface: Interface, gpu: &Gpu) {
        let doorbell = self.read(0x6008) ^ (1u32 << (iface.index + 1));
        self.write(0x2008, doorbell);
        gpu.0.write(0x80000, 1u32);
    }
}

impl Renderer {
    /// Control aperture through the last application doorbell page.
    pub const CONTROL_BYTES: usize = 0x91000 + CHANNELS * 0x10000;

    /// Start and exercise the isolated application streams. A failed start
    /// leaves the new pages pinned alongside the existing GPU mappings.
    pub fn start_client(
        &mut self,
        dma: &DeviceDma,
        mut delay: impl FnMut(),
    ) -> Result<(), BootError> {
        let gpu = &self.gpu;
        let space = &mut *self.space;
        if !self.running
            || !space.clients.is_empty()
            || !space.tables[0].belongs_to(dma)
            || gpu.0.size() < Self::CONTROL_BYTES
            || gpu.0.read::<u32>(0x18).trailing_ones() < (CHANNELS + 2) as u32
            || gpu.0.read::<u32>(0x14) & 255 != 48
        {
            return Err(BootError::Busy);
        }
        space
            .clients
            .try_reserve_exact(CHANNELS)
            .map_err(|_| BootError::Dma(dma_api::DmaError::NoMemory))?;
        for index in 0..CHANNELS {
            let iface = Interface::discover(space, index)?;
            if space.clients.iter().any(|c| {
                c.iface.cs_in + 0x80 > iface.cs_in
                    || c.iface.cs_out + 0x100 > iface.cs_out
                    || c.iface.group_in + 0x80 > iface.group_in
                    || c.iface.group_out + 0x40 > iface.group_out
            }) {
                return Err(BootError::Image);
            }
            space.clients.push(Channel::new(dma, iface)?);
        }
        // The display dispatches compute jobs only. Rasterization also
        // needs the tiler, whose power is host-managed like the shaders.
        let tiler = gpu.0.read::<u32>(0x110);
        if tiler != 1 {
            return Err(BootError::Image);
        }
        gpu.0.write(0x190, tiler);
        gpu.wait("tiler power", &mut delay, || {
            gpu.0.read::<u32>(0x210) & tiler == 0 && gpu.0.read::<u32>(0x150) & tiler == tiler
        })?;
        for index in 0..CHANNELS {
            let channel = &space.clients[index];
            let iface = channel.iface;
            gpu.install_table(
                iface.registers(),
                channel.tables[0].dma_addr().as_u64(),
                &mut delay,
            )?;
            space.activate_client(iface, gpu, &mut delay)?;
        }
        Ok(())
    }
}

impl Space {
    fn activate_client(
        &mut self,
        iface: Interface,
        gpu: &Gpu,
        delay: &mut impl FnMut(),
    ) -> Result<(), BootError> {
        let space = self;
        let cs = iface.cs_in;
        let group = iface.group_in;
        let shaders = gpu.0.read::<u32>(0x100);
        for (offset, v) in [
            (cs + 0x10, RING as u32),
            (cs + 0x14, (RING >> 32) as u32),
            (cs + 0x18, RING_SIZE as u32),
            (cs + 0x30, (SHARED + iface.insert()) as u32),
            (cs + 0x38, (SHARED + iface.extract()) as u32),
            (cs + 4, ((iface.asid() as u32) << 8) | 1),
            (cs + 0xc, u32::MAX),
            (cs, 0x511),
            (group + 8, space.read(iface.group_out + 8) ^ 1),
            (group + 0x20, shaders),
            (group + 0x28, shaders),
            (group + 0x30, 1),
            (group + 0x34, 0x10404),
            (group + 0x40, (SHARED + iface.extract() + PAGE) as u32),
            (group + 0x50, iface.asid() as u32),
            (group + 4, u32::MAX),
            (group, 1 | ((space.read(iface.group_out) ^ 16) & 16)),
        ] {
            space.write(offset, v);
        }
        space.notify_client(iface, gpu);
        gpu.wait("CSG start", delay, || space.read(iface.group_out) & 7 == 1)
            .map_err(|_| space.client_error(iface, gpu, "start"))?;
        let next = space.clients[iface.index].append(PROBE, 64, 0)?;
        space.write(iface.insert(), next);
        iface.ring(gpu);
        gpu.wait("CSG call", delay, || {
            space.read(iface.extract()) == next
                && space.clients[iface.index].read_status(0) == [next, 0]
        })
        .map_err(|_| space.client_error(iface, gpu, "call"))?;
        if space.clients[iface.index].read_status(64) != [MARKER, 0] {
            return Err(space.client_error(iface, gpu, "verify"));
        }
        space.clients[iface.index].ready = true;
        Ok(())
    }
}

/// Physical properties needed by the compiler and command stream builder.
#[derive(Clone, Copy, Debug)]
pub struct Properties {
    pub gpu_id: u32,
    pub gpu_rev: u32,
    pub csf_id: u32,
    pub l2_features: u32,
    pub tiler_features: u32,
    pub mem_features: u32,
    pub mmu_features: u32,
    pub thread_features: u32,
    pub max_threads: u32,
    pub thread_max_workgroup_size: u32,
    pub thread_max_barrier_size: u32,
    pub coherency_features: u32,
    pub texture_features: [u32; 4],
    pub as_present: u32,
    pub shader_present: u64,
    pub l2_present: u64,
    pub tiler_present: u64,
    pub core_features: u32,
    pub groups: u32,
    pub streams: u32,
    pub registers: u32,
    pub scoreboards: u32,
}

impl Renderer {
    /// Expose hardware capabilities only after every application stream has
    /// completed its first CALL and returned the expected data.
    pub fn properties(&self) -> Option<Properties> {
        if !self.running
            || self.space.clients.len() != CHANNELS
            || !self.space.clients.iter().all(|c| c.ready)
        {
            return None;
        }
        let read = |offset| self.gpu.0.read::<u32>(offset);
        let bitmap = |offset: usize| u64::from(read(offset)) | (u64::from(read(offset + 4)) << 32);
        let features = self.space.read(0x1040);
        Some(Properties {
            gpu_id: read(0),
            gpu_rev: read(0x280),
            csf_id: read(0x1c),
            l2_features: read(4),
            tiler_features: read(0xc),
            mem_features: read(0x10),
            mmu_features: read(0x14),
            thread_features: read(0xac),
            max_threads: read(0xa0),
            thread_max_workgroup_size: read(0xa4),
            thread_max_barrier_size: read(0xa8),
            coherency_features: read(0x300),
            texture_features: core::array::from_fn(|i| read(0xb0 + 4 * i)),
            as_present: read(0x18),
            shader_present: bitmap(0x100),
            l2_present: bitmap(0x120),
            tiler_present: bitmap(0x110),
            core_features: read(8),
            groups: self.space.read(0x10),
            streams: self.space.read(0x1014),
            registers: (features & 255) + 1,
            scoreboards: (features >> 8) & 255,
        })
    }
}
