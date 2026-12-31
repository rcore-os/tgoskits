use core::mem::ManuallyDrop;

use dma_api::DeviceDma;

#[cfg(any(test, axtest))]
use super::super::waiters::AsyncWaiter;
use super::*;

/// Explicit owner for hardware-visible resources that must not be released
/// after a failed or incomplete teardown.
///
/// Every field is wrapped in `ManuallyDrop`: dropping this owner keeps the
/// resources alive for the lifetime of the boot/runtime, while the fields
/// document the exact dependency chain (controller, IRQ registrations,
/// queue contexts, detached queues and worker handles).
pub(super) struct RetainedDeviceResources {
    controllers: ManuallyDrop<Vec<Box<dyn BlockController>>>,
    controller_port: ManuallyDrop<Option<Arc<ControllerPort>>>,
    controller_workers: ManuallyDrop<Vec<Box<dyn BlockThread>>>,
    irq_registrations: ManuallyDrop<Vec<InstalledIrqRegistration>>,
    hctxs: ManuallyDrop<Vec<Arc<Hctx>>>,
    queues: ManuallyDrop<Vec<Box<dyn HardwareQueue>>>,
    channels: ManuallyDrop<Vec<CpuSubmissionChannel>>,
}

impl RetainedDeviceResources {
    pub(super) fn new() -> Self {
        Self {
            controllers: ManuallyDrop::new(Vec::new()),
            controller_port: ManuallyDrop::new(None),
            controller_workers: ManuallyDrop::new(Vec::new()),
            irq_registrations: ManuallyDrop::new(Vec::new()),
            hctxs: ManuallyDrop::new(Vec::new()),
            queues: ManuallyDrop::new(Vec::new()),
            channels: ManuallyDrop::new(Vec::new()),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.controllers.is_empty()
            && self.controller_port.is_none()
            && self.controller_workers.is_empty()
            && self.irq_registrations.is_empty()
            && self.hctxs.is_empty()
            && self.queues.is_empty()
            && self.channels.is_empty()
    }

    pub(super) fn retain_controller_owner(&mut self, owner: ControllerOwner) {
        self.controllers.push(owner.into_controller());
    }

    pub(super) fn retain_controller_port(&mut self, port: Arc<ControllerPort>) {
        if self.controller_port.is_none() {
            *self.controller_port = Some(port);
        }
    }

    pub(super) fn retain_controller_worker(&mut self, worker: Box<dyn BlockThread>) {
        self.controller_workers.push(worker);
    }

    pub(super) fn retain_irq_registrations(
        &mut self,
        registrations: Vec<InstalledIrqRegistration>,
    ) {
        self.irq_registrations.extend(registrations);
    }

    pub(super) fn retain_hctxs(&mut self, hctxs: Vec<Arc<Hctx>>) {
        self.hctxs.extend(hctxs);
    }

    pub(super) fn retain_queues(&mut self, queues: Vec<Box<dyn HardwareQueue>>) {
        self.queues.extend(queues);
    }

    pub(super) fn retain_channels(&mut self, channels: Vec<CpuSubmissionChannel>) {
        self.channels.extend(channels);
    }

    fn absorb(&mut self, other: &mut Self) {
        self.controllers
            .extend(core::mem::take(&mut *other.controllers));
        if self.controller_port.is_none() {
            *self.controller_port = other.controller_port.take();
        }
        self.controller_workers
            .extend(core::mem::take(&mut *other.controller_workers));
        self.irq_registrations
            .extend(core::mem::take(&mut *other.irq_registrations));
        self.hctxs.extend(core::mem::take(&mut *other.hctxs));
        self.queues.extend(core::mem::take(&mut *other.queues));
        self.channels.extend(core::mem::take(&mut *other.channels));
    }
}

impl DeviceInner {
    pub(super) fn has_retained_resources(&self) -> bool {
        self.retained.lock_irqsave().is_some()
    }

    pub(super) fn take_retained_resources(&self) -> Option<RetainedDeviceResources> {
        self.retained.lock_irqsave().take()
    }

    fn with_retained(&self, retain: impl FnOnce(&mut RetainedDeviceResources)) {
        let mut slot = self.retained.lock_irqsave();
        let mut resources = slot.take().unwrap_or_else(RetainedDeviceResources::new);
        retain(&mut resources);
        if !resources.is_empty() {
            *slot = Some(resources);
        }
    }

    fn set_teardown_stage(&self, stage: TeardownStage) {
        self.lifecycle_gate.lock_irqsave().teardown_stage = stage;
    }

    /// Moves every remaining resource into the explicit retained owner.
    pub(super) fn quarantine_resources(&self) {
        let registrations = core::mem::take(&mut *self.irq_registrations.lock_irqsave());
        let hctxs = core::mem::take(&mut *self.hctxs.lock_irqsave());
        let queues = core::mem::take(&mut *self.detached_queues.lock_irqsave());
        let channels = core::mem::take(&mut *self.cpu_channels.lock_irqsave());
        let worker = self.controller_thread.lock_irqsave().take();
        let owner = self.controller.take_controller_owner();
        let port = if owner.is_none() && worker.is_some() {
            Some(Arc::clone(&self.controller))
        } else {
            None
        };
        let mut retained = RetainedDeviceResources::new();
        retained.retain_irq_registrations(registrations);
        retained.retain_hctxs(hctxs);
        retained.retain_queues(queues);
        retained.retain_channels(channels);
        if let Some(owner) = owner {
            retained.retain_controller_owner(owner);
        }
        if let Some(worker) = worker {
            retained.retain_controller_worker(worker);
        }
        if let Some(port) = port {
            retained.retain_controller_port(port);
        }
        {
            let mut gate = self.lifecycle_gate.lock_irqsave();
            gate.teardown_in_progress = false;
            gate.teardown_stage = TeardownStage::Retained;
        }
        let mut slot = self.retained.lock_irqsave();
        match &mut *slot {
            Some(existing) => existing.absorb(&mut retained),
            None => *slot = Some(retained),
        }
    }

