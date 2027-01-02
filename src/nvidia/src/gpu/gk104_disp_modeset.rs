//! Kepler GK104 EVO supervisor modeset steps: match each head's DCB output and
//! VBIOS display/DisplayPort tables, run `OffInt1`/`OffInt2`/`OnInt2`/`OnInt3`
//! scripts, program the VPLL, and set DisplayPort watermarks or TMDS SOR clock
//! dividers.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Follows MIT-licensed `nouveau` `subdev/bios/{dcb,disp,dp}.c` and
//! `engine/disp/{nv50,gf119}.c`. Closed-driver REA against the Kepler oracle
//! (`470.256.02` `nv-kernel.o_binary`, since `580.178.04` has no Kepler HAL)
//! is pending before any runtime wiring.
//!
//! DisplayPort link training is performed before the core channel update and
//! supplied through [`OutputSetup`]. Audio blanking symbol counts from
//! `nv50_disp_super_2_2_dp` are not programmed.

use nv_rs_abi::NvStatus;

use crate::gpu::gk104_disp_super::{
    self as supervisor, mask, sor_control, SorControl, SupervisorSteps, HEADS, SORS,
};
use crate::gpu::gk104_vbios_script::{run_script, ScriptContext, ScriptHost};
use crate::gpu::gk104_vpll;
use crate::gpu::rom_bit::{self, BitTokenId};
use crate::gpu::rom_dcb::Dcb4xDeviceEntry;
use crate::le;
use crate::rmapi::status::{INVALID_ARGUMENT, OBJECT_NOT_FOUND};

const DCB_POINTER: usize = 0x36;
const DCB_MAGIC: u32 = 0x4edc_bdcb;
const DCB_TMDS: u8 = 2;
const DCB_DP: u8 = 6;
const DISPLAY_TABLE_VERSION: u8 = 0x21;
const DP_TABLE_TOKEN: u8 = b'd';
const DP_TABLE_VERSION: u8 = 0x40;
const MAX_CLOCK_COMPARE: usize = 64;
const SOR_CLOCK: u32 = 0x0061_2300;
const SOR_STRIDE: u32 = 0x0800;
const PROTO_DUAL_TMDS: u8 = 5;
/// GK104 supports HDMI 1.4b / DVI TMDS up to 340 MHz (HDMI 2.0 SCDC high-speed
/// clocking `> 340 MHz` is GM200+ only in `nouveau` `gf119.c`/`gm200.c`).
const TMDS_MAX_KHZ: u32 = 340_000;

/// One SOR output of the board, as the VBIOS DCB 4.x table describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosOutput {
    /// DCB device type: 2 TMDS, 6 DisplayPort.
    pub kind: u8,
    /// DCB output resource mask.
    pub or_mask: u8,
    /// DCB SOR link mask (`1` = Link A, `2` = Link B, `3` = Dual).
    pub link_mask: u8,
    /// The board's DisplayPort limits (zero for TMDS).
    pub dp_max_bw: u8,
    pub dp_max_lanes: u8,
}

impl VbiosOutput {
    /// Finds the DCB 4.x output `sor` (`0..4`) drives with EVO `protocol`.
    pub fn find(rom: &[u8], sor: u8, protocol: u8) -> Option<Self> {
        if sor >= SORS {
            return None;
        }
        let (kind, link) = match protocol {
            1 => (DCB_TMDS, 1),
            2 => (DCB_TMDS, 2),
            PROTO_DUAL_TMDS => (DCB_TMDS, 3),
            8 => (DCB_DP, 1),
            9 => (DCB_DP, 2),
            _ => return None,
        };
        let dcb = usize::from(le::get::u16(rom, DCB_POINTER)?);
        if dcb == 0 || (*rom.get(dcb)? & 0xf0) != 0x40 {
            return None;
        }
        let header = usize::from(*rom.get(dcb.checked_add(1)?)?);
        let count = usize::from(*rom.get(dcb.checked_add(2)?)?);
        let size = usize::from(*rom.get(dcb.checked_add(3)?)?);
        if header < 10 || size < 8 || le::get::u32(rom, dcb.checked_add(6)?)? != DCB_MAGIC {
            return None;
        }
        for i in 0..count {
            let at = rom_bit::table_entry_offset(rom.len(), dcb, header, size, count, i)?;
            let entry = Dcb4xDeviceEntry::decode(
                le::get::u32(rom, at)?,
                le::get::u32(rom, at.checked_add(4)?)?,
            );
            if entry.is_eol() {
                break;
            }
            // External encoders (`location != 0`) are matched differently.
            if entry.dev_type == kind
                && entry.location == 0
                && (entry.or_mask & (1 << sor)) != 0
                && (entry.sor_link_mask & link) == link
            {
                // `nouveau` `dcb_outp_parse` decodes the DP configuration word.
                let (dp_max_bw, dp_max_lanes) = if kind == DCB_DP {
                    let bw = match (entry.raw_caps >> 21) & 0x7 {
                        0 => 0x06,
                        1 => 0x0a,
                        2 => 0x14,
                        _ => 0x1e,
                    };
                    let lanes = match (entry.raw_caps >> 24) & 0xf {
                        0xf | 0x4 => 4,
                        0x3 | 0x2 => 2,
                        _ => 1,
                    };
                    (bw, lanes)
                } else {
                    (0, 0)
                };
                return Some(Self {
                    kind,
                    or_mask: entry.or_mask,
                    link_mask: entry.sor_link_mask,
                    dp_max_bw,
                    dp_max_lanes,
                });
            }
        }
        None
    }

