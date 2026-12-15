//! Architecture-neutral PCI root-owned config and BAR decode state.
//!
//! Frontends pass already-decoded BDF/config accesses into this object. The
//! root owns config bytes and BAR routes; endpoint objects, runtime identities,
//! and lifecycle callbacks are introduced by later integration layers.

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::{fmt, ops::Range};

use ax_sync::{Mutex, MutexGuard, RawSpinLock};
use axdevice_base::DeviceId;

#[cfg(target_arch = "x86_64")]
use super::config_layout::CONFIG_SPACE_SIZE;
use super::{
    EndpointRouteToken, FOUR_GIB, PciBarDecodePolicy, PciBarIndex, PciBarRevision, PciBdf,
    PciCommandRevision, PciCommandState, PciConfigReadEffect, PciConfigWriteEffect, PciError,
    PciResult, ResolvedPciTopology,
    config::{BarRelocation, BarWriteAction, CommandWrite, FunctionState},
    config_layout::{
        CONFIG_COMMAND_OFFSET, CONFIG_COMMAND_SIZE, CONFIG_STATUS_OFFSET, STATUS_INTERRUPT_PENDING,
    },
};
use crate::{AccessWidth, ConfigOffset};

pub(crate) enum PciConfigReadOutcome {
    Value(u64),
    DynamicStatus {
        token: EndpointRouteToken,
        command: PciCommandState,
        value: u64,
        interrupt_status_mask: u64,
    },
    Effect {
        token: EndpointRouteToken,
        command: PciCommandState,
        effect: Box<PciConfigReadEffect>,
    },
}

pub(crate) enum PciConfigWriteOutcome {
    Complete,
    Effect {
        token: EndpointRouteToken,
        command: PciCommandState,
        effect: Box<PciConfigWriteEffect>,
    },
    CommandChanged {
        token: EndpointRouteToken,
        command: PciCommandState,
    },
    /// A bound endpoint observes a guest BAR relocation outside the root lock.
    /// Generic endpoints keep the historical already-published decode route.
    BarRelocated {
        token: EndpointRouteToken,
        bar: PciBarIndex,
        gpa: u64,
        /// Root-linearized order of BAR relocations.
        revision: PciBarRevision,
    },
    /// A BAR or Command transition whose publication belongs to the owner of
    /// this intent.
    ///
    /// Only an endpoint that opts into delayed config commit produces this
    /// outcome: its previous committed config and decode route stay published
    /// until the intent is committed. Generic endpoints never produce it, and
    /// they keep observing [`PciConfigWriteOutcome::CommandChanged`] or
    /// [`PciConfigWriteOutcome::BarRelocated`].
    Delayed(PciConfigWriteTransaction),
}

/// Read-only description of the config transition one delayed intent owns.
///
/// It records the committed state the intent was prepared from and the
/// candidate state it would publish. It carries no write access to the root:
/// publishing still runs through the owning intent, which re-validates its
/// reservation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PciConfigWriteChange {
    /// A Command-register write that changes decode or bus-master state.
    Command {
        /// Command snapshot the root currently publishes.
        committed: PciCommandState,
        /// Command snapshot the intent would publish.
        candidate: PciCommandState,
    },
    /// A BAR relocation.
    Bar {
        /// Relocated BAR slot.
        bar: PciBarIndex,
        /// BAR address the root currently publishes.
        committed: u64,
        /// BAR address the intent would publish.
        candidate: u64,
        /// Root-linearized revision reserved for this relocation.
        revision: PciBarRevision,
    },
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ConfigTransitionId {
    Command(PciCommandRevision),
    Bar(PciBarRevision),
}

struct PendingConfigTransition {
    id: ConfigTransitionId,
    bar_reservation: Option<Range<u64>>,
}

enum ConfigWriteCommit {
    Command(CommandWrite),
    Bar(BarRelocation),
}

impl ConfigWriteCommit {
    /// Returns the relocated BAR index when this commit publishes a BAR.
    fn bar(&self) -> Option<usize> {
        match self {
            Self::Bar(relocation) => Some(relocation.bar),
            Self::Command(_) => None,
        }
    }
}

/// Publishes one root config transition only after endpoint approval.
///
/// The guard reserves the affected function, and BAR window when applicable,
/// while the endpoint callback runs outside the root state lock. Guest reads
/// continue to observe the previous committed route. Dropping the guard
/// without an explicit commit cancels the reservation and, for a BAR, discards
/// the probe marker so configuration reads return the committed address again.
///
/// The token owns everything it needs to resolve that reservation: it retains
/// the root's existing state through an [`Arc`] instead of borrowing the root.
/// It never holds that lock, an endpoint admission lease, or a per-BDF writer
/// guard, so it can be handed to the executor that eventually commits or
/// cancels it. The root stays the single authority over the reservation, and
/// every later revision of the same function is still rejected through
/// [`ConfigTransitionId`]. Because the token is `Send`, that handoff does not
/// require the root borrow to stay alive.
///
/// The intent also records the exact endpoint route identity and a read-only
/// description of the committed and candidate state, so a control owner does
/// not need root access to learn what it is about to publish. Neither record
/// grants root write access: committing and cancelling still re-validate the
/// reservation of the root this intent was prepared from.
pub(crate) struct PciConfigWriteTransaction {
    state: Arc<RawSpinLock<RootState>>,
    bdf: PciBdf,
    id: ConfigTransitionId,
    route: EndpointRouteToken,
    change: PciConfigWriteChange,
    /// BAR index of a delayed relocation. It is recorded separately so a
    /// failed commit can still clear the matching probe marker after the
    /// commit value that carried the index has been consumed.
    bar: Option<usize>,
    commit: Option<ConfigWriteCommit>,
    resolved: bool,
}

