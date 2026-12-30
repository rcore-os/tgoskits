use core::num::NonZeroU32;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, mpsc},
    thread,
    time::Duration,
    vec::Vec,
};

use super::*;

// Independent offsets from the PLIC memory map. Context 1 is deliberately
// absent from the port, as for an inaccessible firmware context.
const PRIORITY: usize = 4;
const ENABLE: usize = 0x2000;
const OTHER_ENABLE: usize = 0x2100;
const CLAIM: usize = 0x20_0004;
const OTHER_CLAIM: usize = 0x20_2004;
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq)]
enum Access {
    Read(usize),
    Write(usize, u32),
}

struct Pause {
    at: Access,
    ready: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

/// A single read or write is atomic. A read-modify-write is deliberately not.
#[derive(Default)]
pub(super) struct Model {
    words: Mutex<BTreeMap<usize, u32>>,
    writes: Mutex<Vec<(usize, u32)>>,
    pause: Mutex<Option<Pause>>,
    reject_once: Mutex<Option<(usize, u32)>>,
    reject_until_cleared: Mutex<Option<(usize, u32)>>,
}

impl Model {
    pub(super) fn read(&self, offset: usize) -> u32 {
        let mut words = self.words.lock().unwrap();
        let value = if matches!(offset, CLAIM | OTHER_CLAIM) {
            words.remove(&offset)
        } else {
            words.get(&offset).copied()
        };
        drop(words);
        self.after(Access::Read(offset));
        value.unwrap_or_default()
    }

    pub(super) fn write(&self, offset: usize, value: u32) {
        let rejected = self
            .reject_once
            .lock()
            .unwrap()
            .take_if(|pair| *pair == (offset, value));
        if rejected.is_none()
            && *self.reject_until_cleared.lock().unwrap() != Some((offset, value))
            && !matches!(offset, CLAIM | OTHER_CLAIM)
        {
            self.words.lock().unwrap().insert(offset, value);
        }
        self.writes.lock().unwrap().push((offset, value));
        self.after(Access::Write(offset, value));
    }

    fn after(&self, access: Access) {
        let pause = self.pause.lock().unwrap().take_if(|p| p.at == access);
        if let Some(pause) = pause {
            pause.ready.send(()).unwrap();
            pause.resume.recv_timeout(TIMEOUT).unwrap();
        }
    }

    fn take_writes(&self) -> Vec<(usize, u32)> {
        core::mem::take(&mut *self.writes.lock().unwrap())
    }

    fn pending(&self, register: usize, source: u32) {
        self.words.lock().unwrap().insert(register, source);
    }

    fn completions(&self) -> Vec<(usize, u32)> {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|(reg, _)| matches!(*reg, CLAIM | OTHER_CLAIM))
            .collect()
    }
}

struct Lock {
    held: Mutex<()>,
    resume: mpsc::Sender<()>,
}

impl IrqSaveLock for Lock {
    type Guard<'a> = MutexGuard<'a, ()>;

    fn lock_irqsave(&self) -> Self::Guard<'_> {
        if let Ok(held) = self.held.try_lock() {
            return held;
        }
        // Let the paused owner finish once its competitor reaches the gate.
        let _ = self.resume.send(());
        self.held.lock().unwrap()
    }
}

fn context(id: usize) -> PlicContextId {
    PlicContextId::new(id).unwrap()
}

fn source(id: u32) -> NonZeroU32 {
    NonZeroU32::new(id).unwrap()
}

fn fixture(resume: mpsc::Sender<()>) -> (PlicPort<Lock>, Arc<Model>) {
    let model = Arc::new(Model::default());
    let plic = Plic {
        registers: registers::Registers::model(model.clone(), REGISTERS_SIZE),
    };
    let port = plic
        .into_port(40, [context(0), context(2)], || Lock {
            held: Mutex::new(()),
            resume: resume.clone(),
        })
        .unwrap();
    model.take_writes();
    (port, model)
}

fn controller() -> (PlicPort<Lock>, Arc<Model>) {
    fixture(mpsc::channel().0)
}

/// Freeze one access until the other operation either contends on its gate
/// or finishes without it. Neither timeouts nor scheduling decide the order.
fn interleave(
    at: Access,
    first: impl FnOnce(&PlicPort<Lock>, &Model) + Send,
    second: impl FnOnce(&PlicPort<Lock>),
) -> Arc<Model> {
    let (resume, receiver) = mpsc::channel();
    let (ready, started) = mpsc::channel();
    let (port, model) = fixture(resume.clone());
    *model.pause.lock().unwrap() = Some(Pause {
        at,
        ready,
        resume: receiver,
    });
    thread::scope(|scope| {
        scope.spawn(|| first(&port, &model));
        started.recv_timeout(TIMEOUT).unwrap();
        second(&port);
        // Without a gate the second writer has already committed a new word.
        let _ = resume.send(());
    });
    model
}

