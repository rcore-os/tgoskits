//! Fixed-owner IRQ worker for one vsock device.

use alloc::{
    boxed::Box,
    collections::VecDeque,
    format,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use atomic_take::AtomicTake;
use ax_task::{
    sched::{CpuId, CpuSet},
    sync::irq::{IrqWaitCell, IrqWorkerWaiter},
};
use rdif_vsock::{
    VsockConnId, VsockError, VsockEvent, VsockHardIrqResult, VsockPollIrqControl, VsockRearmResult,
};

use super::VsockDevice;
use crate::{
    NetError, NetResult, NetworkRuntimeError, PinnedNetIrqAction, PinnedNetIrqError,
    PinnedNetIrqOutcome, PinnedNetIrqRegistrar, PinnedNetIrqRegistration,
    command::Commands,
    vsock::connection_manager::{Connection, ConnectionState, VSOCK_CONN_MANAGER},
};

const COMMAND_WAIT: u8 = 0;
const COMMAND_START: u8 = 1;
const COMMAND_STOP: u8 = 2;

const STATUS_PENDING: u8 = 0;
const STATUS_READY: u8 = 1;
const STATUS_FAILED: u8 = 2;

const VSOCK_RX_TMPBUF_SIZE: usize = 0x1000;
const VSOCK_EVENT_BUDGET: usize = 64;
const VSOCK_PENDING_RETRY_BUDGET: usize = 16;

/// Vsock IRQ runtime initialization or lifecycle error.
#[derive(Debug, thiserror::Error)]
pub enum VsockRuntimeError {
    #[error("vsock device or IRQ topology is invalid")]
    InvalidTopology,
    #[error("vsock IRQ worker could not be pinned to CPU {0}")]
    WorkerAffinity(usize),
    #[error("vsock IRQ worker for CPU {cpu} could not be spawned: {source}")]
    WorkerSpawn {
        cpu: usize,
        #[source]
        source: ax_task::thread::TaskError,
    },
    #[error("vsock IRQ worker initialization failed")]
    WorkerStartup,
    #[error("vsock IRQ registration failed: {0}")]
    IrqRegistration(#[from] PinnedNetIrqError),
}

/// Live device, IRQ registration, and fixed worker ownership.
pub(super) struct VsockIrqRuntime {
    resources: AtomicTake<ax_task::thread::ThreadHandle>,
    owner: ax_task::thread::ThreadId,
    control: Arc<VsockWorkerControl>,
}

impl VsockIrqRuntime {
    pub(super) fn start(
        device: VsockDevice,
        irq: irq_framework::IrqId,
        endpoints: rdif_vsock::VsockIrqEndpoints,
        registrar: &dyn PinnedNetIrqRegistrar,
        owner_cpu: usize,
        topology_len: usize,
    ) -> Result<Self, VsockRuntimeError> {
        if topology_len == 0 || owner_cpu >= topology_len {
            return Err(VsockRuntimeError::InvalidTopology);
        }

        let name = format!("{}-vsock", device.name());
        let rdif_vsock::VsockIrqEndpoints {
            mut hard_irq,
            control: irq_control,
        } = endpoints;
        let control = Arc::new(VsockWorkerControl::new(owner_cpu));

        let mut affinity = CpuSet::empty(topology_len);
        if !affinity.insert(CpuId::new(owner_cpu as u32)) {
            return Err(VsockRuntimeError::InvalidTopology);
        }
        let worker_control = Arc::clone(&control);
        let worker = ax_task::thread::ThreadBuilder::new(format!("vsock-irq-cpu{owner_cpu}"))
            .affinity(affinity)
            .spawn(move || vsock_worker_main(device, irq_control, worker_control))
            .map_err(|source| VsockRuntimeError::WorkerSpawn {
                cpu: owner_cpu,
                source,
            })?;

        control
            .status
            .wait_until(|| control.affinity_status.load(Ordering::Acquire) != STATUS_PENDING);
        if control.affinity_status.load(Ordering::Acquire) != STATUS_READY {
            let _ = stop_worker(&control, worker);
            return Err(VsockRuntimeError::WorkerAffinity(owner_cpu));
        }

        let irq_control = Arc::clone(&control);
        let action = PinnedNetIrqAction::new(move || match hard_irq() {
            VsockHardIrqResult::Spurious => PinnedNetIrqOutcome::Unhandled,
            VsockHardIrqResult::Handled => PinnedNetIrqOutcome::Handled,
            VsockHardIrqResult::Schedule | VsockHardIrqResult::ProbeDeferred => {
                irq_control.schedule();
                PinnedNetIrqOutcome::Wake
            }
        });
        let registration = match registrar.register(name, irq, owner_cpu, action) {
            Ok(registration) => registration,
            Err(error) => {
                let _ = stop_worker(&control, worker);
                return Err(error.into());
            }
        };

        let enabled = if registration.owner_cpu() == owner_cpu {
            registration.enable().map_err(VsockRuntimeError::from)
        } else {
            Err(VsockRuntimeError::InvalidTopology)
        };
        control
            .registration
            .call_once(|| AtomicTake::new(registration));
        if let Err(error) = enabled {
            let _ = stop_worker(&control, worker);
            return Err(error);
        }
        control.command.store(COMMAND_START, Ordering::Release);
        let _ = control.notify.notify();
        control
            .status
            .wait_until(|| control.startup_status.load(Ordering::Acquire) != STATUS_PENDING);
        if control.startup_status.load(Ordering::Acquire) != STATUS_READY {
            let _ = stop_worker(&control, worker);
            return Err(VsockRuntimeError::WorkerStartup);
        }

        Ok(Self {
            owner: worker.id(),
            resources: AtomicTake::new(worker),
            control,
        })
    }

    pub(super) fn submit<R: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut VsockDevice) -> NetResult<R> + Send + 'static,
    ) -> NetResult<R> {
        // A readiness callback may run inline on this worker.
        if ax_task::thread::current::current_thread_id().map_err(|_| NetError::BadState)?
            == self.owner
        {
            return Err(NetError::BadState);
        }
        self.control
            .requests
            .submit(operation, || self.request_task_work())
    }

    pub(super) fn shutdown(&self) -> Result<(), NetworkRuntimeError> {
        if let Some(worker) = self.resources.take() {
            stop_worker(&self.control, worker)?;
        }
        Ok(())
    }

    pub(super) fn request_task_work(&self) {
        self.control.schedule();
    }
}

