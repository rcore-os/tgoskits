use alloc::{boxed::Box, string::ToString, sync::Arc, vec::Vec};
use core::fmt;

use ax_sync::MutexGuard;
use axdevice_base::{DeviceContext, DeviceError, DeviceId, DeviceResult, RoutedDeviceGrant};

use super::{
    super::{PciBdf, PciError, ResolvedPciTopology, capability::PARTIAL_EFFECT_ACCESS},
    DeviceManagerResult, EndpointRouteToken, PciBarAccess, PciRootBinding,
    cleanup::PciBindingLease,
    endpoint::{
        BarAssignment, EndpointIrqTransitionPermit, LegacyPciEndpointContext,
        OwnerPciEndpointContext, PciEndpointContext, PciFunction, RoutedPciEndpointContext,
    },
    lifecycle::{
        BindingLifecycleState, PendingIrqWithdrawal, retry_pending_irq_withdrawals,
        transfer_pending_irq_withdrawals,
    },
    pci_config_error,
    routing::ENDPOINT_SUSPEND_ROLLBACK_FAILED,
};
use crate::{
    AccessWidth, DeviceManagerError, DeviceNodeId,
    pci::root::{
        PciConfigReadOutcome, PciConfigWriteChange, PciConfigWriteOutcome,
        PciConfigWriteTransaction,
    },
};

impl PciRootBinding {
    /// Runs one runtime-owned endpoint poll while its current IRQ admission is held.
    pub(crate) fn with_endpoint_irq_permit(
        &self,
        device: DeviceId,
        callback: &mut dyn FnMut() -> DeviceManagerResult,
    ) -> DeviceManagerResult {
        let _permit = self
            .router
            .acquire_irq_permit(device)
            .map_err(DeviceManagerError::Device)?;
        // Admit each poll against the root-owned current Command register,
        // just as BAR notification dispatch snapshots BME. A disabled
        // function keeps its deferred work until a later admitted poll.
        if !self.root.endpoint_bus_master_enabled(device) {
            return Ok(());
        }
        callback()
    }

    pub(super) fn queue_irq_withdrawal(&self, withdrawal: PendingIrqWithdrawal) {
        self.pending_irq_withdrawals.lock().push(withdrawal);
    }

    fn has_pending_irq_withdrawal(&self, device: DeviceId) -> bool {
        self.pending_irq_withdrawals
            .lock()
            .iter()
            .any(|withdrawal| withdrawal.device == device)
    }

    fn rollback_unpublished_endpoint(
        &self,
        token: &EndpointRouteToken,
        function: Arc<dyn PciFunction>,
    ) {
        let admission = token.admission.clone();
        drop(self.router.invalidate(token));
        let mut permit = EndpointIrqTransitionPermit { _private: () };
        if let Err(error) = function.withdraw_irq(&mut permit) {
            self.queue_irq_withdrawal(PendingIrqWithdrawal {
                device: token.device_id(),
                function,
                admission,
            });
            warn!(
                "PCI endpoint {} rollback could not withdraw its IRQ source: {}",
                token.device_id().as_u32(),
                error
            );
        }
    }

    pub(crate) fn matches_topology(&self, topology: &Arc<ResolvedPciTopology>) -> bool {
        Arc::ptr_eq(self.root.topology_arc(), topology)
    }

    /// Resets every route of this root back to power-on state, including
    /// endpoint-owned state through `PciFunction::reset`.
    pub fn reset(&self) -> DeviceManagerResult {
        self.reset_lifecycle()
    }

    pub(crate) fn reset_lifecycle(&self) -> DeviceManagerResult {
        self.reject_same_thread_config_lifecycle_reentry("reset PCI root binding")?;
        let operation = self.begin_reset_operation()?;
        let result = self.reset_routes();
        if result.is_err() {
            if let Err(error) = operation.finish_reset_failure() {
                warn!("PCI reset failure handoff could not complete: {error}");
            }
            return result;
        }
        operation.finish_reset()
    }

    /// Quiesces the PCI root and every bound endpoint for a VM suspend.
    ///
    /// Routes are first closed and in-flight endpoint claims drained, then each
    /// endpoint child is asked to stop its worker/DMA activity. When the
    /// endpoint children restore themselves the root reopens its admissions and
    /// returns to its entry state; when a compensating resume also fails the
    /// root stays fail-closed with the offending endpoint still quiesced.
    pub(crate) fn suspend_lifecycle(&self) -> DeviceManagerResult {
        if let Err(error) = self.router.close_admissions_and_drain() {
            self.reopen_running_admissions();
            return Err(error);
        }
        match self.router.suspend_endpoints() {
            Ok(()) => Ok(()),
            Err(error) => {
                // Reopen admissions only when the endpoints were fully
                // restored. A failed compensation leaves an endpoint quiesced,
                // so the root must stay fail-closed instead of pretending to
                // run with a still-suspended child.
                let endpoints_restored = !matches!(
                    &error,
                    DeviceManagerError::InvalidState { operation, .. }
                        if *operation == ENDPOINT_SUSPEND_ROLLBACK_FAILED
                );
                if endpoints_restored {
                    self.reopen_running_admissions();
                }
                Err(error)
            }
        }
    }

