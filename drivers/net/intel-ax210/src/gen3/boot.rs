//! TY/GF self-load diagnostic. Bootstrap polls CSR_INT until the scan IRQ owner takes over.
mod scan;
mod station;
use core::{
    mem::ManuallyDrop,
    sync::atomic::{Ordering, fence},
    time::Duration,
};

pub(super) use scan::Management;
pub use scan::{
    Credentials, FrameObserver, SaeCompatibility, ScanInterrupt, ScanMode, ScanReport, ScanRequest,
    ScanWait,
};
pub use station::{Station, StationEvent, StationInfo, StationLoss, StationStats};

use super::{PAGE, Prepared, RX_COUNT, Rings, buffer};
use crate::{CSR_GP_CNTRL, HW_RF_KILL_SW, Mmio, firmware, identify};

// Intel iwl-csr.h, iwl-context-info-gen3.h and iwl-fh.h (pre-BZ).
const HW_IF: usize = 0;
const INT: usize = 0x008;
const MASK: usize = 0x00c;
const RESET: usize = 0x020;
const NIC_READY: u32 = 1 << 22;
const CLOCK: u32 = 1;
const INIT_DONE: u32 = 4;
const ACCESS: u32 = 8;
const SLEEP: u32 = 16;
const ALIVE: u32 = 1;
const RX: u32 = 1 << 31;
const ERRORS: u32 = (1 << 29) | (1 << 25);
const RX_WRITE: usize = 0x1c80;

/// BAR0 must include queue zero's free descriptor write pointer.
pub const BOOT_BYTES: usize = RX_WRITE + 4;

/// Confirmed milestones from an AX210 bootstrap, after DMA shutdown.
#[derive(Debug)]
pub struct InitReport {
    /// Permanent address read while firmware still owns the powered radio.
    pub address: Option<[u8; 6]>,
    /// Passive scan result when requested.
    pub scan: Option<ScanReport>,
    /// Number of matching PNVM payloads submitted.
    pub blocks: usize,
    /// Raw vendor status, not a Boolean success code.
    pub pnvm_status: u32,
    /// NVM revision reported by NVM_GET_INFO.
    pub version: u16,
    /// Number of channel profiles returned, including disabled entries.
    pub profiles: u32,
}