impl PciConfigWriteTransaction {
    fn new(
        state: Arc<RawSpinLock<RootState>>,
        bdf: PciBdf,
        id: ConfigTransitionId,
        route: EndpointRouteToken,
        change: PciConfigWriteChange,
        commit: ConfigWriteCommit,
    ) -> Self {
        Self {
            state,
            bdf,
            id,
            route,
            change,
            bar: commit.bar(),
            commit: Some(commit),
            resolved: false,
        }
    }

    /// Returns the endpoint route identity this intent was prepared for.
    ///
    /// It names the device, binding generation, and routed admission epoch of
    /// the endpoint that must approve the transition.
    pub(crate) const fn route(&self) -> &EndpointRouteToken {
        &self.route
    }

    /// Returns the function whose config transition is pending.
    pub(crate) const fn bdf(&self) -> PciBdf {
        self.bdf
    }

    /// Returns the read-only committed and candidate description.
    pub(crate) const fn change(&self) -> PciConfigWriteChange {
        self.change
    }

    /// Re-validates this intent against the root before a control owner
    /// publishes it.
    ///
    /// A control owner calls this before it closes endpoint access for this
    /// transition: it reports whether the root still holds this exact
    /// reservation, whether the endpoint route recorded here is still the
    /// function's current binding, and whether the committed config this intent
    /// was prepared from is still the root's committed state.
    ///
    /// This is advisory. [`Self::commit`] repeats every check under the root
    /// state lock that publishes, so a stale intent cannot be committed by
    /// passing this early check first. Closing endpoint admissions is not a
    /// state change either: a pause keeps the same binding and admission epoch,
    /// so a paused intent still validates, while a reset, stop, or rebind does
    /// not. Endpoint quiescence is the control owner's separate proof; nothing
    /// here claims it.
    ///
    /// # Errors
    ///
    /// Returns [`PciError::ConfigTransitionExpired`] when a reset, unbind,
    /// later transition, or another root invalidated this intent.
    pub(crate) fn recheck(&self) -> PciResult {
        if self
            .state
            .lock_irqsave()
            .prepared_transition_matches(self)
            .is_some()
        {
            Ok(())
        } else {
            Err(self.expired())
        }
    }

    fn expired(&self) -> PciError {
        PciError::ConfigTransitionExpired {
            function: self.bdf.to_string(),
        }
    }

    /// Publishes this transition through the synchronous consumer.
    ///
    /// This is the only root-owned publication entry, and it refuses a
    /// transition whose route hands delayed config commits to the VM control
    /// owner. Publishing that transition requires the control plane's scoped
    /// endpoint lease, its access and DMA drain, and its proof of joint
    /// publication; a synchronous consumer presents none of them, and a
    /// separate proof-carrying entry does not exist yet. The refusal happens
    /// before any root state changes, so the dropped token cancels its
    /// reservation exactly like an abandoned one.
    ///
    /// # Errors
    ///
    /// Returns [`PciError::ConfigTransitionInProgress`] for a control-owned
    /// route and [`PciError::ConfigTransitionExpired`] once a reset, unbind, or
    /// later transition invalidated this reservation.
    pub(crate) fn commit(mut self) -> PciResult {
        if self.route.defers_commit_to_control() {
            return Err(PciError::ConfigTransitionInProgress {
                function: self.bdf.to_string(),
            });
        }
        let commit = self.commit.take().ok_or_else(|| self.expired())?;
        let result = commit_config_transition(&self, commit);
        self.resolved = result.is_ok();
        result
    }

    /// Releases this token's reservation while it is still the current one.
    ///
    /// The transition identifier carries the root-linearized revision, so a
    /// token whose reservation was already committed, superseded, or cleared
    /// cannot cancel the reservation of a later transition.
    fn cancel(&self) {
        cancel_config_transition(&self.state, self.bdf, self.id, self.bar);
    }
}

impl Drop for PciConfigWriteTransaction {
    fn drop(&mut self) {
        if self.resolved {
            return;
        }
        self.cancel();
    }
}

/// Shared root state for one frozen PCI topology.
pub struct PciRootState {
    topology: Arc<ResolvedPciTopology>,
    /// Per-function writer serialization for runtime config preparation.
    ///
    /// These locks are task-sleepable. A config MMIO path already acquires
    /// task-sleepable admission locks, so taking one here adds no new execution
    /// context requirement. Runtime writers acquire it before preparing a
    /// transition and hold it through commit only when preparation produced a
    /// delayed transaction. The writer lock is always acquired before the
    /// root's IRQ-saving state lock.
    config_write_locks: BTreeMap<PciBdf, Mutex<()>>,
    /// Root-owned config, route, and reservation storage shared with every
    /// delayed config token.
    ///
    /// The [`Arc`] is allocated once when the root is built. Preparing a
    /// delayed write only clones it, so this ownership change adds no
    /// allocation to an ordinary write and keeps one authority over the
    /// reservations.
    state: Arc<RawSpinLock<RootState>>,
}

