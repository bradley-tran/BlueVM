//! x86-64 / x86-32 / x86-16 MMIO load/store instruction decoder and executor.
use crate::machine::Ram;
use anyhow::{Result, bail, ensure};
use whp::{
    Processor, Register128 as X, Register64 as R, RegisterName, RegisterValue,
    abi::{
        WHV_MEMORY_ACCESS_CONTEXT, WHV_VP_EXIT_CONTEXT, WHvMemoryAccessWrite,
        WHvTranslateGvaFlagValidateExecute, WHvTranslateGvaFlagValidateRead,
        WHvTranslateGvaFlagValidateWrite,
    },
};

const XMM_REGS: [X; 16] = [
    X::Xmm0,
    X::Xmm1,
    X::Xmm2,
    X::Xmm3,
    X::Xmm4,
    X::Xmm5,
    X::Xmm6,
    X::Xmm7,
    X::Xmm8,
    X::Xmm9,
    X::Xmm10,
    X::Xmm11,
    X::Xmm12,
    X::Xmm13,
    X::Xmm14,
    X::Xmm15,
];

const GP_REGS: [R; 16] = [
    R::Rax,
    R::Rcx,
    R::Rdx,
    R::Rbx,
    R::Rsp,
    R::Rbp,
    R::Rsi,
    R::Rdi,
    R::R8,
    R::R9,
    R::R10,
    R::R11,
    R::R12,
    R::R13,
    R::R14,
    R::R15,
];

const FLAG_CF: u64 = 1 << 0;
const FLAG_PF: u64 = 1 << 2;
const FLAG_ZF: u64 = 1 << 6;
const FLAG_SF: u64 = 1 << 7;
const FLAG_DF: u64 = 1 << 10;
const FLAG_OF: u64 = 1 << 11;

#[derive(Debug, Clone, Copy)]
enum AluOp {
    Or,
    And,
    Xor,
    Cmp,
    Test,
}

#[derive(Debug, Clone, Copy)]
enum BitOp {
    Test,
    Set,
    Reset,
    Complement,
}

#[derive(Debug, Clone, Copy)]
enum Op {
    /// MOV [mem], reg
    StoreReg {
        reg: usize,
        high_byte: bool,
        size: usize,
    },
    /// MOV reg, [mem]
    LoadReg {
        reg: usize,
        high_byte: bool,
        size: usize,
    },
    /// MOV [mem], imm
    StoreImm { imm: u64, size: usize },
    /// MOVZX reg, [mem]
    Movzx {
        reg: usize,
        dst_size: usize,
        mem_size: usize,
    },
    /// MOVSX / MOVSXD reg, [mem]
    Movsx {
        reg: usize,
        dst_size: usize,
        mem_size: usize,
    },
    /// XCHG [mem], reg
    Xchg {
        reg: usize,
        high_byte: bool,
        size: usize,
    },
    /// ALU [mem], reg (or TEST/CMP without writeback)
    AluMemReg {
        op: AluOp,
        reg: usize,
        high_byte: bool,
        size: usize,
    },
    /// ALU reg, [mem] (or TEST/CMP without writeback)
    AluRegMem {
        op: AluOp,
        reg: usize,
        high_byte: bool,
        size: usize,
    },
    /// ALU [mem], imm (or TEST/CMP without writeback)
    AluMemImm { op: AluOp, imm: u64, size: usize },
    /// BT / BTS / BTR / BTC [mem], imm8
    BitImm { op: BitOp, bit: u8, size: usize },
}

/// `movs` and `stos`. They work on memory only, and `rep` repeats them.
#[derive(Debug, Clone, Copy)]
struct Row {
    /// Read each value from `[rsi]`, or else use `rax`.
    copy: bool,
    repeat: bool,
    size: usize,
    addr_size: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Xmm {
    reg: usize,
    size: usize,
    write: bool,
}

#[derive(Debug, Clone, Copy)]
enum Action {
    One(Op),
    Row(Row),
    Xmm(Xmm),
}

#[derive(Debug, Clone, Copy)]
struct Decoded {
    action: Action,
    len: usize,
}

#[derive(Debug, Clone, Copy)]
struct Mode {
    is_64: bool,
    default_op: usize,
    default_addr: usize,
}

impl Mode {
    fn from_ctx(ctx: &WHV_VP_EXIT_CONTEXT) -> Self {
        let lma = ctx.ExecutionState.EferLma();
        let attr = ctx.Cs.Attributes;
        let cs_l = (attr & (1 << 13)) != 0;
        let cs_d = (attr & (1 << 14)) != 0;
        if lma && cs_l {
            Self {
                is_64: true,
                default_op: 4,
                default_addr: 8,
            }
        } else if cs_d {
            Self {
                is_64: false,
                default_op: 4,
                default_addr: 4,
            }
        } else {
            Self {
                is_64: false,
                default_op: 2,
                default_addr: 2,
            }
        }
    }
}

fn read_bytes<'a>(bytes: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8]> {
    let end = pos.checked_add(n).filter(|&e| e <= bytes.len());
    let Some(end) = end else {
        bail!("truncated MMIO instruction at offset {}", *pos);
    };
    let slice = &bytes[*pos..end];
    *pos = end;
    Ok(slice)
}

fn read_u8(bytes: &[u8], pos: &mut usize) -> Result<u8> {
    Ok(read_bytes(bytes, pos, 1)?[0])
}

fn read_imm(bytes: &[u8], pos: &mut usize, size: usize, sign_extend: bool) -> Result<u64> {
    let s = read_bytes(bytes, pos, size)?;
    Ok(match size {
        1 if sign_extend => i64::from(s[0] as i8) as u64,
        1 => u64::from(s[0]),
        2 if sign_extend => i64::from(i16::from_le_bytes([s[0], s[1]])) as u64,
        2 => u64::from(u16::from_le_bytes([s[0], s[1]])),
        4 if sign_extend => i64::from(i32::from_le_bytes([s[0], s[1], s[2], s[3]])) as u64,
        4 => u64::from(u32::from_le_bytes([s[0], s[1], s[2], s[3]])),
        _ => bail!("invalid immediate size {size}"),
    })
}

fn skip_modrm_mem(bytes: &[u8], pos: &mut usize, addr_size: usize) -> Result<u8> {
    let modrm = read_u8(bytes, pos)?;
    let modu = modrm >> 6;
    let rm = modrm & 7;
    ensure!(modu != 3, "register operand in MMIO exit");
    if addr_size == 2 {
        match modu {
            0 if rm == 6 => {
                let _ = read_bytes(bytes, pos, 2)?;
            }
            1 => {
                let _ = read_bytes(bytes, pos, 1)?;
            }
            2 => {
                let _ = read_bytes(bytes, pos, 2)?;
            }
            _ => (),
        }
    } else {
        let mut base = rm;
        if rm == 4 {
            let sib = read_u8(bytes, pos)?;
            base = sib & 7;
        }
        match modu {
            0 if base == 5 => {
                let _ = read_bytes(bytes, pos, 4)?;
            }
            1 => {
                let _ = read_bytes(bytes, pos, 1)?;
            }
            2 => {
                let _ = read_bytes(bytes, pos, 4)?;
            }
            _ => (),
        }
    }
    Ok(modrm)
}

