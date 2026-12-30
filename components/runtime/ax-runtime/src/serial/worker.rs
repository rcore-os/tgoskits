use alloc::sync::Arc;
use core::{num::NonZeroU32, time::Duration};

use axpoll::IoEvents;
#[cfg(test)]
use rdif_serial::ConfigError;
use rdif_serial::{Config, RxErrorFlags, RxFlag, RxSample, SerialEventSet};

use super::{
    RuntimeIrqBridge, RuntimeShared, RxItem,
    control::{CONTROL_QUEUE_CAPACITY, ControlCommand, ControlOp, ControlRequest, DrainCompletion},
    ingress::TxFrameCursor,
    log_mailbox::{LogReader, LogRecord, LogRecordCursor, LogRecordKind},
    spsc::{Consumer as SpscConsumer, Producer as SpscProducer},
};
use crate::{RuntimeError, RuntimeResult};

const RX_BUDGET: usize = 256;
const TX_BUDGET: usize = 64;

// A phantom receive indication that survives both draining and a receiver FIFO
// reset keeps re-arming through the owner task: every `rearm(RX)` re-enables a
// still-asserted level line and the interrupt returns at once. The hardirq
// masks RX again and only this worker re-arms, so the worker cadence *is* the
// storm rate. Once this many consecutive interrupt-driven receive passes drain
// no byte, pause before re-arming so the masked line cannot storm and the other
// CPU-pinned workers make progress. A single real byte clears the latch and
// resets the streak, restoring full-rate interrupt-driven receive.
const PHANTOM_RX_BACKOFF_STREAK: usize = 4;
const PHANTOM_RX_BACKOFF: Duration = Duration::from_millis(2);

pub(super) struct SerialWorker {
    shared: Arc<RuntimeShared>,
    irq_rx: SpscConsumer<RxSample>,
    rx_output: SpscProducer<RxItem>,
    pending_rx: Option<PendingRx>,
    port_rx_ready: bool,
    pending_frame: Option<TxFrameCursor>,
    log_reader: LogReader,
    pending_log: Option<LogRecordCursor>,
    pending_control: Option<ControlCommand>,
    pending_drain: Option<DrainCompletion>,
    irq_disable_pending: bool,
    prefer_log: bool,
    pending_rearm: SerialEventSet,
    immediate_events: SerialEventSet,
    latched_rx_errors: RxErrorFlags,
    phantom_rx_streak: usize,
    #[cfg(feature = "fault-injection")]
    last_wait_timed_out: bool,
}

impl SerialWorker {
    pub(super) fn new(
        shared: Arc<RuntimeShared>,
        irq_rx: SpscConsumer<RxSample>,
        rx_output: SpscProducer<RxItem>,
    ) -> Self {
        let log_reader = shared.log_mailbox.reader();
        Self {
            shared,
            irq_rx,
            rx_output,
            pending_rx: None,
            port_rx_ready: false,
            pending_frame: None,
            log_reader,
            pending_log: None,
            pending_control: None,
            pending_drain: None,
            irq_disable_pending: false,
            prefer_log: false,
            pending_rearm: SerialEventSet::empty(),
            immediate_events: SerialEventSet::empty(),
            latched_rx_errors: RxErrorFlags::empty(),
            phantom_rx_streak: 0,
            #[cfg(feature = "fault-injection")]
            last_wait_timed_out: false,
        }
    }

