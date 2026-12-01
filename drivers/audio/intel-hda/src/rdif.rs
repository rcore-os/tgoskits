//! Portable control, per-descriptor data groups, and the INTx endpoint.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    mem::forget,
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
    pcm::{BUFFER_BYTES, CONFIG, PERIOD_BYTES, Pcm, Phase, Sample},
    regs,
};

const RETRY: ControlStep<()> = ControlStep::RetryAfter(Duration::from_micros(50));
const DIRECTIONS: [Direction; 2] = [Direction::Playback, Direction::Capture];

impl<B: HdaIo + Send + 'static> DriverGeneric for Controller<B> {
    fn name(&self) -> &str {
        "intel-hda"
    }
}

impl<B: HdaIo + Send + Sync + 'static> AudioDevice for Controller<B> {
    fn into_parts(self: Box<Self>) -> Result<Parts, Error> {
        let mut streams = Vec::new();
        let mut slots = [None, None];
        for (index, sd) in self.descriptors().into_iter().enumerate() {
            let Some(sd) = sd else { continue };
            let direction = DIRECTIONS[index];
            let group = GroupId(index as u16);
            let pcm = Pcm::new(&self.dma, direction).map_err(setup_error)?;
            slots[index] = Some(Stream {
                sd,
                group,
                pcm: Some(Loan::new(pcm)),
                status_owner: Loan::new(()),
                irq_armed: AtomicBool::new(false),
                mailbox: Mailbox::default(),
                running: AtomicBool::new(false),
                group_alive: AtomicBool::new(true),
            });
            streams.push(StreamInfo {
                id: StreamId(group.0),
                direction,
                group,
                configs: Box::new([CONFIG]),
            });
        }
        let shared = Arc::new(Shared {
            controller: *self,
            streams: slots,
            closing: AtomicBool::new(false),
            irq_alive: AtomicBool::new(true),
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
                irq_mask: 0,
                masked: false,
                shutdown: None,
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
    closing: AtomicBool,
    irq_alive: AtomicBool,
}

impl<B: HdaIo> Shared<B> {
    fn stream(&self, stream: StreamId) -> Result<&Stream, Error> {
        self.streams
            .get(usize::from(stream.0))
            .and_then(Option::as_ref)
            .ok_or(Error::Invalid)
    }

    fn check_live(&self) -> Result<(), Error> {
        if self.closing.load(Ordering::Acquire) {
            Err(Error::Gone)
        } else {
            Ok(())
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
    group_alive: AtomicBool,
}

impl Stream {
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
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.running.load(Ordering::Acquire) {
            // No CPU endpoint survives this drop. The descriptor may still DMA.
            forget(self.pcm.take());
        }
    }
}

#[derive(Default)]
struct Mailbox {
    sequence: AtomicU64,
    position_bytes: AtomicU32,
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
            earliest_ns: self.earliest_ns.load(Ordering::SeqCst),
            latest_ns: self.latest_ns.load(Ordering::SeqCst),
        };
        // A concurrent publication will send its own work notification.
        (self.sequence.load(Ordering::SeqCst) == sequence).then_some((sequence, status, sample))
    }
}

struct ControlPort<B: HdaIo> {
    shared: Arc<Shared<B>>,
    irq_mask: u32,
    masked: bool,
    shutdown: Option<Result<(), Error>>,
}

impl<B: HdaIo> ControlPort<B> {
    fn set_mask(&mut self, mask: u32) {
        self.irq_mask = mask;
        self.shared
            .controller
            .set_interrupts(if mask == 0 { 0 } else { regs::GIE | mask });
    }

    fn close(&mut self) -> Result<(), Error> {
        if let Some(result) = self.shutdown {
            return result;
        }
        self.shared.closing.store(true, Ordering::Release);
        self.masked = true;
        self.set_mask(0);
        let io = self.shared.controller.io();
        let mut stopped = true;
        for stream in self.shared.streams.iter().flatten() {
            if stream.running.load(Ordering::Acquire) {
                stopped &= stream.stop(io);
            }
        }
        // Closing is terminal. A data operation already in progress still owns
        // an Arc, so neither its DMA storage nor the BAR can disappear under it.
        let controller = &self.shared.controller;
        stopped &= controller.stop_commands();
        let result = if stopped {
            Ok(())
        } else {
            controller.quarantine_mapping();
            Err(Error::ShutdownUnconfirmed)
        };
        self.shutdown = Some(result);
        result
    }
}

impl<B: HdaIo + Send + Sync + 'static> Control for ControlPort<B> {
    fn configure(&mut self, stream: StreamId, config: Config) -> Result<ControlStep<Run>, Error> {
        self.shared.check_live()?;
        if self.masked {
            return Err(Error::Gone);
        }
        let stream_slot = self.shared.stream(stream)?;
        if config != CONFIG {
            return Err(Error::Unsupported);
        }
        if !stream_slot.group_alive.load(Ordering::Acquire) {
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
        let asserted = wait_mmio(io, sd + regs::SD_CTL, regs::SRST, regs::SRST);
        io.write(sd + regs::SD_CTL, Byte, 0);
        if !asserted || !wait_mmio(io, sd + regs::SD_CTL, regs::SRST, 0) {
            pcm.phase = Phase::Gone;
            return Err(Error::TimedOut);
        }
        stream_slot.ack_status(io, stream_slot.read_status(io));
        stream_slot.mailbox.reset();
        let fifo = io.read(sd + regs::SD_FIFOS, Word) + 1;
        pcm.prepare(run, fifo)?;
        write_address(io, sd + regs::SD_BDL, pcm.bdl_address());
        io.write(sd + regs::SD_CBL, Dword, BUFFER_BYTES as u32);
        io.write(sd + regs::SD_LVI, Word, u32::from(CONFIG.periods - 1));
        io.write(sd + regs::SD_FMT, Word, u32::from(FORMAT));
        io.write(sd + regs::SD_TAG, Byte, u32::from(stream.0 + 1) << 4);
        Ok(ControlStep::Ready(run))
    }

    fn start(&mut self, run: Run) -> Result<ControlStep<()>, Error> {
        self.shared.check_live()?;
        if self.masked || !self.shared.irq_alive.load(Ordering::Acquire) {
            return Err(Error::Gone);
        }
        let shared = self.shared.clone();
        let stream = shared.stream(run.stream())?;
        if !stream.group_alive.load(Ordering::Acquire) {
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
        self.set_mask(self.irq_mask | stream.sd.irq_bit());
        stream.running.store(true, Ordering::Release);
        fence(Ordering::SeqCst);
        let ctl = stream.sd.offset() + regs::SD_CTL;
        io.write(ctl, Byte, regs::RUN | regs::STREAM_EVENTS);
        if !wait_mmio(io, ctl, regs::RUN, regs::RUN) {
            self.set_mask(self.irq_mask & !stream.sd.irq_bit());
            stream.irq_armed.store(false, Ordering::Release);
            if stream.stop(io) {
                pcm.retire(Finish::Abort);
                return Err(Error::TimedOut);
            }
            pcm.phase = Phase::Gone;
            return Err(Error::ShutdownUnconfirmed);
        }
        Ok(ControlStep::Ready(()))
    }

    fn finish(&mut self, run: Run, how: Finish) -> Result<ControlStep<()>, Error> {
        self.shared.check_live()?;
        let shared = self.shared.clone();
        let stream = shared.stream(run.stream())?;
        let Some(mut pcm) = stream.pcm() else {
            return Ok(RETRY);
        };
        pcm.validate(run)?;
        if pcm.phase == Phase::Idle {
            return Err(Error::BadState);
        }
        if how == Finish::Drain && !pcm.drain()? {
            if !stream.group_alive.load(Ordering::Acquire)
                || !shared.irq_alive.load(Ordering::Acquire)
            {
                return Err(Error::Gone);
            }
            return Ok(ControlStep::WaitIrq);
        }
        self.set_mask(self.irq_mask & !stream.sd.irq_bit());
        stream.irq_armed.store(false, Ordering::Release);
        let io = shared.controller.io();
        if !stream.stop(io) {
            pcm.phase = Phase::Gone;
            return Err(Error::ShutdownUnconfirmed);
        }
        // A callback that sampled the old generation can still own SDnSTS.
        // The next configure must acquire that ownership before resetting.
        if let Some(_status) = stream.status_owner.try_borrow() {
            stream.ack_status(io, stream.read_status(io));
        }
        pcm.retire(how);
        Ok(ControlStep::Ready(()))
    }

    fn service(&mut self) -> Result<bool, Error> {
        self.shared.check_live()?;
        Ok(false)
    }

    fn quiesce_irqs(&mut self) -> Result<(), Error> {
        if self.irq_mask != 0 {
            return Err(Error::Busy);
        }
        self.masked = true;
        self.set_mask(0);
        Ok(())
    }

    fn shutdown(&mut self) -> Result<ControlStep<()>, Error> {
        self.close().map(ControlStep::Ready)
    }
}

impl<B: HdaIo> Drop for ControlPort<B> {
    fn drop(&mut self) {
        let _ = self.close();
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
        stream.pcm().ok_or(Error::Again)?.write(
            self.shared.controller.io(),
            stream.sd.offset(),
            run,
            pcm,
        )
    }

    fn read(&mut self, run: Run, pcm: &mut [u8]) -> Result<u32, Error> {
        self.validate_route(run)?;
        let stream = self.shared.stream(run.stream())?;
        stream.pcm().ok_or(Error::Again)?.read(
            self.shared.controller.io(),
            stream.sd.offset(),
            run,
            pcm,
            &mut self.staging,
        )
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
        let Some((sequence, status, sample)) = stream.mailbox.snapshot(pcm.irq_sequence) else {
            return Ok(false);
        };
        pcm.irq_sequence = sequence;
        pcm.service(
            self.shared.controller.io(),
            stream.sd.offset(),
            status,
            sample,
        )
    }
}

impl<B: HdaIo> Drop for Group<B> {
    fn drop(&mut self) {
        self.stream().group_alive.store(false, Ordering::Release);
    }
}

struct Intx<B: HdaIo> {
    shared: Arc<Shared<B>>,
}

impl<B: HdaIo + Send + Sync + 'static> HardIrq for Intx<B> {
    fn ack(&mut self) -> IrqAck {
        let mut ack = IrqAck::NONE;
        if self.shared.closing.load(Ordering::Acquire) {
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
            let sample = Sample::read(io, stream.sd.offset());
            stream.ack_status(io, status);
            stream.mailbox.publish(sample, status);
            ack.handled = true;
            if let Some(group) = GroupMask::for_group(stream.group) {
                ack.groups = ack.groups.union(group);
            }
        }
        ack
    }
}

impl<B: HdaIo> Drop for Intx<B> {
    fn drop(&mut self) {
        self.shared.irq_alive.store(false, Ordering::Release);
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
