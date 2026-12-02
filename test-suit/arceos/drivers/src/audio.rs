//! Real-device audio test support shared by the QEMU cases.

extern crate alloc;
extern crate ax_std as std;

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ax_driver::{
    BindingInfo,
    audio::{
        AudioDevice, Control, ControlStep, DataGroup, Direction, Error, GroupId, IrqEndpoint,
        Parts, Progress, Run, StreamInfo,
    },
};

pub const TIMEOUT_NS: u64 = 5_000_000_000;

struct IrqWork {
    acknowledged: AtomicU64,
    control: AtomicBool,
    groups: AtomicU64,
    group_events: [AtomicU64; 64],
}

impl IrqWork {
    fn new() -> Self {
        Self {
            acknowledged: AtomicU64::new(0),
            control: AtomicBool::new(false),
            groups: AtomicU64::new(0),
            group_events: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    fn publish(&self, ack: ax_driver::audio::IrqAck) {
        if ack.handled {
            self.acknowledged.fetch_add(1, Ordering::Release);
        }
        if ack.control_work {
            self.control.store(true, Ordering::Release);
        }
        for bit in 0u16..64 {
            let group = GroupId(bit);
            if ack.groups.contains(group) {
                self.group_events[usize::from(bit)].fetch_add(1, Ordering::Release);
                self.groups.fetch_or(1u64 << bit, Ordering::Release);
            }
        }
    }
}

struct RegisteredIrq {
    work: Arc<IrqWork>,
    _source: ax_driver::audio::IrqSourceId,
}

pub struct AudioRig {
    pub control: Box<dyn Control>,
    pub groups: Vec<Box<dyn DataGroup>>,
    pub streams: Box<[StreamInfo]>,
    irqs: Vec<RegisteredIrq>,
    irq_handles: Vec<ax_hal::irq::IrqHandle>,
}

impl AudioRig {
    pub fn take(device: Box<dyn AudioDevice>, binding: &BindingInfo) -> Self {
        let Parts {
            streams,
            control,
            groups,
            irqs,
        } = device.into_parts().expect("audio endpoint split failed");
        let mut rig = Self {
            control,
            groups: groups.into_vec(),
            streams,
            irqs: Vec::with_capacity(irqs.len()),
            irq_handles: Vec::with_capacity(irqs.len()),
        };
        for IrqEndpoint {
            source_id,
            mut handler,
        } in irqs
        {
            let binding_irq = binding
                .irq_for_source_cloned(usize::from(source_id.0))
                .expect("audio IRQ source has no platform binding");
            let irq = ax_runtime::irq::resolve_binding_irq(binding_irq)
                .expect("audio IRQ binding could not be resolved");
            let work = Arc::new(IrqWork::new());
            let irq_work = Arc::clone(&work);

            // PCI INTx is shared. The platform's shared action serializes this
            // FnMut handler; it only acknowledges hardware and publishes atomics.
            let request = ax_hal::irq::IrqRequest::new(move |_| {
                let ack = handler.ack();
                irq_work.publish(ack);
                if ack.handled {
                    ax_hal::irq::IrqReturn::Handled
                } else {
                    ax_hal::irq::IrqReturn::Unhandled
                }
            })
            .share_mode(ax_hal::irq::ShareMode::Shared)
            .scope(ax_hal::irq::IrqScope::Global)
            .execution(ax_hal::irq::IrqExecution::NonReentrant)
            .affinity(ax_hal::irq::IrqAffinity::Any);
            let handle = ax_hal::irq::request_irq(irq, request).expect("register shared audio IRQ");
            rig.irq_handles.push(handle);
            rig.irqs.push(RegisteredIrq {
                work,
                _source: source_id,
            });
        }
        assert!(
            !rig.irqs.is_empty(),
            "audio device exposed no IRQ endpoints"
        );
        rig
    }

    pub fn wait_and_service(&mut self) {
        let deadline = ax_hal::time::monotonic_time_nanos().saturating_add(TIMEOUT_NS);
        loop {
            let mut did_work = false;
            for irq in &self.irqs {
                if irq.work.control.swap(false, Ordering::AcqRel) {
                    self.control
                        .service()
                        .expect("audio control IRQ service failed");
                    did_work = true;
                }
                let pending = irq.work.groups.swap(0, Ordering::AcqRel);
                for bit in 0..64 {
                    if pending & (1u64 << bit) == 0 {
                        continue;
                    }
                    let id = GroupId(bit);
                    let group = self
                        .groups
                        .iter_mut()
                        .find(|group| group.id() == id)
                        .expect("IRQ acknowledged an unknown audio group");
                    group.service().expect("audio data IRQ service failed");
                    did_work = true;
                }
            }
            if did_work {
                return;
            }
            assert!(
                ax_hal::time::monotonic_time_nanos() < deadline,
                "no real audio IRQ work arrived"
            );
            std::thread::yield_now();
        }
    }

    pub fn irq_count(&self) -> u64 {
        self.irqs
            .iter()
            .map(|irq| irq.work.acknowledged.load(Ordering::Acquire))
            .sum()
    }

    pub fn group_irq_count(&self, group: GroupId) -> u64 {
        self.irqs.iter().fold(0, |total, irq| {
            total + irq.work.group_events[usize::from(group.0)].load(Ordering::Acquire)
        })
    }

    pub fn group_mut(&mut self, id: GroupId) -> &mut dyn DataGroup {
        self.groups
            .iter_mut()
            .find(|group| group.id() == id)
            .expect("stream references an absent data group")
            .as_mut()
    }

    pub fn progress(&self, id: GroupId, run: Run) -> Result<Progress, Error> {
        self.groups
            .iter()
            .find(|group| group.id() == id)
            .expect("stream references an absent data group")
            .progress(run)
    }

    pub fn control_step<T>(
        &mut self,
        name: &str,
        mut operation: impl FnMut(&mut dyn Control) -> Result<ControlStep<T>, Error>,
    ) -> T {
        let deadline = ax_hal::time::monotonic_time_nanos().saturating_add(TIMEOUT_NS);
        loop {
            let step = operation(self.control.as_mut())
                .unwrap_or_else(|error| panic!("audio {name} failed: {error:?}"));
            match step {
                ControlStep::Ready(value) => return value,
                ControlStep::WaitIrq => self.wait_and_service(),
                ControlStep::RetryAfter(delay) => {
                    assert!(
                        ax_hal::time::monotonic_time_nanos() < deadline,
                        "audio {name} timed out"
                    );
                    // Control may have asked a group to publish buffers before
                    // a command can go on the wire. Drivers still require a
                    // hardware IRQ before reclaiming any used entries.
                    for group in &mut self.groups {
                        group
                            .service()
                            .unwrap_or_else(|error| panic!("audio {name} data service: {error:?}"));
                    }
                    ax_hal::time::busy_wait(delay);
                }
            }
        }
    }

    #[cfg(any(
        driver_case = "hda-duplex",
        driver_case = "virtio-snd",
        driver_case = "virtio-snd-aarch64",
    ))]
    pub fn wait_frames(&mut self, group: GroupId, run: Run, frames: u64) -> Progress {
        let deadline = ax_hal::time::monotonic_time_nanos().saturating_add(TIMEOUT_NS);
        loop {
            let progress = self
                .progress(group, run)
                .expect("audio progress query failed");
            if progress.hw_frames >= frames {
                return progress;
            }
            assert!(
                ax_hal::time::monotonic_time_nanos() < deadline,
                "audio hardware frame progress timed out"
            );
            self.wait_and_service();
        }
    }

    pub fn shutdown(mut self) {
        self.control.quiesce_irqs().expect("mask audio device IRQs");
        for handle in self.irq_handles.drain(..) {
            ax_hal::irq::disable_irq(handle).expect("disable platform audio IRQ action");
            ax_hal::irq::synchronize_irq(handle).expect("synchronize platform audio IRQ action");
            ax_hal::irq::free_irq(handle).expect("free platform audio IRQ action");
        }
        let deadline = ax_hal::time::monotonic_time_nanos().saturating_add(TIMEOUT_NS);
        loop {
            match self
                .control
                .shutdown()
                .expect("audio device shutdown failed")
            {
                ControlStep::Ready(()) => break,
                ControlStep::WaitIrq => {
                    self.control.service().expect("service audio shutdown work");
                }
                ControlStep::RetryAfter(delay) => ax_hal::time::busy_wait(delay),
            }
            assert!(
                ax_hal::time::monotonic_time_nanos() < deadline,
                "audio shutdown timed out"
            );
        }
    }
}