impl Drop for VsockIrqRuntime {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            warn!("failed to stop vsock worker: {error}");
        }
    }
}

struct VsockWorkerControl {
    owner_cpu: usize,
    command: AtomicU8,
    affinity_status: AtomicU8,
    startup_status: AtomicU8,
    requests: Commands<VsockDevice>,
    shutdown_failed: AtomicBool,
    scheduled: AtomicBool,
    notify: IrqWaitCell,
    status: ax_task::sync::WaitQueue,
    registration: ax_lazyinit::OnceLock<AtomicTake<Box<dyn PinnedNetIrqRegistration>>>,
    irq_failed: AtomicBool,
}

impl VsockWorkerControl {
    fn new(owner_cpu: usize) -> Self {
        Self {
            owner_cpu,
            command: AtomicU8::new(COMMAND_WAIT),
            affinity_status: AtomicU8::new(STATUS_PENDING),
            startup_status: AtomicU8::new(STATUS_PENDING),
            requests: Commands::new(),
            shutdown_failed: AtomicBool::new(false),
            scheduled: AtomicBool::new(false),
            notify: IrqWaitCell::new(),
            status: ax_task::sync::WaitQueue::new(),
            registration: ax_lazyinit::OnceLock::new(),
            irq_failed: AtomicBool::new(false),
        }
    }

    fn schedule(&self) {
        if !self.scheduled.swap(true, Ordering::AcqRel) {
            let _ = self.notify.notify();
        }
    }

    fn take_scheduled(&self) -> bool {
        self.scheduled.swap(false, Ordering::AcqRel)
    }
}

