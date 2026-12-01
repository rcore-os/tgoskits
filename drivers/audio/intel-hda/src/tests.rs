use super::*;

#[test]
fn pci_admission_is_limited_to_intel_hda_class_functions() {
    let device = identify(0x8086, 0x54c8, 0x04, 0x03, 0).unwrap();
    assert_eq!(device.vendor_id(), 0x8086);
    assert_eq!(device.device_id(), 0x54c8);
    assert!(identify(0x1234, 0x54c8, 0x04, 0x03, 0).is_none());
    assert!(identify(0x8086, 0x54c8, 0x04, 0x01, 0).is_none());
    assert!(identify(0x8086, 0x54c8, 0x04, 0x03, 1).is_none());
}

#[test]
fn mapped_register_access_rejects_short_unaligned_and_overflowing_ranges() {
    assert_eq!(checked_register_range(8, 4, RegisterWidth::Dword), Ok(()));
    assert_eq!(
        checked_register_range(7, 4, RegisterWidth::Dword),
        Err(Error::RegisterRange)
    );
    assert_eq!(
        checked_register_range(8, 2, RegisterWidth::Dword),
        Err(Error::RegisterRange)
    );
    assert_eq!(
        checked_register_range(usize::MAX, usize::MAX, RegisterWidth::Word),
        Err(Error::RegisterRange)
    );
}

#[test]
fn codec_route_search_finds_supported_analog_output_path() {
    let widgets = [
        Widget {
            node: 1,
            caps: (4 << 20) | (1 << 8),
            pin_caps: 1 << 4,
            config: 0,
            connections: alloc::vec![2],
        },
        Widget {
            node: 2,
            caps: (3 << 20) | (1 << 8),
            pin_caps: 0,
            config: 0,
            connections: alloc::vec![3],
        },
        Widget {
            node: 3,
            caps: 1,
            pin_caps: 0,
            config: 0,
            connections: alloc::vec![],
        },
    ];

    let route = codec::find_route(&widgets).unwrap();
    assert_eq!(
        route
            .iter()
            .map(|widget| widget.node)
            .collect::<alloc::vec::Vec<_>>(),
        alloc::vec![1, 2, 3]
    );
}

#[test]
fn malformed_codec_child_ranges_are_rejected_before_node_access() {
    struct InvalidChildren;
    impl codec::Verbs for InvalidChildren {
        fn verb(&mut self, _codec: u8, _node: u8, operation: u16, _payload: u16) -> Result<u32> {
            Ok(if operation == 0xf00 { 0x7f0002 } else { 0 })
        }
    }

    assert!(matches!(
        codec::enumerate(&mut InvalidChildren, 1, [true, true]),
        Err(Error::InvalidParam)
    ));
}

