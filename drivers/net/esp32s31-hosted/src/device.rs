//! RDIF/ax-net adapter for the ESP32-S31 ESP-Hosted shared-memory driver.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering, fence};

use rdif_eth::{
    DmaBuffer, DriverGeneric, FixedNetControl, IRxQueue, ITxQueue, NetDevice, NetDeviceInfo,
    NetDeviceParts, NetError, NetHardIrqEndpoint, NetHardIrqHandler, NetHardIrqResult,
    NetIrqSnapshot, NetIrqSourceId, NetPollGroupId, NetPollGroupParts, NetPollIrqControl,
    NetQueueId, NetQueuePairParts, NetRearmResult, QueueConfig, RxCompletion, SubmitError,
    WifiControl, WifiControlProgress, WifiOperation, WifiTransaction,
};

use crate::{
    protocol::{DOORBELL_FROM_CPU_2, IF_AP, IF_STA, PAYLOAD_HEADER_LEN},
    shm::{PushResult, ShmError, ShmTransport},
    spin::{SpinLock, SpinLockGuard},
    state::{CoreState, EspError, Mode, OpInput, Step, StepAction},
};

pub const DRIVER_NAME: &str = "esp32s31-hosted-wifi";
// Every SHM queue token consumes one 4 KiB DMA page regardless of a 2 KiB
// frame size, so keep the ring small enough for the board's SRAM budget.
const DEFAULT_QUEUE_SIZE: usize = 8;
const DEFAULT_FRAME_SIZE: usize = 2048;
const DEFAULT_CONTROL_TIMEOUT_NANOS: u64 = 30_000_000_000;
const DEFAULT_AP_READY_DELAY_NANOS: u64 = 100_000_000;

#[derive(Clone, Debug)]
pub struct EspHostedOptions {
    pub shm_base: usize,
    pub doorbell: usize,
    pub irq_source: NetIrqSourceId,
    pub frame_size: usize,
    pub monotonic_nanos: fn() -> u64,
}

impl EspHostedOptions {
    pub fn new(
        shm_base: usize,
        doorbell: usize,
        irq_source: NetIrqSourceId,
        monotonic_nanos: fn() -> u64,
    ) -> Self {
        Self {
            shm_base,
            doorbell,
            irq_source,
            frame_size: DEFAULT_FRAME_SIZE,
            monotonic_nanos,
        }
    }
}

struct IrqSignal {
    doorbell: usize,
    pending: AtomicBool,
}

impl IrqSignal {
    fn ack(&self) {
        // SAFETY: `doorbell` maps the FROM_CPU_1/2 register pair.
        unsafe {
            core::ptr::write_volatile((self.doorbell + DOORBELL_FROM_CPU_2) as *mut u32, 0);
        }
        fence(Ordering::SeqCst);
        self.pending.store(true, Ordering::Release);
    }

    fn take_pending(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }
}

struct Core {
    state: SpinLock<CoreState>,
    signal: Arc<IrqSignal>,
}

impl Core {
    fn lock(&self) -> SpinLockGuard<'_, CoreState> {
        self.state.lock()
    }

    fn mac_address(&self) -> [u8; 6] {
        self.lock().mac_address()
    }
}

/// Portable ESP32-S31 Hosted network device consumed by `ax-net`.
pub struct EspHostedDevice {
    core: Arc<Core>,
    queue_size: usize,
    frame_size: usize,
    irq_source: NetIrqSourceId,
}

impl EspHostedDevice {
    pub fn new(options: EspHostedOptions) -> Result<Self, EspError> {
        if options.frame_size < 1518 {
            return Err(EspError::InvalidConfig("invalid queue or timeout policy"));
        }
        // SAFETY: the caller maps the complete 0xd000 shared block and the
        // 8-byte FROM_CPU_1/2 register pair.
        let transport = unsafe { ShmTransport::new(options.shm_base, options.doorbell) }
            .map_err(EspError::Shm)?;
        let mut state = CoreState::new(
            transport,
            DEFAULT_CONTROL_TIMEOUT_NANOS,
            DEFAULT_AP_READY_DELAY_NANOS,
            options.frame_size,
        );
        state.poll_boot_once(options.monotonic_nanos);
        state.boot_result()?;
        if options.frame_size.saturating_add(PAYLOAD_HEADER_LEN) > state.max_frame_len() {
            return Err(EspError::InvalidConfig(
                "frame_size exceeds firmware RX buffer",
            ));
        }
        let signal = Arc::new(IrqSignal {
            doorbell: options.doorbell,
            pending: AtomicBool::new(false),
        });
        Ok(Self {
            core: Arc::new(Core {
                state: SpinLock::new(state),
                signal,
            }),
            queue_size: DEFAULT_QUEUE_SIZE,
            frame_size: options.frame_size,
            irq_source: options.irq_source,
        })
    }
}

