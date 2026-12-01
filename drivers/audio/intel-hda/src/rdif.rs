//! Portable control, per-descriptor data groups, and the INTx endpoint.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence},
    time::Duration,
};

use rdif_audio::{
    AudioDevice, Config, Control, ControlStep, DataGroup, Direction, DriverGeneric, Error, Finish,
    GroupId, GroupMask, HardIrq, IrqAck, IrqEndpoint, IrqSourceId, Parts, Progress, Run, StreamId,
    StreamInfo,
};

use crate::{
    Controller, HdaIo,
    RegisterWidth::{Byte, Dword, Word},
    bringup::{Descriptor, wait_mmio, write_address},
    desc::FORMAT,
    pcm::{BUFFER_BYTES, CODEC_QUEUE_FRAMES, CONFIG, PERIOD_BYTES, Pcm, Phase, Sample},
    regs,
};

const RETRY: ControlStep<()> = ControlStep::RetryAfter(Duration::from_micros(50));
const DRAIN_RETRY: ControlStep<()> = ControlStep::RetryAfter(Duration::from_millis(1));
const DIRECTIONS: [Direction; 2] = [Direction::Playback, Direction::Capture];
const IRQ_REVOKED: u32 = 1 << 2;
const DEVICE_REVOKED: u32 = 1 << 3;
const REVOCATIONS: u32 = (1 << 4) - 1;
const FAULTS: u32 = 0b11 << 4;
const LIFECYCLE_OWNED: u32 = 1 << 31;

impl<B: HdaIo + Send + 'static> DriverGeneric for Controller<B> {
    fn name(&self) -> &str {
        "intel-hda"
    }
}

impl<B: HdaIo + Send + Sync + 'static> AudioDevice for Controller<B> {
    fn into_parts(mut self: Box<Self>) -> Result<Parts, Error> {
        let mut streams = Vec::new();
        let mut slots = [None, None];
        // QEMU's analog codec can transfer its entire timer queue in one
        // catch-up burst. Physical controllers are bounded by SDnFIFOS.
        let playback_burst = if self.routes()[0].is_some_and(|route| {
            matches!(
                route.vendor,
                0x1af4_0011 | 0x1af4_0012 | 0x1af4_0021 | 0x1af4_0022 | 0x1af4_0031 | 0x1af4_0032
            )
        }) {
            CODEC_QUEUE_FRAMES
        } else {
            0
        };
        for (index, sd) in self.descriptors().into_iter().enumerate() {
            let Some(sd) = sd else { continue };
            let direction = DIRECTIONS[index];
            let group = GroupId(index as u16);
            let pcm = Pcm::new(&self.dma, direction, playback_burst).map_err(setup_error)?;
            slots[index] = Some(Stream {
                sd,
                group,
                pcm: Some(Loan::new(pcm)),
                status_owner: Loan::new(()),
                irq_armed: AtomicBool::new(false),
                mailbox: Mailbox::default(),
                running: AtomicBool::new(false),
            });
            streams.push(StreamInfo {
                id: StreamId(group.0),
                direction,
                group,
                configs: Box::new([CONFIG]),
            });
        }
        if slots[1].is_some() {
            self.enable_positions().map_err(setup_error)?;
        }
        let shared = Arc::new(Shared {
            controller: *self,
            streams: slots,
            lifecycle: AtomicU32::new(0),
            serviced: AtomicU32::new(0),
            irq_mask: AtomicU32::new(0),
        });
        let groups = streams
            .iter()
            .map(|stream| {
                Box::new(Group {
                    shared: shared.clone(),
                    id: stream.group,
                    staging: if stream.direction == Direction::Capture {
                        Box::new([0; PERIOD_BYTES])
                    } else {
                        Box::new([])
                    },
                }) as Box<dyn DataGroup>
            })
            .collect();
        Ok(Parts {
            streams: streams.into_boxed_slice(),
            control: Box::new(ControlPort {
                shared: shared.clone(),
                masked: false,
            }),
            groups,
            irqs: Box::new([IrqEndpoint {
                source_id: IrqSourceId(0),
                handler: Box::new(Intx { shared }),
            }]),
        })
    }
}

fn setup_error(error: crate::Error) -> Error {
    match error {
        crate::Error::Dma(dma_api::DmaError::NoMemory) => Error::NoMemory,
        crate::Error::DmaAddress | crate::Error::Unsupported => Error::Unsupported,
        _ => Error::Device,
    }
}

