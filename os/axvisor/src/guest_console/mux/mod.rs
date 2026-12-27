//! Host-console multiplexing for mandatory guest virtual serial devices.

use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};

use anyhow::{Result, bail};
use ax_std::os::arceos::{modules::ax_runtime::RuntimeResult, sync::RawSpinLock};
use axvm::{PollableDeviceOps, SerialBackend, SerialBackendFactory, VMId, VmStatus};
use core::{
    ops::Bound::{Excluded, Unbounded},
    sync::atomic::{AtomicBool, Ordering},
};
use log::warn;
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};

use super::host::{notify_serial_worker, submit_host_bytes};

use axvisor::console_mux::{GuestOutputMux, HostLogBacklog};

const CTRL_X: u8 = 0x18;
const INPUT_QUEUE_CAPACITY: usize = 4096;
const OUTPUT_QUEUE_CAPACITY: usize = 4096;
const SERIAL_BATCH: usize = 128;

static GUEST_CONSOLE_MUX: LazyLock<GuestConsoleMux> = LazyLock::new(GuestConsoleMux::new);

/// Result of routing one byte read from the host console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleInputEvent {
    /// The byte belongs to the Axvisor shell.
    ShellByte(u8),
    /// Two bytes belong to the Axvisor shell in the given order.
    ShellSequence(u8, u8),
    /// The byte was consumed by the attached guest or a shortcut prefix.
    Consumed,
    /// A shortcut attached the named guest.
    Attached(VMId),
    /// A shortcut returned from the named guest to the shell.
    Detached(VMId),
    /// No running guest is available for attachment.
    NoRunningGuest,
}

/// Result of opening a guest console from the management shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleAttachment {
    /// The running guest now owns interactive console input and output.
    Interactive,
    /// A stopped guest's buffered output was replayed without taking console input.
    Replayed,
}

#[derive(Debug)]
struct RoutedInput {
    event: ConsoleInputEvent,
    wake_vm: Option<VMId>,
    host_output: Vec<u8>,
    input_overflow: Option<VMId>,
}

/// Application-owned host console multiplexer.
///
/// The multiplexer is the only reader of the physical host console. Each VM
/// gets a [`SerialBackend`] backed by its own bounded RX queue. Guest output is
/// serialized here before it reaches the host UART.
#[derive(Debug)]
pub struct GuestConsoleMux {
    core: Arc<ConsoleCore>,
}

#[derive(Debug)]
struct ConsoleCore {
    /// Console control and the output worker own formatting and routing.
    state: Mutex<ConsoleState>,
    /// Serializes host writes with backend replacement and invalidation.
    ///
    /// Code that needs both locks must acquire `output_lock` before `state`.
    /// UART producers only use their individual transport.
    output_lock: Mutex<()>,
}

#[derive(Debug, Default)]
struct ConsoleState {
    guests: BTreeMap<VMId, GuestState>,
    running: BTreeSet<VMId>,
    output_active: BTreeMap<VMId, BackendGeneration>,
    attached: Option<VMId>,
    last_attached: Option<VMId>,
    shortcut_prefix_pending: bool,
    output: GuestOutputMux,
    host_logs: HostLogBacklog,
    next_backend_generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BackendGeneration(u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct GuestBackendIdentity {
    vm_id: VMId,
    generation: BackendGeneration,
}

#[derive(Debug, Default)]
struct GuestState {
    /// Stable identity of this VM incarnation, retained after output closes.
    backend_identity: Option<BackendGeneration>,
    /// Generation currently admitted for guest input and output.
    backend_generation: Option<BackendGeneration>,
    transport: Arc<GuestSerialTransport>,
    input_overflow_reported: bool,
}

impl GuestState {
    fn invalidate_backend(&mut self) {
        self.backend_generation = None;
        let mut queues = self.transport.queues.lock_irqsave();
        queues.alive = false;
        queues.rx.clear();
        self.input_overflow_reported = false;
    }

    fn invalidate_backend_generation(&mut self, generation: BackendGeneration) {
        if self.backend_generation == Some(generation) {
            self.invalidate_backend();
        }
    }
}

#[derive(Debug)]
struct GuestSerialQueues {
    alive: bool,
    rx: VecDeque<u8>,
    tx: VecDeque<u8>,
}

struct GuestSerialTransport {
    queues: RawSpinLock<GuestSerialQueues>,
    poller: OnceLock<Weak<dyn PollableDeviceOps>>,
    pending: AtomicBool,
}

impl core::fmt::Debug for GuestSerialTransport {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("GuestSerialTransport")
            .finish_non_exhaustive()
    }
}

impl Default for GuestSerialTransport {
    fn default() -> Self {
        Self {
            queues: RawSpinLock::new(GuestSerialQueues {
                alive: true,
                rx: VecDeque::with_capacity(INPUT_QUEUE_CAPACITY),
                tx: VecDeque::with_capacity(OUTPUT_QUEUE_CAPACITY),
            }),
            poller: OnceLock::new(),
            pending: AtomicBool::new(false),
        }
    }
}

impl GuestSerialTransport {
    fn notify(&self) {
        // The worker clears pending before polling. A producer racing with
        // the poll therefore either joins that batch or rings the next one.
        if !self.pending.swap(true, Ordering::AcqRel) {
            notify_serial_worker();
        }
    }

