//! Guest virtual-to-physical page-table translation and pure-Rust `x86` MMIO
//! instruction decoding for nested page faults (`NPF` / `EPT Violation`).

use super::memory::KvmMemorySlots;

const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const CR4_PSE: u64 = 1 << 4;
const EFER_LMA: u64 = 1 << 10;

const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_USER: u64 = 1 << 2;
const PTE_PS: u64 = 1 << 7;

/// Result of translating a guest linear address through guest paging structures.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GuestTranslation {
    pub(crate) gpa: u64,
    pub(crate) writable: bool,
    pub(crate) usermode: bool,
}

/// Snapshot of guest paging control registers needed to walk guest page tables.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GuestPagingState {
    pub(crate) cr0: u64,
    pub(crate) cr3: u64,
    pub(crate) cr4: u64,
    pub(crate) efer: u64,
    pub(crate) cs_l: bool,
    pub(crate) cs_db: bool,
    pub(crate) cs_base: u64,
    pub(crate) ss_base: u64,
    pub(crate) ds_base: u64,
    pub(crate) es_base: u64,
    pub(crate) fs_base: u64,
    pub(crate) gs_base: u64,
}

/// Translates a guest linear address `gva` to a guest physical address using `memory`.
pub(crate) fn translate_gva_to_gpa(
    memory: &KvmMemorySlots,
    paging: &GuestPagingState,
    gva: u64,
) -> Option<GuestTranslation> {
    if paging.cr0 & CR0_PG == 0 {
        return Some(GuestTranslation {
            gpa: gva & 0xffff_ffff,
            writable: true,
            usermode: true,
        });
    }

    if paging.efer & EFER_LMA != 0 {
        walk_long_mode(memory, paging.cr3, gva)
    } else if paging.cr4 & CR4_PAE != 0 {
        walk_pae_32(memory, paging.cr3, gva)
    } else {
        walk_legacy_32(memory, paging.cr3, paging.cr4 & CR4_PSE != 0, gva)
    }
}

fn read_u64_gpa(memory: &KvmMemorySlots, gpa: u64) -> Option<u64> {
    let mut buf = [0u8; 8];
    memory
        .read_gpa(gpa, &mut buf)
        .then(|| u64::from_le_bytes(buf))
}

fn read_u32_gpa(memory: &KvmMemorySlots, gpa: u64) -> Option<u32> {
    let mut buf = [0u8; 4];
    memory
        .read_gpa(gpa, &mut buf)
        .then(|| u32::from_le_bytes(buf))
}

fn walk_long_mode(memory: &KvmMemorySlots, cr3: u64, gva: u64) -> Option<GuestTranslation> {
    const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
    let mut table = cr3 & ADDR_MASK;
    let mut writable = true;
    let mut usermode = true;

    for level in (0..4).rev() {
        let shift = 12 + level * 9;
        let idx = (gva >> shift) & 0x1ff;
        let pte = read_u64_gpa(memory, table + idx * 8)?;
        if pte & PTE_PRESENT == 0 {
            return None;
        }
        writable &= pte & PTE_WRITABLE != 0;
        usermode &= pte & PTE_USER != 0;
        if level == 0 || (level <= 2 && pte & PTE_PS != 0) {
            let page_mask = (1u64 << shift) - 1;
            let base = pte & ADDR_MASK & !page_mask;
            return Some(GuestTranslation {
                gpa: base | (gva & page_mask),
                writable,
                usermode,
            });
        }
        table = pte & ADDR_MASK;
    }
    None
}

fn walk_pae_32(memory: &KvmMemorySlots, cr3: u64, gva: u64) -> Option<GuestTranslation> {
    const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
    let gva32 = gva & 0xffff_ffff;
    let pdpt_base = cr3 & 0xffff_ffe0;
    let pdpte = read_u64_gpa(memory, pdpt_base + ((gva32 >> 30) & 0x3) * 8)?;
    if pdpte & PTE_PRESENT == 0 {
        return None;
    }
    let pde = read_u64_gpa(memory, (pdpte & ADDR_MASK) + ((gva32 >> 21) & 0x1ff) * 8)?;
    if pde & PTE_PRESENT == 0 {
        return None;
    }
    let mut writable = pde & PTE_WRITABLE != 0;
    let mut usermode = pde & PTE_USER != 0;
    if pde & PTE_PS != 0 {
        let mask = (1u64 << 21) - 1;
        return Some(GuestTranslation {
            gpa: (pde & ADDR_MASK & !mask) | (gva32 & mask),
            writable,
            usermode,
        });
    }
    let pte = read_u64_gpa(memory, (pde & ADDR_MASK) + ((gva32 >> 12) & 0x1ff) * 8)?;
    if pte & PTE_PRESENT == 0 {
        return None;
    }
    writable &= pte & PTE_WRITABLE != 0;
    usermode &= pte & PTE_USER != 0;
    Some(GuestTranslation {
        gpa: (pte & ADDR_MASK) | (gva32 & 0xfff),
        writable,
        usermode,
    })
}