/// Owns a pending endpoint binding until it is either published or dropped.
///
/// The reservation keeps command writes blocked between the command snapshot
/// and root publication. Its destructor removes that marker on every failure
/// path, so callers cannot leave a function permanently in the provisional
/// binding state by forgetting a manual cancellation.
pub(crate) struct EndpointBindingReservation<'a> {
    root: &'a PciRootState,
    function: String,
    bdf: PciBdf,
    command: PciCommandState,
    committed: bool,
}

impl EndpointBindingReservation<'_> {
    pub(crate) const fn command(&self) -> PciCommandState {
        self.command
    }

    /// Publishes the endpoint route and consumes this reservation.
    pub(crate) fn commit(mut self, token: EndpointRouteToken) -> PciResult {
        let mut state = self.root.state.lock_irqsave();
        if state.bindings.contains_key(&self.bdf) {
            return Err(PciError::FunctionAlreadyBound {
                function: self.function.clone(),
            });
        }
        if !state.pending_bindings.remove(&self.bdf) {
            return Err(PciError::BindingReservationExpired {
                function: self.function.clone(),
            });
        }
        state.bindings.insert(self.bdf, token);
        self.committed = true;
        Ok(())
    }
}

impl Drop for EndpointBindingReservation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.root
                .state
                .lock_irqsave()
                .pending_bindings
                .remove(&self.bdf);
        }
    }
}

impl PciRootState {
    /// Creates power-on config and BAR decode state from a frozen topology.
    pub fn new(topology: Arc<ResolvedPciTopology>) -> Self {
        let functions = topology
            .function_plans()
            .iter()
            .map(|function| {
                FunctionState::new(
                    function.bdf(),
                    function.power_on.clone(),
                    function.bars(),
                    function.intx().is_some(),
                )
            })
            .collect();
        let config_write_locks = topology
            .function_plans()
            .iter()
            .map(|function| (function.bdf(), Mutex::new(())))
            .collect();
        Self {
            config_write_locks,
            state: Arc::new(RawSpinLock::new(RootState {
                functions,
                bindings: BTreeMap::new(),
                pending_bindings: BTreeSet::new(),
                pending_config_transitions: BTreeMap::new(),
            })),
            topology,
        }
    }

    /// Returns the immutable topology that produced this root state.
    pub fn topology(&self) -> &ResolvedPciTopology {
        &self.topology
    }

    pub(crate) fn topology_arc(&self) -> &Arc<ResolvedPciTopology> {
        &self.topology
    }

    /// Reads one PCI config access.
    ///
    /// An absent BDF reads as all ones for the requested width.
    ///
    /// # Errors
    ///
    /// Returns [`PciError::InvalidConfigAccess`] for qword, misaligned, or
    /// out-of-range accesses.
    pub fn read_config(
        &self,
        bdf: PciBdf,
        offset: ConfigOffset,
        width: AccessWidth,
    ) -> PciResult<u64> {
        match self.prepare_read_config(bdf, offset, width)? {
            PciConfigReadOutcome::Value(value) => Ok(value),
            PciConfigReadOutcome::DynamicStatus { .. } => Err(PciError::ConfigEffectUnavailable {
                detail: "an endpoint binding is required for dynamic interrupt status",
            }),
            PciConfigReadOutcome::Effect { .. } => Err(PciError::ConfigEffectUnavailable {
                detail: "an endpoint binding is required for this config read",
            }),
        }
    }

    /// Applies one PCI config write.
    ///
    /// Writes to absent functions or read-only fields have no effect. BAR
    /// probe and relocation writes are classified after merging the complete
    /// dword; invalid relocations preserve both config readback and decode.
    ///
    /// # Errors
    ///
    /// Returns [`PciError::InvalidConfigAccess`] under the same conditions as
    /// [`PciRootState::read_config`]. Returns
    /// [`PciError::ConfigTransitionInProgress`] while a bound function's route
    /// admission is closed, another configuration transition is pending, or the
    /// pending transition belongs to a route whose delayed commits the VM
    /// control owner publishes.
    pub fn write_config(
        &self,
        bdf: PciBdf,
        offset: ConfigOffset,
        width: AccessWidth,
        value: u64,
    ) -> PciResult {
        match self.prepare_write_config(bdf, offset, width, value)? {
            PciConfigWriteOutcome::Complete => Ok(()),
            PciConfigWriteOutcome::CommandChanged { .. }
            | PciConfigWriteOutcome::BarRelocated { .. } => {
                // The guest-facing frontends always write config through the
                // routed binding APIs, which deliver endpoint notifications.
                // This direct root API has no router access, so the accepted
                // transition stands without one.
                Ok(())
            }
            // A delayed intent still owns the publication decision. Without a
            // router this API cannot notify the endpoint, so it only publishes
            // the root-owned config and decode route — and
            // [`PciConfigWriteTransaction::commit`] refuses a transition whose
            // route belongs to the VM control owner, because this direct API
            // cannot present that handoff either.
            PciConfigWriteOutcome::Delayed(pending) => pending.commit(),
            PciConfigWriteOutcome::Effect { .. } => Err(PciError::ConfigEffectUnavailable {
                detail: "an endpoint binding is required for this config write",
            }),
        }
    }