struct Shared<B: HdaIo> {
    controller: Controller<B>,
    streams: [Option<Stream>; 2],
    // Sticky endpoint revocations and per-run stop requests share ownership.
    // The MMIO owner applies all requests before releasing ownership.
    lifecycle: AtomicU32,
    serviced: AtomicU32,
    irq_mask: AtomicU32,
}

impl<B: HdaIo> Shared<B> {
    fn stream(&self, stream: StreamId) -> Result<&Stream, Error> {
        self.streams
            .get(usize::from(stream.0))
            .and_then(Option::as_ref)
            .ok_or(Error::Invalid)
    }

    fn check_live(&self) -> Result<(), Error> {
        if self.is_revoked(IRQ_REVOKED | DEVICE_REVOKED) {
            Err(Error::Gone)
        } else {
            Ok(())
        }
    }

    fn is_revoked(&self, mask: u32) -> bool {
        self.lifecycle.load(Ordering::Acquire) & mask != 0
    }

    fn try_own_lifecycle(&self) -> Option<Lifecycle<'_, B>> {
        let old = self.lifecycle.fetch_or(LIFECYCLE_OWNED, Ordering::AcqRel);
        (old & LIFECYCLE_OWNED == 0).then(|| Lifecycle { shared: self })
    }

    fn request_stop(&self, requests: u32) {
        self.lifecycle.fetch_or(requests, Ordering::AcqRel);
        // If an operation already owns the registers, it retains the DMA and
        // services this request before releasing ownership. Drop never spins
        // waiting for a preempted control operation.
        drop(self.try_own_lifecycle());
    }

    fn stop_on_xrun<T>(&self, stream: &Stream, result: Result<T, Error>) -> Result<T, Error> {
        if matches!(result, Err(Error::Xrun)) && stream.running.load(Ordering::Acquire) {
            // Called with this stream's PCM loan held: a later generation
            // cannot be installed before this fault reaches the MMIO owner.
            self.request_stop(stream.fault_bit());
        }
        result
    }

    fn service_pcm(&self, stream: &Stream, pcm: &mut Pcm) -> Result<bool, Error> {
        let Some((sequence, status, sample)) = stream.mailbox.snapshot(pcm.irq_sequence) else {
            return Ok(false);
        };
        pcm.irq_sequence = sequence;
        self.stop_on_xrun(
            stream,
            pcm.service(self.controller.io(), stream.sd.offset(), status, sample),
        )
    }
}

impl<B: HdaIo> Drop for Shared<B> {
    fn drop(&mut self) {
        if self
            .streams
            .iter()
            .flatten()
            .any(|stream| stream.running.load(Ordering::Acquire))
        {
            self.controller.quarantine_mapping();
        }
    }
}

/// Serializes task-context IRQ mask and stream RUN transitions, including Drop.
/// Hard IRQ acknowledgement never takes this ownership.
struct Lifecycle<'a, B: HdaIo> {
    shared: &'a Shared<B>,
}

impl<B: HdaIo> Lifecycle<'_, B> {
    fn mask(&self) -> u32 {
        self.shared.irq_mask.load(Ordering::Relaxed)
    }

    fn set_mask(&self, mask: u32) {
        self.shared.irq_mask.store(mask, Ordering::Relaxed);
        self.shared
            .controller
            .set_interrupts(if mask == 0 { 0 } else { regs::GIE | mask });
    }

    fn stop(&self, stream: &Stream) -> bool {
        self.set_mask(self.mask() & !stream.sd.irq_bit());
        stream.irq_armed.store(false, Ordering::Release);
        let io = self.shared.controller.io();
        if !stream.stop(io) {
            return false;
        }
        if let Some(_status) = stream.status_owner.try_borrow() {
            stream.ack_status(io, stream.read_status(io));
        }
        true
    }

    fn stop_all(&self) -> bool {
        self.set_mask(0);
        let mut stopped = true;
        for stream in self.shared.streams.iter().flatten() {
            if stream.running.load(Ordering::Acquire) {
                stopped &= self.stop(stream);
            }
        }
        stopped
    }

    fn service_revocations(&self, pending: u32) {
        if pending & DEVICE_REVOKED != 0 {
            if self.stop_all() {
                self.shared.controller.disable_positions();
            }
            self.shared.controller.stop_commands();
        } else if pending & IRQ_REVOKED != 0 {
            self.stop_all();
        } else {
            for stream in self.shared.streams.iter().flatten() {
                if pending & (stream.owner_bit() | stream.fault_bit()) != 0
                    && stream.running.load(Ordering::Acquire)
                {
                    self.stop(stream);
                }
            }
        }
    }
}