fn vsock_worker_main(
    device: VsockDevice,
    mut irq_control: Box<dyn VsockPollIrqControl>,
    control: Arc<VsockWorkerControl>,
) {
    let mut worker = VsockEventWorker::new(device);
    let current = ax_task::thread::current::current_thread_handle()
        .unwrap_or_else(|error| panic!("vsock IRQ worker has no scheduler thread: {error}"));
    let waiter = IrqWorkerWaiter::new(current.wake_handle());
    if ax_percpu::this_cpu_id() != control.owner_cpu {
        control
            .affinity_status
            .store(STATUS_FAILED, Ordering::Release);
        control.status.notify_all();
        release_worker_resources(worker, irq_control, &control);
        return;
    }
    control
        .affinity_status
        .store(STATUS_READY, Ordering::Release);
    control.status.notify_all();

    while control.command.load(Ordering::Acquire) == COMMAND_WAIT {
        waiter.wait(&control.notify).expect("vsock IRQ worker wait");
    }
    if stop_requested(&control) {
        release_worker_resources(worker, irq_control, &control);
        return;
    }

    let initialized = worker
        .process_irq_cycle(&mut *irq_control, &control)
        .is_ok();
    control.startup_status.store(
        if initialized {
            STATUS_READY
        } else {
            STATUS_FAILED
        },
        Ordering::Release,
    );
    control.status.notify_all();
    if !initialized {
        control.shutdown_failed.store(true, Ordering::Release);
        release_worker_resources(worker, irq_control, &control);
        return;
    }

    loop {
        if stop_requested(&control) {
            release_worker_resources(worker, irq_control, &control);
            return;
        }
        if !control.take_scheduled() {
            waiter.wait(&control.notify).expect("vsock IRQ worker wait");
            continue;
        }
        if let Err(error) = worker.process_irq_cycle(&mut *irq_control, &control) {
            warn!("vsock IRQ worker cycle failed: {error}");
            control.shutdown_failed.store(true, Ordering::Release);
            release_worker_resources(worker, irq_control, &control);
            return;
        }
        if control.scheduled.load(Ordering::Acquire) {
            crate::yield_network_thread();
        }
    }
}

fn stop_requested(control: &VsockWorkerControl) -> bool {
    control.command.load(Ordering::Acquire) == COMMAND_STOP
}

fn release_worker_resources(
    worker: VsockEventWorker,
    mut irq_control: Box<dyn VsockPollIrqControl>,
    control: &VsockWorkerControl,
) {
    control.requests.close();
    let masked = irq_control.mask().is_ok();
    let registration = control.registration.get().and_then(AtomicTake::take);
    let released = registration.is_none_or(|lease| release_registration(lease, masked));
    if !masked || !released {
        control.irq_failed.store(true, Ordering::Release);
        warn!("retaining vsock device after IRQ shutdown failure");
        core::mem::forget((worker, irq_control));
        return;
    }
    // A failed data operation does not establish a DMA fence. Even then the
    // owner must request reset and observe its completion.
    loop {
        match irq_control.shutdown() {
            Ok(()) => return,
            Err(VsockError::Retry) => crate::yield_network_thread(),
            Err(error) => {
                control.shutdown_failed.store(true, Ordering::Release);
                warn!("vsock IRQ control shutdown failed: {error}");
                core::mem::forget((worker, irq_control));
                return;
            }
        }
    }
}

fn release_registration(registration: Box<dyn PinnedNetIrqRegistration>, masked: bool) -> bool {
    if registration.disable_and_synchronize().is_ok() && masked {
        if let Err(error) = registration.unregister() {
            warn!("vsock IRQ release deferred: {error}");
            return false;
        }
        true
    } else {
        warn!("quarantining vsock IRQ registration after synchronization failure");
        core::mem::forget(registration);
        false
    }
}