/// Failure during firmware startup or station operation.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    /// No scan notification was delivered within the interrupt budget.
    #[error("scan interrupt timeout after {count} deliveries, CSR_INT={cause:#x}")]
    Interrupt { count: usize, cause: u32 },
    /// The station cannot be bound without a valid device address.
    #[error("invalid AX210 hardware address")]
    Address,
    /// The firmware rejected a MAC-to-PHY binding.
    #[error("MAC binding status {0:#x}")]
    Binding(u32),
    /// The firmware rejected a new station or queue.
    #[error("invalid station/queue response {0:#x}")]
    Queue(u32),
    /// A local leave could not reserve a descriptor on the station queue.
    #[error("station TX queue {0} full")]
    QueueFull(u16),
    /// The peer's Block Ack window expired before either frame was
    /// submitted. The owner can submit both as individual frames.
    #[error("station TX aggregation agreement expired")]
    AggregationExpired,
    /// Firmware did not confirm delivery of the local leave request.
    #[error("station leave TX status {0:#x}")]
    LeaveStatus(u8),
    /// Management request did not receive an accepted peer response.
    #[error("management subtype {subtype:#x} TX status {tx:#x} peer status {status:#x}")]
    Management { subtype: u8, tx: u8, status: u16 },
    /// The unassociated MAC did not get a confirmed channel reservation.
    #[error("channel reservation failed: reply={reply} started={started}")]
    Channel { reply: bool, started: bool },
    /// SAE did not complete. Never include credentials or exchange data.
    #[cfg(any(feature = "sae-auth", test))]
    #[error("SAE authentication failed")]
    Sae,
    /// WPA2 exchange failed. No key data is included in the diagnostic.
    #[error("WPA2 failed: {0}")]
    Wpa(#[from] wifi_wpa2::WpaError),
    /// Last EAPOL-Key reply submitted before the receive deadline.
    #[error("WPA2 timeout after message {step}, TX status {tx:#x}")]
    HandshakeTimeout { step: u8, tx: u8 },
    /// Invalid SSID, antenna or channel set.
    #[error("invalid scan configuration")]
    ScanConfig,
    /// A station scan completed before authentication without a joinable AP.
    #[error("no joinable AP after scanning {frames} management frames")]
    NoCandidate { frames: usize },
    /// The radio rejected the current regulatory profile.
    #[error("invalid MCC profile: status={status:#x} length={length}")]
    Regulatory { status: u32, length: usize },
    /// A firmware command raised a device interrupt.
    #[error("command {command:#x} failed: interrupt={interrupt:#x} RX index={index}")]
    Fault {
        command: u16,
        interrupt: u32,
        index: usize,
    },
    /// The firmware stopped the scan early.
    #[error("scan stopped: {0}")]
    ScanStatus(u8),
    /// A register was inaccessible or the device was not a TY/GF.
    #[error("AX210 unavailable")]
    Unavailable,
    /// The RF switch inhibits startup.
    #[error("RF kill asserted")]
    RadioOff,
    /// A register did not reach the required state.
    #[error("CSR {offset:#x} timed out at {value:#x}")]
    Timeout { offset: usize, value: u32 },
    /// The NIC signalled an error or failed to report progress.
    #[error("startup failed: interrupt={interrupt:#x} IML={iml:#x}")]
    Startup { interrupt: u32, iml: u32 },
    /// All DMA buffers must remain pinned until a confirmed hardware shutdown.
    #[error("DMA stop unconfirmed, buffers quarantined")]
    Stop,
    /// A completion or notification did not match the published receive ring.
    #[error("invalid ALIVE notification (RX head {0})")]
    Notification(usize),
    /// A calibration buffer could not be allocated.
    #[error(transparent)]
    Prepare(#[from] super::PrepareError),
    /// Firmware did not return the expected command response.
    #[error("command {command:#x} timed out at RX index {index}")]
    Command { command: u16, index: usize },
    /// NVM_GET_INFO returned an invalid v4 profile.
    #[error("invalid NVM response, length {0}")]
    Nvm(usize),
    /// Firmware status, SKU or calibration data was invalid.
    #[error(transparent)]
    Firmware(#[from] firmware::FirmwareError),
}

impl BootError {
    /// A firmware software error while adding the PHY, before the first
    /// authentication frame. A fresh boot can retry this unstarted association
    /// only if the previous DMA shutdown was confirmed.
    pub fn is_phy_setup_fault(&self) -> bool {
        matches!(self, Self::Fault { command: 0x108, interrupt, .. }
            if interrupt & ERRORS == 1 << 25)
    }
}

fn synchronous<T>(future: impl Future<Output = Result<T, BootError>>) -> Result<T, BootError> {
    use core::task::{Context, Poll, Waker};
    match core::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result,
        Poll::Pending => Err(BootError::ScanConfig),
    }
}

impl Prepared {
    /// Start the device, submit SKU-specific PNVM and query NVM.
    /// Returns the verified firmware initialization report. This does not enable a network link.
    ///
    /// # Safety
    /// The caller must exclusively own this quiescent TY/GF endpoint and its
    /// BAR0, use its own DMA domain and trusted firmware, and keep PCI decoding
    /// and bus mastering enabled during the call. Disable mastering afterwards.
    /// On a stop failure never reuse this controller until a hardware reset.
    pub unsafe fn check_firmware(
        self,
        bar: &Mmio,
        delay: fn(Duration),
        pnvm: &[u8],
        target: Option<ScanRequest<'_>>,
    ) -> Result<InitReport, BootError> {
        if bar.size() < BOOT_BYTES || identify(bar).is_err() {
            return Err(BootError::Unavailable);
        }
        let nic = Nic { bar, delay };
        nic.check_radio()?;
        nic.claim()?;
        // Once published, no early return (including an unwind) may free DMA.
        let mut image = ManuallyDrop::new(self);
        let result = synchronous(image.initialize(&nic, pnvm, target));
        nic.stop().map_err(|_| BootError::Stop)?;
        fence(Ordering::SeqCst);
        drop(ManuallyDrop::into_inner(image));
        result
    }

    async fn initialize(
        &mut self,
        nic: &Nic<'_>,
        pnvm: &[u8],
        target: Option<ScanRequest<'_>>,
    ) -> Result<InitReport, BootError> {
        nic.start(self)?;
        let (first, blocks) = self.load_calibration(nic, pnvm)?;
        let (mut cursor, pnvm_status) = self.rings.notification(first, |group, cmd, _, data| {
            if (group, cmd) != (0x0c, 0xfe) {
                return None;
            }
            Some(match <[u8; 4]>::try_from(data).map(u32::from_le_bytes) {
                Ok(status) => Ok(status),
                Err(_) => Err(BootError::Notification(first)),
            })
        })?;
        self.prepare_commands()?;
        // Unified MVM init: allow NVM access, finish it, await INIT_COMPLETE,
        // then fetch the v4 NVM data. Each command has its own descriptor.
        for (index, command) in [0x0203, 0x0c00].into_iter().enumerate() {
            nic.send(index)?;
            self.rings
                .wait_for(nic, &mut cursor, command, Some(index as u16), |_| Ok(()))?;
        }
        self.rings.wait_for(nic, &mut cursor, 4, None, |_| Ok(()))?;
        nic.send(2)?;
        let (mut report, plan) =
            self.rings
                .wait_for(nic, &mut cursor, 0x0c02, Some(2), |data| {
                    if data.len() != 468 {
                        return Err(BootError::Nvm(data.len()));
                    }
                    let version = u16::from_le_bytes([data[4], data[5]]);
                    let profiles = u32::from_le_bytes([data[24], data[25], data[26], data[27]]);
                    if !(1..=110).contains(&profiles) {
                        return Err(BootError::Nvm(data.len()));
                    }
                    Ok((
                        InitReport {
                            address: scan::device_address(nic).ok(),
                            scan: None,
                            blocks,
                            pnvm_status,
                            version,
                            profiles,
                        },
                        scan::Plan::from_nvm(data, profiles),
                    ))
                })?;
        if let Some(request) = target {
            report.scan = Some(self.scan(nic, &mut cursor, plan, request).await?);
        }
        Ok(report)
    }

    fn prepare_commands(&mut self) -> Result<(), BootError> {
        // Each 12-byte wide command fits in a single transfer buffer. Do not
        // recycle these descriptors while the NIC can still read them.
        let mut payload = buffer(&self.dma, PAGE, dma_api::DmaDirection::ToDevice)?;
        let base = payload.dma_addr().as_u64();
        payload.write_for_device(3 * 64, |bytes| {
            for (i, (group, cmd, flags)) in
                [(2, 3, 2), (12, 0, 0), (12, 2, 0)].into_iter().enumerate()
            {
                bytes[i * 64..i * 64 + 12]
                    .copy_from_slice(&[cmd, group, i as u8, 0, 4, 0, 0, 0, flags, 0, 0, 0]);
            }
        });
        self.init_commands = Some(payload);
        let ring = &mut self.rings.commands;
        // The initial queue is empty. Publish its first three slots only
        // after all buffers and transfer descriptors have been synchronized.
        ring.complete_for_cpu(0..3 * 256);
        ring.write_for_device(3 * 256, |bytes| {
            for (i, tfd) in bytes.as_chunks_mut::<256>().0.iter_mut().enumerate() {
                tfd[..4].copy_from_slice(&[1, 0, 12, 0]);
                tfd[4..12].copy_from_slice(&(base + i as u64 * 64).to_le_bytes());
            }
        });
        Ok(())
    }

    fn load_calibration(
        &mut self,
        nic: &Nic<'_>,
        pnvm: &[u8],
    ) -> Result<(usize, usize), BootError> {
        let (head, selected) = self.rings.notification(0, |group, cmd, _, data| {
            (cmd == 1 && group <= 1)
                .then(|| firmware::calibration(pnvm, data).map_err(BootError::from))
        })?;
        let blocks = selected.blocks();
        let len = blocks
            .iter()
            .try_fold(0usize, |size, block| size.checked_add(block.len()))
            .ok_or(super::PrepareError::Range)?;
        let mut payload = buffer(&self.dma, len, dma_api::DmaDirection::ToDevice)?;
        payload.write_for_device(len, |dst| {
            let mut offset = 0;
            for block in blocks {
                dst[offset..offset + block.len()].copy_from_slice(block);
                offset += block.len();
            }
        });
        let addr = payload.dma_addr().as_u64();
        self.calibration = Some(payload);
        // After ALIVE the host owns pnvm_cfg until ringing ISR6. Keep the
        // surrounding scratch fields intact, including on non-coherent hosts.
        self.scratch.complete_for_cpu(16..32);
        for (offset, value) in addr
            .to_le_bytes()
            .into_iter()
            .chain((len as u32).to_le_bytes())
            .enumerate()
        {
            self.scratch.set_cpu(16 + offset, value);
        }
        self.scratch.prepare_for_device(16..32);
        nic.submit_pnvm()?;
        Ok((head, blocks.len()))
    }
}

struct Nic<'a> {
    bar: &'a Mmio,
    delay: fn(Duration),
}