impl DriverGeneric for EspHostedDevice {
    fn name(&self) -> &str {
        DRIVER_NAME
    }
}

impl NetDevice for EspHostedDevice {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let Self {
            core,
            queue_size,
            frame_size,
            irq_source,
        } = *self;
        let config = QueueConfig {
            dma_mask: u64::MAX,
            align: 4,
            buf_size: frame_size,
            ring_size: queue_size,
        };
        let mac = core.mac_address();
        Ok(NetDeviceParts {
            info: NetDeviceInfo::new(DRIVER_NAME, mac),
            control: Box::new(FixedNetControl::new(mac)),
            wifi_control: Some(Box::new(EspWifiControl {
                core: Arc::clone(&core),
            })),
            poll_groups: alloc::vec![NetPollGroupParts {
                id: NetPollGroupId::new(0),
                queues: NetQueuePairParts {
                    tx: Box::new(EspTxQueue {
                        core: Arc::clone(&core),
                        config,
                        completed: VecDeque::with_capacity(queue_size),
                    }),
                    rx: Box::new(EspRxQueue {
                        core: Arc::clone(&core),
                        config,
                        posted: VecDeque::with_capacity(queue_size),
                    }),
                },
                irq_control: Box::new(EspIrqControl {
                    core: Arc::clone(&core),
                }),
                owner_startup: None,
                irq_endpoints: alloc::vec![NetHardIrqEndpoint::new(
                    irq_source,
                    Box::new(EspHardIrq {
                        signal: Arc::clone(&core.signal),
                    }),
                )],
            }],
        })
    }
}

struct EspWifiControl {
    core: Arc<Core>,
}

impl EspWifiControl {
    fn map_progress(state: &CoreState, action: StepAction) -> WifiControlProgress {
        match action {
            StepAction::Complete => WifiControlProgress::Complete,
            StepAction::Wait {
                retry_at: Some(deadline_nanos),
            } => WifiControlProgress::RetryAt { deadline_nanos },
            StepAction::Wait { retry_at: None } => WifiControlProgress::WaitForInterruptUntil {
                deadline_nanos: state.active_deadline_nanos(),
            },
        }
    }

    fn map_step(state: &CoreState, step: Step) -> Result<WifiControlProgress, NetError> {
        match step {
            Step::Complete => Ok(WifiControlProgress::Complete),
            Step::Wait { retry_at } => Ok(Self::map_progress(state, StepAction::Wait { retry_at })),
            Step::Failed(error) => Err(map_error(error)),
        }
    }
}

fn map_error(error: EspError) -> NetError {
    NetError::Other(Box::new(error))
}

impl WifiControl for EspWifiControl {
    fn start(
        &mut self,
        operation: &WifiOperation,
        now_nanos: u64,
    ) -> Result<WifiControlProgress, NetError> {
        let mut state = self.core.lock();
        state.pump(32);
        let input = match operation {
            WifiOperation::Connect { ssid, pmk, entropy } => {
                let bytes = ssid.as_bytes();
                if bytes.is_empty() || bytes.len() > 32 || bytes.contains(&0) {
                    return Err(map_error(EspError::InvalidConfig(
                        "SSID must contain 1..=32 non-NUL bytes",
                    )));
                }
                if pmk.is_some() && entropy.is_none() {
                    return Err(map_error(EspError::MissingEntropy));
                }
                OpInput::Connect {
                    ssid: bytes.to_vec(),
                    pmk: pmk.as_ref().map(|pmk| *pmk.bytes()),
                    entropy: *entropy,
                }
            }
            WifiOperation::Disconnect => OpInput::Disconnect,
            WifiOperation::StartOpenAccessPoint { ssid, channel } => {
                if ssid.is_empty() || ssid.len() > 32 || ssid.contains(&0) {
                    return Err(map_error(EspError::InvalidConfig(
                        "SSID must contain 1..=32 non-NUL bytes",
                    )));
                }
                if !(1..=14).contains(channel) {
                    return Err(map_error(EspError::InvalidConfig(
                        "channel must be in 1..=14",
                    )));
                }
                OpInput::AccessPoint {
                    ssid: ssid.clone(),
                    channel: *channel,
                }
            }
        };
        let action = state.start_operation(input, now_nanos).map_err(map_error)?;
        Ok(Self::map_progress(&state, action))
    }

