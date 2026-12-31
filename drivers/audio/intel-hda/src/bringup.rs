//! Controller reset, analog route setup and synchronous CORB/RIRB transport.
use core::{
    mem::{ManuallyDrop, forget},
    sync::atomic::{AtomicBool, Ordering, fence},
};

use dma_api::{CoherentArray, DmaConstraints, DmaPod};

use crate::{
    DeviceDma, Error, HdaDevice, HdaIo,
    RegisterWidth::{Byte, Dword, Word},
    Result,
    codec::{self, PathDirection, Route, Verbs},
    desc::verb,
    regs,
};

const RING_ENTRIES: usize = 256;
const DMA_ALIGN: usize = 4096;
const FIRST_DESCRIPTOR: usize = 0x80;
const DESCRIPTOR_SIZE: usize = 0x20;
const COMMAND_DMA: u32 = 2;
const RESPONSE_IRQ: u32 = 1;
const RESPONSE_OVERRUN: u32 = 4;
const CORB_READ_POINTER_RESET: u32 = 1 << 15;
#[cfg(feature = "rdif")]
const POSITION_DWORDS: usize = 64 * 2;

struct CommandRings {
    corb: CoherentArray<u32>,
    rirb: CoherentArray<u64>,
    wp: u8,
    rp: u8,
}

#[derive(Clone, Copy)]
pub(crate) struct Descriptor(u8);

impl Descriptor {
    pub(crate) const fn offset(self) -> usize {
        FIRST_DESCRIPTOR + self.0 as usize * DESCRIPTOR_SIZE
    }

    #[cfg(feature = "rdif")]
    pub(crate) const fn irq_bit(self) -> u32 {
        1 << self.0
    }

    #[cfg(feature = "rdif")]
    fn position_index(self) -> usize {
        usize::from(self.0) * 2
    }
}

/// An initialized Intel HDA controller with device interrupts masked.
pub struct Controller<B: HdaIo> {
    io: ManuallyDrop<B>,
    rings: Option<CommandRings>,
    commands_active: AtomicBool,
    #[cfg(feature = "rdif")]
    mapping_quarantined: AtomicBool,
    #[cfg(feature = "rdif")]
    positions: Option<CoherentArray<u32>>,
    #[cfg(feature = "rdif")]
    positions_active: AtomicBool,
    descriptors: [Option<Descriptor>; 2],
    routes: [Option<Route>; 2],
    #[cfg(feature = "rdif")]
    pub(crate) dma: DeviceDma,
}

impl<B: HdaIo> Controller<B> {
    /// Resets an admitted HDA function, starts its command rings and sets up
    /// analog routes. No PCM stream or device interrupt delivery is started.
    ///
    /// # Safety
    ///
    /// `io` must exclusively own the real HDA BAR of `device`, or provide a
    /// faithful model that accesses only the supplied test DMA allocations.
    /// Every reported register access must have HDA width, ordering and side
    /// effects. The BAR must stay mapped until the driver releases it.
    /// BAR memory decoding must be on and PCI Bus Master Enable must be off
    /// on entry. `enable_dma` must enable bus mastering only for this function
    /// and return true only after confirming the change.
    ///
    /// `dma` must be a coherent DMA capability for this same PCI function.
    /// The controller must access only addresses published by the driver. Its
    /// reset and DMA-stop readbacks must reflect the actual engine state:
    /// a confirmed stop ends access to the corresponding DMA allocation.
    ///
    /// Keep all other register writers and DMA owners away from the function,
    /// including after an unconfirmed shutdown until external quiescence is
    /// established. A quarantined mapping or allocation remains owned by the
    /// driver even after all endpoints have been dropped.
    pub unsafe fn new(
        io: B,
        device: HdaDevice,
        dma: DeviceDma,
        enable_dma: impl FnOnce() -> bool,
    ) -> Result<Self> {
        if device.vendor_id() != 0x8086 || io.mapped_len() < FIRST_DESCRIPTOR {
            return Err(Error::Unsupported);
        }
        let gcap = io.read(regs::GCAP, Word);
        let inputs = ((gcap >> 8) & 0xf) as u8;
        let outputs = ((gcap >> 12) & 0xf) as u8;
        let descriptors = [
            (outputs != 0).then_some(Descriptor(inputs)),
            (inputs != 0).then_some(Descriptor(0)),
        ];
        if descriptors.iter().all(Option::is_none) {
            return Err(Error::Unsupported);
        }
        if descriptors
            .iter()
            .flatten()
            .any(|sd| sd.offset() + DESCRIPTOR_SIZE > io.mapped_len())
        {
            return Err(Error::RegisterRange);
        }
        let limit = if gcap & 1 == 0 {
            u64::from(u32::MAX)
        } else {
            u64::MAX
        };
        let constraints = dma
            .info()
            .constraints()
            .intersect(DmaConstraints::new(limit).with_align(DMA_ALIGN));
        if constraints.max_dma_addr == 0 || !constraints.align.is_power_of_two() {
            return Err(Error::DmaAddress);
        }
        let dma = dma.with_constraints(constraints);
        let mut controller = Self {
            io: ManuallyDrop::new(io),
            rings: None,
            commands_active: AtomicBool::new(false),
            #[cfg(feature = "rdif")]
            mapping_quarantined: AtomicBool::new(false),
            #[cfg(feature = "rdif")]
            positions: None,
            #[cfg(feature = "rdif")]
            positions_active: AtomicBool::new(false),
            descriptors,
            routes: [None, None],
            #[cfg(feature = "rdif")]
            dma: dma.clone(),
        };
        controller.reset_transport()?;
        if !enable_dma() {
            return Err(Error::Io);
        }
        controller.rings = Some(CommandRings {
            corb: coherent(&dma, RING_ENTRIES)?,
            rirb: coherent(&dma, RING_ENTRIES)?,
            wp: 0,
            rp: 0,
        });
        #[cfg(feature = "rdif")]
        if descriptors[1].is_some() {
            controller.enable_positions()?;
        }
        controller.initialize_rings_and_routes()?;
        Ok(controller)
    }