#[test]
fn probe_validates_the_entire_window_before_resetting_only_owned_contexts() {
    let model = Arc::new(Model::default());
    let create = |size| {
        let plic = Plic {
            registers: registers::Registers::model(model.clone(), size),
        };
        plic.into_port(40, [context(2), context(0)], || Lock {
            held: Mutex::new(()),
            resume: mpsc::channel().0,
        })
    };
    assert_eq!(create(OTHER_CLAIM).err(), Some(PlicError::MmioTooSmall));
    assert!(model.take_writes().is_empty());
    let firmware_enable = 0x2080;
    for offset in [PRIORITY, ENABLE, firmware_enable, OTHER_ENABLE] {
        model.write(offset, u32::MAX);
    }
    let port = create(OTHER_CLAIM + 4).unwrap();
    assert_eq!(model.read(PRIORITY), 0);
    assert_eq!(model.read(ENABLE), 0);
    assert_eq!(model.read(OTHER_ENABLE), 0);
    assert_eq!(model.read(firmware_enable), u32::MAX);
    port.configure_source(source(1), &[context(2)]).unwrap();
    model.take_writes();
    assert_eq!(
        port.init_context(context(1)),
        Err(PlicError::InvalidContext)
    );
    port.init_context(context(2)).unwrap();
    assert_eq!(model.take_writes(), [(OTHER_CLAIM - 4, 0)]);
    assert_eq!(model.read(OTHER_ENABLE), 2);
}

#[test]
fn concurrent_enables_preserve_both_bits_across_the_word_boundary() {
    let model = interleave(
        Access::Read(ENABLE + 4),
        |port, _| {
            port.configure_source(source(31), &[context(0)]).unwrap();
            port.configure_source(source(32), &[context(0)]).unwrap();
        },
        |port| port.configure_source(source(33), &[context(0)]).unwrap(),
    );
    assert_eq!(model.read(ENABLE), 1 << 31);
    assert_eq!(model.read(ENABLE + 4), 0b11);
    assert_eq!(model.read(OTHER_ENABLE + 4), 0);
}

#[test]
fn migration_cannot_interleave_with_original_context_completion() {
    let model = interleave(
        Access::Write(PRIORITY, 0),
        |port, model| {
            port.configure_source(source(1), &[context(0)]).unwrap();
            model.pending(CLAIM, 1);
            let claim = port.claim(context(0)).unwrap().unwrap();
            model.take_writes();
            port.configure_source(source(1), &[context(2)]).unwrap();
            drop(claim);
        },
        |port| port.configure_source(source(1), &[context(0)]).unwrap(),
    );
    assert_eq!(model.read(ENABLE), 2);
    assert_eq!(model.read(OTHER_ENABLE), 0);
    assert_eq!(model.read(PRIORITY), 1);
    assert_eq!(
        model.take_writes(),
        [
            (ENABLE, 0),
            (PRIORITY, 1),
            (OTHER_ENABLE, 2),
            (PRIORITY, 0),
            (ENABLE, 2),
            (CLAIM, 1),
            (ENABLE, 0),
            (PRIORITY, 1),
            (OTHER_ENABLE, 0),
            (PRIORITY, 1),
            (ENABLE, 2),
        ]
    );
}

#[test]
fn masked_completion_restores_priority_and_preserves_the_neighbour() {
    let (port, model) = controller();
    port.configure_source(source(31), &[context(0)]).unwrap();
    port.configure_source(source(1), port.contexts()).unwrap();
    model.pending(CLAIM, 1);
    let claim = port.claim(context(0)).unwrap().unwrap();
    port.disable_source(source(1)).unwrap();
    assert_eq!(model.read(OTHER_ENABLE), 0);
    model.write(PRIORITY, 5);
    model.take_writes();
    assert!(claim.try_complete().is_ok());
    assert_eq!(
        model.take_writes(),
        [
            (PRIORITY, 0),
            (ENABLE, (1 << 31) | 2),
            (CLAIM, 1),
            (ENABLE, 1 << 31),
            (PRIORITY, 5),
        ]
    );
}