    /// Which link `nouveau`'s tables key on: the lowest one of the output (`1` or `2`).
    fn table_link(&self) -> Option<u32> {
        let low = self.link_mask & 0x3;
        (low != 0).then(|| low.trailing_zeros() + 1)
    }

    /// The output's entry in the BIT `'U'` display script table (`v0x20` or `v0x21`) for `head`.
    fn script_entry(&self, rom: &[u8], head: u8) -> Option<ScriptEntry> {
        if head >= HEADS {
            return None;
        }
        let table_link = self.table_link()?;
        let table = token_table(rom, BitTokenId::Display as u8)?;
        let ver = *rom.get(table)?;
        if !matches!(ver, 0x20 | DISPLAY_TABLE_VERSION) {
            return None;
        }
        let header = usize::from(*rom.get(table.checked_add(1)?)?);
        let size = usize::from(*rom.get(table.checked_add(2)?)?);
        let count = usize::from(*rom.get(table.checked_add(3)?)?);
        let entry_header = usize::from(*rom.get(table.checked_add(4)?)?);
        if header < 5 || size < 2 || entry_header < 10 {
            return None;
        }
        let wanted = (0x0100u32 << head) | (table_link << 6) | u32::from(self.or_mask);
        for i in 0..count {
            let ptr = rom_bit::table_entry_offset(rom.len(), table, header, size, count, i)?;
            let at = usize::from(le::get::u16(rom, ptr)?);
            if at != 0
                && at.checked_add(entry_header)? <= rom.len()
                && le::get::u16(rom, at)? == u16::from(self.kind)
            {
                let raw_mask = le::get::u32(rom, at.checked_add(2)?)?;
                // `nouveau` `nvbios_outp_parse`: v0x20 entries omit link bits and match any link.
                let entry_mask = if ver == 0x20 {
                    raw_mask | 0x00c0
                } else {
                    raw_mask
                };
                if (entry_mask & wanted) == wanted {
                    return Some(ScriptEntry {
                        at,
                        header: entry_header,
                    });
                }
            }
        }
        None
    }

    /// The DisplayPort info table (`'d'`, `v0x40`) and this output's entry in it.
    pub(crate) fn dp_entry(&self, rom: &[u8]) -> Option<(usize, usize)> {
        if self.kind != DCB_DP {
            return None;
        }
        let table_link = self.table_link()?;
        let table = token_table(rom, DP_TABLE_TOKEN)?;
        if *rom.get(table)? != DP_TABLE_VERSION {
            return None;
        }
        let header = usize::from(*rom.get(table.checked_add(1)?)?);
        let size = usize::from(*rom.get(table.checked_add(2)?)?);
        let count = usize::from(*rom.get(table.checked_add(3)?)?);
        let entry_header = usize::from(*rom.get(table.checked_add(4)?)?);
        if header < 5 || size < 2 || entry_header < 5 {
            return None;
        }
        let wanted = u16::from(self.or_mask) | ((table_link as u16) << 6);
        for i in 0..count {
            let ptr = rom_bit::table_entry_offset(rom.len(), table, header, size, count, i)?;
            let at = usize::from(le::get::u16(rom, ptr)?);
            if at != 0
                && at.checked_add(entry_header)? <= rom.len()
                && le::get::u16(rom, at)? == u16::from(DCB_DP)
                && (le::get::u16(rom, at.checked_add(2)?)? & wanted) == wanted
            {
                return Some((table, at));
            }
        }
        None
    }

    /// `flags` of the output's DisplayPort info table entry.
    pub fn dp_flags(&self, rom: &[u8]) -> Option<u8> {
        let (_, entry) = self.dp_entry(rom)?;
        rom.get(entry.checked_add(4)?).copied()
    }
}