    pub(super) fn close_admission(&self) {
        let mut gate = self.lifecycle_gate.lock_irqsave();
        if gate.phase == DevicePhase::Ready {
            gate.phase = DevicePhase::Draining;
            self.accepting.store(false, Ordering::Release);
            self.state.store(DEVICE_STOPPED, Ordering::Release);
        }
    }

    pub(super) fn drain_submissions(&self, deadline: Duration) -> BlockResult {
        // Admitted senders, including a flush waiting for prior data, keep
        // their channel until they complete or roll back. Failed devices need
        // forced teardown instead: their workers may already be stopped.
        let pending = || {
            let gate = self.lifecycle_gate.lock_irqsave();
            gate.phase == DevicePhase::Draining && (gate.active_data != 0 || gate.flush_active)
        };
        while pending() {
            self.data_drain_waiters
                .wait_while_until(Some(deadline), pending)?;
        }
        Ok(())
    }

    pub(super) fn prepare_group_shutdown_local(&self) {
        {
            let mut gate = self.lifecycle_gate.lock_irqsave();
            if gate.phase != DevicePhase::Stopped {
                gate.phase = DevicePhase::Stopping;
                gate.submission_ready_hctx_count = 0;
            }
        }
        self.state.store(DEVICE_STOPPED, Ordering::Release);
        self.accepting.store(false, Ordering::Release);
        self.notify_all_barrier_waiters();
        let channels = core::mem::take(&mut *self.cpu_channels.lock_irqsave());
        for channel in channels {
            channel.channel.close();
        }
        let hctxs = self.hctxs.lock_irqsave().clone();
        for hctx in hctxs {
            hctx.seal_submission_channels();
        }
    }

    pub(super) fn quiesce_hctxs_for_group(&self) {
        let hctxs = self.hctxs.lock_irqsave().clone();
        quiesce_hctxs(&hctxs);
    }

    /// Completes member-local queue teardown after a shared group has
    /// already synchronized and stopped its physical IRQ owner.
    pub(super) fn finish_group_member_shutdown(&self) -> BlockResult {
        let hctxs = core::mem::take(&mut *self.hctxs.lock_irqsave());
        let detached_queues = core::mem::take(&mut *self.detached_queues.lock_irqsave());
        quiesce_hctxs(&hctxs);
        let termination = terminate_queues(hctxs, detached_queues);
        if let Some(error) = termination.error {
            let QueueTermination { hctxs, queues, .. } = termination;
            self.with_retained(|resources| {
                resources.retain_hctxs(hctxs);
                resources.retain_queues(queues);
            });
            self.set_teardown_stage(TeardownStage::Retained);
            return self.finish_terminal_teardown(Err(BlockError::from(error)));
        }
        self.set_teardown_stage(TeardownStage::QueuesTerminated);
        self.finish_terminal_teardown(Ok(()))
    }

    /// Joins the controller worker without transferring or releasing the
    /// controller object. Callers release ownership only after queue
    /// termination prerequisites have been satisfied.
    pub(super) fn join_controller_worker(&self) {
        let thread = self.controller_thread.lock_irqsave().take();
        if let Some(thread) = thread {
            thread.join();
        }
    }

    /// Releases the controller object only after all resource dependencies
    /// are satisfied; otherwise transfers it into the retained owner.
    fn settle_controller_owner(&self, release: bool) {
        match self.controller.take_controller_owner() {
            Some(ControllerOwner::Stopped(controller))
                if release && !self.has_retained_resources() =>
            {
                drop(controller);
            }
            Some(owner) => self.with_retained(|resources| resources.retain_controller_owner(owner)),
            None => {}
        }
    }

    /// Finalizes a device whose terminal state was reached from the controller
    /// worker or an earlier call. Joining and controller release are separate.
    pub(super) fn finalize_terminal_controller(&self) -> BlockResult<usize> {
        self.join_controller_worker();
        let release = {
            let gate = self.lifecycle_gate.lock_irqsave();
            gate.teardown_stage == TeardownStage::QueuesTerminated
        } && !self.has_retained_resources();
        self.settle_controller_owner(release);
        self.terminal_teardown_error().map_or(Ok(0), Err)
    }

    pub(super) fn controller_terminal(&self) {
        self.mark_failed();
        self.controller.commands.close();
        if let Some(group_owner) = &self.group_owner {
            if let (Some(member_id), Some(owner)) = (self.member_id, group_owner.terminal_owner()) {
                owner.shutdown_from_member(member_id);
            }
            return;
        }
        self.shutdown_from_controller();
    }

    pub(super) fn mark_ready(&self) -> bool {
        {
            let mut gate = self.lifecycle_gate.lock_irqsave();
            if !matches!(gate.phase, DevicePhase::Starting | DevicePhase::Ready) {
                return false;
            }
            gate.phase = DevicePhase::Ready;
            self.state.store(DEVICE_READY, Ordering::Release);
            self.accepting.store(true, Ordering::Release);
        }
        self.state_notification.notify();
        true
    }

    pub(super) fn mark_failed(&self) {
        let changed = {
            let mut gate = self.lifecycle_gate.lock_irqsave();
            if matches!(
                gate.phase,
                DevicePhase::Starting | DevicePhase::Ready | DevicePhase::Draining
            ) {
                gate.phase = DevicePhase::Failed;
                self.state.store(DEVICE_FAILED, Ordering::Release);
                true
            } else {
                false
            }
        };
        self.accepting.store(false, Ordering::Release);
        if changed {
            let channel_count = self.cpu_channels.lock_irqsave().len();
            for index in (0..channel_count).rev() {
                let channel = self.cpu_channels.lock_irqsave().get(index).cloned();
                if let Some(channel) = channel {
                    channel.channel.close();
                }
            }
            self.state_notification.notify();
            self.notify_all_barrier_waiters();
        }
    }