impl<B: HdaIo> Drop for Lifecycle<'_, B> {
    fn drop(&mut self) {
        let mut state = self.shared.lifecycle.load(Ordering::Acquire);
        let mut faults_serviced = 0;
        loop {
            let revoked = state & REVOCATIONS;
            let faults = state & FAULTS;
            let pending = (revoked & !self.shared.serviced.load(Ordering::Relaxed))
                | (faults & !faults_serviced);
            if pending != 0 {
                self.service_revocations(pending);
                self.shared.serviced.store(revoked, Ordering::Relaxed);
                faults_serviced |= faults;
            }
            // Each endpoint can add one sticky bit. CAS failure retries at
            // most once per new revocation and cannot lose a late request.
            match self.shared.lifecycle.compare_exchange(
                state,
                revoked,
                Ordering::Release,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => state = next,
            }
        }
    }
}

struct Stream {
    sd: Descriptor,
    group: GroupId,
    // The data owner copies PCM and consumes completions. Control borrows this
    // cell only across a state transition. No waiter spins while it is borrowed.
    pcm: Option<Loan<Pcm>>,
    // Control can take SDnSTS ownership only with this stream's IRQ masked.
    status_owner: Loan<()>,
    irq_armed: AtomicBool,
    mailbox: Mailbox,
    // Set before RUN is written. Only a successful stop can clear this claim.
    running: AtomicBool,
}

impl Stream {
    fn owner_bit(&self) -> u32 {
        1 << self.group.0
    }

    fn fault_bit(&self) -> u32 {
        self.owner_bit() << 4
    }

    fn pcm(&self) -> Option<LoanGuard<'_, Pcm>> {
        self.pcm.as_ref()?.try_borrow()
    }

    fn stop(&self, io: &impl HdaIo) -> bool {
        let offset = self.sd.offset() + regs::SD_CTL;
        io.write(offset, Byte, 0);
        if !wait_mmio(io, offset, regs::RUN, 0) {
            return false;
        }
        self.running.store(false, Ordering::Release);
        true
    }

    fn read_status(&self, io: &impl HdaIo) -> u32 {
        io.read(self.sd.offset() + regs::SD_STS, Byte) & regs::STREAM_EVENTS
    }

    fn ack_status(&self, io: &impl HdaIo, status: u32) {
        if status != 0 {
            io.write(self.sd.offset() + regs::SD_STS, Byte, status);
        }
    }

    fn fifo_bytes(&self, io: &impl HdaIo) -> Result<u32, Error> {
        let start = io.now_ns();
        for _ in 0..100_000 {
            // Some controllers publish FIFO depth asynchronously after FMT.
            let encoded = io.read(self.sd.offset() + regs::SD_FIFOS, Word);
            if encoded != 0 && encoded < u32::from(u16::MAX) {
                return Ok(encoded + 1);
            }
            if io.now_ns().saturating_sub(start) >= 1_000_000 {
                break;
            }
            core::hint::spin_loop();
        }
        Err(Error::TimedOut)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.running.load(Ordering::Acquire)
            && let Some(pcm) = self.pcm.take()
        {
            // No CPU endpoint survives this drop. The descriptor may still DMA.
            pcm.value.into_inner().quarantine_dma();
        }
    }
}

#[derive(Default)]
struct Mailbox {
    sequence: AtomicU64,
    position_bytes: AtomicU32,
    dma_position_bytes: AtomicU32,
    earliest_ns: AtomicU64,
    latest_ns: AtomicU64,
    status: AtomicU32,
}

impl Mailbox {
    fn reset(&self) {
        // No IRQ publisher or data reader can access this generation during reset.
        self.status.store(0, Ordering::Relaxed);
        self.sequence.store(0, Ordering::Relaxed);
    }

    fn publish(&self, sample: Sample, status: u32) {
        // Single publisher. The odd sequence encloses the writes in the same
        // atomic total order observed by the reader. Error bits are sticky.
        self.sequence.fetch_add(1, Ordering::SeqCst);
        self.position_bytes
            .store(sample.position_bytes, Ordering::SeqCst);
        self.dma_position_bytes
            .store(sample.dma_position_bytes, Ordering::SeqCst);
        self.earliest_ns.store(sample.earliest_ns, Ordering::SeqCst);
        self.latest_ns.store(sample.latest_ns, Ordering::SeqCst);
        self.status.fetch_or(status, Ordering::SeqCst);
        self.sequence.fetch_add(1, Ordering::SeqCst);
    }