    fn has_output(&self) -> bool {
        !self.queues.lock_irqsave().tx.is_empty()
    }
}

#[derive(Debug)]
struct GuestSerialBackend {
    transport: Arc<GuestSerialTransport>,
    #[cfg(any(test, axtest))]
    generation: BackendGeneration,
}

#[derive(Debug)]
struct GuestSerialBackendFactory {
    vm_id: VMId,
    core: Arc<ConsoleCore>,
}

impl GuestConsoleMux {
    fn new() -> Self {
        Self {
            core: Arc::new(ConsoleCore {
                state: Mutex::new(ConsoleState::default()),
                output_lock: Mutex::new(()),
            }),
        }
    }

    #[cfg(any(test, axtest))]
    fn set_running(&self, running: impl IntoIterator<Item = VMId>) -> Option<VMId> {
        let generations = self.core.backend_generations();
        let running = running
            .into_iter()
            .filter_map(|vm_id| {
                generations
                    .get(&vm_id)
                    .map(|generation| (vm_id, *generation))
            })
            .collect::<Vec<_>>();
        self.set_vm_states(running.clone(), running, [])
    }

    fn set_vm_states(
        &self,
        running: impl IntoIterator<Item = (VMId, BackendGeneration)>,
        output_active: impl IntoIterator<Item = (VMId, BackendGeneration)>,
        terminal: impl IntoIterator<Item = (VMId, BackendGeneration)>,
    ) -> Option<VMId> {
        let running = running.into_iter().collect::<BTreeMap<_, _>>();
        let mut output_active = output_active.into_iter().collect::<BTreeMap<_, _>>();
        output_active.extend(
            running
                .iter()
                .map(|(vm_id, generation)| (*vm_id, *generation)),
        );
        let terminal = terminal.into_iter().collect::<BTreeMap<_, _>>();

        let _output_guard = self.core.lock_output();
        let mut state = self.core.lock_state();
        let generation_is_current = |vm_id: &VMId, generation: &BackendGeneration| {
            state
                .guests
                .get(vm_id)
                .is_some_and(|guest| guest.backend_generation == Some(*generation))
        };
        let running = running
            .into_iter()
            .filter(|(vm_id, generation)| generation_is_current(vm_id, generation))
            .map(|(vm_id, _)| vm_id)
            .collect::<BTreeSet<_>>();
        let output_active = output_active
            .into_iter()
            .filter(|(vm_id, generation)| generation_is_current(vm_id, generation))
            .collect::<BTreeMap<_, _>>();

        let inactive = state
            .output_active
            .iter()
            .filter(|(vm_id, generation)| output_active.get(vm_id) != Some(generation))
            .map(|(vm_id, generation)| (*vm_id, *generation))
            .collect::<Vec<_>>();
        for (vm_id, generation) in inactive {
            if let Some(guest) = state.guests.get_mut(&vm_id) {
                guest.invalidate_backend_generation(generation);
            }
        }
        for (vm_id, generation) in terminal {
            if let Some(guest) = state.guests.get_mut(&vm_id) {
                guest.invalidate_backend_generation(generation);
            }
        }
        state.running = running;
        state.output_active = output_active;
        for vm_id in state.output_active.keys().copied().collect::<Vec<_>>() {
            state.guests.entry(vm_id).or_default();
            state.output.register_guest(vm_id);
        }

        // A stopped guest may still own accepted records in the ordered queue.
        // Keep its physical line until the shell replays the last such byte.
        let draining_attached = state.attached.filter(|vm_id| {
            state
                .guests
                .get(vm_id)
                .is_some_and(|guest| guest.transport.has_output())
        });
        let detached = state
            .attached
            .filter(|vm_id| !state.running.contains(vm_id) && draining_attached != Some(*vm_id));
        let host_output = if detached.is_some() {
            state.attached = None;
            state.shortcut_prefix_pending = false;
            let mut output = state.output.buffer_all();
            append_host_log_replay(&mut state, &mut output);
            output
        } else {
            Vec::new()
        };
        let mut output_active = state.output_active.keys().copied().collect::<BTreeSet<_>>();
        if let Some(vm_id) = draining_attached {
            output_active.insert(vm_id);
        }
        state.output.reconcile_running(&output_active);
        drop(state);
        submit_host_bytes(&host_output);
        notify_serial_worker();
        detached
    }

