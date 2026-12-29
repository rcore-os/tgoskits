// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
//! In-kernel interrupt controller (`PIC`, `IOAPIC`, `LAPIC`, `PIT`), GSI routing,
//! MSI injection, `ioeventfd`, and `irqfd` wire structures.

use core::mem::size_of;

use bytemuck::{Pod, Zeroable};

/// Master 8259A PIC selector (`KvmIrqchip::chip_id`).
pub const KVM_IRQCHIP_PIC_MASTER: u32 = 0;
/// Slave 8259A PIC selector (`KvmIrqchip::chip_id`).
pub const KVM_IRQCHIP_PIC_SLAVE: u32 = 1;
/// IOAPIC selector (`KvmIrqchip::chip_id`).
pub const KVM_IRQCHIP_IOAPIC: u32 = 2;
/// Number of distinct irqchip IDs on x86 (`3`).
pub const KVM_NR_IRQCHIPS: u32 = 3;

/// Number of redirection pins on the emulated x86 IOAPIC (`24`).
pub const KVM_IOAPIC_NUM_PINS: usize = 24;
/// Byte size of the Local APIC register page (`1024`).
pub const KVM_APIC_REG_SIZE: usize = 0x400;

/// `struct kvm_irq_level` (`8` bytes) for `KVM_IRQ_LINE` and `KVM_IRQ_LINE_STATUS`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmIrqLevel {
    /// GSI line number on input, or injection delivery status (`i32`) on `KVM_IRQ_LINE_STATUS` output.
    pub irq_or_status: u32,
    /// Line level (`0` = deassert, `1` = assert; input on both `KVM_IRQ_LINE` and `KVM_IRQ_LINE_STATUS`).
    pub level: u32,
}

/// `struct kvm_pic_state` (`16` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmPicState {
    /// Previous input state for edge detection.
    pub last_irr: u8,
    /// Interrupt Request Register (`IRR`).
    pub irr: u8,
    /// Interrupt Mask Register (`IMR`).
    pub imr: u8,
    /// In-Service Register (`ISR`).
    pub isr: u8,
    /// Lowest-priority rotation offset.
    pub priority_add: u8,
    /// Base interrupt vector programmed via `ICW2`.
    pub irq_base: u8,
    /// Register selected for command-port reads (`0` = `IRR`, `1` = `ISR`).
    pub read_reg_select: u8,
    /// Poll command active flag.
    pub poll: u8,
    /// Special mask mode active flag.
    pub special_mask: u8,
    /// `ICW` initialization state machine cursor.
    pub init_state: u8,
    /// Automatic EOI mode enabled via `ICW4`.
    pub auto_eoi: u8,
    /// Rotate priority on automatic EOI.
    pub rotate_on_auto_eoi: u8,
    /// Special fully nested mode flag.
    pub special_fully_nested_mode: u8,
    /// `ICW4` expected during initialization.
    pub init4: u8,
    /// Edge/Level Control Register (`0x4d0` / `0x4d1`).
    pub elcr: u8,
    /// Mask of pins eligible for level-triggered mode.
    pub elcr_mask: u8,
}

/// `struct kvm_ioapic_state` (`216` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmIoapicState {
    /// Guest physical MMIO base address (typically `0xfec0_0000`).
    pub base_address: u64,
    /// Current `IOREGSEL` index register.
    pub ioregsel: u32,
    /// 4-bit IOAPIC identification register.
    pub id: u32,
    /// 24-bit raw input Interrupt Request Register bitmap.
    pub irr: u32,
    /// Explicit alignment padding.
    pub pad: u32,
    /// Twenty-four 64-bit redirection table entries (`offset 24`, `192` bytes).
    pub redirtbl: [u64; KVM_IOAPIC_NUM_PINS],
}