    pub(super) fn run(mut self) {
        loop {
            // IRQ/atomic producers only ring the worker doorbell. Wake the
            // subscription consumer from task context after releasing its gate.
            if self
                .shared
                .log_subscription_active
                .load(core::sync::atomic::Ordering::Acquire)
            {
                self.shared.console_progress.notify_all();
            }
            let register_retry = self.shared.bridge.take_register_retry();
            if register_retry {
                // The IRQ endpoint could not acquire the register gate, so the
                // worker must poll the ordinary port and restore RX masking.
                // TX submissions remain their own source of truth, while
                // update_tx_idle below also recovers a missed TX-empty edge.
                self.pending_rearm |= SerialEventSet::RX;
            }
            let force_service = self.process_control_commands() || register_retry;
            let mut events = core::mem::take(&mut self.immediate_events);

            if let Some(event) = self.shared.bridge.latch.take() {
                events |= event.events;
                self.pending_rearm |= event.rearm;
                self.latched_rx_errors |= event.rx_errors;
            }
            if self
                .shared
                .bridge
                .rx_overflow
                .swap(false, core::sync::atomic::Ordering::AcqRel)
            {
                self.latched_rx_errors |= RxErrorFlags::OVERRUN;
            }
            if events.contains(SerialEventSet::FAULT) {
                self.stop_faulted_port();
            }

            let rx_path = if let Some(pending) = self.pending_rx {
                Some(pending.path)
            } else if !self.shared.started() {
                None
            } else if force_service || self.shared.polling || self.port_rx_ready {
                Some(RxPath::Port)
            } else {
                select_deferred_rx_path(!self.irq_rx.is_empty(), events.has_rx())
            };
            let mut rx_blocked = false;
            if let Some(path) = rx_path {
                if path == RxPath::Port {
                    self.port_rx_ready = false;
                }
                // Backing off a latched phantom: `service_rx` no longer re-arms
                // RX while this is active (see the Port-drain guard there), so
                // pausing here caps the storm at roughly one re-arm per interval
                // and yields the CPU that the other pinned workers share. A real
                // byte clears the latch and resets the streak, restoring
                // full-rate interrupt-driven receive.
                if self.phantom_backoff_active() {
                    crate::task::thread::current::sleep(PHANTOM_RX_BACKOFF);
                }
                let outcome = self.service_rx(
                    path,
                    #[cfg(feature = "fault-injection")]
                    register_retry,
                );
                rx_blocked = outcome.blocked;
                if outcome.served > 0 {
                    self.phantom_rx_streak = 0;
                } else if !outcome.blocked && !self.shared.polling {
                    self.phantom_rx_streak = self.phantom_rx_streak.saturating_add(1);
                }
                if worker_budget_requires_yield(outcome.budget_exhausted) {
                    yield_after_worker_budget();
                    continue;
                }
                if !outcome.blocked && self.shared.bridge.latch.has_pending() {
                    continue;
                }
            }

            let tx_needed = self.pending_frame.is_some()
                || self.pending_log.is_some()
                || self.shared.ingress.has_pending()
                || self.logs_serviceable()
                || events.has_tx()
                || self.pending_rearm.has_tx();
            let mut budget_exhausted = false;
            let mut tx_blocked = false;
            if self.shared.started() && tx_needed {
                let outcome = self.service_tx();
                budget_exhausted |= outcome.budget_exhausted;
                tx_blocked = outcome.blocked;
            }

            let drain_waiting_for_hardware = self.progress_tx_drain();
            if worker_budget_requires_yield(budget_exhausted) {
                yield_after_worker_budget();
                continue;
            }
            if self.port_rx_ready {
                continue;
            }

            if self.shared.started() && !self.shared.polling {
                self.rearm_sources();
                if !self.immediate_events.is_empty() {
                    continue;
                }
            }

            if self.shared.bridge.latch.has_pending()
                || (!self.control_transaction_pending() && self.shared.control.has_pending())
                || (self.pending_control.is_some() && !tx_blocked)
                || (!tx_blocked
                    && (self.pending_frame.is_some()
                        || self.pending_log.is_some()
                        || self.shared.ingress.has_pending()
                        || self.logs_serviceable()))
                || (!rx_blocked
                    && (self.pending_rx.is_some()
                        || (!self.shared.polling && !self.irq_rx.is_empty())))
            {
                continue;
            }

            if drain_waiting_for_hardware {
                yield_after_worker_budget();
            } else if self.shared.polling {
                crate::task::thread::current::sleep(Duration::from_millis(1));
            } else {
                let diagnostic_fallback = cfg!(any(
                    feature = "fault-injection",
                    all(
                        feature = "uspace",
                        any(feature = "ipi", feature = "wake-ipi")
                    )
                )) && super::ACTIVE_CONSOLE
                    .load(core::sync::atomic::Ordering::Acquire)
                    == self.shared.index;
                let timed_out = self.shared.bridge.wait(diagnostic_fallback);
                #[cfg(feature = "fault-injection")]
                {
                    self.last_wait_timed_out = timed_out;
                }
                #[cfg(not(feature = "fault-injection"))]
                let _ = timed_out;
            }
        }
    }

    fn process_control_commands(&mut self) -> bool {
        let mut force_service = false;
        if self.pending_drain.is_some() {
            return false;
        }
        if let Some(command) = self.pending_control.take() {
            if self.pending_log.is_some() {
                self.pending_control = Some(command);
                return true;
            }
            force_service |= self.execute_control(command);
        }
        for _ in 0..CONTROL_QUEUE_CAPACITY {
            let Some(request) = self.shared.control.try_pop() else {
                break;
            };
            let command = match request {
                ControlRequest::Command(command) => command,
                ControlRequest::DrainTx(completion) => {
                    self.pending_drain = Some(completion);
                    break;
                }
            };
            if config_must_wait_for_pending_log(&command.op, self.pending_log.is_some()) {
                self.pending_control = Some(command);
                force_service = true;
                break;
            }
            force_service |= self.execute_control(command);
        }
        force_service
    }

    fn execute_control(&mut self, command: ControlCommand) -> bool {
        let mut force_service = false;
        let result = match &command.op {
            ControlOp::Start(config) => {
                let result = self.start_port(PortStart::Configure(config));
                force_service |= result.is_ok();
                result
            }
            ControlOp::AdoptFirmwareConsole => {
                let result = self.start_port(PortStart::AdoptFirmwareConsole {
                    sample_baudrate: self.shared.info.initial_baudrate == 0,
                });
                force_service |= result.is_ok();
                result
            }
            ControlOp::Shutdown => self.shutdown_port(),
            ControlOp::SetConfig(config) => {
                let result = self.set_config(config);
                force_service |= result.is_ok();
                result
            }
            ControlOp::DiscardRx => self.discard_rx(),
            ControlOp::DiscardTx => self.discard_tx(),
        };
        command.complete(result);
        force_service
    }

    fn start_port(&mut self, start: PortStart<'_>) -> RuntimeResult {
        self.shared.lifecycle.ensure_available()?;
        if self.shared.started() {
            return Ok(());
        }
        // An ordinary start cannot acquire a UART still reserved by the HAL.
        // Adoption is submitted only by the prepared console handoff.
        if matches!(start, PortStart::Configure(_))
            && ax_plat::console::early_serial_address() == Some(self.shared.info.address)
            && super::ACTIVE_CONSOLE.load(core::sync::atomic::Ordering::Acquire)
                != self.shared.index
        {
            return Err(RuntimeError::SerialConsoleBusy);
        }
        if self.irq_disable_pending {
            self.disable_irq()?;
        }
        let startup_baudrate = self
            .shared
            .with_port(|port| prepare_port_for_start(port, start))
            .ok_or(RuntimeError::SerialNotStarted)??;
        if let Err(err) = self.shared.enable_irq() {
            // Preserve the startup error and finish device cleanup even if
            // the line requires another disable before the next start.
            let _ = self.disable_irq();
            self.shared
                .with_port(|port| cleanup_failed_port_start(port, start));
            return Err(err);
        }
        self.shared.startup_baudrate.store(
            startup_baudrate.map_or(0, NonZeroU32::get),
            core::sync::atomic::Ordering::Release,
        );
        self.shared.ingress.start_accepting();
        self.shared.set_started(true);
        self.pending_rearm = SerialEventSet::RX;
        Ok(())
    }