fn walk_legacy_32(
    memory: &KvmMemorySlots,
    cr3: u64,
    pse: bool,
    gva: u64,
) -> Option<GuestTranslation> {
    let gva32 = gva & 0xffff_ffff;
    let pd_base = cr3 & 0xffff_f000;
    let pde = u64::from(read_u32_gpa(memory, pd_base + ((gva32 >> 22) & 0x3ff) * 4)?);
    if pde & PTE_PRESENT == 0 {
        return None;
    }
    let mut writable = pde & PTE_WRITABLE != 0;
    let mut usermode = pde & PTE_USER != 0;
    if pse && pde & PTE_PS != 0 {
        let high = ((pde >> 13) & 0xff) << 32;
        let low = pde & 0xffc0_0000;
        return Some(GuestTranslation {
            gpa: high | low | (gva32 & 0x003f_ffff),
            writable,
            usermode,
        });
    }
    let pte = u64::from(read_u32_gpa(
        memory,
        (pde & 0xffff_f000) + ((gva32 >> 12) & 0x3ff) * 4,
    )?);
    if pte & PTE_PRESENT == 0 {
        return None;
    }
    writable &= pte & PTE_WRITABLE != 0;
    usermode &= pte & PTE_USER != 0;
    Some(GuestTranslation {
        gpa: (pte & 0xffff_f000) | (gva32 & 0xfff),
        writable,
        usermode,
    })
}

/// Fetches up to 15 guest instruction bytes starting at `cs_base + rip`
/// (with `cs_base` forced to `0` in 64-bit long mode per AMD64 architecture).
pub(crate) fn fetch_instruction_bytes(
    memory: &KvmMemorySlots,
    paging: &GuestPagingState,
    rip: u64,
    out: &mut [u8; 15],
) -> usize {
    let mode64 = (paging.efer & EFER_LMA != 0) && paging.cs_l;
    let cs_base = if mode64 { 0 } else { paging.cs_base };
    let linear_start = cs_base.wrapping_add(rip);
    let mut fetched = 0usize;
    while fetched < 15 {
        let cur_gva = linear_start.wrapping_add(fetched as u64);
        let Some(trans) = translate_gva_to_gpa(memory, paging, cur_gva) else {
            break;
        };
        let page_rem = 4096 - ((trans.gpa as usize) & 0xfff);
        let chunk = page_rem.min(15 - fetched);
        if !memory.read_gpa(trans.gpa, &mut out[fetched..fetched + chunk]) {
            break;
        }
        fetched += chunk;
    }
    fetched
}

/// Binary integer ALU operations supported on MMIO operands.
#[derive(Clone, Copy, Debug)]
pub(crate) enum MmioBinaryAluKind {
    Add,
    Or,
    And,
    Sub,
    Xor,
}

/// Bit-modify operations (`BTS`, `BTR`, `BTC`) on MMIO operands.
#[derive(Clone, Copy, Debug)]
pub(crate) enum MmioBitOpKind {
    Bts,
    Btr,
    Btc,
}

/// Read-modify-write operation executed across an MMIO read + MMIO write pair.
#[derive(Clone, Copy, Debug)]
pub(crate) enum MmioRmwOp {
    Alu { kind: MmioBinaryAluKind, rhs: u64 },
    Bit { kind: MmioBitOpKind, bit: u8 },
    Not,
    Inc,
    Dec,
    Xchg { reg: u8, high_byte: bool, val: u64 },
}

/// ALU comparison/flag-only action performed after an MMIO read completes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum MmioAluOp {
    Cmp { imm: u64 },
    CmpRev { lhs: u64 },
    Test { rhs: u64 },
    Bt { bit: u8 },
}

/// Destination action to apply once an MMIO read value (`1, 2, 4, 8` bytes) returns.
#[derive(Clone, Copy, Debug)]
pub(crate) enum MmioReadCompletion {
    /// Store into architectural GPR `reg` (`0..16`, `0=RAX, 4=RSP, ...`).
    Gpr {
        reg: u8,
        src_len: u8,
        dst_len: u8,
        sign_extend: bool,
        high_byte: bool,
    },
    /// Compute `reg = reg <op> mmio_val` and update `RFLAGS` (`ADD`/`OR`/`AND`/`SUB`/`XOR reg, [mmio]`).
    AluToGpr {
        reg: u8,
        high_byte: bool,
        len: u8,
        kind: MmioBinaryAluKind,
    },
    /// Write read datum into guest RAM at `dst_gpa` (`MOVS` from MMIO to RAM) and advance string regs.
    MovsToRam {
        dst_gpa: u64,
        len: u8,
        step: i64,
        rep: bool,
    },
    /// Update guest `RFLAGS` without modifying a destination GPR (`CMP` / `TEST` / `BT` on MMIO).
    AluFlags { len: u8, op: MmioAluOp },
}