/// `struct kvm_irqchip` (`520` bytes) for `KVM_GET_IRQCHIP` and `KVM_SET_IRQCHIP`.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct KvmIrqchip {
    /// Input target controller selector (`KVM_IRQCHIP_PIC_MASTER`, `KVM_IRQCHIP_PIC_SLAVE`, or `KVM_IRQCHIP_IOAPIC`) on both `KVM_GET_IRQCHIP` and `KVM_SET_IRQCHIP`.
    pub chip_id: u32,
    /// Explicit alignment padding.
    pub pad: u32,
    /// 512-byte union storage holding `KvmPicState` or `KvmIoapicState` (output on `KVM_GET_IRQCHIP`, input on `KVM_SET_IRQCHIP`).
    pub chip: [u8; 512],
}

impl Default for KvmIrqchip {
    fn default() -> Self {
        Self::zeroed()
    }
}

impl KvmIrqchip {
    /// Decodes the embedded `KvmPicState` view.
    pub fn pic(&self) -> KvmPicState {
        bytemuck::pod_read_unaligned(&self.chip[..size_of::<KvmPicState>()])
    }

    /// Encodes `KvmPicState` into `chip`, zeroing trailing bytes.
    pub fn set_pic(&mut self, pic: &KvmPicState) {
        self.chip.fill(0);
        let bytes = bytemuck::bytes_of(pic);
        self.chip[..bytes.len()].copy_from_slice(bytes);
    }

    /// Decodes the embedded `KvmIoapicState` view.
    pub fn ioapic(&self) -> KvmIoapicState {
        bytemuck::pod_read_unaligned(&self.chip[..size_of::<KvmIoapicState>()])
    }

    /// Encodes `KvmIoapicState` into `chip`, zeroing trailing bytes.
    pub fn set_ioapic(&mut self, ioapic: &KvmIoapicState) {
        self.chip.fill(0);
        let bytes = bytemuck::bytes_of(ioapic);
        self.chip[..bytes.len()].copy_from_slice(bytes);
    }
}

/// `struct kvm_lapic_state` (`1024` bytes) for `KVM_GET_LAPIC` and `KVM_SET_LAPIC`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct KvmLapicState {
    /// Raw 1024-byte xAPIC MMIO register image (`0x000..0x400`).
    pub regs: [u8; KVM_APIC_REG_SIZE],
}

impl Default for KvmLapicState {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// Emulate a dummy speaker port `0x61` alongside the PIT.
pub const KVM_PIT_SPEAKER_DUMMY: u32 = 1;

/// `struct kvm_pit_config` (`64` bytes) for `KVM_CREATE_PIT2`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmPitConfig {
    /// Bitmask of `KVM_PIT_*` creation flags (`KVM_PIT_SPEAKER_DUMMY`).
    pub flags: u32,
    /// Reserved compatibility words.
    pub pad: [u32; 15],
}

/// `struct kvm_pit_channel_state` (`24` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmPitChannelState {
    /// Reload divisor (`1..=65536`, or `0` on input which encodes `65536`).
    pub count: u32,
    /// Latched counter value.
    pub latched_count: u16,
    /// Counter latch state.
    pub count_latched: u8,
    /// Status byte latch flag.
    pub status_latched: u8,
    /// Latched status byte.
    pub status: u8,
    /// Read state machine cursor.
    pub read_state: u8,
    /// Write state machine cursor.
    pub write_state: u8,
    /// Low byte latched awaiting high-byte write.
    pub write_latch: u8,
    /// Access mode (`0` = unconfigured, `1` = LSB, `2` = MSB, `3` = LSB then MSB).
    pub rw_mode: u8,
    /// Operating mode (`0..=5`, or `6..=7` hardware aliases for modes `2..=3`).
    pub mode: u8,
    /// Binary-coded decimal mode flag.
    pub bcd: u8,
    /// Channel gate input signal (`1` = enabled).
    pub gate: u8,
    /// Host monotonic timestamp (ns) when `count` was loaded (`offset 16`).
    pub count_load_time: i64,
}

/// `struct kvm_pit_state` (`72` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmPitState {
    /// Three 8254 PIT channels (`0..=2`).
    pub channels: [KvmPitChannelState; 3],
}