impl Nic<'_> {
    fn start(&self, image: &Prepared) -> Result<(), BootError> {
        self.reset()?;
        self.claim()?;
        self.write(MASK, 0);
        self.write(INT, u32::MAX); // W1C pending causes before boot.
        self.write(0x05c, 2 | 4); // Clear firmware RF-kill and command-blocked handshake bits.
        self.set(0x100, 1 << 23)?; // L1A without L0s RX
        self.set(0x240, 0xffff0000)?; // FH wait threshold
        self.set(HW_IF, 1 << 19)?; // HAP wake
        self.set(CSR_GP_CNTRL, INIT_DONE)?;
        self.wait(CSR_GP_CNTRL, CLOCK, CLOCK, 25_000)?;
        self.set(0xa8, 0x800fffff)?; // MAC shadow registers
        self.set(CSR_GP_CNTRL, ACCESS)?;
        self.delay_us(2);
        self.wait(CSR_GP_CNTRL, CLOCK | SLEEP, CLOCK, 15_000)?;
        self.check_radio()?;
        fence(Ordering::SeqCst);
        self.address(0x118, image.context.dma_addr().as_u64());
        self.address(0x120, image.loader.dma_addr().as_u64());
        self.write(0x128, image.loader.len() as u32);
        self.set(HW_IF, 1 << 1)?; // AUTO_FUNC_BOOT_ENA
        // HBUS 32-bit peripheral write to UREG_CPU_INIT_RUN + UMAC offset.
        self.write(0x444, (3 << 24) | (0xa05c44 + 0x300000));
        self.write(0x44c, 1);
        self.clear(CSR_GP_CNTRL, ACCESS)?;
        self.event(ALIVE)?;
        self.write(INT, ALIVE);
        self.write(RX_WRITE, image.rings.receive.len() as u32);
        self.event(RX)
    }

    fn send(&self, index: usize) -> Result<(), BootError> {
        self.check_radio()?;
        self.write(INT, RX);
        self.write(0x010, (1 << 30) | (3 << 16));
        fence(Ordering::SeqCst);
        self.write(0x460, index as u32 + 1); // HBUS_TARG_WRPTR, command queue zero
        Ok(())
    }

    fn submit_pnvm(&self) -> Result<(), BootError> {
        self.check_radio()?;
        self.set(CSR_GP_CNTRL, ACCESS)?;
        self.delay_us(2);
        self.wait(CSR_GP_CNTRL, CLOCK | SLEEP, CLOCK, 15_000)?;
        self.write(INT, RX);
        self.write(0x010, (1 << 30) | (3 << 16)); // FH RX causes, W1C
        fence(Ordering::SeqCst);
        // UREG_DOORBELL_TO_ISR6_PNVM in the TY UMAC peripheral window.
        self.write(0x444, (3 << 24) | (0xa05c04 + 0x300000));
        self.write(0x44c, 1 << 20);
        self.clear(CSR_GP_CNTRL, ACCESS)?;
        self.event(RX)
    }

    fn check_radio(&self) -> Result<(), BootError> {
        if self.read(CSR_GP_CNTRL)? & HW_RF_KILL_SW == 0 {
            return Err(BootError::RadioOff);
        }
        Ok(())
    }

    fn claim(&self) -> Result<(), BootError> {
        self.set(HW_IF, NIC_READY)?;
        self.wait(HW_IF, NIC_READY, NIC_READY, 50)?;
        self.set(0x088, 1 << 5) // OS alive mailbox
    }

    fn reset(&self) -> Result<(), BootError> {
        self.set(RESET, 1 << 7)?;
        self.delay_us(5000);
        Ok(())
    }

    fn stop(&self) -> Result<(), BootError> {
        self.write(MASK, 0);
        self.set(RESET, 1 << 9)?;
        self.wait(RESET, 1 << 8, 1 << 8, 1000)?;
        self.reset()?;
        self.clear(CSR_GP_CNTRL, INIT_DONE | ACCESS)?;
        self.wait(CSR_GP_CNTRL, INIT_DONE | ACCESS, 0, 1000)
    }

    fn event(&self, bit: u32) -> Result<(), BootError> {
        for _ in 0..10_000 {
            let cause = self.read(INT)?;
            if cause & ERRORS != 0 {
                break;
            }
            if cause & bit != 0 {
                return Ok(());
            }
            self.delay_us(100);
        }
        Err(BootError::Startup {
            interrupt: self.read(INT)?,
            iml: self.read(0x12c)?,
        })
    }

    fn wait(&self, offset: usize, mask: u32, expected: u32, micros: u32) -> Result<(), BootError> {
        for _ in 0..micros / 10 {
            if self.read(offset)? & mask == expected {
                return Ok(());
            }
            self.delay_us(10);
        }
        let value = self.read(offset)?;
        if value & mask == expected {
            Ok(())
        } else {
            Err(BootError::Timeout { offset, value })
        }
    }

    fn delay_us(&self, us: u64) {
        (self.delay)(Duration::from_micros(us));
    }

    fn read(&self, offset: usize) -> Result<u32, BootError> {
        let value = u32::from_le(self.bar.read(offset));
        if value == u32::MAX {
            Err(BootError::Unavailable)
        } else {
            Ok(value)
        }
    }

    fn write(&self, offset: usize, value: u32) {
        self.bar.write(offset, value.to_le());
    }

    fn address(&self, offset: usize, value: u64) {
        self.write(offset, value as u32);
        self.write(offset + 4, (value >> 32) as u32);
    }

    fn set(&self, offset: usize, mask: u32) -> Result<(), BootError> {
        self.write(offset, self.read(offset)? | mask);
        Ok(())
    }

    fn clear(&self, offset: usize, mask: u32) -> Result<(), BootError> {
        self.write(offset, self.read(offset)? & !mask);
        Ok(())
    }
}