pub fn find_streams(streams: &[StreamInfo], direction: Direction, count: usize) -> Vec<StreamInfo> {
    let found: Vec<_> = streams
        .iter()
        .filter(|stream| stream.direction == direction)
        .cloned()
        .collect();
    assert_eq!(
        found.len(),
        count,
        "unexpected number of {direction:?} streams"
    );
    found
}

pub fn shared_stereo_config(streams: &[StreamInfo]) -> ax_driver::audio::Config {
    use ax_driver::audio::Format;
    let config = streams
        .first()
        .expect("no streams to configure")
        .configs
        .iter()
        .copied()
        .find(|config| {
            config.format == Format::S16Le && config.rate_hz == 48_000 && config.channels == 2
        })
        .expect("no supported interleaved 48 kHz stereo S16 configuration");
    assert!(
        streams
            .iter()
            .all(|stream| stream.configs.contains(&config)),
        "logical streams do not share the selected PCM configuration"
    );
    assert!(config.period_bytes().is_some());
    config
}

pub fn prepare(rig: &mut AudioRig, stream: &StreamInfo, config: ax_driver::audio::Config) -> Run {
    assert!(stream.configs.contains(&config));
    rig.control_step("configure", |control| control.configure(stream.id, config))
}

pub fn start(rig: &mut AudioRig, run: Run) {
    rig.control_step("start", |control| control.start(run));
}

pub fn finish(rig: &mut AudioRig, run: Run, how: ax_driver::audio::Finish) {
    rig.control_step("finish", |control| control.finish(run, how));
}

#[cfg(any(
    driver_case = "hda-duplex",
    driver_case = "virtio-snd",
    driver_case = "virtio-snd-aarch64",
))]
pub fn wait_for_group_progress(
    rig: &mut AudioRig,
    group: GroupId,
    run: Run,
    frames: u64,
) -> Progress {
    let progress = rig.wait_frames(group, run, frames);
    assert!(
        rig.group_irq_count(group) > 0,
        "frame progress occurred without an IRQ for its data group"
    );
    progress
}
