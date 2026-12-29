//! Guest paging walker, MMIO instruction decoder, and string PIO helpers for `/dev/kvm`.

use ax_cpu::virtualization::ExecutionMode;
use x86_vlapic::X86AccessWidth;

use super::{
    abi::{KvmRegs, KvmSegment, KvmSregs},
    mem::KvmMemorySpace,
};
use crate::{StarryError, StarryResult};

#[derive(Clone, Copy)]
pub(super) struct ByteReg {
    pub gpr: u8,
    pub high: bool,
}

#[derive(Clone, Copy)]
pub(super) enum MmioWriteTarget {
    Gpr {
        reg: u8,
        width: X86AccessWidth,
        signed_ext: bool,
    },
    ByteReg {
        byte_reg: ByteReg,
    },
}

#[derive(Clone, Copy, Default)]
pub(super) struct StringMmioStep {
    pub use_rdi: bool,
    pub delta: isize,
    pub decrement_rcx: bool,
}

#[derive(Clone, Copy)]
pub(super) enum DecodedMmio {
    Read {
        width: X86AccessWidth,
        target: MmioWriteTarget,
        insn_len: u8,
        string_step: Option<StringMmioStep>,
    },
    Write {
        width: X86AccessWidth,
        data: u64,
        insn_len: u8,
        string_step: Option<StringMmioStep>,
    },
}

pub(super) fn apply_string_mmio_step(regs: &mut KvmRegs, step: StringMmioStep) {
    if step.use_rdi {
        regs.rdi = regs.rdi.wrapping_add_signed(step.delta as i64);
    } else {
        regs.rsi = regs.rsi.wrapping_add_signed(step.delta as i64);
    }
    if step.decrement_rcx {
        regs.rcx = regs.rcx.wrapping_sub(1);
    }
}

pub(super) fn read_gpr(regs: &KvmRegs, idx: u8) -> u64 {
    match idx & 0xf {
        0 => regs.rax,
        1 => regs.rcx,
        2 => regs.rdx,
        3 => regs.rbx,
        4 => regs.rsp,
        5 => regs.rbp,
        6 => regs.rsi,
        7 => regs.rdi,
        8 => regs.r8,
        9 => regs.r9,
        10 => regs.r10,
        11 => regs.r11,
        12 => regs.r12,
        13 => regs.r13,
        14 => regs.r14,
        15 => regs.r15,
        _ => unreachable!(),
    }
}

pub(super) fn write_gpr(regs: &mut KvmRegs, idx: u8, val: u64) {
    match idx & 0xf {
        0 => regs.rax = val,
        1 => regs.rcx = val,
        2 => regs.rdx = val,
        3 => regs.rbx = val,
        4 => regs.rsp = val,
        5 => regs.rbp = val,
        6 => regs.rsi = val,
        7 => regs.rdi = val,
        8 => regs.r8 = val,
        9 => regs.r9 = val,
        10 => regs.r10 = val,
        11 => regs.r11 = val,
        12 => regs.r12 = val,
        13 => regs.r13 = val,
        14 => regs.r14 = val,
        15 => regs.r15 = val,
        _ => unreachable!(),
    }
}

pub(super) fn guest_byte_reg(modrm_reg: u8, rex: u8) -> ByteReg {
    if rex == 0 {
        if modrm_reg < 4 {
            ByteReg {
                gpr: modrm_reg,
                high: false,
            }
        } else {
            ByteReg {
                gpr: modrm_reg - 4,
                high: true,
            }
        }
    } else {
        ByteReg {
            gpr: modrm_reg | ((rex & 0x4) << 1),
            high: false,
        }
    }
}

pub(super) fn merge_byte_reg(old: u64, br: ByteReg, val: u8) -> u64 {
    if br.high {
        (old & !0xff00) | (u64::from(val) << 8)
    } else {
        (old & !0xff) | u64::from(val)
    }
}