    fn mark_running(&self, vm_id: VMId) {
        let mut state = self.core.lock_state();
        state.running.insert(vm_id);
        state.guests.entry(vm_id).or_default();
        if let Some(generation) = state.guests[&vm_id].backend_generation {
            state.output_active.insert(vm_id, generation);
        }
        state.output.register_guest(vm_id);
    }

    fn mark_stopped(&self, vm_id: VMId) -> bool {
        let _output_guard = self.core.lock_output();
        let mut state = self.core.lock_state();
        state.running.remove(&vm_id);
        state.output_active.remove(&vm_id);
        if let Some(guest) = state.guests.get_mut(&vm_id) {
            guest.invalidate_backend();
        }
        let detached = state.attached == Some(vm_id);
        let host_output = if detached {
            state.attached = None;
            state.shortcut_prefix_pending = false;
            let mut output = state.output.buffer_all();
            append_host_log_replay(&mut state, &mut output);
            output
        } else {
            Vec::new()
        };
        drop(state);
        submit_host_bytes(&host_output);
        notify_serial_worker();
        detached
    }

    #[cfg(any(test, axtest))]
    fn remove(&self, vm_id: VMId) -> bool {
        let _output_guard = self.core.lock_output();
        let mut state = self.core.lock_state();
        let (detached, host_output) = remove_guest_state(&mut state, vm_id);
        drop(state);
        submit_host_bytes(&host_output);
        notify_serial_worker();
        detached
    }

    fn backend_identity(&self, vm_id: VMId) -> Option<GuestBackendIdentity> {
        self.core
            .lock_state()
            .guests
            .get(&vm_id)
            .and_then(|guest| guest.backend_identity)
            .map(|generation| GuestBackendIdentity { vm_id, generation })
    }

    fn remove_if_backend(&self, identity: GuestBackendIdentity) -> bool {
        let _output_guard = self.core.lock_output();
        let mut state = self.core.lock_state();
        if !state
            .guests
            .get(&identity.vm_id)
            .is_some_and(|guest| guest.backend_identity == Some(identity.generation))
        {
            return false;
        }
        let (_, host_output) = remove_guest_state(&mut state, identity.vm_id);
        drop(state);
        submit_host_bytes(&host_output);
        notify_serial_worker();
        true
    }

    fn attach(&self, vm_id: VMId) -> bool {
        let _output_guard = self.core.lock_output();
        let mut state = self.core.lock_state();
        if !state.running.contains(&vm_id) {
            return false;
        }
        state.attached = Some(vm_id);
        state.last_attached = Some(vm_id);
        state.shortcut_prefix_pending = false;
        let host_output = state.output.buffer_all();
        drop(state);
        submit_host_bytes(&host_output);
        notify_serial_worker();
        true
    }