    pub(crate) fn prepare_read_config(
        &self,
        bdf: PciBdf,
        offset: ConfigOffset,
        width: AccessWidth,
    ) -> PciResult<PciConfigReadOutcome> {
        let (offset, size) = offset.validate_access(width)?;
        let (token, command, capability, effect, snapshot) = {
            let state = self.state.lock_irqsave();
            let Some(function_index) = state.function_index(bdf) else {
                return Ok(PciConfigReadOutcome::Value(all_ones(size)));
            };
            let function = &state.functions[function_index];
            let Some((capability, effect, snapshot)) =
                function.config_effect(offset, size, width, false)?
            else {
                let value = function.read(offset, size);
                let Some(interrupt_status_mask) = function
                    .has_intx()
                    .then(|| interrupt_status_mask(offset, size))
                    .flatten()
                else {
                    return Ok(PciConfigReadOutcome::Value(value));
                };
                let Some(token) = state
                    .bindings
                    .get(&bdf)
                    .and_then(EndpointRouteToken::snapshot_if_admitted)
                else {
                    return Ok(PciConfigReadOutcome::Value(value));
                };
                return Ok(PciConfigReadOutcome::DynamicStatus {
                    token,
                    command: function.command_state(),
                    value,
                    interrupt_status_mask,
                });
            };
            let token = state
                .bindings
                .get(&bdf)
                .and_then(EndpointRouteToken::snapshot_if_admitted)
                .ok_or(PciError::ConfigEffectUnavailable {
                    detail: "an admitted endpoint binding is required for this config read",
                })?;
            (
                token,
                function.command_state(),
                capability,
                effect,
                snapshot,
            )
        };
        Ok(PciConfigReadOutcome::Effect {
            token,
            command,
            effect: Box::new(PciConfigReadEffect::new(
                capability,
                effect.effect_id(),
                effect.offset(),
                effect.width(),
                snapshot,
                command,
            )),
        })
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn config_access_intersects_effect(
        &self,
        bdf: PciBdf,
        offset: ConfigOffset,
        width: AccessWidth,
    ) -> PciResult<bool> {
        let size = width.size();
        let offset = usize::from(offset.value());
        let end = offset
            .checked_add(size)
            .ok_or(PciError::InvalidConfigAccess {
                offset: offset as u16,
                width,
                detail: "config access range overflows",
            })?;
        if end > CONFIG_SPACE_SIZE {
            return Err(PciError::InvalidConfigAccess {
                offset: offset as u16,
                width,
                detail: "config access leaves the function boundary",
            });
        }
        let state = self.state.lock_irqsave();
        Ok(state
            .function_index(bdf)
            .is_some_and(|index| state.functions[index].intersects_config_effect(offset, size)))
    }

    pub(crate) fn prepare_write_config(
        &self,
        bdf: PciBdf,
        offset: ConfigOffset,
        width: AccessWidth,
        value: u64,
    ) -> PciResult<PciConfigWriteOutcome> {
        let (offset, size) = offset.validate_access(width)?;
        let (token, command, capability, effect, snapshot, effect_value) = {
            let mut state = self.state.lock_irqsave();
            let Some(function_index) = state.function_index(bdf) else {
                return Ok(PciConfigWriteOutcome::Complete);
            };
            if state.pending_config_transitions.contains_key(&bdf) {
                return Err(PciError::ConfigTransitionInProgress {
                    function: bdf.to_string(),
                });
            }
            let access_end = offset + size;
            let command_end = CONFIG_COMMAND_OFFSET + CONFIG_COMMAND_SIZE;
            let command_access = offset < command_end && access_end > CONFIG_COMMAND_OFFSET;
            if state.pending_bindings.contains(&bdf) && command_access {
                let function = self
                    .topology
                    .functions()
                    .find(|function| function.bdf() == bdf)
                    .ok_or_else(|| PciError::UnknownFunction {
                        function: bdf.to_string(),
                    })?;
                return Err(PciError::BindingInProgress {
                    function: function.id().to_string(),
                });
            }
            if let Some((capability, effect, snapshot)) =
                state.functions[function_index].config_effect(offset, size, width, true)?
            {
                let effect_value = effect.translate_write_value(value);
                let token = snapshot_admitted_config_binding(&state, bdf)?.ok_or(
                    PciError::ConfigEffectUnavailable {
                        detail: "an admitted endpoint binding is required for this config write",
                    },
                )?;
                (
                    token,
                    state.functions[function_index].command_state(),
                    capability,
                    effect,
                    snapshot,
                    effect_value,
                )
            } else {
                let bar_action =
                    state.functions[function_index].prepare_bar_write(offset, size, value);
                if let Some(action) = bar_action {
                    if state.pending_bindings.contains(&bdf) {
                        return Err(PciError::BindingInProgress {
                            function: bdf.to_string(),
                        });
                    }
                    let admitted_binding = snapshot_admitted_config_binding(&state, bdf)?;
                    let delayed_commit = admitted_binding
                        .as_ref()
                        .is_some_and(EndpointRouteToken::requires_delayed_config_commit);
                    match action {
                        BarWriteAction::Probe { bar } => {
                            state.functions[function_index].apply_probe(bar)
                        }
                        BarWriteAction::Relocate { bar, candidate } => {
                            let (decode_policy, planned_address, size) = {
                                let target = &state.functions[function_index].bars()[bar];
                                (
                                    target.decode_policy(),
                                    target.planned_address(),
                                    target.size(),
                                )
                            };
                            let accepted = match decode_policy {
                                PciBarDecodePolicy::Fixed => candidate == planned_address,
                                PciBarDecodePolicy::RelocatableWithinHostAperture => state
                                    .bar_address_available(
                                        self.topology.memory_aperture(),
                                        function_index,
                                        bar,
                                        candidate,
                                    ),
                            };
                            if accepted {
                                let bar = PciBarIndex::new(bar as u8).map_err(|_| {
                                    PciError::InvalidAddress {
                                        component: "BAR index",
                                        value: bar as u64,
                                    }
                                })?;
                                if delayed_commit && let Some(token) = admitted_binding.clone() {
                                    // The committed decode address the intent
                                    // would replace; preparation only reserves a
                                    // revision and never publishes this address.
                                    let committed = state.functions[function_index].bars()
                                        [usize::from(bar.value())]
                                    .committed_address();
                                    let transaction = state.functions[function_index]
                                        .prepare_bar_relocation(bar.value() as usize, candidate)?;
                                    let revision = transaction.revision;
                                    let end = candidate.checked_add(size).ok_or(
                                        PciError::InvalidBar {
                                            bar,
                                            detail: "relocated BAR range overflows u64".into(),
                                        },
                                    )?;
                                    begin_config_transition(
                                        &mut state,
                                        bdf,
                                        ConfigTransitionId::Bar(revision),
                                        Some(candidate..end),
                                    )?;
                                    return Ok(PciConfigWriteOutcome::Delayed(
                                        PciConfigWriteTransaction::new(
                                            Arc::clone(&self.state),
                                            bdf,
                                            ConfigTransitionId::Bar(revision),
                                            token,
                                            PciConfigWriteChange::Bar {
                                                bar,
                                                committed,
                                                candidate,
                                                revision,
                                            },
                                            ConfigWriteCommit::Bar(transaction),
                                        ),
                                    ));
                                }
                                let revision = state.functions[function_index]
                                    .apply_bar_relocation(bar.value() as usize, candidate)?;
                                if let Some(token) = admitted_binding {
                                    return Ok(PciConfigWriteOutcome::BarRelocated {
                                        token,
                                        bar,
                                        gpa: candidate,
                                        revision,
                                    });
                                }
                                return Ok(PciConfigWriteOutcome::Complete);
                            }
                            state.functions[function_index].finish_relocation(bar, None);
                        }
                    }
                    return Ok(PciConfigWriteOutcome::Complete);
                }
                let admitted_binding = if command_access {
                    snapshot_admitted_config_binding(&state, bdf)?
                } else {
                    None
                };
                let delayed_commit = admitted_binding
                    .as_ref()
                    .is_some_and(EndpointRouteToken::requires_delayed_config_commit);
                if delayed_commit {
                    // The committed Command snapshot the intent would replace.
                    // `prepare_command_write` only reserves a revision; the
                    // committed bytes and decode route stay published.
                    let committed = state.functions[function_index].command_state();
                    if let Some(transaction) = state.functions[function_index]
                        .prepare_command_write(offset, size, value)?
                    {
                        let command = transaction.command;
                        let revision = transaction.revision;
                        if let Some(token) = admitted_binding.clone() {
                            begin_config_transition(
                                &mut state,
                                bdf,
                                ConfigTransitionId::Command(revision),
                                None,
                            )?;
                            return Ok(PciConfigWriteOutcome::Delayed(
                                PciConfigWriteTransaction::new(
                                    Arc::clone(&self.state),
                                    bdf,
                                    ConfigTransitionId::Command(revision),
                                    token,
                                    PciConfigWriteChange::Command {
                                        committed,
                                        candidate: command,
                                    },
                                    ConfigWriteCommit::Command(transaction),
                                ),
                            ));
                        }
                        state.functions[function_index].commit_command_write(transaction);
                    }
                    return Ok(PciConfigWriteOutcome::Complete);
                }
                if let Some(command) =
                    state.functions[function_index].write_command(offset, size, value)?
                    && let Some(token) = admitted_binding
                {
                    return Ok(PciConfigWriteOutcome::CommandChanged { token, command });
                }
                return Ok(PciConfigWriteOutcome::Complete);
            }
        };
        Ok(PciConfigWriteOutcome::Effect {
            token,
            command,
            effect: Box::new(PciConfigWriteEffect::new(
                PciConfigReadEffect::new(
                    capability,
                    effect.effect_id(),
                    effect.offset(),
                    effect.width(),
                    snapshot,
                    command,
                ),
                effect_value,
            )),
        })
    }

    /// Resolves one complete memory access against the current enabled BARs.
    ///
    /// Returns `None` for overflow, disabled decode, or an unmapped address.
    pub fn resolve_bar(&self, address: u64, width: AccessWidth) -> Option<PciBarRoute> {
        let access_end = address.checked_add(width.size() as u64)?;
        let state = self.state.lock_irqsave();
        resolve_route(&state.functions, address, access_end, width).map(|(_, route)| route)
    }

    pub(crate) fn resolve_bound_bar(
        &self,
        address: u64,
        width: AccessWidth,
    ) -> Option<(EndpointRouteToken, PciBarRoute, PciCommandState)> {
        let access_end = address.checked_add(width.size() as u64)?;
        let state = self.state.lock_irqsave();
        let (bdf, route) = resolve_route(&state.functions, address, access_end, width)?;
        let function = state
            .functions
            .iter()
            .find(|function| function.bdf() == bdf)?;
        Some((
            state.bindings.get(&bdf)?.snapshot_if_admitted()?,
            route,
            function.command_state(),
        ))
    }

    pub(crate) fn reserve_endpoint_binding(
        &self,
        function_id: &crate::DeviceNodeId,
    ) -> PciResult<EndpointBindingReservation<'_>> {
        let function_name = function_id.to_string();
        let function =
            self.topology
                .function(function_id)
                .ok_or_else(|| PciError::UnknownFunction {
                    function: function_name.clone(),
                })?;
        let bdf = function.bdf();
        let mut state = self.state.lock_irqsave();
        let function_index =
            state
                .function_index(bdf)
                .ok_or_else(|| PciError::UnknownFunction {
                    function: function_name.clone(),
                })?;
        if state.bindings.contains_key(&bdf) {
            return Err(PciError::FunctionAlreadyBound {
                function: function_name,
            });
        }
        if state.pending_config_transitions.contains_key(&bdf) {
            return Err(PciError::ConfigTransitionInProgress {
                function: function_name,
            });
        }
        if state.pending_bindings.contains(&bdf) {
            return Err(PciError::BindingInProgress {
                function: function_name,
            });
        }
        // This marker linearizes the command snapshot with final binding
        // publication while leaving endpoint initialization outside the root
        // state lock.
        let command = state.functions[function_index].command_state();
        state.pending_bindings.insert(bdf);
        Ok(EndpointBindingReservation {
            root: self,
            function: function_name,
            bdf,
            command,
            committed: false,
        })
    }

