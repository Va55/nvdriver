//! Runner for GK104 VBIOS display scripts, following MIT-licensed `nouveau`
//! `subdev/bios/init.c`.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Implements the 13 opcodes used by GK104 output and DisplayPort scripts.
//! Unlike `nouveau`, which logs and carries on, anything unexpected stops the
//! script: an unknown opcode, truncated operand, missing context field, failed
//! AUX transfer, or PRI fault (`0xffff_ffff` / `0xbadx_xxxx`) must not turn
//! into a register write.

use nv_rs_abi::NvStatus;

use crate::le;
use crate::rmapi::status::{INVALID_PARAMETER, NOT_SUPPORTED};

use super::bar0_poll::read32_checked;
use super::evo_pushbuf::{EVO_MAX_HEADS, EVO_MAX_SORS};
use super::registers::RegisterIo;
use super::rom_bit::{self, BitTokenId};

const OP_GENERIC_CONDITION: u8 = 0x3a;
const OP_CR: u8 = 0x52;
const OP_CONDITION_TIME: u8 = 0x56;
const OP_ZM_REG_SEQUENCE: u8 = 0x58;
const OP_SUB_DIRECT: u8 = 0x5b;
const OP_COPY_NV_REG: u8 = 0x5f;
const OP_NV_REG: u8 = 0x6e;
const OP_DONE: u8 = 0x71;
const OP_RESUME: u8 = 0x72;
const OP_TIME: u8 = 0x74;
const OP_CONDITION: u8 = 0x75;
const OP_ZM_REG: u8 = 0x7a;
const OP_AUXCH: u8 = 0x98;

/// Flags in the top bits of a script register address.
const REG_ADD_HEAD: u32 = 0x8000_0000;
const REG_ADD_OR: u32 = 0x4000_0000;
/// Only valid together with `REG_ADD_OR`.
const REG_ADD_LINK: u32 = 0x2000_0000;
/// What may remain once the flags are resolved.
const REG_ADDRESS: u32 = 0x00ff_fffc;
const NV_PMC_ENABLE: u32 = 0x0000_0200;

const MAX_HEADS: u8 = EVO_MAX_HEADS as u8;
const MAX_ORS: u8 = EVO_MAX_SORS as u8;
const MAX_AUX_PORTS: u8 = 4;
const SUB_DEPTH: usize = 8;
const INSTRUCTION_BUDGET: u32 = 4096;
const DCB_CONNECTOR_EDP: u8 = 0x47;

pub const STATUS_BAD_SCRIPT: NvStatus = INVALID_PARAMETER;
pub const STATUS_UNSUPPORTED: NvStatus = NOT_SUPPORTED;

/// Register access plus the non-MMIO operations VBIOS display scripts need
/// (delays, VGA CRTC registers, and single-byte DPCD AUX transfers).
pub trait ScriptHost: RegisterIo {
    fn delay_us(&mut self, us: u32);
    /// VGA CRTC register `index` of `head` (8-bit access).
    fn crtc_read(&mut self, head: u8, index: u8) -> Result<u8, NvStatus>;
    fn crtc_write(&mut self, head: u8, index: u8, value: u8) -> Result<(), NvStatus>;
    /// Single-byte DPCD read on DisplayPort AUX `port` (`0..4`).
    fn dpcd_read(&mut self, port: u8, addr: u32) -> Result<u8, NvStatus>;
    /// Single-byte DPCD write on DisplayPort AUX `port` (`0..4`).
    fn dpcd_write(&mut self, port: u8, addr: u32, value: u8) -> Result<(), NvStatus>;
}

/// The output a script is run for. `None` means the script must not need it.
#[derive(Clone, Copy, Debug, Default)]
pub struct ScriptContext {
    pub head: Option<u8>,
    pub or: Option<u8>,
    /// `1` (Link A) or `2` (Link B).
    pub link: Option<u8>,
    pub connector_type: Option<u8>,
    pub aux_port: Option<u8>,
    /// `flags` of the output's DisplayPort info table entry.
    pub dp_flags: Option<u8>,
}

/// Offset of the condition table, from the BIT `I` token.
pub fn condition_table(rom: &[u8]) -> Option<usize> {
    let bit = u32::try_from(rom_bit::locate_validated(rom)?).ok()?;
    let token = rom_bit::find_bit_token(rom, bit, BitTokenId::Init).ok()??;
    let size = usize::from(token.data_size);
    if size < 8 {
        return None;
    }
    let data = usize::try_from(token.data_ptr).ok()?;
    if data == 0 || data.checked_add(size)? > rom.len() {
        return None;
    }
    let table = usize::from(le::get::u16(rom, data.checked_add(6)?)?);
    (table != 0 && table < rom.len()).then_some(table)
}

#[derive(Clone, Copy)]
enum CopyShift {
    Right(u32),
    Left(u32),
}

