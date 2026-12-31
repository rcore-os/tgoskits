use ax_sync::RawSpinLock;

use crate::*;

const MASTER_COMMAND: u16 = 0x20;
const MASTER_DATA: u16 = 0x21;
const SLAVE_COMMAND: u16 = 0xa0;
const SLAVE_DATA: u16 = 0xa1;
const CASCADE_IRQ: u8 = 2;

#[derive(Clone, Copy, Debug)]
struct PicChip {
    vector_base: u8,
    mask: u8,
    request: u8,
    in_service: u8,
    init_step: u8,
    needs_icw4: bool,
    single: bool,
    auto_eoi: bool,
    read_isr: bool,
}

impl PicChip {
    const fn new(vector_base: u8) -> Self {
        Self {
            vector_base,
            mask: u8::MAX,
            request: 0,
            in_service: 0,
            init_step: 0,
            needs_icw4: false,
            single: false,
            auto_eoi: false,
            read_isr: false,
        }
    }

    fn command(&mut self, value: u8) {
        if value & 0x10 != 0 {
            self.request = 0;
            self.in_service = 0;
            self.init_step = 1;
            self.needs_icw4 = value & 0x01 != 0;
            self.single = value & 0x02 != 0;
            self.auto_eoi = false;
            self.read_isr = false;
            return;
        }

        if value & 0x18 == 0x08 {
            if value & 0x02 != 0 {
                self.read_isr = value & 0x01 != 0;
            }
            return;
        }

        if value & 0x20 != 0 {
            if value & 0x40 != 0 {
                self.in_service &= !(1 << (value & 0x07));
            } else if let Some(irq) = highest_priority(self.in_service) {
                self.in_service &= !(1 << irq);
            }
        }
    }

    fn data(&mut self, value: u8) {
        match self.init_step {
            1 => {
                self.vector_base = value & 0xf8;
                self.init_step = if self.single {
                    u8::from(self.needs_icw4) * 3
                } else {
                    2
                };
            }
            2 => {
                self.init_step = if self.needs_icw4 { 3 } else { 0 };
            }
            3 => {
                self.auto_eoi = value & 0x02 != 0;
                self.init_step = 0;
            }
            _ => self.mask = value,
        }
    }

    fn read_command(&self, cascade_request: u8) -> u8 {
        if self.read_isr {
            self.in_service
        } else {
            self.request | cascade_request
        }
    }

    fn pulse(&mut self, irq: u8) {
        self.request |= 1 << irq;
    }

    fn pending_irq(&self, cascade_request: u8) -> Option<u8> {
        let irq = highest_priority((self.request | cascade_request) & !self.mask)?;
        let Some(in_service) = highest_priority(self.in_service) else {
            return Some(irq);
        };
        (irq < in_service).then_some(irq)
    }

    fn acknowledge(&mut self, irq: u8) -> u8 {
        self.request &= !(1 << irq);
        self.begin_service(irq);
        self.vector_base.wrapping_add(irq)
    }

    fn begin_service(&mut self, irq: u8) {
        if !self.auto_eoi {
            self.in_service |= 1 << irq;
        }
    }
}

fn highest_priority(bits: u8) -> Option<u8> {
    (bits != 0).then(|| bits.trailing_zeros() as u8)
}

#[derive(Clone, Copy, Debug)]
/// Mutable 8259 model owned by the interrupt-controller task.
///
/// This type deliberately has no synchronization primitive.  A single owner
/// must apply a guest register write, source pulse, claim and EOI as one
/// transaction through `&mut self`. The master latches the cascade separately
/// from direct IRQ2 edges so each source can be acknowledged independently.
pub struct PicCore {
    master: PicChip,
    slave: PicChip,
    cascade_latched: bool,
}

impl PicCore {
    const fn new() -> Self {
        Self {
            master: PicChip::new(0x08),
            slave: PicChip::new(0x70),
            cascade_latched: false,
        }
    }

    fn cascade_request(&self) -> u8 {
        u8::from(self.cascade_latched) << CASCADE_IRQ
    }