pub(super) fn apply_mmio_read_result(regs: &mut KvmRegs, target: MmioWriteTarget, raw_val: u64) {
    match target {
        MmioWriteTarget::ByteReg { byte_reg } => {
            let old = read_gpr(regs, byte_reg.gpr);
            write_gpr(
                regs,
                byte_reg.gpr,
                merge_byte_reg(old, byte_reg, raw_val as u8),
            );
        }
        MmioWriteTarget::Gpr {
            reg,
            width,
            signed_ext,
        } => {
            let val = match (width, signed_ext) {
                (X86AccessWidth::Byte, true) => (raw_val as u8 as i8 as i64) as u64,
                (X86AccessWidth::Byte, false) => raw_val & 0xff,
                (X86AccessWidth::Word, true) => (raw_val as u16 as i16 as i64) as u64,
                (X86AccessWidth::Word, false) => {
                    (read_gpr(regs, reg) & !0xffff) | (raw_val & 0xffff)
                }
                (X86AccessWidth::Dword, true) => (raw_val as u32 as i32 as i64) as u64,
                (X86AccessWidth::Dword, false) => raw_val & 0xffff_ffff,
                (X86AccessWidth::Qword, _) => raw_val,
            };
            write_gpr(regs, reg, val);
        }
    }
}

pub(super) fn execution_mode_from_sregs(sregs: &KvmSregs) -> ExecutionMode {
    const EFER_LMA: u64 = 1 << 10;
    const CR0_PE: u64 = 1 << 0;
    if sregs.efer & EFER_LMA != 0 {
        if sregs.cs.l != 0 {
            ExecutionMode::Mode64
        } else {
            ExecutionMode::Compatibility
        }
    } else if sregs.cr0 & CR0_PE != 0 {
        ExecutionMode::Protected
    } else {
        ExecutionMode::Real
    }
}

pub(super) fn linear_addr(mode: ExecutionMode, seg: &KvmSegment, offset: u64) -> u64 {
    match mode {
        ExecutionMode::Mode64 => {
            // In 64-bit mode CS/DS/ES/SS bases are 0; FS/GS keep their bases.
            seg.base.wrapping_add(offset)
        }
        _ => seg.base.wrapping_add(offset & 0xffff_ffff) & 0xffff_ffff,
    }
}