fn stop_worker(
    control: &VsockWorkerControl,
    worker: ax_task::thread::ThreadHandle,
) -> Result<(), NetworkRuntimeError> {
    control.requests.close();
    control.command.store(COMMAND_STOP, Ordering::Release);
    let _ = control.notify.notify();
    worker.join().map_err(|error| {
        warn!("failed to join vsock IRQ worker: {error}");
        NetworkRuntimeError::WorkerJoin(error)
    })?;
    if control.irq_failed.load(Ordering::Acquire) {
        return Err(NetworkRuntimeError::IrqShutdownUnconfirmed);
    }
    if control.shutdown_failed.load(Ordering::Acquire) {
        return Err(NetworkRuntimeError::DmaShutdownUnconfirmed);
    }
    Ok(())
}

// Exactly one pending read per stream. A weak handle prevents stale work
// from holding a retired socket alive or reading a reused connection ID.
struct PendingRx {
    id: VsockConnId,
    connection: Weak<Connection>,
    eof: bool,
}

/// Event worker that drains device events into the connection manager.
pub struct VsockEventWorker {
    device: VsockDevice,
    pending: VecDeque<PendingRx>,
    remaining: usize,
    rx_buffer: Vec<u8>,
}

impl VsockEventWorker {
    fn new(device: VsockDevice) -> Self {
        Self {
            device,
            pending: VecDeque::new(),
            remaining: 0,
            rx_buffer: vec![0; VSOCK_RX_TMPBUF_SIZE],
        }
    }

    fn process_irq_cycle(
        &mut self,
        irq_control: &mut dyn VsockPollIrqControl,
        control: &VsockWorkerControl,
    ) -> Result<(), VsockError> {
        // Service both sources once per round, even if the device never
        // becomes idle. Schedule the next batch before fallible IRQ work.
        irq_control.quiesce()?;
        self.dispatch_commands(control);
        self.remaining = self.pending.len();
        while !stop_requested(control) {
            if self.drain_events() == DrainOutcome::Idle
                && irq_control.rearm_and_check()? == VsockRearmResult::Idle
            {
                break;
            }
            crate::yield_network_thread();
            self.dispatch_commands(control);
        }
        Ok(())
    }

    fn dispatch_commands(&mut self, control: &VsockWorkerControl) {
        if control
            .requests
            .dispatch(&mut self.device, VSOCK_EVENT_BUDGET)
        {
            control.schedule();
        }
    }

    fn drain_events(&mut self) -> DrainOutcome {
        let mut polled = 0;
        while polled < VSOCK_EVENT_BUDGET {
            let event = match self.device.poll_event() {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(error) => {
                    warn!("failed to poll vsock event: {error}");
                    break;
                }
            };
            polled += 1;
            self.handle_event(event);
        }
        self.drain_rx();
        if polled == VSOCK_EVENT_BUDGET || self.remaining != 0 {
            DrainOutcome::More
        } else {
            DrainOutcome::Idle
        }
    }

    fn queue_rx(&mut self, id: VsockConnId, connection: &Arc<Connection>, eof: bool) {
        let connection = Arc::downgrade(connection);
        if let Some(pending) = self
            .pending
            .iter_mut()
            .find(|p| p.connection.ptr_eq(&connection))
        {
            pending.eof |= eof;
        } else {
            self.pending.push_back(PendingRx {
                id,
                connection,
                eof,
            });
        }
        self.remaining = self.pending.len();
    }