struct Runner<'a, H: ScriptHost> {
    rom: &'a [u8],
    io: &'a mut H,
    context: ScriptContext,
    conditions: Option<usize>,
    at: usize,
    /// Cleared by a failed condition until `OP_RESUME`.
    execute: bool,
}

/// Runs the VBIOS display script at `start` until `OP_DONE`.
///
/// `start == 0` is a no-op (`Ok(())`) matching VBIOS tables where an unused
/// script slot carries offset `0`.
pub fn run_script<H: ScriptHost>(
    rom: &[u8],
    start: usize,
    context: ScriptContext,
    io: &mut H,
) -> Result<(), NvStatus> {
    if start == 0 {
        return Ok(());
    }
    if start >= rom.len() {
        return Err(STATUS_BAD_SCRIPT);
    }
    let mut runner = Runner {
        rom,
        io,
        context,
        conditions: condition_table(rom),
        at: start,
        execute: true,
    };
    let mut returns = [0usize; SUB_DEPTH];
    let mut depth = 0usize;
    for _ in 0..INSTRUCTION_BUDGET {
        let opcode = runner.byte(0)?;
        match opcode {
            OP_DONE => {
                if depth == 0 {
                    return Ok(());
                }
                depth -= 1;
                runner.at = returns[depth];
            }
            OP_SUB_DIRECT => {
                let target = usize::from(runner.word(1)?);
                let next = runner.at.checked_add(3).ok_or(STATUS_BAD_SCRIPT)?;
                if next > runner.rom.len() {
                    return Err(STATUS_BAD_SCRIPT);
                }
                if target != 0 && target >= runner.rom.len() {
                    return Err(STATUS_BAD_SCRIPT);
                }
                if runner.execute && target != 0 {
                    if depth == SUB_DEPTH {
                        return Err(STATUS_BAD_SCRIPT);
                    }
                    returns[depth] = next;
                    depth += 1;
                    runner.at = target;
                } else {
                    runner.at = next;
                }
            }
            _ => runner.step(opcode)?,
        }
    }
    Err(STATUS_BAD_SCRIPT)
}