    fn refresh_cascade(&mut self) {
        // ICW1 resets the master latch. It can latch the cascade again once
        // initialization completes, or retain it until acknowledgement.
        if self.master.init_step == 0 && self.slave.pending_irq(0).is_some() {
            self.cascade_latched = true;
        }
    }

    fn claim_irq(&mut self, irq: u8) -> Option<PicInterruptClaim> {
        if irq < 8 {
            self.master.pulse(irq);
        } else if irq < 16 {
            self.slave.pulse(irq - 8);
        } else {
            return None;
        }
        self.refresh_cascade();
        self.claim_pending_interrupt()
    }

    fn claim_pending_interrupt(&mut self) -> Option<PicInterruptClaim> {
        let master_irq = self.master.pending_irq(self.cascade_request())?;
        let master_in_service = !self.master.auto_eoi;
        let (vector, source, slave_in_service) =
            if master_irq == CASCADE_IRQ && self.cascade_latched {
                // Acknowledge the master cascade without consuming a direct IRQ2.
                self.cascade_latched = false;
                self.master.begin_service(CASCADE_IRQ);
                match self.slave.pending_irq(0) {
                    Some(irq) => (
                        self.slave.acknowledge(irq),
                        PicClaimSource::Cascade(Some(irq)),
                        !self.slave.auto_eoi,
                    ),
                    // The slave no longer asserts INT. Its IRQ7 vector is
                    // returned without acknowledging a slave request.
                    None => (
                        self.slave.vector_base.wrapping_add(7),
                        PicClaimSource::Cascade(None),
                        false,
                    ),
                }
            } else {
                (
                    self.master.acknowledge(master_irq),
                    PicClaimSource::Master(master_irq),
                    false,
                )
            };
        self.refresh_cascade();
        Some(PicInterruptClaim {
            vector,
            source,
            master_in_service,
            slave_in_service,
        })
    }

    fn restore_interrupt(&mut self, claim: PicInterruptClaim) {
        let master_irq = match claim.source {
            PicClaimSource::Master(irq) => {
                self.master.pulse(irq);
                irq
            }
            PicClaimSource::Cascade(slave_irq) => {
                if let Some(irq) = slave_irq {
                    self.slave.pulse(irq);
                    if claim.slave_in_service {
                        self.slave.in_service &= !(1 << irq);
                    }
                }
                self.cascade_latched = true;
                CASCADE_IRQ
            }
        };
        if claim.master_in_service {
            self.master.in_service &= !(1 << master_irq);
        }
        self.refresh_cascade();
    }
}

#[derive(Debug, Eq, PartialEq)]
enum PicClaimSource {
    Master(u8),
    /// The acknowledged slave input, if the cascade was not spurious.
    Cascade(Option<u8>),
}

/// An acknowledged legacy PIC request awaiting delivery, including a spurious cascade.
///
/// The claim can be restored when the runtime cannot publish its vector. It is
/// intentionally neither [`Copy`] nor [`Clone`] so one claim cannot be restored
/// more than once through safe code.
#[derive(Debug, Eq, PartialEq)]
pub struct PicInterruptClaim {
    vector: u8,
    source: PicClaimSource,
    master_in_service: bool,
    slave_in_service: bool,
}

impl PicInterruptClaim {
    /// Returns the guest-programmed interrupt vector owned by this claim.
    pub const fn vector(&self) -> u8 {
        self.vector
    }
}

/// Guest-owned pair of legacy 8259-compatible interrupt controllers.
pub struct EmulatedPic {
    state: RawSpinLock<PicCore>,
}

impl EmulatedPic {
    /// Creates the reset-compatible master and slave PIC state.
    pub const fn new() -> Self {
        Self {
            state: RawSpinLock::new(PicCore::new()),
        }
    }

    /// Returns the two standard command/data port ranges.
    pub const fn port_ranges() -> [X86PortRange; 2] {
        [
            X86PortRange::new(X86Port::new(MASTER_COMMAND), X86Port::new(MASTER_DATA)),
            X86PortRange::new(X86Port::new(SLAVE_COMMAND), X86Port::new(SLAVE_DATA)),
        ]
    }

