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
    use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec, vec::Vec};
    use core::{
        alloc::Layout,
        num::NonZeroUsize,
        ptr::NonNull,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use std::{collections::BTreeMap, sync::Mutex};

    use dma_api::{
        DmaAddr, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency,
        DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId, DmaMapHandle, DmaStreaming,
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
    const FIFO_BYTES: usize = 256;
    const DMA_COMMITTED_BYTES: usize = 2 * PERIOD_BYTES - 3 * FIFO_BYTES;
    const DRAIN_WAIT: ControlStep<()> = ControlStep::RetryAfter(Duration::from_millis(1));

    #[derive(Default)]
    struct FakeDma {
        allocations: AtomicUsize,
        freed: Mutex<Vec<u64>>,
    }

    unsafe impl DmaAllocation for FakeDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            constraints: DmaConstraints,
            layout: Layout,
        ) -> core::result::Result<DmaAllocHandle, DmaError> {
            // SAFETY: The DMA API supplied a validated nonzero layout.
            let ptr =
                NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
            let address = ptr.as_ptr() as u64;
            assert_eq!(constraints.max_dma_addr, u64::MAX);
            assert!(address.is_multiple_of(constraints.align as u64));
            self.allocations.fetch_add(1, Ordering::Relaxed);
            // SAFETY: The identity-mapped fake device uses the exact allocation
            // returned above, with the same live pointer and layout.
            Ok(unsafe { DmaAllocHandle::new(ptr, ptr, DmaAddr::from(address), layout) })
        }

        unsafe fn dealloc_contiguous(
            &self,
            handle: DmaAllocHandle,
        ) -> core::result::Result<(), DmaError> {
            self.freed.lock().unwrap().push(handle.dma_addr().as_u64());
            // SAFETY: The allocator provided this pointer with this exact layout.
            unsafe { std::alloc::dealloc(handle.allocation_ptr().as_ptr(), handle.layout()) };
            Ok(())
        }

        unsafe fn alloc_coherent(
            &self,
            constraints: DmaConstraints,
            layout: Layout,
        ) -> core::result::Result<DmaAllocHandle, DmaError> {
            // SAFETY: This fake has unified CPU and device memory.
            unsafe { self.alloc_contiguous(constraints, layout) }
        }

        unsafe fn dealloc_coherent(
            &self,
            handle: DmaAllocHandle,
        ) -> core::result::Result<(), DmaError> {
            // SAFETY: The original allocation came from alloc_contiguous above.
            unsafe { self.dealloc_contiguous(handle) }
        }
    }

    unsafe impl DmaStreaming for FakeDma {
        unsafe fn map_streaming(
            &self,
            _: DmaConstraints,
            _: NonNull<u8>,
            _: NonZeroUsize,
            _: DmaDirection,
        ) -> core::result::Result<DmaMapHandle, DmaError> {
            Err(DmaError::MappingFailed)
        }

        unsafe fn unmap_streaming(
            &self,
            _: DmaMapHandle,
        ) -> core::result::Result<(), DmaError> {
            Ok(())
        }
    }

    impl DmaBinding for FakeDma {}

    impl DmaCache for FakeDma {}

    #[derive(Default)]
    struct Registers {
        values: BTreeMap<usize, u32>,
        time_ns: u64,
        verbs: Vec<(u8, u32)>,
        ignored_enable: Option<usize>,
        ignored_reset_edge: Option<(usize, u32)>,
        drop_on_playback_run: Option<Box<dyn FnOnce() + Send>>,
        fifo_pending: [bool; 2],
        enable_master: bool,
        master_attempted: bool,
        gctl_reset_seen: bool,
        codec_vendor: Option<u32>,
        playback_positions: VecDeque<u32>,
        refuse_position_disable: bool,
        refuse_command_stop: Option<usize>,
        commit_windows: usize,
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
                (0, 0xf0000) => self.codec_vendor.unwrap_or(0x1234),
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

        fn capture_dma_position(&self, bytes: usize) {
            assert_ne!(self.get(regs::DPLBASE) & regs::DP_ENABLE, 0);
            let positions = (self.address(regs::DPLBASE) & !u64::from(regs::DP_ENABLE)) as *mut u32;
            assert!(!positions.is_null());
            // SAFETY: This active fake controller wrote the capture DMA
            // prefix and owns the first dword of its programmed position slot.
            unsafe { positions.write_volatile(((bytes % BUFFER_BYTES) as u32).to_le()) };
        }
    }

    struct FakeIo(Arc<Mutex<Registers>>);

    impl HdaIo for FakeIo {
        fn mapped_len(&self) -> usize {
            0x200
        }

        fn read(&self, offset: usize, width: RegisterWidth) -> u32 {
            let mut regs = self.0.lock().unwrap();
            if offset == regs::INTSTS {
                assert_eq!(width, Dword);
                return regs.interrupt_status();
            }
            if offset == PLAYBACK + regs::SD_LPIB
                && let Some(position) = regs.playback_positions.pop_front()
            {
                return position;
            }
            for (index, sd) in [CAPTURE, PLAYBACK].into_iter().enumerate() {
                if offset == sd + regs::SD_FIFOS {
                    assert_eq!(regs.get(sd + regs::SD_FMT), u32::from(crate::desc::FORMAT));
                    if core::mem::replace(&mut regs.fifo_pending[index], false) {
                        return 0;
                    }
                }
            }
            regs.get(offset)
        }

        fn write(&self, offset: usize, width: RegisterWidth, value: u32) {
            let mut regs = self.0.lock().unwrap();
            assert_ne!(offset, regs::INTSTS, "INTSTS is a read-only summary");
            if (regs.ignored_enable == Some(offset) && value != 0)
                || regs.ignored_reset_edge == Some((offset, value))
            {
                return;
            }
            if matches!(offset, regs::CORBCTL | regs::RIRBCTL) && value & 2 != 0 {
                assert!(regs.enable_master, "BME must precede new engine enable");
            }
            if offset == regs::GCTL && value == 0 {
                assert!(!regs.enable_master);
                regs.gctl_reset_seen = true;
            }
            if regs.refuse_command_stop == Some(offset) && value == 0 {
                return;
            }
            if matches!(offset, regs::DPLBASE | regs::DPUBASE) {
                assert_eq!(regs.get(regs::CORBCTL) & 2, 0);
                assert_eq!(regs.get(regs::RIRBCTL) & 2, 0);
                assert_eq!(regs.get(PLAYBACK + regs::SD_CTL) & regs::RUN, 0);
                assert_eq!(regs.get(CAPTURE + regs::SD_CTL) & regs::RUN, 0);
                if offset == regs::DPLBASE
                    && value & regs::DP_ENABLE == 0
                    && regs.refuse_position_disable
                {
                    return;
                }
            }
            match offset {
                regs::RIRBSTS => {
                    let old = regs.get(offset);
                    regs.values.insert(offset, old & !value);
                }
                regs::CORBWP if value != 0 => regs.command(value),
                regs::RIRBWP if value == 0x8000 => {
                    regs.values.insert(offset, 0);
                }
                _ => {
                    for (index, sd) in [CAPTURE, PLAYBACK].into_iter().enumerate() {
                        if offset == sd + regs::SD_FMT {
                            regs.fifo_pending[index] = true;
                        }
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
                    if offset == PLAYBACK + regs::SD_CTL && value & regs::RUN != 0 {
                        let drop_endpoint = regs.drop_on_playback_run.take();
                        drop(regs);
                        if let Some(drop_endpoint) = drop_endpoint {
                            drop_endpoint();
                        }
                    }
                }
            }
        }

        fn delay_us(&mut self, micros: u32) {
            self.0.lock().unwrap().time_ns += u64::from(micros) * 1000;
        }

        fn now_ns(&self) -> u64 {
            self.0.lock().unwrap().time_ns
        }

        fn with_playback_dma_commit<T>(&self, commit: impl FnOnce() -> T) -> T {
            self.0.lock().unwrap().commit_windows += 1;
            commit()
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
        controller_with_master(registers, dma, true)
    }

    fn controller_with_master(
        registers: &Arc<Mutex<Registers>>,
        dma_backend: &Arc<FakeDma>,
        enable: bool,
    ) -> Result<Controller<FakeIo>> {
        registers.lock().unwrap().values.extend([
            (regs::GCAP, 0x4401),
            (regs::GCTL, 1),
            (regs::CORBSIZE, 64),
            (regs::RIRBSIZE, 64),
            (regs::CORBCTL, 2),
            (regs::RIRBCTL, 2),
            (regs::DPLBASE, 1),
            (regs::STATESTS, 1),
            (CAPTURE + regs::SD_FIFOS, FIFO_BYTES as u32 - 1),
            (PLAYBACK + regs::SD_FIFOS, FIFO_BYTES as u32 - 1),
        ]);
        let dma = DeviceDma::new_shared(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            dma_backend.clone(),
        )
        .unwrap();
        let device = identify(0x8086, 0x2668, 4, 3, 0).unwrap();
        // SAFETY: The fake owns its simulated BAR and only dereferences the
        // coherent addresses published by this instance's DMA capability.
        unsafe {
            Controller::new(FakeIo(registers.clone()), device, dma, || {
                let mut registers = registers.lock().unwrap();
                assert!(registers.gctl_reset_seen);
                assert_eq!(registers.get(regs::GCTL), 1);
                assert_eq!(registers.get(regs::CORBCTL) & 2, 0);
                assert_eq!(registers.get(regs::RIRBCTL) & 2, 0);
                assert_eq!(registers.get(regs::DPLBASE) & regs::DP_ENABLE, 0);
                assert_eq!(dma_backend.allocations.load(Ordering::Relaxed), 0);
                registers.master_attempted = true;
                registers.enable_master = enable;
                enable
            })
        }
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
            let capture = regs.audio_address(CAPTURE) as *const u8;
            // SAFETY: The stopped fake capture buffer is initialized and live.
            assert_eq!(unsafe { capture.read() }, 0xa5);
        }
        ready(parts.control.start(output));
        ready(parts.control.start(input));
        assert_eq!(parts.control.finish(output, Finish::Drain), Ok(DRAIN_WAIT));
        assert_eq!(
            parts.groups[0].write(output, &[0; 4]),
            Err(AudioError::BadState)
        );
        {
            let mut regs = registers.lock().unwrap();
            let capture = regs.audio_address(CAPTURE) as *mut u8;
            // SAFETY: The fake device owns this prefix of the live ring while
            // RUN is set. No group operation executes during the DMA write.
            unsafe { capture.write_bytes(0x36, DMA_COMMITTED_BYTES) };
            regs.capture_dma_position(DMA_COMMITTED_BYTES);
            regs.advance(
                2 * PERIOD_NS,
                &[(PLAYBACK, 2 * PERIOD_BYTES), (CAPTURE, 2 * PERIOD_BYTES)],
            );
        }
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
        let visible_frames = (DMA_COMMITTED_BYTES / 4) as u32;
        assert_eq!(
            parts.groups[1].progress(input).unwrap().hw_frames,
            u64::from(visible_frames)
        );
        let mut read = [0x7f; PERIOD_BYTES];
        assert_eq!(
            parts.groups[1].read(input, &mut read),
            Ok(CONFIG.period_frames)
        );
        assert!(read.iter().all(|&byte| byte == 0x36));
        read.fill(0x7f);
        assert_eq!(
            parts.groups[1].read(input, &mut read),
            Ok(visible_frames - CONFIG.period_frames)
        );
        let copied_bytes = DMA_COMMITTED_BYTES - PERIOD_BYTES;
        assert!(read[..copied_bytes].iter().all(|&byte| byte == 0x36));
        assert!(read[copied_bytes..].iter().all(|&byte| byte == 0x7f));
        assert_eq!(
            parts.groups[1].read(input, &mut read),
            Err(AudioError::Again)
        );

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
            .advance(PERIOD_NS, &[(PLAYBACK, 4 * PERIOD_BYTES)]);
        parts.irqs[0].handler.ack();
        assert_eq!(parts.groups[0].service(), Ok(true));
        assert_eq!(parts.control.finish(output, Finish::Drain), Ok(DRAIN_WAIT));
        registers
            .lock()
            .unwrap()
            .advance(PERIOD_NS, &[(PLAYBACK, 5 * PERIOD_BYTES)]);
        parts.irqs[0].handler.ack();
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
        assert_eq!(parts.control.finish(run, Finish::Drain), Ok(DRAIN_WAIT));
        registers.lock().unwrap().advance(
            u64::from(CONFIG.periods) * PERIOD_NS,
            &[(PLAYBACK, BUFFER_BYTES)],
        );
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
        let (bdl, audio, position) = {
            let mut regs = registers.lock().unwrap();
            regs.unconfirmed_stop = Some(CAPTURE);
            (
                regs.address(CAPTURE + regs::SD_BDL),
                regs.audio_address(CAPTURE),
                regs.address(regs::DPLBASE) & !u64::from(regs::DP_ENABLE),
            )
        };
        assert_eq!(
            parts.control.finish(input, Finish::Abort),
            Err(AudioError::ShutdownUnconfirmed)
        );
        drop(parts.irqs);
        assert_eq!(registers.lock().unwrap().get(regs::INTCTL), 0);
        assert_eq!(parts.groups[1].progress(input), Err(AudioError::Gone));
        assert_eq!(
            parts.control.shutdown(),
            Err(AudioError::ShutdownUnconfirmed)
        );
        drop(parts.groups);
        assert!(dma.freed.lock().unwrap().is_empty());
        drop(parts.control);
        let freed = dma.freed.lock().unwrap();
        assert_eq!(freed.len() + 3, dma.allocations.load(Ordering::Relaxed));
        assert!(!freed.contains(&bdl) && !freed.contains(&audio) && !freed.contains(&position));
        assert_eq!(registers.lock().unwrap().mapping_drops, 0);
    }

    #[test]
    fn group_revocation_during_start_stops_only_that_stream_and_control_can_shutdown() {
        let registers = Arc::new(Mutex::new(Registers::default()));
        let dma = Arc::new(FakeDma::default());
        let mut parts = Box::new(controller(&registers, &dma).unwrap())
            .into_parts()
            .unwrap();
        let output = configure(&mut parts, 0);
        let input = configure(&mut parts, 1);
        assert_eq!(parts.groups[0].write(output, &[1; 4]), Ok(1));
        ready(parts.control.start(input));
        let mut groups = core::mem::take(&mut parts.groups).into_vec();
        let group = groups.remove(0);
        registers.lock().unwrap().drop_on_playback_run = Some(Box::new(move || drop(group)));
        assert_eq!(parts.control.start(output), Err(AudioError::Gone));
        {
            let regs = registers.lock().unwrap();
            assert_eq!(regs.get(PLAYBACK + regs::SD_CTL) & regs::RUN, 0);
            assert_ne!(regs.get(CAPTURE + regs::SD_CTL) & regs::RUN, 0);
            assert_eq!(regs.get(regs::INTCTL), regs::GIE | 1);
        }
        drop(parts.irqs);
        {
            let regs = registers.lock().unwrap();
            assert_eq!(regs.get(regs::INTCTL), 0);
            assert_eq!(regs.get(CAPTURE + regs::SD_CTL) & regs::RUN, 0);
            assert_ne!(regs.get(regs::CORBCTL), 0);
        }
        ready(parts.control.shutdown());
        assert_eq!(registers.lock().unwrap().get(regs::CORBCTL), 0);
        drop(parts.control);
        drop(groups);
        assert_eq!(registers.lock().unwrap().mapping_drops, 1);
        assert_eq!(
            dma.freed.lock().unwrap().len(),
            dma.allocations.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn playback_commits_on_retired_space_and_stops_only_the_faulting_descriptor() {
        let registers = Arc::new(Mutex::new(Registers {
            codec_vendor: Some(0x1af4_0022),
            ..Registers::default()
        }));
        let dma = Arc::new(FakeDma::default());
        let mut parts = Box::new(controller(&registers, &dma).unwrap())
            .into_parts()
            .unwrap();
        let run = configure(&mut parts, 0);
        let input = configure(&mut parts, 1);
        let audio = registers.lock().unwrap().audio_address(PLAYBACK) as *const u8;
        assert_eq!(
            parts.groups[0].write(run, &[0x3c; BUFFER_BYTES]),
            Ok((BUFFER_BYTES / 4) as u32)
        );
        ready(parts.control.start(run));
        ready(parts.control.start(input));
        registers
            .lock()
            .unwrap()
            .advance(PERIOD_NS, &[(PLAYBACK, PERIOD_BYTES)]);
        assert!(parts.irqs[0].handler.ack().handled);
        assert_eq!(
            parts.groups[0].write(run, &[0x4d; 4]),
            Err(AudioError::Again)
        );
        assert_eq!(parts.groups[0].service(), Ok(true));
        let guarded_windows = registers.lock().unwrap().commit_windows;
        assert_eq!(parts.groups[0].write(run, &[0x4d; 4]), Ok(1));
        assert_eq!(
            registers.lock().unwrap().commit_windows,
            guarded_windows + 1
        );
        // SAFETY: Fake playback and service run in deterministic sequence.
        assert_eq!(unsafe { audio.read() }, 0x4d, "no additional IOC is needed");
        for period in 2..=usize::from(CONFIG.periods) - 2 {
            registers
                .lock()
                .unwrap()
                .advance(PERIOD_NS, &[(PLAYBACK, period * PERIOD_BYTES)]);
            assert!(parts.irqs[0].handler.ack().handled);
            assert_eq!(parts.groups[0].service(), Ok(true));
        }
        assert_eq!(
            parts.groups[0].write(run, &[0x5e; 4]),
            Err(AudioError::Xrun)
        );
        // SAFETY: The second frame is in the same live allocation.
        assert_eq!(
            unsafe { audio.add(4).read() },
            0,
            "late commit must fail before touching DMA"
        );
        assert_eq!(
            registers.lock().unwrap().get(PLAYBACK + regs::SD_CTL) & regs::RUN,
            0
        );
        assert_ne!(
            registers.lock().unwrap().get(CAPTURE + regs::SD_CTL) & regs::RUN,
            0
        );
        assert_eq!(registers.lock().unwrap().get(regs::INTCTL), regs::GIE | 1);
        ready(parts.control.finish(run, Finish::Abort));

        let after_fault = configure(&mut parts, 0);
        assert_eq!(
            parts.groups[0].write(after_fault, &[0x3c; BUFFER_BYTES]),
            Ok((BUFFER_BYTES / 4) as u32)
        );
        ready(parts.control.start(after_fault));
        registers
            .lock()
            .unwrap()
            .advance(PERIOD_NS, &[(PLAYBACK, PERIOD_BYTES)]);
        assert!(parts.irqs[0].handler.ack().handled);
        assert_eq!(parts.groups[0].service(), Ok(true));
        registers
            .lock()
            .unwrap()
            .playback_positions
            .extend([PERIOD_BYTES as u32, 0]);
        assert_eq!(
            parts.groups[0].write(after_fault, &[0x6f; 4]),
            Err(AudioError::Xrun)
        );
        // SAFETY: The ring is still owned by the stopped fake playback group.
        assert_eq!(
            unsafe { audio.read() },
            0x6f,
            "post-copy failure does not undo writes"
        );
        assert_eq!(
            registers.lock().unwrap().get(PLAYBACK + regs::SD_CTL) & regs::RUN,
            0
        );
        assert_ne!(
            registers.lock().unwrap().get(CAPTURE + regs::SD_CTL) & regs::RUN,
            0
        );
        ready(parts.control.finish(after_fault, Finish::Abort));
    }

    #[test]
    fn position_table_stays_programmed_if_any_dma_owner_cannot_stop() {
        for command_unconfirmed in [false, true] {
            let registers = Arc::new(Mutex::new(Registers::default()));
            let dma = Arc::new(FakeDma::default());
            let mut parts = Box::new(controller(&registers, &dma).unwrap())
                .into_parts()
                .unwrap();
            let input = configure(&mut parts, 1);
            ready(parts.control.start(input));
            let position_registers = {
                let mut regs = registers.lock().unwrap();
                regs.refuse_position_disable = !command_unconfirmed;
                regs.refuse_command_stop = command_unconfirmed.then_some(regs::CORBCTL);
                regs.address(regs::DPLBASE)
            };
            assert_eq!(
                parts.control.shutdown(),
                Err(AudioError::ShutdownUnconfirmed)
            );
            assert_eq!(
                registers.lock().unwrap().get(CAPTURE + regs::SD_CTL) & regs::RUN,
                0
            );
            drop(parts);
            let freed = dma.freed.lock().unwrap();
            let quarantined = if command_unconfirmed { 3 } else { 1 };
            assert_eq!(
                freed.len() + quarantined,
                dma.allocations.load(Ordering::Relaxed)
            );
            assert!(!freed.contains(&(position_registers & !u64::from(regs::DP_ENABLE))));
            let regs = registers.lock().unwrap();
            assert_eq!(regs.address(regs::DPLBASE), position_registers);
            assert_eq!(regs.mapping_drops, 0);
        }
    }

    #[test]
    fn bus_master_requires_reset_before_dma_can_be_allocated() {
        for failed_reset in [false, true] {
            let registers = Arc::new(Mutex::new(Registers {
                ignored_reset_edge: failed_reset.then_some((regs::GCTL, 0)),
                ..Registers::default()
            }));
            let dma = Arc::new(FakeDma::default());
            assert!(matches!(
                controller_with_master(&registers, &dma, false),
                Err(Error::Io)
            ));
            let regs = registers.lock().unwrap();
            assert!(!regs.enable_master);
            assert_eq!(regs.master_attempted, !failed_reset);
            assert!(regs.verbs.is_empty());
            assert_eq!(dma.allocations.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn both_reset_edges_are_confirmed_before_command_or_stream_start() {
        for ignored in [0x8000, 0] {
            let registers = Arc::new(Mutex::new(Registers {
                ignored_reset_edge: Some((regs::CORBRP, ignored)),
                ..Registers::default()
            }));
            let dma = Arc::new(FakeDma::default());
            assert!(matches!(controller(&registers, &dma), Err(Error::Io)));
            assert!(registers.lock().unwrap().verbs.is_empty());
        }
        for ignored in [regs::SRST, 0] {
            let registers = Arc::new(Mutex::new(Registers::default()));
            let dma = Arc::new(FakeDma::default());
            let mut parts = Box::new(controller(&registers, &dma).unwrap())
                .into_parts()
                .unwrap();
            registers.lock().unwrap().ignored_reset_edge = Some((PLAYBACK + regs::SD_CTL, ignored));
            assert_eq!(
                parts.control.configure(parts.streams[0].id, CONFIG),
                Err(AudioError::TimedOut)
            );
            assert_eq!(registers.lock().unwrap().get(PLAYBACK + regs::SD_BDL), 0);
        }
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
            assert_eq!(
                dma.freed.lock().unwrap().len(),
                dma.allocations.load(Ordering::Relaxed)
            );
        }
    }
}
