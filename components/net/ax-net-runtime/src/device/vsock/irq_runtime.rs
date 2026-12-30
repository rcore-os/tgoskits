//! Fixed-owner IRQ worker for one vsock device.

use alloc::{boxed::Box, format, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use atomic_take::AtomicTake;
use ax_task::{
    sched::{CpuId, CpuSet},
    sync::irq::{IrqWaitCell, IrqWorkerWaiter},
};
use rdif_vsock::{
    VsockConnId, VsockError, VsockEvent, VsockHardIrqResult, VsockPollIrqControl, VsockRearmResult,
};

use super::{VsockDevice, VsockDeviceInput};
use crate::{
    NetError, NetResult, NetworkRuntimeError, PinnedNetIrqAction, PinnedNetIrqError,
    PinnedNetIrqOutcome, PinnedNetIrqRegistrar, PinnedNetIrqRegistration,
    command::Commands,
    vsock::connection_manager::{
        Connection, ConnectionState, VSOCK_CONN_MANAGER, VSOCK_RX_BUFFER_SIZE,
    },
};

const COMMAND_WAIT: u8 = 0;
const COMMAND_START: u8 = 1;
const COMMAND_STOP: u8 = 2;
const COMMAND_QUARANTINE: u8 = 3;

const STATUS_PENDING: u8 = 0;
const STATUS_READY: u8 = 1;
const STATUS_FAILED: u8 = 2;

const VSOCK_RX_TMPBUF_SIZE: usize = 0x1000;
const VSOCK_EVENT_BUDGET: usize = 64;
const VSOCK_PENDING_RETRY_BUDGET: usize = 16;
const VSOCK_PENDING_EVENT_CAPACITY: usize = 256;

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
    resources: AtomicTake<WorkerResources>,
    owner: ax_task::thread::ThreadId,
    control: Arc<VsockWorkerControl>,
}

struct WorkerResources {
    registration: Box<dyn PinnedNetIrqRegistration>,
    worker: ax_task::thread::ThreadHandle,
}