fn decode(bytes: &[u8], mode: Mode) -> Result<Decoded> {
    let mut pos = 0usize;
    let mut op_override = false;
    let mut addr_override = false;
    let mut rep_prefix: Option<u8> = None;
    let mut segment = false;
    let mut rex: Option<u8> = None;

    while pos < bytes.len() {
        let b = bytes[pos];
        match b {
            0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0xf0 => {
                segment |= matches!(b, 0x64 | 0x65);
                pos += 1;
            }
            0x66 => {
                op_override = true;
                pos += 1;
            }
            0x67 => {
                addr_override = true;
                pos += 1;
            }
            0xf2 | 0xf3 => {
                rep_prefix = Some(b);
                pos += 1;
            }
            0x40..=0x4f if mode.is_64 => {
                // REX must immediately precede the opcode; treat as part of prefix run.
                rex = Some(b);
                pos += 1;
            }
            _ => break,
        }
    }

    let repeat = rep_prefix.is_some();
    let sse_prefix = rep_prefix.or(op_override.then_some(0x66));

    let has_rex = rex.is_some();
    let rex_bits = rex.unwrap_or(0);
    let rex_w = (rex_bits & 0x08) != 0;
    let rex_r = usize::from((rex_bits & 0x04) != 0) << 3;

    let op_size = if rex_w {
        8
    } else if op_override {
        if mode.default_op == 4 { 2 } else { 4 }
    } else {
        mode.default_op
    };
    let addr_size = if mode.is_64 {
        if addr_override { 4 } else { 8 }
    } else if mode.default_addr == 4 {
        if addr_override { 2 } else { 4 }
    } else if addr_override {
        4
    } else {
        2
    };

    let reg_field = |modrm: u8, size: usize| -> (usize, bool) {
        let raw = ((modrm >> 3) & 7) as usize;
        if size == 1 && !has_rex && (4..=7).contains(&raw) {
            (raw - 4, true)
        } else {
            (raw | rex_r, false)
        }
    };

    let opcode = read_u8(bytes, &mut pos)?;
    if let 0xa4 | 0xa5 | 0xaa | 0xab = opcode {
        // Elsewhere, segments or address-size overrides would change the addresses.
        let supported_addr = if mode.is_64 {
            addr_size == 8
        } else {
            matches!(addr_size, 2 | 4)
        };
        ensure!(
            supported_addr && !segment,
            "unsupported form of MMIO opcode {opcode:#x}"
        );
        let row = Row {
            copy: opcode < 0xa8,
            repeat,
            size: if opcode & 1 == 0 { 1 } else { op_size },
            addr_size,
        };
        return Ok(Decoded {
            action: Action::Row(row),
            len: pos,
        });
    }
    let op = match opcode {
        0x88 => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let (reg, high_byte) = reg_field(modrm, 1);
            Op::StoreReg {
                reg,
                high_byte,
                size: 1,
            }
        }
        0x89 => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let (reg, _) = reg_field(modrm, op_size);
            Op::StoreReg {
                reg,
                high_byte: false,
                size: op_size,
            }
        }
        0x8a => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let (reg, high_byte) = reg_field(modrm, 1);
            Op::LoadReg {
                reg,
                high_byte,
                size: 1,
            }
        }
        0x8b => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let (reg, _) = reg_field(modrm, op_size);
            Op::LoadReg {
                reg,
                high_byte: false,
                size: op_size,
            }
        }
        0xc6 => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            ensure!((modrm >> 3) & 7 == 0, "unsupported 0xc6 extension");
            let imm = read_imm(bytes, &mut pos, 1, false)?;
            Op::StoreImm { imm, size: 1 }
        }
        0xc7 => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            ensure!((modrm >> 3) & 7 == 0, "unsupported 0xc7 extension");
            let imm_size = op_size.min(4);
            let imm = read_imm(bytes, &mut pos, imm_size, op_size == 8)?;
            Op::StoreImm { imm, size: op_size }
        }
        0xa0 => {
            let _ = read_bytes(bytes, &mut pos, addr_size)?;
            Op::LoadReg {
                reg: 0,
                high_byte: false,
                size: 1,
            }
        }
        0xa1 => {
            let _ = read_bytes(bytes, &mut pos, addr_size)?;
            Op::LoadReg {
                reg: 0,
                high_byte: false,
                size: op_size,
            }
        }
        0xa2 => {
            let _ = read_bytes(bytes, &mut pos, addr_size)?;
            Op::StoreReg {
                reg: 0,
                high_byte: false,
                size: 1,
            }
        }
        0xa3 => {
            let _ = read_bytes(bytes, &mut pos, addr_size)?;
            Op::StoreReg {
                reg: 0,
                high_byte: false,
                size: op_size,
            }
        }
        0x63 if mode.is_64 => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let (reg, _) = reg_field(modrm, op_size);
            Op::Movsx {
                reg,
                dst_size: op_size,
                mem_size: 4,
            }
        }
        0x86 => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let (reg, high_byte) = reg_field(modrm, 1);
            Op::Xchg {
                reg,
                high_byte,
                size: 1,
            }
        }
        0x87 => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let (reg, _) = reg_field(modrm, op_size);
            Op::Xchg {
                reg,
                high_byte: false,
                size: op_size,
            }
        }
        0x08..=0x0b | 0x20..=0x23 | 0x30..=0x33 | 0x38..=0x3b | 0x84 | 0x85 => {
            let (op_kind, size, mem_dst) = match opcode {
                0x08 => (AluOp::Or, 1, true),
                0x09 => (AluOp::Or, op_size, true),
                0x0a => (AluOp::Or, 1, false),
                0x0b => (AluOp::Or, op_size, false),
                0x20 => (AluOp::And, 1, true),
                0x21 => (AluOp::And, op_size, true),
                0x22 => (AluOp::And, 1, false),
                0x23 => (AluOp::And, op_size, false),
                0x30 => (AluOp::Xor, 1, true),
                0x31 => (AluOp::Xor, op_size, true),
                0x32 => (AluOp::Xor, 1, false),
                0x33 => (AluOp::Xor, op_size, false),
                0x38 => (AluOp::Cmp, 1, true),
                0x39 => (AluOp::Cmp, op_size, true),
                0x3a => (AluOp::Cmp, 1, false),
                0x3b => (AluOp::Cmp, op_size, false),
                0x84 => (AluOp::Test, 1, true),
                _ => (AluOp::Test, op_size, true),
            };
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let (reg, high_byte) = reg_field(modrm, size);
            if mem_dst {
                Op::AluMemReg {
                    op: op_kind,
                    reg,
                    high_byte,
                    size,
                }
            } else {
                Op::AluRegMem {
                    op: op_kind,
                    reg,
                    high_byte,
                    size,
                }
            }
        }
        0x80 | 0x81 | 0x83 => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let sub = (modrm >> 3) & 7;
            let op_kind = match sub {
                1 => AluOp::Or,
                4 => AluOp::And,
                6 => AluOp::Xor,
                7 => AluOp::Cmp,
                _ => bail!("unsupported ALU immediate group {opcode:#x} /{sub}"),
            };
            let (size, imm_size, sign_ext) = match opcode {
                0x80 => (1, 1, false),
                0x81 => (op_size, op_size.min(4), op_size == 8),
                _ => (op_size, 1, true),
            };
            let imm = read_imm(bytes, &mut pos, imm_size, sign_ext)?;
            Op::AluMemImm {
                op: op_kind,
                imm,
                size,
            }
        }
        0xf6 | 0xf7 => {
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let sub = (modrm >> 3) & 7;
            ensure!(sub == 0, "unsupported group3 MMIO op {opcode:#x} /{sub}");
            let (size, imm_size, sign_ext) = if opcode == 0xf6 {
                (1, 1, false)
            } else {
                (op_size, op_size.min(4), op_size == 8)
            };
            let imm = read_imm(bytes, &mut pos, imm_size, sign_ext)?;
            Op::AluMemImm {
                op: AluOp::Test,
                imm,
                size,
            }
        }
        0x0f => {
            let op2 = read_u8(bytes, &mut pos)?;
            if op2 == 0x38 {
                let op3 = read_u8(bytes, &mut pos)?;
                let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
                let xmm = (((modrm >> 3) & 7) as usize) | rex_r;
                if matches!((op3, sse_prefix), (0x2a, Some(0x66))) {
                    return Ok(Decoded {
                        action: Action::Xmm(Xmm {
                            reg: xmm,
                            size: 16,
                            write: false,
                        }),
                        len: pos,
                    });
                }
                bail!("unsupported 0x0f 0x38 MMIO opcode {op3:#x}");
            }
            let modrm = skip_modrm_mem(bytes, &mut pos, addr_size)?;
            let xmm = (((modrm >> 3) & 7) as usize) | rex_r;
            let sse = match (op2, sse_prefix) {
                (0x10, None | Some(0x66)) => Some((16, false)),
                (0x10, Some(0xf3)) => Some((4, false)),
                (0x10, Some(0xf2)) => Some((8, false)),
                (0x11, None | Some(0x66)) => Some((16, true)),
                (0x11, Some(0xf3)) => Some((4, true)),
                (0x11, Some(0xf2)) => Some((8, true)),
                (0x28, None | Some(0x66)) => Some((16, false)),
                (0x29, None | Some(0x66)) => Some((16, true)),
                (0x2b, None | Some(0x66)) => Some((16, true)),
                (0x6e, Some(0x66)) => Some((if rex_w { 8 } else { 4 }, false)),
                (0x6f, Some(0x66 | 0xf3)) => Some((16, false)),
                (0x7e, Some(0x66)) => Some((if rex_w { 8 } else { 4 }, true)),
                (0x7e, Some(0xf3)) => Some((8, false)),
                (0x7f, Some(0x66 | 0xf3)) => Some((16, true)),
                (0xd6, Some(0x66)) => Some((8, true)),
                (0xe7, Some(0x66)) => Some((16, true)),
                _ => None,
            };
            if let Some((size, write)) = sse {
                return Ok(Decoded {
                    action: Action::Xmm(Xmm {
                        reg: xmm,
                        size,
                        write,
                    }),
                    len: pos,
                });
            }
            let (reg, _) = reg_field(modrm, op_size);
            match op2 {
                0xb6 => Op::Movzx {
                    reg,
                    dst_size: op_size,
                    mem_size: 1,
                },
                0xb7 => Op::Movzx {
                    reg,
                    dst_size: op_size,
                    mem_size: 2,
                },
                0xbe => Op::Movsx {
                    reg,
                    dst_size: op_size,
                    mem_size: 1,
                },
                0xbf => Op::Movsx {
                    reg,
                    dst_size: op_size,
                    mem_size: 2,
                },
                0xba => {
                    let sub = (modrm >> 3) & 7;
                    let op = match sub {
                        4 => BitOp::Test,
                        5 => BitOp::Set,
                        6 => BitOp::Reset,
                        7 => BitOp::Complement,
                        _ => bail!("unsupported 0x0f 0xba /{sub}"),
                    };
                    let bit = read_u8(bytes, &mut pos)?;
                    Op::BitImm {
                        op,
                        bit,
                        size: op_size,
                    }
                }
                _ => bail!("unsupported 0x0f MMIO opcode {op2:#x}"),
            }
        }
        other => bail!("unsupported MMIO opcode {other:#x}"),
    };

    Ok(Decoded {
        action: Action::One(op),
        len: pos,
    })
}