    fn replay_stopped(&self, vm_id: VMId) -> bool {
        let _output_guard = self.core.lock_output();
        let mut state = self.core.lock_state();
        if state.running.contains(&vm_id) || !state.guests.contains_key(&vm_id) {
            return false;
        }
        let Some(host_output) = state.output.replay_buffered(vm_id) else {
            return false;
        };
        drop(state);
        submit_host_bytes(&host_output);
        notify_serial_worker();
        true
    }

    fn attached_vm(&self) -> Option<VMId> {
        self.core.lock_state().attached
    }

    fn activate(&self, vm_id: VMId) -> Option<Vec<u8>> {
        let _output_guard = self.core.lock_output();
        let mut state = self.core.lock_state();
        (state.attached == Some(vm_id)).then_some(())?;
        let replay = state.output.select_foreground(vm_id);
        drop(state);
        submit_host_bytes(&replay);
        Some(replay)
    }

    fn route_host_byte(&self, byte: u8) -> RoutedInput {
        let _output_guard = self.core.lock_output();
        let mut state = self.core.lock_state();
        let routed = if state.shortcut_prefix_pending {
            state.shortcut_prefix_pending = false;
            match byte {
                b'h' => match state.attached.take() {
                    Some(vm_id) => {
                        let mut host_output = state.output.buffer_all();
                        append_host_log_replay(&mut state, &mut host_output);
                        RoutedInput {
                            event: ConsoleInputEvent::Detached(vm_id),
                            wake_vm: None,
                            host_output,
                            input_overflow: None,
                        }
                    }
                    None => RoutedInput {
                        event: ConsoleInputEvent::Consumed,
                        wake_vm: None,
                        host_output: Vec::new(),
                        input_overflow: None,
                    },
                },
                b'[' => switch_guest(&mut state, GuestSwitchDirection::Previous),
                b']' => switch_guest(&mut state, GuestSwitchDirection::Next),
                CTRL_X => {
                    route_literal_input(&mut state, &[CTRL_X], ConsoleInputEvent::ShellByte(CTRL_X))
                }
                byte => route_literal_input(
                    &mut state,
                    &[CTRL_X, byte],
                    ConsoleInputEvent::ShellSequence(CTRL_X, byte),
                ),
            }
        } else if byte == CTRL_X {
            state.shortcut_prefix_pending = true;
            RoutedInput {
                event: ConsoleInputEvent::Consumed,
                wake_vm: None,
                host_output: Vec::new(),
                input_overflow: None,
            }
        } else {
            route_literal_input(&mut state, &[byte], ConsoleInputEvent::ShellByte(byte))
        };
        drop(state);
        submit_host_bytes(&routed.host_output);
        if let Some(vm_id) = routed.input_overflow {
            warn!(
                "VM[{vm_id}] console input queue is full; dropping input until the guest drains it"
            );
        }
        routed
    }