    fn advance(&mut self, now_nanos: u64) -> Result<WifiControlProgress, NetError> {
        let mut state = self.core.lock();
        state.pump(32);
        let step = state.step(now_nanos);
        Self::map_step(&state, step)
    }

    fn cancel(&mut self) -> Result<(), NetError> {
        let mut state = self.core.lock();
        state.clear_op();
        Ok(())
    }

    fn startup_transaction(&self) -> Option<WifiTransaction> {
        None
    }
}

struct EspHardIrq {
    signal: Arc<IrqSignal>,
}

impl NetHardIrqHandler for EspHardIrq {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        self.signal.ack();
        NetHardIrqResult::Schedule(NetIrqSnapshot::all_queue_work())
    }
}

struct EspIrqControl {
    core: Arc<Core>,
}

impl NetPollIrqControl for EspIrqControl {
    fn quiesce(&mut self) -> Result<(), NetError> {
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), NetError> {
        Ok(())
    }

    fn rearm_and_check(&mut self, _now_nanos: u64) -> Result<NetRearmResult, NetError> {
        let state = self.core.lock();
        let pending = self.core.signal.take_pending() || state.has_pending_work();
        if pending {
            Ok(NetRearmResult::WorkPending(NetIrqSnapshot::all_queue_work()))
        } else {
            Ok(NetRearmResult::Idle)
        }
    }
}

struct EspTxQueue {
    core: Arc<Core>,
    config: QueueConfig,
    completed: VecDeque<DmaBuffer>,
}

impl ITxQueue for EspTxQueue {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(0)
    }

    fn config(&self) -> QueueConfig {
        self.config
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        let len = buffer.len();
        if len == 0 || len > self.config.buf_size {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        let mut state = self.core.lock();
        state.pump(16);
        let if_type = if state.is_connected() {
            match state.link_mode() {
                Mode::Station => IF_STA,
                Mode::AccessPoint => IF_AP,
                Mode::Unknown => {
                    self.completed.push_back(buffer);
                    return Ok(());
                }
            }
        } else {
            self.completed.push_back(buffer);
            return Ok(());
        };
        let result = buffer.read_with_cpu(len, |bytes| state.push_tx_frame(if_type, bytes));
        match result {
            PushResult::Pushed { .. } => {
                if self.completed.len() >= self.config.ring_size {
                    self.completed.pop_front();
                }
                self.completed.push_back(buffer);
                Ok(())
            }
            PushResult::Full => Err(SubmitError::new(buffer, NetError::Retry)),
            PushResult::TooLarge => Err(SubmitError::new(buffer, NetError::NotSupported)),
        }
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        self.completed.pop_front()
    }
}

struct EspRxQueue {
    core: Arc<Core>,
    config: QueueConfig,
    posted: VecDeque<DmaBuffer>,
}

impl IRxQueue for EspRxQueue {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(0)
    }

    fn config(&self) -> QueueConfig {
        self.config
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if buffer.capacity() < self.config.buf_size {
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        }
        if self.posted.len() >= self.config.ring_size {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        self.posted.push_back(buffer);
        Ok(())
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        let mut state = self.core.lock();
        state.pump(32);
        if self.posted.is_empty() {
            return None;
        }
        let frame = state.take_rx_frame()?;
        let frame_len = frame.len();
        let mut buffer = self.posted.pop_front().expect("posted buffer checked");
        buffer.complete_for_cpu(buffer.capacity());
        buffer.write_with_cpu(|target| target[..frame_len].copy_from_slice(&frame));
        Some(RxCompletion {
            buffer,
            packet_len: frame_len,
        })
    }
}

