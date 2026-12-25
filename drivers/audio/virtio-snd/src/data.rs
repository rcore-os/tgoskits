//! One owner per PCM virtqueue, with descriptor slots routed to stream sessions.

use alloc::{sync::Arc, vec::Vec};
use core::{cmp::min, ops::Range};

use rdif_audio::{
    DataGroup, Direction, Error, GroupId, Progress, Run,
    locking::{AudioLocks, TaskMutex},
};

use crate::{
    Hal, Phase, Session, Stream, group_for,
    protocol::{self, FRAME_BYTES, PCM_OFFSET, PCM_STATUS, PERIOD_BYTES, PERIODS},
    queue::{Buffer, MAX_SLOTS, Queue, Used},
    transport::{QueueIndex, Shared},
};

#[derive(Clone, Copy)]
struct Flight {
    run: Run,
    bytes: usize,
    sequence: u64,
}

#[derive(Clone, Copy)]
enum Slot {
    Idle,
    Staged(Run),
    InFlight(Flight),
    Captured {
        flight: Flight,
        offset: usize,
        bytes: usize,
    },
}

pub(crate) struct SoundGroup<H: Hal, L: AudioLocks> {
    shared: Arc<Shared<L>>,
    queue: Queue<H, L>,
    direction: Direction,
    streams: Vec<Arc<Stream<L>>>,
    slots: [Slot; MAX_SLOTS],
}