fn mask(size: usize) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (size * 8)) - 1
    }
}

fn read_gp(gps: &[u64; 16], reg: usize, high_byte: bool, size: usize) -> u64 {
    if high_byte {
        (gps[reg] >> 8) & 0xff
    } else {
        gps[reg] & mask(size)
    }
}

fn write_gp(gps: &mut [u64; 16], reg: usize, high_byte: bool, size: usize, value: u64) {
    if high_byte {
        gps[reg] = (gps[reg] & !0xff00) | ((value & 0xff) << 8);
    } else if size == 8 {
        gps[reg] = value;
    } else if size == 4 {
        // 32-bit GP writes zero-extend to 64 bits.
        gps[reg] = value & 0xffff_ffff;
    } else {
        let m = mask(size);
        gps[reg] = (gps[reg] & !m) | (value & m);
    }
}

fn sign_extend(val: u64, from_size: usize) -> u64 {
    match from_size {
        1 => i64::from(val as i8) as u64,
        2 => i64::from(val as i16) as u64,
        4 => i64::from(val as i32) as u64,
        _ => val,
    }
}

fn set_szp(rflags: &mut u64, result: u64, size: usize) {
    let m = mask(size);
    let sign_bit = 1u64 << (size * 8 - 1);
    let v = result & m;
    *rflags &= !(FLAG_ZF | FLAG_SF | FLAG_PF);
    if v == 0 {
        *rflags |= FLAG_ZF;
    }
    if (v & sign_bit) != 0 {
        *rflags |= FLAG_SF;
    }
    if (v as u8).count_ones().is_multiple_of(2) {
        *rflags |= FLAG_PF;
    }
}

