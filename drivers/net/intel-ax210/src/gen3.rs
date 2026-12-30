//! AX210 Gen3 self-load memory layout and bounded firmware startup.

mod boot;
pub use boot::{
    BOOT_BYTES, BootError, Credentials, FrameObserver, InitReport, SaeCompatibility, ScanInterrupt,
    ScanMode, ScanReport, ScanRequest, ScanWait, Station, StationEvent, StationInfo, StationLoss,
    StationStats,
};
extern crate alloc;

use alloc::vec::Vec;

use dma_api::{ContiguousArray, DmaDirection};
pub use dma_api::{DeviceDma, DmaError};

use crate::firmware::Runtime;

const PAGE: usize = 4096;
const RX_COUNT: usize = 4096;
const COMMAND_COUNT: usize = 128;
const DRAM_OFFSET: usize = 124;
const GROUP_BYTES: usize = 64 * 8;
const SCRATCH_SIZE: usize = DRAM_OFFSET + 3 * GROUP_BYTES;
const CONTEXT_SIZE: usize = 104;

/// Failures before any device registers have been written.
#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    /// The platform rejected an allocation or mapping.
    #[error(transparent)]
    Dma(#[from] DmaError),
    /// AX210 firmware blocks cannot span a 4 GiB boundary.
    #[error("invalid Gen3 DMA range")]
    Range,
}

/// Restrict association to a subset of the device and regulatory channel plan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StationBand {
    /// Consider all supported bands.
    #[default]
    Auto,
    /// Consider only 2.4 GHz channels.
    Ghz2_4,
    /// Consider only 5 GHz channels.
    Ghz5,
}

/// Power policy for authenticated infrastructure stations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StationPower {
    /// Leave firmware power tables unchanged.
    #[default]
    FirmwareDefault,
    /// Request idle power saving with delivery at every DTIM.
    Dtim,
}

/// Owns all allocations referenced by the unpublished context and loader.
/// No bus addresses may be published while this object can be freely dropped.
pub struct Prepared {
    station_band: StationBand,
    station_power: StationPower,
    tx_response_version: Option<u8>,
    dma: DeviceDma,
    management: Option<boot::Management>,
    calibration: Option<ContiguousArray<u8>>,
    scan_commands: Option<ContiguousArray<u8>>,
    init_commands: Option<ContiguousArray<u8>>,
    context: ContiguousArray<u8>,
    loader: ContiguousArray<u8>,
    scratch: ContiguousArray<u8>,
    blocks: Vec<ContiguousArray<u8>>,
    rings: Rings,
}

impl Prepared {
    /// Limit station channel selection before boot. Passive diagnostics are unchanged.
    pub fn set_station_band(&mut self, band: StationBand) {
        self.station_band = band;
    }

    /// Set the policy before boot. Diagnostics never change power tables.
    pub fn set_station_power(&mut self, policy: StationPower) {
        self.station_power = policy;
    }

    /// Allocate the context for an identified TY/GF endpoint.
    pub fn new(dma: &DeviceDma, revision: u16, image: &Runtime<'_>) -> Result<Self, PrepareError> {
        Self::with_pages(dma, revision, image, 32)
    }

    /// Reserve the extra receive pages needed for a single passive scan.
    pub fn for_scan(
        dma: &DeviceDma,
        revision: u16,
        image: &Runtime<'_>,
    ) -> Result<Self, PrepareError> {
        Self::with_pages(dma, revision, image, 512)
    }

    fn with_pages(
        dma: &DeviceDma,
        revision: u16,
        image: &Runtime<'_>,
        pages: usize,
    ) -> Result<Self, PrepareError> {
        let loader = stage(dma, image.loader)?;
        let rings = Rings::new(dma, pages)?;
        let mut scratch = buffer(dma, SCRATCH_SIZE, DmaDirection::Bidirectional)?;
        let mut layout = [0; SCRATCH_SIZE];
        layout[..2].copy_from_slice(&revision.to_le_bytes());
        layout[4..6].copy_from_slice(&((SCRATCH_SIZE / 4) as u16).to_le_bytes());
        // 4 KiB receive buffers, message transfer ring, 256-byte command descriptors.
        layout[8..12].copy_from_slice(&0x000f_0000u32.to_le_bytes());
        put_addr(&mut layout, 48, &rings.free);
        let mut blocks = Vec::new();
        let count = image.sections.iter().map(|s| s.blocks().len()).sum();
        blocks
            .try_reserve_exact(count)
            .map_err(|_| DmaError::NoMemory)?;
        // iwl_context_info_dram orders UMAC before LMAC, unlike SEC_RT.
        for (slot, group) in [1, 0, 2].into_iter().enumerate() {
            for (index, bytes) in image.sections[group].blocks().iter().enumerate() {
                let block = stage(dma, bytes)?;
                put_addr(
                    &mut layout,
                    DRAM_OFFSET + slot * GROUP_BYTES + index * 8,
                    &block,
                );
                blocks.push(block);
            }
        }
        scratch.copy_to_device_from_slice(&layout);
        let mut context = buffer(dma, CONTEXT_SIZE, DmaDirection::ToDevice)?;
        context.copy_to_device_from_slice(&rings.context(&scratch));
        Ok(Self {
            station_band: StationBand::default(),
            station_power: StationPower::default(),
            dma: dma.clone(),
            tx_response_version: image.tx_response_version,
            management: None,
            calibration: None,
            scan_commands: None,
            init_commands: None,
            context,
            loader,
            scratch,
            blocks,
            rings,
        })
    }