    fn reopen_running_admissions(&self) {
        if self.is_running() {
            self.router.open_admissions();
        }
    }

    /// Re-opens the PCI root and every bound endpoint after a suspend.
    ///
    /// A terminal (stopping or dead) root is not re-opened; only a running
    /// root republishes endpoint admissions.
    pub(crate) fn resume_lifecycle(&self) -> DeviceManagerResult {
        if !self.is_running() {
            return Ok(());
        }
        self.router.resume_endpoints()?;
        self.router.open_admissions();
        Ok(())
    }

    /// Stops the PCI root: closes routes/admissions, waits for in-flight
    /// claims, then releases endpoint owners and their IRQ sources.
    ///
    /// This is the explicit, error-reporting teardown. Every step before
    /// [`LifecycleOperation::finish_stop`] must succeed before the binding is
    /// finished, so a failed stop leaves the endpoint hardware and its owners
    /// reachable for a later retry instead of a false success.
    pub(crate) fn stop_lifecycle(&self) -> DeviceManagerResult {
        self.reject_same_thread_config_lifecycle_reentry("stop PCI root binding")?;
        // A dead binding that no longer owns endpoint routes already released
        // its hardware, so repeating the stop is an idempotent success. A dead
        // binding that still owns routes failed earlier and must report that
        // failure instead of masking it.
        if self.lifecycle.lock().state == BindingLifecycleState::Dead {
            return if self.router.endpoint_functions().is_empty() {
                Ok(())
            } else {
                Err(DeviceManagerError::InvalidState {
                    operation: "stop PCI root binding",
                    detail: "PCI root teardown previously failed with endpoint owners still held"
                        .into(),
                })
            };
        }
        let mut lifecycle = self.begin_stop_operation();
        lifecycle.wait_for_claim()?;
        // Phase one: close route admissions and wait for in-flight claims. The
        // endpoint owners and their hardware are still held here. Route removal
        // follows the drain so it cannot invalidate a config transaction while
        // its routed callback/commit scope is still active.
        self.router.close_admissions_and_drain()?;
        self.root.unbind_all_routes();
        self.drain_pending_binding_withdrawals()?;
        // Phase two: join endpoint workers, then release their owners and
        // withdraw their IRQ sources.
        self.router.stop_endpoints()?;
        let (pending, drain_result) = self.router.invalidate_all();
        for withdrawal in pending {
            self.queue_irq_withdrawal(withdrawal);
        }
        drain_result?;
        retry_pending_irq_withdrawals(&self.pending_irq_withdrawals)?;
        self.drain_pending_binding_withdrawals()?;
        transfer_pending_irq_withdrawals(&self.pending_irq_withdrawals);
        lifecycle.finish_stop()
    }

    fn is_running(&self) -> bool {
        self.lifecycle.lock().state == BindingLifecycleState::Running
    }

    fn reject_same_thread_config_lifecycle_reentry(
        &self,
        operation: &'static str,
    ) -> DeviceManagerResult {
        if self.root.config_write_owned_by_current() {
            return Err(DeviceManagerError::InvalidState {
                operation,
                detail: "a PCI config callback cannot wait on its own delayed config transaction"
                    .into(),
            });
        }
        Ok(())
    }

    fn reset_routes(&self) -> DeviceManagerResult {
        let replacements = self.router.reset_admissions()?;
        let commands = self
            .root
            .reset_and_snapshot_commands()
            .map_err(DeviceManagerError::Pci)?;
        self.router.reset_endpoints(&commands)?;
        self.root.replace_endpoint_tokens(&replacements);
        Ok(())
    }

    pub(crate) fn bind_registered(
        self: &Arc<Self>,
        function_id: &DeviceNodeId,
        device: DeviceId,
        function: Arc<dyn PciFunction>,
        routed_grants: &mut Vec<RoutedDeviceGrant>,
    ) -> DeviceManagerResult<PciBindingLease> {
        self.bind_registered_inner(function_id, device, function, Some(routed_grants))
    }