/// Decoded MMIO instruction ready for in-kernel irqchip handling or `KVM_EXIT_MMIO`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DecodedMmio {
    Read {
        len: u8,
        insn_len: u8,
        completion: MmioReadCompletion,
    },
    Write {
        len: u8,
        data: u64,
        insn_len: u8,
        /// Optional string-instruction (`MOVS`/`STOS`) post-write register advance.
        string_advance: Option<StringAdvance>,
    },
    Rmw {
        len: u8,
        insn_len: u8,
        op: MmioRmwOp,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StringAdvance {
    pub(crate) advance_rsi: bool,
    pub(crate) advance_rdi: bool,
    pub(crate) step: i64,
    pub(crate) rep: bool,
}

/// Ordered 16-entry GPR array `[rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, r8..r15]`
/// matching x86 ModR/M architectural register numbering!
pub(crate) type ArchGprs = [u64; 16];

/// Decodes a faulting guest MMIO instruction at `bytes[..valid_len]`.
pub(crate) fn decode_mmio_instruction(
    bytes: &[u8],
    paging: &GuestPagingState,
    memory: &KvmMemorySlots,
    gprs: &ArchGprs,
    rflags: u64,
) -> Option<DecodedMmio> {
    let mode64 = (paging.efer & EFER_LMA != 0) && paging.cs_l;
    let default_op32 = mode64 || paging.cs_db;
    let mut idx = 0usize;
    let mut op_size_override = false;
    let mut addr_size_override = false;
    let mut rep = false;
    let mut rex: u8 = 0;
    let mut seg_override: Option<u8> = None;

    while idx < bytes.len() {
        let b = bytes[idx];
        match b {
            0x66 => {
                op_size_override = true;
                rex = 0;
                idx += 1;
            }
            0x67 => {
                addr_size_override = true;
                rex = 0;
                idx += 1;
            }
            0xf0 => {
                rex = 0;
                idx += 1;
            }
            0xf2 | 0xf3 => {
                rep = true;
                rex = 0;
                idx += 1;
            }
            0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 => {
                seg_override = Some(b);
                rex = 0;
                idx += 1;
            }
            0x40..=0x4f if mode64 => {
                rex = b;
                idx += 1;
            }
            _ => break,
        }
    }

    let opcode = *bytes.get(idx)?;
    idx += 1;

    let rex_w = (rex & 0x08) != 0;
    let rex_r = (rex & 0x04) != 0;
    let op_bytes: u8 = if rex_w {
        8
    } else if op_size_override {
        if default_op32 { 2 } else { 4 }
    } else if default_op32 {
        4
    } else {
        2
    };
    let addr_bytes: u8 = if mode64 {
        if addr_size_override { 4 } else { 8 }
    } else if addr_size_override {
        if paging.cs_db { 2 } else { 4 }
    } else if paging.cs_db {
        4
    } else {
        2
    };

    let df_sign: i64 = if rflags & (1 << 10) != 0 { -1 } else { 1 };

    match opcode {
        // RMW ALU `op r/m, reg`: ADD (0x00/0x01), OR (0x08/0x09), AND (0x20/0x21),
        // SUB (0x28/0x29), XOR (0x30/0x31)
        0x00 | 0x01 | 0x08 | 0x09 | 0x20 | 0x21 | 0x28 | 0x29 | 0x30 | 0x31 => {
            let is_byte = (opcode & 1) == 0;
            let len = if is_byte { 1 } else { op_bytes };
            let kind = match opcode & !1 {
                0x00 => MmioBinaryAluKind::Add,
                0x08 => MmioBinaryAluKind::Or,
                0x20 => MmioBinaryAluKind::And,
                0x28 => MmioBinaryAluKind::Sub,
                _ => MmioBinaryAluKind::Xor,
            };
            let (reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            let rhs = read_reg_operand(gprs, reg_field, rex, rex_r, len);
            Some(DecodedMmio::Rmw {
                len,
                insn_len: after_modrm as u8,
                op: MmioRmwOp::Alu { kind, rhs },
            })
        }
        // Read ALU `op reg, r/m`: ADD (0x02/0x03), OR (0x0a/0x0b), AND (0x22/0x23),
        // SUB (0x2a/0x2b), XOR (0x32/0x33), CMP (0x3a/0x3b)
        0x02 | 0x03 | 0x0a | 0x0b | 0x22 | 0x23 | 0x2a | 0x2b | 0x32 | 0x33 | 0x3a | 0x3b => {
            let is_byte = (opcode & 1) == 0;
            let len = if is_byte { 1 } else { op_bytes };
            let (reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            if (opcode & !1) == 0x3a {
                let lhs = read_reg_operand(gprs, reg_field, rex, rex_r, len);
                return Some(DecodedMmio::Read {
                    len,
                    insn_len: after_modrm as u8,
                    completion: MmioReadCompletion::AluFlags {
                        len,
                        op: MmioAluOp::CmpRev { lhs },
                    },
                });
            }
            let kind = match opcode & !1 {
                0x02 => MmioBinaryAluKind::Add,
                0x0a => MmioBinaryAluKind::Or,
                0x22 => MmioBinaryAluKind::And,
                0x2a => MmioBinaryAluKind::Sub,
                _ => MmioBinaryAluKind::Xor,
            };
            let (reg, high_byte) = decode_reg_target(reg_field, rex, rex_r, is_byte);
            Some(DecodedMmio::Read {
                len,
                insn_len: after_modrm as u8,
                completion: MmioReadCompletion::AluToGpr {
                    reg,
                    high_byte,
                    len,
                    kind,
                },
            })
        }
        // XCHG r/m, r (0x86 / 0x87)
        0x86 | 0x87 => {
            let is_byte = opcode == 0x86;
            let len = if is_byte { 1 } else { op_bytes };
            let (reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            let val = read_reg_operand(gprs, reg_field, rex, rex_r, len);
            let (reg, high_byte) = decode_reg_target(reg_field, rex, rex_r, is_byte);
            Some(DecodedMmio::Rmw {
                len,
                insn_len: after_modrm as u8,
                op: MmioRmwOp::Xchg {
                    reg,
                    high_byte,
                    val,
                },
            })
        }
        // MOV r/m8, r8 (0x88) | MOV r/m, r16/32/64 (0x89)
        0x88 | 0x89 => {
            let is_byte = opcode == 0x88;
            let len = if is_byte { 1 } else { op_bytes };
            let (reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            let val = read_reg_operand(gprs, reg_field, rex, rex_r, len);
            Some(DecodedMmio::Write {
                len,
                data: val,
                insn_len: after_modrm as u8,
                string_advance: None,
            })
        }
        // MOV r8, r/m8 (0x8a) | MOV r16/32/64, r/m (0x8b)
        0x8a | 0x8b => {
            let is_byte = opcode == 0x8a;
            let len = if is_byte { 1 } else { op_bytes };
            let (reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            let (reg, high_byte) = decode_reg_target(reg_field, rex, rex_r, is_byte);
            Some(DecodedMmio::Read {
                len,
                insn_len: after_modrm as u8,
                completion: MmioReadCompletion::Gpr {
                    reg,
                    src_len: len,
                    dst_len: len,
                    sign_extend: false,
                    high_byte,
                },
            })
        }
        // MOV r/m8, imm8 (0xc6 /0) | MOV r/m16/32/64, imm16/32 (0xc7 /0)
        0xc6 | 0xc7 => {
            let is_byte = opcode == 0xc6;
            let len = if is_byte { 1 } else { op_bytes };
            let imm_len = if is_byte { 1 } else { len.min(4) } as usize;
            let (_reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            let imm = read_imm(bytes, after_modrm, imm_len, len == 8)?;
            Some(DecodedMmio::Write {
                len,
                data: imm,
                insn_len: (after_modrm + imm_len) as u8,
                string_advance: None,
            })
        }
        // MOV AL/AX/EAX/RAX, moffs (0xa0 / 0xa1)
        0xa0 | 0xa1 => {
            let is_byte = opcode == 0xa0;
            let len = if is_byte { 1 } else { op_bytes };
            let insn_len = idx + (addr_bytes as usize);
            if insn_len > bytes.len() {
                return None;
            }
            Some(DecodedMmio::Read {
                len,
                insn_len: insn_len as u8,
                completion: MmioReadCompletion::Gpr {
                    reg: 0,
                    src_len: len,
                    dst_len: len,
                    sign_extend: false,
                    high_byte: false,
                },
            })
        }
        // MOV moffs, AL/AX/EAX/RAX (0xa2 / 0xa3)
        0xa2 | 0xa3 => {
            let is_byte = opcode == 0xa2;
            let len = if is_byte { 1 } else { op_bytes };
            let insn_len = idx + (addr_bytes as usize);
            if insn_len > bytes.len() {
                return None;
            }
            let val = read_reg_operand(gprs, 0, rex, false, len);
            Some(DecodedMmio::Write {
                len,
                data: val,
                insn_len: insn_len as u8,
                string_advance: None,
            })
        }
        // MOVSXD r64, r/m32 (0x63 in 64-bit mode)
        0x63 if mode64 => {
            let (reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            let reg = reg_field | if rex_r { 8 } else { 0 };
            Some(DecodedMmio::Read {
                len: 4,
                insn_len: after_modrm as u8,
                completion: MmioReadCompletion::Gpr {
                    reg,
                    src_len: 4,
                    dst_len: op_bytes.max(4),
                    sign_extend: true,
                    high_byte: false,
                },
            })
        }
        // STOSB (0xaa) | STOSW/D/Q (0xab): write AL/AX/EAX/RAX to ES:[RDI]
        0xaa | 0xab => {
            let len = if opcode == 0xaa { 1 } else { op_bytes };
            if rep && mask_addr(gprs[1], addr_bytes) == 0 {
                return Some(DecodedMmio::Write {
                    len,
                    data: 0,
                    insn_len: idx as u8,
                    string_advance: None,
                });
            }
            let val = read_reg_operand(gprs, 0, rex, false, len);
            Some(DecodedMmio::Write {
                len,
                data: val,
                insn_len: idx as u8,
                string_advance: Some(StringAdvance {
                    advance_rsi: false,
                    advance_rdi: true,
                    step: df_sign * i64::from(len),
                    rep,
                }),
            })
        }
        // MOVSB (0xa4) | MOVSW/D/Q (0xa5): either RAM -> MMIO (write) or MMIO -> RAM (read)
        0xa4 | 0xa5 => {
            let len = if opcode == 0xa4 { 1 } else { op_bytes };
            let step = df_sign * i64::from(len);
            let src_seg = seg_base_for_override(paging, seg_override, paging.ds_base, mode64);
            let src_gva = src_seg.wrapping_add(mask_addr(gprs[6], addr_bytes));
            let dst_gva = (if mode64 { 0 } else { paging.es_base })
                .wrapping_add(mask_addr(gprs[7], addr_bytes));

            // Check if source RSI is normal readable guest RAM (meaning destination RDI is MMIO/readonly pflash).
            if let Some(src_tr) = translate_gva_to_gpa(memory, paging, src_gva) {
                let mut buf = [0u8; 8];
                if memory.read_gpa(src_tr.gpa, &mut buf[..len as usize]) {
                    return Some(DecodedMmio::Write {
                        len,
                        data: u64::from_le_bytes(buf),
                        insn_len: idx as u8,
                        string_advance: Some(StringAdvance {
                            advance_rsi: true,
                            advance_rdi: true,
                            step,
                            rep,
                        }),
                    });
                }
            }
            // Otherwise source RSI is MMIO and destination RDI is guest RAM.
            let dst_tr = translate_gva_to_gpa(memory, paging, dst_gva)?;
            Some(DecodedMmio::Read {
                len,
                insn_len: idx as u8,
                completion: MmioReadCompletion::MovsToRam {
                    dst_gpa: dst_tr.gpa,
                    len,
                    step,
                    rep,
                },
            })
        }
        // Group 1 immediate (0x80..=0x83): ADD(/0), OR(/1), AND(/4), SUB(/5), XOR(/6), CMP(/7)
        0x80..=0x83 => {
            let is_byte = opcode == 0x80 || opcode == 0x82;
            let sign_imm8 = opcode == 0x83;
            let len = if is_byte { 1 } else { op_bytes };
            let imm_len = if is_byte || sign_imm8 {
                1
            } else {
                len.min(4) as usize
            };
            let (reg_op, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            let imm = read_imm(bytes, after_modrm, imm_len, sign_imm8 || len == 8)?;
            let insn_len = (after_modrm + imm_len) as u8;
            match reg_op {
                0 | 1 | 4 | 5 | 6 => {
                    let kind = match reg_op {
                        0 => MmioBinaryAluKind::Add,
                        1 => MmioBinaryAluKind::Or,
                        4 => MmioBinaryAluKind::And,
                        5 => MmioBinaryAluKind::Sub,
                        _ => MmioBinaryAluKind::Xor,
                    };
                    Some(DecodedMmio::Rmw {
                        len,
                        insn_len,
                        op: MmioRmwOp::Alu { kind, rhs: imm },
                    })
                }
                7 => Some(DecodedMmio::Read {
                    len,
                    insn_len,
                    completion: MmioReadCompletion::AluFlags {
                        len,
                        op: MmioAluOp::Cmp { imm },
                    },
                }),
                _ => None,
            }
        }
        // Group 3 (0xf6 / 0xf7): TEST r/m, imm (/0 or /1) | NOT r/m (/2)
        0xf6 | 0xf7 => {
            let is_byte = opcode == 0xf6;
            let len = if is_byte { 1 } else { op_bytes };
            let (reg_op, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            match reg_op {
                0 | 1 => {
                    let imm_len = if is_byte { 1 } else { len.min(4) as usize };
                    let imm = read_imm(bytes, after_modrm, imm_len, len == 8)?;
                    Some(DecodedMmio::Read {
                        len,
                        insn_len: (after_modrm + imm_len) as u8,
                        completion: MmioReadCompletion::AluFlags {
                            len,
                            op: MmioAluOp::Test { rhs: imm },
                        },
                    })
                }
                2 => Some(DecodedMmio::Rmw {
                    len,
                    insn_len: after_modrm as u8,
                    op: MmioRmwOp::Not,
                }),
                _ => None,
            }
        }
        // Group 4/5 (0xfe / 0xff): INC r/m (/0) | DEC r/m (/1)
        0xfe | 0xff => {
            let is_byte = opcode == 0xfe;
            let len = if is_byte { 1 } else { op_bytes };
            let (reg_op, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            match reg_op {
                0 => Some(DecodedMmio::Rmw {
                    len,
                    insn_len: after_modrm as u8,
                    op: MmioRmwOp::Inc,
                }),
                1 => Some(DecodedMmio::Rmw {
                    len,
                    insn_len: after_modrm as u8,
                    op: MmioRmwOp::Dec,
                }),
                _ => None,
            }
        }
        // TEST r/m, reg (0x84 / 0x85) | CMP r/m, reg (0x38 / 0x39)
        0x84 | 0x85 | 0x38 | 0x39 => {
            let is_byte = opcode == 0x84 || opcode == 0x38;
            let len = if is_byte { 1 } else { op_bytes };
            let (reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
            let rhs = read_reg_operand(gprs, reg_field, rex, rex_r, len);
            let op = if opcode == 0x84 || opcode == 0x85 {
                MmioAluOp::Test { rhs }
            } else {
                MmioAluOp::Cmp { imm: rhs }
            };
            Some(DecodedMmio::Read {
                len,
                insn_len: after_modrm as u8,
                completion: MmioReadCompletion::AluFlags { len, op },
            })
        }
        // Two-byte 0x0f opcodes: MOVZX, MOVSX, BT, BTS, BTR, BTC
        0x0f => {
            let op2 = *bytes.get(idx)?;
            idx += 1;
            match op2 {
                0xb6 | 0xb7 | 0xbe | 0xbf => {
                    let src_len: u8 = if op2 == 0xb6 || op2 == 0xbe { 1 } else { 2 };
                    let sign_extend = op2 == 0xbe || op2 == 0xbf;
                    let (reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
                    let reg = reg_field | if rex_r { 8 } else { 0 };
                    Some(DecodedMmio::Read {
                        len: src_len,
                        insn_len: after_modrm as u8,
                        completion: MmioReadCompletion::Gpr {
                            reg,
                            src_len,
                            dst_len: op_bytes,
                            sign_extend,
                            high_byte: false,
                        },
                    })
                }
                0xa3 | 0xab | 0xb3 | 0xbb => {
                    let len = op_bytes;
                    let (reg_field, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
                    let bit_reg = read_reg_operand(gprs, reg_field, rex, rex_r, len);
                    let bit = (bit_reg as u8) & ((len * 8) - 1);
                    if op2 == 0xa3 {
                        Some(DecodedMmio::Read {
                            len,
                            insn_len: after_modrm as u8,
                            completion: MmioReadCompletion::AluFlags {
                                len,
                                op: MmioAluOp::Bt { bit },
                            },
                        })
                    } else {
                        let kind = match op2 {
                            0xab => MmioBitOpKind::Bts,
                            0xb3 => MmioBitOpKind::Btr,
                            _ => MmioBitOpKind::Btc,
                        };
                        Some(DecodedMmio::Rmw {
                            len,
                            insn_len: after_modrm as u8,
                            op: MmioRmwOp::Bit { kind, bit },
                        })
                    }
                }
                0xba => {
                    let len = op_bytes;
                    let (reg_op, after_modrm) = parse_modrm_len(bytes, idx, addr_bytes, rex)?;
                    let imm8 = *bytes.get(after_modrm)?;
                    let bit = imm8 & ((len * 8) - 1);
                    let insn_len = (after_modrm + 1) as u8;
                    match reg_op {
                        4 => Some(DecodedMmio::Read {
                            len,
                            insn_len,
                            completion: MmioReadCompletion::AluFlags {
                                len,
                                op: MmioAluOp::Bt { bit },
                            },
                        }),
                        5..=7 => {
                            let kind = match reg_op {
                                5 => MmioBitOpKind::Bts,
                                6 => MmioBitOpKind::Btr,
                                _ => MmioBitOpKind::Btc,
                            };
                            Some(DecodedMmio::Rmw {
                                len,
                                insn_len,
                                op: MmioRmwOp::Bit { kind, bit },
                            })
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Applies an `MmioReadCompletion` to `gprs`, `rflags`, `rip`, and guest RAM.
pub(crate) fn apply_mmio_read_completion(
    completion: MmioReadCompletion,
    raw_val: u64,
    insn_len: u8,
    gprs: &mut ArchGprs,
    rflags: &mut u64,
    rip: &mut u64,
    memory: &KvmMemorySlots,
) {
    match completion {
        MmioReadCompletion::Gpr {
            reg,
            src_len,
            dst_len,
            sign_extend,
            high_byte,
        } => {
            let masked = mask_val(raw_val, src_len);
            let extended = if sign_extend {
                match src_len {
                    1 => (masked as u8 as i8 as i64) as u64,
                    2 => (masked as u16 as i16 as i64) as u64,
                    4 => (masked as u32 as i32 as i64) as u64,
                    _ => masked,
                }
            } else {
                masked
            };
            let slot = &mut gprs[reg as usize & 0xf];
            write_gpr_slot(slot, extended, dst_len, high_byte);
            *rip = rip.wrapping_add(u64::from(insn_len));
        }
        MmioReadCompletion::AluToGpr {
            reg,
            high_byte,
            len,
            kind,
        } => {
            let slot_val = gprs[reg as usize & 0xf];
            let lhs = if len == 1 && high_byte {
                (slot_val >> 8) & 0xff
            } else {
                mask_val(slot_val, len)
            };
            let rhs = mask_val(raw_val, len);
            let (res, next_flags) = eval_binary_alu(*rflags, lhs, rhs, len, kind);
            write_gpr_slot(&mut gprs[reg as usize & 0xf], res, len, high_byte);
            *rflags = next_flags;
            *rip = rip.wrapping_add(u64::from(insn_len));
        }
        MmioReadCompletion::MovsToRam {
            dst_gpa,
            len,
            step,
            rep,
        } => {
            let bytes = raw_val.to_le_bytes();
            let _ = memory.write_gpa(dst_gpa, &bytes[..len as usize]);
            gprs[6] = gprs[6].wrapping_add(step as u64);
            gprs[7] = gprs[7].wrapping_add(step as u64);
            if rep {
                gprs[1] = gprs[1].wrapping_sub(1);
                if gprs[1] == 0 {
                    *rip = rip.wrapping_add(u64::from(insn_len));
                }
            } else {
                *rip = rip.wrapping_add(u64::from(insn_len));
            }
        }
        MmioReadCompletion::AluFlags { len, op } => {
            let lhs = mask_val(raw_val, len);
            *rflags = update_alu_rflags(*rflags, lhs, len, op);
            *rip = rip.wrapping_add(u64::from(insn_len));
        }
    }
}

/// Applies string register advancement (`RSI`, `RDI`, `RCX`, `RIP`) after an MMIO write.
pub(crate) fn apply_string_write_advance(
    adv: Option<StringAdvance>,
    insn_len: u8,
    gprs: &mut ArchGprs,
    rip: &mut u64,
) {
    let Some(adv) = adv else {
        *rip = rip.wrapping_add(u64::from(insn_len));
        return;
    };
    if adv.advance_rsi {
        gprs[6] = gprs[6].wrapping_add(adv.step as u64);
    }
    if adv.advance_rdi {
        gprs[7] = gprs[7].wrapping_add(adv.step as u64);
    }
    if adv.rep {
        gprs[1] = gprs[1].wrapping_sub(1);
        if gprs[1] == 0 {
            *rip = rip.wrapping_add(u64::from(insn_len));
        }
    } else {
        *rip = rip.wrapping_add(u64::from(insn_len));
    }
}

fn parse_modrm_len(bytes: &[u8], idx: usize, addr_bytes: u8, _rex: u8) -> Option<(u8, usize)> {
    let modrm = *bytes.get(idx)?;
    let mode = modrm >> 6;
    let reg = (modrm >> 3) & 0x7;
    let rm = modrm & 0x7;
    if mode == 0b11 {
        return None;
    }
    let mut cur = idx + 1;
    if addr_bytes == 2 {
        let disp = match mode {
            0 if rm == 0b110 => 2,
            0 => 0,
            1 => 1,
            2 => 2,
            _ => return None,
        };
        cur += disp;
    } else {
        let mut base_is_bp = rm == 0b101;
        if rm == 0b100 {
            let sib = *bytes.get(cur)?;
            cur += 1;
            base_is_bp = (sib & 0x7) == 0b101;
        }
        let disp = match mode {
            0 if base_is_bp => 4,
            0 => 0,
            1 => 1,
            2 => 4,
            _ => return None,
        };
        cur += disp;
    }
    (cur <= bytes.len()).then_some((reg, cur))
}

fn decode_reg_target(reg_field: u8, rex: u8, rex_r: bool, is_byte: bool) -> (u8, bool) {
    if is_byte && rex == 0 && reg_field >= 4 {
        (reg_field - 4, true)
    } else {
        (reg_field | if rex_r { 8 } else { 0 }, false)
    }
}

fn read_reg_operand(gprs: &ArchGprs, reg_field: u8, rex: u8, rex_r: bool, len: u8) -> u64 {
    let (reg, high) = decode_reg_target(reg_field, rex, rex_r, len == 1);
    let raw = gprs[reg as usize & 0xf];
    if len == 1 && high {
        (raw >> 8) & 0xff
    } else {
        mask_val(raw, len)
    }
}

fn read_imm(bytes: &[u8], offset: usize, imm_len: usize, sign_extend_64: bool) -> Option<u64> {
    if offset + imm_len > bytes.len() {
        return None;
    }
    let slice = &bytes[offset..offset + imm_len];
    Some(match imm_len {
        1 => {
            let v = slice[0];
            if sign_extend_64 {
                (v as i8 as i64) as u64
            } else {
                u64::from(v)
            }
        }
        2 => {
            let v = u16::from_le_bytes([slice[0], slice[1]]);
            if sign_extend_64 {
                (v as i16 as i64) as u64
            } else {
                u64::from(v)
            }
        }
        4 => {
            let v = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
            if sign_extend_64 {
                (v as i32 as i64) as u64
            } else {
                u64::from(v)
            }
        }
        _ => return None,
    })
}

fn mask_val(val: u64, len: u8) -> u64 {
    match len {
        1 => val & 0xff,
        2 => val & 0xffff,
        4 => val & 0xffff_ffff,
        _ => val,
    }
}

fn mask_addr(val: u64, addr_bytes: u8) -> u64 {
    match addr_bytes {
        2 => val & 0xffff,
        4 => val & 0xffff_ffff,
        _ => val,
    }
}

fn seg_base_for_override(
    paging: &GuestPagingState,
    seg_override: Option<u8>,
    default_base: u64,
    mode64: bool,
) -> u64 {
    match seg_override {
        Some(0x64) => paging.fs_base,
        Some(0x65) => paging.gs_base,
        _ if mode64 => 0,
        Some(0x26) => paging.es_base,
        Some(0x2e) => paging.cs_base,
        Some(0x36) => paging.ss_base,
        Some(0x3e) => paging.ds_base,
        _ => default_base,
    }
}

fn update_alu_rflags(old_rflags: u64, lhs: u64, len: u8, op: MmioAluOp) -> u64 {
    const CF: u64 = 1 << 0;
    match op {
        MmioAluOp::Test { rhs } => {
            eval_binary_alu(
                old_rflags,
                lhs,
                mask_val(rhs, len),
                len,
                MmioBinaryAluKind::And,
            )
            .1
        }
        MmioAluOp::Cmp { imm } => {
            eval_binary_alu(
                old_rflags,
                lhs,
                mask_val(imm, len),
                len,
                MmioBinaryAluKind::Sub,
            )
            .1
        }
        MmioAluOp::CmpRev { lhs: reg_lhs } => {
            eval_binary_alu(
                old_rflags,
                mask_val(reg_lhs, len),
                lhs,
                len,
                MmioBinaryAluKind::Sub,
            )
            .1
        }
        MmioAluOp::Bt { bit } => {
            if (lhs >> u32::from(bit)) & 1 != 0 {
                old_rflags | CF
            } else {
                old_rflags & !CF
            }
        }
    }
}

/// Completes the read half of a read-modify-write MMIO operation, updating `gprs`,
/// `rflags`, and `rip` while returning the new datum to write back to `gpa`.
pub(crate) fn apply_mmio_rmw_completion(
    op: MmioRmwOp,
    raw_old_val: u64,
    len: u8,
    insn_len: u8,
    gprs: &mut ArchGprs,
    rflags: &mut u64,
    rip: &mut u64,
) -> u64 {
    const CF: u64 = 1 << 0;
    let lhs = mask_val(raw_old_val, len);
    let new_val = match op {
        MmioRmwOp::Alu { kind, rhs } => {
            let (res, next_flags) = eval_binary_alu(*rflags, lhs, mask_val(rhs, len), len, kind);
            *rflags = next_flags;
            res
        }
        MmioRmwOp::Bit { kind, bit } => {
            let mask = 1u64 << u32::from(bit);
            if lhs & mask != 0 {
                *rflags |= CF;
            } else {
                *rflags &= !CF;
            }
            match kind {
                MmioBitOpKind::Bts => mask_val(lhs | mask, len),
                MmioBitOpKind::Btr => mask_val(lhs & !mask, len),
                MmioBitOpKind::Btc => mask_val(lhs ^ mask, len),
            }
        }
        MmioRmwOp::Not => mask_val(!lhs, len),
        MmioRmwOp::Inc => {
            let saved_cf = *rflags & CF;
            let (res, next_flags) = eval_binary_alu(*rflags, lhs, 1, len, MmioBinaryAluKind::Add);
            *rflags = (next_flags & !CF) | saved_cf;
            res
        }
        MmioRmwOp::Dec => {
            let saved_cf = *rflags & CF;
            let (res, next_flags) = eval_binary_alu(*rflags, lhs, 1, len, MmioBinaryAluKind::Sub);
            *rflags = (next_flags & !CF) | saved_cf;
            res
        }
        MmioRmwOp::Xchg {
            reg,
            high_byte,
            val,
        } => {
            write_gpr_slot(&mut gprs[reg as usize & 0xf], lhs, len, high_byte);
            mask_val(val, len)
        }
    };
    *rip = rip.wrapping_add(u64::from(insn_len));
    new_val
}

fn write_gpr_slot(slot: &mut u64, val: u64, dst_len: u8, high_byte: bool) {
    match dst_len {
        1 if high_byte => {
            *slot = (*slot & !0xff00) | ((val & 0xff) << 8);
        }
        1 => {
            *slot = (*slot & !0xff) | (val & 0xff);
        }
        2 => {
            *slot = (*slot & !0xffff) | (val & 0xffff);
        }
        4 => {
            // Writing a 32-bit GPR zero-extends to 64 bits on x86_64.
            *slot = val & 0xffff_ffff;
        }
        _ => {
            *slot = val;
        }
    }
}

fn eval_binary_alu(
    old_rflags: u64,
    lhs: u64,
    rhs: u64,
    len: u8,
    kind: MmioBinaryAluKind,
) -> (u64, u64) {
    const CF: u64 = 1 << 0;
    const PF: u64 = 1 << 2;
    const AF: u64 = 1 << 4;
    const ZF: u64 = 1 << 6;
    const SF: u64 = 1 << 7;
    const OF: u64 = 1 << 11;
    const MASK: u64 = CF | PF | AF | ZF | SF | OF;

    let bits = u32::from(len) * 8;
    let sign_bit = 1u64 << (bits - 1);
    let mut flags = old_rflags & !MASK;

    let res = match kind {
        MmioBinaryAluKind::Or => mask_val(lhs | rhs, len),
        MmioBinaryAluKind::And => mask_val(lhs & rhs, len),
        MmioBinaryAluKind::Xor => mask_val(lhs ^ rhs, len),
        MmioBinaryAluKind::Add => {
            let res = mask_val(lhs.wrapping_add(rhs), len);
            if res < lhs {
                flags |= CF;
            }
            if (!(lhs ^ rhs) & (lhs ^ res)) & sign_bit != 0 {
                flags |= OF;
            }
            if ((lhs ^ rhs ^ res) & 0x10) != 0 {
                flags |= AF;
            }
            res
        }
        MmioBinaryAluKind::Sub => {
            let res = mask_val(lhs.wrapping_sub(rhs), len);
            if lhs < rhs {
                flags |= CF;
            }
            if ((lhs ^ rhs) & (lhs ^ res)) & sign_bit != 0 {
                flags |= OF;
            }
            if ((lhs ^ rhs ^ res) & 0x10) != 0 {
                flags |= AF;
            }
            res
        }
    };

    if res == 0 {
        flags |= ZF;
    }
    if res & sign_bit != 0 {
        flags |= SF;
    }
    if (res as u8).count_ones().is_multiple_of(2) {
        flags |= PF;
    }
    (res, flags)
}