pub(super) fn translate_guest_linear(
    mem: &KvmMemorySpace,
    sregs: &KvmSregs,
    gva: u64,
) -> StarryResult<u64> {
    const CR0_PG: u64 = 1 << 31;
    const CR4_PAE: u64 = 1 << 5;
    const EFER_LMA: u64 = 1 << 10;
    const PRESENT: u64 = 1 << 0;
    const HUGE: u64 = 1 << 7;
    const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

    if sregs.cr0 & CR0_PG == 0 {
        return Ok(gva);
    }

    if sregs.efer & EFER_LMA != 0 {
        let mut table = sregs.cr3 & ADDR_MASK;
        let indices = [
            ((gva >> 39) & 0x1ff) as usize,
            ((gva >> 30) & 0x1ff) as usize,
            ((gva >> 21) & 0x1ff) as usize,
            ((gva >> 12) & 0x1ff) as usize,
        ];
        for (level, idx) in indices.into_iter().enumerate() {
            let mut buf = [0u8; 8];
            mem.read_guest_bytes(table + (idx as u64) * 8, &mut buf)?;
            let entry = u64::from_le_bytes(buf);
            if entry & PRESENT == 0 {
                return Err(StarryError::BadAddress);
            }
            let base = entry & ADDR_MASK;
            match level {
                1 if entry & HUGE != 0 => return Ok(base + (gva & 0x3fff_ffff)),
                2 if entry & HUGE != 0 => return Ok(base + (gva & 0x1f_ffff)),
                3 => return Ok(base + (gva & 0xfff)),
                _ => table = base,
            }
        }
        return Err(StarryError::BadAddress);
    }

    let gva32 = gva & 0xffff_ffff;
    if sregs.cr4 & CR4_PAE != 0 {
        let pdpt_base = sregs.cr3 & 0xffff_ffe0;
        let pdpt_idx = (gva32 >> 30) & 3;
        let mut buf = [0u8; 8];
        mem.read_guest_bytes(pdpt_base + pdpt_idx * 8, &mut buf)?;
        let pdpte = u64::from_le_bytes(buf);
        if pdpte & PRESENT == 0 {
            return Err(StarryError::BadAddress);
        }
        let pd_base = pdpte & ADDR_MASK;
        let pd_idx = (gva32 >> 21) & 0x1ff;
        mem.read_guest_bytes(pd_base + pd_idx * 8, &mut buf)?;
        let pde = u64::from_le_bytes(buf);
        if pde & PRESENT == 0 {
            return Err(StarryError::BadAddress);
        }
        if pde & HUGE != 0 {
            return Ok((pde & ADDR_MASK & !0x1f_ffff) + (gva32 & 0x1f_ffff));
        }
        let pt_base = pde & ADDR_MASK;
        let pt_idx = (gva32 >> 12) & 0x1ff;
        mem.read_guest_bytes(pt_base + pt_idx * 8, &mut buf)?;
        let pte = u64::from_le_bytes(buf);
        if pte & PRESENT == 0 {
            return Err(StarryError::BadAddress);
        }
        return Ok((pte & ADDR_MASK) + (gva32 & 0xfff));
    }

    // Legacy 32-bit paging
    let pd_base = sregs.cr3 & 0xffff_f000;
    let pd_idx = (gva32 >> 22) & 0x3ff;
    let mut buf4 = [0u8; 4];
    mem.read_guest_bytes(pd_base + pd_idx * 4, &mut buf4)?;
    let pde = u32::from_le_bytes(buf4) as u64;
    if pde & PRESENT == 0 {
        return Err(StarryError::BadAddress);
    }
    if pde & HUGE != 0 {
        return Ok((pde & 0xffc0_0000) + (gva32 & 0x3f_ffff));
    }
    let pt_base = pde & 0xffff_f000;
    let pt_idx = (gva32 >> 12) & 0x3ff;
    mem.read_guest_bytes(pt_base + pt_idx * 4, &mut buf4)?;
    let pte = u32::from_le_bytes(buf4) as u64;
    if pte & PRESENT == 0 {
        return Err(StarryError::BadAddress);
    }
    Ok((pte & 0xffff_f000) + (gva32 & 0xfff))
}

fn read_guest_linear_bytes(
    mem: &KvmMemorySpace,
    sregs: &KvmSregs,
    gva: u64,
    dst: &mut [u8],
) -> StarryResult<()> {
    let mut pos = 0usize;
    while pos < dst.len() {
        let cur_gva = gva.wrapping_add(pos as u64);
        let gpa = translate_guest_linear(mem, sregs, cur_gva)?;
        let page_off = (cur_gva as usize) & 0xfff;
        let chunk = (dst.len() - pos).min(0x1000 - page_off);
        mem.read_guest_bytes(gpa, &mut dst[pos..pos + chunk])?;
        pos += chunk;
    }
    Ok(())
}

pub(super) fn write_guest_linear_bytes(
    mem: &KvmMemorySpace,
    sregs: &KvmSregs,
    gva: u64,
    src: &[u8],
) -> StarryResult<()> {
    let mut pos = 0usize;
    while pos < src.len() {
        let cur_gva = gva.wrapping_add(pos as u64);
        let gpa = translate_guest_linear(mem, sregs, cur_gva)?;
        let page_off = (cur_gva as usize) & 0xfff;
        let chunk = (src.len() - pos).min(0x1000 - page_off);
        mem.write_guest_bytes(gpa, &src[pos..pos + chunk])?;
        pos += chunk;
    }
    Ok(())
}

pub(super) fn read_guest_linear_into(
    mem: &KvmMemorySpace,
    sregs: &KvmSregs,
    gva: u64,
    dst: &mut [u8],
) -> StarryResult<()> {
    read_guest_linear_bytes(mem, sregs, gva, dst)
}

