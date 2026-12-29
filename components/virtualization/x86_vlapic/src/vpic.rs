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
            self.read_isr = value & 0x02 != 0;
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
/// transaction through `&mut self`. The master reads and arbitrates the
/// cascade as a live input from the slave, alongside its own latched edges.
pub struct PicCore {
    master: PicChip,
    slave: PicChip,
}

impl PicCore {
    const fn new() -> Self {
        Self {
            master: PicChip::new(0x08),
            slave: PicChip::new(0x70),
        }
    }

    fn cascade_request(slave_irq: Option<u8>) -> u8 {
        u8::from(slave_irq.is_some()) << CASCADE_IRQ
    }

    fn claim_irq(&mut self, irq: u8) -> Option<PicInterruptClaim> {
        if irq < 8 {
            self.master.pulse(irq);
        } else if irq < 16 {
            self.slave.pulse(irq - 8);
        } else {
            return None;
        }
        self.claim_pending_interrupt()
    }

    fn claim_pending_interrupt(&mut self) -> Option<PicInterruptClaim> {
        let slave_irq = self.slave.pending_irq(0);
        let master_irq = self.master.pending_irq(Self::cascade_request(slave_irq))?;
        let master_in_service = !self.master.auto_eoi;
        if let (CASCADE_IRQ, Some(slave_irq)) = (master_irq, slave_irq) {
            let slave_in_service = !self.slave.auto_eoi;
            // Acknowledging the cascade leaves any direct master IRQ2 edge latched.
            self.master.begin_service(CASCADE_IRQ);
            return Some(PicInterruptClaim {
                vector: self.slave.acknowledge(slave_irq),
                irq: slave_irq + 8,
                master_in_service,
                slave_in_service,
            });
        }

        Some(PicInterruptClaim {
            vector: self.master.acknowledge(master_irq),
            irq: master_irq,
            master_in_service,
            slave_in_service: false,
        })
    }

    fn restore_interrupt(&mut self, claim: PicInterruptClaim) {
        if claim.irq < 8 {
            self.master.pulse(claim.irq);
            if claim.master_in_service {
                self.master.in_service &= !(1 << claim.irq);
            }
            return;
        }

        let slave_irq = claim.irq - 8;
        self.slave.pulse(slave_irq);
        if claim.slave_in_service {
            self.slave.in_service &= !(1 << slave_irq);
        }
        if claim.master_in_service {
            self.master.in_service &= !(1 << CASCADE_IRQ);
        }
    }
}

/// A pending legacy PIC interrupt removed from the IRR for delivery.
///
/// The claim can be restored when the runtime cannot publish its vector. It is
/// intentionally neither [`Copy`] nor [`Clone`] so one claim cannot be restored
/// more than once through safe code.
#[derive(Debug, Eq, PartialEq)]
pub struct PicInterruptClaim {
    vector: u8,
    irq: u8,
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
            MASTER_COMMAND => state
                .master
                .read_command(PicCore::cascade_request(state.slave.pending_irq(0))),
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
        match port.number() {
            MASTER_COMMAND => state.master.command(value as u8),
            MASTER_DATA => state.master.data(value as u8),
            SLAVE_COMMAND => state.slave.command(value as u8),
            SLAVE_DATA => state.slave.data(value as u8),
            _ => return Err(X86VlapicError::Unsupported),
        }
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
        write(&pic, SLAVE_DATA, 0xff);
        assert_eq!(read(&pic, MASTER_COMMAND), 0);
        write(&pic, MASTER_DATA, 0xfb);
        assert_eq!(pic.next_interrupt(), None);
        write(&pic, SLAVE_DATA, 0xf7);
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