    /// Latches an edge on one legacy IRQ and returns an immediately deliverable vector.
    pub fn pulse_irq(&self, irq: u8) -> Option<u8> {
        self.claim_irq(irq).map(|claim| claim.vector())
    }

    /// Re-evaluates the latched requests after a guest PIC state change.
    ///
    /// In particular, an EOI or an interrupt-mask update can make an edge that
    /// was already present in the IRR deliverable without another source edge.
    pub fn next_interrupt(&self) -> Option<u8> {
        self.claim_pending_interrupt().map(|claim| claim.vector())
    }

    /// Latches one legacy IRQ edge and claims an immediately deliverable interrupt.
    pub fn claim_irq(&self, irq: u8) -> Option<PicInterruptClaim> {
        self.state.lock_irqsave().claim_irq(irq)
    }

    /// Claims a request that became deliverable after a guest PIC state change.
    pub fn claim_pending_interrupt(&self) -> Option<PicInterruptClaim> {
        self.state.lock_irqsave().claim_pending_interrupt()
    }

    /// Restores a claimed interrupt after publication to the vCPU failed.
    pub fn restore_interrupt(&self, claim: PicInterruptClaim) {
        self.state.lock_irqsave().restore_interrupt(claim);
    }

    /// Handles one byte-wide PIC port read.
    pub fn handle_read(&self, port: X86Port, width: X86AccessWidth) -> X86VlapicResult<usize> {
        if width != X86AccessWidth::Byte {
            return Err(X86VlapicError::Unsupported);
        }
        let state = self.state.lock_irqsave();
        let value = match port.number() {
            MASTER_COMMAND => state.master.read_command(state.cascade_request()),
            MASTER_DATA => state.master.mask,
            SLAVE_COMMAND => state.slave.read_command(0),
            SLAVE_DATA => state.slave.mask,
            _ => return Err(X86VlapicError::Unsupported),
        };
        Ok(value as usize)
    }

    /// Handles one byte-wide PIC port write.
    pub fn handle_write(
        &self,
        port: X86Port,
        width: X86AccessWidth,
        value: usize,
    ) -> X86VlapicResult {
        if width != X86AccessWidth::Byte {
            return Err(X86VlapicError::Unsupported);
        }
        let mut state = self.state.lock_irqsave();
        let value = value as u8;
        match port.number() {
            MASTER_COMMAND => {
                state.master.command(value);
                if value & 0x10 != 0 {
                    state.cascade_latched = false;
                }
            }
            MASTER_DATA => state.master.data(value),
            SLAVE_COMMAND => state.slave.command(value),
            SLAVE_DATA => state.slave.data(value),
            _ => return Err(X86VlapicError::Unsupported),
        }
        state.refresh_cascade();
        Ok(())
    }
}

impl Default for EmulatedPic {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(pic: &EmulatedPic, port: u16, value: u8) {
        pic.handle_write(X86Port::new(port), X86AccessWidth::Byte, value as usize)
            .unwrap();
    }

    fn read(pic: &EmulatedPic, port: u16) -> u8 {
        pic.handle_read(X86Port::new(port), X86AccessWidth::Byte)
            .unwrap() as u8
    }

    #[test]
    fn masked_slave_edge_waits_for_unmask_without_claiming_master_irq2() {
        let pic = EmulatedPic::new();
        write(&pic, MASTER_DATA, 0xfb);

        assert_eq!(pic.pulse_irq(10), None);
        assert_eq!(read(&pic, MASTER_COMMAND), 0);
        assert_eq!(read(&pic, SLAVE_COMMAND), 1 << 2);
        write(&pic, MASTER_COMMAND, 0x0b);
        assert_eq!(read(&pic, MASTER_COMMAND), 0);

        write(&pic, SLAVE_DATA, 0xfb);
        assert_eq!(pic.next_interrupt(), Some(0x72));
        assert_eq!(read(&pic, MASTER_COMMAND), 1 << CASCADE_IRQ);
        assert_eq!(pic.next_interrupt(), None);

        write(&pic, SLAVE_COMMAND, 0x20);
        write(&pic, MASTER_COMMAND, 0x20);
        assert_eq!(pic.next_interrupt(), None);
        assert_eq!(read(&pic, MASTER_COMMAND), 0);
        assert_eq!(read(&pic, SLAVE_COMMAND), 0);
    }

