//! CLIC S-mode window discovery for the ESP32-S31 SoC family.
//!
//! The CLIC register block belongs to the CPU trap interface owned by
//! `ax_cpu`; this module maps the window, initializes the trap mode when the
//! boot layer has not already done so, and exposes the external input enables
//! used by board devices.

use core::sync::atomic::{AtomicUsize, Ordering};

use rdif_intc::{
    ControllerIrqTranslation, DriverGeneric, Interface, IrqError, IrqTranslation, Trigger,
};
use rdrive::{
    module_driver,
    probe::OnProbeError,
    register::{FdtInfo, ProbeFdt},
};

use crate::irq::CPU_LOCAL_IRQ_DOMAIN;

const CLIC_INPUT_STRIDE: usize = 4;
const CLIC_IP: usize = 0;
const CLIC_IE: usize = 1;
const CLIC_ATTR: usize = 2;
const CLIC_CTL: usize = 3;
const CLIC_ATTR_MODE_S_LEVEL: u8 = 0x40;
const CLIC_ATTR_MODE_S_EDGE: u8 = 0x42;
const CLIC_CTL_MAX: u8 = 0xff;
/// Offset from the `esp,esp32s31-clic` register base to the per-input window.
const CLIC_INPUT_WINDOW_OFFSET: usize = 0x1000;
/// Size of one hart's S-mode per-input window.
const CLIC_INPUT_WINDOW_SIZE: usize = 0x1000;
const CLIC_INPUTS: usize = 48;
/// External input without an interrupt-matrix source; software sets its IP.
/// Local input 1 accepts IP writes but does not arbitrate on this revision.
const CLIC_IPI_INPUT: usize = 16;
const CLIC_EXT_MIN: usize = 16;
const CLIC_EXT_MAX: usize = 48;

/// ESP32-S31 interrupt matrix: one block per hart, routed source per word.
const S31_INTMATRIX_STRIDE: usize = 0x800;
const S31_INTMATRIX_MAP_MASK: u32 = 0x3f;
const S31_INTMATRIX_PASS_LEVEL_MASK: u32 = 0x300;
const S31_INTMATRIX_PASS_LEVEL_S: u32 = 1 << 8;
const S31_UART0_SOURCE: usize = 9;
const S31_UART0_INPUT: usize = 32;

/// Published per-input window base (`clic` + 0x1000).
static S_BASE: AtomicUsize = AtomicUsize::new(0);
/// Mapped interrupt-matrix block for this hart, owned by the CLIC probe.
static INTMATRIX: AtomicUsize = AtomicUsize::new(0);

fn is_external_input(input: usize) -> bool {
    (CLIC_EXT_MIN..CLIC_EXT_MAX).contains(&input)
}

fn is_matrix_input(input: usize) -> bool {
    is_external_input(input) && input != CLIC_IPI_INPUT
}

module_driver!(
    name: "ESP32-S31 CLIC",
    level: ProbeLevel::PreKernel,
    priority: ProbePriority::INTC,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["esp,esp32s31-clic"],
        on_probe: probe_clic,
    }],
);

/// Routes one SoC interrupt-matrix source to a CLIC input.
fn route_source(source: usize, input: usize) -> Result<(), IrqError> {
    if source >= S31_INTMATRIX_STRIDE / core::mem::size_of::<u32>() || !is_matrix_input(input) {
        return Err(IrqError::InvalidIrq);
    }
    let matrix = INTMATRIX.load(Ordering::Acquire);
    if matrix == 0 {
        return Err(IrqError::Controller);
    }
    // SAFETY: `matrix` maps the interrupt-matrix block of this hart, which
    // covers every source word.
    unsafe {
        let reg = (matrix as *mut u32).add(source);
        let value = core::ptr::read_volatile(reg);
        let value = (value & !(S31_INTMATRIX_MAP_MASK | S31_INTMATRIX_PASS_LEVEL_MASK))
            | (input as u32 & S31_INTMATRIX_MAP_MASK)
            | S31_INTMATRIX_PASS_LEVEL_S;
        core::ptr::write_volatile(reg, value);
    }
    Ok(())
}

/// Programs one CLIC input and leaves it disabled until the platform requests it.
fn program_input(base: usize, input: usize, attr: u8, enabled: bool) {
    // SAFETY: `base` maps the S-mode per-input window and `input` is inside it.
    unsafe {
        let reg = base + input * CLIC_INPUT_STRIDE;
        core::ptr::write_volatile((reg + CLIC_IP) as *mut u8, 0);
        core::ptr::write_volatile((reg + CLIC_ATTR) as *mut u8, attr);
        core::ptr::write_volatile((reg + CLIC_CTL) as *mut u8, CLIC_CTL_MAX);
        core::ptr::write_volatile((reg + CLIC_IE) as *mut u8, u8::from(enabled));
    }
}