    /// Total device-visible bytes including the initial RX buffers and rings.
    pub fn bytes(&self) -> usize {
        self.context.len()
            + self.loader.len()
            + self.scratch.len()
            + self.blocks.iter().map(|b| b.len()).sum::<usize>()
            + self.rings.bytes()
    }
}

struct Rings {
    free: ContiguousArray<u8>,
    completions: ContiguousArray<u8>,
    commands: ContiguousArray<u8>,
    status: ContiguousArray<u8>,
    peripheral: ContiguousArray<u8>,
    receive: Vec<ContiguousArray<u8>>,
}

impl Rings {
    fn new(dma: &DeviceDma, initial_rx: usize) -> Result<Self, PrepareError> {
        use DmaDirection::{Bidirectional, FromDevice, ToDevice};

        let mut free = buffer(dma, RX_COUNT * 16, ToDevice)?;
        let mut receive = Vec::new();
        // Only populate the initial batch. No write pointer is published here.

        receive
            .try_reserve_exact(initial_rx)
            .map_err(|_| DmaError::NoMemory)?;
        for _ in 0..initial_rx {
            let page = buffer(dma, PAGE, FromDevice)?;
            page.prepare_for_device(0..PAGE);
            receive.push(page);
        }
        free.write_for_device(free.len(), |bytes| {
            for (index, page) in receive.iter().enumerate() {
                let offset = index * 16;
                bytes[offset..offset + 2].copy_from_slice(&((index + 1) as u16).to_le_bytes());
                put_addr(bytes, offset + 8, page);
            }
        });
        let shared = |size, direction| -> Result<_, PrepareError> {
            let area = buffer(dma, size, direction)?;
            area.prepare_for_device(0..size);
            Ok(area)
        };
        Ok(Self {
            free,
            receive,
            completions: shared(RX_COUNT * 32, FromDevice)?,
            commands: shared(COMMAND_COUNT * 256, ToDevice)?,
            status: shared(PAGE, FromDevice)?,
            peripheral: shared(PAGE, Bidirectional)?,
        })
    }

    fn context(&self, scratch: &ContiguousArray<u8>) -> [u8; CONTEXT_SIZE] {
        // Packed little-endian IPC_CONTEXT_INFO_S. Ring pointers are unaligned.
        let mut bytes = [0; CONTEXT_SIZE];
        put_addr(&mut bytes, 8, &self.peripheral);
        put_addr(&mut bytes, 16, &self.status);
        let base = self.peripheral.dma_addr().as_u64();
        // Firmware accesses both tail arrays even when the host ignores them.
        bytes[24..32].copy_from_slice(&(base + 2048).to_le_bytes());
        bytes[32..40].copy_from_slice(&(base + 3072).to_le_bytes());
        put_addr(&mut bytes, 52, &self.commands);
        put_addr(&mut bytes, 60, &self.completions);
        bytes[68..70].copy_from_slice(&((COMMAND_COUNT.ilog2() - 3) as u16).to_le_bytes());
        bytes[70..72].copy_from_slice(&(RX_COUNT.ilog2() as u16).to_le_bytes());
        put_addr(&mut bytes, 88, scratch);
        bytes[96..100].copy_from_slice(&(SCRATCH_SIZE as u32).to_le_bytes());
        bytes
    }

    fn bytes(&self) -> usize {
        self.free.len()
            + self.completions.len()
            + self.commands.len()
            + self.status.len()
            + self.peripheral.len()
            + self.receive.len() * PAGE
    }
}

fn put_addr(bytes: &mut [u8], offset: usize, block: &ContiguousArray<u8>) {
    bytes[offset..offset + 8].copy_from_slice(&block.dma_addr().as_u64().to_le_bytes());
}

fn stage(dma: &DeviceDma, bytes: &[u8]) -> Result<ContiguousArray<u8>, PrepareError> {
    let mut block = buffer(dma, bytes.len(), DmaDirection::ToDevice)?;
    block.copy_to_device_from_slice(bytes);
    Ok(block)
}

fn buffer(
    dma: &DeviceDma,
    size: usize,
    direction: DmaDirection,
) -> Result<ContiguousArray<u8>, PrepareError> {
    if size == 0 || size > u32::MAX as usize {
        return Err(PrepareError::Range);
    }
    let block = dma.contiguous_array_zero_with_align(size, PAGE, direction)?;
    let base = block.dma_addr().as_u64();
    let last = base
        .checked_add(size as u64 - 1)
        .ok_or(PrepareError::Range)?;
    if base == 0 || !base.is_multiple_of(PAGE as u64) || base >> 32 != last >> 32 {
        return Err(PrepareError::Range);
    }
    Ok(block)
}