    fn bind_registered_inner(
        self: &Arc<Self>,
        function_id: &DeviceNodeId,
        device: DeviceId,
        function: Arc<dyn PciFunction>,
        mut routed_grants: Option<&mut Vec<RoutedDeviceGrant>>,
    ) -> DeviceManagerResult<PciBindingLease> {
        self.validate_config_effect_contract(function_id, function.as_ref())?;
        if !function.resources().is_empty() {
            return Err(DeviceManagerError::InvalidConfig {
                operation: "bind PCI endpoint route",
                detail: alloc::format!(
                    "endpoint {} must not publish ordinary device resources",
                    function_id
                ),
            });
        }
        // This logical operation serializes binding with reset and teardown
        // without holding a lifecycle lock across endpoint behavior.
        let lifecycle = self.begin_binding_operation()?;
        if self.has_pending_irq_withdrawal(device) {
            return Err(DeviceManagerError::InvalidState {
                operation: "bind PCI endpoint route",
                detail: "the previous PCI endpoint IRQ withdrawal is still pending".into(),
            });
        }
        let reservation = self
            .root
            .reserve_endpoint_binding(function_id)
            .map_err(DeviceManagerError::Pci)?;
        let command = reservation.command();
        let token = self.router.activate(device, function.clone())?;
        let mut owner_context = OwnerPciEndpointContext { device_id: device };
        if let Err(error) = function.command_changed(command, &mut owner_context) {
            self.rollback_unpublished_endpoint(&token, function.clone());
            return Err(DeviceManagerError::Device(error));
        }
        let registered = routed_grants.is_some();
        if let Some(grants) = routed_grants.as_deref_mut() {
            grants.push(token.grant(false));
        }
        if let Err(error) = reservation.commit(token.clone()) {
            if registered && let Some(grants) = routed_grants {
                grants.pop();
            }
            self.rollback_unpublished_endpoint(&token, function);
            return Err(error.into());
        }
        // Direct-mapped BAR support: hand the resolved BAR table to the
        // endpoint before the lease is returned; a failing endpoint rolls
        // the whole bind back.
        if let Err(error) = function.notify_bar_assignment(&self.bar_assignments(function_id)) {
            if registered && let Some(grants) = routed_grants {
                grants.pop();
            }
            self.root.unbind_route_for_binding(&token);
            self.rollback_unpublished_endpoint(&token, function);
            return Err(DeviceManagerError::Device(error));
        }
        if let Err(error) = lifecycle.finish_restore() {
            // The route publication itself succeeded. Deferred withdrawals
            // remove their routes before reporting an IRQ cleanup failure, so
            // retain the new binding while the closed IRQ owner is retried.
            warn!("PCI binding completion could not finish deferred cleanup: {error}");
        }
        Ok(PciBindingLease {
            binding: self.clone(),
            token,
        })
    }