    pub(super) fn select_cpu_channel(&self) -> Option<CpuSubmissionChannel> {
        let channels = self.cpu_channels.lock_irqsave();
        if channels.is_empty() {
            return None;
        }
        let cpu = runtime_ops().ok()?.current_cpu();
        Some(channels[cpu % channels.len()].clone())
    }

    /// Selects the queue that carries the next request on this CPU.
    ///
    /// The capability and the published limits come from that one queue: the
    /// runtime narrows a payload with the capability and validates it against
    /// the limits, so the two must never describe different queues.
    pub(super) fn selected_queue(&self) -> Option<SelectedQueue> {
        let channel = self.select_cpu_channel()?;
        let info = self.effective_queue_info(&channel);
        Some(SelectedQueue {
            info,
            dma: channel.hctx.dma().clone(),
        })
    }

    pub(super) fn effective_queue_info(&self, channel: &CpuSubmissionChannel) -> QueueInfo {
        let mut info = channel.hctx.info();
        info.device = self.published_device_info();
        info
    }

    #[cfg(any(test, axtest))]
    pub(super) fn listen_for_admission(&self) -> AsyncWaiter {
        self.admission_async_waiters.listen()
    }

    #[cfg(test)]
    pub(super) fn set_admission_wait_hook(&self, hook: impl FnOnce() + Send + 'static) {
        let previous = self
            .admission_wait_hook
            .lock_irqsave()
            .replace(alloc::boxed::Box::new(hook));
        assert!(previous.is_none(), "admission wait hook already installed");
    }