    pub(crate) fn replace_endpoint_tokens(
        &self,
        replacements: &[(EndpointRouteToken, EndpointRouteToken)],
    ) {
        let mut state = self.state.lock_irqsave();
        for token in state.bindings.values_mut() {
            if let Some((_, replacement)) = replacements.iter().find(|(old, _)| old == token) {
                *token = replacement.clone();
            }
        }
    }

    /// Returns the stable per-BDF lock used before deciding whether a write
    /// needs delayed publication.
    pub(crate) fn config_write_lock(&self, bdf: PciBdf) -> Option<&Mutex<()>> {
        self.config_write_locks.get(&bdf)
    }

    /// Reports whether the current task is inside a delayed config write on
    /// this root.
    pub(crate) fn config_write_owned_by_current(&self) -> bool {
        self.config_write_locks
            .values()
            .any(|lock| lock.is_owned_by_current())
    }

    /// Waits for every config writer associated with one binding.
    ///
    /// Returns `None` when the caller is already inside a config callback.
    /// That reentrant unbind path must fail closed without waiting on its own
    /// writer lock. Locks are acquired in BDF order and are never nested with
    /// another binding's writer.
    pub(crate) fn lock_config_writes_for_binding(
        &self,
        route: &EndpointRouteToken,
    ) -> Option<Vec<MutexGuard<'_, ()>>> {
        let bdfs = {
            let state = self.state.lock_irqsave();
            state
                .bindings
                .iter()
                .filter(|(_, token)| {
                    token.device_id() == route.device_id()
                        && token.binding_generation() == route.binding_generation()
                })
                .map(|(bdf, _)| *bdf)
                .collect::<Vec<_>>()
        };
        if self.config_write_owned_by_current() {
            return None;
        }
        let mut guards = Vec::with_capacity(bdfs.len());
        for bdf in bdfs {
            if let Some(lock) = self.config_write_locks.get(&bdf) {
                guards.push(lock.lock());
            }
        }
        Some(guards)
    }

    /// Revokes the root route for one stable endpoint binding identity.
    ///
    /// The admission epoch is intentionally not part of this match: a full
    /// lifecycle reset replaces the epoch while preserving the binding
    /// generation.  Matching the generation as well as the device prevents a
    /// stale lease from removing a later binding for the same device.
    ///
    /// Pending config transitions are owned by their transaction guard while
    /// the corresponding routed callback lease is alive. Removing the root
    /// route blocks new accesses and makes a later publication of that
    /// in-flight transition expire, because its recorded route identity no
    /// longer matches the function; the reservation itself stays owned by its
    /// guard until it commits or cancels.
    pub(crate) fn unbind_route_for_binding(&self, route: &EndpointRouteToken) {
        let device = route.device_id();
        let binding_generation = route.binding_generation();
        let mut state = self.state.lock_irqsave();
        state.bindings.retain(|_, token| {
            token.device_id() != device || token.binding_generation() != binding_generation
        });
    }

    /// Revokes every root route before router teardown starts.
    ///
    /// Config transactions are cleared only by their owned guard after the
    /// lifecycle owner has drained routed admissions.
    pub(crate) fn unbind_all_routes(&self) {
        let mut state = self.state.lock_irqsave();
        state.bindings.clear();
    }

    pub(crate) fn endpoint_bus_master_enabled(&self, device: DeviceId) -> bool {
        let state = self.state.lock_irqsave();
        state.bindings.iter().any(|(bdf, token)| {
            token.device_id() == device
                && state.functions.iter().any(|function| {
                    function.bdf() == *bdf && function.command_state().bus_master_enable()
                })
        })
    }

    /// Restores every function's root-owned power-on config and BAR route.
    ///
    /// # Errors
    ///
    /// Returns [`PciError::CommandRevisionExhausted`] if a command snapshot
    /// revision cannot advance without wrapping.
    pub fn reset(&self) -> PciResult {
        let mut state = self.state.lock_irqsave();
        for function in &state.functions {
            function.command_state().revision().next()?;
        }
        state.pending_bindings.clear();
        state.pending_config_transitions.clear();
        for function in &mut state.functions {
            function.reset()?
        }
        Ok(())
    }

    /// Resets root-owned state and snapshots the fresh command state for all
    /// currently bound endpoint device identities.
    pub(crate) fn reset_and_snapshot_commands(
        &self,
    ) -> PciResult<Vec<(DeviceId, PciCommandState)>> {
        let mut state = self.state.lock_irqsave();
        for function in &state.functions {
            function.command_state().revision().next()?;
        }
        state.pending_bindings.clear();
        state.pending_config_transitions.clear();
        for function in &mut state.functions {
            function.reset()?
        }
        Ok(state
            .bindings
            .iter()
            .filter_map(|(bdf, token)| {
                state
                    .functions
                    .iter()
                    .find(|function| function.bdf() == *bdf)
                    .map(|function| (token.device_id(), function.command_state()))
            })
            .collect())
    }
}