    fn route_host_log(
        &self,
        record: &[u8],
        dropped_records: usize,
        dropped_bytes: usize,
    ) -> Option<Vec<u8>> {
        let _output_guard = self.core.lock_output();
        let mut state = self.core.lock_state();
        state.host_logs.add_drops(dropped_records, dropped_bytes);
        if state.output.foreground_is_interactive() {
            state.host_logs.push(record);
            return None;
        }

        let mut host_output = Vec::new();
        append_host_log_replay(&mut state, &mut host_output);
        if !record.is_empty() {
            host_output.extend(state.output.format_host_record(record));
        }
        Some(host_output)
    }
}

fn remove_guest_state(state: &mut ConsoleState, vm_id: VMId) -> (bool, Vec<u8>) {
    state.running.remove(&vm_id);
    state.output_active.remove(&vm_id);
    if let Some(mut guest) = state.guests.remove(&vm_id) {
        guest.invalidate_backend();
    }
    state.output.reset_guest(vm_id);
    if state.last_attached == Some(vm_id) {
        state.last_attached = None;
    }
    let detached = state.attached == Some(vm_id);
    let host_output = if detached {
        state.attached = None;
        state.shortcut_prefix_pending = false;
        let mut output = state.output.buffer_all();
        append_host_log_replay(state, &mut output);
        output
    } else {
        Vec::new()
    };
    (detached, host_output)
}

fn append_host_log_replay(state: &mut ConsoleState, output: &mut Vec<u8>) {
    for record in state.host_logs.drain() {
        output.extend(state.output.format_host_record(&record));
    }
}

fn route_literal_input(
    state: &mut ConsoleState,
    guest_bytes: &[u8],
    shell_event: ConsoleInputEvent,
) -> RoutedInput {
    match state.attached {
        Some(vm_id) => {
            let host_output = state.output.select_foreground_on_input(vm_id);
            let input_overflow = enqueue_guest_input(state, vm_id, guest_bytes).then_some(vm_id);
            RoutedInput {
                event: ConsoleInputEvent::Consumed,
                wake_vm: Some(vm_id),
                host_output,
                input_overflow,
            }
        }
        None => RoutedInput {
            event: shell_event,
            wake_vm: None,
            host_output: Vec::new(),
            input_overflow: None,
        },
    }
}

#[derive(Clone, Copy)]
enum GuestSwitchDirection {
    Previous,
    Next,
}

fn switch_guest(state: &mut ConsoleState, direction: GuestSwitchDirection) -> RoutedInput {
    let anchor = state.attached.or(state.last_attached);
    let vm_id = match (direction, anchor) {
        (GuestSwitchDirection::Previous, Some(anchor)) => state
            .running
            .range(..anchor)
            .next_back()
            .copied()
            .or_else(|| state.running.last().copied()),
        (GuestSwitchDirection::Next, Some(anchor)) => state
            .running
            .range((Excluded(anchor), Unbounded))
            .next()
            .copied()
            .or_else(|| state.running.first().copied()),
        (GuestSwitchDirection::Previous, None) => state.running.last().copied(),
        (GuestSwitchDirection::Next, None) => state.running.first().copied(),
    };
    let Some(vm_id) = vm_id else {
        return RoutedInput {
            event: ConsoleInputEvent::NoRunningGuest,
            wake_vm: None,
            host_output: Vec::new(),
            input_overflow: None,
        };
    };

    state.attached = Some(vm_id);
    state.last_attached = Some(vm_id);
    RoutedInput {
        event: ConsoleInputEvent::Attached(vm_id),
        wake_vm: None,
        host_output: state.output.buffer_all(),
        input_overflow: None,
    }
}

#[cfg(any(feature = "web", test, axtest))]
impl GuestConsoleMux {
    fn route_network_input(&self, vm_id: VMId, bytes: &[u8]) -> Option<bool> {
        self.core.route_network_input(vm_id, bytes)
    }
}

impl ConsoleCore {
    fn lock_state(&self) -> MutexGuard<'_, ConsoleState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_output(&self) -> MutexGuard<'_, ()> {
        self.output_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn backend_generations(&self) -> BTreeMap<VMId, BackendGeneration> {
        self.lock_state()
            .guests
            .iter()
            .filter_map(|(vm_id, guest)| {
                guest
                    .backend_generation
                    .map(|generation| (*vm_id, generation))
            })
            .collect()
    }

    fn create_serial_backend(self: &Arc<Self>, vm_id: VMId) -> Arc<GuestSerialBackend> {
        let _output_guard = self.lock_output();
        let transport = Arc::new(GuestSerialTransport::default());
        let _generation = {
            let mut state = self.lock_state();
            state.next_backend_generation = state
                .next_backend_generation
                .checked_add(1)
                .expect("guest serial backend generation exhausted");
            let generation = BackendGeneration(state.next_backend_generation);
            let guest = GuestState {
                backend_identity: Some(generation),
                backend_generation: Some(generation),
                transport: transport.clone(),
                input_overflow_reported: false,
            };
            if let Some(mut replaced) = state.guests.insert(vm_id, guest) {
                replaced.invalidate_backend();
            }
            state.output_active.remove(&vm_id);
            state.output.reset_guest(vm_id);
            state.output.register_guest(vm_id);
            generation
        };
        Arc::new(GuestSerialBackend {
            transport,
            #[cfg(any(test, axtest))]
            generation: _generation,
        })
    }

    #[cfg(any(test, axtest))]
    fn format_guest_output(
        &self,
        vm_id: VMId,
        generation: BackendGeneration,
        bytes: &[u8],
    ) -> Option<Vec<u8>> {
        let mut state = self.lock_state();
        let multiple_running = state.running.len() > 1;
        state
            .guests
            .get(&vm_id)
            .filter(|guest| guest.backend_generation == Some(generation))?;
        Some(state.output.format(vm_id, multiple_running, bytes))
    }

    /// Replay storage is a bounded history, not a live output consumer.
    /// Its overwrite accounting must never block another sink or the UART.
    fn format_output(
        &self,
        vm_id: VMId,
        generation: BackendGeneration,
        bytes: &[u8],
        output: &mut Vec<u8>,
    ) -> bool {
        let mut state = self.lock_state();
        if state
            .guests
            .get(&vm_id)
            .and_then(|guest| guest.backend_identity)
            != Some(generation)
        {
            return false;
        }
        let multiple_running = state.running.len() > 1;
        state.output.register_guest(vm_id);
        state
            .output
            .format_registered_into(vm_id, multiple_running, bytes, &mut |chunk| {
                output.extend_from_slice(chunk)
            })
    }

    #[cfg(any(feature = "web", test, axtest))]
    fn route_network_input(&self, vm_id: VMId, bytes: &[u8]) -> Option<bool> {
        let mut state = self.lock_state();
        if !state.running.contains(&vm_id)
            || !state
                .guests
                .get(&vm_id)
                .is_some_and(|guest| guest.backend_generation.is_some())
        {
            return None;
        }
        Some(enqueue_guest_input(&mut state, vm_id, bytes))
    }
}

impl SerialBackend for GuestSerialBackend {
    fn try_write(&self, bytes: &[u8]) -> usize {
        let mut queues = self.transport.queues.lock_irqsave();
        if !queues.alive {
            return 0;
        }
        let accepted = bytes
            .len()
            .min(SERIAL_BATCH)
            .min(OUTPUT_QUEUE_CAPACITY - queues.tx.len());
        queues.tx.extend(bytes[..accepted].iter().copied());
        accepted
    }