struct RiscvClic;

impl DriverGeneric for RiscvClic {
    fn name(&self) -> &str {
        "ESP32-S31 CLIC"
    }
}

impl Interface for RiscvClic {
    fn translate_fdt(&self, irq_prop: &[u32]) -> Result<ControllerIrqTranslation, IrqError> {
        if irq_prop.len() != 3 {
            return Err(IrqError::InvalidIrq);
        }
        let input = irq_prop[0] as usize;
        let source = irq_prop[1] as usize;
        let trigger = match irq_prop[2] & 0xf {
            // External inputs are level-sensitive; only the software IPI input
            // is configured as edge-triggered.
            4 => Trigger::LevelHigh,
            8 => Trigger::LevelLow,
            _ => return Err(IrqError::Unsupported),
        };
        route_source(source, input)?;
        Ok(ControllerIrqTranslation::with_trigger(
            rdif_intc::HwIrq(input as u32),
            trigger,
        ))
    }

    fn configure(&mut self, translation: &IrqTranslation) -> Result<(), IrqError> {
        let input = translation.id.hwirq.0 as usize;
        if !is_external_input(input) {
            return Err(IrqError::InvalidIrq);
        }
        let attr = match translation.trigger {
            None | Some(Trigger::LevelHigh) | Some(Trigger::LevelLow) => CLIC_ATTR_MODE_S_LEVEL,
            _ => return Err(IrqError::Unsupported),
        };
        let base = S_BASE.load(Ordering::Acquire);
        if base == 0 {
            return Err(IrqError::Controller);
        }
        program_input(base, input, attr, false);
        Ok(())
    }

    fn set_enabled(&mut self, hwirq: rdif_intc::HwIrq, enabled: bool) -> Result<(), IrqError> {
        let input = hwirq.0 as usize;
        if !is_external_input(input) {
            return Err(IrqError::InvalidIrq);
        }
        set_input_enabled(input, enabled);
        Ok(())
    }
}

fn named_reg(info: &FdtInfo<'_>, expected: &str) -> Option<(u64, Option<u64>)> {
    let names = info.node.as_node().get_property("reg-names")?.as_str_iter();
    let regs = info.node.regs();
    names.enumerate().find_map(|(index, name)| {
        (name == expected)
            .then(|| regs.get(index).copied())
            .flatten()
            .map(|reg| (reg.address, reg.size))
    })
}

/// Maps the CLIC register block and publishes this hart's per-input window.
fn map_clic_inputs(address: u64, size: Option<u64>) -> Result<usize, &'static str> {
    let size = usize::try_from(size.unwrap_or(0)).map_err(|_| "CLIC reg size exceeds usize")?;
    let required = CLIC_INPUT_WINDOW_OFFSET + CLIC_INPUTS * CLIC_INPUT_STRIDE;
    if size < required {
        return Err("CLIC reg does not cover the S-mode per-input window");
    }
    let mmio = crate::common::ioremap(address, size).map_err(|_| "failed to map CLIC")?;
    let base = mmio.as_ptr() as usize + CLIC_INPUT_WINDOW_OFFSET;
    S_BASE.store(base, Ordering::Release);
    Ok(base)
}

fn probe_clic(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, dev) = probe.into_parts();
    let cells = info
        .node
        .as_node()
        .get_property("#interrupt-cells")
        .and_then(|property| property.get_u32())
        .unwrap_or(0);
    if cells != 3
        || info
            .node
            .as_node()
            .get_property("interrupt-controller")
            .is_none()
    {
        return Err(OnProbeError::other(
            "ESP32-S31 CLIC requires interrupt-controller and three interrupt cells",
        ));
    }
    let (address, size) = named_reg(&info, "clic")
        .ok_or_else(|| OnProbeError::other("ESP32-S31 CLIC has no clic reg"))?;
    map_clic_inputs(address, size).map_err(OnProbeError::other)?;

    let (address, size) = named_reg(&info, "intmatrix")
        .ok_or_else(|| OnProbeError::other("ESP32-S31 CLIC has no intmatrix reg"))?;
    let size = usize::try_from(size.unwrap_or(0))
        .map_err(|_| OnProbeError::other("ESP32-S31 CLIC intmatrix size exceeds usize"))?;
    let hart = someboot::smp::cpu_idx_to_id(0).unwrap_or(1);
    let offset = hart
        .checked_mul(S31_INTMATRIX_STRIDE)
        .ok_or_else(|| OnProbeError::other("ESP32-S31 CLIC hart matrix offset overflows"))?;
    let end = offset
        .checked_add(S31_INTMATRIX_STRIDE)
        .ok_or_else(|| OnProbeError::other("ESP32-S31 CLIC hart matrix range overflows"))?;
    if end > size {
        return Err(OnProbeError::other(
            "ESP32-S31 CLIC intmatrix reg does not cover this hart",
        ));
    }
    let address = usize::try_from(address)
        .map_err(|_| OnProbeError::other("ESP32-S31 CLIC intmatrix address exceeds usize"))?;
    let matrix = crate::common::ioremap((address + offset) as u64, S31_INTMATRIX_STRIDE).map_err(
        |error| {
            OnProbeError::other(format!(
                "failed to map ESP32-S31 interrupt matrix: {error:?}"
            ))
        },
    )?;
    INTMATRIX.store(matrix.as_ptr() as usize, Ordering::Release);
    dev.register(rdif_intc::Intc::new(CPU_LOCAL_IRQ_DOMAIN, RiscvClic));
    Ok(())
}