    /// Selected analog playback and capture routes, respectively, when present.
    pub fn routes(&self) -> [Option<&Route>; 2] {
        self.routes.each_ref().map(Option::as_ref)
    }

    #[cfg(feature = "rdif")]
    pub(crate) fn descriptors(&self) -> [Option<Descriptor>; 2] {
        core::array::from_fn(|index| {
            self.descriptors[index].filter(|_| self.routes[index].is_some())
        })
    }

    pub(crate) fn io(&self) -> &B {
        &self.io
    }

    pub(crate) fn set_interrupts(&self, mask: u32) {
        self.io.write(regs::INTCTL, Dword, mask);
        // Flush a posted mask write before changing ownership of status registers.
        self.io.read(regs::INTCTL, Dword);
    }

    fn reset_transport(&mut self) -> Result {
        self.set_interrupts(0);
        self.io.write(regs::GCTL, Dword, 0);
        self.wait_for(regs::GCTL, Dword, 1, 0)?;
        self.io.delay_us(100);
        self.io.write(regs::GCTL, Dword, 1);
        self.wait_for(regs::GCTL, Dword, 1, 1)?;
        self.io.delay_us(521);
        self.set_interrupts(0);

        self.io.write(regs::CORBCTL, Byte, 0);
        self.io.write(regs::RIRBCTL, Byte, 0);
        self.wait_for(regs::CORBCTL, Byte, COMMAND_DMA, 0)?;
        self.wait_for(regs::RIRBCTL, Byte, COMMAND_DMA, 0)?;
        let position_base = self.io.read(regs::DPLBASE, Dword) & !regs::DP_ENABLE;
        self.io.write(regs::DPLBASE, Dword, position_base);
        self.wait_for(regs::DPLBASE, Dword, regs::DP_ENABLE, 0)?;
        Ok(())
    }

    fn initialize_rings_and_routes(&mut self) -> Result {
        if self.io.read(regs::CORBSIZE, Byte) & 64 == 0
            || self.io.read(regs::RIRBSIZE, Byte) & 64 == 0
        {
            return Err(Error::Unsupported);
        }
        self.io.write(regs::CORBSIZE, Byte, 2);
        self.io.write(regs::RIRBSIZE, Byte, 2);
        let rings = self.rings.as_ref().ok_or(Error::BadState)?;
        self.commands_active.store(true, Ordering::Relaxed);
        write_address(&*self.io, regs::CORB, rings.corb.dma_addr().as_u64());
        write_address(&*self.io, regs::RIRB, rings.rirb.dma_addr().as_u64());
        self.io.write(regs::CORBWP, Word, 0);
        self.io.write(regs::CORBRP, Word, CORB_READ_POINTER_RESET);
        self.wait_for(
            regs::CORBRP,
            Word,
            CORB_READ_POINTER_RESET,
            CORB_READ_POINTER_RESET,
        )?;
        self.io.write(regs::CORBRP, Word, 0);
        self.wait_for(regs::CORBRP, Word, CORB_READ_POINTER_RESET | 0xff, 0)?;
        self.io.write(regs::RIRBWP, Word, 0x8000);
        // QEMU gates CORB after RINTCNT responses until RIRBSTS.RINTFL is cleared.
        self.io.write(regs::RINTCNT, Word, 1);
        self.ack_response_status();
        // RINTCTL must generate RIRBSTS.RINTFL. INTCTL.CIE masks delivery.
        self.io.write(
            regs::RIRBCTL,
            Byte,
            COMMAND_DMA | RESPONSE_IRQ | RESPONSE_OVERRUN,
        );
        self.wait_for(
            regs::RIRBCTL,
            Byte,
            COMMAND_DMA | RESPONSE_IRQ,
            COMMAND_DMA | RESPONSE_IRQ,
        )?;
        self.io.write(regs::CORBCTL, Byte, COMMAND_DMA);
        self.wait_for(regs::CORBCTL, Byte, COMMAND_DMA, COMMAND_DMA)?;

        let present = self.io.read(regs::STATESTS, Word) as u16;
        let supported = self.descriptors.map(|descriptor| descriptor.is_some());
        let routes = codec::enumerate(self, present, supported)?;
        for (index, route) in routes.iter().enumerate() {
            if let Some(route) = route {
                codec::configure(
                    self,
                    route,
                    PathDirection::from_index(index),
                    index as u16 + 1,
                )?;
            }
        }
        self.routes = routes;
        Ok(())
    }

