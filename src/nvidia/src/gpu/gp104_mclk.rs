// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! GP104 (Tesla P4, GDDR5) 4-FBP memory-clock geometry, P8/P0 PLL targets, and
//! expansion-ROM-aware VBIOS Memory Clock Table 1.1 shadow-script planner.
//!
//! `[O]` Stock 580.178.04 Tesla P4 (`10de:1bb3`, VBIOS `86.04.55.00.01`) BAR0
//! captures in [`super::gm107_clock`] and `board.rom` BIT `P`/`M`/`I`.
//! `[A]` Reuses [`super::vbios_image::VbiosImage`], [`super::gm107_clock`],
//! and [`super::gp106_mclk`] shadow-script plan types.

use super::gm107_clock::{self, MemoryClockRoute, MemoryClockState};
use super::gp106_mclk::{
    empty_plan, ClockTablePlan, MemStrap, ShadowScript, CMD_PRIV_MAX, DELAY_PRIV_MAX,
    FBPA_050_BASE, FBP_STRIDE, MAX_SHADOW_OPS,
};
use super::rom_bit::BitTokenId;
use super::vbios_image::{VbiosError, VbiosImage};
use nv_rs_abi::NvStatus;

pub const PCI_ID_TESLA_P4: u32 = 0x1bb3_10de;
pub const FBP_COUNT: usize = 4;
pub const FBPA_TRAINING_STATUS_BASE: u32 = 0x0090_0974;
pub const MCLK_P8_KHZ: u32 = 405_000;
pub const MCLK_P0_KHZ: u32 = 2_999_700;
pub const MCLK_P0_NOMINAL_KHZ: u32 = 3_003_000;
pub const MAX_MEM_CLOCK_RANGES: usize = 16;

const INV: NvStatus = NvStatus::INVALID_ARGUMENT;
const NS: NvStatus = NvStatus::NOT_SUPPORTED;
const UNR: NvStatus = NvStatus(0xffff);