impl Rings {
    fn wait_for<T>(
        &self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        command: u16,
        sequence: Option<u16>,
        mut parse: impl FnMut(&[u8]) -> Result<T, BootError>,
    ) -> Result<T, BootError> {
        for _ in 0..10_000 {
            let cause = nic.read(INT)?;
            if cause & ERRORS != 0 {
                return Err(BootError::Fault {
                    command,
                    interrupt: cause,
                    index: *cursor,
                });
            }
            let head = self.head();
            if head < *cursor || head > self.receive.len() {
                return Err(BootError::Notification(head));
            }
            while *cursor < head {
                let index = *cursor;
                *cursor += 1;
                let value = self.packet(index, |group, cmd, seq, data| {
                    let matches = if let Some(id) = sequence {
                        id == seq
                            && (u16::from_be_bytes([group, cmd]) == command
                                || (group == 0 && command == 0x100 + u16::from(cmd)))
                    } else {
                        group <= 1 && u16::from(cmd) == command && seq & 0x8000 != 0
                    };
                    matches.then(|| parse(data))
                })?;
                if let Some(value) = value {
                    return Ok(value);
                }
            }
            nic.delay_us(100);
        }
        Err(BootError::Command {
            command,
            index: *cursor,
        })
    }

    // The exclusive consumer has finished decoding this completion. Return
    // the page before publishing its descriptor, in batches of eight.
    fn refill(
        &mut self,
        bar: &Mmio,
        cursor: &mut usize,
        write: &mut usize,
    ) -> Result<(), BootError> {
        let slot = *cursor * 32;
        let byte = |n| {
            self.completions
                .read_cpu(slot + n)
                .ok_or(BootError::Notification(*cursor))
        };
        let id = u16::from_le_bytes([byte(4usize)?, byte(5usize)?]);
        let page = self
            .receive
            .get(usize::from(id).wrapping_sub(1))
            .ok_or(BootError::Notification(*cursor))?;
        page.prepare_for_device(0..PAGE);
        self.completions.prepare_for_device(slot..slot + 32);
        let pos = *write * 16;
        self.free.complete_for_cpu(pos..pos + 16);
        let mut desc = [0; 16];
        desc[..2].copy_from_slice(&id.to_le_bytes());
        desc[8..].copy_from_slice(&page.dma_addr().as_u64().to_le_bytes());
        for (n, b) in desc.into_iter().enumerate() {
            self.free.set_cpu(pos + n, b);
        }
        self.free.prepare_for_device(pos..pos + 16);
        *cursor = (*cursor + 1) % RX_COUNT;
        *write = (*write + 1) % RX_COUNT;
        if write.is_multiple_of(8) {
            fence(Ordering::SeqCst);
            bar.write(RX_WRITE, (*write as u32).to_le());
        }
        Ok(())
    }