impl<H: Hal, L: AudioLocks> SoundGroup<H, L> {
    pub(crate) fn new(
        shared: &Arc<Shared<L>>,
        queue: Queue<H, L>,
        direction: Direction,
        streams: Vec<Arc<Stream<L>>>,
    ) -> Result<Self, Error> {
        if streams.len() * PERIODS > MAX_SLOTS {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            shared: Arc::clone(shared),
            queue,
            direction,
            streams,
            slots: [Slot::Idle; MAX_SLOTS],
        })
    }

    fn index(&self) -> QueueIndex {
        match self.direction {
            Direction::Playback => QueueIndex::Tx,
            Direction::Capture => QueueIndex::Rx,
        }
    }

    fn stream_index(&self, run: Run) -> Result<usize, Error> {
        self.shared.signals.ensure_live()?;
        self.streams
            .iter()
            .position(|stream| stream.id == run.stream())
            .ok_or(Error::Invalid)
    }

    fn slots_for(stream: usize) -> Range<usize> {
        let start = stream * PERIODS;
        start..start + PERIODS
    }

    fn discard_stale(&mut self, stream: usize, state: &Session) {
        for index in Self::slots_for(stream) {
            let run = match self.slots[index] {
                Slot::Staged(run) => run,
                Slot::Captured { flight, .. } => flight.run,
                Slot::Idle | Slot::InFlight(_) => continue,
            };
            if state.aborting || state.run != Some(run) {
                self.slots[index] = Slot::Idle;
            }
        }
    }

    fn submit(&mut self, slot: usize, flight: Flight, state: &mut Session) {
        let stream = u32::from(flight.run.stream().0).to_le_bytes();
        self.queue.write(slot, 0, &stream);
        let header = Buffer::input(0, PCM_OFFSET);
        match self.direction {
            Direction::Playback => {
                let status = PCM_OFFSET + flight.bytes;
                self.queue.clear(slot, status, PCM_STATUS);
                self.queue.submit(
                    slot,
                    &[
                        header,
                        Buffer::input(PCM_OFFSET, flight.bytes),
                        Buffer::output(status, PCM_STATUS),
                    ],
                );
            }
            Direction::Capture => {
                // QEMU places the status immediately after the bytes actually recorded.
                let length = flight.bytes + PCM_STATUS;
                self.queue.clear(slot, PCM_OFFSET, length);
                self.queue
                    .submit(slot, &[header, Buffer::output(PCM_OFFSET, length)]);
            }
        }
        self.slots[slot] = Slot::InFlight(flight);
        state.outstanding += 1;
    }

    fn submit_tail(&mut self, stream: usize, run: Run, state: &mut Session) -> Result<bool, Error> {
        if state.phase != Phase::Draining || state.staged_bytes == 0 || state.xrun {
            return Ok(false);
        }
        let slot = Self::slots_for(stream)
            .find(|&slot| matches!(self.slots[slot], Slot::Staged(candidate) if candidate == run))
            .ok_or(Error::Device)?;
        let bytes = core::mem::take(&mut state.staged_bytes);
        self.submit(
            slot,
            Flight {
                run,
                bytes,
                sequence: 0,
            },
            state,
        );
        Ok(true)
    }

    fn replenish_capture(
        &mut self,
        stream: usize,
        run: Run,
        state: &mut Session,
    ) -> Result<bool, Error> {
        if state.aborting || !matches!(state.phase, Phase::Starting | Phase::Running) || state.xrun
        {
            return Ok(false);
        }
        self.discard_empty_capture(stream, run, state);
        let mut submitted = false;
        for slot in Self::slots_for(stream) {
            if !matches!(self.slots[slot], Slot::Idle) {
                continue;
            }
            let sequence = state.capture_submit;
            state.capture_submit = sequence.checked_add(1).ok_or(Error::Device)?;
            self.submit(
                slot,
                Flight {
                    run,
                    bytes: PERIOD_BYTES,
                    sequence,
                },
                state,
            );
            submitted = true;
        }
        Ok(submitted)
    }

    fn captured(&self, stream: usize, run: Run, sequence: u64) -> Option<usize> {
        Self::slots_for(stream).find(|&i| matches!(self.slots[i], Slot::Captured { flight, .. } if flight.run == run && flight.sequence == sequence))
    }

    fn discard_empty_capture(&mut self, stream: usize, run: Run, state: &mut Session) {
        while let Some(slot) = self.captured(stream, run, state.capture_read) {
            if !matches!(self.slots[slot], Slot::Captured { bytes: 0, .. }) {
                break;
            }
            self.slots[slot] = Slot::Idle;
            // Submission checked that this sequence has a successor.
            state.capture_read += 1;
        }
    }

    fn complete(&mut self, used: Used) -> Result<(), Error> {
        let stream = self.streams.get(used.slot / PERIODS).ok_or(Error::Device)?;
        let Slot::InFlight(flight) = core::mem::replace(&mut self.slots[used.slot], Slot::Idle)
        else {
            return Err(Error::Device);
        };
        if flight.run.stream() != stream.id {
            return Err(Error::Device);
        }
        let mut state = stream.state.lock();
        if !state.reclaim(flight.run)? {
            return Ok(());
        }
        let result = self.completed_bytes(&used, flight);
        if state.aborting || state.xrun {
            return Ok(());
        }
        match result {
            Ok(bytes) => {
                state.hw_frames = state
                    .hw_frames
                    .checked_add((bytes / FRAME_BYTES) as u64)
                    .ok_or(Error::Device)?;
                if self.direction == Direction::Capture {
                    self.slots[used.slot] = Slot::Captured {
                        flight,
                        offset: 0,
                        bytes,
                    };
                }
            }
            Err(_) => state.xrun = true,
        }
        Ok(())
    }

    fn completed_bytes(&self, used: &Used, flight: Flight) -> Result<usize, Error> {
        let bytes = protocol::completion_bytes(self.direction, used.len, flight.bytes)?;
        let mut response = [0; 4];
        self.queue
            .read(used.slot, PCM_OFFSET + bytes, &mut response);
        protocol::status(response)?;
        Ok(bytes)
    }

    fn service_streams(&mut self) -> Result<bool, Error> {
        let mut work = false;
        for index in 0..self.streams.len() {
            let stream = Arc::clone(&self.streams[index]);
            let mut state = stream.state.lock();
            self.discard_stale(index, &state);
            let Some(run) = state.run else {
                continue;
            };
            let submitted = match self.direction {
                Direction::Playback => self.submit_tail(index, run, &mut state)?,
                Direction::Capture => self.replenish_capture(index, run, &mut state)?,
            };
            if submitted {
                // Serialize this stream's last notify with control's STOP and RELEASE.
                self.queue.notify()?;
                work = true;
            }
        }
        Ok(work)
    }
}