    fn wait_for(
        &mut self,
        offset: usize,
        width: crate::RegisterWidth,
        mask: u32,
        value: u32,
    ) -> Result {
        for _ in 0..10_000 {
            if self.io.read(offset, width) & mask == value {
                return Ok(());
            }
            self.io.delay_us(10);
        }
        Err(Error::Io)
    }

    fn ack_response_status(&self) -> u32 {
        let status = self.io.read(regs::RIRBSTS, Byte) & (RESPONSE_IRQ | RESPONSE_OVERRUN);
        if status != 0 {
            self.io.write(regs::RIRBSTS, Byte, status);
        }
        status
    }

    #[cfg(feature = "rdif")]
    pub(crate) fn quarantine_mapping(&self) {
        self.mapping_quarantined.store(true, Ordering::Release);
    }

    #[cfg(feature = "rdif")]
    fn enable_positions(&mut self) -> Result {
        let positions = coherent::<u32>(&self.dma, POSITION_DWORDS)?;
        let address = positions.dma_addr().as_u64();
        self.positions = Some(positions);
        self.positions_active.store(true, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        let upper = (address >> 32) as u32;
        self.io.write(regs::DPUBASE, Dword, upper);
        self.wait_for(regs::DPUBASE, Dword, u32::MAX, upper)?;
        self.io
            .write(regs::DPLBASE, Dword, address as u32 | regs::DP_ENABLE);
        self.wait_for(
            regs::DPLBASE,
            Dword,
            u32::MAX,
            address as u32 | regs::DP_ENABLE,
        )
    }

    #[cfg(feature = "rdif")]
    pub(crate) fn clear_position(&self, descriptor: Descriptor) {
        if let Some(positions) = &self.positions {
            // SAFETY: The index is in the controller-wide position table.
            // The selected descriptor is stopped and its status owner is held.
            unsafe {
                positions
                    .as_ptr()
                    .add(descriptor.position_index())
                    .write_volatile(0)
            };
        }
    }

    #[cfg(feature = "rdif")]
    pub(crate) fn capture_position(&self, descriptor: Descriptor) -> Option<u32> {
        let positions = self.positions.as_ref()?;
        // SAFETY: Each live 8-byte descriptor slot starts with an aligned
        // little-endian DMA position. Use raw volatile access while DMA runs.
        let position = unsafe {
            positions
                .as_ptr()
                .add(descriptor.position_index())
                .read_volatile()
        };
        fence(Ordering::SeqCst);
        Some(u32::from_le(position))
    }

    #[cfg(feature = "rdif")]
    /// The caller must have confirmed every stream and command DMA stopped.
    pub(crate) fn disable_positions(&self) -> bool {
        if !self.positions_active.load(Ordering::Acquire) {
            return true;
        }
        let Some(positions) = &self.positions else {
            return false;
        };
        let base = positions.dma_addr().as_u64() as u32;
        self.io.write(regs::DPLBASE, Dword, base);
        if !wait_register(&*self.io, regs::DPLBASE, Dword, u32::MAX, base) {
            return false;
        }
        self.positions_active.store(false, Ordering::Release);
        true
    }

    /// The caller owns INTCTL and has already stopped the PCM streams.
    pub(crate) fn stop_commands(&self) -> bool {
        if !self.commands_active.load(Ordering::Acquire) {
            return true;
        }
        self.io.write(regs::CORBCTL, Byte, 0);
        self.io.write(regs::RIRBCTL, Byte, 0);
        let stopped = wait_mmio(&*self.io, regs::CORBCTL, COMMAND_DMA, 0)
            & wait_mmio(&*self.io, regs::RIRBCTL, COMMAND_DMA, 0);
        if stopped {
            self.commands_active.store(false, Ordering::Release);
        }
        stopped
    }
}

impl<B: HdaIo> Verbs for Controller<B> {
    fn verb(&mut self, codec: u8, node: u8, operation: u16, payload: u16) -> Result<u32> {
        if codec >= 15 || node >= 128 || operation > 0xfff {
            return Err(Error::InvalidParam);
        }
        // Route setup holds exclusive access before the IRQ endpoint exists.
        // Leave the status generation enabled and mask the controller source.
        let previous = self.io.read(regs::INTCTL, Dword);
        self.set_interrupts(previous & !regs::CIE);
        let response = self.exchange_verb(codec, verb(codec, node, operation, payload));
        self.set_interrupts(previous);
        response
    }
}

impl<B: HdaIo> Controller<B> {
    fn exchange_verb(&mut self, codec: u8, command: u32) -> Result<u32> {
        if self.ack_response_status() & RESPONSE_OVERRUN != 0 {
            return Err(Error::Io);
        }
        let rings = self.rings.as_mut().ok_or(Error::BadState)?;
        rings.wp = rings.wp.wrapping_add(1);
        rings.corb.set_cpu(usize::from(rings.wp), command.to_le());
        fence(Ordering::SeqCst);
        self.io.write(regs::CORBWP, Word, u32::from(rings.wp));
        for _ in 0..25_000 {
            let status = self.io.read(regs::RIRBSTS, Byte);
            if status & RESPONSE_OVERRUN != 0 {
                self.io.write(
                    regs::RIRBSTS,
                    Byte,
                    status & (RESPONSE_IRQ | RESPONSE_OVERRUN),
                );
                return Err(Error::Io);
            }
            // Wait for the status as well as the pointer. Clearing before the
            // status is posted would leave the next verb stuck behind it.
            if status & RESPONSE_IRQ != 0 {
                let end = self.io.read(regs::RIRBWP, Word) as u8;
                let mut result = None;
                while rings.rp != end {
                    rings.rp = rings.rp.wrapping_add(1);
                    fence(Ordering::SeqCst);
                    let response = u64::from_le(
                        rings
                            .rirb
                            .read_cpu(usize::from(rings.rp))
                            .ok_or(Error::BadState)?,
                    );
                    if ((response >> 32) & 0x1f) == u64::from(codec) {
                        result = Some(response as u32);
                    }
                }
                self.io.write(regs::RIRBSTS, Byte, RESPONSE_IRQ);
                if let Some(result) = result {
                    return Ok(result);
                }
            }
            self.io.delay_us(10);
        }
        Err(Error::Io)
    }
}

impl<B: HdaIo> Drop for Controller<B> {
    fn drop(&mut self) {
        let commands_stopped = self.stop_commands();
        if !commands_stopped {
            forget(self.rings.take());
        }
        #[cfg(feature = "rdif")]
        let commands_stopped = {
            let positions_stopped = commands_stopped
                && !self.mapping_quarantined.load(Ordering::Acquire)
                && self.disable_positions();
            if !positions_stopped {
                forget(self.positions.take());
            }
            commands_stopped && positions_stopped
        };
        if commands_stopped {
            // SAFETY: The final controller owner releases the BAR exactly once,
            // after all published DMA engines were confirmed stopped.
            unsafe { ManuallyDrop::drop(&mut self.io) };
        }
    }
}

pub(crate) fn coherent<T: DmaPod>(dma: &DeviceDma, len: usize) -> Result<CoherentArray<T>> {
    let buffer = dma.coherent_array_zero_with_align::<T>(len, DMA_ALIGN)?;
    let addr = buffer.dma_addr();
    if addr.as_u64() & 0x7f != 0 {
        return Err(Error::DmaAddress);
    }
    dma.info()
        .constraints()
        .validate_range(addr, buffer.bytes_len())
        .map_err(|_| Error::DmaAddress)?;
    Ok(buffer)
}

pub(crate) fn write_address(io: &impl HdaIo, offset: usize, address: u64) {
    io.write(offset, Dword, address as u32);
    io.write(offset + 4, Dword, (address >> 32) as u32);
}

pub(crate) fn wait_mmio(io: &impl HdaIo, offset: usize, mask: u32, value: u32) -> bool {
    wait_register(io, offset, Byte, mask, value)
}

fn wait_register(
    io: &impl HdaIo,
    offset: usize,
    width: crate::RegisterWidth,
    mask: u32,
    value: u32,
) -> bool {
    let start = io.now_ns();
    for _ in 0..100_000 {
        let status = io.read(offset, width);
        let absent = match width {
            Byte => u32::from(u8::MAX),
            Word => u32::from(u16::MAX),
            Dword => u32::MAX,
        };
        if status != absent && status & mask == value {
            return true;
        }
        if io.now_ns().saturating_sub(start) >= 1_000_000 {
            break;
        }
        core::hint::spin_loop();
    }
    false
}