impl VsockIrqRuntime {
    pub(super) fn start(
        input: VsockDeviceInput,
        registrar: &dyn PinnedNetIrqRegistrar,
        owner_cpu: usize,
        topology_len: usize,
    ) -> Result<Self, VsockRuntimeError> {
        if topology_len == 0 || owner_cpu >= topology_len {
            return Err(VsockRuntimeError::InvalidTopology);
        }

        let VsockDeviceInput {
            name,
            device,
            irq,
            endpoints,
        } = input;
        let (mut hard_irq, irq_control) = endpoints.into_parts();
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

        wait_status(&control.affinity_status);
        if control.affinity_status.load(Ordering::Acquire) != STATUS_READY {
            let _ = stop_worker(&control, worker, true);
            return Err(VsockRuntimeError::WorkerAffinity(owner_cpu));
        }

        let irq_control = Arc::clone(&control);
        let action = PinnedNetIrqAction::new(move || match hard_irq.handle_irq() {
            VsockHardIrqResult::Spurious => PinnedNetIrqOutcome::Unhandled,
            VsockHardIrqResult::Handled => PinnedNetIrqOutcome::Handled,
            VsockHardIrqResult::Schedule | VsockHardIrqResult::ProbeDeferred => {
                irq_control.schedule();
                PinnedNetIrqOutcome::Wake
            }
        });
        let registration = match registrar.register(format!("{name}-vsock"), irq, owner_cpu, action)
        {
            Ok(registration) if registration.owner_cpu() == owner_cpu => registration,
            Ok(registration) => {
                let synchronized = release_registration(registration);
                let _ = stop_worker(&control, worker, synchronized);
                return Err(VsockRuntimeError::InvalidTopology);
            }
            Err(error) => {
                let _ = stop_worker(&control, worker, true);
                return Err(error.into());
            }
        };

        control.command.store(COMMAND_START, Ordering::Release);
        control.notify.notify();
        wait_status(&control.startup_status);
        if control.startup_status.load(Ordering::Acquire) != STATUS_READY {
            let synchronized = release_registration(registration);
            let _ = stop_worker(&control, worker, synchronized);
            return Err(VsockRuntimeError::WorkerStartup);
        }

        if let Err(error) = registration.enable() {
            let synchronized = release_registration(registration);
            let _ = stop_worker(&control, worker, synchronized);
            return Err(error.into());
        }

        Ok(Self {
            owner: worker.id(),
            resources: AtomicTake::new(WorkerResources {
                registration,
                worker,
            }),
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
        if let Some(WorkerResources {
            registration,
            worker,
        }) = self.resources.take()
        {
            self.control.requests.close();
            let synchronized = release_registration(registration);
            stop_worker(&self.control, worker, synchronized)?;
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

struct VsockWorkerNotification {
    event: IrqWaitCell,
}

impl VsockWorkerNotification {
    const fn new() -> Self {
        Self {
            event: IrqWaitCell::new(),
        }
    }

    fn notify(&self) {
        let _ = self.event.notify();
    }

    fn wait(&self, waiter: &IrqWorkerWaiter) {
        waiter
            .wait(&self.event)
            .unwrap_or_else(|error| panic!("vsock IRQ worker notification failed: {error}"));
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
    notify: VsockWorkerNotification,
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
            notify: VsockWorkerNotification::new(),
        }
    }

    fn schedule(&self) {
        if !self.scheduled.swap(true, Ordering::AcqRel) {
            self.notify.notify();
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
        control.notify.notify();
        release_worker_resources(worker, irq_control, &control);
        return;
    }
    control
        .affinity_status
        .store(STATUS_READY, Ordering::Release);
    control.notify.notify();

    while control.command.load(Ordering::Acquire) == COMMAND_WAIT {
        control.notify.wait(&waiter);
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
    control.notify.notify();
    if !initialized {
        wait_for_cleanup(&control, &waiter);
        release_worker_resources(worker, irq_control, &control);
        return;
    }

    loop {
        if stop_requested(&control) {
            release_worker_resources(worker, irq_control, &control);
            return;
        }
        if !control.take_scheduled() {
            control.notify.wait(&waiter);
            continue;
        }
        if let Err(error) = worker.process_irq_cycle(&mut *irq_control, &control) {
            warn!("vsock IRQ worker cycle failed: {error}");
        }
        if control.scheduled.load(Ordering::Acquire) {
            crate::yield_network_thread();
        }
    }
}

fn stop_requested(control: &VsockWorkerControl) -> bool {
    matches!(
        control.command.load(Ordering::Acquire),
        COMMAND_STOP | COMMAND_QUARANTINE
    )
}

fn wait_for_cleanup(control: &VsockWorkerControl, waiter: &IrqWorkerWaiter) {
    while !stop_requested(control) {
        control.notify.wait(waiter);
    }
}

fn release_worker_resources(
    worker: VsockEventWorker,
    mut irq_control: Box<dyn VsockPollIrqControl>,
    control: &VsockWorkerControl,
) {
    if control.command.load(Ordering::Acquire) == COMMAND_QUARANTINE {
        core::mem::forget((worker, irq_control));
        return;
    }
    if let Err(error) = irq_control.shutdown() {
        control.shutdown_failed.store(true, Ordering::Release);
        warn!("vsock IRQ control shutdown failed: {error}");
        core::mem::forget((worker, irq_control));
    }
}

fn wait_status(status: &AtomicU8) {
    while status.load(Ordering::Acquire) == STATUS_PENDING {
        crate::yield_network_thread();
    }
}

fn release_registration(registration: Box<dyn PinnedNetIrqRegistration>) -> bool {
    if registration.disable_and_synchronize().is_ok() {
        drop(registration);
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
    irq_synchronized: bool,
) -> Result<(), NetworkRuntimeError> {
    control.command.store(
        if irq_synchronized {
            COMMAND_STOP
        } else {
            COMMAND_QUARANTINE
        },
        Ordering::Release,
    );
    control.notify.notify();
    worker.join().map_err(|error| {
        warn!("failed to join vsock IRQ worker: {error}");
        NetworkRuntimeError::WorkerJoin(error)
    })?;
    if !irq_synchronized {
        return Err(NetworkRuntimeError::IrqShutdownUnconfirmed);
    }
    if control.shutdown_failed.load(Ordering::Acquire) {
        return Err(NetworkRuntimeError::DmaShutdownUnconfirmed);
    }
    Ok(())
}

/// Event worker that drains device events into the connection manager.
pub struct VsockEventWorker {
    device: VsockDevice,
    pending_events: heapless::Deque<VsockEvent, VSOCK_PENDING_EVENT_CAPACITY>,
    rx_buffer: Vec<u8>,
}

impl VsockEventWorker {
    fn new(device: VsockDevice) -> Self {
        Self {
            device,
            pending_events: heapless::Deque::new(),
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
        self.dispatch_commands(control);
        irq_control.quiesce()?;
        while !stop_requested(control) {
            if self.drain_events()? == DrainOutcome::Idle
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

    fn drain_events(&mut self) -> Result<DrainOutcome, VsockError> {
        let retry_count = self.pending_events.len().min(VSOCK_PENDING_RETRY_BUDGET);
        let mut consumed_retries = 0;
        for _ in 0..retry_count {
            let event = self
                .pending_events
                .pop_front()
                .expect("pending retry count came from queue length");
            match self.handle_event(event) {
                EventDisposition::Consumed => consumed_retries += 1,
                EventDisposition::Retry => self
                    .pending_events
                    .push_back(event)
                    .expect("a popped pending event must fit when requeued"),
            }
        }

        let mut polled_events = 0;
        while retry_count + polled_events < VSOCK_EVENT_BUDGET
            && self.pending_events.len() < VSOCK_PENDING_EVENT_CAPACITY
        {
            let event = match self.device.poll_event() {
                Ok(event) => event,
                Err(error) => {
                    info!("failed to poll vsock event: {error:?}");
                    break;
                }
            };
            let Some(event) = event else {
                break;
            };
            polled_events += 1;
            match self.handle_event(event) {
                EventDisposition::Consumed => {}
                EventDisposition::Retry => self
                    .pending_events
                    .push_back(event)
                    .expect("bounded vsock pending event queue must have capacity"),
            }
        }

        let budget_exhausted = retry_count + polled_events == VSOCK_EVENT_BUDGET;
        let retry_progress_remains = consumed_retries != 0 && !self.pending_events.is_empty();
        Ok(if budget_exhausted || retry_progress_remains {
            DrainOutcome::More
        } else {
            DrainOutcome::Idle
        })
    }

    fn handle_event(&mut self, event: VsockEvent) -> EventDisposition {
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
            VsockEvent::Received(conn_id, event_len) => {
                let Some(connection) = lookup_connection(conn_id) else {
                    info!("received data for unknown vsock connection: {conn_id:?}");
                    return EventDisposition::Consumed;
                };
                refresh_credit(&mut self.device, conn_id, &connection);
                let free_space = connection.lock().rx_buffer_free();
                if free_space == 0 {
                    return EventDisposition::Retry;
                }
                let max_read = free_space.min(event_len).min(self.rx_buffer.len());
                if max_read == 0 {
                    return EventDisposition::Consumed;
                }
                let read_len = match self.device.recv(conn_id, &mut self.rx_buffer[..max_read]) {
                    Ok(read_len) => read_len,
                    Err(VsockError::Retry) => return EventDisposition::Retry,
                    Err(error) => {
                        info!("failed to receive vsock data for {conn_id:?}: {error:?}");
                        return EventDisposition::Consumed;
                    }
                };
                let (written, buffer_used) = {
                    let mut state = connection.lock();
                    let written = state.push_rx_data(&self.rx_buffer[..read_len]);
                    (written, state.rx_buffer_used())
                };
                if written != 0 {
                    connection.wake_rx();
                }
                trace!(
                    "received {read_len} vsock bytes for {conn_id:?} (written={written}, \
                     buffer_used={buffer_used}/{VSOCK_RX_BUFFER_SIZE})"
                );
            }
            VsockEvent::Disconnected(conn_id) => {
                if let Some(connection) = lookup_connection(conn_id) {
                    {
                        let mut state = connection.lock();
                        state.set_state(ConnectionState::Closed);
                        state.set_rx_closed(true);
                        state.set_tx_closed(true);
                    }
                    connection.wake_rx();
                    connection.wake_connect();
                    connection.wake_tx();
                }
            }
            VsockEvent::Connected(conn_id) => {
                if let Some(connection) = lookup_connection(conn_id) {
                    let capacity = self.device.send_capacity(conn_id).unwrap_or_default();
                    {
                        let mut state = connection.lock();
                        if state.state() == ConnectionState::Closed {
                            return EventDisposition::Consumed;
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
            VsockEvent::Unknown => warn!("received unknown vsock event"),
        }
        EventDisposition::Consumed
    }
}

/// Test-only surface: kernel tests replay device events through the real
/// worker dispatch path without the IRQ runtime.
#[cfg(axtest)]
impl VsockEventWorker {
    /// Creates a worker over [`InertVsockDevice`].
    pub fn with_inert_device_for_test(credit: Arc<core::sync::atomic::AtomicUsize>) -> Self {
        Self::new(Box::new(InertVsockDevice(credit)))
    }

    /// Dispatches one device event through the real event path.
    pub fn handle_event_for_test(&mut self, event: VsockEvent) {
        self.handle_event(event);
    }
}

/// Event-only test device with a controllable peer window.
#[cfg(axtest)]
struct InertVsockDevice(Arc<core::sync::atomic::AtomicUsize>);

#[cfg(axtest)]
impl rdif_vsock::DriverGeneric for InertVsockDevice {
    fn name(&self) -> &str {
        "axtest-inert-vsock"
    }
}

#[cfg(axtest)]
impl rdif_vsock::Interface for InertVsockDevice {
    fn guest_cid(&self) -> u64 {
        0
    }

    fn listen(&mut self, _port: u32) -> Result<(), VsockError> {
        Ok(())
    }

    fn connect(&mut self, _id: VsockConnId) -> Result<(), VsockError> {
        Err(VsockError::NotAvailable)
    }

    fn send_capacity(&mut self, _id: VsockConnId) -> Result<usize, VsockError> {
        Ok(self.0.load(Ordering::Acquire))
    }

    fn send(&mut self, _id: VsockConnId, _buf: &[u8]) -> Result<usize, VsockError> {
        Ok(0)
    }

    fn recv(&mut self, _id: VsockConnId, _buf: &mut [u8]) -> Result<usize, VsockError> {
        Ok(0)
    }

    fn recv_avail(&mut self, _id: VsockConnId) -> Result<usize, VsockError> {
        Ok(0)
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EventDisposition {
    Consumed,
    Retry,
}

fn lookup_connection(connection_id: VsockConnId) -> Option<Arc<Connection>> {
    VSOCK_CONN_MANAGER.lock().get_connection(connection_id)
}

pub(super) fn refresh_credit(device: &mut VsockDevice, id: VsockConnId, connection: &Connection) {
    let capacity = device.send_capacity(id).unwrap_or_default();
    let became_writable = connection.lock().set_send_capacity(capacity);
    if became_writable {
        connection.wake_tx();
    }
}
