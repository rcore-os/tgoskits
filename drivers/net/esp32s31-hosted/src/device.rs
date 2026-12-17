//! RDIF/ax-net adapter for the ESP32-S31 ESP-Hosted shared-memory driver.

use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering, fence};

use rdif_eth::{
    DmaBuffer, DriverGeneric, IRxQueue, ITxQueue, NetControlEndpoint, NetDevice, NetDeviceInfo,
    NetDeviceParts, NetError, NetHardIrqEndpoint, NetHardIrqHandler, NetHardIrqResult,
    NetIrqSnapshot, NetIrqSourceId, NetPollGroupId, NetPollGroupParts, NetPollIrqControl,
    NetQueueId, NetQueuePairParts, NetRearmResult, NetRxMode, QueueConfig, RxCompletion,
    SubmitError, WifiControl, WifiControlProgress, WifiOperation, WifiTransaction,
};

use crate::{
    protocol::{DOORBELL_FROM_CPU_2, IF_AP, IF_STA, PKT_DATA},
    shm::{PushResult, ShmError, ShmTransport},
    spin::{SpinLock, SpinLockGuard},
    state::{CoreState, EspError, OpInput, Step, StepAction},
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
    pub startup_transaction: Option<WifiTransaction>,
    pub queue_size: usize,
    pub frame_size: usize,
    pub control_timeout_nanos: u64,
    pub ap_ready_delay_nanos: u64,
}

impl EspHostedOptions {
    pub fn new(shm_base: usize, doorbell: usize, irq_source: NetIrqSourceId) -> Self {
        Self {
            shm_base,
            doorbell,
            irq_source,
            startup_transaction: None,
            queue_size: DEFAULT_QUEUE_SIZE,
            frame_size: DEFAULT_FRAME_SIZE,
            control_timeout_nanos: DEFAULT_CONTROL_TIMEOUT_NANOS,
            ap_ready_delay_nanos: DEFAULT_AP_READY_DELAY_NANOS,
        }
    }

    pub fn with_startup_transaction(mut self, transaction: Option<WifiTransaction>) -> Self {
        self.startup_transaction = transaction;
        self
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

pub struct Core {
    state: SpinLock<CoreState>,
    signal: Arc<IrqSignal>,
}

impl Core {
    fn lock(&self) -> SpinLockGuard<'_, CoreState> {
        self.state.lock()
    }

    pub fn mac_address(&self) -> [u8; 6] {
        self.lock().mac_address()
    }

    pub fn state_snapshot(&self) -> (bool, bool, alloc::string::String) {
        let state = self.lock();
        (
            state.connected,
            state.started,
            state
                .last_error
                .clone()
                .unwrap_or_else(|| String::from("none")),
        )
    }
}

/// Portable ESP32-S31 Hosted network device consumed by `ax-net`.
pub struct EspHostedDevice {
    core: Arc<Core>,
    startup_transaction: Option<WifiTransaction>,
    queue_size: usize,
    frame_size: usize,
    irq_source: NetIrqSourceId,
}

impl EspHostedDevice {
    pub fn new(options: EspHostedOptions) -> Result<Self, EspError> {
        if options.queue_size < 2 || options.frame_size < 1518 || options.control_timeout_nanos == 0
        {
            return Err(EspError::InvalidConfig("invalid queue or timeout policy"));
        }
        // SAFETY: the caller maps the complete 0xd000 shared block and the
        // 8-byte FROM_CPU_1/2 register pair.
        let transport = unsafe { ShmTransport::new(options.shm_base, options.doorbell) }
            .map_err(EspError::Shm)?;
        let mut state = CoreState::new(
            transport,
            options.control_timeout_nanos,
            options.ap_ready_delay_nanos,
        );
        state.poll_boot_once();
        state.boot_result()?;
        let signal = Arc::new(IrqSignal {
            doorbell: options.doorbell,
            pending: AtomicBool::new(false),
        });
        Ok(Self {
            core: Arc::new(Core {
                state: SpinLock::new(state),
                signal,
            }),
            startup_transaction: options.startup_transaction,
            queue_size: options.queue_size,
            frame_size: options.frame_size,
            irq_source: options.irq_source,
        })
    }

    pub fn core(&self) -> Arc<Core> {
        Arc::clone(&self.core)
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
            startup_transaction,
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
            control: Box::new(EspNetControl {
                core: Arc::clone(&core),
            }),
            wifi_control: Some(Box::new(EspWifiControl {
                core: Arc::clone(&core),
                startup_transaction,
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

struct EspNetControl {
    core: Arc<Core>,
}

impl NetControlEndpoint for EspNetControl {
    fn mac_address(&mut self) -> Result<[u8; 6], NetError> {
        Ok(self.core.mac_address())
    }

    fn set_rx_mode(&mut self, mode: NetRxMode) -> Result<(), NetError> {
        match mode {
            NetRxMode::Normal => Ok(()),
            NetRxMode::AllUnicast | NetRxMode::Promiscuous => Err(NetError::NotSupported),
        }
    }
}

struct EspWifiControl {
    core: Arc<Core>,
    startup_transaction: Option<WifiTransaction>,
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
        self.startup_transaction.clone()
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
        let pending = self.core.signal.take_pending()
            || state.transport.has_incoming()
            || !state.control_tx.is_empty();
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
        let if_type = if state.connected {
            match state.mode {
                crate::state::Mode::Station => IF_STA,
                crate::state::Mode::AccessPoint => IF_AP,
                crate::state::Mode::Unknown => {
                    self.completed.push_back(buffer);
                    return Ok(());
                }
            }
        } else {
            self.completed.push_back(buffer);
            return Ok(());
        };
        let result = buffer.read_with_cpu(len, |bytes| {
            let frame = crate::protocol::build_frame(if_type, 0, PKT_DATA, bytes);
            state.transport.push_frame(&frame)
        });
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
        loop {
            let frame_len = state.rx_data.front()?.len();
            if frame_len < 14 || frame_len > self.config.buf_size {
                state.rx_data.pop_front();
                continue;
            }
            let mut buffer = self.posted.pop_front()?;
            let frame = state.rx_data.pop_front().expect("front existed");
            buffer.complete_for_cpu(buffer.capacity());
            buffer.write_with_cpu(|target| target[..frame_len].copy_from_slice(&frame));
            return Some(RxCompletion {
                buffer,
                packet_len: frame_len,
            });
        }
    }
}

impl From<ShmError> for NetError {
    fn from(value: ShmError) -> Self {
        NetError::Other(Box::new(EspError::Shm(value)))
    }
}