    fn try_read(&self, buffer: &mut [u8]) -> usize {
        let mut queues = self.transport.queues.lock_irqsave();
        let count = buffer.len().min(SERIAL_BATCH).min(queues.rx.len());
        for byte in &mut buffer[..count] {
            *byte = queues
                .rx
                .pop_front()
                .expect("reserved guest serial RX byte");
        }
        count
    }

    fn bind_poller(&self, poller: Weak<dyn PollableDeviceOps>) -> bool {
        self.transport.poller.set(poller).is_ok()
    }

    fn notify_poller(&self) -> bool {
        if self.transport.poller.get().is_none() {
            return false;
        }
        #[cfg(all(target_arch = "aarch64", feature = "rt-trace"))]
        {
            use ax_std::os::arceos::modules::ax_runtime::rt_trace::{Event, record};
            record(Event::UartMmio, 0, 0);
        }
        self.transport.notify();
        true
    }
}

/// Scratch storage stays with the sole output worker. A sweep owns the
/// transport references only until it finishes, including on write error.
#[derive(Default)]
pub(super) struct SerialOutputWorker {
    streams: Vec<(VMId, BackendGeneration, Arc<GuestSerialTransport>)>,
    formatted: Vec<u8>,
}

impl SerialOutputWorker {
    /// Drains at most one batch from each UART per worker sweep.
    pub(super) fn service(
        &mut self,
        queued_bytes: impl Fn() -> usize,
        mut emit: impl FnMut(usize, &[u8]) -> RuntimeResult,
    ) -> RuntimeResult<bool> {
        let core = &GUEST_CONSOLE_MUX.core;
        self.streams
            .extend(core.lock_state().guests.iter().filter_map(|(&id, guest)| {
                Some((id, guest.backend_identity?, guest.transport.clone()))
            }));
        let mut progress = false;
        let mut bytes = [0u8; SERIAL_BATCH];
        let formatted = &mut self.formatted;
        for (vm_id, generation, transport) in self.streams.drain(..) {
            if transport.pending.swap(false, Ordering::AcqRel)
                && let Some(poller) = transport.poller.get().and_then(Weak::upgrade)
                && let Err(error) = poller.poll(0)
            {
                warn!("failed to service virtual serial device for VM[{vm_id}]: {error}");
            }
            let count = {
                let queues = transport.queues.lock_irqsave();
                let count = queues.tx.len().min(bytes.len());
                for (byte, queued) in bytes[..count].iter_mut().zip(&queues.tx) {
                    *byte = *queued;
                }
                count
            };
            if count == 0 {
                continue;
            }
            formatted.clear();
            // Activation queues replay under the same lock. Snapshot only the
            // bytes ahead of this live chunk so later host traffic cannot
            // overtake it or keep the worker draining indefinitely.
            let prior = {
                let _output_guard = core.lock_output();
                if !core.format_output(vm_id, generation, &bytes[..count], formatted) {
                    continue;
                }
                if formatted.is_empty() {
                    0
                } else {
                    queued_bytes()
                }
            };
            #[cfg(all(target_arch = "aarch64", feature = "rt-trace"))]
            {
                use ax_std::os::arceos::modules::ax_runtime::rt_trace::{Event, record};
                record(Event::UartBatch, vm_id as u64, count as u64);
            }
            if !formatted.is_empty() {
                emit(prior, formatted)?;
            }
            #[cfg(any(feature = "web", all(test, axtest)))]
            crate::control::network_console::submit_guest_output(vm_id, &bytes[..count]);
            transport.queues.lock_irqsave().tx.drain(..count);
            transport.pending.store(true, Ordering::Release);
            progress = true;
        }
        Ok(progress)
    }
}

impl SerialBackendFactory for GuestSerialBackendFactory {
    fn create(&self) -> Arc<dyn SerialBackend> {
        self.core.create_serial_backend(self.vm_id)
    }
}

fn enqueue_guest_input(state: &mut ConsoleState, vm_id: VMId, bytes: &[u8]) -> bool {
    let guest = state.guests.entry(vm_id).or_default();
    let (accepted, had_capacity) = {
        let mut queues = guest.transport.queues.lock_irqsave();
        if !queues.alive {
            return false;
        }
        let available = INPUT_QUEUE_CAPACITY - queues.rx.len();
        let accepted = bytes.len().min(available);
        queues.rx.extend(bytes[..accepted].iter().copied());
        (accepted, available != 0)
    };
    if had_capacity {
        guest.input_overflow_reported = false;
    }
    if accepted != 0 {
        guest.transport.notify();
    }
    if accepted == bytes.len() || guest.input_overflow_reported {
        return false;
    }
    guest.input_overflow_reported = true;
    true
}

/// Returns the factory that provisions one backend per VM device generation.
pub fn serial_backend_factory(vm_id: VMId) -> Arc<dyn SerialBackendFactory> {
    Arc::new(GuestSerialBackendFactory {
        vm_id,
        core: GUEST_CONSOLE_MUX.core.clone(),
    })
}

/// Route one host byte through the console shortcut and attachment state machine.
pub fn route_host_byte(byte: u8) -> ConsoleInputEvent {
    let routed = GUEST_CONSOLE_MUX.route_host_byte(byte);
    if let Some(vm_id) = routed.wake_vm
        && let Err(error) = crate::manager::manager().notify_vm(vm_id)
    {
        warn!("failed to wake VM[{vm_id}] for console input: {error:#}");
    }
    routed.event
}

/// Routes bytes from a VM-specific network endpoint without changing the
/// physical console foreground.
#[cfg(feature = "web")]
pub(crate) fn route_network_input(vm_id: VMId, bytes: &[u8]) -> bool {
    let Some(overflowed) = GUEST_CONSOLE_MUX.route_network_input(vm_id, bytes) else {
        return false;
    };
    if overflowed {
        warn!("VM[{vm_id}] network console input queue overflowed; dropping bytes");
    }
    if !bytes.is_empty()
        && let Err(error) = crate::manager::manager().notify_vm(vm_id)
    {
        warn!("failed to wake VM[{vm_id}] for network console input: {error:#}");
    }
    true
}

/// Routes a complete host log record without exposing it to a guest UART.
///
/// Returns the line-safe bytes to display, or `None` when the record was
/// buffered behind an interactive guest until detach.
pub fn route_host_log(
    record: &[u8],
    dropped_records: usize,
    dropped_bytes: usize,
) -> Option<Vec<u8>> {
    GUEST_CONSOLE_MUX.route_host_log(record, dropped_records, dropped_bytes)
}

/// Opens a running VM interactively or replays a stopped VM's buffered output.
pub fn attach(vm_id: VMId) -> Result<ConsoleAttachment> {
    let Some(vm) = crate::manager::manager().get(vm_id) else {
        bail!("VM[{vm_id}] not found");
    };
    match vm.snapshot().state {
        VmStatus::Running => {
            GUEST_CONSOLE_MUX.mark_running(vm_id);
            if !GUEST_CONSOLE_MUX.attach(vm_id) {
                bail!("VM[{vm_id}] is not available for console attachment");
            }
            Ok(ConsoleAttachment::Interactive)
        }
        VmStatus::Stopped => {
            if !GUEST_CONSOLE_MUX.replay_stopped(vm_id) {
                bail!("VM[{vm_id}] has no buffered console output");
            }
            Ok(ConsoleAttachment::Replayed)
        }
        status => bail!("VM[{vm_id}] console is unavailable while the VM is {status:?}"),
    }
}

/// Activates direct output after the shell has announced an attachment.
pub fn activate(vm_id: VMId) {
    GUEST_CONSOLE_MUX.activate(vm_id);
}

/// Record a VM transition to Running.
pub fn mark_running(vm_id: VMId) {
    GUEST_CONSOLE_MUX.mark_running(vm_id);
}

/// Record a VM transition away from Running.
pub fn mark_stopped(vm_id: VMId) -> bool {
    GUEST_CONSOLE_MUX.mark_stopped(vm_id)
}

/// Capture the backend identity that belongs to the current VM incarnation.
pub(crate) fn backend_identity(vm_id: VMId) -> Option<GuestBackendIdentity> {
    GUEST_CONSOLE_MUX.backend_identity(vm_id)
}

/// Remove console state only if it still belongs to the captured backend.
pub(crate) fn remove_if_backend(identity: GuestBackendIdentity) -> bool {
    GUEST_CONSOLE_MUX.remove_if_backend(identity)
}

/// Reconcile console attachment and prefixing against the actual VM registry.
pub fn reconcile_vm_states() -> Option<VMId> {
    // Capture backend identity first so a stale VM-registry snapshot cannot
    // invalidate a newer backend created with the same VM ID.
    let generations = GUEST_CONSOLE_MUX.core.backend_generations();
    let vm_states = crate::manager::manager()
        .list()
        .into_iter()
        .map(|vm| (vm.key().vm_id(), vm.snapshot().state))
        .collect::<Vec<_>>();
    let running = vm_states
        .iter()
        // A lifecycle owner may briefly pause a running guest while it
        // publishes a new translation root. Keep an attached console active
        // across that transaction; only terminal states detach it.
        .filter(|(_, status)| {
            matches!(
                status,
                VmStatus::Running | VmStatus::Pausing | VmStatus::Paused
            )
        })
        .filter_map(|(vm_id, _)| {
            generations
                .get(vm_id)
                .map(|generation| (*vm_id, *generation))
        });
    let output_active = vm_states
        .iter()
        .filter(|(_, status)| {
            matches!(
                status,
                VmStatus::Running | VmStatus::Pausing | VmStatus::Paused | VmStatus::Stopping
            )
        })
        .filter_map(|(vm_id, _)| {
            generations
                .get(vm_id)
                .map(|generation| (*vm_id, *generation))
        });
    let terminal = vm_states
        .iter()
        .filter(|(_, status)| {
            matches!(
                status,
                VmStatus::Stopped | VmStatus::Destroying | VmStatus::Destroyed | VmStatus::Failed
            )
        })
        .filter_map(|(vm_id, _)| {
            generations
                .get(vm_id)
                .map(|generation| (*vm_id, *generation))
        });
    GUEST_CONSOLE_MUX.set_vm_states(running, output_active, terminal)
}

/// Return the currently attached guest, if any.
pub fn attached_vm() -> Option<VMId> {
    GUEST_CONSOLE_MUX.attached_vm()
}

#[cfg(any(test, axtest))]
mod tests;