impl From<ShmError> for NetError {
    fn from(value: ShmError) -> Self {
        NetError::Other(Box::new(EspError::Shm(value)))
    }
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};

    use super::*;
    use crate::{
        protocol::{
            BOOTUP_TAG_BASE_MAC_INFO, BOOTUP_TAG_CAPABILITY, BOOTUP_TAG_FIRMWARE_CHIP_ID,
            BOOTUP_TAG_FW_DATA, BOOTUP_TAG_RX_BUF_SIZE, CAPABILITY_WLAN_USB,
            ESP_INTERNAL_BOOTUP_EVENT, EXPECTED_FIRMWARE_CHIP_ID, IF_INTERNAL, PKT_EVENT, SHM_CTRL,
            SHM_HEAD_OFF, SHM_MAGIC, SHM_MAGIC_OFF, SHM_SIZE, SHM_TO_HOST_CTRL, SHM_TO_HOST_DATA,
            SHM_VERSION, SHM_VERSION_OFF, build_frame,
        },
        shm::record_len,
    };

    fn zero_clock() -> u64 {
        0
    }

    fn push_tlv(out: &mut Vec<u8>, tag: u8, value: &[u8]) {
        out.push(tag);
        out.push(value.len() as u8);
        out.extend_from_slice(value);
    }

    fn boot_shm(rx_buf_size: u32) -> Vec<u32> {
        let mut tlvs = Vec::new();
        push_tlv(
            &mut tlvs,
            BOOTUP_TAG_CAPABILITY,
            &CAPABILITY_WLAN_USB.to_le_bytes(),
        );
        push_tlv(
            &mut tlvs,
            BOOTUP_TAG_FW_DATA,
            &[b'E', b'S', b'P', 1, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        push_tlv(
            &mut tlvs,
            BOOTUP_TAG_FIRMWARE_CHIP_ID,
            &[EXPECTED_FIRMWARE_CHIP_ID],
        );
        push_tlv(
            &mut tlvs,
            BOOTUP_TAG_BASE_MAC_INFO,
            &[0x02, 0, 0, 0, 0, 1, 1],
        );
        push_tlv(
            &mut tlvs,
            BOOTUP_TAG_RX_BUF_SIZE,
            &rx_buf_size.to_le_bytes(),
        );
        let mut payload = vec![0u8; 8];
        payload[0] = ESP_INTERNAL_BOOTUP_EVENT;
        payload[4] = tlvs.len() as u8;
        payload.extend_from_slice(&tlvs);
        let frame = build_frame(IF_INTERNAL, 0, PKT_EVENT, &payload);
        let record = record_len(frame.len());

        let mut shm = vec![0u32; SHM_SIZE / 4];
        let base = shm.as_mut_ptr() as *mut u8;
        unsafe {
            let magic = SHM_MAGIC.to_le_bytes();
            let version = SHM_VERSION.to_le_bytes();
            core::ptr::copy_nonoverlapping(magic.as_ptr(), base.add(SHM_CTRL + SHM_MAGIC_OFF), 4);
            core::ptr::copy_nonoverlapping(
                version.as_ptr(),
                base.add(SHM_CTRL + SHM_VERSION_OFF),
                4,
            );
            let len = (frame.len() as u32).to_le_bytes();
            core::ptr::copy_nonoverlapping(len.as_ptr(), base.add(SHM_TO_HOST_DATA), 4);
            core::ptr::copy_nonoverlapping(
                frame.as_ptr(),
                base.add(SHM_TO_HOST_DATA + 4),
                frame.len(),
            );
            core::ptr::write_unaligned(
                base.add(SHM_TO_HOST_CTRL + SHM_HEAD_OFF) as *mut u32,
                record as u32,
            );
        }
        shm
    }

    #[test]
    fn new_rejects_frame_size_above_firmware_rx_buffer() {
        let mut shm = boot_shm(4096);
        let mut doorbell = vec![0u32; 2];
        let mut options = EspHostedOptions::new(
            shm.as_mut_ptr() as usize,
            doorbell.as_mut_ptr() as usize,
            NetIrqSourceId::new(0),
            zero_clock,
        );
        options.frame_size = 4085;
        assert!(matches!(
            EspHostedDevice::new(options),
            Err(EspError::InvalidConfig(_))
        ));

        let mut shm = boot_shm(4096);
        let mut doorbell = vec![0u32; 2];
        let mut options = EspHostedOptions::new(
            shm.as_mut_ptr() as usize,
            doorbell.as_mut_ptr() as usize,
            NetIrqSourceId::new(0),
            zero_clock,
        );
        options.frame_size = 4084;
        assert!(EspHostedDevice::new(options).is_ok());
    }
}