    // One pass over blocked streams per notification. A successful read
    // starts another pass, since a single event can cover many chunks.
    fn drain_rx(&mut self) {
        for _ in 0..VSOCK_PENDING_RETRY_BUDGET {
            if self.remaining == 0 {
                break;
            }
            self.remaining -= 1;
            let pending = self
                .pending
                .pop_front()
                .expect("pending pass is bounded by queue length");
            let id = pending.id;
            let Some(connection) =
                lookup_connection(id).filter(|c| pending.connection.ptr_eq(&Arc::downgrade(c)))
            else {
                continue;
            };
            let free = {
                let state = connection.lock();
                if state.rx_closed() {
                    continue;
                }
                state.rx_buffer_free()
            };
            // Received is a readiness hint. Only the device knows how much
            // data remains after coalesced notifications and short reads.
            let available = match self.device.recv_avail(id) {
                Ok(n) => n,
                Err(VsockError::Retry) => {
                    self.pending.push_back(pending);
                    continue;
                }
                Err(VsockError::NotConnected) if pending.eof => 0,
                Err(error) => {
                    warn!("vsock receive availability failed for {id:?}: {error}");
                    connection.lock().set_rx_closed(true);
                    connection.wake_rx();
                    continue;
                }
            };
            if available == 0 {
                if pending.eof {
                    connection.lock().set_rx_closed(true);
                    connection.wake_rx();
                }
                continue;
            }
            let limit = free.min(available).min(self.rx_buffer.len());
            if limit == 0 {
                self.pending.push_back(pending);
                continue;
            }
            let n = match self.device.recv(id, &mut self.rx_buffer[..limit]) {
                Ok(0) | Err(VsockError::Retry) => {
                    self.pending.push_back(pending);
                    continue;
                }
                Ok(n) => n,
                Err(error) => {
                    warn!("vsock receive failed for {id:?}: {error}");
                    connection.lock().set_rx_closed(true);
                    connection.wake_rx();
                    continue;
                }
            };
            {
                let mut state = connection.lock();
                if state.rx_closed() {
                    continue;
                }
                state.push_rx_data(&self.rx_buffer[..n]);
                if pending.eof && n == available {
                    state.set_rx_closed(true);
                }
            }
            connection.wake_rx();
            if n < available {
                self.pending.push_back(pending);
                self.remaining = self.pending.len();
            }
        }
    }

    fn handle_event(&mut self, event: VsockEvent) {
        debug!("handling vsock event: {event:?}");
        match event {
            VsockEvent::ConnectionRequest(conn_id) => {
                // Bind the request first: a match scrutinee guard lives until
                // the end of the statement, and `publish` (and its rollback)
                // re-acquire the same manager lock.
                let capacity = self.device.send_capacity(conn_id).unwrap_or_default();
                let request = VSOCK_CONN_MANAGER
                    .lock()
                    .on_connection_request(conn_id, capacity);
                match request {
                    Ok(Some(incoming)) => incoming.publish(),
                    Ok(None) => {}
                    Err(error) => {
                        info!("rejecting vsock connection request {conn_id:?}: {error}");
                        let _ = self.device.abort(conn_id);
                    }
                }
            }
            VsockEvent::Received(id, _) => {
                if let Some(connection) = lookup_connection(id) {
                    refresh_credit(&mut self.device, id, &connection);
                    self.queue_rx(id, &connection, false);
                }
            }
            VsockEvent::Shutdown {
                connection: id,
                receive,
                send,
            } => {
                if let Some(connection) = lookup_connection(id) {
                    if receive {
                        connection.lock().set_tx_closed(true);
                        connection.wake_tx();
                    }
                    if send {
                        self.queue_rx(id, &connection, true);
                    }
                }
            }
            VsockEvent::ConnectReset(id) => fail_connect(id, NetError::ConnectionReset),
            VsockEvent::ConnectProtocolError(id) => fail_connect(id, NetError::ProtocolError),
            VsockEvent::Disconnected(id) => {
                if let Some(connection) = lookup_connection(id) {
                    {
                        let mut state = connection.lock();
                        state.set_state(ConnectionState::Closed);
                        state.set_tx_closed(true);
                    }
                    self.queue_rx(id, &connection, true);
                    connection.wake_tx();
                }
            }
            VsockEvent::Connected(conn_id) => {
                if let Some(connection) = lookup_connection(conn_id) {
                    let capacity = self.device.send_capacity(conn_id).unwrap_or_default();
                    {
                        let mut state = connection.lock();
                        if state.state() == ConnectionState::Closed {
                            return;
                        }
                        state.set_state(ConnectionState::Connected);
                        state.set_send_capacity(capacity);
                    }
                    connection.wake_connect();
                    if capacity != 0 {
                        connection.wake_tx();
                    }
                }
            }
            VsockEvent::CreditUpdate(conn_id) => {
                if let Some(connection) = lookup_connection(conn_id) {
                    refresh_credit(&mut self.device, conn_id, &connection);
                }
            }
            VsockEvent::Consumed => {}
            VsockEvent::Unknown => warn!("received unknown vsock event"),
        }
    }
}