/// Start of the table a version-1 BIT token points at (rejecting null pointers).
fn token_table(rom: &[u8], id: u8) -> Option<usize> {
    let bit = u32::try_from(rom_bit::locate_validated(rom)?).ok()?;
    let header = rom_bit::parse_bit_header(rom, bit).ok()?;
    for i in 0..usize::from(header.token_entries) {
        let token = rom_bit::read_bit_token(rom, bit, &header, i).ok()?;
        if token.id == id {
            let size = usize::from(token.data_size);
            let data = usize::try_from(token.data_ptr).ok()?;
            if token.data_version != 1
                || size < 2
                || data == 0
                || data.checked_add(size)? > rom.len()
            {
                return None;
            }
            let table = usize::from(le::get::u16(rom, data)?);
            return (table != 0 && table < rom.len()).then_some(table);
        }
    }
    None
}

#[derive(Clone, Copy)]
struct ScriptEntry {
    at: usize,
    header: usize,
}

impl ScriptEntry {
    /// The detach script of supervisor stop 1 or 2 (`OffInt1`, `OffInt2`).
    fn detach(self, rom: &[u8], stage: u8) -> Option<usize> {
        if !matches!(stage, 1 | 2) {
            return None;
        }
        let offset = 6 + 2 * usize::from(stage);
        if self.header < offset + 2 {
            return Some(0);
        }
        le::get::u16(rom, self.at.checked_add(offset)?).map(usize::from)
    }

    /// The attach script for `protocol` at `khz`: `which` 0 for `OnInt2`, 1 for
    /// `OnInt3`. Zero when the board has none for this clock.
    fn clock_script(
        self,
        rom: &[u8],
        protocol: u8,
        flags: u8,
        which: usize,
        khz: u32,
    ) -> Option<usize> {
        if which > 1 {
            return None;
        }
        let count = usize::from(*rom.get(self.at.checked_add(5)?)?);
        for i in 0..count {
            let config = rom_bit::table_entry_offset(rom.len(), self.at, self.header, 6, count, i)?;
            let proto = *rom.get(config)?;
            if (proto == protocol || proto == 0xff) && *rom.get(config.checked_add(1)?)? == flags {
                let ptr_off = config.checked_add(2 + which * 2)?;
                let mut compare = usize::from(le::get::u16(rom, ptr_off)?);
                if compare == 0 {
                    return Some(0);
                }
                for _ in 0..MAX_CLOCK_COMPARE {
                    let from = u32::from(le::get::u16(rom, compare)?);
                    if khz / 10 >= from {
                        return le::get::u16(rom, compare.checked_add(2)?).map(usize::from);
                    }
                    compare = compare.checked_add(4)?;
                }
                return None;
            }
        }
        None
    }
}

/// Per-output display metadata keyed by `(sor, link)` so multi-head passes and
/// SOR switches never run an output's VBIOS script with another output's AUX
/// port or connector type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputSetup {
    pub sor: u8,
    /// `1` (Link A / dual-link) or `2` (Link B).
    pub link: u8,
    pub connector_type: u8,
    pub aux_port: Option<u8>,
    /// From DisplayPort link training; zero for TMDS.
    pub lanes: u8,
    pub link_bw: u8,
    pub bits_per_pixel: u8,
}

/// [`SupervisorSteps`] for a board's ROM and per-output display setups.
pub struct ModesetSteps<'a> {
    pub rom: &'a [u8],
    pub setups: &'a [OutputSetup],
}

struct Attached {
    sor: u8,
    control: SorControl,
    output: VbiosOutput,
    entry: ScriptEntry,
}

impl Attached {
    const fn link(&self) -> u8 {
        if matches!(self.control.protocol, 2 | 9) {
            2
        } else {
            1
        }
    }
}