fn resolve_route(
    functions: &[FunctionState],
    address: u64,
    access_end: u64,
    width: AccessWidth,
) -> Option<(PciBdf, PciBarRoute)> {
    for function in functions {
        if !function.memory_decode_enabled() {
            continue;
        }
        for bar in function.bars() {
            let Some(range) = bar.range() else { continue };
            if range.start <= address && access_end <= range.end {
                let bdf = function.bdf();
                return Some((
                    bdf,
                    PciBarRoute {
                        bdf,
                        bar: bar.index(),
                        offset: address - range.start,
                        width,
                    },
                ));
            }
        }
    }
    None
}

/// Snapshots one active route's admission while the root state lock is held.
///
/// A bound function whose reset closed the current admission is temporarily
/// busy, not unbound. This distinction prevents root-owned Command and BAR
/// updates from racing the reset snapshot without an endpoint notification.
fn snapshot_admitted_config_binding(
    state: &RootState,
    bdf: PciBdf,
) -> PciResult<Option<EndpointRouteToken>> {
    match state.bindings.get(&bdf) {
        Some(binding) => binding.snapshot_if_admitted().map(Some).ok_or_else(|| {
            PciError::ConfigTransitionInProgress {
                function: bdf.to_string(),
            }
        }),
        None => Ok(None),
    }
}