#[test]
fn rejected_temporary_enable_returns_the_original_claim_for_retry() {
    let (port, model) = controller();
    port.configure_source(source(1), &[context(0)]).unwrap();
    model.pending(CLAIM, 1);
    let claim = port.claim(context(0)).unwrap().unwrap();
    port.configure_source(source(1), &[context(2)]).unwrap();
    model.take_writes();
    *model.reject_once.lock().unwrap() = Some((ENABLE, 2));
    let claim = claim
        .try_complete()
        .expect_err("the original bit stayed masked");
    assert_eq!(
        model.take_writes(),
        [(PRIORITY, 0), (ENABLE, 2), (PRIORITY, 1)]
    );
    assert!(claim.try_complete().is_ok());
    assert_eq!(
        model.take_writes(),
        [
            (PRIORITY, 0),
            (ENABLE, 2),
            (CLAIM, 1),
            (ENABLE, 0),
            (PRIORITY, 1),
        ]
    );
    assert_eq!(model.read(OTHER_ENABLE), 2);
    assert_eq!(model.read(ENABLE), 0);
}

fn migrate_while_claimed<'a>(
    port: &'a PlicPort<Lock>,
    model: &Model,
    from: usize,
    to: usize,
    register: usize,
) -> PlicClaim<'a, Lock> {
    port.configure_source(source(1), &[context(from)]).unwrap();
    model.pending(register, 1);
    let claim = port.claim(context(from)).unwrap().unwrap();
    port.configure_source(source(1), &[context(to)]).unwrap();
    model.write(PRIORITY, 5);
    model.take_writes();
    claim
}

fn check_transient_rejection(rejection: (usize, u32)) {
    let (port, model) = controller();
    let claim = migrate_while_claimed(&port, &model, 0, 2, CLAIM);
    *model.reject_once.lock().unwrap() = Some(rejection);
    drop(claim);
    assert_eq!(model.completions(), [(CLAIM, 1)]);
    assert_eq!(model.read(ENABLE), 0);
    assert_eq!(model.read(OTHER_ENABLE), 2);
    assert_eq!(model.read(PRIORITY), 5);
}

#[test]
fn dropped_claim_retries_a_rejected_write_before_eoi() {
    check_transient_rejection((ENABLE, 2));
    check_transient_rejection((PRIORITY, 0));
}

#[test]
fn dropped_claim_retries_only_cleanup_after_eoi() {
    check_transient_rejection((ENABLE, 0));
    check_transient_rejection((PRIORITY, 5));
}

#[test]
fn dropped_claim_blocks_rerouting_until_its_unfinished_step_succeeds() {
    // Context zero is a valid receiver. A sparse, nonzero original
    // context must survive the same handoff without being renumbered.
    check_deferred_recovery(0, 2, CLAIM, ENABLE, OTHER_ENABLE);
    check_deferred_recovery(2, 0, OTHER_CLAIM, OTHER_ENABLE, ENABLE);
}

fn check_deferred_recovery(
    from: usize,
    to: usize,
    completion: usize,
    original_word: usize,
    target_word: usize,
) {
    for rejection in [(original_word, 2), (original_word, 0), (PRIORITY, 5)] {
        let (port, model) = controller();
        let claim = migrate_while_claimed(&port, &model, from, to, completion);
        *model.reject_until_cleared.lock().unwrap() = Some(rejection);
        let expected = if rejection == (original_word, 2) {
            drop(claim);
            0
        } else {
            assert_eq!(claim.complete_or_defer(), Err(PlicError::RestoreFailed));
            1
        };
        assert_eq!(model.completions().len(), expected);
        assert_eq!(
            port.configure_source(source(1), &[context(to)]),
            Err(PlicError::RestoreFailed)
        );
        assert_eq!(
            port.disable_source(source(1)),
            Err(PlicError::RestoreFailed)
        );
        assert_eq!(model.completions().len(), expected);
        assert_eq!(model.read(target_word), 2);

        if expected == 0 {
            // Recovery can send EOI and then fail again during cleanup.
            *model.reject_until_cleared.lock().unwrap() = Some((original_word, 0));
            assert_eq!(
                port.retry_completion(source(1)),
                Err(PlicError::RestoreFailed)
            );
            assert_eq!(model.completions(), [(completion, 1)]);
        }
        // A different source in the same enable word must remain usable.
        port.configure_source(source(31), &[context(from)]).unwrap();
        *model.reject_until_cleared.lock().unwrap() = None;
        port.disable_source(source(1)).unwrap();
        assert_eq!(model.completions(), [(completion, 1)]);
        assert_eq!(model.read(original_word), 1 << 31);
        assert_eq!(model.read(target_word), 0);
        assert_eq!(model.read(PRIORITY), 5);
        port.configure_source(source(1), &[context(from)]).unwrap();
        assert_eq!(model.completions(), [(completion, 1)]);
        assert_eq!(model.read(original_word), (1 << 31) | 2);
    }
}