    #[test]
    fn slave_cascade_rechecks_pending_edges_after_mask_changes_and_eois() {
        let pic = EmulatedPic::new();
        write(&pic, SLAVE_DATA, 0xf7);

        assert_eq!(pic.pulse_irq(10), None);
        assert_eq!(pic.pulse_irq(11), None);
        assert_eq!(read(&pic, SLAVE_COMMAND), (1 << 2) | (1 << 3));
        assert_eq!(read(&pic, MASTER_COMMAND), 1 << CASCADE_IRQ);
        write(&pic, MASTER_DATA, 0xfb);
        assert_eq!(pic.next_interrupt(), Some(0x73));

        assert_eq!(pic.pulse_irq(12), None);
        write(&pic, SLAVE_DATA, 0xe7);
        write(&pic, MASTER_COMMAND, 0x20);
        assert_eq!(pic.next_interrupt(), None);
        assert_eq!(read(&pic, SLAVE_COMMAND), (1 << 2) | (1 << 4));
        write(&pic, SLAVE_COMMAND, 0x20);
        assert_eq!(pic.next_interrupt(), Some(0x74));
        write(&pic, SLAVE_COMMAND, 0x20);
        write(&pic, MASTER_COMMAND, 0x20);
        assert_eq!(pic.next_interrupt(), None);

        write(&pic, SLAVE_DATA, 0xe3);
        assert_eq!(pic.next_interrupt(), Some(0x72));
        write(&pic, SLAVE_COMMAND, 0x20);
        write(&pic, MASTER_COMMAND, 0x20);
        assert_eq!(pic.next_interrupt(), None);
    }

    #[test]
    fn masking_slave_after_cascade_latches_delivers_spurious_irq15() {
        let pic = EmulatedPic::new();
        write(&pic, SLAVE_DATA, 0xfb);
        assert_eq!(pic.pulse_irq(10), None);
        assert_eq!(read(&pic, MASTER_COMMAND), 1 << CASCADE_IRQ);

        write(&pic, SLAVE_DATA, 0xff);
        assert_eq!(read(&pic, MASTER_COMMAND), 1 << CASCADE_IRQ);
        write(&pic, MASTER_DATA, 0xfb);
        assert_eq!(pic.next_interrupt(), Some(0x77));
        assert_eq!(read(&pic, MASTER_COMMAND), 0);
        assert_eq!(read(&pic, SLAVE_COMMAND), 1 << 2);

        write(&pic, MASTER_COMMAND, 0x0b);
        write(&pic, SLAVE_COMMAND, 0x0b);
        assert_eq!(read(&pic, MASTER_COMMAND), 1 << CASCADE_IRQ);
        assert_eq!(read(&pic, SLAVE_COMMAND), 0);
        write(&pic, MASTER_COMMAND, 0x20);
        write(&pic, SLAVE_DATA, 0xfb);
        assert_eq!(pic.next_interrupt(), Some(0x72));
        write(&pic, SLAVE_COMMAND, 0x20);
        write(&pic, MASTER_COMMAND, 0x20);
        assert_eq!(pic.next_interrupt(), None);
    }

    #[test]
    fn restoring_spurious_irq15_replays_only_the_master_cascade() {
        let pic = EmulatedPic::new();
        write(&pic, SLAVE_DATA, 0xfb);
        assert_eq!(pic.pulse_irq(10), None);
        write(&pic, SLAVE_DATA, 0xff);
        write(&pic, MASTER_DATA, 0xfb);

        let claim = pic.claim_pending_interrupt().expect("latched cascade");
        assert_eq!(claim.vector(), 0x77);
        write(&pic, MASTER_COMMAND, 0x0b);
        assert_eq!(read(&pic, MASTER_COMMAND), 1 << CASCADE_IRQ);
        pic.restore_interrupt(claim);
        assert_eq!(read(&pic, MASTER_COMMAND), 0);

        write(&pic, MASTER_COMMAND, 0x0a);
        assert_eq!(read(&pic, MASTER_COMMAND), 1 << CASCADE_IRQ);
        assert_eq!(read(&pic, SLAVE_COMMAND), 1 << 2);
        write(&pic, SLAVE_COMMAND, 0x0b);
        assert_eq!(read(&pic, SLAVE_COMMAND), 0);
        assert_eq!(pic.next_interrupt(), Some(0x77));
        write(&pic, MASTER_COMMAND, 0x20);
        write(&pic, SLAVE_DATA, 0x7b);
        assert_eq!(pic.next_interrupt(), Some(0x72));
        write(&pic, SLAVE_COMMAND, 0x20);
        write(&pic, MASTER_COMMAND, 0x20);
        assert_eq!(pic.next_interrupt(), None);
    }