/// HPET legacy replacement mode disables PIT IRQ0 generation.
pub const KVM_PIT_FLAGS_HPET_LEGACY: u32 = 1 << 0;
/// Speaker data bit (`0x61` bit 1) active flag.
pub const KVM_PIT_FLAGS_SPEAKER_DATA_ON: u32 = 1 << 1;

/// `struct kvm_pit_state2` (`112` bytes) for `KVM_GET_PIT2` and `KVM_SET_PIT2`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmPitState2 {
    /// Three 8254 PIT channels (`72` bytes).
    pub channels: [KvmPitChannelState; 3],
    /// Bitmask of `KVM_PIT_FLAGS_*`.
    pub flags: u32,
    /// Reserved tail words (`36` bytes).
    pub reserved: [u32; 9],
}

/// `struct kvm_reinject_control` (`32` bytes) for `KVM_REINJECT_CONTROL`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmReinjectControl {
    /// Non-zero to accumulate and reinject missed periodic PIT ticks.
    pub pit_reinject: u8,
    /// Reserved bytes.
    pub reserved: [u8; 31],
}

// --- GSI interrupt routing and MSI ---

/// Route GSI to an in-kernel PIC or IOAPIC pin (`KvmIrqRoutingIrqchip`).
pub const KVM_IRQ_ROUTING_IRQCHIP: u32 = 1;
/// Route GSI to an MSI message (`KvmIrqRoutingMsi`).
pub const KVM_IRQ_ROUTING_MSI: u32 = 2;

/// `struct kvm_irq_routing_irqchip` (`8` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmIrqRoutingIrqchip {
    /// `KVM_IRQCHIP_PIC_MASTER`, `KVM_IRQCHIP_PIC_SLAVE`, or `KVM_IRQCHIP_IOAPIC`.
    pub irqchip: u32,
    /// Pin index on the target controller (`0..8` for PIC, `0..24` for IOAPIC).
    pub pin: u32,
}

/// `struct kvm_irq_routing_msi` (`16` bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmIrqRoutingMsi {
    /// Low 32 bits of the MSI target physical address (`0xfeeX_XXXX`).
    pub address_lo: u32,
    /// High 32 bits of the MSI target physical address.
    pub address_hi: u32,
    /// 32-bit MSI data payload (vector, delivery mode, trigger mode).
    pub data: u32,
    /// Optional PCI device ID (valid when `KVM_MSI_VALID_DEVID` is set in `KvmIrqRoutingEntry::flags`) or padding.
    pub devid: u32,
}

/// `struct kvm_irq_routing_entry` (`48` bytes).
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmIrqRoutingEntry {
    /// Global System Interrupt number routed by this entry.
    pub gsi: u32,
    /// `KVM_IRQ_ROUTING_IRQCHIP` or `KVM_IRQ_ROUTING_MSI`.
    pub entry_type: u32,
    /// Routing entry flags (`KVM_MSI_VALID_DEVID` when applicable).
    pub flags: u32,
    /// Explicit alignment padding.
    pub pad: u32,
    /// 32-byte union storage holding `KvmIrqRoutingIrqchip` or `KvmIrqRoutingMsi`.
    pub payload: [u32; 8],
}

impl KvmIrqRoutingEntry {
    /// Decodes the `KvmIrqRoutingIrqchip` view.
    pub fn irqchip(&self) -> KvmIrqRoutingIrqchip {
        bytemuck::pod_read_unaligned(
            &bytemuck::bytes_of(&self.payload)[..size_of::<KvmIrqRoutingIrqchip>()],
        )
    }

    /// Decodes the `KvmIrqRoutingMsi` view.
    pub fn msi(&self) -> KvmIrqRoutingMsi {
        bytemuck::pod_read_unaligned(
            &bytemuck::bytes_of(&self.payload)[..size_of::<KvmIrqRoutingMsi>()],
        )
    }
}

/// Fixed 8-byte header of `struct kvm_irq_routing` (followed by `nr` `KvmIrqRoutingEntry`s).
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmIrqRoutingHeader {
    /// Number of `KvmIrqRoutingEntry` items following this header.
    pub nr: u32,
    /// Reserved routing table flags; must be zero.
    pub flags: u32,
}