    fn disable_irq(&mut self) -> RuntimeResult {
        let result = self.shared.disable_irq();
        self.irq_disable_pending = result.is_err();
        result
    }

    fn shutdown_port(&mut self) -> RuntimeResult {
        if !self.shared.started() {
            return if self.irq_disable_pending {
                self.disable_irq()
            } else {
                Ok(())
            };
        }
        let disabled = self.disable_irq();
        self.shared.set_started(false);
        self.shared.ingress.stop_and_discard();
        self.pending_frame = None;
        self.pending_log = None;
        self.pending_rearm = SerialEventSet::empty();
        self.immediate_events = SerialEventSet::empty();
        self.latched_rx_errors = RxErrorFlags::empty();
        self.port_rx_ready = false;
        self.shared.with_port(|port| {
            port.mask_all();
            port.shutdown();
        });
        self.irq_rx.clear();
        self.pending_rx = None;
        disabled
    }

    fn set_config(&mut self, config: &Config) -> RuntimeResult {
        self.shared.ensure_started()?;
        let result = self
            .shared
            .with_port(|port| {
                port.mask_all();
                port.set_config(config).map_err(RuntimeError::from)
            })
            .unwrap_or(Err(RuntimeError::SerialNotStarted));
        self.pending_rearm |= SerialEventSet::RX;
        if self.pending_frame.is_some()
            || self.pending_log.is_some()
            || self.shared.ingress.has_pending()
            || self.logs_serviceable()
        {
            self.pending_rearm |= SerialEventSet::TX_SPACE;
        }
        result
    }

    fn stop_faulted_port(&mut self) {
        // Fault notification must proceed even if IRQ disable is pending.
        let _ = self.shutdown_port();
        // SAFETY: the maintenance task is task context and publishes the
        // stopped state before waking poll waiters.
        unsafe {
            self.shared.rx_source.wake(IoEvents::ERR | IoEvents::HUP);
            self.shared.tx_source.wake(IoEvents::ERR | IoEvents::HUP);
        }
        self.shared.tx_progress.notify_all();
    }

    fn discard_tx(&mut self) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.shared
            .with_port(|port| {
                if !port.discard_tx() {
                    return Err(RuntimeError::OperationNotSupported);
                }
                Ok(())
            })
            .ok_or(RuntimeError::SerialNotStarted)??;
        self.shared.ingress.discard_pending();
        self.pending_frame = None;
        self.pending_rearm.remove(SerialEventSet::TX_SPACE);
        self.immediate_events.remove(SerialEventSet::TX_SPACE);