fn eval_alu(op: AluOp, lhs: u64, rhs: u64, size: usize, rflags: &mut u64) -> Option<u64> {
    let m = mask(size);
    let a = lhs & m;
    let b = rhs & m;
    match op {
        AluOp::Or => {
            let r = a | b;
            *rflags &= !(FLAG_CF | FLAG_OF);
            set_szp(rflags, r, size);
            Some(r)
        }
        AluOp::And => {
            let r = a & b;
            *rflags &= !(FLAG_CF | FLAG_OF);
            set_szp(rflags, r, size);
            Some(r)
        }
        AluOp::Xor => {
            let r = a ^ b;
            *rflags &= !(FLAG_CF | FLAG_OF);
            set_szp(rflags, r, size);
            Some(r)
        }
        AluOp::Test => {
            let r = a & b;
            *rflags &= !(FLAG_CF | FLAG_OF);
            set_szp(rflags, r, size);
            None
        }
        AluOp::Cmp => {
            let r = a.wrapping_sub(b) & m;
            let sign_bit = 1u64 << (size * 8 - 1);
            *rflags &= !(FLAG_CF | FLAG_OF);
            if a < b {
                *rflags |= FLAG_CF;
            }
            if ((a ^ b) & (a ^ r) & sign_bit) != 0 {
                *rflags |= FLAG_OF;
            }
            set_szp(rflags, r, size);
            None
        }
    }
}

/// Move the next values of a row. `memory` takes virtual addresses. Return
/// whether the instruction is complete, or else it starts again.
fn execute_row(
    row: Row,
    gps: &mut [u64; 16],
    rflags: u64,
    mut memory: impl FnMut(u64, &mut [u8], bool) -> Result<()>,
) -> Result<bool> {
    const RAX: usize = 0;
    const RCX: usize = 1;
    const RSI: usize = 6;
    const RDI: usize = 7;
    /// Interrupts wait for this many values at most.
    const BATCH: u64 = 512;
    let step = match rflags & FLAG_DF {
        0 => row.size as u64,
        _ => (row.size as u64).wrapping_neg(),
    };
    let count = if row.repeat { gps[RCX] } else { 1 };
    for _ in 0..count.min(BATCH) {
        let mut value = gps[RAX].to_le_bytes();
        let value = &mut value[..row.size];
        if row.copy {
            memory(gps[RSI], value, false)?;
            gps[RSI] = gps[RSI].wrapping_add(step);
        }
        memory(gps[RDI], value, true)?;
        gps[RDI] = gps[RDI].wrapping_add(step);
    }
    if row.repeat {
        gps[RCX] -= count.min(BATCH);
    }
    Ok(count <= BATCH)
}

/// Access a virtual address, which can be RAM or a device. `last` remembers a
/// page and its place for reading and writing.
fn access(
    vp: &Processor<'_>,
    ram: &Ram,
    last: &mut [Option<(u64, u64)>; 2],
    gva: u64,
    data: &mut [u8],
    write: bool,
    bus: &mut impl FnMut(u64, &mut [u8], bool) -> Result<()>,
) -> Result<()> {
    // A value in RAM can lie in two pages.
    let first = data.len().min((0x1000 - (gva & 0xfff)) as usize);
    let (here, next) = data.split_at_mut(first);
    for (gva, data) in [(gva, here), (gva.wrapping_add(first as u64), next)] {
        if data.is_empty() {
            continue;
        }
        let (page, offset) = (gva & !0xfff, gva & 0xfff);
        let last = &mut last[usize::from(write)];
        let place = match *last {
            Some((known, place)) if known == page => place,
            _ => {
                let flags = match write {
                    true => WHvTranslateGvaFlagValidateWrite,
                    false => WHvTranslateGvaFlagValidateRead,
                };
                let place = vp
                    .translate_gva(page, flags)?
                    .map_err(|code| anyhow::anyhow!("no memory at {gva:#x}: {code:?}"))?;
                *last = Some((page, place));
                place
            }
        };
        let gpa = place + offset;
        match (ram.check_range(gpa, data.len()), write) {
            (Err(_), _) => bus(gpa, data, write)?,
            (Ok(()), true) => ram.put(gpa, data)?,
            (Ok(()), false) => ram.get(gpa, data)?,
        }
    }
    Ok(())
}

fn execute_xmm(
    xmm: Xmm,
    gpa: u64,
    reg_val: &mut u128,
    mut bus: impl FnMut(u64, &mut [u8], bool) -> Result<()>,
) -> Result<()> {
    if xmm.write {
        let mut buf = reg_val.to_le_bytes();
        bus(gpa, &mut buf[..xmm.size], true)
    } else {
        let mut buf = [0u8; 16];
        bus(gpa, &mut buf[..xmm.size], false)?;
        *reg_val = u128::from_le_bytes(buf);
        Ok(())
    }
}

fn execute(
    op: Op,
    gpa: u64,
    gps: &mut [u64; 16],
    rflags: &mut u64,
    mut bus: impl FnMut(u64, &mut [u8], bool) -> Result<()>,
) -> Result<(Option<usize>, bool)> {
    let old_flags = *rflags;
    type Bus<'a> = &'a mut dyn FnMut(u64, &mut [u8], bool) -> Result<()>;
    let read_mem = |bus: Bus<'_>, size: usize| -> Result<u64> {
        let mut buf = [0u8; 8];
        bus(gpa, &mut buf[..size], false)?;
        Ok(u64::from_le_bytes(buf) & mask(size))
    };
    let write_mem = |bus: Bus<'_>, size: usize, val: u64| -> Result<()> {
        let mut buf = val.to_le_bytes();
        bus(gpa, &mut buf[..size], true)
    };
    let mut dirty_reg = None;
    match op {
        Op::StoreReg {
            reg,
            high_byte,
            size,
        } => {
            let v = read_gp(gps, reg, high_byte, size);
            write_mem(&mut bus, size, v)?;
        }
        Op::LoadReg {
            reg,
            high_byte,
            size,
        } => {
            let v = read_mem(&mut bus, size)?;
            write_gp(gps, reg, high_byte, size, v);
            dirty_reg = Some(reg);
        }
        Op::StoreImm { imm, size } => {
            write_mem(&mut bus, size, imm)?;
        }
        Op::Movzx {
            reg,
            dst_size,
            mem_size,
        } => {
            let v = read_mem(&mut bus, mem_size)?;
            write_gp(gps, reg, false, dst_size, v);
            dirty_reg = Some(reg);
        }
        Op::Movsx {
            reg,
            dst_size,
            mem_size,
        } => {
            let v = sign_extend(read_mem(&mut bus, mem_size)?, mem_size);
            write_gp(gps, reg, false, dst_size, v);
            dirty_reg = Some(reg);
        }
        Op::Xchg {
            reg,
            high_byte,
            size,
        } => {
            let old = read_mem(&mut bus, size)?;
            let new_val = read_gp(gps, reg, high_byte, size);
            write_mem(&mut bus, size, new_val)?;
            write_gp(gps, reg, high_byte, size, old);
            dirty_reg = Some(reg);
        }
        Op::AluMemReg {
            op,
            reg,
            high_byte,
            size,
        } => {
            let lhs = read_mem(&mut bus, size)?;
            let rhs = read_gp(gps, reg, high_byte, size);
            if let Some(res) = eval_alu(op, lhs, rhs, size, rflags) {
                write_mem(&mut bus, size, res)?;
            }
        }
        Op::AluRegMem {
            op,
            reg,
            high_byte,
            size,
        } => {
            let lhs = read_gp(gps, reg, high_byte, size);
            let rhs = read_mem(&mut bus, size)?;
            if let Some(res) = eval_alu(op, lhs, rhs, size, rflags) {
                write_gp(gps, reg, high_byte, size, res);
                dirty_reg = Some(reg);
            }
        }
        Op::AluMemImm { op, imm, size } => {
            let lhs = read_mem(&mut bus, size)?;
            if let Some(res) = eval_alu(op, lhs, imm, size, rflags) {
                write_mem(&mut bus, size, res)?;
            }
        }
        Op::BitImm { op, bit, size } => {
            let val = read_mem(&mut bus, size)?;
            let shift = usize::from(bit) & (size * 8 - 1);
            let bit_mask = 1u64 << shift;
            if (val & bit_mask) != 0 {
                *rflags |= FLAG_CF;
            } else {
                *rflags &= !FLAG_CF;
            }
            match op {
                BitOp::Test => (),
                BitOp::Set => write_mem(&mut bus, size, val | bit_mask)?,
                BitOp::Reset => write_mem(&mut bus, size, val & !bit_mask)?,
                BitOp::Complement => write_mem(&mut bus, size, val ^ bit_mask)?,
            }
        }
    }
    Ok((dirty_reg, *rflags != old_flags))
}