fn access_width(
    default_is_16: bool,
    op_override: bool,
    rex_w: bool,
    is_byte: bool,
) -> X86AccessWidth {
    if is_byte {
        return X86AccessWidth::Byte;
    }
    if rex_w {
        return X86AccessWidth::Qword;
    }
    if default_is_16 ^ op_override {
        X86AccessWidth::Word
    } else {
        X86AccessWidth::Dword
    }
}

fn modrm_skip(insn: &[u8], pos: &mut usize, modrm: u8, addr16: bool) -> Option<()> {
    let mode = modrm >> 6;
    let rm = modrm & 7;
    if mode == 3 {
        return None;
    }
    if addr16 {
        let disp = match mode {
            0 if rm == 6 => 2,
            0 => 0,
            1 => 1,
            2 => 2,
            _ => return None,
        };
        *pos += disp;
        return (*pos <= insn.len()).then_some(());
    }
    let mut has_disp32 = false;
    if rm == 4 {
        let sib = *insn.get(*pos)?;
        *pos += 1;
        if mode == 0 && (sib & 7) == 5 {
            has_disp32 = true;
        }
    } else if mode == 0 && rm == 5 {
        has_disp32 = true;
    }
    let disp = match mode {
        0 => {
            if has_disp32 {
                4
            } else {
                0
            }
        }
        1 => 1,
        2 => 4,
        _ => return None,
    };
    *pos += disp;
    (*pos <= insn.len()).then_some(())
}

pub(super) fn decode_mmio_instruction(
    mem: &KvmMemorySpace,
    regs: &KvmRegs,
    sregs: &KvmSregs,
    is_write: bool,
) -> Option<DecodedMmio> {
    let mode = execution_mode_from_sregs(sregs);
    let cs_base = match mode {
        ExecutionMode::Mode64 => 0,
        _ => sregs.cs.base,
    };
    let start_gva = cs_base.wrapping_add(regs.rip);
    let mut insn = [0u8; 15];
    let mut fetched = 0usize;
    for b in &mut insn {
        if read_guest_linear_bytes(
            mem,
            sregs,
            start_gva.wrapping_add(fetched as u64),
            core::slice::from_mut(b),
        )
        .is_err()
        {
            break;
        }
        fetched += 1;
    }
    let insn = &insn[..fetched];
    decode_mmio_bytes(insn, regs, sregs, is_write)
}