#[test]
fn enabled_claims_complete_once_on_the_issuing_instance() {
    let (left, a) = controller();
    let (right, b) = controller();
    for (port, model) in [(&left, &a), (&right, &b)] {
        port.configure_source(source(1), &[context(2)]).unwrap();
        model.pending(OTHER_CLAIM, 1);
        model.take_writes();
    }
    let first = left.claim(context(2)).unwrap().unwrap();
    let second = right.claim(context(2)).unwrap().unwrap();
    assert!(first.try_complete().is_ok());
    assert_eq!(a.take_writes(), [(OTHER_CLAIM, 1)]);
    assert!(b.take_writes().is_empty());
    drop(second);
    assert_eq!(b.take_writes(), [(OTHER_CLAIM, 1)]);
    assert!(a.take_writes().is_empty());
}

#[test]
fn unexpected_claim_is_retired_without_exposing_an_invalid_source() {
    let (port, model) = controller();
    model.pending(CLAIM, 41);
    assert_eq!(
        port.claim(context(0)).err(),
        Some(PlicError::UnexpectedSource(41))
    );
    assert_eq!(model.take_writes(), [(CLAIM, 41)]);
    model.pending(CLAIM, 1024);
    assert_eq!(
        port.claim(context(0)).err(),
        Some(PlicError::UnexpectedSource(1024))
    );
    assert!(port.claim(context(0)).unwrap().is_none());
    assert!(model.take_writes().is_empty());
}

#[test]
fn invalid_targets_and_sources_leave_the_previous_route_intact() {
    let (port, model) = controller();
    port.configure_source(source(40), &[context(2)]).unwrap();
    model.take_writes();
    for targets in [&[][..], &[context(0), context(1)]] {
        assert_eq!(
            port.configure_source(source(40), targets),
            Err(PlicError::InvalidContext)
        );
    }
    assert_eq!(
        port.claim(context(1)).err(),
        Some(PlicError::InvalidContext)
    );
    assert_eq!(
        port.configure_source(source(41), port.contexts()),
        Err(PlicError::InvalidSource)
    );
    assert_eq!(
        port.disable_source(source(41)),
        Err(PlicError::InvalidSource)
    );
    assert!(model.take_writes().is_empty());
    assert_eq!(model.read(OTHER_ENABLE + 4), 1 << 8);
}

#[test]
fn rejected_routing_writes_do_not_publish_or_leave_a_partial_destination() {
    let (port, model) = controller();
    let irq = source(1);
    let route = || {
        (
            model.read(ENABLE),
            model.read(OTHER_ENABLE),
            model.read(PRIORITY),
        )
    };
    let reject = |reg, value| *model.reject_once.lock().unwrap() = Some((reg, value));

    // A refused write on the second target must undo the first one.
    reject(OTHER_ENABLE, 2);
    assert!(port.configure_source(irq, port.contexts()).is_err());
    assert_eq!(route(), (0, 0, 0));

    port.configure_source(irq, &[context(0)]).unwrap();
    model.take_writes();
    reject(ENABLE, 0);
    assert!(port.configure_source(irq, &[context(2)]).is_err());
    assert_eq!(route(), (2, 0, 1));
    assert!(!model.take_writes().contains(&(OTHER_ENABLE, 2)));

    // The old route must also survive a failure after its removal.
    model.write(PRIORITY, 5);
    reject(OTHER_ENABLE, 2);
    assert!(port.configure_source(irq, &[context(2)]).is_err());
    assert_eq!(route(), (2, 0, 5));
    reject(PRIORITY, 1);
    assert!(port.configure_source(irq, &[context(2)]).is_err());
    assert_eq!(route(), (2, 0, 5));

    port.configure_source(irq, port.contexts()).unwrap();
    reject(OTHER_ENABLE, 0);
    assert!(port.disable_source(irq).is_err());
    assert_eq!(route(), (2, 2, 1));
    port.disable_source(irq).unwrap();
    assert_eq!(route(), (0, 0, 1));
}

#[test]
fn retry_after_completion_repairs_the_temporary_bit_without_replaying_eoi() {
    let (port, model) = controller();
    for reconfigure in [false, true] {
        port.configure_source(source(1), &[context(0)]).unwrap();
        model.pending(CLAIM, 1);
        let claim = port.claim(context(0)).unwrap().unwrap();
        port.disable_source(source(1)).unwrap();
        model.take_writes();
        *model.reject_once.lock().unwrap() = Some((ENABLE, 0));
        let owner = claim
            .try_complete()
            .expect_err("temporary bit did not clear");
        assert_eq!(model.read(PRIORITY), 0);
        if reconfigure {
            port.configure_source(source(1), &[context(0)]).unwrap();
        }
        assert!(owner.try_complete().is_ok());
        assert_eq!(model.read(ENABLE), if reconfigure { 2 } else { 0 });
        assert_eq!(model.read(PRIORITY), 1);
        assert_eq!(
            model
                .take_writes()
                .iter()
                .filter(|&&(reg, _)| reg == CLAIM)
                .count(),
            1
        );
    }
}