impl ModesetSteps<'_> {
    /// The SOR driving `head` in the armed or assembled state.
    fn attached<I: ScriptHost>(
        &self,
        io: &mut I,
        head: u8,
        assembled: bool,
    ) -> Result<Option<Attached>, NvStatus> {
        if head >= HEADS {
            return Err(INVALID_ARGUMENT);
        }
        for sor in 0..SORS {
            let control = sor_control(io, sor, assembled)?;
            if (control.heads & (1 << head)) != 0 {
                let output =
                    VbiosOutput::find(self.rom, sor, control.protocol).ok_or(OBJECT_NOT_FOUND)?;
                let entry = output
                    .script_entry(self.rom, head)
                    .ok_or(OBJECT_NOT_FOUND)?;
                return Ok(Some(Attached {
                    sor,
                    control,
                    output,
                    entry,
                }));
            }
        }
        Ok(None)
    }

    fn setup_for(&self, to: &Attached) -> Option<&OutputSetup> {
        let link = to.link();
        self.setups
            .iter()
            .find(|s| s.sor == to.sor && s.link == link)
    }

    fn context(&self, head: u8, to: &Attached, setup: Option<&OutputSetup>) -> ScriptContext {
        ScriptContext {
            head: Some(head),
            or: Some(to.sor),
            link: Some(to.link()),
            connector_type: setup.map(|s| s.connector_type),
            aux_port: setup.and_then(|s| s.aux_port),
            dp_flags: to.output.dp_flags(self.rom),
        }
    }

    /// Validates an assembled output + its matching `OutputSetup` against DCB
    /// DP limits (`dp_max_lanes`, `dp_max_bw`), DP watermark, or GK104's 340 MHz
    /// TMDS ceiling. Shared by `set_pixel_clock`, `attach` and `finish` so invalid
    /// setups fail before VPLL programming or script execution.
    fn validate_attach(
        &self,
        to: &Attached,
        khz: u32,
    ) -> Result<(&OutputSetup, Option<u32>), NvStatus> {
        let setup = self.setup_for(to).ok_or(OBJECT_NOT_FOUND)?;
        if to.output.kind == DCB_DP {
            if setup.lanes == 0
                || setup.lanes > to.output.dp_max_lanes
                || setup.link_bw == 0
                || setup.link_bw > to.output.dp_max_bw
            {
                return Err(INVALID_ARGUMENT);
            }
            let wm = supervisor::dp_watermark(
                khz,
                u32::from(setup.bits_per_pixel),
                setup.lanes,
                setup.link_bw,
            )
            .ok_or(INVALID_ARGUMENT)?;
            Ok((setup, Some(wm)))
        } else {
            if khz > TMDS_MAX_KHZ {
                return Err(INVALID_ARGUMENT);
            }
            Ok((setup, None))
        }
    }

    fn run_clock_script<I: ScriptHost>(
        &self,
        io: &mut I,
        head: u8,
        to: &Attached,
        setup: &OutputSetup,
        which: usize,
        khz: u32,
    ) -> Result<(), NvStatus> {
        let flags = u8::from(to.control.protocol == PROTO_DUAL_TMDS);
        let script = to
            .entry
            .clock_script(self.rom, to.control.protocol, flags, which, khz)
            .ok_or(OBJECT_NOT_FOUND)?;
        run_script(self.rom, script, self.context(head, to, Some(setup)), io)
    }
}