fn decode_mmio_bytes(
    insn: &[u8],
    regs: &KvmRegs,
    sregs: &KvmSregs,
    is_write: bool,
) -> Option<DecodedMmio> {
    if insn.is_empty() {
        return None;
    }
    let mode = execution_mode_from_sregs(sregs);

    let default_is_16 = match mode {
        ExecutionMode::Real => true,
        ExecutionMode::Protected | ExecutionMode::Compatibility => sregs.cs.db == 0,
        ExecutionMode::Mode64 => false,
    };

    let mut pos = 0usize;
    let mut op_override = false;
    let mut addr_override = false;
    let mut rep = false;
    let mut rex = 0u8;

    while pos < insn.len() {
        let b = insn[pos];
        match b {
            0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0xf0 => {
                rex = 0;
                pos += 1;
            }
            0xf2 | 0xf3 => {
                rep = true;
                rex = 0;
                pos += 1;
            }
            0x66 => {
                op_override = true;
                rex = 0;
                pos += 1;
            }
            0x67 => {
                addr_override = true;
                rex = 0;
                pos += 1;
            }
            0x40..=0x4f if mode == ExecutionMode::Mode64 => {
                rex = b;
                pos += 1;
            }
            _ => break,
        }
    }

    let addr16 = default_is_16 ^ addr_override && mode != ExecutionMode::Mode64;
    let rex_w = (rex & 0x8) != 0;
    let op = *insn.get(pos)?;
    pos += 1;

    if op == 0x0f {
        let op2 = *insn.get(pos)?;
        pos += 1;
        let modrm = *insn.get(pos)?;
        pos += 1;
        modrm_skip(insn, &mut pos, modrm, addr16)?;
        let reg = ((modrm >> 3) & 7) | ((rex & 4) << 1);
        let dst_width = access_width(default_is_16, op_override, rex_w, false);
        let _ = rep;
        return match (is_write, op2) {
            (false, 0xb6) => Some(DecodedMmio::Read {
                width: X86AccessWidth::Byte,
                target: MmioWriteTarget::Gpr {
                    reg,
                    width: dst_width,
                    signed_ext: false,
                },
                insn_len: pos as u8,
                string_step: None,
            }),
            (false, 0xb7) => Some(DecodedMmio::Read {
                width: X86AccessWidth::Word,
                target: MmioWriteTarget::Gpr {
                    reg,
                    width: dst_width,
                    signed_ext: false,
                },
                insn_len: pos as u8,
                string_step: None,
            }),
            (false, 0xbe) => Some(DecodedMmio::Read {
                width: X86AccessWidth::Byte,
                target: MmioWriteTarget::Gpr {
                    reg,
                    width: dst_width,
                    signed_ext: true,
                },
                insn_len: pos as u8,
                string_step: None,
            }),
            (false, 0xbf) => Some(DecodedMmio::Read {
                width: X86AccessWidth::Word,
                target: MmioWriteTarget::Gpr {
                    reg,
                    width: dst_width,
                    signed_ext: true,
                },
                insn_len: pos as u8,
                string_step: None,
            }),
            _ => None,
        };
    }

    match (is_write, op) {
        (true, 0x88 | 0x89) => {
            let is_byte = op == 0x88;
            let width = access_width(default_is_16, op_override, rex_w, is_byte);
            let modrm = *insn.get(pos)?;
            pos += 1;
            modrm_skip(insn, &mut pos, modrm, addr16)?;
            let data = if is_byte {
                let br = guest_byte_reg((modrm >> 3) & 7, rex);
                let g = read_gpr(regs, br.gpr);
                if br.high { (g >> 8) & 0xff } else { g & 0xff }
            } else {
                let reg = ((modrm >> 3) & 7) | ((rex & 4) << 1);
                let mask = match width {
                    X86AccessWidth::Byte => 0xff,
                    X86AccessWidth::Word => 0xffff,
                    X86AccessWidth::Dword => 0xffff_ffff,
                    X86AccessWidth::Qword => u64::MAX,
                };
                read_gpr(regs, reg) & mask
            };
            Some(DecodedMmio::Write {
                width,
                data,
                insn_len: pos as u8,
                string_step: None,
            })
        }
        (false, 0x8a | 0x8b) => {
            let is_byte = op == 0x8a;
            let width = access_width(default_is_16, op_override, rex_w, is_byte);
            let modrm = *insn.get(pos)?;
            pos += 1;
            modrm_skip(insn, &mut pos, modrm, addr16)?;
            let target = if is_byte {
                MmioWriteTarget::ByteReg {
                    byte_reg: guest_byte_reg((modrm >> 3) & 7, rex),
                }
            } else {
                MmioWriteTarget::Gpr {
                    reg: ((modrm >> 3) & 7) | ((rex & 4) << 1),
                    width,
                    signed_ext: false,
                }
            };
            Some(DecodedMmio::Read {
                width,
                target,
                insn_len: pos as u8,
                string_step: None,
            })
        }
        (false, 0x63) if mode == ExecutionMode::Mode64 => {
            let modrm = *insn.get(pos)?;
            pos += 1;
            modrm_skip(insn, &mut pos, modrm, addr16)?;
            let reg = ((modrm >> 3) & 7) | ((rex & 4) << 1);
            Some(DecodedMmio::Read {
                width: X86AccessWidth::Dword,
                target: MmioWriteTarget::Gpr {
                    reg,
                    width: if rex_w {
                        X86AccessWidth::Qword
                    } else {
                        X86AccessWidth::Dword
                    },
                    signed_ext: true,
                },
                insn_len: pos as u8,
                string_step: None,
            })
        }
        (true, 0xc6 | 0xc7) => {
            let is_byte = op == 0xc6;
            let width = access_width(default_is_16, op_override, rex_w, is_byte);
            let modrm = *insn.get(pos)?;
            pos += 1;
            if ((modrm >> 3) & 7) != 0 {
                return None;
            }
            modrm_skip(insn, &mut pos, modrm, addr16)?;
            let imm_len = match width {
                X86AccessWidth::Byte => 1,
                X86AccessWidth::Word => 2,
                X86AccessWidth::Dword | X86AccessWidth::Qword => 4,
            };
            if pos + imm_len > insn.len() {
                return None;
            }
            let mut val = 0u64;
            for i in 0..imm_len {
                val |= u64::from(insn[pos + i]) << (i * 8);
            }
            if matches!(width, X86AccessWidth::Qword) {
                val = (val as u32 as i32 as i64) as u64;
            }
            pos += imm_len;
            Some(DecodedMmio::Write {
                width,
                data: val,
                insn_len: pos as u8,
                string_step: None,
            })
        }
        (false, 0xa0 | 0xa1) => {
            let is_byte = op == 0xa0;
            let width = access_width(default_is_16, op_override, rex_w, is_byte);
            let disp_len = if addr16 {
                2
            } else if mode == ExecutionMode::Mode64 && !addr_override {
                8
            } else {
                4
            };
            pos += disp_len;
            if pos > insn.len() {
                return None;
            }
            let target = if is_byte {
                MmioWriteTarget::ByteReg {
                    byte_reg: ByteReg {
                        gpr: 0,
                        high: false,
                    },
                }
            } else {
                MmioWriteTarget::Gpr {
                    reg: 0,
                    width,
                    signed_ext: false,
                }
            };
            Some(DecodedMmio::Read {
                width,
                target,
                insn_len: pos as u8,
                string_step: None,
            })
        }
        (true, 0xa2 | 0xa3) => {
            let is_byte = op == 0xa2;
            let width = access_width(default_is_16, op_override, rex_w, is_byte);
            let disp_len = if addr16 {
                2
            } else if mode == ExecutionMode::Mode64 && !addr_override {
                8
            } else {
                4
            };
            pos += disp_len;
            if pos > insn.len() {
                return None;
            }
            let mask = match width {
                X86AccessWidth::Byte => 0xff,
                X86AccessWidth::Word => 0xffff,
                X86AccessWidth::Dword => 0xffff_ffff,
                X86AccessWidth::Qword => u64::MAX,
            };
            Some(DecodedMmio::Write {
                width,
                data: regs.rax & mask,
                insn_len: pos as u8,
                string_step: None,
            })
        }
        (true, 0xaa | 0xab) => {
            let width = access_width(default_is_16, op_override, rex_w, op == 0xaa);
            let step_bytes = match width {
                X86AccessWidth::Byte => 1isize,
                X86AccessWidth::Word => 2,
                X86AccessWidth::Dword => 4,
                X86AccessWidth::Qword => 8,
            };
            let delta = if (regs.rflags & (1 << 10)) != 0 {
                -step_bytes
            } else {
                step_bytes
            };
            let mask = match width {
                X86AccessWidth::Byte => 0xff,
                X86AccessWidth::Word => 0xffff,
                X86AccessWidth::Dword => 0xffff_ffff,
                X86AccessWidth::Qword => u64::MAX,
            };
            let insn_len = if rep && regs.rcx > 1 { 0 } else { pos as u8 };
            Some(DecodedMmio::Write {
                width,
                data: regs.rax & mask,
                insn_len,
                string_step: Some(StringMmioStep {
                    use_rdi: true,
                    delta,
                    decrement_rcx: rep,
                }),
            })
        }
        (false, 0xac | 0xad) => {
            let is_byte = op == 0xac;
            let width = access_width(default_is_16, op_override, rex_w, is_byte);
            let step_bytes = match width {
                X86AccessWidth::Byte => 1isize,
                X86AccessWidth::Word => 2,
                X86AccessWidth::Dword => 4,
                X86AccessWidth::Qword => 8,
            };
            let delta = if (regs.rflags & (1 << 10)) != 0 {
                -step_bytes
            } else {
                step_bytes
            };
            let target = if is_byte {
                MmioWriteTarget::ByteReg {
                    byte_reg: ByteReg {
                        gpr: 0,
                        high: false,
                    },
                }
            } else {
                MmioWriteTarget::Gpr {
                    reg: 0,
                    width,
                    signed_ext: false,
                }
            };
            let insn_len = if rep && regs.rcx > 1 { 0 } else { pos as u8 };
            Some(DecodedMmio::Read {
                width,
                target,
                insn_len,
                string_step: Some(StringMmioStep {
                    use_rdi: false,
                    delta,
                    decrement_rcx: rep,
                }),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use ax_cpu::virtualization::ExecutionMode;
    use x86_vlapic::X86AccessWidth;

    use super::{
        DecodedMmio, KvmRegs, KvmSregs, MmioWriteTarget, StringMmioStep, apply_string_mmio_step,
        decode_mmio_bytes, execution_mode_from_sregs, read_gpr, write_gpr,
    };

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn gpr_read_write_and_string_step_roundtrip() {
        let mut regs = KvmRegs::default();
        write_gpr(&mut regs, 0, 0x1234);
        write_gpr(&mut regs, 7, 0x5678);
        write_gpr(&mut regs, 15, 0x9abc);
        assert_eq!(read_gpr(&regs, 0), 0x1234);
        assert_eq!(read_gpr(&regs, 7), 0x5678);
        assert_eq!(read_gpr(&regs, 15), 0x9abc);

        regs.rdi = 0x1000;
        regs.rcx = 3;
        apply_string_mmio_step(
            &mut regs,
            StringMmioStep {
                use_rdi: true,
                delta: 4,
                decrement_rcx: true,
            },
        );
        assert_eq!(regs.rdi, 0x1004);
        assert_eq!(regs.rcx, 2);
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn execution_mode_tracks_cr0_and_efer() {
        let mut sregs = KvmSregs::default();
        assert_eq!(execution_mode_from_sregs(&sregs), ExecutionMode::Real);
        sregs.cr0 = 1;
        assert_eq!(execution_mode_from_sregs(&sregs), ExecutionMode::Protected);
        sregs.cr0 = (1 << 31) | 1;
        sregs.efer = (1 << 8) | (1 << 10);
        sregs.cs.l = 1;
        assert_eq!(execution_mode_from_sregs(&sregs), ExecutionMode::Mode64);
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn decode_mmio_mov_read_write_and_stosb() {
        let mut sregs = KvmSregs::default();
        sregs.cr0 = (1 << 31) | 1;
        sregs.efer = (1 << 8) | (1 << 10);
        sregs.cs.l = 1;

        let mut regs = KvmRegs::default();
        regs.rcx = 0xdead_beef;
        // mov dword ptr [rax], ecx (89 08)
        let write_decoded = decode_mmio_bytes(&[0x89, 0x08], &regs, &sregs, true);
        assert!(matches!(
            write_decoded,
            Some(DecodedMmio::Write {
                width: X86AccessWidth::Dword,
                data: 0xdead_beef,
                insn_len: 2,
                string_step: None,
            })
        ));

        // mov eax, dword ptr [rbx] (8b 03)
        let read_decoded = decode_mmio_bytes(&[0x8b, 0x03], &regs, &sregs, false);
        assert!(matches!(
            read_decoded,
            Some(DecodedMmio::Read {
                width: X86AccessWidth::Dword,
                target: MmioWriteTarget::Gpr { reg: 0, .. },
                insn_len: 2,
                string_step: None,
            })
        ));

        // stosb (aa) with al = 0x5a, DF = 0
        regs.rax = 0x5a;
        regs.rflags = 0x2;
        let stos_decoded = decode_mmio_bytes(&[0xaa], &regs, &sregs, true);
        assert!(matches!(
            stos_decoded,
            Some(DecodedMmio::Write {
                width: X86AccessWidth::Byte,
                data: 0x5a,
                insn_len: 1,
                string_step: Some(StringMmioStep {
                    use_rdi: true,
                    delta: 1,
                    decrement_rcx: false,
                }),
            })
        ));
    }
}