#[cfg(feature = "rdif")]
mod duplex {
    use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
    use core::{
        alloc::Layout,
        num::NonZeroUsize,
        ptr::NonNull,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use std::{collections::BTreeMap, sync::Mutex};

    use dma_api::{
        DmaAddr, DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection,
        DmaDomainId, DmaMapHandle, DmaOp,
    };
    use rdif_audio::{
        AudioDevice, ControlStep, Direction, Error as AudioError, Finish, Parts, Run,
    };

    use super::*;
    use crate::{
        RegisterWidth::{Byte, Dword},
        desc::BufferDescriptor,
        pcm::{BUFFER_BYTES, CONFIG, PERIOD_BYTES},
        regs,
    };

    const CAPTURE: usize = 0x80;
    const PLAYBACK: usize = 0x100;
    const PERIOD_NS: u64 = 21_333_333;

    #[derive(Default)]
    struct FakeDma {
        allocations: AtomicUsize,
        freed: Mutex<Vec<u64>>,
    }

    impl DmaOp for FakeDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            // SAFETY: The DMA API supplied a validated nonzero layout.
            let ptr = NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) })?;
            let address = ptr.as_ptr() as u64;
            assert_eq!(constraints.addr_mask, u64::MAX);
            assert!(address.is_multiple_of(constraints.align as u64));
            self.allocations.fetch_add(1, Ordering::Relaxed);
            // SAFETY: The identity-mapped fake device uses the exact allocation
            // returned above, with the same live pointer and layout.
            Some(unsafe { DmaAllocHandle::new(ptr, ptr, DmaAddr::from(address), layout) })
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
            self.freed.lock().unwrap().push(handle.dma_addr().as_u64());
            // SAFETY: The allocator provided this pointer with this exact layout.
            unsafe { std::alloc::dealloc(handle.allocation_ptr().as_ptr(), handle.layout()) };
        }

        unsafe fn alloc_coherent(
            &self,
            constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            // SAFETY: This fake has unified CPU and device memory.
            unsafe { self.alloc_contiguous(constraints, layout) }
        }

        unsafe fn dealloc_coherent(
            &self,
            handle: DmaAllocHandle,
        ) -> core::result::Result<(), DmaError> {
            // SAFETY: The original allocation came from alloc_contiguous above.
            unsafe { self.dealloc_contiguous(handle) };
            Ok(())
        }

        unsafe fn map_streaming(
            &self,
            _: DmaConstraints,
            _: NonNull<u8>,
            _: NonZeroUsize,
            _: DmaDirection,
        ) -> core::result::Result<DmaMapHandle, DmaError> {
            Err(DmaError::MappingFailed)
        }

        unsafe fn unmap_streaming(&self, _: DmaMapHandle) {}
    }

    #[derive(Default)]
    struct Registers {
        values: BTreeMap<usize, u32>,
        time_ns: u64,
        verbs: Vec<(u8, u32)>,
        ignored_enable: Option<usize>,
        unconfirmed_stop: Option<usize>,
        mapping_drops: usize,
    }

    impl Registers {
        fn get(&self, offset: usize) -> u32 {
            self.values.get(&offset).copied().unwrap_or_default()
        }

        fn address(&self, offset: usize) -> u64 {
            u64::from(self.get(offset)) | (u64::from(self.get(offset + 4)) << 32)
        }

        fn command(&mut self, write_pointer: u32) {
            assert_eq!(self.get(regs::INTCTL) & regs::CIE, 0);
            assert_eq!(self.get(regs::RINTCNT), 1);
            assert_eq!(self.get(regs::RIRBCTL) & 3, 3);
            if self.get(regs::RIRBSTS) & 1 != 0 {
                return;
            }
            let corb = self.address(regs::CORB) as *const u32;
            let rirb = self.address(regs::RIRB) as *mut u64;
            let response_index = (self.get(regs::RIRBWP) as usize + 1) & 255;
            // SAFETY: Both bases were programmed from live 256-entry DMA rings.
            // This fake runs synchronously with the driver's exclusive command path.
            let command = u32::from_le(unsafe { corb.add(write_pointer as usize).read() });
            let node = ((command >> 20) & 0x7f) as u8;
            let data = command & 0xfffff;
            self.verbs.push((node, data));
            let response = match (node, data) {
                (0, 0xf0000) => 0x1234,
                (0, 0xf0004) => 0x10001,
                (1, 0xf0004) => 0x20004,
                (1, 0xf0005) => 1,
                (2, 0xf0009) => 0x11,
                (3, 0xf0009) => 0x400101,
                (3, 0xf000c) => 1 << 4,
                (3 | 4, 0xf000e) => 1,
                (3, 0xf0200) => 2,
                (4, 0xf0009) => 0x100113,
                (4, 0xf0200) => 5,
                (5, 0xf0009) => 0x400001,
                (5, 0xf000c) => 1 << 5,
                (5, 0xf1c00) => 8 << 20,
                (2 | 4, 0xf000a) => (1 << 6) | (1 << 17),
                (2 | 4, 0xf000b) => 1,
                _ => 0,
            };
            // SAFETY: response_index is modulo the programmed RIRB capacity.
            unsafe { rirb.add(response_index).write(u64::from(response).to_le()) };
            self.values.insert(regs::RIRBWP, response_index as u32);
            self.values.insert(regs::RIRBSTS, 1);
        }

        fn interrupt_status(&self) -> u32 {
            let mut status = 0;
            for (descriptor, sd) in [(0, CAPTURE), (4, PLAYBACK)] {
                if self.get(sd + regs::SD_STS) & regs::STREAM_EVENTS != 0 {
                    status |= 1 << descriptor;
                }
            }
            if status & self.get(regs::INTCTL) != 0 {
                status |= regs::GIE;
            }
            status
        }

        fn advance(&mut self, elapsed_ns: u64, positions: &[(usize, usize)]) {
            self.time_ns += elapsed_ns;
            for &(sd, bytes) in positions {
                assert_ne!(self.get(sd + regs::SD_CTL) & regs::RUN, 0);
                self.values
                    .insert(sd + regs::SD_LPIB, (bytes % BUFFER_BYTES) as u32);
                self.values.insert(sd + regs::SD_STS, regs::IOC);
            }
        }

        fn audio_address(&self, sd: usize) -> u64 {
            let bdl = self.address(sd + regs::SD_BDL) as *const BufferDescriptor;
            assert_ne!(bdl.addr(), 0);
            // SAFETY: configure has published the BDL of a live stream.
            let descriptor = unsafe { bdl.read() };
            assert_eq!(u32::from_le(descriptor.length), PERIOD_BYTES as u32);
            assert_eq!(u32::from_le(descriptor.flags), 1);
            u64::from_le(descriptor.address)
        }
    }

    struct FakeIo(Arc<Mutex<Registers>>);

    impl HdaIo for FakeIo {
        fn mapped_len(&self) -> usize {
            0x200
        }

        fn read(&self, offset: usize, width: RegisterWidth) -> u32 {
            let regs = self.0.lock().unwrap();
            if offset == regs::INTSTS {
                assert_eq!(width, Dword);
                return regs.interrupt_status();
            }
            regs.get(offset)
        }

        fn write(&self, offset: usize, width: RegisterWidth, value: u32) {
            let mut regs = self.0.lock().unwrap();
            assert_ne!(offset, regs::INTSTS, "INTSTS is a read-only summary");
            if regs.ignored_enable == Some(offset) && value != 0 {
                return;
            }
            match offset {
                regs::RIRBSTS => {
                    let old = regs.get(offset);
                    regs.values.insert(offset, old & !value);
                }
                regs::CORBWP if value != 0 => regs.command(value),
                regs::CORBRP | regs::RIRBWP if value == 0x8000 => {
                    regs.values.insert(offset, 0);
                }
                _ => {
                    for sd in [CAPTURE, PLAYBACK] {
                        if [sd + regs::SD_CTL, sd + regs::SD_TAG, sd + regs::SD_STS]
                            .contains(&offset)
                        {
                            assert_eq!(width, Byte, "stream control/status must use byte access");
                        }
                        if offset == sd + regs::SD_CTL {
                            if value == 0 && regs.unconfirmed_stop == Some(sd) {
                                return;
                            }
                            if value & regs::SRST != 0 {
                                regs.values.insert(sd + regs::SD_LPIB, 0);
                            }
                        }
                        if offset == sd + regs::SD_STS {
                            let old = regs.get(offset);
                            assert_eq!(value, old & regs::STREAM_EVENTS);
                            regs.values.insert(offset, old & !value);
                            return;
                        }
                    }
                    regs.values.insert(offset, value);
                }
            }
        }

        fn delay_us(&mut self, micros: u32) {
            self.0.lock().unwrap().time_ns += u64::from(micros) * 1000;
        }

        fn now_ns(&self) -> u64 {
            self.0.lock().unwrap().time_ns
        }
    }

    impl Drop for FakeIo {
        fn drop(&mut self) {
            self.0.lock().unwrap().mapping_drops += 1;
        }
    }

    fn controller(
        registers: &Arc<Mutex<Registers>>,
        dma: &Arc<FakeDma>,
    ) -> Result<Controller<FakeIo>> {
        registers.lock().unwrap().values.extend([
            (regs::GCAP, 0x4401),
            (regs::CORBSIZE, 64),
            (regs::RIRBSIZE, 64),
            (regs::STATESTS, 1),
            (CAPTURE + regs::SD_FIFOS, 255),
            (PLAYBACK + regs::SD_FIFOS, 255),
        ]);
        let dma = DeviceDma::new_shared(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            dma.clone(),
        )
        .unwrap();
        let device = identify(0x8086, 0x2668, 4, 3, 0).unwrap();
        Controller::new(FakeIo(registers.clone()), device, dma)
    }

    fn ready<T>(result: core::result::Result<ControlStep<T>, AudioError>) -> T {
        match result.unwrap() {
            ControlStep::Ready(value) => value,
            _ => panic!("the fake should complete this operation synchronously"),
        }
    }

    fn configure(parts: &mut Parts, index: usize) -> Run {
        let stream = &parts.streams[index];
        ready(parts.control.configure(stream.id, stream.configs[0]))
    }

    #[test]
    fn coalesced_duplex_ioc_retires_valid_frames_and_drain_waits_for_silence() {
        let registers = Arc::new(Mutex::new(Registers::default()));
        let dma = Arc::new(FakeDma::default());
        let device = controller(&registers, &dma).unwrap();
        let [output, input] = device.routes();
        assert_eq!(
            output
                .unwrap()
                .path
                .iter()
                .map(|node| node.node)
                .collect::<Vec<_>>(),
            [3, 2]
        );
        assert_eq!(
            input
                .unwrap()
                .path
                .iter()
                .map(|node| node.node)
                .collect::<Vec<_>>(),
            [4, 5]
        );
        let mut parts = Box::new(device).into_parts().unwrap();
        assert_eq!(parts.streams[0].direction, Direction::Playback);
        assert_eq!(parts.streams[1].direction, Direction::Capture);
        assert_eq!(parts.irqs[0].source_id.0, 0);
        let output = configure(&mut parts, 0);
        let input = configure(&mut parts, 1);
        let frames = 2 * CONFIG.period_frames + 15;
        let mut pcm = vec![0x5a; frames as usize * 4];
        assert_eq!(parts.groups[0].write(output, &pcm), Ok(frames));
        pcm.fill(0);
        {
            let regs = registers.lock().unwrap();
            assert_eq!(regs.get(PLAYBACK + regs::SD_CTL) & regs::RUN, 0);
            assert!(regs.verbs.contains(&(2, 0x70610)));
            assert!(regs.verbs.contains(&(4, 0x70620)));
            assert!(regs.verbs.contains(&(5, 0x70720)));
            let playback = regs.audio_address(PLAYBACK) as *const u8;
            // SAFETY: The stopped fake playback buffer is initialized and live.
            assert_eq!(unsafe { playback.add(pcm.len() - 1).read() }, 0x5a);
            // SAFETY: The partial period leaves a byte of zero padding at pcm.len().
            assert_eq!(unsafe { playback.add(pcm.len()).read() }, 0);
            let capture = regs.audio_address(CAPTURE) as *mut u8;
            // SAFETY: The configured fake owns a live capture allocation; the
            // controlled fake writes this frame before announcing its IOC.
            unsafe { capture.write_bytes(0x36, 4) };
        }
        ready(parts.control.start(output));
        ready(parts.control.start(input));
        assert_eq!(
            parts.control.finish(output, Finish::Drain),
            Ok(ControlStep::WaitIrq)
        );
        assert_eq!(
            parts.groups[0].write(output, &[0; 4]),
            Err(AudioError::BadState)
        );
        registers.lock().unwrap().advance(
            2 * PERIOD_NS,
            &[(PLAYBACK, 2 * PERIOD_BYTES), (CAPTURE, 2 * PERIOD_BYTES)],
        );
        assert_eq!(
            parts.groups[0].service(),
            Ok(false),
            "LPIB alone cannot publish a completion"
        );
        let ack = parts.irqs[0].handler.ack();
        assert!(ack.handled && !ack.control_work);
        assert!(
            ack.groups.contains(parts.groups[0].id()) && ack.groups.contains(parts.groups[1].id())
        );
        assert!(
            !parts.irqs[0].handler.ack().handled,
            "W1C must deassert the acknowledged source"
        );
        assert_eq!(parts.groups[0].service(), Ok(true));
        assert_eq!(parts.groups[1].service(), Ok(true));
        assert_eq!(parts.groups[0].progress(output).unwrap().hw_frames, 2048);
        let mut read = [0xa5; 8];
        assert_eq!(parts.groups[1].read(input, &mut read[..4]), Ok(1));
        assert_eq!(read, [0x36, 0x36, 0x36, 0x36, 0xa5, 0xa5, 0xa5, 0xa5]);

        registers.lock().unwrap().advance(
            PERIOD_NS,
            &[(PLAYBACK, 3 * PERIOD_BYTES), (CAPTURE, 3 * PERIOD_BYTES)],
        );
        parts.irqs[0].handler.ack();
        assert_eq!(parts.groups[0].service(), Ok(true));
        assert_eq!(
            parts.groups[0].progress(output).unwrap().hw_frames,
            u64::from(frames)
        );
        ready(parts.control.finish(input, Finish::Abort));
        assert_ne!(
            registers.lock().unwrap().get(PLAYBACK + regs::SD_CTL) & regs::RUN,
            0
        );
        let reopened = configure(&mut parts, 1);
        assert_ne!(input, reopened);
        ready(parts.control.start(reopened));
        assert_eq!(
            parts.groups[1].service(),
            Ok(false),
            "queued IOC from the old capture must be discarded"
        );
        assert_eq!(
            parts.groups[1].read(input, &mut read),
            Err(AudioError::BadState)
        );

        registers
            .lock()
            .unwrap()
            .advance(PERIOD_NS, &[(PLAYBACK, BUFFER_BYTES)]);
        parts.irqs[0].handler.ack();
        assert_eq!(parts.groups[0].service(), Ok(true));
        assert_eq!(
            parts.control.finish(output, Finish::Drain),
            Ok(ControlStep::WaitIrq)
        );
        registers
            .lock()
            .unwrap()
            .advance(PERIOD_NS, &[(PLAYBACK, BUFFER_BYTES + PERIOD_BYTES)]);
        parts.irqs[0].handler.ack();
        assert_eq!(parts.groups[0].service(), Ok(true));
        ready(parts.control.finish(output, Finish::Drain));
        assert_eq!(
            parts.groups[0].progress(output).unwrap().hw_frames,
            u64::from(frames)
        );
        assert_ne!(
            registers.lock().unwrap().get(CAPTURE + regs::SD_CTL) & regs::RUN,
            0
        );

        drop(parts.control);
        assert_eq!(
            registers.lock().unwrap().get(CAPTURE + regs::SD_CTL) & regs::RUN,
            0
        );
        assert_eq!(registers.lock().unwrap().mapping_drops, 0);
        drop(parts.groups);
        drop(parts.irqs);
        assert_eq!(registers.lock().unwrap().mapping_drops, 1);
        assert_eq!(
            dma.freed.lock().unwrap().len(),
            dma.allocations.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn ioc_with_a_full_unobserved_lap_xruns_and_abort_replaces_the_run() {
        let registers = Arc::new(Mutex::new(Registers::default()));
        let dma = Arc::new(FakeDma::default());
        let mut parts = Box::new(controller(&registers, &dma).unwrap())
            .into_parts()
            .unwrap();
        let run = configure(&mut parts, 0);
        assert_eq!(
            parts.groups[0].write(run, &vec![0; BUFFER_BYTES]),
            Ok((BUFFER_BYTES / 4) as u32)
        );
        ready(parts.control.start(run));
        assert_eq!(
            parts.control.finish(run, Finish::Drain),
            Ok(ControlStep::WaitIrq)
        );
        registers
            .lock()
            .unwrap()
            .advance(4 * PERIOD_NS, &[(PLAYBACK, BUFFER_BYTES)]);
        assert!(parts.irqs[0].handler.ack().handled);
        assert_eq!(parts.groups[0].service(), Err(AudioError::Xrun));
        assert_eq!(parts.groups[0].progress(run), Err(AudioError::Xrun));
        assert_eq!(
            parts.control.finish(run, Finish::Drain),
            Err(AudioError::Xrun)
        );
        ready(parts.control.finish(run, Finish::Abort));
        let reopened = configure(&mut parts, 0);
        assert_ne!(run, reopened);
        assert_eq!(parts.groups[0].progress(run), Err(AudioError::BadState));
    }

    #[test]
    fn unconfirmed_stop_keeps_the_affected_dma_and_mapping_after_every_endpoint_drops() {
        let registers = Arc::new(Mutex::new(Registers::default()));
        let dma = Arc::new(FakeDma::default());
        let mut parts = Box::new(controller(&registers, &dma).unwrap())
            .into_parts()
            .unwrap();
        let input = configure(&mut parts, 1);
        ready(parts.control.start(input));
        let (bdl, audio) = {
            let mut regs = registers.lock().unwrap();
            regs.unconfirmed_stop = Some(CAPTURE);
            (
                regs.address(CAPTURE + regs::SD_BDL),
                regs.audio_address(CAPTURE),
            )
        };
        assert_eq!(
            parts.control.finish(input, Finish::Abort),
            Err(AudioError::ShutdownUnconfirmed)
        );
        assert_eq!(parts.groups[1].progress(input), Err(AudioError::Gone));
        assert_eq!(
            parts.control.shutdown(),
            Err(AudioError::ShutdownUnconfirmed)
        );
        drop(parts.groups);
        drop(parts.irqs);
        assert!(dma.freed.lock().unwrap().is_empty());
        drop(parts.control);
        let freed = dma.freed.lock().unwrap();
        assert_eq!(freed.len() + 2, dma.allocations.load(Ordering::Relaxed));
        assert!(!freed.contains(&bdl) && !freed.contains(&audio));
        assert_eq!(registers.lock().unwrap().mapping_drops, 0);
    }

    #[test]
    fn bringup_requires_both_command_dma_run_bits_to_read_back() {
        for ignored_enable in [regs::CORBCTL, regs::RIRBCTL] {
            let registers = Arc::new(Mutex::new(Registers {
                ignored_enable: Some(ignored_enable),
                ..Registers::default()
            }));
            let dma = Arc::new(FakeDma::default());
            assert!(matches!(controller(&registers, &dma), Err(Error::Io)));
            let regs = registers.lock().unwrap();
            assert!(regs.verbs.is_empty());
            assert_eq!(regs.mapping_drops, 1);
            assert_eq!(dma.freed.lock().unwrap().len(), 2);
        }
    }
}