    // The producer index is ring-relative. Only the consumer can advance
    // past this snapshot, after synchronizing each completion for the CPU.
    fn head(&self) -> usize {
        self.status.complete_for_cpu(0..2);
        // SAFETY: The status page is page-aligned, permanently allocated for
        // this call, and queue zero publishes a single LE16 producer index.
        // Do not create a shared slice over the hardware-updated status page.
        let raw = unsafe { self.status.as_ptr().cast::<u16>().as_ptr().read_volatile() };
        let head = usize::from(u16::from_le(raw) & 0xfff);
        fence(Ordering::SeqCst);
        self.status.prepare_for_device(0..2);
        head
    }

    fn notification<T>(
        &self,
        start: usize,
        mut decode: impl FnMut(u8, u8, u16, &[u8]) -> Option<Result<T, BootError>>,
    ) -> Result<(usize, T), BootError> {
        let head = self.head();
        if head <= start || head > self.receive.len() {
            return Err(BootError::Notification(head));
        }
        for index in start..head {
            if let Some(value) = self.packet(index, &mut decode)? {
                return Ok((index + 1, value));
            }
        }
        Err(BootError::Notification(head))
    }

    fn packet<T>(
        &self,
        index: usize,
        mut decode: impl FnMut(u8, u8, u16, &[u8]) -> Option<Result<T, BootError>>,
    ) -> Result<Option<T>, BootError> {
        self.completions
            .complete_for_cpu(index * 32..(index + 1) * 32);
        let byte = |field| {
            self.completions
                .read_cpu(index * 32 + field)
                .ok_or(BootError::Notification(index))
        };
        let id = usize::from(u16::from_le_bytes([byte(4)?, byte(5)?]));
        if id == 0 || id > self.receive.len() || byte(6)? & 1 != 0 {
            return Err(BootError::Notification(index));
        }
        let result = self.receive[id - 1].read_from_device(PAGE, |page| {
            let len = usize::from(u16::from_le_bytes([page[0], page[1]]) & 0x3fff);
            let data = page.get(8..4 + len).ok_or(BootError::Notification(index))?;
            decode(
                page[5],
                page[4],
                u16::from_le_bytes([page[6], page[7]]),
                data,
            )
            .transpose()
        })?;
        Ok(result)
    }
}