fn begin_config_transition(
    state: &mut RootState,
    bdf: PciBdf,
    id: ConfigTransitionId,
    bar_reservation: Option<Range<u64>>,
) -> PciResult {
    if state.pending_config_transitions.contains_key(&bdf) {
        return Err(PciError::ConfigTransitionInProgress {
            function: bdf.to_string(),
        });
    }
    state.pending_config_transitions.insert(
        bdf,
        PendingConfigTransition {
            id,
            bar_reservation,
        },
    );
    Ok(())
}

/// Publishes one reserved transition that the owning token still owns.
///
/// Every fallible check runs before the reservation is removed, so a rejected
/// commit leaves the reservation and its BAR window for the token's own
/// cancellation instead of dropping root state without publishing anything.
/// Publishing itself cannot fail: both commit steps only write the prepared
/// bytes or BAR route into the function they were prepared from.
fn commit_config_transition(
    intent: &PciConfigWriteTransaction,
    commit: ConfigWriteCommit,
) -> PciResult {
    let mut state = intent.state.lock_irqsave();
    // Validation and publication share one lock acquisition, so no reset,
    // unbind, superseding revision, or baseline change can slip between them.
    let Some(function_index) = state.prepared_transition_matches(intent) else {
        return Err(intent.expired());
    };
    state.pending_config_transitions.remove(&intent.bdf);
    match commit {
        ConfigWriteCommit::Command(transaction) => {
            state.functions[function_index].commit_command_write(transaction)
        }
        ConfigWriteCommit::Bar(transaction) => {
            state.functions[function_index].commit_bar_relocation(transaction)
        }
    }
    Ok(())
}

/// Releases one transition reservation that still matches the owner's
/// revision, restoring the committed BAR readback for a delayed relocation.
///
/// A stale token names an older revision, so it never removes a reservation
/// that belongs to a later transition of the same function.
fn cancel_config_transition(
    state: &RawSpinLock<RootState>,
    bdf: PciBdf,
    id: ConfigTransitionId,
    bar: Option<usize>,
) {
    let mut state = state.lock_irqsave();
    if state.transition_matches(bdf, id) {
        state.pending_config_transitions.remove(&bdf);
        if let (Some(bar), Some(function_index)) = (bar, state.function_index(bdf)) {
            state.functions[function_index].finish_relocation(bar, None);
        }
    }
}