    #[test]
    fn master_initialization_clears_the_latched_cascade() {
        let pic = EmulatedPic::new();
        write(&pic, SLAVE_DATA, 0xfb);
        assert_eq!(pic.pulse_irq(10), None);
        assert_eq!(read(&pic, MASTER_COMMAND), 1 << CASCADE_IRQ);

        write(&pic, MASTER_COMMAND, 0x11);
        assert_eq!(read(&pic, MASTER_COMMAND), 0);
        assert_eq!(read(&pic, SLAVE_COMMAND), 1 << 2);
    }

    #[test]
    fn ocw3_selects_irr_or_isr_only_when_requested() {
        let pic = EmulatedPic::new();
        write(&pic, MASTER_DATA, 0xeb);
        write(&pic, SLAVE_DATA, 0xf3);
        assert_eq!(pic.pulse_irq(10), Some(0x72));
        assert_eq!(pic.pulse_irq(11), None);
        assert_eq!(pic.pulse_irq(4), None);

        for (port, irr, isr) in [
            (MASTER_COMMAND, 1 << 4, 1 << CASCADE_IRQ),
            (SLAVE_COMMAND, 1 << 3, 1 << 2),
        ] {
            write(&pic, port, 0x0b);
            assert_eq!(read(&pic, port), isr);
            write(&pic, port, 0x08);
            assert_eq!(read(&pic, port), isr);
            write(&pic, port, 0x0a);
            assert_eq!(read(&pic, port), irr);
            write(&pic, port, 0x08);
            assert_eq!(read(&pic, port), irr);
        }
    }

    #[test]
    fn restoring_a_slave_claim_preserves_a_direct_irq2_edge() {
        let pic = EmulatedPic::new();
        write(&pic, SLAVE_DATA, 0xfb);
        assert_eq!(pic.pulse_irq(10), None);
        assert_eq!(pic.pulse_irq(2), None);
        write(&pic, MASTER_DATA, 0xfb);

        let claim = pic.claim_pending_interrupt().unwrap();
        assert_eq!(claim.vector(), 0x72);
        pic.restore_interrupt(claim);
        assert_eq!(pic.next_interrupt(), Some(0x72));
        write(&pic, SLAVE_COMMAND, 0x20);
        write(&pic, MASTER_COMMAND, 0x20);
        assert_eq!(pic.next_interrupt(), Some(0x0a));
        write(&pic, MASTER_COMMAND, 0x20);
        assert_eq!(pic.next_interrupt(), None);
    }

    #[test]
    fn eoi_releases_an_already_latched_pit_irq0() {
        let pic = EmulatedPic::new();
        write(&pic, MASTER_COMMAND, 0x11);
        write(&pic, MASTER_DATA, 0x68);
        write(&pic, MASTER_DATA, 0x04);
        write(&pic, MASTER_DATA, 0x01);
        write(&pic, MASTER_DATA, 0xfe);

        assert_eq!(pic.pulse_irq(0), Some(0x68));
        assert_eq!(pic.pulse_irq(0), None);
        write(&pic, MASTER_COMMAND, 0x20);
        let claim = pic.claim_pending_interrupt().unwrap();
        assert_eq!(claim.vector(), 0x68);
        pic.restore_interrupt(claim);
        assert_eq!(pic.next_interrupt(), Some(0x68));
    }
}