fn per_input_window() -> Option<core::ops::Range<usize>> {
    if let Some(reg) = someboot::fdt_compatible_named_reg(&["esp,esp32s31-clic"], "clic") {
        let start = reg.start.checked_add(CLIC_INPUT_WINDOW_OFFSET)?;
        let end = start.checked_add(CLIC_INPUT_WINDOW_SIZE)?;
        return (end <= reg.end).then_some(start..end);
    }
    someboot::fdt_compatible_reg(&["riscv,clic"])
}

/// Maps the CLIC window and switches the local trap vector into CLIC mode.
///
/// someboot marks the hart CLIC-only before handing off so trap decoding and
/// IRQ control avoid `sie`/`sip`; that flag does not mean the window is mapped.
/// Only a completed [`ax_cpu::boot::init_clic`] makes the window ready.
pub(crate) fn init() {
    if ax_cpu::boot::clic_initialized() {
        return;
    }
    let base = match S_BASE.load(Ordering::Acquire) {
        0 => {
            let Some(reg) = per_input_window() else {
                return;
            };
            match crate::common::ioremap(reg.start as u64, reg.len()) {
                Ok(mmio) => {
                    let base = mmio.as_ptr() as usize;
                    S_BASE.store(base, Ordering::Release);
                    base
                }
                Err(err) => {
                    warn!("failed to map CLIC: {err:?}");
                    return;
                }
            }
        }
        base => base,
    };
    // SAFETY: the mapped range covers the whole CLIC S-mode per-input window
    // and the trap vector is 64-byte aligned.
    unsafe { ax_cpu::boot::init_clic(base) };
    configure_s31_inputs();
}

fn is_esp32s31() -> bool {
    rdrive::with_fdt(|fdt| {
        fdt.node(fdt.root_id())
            .is_some_and(|node| node.compatibles().any(|name| name == "espressif,esp32s31"))
    })
    .unwrap_or(false)
}

/// Configures the S-mode external inputs used by the board: input 16 as the
/// software self-IPI and input 32 for UART0 receive.
fn configure_s31_inputs() {
    if !is_esp32s31() {
        return;
    }
    if let Err(err) = route_source(S31_UART0_SOURCE, S31_UART0_INPUT) {
        warn!("failed to route ESP32-S31 UART interrupt: {err:?}");
    }

    let base = S_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    program_input(base, CLIC_IPI_INPUT, CLIC_ATTR_MODE_S_EDGE, true);
    program_input(base, S31_UART0_INPUT, CLIC_ATTR_MODE_S_LEVEL, false);
}

pub(crate) fn is_active() -> bool {
    ax_cpu::boot::clic_active()
}

/// Clears the pending bit of one CLIC input.
pub(crate) fn ack(input: usize) {
    ax_cpu::boot::clic_ack(input)
}

/// Raises the local software interrupt edge on CLIC input 16.
pub(crate) fn raise_ipi() -> Result<(), crate::irq::IrqError> {
    let base = S_BASE.load(Ordering::Acquire);
    if base == 0 {
        return Err(crate::irq::IrqError::Controller);
    }
    // SAFETY: `base` maps the S-mode per-input window; input 16 has no
    // matrix source and is programmed for software-set edge pending.
    unsafe {
        core::ptr::write_volatile(
            (base + CLIC_IPI_INPUT * CLIC_INPUT_STRIDE + CLIC_IP) as *mut u8,
            1,
        );
    }
    Ok(())
}

/// Enables or disables one external CLIC input through the S-mode window.
pub(crate) fn set_input_enabled(input: usize, enabled: bool) {
    if !is_external_input(input) {
        return;
    }
    let base = S_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: `base` maps the S-mode per-input window and `input` is a
    // valid external input inside the mapped range.
    unsafe {
        core::ptr::write_volatile(
            (base + input * CLIC_INPUT_STRIDE + CLIC_IE) as *mut u8,
            u8::from(enabled),
        );
    }
}