    fn snapshot(&self, previous: u64) -> Option<(u64, u32, Sample)> {
        let sequence = self.sequence.load(Ordering::SeqCst);
        if sequence == previous || sequence & 1 != 0 {
            return None;
        }
        let status = self.status.load(Ordering::SeqCst);
        let sample = Sample {
            position_bytes: self.position_bytes.load(Ordering::SeqCst),
            dma_position_bytes: self.dma_position_bytes.load(Ordering::SeqCst),
            earliest_ns: self.earliest_ns.load(Ordering::SeqCst),
            latest_ns: self.latest_ns.load(Ordering::SeqCst),
        };
        // A concurrent publication will send its own work notification.
        (self.sequence.load(Ordering::SeqCst) == sequence).then_some((sequence, status, sample))
    }
}

struct ControlPort<B: HdaIo> {
    shared: Arc<Shared<B>>,
    masked: bool,
}

impl<B: HdaIo + Send + Sync + 'static> Control for ControlPort<B> {
    fn configure(&mut self, stream: StreamId, config: Config) -> Result<ControlStep<Run>, Error> {
        let Some(_lifecycle) = self.shared.try_own_lifecycle() else {
            return Ok(ControlStep::RetryAfter(Duration::from_micros(50)));
        };
        self.shared.check_live()?;
        if self.masked {
            return Err(Error::Gone);
        }
        let stream_slot = self.shared.stream(stream)?;
        if config != CONFIG {
            return Err(Error::Unsupported);
        }
        if self.shared.is_revoked(stream_slot.owner_bit()) {
            return Err(Error::Gone);
        }
        let Some(mut pcm) = stream_slot.pcm() else {
            return Ok(ControlStep::RetryAfter(Duration::from_micros(50)));
        };
        match pcm.phase {
            Phase::Idle => {}
            Phase::Gone => return Err(Error::Gone),
            _ => return Err(Error::Busy),
        }
        let Some(_status) = stream_slot.status_owner.try_borrow() else {
            return Ok(ControlStep::RetryAfter(Duration::from_micros(50)));
        };
        let io = self.shared.controller.io();
        let sd = stream_slot.sd.offset();
        let run = Run::new(stream)?;
        if !stream_slot.stop(io) {
            pcm.phase = Phase::Gone;
            return Err(Error::ShutdownUnconfirmed);
        }
        io.write(sd + regs::SD_CTL, Byte, regs::SRST);
        if !wait_mmio(io, sd + regs::SD_CTL, regs::SRST, regs::SRST) {
            pcm.phase = Phase::Gone;
            return Err(Error::TimedOut);
        }
        io.write(sd + regs::SD_CTL, Byte, 0);
        if !wait_mmio(io, sd + regs::SD_CTL, regs::SRST, 0) {
            pcm.phase = Phase::Gone;
            return Err(Error::TimedOut);
        }
        stream_slot.ack_status(io, stream_slot.read_status(io));
        stream_slot.mailbox.reset();
        self.shared.controller.clear_position(stream_slot.sd);
        io.write(sd + regs::SD_FMT, Word, u32::from(FORMAT));
        pcm.prepare(run, stream_slot.fifo_bytes(io)?)?;
        write_address(io, sd + regs::SD_BDL, pcm.bdl_address());
        io.write(sd + regs::SD_CBL, Dword, BUFFER_BYTES as u32);
        io.write(sd + regs::SD_LVI, Word, u32::from(CONFIG.periods - 1));
        io.write(sd + regs::SD_TAG, Byte, u32::from(stream.0 + 1) << 4);
        Ok(ControlStep::Ready(run))
    }

    fn start(&mut self, run: Run) -> Result<ControlStep<()>, Error> {
        let Some(lifecycle) = self.shared.try_own_lifecycle() else {
            return Ok(RETRY);
        };
        self.shared.check_live()?;
        if self.masked {
            return Err(Error::Gone);
        }
        let shared = &self.shared;
        let stream = shared.stream(run.stream())?;
        let revocations = stream.owner_bit() | IRQ_REVOKED | DEVICE_REVOKED;
        if shared.is_revoked(revocations) {
            return Err(Error::Gone);
        }
        let Some(mut pcm) = stream.pcm() else {
            return Ok(RETRY);
        };
        pcm.validate(run)?;
        if pcm.phase != Phase::Prepared {
            return Err(Error::BadState);
        }
        let io = shared.controller.io();
        // Start still owns a masked descriptor. Release status ownership
        // before enabling the level IRQ.
        {
            let Some(_status) = stream.status_owner.try_borrow() else {
                return Ok(RETRY);
            };
            pcm.start(io.now_ns())?;
            stream.ack_status(io, stream.read_status(io));
            stream.irq_armed.store(true, Ordering::Release);
        }
        if shared.is_revoked(revocations) {
            stream.irq_armed.store(false, Ordering::Release);
            pcm.retire(Finish::Abort);
            return Err(Error::Gone);
        }
        lifecycle.set_mask(lifecycle.mask() | stream.sd.irq_bit());
        stream.running.store(true, Ordering::Release);
        fence(Ordering::SeqCst);
        let ctl = stream.sd.offset() + regs::SD_CTL;
        io.write(ctl, Byte, regs::RUN | regs::STREAM_EVENTS);
        if !wait_mmio(io, ctl, regs::RUN, regs::RUN) {
            if lifecycle.stop(stream) {
                pcm.retire(Finish::Abort);
                return Err(Error::TimedOut);
            }
            pcm.phase = Phase::Gone;
            return Err(Error::ShutdownUnconfirmed);
        }
        if shared.is_revoked(revocations) {
            return Err(Error::Gone);
        }
        Ok(ControlStep::Ready(()))
    }

    fn finish(&mut self, run: Run, how: Finish) -> Result<ControlStep<()>, Error> {
        let Some(lifecycle) = self.shared.try_own_lifecycle() else {
            return Ok(RETRY);
        };
        self.shared.check_live()?;
        let shared = &self.shared;
        let stream = shared.stream(run.stream())?;
        if shared.is_revoked(stream.owner_bit()) {
            return Err(Error::Gone);
        }
        let Some(mut pcm) = stream.pcm() else {
            return Ok(RETRY);
        };
        pcm.validate(run)?;
        if pcm.phase == Phase::Idle {
            return Err(Error::BadState);
        }
        if how == Finish::Drain && !pcm.drain()? {
            // A synchronous control caller may also own the data scheduler.
            // Consume one IRQ publication through the same PCM owner, then
            // return a bounded timer retry independent of a control epoch.
            shared.service_pcm(stream, &mut pcm)?;
            if !pcm.drain()? {
                return Ok(DRAIN_RETRY);
            }
        }
        if !lifecycle.stop(stream) {
            pcm.phase = Phase::Gone;
            return Err(Error::ShutdownUnconfirmed);
        }
        pcm.retire(how);
        Ok(ControlStep::Ready(()))
    }

    fn service(&mut self) -> Result<bool, Error> {
        self.shared.check_live()?;
        Ok(false)
    }

    fn quiesce_irqs(&mut self) -> Result<(), Error> {
        let lifecycle = self.shared.try_own_lifecycle().ok_or(Error::Busy)?;
        if lifecycle.mask() != 0 {
            return Err(Error::Busy);
        }
        self.masked = true;
        lifecycle.set_mask(0);
        Ok(())
    }

    fn shutdown(&mut self) -> Result<ControlStep<()>, Error> {
        let Some(lifecycle) = self.shared.try_own_lifecycle() else {
            return Ok(RETRY);
        };
        self.masked = true;
        self.shared
            .lifecycle
            .fetch_or(DEVICE_REVOKED, Ordering::AcqRel);
        let streams_stopped = lifecycle.stop_all();
        let positions_stopped = streams_stopped && self.shared.controller.disable_positions();
        let commands_stopped = self.shared.controller.stop_commands();
        self.shared
            .serviced
            .fetch_or(DEVICE_REVOKED, Ordering::Relaxed);
        if positions_stopped && commands_stopped {
            Ok(ControlStep::Ready(()))
        } else {
            Err(Error::ShutdownUnconfirmed)
        }
    }
}