        self.shared.publish_tx_space();
        Ok(())
    }

    fn discard_rx(&mut self) -> RuntimeResult {
        self.shared.ensure_started()?;
        self.pending_rx = None;
        self.port_rx_ready = false;
        self.latched_rx_errors = RxErrorFlags::empty();
        self.pending_rearm.remove(SerialEventSet::RX);
        self.immediate_events.remove(SerialEventSet::RX);

        let shared = self.shared.clone();
        shared
            .with_port(|port| {
                discard_rx_sources(port, &mut self.irq_rx, &self.shared.bridge);
            })
            .ok_or(RuntimeError::SerialNotStarted)?;

        if !self.shared.polling {
            self.pending_rearm.insert(SerialEventSet::RX);
        }
        Ok(())
    }

    fn service_rx(
        &mut self,
        path: RxPath,
        #[cfg(feature = "fault-injection")] register_retry: bool,
    ) -> RxServiceOutcome {
        let mut processed = 0;
        let mut published = false;
        let mut blocked = false;
        let mut source_drained = false;

        while processed < RX_BUDGET {
            let sample = if let Some(pending) = self.pending_rx.take() {
                debug_assert_eq!(pending.path, path);
                pending.sample
            } else {
                let next = match path {
                    RxPath::Irq => self.irq_rx.pop(),
                    RxPath::Port => self
                        .shared
                        .with_port(|port| {
                            // An IRQ may have consumed an older prefix after
                            // this path was selected. Check its queue under the
                            // same register gate as the hardware read so that
                            // no IRQ can insert an older sample between them.
                            self.irq_rx.pop().or_else(|| {
                                let sample = port.read_rx()?;
                                #[cfg(feature = "fault-injection")]
                                if register_retry && let Some(byte) = sample.byte {
                                    self.shared.bridge.retry_rx_byte.store(
                                        u32::from(byte),
                                        core::sync::atomic::Ordering::Release,
                                    );
                                }
                                Some(sample)
                            })
                        })
                        .flatten(),
                };
                let Some(sample) = next else {
                    source_drained = true;
                    break;
                };
                sample
            };

            let normalized =
                match prepare_rx_output(&self.rx_output, sample, self.latched_rx_errors) {
                    Ok(normalized) => normalized,
                    Err(sample) => {
                        self.pending_rx = Some(PendingRx { path, sample });
                        let shared = self.shared.clone();
                        defer_rx_for_output_pressure(
                            self.shared.polling,
                            &mut self.pending_rearm,
                            |sources| {
                                let _ = shared.with_port(|port| port.mask(sources));
                            },
                        );
                        blocked = true;
                        break;
                    }
                };

            self.latched_rx_errors = RxErrorFlags::empty();
            if normalized.flag != RxFlag::Normal {
                self.shared.stats.add_rx_errors(1);
            }
            if normalized.overrun {
                self.shared.stats.add_rx_errors(1);
            }
            if let Some(byte) = normalized.byte {
                self.shared.stats.add_rx_bytes(1);
                self.rx_output
                    .push(RxItem::Byte {
                        byte,
                        flag: normalized.flag,
                    })
                    .expect("RX output capacity was checked");
                published = true;
            }
            if normalized.overrun {
                self.rx_output
                    .push(RxItem::Overrun)
                    .expect("RX output capacity was checked");
                published = true;
            }
            processed += 1;
        }

        if published {
            self.shared.rx_progress.notify_all();
            self.shared.console_progress.notify_all();
            // SAFETY: the worker Release-publishes ring entries before waking
            // task-context waiters.
            unsafe { self.shared.rx_source.wake(IoEvents::IN) };
        }

        if path == RxPath::Port && source_drained {
            // While backing off a phantom latch, leave RX masked so the worker
            // falls through to `service_tx` instead of being driven back to the
            // top of the loop by a synchronous re-fire. `rearm_sources` then
            // re-enables RX once per throttled cycle, after TX has drained.
            if !self.phantom_backoff_active() {
                let shared = self.shared.clone();
                let ready = shared
                    .with_port(|port| {
                        rearm_drained_rx(
                            true,
                            self.shared.polling,
                            &mut self.pending_rearm,
                            |sources| port.rearm(sources),
                        )
                    })
                    .unwrap_or_default();
                if ready.has_rx() {
                    self.port_rx_ready = true;
                }
            }
        } else if path == RxPath::Port {
            self.port_rx_ready = true;
        }

        let source_pending = self.pending_rx.is_some()
            || match path {
                RxPath::Irq => !self.irq_rx.is_empty(),
                RxPath::Port => !source_drained,
            };
        RxServiceOutcome {
            blocked,
            budget_exhausted: !blocked && processed == RX_BUDGET && source_pending,
            served: processed,
        }
    }

    fn service_tx(&mut self) -> TxServiceOutcome {
        let mut remaining_budget = TX_BUDGET;
        let mut woke_space = false;
        let mut blocked = false;
        while remaining_budget > 0 {
            let Some(source) = self.select_tx_source(&mut woke_space) else {
                break;
            };
            let remaining = match source {
                PendingTxSource::Tty => self.pending_frame.as_ref().unwrap().remaining(),
                PendingTxSource::Log => self.pending_log.as_ref().unwrap().remaining(),
            };
            let limit = remaining.len().min(remaining_budget);
            let shared = self.shared.clone();
            let written = shared
                .with_port(|port| port.write_tx(&remaining[..limit]))
                .unwrap_or(0);
            if written == 0 {
                self.pending_rearm |= SerialEventSet::TX_SPACE;
                blocked = true;
                break;
            }
            match source {
                PendingTxSource::Tty => {
                    let cursor = self.pending_frame.as_mut().unwrap();
                    cursor.advance(written);
                    if cursor.is_complete() {
                        self.pending_frame = None;
                    }
                }
                PendingTxSource::Log => {
                    let cursor = self.pending_log.as_mut().unwrap();
                    cursor.advance(written);
                    if cursor.is_complete() {
                        self.pending_log = None;
                    }
                }
            }
            remaining_budget -= written;
            self.shared.stats.add_tx_bytes(written);
        }
        if woke_space {
            self.shared.publish_tx_space();
        }

        TxServiceOutcome {
            blocked,
            budget_exhausted: !blocked
                && remaining_budget == 0
                && (self.pending_frame.is_some()
                    || self.pending_log.is_some()
                    || self.shared.ingress.has_pending()
                    || self.logs_serviceable()),
        }
    }

    fn select_tx_source(&mut self, woke_space: &mut bool) -> Option<PendingTxSource> {
        if self.pending_frame.is_some() {
            return Some(PendingTxSource::Tty);
        }
        if self.pending_log.is_some() {
            return Some(PendingTxSource::Log);
        }
        if self.prefer_log && self.try_load_log() {
            self.prefer_log = false;
            if self.pending_log.is_some() {
                return Some(PendingTxSource::Log);
            }
        }
        if let Some(frame) = self.shared.ingress.pop() {
            self.pending_frame = Some(TxFrameCursor::new(frame));
            self.prefer_log = true;
            *woke_space = true;
            return Some(PendingTxSource::Tty);
        }
        if self.try_load_log() {
            self.prefer_log = false;
            if self.pending_log.is_some() {
                return Some(PendingTxSource::Log);
            }
        }
        None
    }

    fn try_load_log(&mut self) -> bool {
        if !log_extraction_allowed(
            self.shared
                .log_barriers
                .load(core::sync::atomic::Ordering::Acquire),
            self.control_transaction_pending(),
        ) {
            return false;
        }
        let shared = self.shared.clone();
        let mut route = shared.log_subscription_gate.lock_irqsave();
        let Some(consumed) = self.log_reader.take(self.shared.index) else {
            return false;
        };
        #[cfg(feature = "fault-injection")]
        if consumed.record.kind() == LogRecordKind::Log
            && !consumed.record.is_truncated()
            && consumed
                .record
                .bytes()
                .ends_with(super::DEFERRED_TEST_RECORD.as_bytes())
        {
            // Structured logs prepend runtime metadata. The unique test body
            // has no newline, so its exact suffix survives formatting intact.
            // Observe the real wait result without changing extraction. An
            // unrelated IRQ consuming the marker must fail the regression.
            self.shared.deferred_test_consumed.store(
                if self.last_wait_timed_out { 2 } else { 1 },
                core::sync::atomic::Ordering::Release,
            );
        }
        self.shared
            .stats
            .add_log_sequence_gaps(consumed.sequence_gap);
        self.shared.stats.observe_log_record(
            consumed.record.cpu_id(),
            consumed.record.timestamp_nanos(),
            consumed.record.task_id().is_some(),
            consumed.record.kind() == LogRecordKind::Log,
            consumed.record.is_truncated(),
        );
        let subscription_active = self
            .shared
            .log_subscription_active
            .load(core::sync::atomic::Ordering::Acquire);
        match route_log_subscription(subscription_active, &mut route, consumed.record) {
            Ok(None) => {
                drop(route);
                self.shared.console_progress.notify_all();
                return true;
            }
            Err(source_len) => {
                self.shared
                    .log_subscription_dropped_records
                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                self.shared
                    .log_subscription_dropped_bytes
                    .fetch_add(source_len, core::sync::atomic::Ordering::Relaxed);
                self.shared.stats.add_log_dropped_records(1);
                self.shared.stats.add_log_dropped(source_len);
                drop(route);
                self.shared.console_progress.notify_all();
                return true;
            }
            Ok(Some(record)) => self.pending_log = Some(LogRecordCursor::new(record)),
        }
        true
    }

    fn logs_serviceable(&self) -> bool {
        self.shared.started()
            && log_extraction_allowed(
                self.shared
                    .log_barriers
                    .load(core::sync::atomic::Ordering::Acquire),
                self.control_transaction_pending(),
            )
            && self.shared.log_mailbox.has_pending_for(self.shared.index)
    }

    fn progress_tx_drain(&mut self) -> bool {
        if self.pending_drain.is_none() {
            return false;
        }

        let result = if !self.shared.started() {
            Err(RuntimeError::SerialNotStarted)
        } else if self.tx_bytes_pending() {
            return false;
        } else {
            match self.shared.with_port(|port| port.tx_idle()) {
                Some(true) => Ok(()),
                Some(false) => return true,
                None => Err(RuntimeError::SerialNotStarted),
            }
        };
        if let Some(completion) = self.pending_drain.take() {
            completion.complete(result);
        }
        false
    }

    fn tx_bytes_pending(&self) -> bool {
        self.pending_frame.is_some()
            || self.pending_log.is_some()
            || self.shared.ingress.drain_pending()
    }

    fn tx_work_pending(&self) -> bool {
        self.tx_bytes_pending() || self.logs_serviceable()
    }

    fn control_transaction_pending(&self) -> bool {
        self.pending_control.is_some() || self.pending_drain.is_some()
    }

    /// A phantom receive latch is being rate-limited: enough consecutive
    /// receive passes drained no byte that the worker now pauses before each
    /// re-arm. While active, `service_rx` must not re-enable RX itself, or the
    /// level line re-fires before the worker reaches `service_tx` and output
    /// stalls; the single re-enable per throttled cycle happens in
    /// `rearm_sources` after TX drains.
    fn phantom_backoff_active(&self) -> bool {
        self.phantom_rx_streak >= PHANTOM_RX_BACKOFF_STREAK && !self.shared.polling
    }

    fn rearm_sources(&mut self) {
        let sources = tx_rearm_sources(
            core::mem::take(&mut self.pending_rearm),
            self.tx_work_pending(),
        );
        if sources.is_empty() {
            return;
        }

        let ready = self
            .shared
            .with_port(|port| port.rearm(sources))
            .unwrap_or_default();
        self.pending_rearm |= ready;
        self.immediate_events |= ready;
    }
}