    #[cfg(test)]
    pub(super) fn run_admission_wait_hook(&self) {
        let hook = self.admission_wait_hook.lock_irqsave().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn closed_submission_error(&self) -> BlkError {
        if self.lifecycle_gate.lock_irqsave().phase == DevicePhase::Ready {
            BlkError::Retry
        } else {
            BlkError::Io
        }
    }

    pub(super) fn published_device_info(&self) -> DeviceInfo {
        self.device_info.lock_irqsave().published()
    }

    pub(super) fn enter_data_submissions(
        &self,
        count: usize,
        admission: SubmissionAdmission,
    ) -> Result<(), BlkError> {
        loop {
            if self.lifecycle_gate.lock_irqsave().try_admit_data(count)? {
                return Ok(());
            }
            {
                if admission.cannot_wait() {
                    return Err(BlkError::Retry);
                }
                self.data_gate_waiters
                    .wait_while(|| {
                        let gate = self.lifecycle_gate.lock_irqsave();
                        gate.flush_active && gate.phase == DevicePhase::Ready
                    })
                    .map_err(|_| BlkError::Other("block runtime adapter is not installed"))?;
            }
        }
    }

    pub(super) fn begin_flush_barrier(
        &self,
        admission: SubmissionAdmission,
    ) -> Result<(), BlkError> {
        loop {
            if self
                .lifecycle_gate
                .lock_irqsave()
                .try_admit_flush()?
                .is_some()
            {
                break;
            }
            if admission.cannot_wait() {
                return Err(BlkError::Retry);
            }
            self.flush_gate_waiters
                .wait_while(|| {
                    let gate = self.lifecycle_gate.lock_irqsave();
                    gate.flush_active && gate.phase == DevicePhase::Ready
                })
                .map_err(|_| BlkError::Other("block runtime adapter is not installed"))?;
        }
        while self.lifecycle_gate.lock_irqsave().active_data != 0 {
            let result = if !self
                .lifecycle_gate
                .lock_irqsave()
                .phase
                .can_finish_submission()
            {
                Err(BlkError::Io)
            } else if admission.cannot_wait() {
                Err(BlkError::Retry)
            } else {
                self.data_drain_waiters
                    .wait_while(|| {
                        let gate = self.lifecycle_gate.lock_irqsave();
                        gate.active_data != 0 && gate.phase.can_finish_submission()
                    })
                    .map_err(|_| BlkError::Other("block runtime adapter is not installed"))
            };
            if let Err(error) = result {
                self.release_submission_admission(RequestOp::Flush, 1);
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn release_submission_admission(&self, op: RequestOp, count: usize) {
        let (data_drained, submissions_drained) = {
            let mut gate = self.lifecycle_gate.lock_irqsave();
            if op == RequestOp::Flush {
                gate.flush_active = false;
            } else {
                gate.active_data = gate.active_data.saturating_sub(count);
            }
            (
                gate.active_data == 0 && gate.flush_active,
                gate.phase == DevicePhase::Draining && gate.active_data == 0 && !gate.flush_active,
            )
        };
        if data_drained || submissions_drained {
            self.data_drain_waiters.notify_all();
        }
        if data_drained {
            self.admission_async_waiters.notify_all();
        }
        if op == RequestOp::Flush {
            self.notify_flush_gate_released();
        }
    }

    pub(super) fn install_update(
        self: &Arc<Self>,
        update: &mut ControllerUpdate,
        controller: Arc<ControllerPort>,
    ) -> Result<Vec<usize>, BlkError> {
        let mut transaction = InstallUpdateTransaction::new(
            self,
            update.take_queues(),
            update.take_irq_endpoints(),
            update.take_device_info(),
            update.controller_state(),
            controller,
        );
        transaction.prepare()?;
        transaction.commit()
    }

    fn register_endpoint(
        &self,
        endpoint: IrqEndpoint,
        hctxs: &[Arc<Hctx>],
    ) -> Result<InstalledIrqRegistration, BlkError> {
        let source_id = endpoint.source_id();
        let queue_mask = endpoint.queue_mask();
        let valid_queue_bits = hctxs
            .iter()
            .filter(|hctx| hctx.id() < u64::BITS as usize)
            .fold(0u64, |bits, hctx| bits | (1u64 << hctx.id()));
        if queue_mask.bits() & !valid_queue_bits != 0 {
            return Err(BlkError::InvalidRequest);
        }
        let target_count = hctxs
            .iter()
            .filter(|hctx| queue_mask.contains(hctx.id()))
            .count();
        let mut targets = Vec::new();
        let mut hctx_tokens = Vec::new();
        targets
            .try_reserve(target_count)
            .map_err(|_| BlkError::NoMemory)?;
        hctx_tokens
            .try_reserve(target_count)
            .map_err(|_| BlkError::NoMemory)?;
        for hctx in hctxs {
            if queue_mask.contains(hctx.id()) {
                let (target, token) = hctx.prepare_irq_target(source_id);
                targets.push(target);
                hctx_tokens.push(token);
            }
        }
        if !queue_mask.is_empty() && targets.is_empty() {
            return Err(BlkError::NotSupported);
        }
        let irq = self
            .irq_sources
            .iter()
            .find(|source| source.source_id == source_id)
            .map(|source| source.irq)
            .ok_or(BlkError::NotSupported)?;
        let (controller_target, controller_token) = self.controller.prepare_irq_target(source_id);
        let registration = register_block_irq(
            format!("{}/irq-{source_id}", self.name),
            irq,
            BlockIrqAction::new(endpoint.into_handler(), targets)
                .with_controller_target(controller_target),
        )
        .map_err(|_| BlkError::Io)?;
        info!(
            "block device {} IRQ source {} ({irq:?}) for queue mask {:#x}",
            self.name,
            source_id,
            queue_mask.bits()
        );
        Ok(InstalledIrqRegistration {
            registration,
            hctx_tokens,
            controller_token,
        })
    }

    pub(super) fn group_irq_target(
        &self,
        member_id: usize,
        source_id: usize,
    ) -> Result<(GroupIrqMemberTarget, Vec<HctxIrqToken>, ControllerIrqToken), BlkError> {
        let hctxs = self.hctxs.lock_irqsave();
        let mut targets = Vec::new();
        let mut hctx_tokens = Vec::new();
        targets
            .try_reserve(hctxs.len())
            .map_err(|_| BlkError::NoMemory)?;
        hctx_tokens
            .try_reserve(hctxs.len())
            .map_err(|_| BlkError::NoMemory)?;
        for hctx in hctxs.iter() {
            let (target, token) = hctx.prepare_irq_target(source_id);
            targets.push(target);
            hctx_tokens.push(token);
        }
        let (controller_target, controller_token) = self.controller.prepare_irq_target(source_id);
        Ok((
            GroupIrqMemberTarget::new(member_id, targets, Some(controller_target)),
            hctx_tokens,
            controller_token,
        ))
    }

    pub(super) fn reserve_group_irq_targets(&self, additional: usize) -> Result<(), BlkError> {
        let hctxs = self.hctxs.lock_irqsave();
        for hctx in hctxs.iter() {
            hctx.reserve_irq_targets(additional)?;
        }
        self.controller.reserve_irq_targets(additional)
    }

    pub(super) fn wait_until_ready(&self, timeout: Duration) -> Result<(), BlkError> {
        let deadline = wall_time().saturating_add(timeout);
        loop {
            match self.state.load(Ordering::Acquire) {
                DEVICE_READY => return Ok(()),
                DEVICE_FAILED | DEVICE_STOPPED => return Err(BlkError::Io),
                _ => {}
            }
            let now = wall_time();
            if now >= deadline {
                self.mark_failed();
                return Err(BlkError::Io);
            }
            if self.state_notification.wait_timeout(deadline - now)
                && self.state.load(Ordering::Acquire) != DEVICE_READY
            {
                self.mark_failed();
                return Err(BlkError::Io);
            }
        }
    }

    pub(super) fn online_smp(&self) -> Result<(), BlkError> {
        // Start may publish provisional queues while card/controller discovery
        // continues asynchronously. CPU readiness does not imply device
        // readiness, even when only one CPU is online. Reuse the existing
        // bounded notification wait before issuing the queue expansion event.
        self.wait_until_ready(CONTROLLER_TRANSITION_TIMEOUT)
            .inspect_err(|error| {
                error!(
                    "block device {} not ready before queue expansion: {error:?}",
                    self.name
                );
            })?;
        let cpus = runtime_ops()
            .map_err(|_| BlkError::Other("block runtime adapter is not installed"))?
            .online_cpu_count()
            .max(1);
        let target = cpus.min(self.max_io_queues).min(MAX_RUNTIME_HCTX);
        let state = match self.controller.call(ControllerEvent::OnlineSmp {
            target_queues: target,
        }) {
            Ok(state) => state,
            Err(error) => {
                self.shutdown();
                return Err(error);
            }
        };
        let ready_hctxs = self
            .lifecycle_gate
            .lock_irqsave()
            .submission_ready_hctx_count;
        if state == ControllerState::Ready && ready_hctxs >= target {
            info!(
                "block device {} online with {} hctxs across {} CPUs",
                self.name, ready_hctxs, cpus
            );
            Ok(())
        } else {
            Err(BlkError::Io)
        }
    }

    pub(super) fn shutdown(&self) -> usize {
        match self.shutdown_result() {
            Ok(count) => count,
            Err(error) => {
                warn!("block device {} shutdown failed: {error:?}", self.name);
                0
            }
        }
    }

    pub(super) fn shutdown_result(&self) -> BlockResult<usize> {
        if !self.claim_teardown()? {
            return self.finalize_terminal_controller();
        }
        self.notify_all_barrier_waiters();

        let hctxs = self.hctxs.lock_irqsave().clone();
        for hctx in &hctxs {
            hctx.seal_submission_channels();
        }
        let cpu_channels = core::mem::take(&mut *self.cpu_channels.lock_irqsave());
        for channel in cpu_channels {
            channel.channel.close();
        }
        let quiesce_state = match self.controller.call(ControllerEvent::QuiesceIrqs) {
            Ok(state) => state,
            Err(_) if self.controller.terminal_confirmed() => ControllerState::Shutdown,
            Err(error) => {
                warn!("{}: controller IRQ quiesce failed: {error:?}", self.name);
                quiesce_hctxs(&hctxs);
                return self.finish_teardown(Err(error.into()));
            }
        };

        let registrations = core::mem::take(&mut *self.irq_registrations.lock_irqsave());
        let count = registrations.len();
        if let Err(error) = disable_registrations(&registrations) {
            warn!("{}: IRQ synchronization failed: {error:?}", self.name);
            *self.irq_registrations.lock_irqsave() = registrations;
            quiesce_hctxs(&hctxs);
            return self.finish_teardown(Err(error));
        }
        drop(registrations);
        self.set_teardown_stage(TeardownStage::IrqsSynchronized);
        quiesce_hctxs(&hctxs);

        let controller_terminal = quiesce_state == ControllerState::Shutdown;
        if !controller_terminal {
            match self.controller.call(ControllerEvent::Shutdown) {
                Ok(ControllerState::Shutdown) => {}
                Ok(state) => {
                    warn!("block controller shutdown was not confirmed: {state:?}");
                    return self.finish_teardown(Err(BlockError::Io));
                }
                Err(_) if self.controller.terminal_confirmed() => {}
                Err(error) => {
                    warn!("{}: controller shutdown failed: {error:?}", self.name);
                    self.controller.commands.close();
                    self.retain_terminal_device_resources();
                    return self.finish_terminal_teardown(Err(error.into()));
                }
            }
        }
        self.set_teardown_stage(TeardownStage::ControllerStopped);
        self.controller.commands.close();

        // Joining proves the worker has handed back the controller object;
        // it does not release the controller. Queue termination decides
        // whether the controller can be dropped or must be retained.
        self.join_controller_worker();

        let owned_hctxs = core::mem::take(&mut *self.hctxs.lock_irqsave());
        let detached_queues = core::mem::take(&mut *self.detached_queues.lock_irqsave());
        let termination = terminate_queues(owned_hctxs, detached_queues);
        if let Some(error) = termination.error {
            let QueueTermination { hctxs, queues, .. } = termination;
            self.with_retained(|resources| {
                resources.retain_hctxs(hctxs);
                resources.retain_queues(queues);
            });
            self.set_teardown_stage(TeardownStage::Retained);
            self.settle_controller_owner(false);
            return self.finish_terminal_teardown(Err(BlockError::from(error)));
        }
        self.set_teardown_stage(TeardownStage::QueuesTerminated);
        self.settle_controller_owner(true);
        self.finish_terminal_teardown(Ok(count))
    }

    /// Retains controller, queue contexts and detached queues after a
    /// terminal controller shutdown failure. The worker exits on this path,
    /// so join it before transferring the controller owner explicitly.
    fn retain_terminal_device_resources(&self) {
        self.join_controller_worker();
        let hctxs = core::mem::take(&mut *self.hctxs.lock_irqsave());
        let queues = core::mem::take(&mut *self.detached_queues.lock_irqsave());
        let owner = self.controller.take_controller_owner();
        self.with_retained(|resources| {
            resources.retain_hctxs(hctxs);
            resources.retain_queues(queues);
            if let Some(owner) = owner {
                resources.retain_controller_owner(owner);
            }
        });
        self.set_teardown_stage(TeardownStage::Retained);
    }

    fn claim_teardown(&self) -> BlockResult<bool> {
        loop {
            let mut gate = self.lifecycle_gate.lock_irqsave();
            if gate.teardown_in_progress {
                drop(gate);
                self.shutdown_waiters
                    .wait_while(|| self.lifecycle_gate.lock_irqsave().teardown_in_progress)?;
                continue;
            }
            if gate.phase == DevicePhase::Stopped {
                return Ok(false);
            }
            self.begin_teardown(&mut gate);
            return Ok(true);
        }
    }

    pub(super) fn shutdown_from_controller(&self) {
        let mut gate = self.lifecycle_gate.lock_irqsave();
        if gate.teardown_in_progress || gate.phase == DevicePhase::Stopped {
            return;
        }
        self.begin_teardown(&mut gate);
        drop(gate);
        self.notify_all_barrier_waiters();
        let hctxs = self.hctxs.lock_irqsave().clone();
        for hctx in &hctxs {
            hctx.seal_submission_channels();
        }
        let channels = core::mem::take(&mut *self.cpu_channels.lock_irqsave());
        for channel in channels {
            channel.channel.close();
        }
        let registrations = core::mem::take(&mut *self.irq_registrations.lock_irqsave());
        let count = registrations.len();
        if let Err(error) = disable_registrations(&registrations) {
            warn!("{}: IRQ synchronization failed: {error:?}", self.name);
            *self.irq_registrations.lock_irqsave() = registrations;
            quiesce_hctxs(&hctxs);
            let _ = self.finish_teardown(Err(error));
            return;
        }
        drop(registrations);
        self.set_teardown_stage(TeardownStage::IrqsSynchronized);
        quiesce_hctxs(&hctxs);
        self.set_teardown_stage(TeardownStage::ControllerStopped);
        let owned_hctxs = core::mem::take(&mut *self.hctxs.lock_irqsave());
        let detached_queues = core::mem::take(&mut *self.detached_queues.lock_irqsave());
        let termination = terminate_queues(owned_hctxs, detached_queues);
        if let Some(error) = termination.error {
            let QueueTermination { hctxs, queues, .. } = termination;
            self.with_retained(|resources| {
                resources.retain_hctxs(hctxs);
                resources.retain_queues(queues);
            });
            self.set_teardown_stage(TeardownStage::Retained);
            let _: BlockResult<()> = self.finish_terminal_teardown(Err(BlockError::from(error)));
            return;
        }
        self.set_teardown_stage(TeardownStage::QueuesTerminated);
        let _ = self.finish_terminal_teardown(Ok(count));
    }

    fn begin_teardown(&self, gate: &mut LifecycleGateState) {
        gate.phase = DevicePhase::Stopping;
        gate.submission_ready_hctx_count = 0;
        gate.teardown_in_progress = true;
        gate.teardown_stage = TeardownStage::Started;
        self.state.store(DEVICE_STOPPED, Ordering::Release);
        self.accepting.store(false, Ordering::Release);
    }

    fn finish_teardown(&self, result: BlockResult<usize>) -> BlockResult<usize> {
        {
            let mut gate = self.lifecycle_gate.lock_irqsave();
            gate.teardown_in_progress = false;
            if result.is_ok() {
                gate.phase = DevicePhase::Stopped;
            }
        }
        self.shutdown_waiters.notify_all();
        result
    }

    fn finish_terminal_teardown<T>(&self, result: BlockResult<T>) -> BlockResult<T> {
        let error = result.as_ref().err().copied();
        let terminal_error = {
            let mut gate = self.lifecycle_gate.lock_irqsave();
            gate.phase = DevicePhase::Stopped;
            gate.teardown_in_progress = false;
            if gate.terminal_teardown_error.is_none() {
                gate.terminal_teardown_error = error;
            }
            gate.terminal_teardown_error
        };
        self.shutdown_waiters.notify_all();
        terminal_error.map_or(result, Err)
    }

    pub(super) fn terminal_teardown_error(&self) -> Option<BlockError> {
        self.lifecycle_gate.lock_irqsave().terminal_teardown_error
    }
}

/// Queue that will carry one request, with the DMA capability it publishes.
pub(super) struct SelectedQueue {
    info: QueueInfo,
    dma: DeviceDma,
}

impl SelectedQueue {
    /// Limits the queue currently publishes, including the device geometry.
    pub(super) fn info(&self) -> QueueInfo {
        self.info
    }

    /// Immutable device capability of the queue this snapshot selected.
    pub(super) fn dma(&self) -> &DeviceDma {
        &self.dma
    }
}

#[derive(Clone)]
pub(super) struct CpuSubmissionChannel {
    pub(super) hctx: Arc<Hctx>,
    pub(super) channel: Arc<BoundedChannel<Submission>>,
}

#[cfg(test)]
pub(super) fn create_cpu_channels(
    hctxs: &[Arc<Hctx>],
    online_cpus: usize,
) -> Result<Vec<CpuSubmissionChannel>, BlkError> {
    if hctxs.is_empty() || online_cpus == 0 {
        return Err(BlkError::InvalidRequest);
    }
    let mut channels = Vec::with_capacity(online_cpus);
    for cpu in 0..online_cpus {
        let hctx = Arc::clone(&hctxs[cpu % hctxs.len()]);
        let channel = hctx.add_submission_channel()?;
        channels.push(CpuSubmissionChannel { hctx, channel });
    }
    Ok(channels)
}

impl HctxObserver for DeviceInner {
    fn request_completed(&self, op: RequestOp) {
        self.release_submission_admission(op, 1);
    }

    fn hctx_failed(&self, _hctx_id: usize, error: BlkError) {
        // A request watchdog can win the race with the runtime drain deadline.
        // Returning its DMA via forced shutdown does not undo that timeout.
        if error == BlkError::TimedOut {
            let mut gate = self.lifecycle_gate.lock_irqsave();
            if gate.phase != DevicePhase::Stopped {
                gate.terminal_teardown_error
                    .get_or_insert(BlockError::TimedOut);
            }
        }
        self.mark_failed();
    }
}

pub(super) struct DeviceInfoEpoch {
    published: DeviceInfo,
    frozen: bool,
}

impl DeviceInfoEpoch {
    pub(super) const fn new(published: DeviceInfo) -> Self {
        Self {
            published,
            frozen: false,
        }
    }

    pub(super) const fn published(&self) -> DeviceInfo {
        self.published
    }

    pub(super) fn observe(&mut self, observed: DeviceInfo) -> Result<(), BlkError> {
        if self.frozen && observed != self.published {
            return Err(BlkError::InvalidRequest);
        }
        self.published = observed;
        Ok(())
    }

    pub(super) fn freeze(&mut self) {
        self.frozen = true;
    }
}

impl DeviceInner {
    fn notify_flush_gate_released(&self) {
        self.data_gate_waiters.notify_all();
        self.flush_gate_waiters.notify_one();
        self.admission_async_waiters.notify_all();
    }

    pub(super) fn notify_all_barrier_waiters(&self) {
        self.data_gate_waiters.notify_all();
        self.flush_gate_waiters.notify_all();
        self.data_drain_waiters.notify_all();
        self.admission_async_waiters.notify_all();
    }
}

struct CleanupBundle {
    device: Arc<DeviceInner>,
    registrations: Vec<InstalledIrqRegistration>,
    prepared_hctxs: Vec<PreparedHctx>,
    channels: Vec<CpuSubmissionChannel>,
    queues: Vec<Box<dyn HardwareQueue>>,
}

impl CleanupBundle {
    fn from_transaction(transaction: &mut InstallUpdateTransaction) -> Self {
        Self {
            device: Arc::clone(&transaction.device),
            registrations: core::mem::take(&mut transaction.registrations),
            prepared_hctxs: core::mem::take(&mut transaction.prepared_hctxs),
            channels: transaction.new_cpu_channels.take().unwrap_or_default(),
            queues: core::mem::take(&mut transaction.queues),
        }
    }

    fn cleanup(mut self) -> Result<(), BlkError> {
        let irq_result = disable_registrations(&self.registrations);
        for channel in self.channels {
            channel.channel.close();
        }
        for prepared in self.prepared_hctxs {
            if let Some(queue) = prepared.abort() {
                self.queues.push(queue);
            }
        }

        if irq_result.is_err() {
            self.device
                .irq_registrations
                .lock_irqsave()
                .extend(self.registrations);
        }
        let mut detached = self.device.detached_queues.lock_irqsave();
        if detached.try_reserve(self.queues.len()).is_err() {
            core::mem::forget(self.queues);
            drop(detached);
            return Err(BlkError::NoMemory);
        }
        detached.extend(self.queues);
        drop(detached);
        if irq_result.is_err() {
            Err(BlkError::Io)
        } else {
            Ok(())
        }
    }
}

struct InstallUpdateTransaction {
    device: Arc<DeviceInner>,
    queues: Vec<Box<dyn HardwareQueue>>,
    endpoints: Vec<IrqEndpoint>,
    device_info: Option<DeviceInfo>,
    state: ControllerState,
    controller: Arc<ControllerPort>,
    existing_ready_hctx_count: usize,
    candidates: Vec<Arc<Hctx>>,
    prepared_hctxs: Vec<PreparedHctx>,
    registrations: Vec<InstalledIrqRegistration>,
    new_cpu_channels: Option<Vec<CpuSubmissionChannel>>,
    old_cpu_channels: Vec<CpuSubmissionChannel>,
    rearm_sources: Vec<usize>,
    activated: Vec<ActivatedHctx>,
}

impl InstallUpdateTransaction {
    fn new(
        device: &Arc<DeviceInner>,
        queues: Vec<Box<dyn HardwareQueue>>,
        endpoints: Vec<IrqEndpoint>,
        device_info: Option<DeviceInfo>,
        state: ControllerState,
        controller: Arc<ControllerPort>,
    ) -> Self {
        Self {
            device: Arc::clone(device),
            queues,
            endpoints,
            device_info,
            state,
            controller,
            existing_ready_hctx_count: 0,
            candidates: Vec::new(),
            prepared_hctxs: Vec::new(),
            registrations: Vec::new(),
            new_cpu_channels: None,
            old_cpu_channels: Vec::new(),
            rearm_sources: Vec::new(),
            activated: Vec::new(),
        }
    }

    fn prepare(&mut self) -> Result<(), BlkError> {
        let teardown_started = self
            .device
            .lifecycle_gate
            .lock_irqsave()
            .phase
            .teardown_started();
        if teardown_started && (!self.queues.is_empty() || !self.endpoints.is_empty()) {
            return Err(self.fail(BlkError::Io));
        }
        let ops =
            runtime_ops().map_err(|_| BlkError::Other("block runtime adapter is not installed"))?;
        let online_cpus = ops.online_cpu_count().max(1);
        let queue_count = self.queues.len();
        if self
            .device
            .detached_queues
            .lock_irqsave()
            .try_reserve(queue_count)
            .is_err()
        {
            core::mem::forget(core::mem::take(&mut self.queues));
            return Err(BlkError::NoMemory);
        }
        if self
            .device
            .hctxs
            .lock_irqsave()
            .try_reserve(queue_count)
            .is_err()
        {
            return Err(self.fail(BlkError::NoMemory));
        }
        if self
            .device
            .irq_registrations
            .lock_irqsave()
            .try_reserve(self.endpoints.len())
            .is_err()
        {
            return Err(self.fail(BlkError::NoMemory));
        }
        if self.prepared_hctxs.try_reserve(queue_count).is_err()
            || self.activated.try_reserve(queue_count).is_err()
            || self
                .registrations
                .try_reserve(self.endpoints.len())
                .is_err()
            || self
                .rearm_sources
                .try_reserve(self.endpoints.len())
                .is_err()
        {
            return Err(self.fail(BlkError::NoMemory));
        }
        self.existing_ready_hctx_count = self
            .device
            .lifecycle_gate
            .lock_irqsave()
            .submission_ready_hctx_count;
        let existing = self.device.hctxs.lock_irqsave();
        if self.existing_ready_hctx_count > existing.len() {
            drop(existing);
            return Err(self.fail(BlkError::Io));
        }
        let Some(candidate_count) = existing.len().checked_add(queue_count) else {
            drop(existing);
            return Err(self.fail(BlkError::InvalidRequest));
        };
        if self.candidates.try_reserve(candidate_count).is_err() {
            drop(existing);
            return Err(self.fail(BlkError::NoMemory));
        }
        self.candidates.extend(existing.iter().cloned());
        drop(existing);
        let observer_arc: Arc<dyn HctxObserver> = self.device.clone();
        let observer = Arc::downgrade(&observer_arc);
        let event_port: Arc<dyn ControllerEventPort> = self.controller.clone();
        while !self.queues.is_empty() {
            let queue = self.queues.remove(0);
            let queue_id = queue.id();
            if self.candidates.iter().any(|hctx| hctx.id() == queue_id)
                || self.prepared_hctxs.iter().any(|hctx| hctx.id() == queue_id)
            {
                self.queues.insert(0, queue);
                return Err(self.fail(BlkError::InvalidRequest));
            }
            let slot = (self.candidates.len() + self.prepared_hctxs.len()) % online_cpus;
            let cpu = ops.worker_cpu(slot);
            match Hctx::prepare(queue, cpu, observer.clone(), Arc::clone(&event_port)) {
                Ok(hctx) => {
                    // Caches, batches and the prepare/submit pair may each
                    // select a different queue of this device, so every
                    // published queue must resolve the same DMA scope. A batch
                    // that would mix scopes is rejected as a whole.
                    let foreign_scope = self
                        .candidates
                        .iter()
                        .chain(self.prepared_hctxs.iter().map(|prepared| prepared.hctx()))
                        .any(|published| !published.dma().same_scope(hctx.hctx().dma()));
                    self.prepared_hctxs.push(hctx);
                    if foreign_scope {
                        // The rejected queue is never published, so the device
                        // keeps the scope of the queues it already serves.
                        return Err(self.fail(BlkError::InvalidRequest));
                    }
                }
                Err(start_error) => {
                    let (error, queue) = start_error.into_parts();
                    self.queues.insert(0, queue);
                    return Err(self.fail(error));
                }
            }
        }
        self.candidates.extend(
            self.prepared_hctxs
                .iter()
                .map(|hctx| Arc::clone(hctx.hctx())),
        );

        let target_reservation = self.candidates.iter().try_for_each(|hctx| {
            let additional = self
                .endpoints
                .iter()
                .filter(|endpoint| endpoint.queue_mask().contains(hctx.id()))
                .count();
            hctx.reserve_irq_targets(additional)
        });
        if let Err(error) = target_reservation {
            return Err(self.fail(error));
        }
        if let Err(error) = self.controller.reserve_irq_targets(self.endpoints.len()) {
            return Err(self.fail(error));
        }

        for endpoint in core::mem::take(&mut self.endpoints) {
            self.rearm_sources.push(endpoint.source_id());
            match self.device.register_endpoint(endpoint, &self.candidates) {
                Ok(registration) => self.registrations.push(registration),
                Err(error) => return Err(self.fail(error)),
            }
        }
        let channels_installable = {
            let gate = self.device.lifecycle_gate.lock_irqsave();
            !gate.phase.teardown_started()
        };
        let rebuild = channels_installable
            && self.state == ControllerState::Ready
            && !self.candidates.is_empty()
            && (self.candidates.len() != self.existing_ready_hctx_count
                || self.device.cpu_channels.lock_irqsave().len() != online_cpus);
        if rebuild {
            let mut channels: Vec<CpuSubmissionChannel> = Vec::new();
            if channels.try_reserve(online_cpus).is_err() {
                return Err(self.fail(BlkError::NoMemory));
            }
            let candidate_count = self.candidates.len();
            for (index, hctx) in self.candidates.iter().enumerate() {
                let additional = online_cpus / candidate_count
                    + usize::from(index < online_cpus % candidate_count);
                if let Err(error) = hctx.reserve_submission_channels(additional) {
                    return Err(self.fail(error));
                }
            }
            for cpu in 0..online_cpus {
                let hctx = Arc::clone(&self.candidates[cpu % self.candidates.len()]);
                let channel = match hctx.new_submission_channel() {
                    Ok(channel) => channel,
                    Err(error) => {
                        for channel in channels {
                            channel.channel.close();
                        }
                        return Err(self.fail(error));
                    }
                };
                channels.push(CpuSubmissionChannel { hctx, channel });
            }
            self.new_cpu_channels = Some(channels);
        }
        for registration in &mut self.registrations {
            if registration.enable().is_err() {
                return Err(self.fail(BlkError::Io));
            }
        }
        Ok(())
    }

    fn commit(mut self) -> Result<Vec<usize>, BlkError> {
        let ready = self.state == ControllerState::Ready;
        let mut channels_rebuilt = false;
        {
            let mut gate = self.device.lifecycle_gate.lock_irqsave();
            if gate.phase.teardown_started() {
                if !self.prepared_hctxs.is_empty() || !self.registrations.is_empty() {
                    drop(gate);
                    return Err(self.fail(BlkError::Io));
                }
                if self
                    .device_info
                    .is_some_and(|info| info != self.device.device_info.lock_irqsave().published())
                {
                    drop(gate);
                    return Err(self.fail(BlkError::InvalidRequest));
                }
                drop(gate);
                return Ok(self.rearm_sources);
            }
            if gate.phase == DevicePhase::Failed && ready {
                drop(gate);
                return Err(self.fail(BlkError::Io));
            }
            if ready && self.candidates.is_empty() {
                drop(gate);
                return Err(self.fail(BlkError::Io));
            }
            if gate.submission_ready_hctx_count != self.existing_ready_hctx_count {
                drop(gate);
                return Err(self.fail(BlkError::Io));
            }
            if let Some(info) = self.device_info.take() {
                let observe_result = self.device.device_info.lock_irqsave().observe(info);
                if let Err(error) = observe_result {
                    drop(gate);
                    return Err(self.fail(error));
                }
            }
            if ready {
                for hctx in &self.candidates {
                    hctx.freeze_queue_info();
                }
                self.device.device_info.lock_irqsave().freeze();
            }

            self.device.hctxs.lock_irqsave().extend(
                self.prepared_hctxs
                    .iter()
                    .map(|hctx| Arc::clone(hctx.hctx())),
            );
            if let Some(new_channels) = self.new_cpu_channels.take() {
                let old =
                    core::mem::replace(&mut *self.device.cpu_channels.lock_irqsave(), new_channels);
                self.old_cpu_channels = old;
                channels_rebuilt = true;
                let channels = self.device.cpu_channels.lock_irqsave();
                for channel in channels.iter() {
                    channel
                        .hctx
                        .install_submission_channel_committed(Arc::clone(&channel.channel));
                }
            }
            self.device
                .irq_registrations
                .lock_irqsave()
                .extend(self.registrations.drain(..));
            if ready {
                gate.phase = DevicePhase::Ready;
                gate.submission_ready_hctx_count = self.candidates.len();
                self.device.state.store(DEVICE_READY, Ordering::Release);
                self.device.accepting.store(true, Ordering::Release);
            }

            for prepared in self.prepared_hctxs.drain(..) {
                self.activated.push(prepared.activate());
            }
        }

        for channel in self.old_cpu_channels.drain(..) {
            channel.channel.close();
        }
        if channels_rebuilt {
            for hctx in &self.candidates {
                hctx.notify_submission_channels_changed();
            }
        }
        for activated in &self.activated {
            activated.notify_worker();
        }
        self.device.state_notification.notify();
        Ok(self.rearm_sources)
    }

    fn fail(&mut self, error: BlkError) -> BlkError {
        match CleanupBundle::from_transaction(self).cleanup() {
            Ok(()) => error,
            Err(cleanup_error) => cleanup_error,
        }
    }
}