impl<B: HdaIo> Drop for ControlPort<B> {
    fn drop(&mut self) {
        self.shared.request_stop(DEVICE_REVOKED);
    }
}

struct Group<B: HdaIo> {
    shared: Arc<Shared<B>>,
    id: GroupId,
    staging: Box<[u8]>,
}

impl<B: HdaIo> Group<B> {
    fn stream(&self) -> &Stream {
        self.shared.streams[usize::from(self.id.0)]
            .as_ref()
            .expect("group owns a published descriptor")
    }

    fn validate_route(&self, run: Run) -> Result<(), Error> {
        self.shared.check_live()?;
        if run.stream().0 != self.id.0 {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

impl<B: HdaIo + Send + Sync + 'static> DataGroup for Group<B> {
    fn id(&self) -> GroupId {
        self.id
    }

    fn write(&mut self, run: Run, pcm: &[u8]) -> Result<u32, Error> {
        self.validate_route(run)?;
        let stream = self.stream();
        let mut owner = stream.pcm().ok_or(Error::Again)?;
        let result = owner.write(self.shared.controller.io(), stream.sd.offset(), run, pcm);
        self.shared.stop_on_xrun(stream, result)
    }

    fn read(&mut self, run: Run, pcm: &mut [u8]) -> Result<u32, Error> {
        self.validate_route(run)?;
        let stream = self.shared.stream(run.stream())?;
        let mut owner = stream.pcm().ok_or(Error::Again)?;
        let result = owner.read(
            self.shared.controller.io(),
            stream.sd.offset(),
            run,
            pcm,
            &mut self.staging,
        );
        self.shared.stop_on_xrun(stream, result)
    }

    fn progress(&self, run: Run) -> Result<Progress, Error> {
        self.validate_route(run)?;
        self.stream().pcm().ok_or(Error::Again)?.progress(run)
    }

    fn service(&mut self) -> Result<bool, Error> {
        self.shared.check_live()?;
        let stream = self.stream();
        let Some(mut pcm) = stream.pcm() else {
            return Err(Error::Again);
        };
        self.shared.service_pcm(stream, &mut pcm)
    }
}

impl<B: HdaIo> Drop for Group<B> {
    fn drop(&mut self) {
        self.shared.request_stop(self.stream().owner_bit());
    }
}

struct Intx<B: HdaIo> {
    shared: Arc<Shared<B>>,
}

impl<B: HdaIo + Send + Sync + 'static> HardIrq for Intx<B> {
    fn ack(&mut self) -> IrqAck {
        let mut ack = IrqAck::NONE;
        if self.shared.check_live().is_err() {
            return ack;
        }
        let io = self.shared.controller.io();
        let summary = io.read(regs::INTSTS, Dword);
        if summary & regs::GIE == 0 || summary == u32::MAX {
            return ack;
        }
        for stream in self.shared.streams.iter().flatten() {
            if summary & stream.sd.irq_bit() == 0 {
                continue;
            }
            let Some(_status) = stream.status_owner.try_borrow() else {
                continue;
            };
            if !stream.irq_armed.load(Ordering::Acquire) {
                continue;
            }
            let status = stream.read_status(io);
            if status == 0 {
                continue;
            }
            let sample = Sample::with_dma_position(io, stream.sd.offset(), || {
                (stream.group == GroupId(1))
                    .then(|| self.shared.controller.capture_position(stream.sd))
                    .flatten()
            });
            stream.ack_status(io, status);
            ack.handled = true;
            if self.shared.is_revoked(stream.owner_bit()) {
                continue;
            }
            stream.mailbox.publish(sample, status);
            if let Some(group) = GroupMask::for_group(stream.group) {
                ack.groups = ack.groups.union(group);
            }
        }
        ack
    }
}

impl<B: HdaIo> Drop for Intx<B> {
    fn drop(&mut self) {
        self.shared.request_stop(IRQ_REVOKED);
    }
}

/// A single nonblocking borrow. Its release publishes changes to the next owner.
struct Loan<T> {
    taken: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: Access to T is exclusive through the acquire/release borrow guard.
// Only a Send value can be passed between callers on different CPUs.
unsafe impl<T: Send> Sync for Loan<T> {}

impl<T> Loan<T> {
    const fn new(value: T) -> Self {
        Self {
            taken: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    fn try_borrow(&self) -> Option<LoanGuard<'_, T>> {
        self.taken
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(LoanGuard(self, PhantomData))
    }
}

struct LoanGuard<'a, T>(&'a Loan<T>, PhantomData<&'a mut T>);

impl<T> Deref for LoanGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: This guard owns the borrow and the returned reference cannot
        // outlive the guard. No other owner can access the cell before release.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> DerefMut for LoanGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: This guard is the only owner and is itself mutably borrowed.
        unsafe { &mut *self.0.value.get() }
    }
}

impl<T> Drop for LoanGuard<'_, T> {
    fn drop(&mut self) {
        self.0.taken.store(false, Ordering::Release);
    }
}