    /// Collects the resolved BAR table of one function for bind-time
    /// notification.
    fn bar_assignments(&self, function_id: &DeviceNodeId) -> Vec<BarAssignment> {
        self.root
            .topology()
            .function(function_id)
            .map(|function| {
                function
                    .bars()
                    .iter()
                    .map(|bar| BarAssignment::new(bar.index, bar.address, bar.size))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn validate_config_effect_contract(
        &self,
        function_id: &DeviceNodeId,
        function: &dyn PciFunction,
    ) -> DeviceManagerResult {
        let resolved = self.root.topology().function(function_id).ok_or_else(|| {
            DeviceManagerError::Pci(PciError::UnknownFunction {
                function: function_id.to_string(),
            })
        })?;
        let supported = function.supported_config_effects();

        for (index, effect) in supported.iter().enumerate() {
            if supported[..index].contains(effect) {
                return Err(DeviceManagerError::InvalidConfig {
                    operation: "bind PCI endpoint route",
                    detail: alloc::format!(
                        "endpoint {} advertises duplicate PCI config effect {}",
                        function_id,
                        effect.value()
                    ),
                });
            }
            if !resolved.capabilities().any(|capability| {
                capability
                    .effects()
                    .iter()
                    .any(|declared| declared.effect() == *effect)
            }) {
                return Err(DeviceManagerError::InvalidConfig {
                    operation: "bind PCI endpoint route",
                    detail: alloc::format!(
                        "endpoint {} advertises undeclared PCI config effect {}",
                        function_id,
                        effect.value()
                    ),
                });
            }
        }

        for capability in resolved.capabilities() {
            for declared in capability.effects() {
                if !supported.contains(&declared.effect()) {
                    return Err(DeviceManagerError::InvalidConfig {
                        operation: "bind PCI endpoint route",
                        detail: alloc::format!(
                            "endpoint {} does not support declared PCI config effect {}",
                            function_id,
                            declared.effect().value()
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    fn dispatch_legacy<T>(
        &self,
        token: &EndpointRouteToken,
        dma_enabled: bool,
        mut callback: impl FnMut(&Arc<dyn PciFunction>, &mut dyn PciEndpointContext) -> DeviceResult<T>,
    ) -> DeviceResult<T> {
        let lease = self.router.lease(token, dma_enabled)?;
        let mut context = LegacyPciEndpointContext {
            device_id: token.device_id(),
            admission: token.admission.clone(),
        };
        callback(&lease.endpoint, &mut context)
    }

    fn dispatch_with_context<T>(
        &self,
        token: &EndpointRouteToken,
        dma_enabled: bool,
        context: &mut dyn DeviceContext,
        mut callback: impl FnMut(&Arc<dyn PciFunction>, &mut dyn PciEndpointContext) -> DeviceResult<T>,
    ) -> DeviceResult<T> {
        let lease = self.router.lease(token, dma_enabled)?;
        let grant = lease.grant.clone();
        let admission = lease._admission.clone();
        let endpoint = lease.endpoint.clone();
        let mut result = None;
        let mut invoke = |nested: &mut dyn DeviceContext| {
            let mut endpoint_context = RoutedPciEndpointContext {
                inner: nested,
                admission: admission.clone(),
            };
            result = Some(callback(&endpoint, &mut endpoint_context));
            Ok(())
        };
        context.with_routed_device(&grant, &mut invoke)?;
        result.ok_or(DeviceError::InvalidState {
            operation: "dispatch PCI endpoint route",
            detail: "routed context callback did not execute".into(),
        })?
    }

    /// Dispatches a BAR read after root lookup and token validation.
    pub fn read_bar(&self, address: u64, width: AccessWidth) -> DeviceResult<u64> {
        let (token, route, command) = self
            .root
            .resolve_bound_bar(address, width)
            .ok_or(DeviceError::NotFound)?;
        self.dispatch_legacy(&token, command.bus_master_enable(), |endpoint, context| {
            endpoint.read_bar(PciBarAccess::new(route, command), context)
        })
    }

    /// Dispatches a BAR read through an authenticated runtime context.
    pub fn read_bar_with_context(
        &self,
        address: u64,
        width: AccessWidth,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult<u64> {
        let (token, route, command) = self
            .root
            .resolve_bound_bar(address, width)
            .ok_or(DeviceError::NotFound)?;
        self.dispatch_with_context(
            &token,
            command.bus_master_enable(),
            context,
            |endpoint, context| endpoint.read_bar(PciBarAccess::new(route, command), context),
        )
    }

    /// Dispatches a BAR write after root lookup and token validation.
    pub fn write_bar(&self, address: u64, width: AccessWidth, value: u64) -> DeviceResult {
        let (token, route, command) = self
            .root
            .resolve_bound_bar(address, width)
            .ok_or(DeviceError::NotFound)?;
        self.dispatch_legacy(&token, command.bus_master_enable(), |endpoint, context| {
            endpoint.write_bar(PciBarAccess::new(route, command), value, context)
        })
    }

    /// Dispatches a BAR write through an authenticated runtime context.
    pub fn write_bar_with_context(
        &self,
        address: u64,
        width: AccessWidth,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        let (token, route, command) = self
            .root
            .resolve_bound_bar(address, width)
            .ok_or(DeviceError::NotFound)?;
        self.dispatch_with_context(
            &token,
            command.bus_master_enable(),
            context,
            |endpoint, context| {
                endpoint.write_bar(PciBarAccess::new(route, command), value, context)
            },
        )
    }

    /// Dispatches one complete config-space read.
    pub fn read_config(
        &self,
        bdf: PciBdf,
        offset: crate::ConfigOffset,
        width: AccessWidth,
    ) -> DeviceResult<u64> {
        let prepared = match self.root.prepare_read_config(bdf, offset, width) {
            Ok(prepared) => prepared,
            Err(error) if split_config_effect_read(&error, width) => {
                return read_config_halfwords(offset, |half| {
                    self.read_config(bdf, half, AccessWidth::Word)
                });
            }
            Err(error) => return Err(pci_config_error(error)),
        };
        match prepared {
            PciConfigReadOutcome::Value(value) => Ok(value),
            PciConfigReadOutcome::DynamicStatus {
                token,
                command,
                value,
                interrupt_status_mask,
            } => {
                let pending = self.dispatch_legacy(
                    &token,
                    command.bus_master_enable(),
                    |endpoint, _context| Ok(endpoint.intx_pending()),
                )?;
                Ok(if pending {
                    value | interrupt_status_mask
                } else {
                    value & !interrupt_status_mask
                })
            }
            PciConfigReadOutcome::Effect {
                token,
                command,
                effect,
            } => self.dispatch_legacy(&token, command.bus_master_enable(), |endpoint, context| {
                endpoint.read_config_effect(*effect, context)
            }),
        }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn config_access_intersects_effect(
        &self,
        bdf: PciBdf,
        offset: crate::ConfigOffset,
        width: AccessWidth,
    ) -> DeviceResult<bool> {
        self.root
            .config_access_intersects_effect(bdf, offset, width)
            .map_err(pci_config_error)
    }

    /// Dispatches one complete config-space write.
    ///
    /// # Errors
    ///
    /// Returns [`DeviceError::InvalidState`] when the accessed function hands
    /// its delayed config commits to the VM control owner. That handoff needs
    /// the control plane's own scoped endpoint lease, access and DMA drain, and
    /// joint publication proof, so this synchronous consumer refuses it before
    /// the endpoint is notified and drops the reservation instead of
    /// publishing.
    pub fn write_config(
        &self,
        bdf: PciBdf,
        offset: crate::ConfigOffset,
        width: AccessWidth,
        value: u64,
    ) -> DeviceResult {
        let mut config_write = self.acquire_config_write_lock(bdf)?;
        let prepared = self.prepare_config_write(bdf, offset, width, value)?;
        if !config_write_delays_publication(&prepared) {
            drop(config_write.take());
        }
        match prepared {
            PciConfigWriteOutcome::Complete => Ok(()),
            PciConfigWriteOutcome::Effect {
                token,
                command,
                effect,
            } => self.dispatch_legacy(&token, command.bus_master_enable(), |endpoint, context| {
                endpoint.write_config_effect(*effect, context)
            }),
            PciConfigWriteOutcome::CommandChanged { token, command } => {
                self.dispatch_legacy(&token, command.bus_master_enable(), |endpoint, context| {
                    endpoint.command_changed(command, context)
                })
            }
            PciConfigWriteOutcome::BarRelocated {
                token,
                bar,
                gpa,
                revision,
            } => self.dispatch_legacy(&token, false, |endpoint, _context| {
                endpoint.notify_bar_relocated(bar, gpa, revision)
            }),
            PciConfigWriteOutcome::Delayed(intent) => self
                .publish_delayed_config_write(intent, |route, dma_enabled, notify| {
                    self.dispatch_legacy(route, dma_enabled, notify)
                }),
        }
    }

    /// Dispatches a config read effect through an authenticated runtime
    /// context.
    pub fn read_config_with_context(
        &self,
        bdf: PciBdf,
        offset: crate::ConfigOffset,
        width: AccessWidth,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult<u64> {
        let prepared = match self.root.prepare_read_config(bdf, offset, width) {
            Ok(prepared) => prepared,
            // PCI capability headers and their first register share a dword.
            // Read both halfwords through the endpoint route to preserve the
            // live value of endpoint-owned fields during enumeration.
            Err(error) if split_config_effect_read(&error, width) => {
                return read_config_halfwords(offset, |half| {
                    self.read_config_with_context(bdf, half, AccessWidth::Word, context)
                });
            }
            Err(error) => return Err(pci_config_error(error)),
        };
        match prepared {
            PciConfigReadOutcome::Value(value) => Ok(value),
            PciConfigReadOutcome::DynamicStatus {
                token,
                command,
                value,
                interrupt_status_mask,
            } => {
                let pending = self.dispatch_with_context(
                    &token,
                    command.bus_master_enable(),
                    context,
                    |endpoint, _context| Ok(endpoint.intx_pending()),
                )?;
                Ok(if pending {
                    value | interrupt_status_mask
                } else {
                    value & !interrupt_status_mask
                })
            }
            PciConfigReadOutcome::Effect {
                token,
                command,
                effect,
            } => self.dispatch_with_context(
                &token,
                command.bus_master_enable(),
                context,
                |endpoint, context| endpoint.read_config_effect(*effect, context),
            ),
        }
    }

    /// Dispatches a config write effect through an authenticated runtime
    /// context.
    ///
    /// # Errors
    ///
    /// Returns [`DeviceError::InvalidState`] under the same control-owned
    /// handoff condition as [`Self::write_config`]: presenting an authenticated
    /// `DeviceContext` does not substitute for the VM control plane's scoped
    /// lease, drain, and joint publication.
    pub fn write_config_with_context(
        &self,
        bdf: PciBdf,
        offset: crate::ConfigOffset,
        width: AccessWidth,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        let mut config_write = self.acquire_config_write_lock(bdf)?;
        let prepared = self.prepare_config_write(bdf, offset, width, value)?;
        if !config_write_delays_publication(&prepared) {
            drop(config_write.take());
        }
        match prepared {
            PciConfigWriteOutcome::Complete => Ok(()),
            PciConfigWriteOutcome::Effect {
                token,
                command,
                effect,
            } => self.dispatch_with_context(
                &token,
                command.bus_master_enable(),
                context,
                |endpoint, context| endpoint.write_config_effect(*effect, context),
            ),
            PciConfigWriteOutcome::CommandChanged { token, command } => self.dispatch_with_context(
                &token,
                command.bus_master_enable(),
                context,
                |endpoint, context| endpoint.command_changed(command, context),
            ),
            PciConfigWriteOutcome::BarRelocated {
                token,
                bar,
                gpa,
                revision,
            } => self.dispatch_with_context(&token, false, context, |endpoint, _context| {
                endpoint.notify_bar_relocated(bar, gpa, revision)
            }),
            PciConfigWriteOutcome::Delayed(intent) => {
                self.publish_delayed_config_write(intent, |route, dma_enabled, notify| {
                    self.dispatch_with_context(route, dma_enabled, context, notify)
                })
            }
        }
    }

    /// Dispatches one authenticated config write and returns an endpoint-owned
    /// transition instead of publishing it.
    ///
    /// Only a transition the endpoint delayed
    /// ([`PciFunction::requires_delayed_config_commit`]) and handed to its VM
    /// control owner ([`PciFunction::defers_config_commit_to_control`]) comes
    /// back as an owned value. Nothing is published for it: the root keeps the
    /// committed config, the decode route and every stage-2 effect of the
    /// previous state, and the endpoint has not been notified. The per-BDF
    /// writer lock is released before this function returns; the owned value
    /// keeps only the root reservation, which the control owner revalidates
    /// before it publishes and which dropping cancels.
    ///
    /// The owned branch is authenticated against the exact route the root
    /// prepared: it leases that route and requires the caller's own concrete
    /// [`DeviceContext`] to enter its grant, the same admission steps the
    /// synchronous dispatcher performs, without notifying the endpoint. A
    /// caller that cannot enter the grant receives an error instead of the
    /// transition.
    ///
    /// Every other shape is dispatched here exactly as
    /// [`Self::write_config_with_context`] dispatches it, because a shape whose
    /// root commit already happened cannot be refused or deferred afterwards.
    pub(crate) fn write_config_with_context_owned(
        &self,
        bdf: PciBdf,
        offset: crate::ConfigOffset,
        width: AccessWidth,
        value: u64,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult<Option<PciOwnedConfigWrite>> {
        let mut config_write = self.acquire_config_write_lock(bdf)?;
        let prepared = self.prepare_config_write(bdf, offset, width, value)?;
        if !config_write_delays_publication(&prepared) {
            drop(config_write.take());
        }
        match prepared {
            PciConfigWriteOutcome::Complete => Ok(None),
            PciConfigWriteOutcome::Effect {
                token,
                command,
                effect,
            } => {
                self.dispatch_with_context(
                    &token,
                    command.bus_master_enable(),
                    context,
                    |endpoint, context| endpoint.write_config_effect(*effect, context),
                )?;
                Ok(None)
            }
            PciConfigWriteOutcome::CommandChanged { token, command } => {
                self.dispatch_with_context(
                    &token,
                    command.bus_master_enable(),
                    context,
                    |endpoint, context| endpoint.command_changed(command, context),
                )?;
                Ok(None)
            }
            PciConfigWriteOutcome::BarRelocated {
                token,
                bar,
                gpa,
                revision,
            } => {
                self.dispatch_with_context(&token, false, context, |endpoint, _context| {
                    endpoint.notify_bar_relocated(bar, gpa, revision)
                })?;
                Ok(None)
            }
            PciConfigWriteOutcome::Delayed(intent) => {
                if !intent.route().defers_commit_to_control() {
                    // This route publishes through the synchronous consumer,
                    // so the authenticated dispatcher delivers the transition
                    // itself and no owned value leaves this call.
                    self.publish_delayed_config_write(intent, |route, dma_enabled, notify| {
                        self.dispatch_with_context(route, dma_enabled, context, notify)
                    })?;
                    return Ok(None);
                }
                self.authenticate_owned_config_route(&intent, context)?;
                drop(config_write.take());
                Ok(Some(PciOwnedConfigWrite::new(self.host.clone(), intent)))
            }
        }
    }

    /// Proves that one prepared transition may leave this call for the
    /// caller's control owner.
    ///
    /// The synchronous dispatcher reaches an endpoint through
    /// [`Self::dispatch_with_context`], which leases the recorded route and
    /// runs the callback inside the caller's routed context. A handoff has no
    /// callback to run, so it repeats exactly those two validation steps for the
    /// exact route the root prepared the transition for: it leases that route
    /// and requires the caller's own [`DeviceContext`] to enter the route's
    /// grant. Nothing is notified, no root state changes, and no context is
    /// invented on behalf of a caller that cannot enter the grant.
    ///
    /// # Errors
    ///
    /// Returns the route's own admission error when the recorded route is no
    /// longer current, the context's error when it refuses the grant, and
    /// [`DeviceError::InvalidState`] when it returns without entering it.
    fn authenticate_owned_config_route(
        &self,
        intent: &PciConfigWriteTransaction,
        context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        let dma_enabled = match intent.change() {
            PciConfigWriteChange::Command { candidate, .. } => candidate.bus_master_enable(),
            PciConfigWriteChange::Bar { .. } => false,
        };
        let lease = self.router.lease(intent.route(), dma_enabled)?;
        let grant = lease.grant.clone();
        let mut entered = false;
        let mut enter = |_nested: &mut dyn DeviceContext| {
            entered = true;
            Ok(())
        };
        context.with_routed_device(&grant, &mut enter)?;
        if entered {
            Ok(())
        } else {
            Err(DeviceError::InvalidState {
                operation: "hand a PCI config transition to its VM control owner",
                detail: alloc::format!(
                    "function {} was prepared on an endpoint route its context did not enter",
                    intent.bdf()
                ),
            })
        }
    }

    /// Prepares one config-space write for the caller's control owner.
    ///
    /// Preparation runs entirely inside the root and returns no per-BDF writer
    /// guard, route admission, or `DeviceContext`. A write that needs no
    /// endpoint approval is already complete here, exactly as before. A
    /// transition that needs delayed publication is the only case that comes
    /// back unpublished, as [`PciConfigWriteOutcome::Delayed`]: the intent
    /// keeps the committed config and decode route in place, can be moved to
    /// another execution context, and cancels its reservation when dropped.
    ///
    /// The caller must already hold this function's config writer lock
    /// ([`Self::acquire_config_write_lock`]); the returned intent never retains
    /// it. Publishing that intent on behalf of the VM control owner still needs
    /// a controller identity and an endpoint quiescence handshake this layer
    /// cannot express yet, so only the current synchronous consumer publishes.
    pub(crate) fn prepare_config_write(
        &self,
        bdf: PciBdf,
        offset: crate::ConfigOffset,
        width: AccessWidth,
        value: u64,
    ) -> DeviceResult<PciConfigWriteOutcome> {
        self.root
            .prepare_write_config(bdf, offset, width, value)
            .map_err(pci_config_error)
    }

    /// Delivers one delayed config transition to its endpoint and publishes it.
    ///
    /// This is the synchronous consumer kept until the VM control plane takes
    /// over publication. `dispatch` selects the dispatcher its caller already
    /// uses, so the plain config path keeps [`Self::dispatch_legacy`] and the
    /// authenticated guest path keeps [`Self::dispatch_with_context`] and its
    /// routed `DeviceContext`. The endpoint is notified through the recorded
    /// route identity, and the root-owned config or decode route is published
    /// only after the endpoint accepts the transition, still inside the routed
    /// callback boundary so publication happens before the endpoint's route
    /// claim is released. A dropped intent cancels the reservation instead.
    fn publish_delayed_config_write(
        &self,
        intent: PciConfigWriteTransaction,
        dispatch: impl FnOnce(
            &EndpointRouteToken,
            bool,
            &mut dyn FnMut(&Arc<dyn PciFunction>, &mut dyn PciEndpointContext) -> DeviceResult,
        ) -> DeviceResult,
    ) -> DeviceResult {
        if intent.route().defers_commit_to_control() {
            // This route hands its delayed transitions to the VM control owner.
            // No synchronous consumer can stand in for that owner: it holds no
            // scoped endpoint lease, has not drained endpoint access and DMA,
            // and cannot prove joint publication. Refuse before the endpoint is
            // notified; the dropped intent cancels the root reservation, and
            // [`PciConfigWriteTransaction::commit`] refuses the same route
            // again at the root.
            return Err(DeviceError::InvalidState {
                operation: "publish PCI config transition",
                detail: alloc::format!(
                    "function {} hands its delayed config commits to the VM control owner",
                    intent.bdf()
                ),
            });
        }
        // Advisory refusal before an endpoint sees the transition. Commit
        // repeats every check under the root state lock that publishes it.
        intent.recheck().map_err(pci_config_error)?;
        let route = intent.route().clone();
        let change = intent.change();
        let mut intent = Some(intent);
        match change {
            PciConfigWriteChange::Command { candidate, .. } => {
                let mut notify =
                    |endpoint: &Arc<dyn PciFunction>, context: &mut dyn PciEndpointContext| {
                        let result = endpoint.command_changed(candidate, context);
                        self.finish_config_write(intent.take(), result)
                    };
                dispatch(&route, candidate.bus_master_enable(), &mut notify)
            }
            PciConfigWriteChange::Bar {
                bar,
                candidate,
                revision,
                ..
            } => {
                let mut notify =
                    |endpoint: &Arc<dyn PciFunction>, _context: &mut dyn PciEndpointContext| {
                        let result = endpoint.notify_bar_relocated(bar, candidate, revision);
                        self.finish_config_write(intent.take(), result)
                    };
                dispatch(&route, false, &mut notify)
            }
        }
    }

    /// Serializes config preparation for one BDF.
    ///
    /// The lock order is BDF writer lock, root state lock, router admission,
    /// then the authenticated routed context. The caller releases the lock
    /// after preparation unless the result owns a delayed transaction; those
    /// transactions keep it through callback completion and commit/cancel.
    /// DeviceRuntime MMIO dispatch itself is lock-free and its memory context
    /// is stack-scoped, so there is no reverse path that can acquire this lock.
    fn acquire_config_write_lock(&self, bdf: PciBdf) -> DeviceResult<Option<MutexGuard<'_, ()>>> {
        let Some(lock) = self.root.config_write_lock(bdf) else {
            return Ok(None);
        };
        if self.root.config_write_owned_by_current() {
            return Err(DeviceError::InvalidState {
                operation: "serialize PCI configuration write",
                detail: "a PCI config callback cannot acquire another BDF writer".into(),
            });
        }
        Ok(Some(lock.lock()))
    }

    fn finish_config_write(
        &self,
        transaction: Option<PciConfigWriteTransaction>,
        result: DeviceResult,
    ) -> DeviceResult {
        match result {
            Ok(()) => {
                #[cfg(test)]
                if transaction.is_some() {
                    self.notify_config_commit_hook();
                }
                transaction.map_or(Ok(()), |transaction| {
                    transaction.commit().map_err(pci_config_error)
                })
            }
            Err(error) => Err(error),
        }
    }
}

/// One endpoint-owned PCI config transition prepared by a guest write.
///
/// The value is the complete record of that transition: it owns the root
/// reservation, the exact endpoint route identity and the committed and
/// candidate description, and it is what the vCPU exit hands to the VM control
/// owner instead of publishing it. Nothing is guest-visible when it is created
/// and nothing becomes visible while it is merely held: config reads, the
/// decode route and every stage-2 effect still describe the previous state, and
/// the endpoint has not been notified.
///
/// Dropping an unpublished value cancels its reservation.
pub struct PciOwnedConfigWrite {
    host: DeviceNodeId,
    transaction: Box<PciConfigWriteTransaction>,
}

/// A direct BAR candidate and the infallible endpoint publication step.
pub struct PciDirectChange {
    /// Device that owns this mapping.
    pub owner: DeviceNodeId,
    /// Complete mapping after the transition, absent when decoding is off.
    pub plan: Option<Arc<crate::IvshmemDirectPlan>>,
    /// Updates the endpoint after the previous translations are retired.
    pub publish: Box<dyn FnOnce() + Send>,
}

/// A reserved PCI change authenticated against a suspended endpoint.
pub struct PausedPciWrite {
    transaction: Box<PciConfigWriteTransaction>,
    change: PciDirectChange,
}

impl PausedPciWrite {
    /// Mapping to include in the candidate translation root.
    pub fn mapping(&self) -> (&DeviceNodeId, Option<&Arc<crate::IvshmemDirectPlan>>) {
        (&self.change.owner, self.change.plan.as_ref())
    }

    /// Publishes the root and endpoint state while the VM remains suspended.
    pub fn commit(self) -> DeviceResult {
        self.transaction.commit_paused().map_err(pci_config_error)?;
        (self.change.publish)();
        Ok(())
    }
}

impl PciOwnedConfigWrite {
    fn new(host: DeviceNodeId, transaction: PciConfigWriteTransaction) -> Self {
        Self {
            host,
            transaction: Box::new(transaction),
        }
    }

    pub(crate) fn prepare(
        self,
        roots: &alloc::collections::BTreeMap<DeviceNodeId, Arc<PciRootBinding>>,
    ) -> DeviceResult<PausedPciWrite> {
        let binding = roots.get(&self.host).ok_or(DeviceError::NotFound)?;
        let route = self.transaction.route();
        if !route.is_drained() || !binding.is_running() {
            return Err(DeviceError::InvalidState {
                operation: "prepare PCI transition",
                detail: "endpoint must be suspended and drained".into(),
            });
        }
        self.transaction.recheck().map_err(pci_config_error)?;
        let endpoint = binding.router.endpoint(route)?;
        let change = endpoint.prepare_direct_change(self.transaction.change())?;
        Ok(PausedPciWrite {
            transaction: self.transaction,
            change,
        })
    }

    /// Returns the function whose config transition is still unpublished.
    pub fn bdf(&self) -> PciBdf {
        self.transaction.bdf()
    }
}

impl fmt::Debug for PciOwnedConfigWrite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PciOwnedConfigWrite")
            .field("function", &self.transaction.bdf().to_string())
            .finish()
    }
}

fn config_write_delays_publication(outcome: &PciConfigWriteOutcome) -> bool {
    matches!(outcome, PciConfigWriteOutcome::Delayed(_))
}

fn split_config_effect_read(error: &PciError, width: AccessWidth) -> bool {
    width == AccessWidth::Dword
        && matches!(error, PciError::InvalidConfigAccess { detail, .. } if *detail == PARTIAL_EFFECT_ACCESS)
}

fn read_config_halfwords(
    offset: crate::ConfigOffset,
    mut read_word: impl FnMut(crate::ConfigOffset) -> DeviceResult<u64>,
) -> DeviceResult<u64> {
    let low = read_word(offset)?;
    let high_offset = crate::ConfigOffset::new(offset.value() + 2).map_err(pci_config_error)?;
    let high = read_word(high_offset)?;
    Ok(low | (high << 16))
}