impl<H: ScriptHost> Runner<'_, H> {
    fn byte(&self, off: usize) -> Result<u8, NvStatus> {
        let pos = self.at.checked_add(off).ok_or(STATUS_BAD_SCRIPT)?;
        self.rom.get(pos).copied().ok_or(STATUS_BAD_SCRIPT)
    }

    fn word(&self, off: usize) -> Result<u16, NvStatus> {
        let pos = self.at.checked_add(off).ok_or(STATUS_BAD_SCRIPT)?;
        le::get::u16(self.rom, pos).ok_or(STATUS_BAD_SCRIPT)
    }

    fn long(&self, off: usize) -> Result<u32, NvStatus> {
        let pos = self.at.checked_add(off).ok_or(STATUS_BAD_SCRIPT)?;
        le::get::u32(self.rom, pos).ok_or(STATUS_BAD_SCRIPT)
    }

    fn head_index(&self) -> Result<u8, NvStatus> {
        let head = self.context.head.ok_or(STATUS_BAD_SCRIPT)?;
        if head >= MAX_HEADS {
            return Err(STATUS_BAD_SCRIPT);
        }
        Ok(head)
    }

    /// Checks static syntax of a script register operand (no context or I/O).
    fn validate_reg_operand(reg: u32) -> Result<(u32, u32), NvStatus> {
        let masked = reg & !0x3;
        let allowed_flags = REG_ADD_HEAD | REG_ADD_OR | REG_ADD_LINK;
        if (masked & !(allowed_flags | REG_ADDRESS)) != 0 {
            return Err(STATUS_BAD_SCRIPT);
        }
        let flags = masked & allowed_flags;
        // `REG_ADD_LINK` is only valid together with `REG_ADD_OR`.
        if (flags & REG_ADD_LINK) != 0 && (flags & REG_ADD_OR) == 0 {
            return Err(STATUS_BAD_SCRIPT);
        }
        Ok((flags, masked & REG_ADDRESS))
    }

    fn validate_reg_sequence_range(base: u32, count: usize) -> Result<(), NvStatus> {
        if count == 0 {
            return Ok(());
        }
        let last = base
            .checked_add(((count - 1) as u32) * 4)
            .ok_or(STATUS_BAD_SCRIPT)?;
        if (last & !REG_ADDRESS) != 0 {
            return Err(STATUS_BAD_SCRIPT);
        }
        Ok(())
    }

    fn decode_copy_shift(shift: u8) -> Result<CopyShift, NvStatus> {
        // Above 0x80 the shift is leftwards by `0x100 - shift`.
        if shift < 0x80 {
            if shift >= 32 {
                return Err(STATUS_BAD_SCRIPT);
            }
            Ok(CopyShift::Right(u32::from(shift)))
        } else {
            let left = 0x100 - u32::from(shift);
            if left >= 32 {
                return Err(STATUS_BAD_SCRIPT);
            }
            Ok(CopyShift::Left(left))
        }
    }

    /// Applies the head/OR/link flags of a script register address.
    fn address(&self, reg: u32) -> Result<u32, NvStatus> {
        let (flags, mut addr) = Self::validate_reg_operand(reg)?;
        if (flags & REG_ADD_HEAD) != 0 {
            let head = u32::from(self.head_index()?);
            addr = addr.checked_add(head * 0x800).ok_or(STATUS_BAD_SCRIPT)?;
        }
        if (flags & REG_ADD_OR) != 0 {
            let or = self.context.or.ok_or(STATUS_BAD_SCRIPT)?;
            if or >= MAX_ORS {
                return Err(STATUS_BAD_SCRIPT);
            }
            let or_off = u32::from(or) * 0x800;
            addr = addr.checked_add(or_off).ok_or(STATUS_BAD_SCRIPT)?;
            if (flags & REG_ADD_LINK) != 0 {
                let link = self.context.link.ok_or(STATUS_BAD_SCRIPT)?;
                let link_off = match link {
                    1 => 0u32,
                    2 => 0x80,
                    _ => return Err(STATUS_BAD_SCRIPT),
                };
                addr = addr.checked_add(link_off).ok_or(STATUS_BAD_SCRIPT)?;
            }
        }
        if (addr & !REG_ADDRESS) != 0 {
            return Err(STATUS_BAD_SCRIPT);
        }
        Ok(addr)
    }

    fn read_resolved(&mut self, reg: u32) -> Result<u32, NvStatus> {
        read32_checked(self.io, reg)
    }

    fn read(&mut self, reg: u32) -> Result<u32, NvStatus> {
        let reg = self.address(reg)?;
        self.read_resolved(reg)
    }

    fn write_resolved(&mut self, reg: u32, value: u32) -> Result<(), NvStatus> {
        self.io.write32(reg, value)
    }

    /// `reg = (reg & keep) | set`.
    fn modify(&mut self, reg: u32, keep: u32, set: u32) -> Result<(), NvStatus> {
        let reg = self.address(reg)?;
        let value = self.read_resolved(reg)?;
        self.write_resolved(reg, (value & keep) | set)
    }

    fn aux_port(&self) -> Result<u8, NvStatus> {
        let port = self.context.aux_port.ok_or(STATUS_BAD_SCRIPT)?;
        if port >= MAX_AUX_PORTS {
            return Err(STATUS_BAD_SCRIPT);
        }
        Ok(port)
    }

    fn condition_met(&mut self, condition: u8) -> Result<bool, NvStatus> {
        let base = self.conditions.ok_or(STATUS_BAD_SCRIPT)?;
        let entry = base
            .checked_add(usize::from(condition) * 12)
            .ok_or(STATUS_BAD_SCRIPT)?;
        let field = |off: usize| {
            let pos = entry.checked_add(off).ok_or(STATUS_BAD_SCRIPT)?;
            le::get::u32(self.rom, pos).ok_or(STATUS_BAD_SCRIPT)
        };
        let (reg, mask, expected) = (field(0)?, field(4)?, field(8)?);
        Ok((self.read(reg)? & mask) == expected)
    }

    /// Runs one instruction other than `OP_DONE` and `OP_SUB_DIRECT`. While
    /// execution is off, static operand validation (register flags/reserved
    /// bits, copy shifts, 20-bit AUX addresses, generic condition codes) and ROM
    /// bounds are still enforced, while context-dependent lookups and I/O are
    /// skipped so conditional branches for other output types remain skippable.
    fn step(&mut self, opcode: u8) -> Result<(), NvStatus> {
        let run = self.execute;
        let length = match opcode {
            OP_RESUME => {
                self.execute = true;
                1
            }
            OP_NV_REG => {
                let (reg, keep, set) = (self.long(1)?, self.long(5)?, self.long(9)?);
                Self::validate_reg_operand(reg)?;
                if run {
                    self.modify(reg, keep, set)?;
                }
                13
            }
            OP_ZM_REG => {
                let raw_reg = self.long(1)?;
                let value = self.long(5)?;
                Self::validate_reg_operand(raw_reg)?;
                if run {
                    // Force PMC bit 0 only on raw `0x200` (`nouveau` `init_zm_reg`).
                    let force = u32::from(raw_reg == NV_PMC_ENABLE);
                    let reg = self.address(raw_reg)?;
                    self.write_resolved(reg, value | force)?;
                }
                9
            }
            OP_ZM_REG_SEQUENCE => {
                let raw_base = self.long(1)?;
                let count = usize::from(self.byte(5)?);
                let length = 6 + count * 4;
                if self.at.checked_add(length).ok_or(STATUS_BAD_SCRIPT)? > self.rom.len() {
                    return Err(STATUS_BAD_SCRIPT);
                }
                let (_, base_raw) = Self::validate_reg_operand(raw_base)?;
                Self::validate_reg_sequence_range(base_raw, count)?;
                if run && count > 0 {
                    let base = self.address(raw_base)?;
                    Self::validate_reg_sequence_range(base, count)?;
                    for i in 0..count {
                        let value = self.long(6 + i * 4)?;
                        self.write_resolved(base + (i as u32) * 4, value)?;
                    }
                }
                length
            }
            OP_COPY_NV_REG => {
                let src = self.long(1)?;
                let shift = Self::decode_copy_shift(self.byte(5)?)?;
                let mask = self.long(6)?;
                let xor = self.long(10)?;
                let dst = self.long(14)?;
                let keep = self.long(18)?;
                Self::validate_reg_operand(src)?;
                Self::validate_reg_operand(dst)?;
                if run {
                    let raw = self.read(src)?;
                    let shifted = match shift {
                        CopyShift::Right(r) => raw >> r,
                        CopyShift::Left(l) => raw << l,
                    };
                    let set = (shifted & mask) ^ xor;
                    self.modify(dst, keep, set)?;
                }
                22
            }
            OP_TIME => {
                if run {
                    let us = u32::from(self.word(1)?);
                    self.io.delay_us(us);
                }
                3
            }
            OP_CONDITION => {
                if run && !self.condition_met(self.byte(1)?)? {
                    self.execute = false;
                }
                2
            }
            OP_CONDITION_TIME => {
                if run {
                    let condition = self.byte(1)?;
                    let polls = (u32::from(self.byte(2)?) * 50).min(100);
                    let mut met = false;
                    for _ in 0..polls {
                        if self.condition_met(condition)? {
                            met = true;
                            break;
                        }
                        self.io.delay_us(20_000);
                    }
                    self.execute = met;
                }
                3
            }
            OP_GENERIC_CONDITION => {
                let cond = self.byte(1)?;
                let size = self.byte(2)?;
                if size != 0 || !matches!(cond, 0 | 1 | 2 | 5 | 7) {
                    return Err(STATUS_UNSUPPORTED);
                }
                if run {
                    self.execute = match cond {
                        0 => {
                            self.context.connector_type.ok_or(STATUS_BAD_SCRIPT)?
                                == DCB_CONNECTOR_EDP
                        }
                        flag @ (1 | 2) => {
                            (self.context.dp_flags.ok_or(STATUS_BAD_SCRIPT)? & flag) != 0
                        }
                        5 => {
                            let port = self.aux_port()?;
                            (self.io.dpcd_read(port, 0x0d)? & 1) != 0
                        }
                        7 => false,
                        _ => return Err(STATUS_UNSUPPORTED),
                    };
                }
                3
            }
            OP_AUXCH => {
                let address = self.long(1)?;
                let count = usize::from(self.byte(5)?);
                let length = 6 + count * 2;
                if self.at.checked_add(length).ok_or(STATUS_BAD_SCRIPT)? > self.rom.len() {
                    return Err(STATUS_BAD_SCRIPT);
                }
                if address >= (1 << 20) {
                    return Err(STATUS_BAD_SCRIPT);
                }
                if run && count > 0 {
                    let port = self.aux_port()?;
                    for i in 0..count {
                        let (keep, set) = (self.byte(6 + i * 2)?, self.byte(7 + i * 2)?);
                        let value = (self.io.dpcd_read(port, address)? & keep) | set;
                        self.io.dpcd_write(port, address, value)?;
                    }
                }
                length
            }
            OP_CR => {
                if run {
                    let head = self.head_index()?;
                    let (index, keep, set) = (self.byte(1)?, self.byte(2)?, self.byte(3)?);
                    let value = (self.io.crtc_read(head, index)? & keep) | set;
                    self.io.crtc_write(head, index, value)?;
                }
                4
            }
            _ => return Err(STATUS_UNSUPPORTED),
        };
        let next = self.at.checked_add(length).ok_or(STATUS_BAD_SCRIPT)?;
        if next > self.rom.len() {
            return Err(STATUS_BAD_SCRIPT);
        }
        self.at = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::rmapi::status::INVALID_STATE;
    use std::vec;
    use std::vec::Vec;

    struct Host {
        /// Value returned by every register read.
        value: u32,
        writes: Vec<(u32, u32)>,
        delayed_us: u64,
        crtc: Vec<(u8, u8, u8)>,
        dpcd_val: u8,
        dpcd_writes: Vec<(u8, u32, u8)>,
    }

    impl Host {
        fn new(value: u32) -> Self {
            Self {
                value,
                writes: Vec::new(),
                delayed_us: 0,
                crtc: Vec::new(),
                dpcd_val: 0,
                dpcd_writes: Vec::new(),
            }
        }
    }

    impl RegisterIo for Host {
        fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
            Ok(self.value)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            Ok(())
        }
    }

    impl ScriptHost for Host {
        fn delay_us(&mut self, us: u32) {
            self.delayed_us += u64::from(us);
        }

        fn crtc_read(&mut self, _: u8, _: u8) -> Result<u8, NvStatus> {
            Ok(0xf0)
        }

        fn crtc_write(&mut self, head: u8, index: u8, value: u8) -> Result<(), NvStatus> {
            self.crtc.push((head, index, value));
            Ok(())
        }

        fn dpcd_read(&mut self, _: u8, _: u32) -> Result<u8, NvStatus> {
            Ok(self.dpcd_val)
        }

        fn dpcd_write(&mut self, port: u8, addr: u32, value: u8) -> Result<(), NvStatus> {
            self.dpcd_writes.push((port, addr, value));
            Ok(())
        }
    }

    const START: usize = 0x200;

    /// A ROM with a BIT table, one condition (`R[0x1000] & 0xf == 1`), and `code`
    /// at `START`.
    fn rom(code: &[u8]) -> Vec<u8> {
        let mut rom = vec![0u8; 0x400];
        rom[0x10..0x16].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[0x18] = 12; // header size
        rom[0x19] = 6; // entry size
        rom[0x1a] = 1; // entries
        rom[0x1b] = rom[0x10..0x1b]
            .iter()
            .fold(0u8, |sum, &b| sum.wrapping_sub(b));
        rom[0x1c..0x22].copy_from_slice(&[b'I', 1, 8, 0, 0x40, 0]);
        rom[0x46..0x48].copy_from_slice(&0x60u16.to_le_bytes());
        for (i, word) in [0x1000u32, 0xf, 1].iter().enumerate() {
            rom[0x60 + i * 4..0x64 + i * 4].copy_from_slice(&word.to_le_bytes());
        }
        rom[START..START + code.len()].copy_from_slice(code);
        rom
    }

    fn zm(reg: u32, value: u32) -> Vec<u8> {
        let mut op = vec![OP_ZM_REG];
        op.extend_from_slice(&reg.to_le_bytes());
        op.extend_from_slice(&value.to_le_bytes());
        op
    }

    fn run(code: &[u8], context: ScriptContext, host: &mut Host) -> Result<(), NvStatus> {
        run_script(&rom(code), START, context, host)
    }

    const SOR2: ScriptContext = ScriptContext {
        head: Some(1),
        or: Some(2),
        link: Some(2),
        connector_type: Some(0x46),
        aux_port: Some(1),
        dp_flags: Some(1),
    };

    #[test]
    fn condition_table_comes_from_the_init_token() {
        assert_eq!(condition_table(&rom(&[])), Some(0x60));
        assert_eq!(condition_table(&[0u8; 64]), None);

        // Null Init-token payload pointer (`data_ptr == 0`) is rejected even if
        // ROM header bytes at offset 6..8 hold a non-zero value.
        let mut null_ptr = rom(&[]);
        null_ptr[6..8].copy_from_slice(&0x60u16.to_le_bytes());
        null_ptr[0x20..0x22].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(condition_table(&null_ptr), None);
    }

    #[test]
    fn address_flags_select_head_output_and_link() {
        let mut code = zm(0x8061_6600, 1);
        code.extend(zm(0x6061_c10c, 2));
        code.extend(zm(0x4061_c00c, 3));
        code.extend(zm(0x200, 4));
        code.push(OP_DONE);
        let mut host = Host::new(0);
        assert_eq!(run(&code, SOR2, &mut host), Ok(()));
        assert_eq!(
            host.writes,
            [(0x61_6e00, 1), (0x61_d18c, 2), (0x61_d00c, 3), (0x200, 5)]
        );
        // Without an output the flagged address is refused, not written.
        let mut host = Host::new(0);
        assert_eq!(
            run(&code, ScriptContext::default(), &mut host),
            Err(STATUS_BAD_SCRIPT)
        );
        assert!(host.writes.is_empty());

        // Invalid link (must be 1 or 2) and out-of-range head are refused.
        let bad_link = ScriptContext {
            link: Some(3),
            ..SOR2
        };
        assert_eq!(run(&code, bad_link, &mut host), Err(STATUS_BAD_SCRIPT));
        let bad_head = ScriptContext {
            head: Some(4),
            ..SOR2
        };
        assert_eq!(run(&code, bad_head, &mut host), Err(STATUS_BAD_SCRIPT));
    }

    #[test]
    fn a_failed_condition_skips_until_resume_and_subroutines_return() {
        // condition 0; write A; resume; sub_direct; write C; done; sub: write B; done
        let mut code = vec![OP_CONDITION, 0];
        code.extend(zm(0x100, 0xa));
        code.push(OP_RESUME);
        let sub_at = START + code.len() + 3 + 9 + 1;
        code.push(OP_SUB_DIRECT);
        code.extend_from_slice(&(sub_at as u16).to_le_bytes());
        code.extend(zm(0x300, 0xc));
        code.push(OP_DONE);
        code.extend(zm(0x2000, 0xb));
        code.push(OP_DONE);

        let mut host = Host::new(0);
        assert_eq!(run(&code, SOR2, &mut host), Ok(()));
        assert_eq!(host.writes, [(0x2000, 0xb), (0x300, 0xc)]);
        let mut host = Host::new(1);
        assert_eq!(run(&code, SOR2, &mut host), Ok(()));
        assert_eq!(host.writes, [(0x100, 0xa), (0x2000, 0xb), (0x300, 0xc)]);
    }

    #[test]
    fn modify_copy_sequence_time_crtc_and_auxch() {
        let mut code = vec![OP_NV_REG];
        for word in [0x400u32, 0xffff_00ff, 0x1200] {
            code.extend_from_slice(&word.to_le_bytes());
        }
        code.push(OP_COPY_NV_REG);
        code.extend_from_slice(&0x500u32.to_le_bytes());
        code.push(4); // shift right
        for word in [0xffu32, 0x1, 0x600, 0xffff_0000] {
            code.extend_from_slice(&word.to_le_bytes());
        }
        code.push(OP_ZM_REG_SEQUENCE);
        code.extend_from_slice(&0x8061_6600u32.to_le_bytes());
        code.push(2);
        code.extend_from_slice(&0x11u32.to_le_bytes());
        code.extend_from_slice(&0x22u32.to_le_bytes());
        code.push(OP_AUXCH);
        code.extend_from_slice(&0x0102u32.to_le_bytes());
        code.push(1);
        code.extend_from_slice(&[0x0f, 0x30]);
        code.extend_from_slice(&[OP_TIME, 0x10, 0x27, OP_CR, 0x44, 0x0f, 0x03, OP_DONE]);

        let mut host = Host::new(0xabcd_5670);
        host.dpcd_val = 0xa5;
        assert_eq!(run(&code, SOR2, &mut host), Ok(()));
        assert_eq!(
            host.writes,
            [
                (0x400, 0xabcd_1270),
                (0x600, 0xabcd_0066),
                (0x61_6e00, 0x11),
                (0x61_6e04, 0x22),
            ]
        );
        assert_eq!(host.dpcd_writes, [(1, 0x0102, 0x35)]);
        assert_eq!(host.delayed_us, 10_000);
        assert_eq!(host.crtc, [(1, 0x44, 0x03)]);
    }

    #[test]
    fn condition_time_generic_condition_and_pri_faults() {
        // Retry 0 performs zero polls, incurs no delay, and disables execution
        // (matching `nouveau` `init_condition_time`).
        let mut code = vec![OP_CONDITION_TIME, 0, 0];
        code.extend(zm(0x100, 0xaa));
        code.push(OP_DONE);
        let mut host = Host::new(1);
        assert_eq!(run(&code, SOR2, &mut host), Ok(()));
        assert!(host.writes.is_empty());
        assert_eq!(host.delayed_us, 0);

        // Nonzero retry polls and keeps execution enabled when condition holds.
        let mut code = vec![OP_CONDITION_TIME, 0, 1];
        code.extend(zm(0x100, 0xaa));
        code.push(OP_DONE);
        let mut host = Host::new(1);
        assert_eq!(run(&code, SOR2, &mut host), Ok(()));
        assert_eq!(host.writes, [(0x100, 0xaa)]);
        assert_eq!(host.delayed_us, 0);

        // Generic condition 5 checks DPCD 0x0d bit 0 via ScriptHost.
        let mut code = vec![OP_GENERIC_CONDITION, 5, 0];
        code.extend(zm(0x100, 0xbb));
        code.push(OP_DONE);
        let mut host = Host::new(0);
        host.dpcd_val = 1;
        assert_eq!(run(&code, SOR2, &mut host), Ok(()));
        assert_eq!(host.writes, [(0x100, 0xbb)]);

        // Non-zero size on OP_GENERIC_CONDITION is refused instead of desyncing.
        let bad_gc = [OP_GENERIC_CONDITION, 0, 2, 0, 0, OP_DONE];
        assert_eq!(run(&bad_gc, SOR2, &mut host), Err(STATUS_UNSUPPORTED));

        // PRI fault on a condition read fails closed with INVALID_STATE.
        let mut bad_host = Host::new(0xbadf_1100);
        assert_eq!(
            run(&[OP_CONDITION, 0, OP_DONE], SOR2, &mut bad_host),
            Err(INVALID_STATE)
        );
    }

    #[test]
    fn unexpected_input_and_truncated_skipped_ops_stop_the_script() {
        let mut host = Host::new(0);
        assert_eq!(run(&[0x79], SOR2, &mut host), Err(STATUS_UNSUPPORTED));
        assert_eq!(
            run(&[OP_GENERIC_CONDITION, 4, 0], SOR2, &mut host),
            Err(STATUS_UNSUPPORTED)
        );
        // OP_CR requires head in ScriptContext (must not fall back to 0).
        let cr = [OP_CR, 0x44, 0x0f, 0x03, OP_DONE];
        assert_eq!(
            run(&cr, ScriptContext::default(), &mut host),
            Err(STATUS_BAD_SCRIPT)
        );
        // Truncated skipped instruction at end of ROM is refused.
        let mut short_rom = rom(&[OP_CONDITION, 0, OP_ZM_REG, 0x00]);
        short_rom.truncate(START + 4);
        assert_eq!(
            run_script(&short_rom, START, SOR2, &mut host),
            Err(STATUS_BAD_SCRIPT)
        );
        // Calls itself forever.
        let code = [OP_SUB_DIRECT, 0x00, 0x02];
        assert_eq!(run(&code, SOR2, &mut host), Err(STATUS_BAD_SCRIPT));
        assert!(host.writes.is_empty());
        assert_eq!(run_script(&rom(&[]), 0, SOR2, &mut host), Ok(()));
    }

    #[test]
    fn pmc_force_matches_nouveau_and_truncated_counted_ops_do_no_writes() {
        // OP_ZM_REG checks the raw operand (0x201 does not force bit 0), and
        // OP_ZM_REG_SEQUENCE never forces PMC bit 0.
        let mut code = zm(0x201, 0);
        code.push(OP_ZM_REG_SEQUENCE);
        code.extend_from_slice(&0x200u32.to_le_bytes());
        code.push(1);
        code.extend_from_slice(&0u32.to_le_bytes());
        code.push(OP_DONE);
        let mut host = Host::new(0);
        assert_eq!(run(&code, SOR2, &mut host), Ok(()));
        assert_eq!(host.writes, [(0x200, 0), (0x200, 0)]);

        // Truncated OP_ZM_REG_SEQUENCE (count 2, only 1 value present) performs 0 writes.
        let mut seq = vec![OP_ZM_REG_SEQUENCE];
        seq.extend_from_slice(&0x1000u32.to_le_bytes());
        seq.push(2);
        seq.extend_from_slice(&0x11u32.to_le_bytes());
        let mut short_seq = rom(&seq);
        short_seq.truncate(START + seq.len());
        let mut host = Host::new(0);
        assert_eq!(
            run_script(&short_seq, START, SOR2, &mut host),
            Err(STATUS_BAD_SCRIPT)
        );
        assert!(host.writes.is_empty());

        // Truncated OP_AUXCH (count 2, only 1 mask/set pair present) performs 0 DPCD writes.
        let mut aux = vec![OP_AUXCH];
        aux.extend_from_slice(&0x0102u32.to_le_bytes());
        aux.push(2);
        aux.extend_from_slice(&[0x0f, 0x30]);
        let mut short_aux = rom(&aux);
        short_aux.truncate(START + aux.len());
        let mut host = Host::new(0);
        assert_eq!(
            run_script(&short_aux, START, SOR2, &mut host),
            Err(STATUS_BAD_SCRIPT)
        );
        assert!(host.dpcd_writes.is_empty());
    }

    #[test]
    fn reserved_register_bits_overflow_and_bad_copy_shifts_are_refused() {
        let ctx = ScriptContext {
            head: Some(1),
            or: Some(0),
            link: Some(1),
            aux_port: Some(0),
            ..ScriptContext::default()
        };
        // Reserved-bit carry (0xbfff_f800 + head*0x800 would synthesize REG_ADD_OR),
        // offset overflow past REG_ADDRESS, and REG_ADD_LINK without REG_ADD_OR.
        for bad_reg in [0xbfff_f800u32, 0x80ff_f800, 0x2000_0100] {
            let mut code = zm(bad_reg, 0xaa);
            code.push(OP_DONE);
            let mut host = Host::new(0);
            assert_eq!(run(&code, ctx, &mut host), Err(STATUS_BAD_SCRIPT));
            assert!(host.writes.is_empty());
        }

        // OP_COPY_NV_REG rejects shifts >= 32 in either direction before any write.
        for bad_shift in [32u8, 0x7f, 0x80, 0xe0] {
            let mut code = vec![OP_COPY_NV_REG];
            code.extend_from_slice(&0x500u32.to_le_bytes());
            code.push(bad_shift);
            for word in [0xffu32, 0x1, 0x600, 0xffff_0000] {
                code.extend_from_slice(&word.to_le_bytes());
            }
            code.push(OP_DONE);
            let mut host = Host::new(0x1234);
            assert_eq!(run(&code, ctx, &mut host), Err(STATUS_BAD_SCRIPT));
            assert!(host.writes.is_empty());
        }
    }

    #[test]
    fn skipped_instructions_validate_static_operands_and_generic_conditions() {
        // Skipped OP_ZM_REG with orphan REG_ADD_LINK fails before OP_RESUME.
        let mut bad_zm = vec![OP_GENERIC_CONDITION, 7, 0];
        bad_zm.extend(zm(0x2000_0100, 0xaa));
        bad_zm.push(OP_RESUME);
        bad_zm.extend(zm(0x100, 0xbb));
        bad_zm.push(OP_DONE);
        let mut host = Host::new(0);
        assert_eq!(run(&bad_zm, SOR2, &mut host), Err(STATUS_BAD_SCRIPT));
        assert!(host.writes.is_empty());

        // Skipped OP_NV_REG with reserved register bits fails before OP_RESUME.
        let mut bad_nv = vec![OP_GENERIC_CONDITION, 7, 0, OP_NV_REG];
        for word in [0xbfff_f800u32, 0xffff_ffff, 0x1] {
            bad_nv.extend_from_slice(&word.to_le_bytes());
        }
        bad_nv.push(OP_RESUME);
        bad_nv.extend(zm(0x100, 0xbb));
        bad_nv.push(OP_DONE);
        assert_eq!(run(&bad_nv, SOR2, &mut host), Err(STATUS_BAD_SCRIPT));
        assert!(host.writes.is_empty());

        // Skipped OP_ZM_REG_SEQUENCE with orphan REG_ADD_LINK fails before OP_RESUME.
        let mut bad_seq = vec![OP_GENERIC_CONDITION, 7, 0, OP_ZM_REG_SEQUENCE];
        bad_seq.extend_from_slice(&0x2000_0100u32.to_le_bytes());
        bad_seq.push(1);
        bad_seq.extend_from_slice(&0x11u32.to_le_bytes());
        bad_seq.push(OP_RESUME);
        bad_seq.extend(zm(0x100, 0xbb));
        bad_seq.push(OP_DONE);
        assert_eq!(run(&bad_seq, SOR2, &mut host), Err(STATUS_BAD_SCRIPT));
        assert!(host.writes.is_empty());

        // Skipped OP_COPY_NV_REG with invalid shift fails before OP_RESUME.
        let mut bad_copy = vec![OP_GENERIC_CONDITION, 7, 0, OP_COPY_NV_REG];
        bad_copy.extend_from_slice(&0x500u32.to_le_bytes());
        bad_copy.push(32);
        for word in [0xffu32, 0x1, 0x600, 0xffff_0000] {
            bad_copy.extend_from_slice(&word.to_le_bytes());
        }
        bad_copy.push(OP_RESUME);
        bad_copy.extend(zm(0x100, 0xbb));
        bad_copy.push(OP_DONE);
        assert_eq!(run(&bad_copy, SOR2, &mut host), Err(STATUS_BAD_SCRIPT));
        assert!(host.writes.is_empty());

        // Skipped OP_AUXCH with >= 20-bit DPCD address fails before OP_RESUME.
        let mut bad_aux = vec![OP_GENERIC_CONDITION, 7, 0, OP_AUXCH];
        bad_aux.extend_from_slice(&0x0010_0000u32.to_le_bytes());
        bad_aux.push(1);
        bad_aux.extend_from_slice(&[0xff, 0x01]);
        bad_aux.push(OP_RESUME);
        bad_aux.extend(zm(0x100, 0xbb));
        bad_aux.push(OP_DONE);
        assert_eq!(run(&bad_aux, SOR2, &mut host), Err(STATUS_BAD_SCRIPT));
        assert!(host.writes.is_empty());

        // Skipped unsupported generic condition (code 4) fails before OP_RESUME.
        let mut bad_gc = vec![OP_GENERIC_CONDITION, 7, 0];
        bad_gc.extend_from_slice(&[OP_GENERIC_CONDITION, 4, 0, OP_RESUME]);
        bad_gc.extend(zm(0x100, 0xbb));
        bad_gc.push(OP_DONE);
        assert_eq!(run(&bad_gc, SOR2, &mut host), Err(STATUS_UNSUPPORTED));
        assert!(host.writes.is_empty());

        // Valid skipped OP_AUXCH does not require aux_port in ScriptContext.
        let mut skip_aux = vec![OP_GENERIC_CONDITION, 7, 0, OP_AUXCH];
        skip_aux.extend_from_slice(&0x0102u32.to_le_bytes());
        skip_aux.push(1);
        skip_aux.extend_from_slice(&[0x0f, 0x30]);
        skip_aux.push(OP_RESUME);
        skip_aux.extend(zm(0x100, 0xcc));
        skip_aux.push(OP_DONE);
        let no_aux = ScriptContext {
            aux_port: None,
            ..SOR2
        };
        assert_eq!(run(&skip_aux, no_aux, &mut host), Ok(()));
        assert_eq!(host.writes, [(0x100, 0xcc)]);
        assert!(host.dpcd_writes.is_empty());
    }
}