/// The longest instruction of the processor.
const LONGEST: usize = 15;

/// Read the rest of an instruction at `start`, page by page. It ends early if
/// there is nothing behind the bytes that are already there.
fn complete(
    bytes: &mut Vec<u8>,
    start: u64,
    mut read: impl FnMut(u64, &mut [u8]) -> Result<()>,
) -> Result<()> {
    while bytes.len() < LONGEST {
        let at = start.wrapping_add(bytes.len() as u64);
        let len = (LONGEST - bytes.len()).min(0x1000 - (at & 0xfff) as usize);
        let mut part = [0; LONGEST];
        match read(at, &mut part[..len]) {
            Ok(()) => bytes.extend_from_slice(&part[..len]),
            Err(_) if !bytes.is_empty() => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Find out what the guest wants to do. WHP passes on the instruction, but only
/// up to the end of its first page, or nothing at all.
fn fetch(
    vp: &Processor<'_>,
    ram: &Ram,
    ctx: &WHV_VP_EXIT_CONTEXT,
    mem: &WHV_MEMORY_ACCESS_CONTEXT,
) -> Result<Decoded> {
    let mode = Mode::from_ctx(ctx);
    let count = usize::from(mem.InstructionByteCount).min(mem.InstructionBytes.len());
    let mut bytes = mem.InstructionBytes[..count].to_vec();
    if let Ok(decoded) = decode(&bytes, mode) {
        return Ok(decoded);
    }
    let start = match mode.is_64 {
        true => ctx.Rip,
        false => ctx.Cs.Base.wrapping_add(ctx.Rip),
    };
    complete(&mut bytes, start, |gva, part| {
        let flags = WHvTranslateGvaFlagValidateRead | WHvTranslateGvaFlagValidateExecute;
        let gpa = vp
            .translate_gva(gva, flags)?
            .map_err(|code| anyhow::anyhow!("no instruction at {gva:#x}: {code:?}"))?;
        ram.get(gpa, part)
    })?;
    decode(&bytes, mode).map_err(|e| {
        let is_write = mem.AccessInfo.AccessType() == WHvMemoryAccessWrite;
        anyhow::anyhow!(
            "MMIO decode failed at rip={:#x} gpa={:#x} write={is_write} bytes={bytes:02x?}: {e}",
            ctx.Rip,
            mem.Gpa,
        )
    })
}

pub fn emulate(
    vp: &Processor<'_>,
    ram: &Ram,
    ctx: &WHV_VP_EXIT_CONTEXT,
    mem: &WHV_MEMORY_ACCESS_CONTEXT,
    mut bus: impl FnMut(u64, &mut [u8], bool) -> Result<()>,
) -> Result<()> {
    let decoded = fetch(vp, ram, ctx, mem)?;
    if let Action::Xmm(xmm) = decoded.action {
        let next_rip = ctx.Rip.wrapping_add(decoded.len as u64);
        if xmm.write {
            let mut val = vp.get_register(XMM_REGS[xmm.reg])?;
            execute_xmm(xmm, mem.Gpa, &mut val, &mut bus)?;
            vp.set_register(R::Rip, next_rip)?;
        } else {
            let mut val = 0u128;
            execute_xmm(xmm, mem.Gpa, &mut val, &mut bus)?;
            vp.set_registers(
                &[XMM_REGS[xmm.reg].as_abi(), R::Rip.as_abi()],
                &[val.as_abi(), next_rip.as_abi()],
            )?;
        }
        return Ok(());
    }
    let mut names = [R::Rax.as_abi(); 16];
    let mut values = [whp::abi::WHV_REGISTER_VALUE::default(); 16];
    for (i, reg) in GP_REGS.iter().enumerate() {
        names[i] = reg.as_abi();
    }
    vp.get_registers(&names, &mut values)?;
    let mut gps = [0u64; 16];
    for (i, val) in values.iter().enumerate() {
        gps[i] = u64::from_abi(val);
    }
    let mut rflags = ctx.Rflags;

    let op = match decoded.action {
        Action::One(op) => op,
        Action::Row(row) => {
            let mode = Mode::from_ctx(ctx);
            let mut last = [None; 2];
            if mode.is_64 {
                let done = execute_row(row, &mut gps, rflags, |gva, data, write| {
                    access(vp, ram, &mut last, gva, data, write, &mut bus)
                })?;
                let len = if done { decoded.len as u64 } else { 0 };
                let registers = [R::Rcx, R::Rsi, R::Rdi, R::Rip].map(|r| r.as_abi());
                let values = [gps[1], gps[6], gps[7], ctx.Rip.wrapping_add(len)];
                return Ok(vp.set_registers(&registers, &values.map(|v| v.as_abi()))?);
            }
            // 16-bit real/protected or 32-bit protected mode: apply DS.Base / ES.Base and mask.
            let mut seg_vals = [whp::abi::WHV_REGISTER_VALUE::default(); 2];
            vp.get_registers(
                &[
                    whp::RegisterSegment::Ds.as_abi(),
                    whp::RegisterSegment::Es.as_abi(),
                ],
                &mut seg_vals,
            )?;
            let ds_base = whp::abi::WHV_X64_SEGMENT_REGISTER::from_abi(&seg_vals[0]).Base;
            let es_base = whp::abi::WHV_X64_SEGMENT_REGISTER::from_abi(&seg_vals[1]).Base;
            let mask: u64 = if row.addr_size == 2 {
                0xffff
            } else {
                0xffff_ffff
            };
            let orig = [gps[1], gps[6], gps[7]];
            gps[1] &= mask;
            gps[6] &= mask;
            gps[7] &= mask;
            let done = execute_row(row, &mut gps, rflags, |gva, data, write| {
                let base = if write { es_base } else { ds_base };
                access(
                    vp,
                    ram,
                    &mut last,
                    base.wrapping_add(gva & mask),
                    data,
                    write,
                    &mut bus,
                )
            })?;
            let len = if done { decoded.len as u64 } else { 0 };
            let write_reg = |old: u64, new: u64| {
                if row.addr_size == 2 {
                    (old & !mask) | (new & mask)
                } else {
                    new & mask
                }
            };
            let registers = [R::Rcx, R::Rsi, R::Rdi, R::Rip].map(|r| r.as_abi());
            let values = [
                write_reg(orig[0], gps[1]),
                write_reg(orig[1], gps[6]),
                write_reg(orig[2], gps[7]),
                ctx.Rip.wrapping_add(len),
            ];
            return Ok(vp.set_registers(&registers, &values.map(|v| v.as_abi()))?);
        }
        Action::Xmm(_) => unreachable!(),
    };
    let (dirty_reg, flags_dirty) = execute(op, mem.Gpa, &mut gps, &mut rflags, &mut bus)?;

    let next_rip = ctx.Rip.wrapping_add(decoded.len as u64);
    let mut out_names = Vec::with_capacity(3);
    let mut out_values = Vec::with_capacity(3);
    if let Some(reg) = dirty_reg {
        out_names.push(GP_REGS[reg].as_abi());
        out_values.push(gps[reg].as_abi());
    }
    if flags_dirty {
        out_names.push(R::Rflags.as_abi());
        out_values.push(rflags.as_abi());
    }
    out_names.push(R::Rip.as_abi());
    out_values.push(next_rip.as_abi());
    vp.set_registers(&out_names, &out_values)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const M64: Mode = Mode {
        is_64: true,
        default_op: 4,
        default_addr: 8,
    };
    const M32: Mode = Mode {
        is_64: false,
        default_op: 4,
        default_addr: 4,
    };

    fn run_insn(
        bytes: &[u8],
        mode: Mode,
        gps: &mut [u64; 16],
        rflags: &mut u64,
        mem: &mut [u8],
    ) -> usize {
        let decoded = decode(bytes, mode).unwrap();
        let Action::One(op) = decoded.action else {
            panic!("not a single value")
        };
        execute(op, 0, gps, rflags, |_, data, write| {
            if write {
                mem[..data.len()].copy_from_slice(data);
            } else {
                data.copy_from_slice(&mem[..data.len()]);
            }
            Ok(())
        })
        .unwrap();
        decoded.len
    }

    #[test]
    fn mov_variants_and_zero_extension() {
        let mut gps = [0u64; 16];
        let mut rflags = 2u64;
        let mut mem = [0u8; 8];

        // mov dword ptr [rax], ebx
        gps[3] = 0x1234_5678;
        assert_eq!(
            run_insn(&[0x89, 0x18], M64, &mut gps, &mut rflags, &mut mem),
            2
        );
        assert_eq!(&mem[..4], &0x1234_5678u32.to_le_bytes());

        // mov r9d, dword ptr [rsi] -> zero-extends R9
        gps[9] = 0xffff_ffff_0000_0000;
        assert_eq!(
            run_insn(&[0x44, 0x8b, 0x0e], M64, &mut gps, &mut rflags, &mut mem),
            3
        );
        assert_eq!(gps[9], 0x1234_5678);

        // mov qword ptr [rdi+0x10], r8
        gps[8] = 0x0123_4567_89ab_cdef;
        assert_eq!(
            run_insn(
                &[0x4c, 0x89, 0x47, 0x10],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            4
        );
        assert_eq!(u64::from_le_bytes(mem), 0x0123_4567_89ab_cdef);

        // mov word ptr [rax], 0xbeef
        mem = [0; 8];
        assert_eq!(
            run_insn(
                &[0x66, 0xc7, 0x00, 0xef, 0xbe],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            5
        );
        assert_eq!(&mem[..2], &[0xef, 0xbe]);

        // mov byte ptr [rax], 0x42
        assert_eq!(
            run_insn(&[0xc6, 0x00, 0x42], M64, &mut gps, &mut rflags, &mut mem),
            3
        );
        assert_eq!(mem[0], 0x42);

        // movzx eax, byte ptr [rdx]
        mem[0] = 0xfe;
        gps[0] = 0xffff_ffff_ffff_ffff;
        assert_eq!(
            run_insn(&[0x0f, 0xb6, 0x02], M64, &mut gps, &mut rflags, &mut mem),
            3
        );
        assert_eq!(gps[0], 0xfe);

        // movsx rax, byte ptr [rdx]
        assert_eq!(
            run_insn(
                &[0x48, 0x0f, 0xbe, 0x02],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            4
        );
        assert_eq!(gps[0], (-2i64) as u64);

        // movsxd rax, dword ptr [rdx]
        mem[..4].copy_from_slice(&(-5i32).to_le_bytes());
        assert_eq!(
            run_insn(&[0x48, 0x63, 0x02], M64, &mut gps, &mut rflags, &mut mem),
            3
        );
        assert_eq!(gps[0], (-5i64) as u64);
    }

    #[test]
    fn high_byte_vs_rex_byte_and_moffs() {
        let mut gps = [0u64; 16];
        let mut rflags = 2u64;
        let mut mem = [0u8; 8];

        // mov [rax], ah (no REX: reg=4 -> AH)
        gps[0] = 0xabcd;
        assert_eq!(
            run_insn(&[0x88, 0x20], M64, &mut gps, &mut rflags, &mut mem),
            2
        );
        assert_eq!(mem[0], 0xab);

        // mov [rax], spl (REX=0x40: reg=4 -> SPL)
        gps[4] = 0x77;
        assert_eq!(
            run_insn(&[0x40, 0x88, 0x20], M64, &mut gps, &mut rflags, &mut mem),
            3
        );
        assert_eq!(mem[0], 0x77);

        // mov eax, [moffs32] in 32-bit mode
        mem[..4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        assert_eq!(
            run_insn(
                &[0xa1, 0x00, 0x00, 0xc0, 0xfe],
                M32,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            5
        );
        assert_eq!(gps[0], 0xdead_beef);
    }

    #[test]
    fn alu_test_cmp_xchg_and_sib() {
        let mut gps = [0u64; 16];
        let mut rflags = 2u64;
        let mut mem = [0x0f, 0, 0, 0, 0, 0, 0, 0];

        // or dword ptr [rsp + rcx*4 + 0x10], 0xf0
        assert_eq!(
            run_insn(
                &[0x81, 0x4c, 0x8c, 0x10, 0xf0, 0, 0, 0],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            8
        );
        assert_eq!(mem[0], 0xff);

        // test byte ptr [rax], 0x80 -> ZF=0, SF=1
        assert_eq!(
            run_insn(&[0xf6, 0x00, 0x80], M64, &mut gps, &mut rflags, &mut mem),
            3
        );
        assert_eq!(rflags & FLAG_ZF, 0);
        assert_ne!(rflags & FLAG_SF, 0);

        // cmp dword ptr [rax], 0xff -> ZF=1
        assert_eq!(
            run_insn(
                &[0x81, 0x38, 0xff, 0, 0, 0],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            6
        );
        assert_ne!(rflags & FLAG_ZF, 0);

        // xchg dword ptr [rax], ecx
        gps[1] = 0x22;
        assert_eq!(
            run_insn(&[0x87, 0x08], M64, &mut gps, &mut rflags, &mut mem),
            2
        );
        assert_eq!(gps[1], 0xff);
        assert_eq!(mem[0], 0x22);
    }

    /// Windows copies the registers of a device this way.
    #[test]
    fn an_instruction_can_continue_on_the_next_page() {
        // mov eax, dword ptr [rax+0x24], as Windows has it at the end of a page
        let start = 0xffff_f807_5407_4ffe_u64;
        let memory = |at: u64, part: &mut [u8]| {
            assert_eq!(at & 0xfff, 0, "the first page is known");
            assert_eq!(part.len(), 13);
            part.fill(0xcc);
            part[0] = 0x24;
            Ok(())
        };
        let mut bytes = vec![0x8b, 0x40];
        assert!(decode(&bytes, M64).is_err());
        complete(&mut bytes, start, memory).unwrap();
        assert_eq!(bytes.len(), LONGEST);
        assert_eq!(decode(&bytes, M64).unwrap().len, 3);

        // Everything is missing, and there are two pages to read.
        let mut parts = vec![];
        let mut bytes = vec![];
        let read = |at: u64, part: &mut [u8]| {
            parts.push((at & 0xfff, part.len()));
            Ok(())
        };
        complete(&mut bytes, start, read).unwrap();
        assert_eq!(parts, [(0xffe, 2), (0, 13)]);

        // Without a second page, the bytes of the first one have to do.
        let mut bytes = vec![0x89, 0x18];
        complete(&mut bytes, start, |_, _| bail!("no memory")).unwrap();
        assert_eq!(decode(&bytes, M64).unwrap().len, 2);
        assert!(complete(&mut vec![], start, |_, _| bail!("no memory")).is_err());
    }

    #[test]
    fn rows_of_values() {
        let mut memory: Vec<u8> = (0..=255).cycle().take(8192).collect();
        let mut run = |bytes: &[u8], gps: &mut [u64; 16], flags| {
            let decoded = decode(bytes, M64).unwrap();
            let Action::Row(row) = decoded.action else {
                panic!("not a row")
            };
            let mut exits = 1;
            while !execute_row(row, gps, flags, |at, data, write| {
                let place = &mut memory[at as usize..][..data.len()];
                match write {
                    true => place.copy_from_slice(data),
                    false => data.copy_from_slice(place),
                }
                Ok(())
            })
            .unwrap()
            {
                exits += 1;
            }
            (decoded.len, exits)
        };
        let mut gps = [0; 16];
        // rep movsd
        (gps[1], gps[6], gps[7]) = (1000, 4, 4096);
        assert_eq!(run(&[0xf3, 0xa5], &mut gps, 2), (2, 2));
        assert_eq!((gps[1], gps[6], gps[7]), (0, 4004, 8096));
        // Without rep, rcx stays as it is.
        gps[1] = 77;
        assert_eq!(run(&[0x48, 0xa5], &mut gps, 2), (2, 1));
        assert_eq!((gps[1], gps[6], gps[7]), (77, 4012, 8104));
        // rep stosw, backwards
        (gps[0], gps[1], gps[7]) = (0x1234_abcd, 3, 100);
        assert_eq!(run(&[0xf3, 0x66, 0xab], &mut gps, 2 | FLAG_DF), (3, 1));
        assert_eq!((gps[1], gps[7]), (0, 94));
        // rep movsb of nothing
        assert_eq!(run(&[0xf3, 0xa4], &mut gps, 2), (2, 1));
        assert_eq!((gps[6], gps[7]), (4012, 94));

        assert!((0..4000).all(|i| memory[4096 + i] == (i + 4) as u8));
        assert_eq!(memory[96..102], [0xcd, 0xab, 0xcd, 0xab, 0xcd, 0xab]);
        assert_eq!((memory[95], memory[102]), (95, 102));
        for unsupported in [&[0x64, 0xa5][..], &[0x67, 0xa5]] {
            assert!(decode(unsupported, M64).is_err());
        }
        const M16: Mode = Mode {
            is_64: false,
            default_op: 2,
            default_addr: 2,
        };
        assert!(decode(&[0xa5], M32).is_ok());
        assert!(decode(&[0x67, 0xa5], M32).is_ok());
        assert!(decode(&[0xa5], M16).is_ok());
    }

    #[test]
    fn bit_test_immediate() {
        let mut gps = [0u64; 16];
        let mut rflags = 2u64 | FLAG_ZF;
        let mut mem = [0u8; 8];

        // Exact Windows 7 AHCI instruction: bt dword ptr [rax+0x18], 0x12
        let bt_insn = [0x0f, 0xba, 0x60, 0x18, 0x12];
        let decoded = decode(&bt_insn, M64).unwrap();
        assert_eq!(decoded.len, 5);
        let Action::One(op) = decoded.action else {
            panic!("expected single op")
        };
        let mut wrote = false;
        execute(op, 0, &mut gps, &mut rflags, |_, data, write| {
            if write {
                wrote = true;
            } else {
                data.copy_from_slice(&0u32.to_le_bytes());
            }
            Ok(())
        })
        .unwrap();
        assert!(!wrote);
        assert_eq!(rflags & FLAG_CF, 0);
        assert_ne!(rflags & FLAG_ZF, 0);

        mem[..4].copy_from_slice(&(1u32 << 18).to_le_bytes());
        assert_eq!(run_insn(&bt_insn, M64, &mut gps, &mut rflags, &mut mem), 5);
        assert_ne!(rflags & FLAG_CF, 0);
        assert_ne!(rflags & FLAG_ZF, 0);

        // bts dword ptr [rax], 3 -> sets bit 3, old CF=0
        mem = [0; 8];
        assert_eq!(
            run_insn(
                &[0x0f, 0xba, 0x28, 0x03],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            4
        );
        assert_eq!(rflags & FLAG_CF, 0);
        assert_eq!(u32::from_le_bytes(mem[..4].try_into().unwrap()), 1 << 3);

        // btr dword ptr [rax], 3 -> clears bit 3, old CF=1
        assert_eq!(
            run_insn(
                &[0x0f, 0xba, 0x30, 0x03],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            4
        );
        assert_ne!(rflags & FLAG_CF, 0);
        assert_eq!(u32::from_le_bytes(mem[..4].try_into().unwrap()), 0);

        // btc dword ptr [rax], 5 -> toggles bit 5, old CF=0
        assert_eq!(
            run_insn(
                &[0x0f, 0xba, 0x38, 0x05],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            4
        );
        assert_eq!(rflags & FLAG_CF, 0);
        assert_eq!(u32::from_le_bytes(mem[..4].try_into().unwrap()), 1 << 5);

        // 16-bit operand wraps imm8 mod 16: 0x12 & 15 == 2
        mem = [0; 8];
        mem[..2].copy_from_slice(&(1u16 << 2).to_le_bytes());
        assert_eq!(
            run_insn(
                &[0x66, 0x0f, 0xba, 0x20, 0x12],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            5
        );
        assert_ne!(rflags & FLAG_CF, 0);

        // 64-bit operand (REX.W): bit 37
        mem = (1u64 << 37).to_le_bytes();
        assert_eq!(
            run_insn(
                &[0x48, 0x0f, 0xba, 0x20, 37],
                M64,
                &mut gps,
                &mut rflags,
                &mut mem
            ),
            5
        );
        assert_ne!(rflags & FLAG_CF, 0);

        // Invalid extension /0
        assert!(decode(&[0x0f, 0xba, 0x00, 0x01], M64).is_err());
    }

    #[test]
    fn sse_xmm_load_store() {
        let run_xmm = |bytes: &[u8], val: &mut u128, mem: &mut [u8]| -> (Xmm, usize) {
            let decoded = decode(bytes, M64).unwrap();
            let Action::Xmm(xmm) = decoded.action else {
                panic!("expected Action::Xmm for {bytes:02x?}");
            };
            execute_xmm(xmm, 0, val, |_, data, write| {
                if write {
                    mem[..data.len()].copy_from_slice(data);
                } else {
                    data.copy_from_slice(&mem[..data.len()]);
                }
                Ok(())
            })
            .unwrap();
            (xmm, decoded.len)
        };

        let sample = 0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100u128;
        let mut mem = sample.to_le_bytes();
        let mut val = u128::MAX;

        // Exact GhostBSD failing sequence: movups xmm0/xmm1 load & store.
        let (xmm, len) = run_xmm(&[0x0f, 0x10, 0x04, 0x07], &mut val, &mut mem);
        assert_eq!(
            (xmm, len, val),
            (
                Xmm {
                    reg: 0,
                    size: 16,
                    write: false
                },
                4,
                sample
            )
        );
        val = 0;
        let (xmm, len) = run_xmm(&[0x0f, 0x10, 0x4c, 0x07, 0x10], &mut val, &mut mem);
        assert_eq!(
            (xmm, len, val),
            (
                Xmm {
                    reg: 1,
                    size: 16,
                    write: false
                },
                5,
                sample
            )
        );
        mem = [0; 16];
        let (xmm, len) = run_xmm(&[0x0f, 0x11, 0x04, 0x06], &mut val, &mut mem);
        assert_eq!(
            (xmm, len, u128::from_le_bytes(mem)),
            (
                Xmm {
                    reg: 0,
                    size: 16,
                    write: true
                },
                4,
                sample
            )
        );
        mem = [0; 16];
        let (xmm, len) = run_xmm(&[0x0f, 0x11, 0x4c, 0x06, 0x10], &mut val, &mut mem);
        assert_eq!(
            (xmm, len, u128::from_le_bytes(mem)),
            (
                Xmm {
                    reg: 1,
                    size: 16,
                    write: true
                },
                5,
                sample
            )
        );

        // REX.R high register: movdqu xmm8, [rax] (f3 44 0f 6f 00)
        val = 0;
        let (xmm, len) = run_xmm(&[0xf3, 0x44, 0x0f, 0x6f, 0x00], &mut val, &mut mem);
        assert_eq!(
            (xmm, len, val),
            (
                Xmm {
                    reg: 8,
                    size: 16,
                    write: false
                },
                5,
                sample
            )
        );

        // Scalar/partial loads zero upper bits and stores write exact width.
        val = u128::MAX;
        let (xmm, _) = run_xmm(&[0xf3, 0x0f, 0x10, 0x00], &mut val, &mut mem); // movss load
        assert_eq!(
            (xmm.size, xmm.write, val),
            (4, false, sample & 0xffff_ffff)
        );
        val = u128::MAX;
        let (xmm, _) = run_xmm(&[0xf2, 0x0f, 0x10, 0x00], &mut val, &mut mem); // movsd load
        assert_eq!(
            (xmm.size, xmm.write, val),
            (8, false, sample & u128::from(u64::MAX))
        );
        val = u128::MAX;
        let (xmm, _) = run_xmm(&[0x66, 0x0f, 0x6e, 0x00], &mut val, &mut mem); // movd load
        assert_eq!(
            (xmm.size, xmm.write, val),
            (4, false, sample & 0xffff_ffff)
        );
        val = u128::MAX;
        let (xmm, _) = run_xmm(&[0x66, 0x48, 0x0f, 0x6e, 0x00], &mut val, &mut mem); // movq load (REX.W)
        assert_eq!(
            (xmm.size, xmm.write, val),
            (8, false, sample & u128::from(u64::MAX))
        );
        val = u128::MAX;
        let (xmm, _) = run_xmm(&[0xf3, 0x0f, 0x7e, 0x00], &mut val, &mut mem); // movq xmm, m64
        assert_eq!(
            (xmm.size, xmm.write, val),
            (8, false, sample & u128::from(u64::MAX))
        );

        let mut out = [0xaau8; 16];
        val = sample;
        let (xmm, _) = run_xmm(&[0x66, 0x0f, 0x7e, 0x00], &mut val, &mut out); // movd store
        assert_eq!((xmm.size, xmm.write), (4, true));
        assert_eq!(&out[..4], &sample.to_le_bytes()[..4]);
        assert_eq!(&out[4..], &[0xaa; 12]);

        out = [0xaau8; 16];
        let (xmm, _) = run_xmm(&[0x66, 0x0f, 0xd6, 0x00], &mut val, &mut out); // movq store
        assert_eq!((xmm.size, xmm.write), (8, true));
        assert_eq!(&out[..8], &sample.to_le_bytes()[..8]);
        assert_eq!(&out[8..], &[0xaa; 8]);

        // movaps, movdqa, movntdq, movntdqa
        for (bytes, write) in [
            (&[0x0f, 0x28, 0x00][..], false),
            (&[0x0f, 0x29, 0x00][..], true),
            (&[0x0f, 0x2b, 0x00][..], true),
            (&[0x66, 0x0f, 0x6f, 0x00][..], false),
            (&[0x66, 0x0f, 0x7f, 0x00][..], true),
            (&[0x66, 0x0f, 0xe7, 0x00][..], true),
            (&[0x66, 0x0f, 0x38, 0x2a, 0x00][..], false),
        ] {
            let decoded = decode(bytes, M64).unwrap();
            let Action::Xmm(xmm) = decoded.action else {
                panic!("expected Action::Xmm for {bytes:02x?}");
            };
            assert_eq!(
                xmm,
                Xmm {
                    reg: 0,
                    size: 16,
                    write
                }
            );
        }

        // Unsupported 0x0f and 0x0f 0x38 opcodes error cleanly.
        assert!(decode(&[0x0f, 0x00, 0x00], M64).is_err());
        assert!(decode(&[0x66, 0x0f, 0x38, 0x00, 0x00], M64).is_err());
        assert!(decode(&[0x0f, 0x38, 0x2a, 0x00], M64).is_err());
    }
}