#[derive(Clone, Copy)]
enum PortStart<'a> {
    Configure(&'a Config),
    AdoptFirmwareConsole { sample_baudrate: bool },
}

fn prepare_port_for_start(
    port: &mut dyn rdif_serial::UartPort,
    start: PortStart<'_>,
) -> Result<Option<NonZeroU32>, rdif_serial::ConfigError> {
    let baudrate = match start {
        PortStart::Configure(config) => {
            port.startup(config)?;
            config.baudrate.and_then(NonZeroU32::new)
        }
        PortStart::AdoptFirmwareConsole { sample_baudrate } => {
            port.adopt_firmware_console()?;
            if sample_baudrate {
                port.read_baudrate()?
            } else {
                None
            }
        }
    };
    port.mask_all();
    Ok(baudrate)
}

fn cleanup_failed_port_start(port: &mut dyn rdif_serial::UartPort, start: PortStart<'_>) {
    if matches!(start, PortStart::Configure(_)) {
        port.mask_all();
        port.shutdown();
    }
}

fn tx_rearm_sources(mut sources: SerialEventSet, tx_work_pending: bool) -> SerialEventSet {
    if !tx_work_pending {
        sources.remove(SerialEventSet::TX_SPACE);
    }
    sources
}

#[derive(Clone, Copy)]
enum PendingTxSource {
    Tty,
    Log,
}

fn config_must_wait_for_pending_log(op: &ControlOp, pending_log: bool) -> bool {
    pending_log && matches!(op, ControlOp::SetConfig(_))
}