impl<H: Hal + 'static, L: AudioLocks> DataGroup for SoundGroup<H, L> {
    fn id(&self) -> GroupId {
        group_for(self.direction)
    }

    fn write(&mut self, run: Run, pcm: &[u8]) -> Result<u32, Error> {
        let stream = self.stream_index(run)?;
        if self.direction != Direction::Playback || !pcm.len().is_multiple_of(FRAME_BYTES) {
            return Err(Error::Invalid);
        }
        let owner = Arc::clone(&self.streams[stream]);
        let mut state = owner.state.lock();
        state.validate(run)?;
        state.has_data()?;
        if state.phase == Phase::Draining {
            return Err(Error::BadState);
        }
        self.discard_stale(stream, &state);
        let mut copied = 0;
        let mut submitted = false;
        while copied < pcm.len() {
            let Some(slot) = Self::slots_for(stream)
                .find(|&i| matches!(self.slots[i], Slot::Staged(_)))
                .or_else(|| Self::slots_for(stream).find(|&i| matches!(self.slots[i], Slot::Idle)))
            else {
                break;
            };
            let count = min(PERIOD_BYTES - state.staged_bytes, pcm.len() - copied);
            self.queue.write(
                slot,
                PCM_OFFSET + state.staged_bytes,
                &pcm[copied..copied + count],
            );
            copied += count;
            state.staged_bytes += count;
            if state.staged_bytes == PERIOD_BYTES {
                state.staged_bytes = 0;
                self.submit(
                    slot,
                    Flight {
                        run,
                        bytes: PERIOD_BYTES,
                        sequence: 0,
                    },
                    &mut state,
                );
                submitted = true;
            } else {
                self.slots[slot] = Slot::Staged(run);
            }
        }
        if submitted {
            self.queue.notify()?;
        }
        frame_count(copied, pcm.is_empty())
    }

    fn read(&mut self, run: Run, pcm: &mut [u8]) -> Result<u32, Error> {
        let stream = self.stream_index(run)?;
        if self.direction != Direction::Capture || !pcm.len().is_multiple_of(FRAME_BYTES) {
            return Err(Error::Invalid);
        }
        let owner = Arc::clone(&self.streams[stream]);
        let mut state = owner.state.lock();
        state.validate(run)?;
        state.has_data()?;
        if state.phase != Phase::Running {
            return Err(Error::BadState);
        }
        let mut copied = 0;
        while copied < pcm.len() {
            let Some(slot) = self.captured(stream, run, state.capture_read) else {
                break;
            };
            let Slot::Captured {
                flight,
                offset,
                bytes,
            } = self.slots[slot]
            else {
                return Err(Error::Device);
            };
            let count = min(bytes - offset, pcm.len() - copied);
            if count != 0 {
                self.queue
                    .read(slot, PCM_OFFSET + offset, &mut pcm[copied..copied + count]);
                copied += count;
            }
            if offset + count == bytes {
                self.slots[slot] = Slot::Idle;
                state.capture_read += 1;
            } else {
                self.slots[slot] = Slot::Captured {
                    flight,
                    offset: offset + count,
                    bytes,
                };
            }
        }
        if self.replenish_capture(stream, run, &mut state)? {
            self.queue.notify()?;
        }
        frame_count(copied, pcm.is_empty())
    }

    fn progress(&self, run: Run) -> Result<Progress, Error> {
        let stream = self.stream_index(run)?;
        let state = self.streams[stream].state.lock();
        state.validate(run)?;
        if state.phase == Phase::Idle {
            return Ok(Progress {
                hw_frames: state.hw_frames,
                available_frames: 0,
            });
        }
        state.has_data()?;
        let available = match self.direction {
            Direction::Playback if state.phase == Phase::Draining => 0,
            Direction::Playback => {
                (PERIODS - state.outstanding) * PERIOD_BYTES - state.staged_bytes
            }
            Direction::Capture => {
                let mut available = 0;
                for sequence in state.capture_read..state.capture_submit {
                    let Some(slot) = self.captured(stream, run, sequence) else {
                        break;
                    };
                    if let Slot::Captured { offset, bytes, .. } = self.slots[slot] {
                        available += bytes - offset;
                    }
                }
                available
            }
        };
        Ok(Progress {
            hw_frames: state.hw_frames,
            available_frames: (available / FRAME_BYTES) as u32,
        })
    }

    fn service(&mut self) -> Result<bool, Error> {
        self.shared.signals.ensure_live()?;
        let index = self.index();
        let irq_work = self.shared.signals.take(index);
        let kick = self.shared.signals.take_kick(index);
        if !irq_work && !kick {
            return Ok(false);
        }
        let mut work = false;
        if irq_work {
            for _ in 0..MAX_SLOTS {
                let Some(used) = self
                    .queue
                    .pop()
                    .inspect_err(|_| self.shared.signals.close())?
                else {
                    break;
                };
                self.complete(used)
                    .inspect_err(|_| self.shared.signals.close())?;
                work = true;
            }
        }
        Ok(self.service_streams()? || work)
    }
}

fn frame_count(bytes: usize, empty: bool) -> Result<u32, Error> {
    if bytes == 0 && !empty {
        return Err(Error::Again);
    }
    Ok((bytes / FRAME_BYTES) as u32)
}