pub const fn fbpa_050_reg(fbp: usize) -> Option<u32> {
    if fbp < FBP_COUNT {
        Some(FBPA_050_BASE + (fbp as u32) * FBP_STRIDE)
    } else {
        None
    }
}
pub const fn fbpa_training_status_reg(fbp: usize) -> Option<u32> {
    if fbp < FBP_COUNT {
        Some(FBPA_TRAINING_STATUS_BASE + (fbp as u32) * FBP_STRIDE)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104MclkPllTarget {
    pub crystal_strap: u32,
    pub memory_source: u32,
    pub reference_source: u32,
    pub reference_pll_control: u32,
    pub reference_pll_coeff: u32,
    pub reference_pll_mode: u32,
    pub reference_pll_fraction: u32,
    pub memory_pll_control: Option<u32>,
    pub memory_pll_coeff: Option<u32>,
}

pub const TESLA_P4_P8_PLL: Gp104MclkPllTarget = Gp104MclkPllTarget {
    crystal_strap: 0x0040_0080,
    memory_source: 0x1111,
    reference_source: 0,
    reference_pll_control: 0x2003_0001,
    reference_pll_coeff: 0x0004_3b01,
    reference_pll_mode: 0x300,
    reference_pll_fraction: 0x1000_0006,
    memory_pll_control: None,
    memory_pll_coeff: None,
};

pub const TESLA_P4_P0_PLL: Gp104MclkPllTarget = Gp104MclkPllTarget {
    crystal_strap: 0x0040_0080,
    memory_source: 0x12,
    reference_source: 0,
    reference_pll_control: 0x2003_0001,
    reference_pll_coeff: 0x0005_3201,
    reference_pll_mode: 0x300,
    reference_pll_fraction: 0x0000_0004,
    memory_pll_control: Some(0x9803_0001),
    memory_pll_coeff: Some(0x0001_0b01),
};

impl Gp104MclkPllTarget {
    pub fn decode_state(self) -> Option<MemoryClockState> {
        gm107_clock::live_mclk_state(|reg| match reg {
            0x10_1000 => Some(self.crystal_strap),
            0x13_73f4 => Some(self.memory_source),
            0x13_7320 => Some(self.reference_source),
            0x13_2020 => Some(self.reference_pll_control),
            0x13_2024 => Some(self.reference_pll_coeff),
            0x13_202c => Some(self.reference_pll_mode),
            0x13_2030 => Some(self.reference_pll_fraction),
            0x13_2000 => self.memory_pll_control,
            0x13_2004 => self.memory_pll_coeff,
            _ => None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gp104MclkOperatingPoint {
    IdleP8,
    LoadP0,
    Intermediate,
}

/// Classifies a decoded [`MemoryClockState`] for Tesla P4 GDDR5 (`405 MHz` P8 vs `2999.7–3003 MHz` P0).
pub const fn classify_tesla_p4_mclk_state(state: &MemoryClockState) -> Gp104MclkOperatingPoint {
    match state.route {
        MemoryClockRoute::ReferencePll
            if state.mclk_khz >= 380_000 && state.mclk_khz <= 430_000 =>
        {
            Gp104MclkOperatingPoint::IdleP8
        }
        MemoryClockRoute::CascadedMemoryPll
            if state.mclk_khz >= 2_900_000 && state.mclk_khz <= 3_100_000 =>
        {
            Gp104MclkOperatingPoint::LoadP0
        }
        _ => Gp104MclkOperatingPoint::Intermediate,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104MemClockRange {
    pub min_mhz: u16,
    pub max_mhz: u16,
    pub delay_script_ptr: u32,
    pub cmd_script_ptr: u32,
    pub delay_priv_index: Option<u8>,
    pub cmd_priv_index: Option<u8>,
}

impl Gp104MemClockRange {
    pub const EMPTY: Self = Self {
        min_mhz: 0,
        max_mhz: 0,
        delay_script_ptr: 0,
        cmd_script_ptr: 0,
        delay_priv_index: None,
        cmd_priv_index: None,
    };
    pub const fn contains_mhz(self, mhz: u16) -> bool {
        self.max_mhz != 0 && mhz >= self.min_mhz && mhz <= self.max_mhz
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gp104ClockTable {
    pub plan: ClockTablePlan,
    pub ranges: [Gp104MemClockRange; MAX_MEM_CLOCK_RANGES],
    pub range_count: usize,
}

impl Gp104ClockTable {
    pub const EMPTY: Self = Self {
        plan: empty_plan(),
        ranges: [Gp104MemClockRange::EMPTY; MAX_MEM_CLOCK_RANGES],
        range_count: 0,
    };

    /// Resets every field in place without returning a 360-byte aggregate by value.
    pub fn init_empty(&mut self) {
        self.plan.mem = MemStrap {
            data_count: 0,
            xlat_ptr: 0,
        };
        (
            self.plan.condition_table_ptr,
            self.plan.op_count,
            self.range_count,
        ) = (0, 0, 0);
        clear_tail(self, 0, 0);
    }

    pub fn range_for_mhz(&self, mhz: u16) -> Option<Gp104MemClockRange> {
        self.ranges
            .iter()
            .take(self.range_count)
            .copied()
            .find(|r| r.contains_mhz(mhz))
    }
}

#[inline(never)]
fn clear_tail(t: &mut Gp104ClockTable, op_start: usize, range_start: usize) {
    for op in t.plan.ops.iter_mut().skip(op_start) {
        (op.ptr, op.cmd, op.priv_index) = (0, false, 0);
    }
    for r in t.ranges.iter_mut().skip(range_start) {
        *r = Gp104MemClockRange::EMPTY;
    }
}

fn map_err(err: VbiosError) -> NvStatus {
    match err {
        VbiosError::Absent | VbiosError::Version => NS,
        VbiosError::Unread => UNR,
        VbiosError::Bounds => INV,
    }
}
fn add(b: u32, d: u32) -> Result<u32, NvStatus> {
    b.checked_add(d).ok_or(INV)
}
fn r8<R: FnMut(u32) -> Option<u32>>(i: &mut VbiosImage<R>, b: u32, d: u32) -> Result<u8, NvStatus> {
    i.u8(add(b, d)?).map_err(map_err)
}
fn r16<R: FnMut(u32) -> Option<u32>>(
    i: &mut VbiosImage<R>,
    b: u32,
    d: u32,
) -> Result<u16, NvStatus> {
    i.u16(add(b, d)?).map_err(map_err)
}
fn r32<R: FnMut(u32) -> Option<u32>>(
    i: &mut VbiosImage<R>,
    b: u32,
    d: u32,
) -> Result<u32, NvStatus> {
    i.u32(add(b, d)?).map_err(map_err)
}

fn val_list<R: FnMut(u32) -> Option<u32>>(
    i: &mut VbiosImage<R>,
    table: u32,
    off: u32,
    cnt: usize,
) -> Result<Option<u32>, NvStatus> {
    let raw = r32(i, table, off)?;
    if raw == 0 {
        return Ok(None);
    }
    let ptr = i.relocate(raw).map_err(map_err)?;
    if cnt > 0 {
        let last = u32::try_from(cnt - 1)
            .ok()
            .and_then(|n| n.checked_mul(4))
            .ok_or(INV)?;
        let _ = r32(i, ptr, last)?;
    }
    Ok(Some(ptr))
}

fn res_scr<R: FnMut(u32) -> Option<u32>>(
    i: &mut VbiosImage<R>,
    list: Option<u32>,
    idx: usize,
    cnt: usize,
) -> Result<u32, NvStatus> {
    let base = list.ok_or(NS)?;
    if idx >= cnt {
        return Err(INV);
    }
    let raw = r32(i, base, (idx as u32) * 4)?;
    if raw == 0 {
        return Ok(0);
    }
    let ptr = i.relocate(raw).map_err(map_err)?;
    let _ = r8(i, ptr, 0)?;
    Ok(ptr)
}

struct OpBank<const N: usize> {
    ptrs: [u32; N],
    len: usize,
    max: usize,
    cmd: bool,
}

impl<const N: usize> OpBank<N> {
    const fn new(max: usize, cmd: bool) -> Self {
        Self {
            ptrs: [0; N],
            len: 0,
            max,
            cmd,
        }
    }
    fn push(
        &mut self,
        ops: &mut [ShadowScript; MAX_SHADOW_OPS],
        op_cnt: &mut usize,
        ptr: u32,
    ) -> Result<u8, NvStatus> {
        for (i, &existing) in self.ptrs.iter().enumerate().take(self.len) {
            if existing == ptr {
                return Ok(i as u8);
            }
        }
        if self.len > self.max || self.len >= self.ptrs.len() || *op_cnt >= MAX_SHADOW_OPS {
            return Err(NS);
        }
        let idx = self.len;
        self.ptrs[idx] = ptr;
        ops[*op_cnt] = ShadowScript {
            ptr: ptr as usize,
            cmd: self.cmd,
            priv_index: idx as u8,
        };
        *op_cnt += 1;
        self.len += 1;
        Ok(idx as u8)
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn commit_staged(
    out: &mut Gp104ClockTable,
    mem: MemStrap,
    cond_ptr: u32,
    ops: &[ShadowScript; MAX_SHADOW_OPS],
    op_cnt: usize,
    ranges: &[Gp104MemClockRange; MAX_MEM_CLOCK_RANGES],
    rng_cnt: usize,
) {
    out.plan.mem = mem;
    (
        out.plan.condition_table_ptr,
        out.plan.op_count,
        out.range_count,
    ) = (cond_ptr, op_cnt, rng_cnt);
    for (dst, &s) in out.plan.ops.iter_mut().zip(ops.iter()).take(op_cnt) {
        (dst.ptr, dst.cmd, dst.priv_index) = (s.ptr, s.cmd, s.priv_index);
    }
    for (dst, &r) in out.ranges.iter_mut().zip(ranges.iter()).take(rng_cnt) {
        dst.min_mhz = r.min_mhz;
        dst.max_mhz = r.max_mhz;
        dst.delay_script_ptr = r.delay_script_ptr;
        dst.cmd_script_ptr = r.cmd_script_ptr;
        dst.delay_priv_index = r.delay_priv_index;
        dst.cmd_priv_index = r.cmd_priv_index;
    }
    clear_tail(out, op_cnt, rng_cnt);
}

/// Atomic single-pass parser for GP104 Memory Clock Table 1.1: stages ops and
/// ranges on the stack (without `memset`/`memcpy` calls) and commits to `out`
/// only after every VBIOS read and validation succeeds.
pub fn parse_gp104_clock_table<R: FnMut(u32) -> Option<u32>>(
    img: &mut VbiosImage<R>,
    out: &mut Gp104ClockTable,
) -> Result<(), NvStatus> {
    let perf = img.token(BitTokenId::Perf, 2..=2, 8).map_err(map_err)?;
    let table = img.pointer(&perf, 4).map_err(map_err)?;

    let mem_tok = img.token(BitTokenId::Memory, 1..=2, 3).map_err(map_err)?;
    let (data_count, raw_xlat) = match mem_tok.version {
        1 if mem_tok.size < 5 => return Err(INV),
        1 => (r8(img, mem_tok.at, 2)?, r16(img, mem_tok.at, 3)?),
        2 => (r8(img, mem_tok.at, 0)?, r16(img, mem_tok.at, 1)?),
        _ => return Err(NS),
    };
    let xlat_ptr = if raw_xlat == 0 {
        0
    } else {
        let rel = img.relocate(u32::from(raw_xlat)).map_err(map_err)?;
        let ptr16 = u16::try_from(rel).map_err(|_| NS)?;
        let _ = r8(img, rel, 15)?;
        ptr16
    };

    let init_tok = img.token(BitTokenId::Init, 1..=1, 8).map_err(map_err)?;
    let raw_cond = u32::from(r16(img, init_tok.at, 6)?);
    let cond_ptr = img.relocate(raw_cond).map_err(map_err)?;
    let _ = r32(img, cond_ptr, 8)?;

    let ver = r8(img, table, 0)?;
    let hdr_sz = u32::from(r8(img, table, 1)?);
    let base_sz = u32::from(r8(img, table, 2)?);
    let strap_sz = u32::from(r8(img, table, 3)?);
    let strap_cnt = u32::from(r8(img, table, 4)?);
    let entry_cnt = usize::from(r8(img, table, 5)?);
    if ver != 0x11 || hdr_sz < 26 || base_sz < 20 || entry_cnt > MAX_MEM_CLOCK_RANGES {
        return Err(NS);
    }
    let stride = add(base_sz, strap_sz.checked_mul(strap_cnt).ok_or(INV)?)?;
    let entries_sz = stride.checked_mul(entry_cnt as u32).ok_or(INV)?;
    let _ = r8(img, add(table, add(hdr_sz, entries_sz)?)? - 1, 0)?;

    let (delay_cnt, cmd_cnt) = (r8(img, table, 20)? as usize, r8(img, table, 25)? as usize);
    let delay_list = val_list(img, table, 16, delay_cnt)?;
    let cmd_list = val_list(img, table, 21, cmd_cnt)?;

    let (mut op_cnt, mut rng_cnt) = (0, 0);
    let mut delays = OpBank::<{ DELAY_PRIV_MAX + 1 }>::new(DELAY_PRIV_MAX, false);
    let mut cmds = OpBank::<{ CMD_PRIV_MAX + 1 }>::new(CMD_PRIV_MAX, true);
    let mut staged_ops = [ShadowScript {
        ptr: 0,
        cmd: false,
        priv_index: 0,
    }; MAX_SHADOW_OPS];
    // A zeroed staging array lowers to `memset` in the kernel object; an opaque fill value does not.
    // hygiene-allow: prevents LLVM from lowering the staged-range fill to memset
    let fill = core::hint::black_box(Gp104MemClockRange::EMPTY);
    let mut staged_ranges = [fill; MAX_MEM_CLOCK_RANGES];
    let mut at = add(table, hdr_sz)?;
    for _ in 0..entry_cnt {
        let (min_mhz, max_mhz) = (r16(img, at, 0)? & 0x3fff, r16(img, at, 2)? & 0x3fff);
        let (flags1, flags2) = (r8(img, at, 17)?, r8(img, at, 19)?);
        let next = add(at, stride)?;
        if max_mhz != 0 {
            if min_mhz > max_mhz {
                return Err(INV);
            }
            let d_idx = usize::from((flags1 & 0x0c) >> 2);
            let d_ptr = res_scr(img, delay_list, d_idx, delay_cnt)?;
            let (mut d_priv, mut c_ptr, mut c_priv) = (None, 0, None);
            if d_ptr != 0 {
                d_priv = Some(delays.push(&mut staged_ops, &mut op_cnt, d_ptr)?);
                c_ptr = res_scr(img, cmd_list, usize::from(flags2 & 0x03), cmd_cnt)?;
                if c_ptr != 0 {
                    c_priv = Some(cmds.push(&mut staged_ops, &mut op_cnt, c_ptr)?);
                }
            }
            staged_ranges[rng_cnt] = Gp104MemClockRange {
                min_mhz,
                max_mhz,
                delay_script_ptr: d_ptr,
                cmd_script_ptr: c_ptr,
                delay_priv_index: d_priv,
                cmd_priv_index: c_priv,
            };
            rng_cnt += 1;
        }
        at = next;
    }

    commit_staged(
        out,
        MemStrap {
            data_count,
            xlat_ptr,
        },
        cond_ptr,
        &staged_ops,
        op_cnt,
        &staged_ranges,
        rng_cnt,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;
    use self::std::vec::Vec;
    use super::*;
    use crate::le::idx::{copy as cp, put_u16 as w16, put_u32 as w32, u32 as r32};

    fn parse_rom(rom: &[u8], out: &mut Gp104ClockTable) -> Result<(), NvStatus> {
        let rd = |a: u32| Some(r32(rom.get(a as usize..a as usize + 4)?, 0));
        parse_gp104_clock_table(&mut VbiosImage::open(rd, false).unwrap(), out)
    }

    fn csum(rom: &mut [u8]) {
        rom[0x8b] = 0;
        let s = rom[0x80..0x8c].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        rom[0x8b] = 0u8.wrapping_sub(s);
    }

    fn pcir(rom: &mut [u8], off: usize, hdr: u16, code: u8, last: u8) {
        (rom[off], rom[off + 1]) = (0x55, 0xaa);
        w16(rom, off + 0x18, hdr);
        let p = off + usize::from(hdr);
        cp(&mut rom[p..p + 4], b"PCIR");
        w16(rom, p + 0x10, 2);
        (rom[p + 0x14], rom[p + 0x15]) = (code, last);
    }

    #[rustfmt::skip]
    fn p4_rom(reloc: bool) -> Vec<u8> {
        let mut rom = std::vec![0u8; 0x1200];
        pcir(&mut rom, 0x000, 0x40, 0x00, 0x00);
        pcir(&mut rom, 0x400, 0x20, 0x03, 0x80);
        cp(&mut rom[0x80..0x86], &[0xff, 0xb8, b'B', b'I', b'T', 0]);
        w16(&mut rom, 0x86, 0x0100);
        (rom[0x88], rom[0x89], rom[0x8a]) = (12, 6, 3);
        csum(&mut rom);
        for (i, (id, ver, sz, ptr)) in [(0x50, 2, 8, 0x100), (0x4d, 2, 3, 0x120), (0x49, 1, 8, 0x130)].into_iter().enumerate() {
            let t = 0x8c + i * 6;
            (rom[t], rom[t + 1]) = (id, ver);
            w16(&mut rom, t + 2, sz);
            w16(&mut rom, t + 4, ptr);
        }
        let d = if reloc { 0x400u32 } else { 0u32 };
        let (xlat, cond, dlist, clist) = if reloc { (0x620, 0x640, 0x700, 0x720) } else { (0x200, 0x240, 0x300, 0x320) };
        w32(&mut rom, 0x104, 0x0500);
        rom[0x120] = 10;
        w16(&mut rom, 0x121, xlat);
        w16(&mut rom, 0x136, cond);
        for (lp, sp) in [(dlist, 0x340u32), (dlist + 4, 0x344), (dlist + 8, 0x348), (clist, 0x350), (clist + 4, 0x354)] {
            w32(&mut rom, (lp + d) as usize, sp + d);
            rom[(sp + d + d) as usize] = 0x71;
        }
        let t = 0x0900usize;
        cp(&mut rom[t..t + 6], &[0x11, 26, 20, 4, 1, 6]);
        w32(&mut rom, t + 16, dlist);
        rom[t + 20] = 3;
        w32(&mut rom, t + 21, clist);
        rom[t + 25] = 2;
        let bands = [(0, 540, 3, 0), (541, 1299, 0x47, 0), (1300, 2800, 0x4b, 0), (2801, 3200, 0x4b, 0), (3201, 3700, 0x4b, 0), (3701, 4500, 0x4b, 0)];
        for (i, (lo, hi, f1, f2)) in bands.into_iter().enumerate() {
            let e = t + 26 + i * 24;
            w16(&mut rom, e, lo);
            w16(&mut rom, e + 2, hi);
            (rom[e + 17], rom[e + 19]) = (f1, f2);
        }
        rom
    }

    #[test]
    #[rustfmt::skip]
    fn gp104_geometry_and_pll_targets_match_stock() {
        for i in 0..4 {
            assert_eq!(fbpa_050_reg(i), Some(0x90_0050 + (i as u32) * 0x4000));
            assert_eq!(fbpa_training_status_reg(i), Some(0x90_0974 + (i as u32) * 0x4000));
        }
        assert_eq!((fbpa_050_reg(4), fbpa_training_status_reg(4)), (None, None));
        let p8 = TESLA_P4_P8_PLL.decode_state().unwrap();
        assert_eq!((p8.route, p8.mclk_khz, classify_tesla_p4_mclk_state(&p8)), (MemoryClockRoute::ReferencePll, MCLK_P8_KHZ, Gp104MclkOperatingPoint::IdleP8));
        let p0 = TESLA_P4_P0_PLL.decode_state().unwrap();
        assert_eq!((p0.route, p0.reference_khz, p0.mclk_khz, classify_tesla_p4_mclk_state(&p0)), (MemoryClockRoute::CascadedMemoryPll, 272_700, MCLK_P0_KHZ, Gp104MclkOperatingPoint::LoadP0));
        assert_eq!(classify_tesla_p4_mclk_state(&MemoryClockState { mclk_khz: 810_000, ..p8 }), Gp104MclkOperatingPoint::Intermediate);
    }

    #[test]
    #[rustfmt::skip]
    fn gp104_clock_table_relocates_all_six_ptrs_v1_strap_and_11x10_stride() {
        let rom = p4_rom(true);
        let mut out = Gp104ClockTable::EMPTY;
        assert_eq!(parse_rom(&rom, &mut out), Ok(()));
        assert_eq!((out.plan.mem.data_count, out.plan.mem.xlat_ptr, out.plan.condition_table_ptr), (10, 0x0a20, 0x0a40));
        assert_eq!((out.range_count, out.plan.op_count), (6, 4));
        let (op0, op1) = (out.plan.ops[0], out.plan.ops[1]);
        assert_eq!((op0.ptr, op0.cmd, op1.ptr, op1.cmd), (0x0b40, false, 0x0b50, true));
        let p5 = out.range_for_mhz(810).unwrap();
        assert_eq!((p5.delay_script_ptr, p5.delay_priv_index, p5.cmd_priv_index), (0x0b44, Some(1), Some(0)));
        assert_eq!((out.range_for_mhz(3003).unwrap().delay_priv_index, out.range_for_mhz(5000)), (Some(2), None));

        let mut v1 = p4_rom(false);
        (v1[0x93], v1[0x122], v1[0x903], v1[0x904], v1[0x905], v1[0x91a + 130 + 17]) = (1, 12, 11, 10, 2, 3);
        w16(&mut v1, 0x94, 5); w16(&mut v1, 0x123, 0x0480); // BIT 'M' v1 relocated -> 0x0880
        w16(&mut v1, 0x91a + 130, 0x4000 | 600); w16(&mut v1, 0x91c + 130, 0x8000 | 800);
        assert_eq!(parse_rom(&v1, &mut out), Ok(()));
        let b = out.range_for_mhz(700).unwrap();
        assert_eq!((out.plan.mem.data_count, out.plan.mem.xlat_ptr, out.range_count, b.min_mhz, b.max_mhz), (12, 0x0880, 2, 600, 800));

        let mut hi = p4_rom(false);
        hi.resize(0x1_0400, 0); w16(&mut hi, 0x121, 0xfd00); // relocated xlat_ptr > u16::MAX -> fail closed
        assert_eq!(parse_rom(&hi, &mut out), Err(NS));
    }

    #[test]
    #[rustfmt::skip]
    fn gp104_clock_table_zero_ptrs_tail_clear_and_init_empty() {
        let mut rom = p4_rom(false);
        let mut out = Gp104ClockTable::EMPTY;
        parse_rom(&rom, &mut out).unwrap();
        rom[0x905] = 3;
        w16(&mut rom, 0x91c, 0x8000); // max_mhz == 0 -> skipped
        w32(&mut rom, 0x300, 0); w32(&mut rom, 0x320, 0);
        w16(&mut rom, 0x932, 0); w16(&mut rom, 0x934, 405); rom[0x932 + 17] = 0; // delay_ptr == 0
        w16(&mut rom, 0x94a, 406); w16(&mut rom, 0x94c, 810); (rom[0x94a + 17], rom[0x94a + 19]) = (4, 0); // cmd_ptr == 0
        assert_eq!(parse_rom(&rom, &mut out), Ok(()));
        assert_eq!((out.range_count, out.plan.op_count), (2, 1));
        assert_eq!((out.ranges[0].delay_priv_index, out.ranges[0].cmd_priv_index), (None, None));
        assert_eq!((out.ranges[1].delay_priv_index, out.ranges[1].cmd_priv_index), (Some(0), None));
        assert_eq!((out.ranges[2], out.plan.ops[1].ptr), (Gp104MemClockRange::EMPTY, 0));
        out.init_empty();
        assert_eq!(out, Gp104ClockTable::EMPTY);
    }

    #[test]
    #[rustfmt::skip]
    fn gp104_clock_table_fails_closed_with_full_rollback_and_unread_status() {
        let base = p4_rom(false);
        let mut state = Gp104ClockTable::EMPTY;
        parse_rom(&base, &mut state).unwrap();
        let sentinel = state.clone();

        for o in [0x8cusize, 0x92, 0x98] {
            let mut r = base.clone(); r[o] = b'X'; csum(&mut r);
            assert_eq!((parse_rom(&r, &mut state), &state), (Err(NS), &sentinel));
        }
        for (o, v, e) in [(0x92busize, 0x0cu8, INV), (0x92d, 0x02, INV), (0x905, 17, NS), (0x900, 0x10, NS), (0x901, 25, NS), (0x902, 19, NS)] {
            let mut r = base.clone(); r[o] = v;
            assert_eq!((parse_rom(&r, &mut state), &state), (Err(e), &sentinel));
        }
        for (o, v, e) in [(0x136usize, 0u16, NS), (0x91a, 600, INV), (0x121, 0x0df8, UNR), (0x136, 0x0df8, UNR)] {
            let mut r = base.clone(); w16(&mut r, o, v);
            assert_eq!((parse_rom(&r, &mut state), &state), (Err(e), &sentinel));
        }
        for (o, v, e) in [(0x104usize, 0u32, NS), (0x910, 0, NS), (0x915, 0, NS), (0x300, 0x10_0000, INV), (0x300, 0x2_0000, UNR)] {
            let mut r = base.clone(); w32(&mut r, o, v);
            assert_eq!((parse_rom(&r, &mut state), &state), (Err(e), &sentinel));
        }
        let mut r = base.clone(); r.resize(0x10_0000, 0);
        cp(&mut r[0xf_fff0..0xf_fff6], &[0x11, 26, 20, 4, 1, 6]); w32(&mut r, 0x104, 0xf_fbf0);
        assert_eq!((parse_rom(&r, &mut state), &state), (Err(INV), &sentinel));
        let mut r = base.clone(); w16(&mut r, 0x420 + 0x10, 0x7ff); w16(&mut r, 0x136, 0x0400);
        assert_eq!((parse_rom(&r, &mut state), &state), (Err(INV), &sentinel));
        let mut r = base.clone(); (r[0x93], r[0x94]) = (1, 4);
        assert_eq!((parse_rom(&r, &mut state), &state), (Err(INV), &sentinel));
        let mut r = base.clone(); (r[0x903], r[0x904]) = (255, 255);
        assert_eq!((parse_rom(&r, &mut state), &state), (Err(UNR), &sentinel));
        let mut r = base.clone(); (r[0x945], r[0x95d], r[0x919], r[0x358]) = (1, 2, 3, 0x71); w32(&mut r, 0x328, 0x358);
        assert_eq!((parse_rom(&r, &mut state), &state), (Err(NS), &sentinel));
        let mut r = base.clone(); (r[0x973], r[0x914], r[0x34c]) = (0x0c, 4, 0x71); w32(&mut r, 0x30c, 0x34c);
        assert_eq!((parse_rom(&r, &mut state), &state), (Err(NS), &sentinel));

        // Mid-table read failure after decoding slot 0 (0x360) into staging preserves `state` untouched.
        let mut alt = base;
        w32(&mut alt, 0x300, 0x360);
        alt[0x360] = 0x71;
        let mut saw_360 = false;
        let mut flaky = VbiosImage::open(
            |a: u32| {
                if a == 0x360 {
                    saw_360 = true;
                }
                if saw_360 && a == 0x344 {
                    return None;
                }
                Some(r32(alt.get(a as usize..a as usize + 4)?, 0))
            },
            false,
        )
        .unwrap();
        assert_eq!(parse_gp104_clock_table(&mut flaky, &mut state), Err(UNR));
        assert!(saw_360);
        assert_eq!(state, sentinel);
        assert_eq!(state.plan.ops[0].ptr, 0x340);
        assert_eq!(parse_rom(&alt, &mut state), Ok(()));
        assert_eq!(state.plan.ops[0].ptr, 0x360);
    }
}