/// Test-only surface: kernel tests replay device events through the real
/// worker dispatch path without the IRQ runtime.
#[cfg(axtest)]
impl VsockEventWorker {
    /// Creates an event worker with a controlled receive stream and peer window.
    pub fn with_device_for_test(credit: Arc<core::sync::atomic::AtomicUsize>, rx: Vec<u8>) -> Self {
        Self::new(Box::new(TestDevice {
            credit,
            rx: rx.into(),
        }))
    }

    /// Dispatches one device event through the real event path.
    pub fn handle_event_for_test(&mut self, event: VsockEvent) {
        self.handle_event(event);
        self.resume_for_test();
    }

    /// Performs the same bounded passes triggered by a consuming socket read.
    pub fn resume_for_test(&mut self) {
        self.remaining = self.pending.len();
        while self.remaining != 0 {
            self.drain_rx();
        }
    }
}

/// Event-only test device with a controllable peer window.
#[cfg(axtest)]
struct TestDevice {
    credit: Arc<core::sync::atomic::AtomicUsize>,
    rx: VecDeque<u8>,
}

#[cfg(axtest)]
impl rdif_vsock::DriverGeneric for TestDevice {
    fn name(&self) -> &str {
        "axtest-inert-vsock"
    }
}

#[cfg(axtest)]
impl rdif_vsock::Interface for TestDevice {
    fn guest_cid(&self) -> u64 {
        0
    }

    fn listen(&mut self, _port: u32) -> Result<(), VsockError> {
        Ok(())
    }

    fn unlisten(&mut self, _port: u32) {}

    fn connect(&mut self, _id: VsockConnId) -> Result<(), VsockError> {
        Err(VsockError::NotAvailable)
    }

    fn send_capacity(&mut self, _id: VsockConnId) -> Result<usize, VsockError> {
        Ok(self.credit.load(Ordering::Acquire))
    }

    fn send(&mut self, _id: VsockConnId, _buf: &[u8]) -> Result<usize, VsockError> {
        Ok(0)
    }

    fn recv(&mut self, _id: VsockConnId, buf: &mut [u8]) -> Result<usize, VsockError> {
        let n = self.rx.len().min(buf.len());
        for (out, byte) in buf.iter_mut().zip(self.rx.drain(..n)) {
            *out = byte;
        }
        Ok(n)
    }

    fn recv_avail(&mut self, _id: VsockConnId) -> Result<usize, VsockError> {
        Ok(self.rx.len())
    }

    fn disconnect(&mut self, _id: VsockConnId) -> Result<(), VsockError> {
        Err(VsockError::NotAvailable)
    }

    fn abort(&mut self, _id: VsockConnId) -> Result<(), VsockError> {
        Err(VsockError::NotAvailable)
    }

    fn poll_event(&mut self) -> Result<Option<VsockEvent>, VsockError> {
        Ok(None)
    }

    fn take_irq_endpoints(&mut self) -> Result<rdif_vsock::VsockIrqEndpoints, VsockError> {
        Err(VsockError::NotAvailable)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DrainOutcome {
    Idle,
    More,
}

fn fail_connect(id: VsockConnId, error: NetError) {
    if let Some(connection) = lookup_connection(id) {
        {
            let mut state = connection.lock();
            if state.state() != ConnectionState::Connecting {
                return;
            }
            state.fail_connect(error);
        }
        connection.wake_connect();
    }
}

fn lookup_connection(connection_id: VsockConnId) -> Option<Arc<Connection>> {
    VSOCK_CONN_MANAGER.lock().get_connection(connection_id)
}

fn refresh_credit(device: &mut VsockDevice, id: VsockConnId, connection: &Connection) {
    let capacity = device.send_capacity(id).unwrap_or_default();
    let became_writable = connection.lock().set_send_capacity(capacity);
    if became_writable {
        connection.wake_tx();
    }
}