impl<I: ScriptHost> SupervisorSteps<I> for ModesetSteps<'_> {
    fn detach(&mut self, io: &mut I, head: u8, stage: u8) -> Result<(), NvStatus> {
        if head >= HEADS || !matches!(stage, 1 | 2) {
            return Err(INVALID_ARGUMENT);
        }
        let Some(from) = self.attached(io, head, false)? else {
            return Ok(());
        };
        let script = from.entry.detach(self.rom, stage).ok_or(OBJECT_NOT_FOUND)?;
        // Only pass connector/AUX metadata matching the detaching output itself;
        // never borrow another output's AUX port or connector type.
        let setup = self.setup_for(&from);
        run_script(self.rom, script, self.context(head, &from, setup), io)
    }

    fn set_pixel_clock(&mut self, io: &mut I, head: u8, khz: u32) -> Result<(), NvStatus> {
        if head >= HEADS || khz == 0 {
            return Err(INVALID_ARGUMENT);
        }
        if let Some(to) = self.attached(io, head, true)? {
            let _ = self.validate_attach(&to, khz)?;
        }
        let limits = gk104_vpll::vpll_limits(self.rom, head).ok_or(OBJECT_NOT_FOUND)?;
        gk104_vpll::program(io, &limits, khz).map(|_| ())
    }

    fn attach(&mut self, io: &mut I, head: u8, khz: u32) -> Result<(), NvStatus> {
        let Some(to) = self.attached(io, head, true)? else {
            return Ok(());
        };
        if khz == 0 {
            return Err(INVALID_ARGUMENT);
        }
        let (setup, dp_wm) = self.validate_attach(&to, khz)?;

        self.run_clock_script(io, head, &to, setup, 0, khz)?;
        // `nouveau` never sets a raster generator divider for SOR outputs.
        supervisor::set_rg_divider(io, head, 0)?;

        if let Some(watermark) = dp_wm {
            supervisor::set_dp_watermark(io, head, watermark)?;
            supervisor::set_sor_dp_clock(io, to.sor)
        } else {
            // `nouveau` `gf119_sor_clock` for GK104 TMDS (normal speed `0x0a`;
            // dual-link sets both `div1` and `div2` to 1).
            let reg = SOR_CLOCK + u32::from(to.sor) * SOR_STRIDE;
            let dual = u32::from(to.control.protocol == PROTO_DUAL_TMDS);
            mask(io, reg, 0x007c_0000, 0x0a << 18)?;
            mask(io, reg, 0x0000_0707, (dual << 8) | dual)
        }
    }

    fn finish(&mut self, io: &mut I, head: u8, khz: u32) -> Result<(), NvStatus> {
        let Some(to) = self.attached(io, head, true)? else {
            return Ok(());
        };
        if khz == 0 {
            return Err(INVALID_ARGUMENT);
        }
        let (setup, _) = self.validate_attach(&to, khz)?;
        self.run_clock_script(io, head, &to, setup, 1, khz)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::collections::BTreeMap;
    use std::vec;
    use std::vec::Vec;

    use super::*;
    use crate::gpu::registers::RegisterIo;

    /// Registers that read back writes.
    #[derive(Default)]
    struct Host {
        regs: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
    }

    impl RegisterIo for Host {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(self.regs.get(&offset).copied().unwrap_or(0))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            self.regs.insert(offset, value);
            Ok(())
        }
    }

    impl ScriptHost for Host {
        fn delay_us(&mut self, _: u32) {}

        fn crtc_read(&mut self, _: u8, _: u8) -> Result<u8, NvStatus> {
            Ok(0)
        }

        fn crtc_write(&mut self, _: u8, _: u8, _: u8) -> Result<(), NvStatus> {
            Ok(())
        }

        fn dpcd_read(&mut self, _: u8, _: u32) -> Result<u8, NvStatus> {
            Ok(0)
        }

        fn dpcd_write(&mut self, _: u8, _: u32, _: u8) -> Result<(), NvStatus> {
            Ok(())
        }
    }

    fn put(rom: &mut [u8], at: usize, bytes: &[u8]) {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// A script writing `value` to register `reg`, at `at`.
    fn script(rom: &mut [u8], at: usize, reg: u32, value: u32) {
        rom[at] = 0x7a;
        put(rom, at + 1, &reg.to_le_bytes());
        put(rom, at + 5, &value.to_le_bytes());
        rom[at + 9] = 0x71;
    }

    /// Synthetic ROM with:
    /// - DCB 4.0 entry 0: DP on SOR 2 link A (HBR2 0x14, 4 lanes)
    /// - DCB 4.0 entry 1: Dual-link TMDS on SOR 1 (link mask 3)
    /// - BIT `'U'` v1 display table (`v0x21`) with scripts for both outputs
    /// - BIT `'d'` v1 DP info table (`v0x40`) with `flags = 0x05` for SOR 2 link A
    fn board() -> Vec<u8> {
        let mut rom = vec![0u8; 0x900];
        put(&mut rom, DCB_POINTER, &0x100u16.to_le_bytes());
        // DCB 4.0 header: ver=0x40, hdr=10, count=2, size=8, magic at +6.
        put(&mut rom, 0x100, &[0x40, 10, 2, 8, 0, 0]);
        put(&mut rom, 0x106, &DCB_MAGIC.to_le_bytes());
        // Entry 0 (0x10a): type=6 (DP), head_mask=0xf, or_mask=4 (SOR2); link=1, bw=2(0x14), lanes=4.
        put(&mut rom, 0x10a, &0x0400_0f06u32.to_le_bytes());
        put(&mut rom, 0x10e, &0x0440_0010u32.to_le_bytes());
        // Entry 1 (0x112): type=2 (TMDS), head_mask=0xf, or_mask=2 (SOR1); link=3 (dual).
        put(&mut rom, 0x112, &0x0200_0f02u32.to_le_bytes());
        put(&mut rom, 0x116, &0x0000_0030u32.to_le_bytes());

        // BIT header at 0x40 with two tokens: 'U' (Display) and 'd' (DP info).
        put(&mut rom, 0x40, b"\xff\xb8BIT\x00");
        put(&mut rom, 0x48, &[12, 6, 2]);
        rom[0x4b] = rom[0x40..0x4b]
            .iter()
            .fold(0u8, |sum, &b| sum.wrapping_sub(b));
        put(&mut rom, 0x4c, &[b'U', 1, 2, 0, 0x80, 0]);
        put(&mut rom, 0x52, &[b'd', 1, 2, 0, 0x84, 0]);
        put(&mut rom, 0x80, &0x200u16.to_le_bytes());
        put(&mut rom, 0x84, &0x400u16.to_le_bytes());

        // Display script table at 0x200: ver=0x21, hdr=5, size=2, count=2, entry_hdr=12.
        put(&mut rom, 0x200, &[0x21, 5, 2, 2, 12]);
        put(&mut rom, 0x205, &0x220u16.to_le_bytes());
        put(&mut rom, 0x207, &0x280u16.to_le_bytes());

        // Entry 0 (0x220): DP, heads 0..3, link A (0x40), OR 4; 1 config.
        put(&mut rom, 0x220, &6u16.to_le_bytes());
        put(&mut rom, 0x222, &0x0100_0f44u32.to_le_bytes());
        put(&mut rom, 0x228, &0x300u16.to_le_bytes()); // OffInt1
        put(&mut rom, 0x22a, &0x320u16.to_le_bytes()); // OffInt2
        put(&mut rom, 0x22c, &[8, 0, 0x60, 0x02, 0x70, 0x02]);
        // DP clock lists: from 165 MHz (16500 = 0x4074), else from 0.
        put(&mut rom, 0x260, &[0x74, 0x40, 0x40, 0x03, 0, 0, 0x60, 0x03]);
        put(&mut rom, 0x270, &[0, 0, 0x80, 0x03]);

        // Entry 1 (0x280): TMDS, heads 0..3, link A (0x40), OR 2; 2 configs (single & dual).
        put(&mut rom, 0x280, &2u16.to_le_bytes());
        put(&mut rom, 0x282, &0x0200_0f42u32.to_le_bytes());
        put(&mut rom, 0x288, &0x300u16.to_le_bytes());
        put(&mut rom, 0x28a, &0x320u16.to_le_bytes());
        put(&mut rom, 0x28c, &[1, 0, 0x70, 0x02, 0x70, 0x02]); // single TMDS A, flags=0
        put(&mut rom, 0x292, &[5, 1, 0x70, 0x02, 0x70, 0x02]); // dual TMDS, flags=1

        // DP info table at 0x400: ver=0x40, hdr=5, size=2, count=1, entry_hdr=17.
        put(&mut rom, 0x400, &[0x40, 5, 2, 1, 17]);
        put(&mut rom, 0x405, &0x420u16.to_le_bytes());
        // DP entry at 0x420: type=6, mask=link A (0x40) | OR 4 = 0x0044, flags=0x05.
        put(&mut rom, 0x420, &6u16.to_le_bytes());
        put(&mut rom, 0x422, &0x0044u16.to_le_bytes());
        rom[0x424] = 0x05;

        for (at, value) in [(0x300, 1), (0x320, 2), (0x340, 3), (0x360, 4), (0x380, 5)] {
            script(&mut rom, at, 0x0061_0000 + value * 4, value);
        }
        rom
    }

    const SETUP_DP: OutputSetup = OutputSetup {
        sor: 2,
        link: 1,
        connector_type: 0x46,
        aux_port: Some(1),
        lanes: 4,
        link_bw: 0x0a,
        bits_per_pixel: 24,
    };

    const SETUP_TMDS: OutputSetup = OutputSetup {
        sor: 1,
        link: 1,
        connector_type: 0x30,
        aux_port: None,
        lanes: 0,
        link_bw: 0,
        bits_per_pixel: 24,
    };

    #[test]
    fn output_and_scripts_are_matched_by_sor_protocol_and_head() {
        let rom = board();
        let output = VbiosOutput::find(&rom, 2, 8).unwrap();
        assert_eq!(
            (
                output.kind,
                output.or_mask,
                output.link_mask,
                output.dp_max_bw,
                output.dp_max_lanes,
            ),
            (6, 4, 1, 0x14, 4)
        );
        assert_eq!(output.dp_flags(&rom), Some(0x05));
        assert_eq!(VbiosOutput::find(&rom, 1, 8), None);
        assert_eq!(VbiosOutput::find(&rom, 2, 9), None);
        assert_eq!(VbiosOutput::find(&rom, 2, 1), None);

        let entry = output.script_entry(&rom, 0).unwrap();
        assert_eq!(entry.detach(&rom, 1), Some(0x300));
        assert_eq!(entry.detach(&rom, 2), Some(0x320));
        assert_eq!(entry.detach(&rom, 0), None);
        assert_eq!(entry.detach(&rom, 3), None);
        // A 10-byte header has no OffInt2 script.
        let short = ScriptEntry {
            header: 10,
            ..entry
        };
        assert_eq!(short.detach(&rom, 2), Some(0));
        assert_eq!(entry.clock_script(&rom, 8, 0, 0, 241_500), Some(0x340));
        assert_eq!(entry.clock_script(&rom, 8, 0, 0, 154_000), Some(0x360));
        assert_eq!(entry.clock_script(&rom, 8, 0, 1, 154_000), Some(0x380));
        assert_eq!(entry.clock_script(&rom, 8, 0, 2, 154_000), None);
        assert_eq!(entry.clock_script(&rom, 9, 0, 0, 154_000), None);

        let tmds = VbiosOutput::find(&rom, 1, PROTO_DUAL_TMDS).unwrap();
        assert_eq!(
            (tmds.kind, tmds.or_mask, tmds.link_mask, tmds.dp_max_bw),
            (DCB_TMDS, 2, 3, 0)
        );
        assert_eq!(tmds.dp_flags(&rom), None);

        // BIT 'U' v0x20 display table: entries omit link bits (0x00c0 clear) and match any link.
        let mut rom_v20 = rom.clone();
        rom_v20[0x200] = 0x20;
        // Clear link bits (bits 7:6) from SOR 2's entry mask at 0x222.
        let raw_mask = u32::from_le_bytes(rom_v20[0x222..0x226].try_into().unwrap());
        put(&mut rom_v20, 0x222, &(raw_mask & !0x00c0).to_le_bytes());
        assert!(output.script_entry(&rom_v20, 0).is_some());
    }

    #[test]
    fn steps_run_the_matching_script_and_program_dp_and_tmds_dividers() {
        let rom = board();
        let setups = [SETUP_DP, SETUP_TMDS];
        let mut steps = ModesetSteps {
            rom: &rom,
            setups: &setups,
        };
        let mut io = Host::default();
        // Assembled SOR 2: head 0, DP link A. Nothing armed.
        io.regs.insert(0x0066_0240, 0x0801);
        steps.detach(&mut io, 0, 1).unwrap();
        assert!(io.writes.is_empty());

        steps.attach(&mut io, 0, 154_000).unwrap();
        assert_eq!(
            io.writes,
            [
                (0x0061_0010, 4),
                (0x0061_2200, 0),
                (0x0061_6610, 0x0800_0015),
                (0x0061_3300, 0),
            ]
        );
        io.writes.clear();
        steps.finish(&mut io, 0, 154_000).unwrap();
        assert_eq!(io.writes, [(0x0061_0014, 5)]);

        // Armed: detaching runs that output's script.
        io.writes.clear();
        io.regs.insert(0x0064_0240, 0x0801);
        steps.detach(&mut io, 0, 1).unwrap();
        assert_eq!(io.writes, [(0x0061_0004, 1)]);

        // Detaching an armed output whose setup is absent does NOT borrow another
        // output's connector/AUX port: an OP_AUXCH (0x98) script fails closed with
        // STATUS_BAD_SCRIPT instead of writing to another output's AUX port.
        let mut dpcd_detach_rom = rom.clone();
        put(
            &mut dpcd_detach_rom,
            0x300,
            &[0x98, 0x00, 0x01, 0x00, 0x00, 1, 0xff, 0, 0x71],
        );
        let only_tmds = [SETUP_TMDS];
        let mut isolated = ModesetSteps {
            rom: &dpcd_detach_rom,
            setups: &only_tmds,
        };
        let mut iso_io = Host::default();
        iso_io.regs.insert(0x0064_0240, 0x0801);
        assert_eq!(
            isolated.detach(&mut iso_io, 0, 1),
            Err(crate::gpu::gk104_vbios_script::STATUS_BAD_SCRIPT)
        );
        assert!(iso_io.writes.is_empty());

        // Single-link TMDS on SOR 1 (standard clock <= 340 MHz).
        let mut io = Host::default();
        io.regs.insert(0x0066_0220, 0x0101);
        steps.attach(&mut io, 0, 148_500).unwrap();
        assert_eq!(
            io.writes,
            [
                (0x0061_0014, 5),
                (0x0061_2200, 0),
                (0x0061_2b00, 0x0a << 18),
                (0x0061_2b00, 0x0a << 18),
            ]
        );

        // HDMI 2.0 (> 340 MHz) TMDS is unsupported on GK104 (no SCDC) and fails
        // closed before running scripts or writing registers.
        let mut io = Host::default();
        io.regs.insert(0x0066_0220, 0x0101);
        assert_eq!(steps.attach(&mut io, 0, 594_000), Err(INVALID_ARGUMENT));
        assert!(io.writes.is_empty());

        // Dual-link TMDS on SOR 1: speed 0x0a and div1=1, div2=1.
        let mut io = Host::default();
        io.regs.insert(0x0066_0220, 0x0501);
        steps.attach(&mut io, 0, 268_500).unwrap();
        assert_eq!(
            io.writes,
            [
                (0x0061_0014, 5),
                (0x0061_2200, 0),
                (0x0061_2b00, 0x0a << 18),
                (0x0061_2b00, (0x0a << 18) | 0x0101),
            ]
        );

        // An output the ROM does not describe is refused, and an assembled output
        // missing a matching OutputSetup entry is refused with OBJECT_NOT_FOUND.
        io.regs.insert(0x0066_0220, 0);
        io.regs.insert(0x0066_0240, 0x0101);
        assert_eq!(steps.attach(&mut io, 0, 154_000), Err(OBJECT_NOT_FOUND));
        let mut empty_steps = ModesetSteps {
            rom: &rom,
            setups: &[],
        };
        io.regs.insert(0x0066_0240, 0x0801);
        assert_eq!(
            empty_steps.attach(&mut io, 0, 154_000),
            Err(OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn invalid_tables_inputs_and_unterminated_clock_lists_fail_closed() {
        let rom = board();
        // Out-of-range SOR does not panic or match.
        assert_eq!(VbiosOutput::find(&rom, 4, 8), None);
        assert_eq!(VbiosOutput::find(&rom, 255, 8), None);

        // Bad DCB magic is rejected.
        let mut bad_dcb = rom.clone();
        put(&mut bad_dcb, 0x106, &0u32.to_le_bytes());
        assert_eq!(VbiosOutput::find(&bad_dcb, 2, 8), None);

        // Null BIT 'U' payload pointer is rejected.
        let mut null_bit = rom.clone();
        put(&mut null_bit, 0x50, &0u16.to_le_bytes());
        let output = VbiosOutput::find(&null_bit, 2, 8).unwrap();
        assert!(output.script_entry(&null_bit, 0).is_none());

        // Manually crafted VbiosOutput with link_mask == 0 or out-of-range head fails closed.
        let zero_link = VbiosOutput {
            link_mask: 0,
            ..output
        };
        assert!(zero_link.script_entry(&rom, 0).is_none());
        assert_eq!(zero_link.dp_flags(&rom), None);
        assert!(output.script_entry(&rom, HEADS).is_none());

        // Unterminated clock compare list (all thresholds > khz/10) stops at MAX_CLOCK_COMPARE.
        let mut bad_clk = rom.clone();
        for i in 0..=MAX_CLOCK_COMPARE {
            put(&mut bad_clk, 0x500 + i * 4, &[0xff, 0xff, 0x60, 0x03]);
        }
        put(&mut bad_clk, 0x22e, &0x500u16.to_le_bytes());
        let entry = output.script_entry(&bad_clk, 0).unwrap();
        assert_eq!(entry.clock_script(&bad_clk, 8, 0, 0, 154_000), None);

        // Bad head, bad detach stage, zero clock on attached head, and bad DP setup
        // (including lanes=3 or link_bw > dp_max_bw) fail closed before VPLL or
        // script/register writes.
        for bad_setup in [
            OutputSetup {
                lanes: 3,
                ..SETUP_DP
            },
            OutputSetup {
                link_bw: 0x1e, // exceeds board's dp_max_bw = 0x14
                ..SETUP_DP
            },
            OutputSetup {
                lanes: 5, // exceeds board's dp_max_lanes = 4
                ..SETUP_DP
            },
        ] {
            let setups = [bad_setup];
            let mut steps = ModesetSteps {
                rom: &rom,
                setups: &setups,
            };
            let mut io = Host::default();
            io.regs.insert(0x0066_0240, 0x0801);
            io.regs.insert(0x0064_0240, 0x0801);
            assert_eq!(steps.detach(&mut io, 0, 0), Err(INVALID_ARGUMENT));
            assert_eq!(steps.detach(&mut io, 0, 3), Err(INVALID_ARGUMENT));
            assert_eq!(steps.detach(&mut io, HEADS, 1), Err(INVALID_ARGUMENT));
            assert_eq!(
                steps.set_pixel_clock(&mut io, HEADS, 154_000),
                Err(INVALID_ARGUMENT)
            );
            assert_eq!(steps.set_pixel_clock(&mut io, 0, 0), Err(INVALID_ARGUMENT));
            assert_eq!(
                steps.set_pixel_clock(&mut io, 0, 154_000),
                Err(INVALID_ARGUMENT)
            );
            assert_eq!(steps.attach(&mut io, 0, 0), Err(INVALID_ARGUMENT));
            assert_eq!(steps.attach(&mut io, 0, 154_000), Err(INVALID_ARGUMENT));
            assert_eq!(steps.finish(&mut io, 0, 0), Err(INVALID_ARGUMENT));
            // finish runs OnInt3 only after the same setup validation as attach.
            assert_eq!(steps.finish(&mut io, 0, 154_000), Err(INVALID_ARGUMENT));
            assert!(io.writes.is_empty());
        }

        // HDMI 2.0 (> 340 MHz) TMDS is refused by finish too, before OnInt3 runs.
        let tmds_setups = [SETUP_TMDS];
        let mut tmds_steps = ModesetSteps {
            rom: &rom,
            setups: &tmds_setups,
        };
        let mut io = Host::default();
        io.regs.insert(0x0066_0220, 0x0101);
        assert_eq!(
            tmds_steps.finish(&mut io, 0, 594_000),
            Err(INVALID_ARGUMENT)
        );
        assert!(io.writes.is_empty());

        // Detached head with khz == 0 is a no-op in attach/finish (turning a head off).
        let setups = [SETUP_DP];
        let mut steps = ModesetSteps {
            rom: &rom,
            setups: &setups,
        };
        let mut io = Host::default();
        io.regs.insert(0x0066_0240, 0);
        assert_eq!(steps.attach(&mut io, 0, 0), Ok(()));
        assert_eq!(steps.finish(&mut io, 0, 0), Ok(()));
        assert!(io.writes.is_empty());
    }
}