fn interrupt_status_mask(offset: usize, size: usize) -> Option<u64> {
    let status_offset = CONFIG_STATUS_OFFSET;
    if !(offset..offset + size).contains(&status_offset) {
        return None;
    }
    Some(u64::from(STATUS_INTERRUPT_PENDING) << ((status_offset - offset) * 8))
}

impl fmt::Debug for PciRootState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PciRootState")
            .field("topology", &self.topology)
            .finish_non_exhaustive()
    }
}

struct RootState {
    functions: alloc::vec::Vec<FunctionState>,
    bindings: BTreeMap<PciBdf, EndpointRouteToken>,
    pending_bindings: BTreeSet<PciBdf>,
    pending_config_transitions: BTreeMap<PciBdf, PendingConfigTransition>,
}

impl RootState {
    fn function_index(&self, bdf: PciBdf) -> Option<usize> {
        self.functions
            .binary_search_by_key(&bdf, FunctionState::bdf)
            .ok()
    }

    /// Reports whether `id` still names the reservation of `bdf`.
    ///
    /// Reservations are keyed per function and identified by the
    /// root-linearized revision of the transition that created them, so a
    /// token from a superseded, reset, or cancelled transition never matches a
    /// later one.
    fn transition_matches(&self, bdf: PciBdf, id: ConfigTransitionId) -> bool {
        self.pending_config_transitions
            .get(&bdf)
            .is_some_and(|pending| pending.id == id)
    }

    /// Authoritative check of one prepared transition against this state.
    ///
    /// Returns the owning function index only when all three hold: the id still
    /// names that function's reservation, the function's current binding is
    /// still the endpoint route the intent recorded, and the committed baseline
    /// the intent was prepared from is unchanged.
    ///
    /// A closed admission is not a difference: pausing a root closes admissions
    /// in place and keeps the same binding and admission epoch, which is the
    /// state a delayed publication is meant to run in. Reset replaces the
    /// token, and stop or unbind removes the binding, so those never match.
    fn prepared_transition_matches(&self, intent: &PciConfigWriteTransaction) -> Option<usize> {
        if !self.transition_matches(intent.bdf, intent.id) {
            return None;
        }
        if self.bindings.get(&intent.bdf) != Some(&intent.route) {
            return None;
        }
        let function_index = self.function_index(intent.bdf)?;
        // While the root holds the reservation no other writer can publish this
        // function's config, so a changed committed state proves the intent no
        // longer describes the root it would publish into.
        let baseline_intact = match intent.change {
            PciConfigWriteChange::Command { committed, .. } => {
                let published = self.functions[function_index].command_state();
                published.memory_space_enable() == committed.memory_space_enable()
                    && published.bus_master_enable() == committed.bus_master_enable()
                    && published.interrupt_disable() == committed.interrupt_disable()
            }
            PciConfigWriteChange::Bar { bar, committed, .. } => self.functions[function_index]
                .bars()
                .get(usize::from(bar.value()))
                .is_some_and(|bar| bar.committed_address() == committed),
        };
        baseline_intact.then_some(function_index)
    }

    fn bar_address_available(
        &self,
        memory_aperture: &Range<u64>,
        owner: usize,
        owner_bar: usize,
        address: u64,
    ) -> bool {
        let bar = &self.functions[owner].bars()[owner_bar];
        let Some(end) = address.checked_add(bar.size()) else {
            return false;
        };
        if address & (bar.size() - 1) != 0
            || address < memory_aperture.start
            || end > memory_aperture.end
            || end > FOUR_GIB
        {
            return false;
        }
        let conflicts_with_bar =
            self.functions
                .iter()
                .enumerate()
                .any(|(function_index, function)| {
                    function
                        .bars()
                        .iter()
                        .enumerate()
                        .any(|(bar_index, existing)| {
                            if function_index == owner && bar_index == owner_bar {
                                return false;
                            }
                            existing
                                .range()
                                .is_some_and(|range| address < range.end && range.start < end)
                        })
                });
        let conflicts_with_pending = self
            .pending_config_transitions
            .values()
            .filter_map(|pending| pending.bar_reservation.as_ref())
            .any(|range| address < range.end && range.start < end);
        !conflicts_with_bar && !conflicts_with_pending
    }
}

/// One current BAR route resolved without entering an endpoint callback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciBarRoute {
    bdf: PciBdf,
    bar: PciBarIndex,
    offset: u64,
    width: AccessWidth,
}

impl PciBarRoute {
    /// Returns the selected function.
    pub const fn bdf(self) -> PciBdf {
        self.bdf
    }

    /// Returns the selected BAR.
    pub const fn bar(self) -> PciBarIndex {
        self.bar
    }

    /// Returns the function-relative BAR offset.
    pub const fn offset(self) -> u64 {
        self.offset
    }

    /// Returns the complete access width.
    pub const fn width(self) -> AccessWidth {
        self.width
    }
}

pub(crate) fn all_ones(size: usize) -> u64 {
    u64::MAX >> ((8 - size) * 8)
}

#[cfg(test)]
mod tests;