/// `devid` field in `KvmMsi` is valid.
pub const KVM_MSI_VALID_DEVID: u32 = 1 << 0;

/// `struct kvm_msi` (`32` bytes) for `KVM_SIGNAL_MSI`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmMsi {
    /// Low 32 bits of the MSI target physical address (`0xfeeX_XXXX`).
    pub address_lo: u32,
    /// High 32 bits of the MSI target physical address.
    pub address_hi: u32,
    /// 32-bit MSI data payload.
    pub data: u32,
    /// Bitmask of `KVM_MSI_*` flags.
    pub flags: u32,
    /// Optional PCI requestor ID (`BDF`).
    pub devid: u32,
    /// Explicit tail padding (`12` bytes).
    pub pad: [u8; 12],
}

// --- ioeventfd & irqfd ---

/// Match writes only when the written value equals `datamatch`.
pub const KVM_IOEVENTFD_FLAG_DATAMATCH: u32 = 1 << 0;
/// `addr` specifies an x86 PIO port rather than a guest physical MMIO address.
pub const KVM_IOEVENTFD_FLAG_PIO: u32 = 1 << 1;
/// Remove a previously registered `ioeventfd` binding.
pub const KVM_IOEVENTFD_FLAG_DEASSIGN: u32 = 1 << 2;
/// VirtIO CCW notification (unused on x86_64).
pub const KVM_IOEVENTFD_FLAG_VIRTIO_CCW_NOTIFY: u32 = 1 << 3;
/// Mask of all valid `kvm_ioeventfd_flag_nr_*` bits (`0x1f`, bits `0..=4`).
///
/// Upstream `include/uapi/linux/kvm.h` includes bit `4`
/// (`kvm_ioeventfd_flag_nr_fast_mmio`) in `kvm_ioeventfd_flag_nr_max` without
/// defining a public `KVM_IOEVENTFD_FLAG_*` macro for it.
pub const KVM_IOEVENTFD_VALID_FLAG_MASK: u32 = (1 << 5) - 1;

/// `struct kvm_ioeventfd` (`64` bytes) for `KVM_IOEVENTFD`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct KvmIoeventfd {
    /// Expected write value when `KVM_IOEVENTFD_FLAG_DATAMATCH` is set.
    pub datamatch: u64,
    /// Guest physical MMIO address or 16-bit PIO port number.
    pub addr: u64,
    /// Match write width in bytes (`1`, `2`, `4`, or `8`; `0` wildcards any write width when `KVM_CAP_IOEVENTFD_NO_LENGTH` is supported and `KVM_IOEVENTFD_FLAG_DATAMATCH` is clear).
    pub len: u32,
    /// Target `eventfd` file descriptor in the calling process.
    pub fd: i32,
    /// Bitmask of `KVM_IOEVENTFD_FLAG_*`.
    pub flags: u32,
    /// Explicit tail padding (`36` bytes).
    pub pad: [u8; 36],
}

impl Default for KvmIoeventfd {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// Remove a previously registered `irqfd` binding.
pub const KVM_IRQFD_FLAG_DEASSIGN: u32 = 1 << 0;
/// Enable level-triggered EOI resampling via `resamplefd`.
pub const KVM_IRQFD_FLAG_RESAMPLE: u32 = 1 << 1;

/// `struct kvm_irqfd` (`32` bytes) for `KVM_IRQFD`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KvmIrqfd {
    /// Source `eventfd` file descriptor in the calling process.
    pub fd: u32,
    /// Target VM Global System Interrupt (`GSI`) number.
    pub gsi: u32,
    /// Bitmask of `KVM_IRQFD_FLAG_*`.
    pub flags: u32,
    /// Optional `eventfd` signaled when the guest issues an EOI for `gsi` (used when `KVM_IRQFD_FLAG_RESAMPLE` is set in `flags`).
    pub resamplefd: u32,
    /// Explicit tail padding (`16` bytes).
    pub pad: [u8; 16],
}