const fn log_extraction_allowed(active_barriers: usize, pending_control: bool) -> bool {
    active_barriers == 0 && !pending_control
}

/// Routes exactly one already-formatted record at a subscription boundary.
/// `Ok(None)` means it was queued, `Ok(Some(_))` preserves direct UART output,
/// and `Err(source_len)` reports one whole-record overflow.
fn route_log_subscription(
    active: bool,
    subscription: &mut super::ordered_output::OrderedOutput,
    record: LogRecord,
) -> Result<Option<LogRecord>, usize> {
    if !active {
        return Ok(Some(record));
    }
    subscription.push(record).map(|()| None)
}

fn discard_rx_sources(
    port: &mut dyn rdif_serial::UartPort,
    irq_rx: &mut SpscConsumer<RxSample>,
    bridge: &RuntimeIrqBridge,
) {
    port.discard_rx();
    irq_rx.clear();
    bridge.latch.discard_rx();
    bridge
        .rx_overflow
        .store(false, core::sync::atomic::Ordering::Release);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RxPath {
    Irq,
    Port,
}

const fn select_deferred_rx_path(
    irq_samples_pending: bool,
    hardware_ready: bool,
) -> Option<RxPath> {
    if irq_samples_pending {
        Some(RxPath::Irq)
    } else if hardware_ready {
        Some(RxPath::Port)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
struct PendingRx {
    path: RxPath,
    sample: RxSample,
}

struct NormalizedRx {
    byte: Option<u8>,
    flag: RxFlag,
    overrun: bool,
}

impl NormalizedRx {
    fn output_items(&self) -> usize {
        usize::from(self.byte.is_some()) + usize::from(self.overrun)
    }
}

fn normalize_rx(sample: RxSample, latched: RxErrorFlags) -> NormalizedRx {
    let flag = if sample.flag != RxFlag::Normal {
        sample.flag
    } else if latched.contains(RxErrorFlags::BREAK) {
        RxFlag::Break
    } else if latched.contains(RxErrorFlags::PARITY) {
        RxFlag::Parity
    } else if latched.contains(RxErrorFlags::FRAMING) {
        RxFlag::Framing
    } else {
        RxFlag::Normal
    };
    NormalizedRx {
        byte: sample.byte,
        flag,
        overrun: sample.overrun || latched.contains(RxErrorFlags::OVERRUN),
    }
}

fn prepare_rx_output(
    output: &SpscProducer<RxItem>,
    sample: RxSample,
    latched: RxErrorFlags,
) -> Result<NormalizedRx, RxSample> {
    let normalized = normalize_rx(sample, latched);
    if output.write_room() < normalized.output_items() {
        Err(sample)
    } else {
        Ok(normalized)
    }
}

struct RxServiceOutcome {
    blocked: bool,
    budget_exhausted: bool,
    served: usize,
}

struct TxServiceOutcome {
    blocked: bool,
    budget_exhausted: bool,
}

const fn worker_budget_requires_yield(budget_exhausted: bool) -> bool {
    budget_exhausted
}

fn yield_after_worker_budget() {
    crate::task::thread::current::yield_current_cpu().unwrap_or_else(|error| {
        panic!("serial worker budget yield must run in schedulable task context: {error:?}")
    });
}

fn rearm_drained_rx(
    drained: bool,
    polling: bool,
    pending_rearm: &mut SerialEventSet,
    rearm: impl FnOnce(SerialEventSet) -> SerialEventSet,
) -> SerialEventSet {
    if !drained || polling {
        return SerialEventSet::empty();
    }
    let sources = *pending_rearm & SerialEventSet::RX;
    if sources.is_empty() {
        return SerialEventSet::empty();
    }
    pending_rearm.remove(sources);
    let ready = rearm(sources);
    *pending_rearm |= ready;
    ready
}

fn defer_rx_for_output_pressure(
    polling: bool,
    pending_rearm: &mut SerialEventSet,
    mask: impl FnOnce(SerialEventSet),
) {
    if polling {
        return;
    }
    mask(SerialEventSet::RX);
    *pending_rearm |= SerialEventSet::RX;
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, vec::Vec};
    use core::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    struct SourcePort {
        source_pending: Arc<AtomicBool>,
    }

    #[derive(Default)]
    struct FirmwareConsolePort {
        operations: Vec<&'static str>,
        adoption_error: Option<ConfigError>,
    }

    impl rdif_serial::UartPort for FirmwareConsolePort {
        fn adopt_firmware_console(&mut self) -> Result<(), ConfigError> {
            self.operations.push("adopt");
            self.adoption_error.map_or(Ok(()), Err)
        }

        fn read_baudrate(&mut self) -> Result<Option<NonZeroU32>, ConfigError> {
            self.operations.push("read_baudrate");
            Ok(NonZeroU32::new(115_200))
        }

        fn startup(&mut self, _config: &Config) -> Result<(), ConfigError> {
            self.operations.push("startup");
            Ok(())
        }

        fn shutdown(&mut self) {
            self.operations.push("shutdown");
        }

        fn set_config(&mut self, _config: &Config) -> Result<(), ConfigError> {
            Ok(())
        }

        fn read_rx(&mut self) -> Option<RxSample> {
            None
        }

        fn discard_rx(&mut self) {}

        fn write_tx(&mut self, _bytes: &[u8]) -> usize {
            0
        }

        fn discard_tx(&mut self) -> bool {
            false
        }

        fn tx_idle(&mut self) -> bool {
            true
        }

        fn mask(&mut self, _sources: SerialEventSet) {}

        fn mask_all(&mut self) {
            self.operations.push("mask_all");
        }

        fn rearm(&mut self, _sources: SerialEventSet) -> SerialEventSet {
            SerialEventSet::empty()
        }
    }

    impl rdif_serial::UartPort for SourcePort {
        fn startup(&mut self, _config: &Config) -> Result<(), ConfigError> {
            Ok(())
        }

        fn shutdown(&mut self) {}

        fn set_config(&mut self, _config: &Config) -> Result<(), ConfigError> {
            Ok(())
        }

        fn read_rx(&mut self) -> Option<RxSample> {
            self.source_pending
                .swap(false, Ordering::AcqRel)
                .then_some(RxSample {
                    byte: Some(b'h'),
                    ..RxSample::default()
                })
        }

        fn discard_rx(&mut self) {
            self.source_pending.store(false, Ordering::Release);
        }

        fn write_tx(&mut self, _bytes: &[u8]) -> usize {
            0
        }

        fn discard_tx(&mut self) -> bool {
            true
        }

        fn tx_idle(&mut self) -> bool {
            true
        }

        fn mask(&mut self, _sources: SerialEventSet) {}

        fn mask_all(&mut self) {}

        fn rearm(&mut self, _sources: SerialEventSet) -> SerialEventSet {
            SerialEventSet::empty()
        }
    }

    #[test]
    fn discard_rx_clears_hardware_and_irq_sources_before_returning() {
        let source_pending = Arc::new(AtomicBool::new(true));
        let mut port: Box<dyn rdif_serial::UartPort> = Box::new(SourcePort {
            source_pending: source_pending.clone(),
        });
        let (mut irq_tx, mut irq_rx) = super::super::spsc::channel(2);
        irq_tx
            .push(RxSample {
                byte: Some(b'i'),
                ..RxSample::default()
            })
            .unwrap();
        let bridge = RuntimeIrqBridge::new();
        bridge.rx_overflow.store(true, Ordering::Release);
        bridge.latch.publish(rdif_serial::SerialIrqEvent {
            events: SerialEventSet::RX_DATA | SerialEventSet::TX_SPACE,
            rx_errors: RxErrorFlags::OVERRUN,
            rearm: SerialEventSet::RX | SerialEventSet::TX_SPACE,
        });

        discard_rx_sources(&mut *port, &mut irq_rx, &bridge);

        assert!(!source_pending.load(Ordering::Acquire));
        assert!(port.read_rx().is_none());
        assert!(irq_rx.pop().is_none());
        assert!(!bridge.rx_overflow.load(Ordering::Acquire));
        let event = bridge.latch.take().unwrap();
        assert_eq!(event.events, SerialEventSet::TX_SPACE);
        assert!(event.rx_errors.is_empty());
        assert_eq!(event.rearm, SerialEventSet::TX_SPACE);
    }

    #[test]
    fn firmware_console_adoption_does_not_reinitialize_working_uart() {
        for (sample_baudrate, expected_baudrate, expected_operations) in [
            (false, None, &["adopt", "mask_all"][..]),
            (
                true,
                NonZeroU32::new(115_200),
                &["adopt", "read_baudrate", "mask_all"][..],
            ),
        ] {
            let mut port = FirmwareConsolePort::default();
            let baudrate = prepare_port_for_start(
                &mut port,
                PortStart::AdoptFirmwareConsole { sample_baudrate },
            )
            .unwrap();

            assert_eq!(baudrate, expected_baudrate);
            assert_eq!(port.operations, expected_operations);
        }
    }

    #[test]
    fn ordinary_serial_start_still_initializes_the_port() {
        let mut port = FirmwareConsolePort::default();
        let config = Config::new().baudrate(230_400);

        let baudrate = prepare_port_for_start(&mut port, PortStart::Configure(&config)).unwrap();

        assert_eq!(baudrate, NonZeroU32::new(230_400));
        assert_eq!(port.operations, ["startup", "mask_all"]);
    }

    #[test]
    fn failed_adoption_does_not_reset_the_firmware_uart() {
        let mut port = FirmwareConsolePort {
            adoption_error: Some(ConfigError::RegisterError),
            ..Default::default()
        };

        let start = PortStart::AdoptFirmwareConsole {
            sample_baudrate: true,
        };
        assert_eq!(
            prepare_port_for_start(&mut port, start),
            Err(ConfigError::RegisterError)
        );
        cleanup_failed_port_start(&mut port, start);

        assert_eq!(port.operations, ["adopt"]);
    }

    #[test]
    fn failed_ordinary_start_shuts_the_initialized_uart_down() {
        let mut port = FirmwareConsolePort::default();
        let config = Config::new();

        cleanup_failed_port_start(&mut port, PortStart::Configure(&config));

        assert_eq!(port.operations, ["mask_all", "shutdown"]);
    }

    #[test]
    fn normalized_sample_reserves_byte_and_overrun_slots_together() {
        let normalized = normalize_rx(
            RxSample {
                byte: Some(b'x'),
                flag: RxFlag::Normal,
                overrun: false,
            },
            RxErrorFlags::PARITY | RxErrorFlags::OVERRUN,
        );
        assert_eq!(normalized.byte, Some(b'x'));
        assert_eq!(normalized.flag, RxFlag::Parity);
        assert!(normalized.overrun);
        assert_eq!(normalized.output_items(), 2);
    }

    #[test]
    fn immediate_hardware_rx_without_irq_samples_uses_the_port() {
        assert_eq!(select_deferred_rx_path(false, true), Some(RxPath::Port));
        assert_eq!(select_deferred_rx_path(true, true), Some(RxPath::Irq));
        assert_eq!(select_deferred_rx_path(false, false), None);
    }

    #[test]
    fn full_subscription_ring_keeps_sample_pending_until_space_is_released() {
        let (mut output, mut subscription) = super::super::spsc::channel(1);
        output.push(RxItem::Overrun).unwrap();
        let sample = RxSample {
            byte: Some(b'x'),
            ..RxSample::default()
        };

        assert!(prepare_rx_output(&output, sample, RxErrorFlags::empty()).is_err());
        assert_eq!(subscription.pop(), Some(RxItem::Overrun));
        let prepared = prepare_rx_output(&output, sample, RxErrorFlags::empty()).unwrap();
        assert_eq!(prepared.byte, Some(b'x'));
    }

    #[test]
    fn full_subscription_ring_masks_rx_until_space_is_released() {
        let mut pending_rearm = SerialEventSet::empty();
        let mut masked = SerialEventSet::empty();

        defer_rx_for_output_pressure(false, &mut pending_rearm, |sources| {
            masked |= sources;
        });

        assert_eq!(masked, SerialEventSet::RX);
        assert_eq!(pending_rearm, SerialEventSet::RX);
    }

    #[test]
    fn exhausted_rx_budget_keeps_source_masked() {
        let mut rearm = SerialEventSet::RX;
        let mut called = false;

        let ready = rearm_drained_rx(false, false, &mut rearm, |_| {
            called = true;
            SerialEventSet::empty()
        });
        assert!(ready.is_empty());
        assert!(!called);
        assert_eq!(rearm, SerialEventSet::RX);
    }

    #[test]
    fn drained_rx_rearms_and_retains_immediately_ready_source() {
        let mut pending = SerialEventSet::RX | SerialEventSet::TX_SPACE;
        let ready = rearm_drained_rx(true, false, &mut pending, |sources| {
            assert_eq!(sources, SerialEventSet::RX);
            SerialEventSet::RX_DATA
        });
        assert_eq!(ready, SerialEventSet::RX_DATA);
        assert_eq!(pending, SerialEventSet::RX_DATA | SerialEventSet::TX_SPACE);
    }

    #[test]
    fn polling_rx_never_rearms_hardware_sources() {
        let mut pending = SerialEventSet::RX;
        let mut called = false;
        let ready = rearm_drained_rx(true, true, &mut pending, |_| {
            called = true;
            SerialEventSet::empty()
        });
        assert!(ready.is_empty());
        assert!(!called);
        assert_eq!(pending, SerialEventSet::RX);
    }

    #[test]
    fn hardware_completion_without_pending_bytes_does_not_rearm_tx() {
        assert!(
            tx_rearm_sources(SerialEventSet::TX_SPACE, false).is_empty(),
            "hardware completion is polled only by an explicit drain transaction"
        );
    }

    #[test]
    fn configuration_waits_for_the_current_log_record() {
        assert!(config_must_wait_for_pending_log(
            &ControlOp::SetConfig(Config::new()),
            true
        ));
        assert!(!config_must_wait_for_pending_log(
            &ControlOp::SetConfig(Config::new()),
            false
        ));
        assert!(!config_must_wait_for_pending_log(
            &ControlOp::DiscardRx,
            true
        ));
    }

    #[test]
    fn termios_barrier_blocks_new_log_extraction_until_drop() {
        assert!(log_extraction_allowed(0, false));
        assert!(!log_extraction_allowed(1, false));
        assert!(!log_extraction_allowed(0, true));
    }

    #[test]
    fn exhausted_serial_worker_budget_requires_a_scheduler_yield() {
        assert!(worker_budget_requires_yield(true));
        assert!(!worker_budget_requires_yield(false));
    }

    #[test]
    fn log_subscription_switches_only_complete_records() {
        let mut producer = super::super::ordered_output::OrderedOutput::new(2);
        let first = LogRecord::format(
            0,
            0,
            super::super::log_mailbox::LogRecordMeta::print(1, None),
            format_args!("rm"),
        )
        .unwrap();
        let second = LogRecord::format(
            1,
            0,
            super::super::log_mailbox::LogRecordMeta::print(2, None),
            format_args!(":host\n"),
        )
        .unwrap();

        let direct = route_log_subscription(false, &mut producer, first)
            .unwrap()
            .expect("unsubscribed record must stay on the direct path");
        assert_eq!(direct.bytes(), b"rm");
        assert!(
            route_log_subscription(true, &mut producer, second)
                .unwrap()
                .is_none()
        );
        assert_eq!(producer.pop().unwrap().bytes(), b":host\r\n");
    }

    #[test]
    fn full_log_subscription_drops_one_whole_record() {
        let mut producer = super::super::ordered_output::OrderedOutput::new(1);
        let record = |sequence, text| {
            LogRecord::format(
                0,
                sequence,
                super::super::log_mailbox::LogRecordMeta::print(sequence, None),
                format_args!("{text}"),
            )
            .unwrap()
        };

        assert!(
            route_log_subscription(true, &mut producer, record(0, "first"))
                .unwrap()
                .is_none()
        );
        let overflow = match route_log_subscription(true, &mut producer, record(1, "second")) {
            Err(source_len) => source_len,
            Ok(_) => panic!("a full subscription must drop the complete second record"),
        };
        assert_eq!(overflow, "second".len());
    }
}

#[cfg(test)]
mod handoff_tests;
