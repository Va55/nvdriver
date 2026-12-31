//! NVML / `nvidia-smi -q` RM control handlers derived from REA of 580.178.04
//! (`nv-kernel.o_binary`) and verified against canonical stock Tesla V100-SXM2-32GB
//! captures.
//!
//! All handlers are `#[inline(never)]` to keep the main `gpu.rs` dispatch frame well
//! below the 1,024-byte kernel stack limit.
use crate::gpu::thermal_power::{NvTemp, ThermalPowerPolicy};
use crate::gpu::vbios_image::{
    if_present, if_usable, Shape, Table, TableRule, Token, VbiosError, VbiosImage,
};
use crate::rmapi::ctrl_common::zero_slice;
use crate::rmapi::gm107_clocks::{ClockStep, Gm107Clocks, PstateClocks, StepRange, VirtualPstate};
use crate::rmapi::maxwell_therm::EVENT_USE;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

#[inline(always)]
fn get(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

use crate::le::idx::{put_u16, put_u32 as put};

#[inline(never)]
fn apply_words(buf: &mut [u8], words: &[(usize, u32)]) {
    for &(off, val) in words {
        if off + 4 <= buf.len() {
            put(buf, off, val);
        }
    }
}

/// BAR0 window of the GPU's PROM (`NV_PROM_DATA`, 1 MiB).
pub(crate) const PROM_BASE: u64 = 0x30_0000;

fn open_prom_vbios_image<R>(
    mut rd: R,
    pri_filter: bool,
) -> Result<VbiosImage<impl FnMut(u32) -> Option<u32>>, VbiosError>
where
    R: FnMut(u64) -> Option<u32>,
{
    VbiosImage::open(
        move |at| rd(PROM_BASE.checked_add(u64::from(at))?),
        pri_filter,
    )
}

fn open_prom_vbios_identity_image<R>(
    mut rd: R,
    pri_filter: bool,
) -> Result<VbiosImage<impl FnMut(u32) -> Option<u32>>, VbiosError>
where
    R: FnMut(u64) -> Option<u32>,
{
    VbiosImage::open_identity(
        move |at| rd(PROM_BASE.checked_add(u64::from(at))?),
        pri_filter,
    )
}

/// For the clock readers: also a failed read before the BIT header is a failure.
fn open_clock_image(
    rd: impl FnMut(u64) -> Option<u32>,
    pri_filter: bool,
) -> Result<VbiosImage<impl FnMut(u32) -> Option<u32>>, VbiosError> {
    open_prom_vbios_image(rd, pri_filter)?.complete()
}

fn vbios_image_add(at: u32, offset: u32) -> Result<u32, VbiosError> {
    at.checked_add(offset).ok_or(VbiosError::Bounds)
}

pub(crate) const PROM_BYTES: u32 = 0x10_0000;

/// 4 KiB-paged PROM reader over `PROM_BASE..PROM_BASE + PROM_BYTES`.
///
/// Caches the most recently fetched 4 KiB page in `page` and records the most
/// recently failed page offset in `failed_page` so scanning `prom_bit_header`
/// does not retry a failing page fetch on every candidate byte.
pub struct CachedPromPage<'a> {
    page: &'a mut [u8],
    cached_page: u32,
    failed_page: u32,
    read_failed: bool,
}

impl<'a> CachedPromPage<'a> {
    /// Creates a new paged reader backed by a 4 KiB scratch buffer.
    pub fn new(page: &'a mut [u8]) -> Self {
        Self {
            page,
            cached_page: u32::MAX,
            failed_page: u32::MAX,
            read_failed: false,
        }
    }

    /// Returns whether any `read32` call since the last `take_read_failure` failed
    /// to fetch its 4 KiB page, and clears the sticky flag for the next parse.
    pub fn take_read_failure(&mut self) -> bool {
        core::mem::replace(&mut self.read_failed, false)
    }

    /// Clears both the sticky `read_failed` flag and any negative `failed_page` memo so an
    /// independent subsequent parse can refetch a previously failing 4 KiB ACPI `_ROM` page.
    pub fn clear_failed_page(&mut self) {
        self.failed_page = u32::MAX;
        self.read_failed = false;
    }

    /// [`Self::read32`] that returns `None` when the page fetch failed, and clears the sticky flag.
    pub fn try_read32(
        &mut self,
        addr: u64,
        fetch_page: impl FnMut(u32, &mut [u8]) -> bool,
    ) -> Option<u32> {
        let value = self.read32(addr, fetch_page);
        (!self.take_read_failure()).then_some(value)
    }

    /// Reads a little-endian 32-bit word at `addr`, returning `None` when `fetch_page` failed.
    pub fn read32_checked(
        &mut self,
        addr: u64,
        fetch_page: impl FnMut(u32, &mut [u8]) -> bool,
    ) -> Option<u32> {
        let prev = self.read_failed;
        self.read_failed = false;
        let v = self.read32(addr, fetch_page);
        let failed = self.read_failed;
        self.read_failed |= prev;
        if failed {
            None
        } else {
            Some(v)
        }
    }

    /// Reads a little-endian 32-bit word at `addr` using `fetch_page(page_offset, buf)`.
    pub fn read32(&mut self, addr: u64, mut fetch_page: impl FnMut(u32, &mut [u8]) -> bool) -> u32 {
        let Some(off) = addr.checked_sub(PROM_BASE) else {
            return 0;
        };
        if off >= u64::from(PROM_BYTES) || self.page.len() < 4096 {
            return 0;
        }
        let off = off as u32;
        let pg = off & !0xfff;
        if pg == self.failed_page {
            self.read_failed = true;
            return 0;
        }
        if pg != self.cached_page {
            // Invalidate before calling `fetch_page` so a failing callback that
            // overwrote `self.page` cannot leave an older `cached_page` valid.
            self.cached_page = u32::MAX;
            if !fetch_page(pg, &mut self.page[..4096]) {
                self.failed_page = pg;
                self.read_failed = true;
                return 0;
            }
            self.cached_page = pg;
        }
        let idx = (off & 0xfff) as usize;
        let s = &self.page[..4096];
        if idx + 4 <= s.len() {
            u32::from_le_bytes([s[idx], s[idx + 1], s[idx + 2], s[idx + 3]])
        } else {
            0
        }
    }
}

/// Reads PROM byte `off` through 32-bit BAR0 reads.
#[inline(always)]
fn prom_u8(rd32: &mut impl FnMut(u64) -> u32, off: u32) -> u8 {
    let w = rd32(PROM_BASE + u64::from(off & !3));
    ((w >> ((off & 3) * 8)) & 0xff) as u8
}

#[inline(always)]
fn prom_byte_opt(rd32: &mut impl FnMut(u64) -> u32, off: usize) -> Option<u8> {
    (off < PROM_BYTES as usize).then(|| prom_u8(rd32, off as u32))
}

use crate::gpu::rom_bit::{read_bit_token_pointer_with, BitDirHeader, BitTokenId};

/// Scans the first 4 KiB for a BIT header with 1–64 tokens. Unchecked readers stop
/// at the first signature. Checked readers require a bounded directory and valid checksum.
fn prom_bit_scan(rd32: &mut impl FnMut(u64) -> u32, verify: bool) -> Option<BitDirHeader> {
    let len = PROM_BYTES as usize;
    let mut read = |at| prom_byte_opt(rd32, at);
    for off in 0..=0x1000 - 12 {
        let Some(header) = BitDirHeader::read_with(&mut read, off, len) else {
            continue;
        };
        let count_ok = (1..=64).contains(&header.token_count);
        if verify {
            // Reject unsupported counts before checksum reads can fetch another page.
            if !count_ok || header.validate(&mut read, len).is_none() {
                continue;
            }
        } else if !count_ok || !header.has_valid_sizes() {
            return None;
        }
        return Some(header);
    }
    None
}

/// Finds the BIT header when its sizes are usable; the first signature is authoritative.
fn prom_bit_header(rd32: &mut impl FnMut(u64) -> u32) -> Option<(u32, u32, u32, u32)> {
    prom_bit_scan(rd32, false).map(prom_bit_offsets)
}

fn prom_bit_offsets(header: BitDirHeader) -> (u32, u32, u32, u32) {
    (
        header.offset as u32,
        header.header_size as u32,
        header.token_size as u32,
        header.token_count as u32,
    )
}

/// The flags dword of the PROM's BIT `'B'` version 2 token (data offset 12) as stock takes NVENC
/// capability bits 1, 3 and 14 from it (`_nv037435rm`): 0 unless bits 8..10 and bits 4..7 are both
/// non-zero. `None`: a read failed or gave the word of a failed read, so a later call can give more.
/// `Some(None)`: the PROM has no such token.
#[inline(never)]
pub fn read_prom_nvenc_flags(mut rd32: impl FnMut(u64) -> Option<u32>) -> Option<Option<u32>> {
    let failed = crate::gpu::bar0_poll::is_pri_fault_word;
    let image =
        match open_prom_vbios_identity_image(|addr| rd32(addr).filter(|&word| !failed(word)), true)
        {
            Ok(image) => image,
            Err(VbiosError::Absent) => return Some(None),
            Err(_) => return None,
        };
    let mut image = image.complete().ok()?;
    let mut flags = None;
    image
        .each_token(b'B', 2..=2, 16, |image, token| {
            if token.at == 0 || token.at > PROM_BYTES - 16 {
                return Ok(true);
            }
            let word = image.u32(token.at + 12)?;
            // The dword can lie across two words that both look good.
            if failed(word) {
                return Err(VbiosError::Unread);
            }
            let used = word & 0x700 != 0 && word & 0xf0 != 0;
            flags = Some(if used { word } else { flags.unwrap_or(0) });
            Ok(true)
        })
        .ok()?;
    Some(flags)
}

/// Reads `(bios_version, oem_version)` from the GPU's PROM BIT `'B'` (`BIOSDATA`) token
/// at BAR0 `0x30_0000` without allocating a ROM buffer on the stack.
#[inline(never)]
pub fn read_prom_bios_version(mut rd32: impl FnMut(u64) -> u32) -> Option<(u32, u8)> {
    let mut image = open_prom_vbios_identity_image(|at| Some(rd32(at)), false).ok()?;
    let mut found = None;
    image
        .each_token(b'B', 0..=u8::MAX, 0, |image, token| {
            if token.at >= 0x10000 {
                return Ok(true);
            }
            let bver = image.u32(token.at)?;
            let oem = image.u8(token.at + 4)?;
            if bver != 0 && bver != u32::MAX {
                found = Some((bver, oem));
                return Ok(false);
            }
            Ok(true)
        })
        .ok()?;
    found
}

/// The VBIOS ECC gate of 580.178.04, read from the PROM BIT `'i'` (`0x69`) tokens: bit 0 of
/// data byte `0x43`, as `Some(bit)`, or `None` where stock leaves the gate unset.
///
/// `_nv037435rm` visits every BIT token (loop counter against the header's token count,
/// continue at `0x261250`) and handles each `'i'` token the same way [D]:
/// - data version above 2: logged and skipped (`0x261a8c` -> `0x262c28`);
/// - data version 2 with a size above `0x43`: `cmp ecx,0x43; jbe` at `0x26321f` falls
///   through, OBJVBIOS+0x2c2 = 1 and OBJVBIOS+0x53c = unpacked slot 43 (`[r11+0xac]`), which
///   is data byte `0x43` under every format with 20 or more trailing bytes;
/// - data version 2 with a size of `0x43` or less, and versions 0/1: OBJVBIOS+0x53c = 0
///   (`0x262e94`), OBJVBIOS+0x2c2 untouched.
///
/// +0x2c2 is written nowhere else in `_nv037435rm`, so it stays set once any `'i'` token set it,
/// while +0x53c follows the last `'i'` token handled. With +0x2c2 set and bit 0 of +0x53c
/// clear, on silicon (GPU+0x90e and GPU+0x4de2 clear), stock:
/// - returns `NV_ERR_NOT_SUPPORTED` from `0x2080012f` (`_nv031075rm+0x8b6`) [D];
/// - does not enable FB/L2 ECC in MemorySystem ECC init (`_nv044618rm`) [D];
/// - does not load the InfoROM `EEN` object, id 0xf (`_nv037353rm`) [D].
///
/// A token whose data does not fit the PROM window is skipped, standing in for a failed
/// unpack (`_nv060179rm` non-zero -> `0x261ba1` -> next token).
///
/// This repeats the BIT walk of `gpu::rom_bit` on purpose: that module parses a ROM image
/// copied into a buffer, while this one reads the PROM through 32-bit BAR0 reads with no
/// stack buffer (kernel frames are capped at 1 KiB), like `read_prom_bios_version`.
#[inline(never)]
pub fn read_prom_vbios_ecc_capable(rd32: impl FnMut(u64) -> u32) -> Option<bool> {
    let mut word = 0;
    let gate = read_prom_vbios_ecc_gate(rd32, &mut word, &mut 0);
    (!crate::gpu::bar0_poll::is_pri_fault_word(word))
        .then_some(gate)
        .flatten()
}

/// [`read_prom_vbios_ecc_capable`], with the gate byte's word in `word` and the token data's PROM offset in `data`.
fn read_prom_vbios_ecc_gate(
    mut rd32: impl FnMut(u64) -> u32,
    word: &mut u32,
    data: &mut u32,
) -> Option<bool> {
    const TOKEN_INFO: u8 = 0x69;
    const ECC_FLAGS_BYTE: u32 = 0x43;
    // Permit arbitrary pre-BIT option-ROM bytecode (`0xbad*` or erased `0xffff_ffff`) before a
    // valid BIT header; only treat a scan-time PRI-fault word as fatal when no BIT header is found
    // (the located header and all consumed BIT tokens are strictly checked below via `checked_u8`).
    let mut scan_fault = None;
    let header = prom_bit_header(&mut |addr| {
        let w = rd32(addr);
        if crate::gpu::bar0_poll::is_pri_fault_word(w) {
            scan_fault.get_or_insert(w);
        }
        w
    });
    let Some((bit_off, _, _, _)) = header else {
        if let Some(fault) = scan_fault {
            *word = fault;
        }
        return None;
    };
    fn checked_u8(rd32: &mut impl FnMut(u64) -> u32, word: &mut u32, off: u32) -> Option<u8> {
        let w = rd32(PROM_BASE + u64::from(off & !3));
        if crate::gpu::bar0_poll::is_pri_fault_word(w) {
            *word = w;
            return None;
        }
        Some((w >> ((off & 3) * 8)) as u8)
    }
    // Re-parse the located BIT header through `checked_u8` so the metadata used for token
    // traversal (`hdr_sz`, `tok_sz`, `tok_cnt`) comes strictly from PRI-fault-validated reads.
    // If re-parsing an already-located header fails or yields invalid sizes/count, mark `*word`
    // faulty so callers treat it as a transient read failure rather than an absent VBIOS gate.
    let Some(hdr) = crate::gpu::rom_bit::BitDirHeader::read_with(
        &mut |at| checked_u8(&mut rd32, word, at as u32),
        bit_off as usize,
        PROM_BYTES as usize,
    )
    .filter(|h| (1..=64).contains(&h.token_count) && h.has_valid_sizes()) else {
        if !crate::gpu::bar0_poll::is_pri_fault_word(*word) {
            *word = u32::MAX;
        }
        return None;
    };
    let (bit_off, hdr_sz, tok_sz, tok_cnt) = prom_bit_offsets(hdr);
    for off in bit_off + 12..bit_off + hdr_sz {
        checked_u8(&mut rd32, word, off)?;
    }
    let mut gate_set = false;
    let mut gate_bit = false;
    let mut i = 0u32;
    while i < tok_cnt {
        let p = bit_off + hdr_sz + i * tok_sz;
        i += 1;
        if checked_u8(&mut rd32, word, p)? != TOKEN_INFO {
            continue;
        }
        let version = checked_u8(&mut rd32, word, p + 1)?;
        if version > 2 {
            continue;
        }
        let size = u32::from(u16::from_le_bytes([
            checked_u8(&mut rd32, word, p + 2)?,
            checked_u8(&mut rd32, word, p + 3)?,
        ]));
        let dptr = read_bit_token_pointer_with(
            &mut |at| checked_u8(&mut rd32, word, at as u32),
            p as usize,
            tok_sz as usize,
        )?;
        if dptr >= PROM_BYTES || size > PROM_BYTES - dptr {
            continue;
        }
        if version == 2 && size > ECC_FLAGS_BYTE {
            gate_set = true;
            *data = dptr;
            let at = dptr + ECC_FLAGS_BYTE;
            *word = rd32(PROM_BASE + u64::from(at & !3));
            gate_bit = prom_u8(&mut |_| *word, at) & 1 != 0;
        } else {
            gate_bit = false;
        }
    }
    if gate_set {
        Some(gate_bit)
    } else {
        None
    }
}

/// GV100: `Some(true)` with ECC on for all six units, `Some(false)` with ECC off for all of them and the VBIOS gate
/// open, `None` for anything else, also after a failed read (`rd32` gives `None`) or a PRI error word. With
/// `report_disabled` (`disable_ecc=1`) this function reads nothing and the answer is `None`.
///
/// Stock 580.178.04 takes the ECC state of the `0x2080012f` units from FECS register `0x409660` [D]: bit 16 for unit 0
/// (FBPA) and bit 15 for unit 1 (L2) in `_nv031834rm`. Units 3 to 6 are on with bit 12, 13, 14 or 17 (`_nv033918rm`,
/// `_nv033911rm`, `_nv033914rm`, `_nv033905rm`) or with an override byte, which `_nv044618rm` sets for all four once
/// bit 15 or 16 passes its checks. With ECC on the two registers read `0x3f100` and `0x111` [O]. With ECC off
/// `_nv037353rm` loads the `EEN` object, which the reply needs, only when the VBIOS sets the gate and its bit [D], so
/// no gate is not enough there.
#[inline(never)]
pub fn read_gv100_ecc_units(
    report_disabled: bool,
    mut rd32: impl FnMut(u64) -> Option<u32>,
) -> Option<bool> {
    const FECS_ECC_READOUT: u64 = 0x40_9660;
    const FBPA_ECC_CONTROL: u64 = 0x9a_050c;
    const UNITS: u32 = 0x3_f000;
    if report_disabled {
        return None;
    }
    let known = |word: &u32| !crate::gpu::bar0_poll::is_pri_fault_word(*word);
    let readout = rd32(FECS_ECC_READOUT).filter(known)?;
    let (mut status, mut gate_word) = (PromReadStatus::default(), 0);
    let gate = read_prom_vbios_ecc_gate(status.reader(&mut rd32), &mut gate_word, &mut 0);
    let gate = status.finish(Some(gate))?;
    match readout & UNITS {
        // Flash may hold all ones (`prom_read32_checked`) or the pattern of a PRI error, but a lost GPU or a failed read
        // returns them too, and here they could open the gate. Unknown is safe: bit 0 of `0x9a050c` then decides.
        _ if !known(&gate_word) => None,
        UNITS => {
            let control = rd32(FBPA_ECC_CONTROL).filter(known)?;
            // Otherwise `_nv044618rm` leaves FBPA and L2 off (bit 4: `_nv044317rm`) [D].
            (control & 0x10 != 0 && gate != Some(false)).then_some(true)
        }
        0 => (gate == Some(true)).then_some(false),
        _ => None,
    }
}

/// Authoritative GP102 DRAM ECC state returned by [`read_gp102_ecc_units`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp102EccState {
    /// Unit enable state for `GpuFacts::gv100_ecc_units`.
    pub units: Option<bool>,
    /// PROM VBIOS ECC gate observation: `Some(Some(true))` open, `Some(Some(false))` closed,
    /// `Some(None)` absent gate, or `None` when PROM was not sampled (`0x9a_050c` bit 4 early
    /// exit).
    pub vbios_ecc_capable: Option<Option<bool>>,
}

/// GP102 (Tesla P40 / GTX 1080 Ti): evaluates DRAM ECC unit status and the PROM VBIOS ECC gate
/// from a validated `0x9a_0470` (`ecc_ctrl`) word (`GpuFacts::ecc_control_register`).
///
/// Returns `None` on a transient register/PROM read failure or PRI error word (caller preserves
/// previously cached state), or `Some(Gp102EccState)` where:
/// - `units == Some(true)` with DRAM ECC on, `0x9a_050c` bit 4 set, and an open or absent VBIOS
///   gate (`_nv044618rm` `0x477bb8` bypasses the gate when `OBJVBIOS+0x2c2 == 0` [D], matching
///   `read_gv100_ecc_units`);
/// - `units == Some(false)` when all ECC units are definitively disabled: either DRAM ECC is off
///   with a present open VBIOS gate (`_nv037353rm` requires the gate to load `EEN` [D]), or DRAM
///   ECC is on with `0x9a_050c` bit 4 clear (stock `_nv044317rm` `0x485165..0x485172` leaves
///   `OBJFB+0x1330 = 0`, causing `_nv044618rm` `0x477b30..0x477b43` -> `0x477e3e..0x477eac` to
///   return early with all unit enable flags zeroed [D]);
/// - `units == None` on a closed VBIOS gate (with `vbios_ecc_capable == Some(false)`) or absent
///   gate with ECC off.
///
/// Callers skip this function when `disable_ecc=1`.
///
/// Stock 580.178.04 dispatches `OBJFB+0x368` to `_nv044321rm` on Pascal (`_nv005937rm`
/// `0xbb507d..0xbb50a1`) [D], which reads DRAM ECC enable from `0x9a_0470` bit 0
/// (`_nv044321rm` `0x493050..0x49309c`) [D]. `_nv044317rm` (`0x485120..0x485179`) then checks
/// bit 4 of `0x9a_050c`, and `_nv044618rm` (`0x477bb4..0x477bdc`) checks the VBIOS ECC gate [D].
/// On live GP102 silicon (Tesla P40 `10de:1b38` and GTX 1080 Ti `10de:1b06`) with ECC off,
/// `0x9a_050c` reads `0x1011` (bit 0 and bit 4 both set) while `0x9a_0470` reads `0x2000_0020`
/// (bit 0 clear) [O]. GP102 clears `OBJFB+0x1332` (no LTC ECC, `_nv005807rm`) [D], so sharing
/// the validated `0x9a_0470` sample with `refresh_ecc_enabled` guarantees that NVML
/// (`0x2080_012f`), UVM, and retired-page selection never observe diverging ECC states.
#[inline(never)]
pub fn read_gp102_ecc_units(
    ecc_ctrl: u32,
    mut rd32: impl FnMut(u64) -> Option<u32>,
) -> Option<Gp102EccState> {
    const FBPA_ECC_SCRUB_STATUS: u64 = 0x9a_050c;
    let known = |word: &u32| !crate::gpu::bar0_poll::is_pri_fault_word(*word);
    if !known(&ecc_ctrl) {
        return None;
    }
    let ecc_on = ecc_ctrl & 1 != 0;
    if ecc_on {
        // Stock `_nv044317rm` (`0x485165..0x485172`) checks `0x9a_050c` bit 4 before
        // `_nv044618rm` (`0x477b30..0x477b43` -> `0x477e3e..0x477eac`) leaves all ECC units
        // disabled and returns early when bit 4 is clear [D].
        let scrub = rd32(FBPA_ECC_SCRUB_STATUS).filter(known)?;
        if scrub & 0x10 == 0 {
            return Some(Gp102EccState {
                units: Some(false),
                vbios_ecc_capable: None,
            });
        }
    }
    let (mut status, mut gate_word) = (PromReadStatus::default(), 0);
    let gate = read_prom_vbios_ecc_gate(status.reader(&mut rd32), &mut gate_word, &mut 0);
    let gate = status.finish(Some(gate))?;
    if !known(&gate_word) {
        return None;
    }
    let units = if ecc_on {
        (gate != Some(false)).then_some(true)
    } else {
        (gate == Some(true)).then_some(false)
    };
    Some(Gp102EccState {
        units,
        vbios_ecc_capable: Some(gate),
    })
}

/// What `0x20800133` answers: the configured ECC mode (pending in NVML) and the default mode, or the status. The
/// default is `None` when its byte could not be read: `0x20800133` then refuses, and `0x20800157` does not ask for it.
pub type EccModes = Result<(bool, Option<bool>), NvStatus>;

/// Reads the [`EccModes`] from flash. Stock `_nv057868rm` takes the first word from `EEN` (`_nv037256rm`), the second
/// from bit 3 of OBJVBIOS+0x534, which `_nv037435rm` fills at `0x26347b` from slot 20 of the BIT `'i'` token: data byte
/// `0x25` in every format that has it. Without a valid `EEN` the answer is NOT_SUPPORTED, and `_nv037353rm` loads `EEN`
/// only with the gate set and its bit set. The last token handled has more than `0x43` bytes, so it also filled +0x534
/// [D]. Also NOT_SUPPORTED: a failed read, all ones or a PRI error at the gate byte (stock divergence SD-113).
#[inline(never)]
pub fn read_ecc_modes(
    inforom: Option<&crate::gpu::gp100_inforom::Gp100InfoRom>,
    mut rd32: impl FnMut(u64) -> Option<u32>,
) -> EccModes {
    let een_on = inforom.and_then(|ir| ir.een_on.filter(|_| ir.een_valid));
    let een_on = een_on.ok_or(status::NOT_SUPPORTED)?;
    let (mut prom, mut gate_word, mut data) = (PromReadStatus::default(), 0, 0);
    let gate = read_prom_vbios_ecc_gate(prom.reader(&mut rd32), &mut gate_word, &mut data);
    let known = |word: &u32| !crate::gpu::bar0_poll::is_pri_fault_word(*word);
    if prom.finish(gate) != Some(true) || !known(&gate_word) {
        return Err(status::NOT_SUPPORTED);
    }
    let at = data + 0x25;
    let word = rd32(PROM_BASE + u64::from(at & !3)).filter(known);
    Ok((een_on, word.map(|word| prom_u8(&mut |_| word, at) & 8 != 0)))
}

/// The chip SKU in the VBIOS: the first three characters of the 12-byte string at BIT `'i'`
/// data + 0x30 (envytools `envy_bios_parse_bit_i`, field `unk30`). It is the `chipSku` that
/// `NV2080_CTRL_CMD_GPU_GET_CHIP_DETAILS` puts between the PCI device id and the chip revision
/// (`GPU_PART_NUMBER_FMT` "%04X-%s-%X%X", `NV2080_MAX_CHIP_SKU_LENGTH` = 4). Returns the SKU
/// NUL-terminated, or `None` unless the three characters are ASCII alphanumerics (a blank
/// field, or bytes of a PRI error word).
pub fn chip_sku_from_bit_i(info: &[u8]) -> Option<[u8; 4]> {
    let sku = info.get(0x30..0x33)?;
    if !sku.iter().all(u8::is_ascii_alphanumeric) {
        return None;
    }
    Some([sku[0], sku[1], sku[2], 0])
}

/// Reads the chip SKU ([`chip_sku_from_bit_i`]) through the PROM window from the last BIT `'i'`
/// token of version 0 to 2 (`_nv037435rm`: v0/v1 at `0x262e1c` and v2 with `size <= 0x40` at
/// `0x263489` clear `szChipName`; stock divergence SD-210 for `size > 0x8a`).
#[inline(never)]
pub fn read_prom_chip_sku(mut rd32: impl FnMut(u64) -> u32) -> Option<[u8; 4]> {
    const MIN_INFO_BYTES: u32 = 0x41;
    const SKU_END: u32 = 0x33;
    let mut image = open_prom_vbios_identity_image(|at| Some(rd32(at)), false).ok()?;
    let (size, dptr) = prom_last_bit_info_image(&mut image).ok()??;
    // All of the data that the token declares must be inside the PROM.
    if size < MIN_INFO_BYTES || dptr == 0 || dptr > PROM_BYTES - size {
        return None;
    }
    let mut info = [0u8; SKU_END as usize];
    let mut j = 0x30u32;
    while j < SKU_END {
        info[j as usize] = image.u8(dptr + j).ok()?;
        j += 1;
    }
    chip_sku_from_bit_i(&info)
}

/// Size and data of the BIT `'i'` token that stock 580.178.04 uses. `_nv037435rm` goes over all tokens
/// and stores the fields of each `'i'` token of version 0 to 2, so the last one counts, not the first.
/// The size is 0 below version 2, where stock clears the fields that only version 2 has.
fn prom_last_bit_info_image<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
) -> Result<Option<(u32, u32)>, VbiosError> {
    let mut last = None;
    image.each_token(b'i', 0..=2, 0, |_, token| {
        let size = if token.version == 2 {
            u32::from(token.size)
        } else {
            0
        };
        last = Some((size, token.at));
        Ok(true)
    })?;
    Ok(last)
}

/// The answer of `0x2080a084` (`_nv058403rm`) for the board with this VBIOS: BIT `'i'` version 2
/// byte 0x45, bit 4 (`_nv000268rm`: auto boost) in reply bytes 0 and 3, bit 5 (`_nv000208rm`) in
/// bytes 1 and 2. A few boards have bit 4 clear, but stock sets the flag for them by project, SKU
/// and VBIOS build number (`_nv050634rm` on GM107, `_nv050635rm` on GP102).
///
/// `arch` is `[architecture, implementation]`. Data that ends before byte 0x45 gives 0, as in stock.
/// `None` when a read failed or there is no `'i'` token with data in the image.
#[inline(never)]
pub fn read_prom_boost_caps(arch: [u32; 2], prom: impl FnMut(u64) -> Option<u32>) -> Option<u32> {
    const DATA_BYTES: u32 = 0x46;
    // Stock's entries: chip, project and SKU, and the first build number that is too new.
    const BOARDS: [([u32; 2], &[u8; 8], u32); 4] = [
        ([0x110, 7], b"20120504", 0x2132_4934),
        ([0x110, 7], b"20100500", 0x2132_4934),
        ([0x110, 7], b"G2000500", 0x2133_3778),
        ([0x130, 2], b"G6110000", 0x0144_1bef),
    ];
    let mut status = PromReadStatus::default();
    let mut rd32 = status.reader(prom);
    let mut image = open_prom_vbios_identity_image(|addr| Some(rd32(addr)), false).ok()?;
    let caps = prom_last_bit_info_image(&mut image)
        .ok()?
        .and_then(|(size, info)| {
            if size < DATA_BYTES {
                return Some(0);
            }
            if info == 0 || info > PROM_BYTES - DATA_BYTES {
                return None;
            }
            let flags = image.u8(info + 0x45).ok()?;
            let build = image.u32(info + 7).ok()?;
            let project = image.u32(info + 0x34).ok()?;
            let sku = image.u32(info + 0x38).ok()?;
            let listed = BOARDS.iter().any(|&(chip, name, too_new)| {
                (chip[0], chip[1]) == (arch[0], arch[1])
                    && project == crate::le::idx::u32(name, 0)
                    && sku == crate::le::idx::u32(name, 4)
                    && build < too_new
            });
            let auto_boost = listed || flags & 0x10 != 0;
            Some(
                (u32::from(auto_boost) * 0x0100_0001) | (u32::from((flags >> 5) & 1) * 0x0001_0100),
            )
        });
    drop(image);
    drop(rd32);
    status.finish(caps)
}

#[cfg(test)]
/// Finds the BIT header when its 8-bit checksum
/// (`sum(bytes[0..hdr_sz]) == 0 mod 256`) passes, skipping unusable candidates.
fn prom_bit_header_checked(rd32: &mut impl FnMut(u64) -> u32) -> Option<(u32, u32, u32, u32)> {
    prom_bit_scan(rd32, true).map(prom_bit_offsets)
}

/// Per-board P0 / Boost / CUDA_MAX clock ratings (kHz) parsed from the GPU's PROM VBIOS
/// (`BIT 'C'` Clock Domains 3.0/3.5 + `BIT 'P'` P-state 5.0 / Virtual P-state 2.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosP0Clocks {
    pub base_gpc_khz: u32,
    /// Clock for virtual P-state 0x400: the TURBO_BOOST entry (header byte 7), as stock does.
    /// Stock returns NOT_SUPPORTED when that index is not valid. The BOOST and CUDA_MAX
    /// fallbacks are not from stock.
    pub boost_gpc_khz: u32,
    pub cuda_max_gpc_khz: u32,
    /// P-state Table 5.0 P0 GPCCLK ceiling in kHz (`0` when unavailable, e.g. Maxwell P-state 4.0).
    pub p0_gpc_max_khz: u32,
    pub p0_mclk_khz: u32,
}

#[inline(always)]
fn prom_u16(rd32: &mut impl FnMut(u64) -> u32, off: u32) -> u16 {
    u16::from_le_bytes([prom_u8(rd32, off), prom_u8(rd32, off + 1)])
}

#[inline(always)]
fn prom_u32(rd32: &mut impl FnMut(u64) -> u32, off: u32) -> u32 {
    u32::from_le_bytes([
        prom_u8(rd32, off),
        prom_u8(rd32, off + 1),
        prom_u8(rd32, off + 2),
        prom_u8(rd32, off + 3),
    ])
}

/// Computes `(image0_end, expansion_delta)` from the PCI ROM `PCIR` chain (`_nv060069rm`:
/// BIT pointers past `image0_end` are shifted by the total UEFI/expansion image length).
fn prom_expansion_rom_delta(rd32: &mut impl FnMut(u64) -> u32) -> (u32, u32) {
    let mut off = 0u32;
    let mut image0_end = 0u32;
    let mut expansion_delta = 0u32;
    let mut idx = 0u32;
    while idx < 4 && off + 0x1c <= PROM_BYTES {
        if prom_u8(rd32, off) != 0x55 || prom_u8(rd32, off + 1) != 0xaa {
            break;
        }
        let pcir_off = u32::from(prom_u16(rd32, off + 0x18));
        let Some(pcir) = off.checked_add(pcir_off) else {
            break;
        };
        if pcir + 0x18 > PROM_BYTES {
            break;
        }
        if prom_u8(rd32, pcir) != b'P'
            || prom_u8(rd32, pcir + 1) != b'C'
            || prom_u8(rd32, pcir + 2) != b'I'
            || prom_u8(rd32, pcir + 3) != b'R'
        {
            break;
        }
        let img_len = u32::from(prom_u16(rd32, pcir + 0x10)).saturating_mul(512);
        if img_len == 0 {
            break;
        }
        let code_type = prom_u8(rd32, pcir + 0x14);
        let indicator = prom_u8(rd32, pcir + 0x15);
        if off == 0 {
            image0_end = img_len;
        } else if code_type == 0x03 {
            expansion_delta = expansion_delta.saturating_add(img_len);
        }
        if (indicator & 0x80) != 0 {
            break;
        }
        let Some(next) = off.checked_add(img_len) else {
            break;
        };
        off = next;
        idx += 1;
    }
    (image0_end, expansion_delta)
}

#[inline(always)]
fn adjust_prom_ptr(raw_ptr: u32, image0_end: u32, expansion_delta: u32) -> Option<u32> {
    if raw_ptr == 0 {
        return None;
    }
    let ptr = if image0_end != 0 && raw_ptr >= image0_end {
        raw_ptr.checked_add(expansion_delta)?
    } else {
        raw_ptr
    };
    (ptr < PROM_BYTES).then_some(ptr)
}

/// One clock (kHz) of virtual P-state `0x200` or `0x400` from the VBIOS Virtual P-state Table
/// **1.0** (`0x10`), which Maxwell ships instead of the 2.0 table. Table 1.0 has its own header
/// and entries, so it cannot share the 2.0 decoder in the caller. Static REA of NVIDIA
/// 580.178.04 (`reports/vpstate10-rea/byte16-to-0x400.md`) shows `_nv000272rm` routes header
/// byte 16 through `_nv013015rm` into internal slot `0x12`; `_nv058431rm` reads slot `0x12`
/// for virtual P-state `0x400`. The stock parser resolves this byte as a state key before
/// storing its internal index. Static REA resolves the selector to the zero-based row number,
/// counting skipped rows. This decoder reads that row directly and accepts registered P-state
/// values only. The analysis does not establish the clock-domain name: 850M's static
/// 1,803,000 kHz result remains a GPC2CLK hypothesis, not a hardware measurement. This function
/// returns the table value; downstream CUDA-facing scaling is separate.
///
/// Header byte 15 names the row of `0x200`, the rated clock: on a GTX 750 Ti (bytes 15/16/17 =
/// 02 00 01, rows 0-2 = 2169, 2039, 2039 MHz) stock answers `0x2080a026` with 2039000 kHz for
/// `0x200` and `0x800` and 2169000 kHz for `0x400` [E], and prints Applications Clocks 1019 MHz
/// [O]. Byte 17 (`0x800`) is not read (stock divergence SD-157): in the 181 GM107 and GM108
/// images looked at, it names a row with the same clock as byte 15.
///
/// Header size: Maxwell ships `0x17` (older builds) and `0x18` (GM200 `84.00.45`/`84.00.4B`,
/// GM204 `84.04.88`, GM206 `84.06.3D` and later). [O] In 11 of 260 GM20x images (maintainer
/// comments on PR #1366) the `0x18` header has the same byte positions, byte 23 is `0xff`, rows
/// start at `table + 0x18` and the table ends at the next BIT 'P' table. [A] Static REA of
/// 580.178.04 `_nv000272rm` (`0x063f15b0`) accepts sizes from `0x10`, reads 23 bytes for `0x17`
/// and 24 for larger sizes, and starts rows at table + the declared size, so header byte
/// positions (byte 16 -> slot `0x12`) do not move with the size. Byte 23 only comes from the
/// ROM for `0x18`+ and does not feed `0x400`. [D] This decoder accepts only `0x17` and `0x18`
/// and starts rows at the declared size; other sizes are not guessed. Offline ROM structure
/// only, no hardware run: [O] the ASUS GTX 980 Ti (`84.00.4B.00.03`, header `0x18`) row 0 holds
/// 2582 MHz, i.e. 1,291,000 kHz, the value stock reports.
///
/// An error for any other version or header size, on a header that is not the 1.0
/// layout, when the header names no row for `clock`, the row's P-state byte is not in
/// `0x01..=0x0f`, the declared table falls outside the PROM, or the clock is outside the GPU
/// range. The row of the other clock is not read. A P-state 5.0 board has no such clock, whatever
/// its table says.
#[inline(never)]
fn vpstate_v10_khz(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    clock: VpstateV10Clock,
) -> Result<u32, VbiosError> {
    let perf = image.token(BitTokenId::Perf, 2..=2, 4)?;
    if matches!(pstate_table(image, &perf)?, Some((_, 0x50))) {
        return Err(VbiosError::Absent);
    }
    let table = vpstate_v10(image)?.whole()?;
    let row = vpstate_row(image, table, clock.row_byte(), true)?;
    let (_, row) = row.ok_or(VbiosError::Absent)?;
    in_range(vpstate_v10_mhz(image, row)? * 500, VBIOS_GPC_KHZ_RANGE)
}

/// The Virtual P-state Table 1.0 of Maxwell, with a header of a known size.
fn vpstate_v10(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
) -> Result<Table, VbiosError> {
    let perf = image.token(BitTokenId::Perf, 2..=2, 0x3c)?;
    let at = image.pointer(&perf, 0x38)?;
    let table = image.header(at, Shape::CountLast, |v| (v == 0x10).then_some((0x17, 5)))?;
    match table.form() {
        [0x17 | 0x18, 5, _, 2, 1] => Ok(table),
        _ => Err(VbiosError::Version),
    }
}

/// Twice the graphics clock of a row of the Virtual P-state Table 1.0.
fn vpstate_v10_mhz(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    row: u32,
) -> Result<u32, VbiosError> {
    Ok(u32::from(image.u16(row + 5)? & 0x3fff))
}

/// The row that header byte `byte` of a Virtual P-state Table names and its address, `None` past the
/// end of the header. With `check` the P-state byte of the row must be 1 to 15.
fn vpstate_row(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
    byte: u32,
    check: bool,
) -> Result<Option<(u8, u32)>, VbiosError> {
    if byte >= u32::from(table.header_size) {
        return Ok(None);
    }
    let row = image.u8(table.at + byte)?;
    let Some(at) = table.entry(row) else {
        return Ok(None);
    };
    let used = !check || (1..=0x0f).contains(&image.u8(at)?);
    Ok(used.then_some((row, at)))
}

/// The address and the version of the P-state table.
fn pstate_table(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
) -> Result<Option<(u32, u8)>, VbiosError> {
    match if_usable(image.pointer(perf, 0))? {
        Some(at) => Ok(Some((at, image.u8(at)?))),
        None => Ok(None),
    }
}

fn in_range(khz: u32, range: core::ops::RangeInclusive<u32>) -> Result<u32, VbiosError> {
    range
        .contains(&khz)
        .then_some(khz)
        .ok_or(VbiosError::Bounds)
}

/// P0 memory clock (kHz) from the VBIOS P-state Table **4.0** (`0x40`, Maxwell). The header is
/// version, header size, base entry size, clock-entry size, clock-entry count and entry count;
/// each entry is a P-state byte and base fields, then one clock entry per clock domain whose
/// low 14 bits are MHz. Clock domain 3 is the memory clock on GM10x (Nouveau `gk104_clk`
/// `nv_clk_src_mem`, VBIOS domain `0x03`). Stock `0x2080a026` reports, for each requested
/// domain, the value of the P-state its virtual P-state entry names (`_nv058431rm` ->
/// `_nv050458rm` -> `_nv050425rm`); on GM107 VBIOS that P-state is P0 (`0x0f`). Observed on
/// three GM107 boards, P0 domain 3 against stock's MCLK answer (#1251, #1279): GTX 850M 900
/// and 900000 kHz, Tesla M10 2600 and 2600000 kHz (all four dies), GTX 750 Ti 2700 and
/// 2700000 kHz.
///
/// An error for any other version, a header too small to hold domain 3, no P0 entry,
/// an entry outside the PROM, or a clock outside 100 MHz..=10 GHz.
#[inline(never)]
fn pstate40_p0_mclk_khz(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
) -> Result<u32, VbiosError> {
    let table = pstate40(image, perf)?;
    let row = image.find(table, PSTATE_P0)?;
    pstate40_mclk_khz(image, table, row)
}

/// P-state bytes of the VBIOS tables: 15 minus the number of the P-state.
const PSTATE_P0: u8 = 0x0f;
const PSTATE_P5: u8 = 0x0a;
const PSTATE_P8: u8 = 0x07;

/// Clock domain of the memory in the P-state Table 4.0.
const MCLK_V40: u8 = 3;

/// The P-state Table 4.0, if it has a memory clock.
#[inline(never)]
fn pstate40(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
) -> Result<Table, VbiosError> {
    let at = image.pointer(perf, 0)?;
    let table = image.header(at, Shape::CountLast, |v| (v == 0x40).then_some((6, 1)))?;
    if table.sub_size < 2 || table.sub_count <= MCLK_V40 {
        return Err(VbiosError::Version);
    }
    Ok(table)
}

fn pstate40_mclk_khz(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
    row: u32,
) -> Result<u32, VbiosError> {
    let mhz = image.u16(table.sub(row, MCLK_V40)?)? & 0x3fff;
    in_range(u32::from(mhz) * 1000, VBIOS_MCLK_KHZ_RANGE)
}

const VBIOS_GPC_KHZ_RANGE: core::ops::RangeInclusive<u32> = 100_000..=3_500_000;
const VBIOS_MCLK_KHZ_RANGE: core::ops::RangeInclusive<u32> = 100_000..=10_000_000;

fn prom_token_in_header(
    rd32: &mut impl FnMut(u64) -> u32,
    header: BitDirHeader,
    token: (BitTokenId, u8),
    min_size: u32,
) -> Option<(u32, u32)> {
    let (ptr, size) = header.find_token(
        &mut |at| prom_byte_opt(rd32, at),
        PROM_BYTES as usize,
        token,
        min_size as usize,
    )?;
    Some((ptr as u32, size as u32))
}

/// The PERF TEST SPEC record of the VBIOS as stock 580.178.04 keeps it (perf `+0x88198`) and
/// returns it through RM control `0x2080a034` (`_nv058407rm`), in reply byte order: bytes 0-5
/// and 8-19. Bytes 6-7 are never written by stock and stay 0 here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PerfTestSpec {
    pub reply: [u8; 20],
}

/// Reads the PERF TEST SPEC table (BIT `'P'` version 2 data dword 17) from the PROM.
///
/// Stock (`_nv000248rm`, `reports/perf-test-spec-rea/`) reads header bytes 0-1, ignores the
/// version byte, and unpacks `3b1w1d4b` when the header size is 13 or `3b1w1d5b` when it is 14
/// or more. It stores `byte2 << 8`, the word at 3, the dword at 5, bytes 9-12 and
/// `byte13 << 8` (0 in the 13-byte form).
///
/// `None`, which keeps the zero reply, when there is no version 2 `'P'` token reaching dword
/// 17, the pointer is 0, the header size is below 13 (stock: `0xffff`, record not written), or
/// the table runs past the PROM window (stock: unpack error, record not written). For pointer
/// 0 this deliberately differs from stock, which reads the image header at offset 0 as a table.
#[inline(never)]
pub fn read_prom_perf_test_spec(mut rd32: impl FnMut(u64) -> u32) -> Option<PerfTestSpec> {
    let mut image = open_prom_vbios_image(|addr| Some(rd32(addr)), false).ok()?;
    read_prom_perf_test_spec_from_image(&mut image).ok()
}

pub(crate) fn read_prom_perf_test_spec_from_image<R>(
    image: &mut VbiosImage<R>,
) -> Result<PerfTestSpec, VbiosError>
where
    R: FnMut(u32) -> Option<u32>,
{
    let token = image.token(BitTokenId::Perf, 2..=2, 0x48)?;
    let ptr = image.pointer(&token, 0x44)?;
    let size = image.u8(vbios_image_add(ptr, 1)?)?;
    let long = match size {
        0..=12 => return Err(VbiosError::Bounds),
        13 => false,
        _ => true,
    };
    let mut reply = [0u8; 20];
    put(
        &mut reply,
        0,
        u32::from(image.u8(vbios_image_add(ptr, 2)?)?) << 8,
    );
    crate::le::idx::put_u16(&mut reply, 4, image.u16(vbios_image_add(ptr, 3)?)?);
    put(&mut reply, 8, image.u32(vbios_image_add(ptr, 5)?)?);
    let mut k = 0u32;
    while k < 4 {
        reply[12 + k as usize] = image.u8(vbios_image_add(ptr, 9 + k)?)?;
        k += 1;
    }
    if long {
        put(
            &mut reply,
            16,
            u32::from(image.u8(vbios_image_add(ptr, 13)?)?) << 8,
        );
    }
    Ok(PerfTestSpec { reply })
}

/// The Clock Domains Table 3.0/3.5 (`BIT 'C'[2]`).
struct ClockDomains {
    table: Table,
    /// The rows of the graphics and of the memory clock.
    gpc: u8,
    mclk: u8,
    /// The graphics clocks are GPC2CLK, twice GPCCLK.
    gpc_div2: bool,
}

/// The BIT `'C'` version 2 token with the clock tables.
fn clock_token(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
) -> Result<Token, VbiosError> {
    image.token(BitTokenId::Clock, 2..=2, 12)
}

/// `clocksHAL` at `+4` (`_nv059905rm`) names the rows.
fn clock_domains(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    clock: &Token,
) -> Result<ClockDomains, VbiosError> {
    let at = image.pointer(clock, 8)?;
    let sizes = |v| matches!(v, 0x10 | 0x35).then_some((5, 0));
    let table = image.header(at, Shape::Plain, sizes)?;
    let (gpc, gpc_div2, mclk) = match image.u8(at + 4)? {
        0 | 1 => (0, true, 3),  // GP100/GP102/GP104/GP106: clk[0]=GPC2CLK, clk[3]=MCLK
        2 => (0, true, 2),      // GP102/GP104/GP107/GP108: clk[0]=GPC2CLK, clk[2]=MCLK
        3..=9 => (0, false, 2), // GV100+: clk[0]=GPCCLK, clk[2]=MCLK
        _ => return Err(VbiosError::Version),
    };
    Ok(ClockDomains {
        table,
        gpc,
        mclk,
        gpc_div2,
    })
}

/// Factory overclock overrides parsed from `BIT 'P'` v2 `+0x98` (v1.0 table).
///
/// Observed in stock 580.196.07 on factory-overclocked Pascal boards (e.g. Zotac
/// GTX 1070 AMP Extreme `19da:1435`, VBIOS `86.04.50.00.98`, verified against the
/// live PMU supersurface `CLK_DOMAIN` / `VPSTATE` tables and `nvidia-smi -q`):
/// - Header (6 bytes): `[ver=0x10, hdr_sz>=6, s1_esz>=5, s1_cnt, s2_esz>=5, s2_cnt]`.
/// - Section 1 (`s1_cnt * s1_esz`): signed kHz deltas `[type: u8, delta_khz: i32]`
///   for overclockable `MASTER` clock domains in `BIT 'C'` order (e.g. `[0]` GPC2CLK,
///   `[1]` MCLK), applied to `CLK_DOMAIN+0x24`, P0 MCLK and, on GP10x, the P0 graphics maximum.
/// - Section 2 (`s2_cnt * s2_esz`): absolute kHz targets `[type: u8, freq_khz: u32]`
///   for factory-overclocked VPSTATE ratings (`[0]` RATED_TDP / Base, `[1]` TURBO_BOOST /
///   Boost), stored in GPC2CLK kHz when `gpc_div2` is true and GPCCLK kHz otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VbiosFactoryOcOverlay {
    pub base_gpc_khz: Option<u32>,
    pub boost_gpc_khz: Option<u32>,
    /// GPC2CLK delta of a GP10x board (a 2x clock), 0 on the Tesla P40 and on other boards.
    pub gpc2_delta_khz: i32,
    pub mclk_delta_khz: i32,
    pub preserve_cuda_max: bool,
}

impl VbiosFactoryOcOverlay {
    /// Nothing but the graphics delta: no factory Base or Boost target and no memory delta.
    fn is_graphics_delta_only(&self) -> bool {
        self.base_gpc_khz.is_none()
            && self.boost_gpc_khz.is_none()
            && self.mclk_delta_khz == 0
            && self.gpc2_delta_khz != 0
    }
}

/// The Factory OC overlay of an ACPI `_ROM` page, with the BAR0 PROM as its fallback. A graphics
/// delta alone does not stand for the memory, Base and Boost values: BAR0 is still asked for them.
pub fn acpi_factory_oc_or(
    acpi: Option<VbiosFactoryOcOverlay>,
    bar0: impl FnOnce() -> Option<VbiosFactoryOcOverlay>,
) -> Option<VbiosFactoryOcOverlay> {
    let Some(acpi) = acpi else {
        return bar0();
    };
    if !acpi.is_graphics_delta_only() {
        return Some(acpi);
    }
    Some(bar0().map_or(acpi, |bar0| VbiosFactoryOcOverlay {
        gpc2_delta_khz: acpi.gpc2_delta_khz,
        ..bar0
    }))
}

/// The Virtual P-state Table 2.0 (`0x20`/`0x21`, `_nv013055rm`), and whether its rows need a P-state
/// byte of 1 to 15, as in the Pascal decoder.
fn vpstate_v20(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    gpc_div2: bool,
) -> Result<(Table, bool), VbiosError> {
    let perf = image.token(BitTokenId::Perf, 2..=2, 0x3c)?;
    let at = image.pointer(&perf, 0x38)?;
    let sizes = |v| matches!(v, 0x20 | 0x21).then_some((11, 1));
    let table = image.header(at, Shape::CountFirst, sizes)?;
    if table.sub_size < 4 || table.count > 32 || table.sub_count > 32 {
        return Err(VbiosError::Version);
    }
    Ok((table, table.version == 0x20 && gpc_div2))
}

/// MHz of a clock domain in the row that header byte `byte` names, 0 without one.
fn vpstate_v20_mhz(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    (table, pascal): (Table, bool),
    byte: u32,
    domain: u8,
) -> Result<u32, VbiosError> {
    if domain >= table.sub_count {
        return Ok(0);
    }
    match vpstate_row(image, table, byte, pascal)? {
        Some((_, row)) => Ok(image.u32(table.sub(row, domain)?)? & 0x3fff),
        None => Ok(0),
    }
}

/// Header bytes of the Virtual P-state Table 2.0: the rows of RATED_TDP (Base, semantic 0x11),
/// TURBO_BOOST (0x12), BOOST (0x10) and CUDA_MAX (0x13, only in a header of 12 bytes or more).
const VP_RATED: u32 = 6;
const VP_TURBO: u32 = 7;
const VP_BOOST: u32 = 8;
const VP_CUDA: u32 = 11;

/// Whether Virtual P-state 2.0 has a valid `CUDA_MAX` row of its own (`cuda_idx != turbo_idx`), so
/// that a new `TURBO_BOOST` must not replace that rating.
#[inline(never)]
fn has_distinct_cuda_max(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    domains: &ClockDomains,
) -> Result<bool, VbiosError> {
    let Some(vpstates) = if_usable(vpstate_v20(image, domains.gpc_div2))? else {
        return Ok(false);
    };
    let Table {
        at,
        header_size,
        sub_count,
        ..
    } = vpstates.0;
    if u32::from(header_size) <= VP_CUDA || domains.gpc >= sub_count {
        return Ok(false);
    }
    Ok(image.u8(at + VP_TURBO)? != image.u8(at + VP_CUDA)?
        && vpstate_v20_mhz(image, vpstates, VP_CUDA, domains.gpc)? != 0)
}

/// Reads optional `BIT 'P'` v2 `+0x98` Factory OC v1.0 overrides for P-state 5.0 boards.
///
/// Kept separate from [`read_prom_vbios_p0_clocks`] (matching
/// [`read_prom_vbios_vpstate_v10_khz`]) so callers reading through a fallible ACPI
/// `_ROM` cache never let an unreadable optional Factory OC pointer/page discard valid
/// baseline P0 clocks, Maxwell VPSTATE 1.0 ratings, or ECC capability reads.
#[inline(never)]
pub fn read_prom_vbios_factory_oc(
    mut rd32: impl FnMut(u64) -> u32,
) -> Option<VbiosFactoryOcOverlay> {
    let mut image = open_prom_vbios_image(|addr| Some(rd32(addr)), false).ok()?;
    factory_oc(&mut image).ok().flatten()
}

/// `Ok(None)`: the ROM has no table, or every entry of its table is unused (flag 0 or 1, value 0; the
/// Tesla P4, P40 and P100 images are like this). An error: the answer is not known, for example
/// because a table is there and this decoder cannot use it.
#[inline(never)]
fn factory_oc(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
) -> Result<Option<VbiosFactoryOcOverlay>, VbiosError> {
    let Some(perf) = if_present(image.token(BitTokenId::Perf, 2..=2, 0x9c))? else {
        return Ok(None);
    };
    // Only P-state 5.0 boards use BIT 'P'+0x98 Factory OC v1.0; reject Maxwell P-state 4.0
    // before touching +0x98 so an ACPI-only Maxwell ROM never fetches an unused page.
    if !matches!(pstate_table(image, &perf)?, Some((_, 0x50))) {
        return Ok(None);
    }
    let Some(at) = if_present(image.pointer(&perf, 0x98))? else {
        return Ok(None);
    };
    let deltas = image.header(at, Shape::Plain, |v| (v == 0x10).then_some((6, 0)))?;
    let targets = image.second_rows(deltas)?.whole()?;
    let refused = |rows: Table| rows.count > 32 || (rows.count > 0 && rows.entry_size < 5);
    if refused(deltas) || refused(targets) {
        return Err(VbiosError::Version);
    }
    let mut used = false;
    for row in deltas.entries().chain(targets.entries()) {
        if image.u8(row)? > 1 || image.u32(row + 1)? != 0 {
            used = true;
            break;
        }
    }
    if !used {
        return Ok(None);
    }

    let clock = clock_token(image)?;
    let domains = clock_domains(image, &clock)?;
    let mut out = VbiosFactoryOcOverlay::default();
    if deltas.count > 0 {
        factory_oc_deltas(image, &domains, deltas, &mut out)?;
    }
    // Factory-overclocked VPSTATE targets: Base / RATED_TDP, then Boost / TURBO_BOOST.
    for (index, target) in [&mut out.base_gpc_khz, &mut out.boost_gpc_khz]
        .into_iter()
        .enumerate()
    {
        if let Some(row) = targets.entry(index as u8)
            && image.u8(row)? == 1
        {
            let khz = image.u32(row + 1)? / if domains.gpc_div2 { 2 } else { 1 };
            *target = in_range(khz, VBIOS_GPC_KHZ_RANGE).ok();
        }
    }
    if out == VbiosFactoryOcOverlay::default() {
        return Err(VbiosError::Version);
    }
    if out.boost_gpc_khz.is_some() {
        out.preserve_cuda_max = has_distinct_cuda_max(image, &domains)?;
    }
    Ok(Some(out))
}

/// Finds the deltas of GPC2CLK (GP10x) and MCLK. Each MASTER domain (`usage == 1`) of Clock Domains
/// 3.0/3.5 with a signed 16-bit MHz range at `+3..+7` that is not zero takes the next row.
#[inline(never)]
fn factory_oc_deltas(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    domains: &ClockDomains,
    deltas: Table,
    out: &mut VbiosFactoryOcOverlay,
) -> Result<(), VbiosError> {
    // The Tesla P40 (1b38) and Tesla P4 (1bb3) take their clocks from their own tables
    // ([`read_prom_vbios_tesla_clocks`]), which have no rule for a delta: none is read for them.
    let pcir = u32::from(image.u16(0x18)?);
    let takes_gpc_delta = domains.gpc_div2 && !matches!(image.u16(pcir + 6)?, 0x1b38 | 0x1bb3);
    let table = domains.table;
    if table.entry_size < 7 || table.count > 32 || table.whole().is_err() {
        return Ok(());
    }
    if domains.mclk >= table.count {
        return Ok(());
    }
    let mut rows = deltas.entries();
    for (domain, at) in (0..=domains.mclk).zip(table.entries()) {
        let usage = image.u8(at)? & 0x1f;
        let [min, max] = [image.u16(at + 3)?, image.u16(at + 5)?].map(|mhz| i32::from(mhz as i16));
        if usage != 1 || (min, max) == (0, 0) {
            continue;
        }
        let Some(row) = rows.next() else { break };
        let delta = if domain == domains.mclk {
            &mut out.mclk_delta_khz
        } else if takes_gpc_delta && domain == domains.gpc {
            &mut out.gpc2_delta_khz
        } else {
            continue;
        };
        if min <= max && image.u8(row)? == 1 {
            let khz = image.u32(row + 1)? as i32;
            if (min * 1000..=max * 1000).contains(&khz) {
                *delta = khz;
            }
        }
    }
    Ok(())
}

/// The P0 graphics maximum of a GP10x board with its factory delta, as stock makes it
/// (`_nv012441rm`): the sum in GPC2CLK MHz goes down to a step of 25.3125 MHz. Stock cuts the delta to
/// whole MHz before it adds it (`_nv020183rm`).
fn gp10x_gpc_max_with_delta(max_khz: u32, gpc2_delta_khz: i32) -> u32 {
    let gpc2_mhz = i64::from(max_khz) * 2 / 1000 + i64::from(gpc2_delta_khz / 1000);
    u32::try_from(gp10x_clock_step(gpc2_mhz, false) * 500).unwrap_or(0)
}

/// The next clock step of a GP10x 2x clock at or below `mhz`, or at or above it with `up`. A step is
/// 405/16 MHz, and its value is cut to whole MHz.
fn gp10x_clock_step(mhz: i64, up: bool) -> i64 {
    let below = ((mhz + 1) * 16 - 1) / 405;
    let value = below * 405 / 16;
    if up && value < mhz {
        (below + 1) * 405 / 16
    } else {
        value
    }
}

/// Applies validated `BIT 'P'` `+0x98` Factory OC overrides onto decoded P0/VPSTATE clocks;
/// returns `clocks` unchanged when no overlay is present or if applying it would leave bounds.
pub fn with_factory_oc(
    clocks: Option<VbiosP0Clocks>,
    overlay: Option<VbiosFactoryOcOverlay>,
) -> Option<VbiosP0Clocks> {
    let (Some(orig), Some(oc)) = (clocks, overlay) else {
        return clocks;
    };
    let mut merged = orig;
    if let Some(oc_base) = oc.base_gpc_khz {
        merged.base_gpc_khz = oc_base;
    }
    if let Some(oc_boost) = oc.boost_gpc_khz {
        merged.boost_gpc_khz = oc_boost;
        if !oc.preserve_cuda_max {
            merged.cuda_max_gpc_khz = oc_boost;
        }
    }
    if oc.mclk_delta_khz != 0 && merged.p0_mclk_khz != 0 {
        let adj = i64::from(merged.p0_mclk_khz) + i64::from(oc.mclk_delta_khz);
        if u32::try_from(adj).is_ok_and(|v| VBIOS_MCLK_KHZ_RANGE.contains(&v)) {
            merged.p0_mclk_khz = adj as u32;
        }
    }
    if oc.gpc2_delta_khz != 0 && merged.p0_gpc_max_khz != 0 {
        let max = gp10x_gpc_max_with_delta(merged.p0_gpc_max_khz, oc.gpc2_delta_khz);
        if VBIOS_GPC_KHZ_RANGE.contains(&max) {
            merged.p0_gpc_max_khz = max;
            // Stock makes this maximum from the P0 clock and the delta, with no look at the
            // Boost clock (`_nv050866rm`). The clamps below and the replies take the highest of
            // these clocks, so none of them stays above it.
            merged.base_gpc_khz = merged.base_gpc_khz.min(max);
            merged.boost_gpc_khz = merged.boost_gpc_khz.min(max);
            merged.cuda_max_gpc_khz = merged.cuda_max_gpc_khz.min(max);
        }
    }
    // A graphics delta alone that changed nothing leaves the record as it was.
    if oc.is_graphics_delta_only() && merged == orig {
        return clocks;
    }
    merged.boost_gpc_khz = merged.boost_gpc_khz.max(merged.base_gpc_khz);
    merged.cuda_max_gpc_khz = merged.cuda_max_gpc_khz.max(merged.base_gpc_khz);
    if merged.p0_gpc_max_khz != 0 {
        merged.p0_gpc_max_khz = merged.p0_gpc_max_khz.max(merged.boost_gpc_khz);
    }
    if !VBIOS_GPC_KHZ_RANGE.contains(&merged.base_gpc_khz)
        || !VBIOS_GPC_KHZ_RANGE.contains(&merged.boost_gpc_khz)
        || !VBIOS_GPC_KHZ_RANGE.contains(&merged.cuda_max_gpc_khz)
        || (merged.p0_gpc_max_khz != 0 && !VBIOS_GPC_KHZ_RANGE.contains(&merged.p0_gpc_max_khz))
        || !VBIOS_MCLK_KHZ_RANGE.contains(&merged.p0_mclk_khz)
    {
        return Some(orig);
    }
    Some(merged)
}

/// Minimum, maximum and nominal MHz of a clock of the P-state Table 5.0.
fn pstate50_clock(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    at: u32,
) -> Result<[u16; 3], VbiosError> {
    let (nominal, range) = (image.u16(at)?, image.u32(at + 2)?);
    let clocks = crate::gpu::gp100_perf_tables::ClockBounds::from_pstate_words(nominal, range);
    Ok([clocks.min_mhz, clocks.max_mhz, clocks.nominal_mhz])
}

/// The graphics and the memory clock of P0 in the P-state Table 5.0, as [`pstate50_clock`]. Takes the
/// rows before a cut.
#[inline(never)]
fn pstate50_p0(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    at: u32,
    domains: &ClockDomains,
) -> Result<[[u16; 3]; 2], VbiosError> {
    let table = image.header(at, Shape::CountFirst, |v| (v == 0x50).then_some((10, 2)))?;
    if table.count > 16 || table.sub_size < 6 || table.sub_count > 32 {
        return Err(VbiosError::Version);
    }
    if domains.gpc.max(domains.mclk) >= table.sub_count {
        return Err(VbiosError::Bounds);
    }
    let row = image.find(table, PSTATE_P0)?;
    let [gpc, mclk] = [domains.gpc, domains.mclk].map(|domain| table.sub(row, domain));
    let (gpc, mclk) = (gpc?, mclk?);
    Ok([pstate50_clock(image, gpc)?, pstate50_clock(image, mclk)?])
}

/// Reads per-board `(base_gpc_khz, boost_gpc_khz, p0_mclk_khz)` from PROM VBIOS tables
/// (`BIT 'C'` Clock Domains 3.0/3.5 `_nv013024rm`/`_nv059905rm`, `BIT 'P'` P-state 5.0
/// `_nv013091rm`/`_nv013087rm`/`_nv000258rm`, Virtual P-state 2.0 `_nv013055rm`) through
/// 32-bit BAR0 reads with no stack ROM buffer. A Maxwell P-state 4.0 table yields only
/// `p0_mclk_khz`; the graphics clocks stay 0, which means "not provided". Optional
/// `BIT 'P'` `+0x98` Factory OC overrides are decoded separately by
/// [`read_prom_vbios_factory_oc`] (or combined via [`read_prom_vbios_clocks`]).
#[inline(never)]
pub fn read_prom_vbios_p0_clocks(mut rd32: impl FnMut(u64) -> u32) -> Option<VbiosP0Clocks> {
    let mut image = open_prom_vbios_image(|addr| Some(rd32(addr)), false).ok()?;
    p0_clocks(&mut image).ok()
}

#[inline(never)]
fn p0_clocks(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
) -> Result<VbiosP0Clocks, VbiosError> {
    let perf = image.token(BitTokenId::Perf, 2..=2, 4)?;
    let pstates = pstate_table(image, &perf)?;
    // Maxwell (P-state Table 4.0): only the P0 memory clock is taken. The graphics clocks of
    // this table are not decoded here, and the Virtual P-state 1.0 table has its own entry
    // point (`read_prom_vbios_vpstate_v10_khz`), so a failed read for it cannot discard
    // this result. Without a usable P0 memory clock the arch defaults stay.
    if matches!(pstates, Some((_, 0x40))) {
        return Ok(VbiosP0Clocks {
            base_gpc_khz: 0,
            boost_gpc_khz: 0,
            cuda_max_gpc_khz: 0,
            p0_gpc_max_khz: 0,
            p0_mclk_khz: pstate40_p0_mclk_khz(image, &perf)?,
        });
    }

    let clock = clock_token(image)?;
    let domains = clock_domains(image, &clock)?;
    let gpc_scale = if domains.gpc_div2 { 500u32 } else { 1000u32 };
    let p0 = match pstates {
        Some((at, _)) => if_usable(pstate50_p0(image, at, &domains))?,
        None => None,
    };
    let [[_, p0_gpc_max, p0_gpc_nom], [_, mclk_max, mclk_nom]] =
        p0.unwrap_or_default().map(|clock| clock.map(u32::from));
    let p0_mclk_mhz = mclk_nom.max(mclk_max);

    // Overlay Virtual P-state Table 2.0 for Base / Boost / CUDA_MAX.
    let [mut vp_base_gpc, mut vp_boost_gpc, mut vp_cuda_gpc, mut vp_mclk_mhz] = [0u32; 4];
    if let Some(vpstates) = if_usable(vpstate_v20(image, domains.gpc_div2))? {
        let raw_rated = vpstate_v20_mhz(image, vpstates, VP_RATED, domains.gpc)?;
        let mut raw_turbo = vpstate_v20_mhz(image, vpstates, VP_TURBO, domains.gpc)?;
        let raw_boost = vpstate_v20_mhz(image, vpstates, VP_BOOST, domains.gpc)?;
        let raw_cuda = vpstate_v20_mhz(image, vpstates, VP_CUDA, domains.gpc)?;
        if vpstates.1 && !VBIOS_GPC_KHZ_RANGE.contains(&raw_turbo.saturating_mul(gpc_scale)) {
            raw_turbo = 0;
        }
        let first_set = |clocks: [u32; 3]| clocks.into_iter().find(|&mhz| mhz != 0).unwrap_or(0);
        vp_base_gpc = first_set([raw_rated, raw_boost, 0]);
        vp_boost_gpc = first_set([raw_turbo, raw_boost, raw_cuda]);
        vp_cuda_gpc = first_set([raw_cuda, raw_turbo, raw_boost]);
        for byte in [VP_RATED, VP_CUDA, VP_TURBO] {
            if vp_mclk_mhz == 0 {
                vp_mclk_mhz = vpstate_v20_mhz(image, vpstates, byte, domains.mclk)?;
            }
        }
    }

    let base_gpc_mhz = if vp_base_gpc != 0 {
        vp_base_gpc
    } else if p0_gpc_nom != 0 {
        p0_gpc_nom
    } else {
        p0_gpc_max
    };
    let boost_gpc_mhz = if vp_boost_gpc != 0 {
        vp_boost_gpc
    } else {
        p0_gpc_max
    };
    let cuda_max_gpc_mhz = if vp_cuda_gpc != 0 {
        vp_cuda_gpc
    } else {
        p0_gpc_max
    };
    let mclk_mhz = if p0_mclk_mhz != 0 {
        p0_mclk_mhz
    } else {
        vp_mclk_mhz
    };

    let base_gpc_khz = base_gpc_mhz.saturating_mul(gpc_scale);
    let boost_gpc_khz = boost_gpc_mhz.saturating_mul(gpc_scale).max(base_gpc_khz);
    let cuda_max_gpc_khz = cuda_max_gpc_mhz.saturating_mul(gpc_scale).max(base_gpc_khz);
    let p0_gpc_max_raw = p0_gpc_max.saturating_mul(gpc_scale);
    let p0_gpc_max_khz = if VBIOS_GPC_KHZ_RANGE.contains(&p0_gpc_max_raw) {
        p0_gpc_max_raw
    } else {
        0
    };
    let p0_mclk_khz = mclk_mhz.saturating_mul(1000);

    if !VBIOS_GPC_KHZ_RANGE.contains(&base_gpc_khz)
        || !VBIOS_GPC_KHZ_RANGE.contains(&boost_gpc_khz)
        || !VBIOS_GPC_KHZ_RANGE.contains(&cuda_max_gpc_khz)
        || !VBIOS_MCLK_KHZ_RANGE.contains(&p0_mclk_khz)
    {
        return Err(VbiosError::Bounds);
    }

    Ok(VbiosP0Clocks {
        base_gpc_khz,
        boost_gpc_khz,
        cuda_max_gpc_khz,
        p0_gpc_max_khz,
        p0_mclk_khz,
    })
}

/// 0x20800802 `NV2080_CTRL_CMD_BIOS_GET_INFO` (v1 converter, 16-byte top params +
/// `count * 8` nested list of `(index, data)` pairs) using live PROM BIT VBIOS version.
#[inline(never)]
pub fn bios_info_v1_with_version(
    bios_version: u32,
    oem_version: u8,
    params: &[u8],
    nested: &mut [u8],
) -> NvStatus {
    let count = match crate::rmapi::gpu::v1_info_list_nonzero_count(
        params,
        nested,
        crate::rmapi::gpu::BIOS_INFO_MAX_SIZE,
    ) {
        Ok(n) => n,
        Err(st) => return st,
    };
    for i in 0..count {
        let idx = get(nested, 8 * i);
        let Some(val) = bios_revision(bios_version, oem_version, idx) else {
            return status::INVALID_ARGUMENT;
        };
        put(nested, 8 * i + 4, val);
    }
    status::OK
}

/// `NV2080_CTRL_BIOS_INFO_INDEX_REVISION` (0) and `_OEM_REVISION` (1), the two public BIOS
/// info indices: OBJVBIOS+`0x3bc` and +`0x3c0`, read by `_nv060100rm` (`0x063cc3e0`) [D]. Here
/// they come from the PROM BIT `'B'` token (`read_prom_bios_version`).
fn bios_revision(bios_version: u32, oem_version: u8, index: u32) -> Option<u32> {
    match index {
        0 => Some(bios_version),
        1 => Some(u32::from(oem_version)),
        _ => None,
    }
}

/// One `{ index, data }` entry of `BIOS_GET_INFO_V2` as `_nv057395rm` answers it: the data
/// stored (`None`: the entry is left as it is) and the status the entry sets (`None`: the
/// status so far is kept).
///
/// Indices 3..=11 are internal (not in `ctrl2080bios.h`): `_nv021824rm` bytes (3, 4),
/// OBJVBIOS+`0x534` bit 1 (5), +`0xf50` behind GPU+`0x98a` (6), +`0x1254`, +`0xfd8`,
/// +`0x1258`, +`0x125c` (7..=10) and the PCIR word of `_nv060058rm` (11). nvdriver keeps none
/// of them, so they answer 0, which is stock's answer for a VBIOS object with those fields
/// clear and GPU+`0x98a` set. Index 2 and indices above 11 store 0 and set
/// `INVALID_ARGUMENT`; the walk goes on.
pub fn bios_info_v2_entry(
    bios_version: u32,
    oem_version: u8,
    index: u32,
) -> (Option<u32>, Option<NvStatus>) {
    match bios_revision(bios_version, oem_version, index) {
        Some(value) => (Some(value), None),
        None if (3..=11).contains(&index) => (Some(0), None),
        None => (Some(0), Some(status::INVALID_ARGUMENT)),
    }
}

/// 0x20800810 `NV2080_CTRL_CMD_BIOS_GET_INFO_V2` (124 bytes: count, 15 inline
/// `{ index, data }`) on the native path: the monolithic-RM handler `_nv057395rm`
/// (`0x0675a3e0`), which `_nv006046rm` binds to subdevice slot `0x178` for RM variant 2,
/// PF_MONOLITHIC (`gpu::gv100::PF_MONOLITHIC_HAL_INDEX`; `0x06d70280`) [D]. Variant 0 binds
/// `_nv057396rm` (zeroes every entry) and the other variants a `NOT_SUPPORTED` stub.
/// - OBJVBIOS (GPU+`0x20c8`) absent, tested before the count (`0x0675a409` -> `0x0675a6b0`):
///   `INVALID_STATE`, list untouched. Here `vbios` is `None` until activation has read the VBIOS;
/// - `count` outside 1..=15: `INVALID_ARGUMENT`, list untouched;
/// - each entry: [`bios_info_v2_entry`]; the reply is the last status an entry set.
///
/// Not modelled: GPU+`0x9a0` set (`NOT_SUPPORTED`;
/// 0 on GV100, `analysis/closed-driver-580/first-open-spine.md`). Checked against the
/// original under Unicorn (`tools/generate_bios_info_v2_oracle.py`).
#[inline(never)]
pub fn bios_info_v2_with_version(vbios: Option<(u32, u8)>, params: &mut [u8]) -> NvStatus {
    if params.len() < 124 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some((bios_version, oem_version)) = vbios else {
        return status::INVALID_STATE;
    };
    let count = get(params, 0);
    if count.wrapping_sub(1) >= 15 {
        return status::INVALID_ARGUMENT;
    }
    let mut reply = status::OK;
    for i in 0..count as usize {
        let (data, entry_status) =
            bios_info_v2_entry(bios_version, oem_version, get(params, 4 + 8 * i));
        if let Some(data) = data {
            put(params, 8 + 8 * i, data);
        }
        if let Some(entry_status) = entry_status {
            reply = entry_status;
        }
    }
    reply
}

/// 0x20800802 `NV2080_CTRL_CMD_BIOS_GET_INFO` with default GV100 VBIOS fallback.
#[inline(never)]
pub fn bios_info_v1(params: &[u8], nested: &mut [u8]) -> NvStatus {
    bios_info_v1_with_version(0x8800_4300, 0x03, params, nested)
}

/// 0x2080013f `_nv057831rm` (`NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO`, 136 bytes),
/// populated from live SPI/PROM InfoROM `OBD` when available; returns `NOT_SUPPORTED`
/// when no live OBD object is present instead of fabricating a board serial number.
#[inline(never)]
pub fn gpu_oem_board_info_from_inforom(
    inforom: Option<&crate::gpu::inforom_spi::LiveInfoRom>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 136 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    let Some(obd) = inforom.and_then(|ir| ir.obd) else {
        return status::NOT_SUPPORTED;
    };
    put(params, 0x00, obd.build_date);
    if obd.marketing_name[0] != 0 {
        let mut i = 0usize;
        while i < 24 {
            params[0x04 + i] = core::hint::black_box(obd.marketing_name[i]);
            i += 1;
        }
    }
    if obd.serial_number[0] != 0 {
        let mut i = 0usize;
        while i < 16 {
            params[0x1c + i] = core::hint::black_box(obd.serial_number[i]);
            i += 1;
        }
    }
    if obd.part_number[0] != 0 {
        let mut i = 0usize;
        while i < 20 {
            params[0x44 + i] = core::hint::black_box(obd.part_number[i]);
            i += 1;
        }
    }
    status::OK
}

/// 0x2080013f `_nv057831rm` (`NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO`, 136 bytes).
/// Returns `NOT_SUPPORTED` when no live InfoROM OBD object is available instead of
/// fabricating a single-board V100-SXM2 serial number (`0322718017841`).
#[inline(never)]
pub fn gpu_oem_board_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 136 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    status::NOT_SUPPORTED
}

/// 0x208001a4 `_nv057788rm` -> `_nv030456rm` (`NV2080_CTRL_CMD_GPU_GET_CHIP_DETAILS`, the GPU
/// part number, 16 bytes) for a board whose chip SKU was not read: `"1DB5-896-A1"`.
#[inline(never)]
pub fn gpu_part_number(device_id: u16, revision: u32, params: &mut [u8]) -> NvStatus {
    gpu_part_number_with_sku(device_id, *b"896\0", revision, params)
}

/// 0x208001a4 with the chip SKU given (`chipSku`, NUL-terminated). `revision` is the major
/// revision in bits 7:4 and the minor revision in bits 3:0 (`GpuFacts::part_revision`).
#[inline(never)]
pub fn gpu_part_number_with_sku(
    device_id: u16,
    chip_sku: [u8; 4],
    revision: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    put(params, 0x00, u32::from(device_id));
    crate::le::idx::copy(&mut params[0x04..0x08], &chip_sku);
    put(params, 0x08, revision >> 4 & 0xf); // major, 0xa prints as "A"
    put(params, 0x0c, revision & 0xf); // minor
    status::OK
}

/// 0x20800156 `_nv057818rm` (`NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION`, 16 bytes),
/// populated from live SPI/PROM InfoROM `IMG` when available.
#[inline(never)]
pub fn gpu_inforom_image_version_from_inforom(
    inforom: Option<&crate::gpu::inforom_spi::LiveInfoRom>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    if let Some(ir) = inforom {
        let mut ver = [0u8; 16];
        if ir.format_image_version(&mut ver) {
            let mut i = 0usize;
            while i < 16 {
                params[i] = ver[i];
                i += 1;
            }
            return status::OK;
        }
    }
    zero_slice(params);
    status::NOT_SUPPORTED
}

/// 0x20800156 `_nv057818rm` -> `_nv037086rm` (`NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION`,
/// 16 bytes): returns `NOT_SUPPORTED` when no live InfoROM `IMG` object was read.
#[inline(never)]
pub fn gpu_inforom_image_version(params: &mut [u8]) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    status::NOT_SUPPORTED
}

/// 0x2080014b `_nv057819rm` -> `_nv037095rm` (`NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION`,
/// 5 bytes: `[type0, type1, type2, major, minor]`), for GPUs with GSP-RM.
///
/// `pci_device_id` selects board-captured stock answers. GA104 (GeForce RTX 3070,
/// `0x2484`) and TU104GL (Quadro RTX 4000, `0x1eb1`) were recorded against stock
/// 595.104.02 on 2026-12-11 (`tools/ioctl_capture`, both dies): every queried object
/// answers OK — OBD 2.0 on GA104 / 1.1 on TU104GL, PWR/CFG/EEN/PBL 0.0. The single
/// table below has P100/GP102-era provenance and answers OBJECT_NOT_FOUND for
/// PWR/CFG plus wrong versions for EEN/PBL on those boards. The durable fix reads
/// the board's real InfoROM (the `gp100_inforom` pattern); until then the captured
/// boards get their captured answers and every other device keeps the prior table.
#[inline(never)]
pub fn gpu_inforom_object_version(params: &mut [u8], pci_device_id: u32) -> NvStatus {
    if params.len() < 5 {
        return status::INVALID_PARAM_STRUCT;
    }
    let tag = [params[0], params[1], params[2]];
    let dev = pci_device_id >> 16;
    if dev == 0x2484 || dev == 0x1eb1 {
        let (major, minor) = if crate::le::idx::eq(&tag, b"OBD") {
            if dev == 0x2484 {
                (2, 0)
            } else {
                (1, 1)
            }
        } else if crate::le::idx::eq(&tag, b"PWR")
            || crate::le::idx::eq(&tag, b"CFG")
            || crate::le::idx::eq(&tag, b"EEN")
            || crate::le::idx::eq(&tag, b"PBL")
        {
            (0, 0)
        } else if crate::le::idx::eq(&tag, b"ECC") {
            (5, 0)
        } else {
            return status::OBJECT_NOT_FOUND;
        };
        params[3] = major;
        params[4] = minor;
        return status::OK;
    }
    let (major, minor) = if crate::le::idx::eq(&tag, b"OBD") {
        (1, 1)
    } else if crate::le::idx::eq(&tag, b"ECC") {
        (5, 0)
    } else if crate::le::idx::eq(&tag, b"EEN") {
        (1, 0)
    } else if crate::le::idx::eq(&tag, b"PBL") {
        (3, 0)
    } else {
        return status::OBJECT_NOT_FOUND; // 0x57 (matches stock for PWR/CFG)
    };
    params[3] = major;
    params[4] = minor;
    status::OK
}

/// 0x2080013f `NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO` on a Tesla P100 PCIe 16 GB or GV100, from the
/// InfoROM OBD object of its flash file system (`gpu::gp100_inforom`). The fields of
/// `NV2080_CTRL_GPU_GET_OEM_BOARD_INFO_PARAMS` (`ctrl2080gpu.h`) up to `board699PartNumber`
/// are, in order and size, the fields of `INFOROM_OBD_OBJECT_V1_XX` after its 8-byte header
/// (`ifrstruct.h`), so they are copied as they are: buildDate 0x00, marketingName 0x04,
/// serialNumber 0x1c, memory fields 0x2c..0x47, productPartNumber 0x47 ("Board Part
/// Number"), boardRevision 0x5b, boardType 0x5e, board699PartNumber 0x5f.
/// board965PartNumber (0x73) is not in a v1 OBD and stays 0. `NOT_SUPPORTED` without an
/// intact OBD.
#[inline(never)]
pub fn gp100_oem_board_info(
    inforom: Option<&crate::gpu::gp100_inforom::Gp100InfoRom>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 136 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    let Some(obd) = inforom.and_then(|ir| ir.obd()) else {
        return status::NOT_SUPPORTED;
    };
    let mut i = 0usize;
    while i < 0x73 {
        params[i] = core::hint::black_box(obd[8 + i]);
        i += 1;
    }
    status::OK
}

/// 0x20800156 `NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION` on a Tesla P100 PCIe 16 GB or GV100:
/// the IMG version string of the flash file system; `NOT_SUPPORTED` without an intact IMG, also
/// where stock names the damage (stock divergence SD-104).
#[inline(never)]
pub fn gp100_inforom_image_version(
    inforom: Option<&crate::gpu::gp100_inforom::Gp100InfoRom>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    let mut version = [0u8; 16];
    if !inforom.is_some_and(|ir| ir.image_version_into(&mut version)) {
        return status::NOT_SUPPORTED;
    }
    let mut i = 0usize;
    while i < 16 {
        params[i] = core::hint::black_box(version[i]);
        i += 1;
    }
    status::OK
}

/// 0x2080014b `NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION` on a GPU without GSP-RM: NOT_SUPPORTED
/// when no flash file system was read, as stock answers without an InfoROM (`_nv057819rm`), else the
/// version in the object header there. nvidia-smi's "OEM Object" is the
/// OBD answer, "ECC Object" the ECC one. An object the InfoROM does not hold (stock prints
/// "Power Management Object" N/A on these cards) answers `OBJECT_NOT_FOUND`, which
/// nvidia-smi shows as N/A.
#[inline(never)]
pub fn gp100_inforom_object_version(
    inforom: Option<&crate::gpu::gp100_inforom::Gp100InfoRom>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 5 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(inforom) = inforom else {
        return status::NOT_SUPPORTED;
    };
    let tag = [params[0], params[1], params[2]];
    match inforom.object_version(&tag) {
        Some((version, subversion)) => {
            params[3] = version;
            params[4] = subversion;
            status::OK
        }
        None => status::OBJECT_NOT_FOUND,
    }
}

/// 0x20800133 (`NV2080_CTRL_CMD_GPU_QUERY_ECC_CONFIGURATION`, 8 bytes) from what [`read_ecc_modes`] found.
#[inline(never)]
pub fn gpu_query_ecc_configuration(modes: EccModes, params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    let (configured, default_on) = match modes {
        Ok((configured, Some(default_on))) => (configured, default_on),
        // stock divergence SD-113: stock has the VBIOS in memory, so the default is always known there.
        Ok((_, None)) => return status::NOT_SUPPORTED,
        Err(st) => return st,
    };
    put(params, 0, u32::from(configured));
    put(params, 4, u32::from(default_on));
    status::OK
}

/// 0x2080b400 (`NV2080_CTRL_CMD_ECC_GET_AGGREGATE_ERROR_COUNTS`, 1440 bytes = 36 × 40-byte
/// `NV2080_CTRL_ECC_COUNTS` entries).
///
/// Unit index mapping verified directly from `libnvidia-ml.so.580.178.04` (`0xd8420` jump table
/// at `0x1be6c0` and `0xd87a0` parser):
/// - unit 0 (`0x000`): `LRF` (`NVML_MEMORY_LOCATION_REGISTER_FILE`)
/// - unit 1 (`0x028`): `CBU` (`NVML_MEMORY_LOCATION_CBU`)
/// - unit 3 (`0x078`): `L1TAG` (`NVML_MEMORY_LOCATION_L1_CACHE`)
/// - unit 4 (`0x0a0`): `SHM` (`NVML_MEMORY_LOCATION_L1_CACHE`)
/// - unit 8 (`0x140`): `LTC` (`NVML_MEMORY_LOCATION_L2_CACHE`)
/// - unit 9 (`0x168`): `DRAM` (`NVML_MEMORY_LOCATION_DEVICE_MEMORY`)
///
/// Each 40-byte `NV2080_CTRL_ECC_COUNTS` record layout (`0xd87ef`, `0xd8843`):
/// - `+0x00`: `flags` (`u32`, bit 0 = `VALID`, bit 1 = `UNIQUE_VALID`)
/// - `+0x08`: `correctedTotalCounts` (`u64`)
/// - `+0x10`: `correctedUniqueCounts` (`u64`)
/// - `+0x18`: `uncorrectedTotalCounts` (`u64`)
/// - `+0x20`: `uncorrectedUniqueCounts` (`u64`)
#[inline(never)]
pub fn ecc_aggregate_error_counts(ecc_enabled: bool, params: &mut [u8]) -> NvStatus {
    ecc_aggregate_error_counts_with_dram(ecc_enabled, !ecc_enabled, 0, 0, params)
}

/// 0x2080b400 with live BAR0 FBPA DRAM SBE/DBE counts at `NV2080_ECC_UNITS_DRAM` (unit 9, `0x168`).
/// Returns `NV_ERR_NOT_SUPPORTED` (`0x56`) when `ecc_enabled` is true without a complete live sample.
#[inline(never)]
pub fn ecc_aggregate_error_counts_with_dram(
    ecc_enabled: bool,
    live_ecc_valid: bool,
    dram_sbe: u64,
    dram_dbe: u64,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 1440 {
        return status::INVALID_PARAM_STRUCT;
    }
    if ecc_enabled && !live_ecc_valid {
        return status::NOT_SUPPORTED;
    }
    zero_slice(params);
    if ecc_enabled {
        const WORDS: [(usize, u32); 6] = [
            (0x000, 0x3), // unit 0: LRF (Register File): VALID | UNIQUE_VALID
            (0x028, 0x3), // unit 1: CBU: VALID | UNIQUE_VALID
            (0x078, 0x3), // unit 3: L1TAG: VALID | UNIQUE_VALID
            (0x0a0, 0x3), // unit 4: SHM: VALID | UNIQUE_VALID
            (0x140, 0x1), // unit 8: LTC (L2): VALID
            (0x168, 0x1), // unit 9: DRAM (Device Memory): VALID
        ];
        apply_words(params, &WORDS);
        // Unit 9 (DRAM) starts at 9 * 0x28 = 0x168:
        //   +0x08 (0x170) = correctedTotalCounts (SBE)
        //   +0x18 (0x180) = uncorrectedTotalCounts (DBE)
        put(params, 0x170, dram_sbe as u32);
        put(params, 0x174, (dram_sbe >> 32) as u32);
        put(params, 0x180, dram_dbe as u32);
        put(params, 0x184, (dram_dbe >> 32) as u32);
    }
    status::OK
}

/// `NV2080_ECC_UNITS_DRAM`, the unit of the FBPA counters in `0x2080b400` and `0x2080b402`.
pub const ECC_UNIT_DRAM: u32 = 9;

/// Takes the valid flags of every unit but DRAM out of a `0x2080b400` reply, for a GPU whose other counters are not
/// read (stock divergence SD-148).
pub fn ecc_aggregate_keep_dram_only(params: &mut [u8]) {
    for unit in (0..36).filter(|&unit| unit != ECC_UNIT_DRAM as usize) {
        put(params, unit * 40, 0);
    }
}

/// 0x2080b402 (`NV2080_CTRL_CMD_ECC_GET_DETAILED_ERROR_COUNTS`, 56 bytes).
#[inline(never)]
pub fn ecc_detailed_error_counts(ecc_enabled: bool, params: &mut [u8]) -> NvStatus {
    ecc_detailed_error_counts_with_dram(ecc_enabled, !ecc_enabled, 0, &[0; 16], &[0; 16], params)
}

/// 0x2080b402 with live per-partition BAR0 FBPA DRAM SBE/DBE counts.
/// Returns `NV_ERR_NOT_SUPPORTED` (`0x56`) when `ecc_enabled` is true without a complete live sample.
///
/// Verified against `libnvidia-ml.so.580.178.04` (`0xd8e1e..0xd8ea7`):
/// - `+0x00`: `unit` (`9` = `NV2080_ECC_UNITS_DRAM`)
/// - `+0x04`: `location` (index among the enabled FBPA partitions, the bits of `partitions`: stock's callers of
///   `_nv044642rm` step over a disabled one)
/// - `+0x08`: `sublocation` (subpartition index `0..2`; `per_fbpa_*` already sums both
///   subpartitions, so report it on `sublocation == 0` to prevent 2x double-counting)
/// - `+0x10`: `eccCounts.flags` (`0x1` for DRAM/LTC, `0x3` for SRAM units)
/// - `+0x18`: `eccCounts.correctedTotalCounts` (`u64`, SBE)
/// - `+0x20`: `eccCounts.correctedUniqueCounts` (`u64`)
/// - `+0x28`: `eccCounts.uncorrectedTotalCounts` (`u64`, DBE)
/// - `+0x30`: `eccCounts.uncorrectedUniqueCounts` (`u64`)
#[inline(never)]
pub fn ecc_detailed_error_counts_with_dram(
    ecc_enabled: bool,
    live_ecc_valid: bool,
    partitions: u32,
    per_fbpa_sbe: &[u64; 16],
    per_fbpa_dbe: &[u64; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 56 {
        return status::INVALID_PARAM_STRUCT;
    }
    let unit = get(params, 0);
    let loc = get(params, 4);
    let subloc = get(params, 8);
    let partition = crate::gpu::gr_init::nth_set_bit(partitions, loc)
        .map(|bit| bit as usize)
        .filter(|&bit| bit < per_fbpa_sbe.len());
    if ecc_enabled && unit == ECC_UNIT_DRAM && subloc == 0 && partition.is_some() && !live_ecc_valid
    {
        return status::NOT_SUPPORTED;
    }
    zero_slice(params);
    put(params, 0, unit);
    put(params, 4, loc);
    put(params, 8, subloc);
    if ecc_enabled {
        let flags = if unit == 8 || unit == ECC_UNIT_DRAM {
            0x1
        } else {
            0x3
        };
        put(params, 0x10, flags);
        if let (ECC_UNIT_DRAM, 0, Some(partition)) = (unit, subloc, partition) {
            crate::le::idx::put_u64(params, 0x18, per_fbpa_sbe[partition]);
            crate::le::idx::put_u64(params, 0x28, per_fbpa_dbe[partition]);
        }
    }
    status::OK
}

/// 0xc3e10101 `_nv029277rm` (`NVC3E1_CTRL_CMD_FB_GET_ECC_COUNTS`, 1552 = 0x610 bytes).
/// Exact 580.178.04 layout verified from `libnvidia-ml.so.580.178.04` (`0xd833f..0xd83cf`):
/// zeroes all 1552 bytes, sets header `sliceCount=4`, `subPartitionCount=2`,
/// `partitionCount=16`, and populates DRAM entries at
/// `(5 + partition * 6 + subpartition) * 16` (`{ u64 uncorrected_dbe, u64 corrected_sbe }`).
/// Returns `NV_ERR_NOT_SUPPORTED` (`0x56`) when `ecc_enabled` is true without a complete live sample.
#[inline(never)]
pub fn fb_ecc_get_errors_with_dram(
    ecc_enabled: bool,
    live_ecc_valid: bool,
    per_fbpa_sbe: &[u64; 16],
    per_fbpa_dbe: &[u64; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 0x610 {
        return status::INVALID_PARAM_STRUCT;
    }
    if ecc_enabled && !live_ecc_valid {
        return status::NOT_SUPPORTED;
    }
    zero_slice(params);
    put(params, 0x00, 4); // sliceCount
    put(params, 0x04, 2); // subPartitionCount
    put(params, 0x08, 16); // partitionCount
    put(params, 0x0c, 0); // flags
    if ecc_enabled {
        let mut part = 0usize;
        while part < 16 {
            let off = (5 + part * 6) * 16;
            if off + 16 <= params.len() {
                // +0x00 = uncorrected (DBE), +0x08 = corrected (SBE).
                crate::le::idx::put_u64(params, off, per_fbpa_dbe[part]);
                crate::le::idx::put_u64(params, off + 8, per_fbpa_sbe[part]);
            }
            part += 1;
        }
    }
    status::OK
}

/// Clears `executed` in every instruction of a `NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2` request, as stock's
/// `subdeviceCtrlCmdThermalSystemExecuteV2_IMPL` does before it sends one to GSP-RM. NVML reuses the buffer of its
/// previous call, and GSP-RM skips an instruction that arrives marked as executed (Quadro RTX 6000, 580.178.04).
pub fn thermal_system_execute_v2_clear_executed(params: &mut [u8]) {
    if params.len() < 1432 {
        return;
    }
    for i in 0..(get(params, 20) as usize).min(32) {
        put(params, 24 + 44 * i + 4, 0);
    }
}

/// Hardware geometry and ECC enablement inputs shared by Pascal `0xc0e1` (`GP100_SUBDEVICE_FB`)
/// controls (`_nv044860rm`, `_nv045111rm`, `_nv044836rm`, `_nv037265rm`, `_nv029290rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct C0e1EccGeometry {
    pub partition_count: u32,
    pub subpartition_count: u32,
    pub ltc_slice_count: u32,
    pub dram_ecc_enabled: bool,
    pub ltc_ecc_enabled: bool,
    pub is_gp100: bool,
    pub geometry_valid: bool,
    /// The unmodified hardware reading of the FBPA ECC-control register `0x9a050c` was valid
    /// and says ECC is off (the `disable_ecc=1` reporting override does not set this). Stock
    /// has no fault-address records in that state, so `0xc0e10103`/`0xc0e10104` and
    /// `0xc0e10106` may return their empty replies without a live DRAM sample. Unknown stays
    /// `false`, keeping the fail-closed path.
    pub ecc_disabled_known: bool,
}

#[inline]
const fn is_subp_active(active_subp_mask: u32, phys: usize, subp: usize) -> bool {
    active_subp_mask == 0 || (active_subp_mask & (1u32 << (phys * 2 + subp))) != 0
}

fn nth_active_phys_fbpa(active_subp_mask: u32, logical_p: usize) -> usize {
    if active_subp_mask == 0 {
        return logical_p.min(15);
    }
    let fbpa_mask = u32::from(super::gpu::GpuFacts::subp_mask_to_fbpa_mask(
        active_subp_mask,
    ));
    crate::gpu::gr_init::nth_set_bit(fbpa_mask, logical_p as u32)
        .map_or_else(|| logical_p.min(15), |bit| (bit as usize).min(15))
}

/// 0xc0e10101 `_nv029276rm` -> `_nv044860rm` (`NVC0E1_CTRL_CMD_FB_GET_ECC_COUNTS`, 1040 = 0x410 B).
/// Verified in `nv-kernel.o_binary` (`0x4908d0`) and `libnvidia-ml.so.580.178.04` (`0xd7580`):
/// clamps `[ltcSliceCount, subPartitionCount, partitionCount]`, zeroes `params[0x10..0x410]`,
/// and writes 16 × 64-byte partition blocks where subpartitions `0..subPartitionCount` sit at
/// `+0x20` and `+0x30` with `{ u64 corrected_sbe (+0x00), u64 uncorrected_dbe (+0x08) }`.
/// Maps logical partition index `p` to its physical FBPA slot via `active_subp_mask` so
/// floorswept holes never drop higher active partitions.
/// Returns `NV_ERR_NOT_SUPPORTED` (`0x56`) when hardware FB geometry is unavailable, or when
/// `dram_ecc_enabled` is true without a valid live FBPA sample. When `ltc_ecc_enabled` is true the
/// header says 0 slices (stock divergence SD-148: volatile GP100 LTC ECC counters are not wired yet).
#[inline(never)]
pub fn fb_c0e1_get_ecc_counts(
    geo: C0e1EccGeometry,
    active_subp_mask: u32,
    live_ecc_valid: bool,
    per_subp_sbe: &[[u64; 2]; 16],
    per_subp_dbe: &[[u64; 2]; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 0x410 {
        return status::INVALID_PARAM_STRUCT;
    }
    if !geo.geometry_valid || (geo.dram_ecc_enabled && !live_ecc_valid) {
        return status::NOT_SUPPORTED;
    }
    let in_slices = get(params, 0x00);
    let in_subp = get(params, 0x04);
    let in_part = get(params, 0x08);
    let parts = in_part.min(geo.partition_count.min(16));
    let subp = in_subp.min(geo.subpartition_count.min(2));
    // stock divergence SD-148: 0 slices instead of fabricated zero volatile LTC counts on GP100.
    let slices = if parts == 0 || geo.ltc_ecc_enabled {
        0
    } else {
        in_slices.min(geo.ltc_slice_count.min(2))
    };
    zero_slice(&mut params[0x10..0x410]);
    if geo.dram_ecc_enabled && subp > 0 {
        let mut p = 0usize;
        while p < parts as usize {
            let phys = nth_active_phys_fbpa(active_subp_mask, p);
            let entry = 0x10 + p * 0x40;
            if is_subp_active(active_subp_mask, phys, 0) {
                crate::le::idx::put_u64(params, entry + 0x20, per_subp_sbe[phys][0]);
                crate::le::idx::put_u64(params, entry + 0x28, per_subp_dbe[phys][0]);
            }
            if subp >= 2 && is_subp_active(active_subp_mask, phys, 1) {
                crate::le::idx::put_u64(params, entry + 0x30, per_subp_sbe[phys][1]);
                crate::le::idx::put_u64(params, entry + 0x38, per_subp_dbe[phys][1]);
            }
            p += 1;
        }
    }
    put(params, 0x00, slices);
    put(params, 0x04, subp);
    put(params, 0x08, parts);
    status::OK
}

/// 0xc0e10103 `_nv029287rm` -> `_nv045111rm` (`SBE`) and 0xc0e10104 `_nv029271rm` -> `_nv044836rm` (`DBE`),
/// 76 = 0x4c bytes. Validates `partition < partition_count && subpartition < subpartition_count`,
/// else `NV_ERR_INVALID_ARGUMENT` (`0x1f`); returns empty `status::OK` (writing `addressCount = 0`
/// at `params[8..12]` without overwriting `params[12..76]`, matching `_nv045111rm`/`_nv044836rm`)
/// when the unmodified `0x9a050c` hardware read says ECC is off, or when live ECC counts are valid and
/// the mapped physical `(partition, subpartition)` count is known `0`; else `NV_ERR_NOT_SUPPORTED` (`0x56`).
#[inline(never)]
pub fn fb_c0e1_get_ecc_addresses(
    geo: C0e1EccGeometry,
    active_subp_mask: u32,
    live_ecc_valid: bool,
    per_subp_counts: &[[u64; 2]; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 76 {
        return status::INVALID_PARAM_STRUCT;
    }
    if !geo.geometry_valid {
        return status::NOT_SUPPORTED;
    }
    let partition = get(params, 0x00);
    let subpartition = get(params, 0x04);
    if partition >= geo.partition_count.min(16) || subpartition >= geo.subpartition_count.min(2) {
        return status::INVALID_ARGUMENT;
    }
    let phys = nth_active_phys_fbpa(active_subp_mask, partition as usize);
    if !is_subp_active(active_subp_mask, phys, subpartition as usize) {
        return status::INVALID_ARGUMENT;
    }
    if geo.ecc_disabled_known {
        put(params, 0x08, 0);
        return status::OK;
    }
    // stock divergence SD-148: fault-address entries are not tracked; fail closed when nonzero ECC errors exist.
    if !live_ecc_valid || per_subp_counts[phys][subpartition as usize] != 0 {
        return status::NOT_SUPPORTED;
    }
    put(params, 0x08, 0);
    status::OK
}

/// 0xc0e10105 `_nv029267rm` -> `_nv037265rm` (`NVC0E1_CTRL_CMD_FB_GET_AGGREGATE_ECC_COUNTS`,
/// 2112 = 0x840 B). Returns `NV_ERR_NOT_SUPPORTED` (`0x56`) unless a valid InfoROM `ECC` v4.1
/// object was decoded; otherwise writes `geo.partition_count` × 96-byte entries linearly from
/// `inforom_ecc_v41[0..parts]` matching stock `_nv037265rm` (`0x785a43..0x785aa8`, logical
/// partition indexing without physical FBPA remapping).
#[inline(never)]
pub fn fb_c0e1_get_aggregate_ecc_counts(
    geo: C0e1EccGeometry,
    _active_subp_mask: u32,
    inforom_ecc_v41_valid: bool,
    inforom_ecc_v41: &[[u32; 8]; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 2112 {
        return status::INVALID_PARAM_STRUCT;
    }
    if !geo.geometry_valid || !inforom_ecc_v41_valid {
        return status::NOT_SUPPORTED;
    }
    zero_slice(&mut params[..2112]);
    let parts = geo.partition_count.min(16) as usize;
    let slices = geo.ltc_slice_count.min(2);
    let subps = geo.subpartition_count.min(2);
    let mut p = 0usize;
    while p < parts {
        let base = p * 0x60;
        if slices >= 1 {
            crate::le::idx::put_u64(params, base, u64::from(inforom_ecc_v41[p][0]));
            crate::le::idx::put_u64(params, base + 0x08, u64::from(inforom_ecc_v41[p][1]));
        }
        if slices >= 2 {
            crate::le::idx::put_u64(params, base + 0x10, u64::from(inforom_ecc_v41[p][2]));
            crate::le::idx::put_u64(params, base + 0x18, u64::from(inforom_ecc_v41[p][3]));
        }
        if subps >= 1 {
            crate::le::idx::put_u64(params, base + 0x40, u64::from(inforom_ecc_v41[p][4]));
            crate::le::idx::put_u64(params, base + 0x48, u64::from(inforom_ecc_v41[p][5]));
        }
        if subps >= 2 {
            crate::le::idx::put_u64(params, base + 0x50, u64::from(inforom_ecc_v41[p][6]));
            crate::le::idx::put_u64(params, base + 0x58, u64::from(inforom_ecc_v41[p][7]));
        }
        p += 1;
    }
    status::OK
}

/// 0xc0e10106 `_nv029283rm` -> `_nv044983rm` (`GET_LATEST_ECC_ADDRESSES`, 1544 = 0x608 B).
/// Zeroes `[..1544]` and returns empty `status::OK` when the unmodified `0x9a050c` hardware read
/// says ECC is off, or when live ECC counts are valid and all active subpartitions have `0`
/// SBE/DBE counts; else `NV_ERR_NOT_SUPPORTED` (`0x56`).
#[inline(never)]
pub fn fb_c0e1_get_latest_ecc_addresses(
    geo: C0e1EccGeometry,
    active_subp_mask: u32,
    live_ecc_valid: bool,
    per_subp_sbe: &[[u64; 2]; 16],
    per_subp_dbe: &[[u64; 2]; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 1544 {
        return status::INVALID_PARAM_STRUCT;
    }
    if !geo.geometry_valid {
        return status::NOT_SUPPORTED;
    }
    if !geo.ecc_disabled_known && !live_ecc_valid {
        return status::NOT_SUPPORTED;
    }
    let parts = geo.partition_count.min(16) as usize;
    let subps = geo.subpartition_count.min(2) as usize;
    let mut p = 0usize;
    while p < parts {
        let phys = nth_active_phys_fbpa(active_subp_mask, p);
        let mut s = 0usize;
        while s < subps {
            if is_subp_active(active_subp_mask, phys, s) && !geo.ecc_disabled_known {
                // stock divergence SD-148: latest fault-address entries are not tracked; fail closed on nonzero errors.
                if per_subp_sbe[phys][s] != 0 || per_subp_dbe[phys][s] != 0 {
                    return status::NOT_SUPPORTED;
                }
            }
            s += 1;
        }
        p += 1;
    }
    zero_slice(&mut params[..1544]);
    status::OK
}

/// 0xc0e10108 `_nv029290rm` (`GET_ECC_GEOMETRY` / enabled mask, 4 B):
/// bit 0 = DRAM ECC enabled (`OBJFB+0x1330`), bit 1 = LTC ECC enabled (`OBJFB+0x1332`).
/// Stock divergence SD-148: bit 1 stays 0 on GP100 too, although its LTC has ECC. With the bit set,
/// nvidia-smi shows the LTC counts, and nothing reads the volatile ones.
#[inline(never)]
pub fn fb_c0e1_get_ecc_enabled_mask(geo: C0e1EccGeometry, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return status::INVALID_PARAM_STRUCT;
    }
    put(params, 0, u32::from(geo.dram_ecc_enabled));
    status::OK
}

/// 0xc0e10109 (`_nv044840rm`, volatile) and 0xc0e1010b (`_nv037261rm`, aggregate InfoROM v4.1)
/// FBPA nonzero-entry ECC list (784 = 0x310 B).
#[inline(never)]
pub fn fb_c0e1_get_fbpa_ecc_counts(
    geo: C0e1EccGeometry,
    active_subp_mask: u32,
    aggregate: bool,
    inforom_ecc_v41_valid: bool,
    inforom_ecc_v41: &[[u32; 8]; 16],
    live_ecc_valid: bool,
    per_subp_sbe: &[[u64; 2]; 16],
    per_subp_dbe: &[[u64; 2]; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 784 {
        return status::INVALID_PARAM_STRUCT;
    }
    if !geo.geometry_valid
        || (aggregate && !inforom_ecc_v41_valid)
        || (!aggregate && geo.dram_ecc_enabled && !live_ecc_valid)
    {
        return status::NOT_SUPPORTED;
    }
    zero_slice(&mut params[..784]);
    let parts = geo.partition_count.min(16) as usize;
    let subps = geo.subpartition_count.min(2) as usize;
    let mut count = 0usize;
    let mut overflow = 0u32;
    let mut p = 0usize;
    while p < parts {
        let phys = nth_active_phys_fbpa(active_subp_mask, p);
        let mut s = 0usize;
        while s < subps {
            if !aggregate && !is_subp_active(active_subp_mask, phys, s) {
                s += 1;
                continue;
            }
            let (sbe, dbe) = if aggregate {
                if s == 0 {
                    (
                        u64::from(inforom_ecc_v41[p][4]),
                        u64::from(inforom_ecc_v41[p][5]),
                    )
                } else {
                    (
                        u64::from(inforom_ecc_v41[p][6]),
                        u64::from(inforom_ecc_v41[p][7]),
                    )
                }
            } else if geo.dram_ecc_enabled {
                (per_subp_sbe[phys][s], per_subp_dbe[phys][s])
            } else {
                (0, 0)
            };
            if sbe != 0 || dbe != 0 {
                if count < 32 {
                    let off = 0x08 + count * 24;
                    put(params, off, p as u32);
                    put(params, off + 4, s as u32);
                    crate::le::idx::put_u64(params, off + 8, sbe);
                    crate::le::idx::put_u64(params, off + 16, dbe);
                    count += 1;
                } else {
                    overflow = 2;
                }
            }
            s += 1;
        }
        p += 1;
    }
    put(params, 0x00, overflow);
    put(params, 0x308, count as u32);
    status::OK
}

/// 0xc0e1010a (`_nv029285rm` -> `_nv045005rm`/`_nv045004rm`, volatile) and 0xc0e1010c
/// (`_nv029269rm` -> `_nv037268rm`, aggregate InfoROM v4.1)
/// LTC slice nonzero-entry ECC list (520 = 0x208 B).
///
/// Stock `_nv005938rm` wires `0xc0e1010a` to `_nv045004rm` (`NV_ERR_NOT_SUPPORTED`) on
/// non-GP100 Pascal (`GP102..GP108`, which lack LTC ECC) and to `_nv045005rm` on GP100
/// (`status::OK` with zero nonzero entries until an LTC ECC interrupt increments counts).
#[inline(never)]
pub fn fb_c0e1_get_ltc_ecc_counts(
    geo: C0e1EccGeometry,
    aggregate: bool,
    inforom_ecc_v41_valid: bool,
    inforom_ecc_v41: &[[u32; 8]; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 520 {
        return status::INVALID_PARAM_STRUCT;
    }
    // stock divergence SD-148: volatile GP100 LTC ECC counters are not wired yet, so fail closed
    // (`NV_ERR_NOT_SUPPORTED`) on both non-GP100 and volatile GP100 `0xc0e1010a` queries.
    if !geo.geometry_valid || !aggregate || !inforom_ecc_v41_valid {
        return status::NOT_SUPPORTED;
    }
    zero_slice(&mut params[..520]);
    let parts = geo.partition_count.min(16) as usize;
    let slices = geo.ltc_slice_count.min(2) as usize;
    let mut count = 0usize;
    let mut overflow = 0u32;
    let mut p = 0usize;
    while p < parts {
        let mut sl = 0usize;
        while sl < slices {
            let (sbe, dbe) = if sl == 0 {
                (inforom_ecc_v41[p][0], inforom_ecc_v41[p][1])
            } else {
                (inforom_ecc_v41[p][2], inforom_ecc_v41[p][3])
            };
            if sbe != 0 || dbe != 0 {
                if count < 32 {
                    let off = 0x04 + count * 16;
                    put(params, off, p as u32);
                    put(params, off + 4, sl as u32);
                    put(params, off + 8, sbe);
                    put(params, off + 12, dbe);
                    count += 1;
                } else {
                    overflow = 2;
                }
            }
            sl += 1;
        }
        p += 1;
    }
    put(params, 0x00, overflow);
    put(params, 0x204, count as u32);
    status::OK
}

/// 0x20800513 `_nv058657rm` / `_nv058656rm` -> `_nv059402rm`
/// (`NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2`, 1432 bytes).
///
/// Stock answers from its cache first. When that leaves anything over, it counts from 0 again and runs the rest in
/// order: an instruction that fails is executed too, with its error, and ends the list unless bit 0 of the flags is
/// set. See stock divergence SD-238 for the cache and instruction coverage.
#[inline(never)]
pub fn thermal_system_execute_v2(temp_celsius: i32, params: &mut [u8]) -> NvStatus {
    if params.len() < 1432 {
        return status::INVALID_PARAM_STRUCT;
    }
    let count = get(params, 20) as usize;
    if count > 32 {
        return status::INVALID_ARGUMENT;
    }
    if get(params, 0) != 1 || get(params, 4) != 0 || get(params, 8) != 0x2c {
        return status::NOT_SUPPORTED;
    }
    thermal_system_execute_v2_clear_executed(params);
    let mut ok_count = get(params, 16);
    // stock divergence SD-238: static answers as from a filled cache, and the temperature that was read last.
    let mut left = false;
    for base in (0..count).map(|i| 24 + 44 * i) {
        let (at, answer) = match (get(params, base + 8), get(params, base + 12)) {
            (0x500, _) => (12, 1),         // 1 sensor (GPU)
            (0x510 | 0x520, 0) => (16, 0), // provider / target index 0
            (0x101 | 0x301, 0) => (16, 1), // TARGET_GPU / PROVIDER_TYPE_GPU_INTERNAL
            (0x540, 0) => {
                put(params, base + 20, 127); // 0 to 127 C
                (16, 0)
            }
            (0x1500, 0) if temp_celsius > 0 => (16, temp_celsius as u32),
            _ => {
                left = true;
                continue;
            }
        };
        put(params, base + at, answer);
        put(params, base, 0);
        put(params, base + 4, 1);
        ok_count = ok_count.wrapping_add(1);
    }
    if left {
        ok_count = 0;
        for base in (0..count).map(|i| 24 + 44 * i) {
            if get(params, base + 4) != 0 {
                continue;
            }
            let result = match (get(params, base + 8), get(params, base + 12)) {
                (0x100 | 0x300, _) => {
                    put(params, base + 12, 1); // 1 target / provider (GPU)
                    status::OK
                }
                (0x1500, 0) => status::NOT_SUPPORTED, // no reading
                // No such target, provider or sensor.
                (0x101 | 0x301 | 0x510 | 0x520 | 0x540 | 0x1500, _) => status::GENERIC,
                // stock divergence SD-238: includes stock instructions we do not implement.
                _ => status::INVALID_ARGUMENT,
            };
            put(params, base, result.0);
            put(params, base + 4, 1);
            if result == status::OK {
                ok_count += 1;
            } else if get(params, 12) & 1 == 0 {
                break;
            }
        }
    }
    put(params, 16, ok_count);
    status::OK
}

const FAN_COOLER_TYPE_ACTIVE_PWM: u32 = 3;

/// Resolves a cooler's host `NV2080_CTRL_FAN_COOLER_TYPE_*`, defaulting `0` to
/// `FAN_COOLER_TYPE_ACTIVE_PWM` (`3`).
#[inline]
const fn resolve_fan_cooler_type(cooler_type: u8) -> u8 {
    if cooler_type != 0 {
        cooler_type
    } else {
        FAN_COOLER_TYPE_ACTIVE_PWM as u8
    }
}

/// Validates `params.len()` against the exact R580 or R620 control struct size, matching
/// stock `580.178.04` `_nv015942rm` (`0x97ec1`, `0x97eb9..0x97ee5` via `_nv054283rm` `0xa9200`,
/// which rejects any undersized, intermediate, or oversized `paramsSize` with `0x1f` =
/// `NV_ERR_INVALID_ARGUMENT` before invoking `_nv056303rm` -> `_nv057638rm`/`_nv057639rm`) and
/// `Server::control_plan` (`server.rs`).
#[inline]
const fn fan_cooler_abi_is_r620(len: usize, size_580: usize, size_620: usize) -> Option<bool> {
    if len == size_580 {
        Some(false)
    } else if len == size_620 {
        Some(true)
    } else {
        None
    }
}

/// Reconciled active-cooler view shared by `0x2080852e` (`GET_INFO`) and `0x2080852f`
/// (`GET_STATUS`) so both endpoints consume one invariant for slot, host type, firmware type,
/// and control unit.
#[derive(Clone, Copy)]
struct EffectiveFanCooler {
    slot: u8,
    host_type: u8,
    info: crate::gpu::fan_cooler::LiveFanCoolerInfo,
    pmu_status: Option<crate::gpu::fan_cooler::LivePmuFanStatus>,
}

/// Resolves the single reconciled [`EffectiveFanCooler`] view shared by both `0x2080852e`
/// (`GET_INFO`) and `0x2080852f` (`GET_STATUS`):
/// - When `cooler_identity` is `Some(id)`, it stays authoritative for slot, resolved host type,
///   and non-zero `control_unit`. `pmu_status` is accepted only when its slot, resolved host
///   type, and known `control_unit` (neither non-zero value conflicts) agree with `id`; if
///   `id.info.control_unit == 0`, the accepted sample's `control_unit` is propagated into
///   `info.control_unit` so both endpoints use the exact same value.
/// - When `cooler_identity` is `None` and `pmu_status` is `Some(s)`, both controls derive the
///   same slot, resolved host type, and `control_unit` from `s`.
/// - When both are `None`, returns `None` (headless or legacy Maxwell/Pascal BAR0 PWM).
#[inline]
fn resolve_effective_fan_cooler(
    cooler_identity: Option<crate::gpu::fan_cooler::LiveFanCoolerIdentity>,
    pmu_status: Option<crate::gpu::fan_cooler::LivePmuFanStatus>,
) -> Option<EffectiveFanCooler> {
    use crate::gpu::fan_cooler::LiveFanCoolerInfo;
    if let Some(id) = cooler_identity {
        let host_type = resolve_fan_cooler_type(id.cooler_type);
        let matching_pmu = pmu_status.filter(|s| {
            s.cooler_slot == id.cooler_slot
                && resolve_fan_cooler_type(s.cooler_type) == host_type
                && (id.info.control_unit == 0
                    || s.control_unit == 0
                    || s.control_unit == id.info.control_unit)
        });
        let mut info = id.info;
        if info.control_unit == 0 {
            if let Some(s) = matching_pmu {
                info.control_unit = s.control_unit;
            }
        }
        return Some(EffectiveFanCooler {
            slot: id.cooler_slot,
            host_type,
            info,
            pmu_status: matching_pmu,
        });
    }
    pmu_status.map(|s| EffectiveFanCooler {
        slot: s.cooler_slot,
        host_type: resolve_fan_cooler_type(s.cooler_type),
        info: LiveFanCoolerInfo {
            control_unit: s.control_unit,
            ..LiveFanCoolerInfo::DEFAULT
        },
        pmu_status: Some(s),
    })
}

/// `0x2080852e` `_nv057638rm` (`NV2080_CTRL_CMD_FAN_COOLER_GET_INFO`, 528 B on R580 / 1432 B on R620).
///
/// Legacy BAR0 `THERM_PWM` path (Maxwell/Pascal): advertises cooler 0
/// (`NV2080_CTRL_FAN_COOLER_TYPE_ACTIVE_PWM = 3`) in `super.objMask` and `coolerMask`.
/// Headless boards (`live_fan_pwm_fxp16 == None`) get `OK` and an R580 request without a change.
#[inline(never)]
pub fn fan_cooler_get_info(live_fan_pwm_fxp16: Option<u32>, params: &mut [u8]) -> NvStatus {
    fan_cooler_get_info_with_pmu(live_fan_pwm_fxp16, None, None, params)
}

/// Starts a reply of `0x2080852e` or `0x2080852f`. Stock 580 clears nothing: what it does not write
/// stays the client's (`only_fields`). The R620 reply is cleared and begins with its version word, also
/// when it is empty (as in `r620_translate::decode_single_reply`).
fn start_fan_cooler_reply(params: &mut [u8], is_r620: bool, only_fields: bool) {
    if is_r620 || !only_fields {
        zero_slice(params);
    }
    if is_r620 {
        put(params, 0x00, 1);
    }
}

/// `0x2080852e` with optional per-activation GV100 cooler identity and PMU status: resolves the
/// effective cooler via [`resolve_effective_fan_cooler`] (matching `fan_cooler_get_status_with_pmu`),
/// preserving the active cooler's `BOARDOBJGRP` slot bit (`0..16`, `mask = 1 << slot`), stock group
/// metadata (`+0x00 = 0xff` on R580 from `_nv017920rm`, `+0x0c` / `+0x10` 4-byte `cooler_idx` from
/// `_nv057638rm`), host `cooler_type`, and static `ACTIVE` / `ACTIVE_PWM` entry fields
/// (`_nv027026rm` / `_nv027027rm`) even across transient PMU `GET_STATUS` copy-out fallbacks or
/// missing PWM readings, while preserving legacy Maxwell/Pascal (`cooler_identity == None &&
/// pmu_status == None`: slot `0`, `FAN_COOLER_TYPE_ACTIVE_PWM = 3`).
#[inline(never)]
pub fn fan_cooler_get_info_with_pmu(
    live_fan_pwm_fxp16: Option<u32>,
    cooler_identity: Option<crate::gpu::fan_cooler::LiveFanCoolerIdentity>,
    pmu_status: Option<crate::gpu::fan_cooler::LivePmuFanStatus>,
    params: &mut [u8],
) -> NvStatus {
    use crate::rmapi::r620_translate::{SIZE_580_FAN_COOLER_INFO, SIZE_620_FAN_COOLER_INFO};
    let Some(is_r620) = fan_cooler_abi_is_r620(
        params.len(),
        SIZE_580_FAN_COOLER_INFO,
        SIZE_620_FAN_COOLER_INFO,
    ) else {
        return status::INVALID_ARGUMENT;
    };
    let eff_cooler = resolve_effective_fan_cooler(cooler_identity, pmu_status);
    // Stock writes nothing without a fan (`_nv057638rm` `0x463800`), and else only the fields below.
    // What it gives for a fan known by its PWM output only is not established: that stays cleared
    // (stock divergence SD-232).
    let pwm_only = eff_cooler.is_none() && live_fan_pwm_fxp16.is_some();
    start_fan_cooler_reply(params, is_r620, !pwm_only);
    if eff_cooler.is_none() && !pwm_only {
        return status::OK;
    }
    let (slot, cooler_ty, active_info) = match eff_cooler {
        Some(eff) => {
            let slot = usize::from(eff.slot);
            if slot >= 16 {
                return status::OK;
            }
            (slot, eff.host_type, Some(eff.info))
        }
        None => (0usize, FAN_COOLER_TYPE_ACTIVE_PWM as u8, None),
    };
    let (cooler_mask_off, cooler_idx_off, entry_base, body_off) = if is_r620 {
        let base = 0x18 + slot * 88;
        (0x0c, 0x10, base, base + 0x08)
    } else {
        let base = 0x10 + slot * 32;
        (0x08, 0x0c, base, base + 0x04)
    };
    let mask = 1u32 << slot;
    if is_r620 {
        put(params, 0x14, 1);
    } else if active_info.is_some() {
        // Stock `_nv017920rm` (`0x93fb7d..0x93fb88`): R580 BOARDOBJGRP super.type = 0xff.
        params[0x00] = 0xff;
    }
    put(params, 0x04, mask); // super.objMask
    put(params, cooler_mask_off, mask); // coolerMask
    params[entry_base] = cooler_ty; // coolers[slot].type, one byte (`_nv018078rm` `0x93f993`)
    if let Some(info) = active_info {
        // Stock `_nv057638rm` (`0x4637b4..0x4637df`): 4-byte group cooler index map.
        crate::le::idx::copy(
            &mut params[cooler_idx_off..cooler_idx_off + 4],
            &info.cooler_idx,
        );
        // Stock `_nv027026rm` (`0x464ca4..0x464cdc`): ACTIVE info fields.
        put(params, body_off, info.flags);
        params[body_off + 0x04] = info.tach_rate;
        params[body_off + 0x05] = u8::from(info.tach_supported);
        params[body_off + 0x06] = info.control_unit;
        params[body_off + 0x07] = info.tach_pin;
        // Stock `_nv027027rm` (`0x4655a8..0x4655ec`): ACTIVE_PWM / ACTIVE_PWM_TACH_CORR fields.
        crate::le::idx::put_u16(params, body_off + 0x08, info.pwm_scale_slope);
        crate::le::idx::put_u16(params, body_off + 0x0a, info.pwm_scale_offset);
        put(params, body_off + 0x0c, info.pwm_source);
        put(params, body_off + 0x10, info.pwm_freq_hz);
        put(params, body_off + 0x14, info.max_fan_events);
        crate::le::idx::put_u16(params, body_off + 0x18, info.max_fan_min_time_ms);
    }
    status::OK
}

/// `0x2080852f` `_nv057639rm` (`NV2080_CTRL_CMD_FAN_COOLER_GET_STATUS`, 776 B on R580 / 844 B on R620).
///
/// Legacy BAR0 `THERM_PWM` path (Maxwell/Pascal): populates cooler 0 `levelCurrent` and
/// `levelTarget` (`UFXP16_16` fraction `0..=0x10000`) and returns `NOT_SUPPORTED` when no
/// active PWM cooler is detected.
#[inline(never)]
pub fn fan_cooler_get_status(live_fan_pwm_fxp16: Option<u32>, params: &mut [u8]) -> NvStatus {
    fan_cooler_get_status_with_pmu(live_fan_pwm_fxp16, None, None, params)
}

/// `0x20808530` `_nv057637rm` (912 B): the settings of the wanted coolers. Without a cooler whose
/// settings we know it is NOT_SUPPORTED, as for a board without a fan (`0x463a30`).
///
/// The wanted mask is at `+0x04`, or at `+0x08` when that is zero (`0x4639ae..0x4639cf`). The byte
/// at `+0x0c` asks for the settings from before any `0x2080c531` (`0x4639f7`). That control is
/// refused here (stock divergence SD-145), so both are the same and every override is off. Stock
/// writes only the fields, as here (`_nv017919rm`, `_nv027024rm`, `_nv027025rm`, `_nv013270rm`).
#[inline(never)]
pub fn fan_cooler_get_control(
    cooler: Option<crate::gpu::fan_cooler::LiveFanCoolerIdentity>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() != crate::rmapi::r620_translate::SIZE_580_FAN_COOLER_CONTROL {
        return status::INVALID_ARGUMENT;
    }
    let known = cooler.filter(|c| c.info.control.rpm[1] != 0 && c.cooler_slot < 16);
    let Some(cooler) = known else {
        return status::NOT_SUPPORTED;
    };
    if get(params, 0x04) == 0 {
        let mask = get(params, 0x08);
        put(params, 0x04, mask);
    }
    let mask = get(params, 0x04);
    if mask & !(1 << cooler.cooler_slot) != 0 {
        return status::INVALID_ARGUMENT;
    }
    params[0] = 0xff;
    if mask == 0 {
        return status::OK;
    }
    let row = 0x10 + usize::from(cooler.cooler_slot) * 56;
    let control = cooler.info.control;
    params[row] = cooler.cooler_type;
    for (at, value) in [
        (0x04, control.rpm[0]),
        (0x08, control.rpm[1]),
        (0x10, 0), // Level of the speed override.
        (0x14, control.pwm[0]),
        (0x18, control.pwm[1]),
        (0x20, 0), // Duty of the PWM override.
        (0x24, control.max_fan_pwm),
        (0x28, control.tach_gain),
        (0x2c, 0), // The floor duty: zero in every row that we accept (SD-119).
        (0x34, 0), // Speed of the rpm override.
    ] {
        put(params, row + at, value);
    }
    // The three overrides are off.
    for at in [0x0c, 0x1c, 0x30] {
        params[row + at] = 0;
    }
    status::OK
}

/// Length of `NV2080_CTRL_FAN_POLICY_INFO_PARAMS` (`0x20808532`, `_nv057644rm`, 336 B).
pub const LEN_FAN_POLICY_GET_INFO: usize = 336;

/// Decoded VBIOS Fan Policy Table 1.0 (`BIT 'P'` v2 `+0x5c`, `_nv013030rm`) for `0x20808532`.
/// `header` = `[default, arbiter]`; entry = `[cooler, therm_ch, per_lo, per_hi, flags, topo, hold_lo, hold_hi]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosFanPolicies {
    pub read: bool,
    pub policy_mask: u32,
    pub header: [u8; 2],
    pub entries: [[u8; 8]; 16],
}
impl VbiosFanPolicies {
    pub const EMPTY: Self = Self {
        read: false,
        policy_mask: 0,
        header: [0; 2],
        entries: [[0; 8]; 16],
    };
    pub const fn is_valid(&self) -> bool {
        self.read && (self.policy_mask & 0xffff) != 0
    }
    #[inline(never)]
    pub fn reset(&mut self) {
        (self.read, self.policy_mask, self.header) = (false, 0, [0; 2]);
        for e in &mut self.entries {
            crate::le::idx::zero(e);
        }
    }
}

/// Decodes VBIOS Fan Policy Table 1.0 (`BIT 'P'` v2 `+0x5c`, `_nv000200rm` -> `_nv013030rm`)
/// gated by an active Fan Cooler Table (`+0x58`, `_nv027163rm` -> `_nv027043rm`, `SD-85`/`SD-94`).
#[inline(never)]
pub fn try_read_prom_vbios_fan_policies_into(
    mut try_rd32: impl FnMut(u64) -> Option<u32>,
    pri: bool,
    out: &mut VbiosFanPolicies,
) -> bool {
    out.reset();
    let mut s = PromReadStatus::default();
    let ok = (|| -> Option<()> {
        let header = s.find_bit(&mut try_rd32, pri, true)?;
        let mut rd = s.pri(pri, &mut try_rd32);
        let Some((dptr, tok_sz)) = prom_token_in_header(&mut rd, header, PERF_V2, 0x5c) else {
            prom_token_in_header(&mut rd, header, PERF_V2, 0)?;
            out.read = true;
            return Some(());
        };
        out.read = true; // cleared by `out.reset()` on any later `None` or read fault.
        let (end, delta) = prom_expansion_rom_delta(&mut rd);
        let loc = (dptr, end, delta);
        let Some(coolers) = PerfGroupTable::at_slot(&mut rd, loc, 0x58)? else {
            return Some(());
        };
        let cmask = coolers.fan_cooler_mask(&mut rd)?;
        if cmask == 0 || tok_sz < 0x60 {
            return Some(());
        }
        let Some(pol) = PerfGroupTable::at_slot(&mut rd, loc, 0x5c)? else {
            return Some(());
        };
        if !pol.v1_fits(0x21) {
            return None;
        }
        let (ptr, hs, es) = (pol.ptr, pol.header_size, pol.entry_size);
        let (def, mut arb) = (if hs < 5 { 0 } else { pol.byte4 }, 0xff);
        if hs >= 6 {
            arb = prom_u8(&mut rd, ptr + 5);
        }
        let mut eo = ptr + hs;
        for slot in 0..pol.count {
            if prom_u8(&mut rd, eo) == 1 {
                let (rf, ci) = (prom_u8(&mut rd, eo + 1), prom_u8(&mut rd, eo + 2));
                let per = prom_u16(&mut rd, eo + 3);
                let (mut hold, mut topo, mut ch) = (0, 0, 0xff);
                if es >= 0x35 {
                    (hold, topo) = (prom_u16(&mut rd, eo + 0x2f), prom_u8(&mut rd, eo + 0x31));
                }
                if es >= 0x36 {
                    ch = prom_u8(&mut rd, eo + 0x35);
                }
                let bad_stop = (rf & 6) == 4 || ((rf & 2) != 0 && hold == 0);
                if slot >= 16 || ci >= 32 || (cmask >> ci) & 1 == 0 || per == 0 || bad_stop {
                    return None;
                }
                let dst = &mut out.entries[slot as usize];
                (dst[0], dst[1], dst[4], dst[5]) =
                    (ci, ch, u8::from((rf & 1) == 0) | (rf & 0x06), topo);
                crate::le::idx::put_u16(dst, 2, per);
                crate::le::idx::put_u16(dst, 6, hold);
                out.policy_mask |= 1u32 << slot;
            }
            eo += es;
        }
        if out.policy_mask != 0 {
            let bad = |i: u8| i != 0xff && (i >= 16 || (out.policy_mask >> i) & 1 == 0);
            if (def == arb && def != 0xff) || bad(def) || bad(arb) {
                return None;
            }
            out.header = [def, arb];
        }
        Some(())
    })();
    if s.finish(ok).is_some() {
        return true;
    }
    out.reset();
    false
}

/// Serves `0x20808532` (`NV2080_CTRL_CMD_FAN_POLICY_GET_INFO`, 336 B, `_nv057644rm`).
#[inline(never)]
pub fn fan_policy_get_info(policies: Option<&VbiosFanPolicies>, params: &mut [u8]) -> NvStatus {
    use crate::le::idx::{put_u16, u16 as le16};
    if params.len() < LEN_FAN_POLICY_GET_INFO {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(p) = policies.filter(|p| p.is_valid()) else {
        return status::OK;
    };
    let mask = p.policy_mask & 0xffff;
    (params[0], params[0x0c], params[0x0d], params[0x0e]) = (0xff, 1, p.header[0], p.header[1]);
    put(params, 0x04, mask);
    put(params, 0x08, mask);
    for (slot, e) in p.entries.iter().enumerate() {
        if (mask >> slot) & 1 == 0 {
            continue;
        }
        let b = 0x10 + slot * 20;
        (params[b], params[b + 1], params[b + 4], params[b + 0x0e]) = (1, e[1], e[0], e[5]);
        put_u16(params, b + 6, le16(e, 2));
        put_u16(params, b + 0x0c, le16(e, 6));
        (params[b + 9], params[b + 10], params[b + 11]) =
            (e[4] & 1, (e[4] >> 1) & 1, (e[4] >> 2) & 1);
    }
    status::OK
}

/// Minimum `UFXP16_16` level (30%) for stock's alternate bounded fan-level scaling mode
/// (`OBJPMU+0x91a` set by `_nv019486rm` at `0x87108`).
const FAN_COOLER_BOUNDED_LEVEL_MIN: u32 = 0x4ccd;
const FAN_COOLER_BOUNDED_LEVEL_SPAN: u64 = 0x1_0000 - FAN_COOLER_BOUNDED_LEVEL_MIN as u64;

/// Stock `_nv013269rm` (`0x466238..0x46629d`) RPM-to-`UFXP16_16` level ratio:
/// `q = (num << 16) / den; rem = (num << 16) % den; q + u32::from(rem > (den >> 1))`.
#[inline]
const fn rpm_ratio_to_level_fxp16(num: u32, den: u32) -> u32 {
    if den == 0 {
        return 0;
    }
    let scaled = (num as u64) << 16;
    let d = den as u64;
    let q = scaled / d;
    let r = scaled % d;
    (q + if r > (d >> 1) { 1 } else { 0 }) as u32
}

/// Stock `_nv027022rm` (`0x465b70..0x465bb2`) PWM-to-`UFXP16_16` level ratio:
/// `((num << 16) + (den >> 1)) / den`.
#[inline]
const fn pwm_ratio_to_level_fxp16(num: u32, den: u32) -> u32 {
    if den == 0 {
        return 0;
    }
    let scaled = ((num as u64) << 16) + ((den as u64) >> 1);
    (scaled / (den as u64)) as u32
}

/// Stock bounded `[min, max] -> [0x4ccd, 0x10000]` fan-level mapper used when `OBJPMU+0x91a`
/// (`_nv019486rm` `0x87108`) is set:
/// - `_nv013269rm` (`0x4661ee..0x466404`, RPM mode): `round_half_up = false` (`rem > (span >> 1)`).
/// - `_nv027022rm` (`0x465b3e..0x465cad`, PWM mode): `round_half_up = true` (`+ (span >> 1)`).
#[inline]
const fn bounded_to_level_fxp16(val: u32, min: u32, max: u32, round_half_up: bool) -> u32 {
    if val == 0 {
        return 0;
    }
    if val <= min {
        return FAN_COOLER_BOUNDED_LEVEL_MIN;
    }
    if val >= max {
        return 0x1_0000;
    }
    let span = (max - min) as u64;
    let scaled = ((val - min) as u64) << 12;
    let t = if round_half_up {
        (scaled + (span >> 1)) / span
    } else {
        let q = scaled / span;
        let r = scaled % span;
        q + if r > (span >> 1) { 1 } else { 0 }
    };
    let p = t * FAN_COOLER_BOUNDED_LEVEL_SPAN;
    (FAN_COOLER_BOUNDED_LEVEL_MIN as u64 + (p >> 12) + ((p >> 11) & 1)) as u32
}

/// `0x2080852f` with optional PMU `FAN_COOLER` `GET_STATUS` fields (`_nv027021rm` /
/// `_nv027022rm` `0x465aee..0x465cad` / type-2 `_nv013269rm` `0x46619e..0x466404`):
/// - When `pmu_status` is `None` (legacy Maxwell/Pascal `NV_THERM_PWM` or BAR0 fallback),
///   preserves the exact pre-existing reply layout (`+0x10` / `+0x18` on R580, `+0x18` /
///   `+0x20` on R620).
/// - On active coolers (`eff_identity.is_some()`), accepts an empty `objMask == 0` request
///   with `OK` (`_nv017921rm` `0x940cf5..0x940d00`), while rejecting any bit outside the supported
///   slot mask with `INVALID_DATA`.
/// - When `pmu_status` is `Some(s)` (GV100 PMU `FAN_COOLER` `GET_STATUS`), populates
///   `type`, `rpmCurr`, `levelMin`/`levelMax`/`levelCurrent`/`levelTarget` (supporting both
///   ordinary max-ratio and `OBJPMU+0x91a` bounded `[0x4ccd, 0x10000]` scaling for RPM and PWM
///   control), `pwmCurrent`, `pwmRequested`, `bMaxFanActive`, and type-2 tach-corrected
///   `pwmActual`/`rpmTarget`/`rpmLast` (`+0x2c/+0x30/+0x34` on R580, `+0x34/+0x38/+0x3c` on R620).
#[inline(never)]
pub fn fan_cooler_get_status_with_pmu(
    live_fan_pwm_fxp16: Option<u32>,
    cooler_identity: Option<crate::gpu::fan_cooler::LiveFanCoolerIdentity>,
    pmu_status: Option<crate::gpu::fan_cooler::LivePmuFanStatus>,
    params: &mut [u8],
) -> NvStatus {
    use crate::rmapi::r620_translate::{SIZE_580_FAN_COOLER_STATUS, SIZE_620_FAN_COOLER_STATUS};
    let Some(is_r620) = fan_cooler_abi_is_r620(
        params.len(),
        SIZE_580_FAN_COOLER_STATUS,
        SIZE_620_FAN_COOLER_STATUS,
    ) else {
        return status::INVALID_ARGUMENT;
    };
    let eff_cooler = resolve_effective_fan_cooler(cooler_identity, pmu_status);
    let active_cooler = eff_cooler.is_some();
    if !active_cooler && live_fan_pwm_fxp16.is_none() {
        return status::NOT_SUPPORTED;
    }
    let slot = eff_cooler.map_or(0usize, |eff| usize::from(eff.slot));
    if slot >= 16 {
        return status::INVALID_ARGUMENT;
    }
    let valid_mask = 1u32 << slot;
    let mask = get(params, 4);
    if active_cooler && (mask & !valid_mask) != 0 {
        // Any bit outside the group, before the PMU is asked (`_nv018067rm` `0x93d7c9`).
        return status::INVALID_DATA;
    }
    if !active_cooler && mask != valid_mask {
        return status::INVALID_ARGUMENT;
    }
    let fxp16 = if mask == 0 {
        0
    } else {
        let Some(fxp16) = live_fan_pwm_fxp16 else {
            return status::NOT_SUPPORTED;
        };
        // Stock `_nv013269rm` (`0x46619e..0x4661b6`, `0x466238..0x46629d`) populates type-2
        // tach-corrected RPM fields and computes RPM-mode `levelCurrent`/`levelTarget` from
        // PMU status. When matching PMU status is missing on a type-2 cooler, treat full RPM
        // status as unavailable rather than fabricating zeroed RPM telemetry (while preserving
        // GET_INFO cooler identity and PWM-only hwmon publication).
        if eff_cooler.is_some_and(|eff| eff.host_type == 2 && eff.pmu_status.is_none()) {
            return status::NOT_SUPPORTED;
        }
        fxp16
    };
    // Stock writes nothing for a zero `objMask` (`_nv017921rm` `0x940cf5..0x940d00`), and else byte 0
    // (the group type, `_nv017917rm` `0x94093d`) and the cooler's fields. Other bytes stay the client's.
    let only_fields = mask == 0 || eff_cooler.is_some_and(|eff| eff.pmu_status.is_some());
    start_fan_cooler_reply(params, is_r620, only_fields);
    if mask == 0 {
        return status::OK;
    }
    if active_cooler && !is_r620 {
        params[0x00] = 0xff;
    }
    let (entry_base, body_off, legacy_curr_off, legacy_target_off) = if is_r620 {
        let base = 0x0c + slot * 52;
        (base, base + 0x08, 0x18, 0x20)
    } else {
        let base = 0x08 + slot * 48;
        (base, base + 0x04, 0x10, 0x18)
    };
    put(params, 0x04, valid_mask); // super.objMask
    match eff_cooler {
        Some(eff) => {
            let control_unit = eff.info.control_unit;
            // Stock `_nv018075rm` (`0x940200`) writes host `type` to entry byte `+0`;
            // `_nv027023rm` (`0x464a0a..0x464a0f`) copies firmware `type` (Falcon
            // `0x62a3 -> 0x17b40`) verbatim to entry byte `+1` when PMU status is present
            // (leaving byte `+1` zero on identity-only fallback).
            let fw_ty = eff.pmu_status.map_or(0, |s| s.fw_cooler_type);
            // Stock `_nv027021rm` (`0x464d99..0x464da8`) leaves all four normalized level
            // fields zero; `_nv027022rm` (`0x465b07..0x465b28`) writes PWM levels only for
            // `control_unit == 1`, and type-2 `_nv013269rm` (`0x4661b6..0x4661d8`) writes
            // RPM levels only for `control_unit == 2`. Unsupported `(host_type, unit)`
            // combinations keep all four level fields zero while preserving raw telemetry.
            let levels = match eff.pmu_status {
                Some(s) if eff.host_type == 2 && control_unit == 2 => {
                    if s.bounded_level_scale {
                        // `_nv013269rm` (`0x4661ee..0x466404`): OBJPMU+0x91a bounded RPM mode;
                        // clamp checks handle zero, `<= min`, and `>= max` (including equal
                        // bounds) before computing `span`.
                        Some((
                            FAN_COOLER_BOUNDED_LEVEL_MIN,
                            0x1_0000,
                            bounded_to_level_fxp16(s.rpm_curr, s.rpm_min, s.rpm_max, false),
                            bounded_to_level_fxp16(s.rpm_target, s.rpm_min, s.rpm_max, false),
                        ))
                    } else if s.rpm_max > 0 {
                        // `_nv013269rm` (`0x466238..0x46629d`): ordinary RPM ratio mode.
                        Some((
                            rpm_ratio_to_level_fxp16(s.rpm_min, s.rpm_max),
                            0x1_0000,
                            rpm_ratio_to_level_fxp16(s.rpm_curr, s.rpm_max),
                            rpm_ratio_to_level_fxp16(s.rpm_target, s.rpm_max),
                        ))
                    } else {
                        None
                    }
                }
                Some(s) if control_unit == 1 => {
                    if s.bounded_level_scale {
                        // `_nv027022rm` (`0x465b3e..0x465cad`): OBJPMU+0x91a bounded PWM mode;
                        // clamp checks handle zero, `<= min`, and `>= max` (including equal
                        // bounds) before computing `span`.
                        let cur =
                            bounded_to_level_fxp16(fxp16, s.pwm_min_fxp16, s.pwm_max_fxp16, true);
                        Some((FAN_COOLER_BOUNDED_LEVEL_MIN, 0x1_0000, cur, cur))
                    } else if s.pwm_max_fxp16 > 0 {
                        // `_nv027022rm` (`0x465b70..0x465bb2`): ordinary PWM ratio mode.
                        let cur = pwm_ratio_to_level_fxp16(fxp16, s.pwm_max_fxp16);
                        Some((
                            pwm_ratio_to_level_fxp16(s.pwm_min_fxp16, s.pwm_max_fxp16),
                            0x1_0000,
                            cur,
                            cur,
                        ))
                    } else {
                        None
                    }
                }
                None if control_unit == 1 => Some((0, 0x1_0000, fxp16, fxp16)),
                _ => None,
            };
            params[entry_base] = eff.host_type;
            params[entry_base + 1] = fw_ty;
            let (level_min, level_max, level_curr, level_target) = levels.unwrap_or((0, 0, 0, 0));
            put(params, body_off + 0x04, level_min); // +0x08 levelMin
            put(params, body_off + 0x08, level_max); // +0x0c levelMax
            put(params, body_off + 0x0c, level_curr); // +0x10 levelCurrent
            put(params, body_off + 0x10, level_target); // +0x14 levelTarget
            put(params, body_off + 0x14, fxp16); // +0x18 pwmCurrent
            if let Some(s) = eff.pmu_status {
                put(params, body_off, s.rpm_curr); // +0x04 rpmCurr
                put(params, body_off + 0x18, s.pwm_requested_fxp16); // +0x1c pwmRequested
                params[body_off + 0x1c] = u8::from(s.max_fan_active); // +0x20 bMaxFanActive
                if eff.host_type == 2 {
                    // `_nv013269rm` (`0x46619e..0x4661b3`): type-2 tach-corr fields.
                    put(params, body_off + 0x20, s.pwm_actual_fxp16); // +0x24 pwmActual
                    put(params, body_off + 0x24, s.rpm_target); // +0x28 rpmTarget
                    put(params, body_off + 0x28, s.rpm_last); // +0x2c rpmLast
                }
            }
        }
        None => {
            put(params, entry_base, FAN_COOLER_TYPE_ACTIVE_PWM);
            put(params, legacy_curr_off, fxp16); // legacy levelCurrent
            put(params, legacy_target_off, fxp16); // legacy levelTarget
        }
    }
    status::OK
}

/// Hardware `NV_THERM` threshold registers captured after Devinit/PMU initialization on
/// Pascal (`GP10x`) and Volta (`GV100`) GPUs (`0x20808546`, `_nv016237rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalEventRegs {
    /// `NV_THERM_I2CS_SENSOR_01` (`0x20054`) — dedicated thermal shutdown (`hw_evt = 0x11`).
    pub shutdown_20054: u32,
    /// `NV_THERM_SENSOR_9` (`0x204a0`) — TSENSE hotspot SW offset (`provIdx == 1`, `_nv058977rm`).
    pub offset_204a0: u32,
    /// `NV_THERM_SENSOR_9` (`0x206f8`) — provider-9 SW offset (`provIdx == 9`, `_nv058977rm`).
    pub offset_206f8: u32,
    /// `NV_THERM_EVT_EXT_OVERT` (`0x2070c`, `hw_evt = 0x03`, API event `0x0a`).
    pub evt_ext_overt_2070c: u32,
    /// `NV_THERM_EVT_THERMAL_0` (`0x20714`, `hw_evt = 0x05`, API event `0x0c`).
    pub evt_thermal0_20714: u32,
    /// `NV_THERM_EVT_THERMAL_1` (`0x20718`, `hw_evt = 0x06`, API event `0x0d`).
    pub evt_thermal1_20718: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv100HwmonLimits {
    pub max_mc: i32,
    pub crit_mc: i32,
    pub thermal1_sets_max: bool,
}

/// The PCIe boards with GPU_MAX on calibrated TSENSE provider 6.
pub const fn is_qualified_pcie_gv100(device: u16) -> bool {
    matches!(device, 0x1dba | 0x1db4)
}

/// Read the THERMAL_1 comparator level from the stock GV100 event class
/// (`_nv058847rm`, `_nv059325rm`) and its enable word (`_nv059319rm`).
/// A disabled comparator contributes zero even if its trigger bit is set.
pub fn gv100_thermal1_alarm(mut read: impl FnMut(u64) -> Option<u32>) -> Option<bool> {
    const EVENT_CLASS: u32 = 0x13f0_7fff;
    const THERMAL_1: u32 = 1 << 6; // RM event 0x0d, threshold 0x20718
    let mut checked =
        |offset| read(offset).filter(|&word| !crate::gpu::bar0_poll::is_pri_fault_word(word));
    let enabled = checked(EVENT_USE)?;
    let level = checked(THERM_EVENT_TRIGGER)?;
    Some(level & enabled & EVENT_CLASS & THERMAL_1 != 0)
}

impl ThermalEventRegs {
    /// Reads the `NV_THERM` threshold and offset registers from BAR0.
    ///
    /// A failed read is stored as `u32::MAX` so individual unreadable slots fall back rather
    /// than misdecoding stale words.
    pub fn read_with(mut try_rd: impl FnMut(u64) -> Option<u32>) -> Option<Self> {
        let rd_or_invalid =
            |try_rd: &mut dyn FnMut(u64) -> Option<u32>, off: u64| try_rd(off).unwrap_or(u32::MAX);
        let regs = Self {
            shutdown_20054: rd_or_invalid(&mut try_rd, 0x2_0054),
            offset_204a0: rd_or_invalid(&mut try_rd, 0x2_04a0),
            offset_206f8: rd_or_invalid(&mut try_rd, 0x2_06f8),
            evt_ext_overt_2070c: rd_or_invalid(&mut try_rd, 0x2_070c),
            evt_thermal0_20714: rd_or_invalid(&mut try_rd, 0x2_0714),
            evt_thermal1_20718: rd_or_invalid(&mut try_rd, 0x2_0718),
        };
        let any_valid = [
            regs.shutdown_20054,
            regs.evt_ext_overt_2070c,
            regs.evt_thermal0_20714,
            regs.evt_thermal1_20718,
        ]
        .into_iter()
        .any(Self::is_programmed_word)
            || Self::decode_valid_temp_fxp(regs.offset_204a0).is_some()
            || Self::decode_valid_temp_fxp(regs.offset_206f8).is_some();
        any_valid.then_some(regs)
    }

    #[inline]
    fn decode_valid_temp_fxp(reg: u32) -> Option<i32> {
        (reg != u32::MAX && !crate::gpu::bar0_poll::is_pri_fault_word(reg))
            .then(|| Self::decode_nv_therm_temp_fxp(reg))
    }

    /// Returns the live `SFXP24.8` SW thermal offset (`_nv058977rm`) for `therm_dev_prov_idx`
    /// when its backing BAR0 register was read cleanly.
    pub fn channel_offset_sw_fxp(&self, therm_dev_prov_idx: u8) -> Option<i32> {
        match therm_dev_prov_idx {
            1 => Self::decode_valid_temp_fxp(self.offset_204a0),
            9 => Self::decode_valid_temp_fxp(self.offset_206f8),
            _ => Some(0),
        }
    }

    fn is_programmed_word(word: u32) -> bool {
        word != 0 && word != u32::MAX && !crate::gpu::bar0_poll::is_pri_fault_word(word)
    }

    /// Decodes Pascal/Volta signed 14-bit `SFXP9.5` bits `[16:3]` into `SFXP24.8`
    /// (`((reg << 15) as i32 >> 18) << 3`), matching `_nv059341rm`, `_nv059337rm`,
    /// `_nv058936rm`, and `_nv059298rm`.
    #[inline]
    pub fn decode_nv_therm_temp_fxp(reg: u32) -> i32 {
        NvTemp::from_tsense_raw(reg).0
    }

    /// Decodes one `0x20808546` event from captured `NV_THERM` registers, matching
    /// `_nv016237rm` + `_nv058936rm`/`_nv059341rm`/`_nv059331rm`/`_nv059081rm`/`_nv059358rm`.
    ///
    /// Returns `(temp_fxp, factor_a, factor_b, flags)`.
    pub fn decode_event(
        &self,
        event_id: u8,
        apply_offset: bool,
        pre_gp106: bool,
    ) -> Option<(u32, u32, u32, u8)> {
        self.decode_event_inner(event_id, apply_offset, pre_gp106, true)
    }

    fn decode_event_inner(
        &self,
        event_id: u8,
        apply_offset: bool,
        pre_gp106: bool,
        allow_r610_shutdown_alias: bool,
    ) -> Option<(u32, u32, u32, u8)> {
        let reg = match event_id {
            0x0a => self.evt_ext_overt_2070c,
            0x0c => self.evt_thermal0_20714,
            0x0d => self.evt_thermal1_20718,
            0x15 if allow_r610_shutdown_alias => self.shutdown_20054,
            0x16 => self.shutdown_20054,
            _ => return None,
        };
        if !Self::is_programmed_word(reg) {
            return None;
        }
        let mut temp_fxp = Self::decode_nv_therm_temp_fxp(reg);
        if temp_fxp <= 0 {
            return None;
        }
        let raw_flags = ((reg >> 20) & 0xf) as u8;
        let max_flag = if pre_gp106 { 3 } else { 8 };
        let (factor_a, factor_b, mut flags) = if event_id == 0x15 || event_id == 0x16 {
            let flags = if pre_gp106 {
                0
            } else if raw_flags <= max_flag {
                raw_flags
            } else {
                return None;
            };
            (1u32, 1u32, flags)
        } else {
            if raw_flags > max_flag {
                return None;
            }
            let slow_idx = (reg >> 24) & 0x3f;
            let div = slow_idx + 2;
            let factor_a = (0x200 + (div >> 1)) / div;
            (factor_a, 1u32 << 8, raw_flags)
        };
        let offset_fxp = Self::decode_valid_temp_fxp(self.offset_204a0);
        if !apply_offset {
            if flags == 1 {
                temp_fxp = temp_fxp.saturating_sub(offset_fxp?);
                flags = 0;
            }
        } else if flags == 0 {
            temp_fxp = temp_fxp.saturating_add(offset_fxp?);
            flags = 1;
        }
        if temp_fxp <= 0 {
            return None;
        }
        Some((temp_fxp as u32, factor_a, factor_b, flags))
    }

    /// Returns the slowdown and shutdown pair in millidegrees on GV100's average die scale.
    /// The caller supplies the complete policy and register capture from the same activation.
    pub fn gv100_hwmon_limits(&self, policy: &VbiosThermalPolicy) -> Option<Gv100HwmonLimits> {
        use crate::gpu::hwmon_telemetry::{
            fxp24_8_to_millic, THERMAL_EVENT_SHUTDOWN, THERMAL_EVENT_SLOWDOWN,
        };

        let offset = policy.hotspot_offset_fxp;
        if policy.policy_mask == 0 || matches!(offset, 0 | VbiosThermalPolicy::NO_HOTSPOT_OFFSET) {
            return None;
        }
        let average = |event| {
            let (raw, _, _, flags) = self.decode_event(event, false, false)?;
            let (avg, domain) = gv100_thermal_event_domain(raw, flags, false, Some(offset));
            let avg = avg as i32;
            (matches!(domain, 5 | 7) && avg > 0).then_some(avg)
        };
        // Match NVML's minimum across the three slowdown events, with no RM fallback.
        let other = average(0x0a)?.min(average(0x0c)?);
        let thermal1 = average(THERMAL_EVENT_SLOWDOWN)?;
        let shutdown = average(THERMAL_EVENT_SHUTDOWN)?;
        let slowdown = other.min(thermal1);
        (slowdown <= shutdown).then_some(Gv100HwmonLimits {
            max_mc: fxp24_8_to_millic(slowdown),
            crit_mc: fxp24_8_to_millic(shutdown),
            thermal1_sets_max: thermal1 < other,
        })
    }

    /// Returns the Pascal `(max_mc, crit_mc)` hwmon thermal limits (slowdown and shutdown in
    /// millidegrees Celsius) decoded from captured `NV_THERM` event registers, matching NVML's
    /// `0x20808546` minimum across slowdown events `0x0a`, `0x0c`, `0x0d` and shutdown event
    /// `0x16` (`apply_offset = false`).
    ///
    /// Fails closed (`None`) if any of the four registers is unreadable, unprogrammed, or decodes
    /// to `slowdown > shutdown`, so a partial PRI fault cannot publish an overstated limit.
    pub fn pascal_hwmon_limits(&self, pre_gp106: bool) -> Option<(i32, i32)> {
        use crate::gpu::hwmon_telemetry::{
            fxp24_8_to_millic, THERMAL_EVENT_SHUTDOWN, THERMAL_EVENT_SLOWDOWN,
        };

        let decode_mc = |event: u8| -> Option<i32> {
            let (raw, _, _, _) = self.decode_event_inner(event, false, pre_gp106, false)?;
            let fxp = i32::try_from(raw).ok()?;
            (fxp > 0).then(|| fxp24_8_to_millic(fxp))
        };
        let slowdown = decode_mc(0x0a)?
            .min(decode_mc(0x0c)?)
            .min(decode_mc(THERMAL_EVENT_SLOWDOWN)?);
        let shutdown = decode_mc(THERMAL_EVENT_SHUTDOWN)?;
        (slowdown <= shutdown).then_some((slowdown, shutdown))
    }
}

/// `_nv058647rm` converts hotspot domains 4/6 and average domains 5/7.
fn gv100_thermal_event_domain(
    temp_fxp: u32,
    flags: u8,
    apply_offset: bool,
    offset: Option<u32>,
) -> (u32, u8) {
    match (offset, apply_offset, flags) {
        (Some(o), false, 4 | 6) => (temp_fxp.wrapping_sub(o), flags + 1),
        (Some(o), true, 5 | 7) => (temp_fxp.wrapping_add(o), flags - 1),
        _ => (temp_fxp, flags),
    }
}

/// 0x20808546 `_nv058647rm` -> `_nv016237rm` (`NV2080_CTRL_CMD_THERMAL_GENERIC_CTRL` /
/// thermal event temperature thresholds, 24 bytes).
#[inline(never)]
pub fn thermal_event_temp(params: &mut [u8]) -> NvStatus {
    thermal_event_temp_for_board(false, params)
}

/// NVIDIA's GPU Slowdown and GPU Shutdown temperatures on a Tesla P100 (GP100), as stock
/// 580.178.04 reports them (`nvidia-smi` and control `0x20808546`): 82 C and 85 C.
pub const GP100_THERMAL_SLOWDOWN_C: u32 = 82;
pub const GP100_THERMAL_SHUTDOWN_C: u32 = 85;

/// `0x20808546` on GP100 (`Tesla P100`): events `0x0d` and `0x16` decode the captured
/// `NV_THERM` threshold registers and `0x204a0` SW offset like other pre-GP106 Pascal GPUs
/// (`_nv016237rm`), including the requested offset conversion in byte `0x8`. When a register
/// is unreadable or unprogrammed, the reply falls back to the board's stock thresholds,
/// [`GP100_THERMAL_SLOWDOWN_C`] and [`GP100_THERMAL_SHUTDOWN_C`]; other events stay
/// `NV_ERR_NOT_SUPPORTED`.
#[inline(never)]
pub fn thermal_event_temp_gp100(regs: Option<&ThermalEventRegs>, params: &mut [u8]) -> NvStatus {
    if params.len() < 24 {
        return status::INVALID_PARAM_STRUCT;
    }
    let (event_id, fallback) = match params[0] {
        0x0d => (0x0d, (GP100_THERMAL_SLOWDOWN_C, 0x80, 0x100)),
        0x16 => (0x16, (GP100_THERMAL_SHUTDOWN_C, 0x1, 0x1)),
        _ => return status::NOT_SUPPORTED,
    };
    if let Some((temp_fxp, factor_a, factor_b, flags)) =
        regs.and_then(|regs| regs.decode_event(event_id, params[8] != 0, true))
    {
        put(params, 0x04, temp_fxp);
        put(params, 0x0c, factor_a);
        put(params, 0x10, factor_b);
        params[0x14] = flags;
        return status::OK;
    }
    let (celsius, factor_a, factor_b) = fallback;
    put(params, 0x04, celsius << 8);
    put(params, 0x0c, factor_a);
    put(params, 0x10, factor_b);
    params[0x14] = 0x7;
    status::OK
}

/// 0x20808546 (`_nv058647rm` -> `_nv016237rm`) using the board's live `NV_THERM_EVT_*` /
/// `NV_THERM_I2CS_SENSOR_01` / `NV_THERM_SENSOR_9` BAR0 threshold registers when captured after
/// Devinit (`GP10x`/`GV100`), falling back to per-board (`P106-090` `10de:1c09` vs `GV100`)
/// constants when unattached.
#[inline(never)]
pub fn thermal_event_temp_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    thermal_event_ctrl_for_gpu(gpu, params, true, true)
}

/// 0x20808540 (`_nv058648rm` -> `_nv016237rm`, `NV2080_CTRL_CMD_THERMAL_HWFS_EVENT_SETTINGS_GET`,
/// 24 bytes): stock tail-calls `_nv016237rm` directly without `_nv058647rm`'s GV100 hotspot/average
/// (`OBJTHERM+0x7320`) conversion, and returns `NOT_SUPPORTED` when no live threshold registers
/// decode the requested event.
#[inline(never)]
pub fn thermal_event_settings_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    thermal_event_ctrl_for_gpu(gpu, params, false, false)
}

#[inline(never)]
fn thermal_event_ctrl_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
    apply_hotspot_offset: bool,
    fallback_board: bool,
) -> NvStatus {
    if params.len() < 24 {
        return status::INVALID_PARAM_STRUCT;
    }
    if matches!(gpu.arch()[0], 0x110 | 0x120) {
        let limits = gpu.maxwell_thermal_limits.as_ref();
        return super::maxwell_therm::event_temperature(limits, params);
    }
    let event_id = params[0];
    let apply_offset = params[8] != 0;
    let [arch, impl_, _] = gpu.arch();
    if matches!(arch, 0x130 | 0x140) {
        let pre_gp106 = matches!((arch, impl_), (0x130, 0 | 2 | 4));
        if let Some((temp_fxp, factor_a, factor_b, flags)) =
            gpu.thermal_event_regs.and_then(|regs| {
                regs.decode_event_inner(event_id, apply_offset, pre_gp106, fallback_board)
            })
        {
            // `_nv058647rm` (`0x20808546`) converts hotspot (4, 6) <-> average (5, 7) on GV100;
            // `_nv058648rm` (`0x20808540`) tail-calls `_nv016237rm` without this step.
            let offset = apply_hotspot_offset
                .then(|| {
                    gpu.vbios_thermal_policy
                        .filter(|_| gpu.is_gv100())
                        .and_then(|t| t.with_table(|t| t.map(|t| t.hotspot_offset_fxp)))
                        .filter(|&o| o != VbiosThermalPolicy::NO_HOTSPOT_OFFSET)
                })
                .flatten();
            let (temp_fxp, flags) =
                gv100_thermal_event_domain(temp_fxp, flags, apply_offset, offset);
            put(params, 0x04, temp_fxp);
            put(params, 0x0c, factor_a);
            put(params, 0x10, factor_b);
            params[0x14] = flags;
            return status::OK;
        }
    }
    if fallback_board {
        thermal_event_temp_for_board(gpu.pci_device_id >> 16 == 0x1c09, params)
    } else {
        status::NOT_SUPPORTED
    }
}

#[inline(never)]
fn thermal_event_temp_for_board(p106_090: bool, params: &mut [u8]) -> NvStatus {
    if params.len() < 24 {
        return status::INVALID_PARAM_STRUCT;
    }
    let event_id = params[0];
    let (temp_fxp, factor_a, factor_b, flags) = match event_id {
        // libnvidia-ml queries 0x0a, 0x0c and 0x0d for the reported GPU Slowdown Temp and
        // publishes the lowest reply: P106-090 stock 98 C (all three), GV100 table 90 / 89 / 87 C.
        0x0a => (if p106_090 { 0x6200 } else { 0x5a00 }, 0x20, 0x100, 0x7),
        0x0c => (if p106_090 { 0x6200 } else { 0x5900 }, 0x20, 0x100, 0x7),
        0x0d => (if p106_090 { 0x6200 } else { 0x5700 }, 0x80, 0x100, 0x7),
        0x12 | 0x13 => (0xfff8, 0x100, 0x100, 0x0),
        // GPU Shutdown Temp: P106-090 stock 101 C, GV100 table 90 C. R610 NVML asks
        // event 0x15 for the same threshold (stock 610 reply `0x5e00` = 94 C, factor 1/1,
        // flags 7); R580 NVML asked 0x16. Event 0x15 has no GV100 table value, so on every
        // other board it stays NOT_SUPPORTED instead of fabricating 90 C; GSP-RM boards
        // answer 0x15 from the `0x2080_852a`/`0x2080_852c` policy before this arm runs.
        0x15 if p106_090 => (0x6500, 0x1, 0x1, 0x7),
        0x15 => return status::NOT_SUPPORTED,
        0x16 => (if p106_090 { 0x6500 } else { 0x5a00 }, 0x1, 0x1, 0x7),
        _ => return status::NOT_SUPPORTED,
    };
    put(params, 0x04, temp_fxp);
    put(params, 0x0c, factor_a);
    put(params, 0x10, factor_b);
    params[0x14] = flags;
    status::OK
}

/// Fills a `0x2080_8546` (`THERMAL_EVENT_TEMP`) reply for `event_id` with `temp_c` degrees
/// Celsius in the layout stock answers (`temp << 8` at `+0x04`, factor 1/1, flags 7).
/// Used when GSP-RM returns `NOT_SUPPORTED` for a threshold whose value is already known
/// from the thermal policy reply (`0x2080_852a`/`0x2080_852c`), e.g. event `0x15` on R580
/// GSP-RM for R610 userspace.
pub fn fill_thermal_event_temp_reply(params: &mut [u8], event_id: u8, temp_c: u32) -> bool {
    if params.len() < 24 || temp_c == 0 || temp_c > 150 {
        return false;
    }
    zero_slice(&mut params[..24]);
    params[0] = event_id;
    put(params, 0x04, temp_c << 8);
    put(params, 0x0c, 0x1);
    put(params, 0x10, 0x1);
    params[0x14] = 0x7;
    true
}

/// Maximum number of thermal policy entries in a VBIOS Thermal Policy Table.
pub const MAX_VBIOS_THERMAL_POLICIES: usize = 16;

/// One decoded VBIOS Thermal Policy Table entry used to drive `0x2080852a` and `0x2080852c`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosThermalPolicyEntry {
    pub policy_type: u8,
    pub ch_idx: u8,
    pub limit_min_raw: i16,
    pub limit_rated_raw: i16,
    pub limit_max_raw: i16,
    pub sampling_period_ms: u16,
    pub pwr_flags: u8,
    pub pwr_policy_type: u8,
    pub pwr_threshold: u16,
    pub dtc_deltas_raw: [i16; 4],
    /// Steps of `pwr_threshold` (mW) that a v1.0 power row takes down and up (`_nv013096rm`, `0x2a0ea0`).
    pub pwr_steps: [u8; 2],
}

impl VbiosThermalPolicyEntry {
    pub const ZERO: Self = Self {
        policy_type: 0,
        ch_idx: 0xff,
        limit_min_raw: 0,
        limit_rated_raw: 0,
        limit_max_raw: 0,
        sampling_period_ms: 0,
        pwr_flags: 0,
        pwr_policy_type: 0,
        pwr_threshold: 0,
        dtc_deltas_raw: [0; 4],
        pwr_steps: [0; 2],
    };

    /// What stock's PMU does with a row of type 4 (`0x8452`, `0x84b4`), `None` for another row.
    pub fn power_policy(&self) -> Option<ThermalPowerPolicy> {
        // 9.5 fixed point to 24.8. The rated limit counts (`_nv013096rm`, `0x2a0ea0`).
        let at = |delta: i16| NvTemp((i32::from(self.limit_rated_raw) + i32::from(delta)) << 3);
        let step_mw = u32::from(self.pwr_threshold);
        let [fast, up] = self.pwr_steps;
        (self.policy_type == 4 && step_mw != 0).then(|| ThermalPowerPolicy {
            fast_above: at(self.dtc_deltas_raw[0]),
            down_above: at(self.dtc_deltas_raw[1]),
            hold_from: at(self.dtc_deltas_raw[2]),
            release_below: at(self.dtc_deltas_raw[3]),
            fast_mw: u32::from(fast) * step_mw,
            down_mw: step_mw,
            up_mw: u32::from(up) * step_mw,
        })
    }
}

/// Decoded VBIOS Thermal Policy Table (`BIT 'P'` v2 slot `0x50` -> `_nv000267rm`).
///
/// Mirrors stock `_nv059151rm` / `_nv059152rm` / `_nv013046rm` / `_nv013047rm`: when the VBIOS
/// leaves `BIT 'P' + 0x50` as `0`, `policy_mask` is `0` and `indices` is `[0xff; 4]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosThermalPolicy {
    pub policy_mask: u32,
    pub therm_channel_mask: u32,
    pub indices: [u8; 4],
    /// How far the hottest spot (sensor types 4 and 6) counts above the average (5 and 7), `SFXP24.8`.
    pub hotspot_offset_fxp: u32,
    /// True unless the 3.x Power Policy Table header byte `0x20` names a policy stock builds
    /// (`_nv013040rm` / `_nv016326rm`, GV100 only).
    pub no_thermal_pwr_policy: bool,
    pub entries: [VbiosThermalPolicyEntry; MAX_VBIOS_THERMAL_POLICIES],
}

impl VbiosThermalPolicy {
    /// What stock keeps when the table header has no such field (stock divergence SD-218).
    pub const NO_HOTSPOT_OFFSET: u32 = 0xff00;

    pub const EMPTY: Self = Self {
        policy_mask: 0,
        therm_channel_mask: 0,
        indices: [0xff; 4],
        hotspot_offset_fxp: Self::NO_HOTSPOT_OFFSET,
        no_thermal_pwr_policy: true,
        entries: [VbiosThermalPolicyEntry::ZERO; MAX_VBIOS_THERMAL_POLICIES],
    };

    /// The policy that the table header names for the memory (`_nv013046rm` `0x2a11fa`).
    pub fn memory_power_policy(&self) -> Option<ThermalPowerPolicy> {
        let idx = usize::from(self.indices[2]);
        self.entries
            .get(idx)
            .filter(|_| (self.policy_mask & (1u32 << idx)) != 0)?
            .power_policy()
    }
}

/// Safe access handle for per-GPU decoded VBIOS tables referenced from
/// [`crate::rmapi::gpu::GpuFacts`].
///
/// Unit tests construct `Static(&'static T)` directly, while live kernel activation stores
/// `Live { gpu_id, generation, with_table }` so `rmapi_node` never exposes `&'static T`
/// references into resettable/republishable static slot storage (even across copied `GpuFacts`
/// values or hot-unplug/rebind at the same `gpu_id`).
#[derive(Clone, Copy)]
pub enum VbiosTableRef<T: 'static> {
    Static(&'static T),
    /// Fail-closed sentinel when a per-GPU VBIOS table could not be decoded or published.
    Unavailable,
    Live {
        gpu_id: u32,
        generation: u64,
        with_table: fn(u32, u64, &mut dyn FnMut(Option<&T>)),
    },
}

impl<T: 'static> VbiosTableRef<T> {
    /// Returns `true` unless this handle is the explicit fail-closed [`Self::Unavailable`] sentinel.
    #[inline]
    pub const fn is_available(&self) -> bool {
        !matches!(self, Self::Unavailable)
    }

    /// Invokes `f` with the table referenced by this handle (`None` if unavailable or retired).
    #[inline]
    pub fn with_table<R>(&self, f: impl FnOnce(Option<&T>) -> R) -> R {
        match *self {
            Self::Static(table) => f(Some(table)),
            Self::Unavailable => f(None),
            Self::Live {
                gpu_id,
                generation,
                with_table,
            } => {
                let mut f = Some(f);
                let mut out = None;
                with_table(gpu_id, generation, &mut |table| {
                    if let Some(cb) = f.take() {
                        out = Some(cb(table));
                    }
                });
                out.expect("VbiosTableRef live provider must invoke callback exactly once")
            }
        }
    }
}

impl<T: PartialEq + 'static> PartialEq for VbiosTableRef<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Static(a), Self::Static(b)) => a == b,
            (Self::Unavailable, Self::Unavailable) => true,
            (
                Self::Live {
                    gpu_id: a,
                    generation: gen_a,
                    with_table: fa,
                },
                Self::Live {
                    gpu_id: b,
                    generation: gen_b,
                    with_table: fb,
                },
            ) => a == b && gen_a == gen_b && core::ptr::fn_addr_eq(*fa, *fb),
            _ => false,
        }
    }
}

impl<T: Eq + 'static> Eq for VbiosTableRef<T> {}

impl<T: core::fmt::Debug + 'static> core::fmt::Debug for VbiosTableRef<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.with_table(|t| core::fmt::Debug::fmt(&t, f))
    }
}

fn sanitize_policy_index(idx: u8, policy_mask: u32) -> u8 {
    if usize::from(idx) < MAX_VBIOS_THERMAL_POLICIES && (policy_mask & (1u32 << idx)) != 0 {
        idx
    } else {
        0xff
    }
}

/// Resets a `VbiosThermalPolicy` record to empty field-by-field without emitting `memcpy`/`memset`.
#[inline(never)]
pub fn reset_vbios_thermal_policy(out: &mut VbiosThermalPolicy) {
    out.policy_mask = 0;
    out.therm_channel_mask = 0;
    out.indices = [core::hint::black_box(0xffu8); 4];
    out.hotspot_offset_fxp = VbiosThermalPolicy::NO_HOTSPOT_OFFSET;
    out.no_thermal_pwr_policy = true;
    for e in &mut out.entries {
        e.policy_type = 0;
        e.ch_idx = 0xff;
        e.limit_min_raw = 0;
        e.limit_rated_raw = 0;
        e.limit_max_raw = 0;
        e.sampling_period_ms = 0;
        e.pwr_flags = 0;
        e.pwr_policy_type = 0;
        e.pwr_threshold = 0;
        e.dtc_deltas_raw = [0; 4];
        e.pwr_steps = [0; 2];
    }
}

/// Copies a `VbiosThermalPolicy` record field-by-field without emitting `memcpy`/`memset`.
#[inline(never)]
pub fn copy_vbios_thermal_policy(dst: &mut VbiosThermalPolicy, src: &VbiosThermalPolicy) {
    dst.policy_mask = src.policy_mask;
    dst.therm_channel_mask = src.therm_channel_mask;
    dst.hotspot_offset_fxp = src.hotspot_offset_fxp;
    dst.no_thermal_pwr_policy = src.no_thermal_pwr_policy;
    for (d, s) in dst.indices.iter_mut().zip(src.indices.iter()) {
        *d = *s;
    }
    for (d, s) in dst.entries.iter_mut().zip(src.entries.iter()) {
        d.policy_type = s.policy_type;
        d.ch_idx = s.ch_idx;
        d.limit_min_raw = s.limit_min_raw;
        d.limit_rated_raw = s.limit_rated_raw;
        d.limit_max_raw = s.limit_max_raw;
        d.sampling_period_ms = s.sampling_period_ms;
        d.pwr_flags = s.pwr_flags;
        d.pwr_policy_type = s.pwr_policy_type;
        d.pwr_threshold = s.pwr_threshold;
        for (dd, ss) in d.dtc_deltas_raw.iter_mut().zip(s.dtc_deltas_raw.iter()) {
            *dd = *ss;
        }
        d.pwr_steps = s.pwr_steps;
    }
}

fn decode_thermal_policy_common_fields(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    eptr: u32,
) -> Result<(u8, i16, i16, i16), VbiosError> {
    let ch_idx = image.u8(eptr + 1)?;
    // `_nv013046rm` / `_nv013047rm`: both v1.0 and v2.0 encode w0=limit_rated, w1=limit_min, w2=limit_max.
    let limit_rated_raw = image.u16(eptr + 2)? as i16;
    let limit_min_raw = image.u16(eptr + 4)? as i16;
    let limit_max_raw = image.u16(eptr + 6)? as i16;
    Ok((ch_idx, limit_rated_raw, limit_min_raw, limit_max_raw))
}

#[allow(clippy::too_many_arguments)]
fn record_vbios_thermal_policy_entry(
    out: &mut VbiosThermalPolicy,
    idx: usize,
    policy_type: u8,
    ch_idx: u8,
    limit_min_raw: i16,
    limit_rated_raw: i16,
    limit_max_raw: i16,
    sampling_period_ms: u16,
    dtc_deltas_raw: [i16; 4],
    pwr_flags: u8,
    pwr_policy_type: u8,
    pwr_threshold: u16,
) {
    out.policy_mask |= 1u32 << idx;
    if ch_idx < 32 {
        out.therm_channel_mask |= 1u32 << ch_idx;
    }
    let entry = &mut out.entries[idx];
    entry.policy_type = policy_type;
    entry.ch_idx = ch_idx;
    entry.limit_min_raw = limit_min_raw;
    entry.limit_rated_raw = limit_rated_raw;
    entry.limit_max_raw = limit_max_raw;
    entry.sampling_period_ms = sampling_period_ms;
    entry.dtc_deltas_raw = dtc_deltas_raw;
    entry.pwr_flags = pwr_flags;
    entry.pwr_policy_type = pwr_policy_type;
    entry.pwr_threshold = pwr_threshold;
}

/// Decode the VBIOS Thermal Policy Table from PROM into `out`.
///
/// Returns `true` when `BIT 'P'` v2 exists and either `slot 0x50 == 0` (`VbiosThermalPolicy::EMPTY`)
/// or a valid v1.0/v2.0 Thermal Policy Table is decoded; returns `false` on unreadable/malformed
/// PROM windows so callers can retain fallback behavior.
#[inline(never)]
pub fn read_prom_vbios_thermal_policy_into(
    mut rd32: impl FnMut(u64) -> u32,
    out: &mut VbiosThermalPolicy,
) -> bool {
    let Ok(mut image) = open_prom_vbios_image(|addr| Some(rd32(addr)), false) else {
        return false;
    };
    match read_prom_vbios_thermal_policy_from_image(&mut image, out) {
        Ok(ok) => ok,
        Err(_) => {
            reset_vbios_thermal_policy(out);
            false
        }
    }
}

/// Fallible thermal policy decoder separating BIT scan from required reads (`pri` rejects `0xbad*`).
/// On `gv100` also applies `_nv059219rm` short-header fixups and reads the thermal
/// power policy from the 3.x Power Policy Table (stock divergence SD-218).
#[inline(never)]
pub fn try_read_prom_vbios_thermal_policy_into(
    gv100: bool,
    pri: bool,
    mut rd: impl FnMut(u64) -> Option<u32>,
    out: &mut VbiosThermalPolicy,
) -> bool {
    #[rustfmt::skip]
    const TESLA_V100: [&[u8]; 5] = [b"G5000200", b"G5000201", b"G5030200", b"G5030201", b"G5030202"];
    let mut s = PromReadStatus::default();
    let Ok(mut image) = open_prom_vbios_image(&mut rd, pri) else {
        return false;
    };
    let ph = image.bit_header();
    let result = read_prom_vbios_thermal_policy_from_image(&mut image, out);
    drop(image);
    let mut ok = match result {
        Ok(ok) => ok,
        Err(_) => {
            reset_vbios_thermal_policy(out);
            return false;
        }
    };
    if ok && gv100 {
        let [no_off, no_idx] = {
            let mut r = s.pri(pri, &mut rd);
            [0x0157_3ccf, 0x015a_35da]
                .map(|b| prom_board_listed(&mut r, ph, &TESLA_V100.map(|n| (n, b))))
        };
        if no_off == Some(true) {
            out.hotspot_offset_fxp = 0xf00;
        }
        if no_idx == Some(true) && out.policy_mask & 1 != 0 {
            out.indices[3] = 0;
        }
        ok = out.policy_mask != 0 && no_off.is_some();
        if ok && !s.failed {
            // Only GET_INFO's association flag depends on the power-policy reads.
            let mut power_status = PromReadStatus::default();
            let no_pwr = prom_no_thermal_pwr_policy(&mut power_status.pri(pri, rd), ph);
            out.no_thermal_pwr_policy = power_status.finish(no_pwr).unwrap_or(true);
        }
    }
    !s.failed && ok
}

#[inline(never)]
fn read_prom_vbios_thermal_policy_from_image<R>(
    image: &mut VbiosImage<R>,
    out: &mut VbiosThermalPolicy,
) -> Result<bool, VbiosError>
where
    R: FnMut(u32) -> Option<u32>,
{
    const THERMAL_POLICY_TOKEN_SLOT: u32 = 0x50;
    let rule = TableRule {
        sizes: |version| match version {
            0x10 => Some((6, 24)),
            0x20 => Some((11, 40)),
            _ => None,
        },
        max_count: MAX_VBIOS_THERMAL_POLICIES as u8,
    };
    let Some(table) = image.perf_table(THERMAL_POLICY_TOKEN_SLOT, &rule)? else {
        reset_vbios_thermal_policy(out);
        return Ok(true);
    };
    let ptr = table.at;
    let ver = table.version;
    let hdr_sz = u32::from(table.header_size);
    let ent_sz = u32::from(table.entry_size);
    let raw_cnt = usize::from(table.count);

    reset_vbios_thermal_policy(out);
    match ver {
        0x10 => {
            // RM stores [gps, acoustic, mem, sw_slow] -> [0x180, 0x181, 0x182, 0x183].
            out.indices[1] = image.u8(ptr + 4)?;
            out.indices[0] = image.u8(ptr + 5)?;
            if hdr_sz >= 7 {
                out.indices[2] = image.u8(ptr + 6)?;
            }
            // `_nv013046rm`: from header size 9 on (`0x2a11ea`), and index 3 from 10 on (`0x2a11bd`).
            if hdr_sz >= 9 {
                out.hotspot_offset_fxp = u32::from(image.u16(ptr + 7)?) << 3;
            }
            if hdr_sz >= 10 {
                out.indices[3] = image.u8(ptr + 9)?;
            }
        }
        0x20 => {
            out.hotspot_offset_fxp = u32::from(image.u16(ptr + 5)?) << 3;
            out.indices[1] = image.u8(ptr + 7)?;
            out.indices[0] = image.u8(ptr + 8)?;
            out.indices[2] = image.u8(ptr + 9)?;
            out.indices[3] = image.u8(ptr + 10)?;
        }
        _ => return Err(VbiosError::Version),
    }

    for i in 0..raw_cnt {
        let eptr = table.entry(i as u8).ok_or(VbiosError::Bounds)?;
        let cls = image.u8(eptr)?;
        if ver == 0x10 {
            // `_nv013046rm` (`0x2a140f..0x2a141a`, `0x2a16b2`): v1.0 skips `cls == 0` and
            // `cls == 2`, parses `cls == 1`, and returns `0x40` (`NV_ERR_INVALID_DATA`) on any
            // other class or any `cls == 1` type outside `1..=4`.
            if cls == 0 || cls == 2 {
                continue;
            }
            if cls != 1 {
                return Err(VbiosError::Version);
            }
            let d0 = image.u32(eptr + 8)?;
            let (policy_type, is_pwr) = match (d0 >> 28) & 0x7 {
                1 => (1, false),
                2 => (2, false),
                3 => (7, false),
                4 => (4, true),
                _ => {
                    return Err(VbiosError::Version);
                }
            };
            let (ch_idx, limit_rated_raw, limit_min_raw, limit_max_raw) =
                decode_thermal_policy_common_fields(image, eptr)?;
            let d2 = image.u32(eptr + 16)?;
            let d3 = image.u32(eptr + 20)?;
            let d4 = if ent_sz >= 28 {
                image.u32(eptr + 24)?
            } else {
                0
            };
            let pwr_flags = if is_pwr {
                (((d4 >> 16) & 1) as u8) | ((((d4 >> 17) & 1) as u8) << 1)
            } else {
                0
            };
            // `_nv013046rm` (`0x2a147f..0x2a149c`): on pre-Volta VBIOS v1.0 GPUs,
            // `pwr_policy_type` is `(d0.bit31 || d4.bit31) as u8`, NOT `(d4 >> 16) & 0xff`.
            let pwr_policy_type = if is_pwr {
                u8::from((d0 & 0x8000_0000) != 0 || (d4 & 0x8000_0000) != 0)
            } else {
                0
            };
            let pwr_threshold = if is_pwr { (d4 & 0xffff) as u16 } else { 0 };
            let dtc_deltas_raw = [
                (d2 & 0xffff) as i16,
                ((d2 >> 16) & 0xffff) as i16,
                (d3 & 0xffff) as i16,
                ((d3 >> 16) & 0xffff) as i16,
            ];
            record_vbios_thermal_policy_entry(
                out,
                i,
                policy_type,
                ch_idx,
                limit_min_raw,
                limit_rated_raw,
                limit_max_raw,
                (d0 & 0xffff) as u16,
                dtc_deltas_raw,
                pwr_flags,
                pwr_policy_type,
                pwr_threshold,
            );
            if is_pwr {
                out.entries[i].pwr_steps = [(d0 >> 16 & 0xf) as u8, (d0 >> 20 & 0xf) as u8];
            }
        } else {
            let policy_type = match cls {
                0 | 3..=5 => continue,
                1 => match image.u8(eptr + 24)? & 0x7 {
                    1 => 1,
                    2 => 2,
                    3 => 4,
                    _ => {
                        return Err(VbiosError::Version);
                    }
                },
                2 => 7,
                _ => {
                    return Err(VbiosError::Version);
                }
            };
            let (ch_idx, limit_rated_raw, limit_min_raw, limit_max_raw) =
                decode_thermal_policy_common_fields(image, eptr)?;
            let d6 = image.u32(eptr + 32)?;
            let dtc_deltas_raw = if cls == 1 {
                let d1 = image.u32(eptr + 12)?;
                let d2 = image.u32(eptr + 16)?;
                [
                    ((d1 >> 16) & 0xffff) as i16,
                    (d1 & 0xffff) as i16,
                    ((d2 >> 16) & 0xffff) as i16,
                    (d2 & 0xffff) as i16,
                ]
            } else {
                [0; 4]
            };
            record_vbios_thermal_policy_entry(
                out,
                i,
                policy_type,
                ch_idx,
                limit_min_raw,
                limit_rated_raw,
                limit_max_raw,
                (d6 & 0xffff) as u16,
                dtc_deltas_raw,
                0,
                0,
                0,
            );
        }
    }

    for slot in &mut out.indices {
        *slot = sanitize_policy_index(*slot, out.policy_mask);
    }
    Ok(true)
}

/// Whether the Power Policy Table names no thermal power policy. `None` if the table is refused.
fn prom_no_thermal_pwr_policy(
    rd32: &mut impl FnMut(u64) -> u32,
    header: BitDirHeader,
) -> Option<bool> {
    let Some(table) = prom_pwr_policy_table(rd32, header)? else {
        return Some(true);
    };
    match prom_u8(rd32, table) & 0xf0 {
        // `_nv000255rm` reads no such byte before 3.x.
        0x10 | 0x20 => Some(true),
        // Stock then checks whether `_nv013040rm` built the entry named by byte `0x20` (`0xa83107`).
        0x30 => prom_pwr_policy_built(rd32, table).map(|built| !built),
        // 4.x (`_nv013041rm`) is not parsed here (stock divergence SD-218).
        _ => None,
    }
}

/// Whether stock's `_nv013040rm` builds a policy from the entry that byte `0x20` of a 3.x Power
/// Policy Table names (`0` and `7` skipped at `0x293989`). `None` if refused: header `< 0x1e`
/// (`0x29356b`), entry `< 0x2e` (`0x2936eb`), unknown type (`0x294bd3`), or outside PROM.
fn prom_pwr_policy_built(rd32: &mut impl FnMut(u64) -> u32, table: u32) -> Option<bool> {
    let mut byte = |at| u32::from(prom_u8(rd32, at));
    let [hdr_sz, ent_sz, count] = [1, 2, 3].map(|at| byte(table + at));
    if hdr_sz < 0x1e || hdr_sz > PROM_BYTES - table || ent_sz < 0x2e {
        return None;
    }
    // A header without byte 0x20 leaves the preset 0xff, which names no policy.
    let index = if hdr_sz > 0x20 {
        byte(table + 0x20)
    } else {
        0xff
    };
    if index > 0x1f || index >= count {
        return Some(false);
    }
    let entry = table + hdr_sz + index * ent_sz;
    if entry + ent_sz > PROM_BYTES {
        return None;
    }
    // Entries with byte 0x42 hold the upper half of the type in its low nibble.
    let upper = if ent_sz > 0x42 {
        byte(entry + 0x42) & 0xf
    } else {
        0
    };
    match byte(entry) & 0xf | upper << 4 {
        0 | 7 => Some(false),
        1..=6 | 8..=0xa | 0x10..=0x13 => Some(true),
        _ => None,
    }
}

/// 0x2080852a `_nv058653rm` (`NV2080_CTRL_CMD_THERMAL_POLICY_GET_INFO`, 1784 bytes), backed
/// by a decoded VBIOS Thermal Policy Table when present (`None` keeps the GV100 baseline).
#[inline(never)]
pub fn thermal_policy_info_with_vbios(
    policy: Option<&VbiosThermalPolicy>,
    has_pwr_policy: bool,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 1784 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(tp) = policy else {
        return thermal_policy_info_gv100(params);
    };
    zero_slice(params);
    put(params, 0x00, 0xff);
    put(params, 0x04, tp.policy_mask);
    put(params, 0x08, tp.policy_mask);
    put(params, 0x10, crate::le::idx::u32(&tp.indices, 0));
    put(params, 0x14, tp.therm_channel_mask);
    for (i, e) in tp.entries.iter().enumerate() {
        if (tp.policy_mask & (1u32 << i)) == 0 {
            continue;
        }
        let base = 0x38 + i * 0x6c;
        put(
            params,
            base,
            u32::from(e.policy_type) | (u32::from(e.ch_idx) << 8),
        );
        put(
            params,
            base + 0x08,
            (i32::from(e.limit_min_raw) << 3) as u32,
        );
        put(
            params,
            base + 0x0c,
            (i32::from(e.limit_rated_raw) << 3) as u32,
        );
        put(
            params,
            base + 0x10,
            (i32::from(e.limit_max_raw) << 3) as u32,
        );
        for inf_off in [0x18usize, 0x28, 0x38] {
            put(params, base + inf_off, 0xff);
            put(params, base + inf_off + 0x04, 0x1);
        }
        if e.policy_type == 4 {
            let flags_word = u32::from(e.pwr_flags & 1) | (u32::from((e.pwr_flags >> 1) & 1) << 8);
            // `_nv016326rm` (`0xa830c2..0xa83141`): `base + 0x54` (`+0x8c`) is 1-byte
            // `bPowerPolicy` (`1` iff a valid VBIOS TGP power policy exists and
            // `pwr_policy_type != 2`), and `base + 0x55` (`+0x8d`) is `pwr_policy_type`.
            let b_power_policy = u32::from(has_pwr_policy && e.pwr_policy_type != 2);
            put(params, base + 0x48, flags_word);
            put(params, base + 0x50, u32::from(e.pwr_threshold));
            put(
                params,
                base + 0x54,
                b_power_policy | (u32::from(e.pwr_policy_type) << 8),
            );
        }
    }
    status::OK
}

/// 0x2080852a `_nv058653rm` (`NV2080_CTRL_CMD_THERMAL_POLICY_GET_INFO`, 1784 bytes):
/// GPU Max Operating Temp (83 C = 0x5300) and Memory Max Operating Temp (85 C = 0x5500).
#[inline(never)]
pub fn thermal_policy_info(params: &mut [u8]) -> NvStatus {
    thermal_policy_info_with_vbios(None, false, params)
}

#[inline(never)]
pub fn thermal_policy_info_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    // On non-GV100, header byte 0x20 (Pmgr+0xffd) is not read yet: a total GPU power policy
    // stands for it (stock divergence SD-218). On GV100, `no_thermal_pwr_policy` records byte 0x20.
    let non_gv100_has_pwr = gpu.vbios_pwr_limits.is_some() && !gpu.vbios_pwr_limits_not_tgp;
    match gpu.vbios_thermal_policy {
        Some(handle) => handle.with_table(|tp| match tp {
            Some(t) => {
                let has_pwr = if gpu.is_gv100() {
                    !t.no_thermal_pwr_policy
                } else {
                    non_gv100_has_pwr
                };
                thermal_policy_info_with_vbios(Some(t), has_pwr, params)
            }
            None => {
                if params.len() < 1784 {
                    status::INVALID_PARAM_STRUCT
                } else {
                    status::INVALID_STATE
                }
            }
        }),
        None => thermal_policy_info_with_vbios(None, false, params),
    }
}

#[inline(never)]
fn thermal_policy_info_gv100(params: &mut [u8]) -> NvStatus {
    if params.len() < 1784 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 28] = [
        (0x00, 0xff),
        (0x04, 0x3),
        (0x08, 0x3),
        (0x10, 0x1ffff),
        (0x14, 0x1000_0001),
        (0x38, 0x4),
        (0x40, 0x5300), // GPU max operating 83 C
        (0x44, 0x5300),
        (0x48, 0x5300),
        (0x50, 0xff),
        (0x54, 0x1),
        (0x60, 0xff),
        (0x64, 0x1),
        (0x70, 0xff),
        (0x74, 0x1),
        (0x88, 0x1388),
        (0xa4, 0x1c04),
        (0xac, 0x5500), // Memory max operating 85 C
        (0xb0, 0x5500),
        (0xb4, 0x5500),
        (0xbc, 0xff),
        (0xc0, 0x1),
        (0xcc, 0xff),
        (0xd0, 0x1),
        (0xdc, 0xff),
        (0xe0, 0x1),
        (0xf4, 0x1388),
        (0x0c, 0x0),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080852c `_nv058652rm` (`NV2080_CTRL_CMD_THERMAL_POLICY_GET_CONTROL`, 1440 bytes), backed
/// by a decoded VBIOS Thermal Policy Table when present (`None` keeps the GV100 baseline).
#[inline(never)]
pub fn thermal_policy_control_with_vbios(
    policy: Option<&VbiosThermalPolicy>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 1440 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(tp) = policy else {
        return thermal_policy_control_gv100(params);
    };
    let req4 = get(params, 0x04);
    let req8 = get(params, 0x08);
    let req_mask = if req4 != 0 { req4 } else { req8 };
    if (req_mask & tp.policy_mask) != req_mask {
        return status::INVALID_ARGUMENT;
    }
    zero_slice(params);
    put(params, 0x00, 0xff);
    put(params, 0x04, req_mask);
    put(params, 0x08, req_mask);
    for off in (0x0c..=0x1c).step_by(4) {
        put(params, off, 0xff00);
    }
    for (i, e) in tp.entries.iter().enumerate() {
        if (req_mask & (1u32 << i)) == 0 {
            continue;
        }
        let base = 0x20 + i * 0x58;
        put(params, base, u32::from(e.policy_type));
        let rated = i32::from(e.limit_rated_raw);
        put(params, base + 0x04, (rated << 3) as u32);
        put(params, base + 0x0c, u32::from(e.sampling_period_ms));
        if matches!(e.policy_type, 1 | 2 | 4 | 7) {
            put(params, base + 0x3c, 0xffff_0103);
            put(
                params,
                base + 0x40,
                (((rated << 3).saturating_sub(8)) & 0xffff) as u32 | 0x4_0000,
            );
            for (k, &delta) in e.dtc_deltas_raw.iter().enumerate() {
                put(
                    params,
                    base + 0x44 + k * 4,
                    ((rated + i32::from(delta)) << 3) as u32,
                );
            }
        }
    }
    status::OK
}

/// 0x2080852c `_nv058652rm` (`NV2080_CTRL_CMD_THERMAL_POLICY_GET_CONTROL`, 1440 bytes).
#[inline(never)]
pub fn thermal_policy_control(params: &mut [u8]) -> NvStatus {
    thermal_policy_control_with_vbios(None, params)
}

#[inline(never)]
pub fn thermal_policy_control_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    match gpu.vbios_thermal_policy {
        Some(handle) => handle.with_table(|tp| match tp {
            Some(t) => thermal_policy_control_with_vbios(Some(t), params),
            None => {
                if params.len() < 1440 {
                    return status::INVALID_PARAM_STRUCT;
                }
                // Stock 580.178.04 `_nv059229rm` checks `(req_mask & policyMask)` -> `0x1f`
                // (`INVALID_ARGUMENT`) before checking `thermPolicies` (`0x71b8 == NULL`) -> `0x40`
                // (`INVALID_STATE`).
                let req4 = get(params, 0x04);
                let req8 = get(params, 0x08);
                let req_mask = if req4 != 0 { req4 } else { req8 };
                if req_mask != 0 {
                    status::INVALID_ARGUMENT
                } else {
                    status::INVALID_STATE
                }
            }
        }),
        None => thermal_policy_control_with_vbios(None, params),
    }
}

#[inline(never)]
fn thermal_policy_control_gv100(params: &mut [u8]) -> NvStatus {
    if params.len() < 1440 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 26] = [
        (0x00, 0xff),
        (0x04, 0x3),
        (0x08, 0x3),
        (0x0c, 0xff00),
        (0x10, 0xff00),
        (0x14, 0xff00),
        (0x18, 0xff00),
        (0x1c, 0xff00),
        (0x20, 0x4),
        (0x24, 0x5300),
        (0x2c, 0xc8),
        (0x5c, 0xffff_0103),
        (0x60, 0x452f8),
        (0x64, 0x5400),
        (0x68, 0x5300),
        (0x6c, 0x5200),
        (0x70, 0x5000),
        (0x78, 0x4),
        (0x7c, 0x5500),
        (0x84, 0x64),
        (0xb4, 0xffff_0103),
        (0xb8, 0x454f8),
        (0xbc, 0x5600),
        (0xc0, 0x5500),
        (0xc4, 0x5400),
        (0xc8, 0x5008),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// Semantic `NV2080_CTRL_PMGR_PWR_POLICY_IDX_*` for `THERM_POLICY_DTC_PWR` `pwr_policy_type`
/// (`0..=6`), from stock 580.178.04 `_nv058837rm` (`+0x8`) via `_nv016301rm` -> `_nv016313rm`.
const DTC_PWR_POLICY_IDX: [u8; 7] = [4, 5, 10, 12, 13, 14, 15];

fn thermal_policy_channel_temp_fxp(
    gpu: &crate::rmapi::gpu::GpuFacts,
    vc: Option<&VbiosThermalChannel>,
    ch_idx: u8,
) -> i32 {
    if ch_idx == 28 && gpu.is_gv100() {
        return gpu.hbm_celsius.map_or(0, |h| i32::from(h) << 8);
    }
    let ch = usize::from(ch_idx);
    if gpu.temp_celsius <= 0 {
        return 0;
    }
    let Some(vc) = vc else {
        return if ch_idx == 0 || (ch_idx == 1 && gpu.is_gv100()) {
            gpu.temp_celsius << 8
        } else {
            0
        };
    };
    if ch >= MAX_VBIOS_THERMAL_CHANNELS || (vc.channel_mask & (1u32 << ch)) == 0 {
        return 0;
    }
    resolve_channel_offset_sw_fxp(
        &vc.entries[ch],
        gpu.vbios_thermal_device,
        gpu.thermal_event_regs.as_ref(),
    )
    .map_or(0, |off| (gpu.temp_celsius << 8).saturating_add(off))
}

fn fill_thermal_policy_status_core(
    gpu: &crate::rmapi::gpu::GpuFacts,
    policy: Option<&VbiosThermalPolicy>,
    constructed: bool,
    params: &mut [u8],
) -> Result<(u32, [u8; MAX_VBIOS_THERMAL_POLICIES]), NvStatus> {
    if params.len() < 2836 {
        return Err(status::INVALID_PARAM_STRUCT);
    }
    let policy_mask = if constructed {
        policy.map_or(0x3, |tp| tp.policy_mask & 0xffff)
    } else {
        0
    };
    let (req4, req8) = (get(params, 0x04), get(params, 0x08));
    // `_nv016271rm`: when `super.objMask` (+0x04) is 0, copy legacy `policyMask` (+0x08) first.
    if req4 == 0 && req8 != 0 {
        put(params, 0x04, req8);
    }
    let req_mask = if req4 != 0 { req4 } else { req8 };
    if (req_mask & policy_mask) != req_mask {
        return Err(status::INVALID_ARGUMENT);
    }
    if !constructed {
        return Err(status::INVALID_STATE);
    }
    // stock divergence SD-4926: PMU offload diagnostics/violations/dtc.level stay 0; limitCurr=max_mw.
    let gv = gpu.is_gv100();
    let has_tgp = !gpu.is_gp100()
        && !gpu.vbios_pwr_limits_not_tgp
        && if gv {
            !gpu.vbios_no_pwr_limit
        } else {
            gpu.vbios_pwr_limits.is_some()
        };
    let has_rtp = has_tgp && policy.map_or(!gv, |t| !gv || !t.no_thermal_pwr_policy);
    let max_mw = if has_tgp { gpu.pwr_limits().max_mw } else { 0 };
    zero_slice(params);
    apply_words(params, &[(0x00, 0xff), (0x04, req_mask), (0x08, req8)]);
    let mut ch_idxs = [0u8; MAX_VBIOS_THERMAL_POLICIES];
    for (i, ch_slot) in ch_idxs.iter_mut().enumerate() {
        if (req_mask & (1u32 << i)) == 0 {
            continue;
        }
        let (pt, ch_idx, ppt) = policy.map_or((4, if i == 0 { 0 } else { 28 }, 0), |tp| {
            let e = &tp.entries[i];
            (e.policy_type, e.ch_idx, e.pwr_policy_type)
        });
        *ch_slot = ch_idx;
        let base = 0x114 + i * 0xa0;
        params[base] = pt;
        if (1..=3).contains(&pt) {
            put(params, base + 0x84, u32::MAX);
            put(params, base + 0x88, u32::MAX);
            put(params, base + 0x8c, u32::MAX);
        } else if pt == 4 {
            // `_nv016301rm` + `_nv058837rm`: ppt 0 (TGP) needs bit 4; ppt 1 (RTP) needs bit 4+5.
            let pwr_idx = match ppt {
                1 if has_rtp => Some(5),
                0 | 3..=6 if has_tgp => Some(DTC_PWR_POLICY_IDX[usize::from(ppt)]),
                _ => None,
            };
            put(params, base + 0x84, pwr_idx.map_or(0, |_| max_mw));
            params[base + 0x88] = pwr_idx.unwrap_or(0xff);
        }
    }
    Ok((req_mask, ch_idxs))
}

/// 0x2080852b `_nv058654rm` (`NV2080_CTRL_CMD_THERMAL_POLICY_GET_STATUS`, 2836 B;
/// stock divergence SD-4926).
#[inline(never)]
pub fn thermal_policy_status_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    // Resolve policy and release its lock before touching thermal channels so two Live handles
    // never nest on the shared non-recursive VBIOS pool mutex.
    let res = if gpu.is_gp100() {
        fill_thermal_policy_status_core(gpu, Some(&VbiosThermalPolicy::EMPTY), true, params)
    } else if let Some(h) = gpu.vbios_thermal_policy {
        h.with_table(|tp| fill_thermal_policy_status_core(gpu, tp, tp.is_some(), params))
    } else {
        fill_thermal_policy_status_core(gpu, None, true, params)
    };
    let (req_mask, ch_idxs) = match res {
        Ok(v) => v,
        Err(st) => return st,
    };
    if req_mask != 0 {
        with_gpu_vbios_thermal_channel(gpu, |vc| {
            for (i, &ch) in ch_idxs.iter().enumerate() {
                if (req_mask & (1u32 << i)) != 0 {
                    let t = thermal_policy_channel_temp_fxp(gpu, vc, ch);
                    put(params, 0x114 + i * 0xa0 + 0x04, t as u32);
                }
            }
        });
    }
    status::OK
}

/// 0x20808536 `_nv058643rm` (`NV2080_CTRL_CMD_THERMAL_DEVICE_GET_INFO`, 1812 bytes).
#[inline(never)]
pub fn thermal_device_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 1812 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 25] = [
        (0x000, 0x1),
        (0x004, 0xfa7f),
        (0x014, 0x1),
        (0x018, 0x100),
        (0x04c, 0x2),
        (0x084, 0x2),
        (0x088, 0x100),
        (0x0bc, 0x2),
        (0x0c0, 0x200),
        (0x0f4, 0x2),
        (0x0f8, 0x300),
        (0x12c, 0x2),
        (0x130, 0x400),
        (0x164, 0x2),
        (0x168, 0x500),
        (0x20c, 0x3),
        (0x27c, 0x10),
        (0x2b4, 0x10),
        (0x2b8, 0x100),
        (0x2ec, 0x10),
        (0x2f0, 0x200),
        (0x324, 0x10),
        (0x328, 0x300),
        (0x35c, 0x11),
        (0x008, 0x0),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x20808536 on GP100: one device, the GPU's own sensor. Stock 580.178.04 gave this on a Tesla P100 PCIe [O].
#[inline(never)]
pub fn thermal_device_info_gp100(params: &mut [u8]) -> NvStatus {
    const DEVICE: VbiosThermalDevice = {
        let mut table = VbiosThermalDevice::EMPTY;
        table.device_mask = 0x1;
        table.entries[0] = VbiosThermalDeviceEntry {
            dev_type: 1,
            param0: 1,
        };
        table
    };
    thermal_device_info_with_vbios(Some(&DEVICE), params)
}

/// Maximum number of thermal device entries in `NV2080_CTRL_BOARDOBJGRP_E32`.
pub const MAX_VBIOS_THERMAL_DEVICES: usize = 32;

/// One decoded VBIOS Thermal Device Table entry (`BIT 'P'` v2 slot `0x14`) used by
/// `0x20808536` (`NV2080_CTRL_CMD_THERMAL_DEVICE_GET_INFO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosThermalDeviceEntry {
    pub dev_type: u8,
    /// Subclass payload byte at entry offset `+0x05` in `NV2080_CTRL_THERMAL_DEVICE_INFO`
    /// (`gpu_sci` flags for `0x01`, `i2c_dev_idx` for I2C classes `0x02`/`0x09`..`0x0e`,
    /// `gpc_idx` for `0x10`/`0x12`).
    pub param0: u8,
}

impl VbiosThermalDeviceEntry {
    pub const ZERO: Self = Self {
        dev_type: 0,
        param0: 0,
    };
}

/// Decoded VBIOS Thermal Device Table (`BIT 'P'` v2 slot `0x14` -> `_nv060094rm` / `_nv000264rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosThermalDevice {
    pub device_mask: u32,
    pub entries: [VbiosThermalDeviceEntry; MAX_VBIOS_THERMAL_DEVICES],
}

impl VbiosThermalDevice {
    pub const EMPTY: Self = Self {
        device_mask: 0,
        entries: [VbiosThermalDeviceEntry::ZERO; MAX_VBIOS_THERMAL_DEVICES],
    };
}

/// Resets a `VbiosThermalDevice` record to empty field-by-field without emitting `memcpy`/`memset`.
#[inline(never)]
pub fn reset_vbios_thermal_device(out: &mut VbiosThermalDevice) {
    out.device_mask = 0;
    for e in &mut out.entries {
        e.dev_type = 0;
        e.param0 = 0;
    }
}

/// Copies a `VbiosThermalDevice` record field-by-field without emitting `memcpy`/`memset`.
#[inline(never)]
pub fn copy_vbios_thermal_device(dst: &mut VbiosThermalDevice, src: &VbiosThermalDevice) {
    dst.device_mask = src.device_mask;
    for (d, s) in dst.entries.iter_mut().zip(src.entries.iter()) {
        d.dev_type = s.dev_type;
        d.param0 = s.param0;
    }
}

/// Maps a VBIOS Thermal Device Table 1.0 `class` byte (1-based index into `.rodata+0x4c4bd40`)
/// to `NV2080_CTRL_THERMAL_THERM_DEVICE_CLASS_*` (`0` = invalid/skip).
fn map_vbios_thermal_device_v10_class(vbios_class: u8) -> u8 {
    match vbios_class {
        0x01 => 0x01, // GPU -> GPU_SCI
        0x02 => 0x02, // I2C_MAX6649
        0x03 => 0x03, // GPU_GPC_COMBINED
        0x04 => 0x04, // ADM1032
        0x05 => 0x05, // ADT7461
        0x20 => 0x06,
        0x21 => 0x07,
        0x40 => 0x08,
        0x41 => 0x09, // I2C_TMP411
        0x42 => 0x0a,
        0x43 => 0x0b,
        0x44 => 0x0c,
        0x45 => 0x0d,
        0x46 => 0x0e,
        0x60 => 0x0f,
        0x70 => 0x10, // GPU_GPC_SCI
        0x71 => 0x11, // HBM2_COMBINED / HBM2_SITE
        0x72 => 0x12,
        0x73 => 0x13,
        _ => 0,
    }
}

/// Decodes the VBIOS Thermal Device Table 1.0 from PROM (`BIT 'P'` v2 slot `0x14`) into `out`.
///
/// Matches stock 580.178.04 (`_nv060094rm` / `_nv000264rm` / `_nv013051rm` / `_nv059431rm`):
/// returns `true` when `BIT 'P'` v2 reaches slot `0x14` and either `slot 0x14 == 0` (empty table,
/// `_nv000264rm` returns `0x56` treated as empty `device_mask = 0` by `_nv059436rm`) or a valid
/// v1.0 table is decoded; returns `false` on missing `'P'` token, unsupported table versions
/// (such as v2.0), invalid headers, or out-of-window pointers so callers keep fallback behavior.
#[inline(never)]
pub fn read_prom_vbios_thermal_device_into(
    mut rd32: impl FnMut(u64) -> u32,
    out: &mut VbiosThermalDevice,
) -> bool {
    let Ok(mut image) = open_prom_vbios_image(|addr| Some(rd32(addr)), false) else {
        reset_vbios_thermal_device(out);
        return false;
    };
    match read_prom_vbios_thermal_device_from_image(&mut image, out) {
        Ok(ok) => ok,
        Err(_) => {
            reset_vbios_thermal_device(out);
            false
        }
    }
}

pub(crate) fn read_prom_vbios_thermal_device_from_image<R>(
    image: &mut VbiosImage<R>,
    out: &mut VbiosThermalDevice,
) -> Result<bool, VbiosError>
where
    R: FnMut(u32) -> Option<u32>,
{
    let rule = TableRule {
        sizes: |v| (v & 0xf0 == 0x10).then_some((4, 0)),
        max_count: MAX_VBIOS_THERMAL_DEVICES as u8,
    };
    let Some(table) = image.perf_table(0x14, &rule)? else {
        reset_vbios_thermal_device(out);
        return Ok(true);
    };
    let ptr = table.at;
    // The stock thermal-device reader treats strides below three as three-byte rows.
    let header_size = u32::from(table.header_size);
    let raw_entry_size = u32::from(table.entry_size);
    let entry_count = u32::from(table.count);
    let entry_stride = raw_entry_size.max(3);
    if ptr
        .checked_add(header_size)
        .and_then(|v| v.checked_add(entry_count.checked_mul(entry_stride)?))
        .is_none_or(|end| end > PROM_BYTES)
    {
        return Err(VbiosError::Bounds);
    }

    reset_vbios_thermal_device(out);
    for idx in 0..entry_count {
        let eoff = ptr
            .checked_add(header_size)
            .and_then(|v| v.checked_add(idx.checked_mul(entry_stride)?))
            .ok_or(VbiosError::Bounds)?;
        let vbios_class = image.u8(eoff)?;
        let rm_class = map_vbios_thermal_device_v10_class(vbios_class);
        if rm_class == 0 {
            continue;
        }
        // Reject classes refused with 0x40 in `_nv013051rm` / `_nv059431rm` (`0x06..0x08`, `0x0a`, `0x0f`).
        let param0 = match rm_class {
            0x01 => {
                // `_nv013051rm` reads bit 0 of param0 (`flags`) when `entry_size > 3` into
                // `GPU_SCI+0xe8` (`+0x05` in `0x20808536`). With `entry_size == 3` (Tesla P4
                // `01 00 00`), stock `580.178.04` reports `0x01` at `+0x05` (matching GV100).
                if raw_entry_size > 3 {
                    image.u8(eoff + 1)? & 1
                } else {
                    1
                }
            }
            0x02 | 0x09 | 0x0b..=0x0e | 0x10 | 0x12 => image.u8(eoff + 1)?,
            0x03 | 0x04 | 0x05 | 0x11 | 0x13 => 0,
            _ => return Err(VbiosError::Version),
        };
        out.device_mask |= 1u32 << idx;
        out.entries[idx as usize] = VbiosThermalDeviceEntry {
            dev_type: rm_class,
            param0,
        };
    }
    Ok(true)
}

/// Maximum number of thermal channel entries in `NV2080_CTRL_BOARDOBJGRP_E32`.
pub const MAX_VBIOS_THERMAL_CHANNELS: usize = 32;

/// One decoded VBIOS Thermal Channel Table entry (`BIT 'P'` slots `0x48` and `0x4c`) used by
/// `0x2080853a` and `0x2080853b`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosThermalChannelEntry {
    pub ch_type: u8,
    pub rel_loc: u8,
    pub tgt_gpu: u8,
    pub flags: u8,
    pub therm_dev_idx: u8,
    pub therm_dev_prov_idx: u8,
    /// `0x24(%ch)` -> `info + 0x10` (`1` when present in `BIT 'P'` slot `0x4c`, `_nv000261rm`).
    pub scaling_supported: u8,
    /// Signed FXP8.8 channel scaling (`0x26(%ch)` -> `info + 0x14`, `0x100` default).
    pub scaling: i16,
    pub min_temp_fxp: i32,
    pub max_temp_fxp: i32,
    pub offset_hw_fxp: i32,
    pub offset_sw_fxp: i32,
}

impl VbiosThermalChannelEntry {
    pub const ZERO: Self = Self {
        ch_type: 0,
        rel_loc: 0,
        tgt_gpu: 0,
        flags: 0,
        therm_dev_idx: 0,
        therm_dev_prov_idx: 0,
        scaling_supported: 0,
        scaling: 0,
        min_temp_fxp: 0,
        max_temp_fxp: 0,
        offset_hw_fxp: 0,
        offset_sw_fxp: 0,
    };
}

/// Decoded VBIOS Thermal Channel Table (`BIT 'P'` v2 slot `0x48` -> `_nv060093rm` / `_nv000263rm`
/// and slot `0x4c` -> `_nv060092rm` / `_nv000261rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosThermalChannel {
    pub channel_mask: u32,
    pub pri_ch_idx: [u8; 5],
    pub entries: [VbiosThermalChannelEntry; MAX_VBIOS_THERMAL_CHANNELS],
}

impl VbiosThermalChannel {
    pub const EMPTY: Self = Self {
        channel_mask: 0,
        pri_ch_idx: [0xff; 5],
        entries: [VbiosThermalChannelEntry::ZERO; MAX_VBIOS_THERMAL_CHANNELS],
    };
}

/// Resets a `VbiosThermalChannel` record to empty field-by-field without emitting `memcpy`/`memset`.
#[inline(never)]
pub fn reset_vbios_thermal_channel(out: &mut VbiosThermalChannel) {
    out.channel_mask = 0;
    crate::le::idx::copy(&mut out.pri_ch_idx, &[0xff; 5]);
    for e in &mut out.entries {
        e.ch_type = 0;
        e.rel_loc = 0;
        e.tgt_gpu = 0;
        e.flags = 0;
        e.therm_dev_idx = 0;
        e.therm_dev_prov_idx = 0;
        e.scaling_supported = 0;
        e.scaling = 0;
        e.min_temp_fxp = 0;
        e.max_temp_fxp = 0;
        e.offset_hw_fxp = 0;
        e.offset_sw_fxp = 0;
    }
}

/// Copies a `VbiosThermalChannel` record field-by-field without emitting `memcpy`/`memset`.
#[inline(never)]
pub fn copy_vbios_thermal_channel(dst: &mut VbiosThermalChannel, src: &VbiosThermalChannel) {
    dst.channel_mask = src.channel_mask;
    crate::le::idx::copy(&mut dst.pri_ch_idx, &src.pri_ch_idx);
    for (d, s) in dst.entries.iter_mut().zip(src.entries.iter()) {
        d.ch_type = s.ch_type;
        d.rel_loc = s.rel_loc;
        d.tgt_gpu = s.tgt_gpu;
        d.flags = s.flags;
        d.therm_dev_idx = s.therm_dev_idx;
        d.therm_dev_prov_idx = s.therm_dev_prov_idx;
        d.scaling_supported = s.scaling_supported;
        d.scaling = s.scaling;
        d.min_temp_fxp = s.min_temp_fxp;
        d.max_temp_fxp = s.max_temp_fxp;
        d.offset_hw_fxp = s.offset_hw_fxp;
        d.offset_sw_fxp = s.offset_sw_fxp;
    }
}

/// Applies `_nv016161rm` (`0xa779c2..0xa77a25`) channel FXP8.8 scaling (`i32::wrapping_mul`
/// matching 32-bit `imul`) and HW offset to raw provider min/max bounds (`SFXP24.8`).
#[inline]
fn apply_channel_hw_scaling(raw: i32, scaling: i16, offset_hw: i16) -> i32 {
    let prod = raw.wrapping_mul(i32::from(scaling));
    let mut scaled = prod >> 8;
    if (prod & 0x80) != 0 {
        scaled += if prod < 0 { -1 } else { 1 };
    }
    scaled.saturating_add(i32::from(offset_hw))
}

/// Returns `true` when `entry` targets the local GPU (`tgt_gpu == 0`) and resolves to an active
/// GPU die thermal device (`dev_type` in `0x01 | 0x03 | 0x10 | 0x12`). Shared between `0x2080853a`
/// (`GET_INFO` SW-offset resolution) and `0x2080853b` (`GET_STATUS` channel eligibility).
#[inline]
fn is_local_gpu_die_channel(
    entry: &VbiosThermalChannelEntry,
    vbios_device: Option<&VbiosThermalDevice>,
) -> bool {
    if entry.tgt_gpu != 0 {
        return false;
    }
    let Some(vd) = vbios_device else {
        return false;
    };
    let dev_idx = usize::from(entry.therm_dev_idx);
    dev_idx < MAX_VBIOS_THERMAL_DEVICES
        && (vd.device_mask & (1u32 << dev_idx)) != 0
        && matches!(vd.entries[dev_idx].dev_type, 0x01 | 0x03 | 0x10 | 0x12)
}

#[inline]
fn resolve_channel_offset_sw_fxp(
    entry: &VbiosThermalChannelEntry,
    vbios_device: Option<&VbiosThermalDevice>,
    thermal_event_regs: Option<&ThermalEventRegs>,
) -> Option<i32> {
    if !is_local_gpu_die_channel(entry, vbios_device) {
        return None;
    }
    match entry.therm_dev_prov_idx {
        0 => Some(entry.offset_sw_fxp),
        1 | 9 => {
            thermal_event_regs.and_then(|regs| regs.channel_offset_sw_fxp(entry.therm_dev_prov_idx))
        }
        _ => None,
    }
}

/// Decodes the VBIOS Thermal Channel Table 1.0 (`BIT 'P'` v2 slot `0x48` -> `_nv060093rm` /
/// `_nv000263rm`) and optional Thermal Channel Adjustment Table 1.0 (`BIT 'P'` v2 slot `0x4c` ->
/// `_nv060092rm` / `_nv000261rm`) from PROM into `out`.
///
/// Matches stock `_nv059427rm`: returns `true` when `BIT 'P'` v2 exists and either
/// `slot 0x48 == 0` (empty channel table) or a valid v1.0 table (with optional slot `0x4c`
/// adjustments; absent/`0` slot `0x4c` is non-fatal `NV_ERR_NOT_SUPPORTED`) is decoded; returns
/// `false` on unreadable/unsupported PROM layouts so callers keep fallback behavior.
#[inline(never)]
pub fn read_prom_vbios_thermal_channel_into(
    mut rd32: impl FnMut(u64) -> u32,
    out: &mut VbiosThermalChannel,
) -> bool {
    let Ok(mut image) = open_prom_vbios_image(|addr| Some(rd32(addr)), false) else {
        reset_vbios_thermal_channel(out);
        return false;
    };
    match read_prom_vbios_thermal_channel_from_image(&mut image, out) {
        Ok(ok) => ok,
        Err(_) => {
            reset_vbios_thermal_channel(out);
            false
        }
    }
}

fn read_prom_vbios_thermal_channel_from_image<R>(
    image: &mut VbiosImage<R>,
    out: &mut VbiosThermalChannel,
) -> Result<bool, VbiosError>
where
    R: FnMut(u32) -> Option<u32>,
{
    const THERMAL_CHANNEL_TOKEN_SLOT: u32 = 0x48;
    const THERMAL_CHANNEL_ADJ_TOKEN_SLOT: u32 = 0x4c;
    let rule = TableRule {
        sizes: |version| (version & 0xf0 == 0x10).then_some((9, 5)),
        max_count: MAX_VBIOS_THERMAL_CHANNELS as u8,
    };
    let Some(table) = image.perf_table(THERMAL_CHANNEL_TOKEN_SLOT, &rule)? else {
        reset_vbios_thermal_channel(out);
        return Ok(true);
    };
    let ptr = table.at;
    let raw_cnt = usize::from(table.count);
    let adj_rule = TableRule {
        sizes: |version| (version & 0xf0 == 0x10).then_some((4, 0)),
        max_count: u8::MAX,
    };
    let adj_table = match image.perf_table(THERMAL_CHANNEL_ADJ_TOKEN_SLOT, &adj_rule) {
        Ok(table) => table,
        Err(VbiosError::Absent) => None,
        Err(error) => return Err(error),
    };
    if adj_table.is_some_and(|adj| adj.count > 0 && adj.entry_size < 5) {
        return Err(VbiosError::Bounds);
    }

    reset_vbios_thermal_channel(out);
    for (k, dst) in out.pri_ch_idx.iter_mut().enumerate() {
        *dst = image.u8(ptr + 4 + k as u32)?;
    }

    for idx in 0..raw_cnt {
        let ep = table.entry(idx as u8).ok_or(VbiosError::Bounds)?;
        let class_id = image.u8(ep)?;
        if class_id != 1 {
            continue;
        }
        let dev_idx = image.u8(ep + 1)?;
        let dev_prov_idx = image.u8(ep + 2)?;
        let rel_byte = image.u8(ep + 3)?;
        let flags = image.u8(ep + 4)?;
        let rel_loc = rel_byte & 0x0f;
        let tgt_gpu = (rel_byte >> 4) & 0x01;
        // Matches `_nv000263rm` `0x2a4a24..0x2a4a44`: relLoc <= 4 and bit 7 must be clear.
        if rel_loc > 4 || (rel_byte & 0x80) != 0 {
            return Err(VbiosError::Version);
        }

        // Provider min/max bounds (`_nv016161rm`); `offset_sw_fxp` comes from BAR0
        // (`0x2_04a0` / `0x2_06f8`, `_nv058977rm`) rather than VBIOS.
        let (min_temp_fxp, max_temp_fxp) = raw_provider_temp_bounds(dev_prov_idx);

        out.channel_mask |= 1u32 << idx;
        let e = &mut out.entries[idx];
        e.ch_type = 1;
        e.rel_loc = rel_loc;
        e.tgt_gpu = tgt_gpu;
        e.flags = flags;
        e.therm_dev_idx = dev_idx;
        e.therm_dev_prov_idx = dev_prov_idx;
        e.scaling_supported = 0;
        e.scaling = 0x100;
        e.min_temp_fxp = min_temp_fxp;
        e.max_temp_fxp = max_temp_fxp;
        e.offset_hw_fxp = 0;
        e.offset_sw_fxp = 0;
    }

    // Apply Thermal Channel Adjustment Table v1.0 (`BIT 'P'` v2 slot `0x4c` -> `_nv000261rm`)
    // when present; absent/zero slot returns `NV_ERR_NOT_SUPPORTED` which `_nv059427rm` accepts.
    if let Some(adj) = adj_table {
        let adj_cnt = usize::from(adj.count);
        for i in 0..adj_cnt {
            let ep = adj.entry(i as u8).ok_or(VbiosError::Bounds)?;
            let ch_idx = usize::from(image.u8(ep)?);
            if ch_idx >= MAX_VBIOS_THERMAL_CHANNELS || (out.channel_mask & (1u32 << ch_idx)) == 0 {
                continue;
            }
            let scaling = image.u16(ep + 1)? as i16;
            let offset_hw = image.u16(ep + 3)? as i16;
            let e = &mut out.entries[ch_idx];
            let (raw_min, raw_max) = raw_provider_temp_bounds(e.therm_dev_prov_idx);
            e.scaling_supported = 1;
            e.scaling = scaling;
            e.offset_hw_fxp = i32::from(offset_hw);
            e.min_temp_fxp = apply_channel_hw_scaling(raw_min, scaling, offset_hw);
            e.max_temp_fxp = apply_channel_hw_scaling(raw_max, scaling, offset_hw);
        }
    }

    for dst in &mut out.pri_ch_idx {
        let idx = usize::from(*dst);
        if idx >= raw_cnt || (out.channel_mask & (1u32 << idx)) == 0 {
            *dst = 0xff;
        }
    }
    Ok(true)
}

/// Provider raw min/max FXP bounds (`_nv016161rm`) before any `0x4c` adjustment scaling.
const fn raw_provider_temp_bounds(dev_prov_idx: u8) -> (i32, i32) {
    if dev_prov_idx == 0 {
        (-40 << 8, 135 << 8)
    } else {
        (-256 << 8, 0xfff8)
    }
}

/// 0x20808536 `_nv058643rm` (`NV2080_CTRL_CMD_THERMAL_DEVICE_GET_INFO`, 1812 bytes) served from
/// a decoded VBIOS Thermal Device Table when available, else [`thermal_device_info`].
#[inline(never)]
pub fn thermal_device_info_with_vbios(
    vbios: Option<&VbiosThermalDevice>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 1812 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(vbios) = vbios else {
        return thermal_device_info(params);
    };
    zero_slice(params);
    put(params, 0x000, 0x1);
    put(params, 0x004, vbios.device_mask);
    for (idx, entry) in vbios.entries.iter().enumerate() {
        if (vbios.device_mask & (1u32 << idx)) == 0 {
            continue;
        }
        let base = 0x014 + idx * 0x038;
        params[base] = entry.dev_type;
        params[base + 5] = entry.param0;
    }
    status::OK
}

/// 0x2080853a `_nv058638rm` (`NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_INFO`, 1456 bytes).
#[inline(never)]
pub fn thermal_channel_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 1456 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    // Expose channels 0 (GPU_AVG), 1 (GPU_MAX), and 28 (0x1c = Memory HBM2).
    const WORDS: [(usize, u32); 26] = [
        (0x000, 0x1),
        (0x004, 0x1000_0003), // channels 0, 1, 28
        (0x024, 0x1cff_0100), // priChIdx: GPU_AVG=0, GPU_MAX=1, BOARD=0xff, MEMORY=28
        (0x028, 0xff),
        // Channel 0 (GPU_AVG)
        (0x030, 0x1),
        (0x034, 0x1),
        (0x038, 0xffff_d800),
        (0x03c, 0x9600),
        (0x040, 0x1),
        (0x044, 0x100),
        (0x050, 0x00c1_0000),
        (0x054, 0x500),
        // Channel 1 (GPU_MAX)
        (0x05c, 0x101),
        (0x060, 0x1),
        (0x064, 0xffff_d800),
        (0x068, 0x9600),
        (0x06c, 0x1),
        (0x070, 0x100),
        (0x07c, 0x1_0000),
        (0x080, 0x600),
        // Channel 28 (0x1c = MEMORY HBM2)
        (0x500, 0x0001_0301),
        (0x504, 0x1),
        (0x50c, 0x7f00),
        (0x514, 0x100),
        (0x520, 0x00c0_0000),
        (0x524, 0xf),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080853a (`NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_INFO`, 1456 bytes) driven by the decoded
/// VBIOS Thermal Channel Table, optional Thermal Device Table, and optional live
/// `ThermalEventRegs` BAR0 offset registers.
#[inline(never)]
pub fn thermal_channel_info_with_tables(
    vbios_channel: Option<&VbiosThermalChannel>,
    vbios_device: Option<&VbiosThermalDevice>,
    thermal_event_regs: Option<&ThermalEventRegs>,
    params: &mut [u8],
) -> NvStatus {
    let Some(vc) = vbios_channel else {
        return thermal_channel_info(params);
    };
    if params.len() < 1456 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    put(params, 0x000, 0x1);
    put(params, 0x004, vc.channel_mask);
    put(params, 0x024, crate::le::idx::u32(&vc.pri_ch_idx, 0));
    put(params, 0x028, u32::from(vc.pri_ch_idx[4]));
    for ch in 0..MAX_VBIOS_THERMAL_CHANNELS {
        if (vc.channel_mask & (1u32 << ch)) == 0 {
            continue;
        }
        let base = 0x030 + ch * 0x2c;
        if base + 0x28 > params.len() {
            break;
        }
        let e = &vc.entries[ch];
        put(
            params,
            base,
            0x1 | (u32::from(e.rel_loc) << 8) | (u32::from(e.tgt_gpu) << 16),
        );
        put(params, base + 0x04, u32::from(e.ch_type));
        put(params, base + 0x08, e.min_temp_fxp as u32);
        put(params, base + 0x0c, e.max_temp_fxp as u32);
        put(params, base + 0x10, u32::from(e.scaling_supported));
        put(params, base + 0x14, i32::from(e.scaling) as u32);
        put(params, base + 0x18, e.offset_hw_fxp as u32);
        put(
            params,
            base + 0x1c,
            resolve_channel_offset_sw_fxp(e, vbios_device, thermal_event_regs)
                .unwrap_or(e.offset_sw_fxp) as u32,
        );
        put(params, base + 0x20, u32::from(e.flags) << 16);
        put(
            params,
            base + 0x24,
            u32::from(e.therm_dev_idx) | (u32::from(e.therm_dev_prov_idx) << 8),
        );
    }
    status::OK
}

fn with_gpu_vbios_thermal_channel<R>(
    gpu: &crate::rmapi::gpu::GpuFacts,
    f: impl FnOnce(Option<&VbiosThermalChannel>) -> R,
) -> R {
    match gpu.vbios_thermal_channel {
        Some(handle) => handle.with_table(|vc| {
            // A configured handle whose live slot was retired or republished must fail closed
            // rather than falling back to the unfiltered static GV100 table.
            f(Some(vc.unwrap_or(&VbiosThermalChannel::EMPTY)))
        }),
        None => f(None),
    }
}

/// 0x2080853a for an attached GPU, supplying both decoded VBIOS channel/adjustment tables and
/// live BAR0 `0x204a0`/`0x206f8` `offsetSw` when captured.
#[inline(never)]
pub fn thermal_channel_info_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    with_gpu_vbios_thermal_channel(gpu, |vc| {
        thermal_channel_info_with_tables(
            vc,
            gpu.vbios_thermal_device,
            gpu.thermal_event_regs.as_ref(),
            params,
        )
    })
}

/// 0x2080853c `_nv058637rm` -> `_nv059424rm` -> `_nv017919rm`
/// (`NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_CONTROL`, 424 bytes) driven by the decoded VBIOS Thermal
/// Channel Table.
///
/// `_nv017919rm` writes `super.type = 0x01` (`params[0]`) before importing the E255 `objMask`
/// (`params[4..36]`, with word 7 masked by `0x7fff_ffff` in `_nv018047rm`) and verifying it is a
/// subset of the group mask (`_nv018067rm` -> `NV_ERR_INVALID_DATA` `0x25` on any out-of-group
/// bit). For each selected channel `ch`, `_nv016170rm` indexes `0x28 + ch * 12` and dispatches
/// `_nv058875rm` -> `_nv058876rm` -> `_nv018077rm` (`type = 0x01`, `DEVICE`) and `_nv016164rm`
/// (`bIsTempSimEnabled = 0` at `+1`); unselected entries and padding bytes stay untouched.
#[inline(never)]
pub fn thermal_channel_control_with_table(
    vbios_channel: Option<&VbiosThermalChannel>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 424 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(vc) = vbios_channel else {
        return status::INVALID_STATE;
    };
    params[0] = 0x01;
    let w0 = crate::le::idx::u32(params, 4);
    let mut upper_set = (crate::le::idx::u32(params, 32) & 0x7fff_ffff) != 0;
    let mut off = 8usize;
    while off < 32 {
        if crate::le::idx::u32(params, off) != 0 {
            upper_set = true;
        }
        off += 4;
    }
    if upper_set || (w0 & !vc.channel_mask) != 0 {
        return status::INVALID_DATA;
    }
    for ch in 0..MAX_VBIOS_THERMAL_CHANNELS {
        if (w0 & (1u32 << ch)) != 0 {
            let base = 0x28 + ch * 12;
            params[base] = 0x01;
            params[base + 1] = 0x00;
        }
    }
    status::OK
}

/// 0x2080853c for an attached GPU backed by `GpuFacts::vbios_thermal_channel`.
///
/// A retired `VbiosTableRef::Live` handle (`with_table` yields `None`) fails closed with
/// `INVALID_STATE` (`0x40`) untouched rather than synthesising an empty channel group.
#[inline(never)]
pub fn thermal_channel_control_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    match gpu.vbios_thermal_channel {
        Some(handle) => handle.with_table(|vc| thermal_channel_control_with_table(vc, params)),
        None => thermal_channel_control_with_table(None, params),
    }
}

/// 0x2080853a on GP100 (Tesla P100): the GPU_AVG and GPU_MAX channels of the GV100 answer
/// without its memory channel. Stock 580.178.04 shows "Memory Current Temp" N/A on a Tesla
/// P100, whose VBIOS thermal channel table names no memory channel (header byte 7 = 0xff)
/// [O]. This driver has no memory temperature source on GP100 either: the channel status
/// copies the GPU temperature into every channel, so a memory channel would show the GPU
/// temperature as "Memory Current Temp".
///
/// Both channels belong to the one device of [`thermal_device_info_gp100`], by its providers 0 and 1, with the
/// limits of [`raw_provider_temp_bounds`]. The offset of GPU_MAX is the live register of provider 1, or 0 when it
/// was not read. All words are those of the stock answer [O].
#[inline(never)]
pub fn thermal_channel_info_gp100(regs: Option<&ThermalEventRegs>, params: &mut [u8]) -> NvStatus {
    let rc = thermal_channel_info(params);
    if rc != status::OK {
        return rc;
    }
    put(params, 0x004, 0x0000_0003); // channels 0, 1
    put(params, 0x024, 0xffff_0100); // priChIdx: GPU_AVG=0, GPU_MAX=1, BOARD/MEMORY=0xff
    let offset = |provider| regs.and_then(|regs| regs.channel_offset_sw_fxp(provider));
    for (base, provider) in [(0x030, 0), (0x05c, 1)] {
        let (min, max) = raw_provider_temp_bounds(provider);
        put(params, base + 0x08, min as u32);
        put(params, base + 0x0c, max as u32);
        put(params, base + 0x1c, offset(provider).unwrap_or(0) as u32);
        put(params, base + 0x24, u32::from(provider) << 8);
    }
    for offset in (0x500..0x528).step_by(4) {
        put(params, offset, 0);
    }
    status::OK
}

/// The `0x20808542` event mask of a Maxwell, Pascal, or GV100 board (`chip` as for
/// [`read_prom_max_clocks`]) from `NV_THERM_USE_A` (0x20798), which the VBIOS devinit scripts set.
/// Matches stock 580.178.04 (`_nv058650rm`, `_nv016236rm`, `_nv059319rm`, `_nv059382rm`,
/// `_nv059384rm`, HAL init `_nv058844rm`..`_nv058847rm`, event mappers `_nv059346rm`..`_nv059348rm`,
/// and PMU feature flag `pPmu+0x99f` set only in `_nv052499rm`):
/// - GM107/GM108 (`0x110`): `use_a & 0x1ff` (`pPmu+0x99f = 1` clears bit 9).
/// - GM200/GM204/GM206 (`0x120`): `use_a & 0x3ff` (`pPmu+0x99f = 0` keeps bit 9).
/// - GP100..GP108 (`0x130`): `hw = (use_a & 0x7fff) | 0x1800` mapped via `0..=2 -> 0..=2`,
///   `3..=14 -> 10..=21`, plus unconditional bit 22 (`0x16 -> 0x11`).
/// - GV100 (`[0x140, 0]`): same mapping plus unconditional bit 23 (`0x17 -> 0x13`).
///
/// Returns `None` for other chips (without reading BAR0) and for a failed or PRI-fault
/// (`0xbad.....`) register read.
#[inline(never)]
pub fn pre_gsp_thermal_events(chip: [u32; 2], rd32: impl Fn(u64) -> Option<u32>) -> Option<u32> {
    let [arch, implementation] = chip;
    let is_supported = matches!(
        (arch, implementation),
        (0x110, 7 | 8) | (0x120, 0 | 4 | 6) | (0x130, 0 | 2 | 4 | 6 | 7 | 8) | (0x140, 0)
    );
    if !is_supported {
        return None;
    }
    let use_a =
        rd32(EVENT_USE).filter(|&value| !crate::gpu::bar0_poll::is_pri_fault_word(value))?;
    let mask = match arch {
        0x110 => use_a & 0x1ff,
        0x120 => use_a & 0x3ff,
        0x130 | 0x140 => {
            let hw = (use_a & 0x7fff) | 0x1800;
            let extra = if arch == 0x140 {
                (1 << 22) | (1 << 23)
            } else {
                1 << 22
            };
            (hw & 0x7) | (((hw >> 3) & 0x0fff) << 10) | extra
        }
        _ => return None,
    };
    Some(mask)
}

/// Fallback `0x20808542` event mask for Pascal when `NV_THERM_USE_A` was not read: the answer of
/// stock 580.178.04 on both Tesla P100 PCIe and Tesla P4 (`NV_THERM_USE_A = 0x186e`) [O].
pub const PASCAL_THERMAL_EVENTS: u32 = 0x004c_3406;

/// 0x20808542 `_nv058650rm` (504 bytes): the mask of the supported thermal events. `events` is
/// [`pre_gsp_thermal_events`] or [`PASCAL_THERMAL_EVENTS`]; without it the GV100 mask. No event
/// record is filled: stock divergence SD-188.
#[inline(never)]
pub fn thermal_event_stats(events: Option<u32>, params: &mut [u8]) -> NvStatus {
    if params.len() < 504 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    put(params, 0, events.unwrap_or(0x00cc_3404));
    status::OK
}

const THERM_CLK_TIMING_0: u64 = 0x2_0128;
const THERM_CLK_SLOWDOWN_0_BASE: u64 = 0x2_0160;
const THERM_CLK_SLOWDOWN_2_BASE: u64 = 0x2_0180;
const THERM_EVENT_BASE: u64 = 0x2_0700;
const THERM_EVENT_TRIGGER: u64 = 0x2_0780;

/// Maps `NV2080_CTRL_CLK_DOMAIN_*` to `NV_THERM_CLK_*` index (`_nv059066rm` + `_nv059450rm`).
fn therm_slowdown_clk_index(clocks_1x: bool, clk_domain: u32) -> Option<u32> {
    match (clocks_1x, clk_domain) {
        (false, 0 | 0x1000) | (true, 0 | 0x0001) => Some(0),
        (false, 0x8000) | (true, 0x0004) => Some(1),
        (_, 0x2000) => Some(3),
        _ => None,
    }
}

/// Architectures routed to the legacy non-GSP `0x20808545` slowdown handler (`GM10x..GV100`).
#[inline]
pub const fn therm_slowdown_factor_supported_arch(arch: u32) -> bool {
    matches!(arch, 0x110 | 0x120 | 0x130 | 0x140)
}

/// Reads active `NV_THERM` slowdown factor (`_nv059066rm`, `_nv059330rm`/`_nv059331rm`).
/// Returns `Err(None)` on any PRI fault so callers consistently fall back to idle factor `0`.
fn read_therm_slowdown_factor(
    arch: u32,
    clk_idx: u32,
    rd32: &mut dyn FnMut(u64) -> Option<u32>,
) -> Result<u32, Option<NvStatus>> {
    let mut rd = |off: u64| {
        rd32(off)
            .filter(|&w| !crate::gpu::bar0_poll::is_pri_fault_word(w))
            .ok_or(None)
    };
    let cfg = rd(THERM_CLK_TIMING_0)?;
    let idx = u64::from(clk_idx);
    let mut factor = if (cfg & 0x4) == 0 {
        rd(THERM_CLK_SLOWDOWN_2_BASE + 4 * idx)? & 0x3f
    } else {
        0
    };
    if (cfg & 0x1) == 0 {
        let mut active = rd(THERM_EVENT_TRIGGER)? & rd(EVENT_USE)?;
        if arch == 0x110 {
            active &= !0x200; // GM10x pPmu+0x99f (_nv052499rm)
        }
        if active != 0 {
            let sd0 = rd(THERM_CLK_SLOWDOWN_0_BASE + 4 * idx)?;
            if (sd0 & 0x80) != 0 {
                factor = factor.max(sd0 & 0x3f);
            } else {
                // pTherm+0x384 valid event mask & shift (_nv058844rm.._nv058847rm).
                let (valid_mask, shift) = match arch {
                    0x110 => (0x00f0_03ffu32, 8u32),
                    0x120 => (0x03f0_03ffu32, 8u32),
                    0x130 => (0x03f0_7fffu32, 24u32),
                    0x140 => (0x13f0_7fffu32, 24u32),
                    _ => return Err(Some(status::NOT_SUPPORTED)),
                };
                for evt in 0..32u32 {
                    if (active >> evt) & 1 == 0 {
                        continue;
                    }
                    if (valid_mask >> evt) & 1 == 0 {
                        return Err(Some(status::INVALID_INDEX));
                    }
                    let w = rd(THERM_EVENT_BASE + 4 * u64::from(evt))?;
                    factor = factor.max((w >> shift) & 0x3f);
                }
            }
        }
    }
    Ok(factor)
}

/// 0x20808545 `_nv058651rm` -> `_nv059066rm` -> `_nv059450rm` / `_nv059081rm`
/// (`NV2080_CTRL_CMD_THERMAL_GET_SLOWDOWN_FACTOR`, 12 bytes) for Maxwell, Pascal, and GV100.
///
/// Reads `NV_THERM` slowdown registers via `rd32` when available (falling back to idle factor `0`,
/// `0x100 / 0x100`, when `rd32` is absent or any register read returns a PRI fault); unmapped
/// domains return `1 / 1`.
#[inline(never)]
pub fn therm_slowdown_factor_with_regs(
    arch: u32,
    rd32: Option<&mut dyn FnMut(u64) -> Option<u32>>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    if !therm_slowdown_factor_supported_arch(arch) {
        return status::NOT_SUPPORTED;
    }
    let Some(clk_idx) = therm_slowdown_clk_index(arch == 0x140, get(params, 0)) else {
        put(params, 4, 1);
        put(params, 8, 1);
        return status::OK;
    };
    let factor = match rd32 {
        Some(rd32) => match read_therm_slowdown_factor(arch, clk_idx, rd32) {
            Ok(f) => f,
            Err(None) => 0,
            Err(Some(rc)) => return rc,
        },
        None => 0,
    };
    let divisor = factor + 2;
    put(params, 4, (0x200 + (divisor >> 1)) / divisor);
    put(params, 8, 1 << 8);
    status::OK
}

/// 0x20808545 (`NV2080_CTRL_CMD_THERMAL_GET_SLOWDOWN_FACTOR`) dispatch wrapper for `GpuFacts`.
/// Issues live `NV_THERM` BAR0 reads on physical GPUs; virtual/simulated GPUs skip BAR0 and report
/// idle factor `0` (`0x100 / 0x100`).
#[inline(never)]
pub fn therm_slowdown_factor_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    mut read_bar0: impl FnMut(u32) -> Result<u32, NvStatus>,
    params: &mut [u8],
) -> NvStatus {
    if gpu.is_physical() {
        let mut rd32 = |off: u64| u32::try_from(off).ok().and_then(|reg| read_bar0(reg).ok());
        therm_slowdown_factor_with_regs(gpu.arch()[0], Some(&mut rd32), params)
    } else {
        therm_slowdown_factor_with_regs(gpu.arch()[0], None, params)
    }
}

/// 0x20802087 `_nv058428rm` -> `_nv014883rm` (`NV2080_CTRL_CMD_PERF_GET_VID_ENG_PERFMON_SAMPLE`,
/// 12 bytes) on a GPU without GSP-RM: engine type, busy percentage, sampling period.
/// stock divergence SD-156: no value before the first sample, and a period of 1 s.
#[inline(never)]
pub fn perf_video_engine_sample(gpu: &crate::rmapi::gpu::GpuFacts, params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    let measured = gpu.gv100_gr_static_info_loaded;
    let (busy, period_us) = match get(params, 0) {
        1 if gpu.maxwell_pascal_chip().is_some() && !gpu.has_nvenc_engine() => (None, 0),
        2 if gpu.maxwell_pascal_chip().is_some() && !gpu.has_nvdec_engine() => (None, 0),
        1 | 2 if !gpu.is_gv100() => {
            // `channel::Table::object_alloc` creates no video engine object on these GPUs, so
            // nothing can use the engines. The period is stock's: 167 ms on a Tesla P100 PCIe [O], as in
            // the tail of `0x2080a097` there.
            (Some(0), if gpu.is_gp100() { 167_000 } else { 166_667 })
        }
        engine @ (1 | 2) => {
            let video = gpu.live_video_util;
            let busy = if engine == 1 {
                video.encoder
            } else {
                video.decoder
            };
            (
                busy.filter(|_| measured),
                crate::gpu::pmu_pmgr::IDLE_SAMPLE_PERIOD_US,
            )
        }
        // NVJPG and NVOFA: stock has no counter for them on these GPUs.
        3 | 4 => (None, 0),
        _ => return status::INVALID_ARGUMENT,
    };
    let Some(busy) = busy else {
        return status::NOT_SUPPORTED;
    };
    put(params, 4, busy);
    put(params, 8, period_us);
    status::OK
}

/// 0x2080a014 `_nv058406rm` (`NV2080_CTRL_CMD_PERF_GET_PERF_DECREASE_INFO`, 12 bytes).
#[inline(never)]
pub fn perf_get_perf_decrease_info_a014(params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    put(params, 4, 0x4);
    status::OK
}

fn thermal_channel_status_inner(
    temp_celsius: i32,
    zero_when_empty: bool,
    eff_mask: impl FnOnce(u32) -> u32,
    offset_sw_for: impl Fn(usize) -> i32,
    params: &mut [u8],
) -> NvStatus {
    let Some(requested) = thermal_channel_status_request(params) else {
        return status::INVALID_PARAM_STRUCT;
    };
    let eff = eff_mask(requested);
    if zero_when_empty && eff == 0 {
        zero_slice(params);
        return status::OK;
    }
    if temp_celsius <= 0 {
        return status::NOT_SUPPORTED;
    }
    let die = NvTemp::from_celsius(temp_celsius).0;
    write_thermal_channel_status(params, eff, |ch| die.saturating_add(offset_sw_for(ch)))
}

fn thermal_channel_status_request(params: &[u8]) -> Option<u32> {
    (params.len() >= crate::gpu::hwmon_telemetry::LEN_THERMAL_CHANNEL_GET_STATUS)
        .then(|| get(params, 4))
}

/// The validated 1832-byte reply fits all 32 slots. Each sample is already signed 24.8.
fn write_thermal_channel_status(
    params: &mut [u8],
    mask: u32,
    sample: impl Fn(usize) -> i32,
) -> NvStatus {
    zero_slice(params);
    put(params, 0, 0x1);
    put(params, 4, mask);
    for ch in 0..32usize {
        if mask & (1 << ch) != 0 {
            let base = 0x28 + ch * 0x38;
            put(params, base, 0x1);
            put(params, base + 4, sample(ch) as u32);
        }
    }
    status::OK
}

/// 0x2080853b `_nv058639rm` (`NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_STATUS`, 1832 bytes).
#[inline(never)]
pub fn thermal_channel_status(temp_celsius: i32, params: &mut [u8]) -> NvStatus {
    thermal_channel_status_inner(temp_celsius, false, |req_mask| req_mask, |_| 0, params)
}

/// Filters `vc.channel_mask` against `vbios_device` and `thermal_event_regs` so channels bound to
/// unresolved/non-die devices (e.g. unsampled I2C or HBM2 sensors), non-local target GPUs,
/// unsupported providers, or faulted live SW-offset registers are reported unavailable instead of
/// publishing an unadjusted or fabricated GPU die temperature (SD-152).
fn sampled_thermal_channel_mask(
    vc: &VbiosThermalChannel,
    vbios_device: Option<&VbiosThermalDevice>,
    thermal_event_regs: Option<&ThermalEventRegs>,
) -> u32 {
    // SD-152: Fail closed when device metadata is absent, when a channel targets a non-local GPU
    // or unsupported/unsampled provider, or when its live SW offset register (`0x204a0`/`0x206f8`)
    // failed to read, so non-die or uncalibrated sensors never report fabricated die temperatures.
    let mut sampled = 0u32;
    for ch in 0..MAX_VBIOS_THERMAL_CHANNELS {
        if (vc.channel_mask & (1u32 << ch)) == 0 {
            continue;
        }
        if resolve_channel_offset_sw_fxp(&vc.entries[ch], vbios_device, thermal_event_regs)
            .is_some()
        {
            sampled |= 1u32 << ch;
        }
    }
    sampled
}

/// 0x2080853b (`NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_STATUS`, 1832 bytes) driven by the decoded
/// VBIOS Thermal Channel Table, optional Thermal Device Table, and optional live `ThermalEventRegs`.
#[inline(never)]
pub fn thermal_channel_status_with_tables(
    temp_celsius: i32,
    vbios_channel: Option<&VbiosThermalChannel>,
    vbios_device: Option<&VbiosThermalDevice>,
    thermal_event_regs: Option<&ThermalEventRegs>,
    params: &mut [u8],
) -> NvStatus {
    let Some(vc) = vbios_channel else {
        return thermal_channel_status(temp_celsius, params);
    };
    let allowed = sampled_thermal_channel_mask(vc, vbios_device, thermal_event_regs);
    thermal_channel_status_inner(
        temp_celsius,
        true,
        |req_mask| req_mask & allowed,
        |ch| {
            resolve_channel_offset_sw_fxp(&vc.entries[ch], vbios_device, thermal_event_regs)
                .unwrap_or(0)
        },
        params,
    )
}

/// 0x2080853b on GP100 (Tesla P100): masks requested `objMask` to the two GPU channels (`0x3`)
/// advertised by `thermal_channel_info_gp100` so unsupported bits (such as channel 28 memory)
/// never report a fabricated GPU die temperature.
#[inline(never)]
pub fn thermal_channel_status_gp100(temp_celsius: i32, params: &mut [u8]) -> NvStatus {
    let Some(req_mask) = thermal_channel_status_request(params) else {
        return status::INVALID_PARAM_STRUCT;
    };
    thermal_channel_status_inner(
        temp_celsius,
        req_mask != 0,
        |mask| mask & 0x0000_0003,
        |_| 0,
        params,
    )
}

/// GV100 0x2080853b reports HBM2 on channel 28 and the qualified PCIe hotspot on channel 1.
/// Omit missing readings from the mask so NVML does not report them as measured zeroes.
#[inline(never)]
pub fn thermal_channel_status_gv100(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    const HOTSPOT: usize = 1;
    const MEMORY: usize = 28;
    let Some(requested) = thermal_channel_status_request(params) else {
        return status::INVALID_PARAM_STRUCT;
    };
    let qualified = gpu.is_physical() && is_qualified_pcie_gv100((gpu.pci_device_id >> 16) as u16);
    // stock divergence SD-5059: the worker samples hotspot and HBM2 independently of the die.
    let die = (gpu.temp_celsius > 0).then(|| NvTemp::from_celsius(gpu.temp_celsius));
    let hotspot = if qualified { gpu.gv100_hotspot } else { die };
    let memory = gpu.hbm_celsius.map(|t| NvTemp::from_celsius(i32::from(t)));
    let die_channels = !((1 << HOTSPOT) | (1 << MEMORY));
    let available = (if die.is_some() { die_channels } else { 0 })
        | (u32::from(hotspot.is_some()) << HOTSPOT)
        | (u32::from(memory.is_some()) << MEMORY);
    let mask = requested & available;
    if mask == 0 {
        return status::NOT_SUPPORTED;
    }
    write_thermal_channel_status(params, mask, |ch| {
        match ch {
            HOTSPOT => hotspot,
            MEMORY => memory,
            _ => die,
        }
        .map_or(0, |temp| temp.0)
    })
}

/// 0x2080853b for an attached GPU, supplying decoded VBIOS channel/device tables and live
/// BAR0 `0x204a0`/`0x206f8` `offsetSw` when captured.
#[inline(never)]
pub fn thermal_channel_status_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    with_gpu_vbios_thermal_channel(gpu, |vc| {
        thermal_channel_status_with_tables(
            gpu.temp_celsius,
            vc,
            gpu.vbios_thermal_device,
            gpu.thermal_event_regs.as_ref(),
            params,
        )
    })
}

/// 0x2080a080 `_nv058498rm` (`NV2080_CTRL_CMD_PERF_GET_CURRENT_CLOCKS_THROTTLE_REASONS`,
/// 52 bytes): GV100 supported mask with zero active throttle reasons.
#[inline(never)]
pub fn perf_current_clocks_throttle_reasons(points: Option<u32>, params: &mut [u8]) -> NvStatus {
    if params.len() < 52 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 5] = [
        (0x00, 0xff),
        (0x04, 0x3f),
        (0x08, 0x20),
        (0x0c, 0x3f),
        (0x10, 0x3f),
    ];
    apply_words(params, &WORDS);
    // +0xc: the supported reference points, from the board's VBIOS where it is read
    // ([`read_prom_perf_points`]).
    if let Some(points) = points {
        put(params, 0x0c, points);
    }
    status::OK
}

/// 0x2080a081 `_nv058499rm` (`NV2080_CTRL_CMD_PERF_GET_CLOCKS_THROTTLE_REASONS_COUNTERS`,
/// 1872 bytes): the active reasons (`GpuFacts::clock_reasons`) and, of the times, only that of the
/// power policy (stock divergence SD-136). Stock puts PTIMER in ns at `+0x10` and the time of
/// policy `i` at `+0x68 + 0x38 * i` (`_nv015023rm`, `_nv015037rm`); NVML 580.178.04 gives policy 0's
/// as field 74, which `nvidia-smi` shows as SW Power Capping. Stock's times from `+0x1c` on are
/// not per reason but per reference point, for any cause (`_nv050860rm`): they stay 0.
#[inline(never)]
pub fn perf_clocks_throttle_reasons_counters(
    active: u32,
    power_cap_ns: u64,
    now_ns: u64,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 1872 {
        return status::INVALID_PARAM_STRUCT;
    }
    let req_mask = get(params, 0xc);
    let mask = if req_mask != 0 { req_mask } else { 0x3f };
    zero_slice(params);
    put(params, 0x00, 0xff);
    put(params, 0x04, 0x3f);
    put(params, 0x08, 0x20);
    put(params, 0x0c, mask);
    for (offset, ns) in [(0x10, now_ns), (0x68, power_cap_ns)] {
        put(params, offset, ns as u32);
        put(params, offset + 4, (ns >> 32) as u32);
    }
    put(params, 0x4c, active);
    status::OK
}

/// Wire size of `0x2080a61c` (`_nv058595rm`, `NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_INFO_GET`):
/// 4-byte `policyIdx` header (`u8` at `+0`, 3 padding bytes) + 228-byte (`0xe4`) policy entry.
pub const LEN_PMGR_PWR_POLICY_IDX_INFO_GET: usize = 4 + PWR_POLICY_ENTRY_STRIDE;
const PWR_POLICY_ENTRY_BASE: usize = 0x58;
const PWR_POLICY_ENTRY_STRIDE: usize = 0xe4;
const PWR_POLICY_IDX_MAX: u8 = 0x12;

/// Non-zero words of the GV100-SXM2-32GB `0x2080a618` reply (`Min=150W, Default=300W, Max=300W`),
/// shared by [`pmgr_pwr_policy_info`] and [`pmgr_pwr_policy_idx_info_for_limits`].
const GV100_PWR_POLICY_INFO_WORDS: [(usize, u32); 59] = [
    (0x0000, 0x130),
    (0x0004, 0x8013),
    (0x0008, 0x8001),
    (0x0010, 0x12),
    (0x0028, 0x00ff_ff04),
    (0x002c, 0x14),
    (0x0030, 0x0014_0014),
    (0x0034, 0x32),
    (0x0038, 0x1),
    (0x0044, 0xffff_04ff),
    (0x0048, 0xffff_ff0f),
    (0x004c, 0xffff_ffff),
    (0x0050, 0xffff_ffff),
    (0x0054, 0x00ff_ffff),
    (0x0058, 0x30),
    (0x005c, 0x10b),
    (0x0060, 0x11170),
    (0x0064, 0x4c_4f28),
    (0x0068, 0x4c_4f28),
    (0x006c, 0xffff_ffff),
    (0x0070, 0xffff_ffff),
    (0x0074, 0xffff_ffff),
    (0x0088, 0x00ff_0000),
    (0x008c, 0x0001_0001),
    (0x0090, 0xffff),
    (0x0130, 0x1),
    (0x013c, 0x30),
    (0x0140, 0x703),
    (0x0144, 0x1),
    (0x0148, 0xf_4628),
    (0x014c, 0xf_4628),
    (0x0150, 0xffff_ffff),
    (0x0154, 0xffff_ffff),
    (0x0158, 0xffff_ffff),
    (0x0164, 0x1_0000),
    (0x0214, 0x1),
    (0x03e8, 0x30),
    (0x03ec, 0x3),
    (0x03f0, 0x249f0), // 150,000 mW (Min Power Limit)
    (0x03f4, 0x493e0), // 300,000 mW (Default Power Limit)
    (0x03f8, 0x493e0), // 300,000 mW (Max Power Limit)
    (0x03fc, 0xffff_ffff),
    (0x0400, 0xffff_ffff),
    (0x0404, 0xffff_ffff),
    (0x04c0, 0x1),
    (0x0db4, 0x30),
    (0x0db8, 0x10b),
    (0x0dbc, 0x1),
    (0x0dc0, 0x4c_4f28),
    (0x0dc4, 0x4c_4f28),
    (0x0dc8, 0xffff_ffff),
    (0x0dcc, 0xffff_ffff),
    (0x0dd0, 0xffff_ffff),
    (0x0de4, 0x00ff_0001),
    (0x0de8, 0x0001_0001),
    (0x0dec, 0xffff),
    (0x0e8c, 0x1),
    (0x1cd8, 0x3),
    (0x217c, 0x7fff_ffff),
];

/// 0x2080a618 `_nv058593rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO`, 8620 bytes):
/// GV100-SXM2-32GB power policy info (Min=150W, Default=300W, Max=300W).
#[inline(never)]
pub fn pmgr_pwr_policy_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 8620 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    apply_words(params, &GV100_PWR_POLICY_INFO_WORDS);
    put(params, 0x1ce0, 0x1000_0000);
    put(params, 0x1d00, 0x100);
    put(params, 0x1d04, 0x1000_0000);
    put(params, 0x215c, 0xff);
    put(params, 0x2164, 0xff);
    put(params, 0x216c, 0xff);
    put(params, 0x2174, 0xff);
    status::OK
}

/// Decoded VBIOS Power Topology Table 2.0 (`BIT 'P'` v2 slot `0x3c`, `_nv013045rm`).
/// `masks = [ch, tgp, rel]`, `hdr_idx = [tgp, e02..=e06]`, `ch_meta = [rm_type, rail, mode]`,
/// `ch_words = [volt_uv, slope, off, p0, p1]`, `rel_meta = [rm_type, ch_idx]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosPowerTopology {
    pub masks: [u32; 3],
    pub hdr_idx: [u8; 6],
    pub ch_meta: [[u8; 3]; 32],
    pub ch_words: [[u32; 5]; 32],
    pub rel_meta: [[u8; 2]; 32],
    pub rel_param0: [u32; 32],
}

impl VbiosPowerTopology {
    pub const EMPTY: Self = Self {
        masks: [0; 3],
        hdr_idx: [0xff; 6],
        ch_meta: [[0; 3]; 32],
        ch_words: [[0, 0x1000, 0, 0, 0]; 32],
        rel_meta: [[0xff, 0]; 32],
        rel_param0: [0; 32],
    };
}

/// Resets a `VbiosPowerTopology` record field-by-field without emitting `memset`.
#[inline(never)]
pub fn reset_vbios_power_topology(out: &mut VbiosPowerTopology) {
    out.masks = [0; 3];
    crate::le::idx::fill(&mut out.hdr_idx, 0xff);
    for i in 0..32 {
        crate::le::idx::zero(&mut out.ch_meta[i]);
        for (j, w) in out.ch_words[i].iter_mut().enumerate() {
            *w = if j == 1 { 0x1000 } else { 0 };
        }
        out.rel_meta[i][0] = 0xff;
        out.rel_meta[i][1] = 0;
        out.rel_param0[i] = 0;
    }
}

/// Copies a `VbiosPowerTopology` record field-by-field without emitting `memcpy`.
#[inline(never)]
pub fn copy_vbios_power_topology(dst: &mut VbiosPowerTopology, src: &VbiosPowerTopology) {
    for (d, s) in dst.masks.iter_mut().zip(src.masks.iter()) {
        *d = *s;
    }
    crate::le::idx::copy(&mut dst.hdr_idx, &src.hdr_idx);
    for i in 0..32 {
        crate::le::idx::copy(&mut dst.ch_meta[i], &src.ch_meta[i]);
        for (d, s) in dst.ch_words[i].iter_mut().zip(src.ch_words[i].iter()) {
            *d = *s;
        }
        crate::le::idx::copy(&mut dst.rel_meta[i], &src.rel_meta[i]);
        dst.rel_param0[i] = src.rel_param0[i];
    }
}

/// Decodes VBIOS Power Topology Table 2.0 (`BIT 'P'` v2 slot `0x3c`, `_nv013045rm`) from a
/// fallible ROM reader (`pri = true` rejects `0xbad*` BAR0 PRI faults after locating BIT).
#[inline(never)]
pub fn try_read_prom_vbios_power_topology_into(
    pri: bool,
    mut rd: impl FnMut(u64) -> Option<u32>,
    out: &mut VbiosPowerTopology,
) -> bool {
    reset_vbios_power_topology(out);
    let mut s = PromReadStatus::default();
    let Some(header) = s.find_bit(&mut rd, pri, true) else {
        return false;
    };
    let ok = read_prom_vbios_power_topology_in(s.pri(pri, &mut rd), header, out);
    if !ok || s.failed {
        reset_vbios_power_topology(out);
        return false;
    }
    true
}

/// Decodes VBIOS Power Topology Table 2.0 (`BIT 'P'` v2 slot `0x3c`, `_nv013045rm`) into `out`.
#[inline(never)]
pub fn read_prom_vbios_power_topology_into(
    mut rd32: impl FnMut(u64) -> u32,
    out: &mut VbiosPowerTopology,
) -> bool {
    try_read_prom_vbios_power_topology_into(false, |addr| Some(rd32(addr)), out)
}

fn read_prom_vbios_power_topology_in(
    mut rd32: impl FnMut(u64) -> u32,
    header: BitDirHeader,
    out: &mut VbiosPowerTopology,
) -> bool {
    let Some((perf_ptr, image0_end, delta)) = prom_perf_token_location(&mut rd32, header, 0x40)
    else {
        return false;
    };
    let ptr = prom_u32(&mut rd32, perf_ptr + 0x3c);
    let Some(base) = adjust_prom_ptr(ptr, image0_end, delta) else {
        return false;
    };
    if base.saturating_add(6) > PROM_BYTES {
        return false;
    }
    let h: [u8; 6] = core::array::from_fn(|k| prom_u8(&mut rd32, base + k as u32));
    let (hsz, esz, ecnt) = (h[1] as u32, h[2] as u32, h[3] as usize);
    let (resz, recnt) = (h[4] as u32, h[5] as usize);
    let ch_bytes = (ecnt as u32) * esz;
    let end = base.checked_add(hsz + ch_bytes + (recnt as u32) * resz);
    if (h[0] & 0xf0) != 0x20 || hsz < 6 || esz < 22 || ecnt > 32 || recnt > 32 {
        return false;
    }
    if (recnt > 0 && resz < 6) || end.is_none_or(|e| e > PROM_BYTES) {
        return false;
    }
    if hsz >= 0x0e {
        for k in 0..4usize {
            out.hdr_idx[1 + k] = prom_u8(&mut rd32, base + 6 + k as u32);
        }
        let tgp = prom_u8(&mut rd32, base + 0x0d);
        if tgp != 0xff {
            if tgp >= 32 {
                return false;
            }
            (out.hdr_idx[0], out.hdr_idx[5], out.masks[1]) = (tgp, tgp, 1u32 << tgp);
        }
    }
    let ch_base = base + hsz;
    for i in 0..ecnt {
        let e = ch_base + (i as u32) * esz;
        let b0 = prom_u8(&mut rd32, e);
        let cls = b0 & 0x0f;
        if cls == 0 {
            continue;
        }
        let (mode, rail) = ((b0 >> 4) & 0x03, prom_u8(&mut rd32, e + 1));
        let p2 = if esz >= 26 {
            prom_u32(&mut rd32, e + 22)
        } else {
            0
        };
        let rm_type = match cls {
            1 if mode <= 1 => 3,
            2 if mode <= 1 => 1,
            3 if mode <= 1 => 2,
            4 if (p2 & 1) == 0 => 4,
            5 if mode <= 1 => 5,
            _ => {
                out.masks[0] = 0;
                return false;
            }
        };
        if hsz < 0x0e && rail == 0xf5 && out.masks[1] == 0 {
            (out.hdr_idx[0], out.masks[1]) = (i as u8, 1u32 << i);
        }
        out.ch_meta[i] = [rm_type, rail, mode];
        out.ch_words[i] = [
            if matches!(cls, 3 | 4) {
                prom_u32(&mut rd32, e + 2)
            } else {
                0
            },
            prom_u32(&mut rd32, e + 6),
            prom_u32(&mut rd32, e + 10),
            prom_u32(&mut rd32, e + 14),
            prom_u32(&mut rd32, e + 18),
        ];
        out.masks[0] |= 1u32 << i;
    }
    for i in 0..recnt {
        let r = ch_base + ch_bytes + (i as u32) * resz;
        let cls = prom_u8(&mut rd32, r);
        if cls == 0 {
            continue;
        }
        if !(1..=3).contains(&cls) {
            out.masks[0] = 0;
            return false;
        }
        out.rel_meta[i] = [cls - 1, prom_u8(&mut rd32, r + 1)];
        out.rel_param0[i] = prom_u32(&mut rd32, r + 2);
        out.masks[2] |= 1u32 << i;
    }
    out.masks[0] != 0 && (out.masks[1] & !out.masks[0]) == 0
}

/// 0x2080a612 `_nv058589rm` (`NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO`, 11680 bytes):
/// encodes a decoded VBIOS Power Topology Table 2.0 when available, otherwise falls back to
/// [`pmgr_pwr_monitor_info`] (stock divergence SD-268).
#[inline(never)]
pub fn pmgr_pwr_monitor_info_with_topology(
    topo: Option<&VbiosPowerTopology>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 11680 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(t) = topo.filter(|t| t.masks[0] != 0) else {
        return pmgr_pwr_monitor_info(params);
    };
    zero_slice(params);
    (params[0], params[0x10], params[0x11]) = (1, t.hdr_idx[0], t.hdr_idx[3]);
    let w = |p: &mut [u8], o: usize, v: u32| put(p, o, v);
    w(params, 0x08, t.masks[0]);
    w(params, 0x0c, t.masks[1]);
    w(params, 0x18, 0x64);
    w(params, 0x279c, t.masks[2]);
    crate::le::idx::copy(&mut params[0x12..0x17], &t.hdr_idx[1..6]);
    for i in 0..32 {
        if (t.masks[0] & (1u32 << i)) != 0 {
            let off = 0x1c + i * 0x13c;
            let ([rm_type, rail, mode], [volt_uv, slope, offset, p0, p1]) =
                (t.ch_meta[i], t.ch_words[i]);
            (params[off], params[off + 1], params[off + 0x08]) = (rm_type, rail, mode);
            let (ps, po, cs, co) = match (rm_type, mode) {
                (1 | 3 | 5, 0) => (0x1000, 0, slope, offset),
                (1..=3, 1) => (slope, offset, 0x1000, 0),
                (2, 0) => (0x1000, 0, 0x1000, offset),
                _ => (0x1000, 0, 0x1000, 0),
            };
            put(params, off + 4, volt_uv);
            put(params, off + 0x0c, ps);
            put(params, off + 0x10, po);
            put(params, off + 0x14, po);
            put(params, off + 0x18, cs);
            put(params, off + 0x1c, co);
            if matches!(rm_type, 1 | 3 | 5) {
                (params[off + 0x21], params[off + 0x22]) = (p0 as u8, (p0 >> 8) as u8);
            } else if rm_type == 4 {
                for (k, p) in [p0, p1].into_iter().enumerate() {
                    let vb = (p & 0xff) as u8;
                    let pmask = if vb <= 0x0f { 1u32 << (0x0f - vb) } else { 0 };
                    for (d, v) in [(0x24, pmask), (0x28, p >> 8), (0x30, p >> 8)] {
                        put(params, off + d + k * 0x10, v);
                    }
                }
            }
        }
        if (t.masks[2] & (1u32 << i)) != 0 {
            let off = 0x27a0 + i * 0x30;
            let ([rm_type, ch_idx], p0) = (t.rel_meta[i], t.rel_param0[i]);
            (params[off], params[off + 1]) = (rm_type, ch_idx);
            if rm_type == 0 {
                put(params, off + 0x08, p0);
            } else if rm_type == 2 {
                (params[off + 0x08], params[off + 0x09]) = (p0 as u8, ((p0 >> 8) & 1) as u8);
            }
        }
    }
    status::OK
}

/// Fallback of [`pmgr_pwr_monitor_info_for_gpu`] when no live decoded Power Topology Table 2.0 is
/// available. A Tesla P100 PCIe 16 GB (`10de:15f8`) gets its recorded ten-channel reply; every other
/// board, including a GV100 and unrecorded GP100 variants, keeps the GV100 reply.
#[inline(never)]
fn pmgr_pwr_monitor_info_fallback(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    if crate::rmapi::gpu::is_gp100_recorded_board(gpu) {
        pmgr_pwr_monitor_info_gp100(params)
    } else {
        pmgr_pwr_monitor_info(params)
    }
}

/// 0x2080a612 for an attached GPU, reading its live decoded VBIOS Power Topology Table when present.
#[inline(never)]
pub fn pmgr_pwr_monitor_info_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    match gpu.vbios_pwr_topology {
        Some(tref) => tref.with_table(|t| match t.filter(|t| t.masks[0] != 0) {
            Some(t) => pmgr_pwr_monitor_info_with_topology(Some(t), params),
            None => pmgr_pwr_monitor_info_fallback(gpu, params),
        }),
        None => pmgr_pwr_monitor_info_fallback(gpu, params),
    }
}

/// 0x2080a612 `_nv058589rm` (`NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO`, 11680 bytes) on a
/// Tesla P100 PCIe 16 GB (`GP100`, `10de:15f8`): stock 580.178.04 names ten channels, 0 to 7, 10
/// and 11 (mask `0xcff`), with channel 0 selected [O] (stock divergence SD-268). The matching
/// power policies of [`gp100_pcie_pwr_policy_info`] name channels 3 and 4, which this mask holds.
/// P100 per-channel calibration and relationship words were not recorded, so only the validated
/// header fields are set and the remaining offsets stay zero.
#[inline(never)]
pub fn pmgr_pwr_monitor_info_gp100(params: &mut [u8]) -> NvStatus {
    if params.len() < 11680 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 4] = [
        (0x0000, 0x1),
        (0x0008, 0xcff),
        (0x000c, 0x1),
        (0x0018, 0x64),
    ];
    apply_words(params, &WORDS);
    // +0x10 holds the selected channel index in its low byte: 0 selects channel 0.
    params[0x10] = 0;
    status::OK
}

/// 0x2080a612 `_nv058589rm` (`NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO`, 11680 bytes): the
/// channels of a GV100. A Tesla P100 PCIe 16 GB uses [`pmgr_pwr_monitor_info_gp100`]
/// (stock divergence SD-268).
#[inline(never)]
pub fn pmgr_pwr_monitor_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 11680 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 22] = [
        (0x0000, 0x1),
        (0x0008, 0x83),
        (0x000c, 0x1),
        (0x0010, 0xffff_ff00),
        (0x0014, 0x00ff_ffff),
        (0x0018, 0x64),
        (0x001c, 0xf503),
        (0x0028, 0x1000),
        (0x0034, 0x1000),
        (0x0038, 0xfa),
        (0x0158, 0x103),
        (0x0164, 0x1000),
        (0x0170, 0x1000),
        (0x0178, 0x600),
        (0x08c0, 0xf101),
        (0x08cc, 0x1000),
        (0x08d8, 0x1000),
        (0x08e0, 0x6_0500),
        (0x279c, 0x60),
        (0x2890, 0x100),
        (0x2898, 0xffff_f000),
        (0x28c8, 0x1000),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080a613 `_nv058590rm` (`NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS`, 16916 bytes):
/// Reports live board power in milliwatts and writes `energy_mj` into both energy tuples.
/// On GV100 and physical Maxwell/Pascal, the caller supplies a worker-lifetime estimate
/// from power samples (`stock divergence SD-3278`). The RM layout has no estimate flag.
#[inline(never)]
pub fn pmgr_pwr_monitor_status_with_energy(
    power_mw: u32,
    energy_mj: u64,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 16916 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 24] = [
        (0x000, 0xff),
        (0x004, 0x83),
        (0x008, 0x9a4c), // 39,500 mW totalGpuPowermW
        (0x00c, 0x303),
        (0x010, 0x9a4c),
        (0x014, 0xc8a),
        (0x018, 0xbb_8000),
        (0x024, 0x9a4c),
        (0x028, 0xc8a),
        (0x02c, 0xbb_8000),
        (0x038, 0xeade_57e0),
        (0x03c, 0x18eb_7fc7),
        (0x210, 0x303),
        (0x214, 0x8fd6),
        (0x218, 0xbfc8),
        (0x21c, 0xb_71b0),
        (0x220, 0x3604),
        (0x228, 0x8fd6),
        (0x22c, 0xbfc8),
        (0x230, 0xb_71b0),
        (0x234, 0x3604),
        (0xe28, 0x101),
        (0xe2c, 0xa3e),
        (0xe38, 0x455),
    ];
    apply_words(params, &WORDS);
    crate::le::idx::put_u64(params, 0x01c, energy_mj);
    crate::le::idx::put_u64(params, 0x030, energy_mj);
    if power_mw == 0 {
        return status::NOT_SUPPORTED;
    }
    put(params, 0x008, power_mw);
    put(params, 0x010, power_mw);
    put(params, 0x024, power_mw);
    status::OK
}

/// 0x2080a613 with live milliwatts and the legacy energy template.
#[inline(never)]
pub fn pmgr_pwr_monitor_status_with_mw(power_mw: u32, params: &mut [u8]) -> NvStatus {
    pmgr_pwr_monitor_status_with_energy(power_mw, 0x3a65, params)
}

/// 0x2080a613 with default 39.50 W idle fallback.
#[inline(never)]
pub fn pmgr_pwr_monitor_status(params: &mut [u8]) -> NvStatus {
    pmgr_pwr_monitor_status_with_mw(39_500, params)
}

pub const PMGR_PWR_LIMIT_MIN_MW: u32 = 150_000;
pub const PMGR_PWR_LIMIT_DEFAULT_MW: u32 = 300_000;
pub const PMGR_PWR_LIMIT_MAX_MW: u32 = 300_000;

/// Power policy envelope in milliwatts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PwrLimits {
    pub min_mw: u32,
    pub default_mw: u32,
    pub max_mw: u32,
}

impl PwrLimits {
    /// A usable envelope: a nonzero minimum and `min <= default <= max`.
    pub const fn is_ordered(&self) -> bool {
        self.min_mw != 0 && self.min_mw <= self.default_mw && self.default_mw <= self.max_mw
    }

    /// The limit that follows `current` into this envelope: the envelope's default when `keep_default` (no
    /// operator override was set), otherwise `current` clamped to `[min, max]`.
    pub const fn retarget(&self, current: u32, keep_default: bool) -> u32 {
        if keep_default {
            self.default_mw
        } else if current < self.min_mw {
            self.min_mw
        } else if current > self.max_mw {
            self.max_mw
        } else {
            current
        }
    }
}

pub const GV100_PWR_LIMITS: PwrLimits = PwrLimits {
    min_mw: PMGR_PWR_LIMIT_MIN_MW,
    default_mw: PMGR_PWR_LIMIT_DEFAULT_MW,
    max_mw: PMGR_PWR_LIMIT_MAX_MW,
};

/// Xavier nvpmodel default (`MODE_15W`) power budget in mW.
const GV11B_PWR_DEFAULT_MW: u32 = 15_000;

/// Tegra194 Jetson AGX Xavier (`GV11B`) SoC power envelope: bounds come from the
/// `gv11b_dvfs` module envelope, the default is the 15 W nvpmodel mode.
pub const GV11B_PWR_LIMITS: PwrLimits = PwrLimits {
    min_mw: crate::gpu::gv11b_dvfs::GV11B_POWER_MIN_MW,
    default_mw: GV11B_PWR_DEFAULT_MW,
    max_mw: crate::gpu::gv11b_dvfs::GV11B_POWER_MAX_MW,
};

/// `PMC_BOOT_0` architecture / implementation of Tegra194 `GV11B`.
const GV11B_ARCH: u32 = 0x150;
const GV11B_IMPL: u32 = 0xb;

/// True when `[arch, imp, rev]` identifies Tegra194 `GV11B`.
const fn is_gv11b_arch(arch: [u32; 3]) -> bool {
    arch[0] == GV11B_ARCH && arch[1] == GV11B_IMPL
}

/// Returns the power policy envelope for `[arch, imp, rev]`.
pub const fn pwr_limits_for_arch(arch: [u32; 3]) -> PwrLimits {
    if is_gv11b_arch(arch) {
        GV11B_PWR_LIMITS
    } else {
        GV100_PWR_LIMITS
    }
}

/// Tesla P100 PCIe 16 GB (`GP100`, 10de:15f8) board envelope: min 125 W, default and max
/// 250 W, as stock 580.178.04 reports on that board [O]. Stored and reported only: nothing
/// under this driver enforces a power limit on GP100.
pub const GP100_PCIE_16GB_PWR_LIMITS: PwrLimits = PwrLimits {
    min_mw: 125_000,
    default_mw: 250_000,
    max_mw: 250_000,
};

/// Tesla V100 PCIe 16 GB (`10de:1db4`), 32 GB (`10de:1db6`), and Quadro GV100 32 GB
/// (`10de:1dba`) fallback board envelope: min 100 W, default and max 250 W, matching
/// stock 580.178.04 VBIOS `PWR_POLICY` v3.0 `tgpPolicyIdx = 2` [O].
/// Used when VBIOS `PWR_POLICY` has not been captured (offline tests or without PROM read).
pub const GV100_PCIE_PWR_LIMITS: PwrLimits = PwrLimits {
    min_mw: 100_000,
    default_mw: 250_000,
    max_mw: 250_000,
};

/// Quadro RTX 6000 (`TU102GL`, `10de:1e30`) fallback board envelope: min 100 W,
/// default and max 260 W, as stock 580.178.04 `nvidia-smi -q` reports on that board [T].
/// Used when VBIOS `PWR_POLICY` has not been captured (offline tests or without PROM read).
pub const TU102_QUADRO_RTX_6000_PWR_LIMITS: PwrLimits = PwrLimits {
    min_mw: 100_000,
    default_mw: 260_000,
    max_mw: 260_000,
};

/// GeForce GTX 1080 Ti (`GP102`, `10de:1b06`) fallback board envelope: min 125 W,
/// default 250 W, max 300 W, observed via stock 580.178.04 `nvidia-smi -q -d POWER`
/// (`Min Power Limit: 125.00 W`, `Default Power Limit: 250.00 W`,
/// `Max Power Limit: 300.00 W`, EVGA GTX 1080 Ti VBIOS `86.02.39.00.90`,
/// Power Policy v3.0 `tgpPolicyIdx = 2`) [O].
/// Used only when VBIOS `PWR_POLICY` has not been captured (offline tests or without PROM read);
/// live hardware loads VBIOS limits via `read_prom_vbios_pwr_limits`, matching stock behavior.
pub const GP102_GTX_1080_TI_PWR_LIMITS: PwrLimits = PwrLimits {
    min_mw: 125_000,
    default_mw: 250_000,
    max_mw: 300_000,
};

/// Tesla P4 (`GP104`, `10de:1bb3`) fallback board envelope: min 60 W, default 75 W, max 75 W,
/// observed via stock `580.178.04` `nvidia-smi -q -d POWER` (`Min Power Limit: 60.00 W`,
/// `Default Power Limit: 75.00 W`, `Max Power Limit: 75.00 W`, VBIOS `86.04.55.00.01`,
/// Power Policy v3.0 `tgpPolicyIdx = 2`) [O].
/// Used only when VBIOS `PWR_POLICY` has not been captured (offline tests or without PROM read);
/// live hardware loads VBIOS limits via `read_prom_vbios_pwr_limits`, matching stock behavior.
pub const GP104_TESLA_P4_PWR_LIMITS: PwrLimits = PwrLimits {
    min_mw: 60_000,
    default_mw: 75_000,
    max_mw: 75_000,
};

/// Returns the fallback power policy envelope for `[arch, imp, rev]` and the PCI
/// device/vendor word when VBIOS `PWR_POLICY` limits have not been loaded.
pub const fn pwr_limits_for_board(arch: [u32; 3], pci_device_id: u32) -> PwrLimits {
    let dev = pci_device_id >> 16;
    if arch[0] == 0x130 && arch[1] == 0 && dev == 0x15f8 {
        GP100_PCIE_16GB_PWR_LIMITS
    } else if arch[0] == 0x130 && arch[1] == 2 && dev == 0x1b06 {
        GP102_GTX_1080_TI_PWR_LIMITS
    } else if arch[0] == 0x130 && arch[1] == 4 && dev == 0x1bb3 {
        GP104_TESLA_P4_PWR_LIMITS
    } else if arch[0] == 0x140 && arch[1] == 0 && matches!(dev, 0x1db4 | 0x1db6 | 0x1dba) {
        GV100_PCIE_PWR_LIMITS
    } else if arch[0] == 0x160 && dev == 0x1e30 {
        TU102_QUADRO_RTX_6000_PWR_LIMITS
    } else {
        pwr_limits_for_arch(arch)
    }
}

/// Architecture-aware `0x2080a618` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO`, 8620 bytes).
#[inline(never)]
pub fn pmgr_pwr_policy_info_for_limits(limits: PwrLimits, params: &mut [u8]) -> NvStatus {
    let st = pmgr_pwr_policy_info(params);
    if st == status::OK {
        put(params, 0x03f0, limits.min_mw);
        put(params, 0x03f4, limits.default_mw);
        put(params, 0x03f8, limits.max_mw);
    }
    st
}

/// The power policies of a Tesla P100 PCIe 16 GB (`GP100`, 10de:15f8), as stock 580.178.04 lists them [O]: index, type
/// word, lowest, rated and highest limit. Policy 2 is the limit of the whole board, which NVML reports; its limits come
/// from the caller, so they are 0 here.
const GP100_PCIE_PWR_POLICIES: [(usize, u32, [u32; 3]); 9] = [
    (0, 0x10b, [1, 5_001_000, 5_001_000]),
    (1, 0x703, [1, 1_001_000, 1_001_000]),
    (GP100_PCIE_BOARD_POLICY, 0, [0; 3]),
    (3, 0x303, [1_000, 66_000, 66_000]),
    (4, 0x403, [1_000, 240_000, 240_000]),
    (7, 0x1_0404, [1_000, 35_000, 35_000]),
    (10, 0x1_0304, [1_000, 13_000, 13_000]),
    (14, 0x10b, [1, 5_001_000, 5_001_000]),
    (15, 0x10b, [1, 5_001_000, 5_001_000]),
];
const GP100_PCIE_BOARD_POLICY: usize = 2;

/// Non-limit words of the Tesla P100 PCIe 16 GB `0x2080a618` reply, shared by
/// [`gp100_pcie_pwr_policy_info`] and [`gp100_pcie_pwr_policy_idx_info`].
const GP100_PCIE_PWR_POLICY_WORDS: [(usize, &[u32]); 29] = [
    (0x0000, &[0x130, 0xc49f, 0xc001]),
    (0x0010, &[0x49e]),
    (0x0028, &[0xff_ff02, 0x14, 0x14_0014, 0x32, 0x1000]),
    (0x0044, &[0xffff_02ff, 0xffff_0e0f, 0xffff_ffff]),
    (0x0050, &[0xffff_ffff, 0xff_ffff]),
    (0x0088, &[0xff_0001, 0x1_0001, 0x102]),
    (0x0164, &[0x1_0000]),
    (0x0240, &[0x0c00_072b, 0x1080]),
    (0x0250, &[0x1_0000, 0xff, 0xff00_0002]),
    (0x0264, &[0x10ff, 0x2]),
    (0x0274, &[0xff, 0x0102_0002]),
    (0x0284, &[0x100, 0xffff_0000, 0xffff, 0x1000_0000, 0x1000]),
    (0x02d0, &[0xffff_ffff, 0x1000_0000, 0x1000]),
    (0x02f4, &[0x1]),
    (0x06c0, &[0xff00_00ff]),
    (0x096c, &[0xff00_00ff]),
    (0x0cf8, &[0x1]),
    (0x0d00, &[0xff_0001, 0x1_0001, 0x102]),
    (0x0de4, &[0xff_0001, 0x1_0001, 0x102]),
    (0x1cd8, &[0x63]),
    (0x1ce0, &[0x1000_0000]),
    (0x1d00, &[0x100, 0x1000_0000]),
    (0x1d90, &[0x700, 0x1000_0000]),
    (0x1db4, &[0xa00, 0x1000_0000]),
    (0x215c, &[0xff]),
    (0x2164, &[0xff]),
    (0x216c, &[0xff]),
    (0x2174, &[0xff]),
    (0x217c, &[0x7fff_ffff, 0x1, 0x0101_0000]),
];

fn write_gp100_pwr_policy_entry(dst: &mut [u8], at: usize, kind: u32, mw: &[u32; 3]) {
    put(dst, at, 0x30);
    put(dst, at + 0x04, kind);
    for (i, &value) in mw.iter().enumerate() {
        put(dst, at + 0x08 + 4 * i, value);
        put(dst, at + 0x14 + 4 * i, u32::MAX);
    }
    put(dst, at + 0xd8, 1);
}

/// `0x2080a618` on a Tesla P100 PCIe 16 GB: stock's policy table with the board limits of this GPU. A table to read:
/// nothing here acts on a policy. The type words of policies 3, 4, 7 and 10 name channels 3 and 4,
/// which the Tesla P100 `0x2080a612` mask `0xcff` holds (stock divergence SD-268).
#[inline(never)]
pub fn gp100_pcie_pwr_policy_info(limits: PwrLimits, params: &mut [u8]) -> NvStatus {
    if params.len() < 8620 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    let board = [limits.min_mw, limits.default_mw, limits.max_mw];
    // By reference: a copy of the tables would be a call of `memcpy`.
    for (index, kind, rated) in &GP100_PCIE_PWR_POLICIES {
        let at = PWR_POLICY_ENTRY_BASE + index * PWR_POLICY_ENTRY_STRIDE;
        let mw = if *index == GP100_PCIE_BOARD_POLICY {
            &board
        } else {
            rated
        };
        write_gp100_pwr_policy_entry(params, at, *kind, mw);
    }
    for &(at, words) in &GP100_PCIE_PWR_POLICY_WORDS {
        for (i, &word) in words.iter().enumerate() {
            put(params, at + 4 * i, word);
        }
    }
    status::OK
}

const GV100_PWR_POLICY_IDX_MAP: &[(u8, usize)] = &[(1, 4), (4, 15)];
const GP100_PCIE_PWR_POLICY_IDX_MAP: &[(u8, usize)] =
    &[(1, GP100_PCIE_BOARD_POLICY), (4, 15), (5, 14)];

fn resolve_pwr_policy_idx(idx: u8, map: &[(u8, usize)]) -> Result<usize, NvStatus> {
    if idx > PWR_POLICY_IDX_MAX {
        return Err(status::NOT_SUPPORTED);
    }
    match map.iter().find(|&&(k, _)| k == idx) {
        Some(&(_, v)) => Ok(v),
        None => Err(status::NOT_SUPPORTED),
    }
}

fn pwr_policy_idx_dst<'a>(
    params: &'a mut [u8],
    map: &[(u8, usize)],
) -> Result<(usize, usize, usize, &'a mut [u8; PWR_POLICY_ENTRY_STRIDE]), NvStatus> {
    if params.len() < LEN_PMGR_PWR_POLICY_IDX_INFO_GET {
        return Err(status::INVALID_PARAM_STRUCT);
    }
    let slot = resolve_pwr_policy_idx(params[0], map)?;
    let start = PWR_POLICY_ENTRY_BASE + slot * PWR_POLICY_ENTRY_STRIDE;
    let dst = match params[4..].first_chunk_mut::<PWR_POLICY_ENTRY_STRIDE>() {
        Some(dst) => dst,
        None => return Err(status::INVALID_PARAM_STRUCT),
    };
    Ok((slot, start, start + PWR_POLICY_ENTRY_STRIDE, dst))
}

/// Returns whether stock 580.178.04 `_nv053652rm` (`PWR_POLICY`) plus its policy subclass
/// `getInfo` (`0x00` `_nv015785rm` + `_nv053583rm`/`_nv053580rm`, `0x03` `_nv015783rm`,
/// `0x0b` `_nv015791rm` -> `_nv053646rm` + `_nv053584rm`) writes byte `off` of the 228-byte
/// `NV2080_CTRL_PMGR_PWR_POLICY_INFO` struct; alignment padding and unused union tail bytes
/// return `false` and stay untouched as in stock.
fn pwr_policy_idx_byte_written(version: u8, policy_type: u8, static_flag: u8, off: usize) -> bool {
    if off == 0
        || (0x04..=0x06).contains(&off)
        || (0x08..=0x25).contains(&off)
        || (version > 0x2f && ((0xd8..=0xda).contains(&off) || (0xdc..=0xe1).contains(&off)))
    {
        return true;
    }
    match policy_type {
        // TOTAL_GPU (`_nv015785rm` + `_nv053583rm` at +0x64 + `_nv053580rm` at +0xac)
        0x00 => {
            (0x2c..=0x63).contains(&off)
                || (0x65..=0x6d).contains(&off)
                || (0x70..=0x84).contains(&off)
                || (static_flag == 0 && (0x85..=0x87).contains(&off))
                || (0x88..=0xab).contains(&off)
                || (0xad..=0xae).contains(&off)
                || (0xb0..=0xd4).contains(&off)
        }
        // PROP_LIMIT (`_nv015783rm`): 3 u8 fields at +0x28..+0x2a
        0x03 => (0x28..=0x2a).contains(&off),
        // WORKLOAD_SINGLE_1X (`_nv015791rm` -> `_nv053646rm` + `_nv053584rm` at +0x35)
        0x0b => {
            off == 0x28
                || (0x2c..=0x32).contains(&off)
                || off == 0x34
                || (0x36..=0x3c).contains(&off)
        }
        _ => false,
    }
}

/// Zeroes only the stock-written field bytes of `dst` for `(version, policy_type, static_flag)`,
/// leaving C-struct padding and unused union tail bytes untouched.
pub(crate) fn zero_pwr_policy_idx_written(
    dst: &mut [u8; PWR_POLICY_ENTRY_STRIDE],
    version: u8,
    policy_type: u8,
    static_flag: u8,
) {
    let mut zero_ranges = |ranges: &[(usize, usize)]| {
        for &(off, len) in ranges {
            crate::le::idx::zero(&mut dst[off..off + len]);
        }
    };
    zero_ranges(&[(0x00, 1), (0x04, 3), (0x08, 0x1e)]);
    if version > 0x2f {
        zero_ranges(&[(0xd8, 3), (0xdc, 6)]);
    }
    match policy_type {
        0x00 => {
            zero_ranges(&[(0x2c, 0x38), (0x65, 9), (0xad, 2), (0xb0, 0x25)]);
            if static_flag == 0 {
                zero_ranges(&[(0x70, 0x3c)]);
            } else {
                zero_ranges(&[(0x70, 0x15), (0x88, 0x24)]);
            }
        }
        0x03 => zero_ranges(&[(0x28, 3)]),
        0x0b => zero_ranges(&[(0x28, 1), (0x2c, 7), (0x34, 1), (0x36, 7)]),
        _ => {}
    }
}

pub(crate) fn put_pwr_policy_idx_word(
    dst: &mut [u8; PWR_POLICY_ENTRY_STRIDE],
    off: usize,
    word: u32,
    version: u8,
    policy_type: u8,
    static_flag: u8,
) {
    for i in 0..4usize {
        if off + i < PWR_POLICY_ENTRY_STRIDE
            && pwr_policy_idx_byte_written(version, policy_type, static_flag, off + i)
        {
            dst[off + i] = (word >> (i * 8)) as u8;
        }
    }
}

/// `0x2080a61c` `_nv058595rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_INFO_GET`, 232 bytes):
/// resolves `policyIdx = params[0]` (`0..=0x12`, `_nv015619rm`) against the semantic
/// `policyIdxs[0..19]` table exposed by [`pmgr_pwr_policy_info_for_limits`] (`+0x44..+0x57`) and
/// writes only the stock-populated fields of the 228-byte `NV2080_CTRL_PMGR_PWR_POLICY_INFO`
/// (`_nv053652rm`) into `params[4..232]`, preserving `params[0..4]`, C-struct padding/union tail
/// bytes, and the entire buffer on error.
#[inline(never)]
pub fn pmgr_pwr_policy_idx_info_for_limits(limits: PwrLimits, params: &mut [u8]) -> NvStatus {
    let (slot, start, end, dst) = match pwr_policy_idx_dst(params, GV100_PWR_POLICY_IDX_MAP) {
        Ok(v) => v,
        Err(st) => return st,
    };
    let policy_type = if slot == 4 { 0x03 } else { 0x0b };
    zero_pwr_policy_idx_written(dst, 0x30, policy_type, 0);
    for &(off, word) in &GV100_PWR_POLICY_INFO_WORDS {
        if off >= start && off + 4 <= end {
            put_pwr_policy_idx_word(dst, off - start, word, 0x30, policy_type, 0);
        }
    }
    if slot == 4 {
        put(dst, 0x08, limits.min_mw);
        put(dst, 0x0c, limits.default_mw);
        put(dst, 0x10, limits.max_mw);
    }
    status::OK
}

/// `0x2080a61c` on a Tesla P100 PCIe 16 GB (`GP100`, `10de:15f8`): resolves semantic indices
/// `1` (slot 2, board TGP), `4` (slot 15), and `5` (slot 14) matching
/// [`gp100_pcie_pwr_policy_info`].
#[inline(never)]
pub fn gp100_pcie_pwr_policy_idx_info(limits: PwrLimits, params: &mut [u8]) -> NvStatus {
    let (slot, start, end, dst) = match pwr_policy_idx_dst(params, GP100_PCIE_PWR_POLICY_IDX_MAP) {
        Ok(v) => v,
        Err(st) => return st,
    };
    let policy_type = if slot == GP100_PCIE_BOARD_POLICY {
        0x00
    } else {
        0x0b
    };
    zero_pwr_policy_idx_written(dst, 0x30, policy_type, 0);
    let board = [limits.min_mw, limits.default_mw, limits.max_mw];
    for (index, kind, rated) in &GP100_PCIE_PWR_POLICIES {
        if *index == slot {
            let mw = if *index == GP100_PCIE_BOARD_POLICY {
                &board
            } else {
                rated
            };
            put_pwr_policy_idx_word(dst, 0, 0x30, 0x30, policy_type, 0);
            put_pwr_policy_idx_word(dst, 0x04, *kind, 0x30, policy_type, 0);
            for (i, &value) in mw.iter().enumerate() {
                put(dst, 0x08 + 4 * i, value);
                put(dst, 0x14 + 4 * i, u32::MAX);
            }
            put_pwr_policy_idx_word(dst, 0xd8, 1, 0x30, policy_type, 0);
            break;
        }
    }
    for &(at, words) in &GP100_PCIE_PWR_POLICY_WORDS {
        for (i, &word) in words.iter().enumerate() {
            let off = at + 4 * i;
            if off >= start && off + 4 <= end {
                put_pwr_policy_idx_word(dst, off - start, word, 0x30, policy_type, 0);
            }
        }
    }
    status::OK
}

/// `0x2080a61a` on a Tesla P100 PCIe 16 GB: the limit in force is the one of the board policy, as in
/// [`gp100_pcie_pwr_policy_info`]. Its type is 0 [O], which a GV100 has as 3 in its policy 4. Stock was
/// observed with the mask of that policy only.
#[inline(never)]
pub fn gp100_pcie_pwr_policy_control(
    limits: PwrLimits,
    limit_mw: u32,
    params: &mut [u8],
) -> NvStatus {
    pwr_policy_control((GP100_PCIE_BOARD_POLICY, 0), limits, limit_mw, params)
}

/// The reply to `0x2080a61a`: the limit in force of one policy, given as (index, type word). A request
/// without a mask gets the mask of that policy. With any other mask the other policies stay 0.
fn pwr_policy_control(
    (index, kind): (usize, u32),
    limits: PwrLimits,
    limit_mw: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 4432 {
        return status::INVALID_PARAM_STRUCT;
    }
    let mask = get(params, 0x10);
    zero_slice(params);
    put(params, 0x0c, 0xff);
    put(params, 0x10, if mask != 0 { mask } else { 1 << index });
    let at = 0x14 + index * 0x7c;
    put(params, at, kind);
    put(
        params,
        at + 4,
        resolved_limit_mw(limit_mw, limits.default_mw),
    );
    status::OK
}

/// The power policy controls on a board whose VBIOS names no limit, see
/// [`try_read_prom_vbios_no_pwr_limit`]. `0x2080a618` has no policy and 0xff in each index, so
/// NVML reports the limits as not supported. The limit controls find no policy at any index.
/// stock divergence SD-163: stock's `0x2080a618` still lists the policies of a table without an index.
#[inline(never)]
pub fn pmgr_pwr_policy_without_limit(cmd: u32, params: &mut [u8]) -> NvStatus {
    use crate::rmapi::gpu as c;
    let size = match cmd {
        c::CMD_PMGR_PWR_POLICY_GET_INFO => 8620,
        c::CMD_PMGR_PWR_POLICY_GET_CONTROL => 4432,
        c::CMD_PMGR_PWR_POLICY_IDX_INFO_GET => LEN_PMGR_PWR_POLICY_IDX_INFO_GET,
        c::CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET
        | c::CMD_PMGR_PWR_POLICY_IDX_TGP_LIMIT_ARB_OUTPUT_GET => 8,
        _ => 12,
    };
    if params.len() < size {
        return status::INVALID_PARAM_STRUCT;
    }
    match cmd {
        c::CMD_PMGR_PWR_POLICY_GET_INFO => {
            zero_slice(params);
            for off in [0x28, 0x54] {
                put(params, off, 0x00ff_ffff);
            }
            for off in [0x44, 0x48, 0x4c, 0x50] {
                put(params, off, u32::MAX);
            }
            for off in [0x215c, 0x2164, 0x216c, 0x2174] {
                put(params, off, 0xff);
            }
            put(params, 0x217c, 0x7fff_ffff);
            status::OK
        }
        c::CMD_PMGR_PWR_POLICY_GET_CONTROL => {
            zero_slice(params);
            put(params, 0x0c, 0xff);
            status::OK
        }
        _ => status::NOT_SUPPORTED,
    }
}

/// Architecture-aware `0x2080e61e` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET`).
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_set_for_limits(
    limits: PwrLimits,
    limit_mw_slot: &mut u32,
    params: &mut [u8],
) -> NvStatus {
    let mut request_mw = 0;
    pmgr_pwr_policy_limit_arb_input_set_for_limits_with_request(
        limits,
        limit_mw_slot,
        &mut request_mw,
        params,
    )
}

/// `0x2080e61e` with the accepted operator request kept apart from the effective cap.
/// Reset (`0xffffffff`) clears the request intent; an explicit request equal to the current
/// default remains an override so a later envelope change preserves it.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_set_for_limits_with_request(
    limits: PwrLimits,
    limit_mw_slot: &mut u32,
    request_mw_slot: &mut u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    let policy_idx = params[0];
    let client_idx = params[1];
    if policy_idx > 0x12 {
        return status::NOT_SUPPORTED;
    }
    let req_mw = get(params, 4);
    if req_mw == 0xffff_ffff && client_idx != 0xfe {
        *request_mw_slot = 0;
        *limit_mw_slot = limits.default_mw;
        return status::OK;
    }
    if !(limits.min_mw..=limits.max_mw).contains(&req_mw) {
        return status::INVALID_ARGUMENT;
    }
    *request_mw_slot = req_mw;
    *limit_mw_slot = req_mw;
    status::OK
}

/// 0x2080e61e `_nv058597rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET`,
/// 12 bytes): validates policy index (`<= 0x12`), client index, and `[min, max]` mW bounds
/// (or `0xffff_ffff` reset when `client_idx != 0xfe`) and updates `limit_mw_slot`.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_set(limit_mw_slot: &mut u32, params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_arb_input_set_for_limits(GV100_PWR_LIMITS, limit_mw_slot, params)
}

/// Wire size of `0x2080e0af` (`_nv058436rm`, `NV2080_CTRL_CMD_PERF_LIMITS_SET_STATUS_V2`):
/// 8-byte header (`numLimits`, `flags`) + 256 × 316-byte (`0x13c`) limit entries.
pub const PERF_LIMITS_SET_STATUS_V2_SIZE: usize = 80_904;
const PERF_LIMITS_SET_STATUS_V2_MAX_LIMITS: u32 = 0xff;
pub const PERF_LIMIT_ENTRY_STRIDE: usize = 0x13c;
/// `NV2080_CTRL_PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MAX` (`nvidia-smi -lgc` / `-rgc`, 580.178.04).
pub const PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MAX: u32 = 0x76;
/// `NV2080_CTRL_PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MIN` (`nvidia-smi -lgc` / `-rgc`, 580.178.04).
pub const PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MIN: u32 = 0x79;
pub const PERF_LIMIT_INPUT_TYPE_DISABLED: u32 = 0;
pub const PERF_LIMIT_INPUT_TYPE_PSTATE: u32 = 1;
pub const PERF_LIMIT_INPUT_TYPE_FREQ: u32 = 2;
pub const PERF_LIMIT_INPUT_TYPE_VPSTATE: u32 = 3;
pub const PERF_LIMIT_INPUT_TYPE_VOLTAGE: u32 = 4;
pub const PERF_LIMIT_INPUT_TYPE_VPSTATE_IDX: u32 = 5;
pub const PERF_LIMIT_INPUT_TYPE_FREQ_TUPLE: u32 = 6;
/// `NV2080_CTRL_CLK_DOMAIN_GPC2CLK` bitmask used in `input.data.freq.clkDomain`.
pub const CLK_DOMAIN_GPC2CLK: u32 = 0x1;

/// `0x2080e0af` `_nv058436rm` (`NV2080_CTRL_CMD_PERF_LIMITS_SET_STATUS_V2`, 80,904 bytes):
/// parses `numLimits` (`0..=255`) and `0x13c`-byte limit records derived from 580.178.04
/// `nv-kernel.o_binary` (`0x86f220..0x86f731`) and live `nvidia-smi -lgc` / `-rgc` captures.
///
/// Updates `locked` atomically only if every recognized entry in the batch validates and the
/// resulting `(min_khz, max_khz)` pair is ordered (`min <= max`). Unrecognized `limitId`
/// entries are skipped without error, matching `_nv058436rm` (`0x86f2d4 -> 0x86f448`).
#[inline(never)]
pub fn perf_limits_set_status_v2(
    locked: &mut crate::gpu::gv100_p0_boost::LockedGpcRange,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < PERF_LIMITS_SET_STATUS_V2_SIZE {
        return status::INVALID_PARAM_STRUCT;
    }
    let num_limits = get(params, 0);
    if num_limits > PERF_LIMITS_SET_STATUS_V2_MAX_LIMITS {
        return status::INVALID_ARGUMENT;
    }
    if num_limits == 0 {
        return status::OK;
    }
    let mut next = *locked;
    let mut i = 0usize;
    while i < num_limits as usize {
        let off = 8 + i * PERF_LIMIT_ENTRY_STRIDE;
        let limit_id = get(params, off);
        let input_type = get(params, off + 4);
        let is_min = match limit_id {
            PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MIN => true,
            PERF_LIMIT_CLIENT_LOCKED_CLOCKS_MAX => false,
            _ => {
                // `_nv058436rm` skips unrecognized limit IDs (`_nv014896rm != 0 -> 0x86f448`).
                i += 1;
                continue;
            }
        };
        match input_type {
            PERF_LIMIT_INPUT_TYPE_DISABLED => {
                if is_min {
                    next.min_khz = None;
                } else {
                    next.max_khz = None;
                }
            }
            PERF_LIMIT_INPUT_TYPE_FREQ => {
                let freq_khz = get(params, off + 0x0c);
                let clk_domain = get(params, off + 0x10);
                if clk_domain != CLK_DOMAIN_GPC2CLK {
                    return status::INVALID_ARGUMENT;
                }
                if is_min {
                    next.min_khz = Some(freq_khz);
                } else {
                    next.max_khz = Some(freq_khz);
                }
            }
            PERF_LIMIT_INPUT_TYPE_PSTATE => {
                // `_nv058436rm` rejects `point > 4` at `0x86f4fc -> 0x86f658`.
                if get(params, off + 0x10) > 4 {
                    return status::INVALID_ARGUMENT;
                }
                return status::NOT_SUPPORTED;
            }
            PERF_LIMIT_INPUT_TYPE_VPSTATE
            | PERF_LIMIT_INPUT_TYPE_VOLTAGE
            | PERF_LIMIT_INPUT_TYPE_VPSTATE_IDX
            | PERF_LIMIT_INPUT_TYPE_FREQ_TUPLE => {
                return status::NOT_SUPPORTED;
            }
            _ => return status::INVALID_ARGUMENT,
        }
        i += 1;
    }
    if let Some(max_khz) = next.max_khz {
        // Active P0 operation cannot drop below `MIN_SAFE_GPC_NDIV` (555 MHz); reject ceilings
        // that cannot be enforced under load rather than acknowledging an unenforceable ceiling.
        if max_khz
            < crate::gpu::gv100_p0_boost::ndiv_to_khz(crate::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV)
        {
            return status::INVALID_ARGUMENT;
        }
    }
    if let (Some(min_khz), Some(max_khz)) = (next.min_khz, next.max_khz) {
        if min_khz > max_khz {
            return status::INVALID_ARGUMENT;
        }
    }
    *locked = next;
    status::OK
}

#[inline(never)]
fn resolved_limit_mw(limit_mw: u32, default_mw: u32) -> u32 {
    if limit_mw == 0 {
        default_mw
    } else {
        limit_mw
    }
}

/// Architecture-aware `0x2080a61d` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET`).
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_get_for_limits(
    limits: PwrLimits,
    limit_mw: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    put(params, 4, resolved_limit_mw(limit_mw, limits.default_mw));
    status::OK
}

/// 0x2080a61d `_nv058596rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET`,
/// 12 bytes): returns the active arbitrated input limit in mW.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_get_mw(limit_mw: u32, params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_arb_input_get_for_limits(GV100_PWR_LIMITS, limit_mw, params)
}

/// 0x2080a61d with default 300,000 mW limit.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_get(params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_arb_input_get_mw(PMGR_PWR_LIMIT_DEFAULT_MW, params)
}

/// `0x2080a629` `_nv058599rm` -> `_nv051706rm` (`limitId = 7`, 12 bytes):
/// resolves `policyIdx = params[0]` (`0..=0x12`, `_nv015619rm`) and dispatches
/// `pPolicy->0x2c0`. Non-`TOTAL_GPU` policies inherit `_nv015696rm` (`NOT_SUPPORTED`);
/// `TOTAL_GPU` (GP100 PCIe slot 2, `bSupported=1, bEnabled=0`) hits `_nv015700rm` ->
/// `_nv053537rm`, returning `OK` without modifying `params`.
#[inline(never)]
pub fn pmgr_pwr_policy_idx_tgp_limit_arb_input_get(
    is_gp100_pcie: bool,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    let map = if is_gp100_pcie {
        GP100_PCIE_PWR_POLICY_IDX_MAP
    } else {
        GV100_PWR_POLICY_IDX_MAP
    };
    let slot = match resolve_pwr_policy_idx(params[0], map) {
        Ok(slot) => slot,
        Err(st) => return st,
    };
    if is_gp100_pcie && slot == GP100_PCIE_BOARD_POLICY {
        status::OK
    } else {
        status::NOT_SUPPORTED
    }
}

/// `0x2080a62b` `_nv058601rm` -> `_nv051708rm` (`limitId = 7`, 8 bytes):
/// resolves `policyIdx = params[0]` (`0..=0x12`, `_nv015619rm`) and dispatches
/// `pPolicy->0x2c8`. Both base `PWR_POLICY` (`_nv015706rm`) and `TOTAL_GPU` with
/// `bSupported=1, bEnabled=0` (`_nv015710rm` -> `_nv053539rm`) return `OK` without
/// modifying `params`.
#[inline(never)]
pub fn pmgr_pwr_policy_idx_tgp_limit_arb_output_get(
    is_gp100_pcie: bool,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    let map = if is_gp100_pcie {
        GP100_PCIE_PWR_POLICY_IDX_MAP
    } else {
        GV100_PWR_POLICY_IDX_MAP
    };
    match resolve_pwr_policy_idx(params[0], map) {
        Ok(_) => status::OK,
        Err(st) => st,
    }
}

/// Architecture-aware `0x2080a61f` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`).
#[inline(never)]
pub fn pmgr_pwr_policy_limit_get_for_limits(
    limits: PwrLimits,
    limit_mw: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    put(params, 4, resolved_limit_mw(limit_mw, limits.default_mw));
    status::OK
}

/// 0x2080a61f `_nv058598rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`,
/// 8 bytes): returns the active power policy limit in mW.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_get_mw(limit_mw: u32, params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_get_for_limits(GV100_PWR_LIMITS, limit_mw, params)
}

/// 0x2080a61f with default 300,000 mW limit.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_get(params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_get_mw(PMGR_PWR_LIMIT_DEFAULT_MW, params)
}

/// Architecture-aware `0x2080a61a` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_CONTROL`).
#[inline(never)]
pub fn pmgr_pwr_policy_control_for_limits(
    limits: PwrLimits,
    limit_mw: u32,
    params: &mut [u8],
) -> NvStatus {
    pwr_policy_control((4, 0x3), limits, limit_mw, params)
}

/// 0x2080a61a `_nv058592rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_CONTROL`, 4432 bytes).
#[inline(never)]
pub fn pmgr_pwr_policy_control_mw(limit_mw: u32, params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_control_for_limits(GV100_PWR_LIMITS, limit_mw, params)
}

/// 0x2080a61a with default 300,000 mW limit.
#[inline(never)]
pub fn pmgr_pwr_policy_control(params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_control_mw(PMGR_PWR_LIMIT_DEFAULT_MW, params)
}

/// 0x2080a0a7 `_nv058503rm` (`NV2080_CTRL_CMD_PERF_PSTATES_GET_INFO`, 14988 bytes):
/// GV100-SXM2-32GB P0 clock ranges (Graphics max 1530 MHz, Memory 877 MHz, Video 1372 MHz).
#[inline(never)]
pub fn perf_pstates_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 14988 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 72] = [
        (0x000, 0x4),
        (0x004, 0x8),
        (0x008, 0x30),
        (0x588, 0x3),
        (0x58c, 0x1),
        (0x590, 0x480),
        (0x594, 0x3_ff00),
        (0x598, 0xffff_0000),
        (0x59c, 0x5),
        (0x5a0, 0x2_0f58), // GPCCLK min 135 MHz
        (0x5a4, 0x2_0f58),
        (0x5a8, 0x17_5890), // GPCCLK max 1530 MHz
        (0x5ac, 0x17_5890),
        (0x5b0, 0x8_77f8),
        (0x5b4, 0x8_77f8),
        (0x5b8, 0x6),
        (0x5bc, 0x8_77f8),
        (0x5c0, 0x8_77f8),
        (0x5c4, 0x16_1458),
        (0x5c8, 0x16_1458),
        (0x5cc, 0x8_77f8),
        (0x5d0, 0x8_77f8),
        (0x5d4, 0x5),
        (0x5d8, 0xd_61c8), // MCLK 877 MHz
        (0x5dc, 0xd_61c8),
        (0x5e0, 0xd_61c8),
        (0x5e4, 0xd_61c8),
        (0x5e8, 0xd_61c8),
        (0x5ec, 0xd_61c8),
        (0x5f0, 0x6),
        (0x5f4, 0x8_77f8),
        (0x5f8, 0x8_77f8),
        (0x5fc, 0x15_9f28),
        (0x600, 0x15_9f28),
        (0x604, 0x8_77f8),
        (0x608, 0x8_77f8),
        (0x60c, 0x6),
        (0x610, 0x8_3d60),
        (0x614, 0x8_3d60),
        (0x618, 0x8_3d60),
        (0x61c, 0x8_3d60),
        (0x620, 0x8_3d60),
        (0x624, 0x8_3d60),
        (0x628, 0x6),
        (0x62c, 0x8_77f8),
        (0x630, 0x8_77f8),
        (0x634, 0x14_ef60), // NVDCLK / Video max 1372 MHz
        (0x638, 0x14_ef60),
        (0x63c, 0x8_77f8),
        (0x640, 0x8_77f8),
        (0x644, 0x3),
        (0x648, 0x8_3d60),
        (0x64c, 0x8_3d60),
        (0x650, 0x8_3d60),
        (0x654, 0x8_3d60),
        (0x658, 0x8_3d60),
        (0x65c, 0x8_3d60),
        (0x660, 0x5),
        (0x664, 0xc_5c10),
        (0x668, 0xc_5c10),
        (0x66c, 0xc_5c10),
        (0x670, 0xc_5c10),
        (0x674, 0xc_5c10),
        (0x678, 0xc_5c10),
        (0x67c, 0x3),
        (0x680, 0x3),
        (0x684, 0x3),
        (0x688, 0x3),
        (0x68c, 0x3),
        (0x690, 0x3),
        (0x694, 0x3),
        (0x698, 0x3),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080a0a8 `_nv058504rm` (`NV2080_CTRL_CMD_PERF_PSTATES_GET_STATUS`, 19724 bytes).
#[inline(never)]
pub fn perf_pstates_status(params: &mut [u8]) -> NvStatus {
    if params.len() < 19724 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 67] = [
        (0x000, 0x4),
        (0x004, 0x8),
        (0x008, 0x30),
        (0x744, 0x303),
        (0x74c, 0x5),
        (0x750, 0x2_0f58),
        (0x754, 0x2_0f58),
        (0x758, 0x17_5890), // 1530 MHz
        (0x75c, 0x17_5890),
        (0x760, 0x8_77f8),
        (0x764, 0x8_77f8),
        (0x768, 0x6),
        (0x76c, 0x8_77f8),
        (0x770, 0x8_77f8),
        (0x774, 0x16_1458),
        (0x778, 0x16_1458),
        (0x77c, 0x8_77f8),
        (0x780, 0x8_77f8),
        (0x784, 0x5),
        (0x788, 0xd_61c8), // 877 MHz
        (0x78c, 0xd_61c8),
        (0x790, 0xd_61c8),
        (0x794, 0xd_61c8),
        (0x798, 0xd_61c8),
        (0x79c, 0xd_61c8),
        (0x7a0, 0x6),
        (0x7a4, 0x8_77f8),
        (0x7a8, 0x8_77f8),
        (0x7ac, 0x15_9f28),
        (0x7b0, 0x15_9f28),
        (0x7b4, 0x8_77f8),
        (0x7b8, 0x8_77f8),
        (0x7bc, 0x6),
        (0x7c0, 0x8_3d60),
        (0x7c4, 0x8_3d60),
        (0x7c8, 0x8_3d60),
        (0x7cc, 0x8_3d60),
        (0x7d0, 0x8_3d60),
        (0x7d4, 0x8_3d60),
        (0x7d8, 0x6),
        (0x7dc, 0x8_77f8),
        (0x7e0, 0x8_77f8),
        (0x7e4, 0x14_ef60), // 1372 MHz
        (0x7e8, 0x14_ef60),
        (0x7ec, 0x8_77f8),
        (0x7f0, 0x8_77f8),
        (0x7f4, 0x3),
        (0x7f8, 0x8_3d60),
        (0x800, 0x8_3d60),
        (0x808, 0x8_3d60),
        (0x810, 0x5),
        (0x814, 0xc_5c10),
        (0x818, 0xc_5c10),
        (0x81c, 0xc_5c10),
        (0x820, 0xc_5c10),
        (0x824, 0xc_5c10),
        (0x828, 0xc_5c10),
        (0x82c, 0x3),
        (0x830, 0x3),
        (0x838, 0x3),
        (0x840, 0x3),
        (0x848, 0x3),
        (0x00c, 0x0),
        (0x010, 0x0),
        (0x014, 0x0),
        (0x018, 0x0),
        (0x01c, 0x0),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x20809019 `_nv057530rm` (`NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_INFO`, 10800 bytes).
#[inline(never)]
pub fn clk_domains_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 10800 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 67] = [
        (0x000, 0xff),
        (0x004, 0x3ff),
        (0x008, 0x331),
        (0x00c, 0x38_007f),
        (0x010, 0x3c_0037),
        (0x014, 0x38_0037),
        (0x018, 0x85),
        (0x01c, 0x5),
        (0x024, 0x3e8),
        (0x028, 0xffff_0000),
        (0x030, 0x1_0505),
        (0x034, 0x1),
        (0x038, 0x3f),
        (0x03c, 0x1),
        (0x048, 0x1),
        (0x04c, 0x404),
        (0x060, 0x101),
        (0x068, 0x2a),
        (0x180, 0x1_0606),
        (0x184, 0x2),
        (0x18c, 0xffff_ffff),
        (0x190, 0xff00),
        (0x198, 0x1),
        (0x19c, 0x808),
        (0x1b0, 0x202),
        (0x2d0, 0x505),
        (0x2d4, 0x10),
        (0x2dc, 0x4),
        (0x2e0, 0x100),
        (0x2e8, 0x1),
        (0x2ec, 0x303),
        (0x300, 0xff03),
        (0x420, 0x1_0606),
        (0x424, 0x4),
        (0x42c, 0xffff_ffff),
        (0x430, 0xff00),
        (0x438, 0x1),
        (0x43c, 0x909),
        (0x450, 0x404),
        (0x570, 0x606),
        (0x574, 0x8),
        (0x57c, 0xffff_ffff),
        (0x580, 0xff00),
        (0x588, 0x1),
        (0x58c, 0x705),
        (0x5a0, 0xff05),
        (0x5a4, 0x700),
        (0x6c0, 0x1_0606),
        (0x6c4, 0x10_0000),
        (0x6cc, 0xffff_ffff),
        (0x6d0, 0xff00),
        (0x6d8, 0x1),
        (0x6dc, 0xa0a),
        (0x6f0, 0x606),
        (0x810, 0x303),
        (0x814, 0x8_0000),
        (0x81c, 0xffff_ffff),
        (0x820, 0x021c_ff00),
        (0x960, 0x505),
        (0x964, 0x40),
        (0x96c, 0xffff_ffff),
        (0x970, 0xff00),
        (0x978, 0x1),
        (0x97c, 0x200),
        (0x990, 0xff07),
        (0x998, 0x10),
        (0xab0, 0x303),
    ];
    apply_words(params, &WORDS);
    put(params, 0xab4, 0x20_0000);
    put(params, 0xabc, 0xffff_ffff);
    put(params, 0xac0, 0x3_ff00);
    put(params, 0xc00, 0x1_0303);
    put(params, 0xc04, 0x20);
    put(params, 0xc0c, 0xffff_ffff);
    put(params, 0xc10, 0xff00);
    status::OK
}

/// 0x2080a0a4 `_nv058555rm` (`NV2080_CTRL_CMD_PERF_VPSTATES_GET_INFO`, 67396 bytes):
/// GV100-SXM2-32GB VPStates (Applications Clocks 1290/877 MHz, Boost 1530 MHz).
#[inline(never)]
pub fn perf_vpstates_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 67396 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 34] = [
        (0x000, 0x3),
        (0x004, 0x3ff),
        (0x024, 0x30),
        (0x028, 0xa),
        (0x02c, 0xffff_ffff),
        (0x030, 0xffff_ffff),
        (0x034, 0xffff_ffff),
        (0x038, 0x0904_ffff),
        (0x03c, 0x0103_0002),
        (0x040, 0xffff_ffff),
        (0x044, 0xffff_ffff),
        // VPState 0: Rated TDP / Default Applications Clocks (1290 MHz / 877 MHz)
        (0x04c, 0x303),
        (0x050, 0x050a_0000),
        (0x054, 0x050a_050a),
        (0x058, 0x050a),
        (0x060, 0x036d_0000),
        (0x064, 0x036d_036d),
        (0x068, 0x036d),
        // VPState 1: Boost (1530 MHz)
        (0x154, 0x303),
        (0x158, 0x05fa_0000),
        (0x15c, 0x05fa_05fa),
        (0x160, 0x05fa),
        // VPState 2: Rated TDP copy (1290 MHz)
        (0x25c, 0x303),
        (0x260, 0x050a_0000),
        (0x264, 0x050a_050a),
        (0x268, 0x050a),
        // VPState 3: Max Customer Boost (1530 MHz)
        (0x364, 0x303),
        (0x368, 0x05fa_0000),
        (0x36c, 0x05fa_05fa),
        (0x370, 0x05fa),
        // VPState 4..9 markers
        (0x46c, 0x303),
        (0x574, 0x303),
        (0x67c, 0x303),
        (0x784, 0x303),
    ];
    apply_words(params, &WORDS);
    put(params, 0x88c, 0x303);
    put(params, 0x994, 0x303);
    status::OK
}

/// 0x2080a0a6 `_nv058554rm` (`NV2080_CTRL_CMD_PERF_VPSTATES_GET_CONTROL`, 34720 bytes).
#[inline(never)]
pub fn perf_vpstates_control(params: &mut [u8]) -> NvStatus {
    if params.len() < 34720 {
        return status::INVALID_PARAM_STRUCT;
    }
    let default_flag = get(params, 0x24);
    zero_slice(params);
    put(params, 0x00, if default_flag != 0 { 0xff } else { 0x3 });
    put(params, 0x04, 0x3ff);
    put(params, 0x24, default_flag);
    const WORDS: [(usize, u32); 20] = [
        // VPState 0: 1290 MHz / 877 MHz
        (0x028, 0x303),
        (0x02c, 0x050a_0000),
        (0x030, 0x050a),
        (0x034, 0x036d_0000),
        (0x038, 0x036d),
        // VPState 1: 1530 MHz
        (0x0b0, 0x303),
        (0x0b4, 0x05fa_0000),
        (0x0b8, 0x05fa),
        // VPState 2: 1290 MHz
        (0x138, 0x303),
        (0x13c, 0x050a_0000),
        (0x140, 0x050a),
        // VPState 3: 1530 MHz
        (0x1c0, 0x303),
        (0x1c4, 0x05fa_0000),
        (0x1c8, 0x05fa),
        (0x248, 0x303),
        (0x2d0, 0x303),
        (0x358, 0x303),
        (0x3e0, 0x303),
        (0x468, 0x303),
        (0x4f0, 0x303),
    ];
    apply_words(params, &WORDS);
    status::OK
}

fn resolve_p0_clock_khz(clocks: Option<VbiosP0Clocks>) -> (u32, u32, u32, u32) {
    const DEFAULT_MIN_KHZ: u32 = 0x2_0f58; // 135 MHz
    const DEFAULT_MAX_KHZ: u32 = 0x17_5890; // 1530 MHz
    const DEFAULT_NOM_KHZ: u32 = 0x8_77f8; // 555 MHz
    const DEFAULT_MCLK_KHZ: u32 = 0xd_61c8; // 877 MHz

    let Some(c) = clocks else {
        return (
            DEFAULT_MIN_KHZ,
            DEFAULT_MAX_KHZ,
            DEFAULT_NOM_KHZ,
            DEFAULT_MCLK_KHZ,
        );
    };
    let gpc_max_khz = if c.p0_gpc_max_khz != 0 {
        c.p0_gpc_max_khz
            .max(c.boost_gpc_khz)
            .max(c.cuda_max_gpc_khz)
    } else if c.boost_gpc_khz != 0 || c.cuda_max_gpc_khz != 0 {
        c.boost_gpc_khz.max(c.cuda_max_gpc_khz)
    } else {
        DEFAULT_MAX_KHZ
    };
    let gpc_min_khz = DEFAULT_MIN_KHZ.min(gpc_max_khz);
    let gpc_nom_khz = DEFAULT_NOM_KHZ.clamp(gpc_min_khz, gpc_max_khz);
    let mclk_khz = if c.p0_mclk_khz != 0 {
        c.p0_mclk_khz
    } else {
        DEFAULT_MCLK_KHZ
    };
    (gpc_min_khz, gpc_max_khz, gpc_nom_khz, mclk_khz)
}

fn khz_to_mhz_u16(khz: u32, fallback: u16) -> u16 {
    if khz == 0 {
        return fallback;
    }
    u16::try_from(khz / 1000)
        .ok()
        .filter(|&mhz| mhz != 0)
        .unwrap_or(fallback)
}

fn resolve_vpstate_mhz(clocks: Option<VbiosP0Clocks>) -> (u16, u16, u16, u16) {
    let Some(c) = clocks else {
        return (1290, 1530, 1530, 877);
    };
    let (_, gpc_max_khz, _, mclk_khz) = resolve_p0_clock_khz(Some(c));
    let base_khz = if c.base_gpc_khz != 0 {
        c.base_gpc_khz
    } else {
        c.boost_gpc_khz
    };
    // Stock gives each row its own clock, also a boost clock below the rated one. The decoder of
    // table 2.0 raises it before this; Maxwell's table 1.0 comes here as the VBIOS has it.
    let boost_khz = if c.boost_gpc_khz != 0 {
        c.boost_gpc_khz
    } else {
        base_khz
    };
    let base_mhz = khz_to_mhz_u16(base_khz, 1290);
    let boost_mhz = khz_to_mhz_u16(boost_khz, 1530);
    let max_mhz = khz_to_mhz_u16(gpc_max_khz, boost_mhz)
        .max(boost_mhz)
        .max(base_mhz);
    let mclk_mhz = khz_to_mhz_u16(mclk_khz, 877);
    (base_mhz, boost_mhz, max_mhz, mclk_mhz)
}

fn write_pstate_p0_clocks(params: &mut [u8], gpc_base: usize, clocks: VbiosP0Clocks) {
    let (gpc_min_khz, gpc_max_khz, gpc_nom_khz, mclk_khz) = resolve_p0_clock_khz(Some(clocks));
    put(params, gpc_base, gpc_min_khz);
    put(params, gpc_base + 4, gpc_min_khz);
    put(params, gpc_base + 8, gpc_max_khz);
    put(params, gpc_base + 12, gpc_max_khz);
    put(params, gpc_base + 16, gpc_nom_khz);
    put(params, gpc_base + 20, gpc_nom_khz);
    let mclk_base = gpc_base + 0x38;
    for i in 0..6 {
        put(params, mclk_base + i * 4, mclk_khz);
    }
}

fn write_vpstate_clocks(
    params: &mut [u8],
    first_entry: usize,
    entry_stride: usize,
    slot_stride: usize,
    value_count: usize,
    clocks: VbiosP0Clocks,
    customer_boost_in_entry_one: bool,
) {
    let (base_mhz, boost_mhz, max_mhz, mclk_mhz) = resolve_vpstate_mhz(Some(clocks));
    // GV100 lists the customer maximum in entry 1 (`0x3f = 1`) and the turbo clock in entry 3
    // (`0x3e = 3`). Pascal VPState 2.0 does the same in the info table only.
    let (entry_one, entry_three) = if customer_boost_in_entry_one {
        (khz_to_mhz_u16(clocks.cuda_max_gpc_khz, max_mhz), boost_mhz)
    } else {
        (boost_mhz, max_mhz)
    };
    let targets = [
        (0usize, 0usize, base_mhz),
        (0usize, 2usize, mclk_mhz),
        (1usize, 0usize, entry_one),
        (2usize, 0usize, base_mhz),
        (3usize, 0usize, entry_three),
    ];
    for &(entry, slot, mhz) in &targets {
        let base = first_entry + entry * entry_stride + 6 + slot * slot_stride;
        for k in 0..value_count {
            put16(params, base + k * 2, mhz);
        }
    }
}

/// `0x2080a0a7` (`NV2080_CTRL_CMD_PERF_PSTATES_GET_INFO`, 14988 bytes) scaled to parsed
/// PROM VBIOS P0/VPSTATE clocks when available, falling back to `perf_pstates_info`.
#[inline(never)]
pub fn perf_pstates_info_with_clocks(clocks: Option<VbiosP0Clocks>, params: &mut [u8]) -> NvStatus {
    let st = perf_pstates_info(params);
    if st == status::OK
        && let Some(c) = clocks
    {
        write_pstate_p0_clocks(params, 0x5a0, c);
    }
    st
}

/// `0x2080a0a8` (`NV2080_CTRL_CMD_PERF_PSTATES_GET_STATUS`, 19724 bytes) scaled to parsed
/// PROM VBIOS P0/VPSTATE clocks when available, falling back to `perf_pstates_status`.
#[inline(never)]
pub fn perf_pstates_status_with_clocks(
    clocks: Option<VbiosP0Clocks>,
    params: &mut [u8],
) -> NvStatus {
    let st = perf_pstates_status(params);
    if st == status::OK
        && let Some(c) = clocks
    {
        write_pstate_p0_clocks(params, 0x750, c);
    }
    st
}

/// `0x2080a0a4` with VBIOS clocks in the standard VPState order.
pub fn perf_vpstates_info_with_clocks(
    clocks: Option<VbiosP0Clocks>,
    params: &mut [u8],
) -> NvStatus {
    perf_vpstates_with_clocks(clocks, true, false, params)
}

/// `0x2080a0a6` with VBIOS clocks in the standard VPState order.
pub fn perf_vpstates_control_with_clocks(
    clocks: Option<VbiosP0Clocks>,
    params: &mut [u8],
) -> NvStatus {
    perf_vpstates_with_clocks(clocks, false, false, params)
}

#[inline(never)]
pub(crate) fn perf_vpstates_with_clocks(
    clocks: Option<VbiosP0Clocks>,
    info: bool,
    customer_boost_in_entry_one: bool,
    params: &mut [u8],
) -> NvStatus {
    let (st, first, stride, slot, count) = if info {
        (perf_vpstates_info(params), 0x4c, 0x108, 8, 4)
    } else {
        (perf_vpstates_control(params), 0x28, 0x88, 4, 2)
    };
    if st == status::OK
        && let Some(clocks) = clocks
    {
        write_vpstate_clocks(
            params,
            first,
            stride,
            slot,
            count,
            clocks,
            customer_boost_in_entry_one,
        );
    }
    st
}

/// 0x2080a060 `_nv058420rm` (`NV2080_CTRL_CMD_PERF_GET_PSTATES20_DATA` /
/// boost clock info, 28 bytes).
#[inline(never)]
pub fn perf_pstates20_boost(params: &mut [u8]) -> NvStatus {
    if params.len() < 28 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 6] = [
        (0x00, 0x27),
        (0x04, 0x1),
        (0x08, 0x1_0e00),
        (0x0c, 0xa),
        (0x10, 0x38_0037),
        (0x18, 0x11),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// `0x20809001` on a Tesla P40 (ALL, PROGRAMMABLE_ONLY) [O]. `0x20809019` and `0x2080a060`
/// repeat them, also on a Tesla P4 [O].
pub const TESLA_CLK_DOMAINS_ALL: u32 = 0x2d_d030;
/// See [`TESLA_CLK_DOMAINS_ALL`].
pub const TESLA_CLK_DOMAINS_PROGRAMMABLE: u32 = 0x29_d010;

/// `0x2080a060` on a Tesla P40 and P4: stock's words [O], with the programmable domain mask of
/// `0x20809019` at 0x10.
#[inline(never)]
pub fn perf_pstates20_boost_tesla(params: &mut [u8]) -> NvStatus {
    if params.len() < 28 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 6] = [
        (0x00, 0x27),
        (0x04, 0x101),
        (0x08, 0x1_0e00),
        (0x0c, 0x4),
        (0x10, TESLA_CLK_DOMAINS_PROGRAMMABLE),
        (0x18, 0x1010),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// The `0x20809019` words that are the same in the P40 and P4 captures and are not read from the
/// VBIOS here. Row `i` starts at `0x30 + 0x150 * i`, its domain at +4.
#[rustfmt::skip]
const TESLA_CLK_DOMAINS_WORDS: [(usize, u32); 55] = [
    (0x000, 0xff), (0x004, 0x1ff), (0x008, 0x231), (0x00c, 0x39_d050),
    (0x010, TESLA_CLK_DOMAINS_ALL), (0x014, TESLA_CLK_DOMAINS_PROGRAMMABLE),
    (0x018, 0x85), (0x01c, 0x5), (0x024, 0x3e8), (0x028, 0xffff_0000),
    (0x030, 0x1_0505), (0x034, 0x1000), (0x03c, 0x1), (0x060, 0x101), (0x068, 0xa),
    (0x180, 0x1_0606), (0x184, 0x4000), (0x18c, 0xffff_ffff), (0x190, 0xff00), (0x1b0, 0x202),
    (0x2d0, 0x505), (0x2d4, 0x10), (0x2dc, 0x4), (0x2e0, 0x100), (0x300, 0xff03), (0x308, 0x100),
    (0x420, 0x1_0606), (0x424, 0x8000), (0x42c, 0xffff_ffff), (0x430, 0xff00), (0x450, 0x404),
    (0x570, 0x606), (0x574, 0x1_0000), (0x57c, 0xffff_ffff), (0x580, 0xff00), (0x5a0, 0xff05),
    (0x5a4, 0x700),
    (0x6c0, 0x303), (0x6c4, 0x10_0000), (0x6cc, 0xffff_ffff),
    (0x810, 0x303), (0x814, 0x8_0000), (0x81c, 0xffff_ffff),
    (0x960, 0x505), (0x964, 0x40), (0x96c, 0xffff_ffff), (0x970, 0xff00),
    (0x990, 0xff06), (0x998, 0x10),
    (0xab0, 0x606), (0xab4, 0x20_0000), (0xabc, 0xffff_ffff), (0xac0, 0xff00), (0xae0, 0xff00),
    (0xae4, 0x200),
];

/// `0x20809019` on a Tesla P40 and P4. The word at 0x38 is the mask of active GPCs
/// (`_nv020497rm` -> `_nv018499rm`), the row word at +0x18 the mask of voltage rails
/// (`_nv012596rm`).
#[inline(never)]
pub fn clk_domains_info_tesla(
    clocks: &VbiosTeslaClocks,
    gpc_mask: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 10800 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    apply_words(params, &TESLA_CLK_DOMAINS_WORDS);
    put(params, 0x38, gpc_mask);
    for (row, &programming) in clocks.programming.iter().enumerate() {
        let entry = 0x30 + 0x150 * row;
        // Rows 5 and 6 are the fixed NVDCLK and PWRCLK.
        if row == 5 || row == 6 {
            continue;
        }
        put(params, entry + 0x18, clocks.rail_mask);
        put(params, entry + 0x1c, u32::from(programming));
    }
    for (row, &mhz) in [5usize, 6].iter().zip(&clocks.fixed_mhz) {
        put(
            params,
            0x30 + 0x150 * row + 0x10,
            u32::from(mhz) << 16 | 0xff00,
        );
    }
    status::OK
}

/// Domain types for `0x2080901b` (`CLK_DOMAIN_30_MASTER = 5`, `CLK_DOMAIN_30_SLAVE = 6`,
/// `CLK_DOMAIN_3X_FIXED = 3`), matching `TESLA_CLK_DOMAINS_WORDS`.
const TESLA_CLK_DOMAIN_TYPES: [u8; 9] = [5, 6, 5, 6, 6, 3, 3, 5, 6];

/// `0x2080901b` (`NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_CONTROL`, 1980 B) on Tesla P4/P40:
/// stock `_nv057529rm` -> `_nv012623rm` -> `_nv020300rm` -> `_nv017919rm` (writes `params[0] =
/// 0xff`, validates input `objMask` at `params[4..8]` against `0x1ff` returning `INVALID_DATA` on
/// out-of-range bits, loops requested slots via `_nv012622rm` `(slot + 1) * 0x3c`) ->
/// `_nv020252rm` (`entry[0..2] = [type, type]`) and `_nv020249rm` (for programmable types 5/6,
/// copies 40 zero delta bytes into `entry[0x08..0x30]`; fixed type 3 leaves `entry[0x08..0x30]`
/// untouched). `_nv020300rm` then writes header flags (`0x08..0x0e = [0, 0, 1, 1, 0, 0]`,
/// `0x38 = 0`, from `_nv019963rm`) and 40 zero global delta bytes at `0x10..0x38`.
#[inline(never)]
pub fn clk_domains_control_tesla(params: &mut [u8]) -> NvStatus {
    if params.len() != 1980 {
        return status::INVALID_PARAM_STRUCT;
    }
    params[0] = 0xff;
    let req_mask = get(params, 4);
    let active_mask = (1u32 << TESLA_CLK_DOMAIN_TYPES.len()) - 1;
    if req_mask & !active_mask != 0 {
        return status::INVALID_DATA;
    }
    for (slot, &kind) in TESLA_CLK_DOMAIN_TYPES.iter().enumerate() {
        if (req_mask & (1u32 << slot)) == 0 {
            continue;
        }
        let at = (slot + 1) * 0x3c;
        params[at] = kind;
        params[at + 1] = kind;
        if kind != 3 {
            zero_slice(&mut params[at + 0x08..at + 0x30]);
        }
    }
    params[0x08] = 0;
    params[0x09] = 0;
    params[0x0a] = 1;
    params[0x0b] = 1;
    params[0x0c] = 0;
    params[0x0d] = 0;
    zero_slice(&mut params[0x10..0x38]);
    params[0x38] = 0;
    status::OK
}

const fn is_master_clk_prog_kind(kind: u8) -> bool {
    kind == 3 || kind == 4
}

/// Writes master clock-programming slave entries (`kind == 3` 2-byte ratio slots at `ratio_off`,
/// else 4-byte table slots at `table_off`) after filling the unused slot range with `0xff`.
fn write_clk_prog_slaves(
    e: &mut [u8],
    ratio_off: usize,
    table_off: usize,
    kind: u8,
    prog: &[u8],
    scnt: usize,
) {
    if kind == 3 {
        crate::le::idx::fill(&mut e[ratio_off..ratio_off + MAX_CLK_PROG_SLAVES * 2], 0xff);
        for s in 0..scnt {
            let b = CLK_PROG_SLAVES_OFF + s * 3;
            (e[ratio_off + s * 2], e[ratio_off + s * 2 + 1]) = (prog[b], prog[b + 1]);
        }
    } else {
        crate::le::idx::fill(&mut e[table_off..table_off + MAX_CLK_PROG_SLAVES * 4], 0xff);
        for s in 0..scnt {
            let (off, b) = (table_off + s * 4, CLK_PROG_SLAVES_OFF + s * 3);
            (e[off], e[off + 1], e[off + 2], e[off + 3]) = (prog[b], 0, prog[b + 1], prog[b + 2]);
        }
    }
}

/// `0x2080901d` (`NV2080_CTRL_CMD_CLK_CLK_PROGS_GET_INFO`, 32680 B) on Tesla P4/P40 from VBIOS
/// Clock Programming Table 1.0 (`_nv057561rm` -> `_nv012784rm` -> `_nv017920rm` -> `_nv012786rm`
/// -> `_nv020757rm` / `_nv020755rm` / `_nv020777rm` / `_nv020778rm` / `_nv020779rm`, plus VF
/// index flattening `_nv012493rm` -> `_nv020729rm`).
#[inline(never)]
pub fn clk_progs_info_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 32_680 {
        return status::INVALID_PARAM_STRUCT;
    }
    let count = usize::from(clocks.clk_prog_count).min(MAX_CLK_PROGS);
    let scnt = usize::from(clocks.clk_prog_slave_count).min(MAX_CLK_PROG_SLAVES);
    let vfcnt = usize::from(clocks.clk_prog_vf_count).min(3);
    if !clocks.clk_progs_read || count == 0 {
        return status::NOT_SUPPORTED;
    }
    params[0] = 0xff;
    for w in 0..8usize {
        let rem = count.saturating_sub(w * 32);
        let mask = if rem >= 32 {
            u32::MAX
        } else {
            (1u32 << rem) - 1
        };
        put(params, 4 + w * 4, mask);
    }
    (params[0x24], params[0x25], params[0x26]) = (scnt as u8, vfcnt as u8, 0);
    for idx in 0..count {
        let prog = &clocks.clk_progs[idx];
        let kind = prog[0];
        let source = prog[1] & 0x7;
        let e = &mut params[0x28 + idx * 0x80..0x28 + (idx + 1) * 0x80];
        (e[0], e[1], e[4]) = (kind, kind, source);
        (e[6], e[7], e[8], e[9]) = (prog[2], prog[3], prog[4], prog[5]);
        if is_master_clk_prog_kind(kind) {
            e[0x0d] = prog[1] >> 7;
            crate::le::idx::fill(&mut e[0x0e..0x26], 0xff);
            for v in 0..vfcnt {
                let vo = 0x0e + v * 6;
                (e[vo], e[vo + 1]) = (prog[6 + v], 0);
            }
            e[0x26] = source;
            let p2 = crate::le::idx::u32(prog, 9);
            let p3 = crate::le::idx::u32(prog, 13);
            // Stock `_nv020765rm` asserts `p3 * 10_000 <= 0xfffefff` and stores `(prod >> 12) as u16` without clamping.
            let delta_uv = ((u64::from(p3) * 10_000) >> 12) as u16;
            put(e, 0x28, p2);
            put(e, 0x2c, p3);
            put(e, 0x30, u32::from(delta_uv));
            write_clk_prog_slaves(e, 0x35, 0x36, kind, prog, scnt);
        }
    }
    let mut next_vf = 0u16;
    'vf: for dom in [0usize, 2, 7] {
        let first = usize::from(clocks.programming[dom] & 0xff);
        let last = usize::from(clocks.programming[dom] >> 8);
        if first > last || last >= count {
            continue;
        }
        let mut prev_mhz = 0u16;
        for idx in first..=last {
            let prog = &clocks.clk_progs[idx];
            if !is_master_clk_prog_kind(prog[0]) {
                continue;
            }
            let (source, max_mhz, step_mhz) =
                (prog[1] & 0x7, crate::le::idx::u16(prog, 2), prog[5]);
            let pts = match source {
                2 => 80u16,
                0 if step_mhz > 0 && max_mhz > prev_mhz => {
                    (max_mhz - prev_mhz - 1) / u16::from(step_mhz) + 1
                }
                _ => 1,
            };
            let e = &mut params[0x28 + idx * 0x80..0x28 + (idx + 1) * 0x80];
            for v in 0..vfcnt {
                if prog[6 + v] == 0xff {
                    continue;
                }
                if usize::from(next_vf) + usize::from(pts) > MAX_CLK_PROGS {
                    break 'vf;
                }
                let vo = 0x0e + v * 6;
                crate::le::idx::put_u16(e, vo + 2, next_vf);
                crate::le::idx::put_u16(e, vo + 4, next_vf + pts - 1);
                next_vf += pts;
            }
            prev_mhz = max_mhz;
        }
    }
    status::OK
}

/// `0x2080901f` (`NV2080_CTRL_CMD_CLK_CLK_PROGS_GET_CONTROL`, 19416 B) on Tesla P4/P40 from VBIOS
/// Clock Programming Table 1.0 (`_nv057560rm` -> `_nv017919rm` -> `_nv012210rm` -> `_nv012783rm`
/// -> `_nv020754rm` / `_nv020752rm` / `_nv020768rm` / `_nv020769rm` / `_nv020770rm`).
#[inline(never)]
pub fn clk_progs_control_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 19_416 {
        return status::INVALID_PARAM_STRUCT;
    }
    let count = usize::from(clocks.clk_prog_count).min(MAX_CLK_PROGS);
    let scnt = usize::from(clocks.clk_prog_slave_count).min(MAX_CLK_PROG_SLAVES);
    if !clocks.clk_progs_read || count == 0 {
        return status::NOT_SUPPORTED;
    }
    // `_nv017919rm` writes `version = 0xff` (`_nv017926rm`) before importing/validating `objMask`.
    params[0] = 0xff;
    // `_nv018047rm` masks off unused bit 255 in word 7 before `_nv018067rm` subset check (`0x25`).
    for w in 0..8usize {
        let req =
            crate::le::idx::u32(params, 4 + w * 4) & if w == 7 { 0x7fff_ffff } else { u32::MAX };
        let rem = count.saturating_sub(w * 32);
        let valid = if rem >= 32 {
            u32::MAX
        } else {
            (1u32 << rem) - 1
        };
        if (req & !valid) != 0 {
            return status::INVALID_DATA;
        }
    }
    for idx in 0..count {
        if (crate::le::idx::u32(params, 4 + (idx / 32) * 4) >> (idx % 32)) & 1 == 0 {
            continue;
        }
        let prog = &clocks.clk_progs[idx];
        let kind = prog[0];
        let e = &mut params[0x24 + idx * 0x4c..0x24 + (idx + 1) * 0x4c];
        (e[0], e[1]) = (kind, kind);
        if is_master_clk_prog_kind(kind) {
            crate::le::idx::zero(&mut e[0x08..0x30]);
            write_clk_prog_slaves(e, 0x31, 0x32, kind, prog, scnt);
        }
    }
    status::OK
}

/// `NV2080_CTRL_CLK_DOMAIN_*` bit per `clocksHAL == 2` domain (matches `TESLA_CLK_DOMAINS_WORDS`).
const TESLA_CLK_DOMAIN_MASKS: [u32; 9] = [
    0x1000, 0x4000, 0x10, 0x8000, 0x1_0000, 0x10_0000, 0x8_0000, 0x40, 0x20_0000,
];

/// Domains where Pascal forces `bSkipPldivBelowDvcoMin = 1` (`_nv020291rm` / `_nv021164rm`).
const NAFLL_SKIP_PLDIV_DOMAINS: u32 = 0x0001_e05e;

fn clk_gpc_bit(id: u8, hi: u8) -> Option<u32> {
    match id {
        3..=8 => Some(u32::from(id - 3)),
        x if x >= hi && x < hi + 6 => Some(u32::from(x - hi + 6)),
        _ => None,
    }
}

#[rustfmt::skip]
const ADC_REGS: [u32; 11] = [
    0x2_1668, 0, 0, 0, 0x2_1654, 0x2_1658, 0x2_165c, 0x2_1660, 0x2_1664, 0, 0x2_166c,
];

fn adc_fuse_decode(id: u8, rev: u8, raw: u32) -> [u32; 2] {
    #[rustfmt::skip]
    let slope = match (id, rev) {
        (3, 2..) => ((raw & 0x3fff) * 1000) >> 10, (3, _) => ((raw >> 10) & 0xf) * 1000 + (raw & 0x3ff),
        (_, 2..) => ((raw & 0x7ff) * 1000) >> 10, _ => ((raw >> 10) & 1) * 1000 + (raw & 0x3ff),
    };
    #[rustfmt::skip]
    let intercept = match (id, rev) {
        (3, 2..) => (((raw >> 14) & 0x3fff) * 1000) >> 2, (3, 1) => ((raw >> 16) & 0xfff) * 1000 + ((raw >> 14) & 3) * 100,
        (3, 0) => ((raw >> 18) & 0x3ff) * 1000 + ((raw >> 14) & 0xf) * 100, (10, 2..) => (((raw >> 12) & 0x3ff) * 1000) >> 1,
        (10, 1) => ((raw >> 13) & 0x1ff) * 1000 + ((raw >> 12) & 1) * 100, (_, 2..) => (((raw >> 12) & 0x3ff) * 1000) >> 2,
        (_, 1) => ((raw >> 14) & 0xff) * 1000 + ((raw >> 12) & 3) * 100, (_, 0) => ((raw >> 16) & 0x3f) * 1000 + ((raw >> 12) & 0xf) * 10,
    };
    [slope, intercept]
}

/// `0x20808543` (`NV2080_CTRL_CMD_THERM_THERM_MONITORS_GET_INFO`, 76 B) on Tesla P4/P40 from
/// VBIOS Thermal Monitor Table 1.0 (`_nv058635rm` -> `_nv016250rm` -> `_nv017920rm` ->
/// `_nv016248rm`).
#[inline(never)]
pub fn therm_monitors_info_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 76 {
        return status::INVALID_PARAM_STRUCT;
    }
    if !clocks.therm_monitors_read {
        return status::NOT_SUPPORTED;
    }
    // `_nv017920rm` writes `super.type` (`0xff`, `_nv017926rm`) at `+0x00` and `objMask` at
    // `+0x04`, leaving padding bytes `1..4` and inactive monitor slots untouched; `_nv016250rm`
    // writes `utilsClkFreqKhz` at `+0x08` (`0` when mask is empty per `_nv059442rm` `0xa67036`,
    // else fixed `108_000` kHz `XTAL4X` without live `0x13718c` BAR0 readout; stock divergence SD-4857).
    params[0] = 0xff;
    let mask = clocks.therm_monitor_mask;
    let utils_khz = if mask != 0 { PASCAL_UTILSCLK_KHZ } else { 0 };
    put(params, 4, mask);
    put(params, 8, utils_khz);
    for (idx, &[ty, phy]) in clocks.therm_monitors.iter().enumerate() {
        if (mask >> idx) & 1 != 0 {
            let at = 0x0c + idx * 2;
            params[at] = ty;
            params[at + 1] = phy;
        }
    }
    status::OK
}

fn tesla_adc_active(&[slot, rail, id]: &[u8; 3], gpc_mask: u32) -> bool {
    slot < 32 && rail <= 1 && clk_gpc_bit(id, 13).is_none_or(|b| (gpc_mask >> b) & 1 != 0)
}

fn tesla_adc_selected(d: &[u8; 3], gpc_mask: u32, slot_mask: u32) -> bool {
    tesla_adc_active(d, gpc_mask) && (slot_mask >> d[0]) & 1 != 0
}

fn adc_fuse_reg(id: u8) -> u32 {
    ADC_REGS.get(usize::from(id)).copied().unwrap_or(0)
}

fn tesla_adc_obj_mask(clocks: &VbiosTeslaClocks, gpc_mask: u32) -> Result<u32, NvStatus> {
    let devs = clocks.adc_devices();
    let mut obj_mask = 0u32;
    for d in devs.iter().filter(|d| tesla_adc_active(d, gpc_mask)) {
        if d[2] != 3 && adc_fuse_reg(d[2]) == 0 {
            return Err(status::NOT_SUPPORTED);
        }
        obj_mask |= 1u32 << d[0];
    }
    (obj_mask != 0)
        .then_some(obj_mask)
        .ok_or(status::NOT_SUPPORTED)
}

fn tesla_adc_calibrate(
    clocks: &VbiosTeslaClocks,
    gpc_mask: u32,
    slot_mask: u32,
    mut read_bar0: impl FnMut(u32) -> Result<u32, NvStatus>,
    cal: &mut [[u32; 2]; MAX_ADC_DEVICES],
) -> Result<u8, NvStatus> {
    let mut rd = |r, m| {
        let w = read_bar0(r)?;
        let ok = !crate::gpu::bar0_poll::is_pri_fault_word(w) && (m <= 3 || w & m != m);
        ok.then_some(w & m).ok_or(status::NOT_SUPPORTED)
    };
    for slot in cal.iter_mut() {
        *slot = clocks.adc_vbios_cal;
    }
    let fuse_rev = rd(0x2_164c, 0x3)? as u8;
    let base = adc_fuse_decode(3, fuse_rev, rd(0x2_1650, 0x0fff_ffff)?);
    let base_ok = base[0] != 0 && base[1] != 0;
    for (i, d) in clocks.adc_devices().iter().enumerate() {
        if !tesla_adc_selected(d, gpc_mask, slot_mask) {
            continue;
        }
        let (s, ic) = if d[2] == 3 {
            (Some(base[0]), Some(base[1]))
        } else {
            let raw = rd(adc_fuse_reg(d[2]), 0x7f_ffff)?;
            let d = adc_fuse_decode(d[2], fuse_rev, raw);
            let sgn = |m| if raw & m != 0 { -1i32 } else { 1 };
            let s = base[0].checked_add_signed(d[0] as i32 * sgn(0x800));
            (s, base[1].checked_add_signed(d[1] as i32 * sgn(0x40_0000)))
        };
        let (s, ic) = (s.unwrap_or(0), ic.unwrap_or(0));
        if base_ok && s != 0 && ic != 0 {
            cal[i] = [s, ic];
        }
    }
    Ok(fuse_rev)
}

/// `0x208090a0` (`NV2080_CTRL_CMD_CLK_ADC_DEVICES_GET_INFO`, 1704 B) on Tesla P4/P40 from VBIOS
/// ADC Device Table 1.0 (`_nv000181rm`) and GP102/GP104/GP106 BAR0 fuse calibration (`_nv021167rm`).
#[inline(never)]
pub fn clk_adc_devices_info_tesla(
    clocks: &VbiosTeslaClocks,
    gpc_mask: u32,
    read_bar0: impl FnMut(u32) -> Result<u32, NvStatus>,
    params: &mut [u8],
) -> NvStatus {
    (|| -> Result<(), NvStatus> {
        if params.len() < 1704 {
            return Err(status::INVALID_PARAM_STRUCT);
        }
        let obj_mask = tesla_adc_obj_mask(clocks, gpc_mask)?;
        let mut cal = [[0u32; 2]; MAX_ADC_DEVICES];
        let fuse_rev = tesla_adc_calibrate(clocks, gpc_mask, obj_mask, read_bar0, &mut cal)?;
        let gpc_on = |id, hi| clk_gpc_bit(id, hi).is_none_or(|b| (gpc_mask >> b) & 1 != 0);
        zero_slice(params);
        let fl = u32::from(clocks.adc_flags);
        #[rustfmt::skip]
        let hdr = [
            (0x00, 3u32), (0x04, obj_mask), (0x08, 1u32 | (((fl >> 3) & 1) << 8)),
            (0x0c, ((fl >> 4) & 0xf) | ((fl & 7) << 8) | (u32::from(fuse_rev) << 16)),
        ];
        apply_words(params, &hdr);
        let naflls = clocks.nafll_devices();
        for (i, d) in clocks.adc_devices().iter().enumerate() {
            if !tesla_adc_active(d, gpc_mask) {
                continue;
            }
            let [slot, rail, id] = *d;
            let shared = naflls.iter().fold(0u32, |m, n| {
                let hit = (n[6] == slot || n[7] == slot) && n[0] < 32 && n[1] < 9 && n[2] < 32;
                m | (u32::from(hit && gpc_on(n[2], 12)) << (n[2] & 31))
            });
            let at = 0x28 + usize::from(slot) * 0x34;
            let w0 = 0x0101u32 | (u32::from(id) << 16) | ((u32::from(rail) + 1) << 24);
            #[rustfmt::skip]
            let words = [(at, w0), (at + 4, 1), (at + 8, shared), (at + 0x14, cal[i][0]), (at + 0x18, cal[i][1])];
            apply_words(params, &words);
        }
        Ok(())
    })()
    .err()
    .unwrap_or(status::OK)
}

/// `0x208090a2` (`NV2080_CTRL_CMD_CLK_ADC_DEVICES_GET_CONTROL`, 524 B) on Tesla P4/P40 from VBIOS
/// ADC Device Table 1.0 (`_nv057510rm`, `_nv012403rm`, `_nv017919rm`, `_nv012211rm`, `_nv018067rm`,
/// `_nv012401rm`, `_nv012389rm`, `_nv016988rm`, `_nv016989rm`, `_nv000181rm`, `_nv021167rm`).
#[inline(never)]
pub fn clk_adc_devices_control_tesla(
    clocks: &VbiosTeslaClocks,
    gpc_mask: u32,
    read_bar0: impl FnMut(u32) -> Result<u32, NvStatus>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 524 {
        return status::INVALID_PARAM_STRUCT;
    }
    let obj_mask = match tesla_adc_obj_mask(clocks, gpc_mask) {
        Ok(mask) => mask,
        Err(st) => return st,
    };
    // `_nv012403rm` selects `pAdcObjs->super` (`version = 3`, `_nv020139rm`) when input
    // `params[8]` (`bDefault`) is 0 and `superDefault` (`version = 0xff`, `_nv017926rm`) when
    // non-zero. `_nv017919rm` writes `params[0]` then imports input `super.objMask` at
    // `params[4..8]` (`_nv012211rm` -> `_nv018067rm`), rejecting bits outside `obj_mask` with
    // `NV_ERR_INVALID_DATA` without modifying `params[4..8]` or `params[8..12]`.
    let version = if params[8] == 0 { 3 } else { 0xff };
    let req_mask = crate::le::idx::u32(params, 4);
    if (req_mask & !obj_mask) != 0 {
        params[0] = version;
        return status::INVALID_DATA;
    }
    if req_mask == 0 {
        params[0] = version;
        return status::OK;
    }
    let mut cal = [[0u32; 2]; MAX_ADC_DEVICES];
    // stock divergence SD-4518: recalibrates live BAR0 fuses; maps BAR0/PRI errors to NOT_SUPPORTED.
    if tesla_adc_calibrate(clocks, gpc_mask, req_mask, read_bar0, &mut cal).is_err() {
        return status::NOT_SUPPORTED;
    }
    params[0] = version;
    // `_nv012401rm` indexes entries at `0x0c + slot * 0x10`; V10 subclass `_nv012389rm` calls
    // `_nv016988rm` -> `_nv016989rm` (`super.type`, `type` = V10, `overrideMode = 1` `USE_HW_REQ`)
    // then copies 12 B `[0, slope, intercept]` (`dev[0x78..0x84]`) into `entry[0x04..0x10]`,
    // leaving `entry[3]` and unrequested slots untouched.
    for (i, d) in clocks.adc_devices().iter().enumerate() {
        if !tesla_adc_selected(d, gpc_mask, req_mask) {
            continue;
        }
        let at = 0x0c + usize::from(d[0]) * 0x10;
        (params[at], params[at + 1], params[at + 2]) = (1, 1, 1);
        let words = [(at + 4, 0), (at + 8, cal[i][0]), (at + 12, cal[i][1])];
        apply_words(params, &words);
    }
    status::OK
}

fn tesla_nafll_masks(clocks: &VbiosTeslaClocks, gpc_mask: u32) -> (u32, u32, u32) {
    let devs = clocks.nafll_devices();
    let (mut obj_mask, mut lut_mask, mut lut_sec_mask) = (0u32, 0u32, 0u32);
    for dev in devs {
        if dev[0] >= 32 || usize::from(dev[1]) >= TESLA_CLK_DOMAIN_MASKS.len() {
            continue;
        }
        let gpc_bit = clk_gpc_bit(dev[2], 12);
        if gpc_bit.is_some_and(|b| (gpc_mask & (1u32 << b)) == 0) {
            continue;
        }
        let bit = 1u32 << u32::from(dev[0]);
        obj_mask |= bit;
        if gpc_bit.is_some() {
            lut_mask |= bit;
        } else if matches!(dev[2], 9 | 18 | 19) {
            lut_sec_mask |= bit;
        } else {
            lut_mask |= bit;
            lut_sec_mask |= bit;
        }
    }
    (obj_mask, lut_mask, lut_sec_mask)
}

/// `0x208090b0` (`NV2080_CTRL_CMD_CLK_NAFLL_DEVICES_GET_INFO`, 928 B) on Tesla P4/P40 from VBIOS
/// NAFLL Device Table 1.0 (`_nv057554rm`, `_nv000238rm`, `_nv020610rm`, `_nv046524rm`).
#[inline(never)]
pub fn clk_nafll_devices_info_tesla(
    clocks: &VbiosTeslaClocks,
    gpc_mask: u32,
    params: &mut [u8],
) -> NvStatus {
    use crate::gpu::gp100_clock_domains::{UNITS_BYTES, UNITS_FIRST, UNIT_STRIDE};
    if params.len() < UNITS_BYTES {
        return status::INVALID_PARAM_STRUCT;
    }
    let (obj_mask, lut_mask, lut_sec_mask) = tesla_nafll_masks(clocks, gpc_mask);
    if obj_mask == 0 {
        return status::NOT_SUPPORTED;
    }
    let devs = clocks.nafll_devices();
    zero_slice(params);
    #[rustfmt::skip]
    let hdr = [
        (0x00, 1), (0x04, obj_mask),
        (0x08, (80u32 << 24) | u32::from(clocks.nafll_max_overlay_slew)),
        (0x0c, 10_000), (0x10, 450_000), (0x14, lut_mask), (0x18, lut_sec_mask),
    ];
    apply_words(params, &hdr);
    for dev in devs {
        if dev[0] >= 32 || (obj_mask & (1u32 << u32::from(dev[0]))) == 0 {
            continue;
        }
        let at = UNITS_FIRST + usize::from(dev[0]) * UNIT_STRIDE;
        let w = [
            0x0101u32 | (u32::from(dev[2]) << 16) | (u32::from(dev[3]) << 24),
            u32::from(dev[4]) | (1u32 << 8) | (u32::from(dev[5]) << 16),
            u32::from(crate::le::idx::u16(dev, 12)) | (1u32 << 16),
            TESLA_CLK_DOMAIN_MASKS[usize::from(dev[1])],
            crate::le::idx::u32(dev, 6),
            u32::from(dev[10]) | (u32::from(crate::le::idx::u16(dev, 14)) << 16),
        ];
        for (k, word) in w.into_iter().enumerate() {
            put(params, at + k * 4, word);
        }
    }
    status::OK
}

fn freq_ctrl_active(c: &[u8; 46], gpc_mask: u32) -> bool {
    c[0] < 32
        && usize::from(c[1]) < TESLA_CLK_DOMAIN_MASKS.len()
        && clk_gpc_bit(c[2], 12).is_none_or(|b| (gpc_mask >> b) & 1 != 0)
}

fn freq_ctrl_entries_and_mask(clocks: &VbiosTeslaClocks, gpc_mask: u32) -> (&[[u8; 46]], u32) {
    let entries =
        &clocks.freq_controllers[..usize::from(clocks.freq_ctrl_count).min(MAX_FREQ_CONTROLLERS)];
    let mut obj_mask = 0u32;
    for c in entries.iter().filter(|c| freq_ctrl_active(c, gpc_mask)) {
        obj_mask |= 1u32 << u32::from(c[0]);
    }
    (entries, obj_mask)
}

/// `0x20809025` (`NV2080_CTRL_CMD_CLK_CLK_FREQ_CONTROLLERS_GET_INFO`, 6292 B) on Tesla P4/P40
/// from VBIOS Frequency Controller Table 1.0 (`_nv057536rm`, `_nv000184rm`, `_nv012682rm`,
/// `_nv060947rm`, `_nv000276rm`, `_nv020392rm`, `_nv012665rm`).
#[inline(never)]
pub fn clk_freq_controllers_info_tesla(
    clocks: &VbiosTeslaClocks,
    gpc_mask: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 6292 {
        return status::INVALID_PARAM_STRUCT;
    }
    let (entries, obj_mask) = freq_ctrl_entries_and_mask(clocks, gpc_mask);
    if obj_mask == 0 {
        // `_nv019994rm` clears `OBJCLK+0x7f1` when empty; `_nv057536rm` returns OK untouched.
        return status::OK;
    }
    zero_slice(params);
    (params[0], params[0x10], params[0x11]) = (0xff, 0, clocks.freq_ctrl_continuous);
    put(params, 0x04, obj_mask);
    put(params, 0x0c, u32::from(clocks.freq_ctrl_sampling_ms));
    for c in entries.iter().filter(|c| freq_ctrl_active(c, gpc_mask)) {
        let at = 0x14 + usize::from(c[0]) * 0xc4;
        (params[at], params[at + 1]) = (1, 1);
        crate::le::idx::copy(&mut params[at + 2..at + 38], &c[2..38]);
    }
    status::OK
}

/// `0x208090b2` (`NV2080_CTRL_CMD_CLK_NAFLL_DEVICES_GET_CONTROL`, 236 B) on Tesla P4/P40 from
/// VBIOS NAFLL Device Table 1.0 (`_nv057553rm`, `_nv012705rm`, `_nv017919rm`, `_nv012211rm`,
/// `_nv018067rm`, `_nv012704rm`, `_nv046521rm`, `_nv046522rm`, `_nv000238rm`).
#[inline(never)]
pub fn clk_nafll_devices_control_tesla(
    clocks: &VbiosTeslaClocks,
    gpc_mask: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 236 {
        return status::INVALID_PARAM_STRUCT;
    }
    let (obj_mask, _, _) = tesla_nafll_masks(clocks, gpc_mask);
    // `_nv057553rm` gates only on `OBJCLK+0x7e5` (`nafll_read`, checked by the caller) and then
    // dispatches `_nv017919rm` directly even when `obj_mask == 0`: `_nv020625rm` writes
    // `super.version = 1` and `_nv012211rm` -> `_nv018067rm` validates `req_mask` against
    // `obj_mask` (`OK` for `req_mask == 0`, `NV_ERR_INVALID_DATA` for any nonzero bit).
    params[0] = 1;
    let req_mask = crate::le::idx::u32(params, 4);
    if (req_mask & !obj_mask) != 0 {
        return status::INVALID_DATA;
    }
    // `_nv012704rm` indexes entries at `0x09 + slot * 7`; `_nv046521rm` -> `_nv046522rm` writes
    // `super.type` (`_nv018077rm`) and `type` (both V10 = 1) plus `lutDevice.overrideMode = 0`
    // (`USE_NONE`), leaving `entry[3..7]` and unrequested slots untouched (`_nv018110rm`).
    for slot in 0..32usize {
        if (req_mask & (1u32 << slot)) == 0 {
            continue;
        }
        let at = 9 + slot * 7;
        params[at] = 1;
        params[at + 1] = 1;
        params[at + 2] = 0;
    }
    status::OK
}

/// `0x2080a0b3` (`NV2080_CTRL_CMD_PERF_VFE_VARS_GET_CONTROL`, `8,200` B = `0x28 + 255 * 0x20`)
/// from VBIOS VFE Table 3.0 (`_nv058547rm` -> `_nv016532rm` -> `_nv060322rm` -> `_nv017919rm`).
#[inline(never)]
pub fn perf_vfe_vars_control_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 0x2008 {
        return status::INVALID_PARAM_STRUCT;
    }
    for b in 0..32usize {
        if (params[4 + b] & !clocks.vfe_var_mask[b]) != 0 {
            return status::INVALID_ARGUMENT;
        }
    }
    params[0] = 0xff;
    for b in 0..32usize {
        let req_b = params[4 + b];
        if req_b == 0 {
            continue;
        }
        for bit in 0..8usize {
            let idx = b * 8 + bit;
            if (req_b & (1u8 << bit)) == 0 || idx >= MAX_VFE_VARS {
                continue;
            }
            let at = 0x28 + idx * 0x20;
            let row = &clocks.vfe_vars[idx];
            let rm_type = row[0];
            params[at] = rm_type;
            params[at + 1] = rm_type;
            crate::le::idx::copy(&mut params[at + 0x04..at + 0x0c], &row[1..9]);
            if !matches!(rm_type, 0x02 | 0x03) {
                if rm_type == 0x12 {
                    crate::le::idx::zero(&mut params[at + 0x0c..at + 0x18]);
                } else {
                    crate::le::idx::zero(&mut params[at + 0x0d..at + 0x0f]);
                    crate::le::idx::zero(&mut params[at + 0x10..at + 0x18]);
                }
                if rm_type == 0x0b {
                    crate::le::idx::copy(&mut params[at + 0x18..at + 0x1c], &row[9..13]);
                } else if matches!(rm_type, 0x08 | 0x12) {
                    crate::le::idx::copy(&mut params[at + 0x18..at + 0x20], &row[9..17]);
                }
            }
        }
    }
    params[0x26] = clocks.vfe_polling_period_ms;
    status::OK
}

/// `0x20809027` (`NV2080_CTRL_CMD_CLK_CLK_FREQ_CONTROLLERS_GET_CONTROL`, 5520 B) on Tesla P4/P40
/// from VBIOS Frequency Controller Table 1.0 (`_nv057535rm` -> `_nv012678rm` -> `_nv017919rm` ->
/// `_nv012676rm` -> `_nv012662rm` -> `_nv020389rm` -> `_nv018077rm`).
///
/// `_nv017919rm` writes `super.type = 0xff` (`params[0]`) before checking that the caller's E32
/// `objMask` (`params[4..8]`) is a subset of the active mask (`INVALID_DATA` `0x25` otherwise).
/// For each requested slot `s`, `_nv012676rm` indexes `0x10 + s * 0xac` and writes only the exact
/// base and PI 1.0 control fields, leaving unselected slots, `at + 3`, and `at + 0x26..0xac`
/// untouched.
#[inline(never)]
pub fn clk_freq_controllers_control_tesla(
    clocks: &VbiosTeslaClocks,
    gpc_mask: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 5520 {
        return status::INVALID_PARAM_STRUCT;
    }
    let (entries, obj_mask) = freq_ctrl_entries_and_mask(clocks, gpc_mask);
    if obj_mask == 0 {
        // `_nv057535rm` returns NOT_SUPPORTED when `OBJCLK+0x7f1 == 0`.
        return status::NOT_SUPPORTED;
    }
    params[0] = 0xff;
    let caller_mask = crate::le::idx::u32(params, 4);
    if caller_mask & !obj_mask != 0 {
        return status::INVALID_DATA;
    }
    for c in entries
        .iter()
        .filter(|c| freq_ctrl_active(c, gpc_mask) && (caller_mask >> u32::from(c[0])) & 1 != 0)
    {
        let at = 0x10 + usize::from(c[0]) * 0xac;
        (params[at], params[at + 1], params[at + 2]) = (1, 1, 0);
        crate::le::idx::copy(&mut params[at + 0x04..at + 0x0c], &c[38..46]);
        crate::le::idx::copy(&mut params[at + 0x0c..at + 0x22], &c[8..30]);
        crate::le::idx::copy(&mut params[at + 0x22..at + 0x24], &c[32..34]);
        crate::le::idx::copy(&mut params[at + 0x24..at + 0x26], &c[36..38]);
    }
    status::OK
}

/// `0x2080a0b5` (`NV2080_CTRL_CMD_PERF_VFE_EQUS_GET_INFO`, `28,936` B = `0x106 + 2048 * 14` + 2 B)
/// from VBIOS VFE Table 3.0 (`_nv058545rm` -> `_nv060258rm` -> `_nv017920rm` -> `_nv016460rm` ->
/// `_nv060241rm`/`_nv060242rm` + `_nv016429rm`/`_nv016431rm`/`_nv016430rm`).
#[inline(never)]
pub fn perf_vfe_equs_info_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 0x7108 {
        return status::INVALID_PARAM_STRUCT;
    }
    if !clocks.vfe_equs_read {
        return status::NOT_SUPPORTED;
    }
    params[0] = 0xff;
    crate::le::idx::copy(&mut params[4..36], &clocks.vfe_equ_mask);
    params[35] &= 0x7f;
    crate::le::idx::zero(&mut params[36..0x104]);
    for b in 0..32usize {
        let mask_b = clocks.vfe_equ_mask[b];
        if mask_b == 0 {
            continue;
        }
        for bit in 0..8usize {
            let idx = b * 8 + bit;
            if (mask_b & (1u8 << bit)) == 0 || idx >= MAX_VFE_EQUS {
                continue;
            }
            let at = 0x106 + idx * 14;
            let row = &clocks.vfe_equs[idx];
            let rm_type = row[0];
            params[at] = rm_type;
            params[at + 1] = rm_type;
            params[at + 2] = row[1];
            params[at + 4] = row[2];
            params[at + 5] = row[3];
            params[at + 6] = row[4];
            if matches!(rm_type, 1 | 2 | 4) {
                params[at + 10] = row[5];
                params[at + 11] = row[6];
            }
            if matches!(rm_type, 1 | 2) {
                params[at + 12] = row[7];
                params[at + 13] = row[8];
            }
        }
    }
    status::OK
}

/// Row flags of `0x2080a0a7` / `0x2080a0a8` per domain (3 fixed, 5 or 6 a range), the same in
/// both captures.
const TESLA_CLOCK_FLAGS: [u32; 9] = [5, 6, 5, 6, 6, 3, 3, 5, 6];

/// min, max, nominal in the reply unit: kHz, or the link generation for PCIEGENCLK.
fn tesla_clock_row(clocks: &VbiosTeslaClocks, state: usize, domain: usize) -> [u32; 3] {
    let scale = if domain == 8 { 1 } else { 1000 };
    clocks.pstates[state][domain].map(|v| u32::from(v) * scale)
}

/// The per-domain rows of `0x2080a0a7` and `0x2080a0a8` from `base` (stride 0x1c): flags, then
/// the first and second value of min, max and nominal.
#[inline(always)]
fn put_pstate_rows(
    params: &mut [u8],
    base: usize,
    rows: impl Iterator<Item = (u32, [u32; 3], [u32; 3])>,
) {
    for (index, (flags, first, second)) in rows.enumerate() {
        let entry = base + index * 0x1c;
        params[entry] = flags as u8;
        for k in 0..3 {
            put(params, entry + 4 + 8 * k, first[k]);
            put(params, entry + 8 + 8 * k, second[k]);
        }
    }
}

/// One virtual P-state of `0x2080a0a4` (four values per domain) or `0x2080a0a6` (two): 0x0303,
/// and the MHz values from byte 6.
#[inline(always)]
fn put_vpstate<const N: usize>(
    params: &mut [u8],
    entry: usize,
    domains: impl Iterator<Item = [u16; N]>,
) {
    put16(params, entry, 0x0303);
    for (domain, values) in domains.enumerate() {
        for (k, &mhz) in values.iter().enumerate() {
            put16(params, entry + 6 + 2 * (N * domain + k), mhz);
        }
    }
}

/// GV100 emits the physical P2 and P0 ROM slots. A8 selects the rows using its input mask.
#[inline(never)]
pub(crate) fn perf_pstates_gv100(
    clocks: &VbiosTeslaClocks,
    info: bool,
    params: &mut [u8],
) -> NvStatus {
    let (size, stride, first_clock) = if info {
        (14988, 0x1d4, 0x14)
    } else {
        (19724, 0x268, 8)
    };
    if params.len() < size {
        return status::INVALID_PARAM_STRUCT;
    }
    let supported = if clocks.gv100_pstate_flags[0] != 0 {
        0xc
    } else {
        8
    };
    let mask = if info { supported } else { get(params, 4) };
    if mask & !supported != 0 {
        return status::INVALID_ARGUMENT;
    }
    params[0] = 4;
    params[8] = 0x30;
    if info {
        put(params, 4, supported);
    }
    for index in 0..2 {
        let slot = 2 + index;
        if mask & (1 << slot) == 0 {
            continue;
        }
        let base = 0xc + slot * stride;
        params[base] = 3;
        if info {
            put(params, base + 4, 1 << (2 - index * 2));
            put(
                params,
                base + 8,
                u32::from(clocks.gv100_pstate_flags[index]),
            );
            params[base + 0xc] = 0;
            put_u16(params, base + 0xd, 0x03ff);
            put(params, base + 0x10, 0xffff_0000);
        } else {
            params[base + 1] = 3;
        }
        // A8's second programmable limits use the ROM values (stock divergence SD-236).
        let rows = [5, 6, 5, 6, 6, 6, 3, 5, 3, 3]
            .into_iter()
            .enumerate()
            .map(|(domain, class)| {
                let limits = if domain == 9 {
                    [0; 3]
                } else {
                    tesla_clock_row(clocks, index, domain)
                };
                (
                    class,
                    limits,
                    if info || class != 3 { limits } else { [0; 3] },
                )
            });
        put_pstate_rows(params, base + first_clock, rows);
    }
    status::OK
}

/// `0x2080a0a7` on a Tesla P40 and P4 (14988 bytes): P8 in slot 0 and P0 in slot 3 (stride
/// 0x1d4 from 0x0c), per domain from +0x14 (stride 0x1c) flags and min, max, nominal, each
/// twice.
#[inline(never)]
pub fn perf_pstates_info_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 14988 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    #[rustfmt::skip]
    const HEADER: [(usize, u32); 12] = [
        (0x000, 0x4), (0x004, 0x9), (0x008, 0x30),
        (0x00c, 0x3), (0x010, 0x100), (0x014, 0x80), (0x018, 0x3_0000),
        (0x588, 0x3), (0x58c, 0x1), (0x590, 0x80), (0x594, 0x3_0301), (0x598, 0x0303_0000),
    ];
    apply_words(params, &HEADER);
    for (state, base) in [0x20, 0x59c].into_iter().enumerate() {
        let rows = TESLA_CLOCK_FLAGS
            .iter()
            .enumerate()
            .map(|(domain, &flags)| {
                let row = tesla_clock_row(clocks, state, domain);
                (flags, row, row)
            });
        put_pstate_rows(params, base, rows);
    }
    status::OK
}

/// `0x2080a0a8` on a Tesla P40 and P4 (19724 bytes): the same clocks (stride 0x268 from 0x0c,
/// rows from +8), the second of each pair 0 for a fixed clock.
#[inline(never)]
pub fn perf_pstates_status_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 19724 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    apply_words(
        params,
        &[
            (0x000, 0x4),
            (0x004, 0x9),
            (0x008, 0x30),
            (0x00c, 0x303),
            (0x744, 0x303),
        ],
    );
    for (state, base) in [0x14, 0x74c].into_iter().enumerate() {
        let rows = TESLA_CLOCK_FLAGS
            .iter()
            .enumerate()
            .map(|(domain, &flags)| {
                let row = tesla_clock_row(clocks, state, domain);
                (flags, row, if flags == 3 { [0; 3] } else { row })
            });
        put_pstate_rows(params, base, rows);
    }
    status::OK
}

/// `0x2080a0a9` `_nv058502rm` (`NV2080_CTRL_CMD_PERF_PSTATES_GET_CONTROL`, 17676 bytes) on a
/// Tesla P40 and P4 (`PSTATES_30` `_nv015375rm` -> `_nv050914rm` -> `_nv017919rm` -> `_nv015071rm`
/// stride `0x228` from `0x0c`, per-P-state `_nv015060rm` -> `_nv053273rm` -> `_nv050895rm`):
/// validates the caller mask at `+0x04` against `0x9` (slot 0 = P8, slot 3 = P0) before touching
/// `params` (`INVALID_ARGUMENT` on unsupported bits), sets `params[0] = 4` and `params[8] = 0x30`,
/// preserves the caller mask and unrequested slots, writes `[type=3, type=3]` at `+0x00`, each
/// present voltage rail entry (`base + 0x10 + rail * 0x24`: `type = 2`, `+1 = 0`, `+4 = 0` per
/// stock divergence SD-4875, `+12 = 0` offset) for `CLK_DOMAINS_30`, and 9 16-byte clock entries
/// (`[clk_type, min, max, nom]`) from `+0x98` for each requested P-state.
#[inline(never)]
pub fn perf_pstates_control_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    const SIZE: usize = 17676;
    const SUPPORTED_MASK: u32 = 0x9;
    if params.len() < SIZE {
        return status::INVALID_PARAM_STRUCT;
    }
    let mask = get(params, 4);
    if (mask & !SUPPORTED_MASK) != 0 {
        return status::INVALID_ARGUMENT;
    }
    params[0] = 0x04;
    params[8] = 0x30;
    let rails = clocks.rail_mask & 0xf;
    for (state, slot) in [(0usize, 0usize), (1, 3)] {
        if (mask & (1u32 << slot)) == 0 {
            continue;
        }
        let base = 0x0c + slot * 0x228;
        params[base] = 3;
        params[base + 1] = 3;
        for rail in 0..4usize {
            if (rails & (1u32 << rail)) == 0 {
                continue;
            }
            let vent = base + 0x10 + rail * 0x24;
            params[vent] = 2;
            params[vent + 1] = 0;
            // Live PMU/VFE-evaluated nominal voltage (`_nv049911rm` -> `freqToVolt`) is absent on
            // Pascal (stock divergence SD-4875); report 0 uV alongside default 0 uV offset.
            put(params, vent + 4, 0);
            put(params, vent + 12, 0);
        }
        for (domain, &flags) in TESLA_CLOCK_FLAGS.iter().enumerate() {
            let [min, max, nom] = tesla_clock_row(clocks, state, domain);
            let row = base + 0x98 + domain * 0x10;
            params[row] = flags as u8;
            put(params, row + 4, min);
            put(params, row + 8, max);
            put(params, row + 12, nom);
        }
    }
    status::OK
}

/// `0x2080a0a4` on a Tesla P40 and P4 (67396 bytes): the VBIOS's four virtual P-states from 0x4c
/// (stride 0x108), per domain four u16 MHz from byte 6. The words at 0x38 and 0x3c are the
/// table's header bytes 9, 10 and 8, 6, 7, 11. The P40 capture stops at byte 65536; the rest is
/// zero, as `perf_vpstates_info` answers.
#[inline(never)]
pub fn perf_vpstates_info_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 67396 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    let [b6, b7, b8, b9, b10, b11] = clocks.vpstate_selectors.map(u32::from);
    #[rustfmt::skip]
    let header = [
        (0x00, 0x3), (0x04, 0xf), (0x24, 0x30), (0x28, 0xa), (0x2c, 0xffff_ffff),
        (0x30, 0xffff_ffff), (0x34, 0xffff_ffff),
        (0x38, 0xffff | b9 << 16 | b10 << 24),
        (0x3c, b8 | b6 << 8 | b7 << 16 | b11 << 24),
        (0x40, 0xffff_ffff), (0x44, 0xffff_ffff),
    ];
    apply_words(params, &header);
    for (index, domains) in clocks.vpstates.iter().enumerate() {
        let entry = 0x4c + index * 0x108;
        put16(params, entry + 4, 1);
        put_vpstate(params, entry, domains.iter().map(|&mhz| [mhz; 4]));
    }
    status::OK
}

/// `0x2080a0a6` on a Tesla P40 and P4 (34720 bytes): as `perf_vpstates_info_tesla` from 0x28
/// (stride 0x88) with two values per domain; word 0 is 0xff with the input's default flag at
/// 0x24 set, the flag kept.
#[inline(never)]
pub fn perf_vpstates_control_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < 34720 {
        return status::INVALID_PARAM_STRUCT;
    }
    let default_flag = get(params, 0x24);
    zero_slice(params);
    put(params, 0x00, if default_flag == 1 { 0xff } else { 0x3 });
    put(params, 0x04, 0xf);
    put(params, 0x24, default_flag);
    for (index, domains) in clocks.vpstates.iter().enumerate() {
        let entry = 0x28 + index * 0x88;
        put16(params, entry + 4, 1);
        put_vpstate(params, entry, domains.iter().map(|&mhz| [mhz; 2]));
    }
    status::OK
}

/// GP100 (Tesla P100 PCIe 16 GB, 10de:15f8): the clock tables behind nvidia-smi's
/// Applications, Default Applications, Max and Max Customer Boost Clocks, as stock 580.178.04
/// answers them on two such boards (the same on both and on every call) [O]. NVML finds a
/// clock domain's entry in `0x2080a0a7` / `0x2080a0a8` and its slot in the vpstates
/// (`0x2080a0a4` / `0x2080a0a6`) by the domain's position in `0x20809019`, and scales the
/// value by the public domain's percentage (`0x20809064`: GPC2CLK and SYS2CLK at 50 %). The
/// domains are the legacy `NV2080_CTRL_CLK_DOMAIN_*` bits (nvgpu `include/nvgpu/pmu/clk/clk.h`).
/// Stock's answers are recorded up to 16 KiB; past that they are taken as zero.
///
/// `0x20809019` (10800 bytes): stock's words. Ten domains (mask 0x39f050 at 0x0c, ALL 0x2df030
/// and PROGRAMMABLE 0x29f000 at 0x10 / 0x14), one 0x150-byte entry each from 0x30, the domain
/// at entry + 4: GPC2CLK, XBAR2CLK, LTC2CLK, MCLK, SYS2CLK, HUB2CLK, NVDCLK, PWRCLK, DISPCLK,
/// PCIEGENCLK.
#[rustfmt::skip]
const GP100_CLK_DOMAINS_WORDS: [(usize, u32); 71] = [
    (0x000, 0xff), (0x004, 0x3ff), (0x008, 0x131), (0x00c, 0x39_f050), (0x010, 0x2d_f030),
    (0x014, 0x29_f000), (0x018, 0x101), (0x01c, 0x9), (0x024, 0x3e8), (0x028, 0xffff_0000),
    (0x030, 0x1_0505), (0x034, 0x1000), (0x038, 0x3f), (0x03c, 0x1), (0x048, 0x3),
    (0x04c, 0x404), (0x060, 0x101), (0x068, 0x16),
    (0x180, 0x1_0606), (0x184, 0x4000), (0x18c, 0xffff_ffff), (0x190, 0xff00), (0x198, 0x3),
    (0x19c, 0x909), (0x1b0, 0x202),
    (0x2d0, 0x1_0606), (0x2d4, 0x2000), (0x2dc, 0xffff_ffff), (0x2e0, 0xff00), (0x2e8, 0x3),
    (0x2ec, 0xa0a), (0x300, 0x303),
    (0x420, 0x303), (0x424, 0x10), (0x42c, 0x4), (0x430, 0x2cb_0100),
    (0x570, 0x1_0606), (0x574, 0x8000), (0x57c, 0xffff_ffff), (0x580, 0xff00), (0x588, 0x3),
    (0x58c, 0xb0b), (0x5a0, 0x505),
    (0x6c0, 0x606), (0x6c4, 0x1_0000), (0x6cc, 0xffff_ffff), (0x6d0, 0xff00), (0x6d8, 0x3),
    (0x6dc, 0x805), (0x6f0, 0xff06), (0x6f4, 0x800),
    (0x810, 0x303), (0x814, 0x10_0000), (0x81c, 0xffff_ffff), (0x820, 0x258_ff00),
    (0x960, 0x303), (0x964, 0x8_0000), (0x96c, 0xffff_ffff), (0x970, 0x21c_ff00),
    (0xab0, 0x505), (0xab4, 0x40), (0xabc, 0xffff_ffff), (0xac0, 0xff00), (0xac8, 0x3),
    (0xacc, 0x300), (0xae0, 0xff07), (0xae8, 0x20),
    (0xc00, 0x303), (0xc04, 0x20_0000), (0xc0c, 0xffff_ffff), (0xc10, 0x3_ff00),
];

/// `0x20809019` on GP100.
#[inline(never)]
pub fn clk_domains_info_gp100(params: &mut [u8]) -> NvStatus {
    if params.len() < 10800 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    apply_words(params, &GP100_CLK_DOMAINS_WORDS);
    status::OK
}

/// The P0 clocks of `0x2080a0a7` / `0x2080a0a8` on GP100, one entry per `0x20809019` domain in
/// its order: flags (3 fixed, 5 or 6 a range), min, max, nominal (kHz), and the second maximum
/// of the status answer. GPC2CLK's and SYS2CLK's maximum 2657000 at 50 % is the Max Clocks
/// graphics / SM / video 1328 MHz, MCLK's 715000 the memory 715 MHz. PCIEGENCLK's "clock" is
/// the link generation.
#[rustfmt::skip]
const GP100_P0_CLOCKS: [(u32, [u32; 3], u32); 10] = [
    (5, [810_000, 2_657_000, 810_000], 2_657_000),     // GPC2CLK
    (6, [1_544_000, 2_657_000, 1_544_000], 2_607_000), // XBAR2CLK
    (6, [1_544_000, 2_657_000, 1_544_000], 2_556_000), // LTC2CLK
    (3, [715_000; 3], 715_000),                        // MCLK
    (6, [1_670_000, 2_657_000, 1_670_000], 2_379_000), // SYS2CLK
    (6, [810_000, 1_296_000, 810_000], 1_296_000),     // HUB2CLK
    (3, [600_000; 3], 600_000),                        // NVDCLK
    (3, [540_000; 3], 540_000),                        // PWRCLK
    (5, [648_000, 1_080_000, 810_000], 1_080_000),     // DISPCLK
    (3, [3; 3], 3),                                    // PCIEGENCLK
];

/// `0x2080a0a7` on GP100 (14988 bytes): the header GV100's answer has too (one P-state, P0),
/// then per domain from 0x59c (stride 0x1c) flags and min, max, nominal, each twice.
#[inline(never)]
pub fn perf_pstates_info_gp100(params: &mut [u8]) -> NvStatus {
    if params.len() < 14988 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const HEADER: [(usize, u32); 8] = [
        (0x000, 0x4),
        (0x004, 0x8),
        (0x008, 0x30),
        (0x588, 0x3),
        (0x58c, 0x1),
        (0x590, 0x480),
        (0x594, 0x3_ff00),
        (0x598, 0xffff_0000),
    ];
    apply_words(params, &HEADER);
    let rows = GP100_P0_CLOCKS
        .iter()
        .map(|&(flags, khz, _)| (flags, khz, khz));
    put_pstate_rows(params, 0x59c, rows);
    status::OK
}

/// `0x2080a0a8` on GP100 (19724 bytes): as `perf_pstates_info_gp100` from 0x74c, the second
/// of each pair 0 for a fixed clock and the status maximum for a range's maximum.
#[inline(never)]
pub fn perf_pstates_status_gp100(params: &mut [u8]) -> NvStatus {
    if params.len() < 19724 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    apply_words(
        params,
        &[(0x000, 0x4), (0x004, 0x8), (0x008, 0x30), (0x744, 0x303)],
    );
    let rows = GP100_P0_CLOCKS.iter().map(|&(flags, khz, status_max)| {
        let second = if flags == 3 {
            [0; 3]
        } else {
            [khz[0], status_max, khz[2]]
        };
        (flags, khz, second)
    });
    put_pstate_rows(params, 0x74c, rows);
    status::OK
}

/// The seven vpstates of `0x2080a0a4` / `0x2080a0a6` on GP100: per vpstate, per slot (the
/// first six `0x20809019` domains: GPC2CLK, XBAR2CLK, LTC2CLK, MCLK, SYS2CLK, HUB2CLK), the
/// four u16 values of the info answer (MHz; the control carries the first two). Vpstate 0 is
/// the (default) applications clock, 2379 / 715 shown as 1189 / 715 MHz; vpstates 2 and 3
/// (the boost entries of the info header) 2657, shown as 1328 MHz.
#[rustfmt::skip]
const GP100_VPSTATES: [[[u16; 4]; 6]; 7] = {
    const Z: [u16; 4] = [0; 4];
    const B: [u16; 4] = [1544, 1088, 1544, 1544];
    const S: [u16; 4] = [1670, 1215, 1670, 1670];
    [
        [[2379; 4], Z, Z, [715; 4], Z, Z],
        [[2379; 4], Z, Z, Z, Z, Z],
        [[2657; 4], Z, Z, Z, Z, Z],
        [[2657; 4], Z, Z, Z, Z, Z],
        [Z, [810; 4], [810; 4], [715; 4], [810; 4], [810; 4]],
        [Z, B, B, [715; 4], S, [1080; 4]],
        [Z, B, B, [715; 4], S, [1296; 4]],
    ]
};

fn put16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset] = value as u8;
    buf[offset + 1] = (value >> 8) as u8;
}

/// `0x2080a0a4` on GP100 (67396 bytes): version 3, mask 0x7f, stock's header words (counts and
/// the vpstate index of each named vpstate, 0xff none), then from 0x4c (stride 0x108) per
/// vpstate 0x0303 and from byte 6 eight bytes per slot.
#[inline(never)]
pub fn perf_vpstates_info_gp100(params: &mut [u8]) -> NvStatus {
    if params.len() < 67396 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    #[rustfmt::skip]
    const HEADER: [(usize, u32); 11] = [
        (0x00, 0x3), (0x04, 0x7f), (0x24, 0x30), (0x28, 0xa), (0x2c, 0xffff_ffff),
        (0x30, 0xffff_ffff), (0x34, 0xffff_ffff), (0x38, 0x0604_ffff), (0x3c, 0x0302_0001),
        (0x40, 0xffff_ffff), (0x44, 0xffff_ffff),
    ];
    apply_words(params, &HEADER);
    for (index, slots) in GP100_VPSTATES.iter().enumerate() {
        let entry = 0x4c + index * 0x108;
        put_vpstate(params, entry, slots.iter().copied());
    }
    status::OK
}

/// `0x2080a0a6` on GP100 (34720 bytes): version 3 (0xff with the input's default flag at
/// 0x24 set, the flag kept), mask 0x7f, then from 0x28 (stride 0x88) per vpstate 0x0303 and
/// from byte 6 the first two values of each slot. Nothing sets an applications clock here, so
/// both answers carry the default.
#[inline(never)]
pub fn perf_vpstates_control_gp100(params: &mut [u8]) -> NvStatus {
    if params.len() < 34720 {
        return status::INVALID_PARAM_STRUCT;
    }
    let default_flag = get(params, 0x24);
    zero_slice(params);
    put(params, 0x00, if default_flag == 1 { 0xff } else { 0x3 });
    put(params, 0x04, 0x7f);
    if default_flag == 1 {
        put(params, 0x24, 1);
    }
    for (index, slots) in GP100_VPSTATES.iter().enumerate() {
        let entry = 0x28 + index * 0x88;
        put_vpstate(params, entry, slots.iter().map(|v| [v[0], v[1]]));
    }
    status::OK
}

/// Extracts live GPU temperature in degrees C from a successful
/// `0x2080_0513` (`NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2`) reply.
pub fn parse_thermal_system_execute_v2_temp_c(params: &[u8]) -> Option<u32> {
    if params.len() < 1432 || get(params, 0) != 1 || get(params, 8) != 0x2c {
        return None;
    }
    let count = (get(params, 20) as usize).min(32);
    for i in 0..count {
        let base = 24 + 44 * i;
        if get(params, base) != 0 || get(params, base + 4) == 0 {
            continue;
        }
        let opcode = get(params, base + 8);
        let arg = get(params, base + 12);
        // 0x1500 = NV2080_CTRL_THERMAL_SYSTEM_GET_CURRENT_TEMP_OPCODE (arg 0 = GPU sensor).
        // Do not match 0x101 (GET_INFO_TARGET_TYPE) or 0x301 (GET_INFO_PROVIDER_TYPE).
        if opcode == 0x1500 && arg == 0 {
            let temp = get(params, base + 16);
            if (1..=150).contains(&temp) {
                return Some(temp);
            }
        }
    }
    None
}

/// Extracts `(event_id, temp_c)` from a successful
/// `0x2080_8546` (`NV2080_CTRL_CMD_THERMAL_GENERIC_CTRL` event threshold) reply.
pub fn parse_thermal_event_temp_c(params: &[u8]) -> Option<(u8, u32)> {
    if params.len() < 24 {
        return None;
    }
    let event_id = params[0];
    let temp_c = (get(params, 4) as i32) >> 8;
    if (1..=150).contains(&temp_c) {
        Some((event_id, temp_c as u32))
    } else {
        None
    }
}

/// Extracts `totalGpuPowermW` from a successful
/// `0x2080_a613` (`NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS`) reply.
pub fn parse_pmgr_pwr_monitor_mw(params: &[u8]) -> Option<u32> {
    if params.len() < 16 {
        return None;
    }
    let mw = get(params, 0x008);
    if (100..=1_500_000).contains(&mw) {
        Some(mw)
    } else {
        None
    }
}

/// Extracts the active power policy limit in mW from a successful
/// `0x2080_a61f` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`) reply.
pub fn parse_pmgr_pwr_limit_mw(params: &[u8]) -> Option<u32> {
    if params.len() < 8 {
        return None;
    }
    let mw = get(params, 0x004);
    if (1_000..=1_500_000).contains(&mw) {
        Some(mw)
    } else {
        None
    }
}

/// Extracts `(gpc_khz, mclk_khz)` from a successful
/// `0x2080_9004` (`NV2080_CTRL_CMD_CLK_GET_INFO_V2`) reply.
pub fn parse_clk_info_v2_khz(params: &[u8]) -> (Option<u32>, Option<u32>) {
    if params.len() < 8 {
        return (None, None);
    }
    let count = (get(params, 4) as usize).min(31);
    if 8 + count * 48 > params.len() {
        return (None, None);
    }
    let mut gpc = None;
    let mut mclk = None;
    for i in 0..count {
        let base = 8 + i * 48;
        let dom = get(params, base + 4);
        let freq = get(params, base + 8);
        if freq == 0 {
            continue;
        }
        match dom {
            0x0000_0001 => gpc = Some(freq),
            0x0000_0010 => mclk = Some(freq),
            _ => {}
        }
    }
    (gpc, mclk)
}

/// Extracts `(gpu_util_pct, mem_util_pct)` from a successful
/// `0x2080_a097` (`NV2080_CTRL_CMD_PERF_GET_UTILIZATION_V2`) reply.
pub fn parse_perf_util_v2_pct(params: &[u8]) -> (Option<u32>, Option<u32>) {
    if params.len() < 1168 || (get(params, 0x488) == 0 && get(params, 0x48c) == 0) {
        return (None, None);
    }
    let num_domains = (get(params, 0) as usize).min(32);
    let mut gpu = None;
    let mut mem = None;
    for i in 0..num_domains {
        let dom = get(params, 4 + 16 * i);
        let pct = get(params, 8 + 16 * i).min(100);
        match dom {
            0x1 => gpu = Some(pct),
            0x10 => mem = Some(pct),
            _ => {}
        }
    }
    (gpu, mem)
}

/// Fallback semantic PMGR policy indices to try via GSP-RM when `params[0] == 0x01`
/// (legacy RTP index hardcoded by `nvmlDevice{Set,Get}PowerManagementLimit`) returns
/// `NV_ERR_NOT_SUPPORTED` (`0x56`) on laptop/Ada VBIOS boards whose TGP policy lives at
/// `0x08` (`policyIdxs[2]`) or `0x03` (`policyIdxMap[3]`).
pub fn gsp_pmgr_legacy_policy_remap_candidates(
    cmd: u32,
    params_len: usize,
    req_policy_idx: u8,
    tgp_policy_idx: Option<u8>,
) -> [Option<u8>; 3] {
    let is_idx_limit_arb = cmd == 0x2080_e61e || cmd == 0x2080_a61d;
    if !is_idx_limit_arb || params_len < 12 || req_policy_idx != 0x01 {
        return [None; 3];
    }
    let mut out = [None; 3];
    let mut n = 0usize;
    for cand in [tgp_policy_idx.unwrap_or(0xff), 0x08, 0x03] {
        if cand == 0x01 || cand >= 0x13 {
            continue;
        }
        let mut seen = false;
        let mut i = 0;
        while i < n {
            if out[i] == Some(cand) {
                seen = true;
            }
            i += 1;
        }
        if !seen {
            out[n] = Some(cand);
            n += 1;
        }
    }
    out
}

/// A graphics clock of the Maxwell Virtual P-state Table 1.0 (`0x10`), by its virtual P-state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VpstateV10Clock {
    /// `0x200`, the rated clock: the applications clock.
    Rated,
    /// `0x400` (slot `0x12`).
    Boost,
}

impl VpstateV10Clock {
    /// Header byte holding the zero-based row index.
    const fn row_byte(self) -> u32 {
        match self {
            Self::Rated => 15,
            Self::Boost => 16,
        }
    }
}

/// `clock` on a Maxwell VBIOS, which ships Virtual P-state Table 1.0 (`0x10`) that
/// `read_prom_vbios_p0_clocks` never reads. A caller with a fallible page source runs this
/// separately for each clock: a failed fetch here must not discard another clock.
/// A P-state 5.0 board returns `None` whatever its table says.
#[inline(never)]
pub fn read_prom_vbios_vpstate_v10_khz(
    mut rd32: impl FnMut(u64) -> u32,
    clock: VpstateV10Clock,
) -> Option<u32> {
    let mut image = open_prom_vbios_image(|addr| Some(rd32(addr)), false).ok()?;
    vpstate_v10_khz(&mut image, clock).ok()
}

/// Puts `khz` into the field of `clock`; without one the record is unchanged.
fn with_vpstate_v10_khz(
    clocks: Option<VbiosP0Clocks>,
    clock: VpstateV10Clock,
    khz: Option<u32>,
) -> Option<VbiosP0Clocks> {
    let Some(khz) = khz else {
        return clocks;
    };
    let mut merged = clocks.unwrap_or(VbiosP0Clocks {
        base_gpc_khz: 0,
        boost_gpc_khz: 0,
        cuda_max_gpc_khz: 0,
        p0_gpc_max_khz: 0,
        p0_mclk_khz: 0,
    });
    match clock {
        VpstateV10Clock::Rated => merged.base_gpc_khz = khz,
        VpstateV10Clock::Boost => merged.boost_gpc_khz = khz,
    }
    Some(merged)
}

/// Puts `clock` into the record from the ACPI `_ROM` image behind `acpi`. If a page of it cannot
/// be fetched, or it does not give this clock, the clock comes from BAR0 (`rd32`).
#[inline(never)]
pub fn with_vpstate_v10_from_acpi_or_bar0(
    clocks: Option<VbiosP0Clocks>,
    clock: VpstateV10Clock,
    acpi: &mut CachedPromPage<'_>,
    mut fetch_page: impl FnMut(u32, &mut [u8]) -> bool,
    rd32: impl FnMut(u64) -> Option<u32>,
) -> Option<VbiosP0Clocks> {
    let khz = read_prom_vbios_vpstate_v10_khz(|addr| acpi.read32(addr, &mut fetch_page), clock);
    let khz = if acpi.take_read_failure() { None } else { khz };
    let khz = khz.or_else(|| {
        let mut image = open_clock_image(rd32, true).ok()?;
        vpstate_v10_khz(&mut image, clock).ok()
    });
    with_vpstate_v10_khz(clocks, clock, khz)
}

/// Highest P0 clocks (kHz) of a GM107 or GP10x board, read from its VBIOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxClocks {
    pub gpc_khz: u32,
    pub video_khz: u32,
}

/// Architecture and implementation of GM107.
pub const GM107: [u32; 2] = [0x110, 7];

/// Reads [`MaxClocks`] the way stock 580.178.04 finds them for `0x2080a06b` on a GTX 750 Ti [E]:
/// the P0 row of the BOOST table 1.1 (BIT `'P'` + 0x30) limits the graphics clock, and the last P0
/// step of the CSTEP table 1.0 (+ 0x34) not above that limit is the maximum. The video maximum is a
/// percentage of it, held between the two limits in the SYS part of the same BOOST row. The SYS clock
/// of the P-state table changes nothing (stock was run with other values there).
///
/// GP102 to GP108 have other tables, see `max_clocks_gp10x`.
///
/// `chip` is `[architecture, implementation]`. `None` for another chip, when a read failed, and
/// for tables that do not have the form of the images looked at. The two clocks come together
/// or not at all.
#[inline(never)]
pub fn read_prom_max_clocks(
    chip: [u32; 2],
    prom: impl FnMut(u64) -> Option<u32>,
) -> Option<MaxClocks> {
    if !matches!(chip, GM107 | [0x130, 2 | 4 | 6..=8]) {
        return None;
    }
    let mut image = open_clock_image(prom, false).ok()?;
    if chip == GM107 {
        max_clocks_gm107(&mut image).ok()
    } else {
        max_clocks_gp10x(&mut image, chip[1] == 2).ok()
    }
}

#[inline(never)]
fn max_clocks_gm107(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
) -> Result<MaxClocks, VbiosError> {
    let perf = image.token(BitTokenId::Perf, 2..=2, 0x3c)?;
    // Some images (four of GM108) have a P0 row in BOOST but no P0 in the P-state table.
    pstate40_p0_mclk_khz(image, &perf)?;
    let clocks = BoostAndSteps::read(image, &perf)?.clocks(image, PSTATE_P0)?;
    // The tables hold twice the clock that NVML shows.
    let [gpc_khz, video_khz] = [clocks.gpc2_khz, clocks.sys2_khz].map(|[_, max]| max / 2);
    Ok(MaxClocks {
        gpc_khz: in_range(gpc_khz, VBIOS_GPC_KHZ_RANGE)?,
        video_khz: in_range(video_khz, VBIOS_GPC_KHZ_RANGE)?,
    })
}

/// Fills `out` with the clock tables of a GM107 VBIOS, for the replies in stock's form (stock divergence
/// SD-157). `false` for another chip, when a read failed, and when a table is not in the form of the
/// images looked at; `out` is then only partly written.
#[must_use]
#[inline(never)]
pub fn read_prom_gm107_clocks(
    chip: [u32; 2],
    prom: impl FnMut(u64) -> Option<u32>,
    out: &mut Gm107Clocks,
) -> bool {
    chip == GM107
        && open_clock_image(prom, true)
            .and_then(|mut image| gm107_clocks(&mut image, out))
            .is_ok()
}

#[inline(never)]
fn gm107_clocks(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    out: &mut Gm107Clocks,
) -> Result<(), VbiosError> {
    let perf = image.token(BitTokenId::Perf, 2..=2, 0x3c)?;
    let steps = BoostAndSteps::read(image, &perf)?;
    let table = pstate40(image, &perf)?.whole()?;
    out.pstates = [None; 3];
    for row in table.entries() {
        let pstate = image.u8(row)?;
        let slot = match pstate {
            PSTATE_P8 => 0,
            PSTATE_P5 => 1,
            PSTATE_P0 => 2,
            0xff => continue,
            _ => return Err(VbiosError::Version),
        };
        let mclk_khz = pstate40_mclk_khz(image, table, row)?;
        let ranges = steps.clocks(image, pstate)?;
        let clocks = PstateClocks {
            mclk_khz,
            gpc2_khz: ranges.gpc2_khz,
            sys2_khz: ranges.sys2_khz,
        };
        if out.pstates[slot].replace(clocks).is_some() {
            return Err(VbiosError::Version);
        }
    }
    if out.pstates[0].is_none() || out.pstates[2].is_none() {
        return Err(VbiosError::Absent);
    }
    gm107_virtual_pstates(image, &steps, &mut out.virtual_pstates)?;
    gm107_steps(image, &steps, out)
}

/// Header bytes 15, 16 and 17 name the rows of `0x200`, `0x400` and `0x800`.
#[inline(never)]
fn gm107_virtual_pstates(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    steps: &BoostAndSteps,
    out: &mut [Option<VirtualPstate>; 3],
) -> Result<(), VbiosError> {
    let table = vpstate_v10(image)?;
    let row = gpc_row(image, steps.boost, PSTATE_P0)?;
    let sys = steps.sys_part(image, row)?;
    for (slot, byte) in out.iter_mut().zip(15..) {
        *slot = None;
        let Some((row, at)) = vpstate_row(image, table, byte, true)? else {
            continue;
        };
        if image.u8(at)? != PSTATE_P0 {
            return Err(VbiosError::Version);
        }
        let gpc2_khz = vpstate_v10_mhz(image, at)? * 1000;
        in_range(gpc2_khz / 2, VBIOS_GPC_KHZ_RANGE)?;
        *slot = Some(VirtualPstate {
            row,
            gpc2_khz,
            sys2_khz: sys.khz(gpc2_khz),
        });
    }
    Ok(())
}

/// The rows of the CSTEP table, for `0x2080a0be`.
#[inline(never)]
fn gm107_steps(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: &BoostAndSteps,
    out: &mut Gm107Clocks,
) -> Result<(), VbiosError> {
    let (range_count, step_count) = (table.ranges.count, table.steps.count);
    let ranges = out.ranges.get_mut(..usize::from(range_count));
    for (range, at) in ranges
        .ok_or(VbiosError::Bounds)?
        .iter_mut()
        .zip(table.ranges.entries())
    {
        let key = image.u16(at)?;
        let [first, last] = image.bytes(at + 2)?;
        *range = match (key & 0x1f, (key >> 5 & 0x1f) as u8) {
            (0, pstate @ (PSTATE_P8 | PSTATE_P5 | PSTATE_P0))
                if first <= last && last < step_count =>
            {
                StepRange {
                    pstate,
                    first,
                    last,
                }
            }
            (0x10, _) => StepRange {
                pstate: 0,
                first: 0,
                last: 0,
            },
            _ => return Err(VbiosError::Version),
        };
    }
    let steps = out.steps.get_mut(..usize::from(step_count));
    for (step, at) in steps
        .ok_or(VbiosError::Bounds)?
        .iter_mut()
        .zip(table.steps.entries())
    {
        let mhz = image.u16(at)?;
        let [stride, kind] = image.bytes(at + 2)?;
        if !matches!((stride, kind), (0, 0..=2) | (1, 2) | (26, 1)) {
            return Err(VbiosError::Version);
        }
        *step = ClockStep { mhz, stride, kind };
    }
    (out.range_count, out.step_count) = (range_count, step_count);
    Ok(())
}

/// Minimum and maximum of GPC2CLK and SYS2CLK in one P-state, twice the clocks that NVML shows.
struct PstateRanges {
    gpc2_khz: [u32; 2],
    sys2_khz: [u32; 2],
}

/// The BOOST table 1.1 and the two kinds of rows of the CSTEP table 1.0 of a GM107 VBIOS.
struct BoostAndSteps {
    boost: Table,
    ranges: Table,
    steps: Table,
}

impl BoostAndSteps {
    #[inline(never)]
    fn read(
        image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
        perf: &Token,
    ) -> Result<Self, VbiosError> {
        let at = image.pointer(perf, 0x30)?;
        let boost = image.header(at, Shape::CountLast, |v| (v == 0x11).then_some((6, 6)))?;
        let at = image.pointer(perf, 0x34)?;
        let ranges = image.header(at, Shape::Plain, |v| (v == 0x10).then_some((7, 8)))?;
        let steps = image.second_rows(ranges)?;
        // Header size and row sizes must be the known ones.
        if !matches!(boost.form(), [6, 6, _, 6, _])
            || !matches!(ranges.form(), [7, 8, ..])
            || steps.entry_size != 5
        {
            return Err(VbiosError::Version);
        }
        Ok(Self {
            boost: boost.whole()?,
            ranges,
            steps: steps.whole()?,
        })
    }

    /// The SYS2CLK part (selector 4) of a BOOST row. NVML shows this clock as the video clock.
    #[inline(never)]
    fn sys_part(
        &self,
        image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
        row: u32,
    ) -> Result<SysPart, VbiosError> {
        let mut only = None;
        for index in 0..self.boost.sub_count {
            let part = self.boost.sub(row, index)?;
            if image.u8(part)? == 4 && only.replace(part).is_some() {
                return Err(VbiosError::Version);
            }
        }
        let part = only.ok_or(VbiosError::Absent)?;
        let percent = u32::from(image.u8(part + 1)?);
        let min_khz = u32::from(image.u16(part + 2)?) * 1000;
        let max_khz = u32::from(image.u16(part + 4)?) * 1000;
        if !(1..=100).contains(&percent) || min_khz > max_khz {
            return Err(VbiosError::Bounds);
        }
        Ok(SysPart {
            percent,
            min_khz,
            max_khz,
        })
    }

    /// The clocks of the P-state with this byte, as [`read_prom_max_clocks`] describes them for P0.
    #[inline(never)]
    fn clocks(
        &self,
        image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
        pstate: u8,
    ) -> Result<PstateRanges, VbiosError> {
        let row = gpc_row(image, self.boost, pstate)?;
        let (min, limit) = (image.u16(row + 2)?, image.u16(row + 4)?);
        let range = gpc_row(image, self.ranges, pstate)?;
        let [first, last] = image.bytes(range + 2)?;
        let (mut max, mut before) = (0, 0);
        for step in first..=last {
            let at = self.steps.entry(step).ok_or(VbiosError::Bounds)?;
            let mhz = image.u16(at)?;
            // All steps must be in order, also those above the limit.
            if mhz <= before {
                return Err(VbiosError::Bounds);
            }
            if mhz <= limit {
                max = mhz;
            } else if before < limit && image.u8(at + 2)? != 0 {
                // Stock takes the step before only when this byte is 0, else it calculates a clock.
                return Err(VbiosError::Version);
            }
            before = mhz;
        }
        let sys = self.sys_part(image, row)?;
        let gpc2_khz = [min, max].map(|mhz| u32::from(mhz) * 1000);
        let sys2_khz = gpc2_khz.map(|khz| sys.khz(khz));
        // The tables hold twice the clock.
        let in_range = |khz: &u32| VBIOS_GPC_KHZ_RANGE.contains(&(khz / 2));
        if min > max || !gpc2_khz.iter().chain(&sys2_khz).all(in_range) {
            return Err(VbiosError::Bounds);
        }
        Ok(PstateRanges { gpc2_khz, sys2_khz })
    }
}

/// The only BOOST or CSTEP row for the graphics clock (domain 0) of the P-state with this byte.
fn gpc_row(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
    pstate: u8,
) -> Result<u32, VbiosError> {
    let mut only = None;
    for row in table.entries() {
        if image.u16(row)? & 0x3ff == u16::from(pstate) << 5 && only.replace(row).is_some() {
            return Err(VbiosError::Version);
        }
    }
    only.ok_or(VbiosError::Absent)
}

/// How SYS2CLK follows GPC2CLK in one P-state.
struct SysPart {
    percent: u32,
    min_khz: u32,
    max_khz: u32,
}

impl SysPart {
    fn khz(&self, gpc2_khz: u32) -> u32 {
        (gpc2_khz / 100 * self.percent).clamp(self.min_khz, self.max_khz)
    }
}

/// [`MaxClocks`] of a GP10x board, as stock 580.178.04 makes the P0 maxima of `0x2080a0a8`
/// (`_nv050866rm`) [E]. NVML shows SYS2CLK as the video clock. All clocks are 2x MHz.
///
/// Without a factory delta for GPC2CLK, the video maximum is that of the P-state table, not above
/// the end of the SYS2CLK clock program. With a delta (`_nv012460rm`), stock finds the GPC2CLK that
/// belongs to it by the ratio in the GPC2CLK program, not above the end of that program, adds the
/// delta, and takes the ratio of the sum. The results go to a clock step each time.
///
/// Stock also cuts both maxima at the end of the voltage curve, which the PMU calculates; that is
/// not done here (stock divergence SD-157).
#[inline(never)]
fn max_clocks_gp10x(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    gp102: bool,
) -> Result<MaxClocks, VbiosError> {
    const SYS2CLK: u8 = 3;
    // A table of deltas that this decoder can't use gives no value.
    let overlay = factory_oc(image)?;
    let clocks = with_factory_oc(Some(p0_clocks(image)?), overlay);
    let gpc_khz = clocks.map_or(0, |clocks| clocks.p0_gpc_max_khz);

    let perf = image.token(BitTokenId::Perf, 2..=2, 4)?;
    let at = image.pointer(&perf, 0)?;
    let pstates = image
        .header(at, Shape::CountFirst, |v| (v == 0x50).then_some((10, 3)))?
        .whole()?;
    let clock = clock_token(image)?;
    let domains = clock_domains(image, &clock)?.table.whole()?;
    let (programs, curves) = clock_programs(image, &clock)?;
    // Header size and row sizes must be the known ones.
    if !matches!(pstates.form(), [10, 3, _, 6, 9])
        || domains.version != 0x10
        || !crate::le::idx::eq(&domains.form(), &[7, 9, 9, 0, 0])
        || image.u8(domains.at + 4)? != 2
        || !matches!(programs.form(), [8, 5 | 13, _, 3, 4])
        || !matches!(curves, [2, 1 | 2])
    {
        return Err(VbiosError::Version);
    }

    // Each of the two domains has one program: type and maximum in MHz.
    let mut program = |domain: u8, usage: u8, kind: u8| {
        let at = domains.entry(domain).ok_or(VbiosError::Bounds)?;
        let [is, first, last] = image.bytes(at)?;
        let row = programs.entry(first).ok_or(VbiosError::Bounds)?;
        if is != usage || first != last || image.u8(row)? != kind {
            return Err(VbiosError::Version);
        }
        Ok((row, i64::from(image.u16(row + 1)?)))
    };
    let (gpc_program, gpc_end) = program(0, 1, 0xa0)?;
    let (_, mut sys_end) = program(SYS2CLK, 2, 0x22)?;
    let mut percent = 0;
    for index in 0..programs.sub_count {
        let slave = programs.sub(gpc_program, index)?;
        if image.u8(slave)? == SYS2CLK {
            percent = i64::from(image.u16(slave + 1)?);
            break;
        }
    }
    if gp102 && (percent, sys_end) == (90, 3417) && gp102_low_sys_board(image)? {
        (percent, sys_end) = (85, 3240);
    }

    let p0 = image.find(pstates, PSTATE_P0)?;
    let [_, sys_max, _] = pstate50_clock(image, pstates.sub(p0, SYS2CLK)?)?;
    let sys_max = i64::from(sys_max).min(sys_end);
    if gpc_khz == 0 || sys_max == 0 || !(1..=100).contains(&percent) {
        return Err(VbiosError::Bounds);
    }
    let video_mhz = match overlay.map_or(0, |oc| oc.gpc2_delta_khz / 1000) {
        0 => sys_max,
        delta => {
            let gpc = gp10x_clock_step((sys_max * 100 + percent - 1) / percent, true)
                .min(gp10x_clock_step(gpc_end, false));
            let gpc = gp10x_clock_step(gpc + i64::from(delta), false);
            gp10x_clock_step(gpc * percent / 100, false)
        }
    };
    let video_khz = u32::try_from(video_mhz * 500).map_err(|_| VbiosError::Bounds)?;
    Ok(MaxClocks {
        gpc_khz,
        video_khz: in_range(video_khz, VBIOS_GPC_KHZ_RANGE)?,
    })
}

/// The Clock Programming Table 1.0 (`BIT 'C'` v2 `+0x0c`, `_nv013018rm`): each program has slave
/// entries, then curve entries. Also gives the size and the count of the curve entries.
fn clock_programs(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    clock: &Token,
) -> Result<(Table, [u8; 2]), VbiosError> {
    let at = image.pointer(clock, 0x0c)?;
    let mut table = image.header(at, Shape::CountFirst, |v| (v == 0x10).then_some((8, 5)))?;
    let curves @ [size, count] = image.bytes(at + 6)?;
    table.tail = u16::from(size) * u16::from(count);
    Ok((table.whole()?, curves))
}

/// Whether stock lowers the SYS2CLK program of this GP102 board from 3417 to 3240 MHz and its ratio
/// from 90 to 85 percent (`_nv019999rm`, list at `0xfb8980`): project, board SKU and chip SKU in BIT
/// `'i'`, and a VBIOS build number below the one listed. Among them is the GTX 1080 Ti.
fn gp102_low_sys_board(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
) -> Result<bool, VbiosError> {
    const BOARDS: [(&[u8], u32); 5] = [
        (b"G6110000400", 0x015d_87df),
        (b"G6110030450", 0x015d_87df),
        (b"G6110050350", 0x015d_87df),
        (b"G6110031450", 0x015d_adb3),
        (b"G6110032450", 0x015d_adb3),
    ];
    prom_board_listed_image(image, &BOARDS)?.ok_or(VbiosError::Unread)
}

/// Whether the board is in one of stock's lists (`_nv060129rm`): project and board SKU and, where the
/// name goes on, the chip SKU in BIT `'i'`, and a VBIOS build number below the one listed.
fn prom_board_listed(
    rd32: &mut impl FnMut(u64) -> u32,
    header: BitDirHeader,
    boards: &[(&[u8], u32)],
) -> Option<bool> {
    let mut image =
        VbiosImage::from_bit_header(|at| Some(rd32(PROM_BASE + u64::from(at))), header, false);
    prom_board_listed_image(&mut image, boards).ok().flatten()
}

fn prom_board_listed_image<R: FnMut(u32) -> Option<u32>>(
    image: &mut VbiosImage<R>,
    boards: &[(&[u8], u32)],
) -> Result<Option<bool>, VbiosError> {
    let Some((size, info)) = prom_last_bit_info_image(image)? else {
        return Ok(None);
    };
    if info == 0 || info > PROM_BYTES - size.max(0xb) {
        return Ok(None);
    }
    if size <= 0x40 {
        return Ok(Some(false));
    }
    let build = image.u32(info + 7)?;
    Ok(board_listed_fields(info, build, boards, |at| {
        image.u8(at).ok()
    }))
}

fn board_listed_fields(
    info: u32,
    build: u32,
    boards: &[(&[u8], u32)],
    mut read: impl FnMut(u32) -> Option<u8>,
) -> Option<bool> {
    for &(name, too_new) in boards {
        if build >= too_new {
            continue;
        }
        let mut same = true;
        for (index, expected) in name.iter().enumerate() {
            let at = info
                + if index < 8 {
                    0x34 + index as u32
                } else {
                    0x30 + (index - 8) as u32
                };
            if read(at)? != *expected {
                same = false;
                break;
            }
        }
        if same {
            return Some(true);
        }
    }
    Some(false)
}

/// Puts the maximum clocks into the P0 block at `gpc_base` of an answered `0x2080a0a7` or
/// `0x2080a0a8`: the graphics and the video row.
pub fn with_max_clocks(
    st: NvStatus,
    clocks: Option<MaxClocks>,
    gpc_base: usize,
    params: &mut [u8],
) -> NvStatus {
    if st == status::OK
        && let Some(clocks) = clocks
    {
        for (row, khz) in [(0, clocks.gpc_khz), (0x8c, clocks.video_khz)] {
            put(params, gpc_base + row + 8, khz);
            put(params, gpc_base + row + 12, khz);
        }
    }
    st
}

/// Whether the VBIOS of a GM107 or GP102..GP108 board (`chip` as for [`read_prom_max_clocks`])
/// names no virtual P-state for NVML's "Max Customer Boost".
///
/// On GM107 (Virtual P-state Table 1.0, `_nv000272rm`) this is header byte 23: it needs a header
/// of `0x18` bytes and must name a row with a P-state. The known GM107 images have a `0x17`-byte
/// header. On GP102..GP108 (Virtual P-state Table 2.0/2.1, `_nv013055rm` / `_nv013054rm`) this is
/// header byte 11 (`cuda_idx`): it needs a header of at least 12 bytes and must name a row within
/// `vbcnt` whose P-state byte is in `1..=0x0f`. `None` for another chip, another table or a
/// failed read.
#[inline(never)]
pub fn read_prom_no_customer_boost(
    chip: [u32; 2],
    prom: impl FnMut(u64) -> Option<u32>,
) -> Option<bool> {
    if !matches!(chip, GM107 | [0x130, 2 | 4 | 6..=8]) {
        return None;
    }
    let mut image = open_clock_image(prom, false).ok()?;
    if chip == GM107 {
        let table = vpstate_v10(&mut image).ok()?;
        let row = vpstate_row(&mut image, table, 23, true).ok()?;
        Some(row.is_none())
    } else {
        no_customer_boost_gp10x(&mut image).ok()
    }
}

/// On GP102 to GP108 (Virtual P-state Table 2.0/2.1): no row for "Max Customer Boost" when the header
/// has no CUDA_MAX byte, when that byte names no row, or when the row has no P-state.
fn no_customer_boost_gp10x(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
) -> Result<bool, VbiosError> {
    let (table, _) = vpstate_v20(image, false)?;
    if u32::from(table.header_size) <= VP_CUDA {
        return Ok(true);
    }
    let cuda = image.u8(table.at + VP_CUDA)?;
    if cuda >= table.count {
        return Ok(true);
    }
    let entry = table.entry(cuda).ok_or(VbiosError::Bounds)?;
    Ok(!(1..=0x0f).contains(&image.u8(entry)?))
}

/// The supported reference points of a GM107 board (`chip` as for [`read_prom_max_clocks`]), the
/// word `+0x0c` of `0x2080a080`, from the header of the VBIOS Virtual P-state Table 1.0. Stock
/// 580.178.04 (`_nv000272rm`, `_nv050849rm`) sets bit 0 always and one bit for each header byte
/// that names a row with a P-state: byte 16 bit 1, byte 15 bit 2, byte 17 bit 3, byte 23 bit 4.
/// Stock does not set bit 5 on a GTX 750 Ti; its rule was not derived. `None` for another chip,
/// another table or a failed read.
#[inline(never)]
pub fn read_prom_perf_points(chip: [u32; 2], prom: impl FnMut(u64) -> Option<u32>) -> Option<u32> {
    if chip != GM107 {
        return None;
    }
    let mut image = open_clock_image(prom, false).ok()?;
    let table = vpstate_v10(&mut image).ok()?;
    let mut points = 1;
    for (byte, bit) in [(16, 2), (15, 4), (17, 8), (23, 0x10)] {
        if vpstate_row(&mut image, table, byte, true).ok()?.is_some() {
            points |= bit;
        }
    }
    Some(points)
}

/// Whether stock 580.178.04 fills Perf's Virtual P-state container (`perf+0x1ff8`) from this VBIOS on
/// Pascal and GV100: the only thing that decides `0x20800a45` (`_nv058104rm`) there [A].
///
/// `_nv051081rm` allocates the container on these chips and leaves it empty when the table is missing or
/// refused. `_nv000271rm` picks the parser by version: `0x20` (`_nv013055rm`, header of 11 bytes or more)
/// or `0x21` (`_nv013054rm`, 23 or more). Both skip a row whose P-state byte is not in `1..=0x0f` and add
/// any other row once its clock entries are read. One added row makes the container non-empty.
///
/// `arch` is `[architecture, implementation]`. `None` for another architecture (Maxwell's table 1.0 has a
/// further condition on the clock domains, stock divergence SD-246), a failed read, a VBIOS without a
/// P-state table, rows without clock entries, or a table that leaves the PROM.
#[inline(never)]
pub fn read_prom_has_vpstates(
    arch: [u32; 2],
    prom: impl FnMut(u64) -> Option<u32>,
) -> Option<bool> {
    if !matches!(arch[0], 0x130 | 0x140) {
        return None;
    }
    let mut image = open_clock_image(prom, false).ok()?;
    has_vpstates(&mut image).ok()
}

#[inline(never)]
fn has_vpstates(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
) -> Result<bool, VbiosError> {
    let perf = image.token(BitTokenId::Perf, 2..=2, 0x3c)?;
    if image.u32(perf.at)? == 0 {
        return Err(VbiosError::Absent);
    }
    let Some(at) = if_present(image.pointer(&perf, 0x38))? else {
        return Ok(false);
    };
    let sizes = |version| match version {
        0x20 => Some((11, 1)),
        0x21 => Some((0x17, 1)),
        _ => None,
    };
    let table = match image.header(at, Shape::CountFirst, sizes) {
        Err(VbiosError::Version) => return Ok(false),
        table => table?,
    };
    if table.sub_size < 4 || table.count == 0 {
        return Ok(false);
    }
    if table.sub_count == 0 {
        return Err(VbiosError::Version);
    }
    for index in 0..table.count {
        let row = table.entry(index).ok_or(VbiosError::Bounds)?;
        if (1..=0x0f).contains(&image.u8(row)?) {
            for clock in 0..table.sub_count {
                image.u32(table.sub(row, clock)?)?;
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// Fallible BAR0 clock wrappers rejecting PCI errors and PRI markers (`0xbad0_0000..=0xbadf_ffff`)
/// on required directory and table reads without rejecting unrelated pre-BIT scan payload.
pub fn try_read_prom_vbios_p0_clocks(rd: impl FnMut(u64) -> Option<u32>) -> Option<VbiosP0Clocks> {
    p0_clocks(&mut open_clock_image(rd, true).ok()?).ok()
}
pub fn try_read_prom_vbios_factory_oc(
    rd: impl FnMut(u64) -> Option<u32>,
) -> Option<VbiosFactoryOcOverlay> {
    factory_oc(&mut open_clock_image(rd, true).ok()?)
        .ok()
        .flatten()
}
/// All VBIOS clock decoders through a fallible BAR0 reader. A failed read costs only the values of
/// the decoder that needs it.
#[inline(never)]
pub fn try_read_prom_vbios_clocks(rd: impl FnMut(u64) -> Option<u32>) -> Option<VbiosP0Clocks> {
    let mut image = open_clock_image(rd, true).ok()?;
    let clocks = p0_clocks(&mut image).ok();
    let mut clocks = with_factory_oc(clocks, factory_oc(&mut image).ok().flatten());
    for clock in [VpstateV10Clock::Boost, VpstateV10Clock::Rated] {
        clocks = with_vpstate_v10_khz(clocks, clock, vpstate_v10_khz(&mut image, clock).ok());
    }
    clocks
}
/// All VBIOS clock decoders through one BAR0 reader.
pub fn read_prom_vbios_clocks(mut rd32: impl FnMut(u64) -> u32) -> Option<VbiosP0Clocks> {
    try_read_prom_vbios_clocks(|addr| Some(rd32(addr)))
}

/// Per-domain clock step descriptor parsed from VBIOS Clock Programming Table 1.0
/// (`BIT 'C'` v2 `+0x0c`) for `0x2080901a` (`_nv057526rm` -> `_nv012515rm` -> `_nv020730rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TeslaDomainSteps {
    /// `0` = unsupported (fixed domain), `1` = NAFLL 2x grid up to `values_le[0..2]`,
    /// `2` = ascending discrete MHz entries in `values_le[..2 * len]`.
    pub kind: u8,
    pub len: u8,
    pub values_le: [u8; 16],
}

impl TeslaDomainSteps {
    pub const UNSUPPORTED: Self = Self {
        kind: 0,
        len: 0,
        values_le: [0; 16],
    };
    pub const KIND_NAFLL_2X: u8 = 1;
    pub const KIND_DISCRETE: u8 = 2;

    pub fn value(&self, index: usize) -> u16 {
        crate::le::idx::u16(&self.values_le, index * 2)
    }

    pub fn clear(&mut self) {
        self.kind = 0;
        self.len = 0;
        crate::le::idx::zero(&mut self.values_le);
    }
}

/// Maximum active entries decoded from VBIOS NAFLL Device Table 1.0 (P4/P40 + SYS/XBAR/LTC).
pub const MAX_NAFLL_DEVICES: usize = 12;
pub const MAX_ADC_DEVICES: usize = 12;
/// Maximum Clock Programming Table 1.0 entries (`BOARDOBJGRP_E255` = 255) and slave subentries
/// (`NV2080_CTRL_CLK_PROG_1X_MASTER_MAX_SLAVE_ENTRIES` = 6) cached for `0x2080901d` / `0x2080901f`.
pub const MAX_CLK_PROGS: usize = 255;
pub const MAX_CLK_PROG_SLAVES: usize = 6;
/// Byte offset of the 6 × 3-byte slave subentries inside each packed `clk_progs` entry.
const CLK_PROG_SLAVES_OFF: usize = 17;
/// `BOARDOBJGRP_E32` slot count for VBIOS Thermal Monitor Table 1.0 (`0x20808543`).
pub const MAX_THERM_MONITORS: usize = 32;
/// Pascal `XTAL4X` `UTILSCLK` frequency in kHz (`0x1a5e0`; stock divergence SD-4857: skips live
/// `NV_PTRIM_SYS_UTILSCLK_OUT_SWITCH` `0x13718c` readout from `_nv059442rm` -> `_nv021004rm`).
const PASCAL_UTILSCLK_KHZ: u32 = 108_000;
/// Full stock `BOARDOBJGRP_E32` capacity for VBIOS Frequency Controller Table 1.0.
pub const MAX_FREQ_CONTROLLERS: usize = 32;
/// Maximum VFE variables in `BOARDOBJGRP_E255` (`0..=254`, `_nv013100rm` / `_nv016530rm`).
pub const MAX_VFE_VARS: usize = 255;
/// Maximum VFE equations cached from VBIOS VFE Table 3.0 (`0..=254`, `_nv013056rm` / `0x2080a0b5`).
/// Pascal Tesla P4/P40 VBIOSes stay below 255 equations and omit Ampere+ `kind == 7`; wider
/// `BOARDOBJGRP_E2048` (`> 255` entries), `kind == 7`, and empty tables fail closed.
pub const MAX_VFE_EQUS: usize = 255;

/// What the Tesla P40 / P4 clock controls take from the board's VBIOS
/// (`gpu::GpuFacts::tesla_clocks`). The nine domains are in the order of the Clock Domains table,
/// which is the order of `0x20809019`'s rows: GPC2CLK, XBAR2CLK, MCLK, SYS2CLK, HUB2CLK, NVDCLK,
/// PWRCLK, DISPCLK, PCIEGENCLK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosTeslaClocks {
    /// GV100 Info flags for the P2 and P0 records. Zero marks an absent row.
    pub gv100_pstate_flags: [u16; 2],
    /// The whole set below was read; the other fields mean nothing without it.
    pub read: bool,
    /// Clock Programming Table 1.0 steps were decoded cleanly for `0x2080901a`.
    pub clock_steps_read: bool,
    /// Clock Programming Table 1.0 entries were decoded cleanly for `0x2080901f`.
    pub clk_progs_read: bool,
    /// NAFLL Device Table 1.0 was decoded cleanly for `0x208090b0`/`0x208090b2` (also gates ADC table decode/`0x208090a0`, matching `OBJCLK+0x7e5`).
    pub nafll_read: bool,
    /// Thermal Monitor Table 1.0 (`BIT 'P'` v2 `+0x94`) was decoded cleanly for `0x20808543`.
    pub therm_monitors_read: bool,
    /// Frequency Controller Table 1.0 was decoded cleanly for `0x20809025`.
    pub freq_ctrl_read: bool,
    /// P-state Table 5.0, `[P8, P0]` on Pascal or `[P2, P0]` on GV100. Each domain
    /// gives min, max and nominal MHz, or the PCIe generation for PCIEGENCLK.
    pub pstates: [[[u16; 3]; 9]; 2],
    /// Clock Domains table: first | last << 8 clock programming entry; 0 for a fixed domain.
    pub programming: [u16; 9],
    /// Clock Domains table: the MHz of the fixed domains NVDCLK and PWRCLK.
    pub fixed_mhz: [u16; 2],
    /// Virtual P-state Table 2.0: the four valid entries, MHz per domain.
    pub vpstates: [[u16; 9]; 4],
    /// Virtual P-state Table 2.0 header bytes 6..=11 (entry indices).
    pub vpstate_selectors: [u8; 6],
    /// The voltage rails stock builds from the rail table, one bit per rail.
    pub rail_mask: u32,
    /// Clock Programming Table 1.0 step descriptors per domain (`0..9`).
    pub clock_steps: [TeslaDomainSteps; 9],
    /// VBIOS Clock Programming Table 1.0 entries (`[kind, (ocov<<7)|src, max_lo, max_hi, p0, p1,
    /// vfe0..3, nafll_p2(4), nafll_p3(4), (dom, lo, hi)*6]`), slave count, and VF entry count.
    pub clk_prog_count: u8,
    pub clk_prog_slave_count: u8,
    pub clk_prog_vf_count: u8,
    pub clk_progs: [[u8; CLK_PROG_SLAVES_OFF + MAX_CLK_PROG_SLAVES * 3]; MAX_CLK_PROGS],
    /// VBIOS NAFLL Device Table 1.0 `maxOverlaySlew` (`+4..+5`) and active entries
    /// `[table_idx, dom_idx, id, mdiv, skip_pldiv, regime, adc_logic, adc_sram, rail, vfe, hyst,
    /// 0, input_mhz_lo, hi, fixed_limit_lo, hi]`.
    pub nafll_max_overlay_slew: u16,
    pub nafll_count: u8,
    pub nafll_devices: [[u8; 16]; MAX_NAFLL_DEVICES],
    /// VBIOS ADC Device Table 1.0 header flags (`cal_type[7:4]`, `disable_allowed[3]`, `cal_rev[2:0]`),
    /// default VBIOS `[slope_uv, intercept_uv]`, and active entries `[table_idx, rail, id]`.
    pub adc_flags: u8,
    pub adc_vbios_cal: [u32; 2],
    pub adc_count: u8,
    pub adc_devices: [[u8; 3]; MAX_ADC_DEVICES],
    /// Active Thermal Monitor `BOARDOBJGRP_E32` mask and `[rm_type (class_id + 1), phy_inst_idx]`.
    pub therm_monitor_mask: u32,
    pub therm_monitors: [[u8; 2]; MAX_THERM_MONITORS],
    /// VBIOS Frequency Controller Table 1.0 header + active PI 1.0 entries (`0x20809025`/`0x20809027`):
    /// `[slot, dom_idx, ctrl_id, parts_mode, clk_dom_mask(4), gains/deltas(20), slowdown, poison,
    /// ba_idx, 0, ba_pct(2), hw_idx, 0, hw_pct(2), freq_cap_and_hyst(8)]`
    /// (`2..38` match `0x20809025` `+0x02..+0x26`; `38..46` hold `+0x1a..+0x22` for `0x20809027`).
    pub freq_ctrl_sampling_ms: u16,
    pub freq_ctrl_continuous: u8,
    pub freq_ctrl_count: u8,
    pub freq_controllers: [[u8; 46]; MAX_FREQ_CONTROLLERS],
    /// VFE Table 3.0 (`BIT 'P'` v2 `+0x20`) variables for `0x2080a0b3`.
    pub vfe_vars_read: bool,
    pub vfe_polling_period_ms: u8,
    pub vfe_var_mask: [u8; 32],
    pub vfe_vars: [[u8; 17]; MAX_VFE_VARS],
    /// VFE Table 3.0 (`BIT 'P'` v2 `+0x20`) equations for `0x2080a0b5`:
    /// `[rm_type, var_idx, nxt_lo, nxt_hi, output_type, idx0_lo, idx0_hi, idx1_lo, idx1_hi]`.
    pub vfe_equs_read: bool,
    pub vfe_equ_mask: [u8; 32],
    pub vfe_equs: [[u8; 9]; MAX_VFE_EQUS],
}

impl VbiosTeslaClocks {
    /// Nothing read.
    pub const EMPTY: Self = Self {
        gv100_pstate_flags: [0; 2],
        read: false,
        clock_steps_read: false,
        clk_progs_read: false,
        nafll_read: false,
        therm_monitors_read: false,
        freq_ctrl_read: false,
        pstates: [[[0; 3]; 9]; 2],
        programming: [0; 9],
        fixed_mhz: [0; 2],
        vpstates: [[0; 9]; 4],
        vpstate_selectors: [0; 6],
        rail_mask: 0,
        clock_steps: [TeslaDomainSteps::UNSUPPORTED; 9],
        clk_prog_count: 0,
        clk_prog_slave_count: 0,
        clk_prog_vf_count: 0,
        clk_progs: [[0; CLK_PROG_SLAVES_OFF + MAX_CLK_PROG_SLAVES * 3]; MAX_CLK_PROGS],
        nafll_max_overlay_slew: 0,
        nafll_count: 0,
        nafll_devices: [[0; 16]; MAX_NAFLL_DEVICES],
        adc_flags: 0,
        adc_vbios_cal: [0; 2],
        adc_count: 0,
        adc_devices: [[0; 3]; MAX_ADC_DEVICES],
        therm_monitor_mask: 0,
        therm_monitors: [[0; 2]; MAX_THERM_MONITORS],
        freq_ctrl_sampling_ms: 0,
        freq_ctrl_continuous: 0,
        freq_ctrl_count: 0,
        freq_controllers: [[0; 46]; MAX_FREQ_CONTROLLERS],
        vfe_vars_read: false,
        vfe_polling_period_ms: 0,
        vfe_var_mask: [0; 32],
        vfe_vars: [[0; 17]; MAX_VFE_VARS],
        vfe_equs_read: false,
        vfe_equ_mask: [0; 32],
        vfe_equs: [[0; 9]; MAX_VFE_EQUS],
    };

    #[inline(never)]
    fn clear_clk_progs(&mut self) {
        self.clk_progs_read = false;
        self.clk_prog_count = 0;
        self.clk_prog_slave_count = 0;
        self.clk_prog_vf_count = 0;
        for prog in &mut self.clk_progs {
            crate::le::idx::zero(prog);
        }
    }

    fn adc_devices(&self) -> &[[u8; 3]] {
        &self.adc_devices[..usize::from(self.adc_count).min(MAX_ADC_DEVICES)]
    }

    /// Active VBIOS NAFLL device entries decoded from NAFLL Device Table 1.0.
    pub fn nafll_devices(&self) -> &[[u8; 16]] {
        &self.nafll_devices[..usize::from(self.nafll_count).min(MAX_NAFLL_DEVICES)]
    }

    fn clear_nafll(&mut self) {
        self.nafll_read = false;
        self.nafll_max_overlay_slew = 0;
        self.nafll_count = 0;
        for dev in &mut self.nafll_devices {
            crate::le::idx::zero(dev);
        }
    }

    fn clear_adc(&mut self) {
        self.adc_flags = 0;
        self.adc_vbios_cal = [0; 2];
        self.adc_count = 0;
        for dev in &mut self.adc_devices {
            crate::le::idx::zero(dev);
        }
    }

    fn clear_therm_monitors(&mut self) {
        self.therm_monitors_read = false;
        self.therm_monitor_mask = 0;
        for mon in &mut self.therm_monitors {
            crate::le::idx::zero(mon);
        }
    }

    fn clear_freq_ctrl(&mut self) {
        self.freq_ctrl_read = false;
        self.freq_ctrl_sampling_ms = 0;
        self.freq_ctrl_continuous = 0;
        self.freq_ctrl_count = 0;
        for c in &mut self.freq_controllers {
            crate::le::idx::zero(c);
        }
    }

    fn clear_vfe_vars(&mut self) {
        self.vfe_vars_read = false;
        self.vfe_polling_period_ms = 0;
        crate::le::idx::zero(&mut self.vfe_var_mask);
        for row in &mut self.vfe_vars {
            crate::le::idx::zero(row);
        }
    }

    fn clear_vfe_equs(&mut self) {
        self.vfe_equs_read = false;
        crate::le::idx::zero(&mut self.vfe_equ_mask);
        for row in &mut self.vfe_equs {
            crate::le::idx::zero(row);
        }
    }

    /// Clears every field in place. A bulk assignment would become a `memset`, which the
    /// kernel build cannot link; `black_box` keeps each store a scalar one.
    pub fn clear(&mut self) {
        self.gv100_pstate_flags = [0; 2];
        self.read = core::hint::black_box(false);
        self.clock_steps_read = false;
        for pstate in &mut self.pstates {
            for domain in pstate {
                for value in domain {
                    *value = core::hint::black_box(0);
                }
            }
        }
        for value in &mut self.programming {
            *value = core::hint::black_box(0);
        }
        for value in &mut self.fixed_mhz {
            *value = core::hint::black_box(0);
        }
        for vpstate in &mut self.vpstates {
            for value in vpstate {
                *value = core::hint::black_box(0);
            }
        }
        for value in &mut self.vpstate_selectors {
            *value = core::hint::black_box(0);
        }
        self.rail_mask = 0;
        for step in &mut self.clock_steps {
            step.clear();
        }
        self.clear_clk_progs();
        self.clear_nafll();
        self.clear_adc();
        self.clear_therm_monitors();
        self.clear_freq_ctrl();
        self.clear_vfe_vars();
        self.clear_vfe_equs();
    }
}

/// Reads the GV100 P2 and P0 clock rows into the existing per-GPU PROM cache.
#[inline(never)]
pub fn read_prom_gv100_pstates(read: impl FnMut(u64) -> Option<u32>, out: &mut VbiosTeslaClocks) {
    let mut read = read;
    // All ones is valid padding outside a selected clock tuple.
    let refuse_ones = core::cell::Cell::new(false);
    let read = |at| clock_prom_word(read(at)).filter(|&w| w != u32::MAX || !refuse_ones.get());
    out.gv100_pstate_flags = [0; 2];
    out.read = open_clock_image(read, false)
        .and_then(|mut image| gv100_pstates(&mut image, &refuse_ones, out))
        .is_ok();
}

#[inline(never)]
fn gv100_pstates(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    refuse_ones: &core::cell::Cell<bool>,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    let perf = image.token(BitTokenId::Perf, 2..=2, 4)?;
    let at = image.pointer(&perf, 0)?;
    let table = image
        .header(at, Shape::CountFirst, |v| (v == 0x50).then_some((10, 3)))?
        .whole()?;
    if !crate::le::idx::eq(&table.form(), &[10, 3, 4, 6, 10]) {
        return Err(VbiosError::Version);
    }
    for (index, (row, level)) in table.entries().skip(2).zip([0x0d, PSTATE_P0]).enumerate() {
        let is = image.u8(row)?;
        if index == 0 && is == 0xff {
            continue;
        }
        let [flags, unused] = image.bytes(row + 1)?;
        if is != level || !matches!(flags, 8 | 12) || unused != 0xff {
            return Err(VbiosError::Version);
        }
        out.gv100_pstate_flags[index] = if flags & 4 == 0 { 0x480 } else { 0x400 };
        refuse_ones.set(true);
        for (domain, clock) in out.pstates[index].iter_mut().enumerate() {
            let at = table.sub(row, domain as u8)?;
            *clock = pstate50_clock(image, at)?;
        }
        refuse_ones.set(false);
    }
    Ok(())
}

/// Reads [`VbiosTeslaClocks`] into `out`, in place: the kernel build cannot link the `memcpy`
/// that returning a record of this size takes. `out.read` stays clear for any table layout other
/// than the one the two captured boards have, for an unusable value, for a failed read (`None` or
/// a priv error word), and for a board with a factory OC override or a factory OC table that this
/// driver cannot decode (the stock captures have no override, so how one enters these replies is
/// unknown).
#[inline(never)]
pub fn read_prom_vbios_tesla_clocks(
    mut try_rd32: impl FnMut(u64) -> Option<u32>,
    out: &mut VbiosTeslaClocks,
) {
    out.read = false;
    out.clock_steps_read = false;
    out.clear_clk_progs();
    out.clear_nafll();
    out.clear_adc();
    out.clear_therm_monitors();
    out.clear_freq_ctrl();
    out.clear_vfe_vars();
    out.clear_vfe_equs();
    // Also a word before the BIT header may not look like an error word here.
    let image = open_clock_image(|at| clock_prom_word(try_rd32(at)), false);
    let Ok(mut image) = image else { return };
    let perf = image.token(BitTokenId::Perf, 2..=2, 4);
    let (Ok(perf), Ok(clock)) = (perf, clock_token(&mut image)) else {
        return;
    };
    // Some fields have no value that shows a failed read, so any failed read rejects the record.
    out.read = tesla_clocks(&mut image, &perf, &clock, out).is_ok();
    if !out.read {
        return;
    }
    // Each of the other tables is on its own.
    tesla_clock_programs(&mut image, &clock, out);
    out.nafll_read = tesla_nafll_devices(&mut image, &clock, out).is_ok();
    if !out.nafll_read {
        out.clear_nafll();
    } else if tesla_adc_devices(&mut image, &clock, out).is_err() {
        out.clear_adc();
    }
    out.freq_ctrl_read = tesla_freq_controllers(&mut image, &clock, out).is_ok();
    if !out.freq_ctrl_read {
        out.clear_freq_ctrl();
    }
    out.therm_monitors_read = tesla_therm_monitors(&mut image, &perf, out).is_ok();
    if !out.therm_monitors_read {
        out.clear_therm_monitors();
    }
    out.vfe_vars_read = tesla_vfe_vars(&mut image, &perf, out).is_ok();
    if !out.vfe_vars_read {
        out.clear_vfe_vars();
    } else if tesla_vfe_equs(&mut image, &perf, out).is_err() {
        out.clear_vfe_equs();
    }
}

/// Decodes VFE Table 3.0 equations (`BIT 'P'` v2 `+0x20`, `_nv013056rm`) for `0x2080a0b5`.
#[inline(never)]
fn tesla_vfe_equs(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    let at = image.pointer(perf, 0x20)?;
    let sizes = |v| (v & 0xf0 == 0x30).then_some((7, 0x11));
    let vars = image.header(at, Shape::Plain, sizes)?.whole()?;
    if matches!(vars.entry_size, 0x12..=0x18) || image.u8(at + 6)? == 0 {
        return Err(VbiosError::Version);
    }
    let [ees, ecnt_lo] = image.bytes(at + 4)?;
    let ext_idx = vars.header_size > 10 && image.u8(at + 9)? & 1 != 0;
    let ecnt = if ext_idx {
        u32::from(ecnt_lo) | u32::from(image.u8(at + 10)?) << 8
    } else {
        u32::from(ecnt_lo)
    };
    if ees < 0x17 || ecnt == 0 || ecnt > MAX_VFE_EQUS as u32 {
        return Err(VbiosError::Version);
    }
    // The equations follow the variables, and all of them must lie in the image.
    let vars_end =
        at + u32::from(vars.header_size) + u32::from(vars.entry_size) * u32::from(vars.count);
    if vars_end + ecnt * u32::from(ees) > PROM_BYTES {
        return Err(VbiosError::Bounds);
    }
    let u8_idx = |v: u8| if v == 0xff { u16::MAX } else { u16::from(v) };
    let pair_idx = |lo: u32, hi: Option<u32>| match hi {
        Some(hi) => (
            ((lo & 0xff) | ((hi & 0xff) << 8)) as u16,
            (((lo >> 8) & 0xff) | (hi & 0xff00)) as u16,
        ),
        None => (u8_idx(lo as u8), u8_idx((lo >> 8) as u8)),
    };
    let mut active = 0usize;
    for slot in 0..ecnt {
        let off = vars_end + slot * u32::from(ees);
        let [kind, var_idx, nxt_lo] = image.bytes(off)?;
        let flags = if ees >= 0x18 { image.u8(off + 23)? } else { 0 };
        let out_type = flags & 0x0f;
        // `_nv013056rm` validates `outputType` (`0..=4 | 6..=14`) before inspecting `kind`.
        if matches!(out_type, 5 | 15) {
            return Err(VbiosError::Version);
        }
        if matches!(kind, 0 | 4 | 5) {
            continue;
        }
        let nxt = if ext_idx {
            let nxt_hi = if ees >= 0x19 { image.u8(off + 24)? } else { 0 };
            u16::from(nxt_lo) | (u16::from(nxt_hi) << 8)
        } else {
            u8_idx(nxt_lo)
        };
        let (rm_type, idx0, idx1) = match kind {
            1 => (3u8, 0u16, 0u16),
            2 => {
                let p0 = image.u32(off + 11)?;
                let hi = if ext_idx {
                    Some(image.u32(off + 15)?)
                } else {
                    None
                };
                let (i0, i1) = pair_idx(p0, hi);
                (2, i0, i1)
            }
            3 => {
                let p1 = image.u32(off + 15)?;
                if ((p1 >> 16) & 0x0f) > 2 {
                    return Err(VbiosError::Version);
                }
                let hi = if ext_idx {
                    Some(image.u32(off + 19)?)
                } else {
                    None
                };
                let (i0, i1) = pair_idx(p1, hi);
                (1, i0, i1)
            }
            6 => {
                let p0 = image.u32(off + 11)?;
                (4, if ext_idx { p0 as u16 } else { u8_idx(p0 as u8) }, 0)
            }
            _ => return Err(VbiosError::Version),
        };
        let idx = slot as usize;
        out.vfe_equ_mask[idx / 8] |= 1u8 << (idx % 8);
        let row = &mut out.vfe_equs[idx];
        row[0] = rm_type;
        row[1] = var_idx;
        crate::le::idx::put_u16(row, 2, nxt);
        row[4] = out_type;
        crate::le::idx::put_u16(row, 5, idx0);
        crate::le::idx::put_u16(row, 7, idx1);
        active += 1;
    }
    if active == 0 {
        return Err(VbiosError::Absent);
    }
    out.vfe_equs_read = true;
    Ok(())
}

#[inline(never)]
fn tesla_clocks(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
    clock: &Token,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    if factory_oc(image)?.is_some() {
        return Err(VbiosError::Version);
    }
    // Clock Domains: version, header and entry size, entry count, clocksHAL 2.
    let clocks = clock_domains(image, clock)?.table.whole()?;
    if clocks.version != 0x10
        || !crate::le::idx::eq(&clocks.form(), &[7, 9, 9, 0, 0])
        || image.u8(clocks.at + 4)? != 2
    {
        return Err(VbiosError::Version);
    }
    // Per domain the usage: 1 master, 2 slave, 0 fixed.
    for (i, (row, usage)) in clocks
        .entries()
        .zip([1, 2, 1, 2, 2, 0, 0, 1, 2])
        .enumerate()
    {
        if image.u8(row)? != usage {
            return Err(VbiosError::Version);
        }
        if usage != 0 {
            out.programming[i] = image.u16(row + 1)?;
        } else {
            out.fixed_mhz[i - 5] = match image.u16(row + 3)? {
                0 | u16::MAX => return Err(VbiosError::Bounds),
                mhz => mhz,
            };
        }
    }
    tesla_pstates(image, perf, out)?;
    tesla_vpstates(image, out)?;

    // Voltage rail table: BIT 'P' v2 dword 26.
    let at = image.pointer(perf, 0x68)?;
    let rails = image.header(at, Shape::Plain, |_| Some((0, 0)))?;
    let rails = PerfGroupTable {
        ptr: at,
        version: rails.version,
        header_size: u32::from(rails.header_size),
        entry_size: u32::from(rails.entry_size),
        count: u32::from(rails.count),
        byte4: if rails.header_size >= 5 {
            image.u8(at + 4)?
        } else {
            0
        },
    };
    out.rail_mask = rails.rail_mask().ok_or(VbiosError::Version)?;
    Ok(())
}

/// P-state 5.0: header 10, base entry 3, four entries of nine 6-byte clocks. Entry 0 is P8 and entry
/// 3 is P0; the replies keep those slot numbers, and 1 and 2 are unused.
#[inline(never)]
fn tesla_pstates(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    let at = image.pointer(perf, 0)?;
    let table = image
        .header(at, Shape::CountFirst, |v| (v == 0x50).then_some((10, 3)))?
        .whole()?;
    if !crate::le::idx::eq(&table.form(), &[10, 3, 4, 6, 9]) {
        return Err(VbiosError::Version);
    }
    for (slot, (row, level)) in table
        .entries()
        .zip([PSTATE_P8, 0xff, 0xff, PSTATE_P0])
        .enumerate()
    {
        if image.u8(row)? != level {
            return Err(VbiosError::Version);
        }
        if level == 0xff {
            continue;
        }
        for (domain, clock) in out.pstates[usize::from(slot != 0)].iter_mut().enumerate() {
            let [min, max, nom] = pstate50_clock(image, table.sub(row, domain as u8)?)?;
            if min == 0 || min > nom || nom > max {
                return Err(VbiosError::Bounds);
            }
            *clock = [min, max, nom];
        }
    }
    Ok(())
}

/// Virtual P-state 2.0: 15 entries of one level byte and ten 4-byte clocks, the first four valid.
#[inline(never)]
fn tesla_vpstates(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    let (table, _) = vpstate_v20(image, true)?;
    let form = table.whole()?.form();
    if table.version != 0x20 || form[0] < 12 || !crate::le::idx::eq(&form[1..], &[1, 15, 4, 10]) {
        return Err(VbiosError::Version);
    }
    for (selector, at) in out.vpstate_selectors.iter_mut().zip(table.at + VP_RATED..) {
        *selector = image.u8(at)?;
    }
    // RATED_TDP, TURBO_BOOST, BOOST and CUDA_MAX must name valid entries.
    if [0, 1, 2, 5]
        .into_iter()
        .any(|i| out.vpstate_selectors[i] >= 4)
    {
        return Err(VbiosError::Version);
    }
    for (index, row) in table.entries().enumerate() {
        let level = image.u8(row)?;
        let Some(vpstate) = out.vpstates.get_mut(index) else {
            if level != 0xff {
                return Err(VbiosError::Version);
            }
            continue;
        };
        if !(1..=0x0f).contains(&level) {
            return Err(VbiosError::Version);
        }
        for (domain, mhz) in vpstate.iter_mut().enumerate() {
            *mhz = (image.u32(table.sub(row, domain as u8)?)? & 0x3fff) as u16;
        }
        if vpstate[0] == 0 {
            return Err(VbiosError::Bounds);
        }
    }
    Ok(())
}

/// Decodes VBIOS Thermal Monitor Table 1.0 (`BIT 'P'` v2 `+0x94`, `_nv037435rm` -> `_nv060095rm`
/// -> `_nv000265rm` -> `_nv059442rm`) into `out.therm_monitors` for `0x20808543`.
#[inline(never)]
fn tesla_therm_monitors(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    // `_nv037435rm` (`0x26259b`): BIT 'P' v2 size < 0x98 leaves pointer 0 -> `_nv000265rm` returns
    // `NOT_SUPPORTED`, which `_nv059442rm` (`0xa67003`) treats as a valid empty E32 group.
    let Some(at) = if_present(image.pointer(perf, 0x94))? else {
        return Ok(());
    };
    // `_nv000265rm` (`0x2a4c1c`, `0x2a4c9c`, `0x2a4ccc`): major 1.x first, then hsz >= 4, esz >= 2.
    let sizes = |v| (v & 0xf0 == 0x10).then_some((4, 2));
    let table = image.header(at, Shape::Plain, sizes)?.whole()?;
    for (idx, row) in table.entries().enumerate() {
        let [class_id, phy_inst] = image.bytes(row)?;
        // `_nv000265rm` (`0x2a4cf3`): skip `class_id > 0x0b` (e.g. `0xff` INVALID).
        if class_id > 0x0b {
            continue;
        }
        let monitor = out.therm_monitors.get_mut(idx).ok_or(VbiosError::Bounds)?;
        *monitor = [class_id + 1, phy_inst];
        out.therm_monitor_mask |= 1u32 << idx;
    }
    Ok(())
}

/// Decodes VFE Table 3.0 (`BIT 'P'` v2 `+0x20`, `_nv013100rm`) into `out.vfe_vars` for `0x2080a0b3`.
#[inline(never)]
fn tesla_vfe_vars(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    perf: &Token,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    let at = image.pointer(perf, 0x20)?;
    let sizes = |v| (v & 0xf0 == 0x30).then_some((7, 0x11));
    let table = image.header(at, Shape::Plain, sizes)?.whole()?;
    out.vfe_polling_period_ms = image.u8(at + 6)?;
    let entry_size = table.entry_size;
    if matches!(entry_size, 0x12..=0x18) || out.vfe_polling_period_ms == 0 {
        return Err(VbiosError::Version);
    }
    for (idx, off) in table.entries().enumerate() {
        let kind = image.u8(off)?;
        if kind == 0 {
            continue;
        }
        let [min, max, p0] = [
            image.u32(off + 1)?,
            image.u32(off + 5)?,
            image.u32(off + 9)?,
        ];
        let (rm_type, ex0, ex1) = match kind {
            0x01 => (0x05, 0, 0),
            0x02 => (0x09, 0, 0),
            0x03 => (0x08, (p0 >> 3) & 0x1fe0, (p0 >> 11) & 0x1fe0),
            0x04 => (0x07, 0, 0),
            0x05 => (0x02, 0, 0),
            0x06 => (0x03, 0, 0),
            0x07 if (p0 & 0xff) <= 2 => (0x0a, 0, 0),
            0x08 if matches!(p0 & 0xff, 0 | 0xff) => (0x0b, 0x8000_0000, 0),
            0x09 => (0x0d, 0, 0),
            0x0a if entry_size >= 0x1d => (0x0f, 0, 0),
            0x0b if ((p0 >> 16) & 7) <= 3 => (0x11, 0, 0),
            0x0c => (0x12, (p0 >> 3) & 0x1fe0, (p0 >> 11) & 0x1fe0),
            _ => return Err(VbiosError::Version),
        };
        let row = out.vfe_vars.get_mut(idx).ok_or(VbiosError::Bounds)?;
        out.vfe_var_mask[idx / 8] |= 1u8 << (idx % 8);
        row[0] = rm_type;
        for (at, word) in [(1, min), (5, max), (9, ex0), (13, ex1)] {
            put(row, at, word);
        }
    }
    // A table without a variable counts as unusable.
    if out.vfe_var_mask.iter().all(|&mask| mask == 0) {
        return Err(VbiosError::Version);
    }
    Ok(())
}

/// Decodes VBIOS Frequency Controller Table 1.0 (`BIT 'C'` v2 `+0x18`, `_nv000184rm`)
/// into `out.freq_controllers` for `0x20809025`/`0x20809027`.
#[inline(never)]
fn tesla_freq_controllers(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    clock: &Token,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    let at = image.pointer(clock, 0x18)?;
    let sizes = |v| (v & 0xf0 == 0x10).then_some((6, 0x1a));
    let table = image.header(at, Shape::Plain, sizes)?.whole()?;
    out.freq_ctrl_sampling_ms = image.u16(at + 4)?;
    if !(1..=32).contains(&table.count) || out.freq_ctrl_sampling_ms == 0 {
        return Err(VbiosError::Version);
    }
    out.freq_ctrl_continuous = u8::from(table.header_size >= 7 && image.u8(at + 6)? & 1 != 0);
    for (slot, row) in table.entries().enumerate() {
        let kind = image.u8(row)? & 0x0f;
        if kind == 0 {
            continue;
        }
        let [dom_idx, id, mode, slowdown, poison] = image.bytes(row + 1)?;
        let dst = out
            .freq_controllers
            .get_mut(usize::from(out.freq_ctrl_count));
        let dst = dst.ok_or(VbiosError::Bounds)?;
        let clk_domain = TESLA_CLK_DOMAIN_MASKS.get(usize::from(dom_idx));
        let (Some(&clk_domain), 1) = (clk_domain, kind) else {
            return Err(VbiosError::Version);
        };
        crate::le::idx::zero(dst);
        // The gains, then the smallest and the largest voltage delta.
        for (to, at) in (8..28).step_by(4).zip((row + 6..).step_by(4)) {
            put(dst, to, image.u32(at)?);
        }
        if crate::le::idx::u32(dst, 20) as i32 > crate::le::idx::u32(dst, 24) as i32 {
            return Err(VbiosError::Bounds);
        }
        (dst[0], dst[1], dst[2], dst[3]) = (slot as u8, dom_idx, id, mode & 3);
        put(dst, 4, clk_domain);
        (dst[28], dst[29]) = (slowdown, poison & 1);
        // An index and a percentage each, in the longer entries.
        for (to, at) in [(34, 34), (30, 38)] {
            let word = if u32::from(table.entry_size) >= at + 4 {
                image.u32(row + at)?
            } else {
                0xff
            };
            dst[to] = word as u8;
            crate::le::idx::put_u16(dst, to + 2, (word >> 8) as u16);
        }
        // The 0x20809027 entries also hold two words, at +26 and +30, in bytes 38 and 42.
        if table.entry_size >= 0x22 {
            put(dst, 38, image.u32(row + 26)?);
            put(dst, 42, image.u32(row + 30)?);
        }
        out.freq_ctrl_count += 1;
    }
    (out.freq_ctrl_count > 0)
        .then_some(())
        .ok_or(VbiosError::Absent)
}

/// Decodes VBIOS ADC Device Table 1.0 (`BIT 'C'` v2 `+0x14`, `_nv037435rm` -> `_nv000181rm`)
/// into `out.adc_devices` for `0x208090a0`.
#[inline(never)]
fn tesla_adc_devices(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    clock: &Token,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    let at = image.pointer(clock, 0x14)?;
    let table = image
        .header(at, Shape::Plain, |v| (v == 0x10).then_some((9, 3)))?
        .whole()?;
    let flags = image.u8(at + 4)?;
    if !(1..=32).contains(&table.count) || flags >> 4 != 0 {
        return Err(VbiosError::Version);
    }
    out.adc_flags = flags;
    out.adc_vbios_cal = adc_fuse_decode(3, 0, image.u32(at + 5)?);
    for (slot, row) in table.entries().enumerate() {
        let [kind, rail, id] = image.bytes(row)?;
        if kind == 0 {
            continue;
        }
        let device = out.adc_devices.get_mut(usize::from(out.adc_count));
        let device = device.ok_or(VbiosError::Bounds)?;
        if kind != 1 || rail > 1 || !matches!(id, 0 | 3..=8 | 10) {
            return Err(VbiosError::Version);
        }
        *device = [slot as u8, rail, id];
        out.adc_count += 1;
    }
    (out.adc_count > 0).then_some(()).ok_or(VbiosError::Absent)
}

/// Decodes VBIOS NAFLL Device Table 1.0 (`BIT 'C'` v2 `+0x10`, `_nv037435rm` -> `_nv000238rm`)
/// into `out.nafll_devices` for `0x208090b0`.
#[inline(never)]
fn tesla_nafll_devices(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    clock: &Token,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    let at = image.pointer(clock, 0x10)?;
    let table = image
        .header(at, Shape::Plain, |v| (v == 0x10).then_some((4, 15)))?
        .whole()?;
    if !(1..=32).contains(&table.count) {
        return Err(VbiosError::Version);
    }
    if table.header_size >= 6 {
        out.nafll_max_overlay_slew = image.u16(at + 4)?;
    }
    for (table_idx, row) in table.entries().enumerate() {
        let kind = image.u8(row)?;
        if kind == 0 {
            continue;
        }
        let [dom_idx, id] = image.bytes(row + 1)?;
        let dev = out.nafll_devices.get_mut(usize::from(out.nafll_count));
        let dev = dev.ok_or(VbiosError::Bounds)?;
        let clk_domain = TESLA_CLK_DOMAIN_MASKS.get(usize::from(dom_idx));
        let flags = image.u16(row + 3)?;
        let [adc_logic, adc_sram] = image.bytes(row + 5)?;
        let (Some(clk_domain), 1, 0..=0xfe) = (clk_domain, kind, adc_logic) else {
            return Err(VbiosError::Version);
        };
        let mdiv_word = image.u16(row + 7)?;
        let skip = (mdiv_word >> 5) & 1 != 0 || clk_domain & NAFLL_SKIP_PLDIV_DOMAINS != 0;
        let [rail, vfe] = image.bytes(row + 9)?;
        #[rustfmt::skip]
        let fields = [
            table_idx as u8, dom_idx, id, (mdiv_word & 0x1f) as u8, u8::from(skip), (flags & 0x3) as u8,
            adc_logic, adc_sram, rail, vfe, ((flags >> 2) & 0xf) as u8, 0,
        ];
        for (to, from) in dev.iter_mut().zip(fields) {
            *to = from;
        }
        crate::le::idx::put_u16(dev, 12, image.u16(row + 11)?);
        crate::le::idx::put_u16(dev, 14, image.u16(row + 13)?);
        out.nafll_count += 1;
    }
    (out.nafll_count > 0)
        .then_some(())
        .ok_or(VbiosError::Absent)
}

/// Decodes the Clock Programming Table 1.0 for `0x2080901a` (`out.clock_steps`), `0x2080901d` and
/// `0x2080901f` (`out.clk_progs`). The second does not need the first, but a failed read refuses both.
#[inline(never)]
fn tesla_clock_programs(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    clock: &Token,
    out: &mut VbiosTeslaClocks,
) {
    let Ok((table, curves)) = clock_programs(image, clock) else {
        return;
    };
    let steps = tesla_clock_steps(image, table, out);
    out.clock_steps_read = steps.is_ok();
    if steps != Err(VbiosError::Unread) {
        out.clk_progs_read = tesla_clk_progs(image, table, curves, out).is_ok();
        if !out.clk_progs_read {
            out.clear_clk_progs();
        }
    }
}

/// The steps of each domain (`_nv057526rm` -> `_nv012515rm` -> `_nv020730rm`).
#[inline(never)]
fn tesla_clock_steps(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    if table.count == 0 {
        return Err(VbiosError::Absent);
    }
    for (domain, step) in out.clock_steps.iter_mut().enumerate() {
        step.clear();
        if domain == 5 || domain == 6 {
            continue;
        }
        let steps = out.programming[domain];
        let (first, last) = (steps as u8, (steps >> 8) as u8);
        if first > last || last >= table.count {
            return Err(VbiosError::Version);
        }
        let mut prev = 0u16;
        for index in first..=last {
            let row = table.entry(index).ok_or(VbiosError::Bounds)?;
            let source = (image.u8(row)? >> 4) & 0x7;
            let max_mhz = image.u16(row + 1)?;
            if source == 2 {
                if first != last || max_mhz < 50 {
                    return Err(VbiosError::Version);
                }
                step.kind = TeslaDomainSteps::KIND_NAFLL_2X;
            } else {
                let refused = source > 1
                    || max_mhz == 0
                    || max_mhz < prev
                    || (source == 0 && image.u8(row + 4)? != 0);
                if refused {
                    return Err(VbiosError::Version);
                }
                if max_mhz == prev {
                    continue;
                }
                step.kind = TeslaDomainSteps::KIND_DISCRETE;
            }
            if step.len >= 8 {
                return Err(VbiosError::Bounds);
            }
            crate::le::idx::put_u16(&mut step.values_le, usize::from(step.len) * 2, max_mhz);
            step.len += 1;
            prev = max_mhz;
        }
    }
    Ok(())
}

/// The programs themselves (`_nv013018rm`).
#[inline(never)]
fn tesla_clk_progs(
    image: &mut VbiosImage<impl FnMut(u32) -> Option<u32>>,
    table: Table,
    [curve_size, curve_count]: [u8; 2],
    out: &mut VbiosTeslaClocks,
) -> Result<(), VbiosError> {
    if table.count == 0
        || table.sub_size < 3
        || usize::from(table.sub_count) > MAX_CLK_PROG_SLAVES
        || curve_size < 2
        || curve_count > 3
    {
        return Err(VbiosError::Version);
    }
    for (prog, row) in out.clk_progs.iter_mut().zip(table.entries()) {
        let flags = image.u8(row)?;
        let kind = match flags & 0x7f {
            0x00 | 0x10 | 0x20 => 3u8, // CLK_PROG_1X_MASTER_RATIO
            0x01 | 0x11 | 0x21 => 4u8, // CLK_PROG_1X_MASTER_TABLE
            0x02 | 0x12 | 0x22 => 1u8, // CLK_PROG_1X (slave)
            _ => return Err(VbiosError::Version),
        };
        let source = (flags >> 4) & 0x7;
        crate::le::idx::zero(prog);
        prog[0] = kind;
        prog[1] = (flags & 0x80) | source;
        crate::le::idx::put_u16(prog, 2, image.u16(row + 1)?);
        if source == 0 {
            [prog[4], prog[5]] = image.bytes(row + 3)?;
        }
        (prog[6], prog[7], prog[8]) = (0xff, 0xff, 0xff);
        if is_master_clk_prog_kind(kind) {
            if source == 2 && table.entry_size > 12 {
                crate::le::idx::put_u32(prog, 9, image.u32(row + 5)?);
                crate::le::idx::put_u32(prog, 13, image.u32(row + 9)?);
            }
            for (at, curve) in (table.tail_of(row)..)
                .step_by(usize::from(curve_size))
                .zip(&mut prog[6..6 + usize::from(curve_count)])
            {
                *curve = image.u8(at)?;
            }
            let (slaves, _) = prog[CLK_PROG_SLAVES_OFF..].as_chunks_mut::<3>();
            for (index, slave) in (0..table.sub_count).zip(slaves) {
                let at = table.sub(row, index)?;
                let word = image.u16(at + 1)? & if kind == 3 { 0xff } else { 0x3fff };
                slave[0] = image.u8(at)?;
                put_u16(slave, 1, word);
            }
        }
    }
    (
        out.clk_prog_count,
        out.clk_prog_slave_count,
        out.clk_prog_vf_count,
    ) = (table.count, table.sub_count, curve_count);
    Ok(())
}

/// VBIOS Voltage Device Table 5.0 (`BIT 'P'` slot `0x0c`, regulator mode `3` = PWM)
/// parameters verified against 580.178.04 `_nv000251rm` (`6b5d1b1w`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosVoltPwmV50 {
    pub min_uv: u32,
    pub max_uv: u32,
    pub base_uv: i32,
    pub offset_scale_uv: i32,
}

impl VbiosVoltPwmV50 {
    /// Reads live core voltage (uV) from `NV_THERM_VID0_PWM` (`0x2_0340`, period bits `[11:0]`)
    /// and `NV_THERM_VID1_PWM` (`0x2_0344`, duty bits `[11:0]`), matching 580.178.04
    /// `_nv059252rm` (`edx == 4`) and `_nv000251rm` (`0x2a7630..0x2a7669`). 0 while a valid new duty
    /// has not taken effect: bit 31, which `_nv059252rm` returns inverted (`0xa884e0..0xa884e5`).
    #[inline(never)]
    pub fn live_volt_uv(&self, mut rd32: impl FnMut(u64) -> u32) -> Option<u32> {
        let raw_period = rd32(0x2_0340);
        let raw_duty = rd32(0x2_0344);
        if (raw_period >> 20) == 0xbad
            || raw_period == u32::MAX
            || (raw_duty >> 20) == 0xbad
            || raw_duty == u32::MAX
        {
            return None;
        }
        let period = raw_period & 0x0fff;
        let duty = raw_duty & 0x0fff;
        if period == 0 || duty > period {
            return None;
        }
        // `_nv000251rm` `0x2a7662..0x2a7669`: negative `offset_scale_uv` inverts raw duty.
        let eff_duty = if self.offset_scale_uv < 0 {
            period - duty
        } else {
            duty
        };
        let delta = (i64::from(eff_duty) * i64::from(self.offset_scale_uv)) / i64::from(period);
        let uv = i64::from(self.base_uv).checked_add(delta)?;
        if uv < i64::from(self.min_uv) || uv > i64::from(self.max_uv) {
            return None;
        }
        let uv = u32::try_from(uv).ok()?;
        let pending = raw_duty & crate::gpu::gv100_p0_boost::VID_PWM_TRIGGER != 0;
        (500_000..=1_500_000)
            .contains(&uv)
            .then_some(if pending { 0 } else { uv })
    }
}

use crate::gpu::gv100_pmu_tables::sign_extend_volt_22 as sign_extend_volt_v50_22;

/// Reads Maxwell/Kepler VBIOS Voltage Device Table 5.0 (`BIT 'P'` slot `0x0c`,
/// header version `0x50`, format `6b5d1b1w`, mode `3` = PWM) through 32-bit BAR0 reads
/// with no stack ROM buffer.
#[inline(never)]
pub fn read_prom_vbios_volt_pwm_v50(mut rd32: impl FnMut(u64) -> u32) -> Option<VbiosVoltPwmV50> {
    let mut image = open_prom_vbios_image(|addr| Some(rd32(addr)), false).ok()?;
    read_prom_vbios_volt_pwm_v50_from_image(&mut image).ok()
}

fn read_prom_vbios_volt_pwm_v50_from_image<R>(
    image: &mut VbiosImage<R>,
) -> Result<VbiosVoltPwmV50, VbiosError>
where
    R: FnMut(u32) -> Option<u32>,
{
    const VOLT_DEV_SLOT: u32 = 0x0c;
    const HEADER_MIN_BYTES: u32 = 26;
    const REGULATOR_MODE_PWM: u8 = 3;
    let token = image.token(BitTokenId::Perf, 2..=2, (VOLT_DEV_SLOT + 4) as u16)?;
    let ptr = image.pointer(&token, VOLT_DEV_SLOT)?;
    let ver = image.u8(ptr)?;
    let hsz = u32::from(image.u8(ptr + 1)?);
    if ver != 0x50 {
        return Err(VbiosError::Version);
    }
    if hsz < HEADER_MIN_BYTES || ptr.checked_add(hsz).is_none_or(|end| end > PROM_BYTES) {
        return Err(VbiosError::Bounds);
    }
    let mode = image.u8(ptr + 4)? & 0x0f;
    if mode != REGULATOR_MODE_PWM {
        return Err(VbiosError::Version);
    }
    let min_uv = image.u32(ptr + 10)? & 0x001f_ffff;
    let max_uv = image.u32(ptr + 14)? & 0x001f_ffff;
    let base_uv = sign_extend_volt_v50_22(image.u32(ptr + 18)?);
    let offset_scale_uv = sign_extend_volt_v50_22(image.u32(ptr + 22)?);
    if min_uv < 400_000 || max_uv > 1_600_000 || min_uv > max_uv || offset_scale_uv == 0 {
        return Err(VbiosError::Bounds);
    }
    Ok(VbiosVoltPwmV50 {
        min_uv,
        max_uv,
        base_uv,
        offset_scale_uv,
    })
}

/// Whether 580.178.04 adds the voltage part to the GPC PLL of a GM107: byte 4 of the noise-aware
/// PLL table (BIT 'C' version 1, word at byte 14; `_nv000300rm`, `_nv020657rm`). `None` when it
/// cannot be read.
pub fn try_read_prom_gm107_gpc_volt_flag(
    pri: bool,
    mut rd32: impl FnMut(u64) -> Option<u32>,
) -> Option<bool> {
    let mut status = PromReadStatus::default();
    let header = status.find_bit(&mut rd32, pri, true)?;
    let mut rd = status.pri(pri, rd32);
    let result = (|| {
        let (token, size) = prom_token_in_header(&mut rd, header, (BitTokenId::Clock, 1), 0)?;
        if size < 16 {
            return Some(false);
        }
        let table = u32::from(prom_u16(&mut rd, token + 14));
        if table == 0 {
            return Some(false);
        }
        if table.checked_add(5)? > PROM_BYTES {
            return None;
        }
        let version = prom_u8(&mut rd, table);
        let header_size = prom_u8(&mut rd, table + 1);
        if version > 0x20 || header_size < 0x0b {
            return Some(false);
        }
        Some(prom_u8(&mut rd, table + 4) != 0)
    })();
    drop(rd);
    status.finish(result)
}

/// Whether 580.178.04 builds its VOLT 3.x rail, device and policy objects from this VBIOS.
///
/// The volt load `_nv060807rm` calls `_nv060808rm`, which builds the three groups in turn
/// (`_nv060970rm`, `_nv060941rm`, `_nv060945rm`). When all of them succeed it sets OBJVOLT
/// `+0x152`, and `0x20802605` (`_nv058697rm`) then answers `NOT_SUPPORTED`. When one of them
/// finds no table or an empty group it returns `0x56`, and the load takes the legacy speedo and
/// voltage-map path (`_nv060929rm`) instead.
///
/// The three tables are BIT `'P'` version 2 dwords 26, 27 and 28. `_nv037435rm` stores them at
/// VBIOS object `+0x440`/`+0x444`/`+0x448`, and its format reader fetches them only from a
/// token of `0x74` bytes or more (`29d`). A shorter token leaves all three at 0.
///
/// `Some(true)`: all three tables are present and each holds an entry that stock constructs.
/// `Some(false)`: a table is absent, or no entry of it is constructed (legacy path).
/// `None`: the VBIOS has no BIT `'P'` version 2 token, or holds a table this function does not
/// model. Unmodelled tables are versions other than `0x1x`, and headers or entries whose size
/// makes stock fail the whole volt load with `0x40`.
///
/// Not modelled: an entry of a constructed type whose construction fails at run time. Stock
/// frees such an entry; a device of type 1 or 2 also depends on the rail group, a GPIO and a
/// PWM source. Such an entry is counted as constructed here.
///
/// REA records: `reports/vbios-voltage-map-rea/` for the legacy path. Hardware: stock
/// 580.196.07 answers the VOLT 3.x rail and device controls `0x2080b202`/`0x2080b205` on a
/// V100, so it built these groups there (`HANDOFF.md`, section 0-Z).
/// Shared `_nv060808rm` VOLT 3.x 3-group chain (`BIT 'P'` v2 dwords 26..=28), returning the
/// Voltage Rail Table (`+0x68`) and Voltage Policy Table (`+0x70`) headers.
fn volt3x_tables_in(
    rd32: &mut impl FnMut(u64) -> u32,
    header: BitDirHeader,
) -> Option<Option<(PerfGroupTable, PerfGroupTable)>> {
    // `_nv037435rm` reads BIT 'P' v2 dwords 26.. only with its `29d` format (token > 0x73 bytes).
    let Some(loc) = prom_bit_perf_group_in(rd32, header, 0x74)? else {
        return Some(None);
    };
    let Some(rails) = PerfGroupTable::at_slot(rd32, loc, 26 * 4)? else {
        return Some(None);
    };
    if !rails.rails_built()? {
        return Some(None);
    }
    let Some(devs) = PerfGroupTable::at_slot(rd32, loc, 27 * 4)? else {
        return Some(None);
    };
    if !devs.devices_built(rd32)? {
        return Some(None);
    }
    let Some(policies) = PerfGroupTable::at_slot(rd32, loc, 28 * 4)? else {
        return Some(None);
    };
    Some(Some((rails, policies)))
}

#[inline(never)]
pub fn read_prom_vbios_volt3x_built(mut rd32: impl FnMut(u64) -> u32) -> Option<bool> {
    let header = prom_bit_scan(&mut rd32, true)?;
    match volt3x_tables_in(&mut rd32, header)? {
        Some((_, policies)) => policies.policies_built(&mut rd32),
        None => Some(false),
    }
}

/// Decodes the active VOLT 3.x rail bitmask (`BIT 'P'` v2 slot `0x68`, `_nv000277rm` ->
/// `_nv000915rm` + `_nv060773rm`) after verifying the `_nv060808rm` 3-group chain; returns
/// `None` when VOLT 3.x is not built, any rail has zero `bootVoltageuV`, or any read/PRI fails.
#[inline(never)]
pub fn try_read_prom_vbios_volt_rail_mask(
    pri: bool,
    mut rd: impl FnMut(u64) -> Option<u32>,
) -> Option<u32> {
    let mut s = PromReadStatus::default();
    let header = s.find_bit(&mut rd, pri, true)?;
    let mask = {
        let mut r = s.pri(pri, &mut rd);
        let (rails, policies) = volt3x_tables_in(&mut r, header)??;
        if !policies.policies_built(&mut r)? {
            return None;
        }
        // `_nv000915rm` (`0x2a5589`) reads all `count` entries before `_nv060958rm` skips
        // out-of-HAL indices; require the full table extent to fit in `PROM_BYTES`.
        if !crate::gpu::rom_bit::table_extent_fits(
            PROM_BYTES as usize,
            rails.ptr as usize,
            rails.header_size as usize,
            rails.entry_size as usize,
            rails.count as usize,
        ) {
            return None;
        }
        let mask = rails.rail_mask()?;
        let active = mask.count_ones();
        // `_nv060773rm` (`0x9ca9cd`) rejects any constructed rail with `bootVoltageuV == 0`.
        for idx in 0..active {
            let off = rails.ptr + rails.header_size + idx * rails.entry_size;
            if prom_u32(&mut r, off) == 0 {
                return None;
            }
        }
        mask
    };
    (!s.failed).then_some(mask)
}

/// `0x2080b213` (`NV2080_CTRL_CMD_VOLT_VOLT_RAILS_GET_CONTROL`, `1,036` B, `_nv058691rm` ->
/// `_nv060782rm` -> `_nv017919rm` -> `_nv060778rm` -> `_nv060747rm` -> `_nv018077rm`).
///
/// `_nv017919rm` writes `super.type = 0xff` (`params[0]`) before validating the E32 `objMask`
/// (`params[4..8]`) as a subset of `rail_mask` (`_nv018067rm` -> `INVALID_DATA` `0x25`). For each
/// selected rail `idx`, `_nv060778rm` indexes `0x0c + idx * 0x20`: `_nv018077rm` writes
/// `entry[0] = 2` (`VOLT_RAIL_3X` v1.0), and `_nv060747rm` writes zeroed `voltOffsetuV[6]`
/// (`+4..+28`, `_nv060774rm`) and `0x8a(%rail) = 0` (`+28`, `_nv016643rm` no-op on v1.0).
/// `_nv060782rm` then writes `params[8] = 0` (`0x2a1(%pVoltRails)`, `_nv060966rm`).
#[inline(never)]
pub fn volt_rails_get_control(rail_mask: Option<u32>, params: &mut [u8]) -> NvStatus {
    if params.len() < 0x40c {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(mask) = rail_mask.filter(|&m| m != 0) else {
        return status::NOT_SUPPORTED;
    };
    params[0] = 0xff;
    let caller_mask = crate::le::idx::u32(params, 4);
    if (caller_mask & !mask) != 0 {
        return status::INVALID_DATA;
    }
    for idx in 0..32 {
        if (caller_mask & (1u32 << idx)) == 0 {
            continue;
        }
        let base = 0x0c + idx * 0x20;
        params[base] = 2;
        crate::le::idx::zero(&mut params[base + 4..base + 0x1c]);
        params[base + 0x1c] = 0;
    }
    params[8] = 0;
    status::OK
}

/// `0x2080b213` dispatched from `GpuFacts::vbios_volt_rail_mask`.
#[inline(never)]
pub fn volt_rails_get_control_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    volt_rails_get_control(gpu.vbios_volt_rail_mask, params)
}

/// Maximum VOLT 3.x policy slots (`BOARDOBJGRP_E32`, `_nv016605rm` `0x9d4148`).
pub const MAX_VBIOS_VOLT_POLICIES: usize = 32;

/// Decoded VBIOS Voltage Policy Table 1.0 (`BIT 'P'` v2 slot `0x70`) for `0x2080b209`/`0x2080b211`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosVoltPolicies {
    pub obj_mask: u32,
    pub policy_type: [u8; MAX_VBIOS_VOLT_POLICIES],
    pub words_le: [u8; MAX_VBIOS_VOLT_POLICIES * 12],
    /// `interSwitchDelayus` (`u16` LE per policy, `off + 5` in `_nv000276rm`) for types `2` and `4`.
    pub inter_switch_delay_le: [u8; MAX_VBIOS_VOLT_POLICIES * 2],
}

impl VbiosVoltPolicies {
    pub const EMPTY: Self = Self {
        obj_mask: 0,
        policy_type: [0; MAX_VBIOS_VOLT_POLICIES],
        words_le: [0; MAX_VBIOS_VOLT_POLICIES * 12],
        inter_switch_delay_le: [0; MAX_VBIOS_VOLT_POLICIES * 2],
    };
}

#[inline(never)]
pub fn reset_vbios_volt_policies(out: &mut VbiosVoltPolicies) {
    out.obj_mask = 0;
    crate::le::idx::zero(&mut out.policy_type);
    crate::le::idx::zero(&mut out.words_le);
    crate::le::idx::zero(&mut out.inter_switch_delay_le);
}

#[inline(never)]
pub fn copy_vbios_volt_policies(dst: &mut VbiosVoltPolicies, src: &VbiosVoltPolicies) {
    dst.obj_mask = src.obj_mask;
    crate::le::idx::copy(&mut dst.policy_type, &src.policy_type);
    crate::le::idx::copy(&mut dst.words_le, &src.words_le);
    crate::le::idx::copy(&mut dst.inter_switch_delay_le, &src.inter_switch_delay_le);
}

/// Decodes VBIOS Voltage Policy Table 1.0 (`_nv000276rm` + `_nv060945rm`) after verifying the
/// `_nv060808rm` rail/device/policy chain; resets `out` and fails closed on any read/PRI fault.
#[inline(never)]
pub fn try_read_prom_vbios_volt_policies_into(
    pri: bool,
    mut rd: impl FnMut(u64) -> Option<u32>,
    out: &mut VbiosVoltPolicies,
) -> bool {
    reset_vbios_volt_policies(out);
    let mut s = PromReadStatus::default();
    let Some(header) = s.find_bit(&mut rd, pri, true) else {
        return false;
    };
    {
        let mut r = s.pri(pri, &mut rd);
        let Some(Some((_, t))) = volt3x_tables_in(&mut r, header) else {
            return false;
        };
        let fits = crate::gpu::rom_bit::table_extent_fits(
            PROM_BYTES as usize,
            t.ptr as usize,
            t.header_size as usize,
            t.entry_size as usize,
            t.count as usize,
        );
        if t.version & 0xf0 != 0x10
            || t.header_size < 4
            || t.entry_size < 9
            || t.count == 0
            || !fits
        {
            return false;
        }
        for idx in 0..t.count as usize {
            let off = t.ptr + t.header_size + (idx as u32) * t.entry_size;
            let raw_type = prom_u8(&mut r, off);
            if !(1..=5).contains(&raw_type) {
                continue;
            }
            if idx >= MAX_VBIOS_VOLT_POLICIES {
                reset_vbios_volt_policies(out);
                return false;
            }
            let p0 = prom_u32(&mut r, off + 1);
            let w = match raw_type {
                1 => [p0 & 0xff, 0, 0],
                2 | 3 => {
                    let (lo0, lo1) = ((p0 >> 16) & 0xff, (p0 >> 24) & 0xff);
                    let (dmin, dmax) = if t.entry_size > 0x12 {
                        let e = u32::from(prom_u16(&mut r, off + 17));
                        (lo0 | ((e & 0xff) << 8), lo1 | (e & 0xff00))
                    } else {
                        let x = |v| if v == 0xff { 0xffff } else { v };
                        (x(lo0), x(lo1))
                    };
                    [(p0 & 0xffff) | (dmin << 16), dmax, 0]
                }
                4 if t.entry_size > 0x10 => [
                    p0 & 0xff,
                    prom_u32(&mut r, off + 9),
                    prom_u32(&mut r, off + 13),
                ],
                4 => [p0 & 0xff, 0, 0],
                _ => [p0, 0, 0],
            };
            for (j, &val) in w.iter().enumerate() {
                put(&mut out.words_le, idx * 12 + j * 4, val);
            }
            if matches!(raw_type, 2 | 4) {
                crate::le::idx::put_u16(
                    &mut out.inter_switch_delay_le,
                    idx * 2,
                    prom_u16(&mut r, off + 5),
                );
            }
            out.policy_type[idx] = raw_type;
            out.obj_mask |= 1u32 << idx;
        }
    }
    if s.failed || out.obj_mask == 0 {
        reset_vbios_volt_policies(out);
        return false;
    }
    true
}

/// `0x2080b209` (`NV2080_CTRL_CMD_VOLT_VOLT_POLICIES_GET_INFO`, 524 B, `_nv058689rm`).
/// `_nv018068rm`/`_nv018056rm` returns `INVALID_ARGUMENT` (`0x1f`) untouched on any invalid mask
/// bit; `_nv000276rm` (`0x2aa5d9..0x2aa5f0`) always leaves `perfCoreVfSeqPolicyIdx` (`+0x08`) 0.
#[inline(never)]
pub fn volt_policies_get_info(policies: Option<&VbiosVoltPolicies>, params: &mut [u8]) -> NvStatus {
    if params.len() < 0x20c {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(p) = policies.filter(|p| p.obj_mask != 0) else {
        return status::NOT_SUPPORTED;
    };
    let caller_mask = crate::le::idx::u32(params, 4);
    if (caller_mask & p.obj_mask) != caller_mask {
        return status::INVALID_ARGUMENT;
    }
    zero_slice(params);
    params[0] = 0xff;
    put(params, 4, p.obj_mask);
    for idx in 0..MAX_VBIOS_VOLT_POLICIES {
        if (p.obj_mask & (1u32 << idx)) != 0 {
            let base = 0x0c + idx * 0x10;
            params[base] = p.policy_type[idx];
            params[base + 1] = p.policy_type[idx];
            let b = idx * 12;
            crate::le::idx::copy(&mut params[base + 4..base + 16], &p.words_le[b..b + 12]);
        }
    }
    status::OK
}

/// `0x2080b209` dispatched from `GpuFacts::vbios_volt_policies`.
#[inline(never)]
pub fn volt_policies_get_info_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    match gpu.vbios_volt_policies {
        Some(h) => h.with_table(|t| volt_policies_get_info(t, params)),
        None => volt_policies_get_info(None, params),
    }
}

/// `0x2080b211` (`NV2080_CTRL_CMD_VOLT_VOLT_POLICIES_GET_CONTROL`, 520 B, `_nv058687rm` ->
/// `_nv017919rm` -> `_nv012211rm` -> `_nv016603rm`).
///
/// `_nv017919rm` writes `super.type = 0xff` (`params[0]`, `_nv017926rm`) before validating the E32
/// `objMask` (`params[4..8]`) as a subset of `p.obj_mask` (`_nv018067rm` -> `INVALID_DATA` `0x25`).
/// For each selected policy `idx`, `_nv016603rm` indexes `0x08 + idx * 0x10` and dispatches:
/// - Types `1` / `5` (`_nv060717rm`): `entry[0] = type`, `entry[1] = type`.
/// - Type `2` (`_nv016616rm` -> `_nv060716rm`): `entry[0] = 2`, `offsetDeltaMin/Max = 0` (`+4`/`+8`),
///   `interSwitchDelayus` (`+12`).
/// - Type `3` (`_nv060716rm`): `entry[0] = 3`, `offsetDeltaMin/Max = 0` (`+4`/`+8`).
/// - Type `4` (`_nv016615rm`): `entry[0] = 4`, `interSwitchDelayus` (`+6`).
#[inline(never)]
pub fn volt_policies_get_control(
    policies: Option<&VbiosVoltPolicies>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 0x208 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(p) = policies.filter(|p| p.obj_mask != 0) else {
        return status::NOT_SUPPORTED;
    };
    params[0] = 0xff;
    let caller_mask = crate::le::idx::u32(params, 4);
    if (caller_mask & !p.obj_mask) != 0 {
        return status::INVALID_DATA;
    }
    for idx in 0..MAX_VBIOS_VOLT_POLICIES {
        if (caller_mask & (1u32 << idx)) == 0 {
            continue;
        }
        let base = 0x08 + idx * 0x10;
        let ptype = p.policy_type[idx];
        params[base] = ptype;
        match ptype {
            1 | 5 => params[base + 1] = ptype,
            2 => {
                put(params, base + 4, 0);
                put(params, base + 8, 0);
                crate::le::idx::copy(
                    &mut params[base + 12..base + 14],
                    &p.inter_switch_delay_le[idx * 2..idx * 2 + 2],
                );
            }
            3 => {
                put(params, base + 4, 0);
                put(params, base + 8, 0);
            }
            4 => crate::le::idx::copy(
                &mut params[base + 6..base + 8],
                &p.inter_switch_delay_le[idx * 2..idx * 2 + 2],
            ),
            _ => {}
        }
    }
    status::OK
}

/// `0x2080b211` dispatched from `GpuFacts::vbios_volt_policies`.
#[inline(never)]
pub fn volt_policies_get_control_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    match gpu.vbios_volt_policies {
        Some(h) => h.with_table(|t| volt_policies_get_control(t, params)),
        None => volt_policies_get_control(None, params),
    }
}

/// Decoded VBIOS Voltage Device Table 1.0 (`BIT 'P'` v2 slot `0x6c`) for `0x2080b205`
/// (`_nv058682rm`) and `0x2080b207` (`_nv058681rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosVoltDevices {
    pub obj_mask: u32,
    pub entries_le: [u8; 32 * 56],
    pub switch_delay_us_le: [u8; 32 * 2],
}

impl VbiosVoltDevices {
    pub const EMPTY: Self = Self {
        obj_mask: 0,
        entries_le: [0; 32 * 56],
        switch_delay_us_le: [0; 32 * 2],
    };
    #[inline(never)]
    pub fn reset(&mut self) {
        self.obj_mask = 0;
        crate::le::idx::zero(&mut self.entries_le);
        crate::le::idx::zero(&mut self.switch_delay_us_le);
    }
}

/// Resets a [`VbiosVoltDevices`] slot in place without synthesizing `memset`.
#[inline(never)]
pub fn reset_vbios_volt_devices(dst: &mut VbiosVoltDevices) {
    dst.reset();
}

/// Copies a [`VbiosVoltDevices`] table into `dst` without synthesizing `memcpy`.
#[inline(never)]
pub fn copy_vbios_volt_devices(dst: &mut VbiosVoltDevices, src: &VbiosVoltDevices) {
    dst.obj_mask = src.obj_mask;
    crate::le::idx::copy(&mut dst.entries_le, &src.entries_le);
    crate::le::idx::copy(&mut dst.switch_delay_us_le, &src.switch_delay_us_le);
}

/// Decodes VBIOS Voltage Device Table 1.0 PWM entries (`24..=31`-byte rows, `_nv000275rm` +
/// `_nv060941rm` + `_nv060679rm`) after verifying the `_nv060808rm` rail/device/policy chain;
/// resets `out` and fails closed on any unmodelled entry type/format, invalid field, or read fault.
#[inline(never)]
pub fn try_read_prom_vbios_volt_devices_into(
    pri: bool,
    mut rd: impl FnMut(u64) -> Option<u32>,
    out: &mut VbiosVoltDevices,
) -> bool {
    use crate::gpu::dcb_gpio::{
        find_dcb41_gpio_by_func_with as find_gpio, find_dcb41_gpio_table_with as find_tbl,
    };
    use crate::gpu::gv100_pmu_tables::{volt_domain_from_idx, volt_pwm_step_uv};
    use crate::gpu::rom_bit::table_extent_fits;
    const HW: [u8; 6] = [0x5d, 0x57, 0x55, 0x54, 0x53, 0x5e];
    const SRC: [u8; 6] = [4, 5, 7, 8, 9, 3];
    const LEN: usize = PROM_BYTES as usize;
    out.reset();
    let mut s = PromReadStatus::default();
    let ok = (|| -> Option<()> {
        let header = s.find_bit(&mut rd, pri, true)?;
        let (rails, rail_mask, d) = {
            let mut r = s.pri(pri, &mut rd);
            let loc = prom_bit_perf_group_in(&mut r, header, 0x74)??;
            let rails = PerfGroupTable::at_slot(&mut r, loc, 0x68)??;
            let mask = rails.rail_mask()?;
            let d = PerfGroupTable::at_slot(&mut r, loc, 0x6c)??;
            d.devices_built(&mut r)?.then_some(())?;
            let pol = PerfGroupTable::at_slot(&mut r, loc, 0x70)??;
            pol.policies_built(&mut r)?.then_some((rails, mask, d))?
        };
        let [hs, es, n] = [d.header_size, d.entry_size, d.count].map(|v| v as usize);
        if d.version & 0xf0 != 0x10 || hs < 4 || !(24..=31).contains(&es) {
            return None;
        }
        if !table_extent_fits(LEN, d.ptr as usize, hs, es, n) {
            return None;
        }
        let (mut dcb_gpio, mut default_domains) = (None::<usize>, 0u8);
        for idx in 0..n {
            let off = d.ptr + d.header_size + (idx as u32) * d.entry_size;
            let w: [u32; 6] = {
                let mut r = s.pri(pri, &mut rd);
                match prom_u8(&mut r, off) {
                    0 => continue,
                    2 if idx < 32 => {}
                    _ => return None,
                }
                core::array::from_fn(|j| prom_u32(&mut r, off + (j as u32) * 4))
            };
            let v_dom = (w[0] >> 8) as u8;
            let dom = volt_domain_from_idx(rails.byte4, v_dom);
            let raw_op = (w[2] >> 24) as u8;
            let (op, min_uv, max_uv) = (raw_op.wrapping_add(1), w[2] & 0xff_ffff, w[3] & 0xff_ffff);
            let (base, scale) = (sign_extend_volt_v50_22(w[4]), sign_extend_volt_v50_22(w[5]));
            let freq = w[1] & 0xff_ffff;
            if dom == 0 || rail_mask & (1 << v_dom) == 0 || raw_op > 2 || w[0] >> 16 == 0 {
                return None;
            }
            if min_uv == 0 || min_uv > max_uv || base == 0 || scale == 0 || freq == 0 {
                return None;
            }
            if op == 1 && (w[3] >> 24) & 1 != 0 {
                return None;
            }
            let (src, clk_hz) = match (op, dom) {
                (1, 1..=3) => {
                    if (default_domains & (1u8 << dom)) != 0 {
                        return None;
                    }
                    default_domains |= 1u8 << dom;
                    let mut r = s.pri(pri, &mut rd);
                    let mut rd_u8 = |at: usize| prom_byte_opt(&mut r, at);
                    let tbl = match dcb_gpio {
                        Some(t) => t,
                        None => *dcb_gpio.insert(find_tbl(LEN, &mut rd_u8)??),
                    };
                    let f = [0x81, 0x82, 0xdc][usize::from(dom - 1)];
                    let hw = find_gpio(tbl, LEN, f, &mut rd_u8)?.out_hw_enum;
                    let src = SRC[HW.iter().position(|&h| h == hw)?];
                    (src, if src == 3 { 27_000_000 } else { 108_000_000 })
                }
                (2 | 3, 1 | 2) => (0x0c + (op - 1) * 2 + (dom - 1), 27_000_000),
                _ => return None,
            };
            let (per, max_per) = (clk_hz / freq, if src == 3 { 0x1fff } else { 0x0fff });
            if !(1..=max_per).contains(&per) {
                return None;
            }
            let s_k = (w[4] >> 24) as u8;
            let step = volt_pwm_step_uv(per, base, scale, min_uv, max_uv, s_k, true)?;
            let e = &mut out.entries_le[idx * 56..(idx + 1) * 56];
            let hdr = 0x0303 | (u32::from(dom) << 16) | (w[1] & 0xff00_0000);
            let w1 = [hdr, u32::from(op), min_uv, max_uv, step];
            let w2 = [scale as u32, u32::from(src), per, 0xff, u32::MAX];
            for j in 0..5 {
                put(e, j * 4, w1[j]);
                put(e, 24 + j * 4, w2[j]);
            }
            put(e, 20, base as u32);
            crate::le::idx::put_u16(&mut out.switch_delay_us_le, idx * 2, (w[0] >> 16) as u16);
            out.obj_mask |= 1u32 << idx;
        }
        Some(())
    })();
    if ok.is_none() || s.failed || out.obj_mask == 0 {
        out.reset();
        return false;
    }
    true
}

/// `0x2080b205` (`NV2080_CTRL_CMD_VOLT_VOLT_DEVICES_GET_INFO`, 1800 B, `_nv058682rm` ->
/// `_nv017920rm` / `_nv018055rm` `boardObjGrpMaskExport`: `super.objMask` is OUT-only).
#[inline(never)]
pub fn volt_devices_get_info(devices: Option<&VbiosVoltDevices>, params: &mut [u8]) -> NvStatus {
    if params.len() < 0x708 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(d) = devices.filter(|d| d.obj_mask != 0) else {
        return status::NOT_SUPPORTED;
    };
    zero_slice(params);
    params[0] = 0xff;
    put(params, 4, d.obj_mask);
    for idx in 0..32 {
        if (d.obj_mask & (1u32 << idx)) != 0 {
            let b = idx * 56;
            crate::le::idx::copy(&mut params[8 + b..64 + b], &d.entries_le[b..b + 56]);
        }
    }
    status::OK
}

/// `0x2080b207` (`NV2080_CTRL_CMD_VOLT_VOLT_DEVICES_GET_CONTROL`, 392 B, `_nv058681rm` ->
/// `_nv017919rm` -> `_nv016569rm` -> `_nv060672rm` / `_nv018077rm`).
///
/// `_nv017919rm` writes `super.type = 0xff` (`params[0]`, `_nv017926rm`) before validating the E32
/// `objMask` (`params[4..8]`) as a subset of `d.obj_mask` (`_nv018067rm` -> `INVALID_DATA` `0x25`).
/// For each selected device `idx`, `_nv016569rm` indexes `0x08 + idx * 12` and `_nv060672rm` (not
/// overridden by `VOLT_DEVICE_PWM` `_nv060662rm`) writes `entry[0] = type`, `entry[1] = type`, and
/// `entry[4..8] = switchDelayus` (`u32` LE, zero-extended from the VBIOS `u16` at entry bytes
/// `2..4` by `_nv000275rm`), leaving all other bytes untouched.
#[inline(never)]
pub fn volt_devices_get_control(devices: Option<&VbiosVoltDevices>, params: &mut [u8]) -> NvStatus {
    if params.len() < 0x188 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(d) = devices.filter(|d| d.obj_mask != 0) else {
        return status::NOT_SUPPORTED;
    };
    params[0] = 0xff;
    let caller_mask = crate::le::idx::u32(params, 4);
    if (caller_mask & !d.obj_mask) != 0 {
        return status::INVALID_DATA;
    }
    for idx in 0..32 {
        if (caller_mask & (1u32 << idx)) == 0 {
            continue;
        }
        let base = 0x08 + idx * 12;
        let dev_type = d.entries_le[idx * 56];
        params[base] = dev_type;
        params[base + 1] = dev_type;
        put(
            params,
            base + 4,
            u32::from(crate::le::idx::u16(&d.switch_delay_us_le, idx * 2)),
        );
    }
    status::OK
}

/// `0x2080b207` dispatched from `GpuFacts::vbios_volt_devices`.
#[inline(never)]
pub fn volt_devices_get_control_for_gpu(
    gpu: &crate::rmapi::gpu::GpuFacts,
    params: &mut [u8],
) -> NvStatus {
    match gpu.vbios_volt_devices {
        Some(h) => h.with_table(|t| volt_devices_get_control(t, params)),
        None => volt_devices_get_control(None, params),
    }
}

/// Filters PRI error words before extracting clock bytes. All ones is valid ROM data.
fn clock_prom_word(word: Option<u32>) -> Option<u32> {
    word.filter(|word| word >> 20 != 0xbad)
}

/// Adapts fallible input to the shared PROM parsers and discards any parse that used a stand-in.
/// Nothing is read after the first failure.
#[derive(Default)]
struct PromReadStatus {
    failed: bool,
}

impl PromReadStatus {
    fn reader(&mut self, mut read: impl FnMut(u64) -> Option<u32>) -> impl FnMut(u64) -> u32 {
        move |addr| {
            let word = if self.failed { None } else { read(addr) };
            self.failed = word.is_none();
            word.unwrap_or(0)
        }
    }

    fn pri(&mut self, p: bool, mut rd: impl FnMut(u64) -> Option<u32>) -> impl FnMut(u64) -> u32 {
        self.reader(move |a| if p { clock_prom_word(rd(a)) } else { rd(a) })
    }
    /// Scans for a BIT header ignoring `0xbad*` in pre-BIT scan payload, then re-checks the header on BAR0.
    fn find_bit(
        &mut self,
        mut rd: impl FnMut(u64) -> Option<u32>,
        pri: bool,
        verify: bool,
    ) -> Option<BitDirHeader> {
        let h = prom_bit_scan(&mut self.reader(&mut rd), verify)?;
        if !pri {
            return (!self.failed).then_some(h);
        }
        let (h, ok) = {
            let mut r = self.pri(true, rd);
            let mut c = |at| prom_byte_opt(&mut r, at);
            let h = BitDirHeader::read_with(&mut c, h.offset, PROM_BYTES as usize)?;
            let ok = (1..=64).contains(&h.token_count)
                && h.has_valid_sizes()
                && (!verify || h.validate(&mut c, PROM_BYTES as usize).is_some());
            (h, ok)
        };
        (!self.failed && ok).then_some(h)
    }

    fn finish<T>(self, result: Option<T>) -> Option<T> {
        if self.failed {
            None
        } else {
            result
        }
    }
}

/// The 20 bytes that `0x20802605` (`_nv058697rm`) copies from OBJVOLT when stock 580.178.04 took
/// the legacy volt load (`_nv060929rm`), i.e. when [`read_prom_vbios_volt3x_built`] is
/// `Some(false)`:
///
/// | Bytes | OBJVOLT | Value |
/// |---|---|---|
/// | 0..4 | `+0x6b0` | speedo: header word 10 when non-zero, else VBIOS field 7 |
/// | 4..8 | `+0x6b8` | speedo version: VBIOS field 8 (`_nv060924rm`) |
/// | 8..12 | `+0x6bc` | voltage-map header byte 4 `& 7` |
/// | 12..14 | `+0x6c0` | header word 5 |
/// | 14 | `+0x6c2` | entry count |
/// | 15 | `+0x6c3` | `0xff`: set before the load, written only for a version `0x10` table |
/// | 16 | `+0x6c4` | header byte 7 |
/// | 17 | `+0x6c5` | header byte 12, `0xff` when the header has none |
/// | 18 | `+0x6c6` | header byte 8 |
/// | 19 | `+0x6c7` | header byte 9, `0xff` when the header has none |
///
/// The voltage map (`_nv000274rm`) is the table at BIT `'P'` version 2 dword 8. `prom` and
/// `fuse` read one BAR0 register each, or return `None` when the read fails.
///
/// `None` when a read failed, or a part is missing or not modelled: stock then leaves the block
/// partly filled. The entry links are not checked: `_nv000274rm` has filled the whole block before
/// `_nv060929rm` follows them, and a refused chain does not clear it. Not
/// modelled either: the registry overrides `RMHwSpeedoOverride`, `RmPmgrSpeedoCoefficient` and
/// `RmPmgrSpeedoOffset`, and the virtualized modes in which stock skips this load (OBJVOLT
/// `+0x14a` clear, from GPU `+0x90e`/`+0x4de2`).
#[inline(never)]
pub fn read_prom_volt_legacy_block(
    prom: impl FnMut(u64) -> Option<u32>,
    fuse: impl FnMut(u64) -> Option<u32>,
) -> Option<[u8; 20]> {
    let mut status = PromReadStatus::default();
    let block = decode_volt_legacy_block(status.reader(prom), fuse);
    status.finish(block)
}

/// [`read_prom_volt_legacy_block`] over a PROM reader that cannot report a failed read.
#[inline(always)]
fn decode_volt_legacy_block(
    mut rd32: impl FnMut(u64) -> u32,
    mut fuse: impl FnMut(u64) -> Option<u32>,
) -> Option<[u8; 20]> {
    const VOLTAGE_MAP_SLOT: u32 = 8 * 4;
    const FIELD_SPEEDO: u8 = 7;
    const FIELD_SPEEDO_VERSION: u8 = 8;

    let (token, image0_end, delta) = prom_bit_perf_v2_token(&mut rd32, VOLTAGE_MAP_SLOT + 4)?;
    let raw = prom_u32(&mut rd32, token + VOLTAGE_MAP_SLOT);
    let map = crate::gpu::vbios_voltage_map::voltage_map20_header_with(
        adjust_prom_ptr(raw, image0_end, delta)?,
        |at| (at < PROM_BYTES).then(|| prom_u8(&mut rd32, at)),
    )?;

    // BIT 'V' version 1 (`3w`): word 0 the field table, word 1 the register table.
    let header = prom_bit_scan(&mut rd32, true)?;
    let (token, _) = prom_token_in_header(&mut rd32, header, (BitTokenId::Virtual, 1), 6)?;
    let fields = u32::from(prom_u16(&mut rd32, token));
    let registers = u32::from(prom_u16(&mut rd32, token + 2));
    let mut field = |id| prom_vfield_fuse(&mut rd32, (fields, registers), id, &mut fuse);
    let version = field(FIELD_SPEEDO_VERSION)?;
    let fused = field(FIELD_SPEEDO)?;
    let speedo = match map.word10 {
        Some(word) if word != 0 => u32::from(word),
        _ => fused,
    };

    let mut block = [0u8; 20];
    crate::le::set::u32(&mut block, 0, speedo);
    crate::le::set::u32(&mut block, 4, version);
    crate::le::set::u32(&mut block, 8, u32::from(map.byte4 & 7));
    crate::le::set::u16(&mut block, 12, map.word5);
    block[14] = map.entry_count;
    block[15] = 0xff;
    block[16] = map.byte7;
    block[17] = map.byte12.unwrap_or(0xff);
    block[18] = map.byte8;
    block[19] = map.byte9.unwrap_or(0xff);
    Some(block)
}

/// VBIOS field `id`, as `_nv000354rm` reads it: the field-table entries (`1b1w`: id, then bits
/// 4:0 low bit, 9:5 high bit, 15:10 register index) with that id, in table order, each appended
/// below the previous one. Both tables have a three-byte header: version, entry size, count.
///
/// `None` when the field is absent, a read fails, or a register is described in a way that is not
/// modelled. A register entry is `1b3d`; only a direct 32-bit access (`_nv000919rm`: type bits
/// 7:5 = 1, 4:3 = 2) to the fuse range is accepted. Stock also has indexed and VGA accesses, which
/// write a register to select the value.
fn prom_vfield_fuse(
    rd32: &mut impl FnMut(u64) -> u32,
    (fields, registers): (u32, u32),
    id: u8,
    fuse: &mut impl FnMut(u64) -> Option<u32>,
) -> Option<u32> {
    const HEADER_BYTES: u32 = 3;
    const FUSE_RANGE: core::ops::Range<u32> = 0x2_1000..0x2_2000;

    if fields == 0 || registers == 0 {
        return None;
    }
    let stride = u32::from(prom_u8(rd32, fields + 1));
    let count = u32::from(prom_u8(rd32, fields + 2));
    let register_stride = u32::from(prom_u8(rd32, registers + 1));
    let register_count = u32::from(prom_u8(rd32, registers + 2));
    let mut value = None;
    let mut i = 0u32;
    while i < count {
        let entry = fields + HEADER_BYTES + i * stride;
        i += 1;
        if prom_u8(rd32, entry) != id {
            continue;
        }
        let bits = u32::from(prom_u16(rd32, entry + 1));
        let (low, high, index) = (bits & 0x1f, bits >> 5 & 0x1f, bits >> 10);
        if high < low || index >= register_count {
            return None;
        }
        let register = registers + HEADER_BYTES + index * register_stride;
        let kind = prom_u8(rd32, register);
        let address = prom_u32(rd32, register + 1);
        if kind >> 5 != 1 || kind >> 3 & 3 != 2 || !FUSE_RANGE.contains(&address) {
            return None;
        }
        let raw = fuse(u64::from(address))?;
        if raw >> 20 == 0xbad || raw == u32::MAX {
            return None;
        }
        let width = high - low + 1;
        let part = raw >> low & (u32::MAX >> (32 - width));
        value = Some(value.unwrap_or(0u32).wrapping_shl(width) | part);
    }
    value
}

/// Classifies the cooler table from a fallible PROM reader. A failed read leaves the fact unknown.
pub fn try_read_prom_vbios_fan_cooler_built(rd32: impl FnMut(u64) -> Option<u32>) -> Option<bool> {
    let mut status = PromReadStatus::default();
    let built = read_prom_vbios_fan_cooler_built(status.reader(rd32));
    status.finish(built)
}

/// Whether stock 580.178.04 builds its Fan 2.x Fan Cooler `BOARDOBJGRP` (`OBJFAN+0x139`
/// `bFan2xEnabled`) from this VBIOS (`BIT 'P'` version 2 dword 22 = slot `0x58`).
///
/// `_nv037435rm` populates the Fan Cooler Table pointer (`0x430`) only from a `BIT 'P'` v2 token
/// wide enough to hold dword 22 (`size >= 0x5c`). `_nv027043rm` -> `_nv000199rm` -> `_nv013029rm`
/// skips `type == 0` (`INVALID`) entries and constructs only types `1` (`ACTIVE`) and `2`
/// (`ACTIVE_PWM`). When the cooler group stays empty, `_nv027043rm` returns `0x56`
/// (`NV_ERR_NOT_SUPPORTED`) and `bFan2xEnabled` stays `0`, so `0x2080852e` returns an empty mask
/// (`NV_OK`) and `0x2080852f` returns `NV_ERR_NOT_SUPPORTED`.
///
/// `Some(true)`: Fan Cooler Table has at least one active entry and all active entries have
/// ordered RPM bounds. This PROM check does not establish runtime cooler identity.
/// `Some(false)`: `BIT 'P'` v2 omits slot `0x58` (`size < 0x5c`), slot `0x58` is `0`, or no entry
/// has type `1` or `2` (passive/headless boards).
/// `None`: no `BIT 'P'` v2 token, an invalid/truncated table, or an oversized table with a cooler.
#[inline(never)]
pub fn read_prom_vbios_fan_cooler_built(mut rd32: impl FnMut(u64) -> u32) -> Option<bool> {
    const FAN_COOLER_SLOT: u32 = 22 * 4;
    const MIN_TOKEN_BYTES: u32 = FAN_COOLER_SLOT + 4;

    let Some(locate) = prom_bit_perf_group(&mut rd32, MIN_TOKEN_BYTES)? else {
        return Some(false);
    };
    let Some(coolers) = PerfGroupTable::at_slot(&mut rd32, locate, FAN_COOLER_SLOT)? else {
        return Some(false);
    };
    coolers.fan_coolers_built(&mut rd32)
}

const PERF_V2: (BitTokenId, u8) = (BitTokenId::Perf, 2);

/// Last usable BIT 'P' v2 token and expansion mapping for its table pointers.
fn prom_bit_perf_v2_token(
    rd32: &mut impl FnMut(u64) -> u32,
    min_size: u32,
) -> Option<(u32, u32, u32)> {
    let header = prom_bit_scan(rd32, true)?;
    prom_perf_token_location(rd32, header, min_size)
}

fn prom_perf_token_location(
    rd32: &mut impl FnMut(u64) -> u32,
    header: BitDirHeader,
    min_size: u32,
) -> Option<(u32, u32, u32)> {
    let (ptr, _) = prom_token_in_header(rd32, header, PERF_V2, min_size)?;
    let (image0_end, delta) = prom_expansion_rom_delta(rd32);
    Some((ptr, image0_end, delta))
}

/// `Some(None)` preserves the group readers' absent-table result for a valid but short 'P' token.
fn prom_bit_perf_group(
    rd32: &mut impl FnMut(u64) -> u32,
    min_size: u32,
) -> Option<Option<(u32, u32, u32)>> {
    let header = prom_bit_scan(rd32, true)?;
    prom_bit_perf_group_in(rd32, header, min_size)
}

fn prom_bit_perf_group_in(
    rd32: &mut impl FnMut(u64) -> u32,
    header: BitDirHeader,
    min_size: u32,
) -> Option<Option<(u32, u32, u32)>> {
    if let Some(location) = prom_perf_token_location(rd32, header, min_size) {
        return Some(Some(location));
    }
    prom_token_in_header(rd32, header, PERF_V2, 0)?;
    Some(None)
}

/// GV100 NVLink links disabled by the board's BIT 'I' v1 configuration
/// (`_nv037435rm`, `_nv000240rm`, `_nv047178rm`).
#[inline(never)]
pub fn read_prom_gv100_nvlink_disable_mask(read: impl FnMut(u64) -> Option<u32>) -> Option<u8> {
    let mut status = PromReadStatus::default();
    let mut rd = status.reader(read);
    let mask = (|| {
        let header = prom_bit_scan(&mut rd, true)?;
        let Some((init, _)) = prom_token_in_header(&mut rd, header, (BitTokenId::Init, 1), 0x1e)
        else {
            return Some(0);
        };
        let raw = u32::from(prom_u16(&mut rd, init + 0x1c));
        if raw == 0 {
            return Some(0);
        }
        let (end, delta) = prom_expansion_rom_delta(&mut rd);
        let table = adjust_prom_ptr(raw, end, delta)?;
        if table > PROM_BYTES - 8 || prom_u8(&mut rd, table) != 1 {
            return None;
        }
        let len = u32::from(prom_u8(&mut rd, table + 1));
        if len < 0x10 || table + len > PROM_BYTES {
            return None;
        }
        Some(prom_u32(&mut rd, table + 4) as u8 & crate::gpu::nvlink_gv100::GV100_LINK_MASK)
    })();
    drop(rd);
    status.finish(mask)
}

/// GV100 NVLink discovery, VBIOS exclusions and bridge sense (`_nv047224rm`,
/// `_nv047178rm`, `_nv041969rm` and `_nv041968rm`).
#[inline(never)]
pub fn read_gv100_nvlink_caps(
    read: impl Fn(u64) -> Option<u32>,
) -> Option<crate::gpu::nvlink_gv100::Gv100NvlinkCaps> {
    use crate::gpu::{
        bar0_poll::is_pri_fault_word,
        dcb_gpio::{find_dcb41_gpio_by_func_with, find_dcb41_gpio_table_with},
        nvlink_gv100::{gv100_ioctrl_link_mask, Gv100NvlinkCaps},
    };

    let checked = |addr| read(addr).filter(|&word| !is_pri_fault_word(word));
    // An all-ones word can be valid PROM padding or a successful GPIO sample.
    let data = |addr| read(addr).filter(|&word| word == u32::MAX || !is_pri_fault_word(word));
    // The stock registry strip mask is absent here (stock divergence SD-235).
    let discovered = gv100_ioctrl_link_mask(|addr| checked(u64::from(addr)))?
        & !read_prom_gv100_nvlink_disable_mask(&data)?;
    let mut caps = Gv100NvlinkCaps {
        discovered,
        enabled: discovered,
        ..Gv100NvlinkCaps::default()
    };
    let mut sensed = discovered;
    let len = PROM_BYTES as usize;
    let mut byte =
        |at: usize| data(PROM_BASE + (at as u64 & !3)).map(|word| (word >> (8 * (at & 3))) as u8);
    if let Some(Some(table)) = find_dcb41_gpio_table_with(len, &mut byte) {
        for (function, pair) in [(0xcd, 0x30), (0xc3, 0x03), (0xc4, 0x0c)] {
            // An absent pin permits the pair to commit; a failed DCB read must stop it.
            let mut failed = false;
            let pin = find_dcb41_gpio_by_func_with(table, len, function, &mut |at| {
                let value = byte(at);
                failed |= value.is_none();
                value
            });
            if failed {
                return Some(caps);
            }
            if let Some(pin) = pin {
                caps.bridge_sensable |= pair;
                // Direct input uses bit 14, even for all ones (_nv030091rm). Other inputs fail (SD-235).
                if pin.input_mux != 0 {
                    return Some(caps);
                }
                let Some(word) = data(0xd610 + 4 * u64::from(pin.pin)) else {
                    return Some(caps);
                };
                if (word & (1 << 14) != 0) != pin.active_low {
                    caps.bridged |= pair;
                } else {
                    sensed &= !pair;
                }
            }
            // _nv041969rm commits 0xcd alone; _nv041968rm commits 0xc3 and 0xc4 together.
            if function != 0xc3 {
                caps.enabled &= sensed;
            }
        }
    }
    Some(caps)
}

/// The common header of VBIOS `BIT 'P'` v2 group tables (VOLT 3.x rail/device/policy tables and
/// Fan 2.x cooler table: version, header size, entry size, entry count, and optional byte 4).
#[derive(Clone, Copy)]
struct PerfGroupTable {
    ptr: u32,
    version: u8,
    header_size: u32,
    entry_size: u32,
    count: u32,
    byte4: u8,
}

impl PerfGroupTable {
    /// The table that BIT `'P'` dword `slot` points at. `Some(None)`: the pointer is 0 (stock's
    /// `0x56`, no table). `None`: the pointer or the header lies outside the PROM window.
    fn at_slot(
        rd32: &mut impl FnMut(u64) -> u32,
        (dptr, image0_end, expansion_delta): (u32, u32, u32),
        slot: u32,
    ) -> Option<Option<Self>> {
        let raw = prom_u32(rd32, dptr.checked_add(slot)?);
        if raw == 0 {
            return Some(None);
        }
        let ptr = adjust_prom_ptr(raw, image0_end, expansion_delta)?;
        Self::read(rd32, ptr).map(Some)
    }

    fn read(rd32: &mut impl FnMut(u64) -> u32, ptr: u32) -> Option<Self> {
        if ptr.checked_add(4)? > PROM_BYTES {
            return None;
        }
        let header_size = u32::from(prom_u8(rd32, ptr + 1));
        // The whole declared header must lie inside the window, whatever the entry count.
        if ptr.checked_add(header_size)? > PROM_BYTES {
            return None;
        }
        let byte4 = if header_size >= 5 {
            prom_u8(rd32, ptr + 4)
        } else {
            0
        };
        Some(Self {
            ptr,
            version: prom_u8(rd32, ptr),
            header_size,
            entry_size: u32::from(prom_u8(rd32, ptr + 2)),
            count: u32::from(prom_u8(rd32, ptr + 3)),
            byte4,
        })
    }

    /// The type byte (entry byte 0) of every entry, until `pred` holds for one. `None` when an
    /// entry lies outside the PROM window.
    fn any_entry_type(
        &self,
        rd32: &mut impl FnMut(u64) -> u32,
        pred: impl Fn(u8) -> bool,
    ) -> Option<bool> {
        let mut n = 0u32;
        while n < self.count {
            let entry = self
                .ptr
                .checked_add(self.header_size)?
                .checked_add(n.checked_mul(self.entry_size)?)?;
            if entry.checked_add(self.entry_size)? > PROM_BYTES {
                return None;
            }
            if pred(prom_u8(rd32, entry)) {
                return Some(true);
            }
            n += 1;
        }
        Some(false)
    }

    /// `_nv000277rm` version `0x1x` -> `_nv000915rm`: header of 5 bytes or more, volt-domain
    /// HAL (byte 4) 0 or 1, entry size 7 or more (`0x40` otherwise). Entry `i` is built when
    /// `_nv060958rm(HAL, i)` is non-zero; for HAL 0 and 1 that holds for entry 0, so the group
    /// is built when the table has an entry.
    fn rails_built(&self) -> Option<bool> {
        if self.version & 0xf0 != 0x10
            || self.header_size < 5
            || self.byte4 > 1
            || self.entry_size < 7
        {
            return None;
        }
        if self.count == 0 {
            return Some(false);
        }
        // Entry 0 must lie inside the PROM window; stock would read it before building it.
        let end = self
            .ptr
            .checked_add(self.header_size)?
            .checked_add(self.entry_size)?;
        (end <= PROM_BYTES).then_some(true)
    }

    /// One bit per rail that stock builds: `_nv060958rm` admits entry 0 for HAL 0, and entries 0
    /// and 1 for HAL 1. `None` also when no rail is built or one of them lies outside the PROM
    /// window.
    fn rail_mask(&self) -> Option<u32> {
        if !self.rails_built()? {
            return None;
        }
        let rails = self.count.min(u32::from(self.byte4) + 1);
        let end = self
            .ptr
            .checked_add(self.header_size)?
            .checked_add(rails.checked_mul(self.entry_size)?)?;
        (end <= PROM_BYTES).then_some((1 << rails) - 1)
    }

    /// `_nv000275rm`: version `0x1x` only, header of 4 bytes or more, entry size `0x18` or more
    /// (`0x40` otherwise). Entry types 1 and 2 build a device; other types are skipped.
    fn devices_built(&self, rd32: &mut impl FnMut(u64) -> u32) -> Option<bool> {
        if self.version & 0xf0 != 0x10 || self.header_size < 4 || self.entry_size < 0x18 {
            return None;
        }
        self.any_entry_type(rd32, |t| t == 1 || t == 2)
    }

    /// `_nv000276rm` version `0x1x` branch: header size 4 or 5 and more, entry size 9 or more
    /// (`0x40` otherwise). Entry types 1 to 5 build a policy; other types are skipped.
    fn policies_built(&self, rd32: &mut impl FnMut(u64) -> u32) -> Option<bool> {
        if self.version & 0xf0 != 0x10 || self.header_size < 4 || self.entry_size < 9 {
            return None;
        }
        self.any_entry_type(rd32, |t| (1..=5).contains(&t))
    }

    // Stock divergence SD-85: preflight declared extent before inspecting fan tables.
    fn extent_fits(&self) -> bool {
        crate::gpu::rom_bit::table_extent_fits(
            PROM_BYTES as usize,
            self.ptr as usize,
            self.header_size as usize,
            self.entry_size as usize,
            self.count as usize,
        )
    }

    fn v1_fits(&self, min_entry: u32) -> bool {
        self.version & 0xf0 == 0x10
            && self.header_size >= 4
            && self.entry_size >= min_entry
            && self.extent_fits()
    }

    /// `_nv000199rm` -> `_nv013029rm`: version `0x1x`, header size 4 or more, entry size `0x16`
    /// or more (`0x40` otherwise). Stock reads a 22-byte layout through stride 25 and a
    /// 26-byte layout from stride 26. Both place the RPM pair at row byte 14. Only types
    /// 1 (`ACTIVE`) and 2 (`ACTIVE_PWM`) reach the cooler constructors.
    fn fan_cooler_mask(&self, rd32: &mut impl FnMut(u64) -> u32) -> Option<u32> {
        const MAX_FAN_SLOTS: u32 = 32;
        // Stock divergence SD-85: preflight the declared extent before inspecting entries.
        if !self.v1_fits(0x16) {
            return None;
        }
        let mut mask = 0u32;
        // The extent check above bounds the stride arithmetic and all RPM reads.
        let mut entry = self.ptr + self.header_size;
        for slot in 0..self.count {
            if matches!(prom_u8(rd32, entry), 1 | 2) {
                // Passive rows consume no slots. The cap applies once we see an active row.
                if self.count > MAX_FAN_SLOTS {
                    return None;
                }
                // _nv013029rm unpacks min then max. Group init runs the sanity callbacks
                // registered by both active constructors, reaching _nv027030rm. It rejects
                // min > max (0x464a53..0x464a61) and gates equality on OBJPMU+0x91a.
                let rpm = prom_u32(rd32, entry + 14);
                if (rpm & 0xffff) > (rpm >> 16) {
                    return None;
                }
                mask |= 1u32 << slot;
            }
            entry += self.entry_size;
        }
        Some(mask)
    }

    fn fan_coolers_built(&self, rd32: &mut impl FnMut(u64) -> u32) -> Option<bool> {
        self.fan_cooler_mask(rd32).map(|m| m != 0)
    }

    /// `_nv000200rm` -> `_nv013030rm` (1.x, `esz >= 0x21`) / `_nv013031rm` (2.x, `esz >= 0x33`);
    /// both fail (`0x40`) on `> 1` policy when `OBJPMU+0x92b` (`multi`) is clear.
    fn fan_policies_built(&self, rd32: &mut impl FnMut(u64) -> u32, multi: bool) -> Option<bool> {
        let min_esz = match self.version & 0xf0 {
            0x10 => 0x21,
            0x20 => 0x33,
            _ => return None,
        };
        if self.header_size < 4 || self.entry_size < min_esz || !self.extent_fits() {
            return None;
        }
        let (mut count, mut entry) = (0u32, self.ptr + self.header_size);
        for idx in 0..self.count {
            if prom_u8(rd32, entry) == 1 {
                if idx >= 32 || (!multi && count != 0) {
                    return None;
                }
                count += 1;
            }
            entry += self.entry_size;
        }
        Some(count != 0)
    }
}
pub const MAX_VBIOS_FAN_TESTS: usize = 32;
pub const LEN_FAN_TEST_GET_INFO: usize = 196;
/// Decoded VBIOS Fan Test Table 1.0 (`BIT 'P'` v2 slot `0x64`) for `0x2080853e` (`_nv057647rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosFanTests {
    pub test_mask: u32,
    pub entries: [u8; MAX_VBIOS_FAN_TESTS * 4],
}
impl VbiosFanTests {
    pub const EMPTY: Self = Self {
        test_mask: 0,
        entries: [0; MAX_VBIOS_FAN_TESTS * 4],
    };
}
#[inline(never)]
pub fn reset_vbios_fan_tests(out: &mut VbiosFanTests) {
    out.test_mask = 0;
    crate::le::idx::zero(&mut out.entries);
}
#[inline(never)]
pub fn copy_vbios_fan_tests(dst: &mut VbiosFanTests, src: &VbiosFanTests) {
    dst.test_mask = src.test_mask;
    crate::le::idx::copy(&mut dst.entries, &src.entries);
}
/// Decodes VBIOS Fan Test Table 1.0 (`_nv027163rm` -> `_nv027043rm` -> `_nv027079rm` ->
/// `_nv027174rm`/`_nv000201rm`/`_nv013324rm`). `allow_multi_policy` mirrors `OBJPMU+0x92b`
/// (`false` on Maxwell/Pascal/Volta, `true` on Turing+).
#[inline(never)]
pub fn try_read_prom_vbios_fan_tests_into(
    pri: bool,
    allow_multi_policy: bool,
    mut rd: impl FnMut(u64) -> Option<u32>,
    out: &mut VbiosFanTests,
) -> bool {
    reset_vbios_fan_tests(out);
    let mut s = PromReadStatus::default();
    let Some(header) = s.find_bit(&mut rd, pri, true) else {
        return false;
    };
    let ok = {
        let mut r = s.pri(pri, &mut rd);
        (|| -> Option<()> {
            // `_nv037435rm` only populates Fan Test Table (`+0x64`) when `BIT 'P'` v2 `sz >= 0x68`.
            let Some(loc) = prom_bit_perf_group_in(&mut r, header, 0x68)? else {
                return Some(());
            };
            let Some(c) = PerfGroupTable::at_slot(&mut r, loc, 0x58)? else {
                return Some(());
            };
            let cmask = c.fan_cooler_mask(&mut r)?;
            if cmask == 0 {
                return Some(());
            }
            let Some(p) = PerfGroupTable::at_slot(&mut r, loc, 0x5c)? else {
                return Some(());
            };
            if !p.fan_policies_built(&mut r, allow_multi_policy)? {
                return Some(());
            }
            let Some(t) = PerfGroupTable::at_slot(&mut r, loc, 0x64)? else {
                return Some(());
            };
            if !t.v1_fits(5) {
                return None;
            }
            for idx in 0..t.count as usize {
                let off = t.ptr + t.header_size + (idx as u32) * t.entry_size;
                if prom_u8(&mut r, off) != 1 {
                    continue;
                }
                let data = prom_u32(&mut r, off + 1);
                let (cidx, tol, ms) = (data & 0xff, (data >> 8) & 0xff, data >> 16);
                if idx >= 32 || cidx >= 32 || (cmask & (1u32 << cidx)) == 0 || tol > 100 || ms == 0
                {
                    return None;
                }
                put(&mut out.entries, idx * 4, data);
                out.test_mask |= 1u32 << idx;
            }
            Some(())
        })()
    };
    if s.finish(ok).is_some() {
        return true;
    }
    reset_vbios_fan_tests(out);
    false
}
/// `0x2080853e` (`NV2080_CTRL_CMD_FAN_TEST_GET_INFO`, 196 B, `_nv057647rm`).
#[inline(never)]
pub fn fan_test_get_info(tests: Option<&VbiosFanTests>, params: &mut [u8]) -> NvStatus {
    if params.len() < LEN_FAN_TEST_GET_INFO {
        return status::INVALID_PARAM_STRUCT;
    }
    let mask = tests.map_or(0, |t| t.test_mask);
    put(params, 0, mask);
    for idx in 0..MAX_VBIOS_FAN_TESTS {
        if let Some(t) = tests.filter(|_| (mask & (1u32 << idx)) != 0) {
            let (base, src) = (4 + idx * 6, idx * 4);
            params[base] = 1;
            crate::le::idx::copy(&mut params[base + 2..base + 6], &t.entries[src..src + 4]);
        }
    }
    status::OK
}

/// The board power limits of the VBIOS and the policy that they come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosPwrPolicy {
    pub limits: PwrLimits,
    /// The total GPU power policy. Without it stock refuses to set a limit for policy index 1.
    pub tgp: bool,
}

/// The limits of the TGP policy only, see [`read_prom_vbios_pwr_policy`].
pub fn read_prom_vbios_pwr_limits(rd32: impl FnMut(u64) -> u32) -> Option<PwrLimits> {
    read_prom_vbios_pwr_policy(rd32)
        .filter(|policy| policy.tgp)
        .map(|policy| policy.limits)
}

/// The policy index of the VBIOS Power Policy Table that NVML takes, and its entry.
struct PromPwrPolicyIndex {
    family: u8,
    tgp: bool,
    /// `None` when the index or its entry lies outside the table or the PROM window.
    entry: Option<u32>,
}

/// Reads the board power policy envelope `(min_mw, default_mw, max_mw)` from PROM VBIOS
/// Power Policy Table 3.x (`BIT 'P'` slot `0x2c`, header `+0x0a` = `tgpPolicyIdx`, entry
/// `+2/+6/+10` = `limitMin` / `limitRated` / `limitMax` in mW — matching
/// `gpu::gv100_pmu_tables::pwr_policy_tgp_limits`) or 2.x (`_nv000255rm` 0x20 arm:
/// header `+0x09` = `tgpPolicyIdx`, same entry fields; a class 0 or 7 entry builds no
/// policy and a class above 9 rejects the table).
///
/// Many laptop boards have no TGP policy (index 0xff). Stock copies the header indices into
/// the table that `0x2080a618` returns at `+0x44`, and NVML takes the first one that is not
/// 0xff: TGP (`+0x28`), table entry 8 (`+0x2a`), then table entry 3 (`+0x47`).
#[inline(never)]
pub fn read_prom_vbios_pwr_policy(mut rd32: impl FnMut(u64) -> u32) -> Option<VbiosPwrPolicy> {
    let PromPwrPolicyIndex { family, tgp, entry } = prom_pwr_policy_index(&mut rd32).ok()??;
    let entry = entry?;
    let first = prom_u8(&mut rd32, entry);
    if !tgp && first & 0x10 != 0 {
        // Bit 4 is the unit (entry `+6` of the `0x2080a618` reply). NVML reports an error, not
        // limits, when it is set. No known TGP entry has it.
        return None;
    }
    if family == 0x20 {
        // `_nv000255rm` builds no policy for a class 0 or 7 entry and rejects the table for
        // any other class above 9, so the index must name a built policy.
        let class = first & 0x0f;
        if class == 0 || class == 7 || class > 9 {
            return None;
        }
    }
    let limits = PwrLimits {
        min_mw: prom_u32(&mut rd32, entry + 2),
        default_mw: prom_u32(&mut rd32, entry + 6),
        max_mw: prom_u32(&mut rd32, entry + 10),
    };
    // Laptop GP107 and GP108 images hold 5001 W as "no limit", and stock reports it.
    (limits.is_ordered() && limits.max_mw <= 10_000_000).then_some(VbiosPwrPolicy { limits, tgp })
}

/// Whether the VBIOS names no board power limit, so that stock 580.178.04 has none to report:
/// no Power Policy Table (`_nv000255rm` returns 0x56), a version 0x1x table (it builds no
/// policy), or a 2.x or 3.x table with 0xff in each index that NVML reads. `None`: a read
/// failed, or the table is not understood. That is not "no limit".
pub fn try_read_prom_vbios_no_pwr_limit(rd32: impl FnMut(u64) -> Option<u32>) -> Option<bool> {
    let mut status = PromReadStatus::default();
    let mut rd32 = status.reader(rd32);
    // This comes first: the index lookup ends with the check that the device is still there.
    let usable = last_perf_token_is_usable(&mut rd32);
    let no_limit = match prom_pwr_policy_index(&mut rd32) {
        Ok(None) => usable.then_some(true),
        index => index.ok().map(|_| false),
    };
    drop(rd32);
    status.finish(no_limit)
}

/// The lookups skip a `BIT 'P'` token that is refused. When that is the last one, it may have
/// held the table, so an earlier token does not show that there is none.
fn last_perf_token_is_usable(rd32: &mut impl FnMut(u64) -> u32) -> bool {
    prom_bit_scan(rd32, true).is_some_and(|header| {
        let mut read = |at| prom_byte_opt(rd32, at);
        header
            .find_last_token(&mut read, PROM_BYTES as usize, PERF_V2)
            .is_some()
    })
}

/// Offset of the VBIOS Power Policy Table (`BIT 'P'` slot `0x2c`). `Some(None)` if absent; `None`
/// if unusable or outside the PROM window.
fn prom_pwr_policy_table(
    rd32: &mut impl FnMut(u64) -> u32,
    header: BitDirHeader,
) -> Option<Option<u32>> {
    const PWR_POLICY_SLOT: u32 = 0x2c;
    let Some((dptr, image0_end, expansion_delta)) =
        prom_bit_perf_group_in(rd32, header, PWR_POLICY_SLOT + 4)?
    else {
        return Some(None);
    };
    let pwr_policy_raw = prom_u32(rd32, dptr + PWR_POLICY_SLOT);
    if pwr_policy_raw == 0 {
        return Some(None);
    }
    let ptr = adjust_prom_ptr(pwr_policy_raw, image0_end, expansion_delta)?;
    (ptr.checked_add(4)? <= PROM_BYTES).then_some(Some(ptr))
}

/// Finds the policy index that NVML takes. `Ok(None)`: the VBIOS names no policy. `Err`: the image or
/// the table is not usable.
fn prom_pwr_policy_index(
    rd32: &mut impl FnMut(u64) -> u32,
) -> Result<Option<PromPwrPolicyIndex>, VbiosError> {
    let mut image = open_prom_vbios_image(|addr| Some(rd32(addr)), false)?;
    let token = match image.token(BitTokenId::Perf, 2..=2, 0x30) {
        Ok(token) => token,
        Err(VbiosError::Absent) => {
            return if image.token(BitTokenId::Perf, 2..=2, 0).is_ok() {
                Ok(None)
            } else {
                Err(VbiosError::Absent)
            };
        }
        Err(error) => return Err(error),
    };
    let ptr = match image.pointer(&token, 0x2c) {
        Ok(ptr) => ptr,
        Err(VbiosError::Absent) => return Ok(None),
        Err(error) => return Err(error),
    };
    let ver = image.u8(ptr)?;
    // 3.x is `_nv013040rm`; 2.x is `_nv000255rm`'s 0x20 arm. 0x1x builds no policy and 0x4x
    // has its own parser (`_nv013041rm`), which is not modelled here.
    let family = ver & 0xf0;
    if family == 0x10 {
        return Ok(None);
    }
    let table_rule = TableRule {
        sizes: |version| match version & 0xf0 {
            0x20 => Some((0x0b, 22)),
            0x30 => Some((0x0b, 14)),
            _ => None,
        },
        max_count: 32,
    };
    let table = image.table(ptr, &table_rule)?;
    // Header offsets of the policy indices in NVML's order, each with the smallest header
    // from which stock reads it.
    let idx_offs: &[(u32, u32)] = match family {
        0x30 => &[(0x0a, 0x0b), (0x26, 0x27), (0x0d, 0x0e)],
        0x20 => &[(0x09, 0x0b), (0x0e, 0x1f)],
        _ => return Err(VbiosError::Version),
    };
    let hdr_sz = u32::from(table.header_size);
    let ent_cnt = u32::from(table.count);
    if ent_cnt == 0 {
        return Err(VbiosError::Bounds);
    }
    // The first index that is not 0xff decides, even when its entry is unusable.
    let mut found = None;
    let mut nth = 0usize;
    for &(off, min_hdr) in idx_offs {
        if hdr_sz < min_hdr {
            continue;
        }
        let idx = u32::from(image.u8(vbios_image_add(ptr, off)?)?);
        if idx != 0xff {
            found = Some((nth, idx));
            break;
        }
        nth += 1;
    }
    let Some((nth, idx)) = found else {
        // `_nv013040rm` refuses a header below 0x1e bytes. A table that leaves the PROM window
        // is damaged. A device that is gone also reads 0xff, so the version must still be there.
        let refused = family == 0x30 && hdr_sz < 0x1e;
        if refused || image.u8(ptr)? != ver {
            return Err(VbiosError::Bounds);
        }
        return Ok(None);
    };
    let entry = if idx < ent_cnt {
        table.entry(idx as u8)
    } else {
        None
    };
    Ok(Some(PromPwrPolicyIndex {
        family,
        tgp: nth == 0,
        entry,
    }))
}

/// VBIOS-discovered TI INA3221 board power monitor coordinates (`BIT 'P'` slot `0x28`
/// Power Sensors v2.0 + `DCB+0x12` I2C Devices + `DCB+0x04` I2C Port table), verified
/// against 580.178.04 `_nv013039rm` (`1b5d`, type `0x4e`) and `_nv053413rm` (`bUseFx8_8`).
///
/// `shunts_fxp8_8` stores each channel's shunt resistance normalized to UFXP8.8 milliohms
/// (`1/256 mOhm`, e.g., `0x0500` = `5.0 mOhm`, `0x0100` = `1.0 mOhm`, `0` = disabled).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosIna3221 {
    pub port: u8,
    pub addr_7bit: u8,
    pub shunts_fxp8_8: [u16; 3],
}

/// Locates DCB 4.x (`0x36`, `0x4edc_bdcb`) and its I2C Devices Table (`DCB+0x12`).
fn prom_dcb_i2c_devices(rd32: &mut impl FnMut(u64) -> u32) -> Option<(u32, u32, u32, u32, u32)> {
    let dcb = u32::from(prom_u16(rd32, 0x36));
    let dcb_ok = dcb != 0 && dcb.checked_add(0x14)? <= PROM_BYTES;
    (dcb_ok && prom_u32(rd32, dcb + 6) == 0x4edc_bdcb).then_some(())?;
    let i2c_devs = u32::from(prom_u16(rd32, dcb + 0x12));
    (i2c_devs != 0 && i2c_devs.checked_add(4)? <= PROM_BYTES).then_some(())?;
    let [hsz, cnt, esz] = [1, 2, 3].map(|o| u32::from(prom_u8(rd32, i2c_devs + o)));
    let ok = hsz >= 4 && esz >= 4 && (1..=32).contains(&cnt);
    (ok && i2c_devs.checked_add(hsz)? <= PROM_BYTES).then_some((dcb, i2c_devs, hsz, cnt, esz))
}

/// Resolves a `BIT 'P'` table header at `slot_off`, returning `(base, ver, hs, es, ec)`.
fn prom_pwr_table_hdr(
    rd32: &mut impl FnMut(u64) -> u32,
    (dptr, img0_end, delta): (u32, u32, u32),
    slot_off: u32,
    min_hs: u32,
    min_es: u32,
) -> Option<(u32, u8, u32, u32, u32)> {
    let base = adjust_prom_ptr(prom_u32(rd32, dptr + slot_off), img0_end, delta)?;
    (base.checked_add(min_hs)? <= PROM_BYTES).then_some(())?;
    let [ver, hs, es, ec] = core::array::from_fn(|i| prom_u8(rd32, base + i as u32));
    let [hs, es, ec] = [hs, es, ec].map(u32::from);
    (hs >= min_hs && es >= min_es && (1..=32).contains(&ec)).then_some((base, ver, hs, es, ec))
}

/// Decoded VBIOS Power Sensors Table 2.0 (`BIT 'P'` `+0x28`, `_nv000252rm` -> `_nv013043rm`)
/// entries ready for `0x2080a610` (`NV2080_CTRL_CMD_PMGR_PWR_DEVICES_GET_INFO`, 31,632 B).
pub const LEN_PMGR_PWR_DEVICES_GET_INFO: usize = 31_632;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosPwrDevices {
    pub read: bool,
    pub dev_mask: u32,
    /// Per-slot `NV2080_CTRL_PMGR_PWR_DEVICE_INFO` 36-byte wire prefix (INA3221 36 B,
    /// INA219/INA209 16 B, BA10HW..BA14HW 13 B).
    pub entries: [[u8; 36]; 32],
}

impl VbiosPwrDevices {
    pub const EMPTY: Self = Self {
        read: false,
        dev_mask: 0,
        entries: [[0; 36]; 32],
    };

    /// Returns `true` when decoded entries are present for `0x2080a610`.
    pub const fn is_valid(&self) -> bool {
        self.read && self.dev_mask != 0
    }

    /// Clears `self` in place without synthesizing `memset`.
    #[inline(never)]
    pub fn reset(&mut self) {
        (self.read, self.dev_mask) = (false, 0);
        for entry in &mut self.entries {
            crate::le::idx::zero(entry);
        }
    }
}

/// Resets a [`VbiosPwrDevices`] slot in place without synthesizing `memset`.
#[inline(never)]
pub fn reset_vbios_pwr_devices(dst: &mut VbiosPwrDevices) {
    dst.reset();
}

/// Copies a [`VbiosPwrDevices`] table into `dst` without synthesizing `memcpy`.
#[inline(never)]
pub fn copy_vbios_pwr_devices(dst: &mut VbiosPwrDevices, src: &VbiosPwrDevices) {
    (dst.read, dst.dev_mask) = (src.read, src.dev_mask);
    for (d, s) in dst.entries.iter_mut().zip(src.entries.iter()) {
        crate::le::idx::copy(d, s);
    }
}

/// Decodes VBIOS Power Sensors Table 2.0 (`BIT 'P'` `+0x28`, `_nv013043rm`) into `out` for
/// `0x2080a610`. Resets `out` and returns `false` on any PROM/PRI fault or unsupported entry.
#[inline(never)]
pub fn try_read_prom_vbios_pwr_devices_into(
    mut try_rd32: impl FnMut(u64) -> Option<u32>,
    pri: bool,
    out: &mut VbiosPwrDevices,
) -> bool {
    use crate::le::idx::{put_u16, put_u32};
    const BA_TYPES: [u8; 8] = [0x02, 0x04, 0, 0, 0, 0x06, 0x07, 0x08];
    out.reset();
    let mut s = PromReadStatus::default();
    let ok = (|| -> Option<()> {
        let header = s.find_bit(&mut try_rd32, pri, true)?;
        let mut rd = s.pri(pri, &mut try_rd32);
        let tok = prom_perf_token_location(&mut rd, header, 0x2c)?;
        let (base, ver, hs, es, ec) = prom_pwr_table_hdr(&mut rd, tok, 0x28, 4, 13)?;
        let end = base.checked_add(hs)?.checked_add(ec.checked_mul(es)?)?;
        (ver & 0xf0 == 0x20 && es <= 128 && end <= PROM_BYTES).then_some(())?;
        let mut dcb_i2c = None;
        for slot in 0..ec {
            let eo = base + hs + slot * es;
            let class = prom_u8(&mut rd, eo) & 0x0f;
            if class == 0 {
                continue;
            }
            let dst = &mut out.entries[slot as usize];
            match class {
                1 => {
                    if dcb_i2c.is_none() {
                        dcb_i2c = Some(prom_dcb_i2c_devices(&mut rd)?);
                    }
                    let (_, devs, dhsz, dcnt, desz) = dcb_i2c?;
                    let idx = u32::from(prom_u8(&mut rd, eo + 1));
                    (idx < dcnt).then_some(())?;
                    let off = devs.checked_add(dhsz)?.checked_add(idx * desz)?;
                    (off.checked_add(4)? <= PROM_BYTES).then_some(())?;
                    let use_fxp = prom_u8(&mut rd, eo + 2) & 1;
                    let ty = prom_u8(&mut rd, off);
                    dst[0] = ty;
                    match ty {
                        0x4e => {
                            for c in 0..3usize {
                                let r = prom_u16(&mut rd, eo + 5 + 2 * c as u32);
                                dst[0x06 + 4 * c] = use_fxp;
                                put_u16(dst, 0x08 + 4 * c, r);
                                put_u16(dst, 0x12 + 2 * c, r);
                            }
                            put_u16(dst, 0x18, prom_u16(&mut rd, eo + 11));
                            if es >= 17 {
                                put_u16(dst, 0x1a, prom_u16(&mut rd, eo + 13));
                                dst[0x1c] = prom_u8(&mut rd, eo + 15);
                            }
                            let mut m = 0x1000;
                            if es > 20 {
                                let cm = prom_u16(&mut rd, eo + 17);
                                put_u16(dst, 0x20, prom_u16(&mut rd, eo + 19));
                                m = if cm == 0 { 0x1000 } else { cm };
                            }
                            put_u16(dst, 0x1e, m);
                            dst[0x22] = idx as u8;
                        }
                        0x4b => {
                            put_u32(dst, 0x08, prom_u32(&mut rd, eo + 5));
                            put_u32(dst, 0x0c, prom_u32(&mut rd, eo + 9));
                        }
                        0x4c => {
                            let r = prom_u16(&mut rd, eo + 5);
                            dst[0x06] = use_fxp;
                            put_u16(dst, 0x08, r);
                            put_u16(dst, 0x0a, r);
                            put_u16(dst, 0x0c, prom_u16(&mut rd, eo + 9));
                            put_u16(dst, 0x0e, prom_u16(&mut rd, eo + 7));
                        }
                        _ => return None,
                    }
                }
                2 => {
                    let b1 = prom_u8(&mut rd, eo + 1);
                    let ty = BA_TYPES.get(usize::from(b1 & 0x0f)).copied().unwrap_or(0);
                    let mode = (prom_u8(&mut rd, eo + 9) >> 4) & 0x0f;
                    (ty != 0 && mode <= 3).then_some(())?;
                    dst[0] = ty;
                    dst[5] = prom_u8(&mut rd, eo + 2) & 1;
                    (dst[6], dst[7]) = (mode & 1, (mode >> 1) & 1);
                    (dst[8], dst[9]) = (prom_u8(&mut rd, eo + 12), prom_u8(&mut rd, eo + 11));
                    (dst[10], dst[12]) = (b1 >> 4, prom_u8(&mut rd, eo + 5));
                    if ty <= 0x04 {
                        dst[11] = prom_u8(&mut rd, eo + 8);
                    }
                }
                _ => return None,
            }
            out.dev_mask |= 1u32 << slot;
        }
        (out.dev_mask != 0).then(|| out.read = true)
    })();
    if s.finish(ok).is_some() {
        return true;
    }
    out.reset();
    false
}

/// Serves `0x2080a610` (`NV2080_CTRL_CMD_PMGR_PWR_DEVICES_GET_INFO`, 31,632 B) from decoded
/// VBIOS Power Sensors Table 2.0 entries (`_nv058583rm`, `_nv015541rm`, `_nv053428rm`).
#[inline(never)]
pub fn pmgr_pwr_devices_info(devs: &VbiosPwrDevices, params: &mut [u8]) -> NvStatus {
    use crate::le::idx::{copy, put_u32};
    if params.len() < LEN_PMGR_PWR_DEVICES_GET_INFO {
        return status::INVALID_PARAM_STRUCT;
    }
    if !devs.is_valid() {
        return status::NOT_SUPPORTED;
    }
    zero_slice(params);
    put_u32(params, 8, devs.dev_mask);
    for (slot, entry) in devs.entries.iter().enumerate() {
        if (devs.dev_mask >> slot) & 1 != 0 {
            let at = 0x10 + slot * 0x3dc;
            copy(&mut params[at..at + 36], entry);
        }
    }
    status::OK
}

/// Wire size of `0x2080a618` (`_nv058593rm` -> `_nv051701rm`, `NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO`).
pub const LEN_PMGR_PWR_POLICY_GET_INFO: usize = 8_620;

/// Decoded VBIOS Power Policy Table 2.0 (`BIT 'P'` `+0x2c`, `_nv000255rm`) ready to serve
/// `0x2080a618` (`_nv058593rm` -> `_nv051701rm`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VbiosPwrPolicyTable {
    pub read: bool,
    pub version: u8,
    /// `[policy_mask, dom_grp_mask, limit_mask, rel_mask]`.
    pub masks: [u32; 4],
    pub policy_idxs: [u8; 19],
    /// Packed 32-byte slots: 8 LE `u32` words `[head, min, rated, max, p0, p1, intg0, intg1]`.
    pub entries: [u8; 32 * 32],
    /// Packed 4-byte LE `u32` DOMGRP `param3` (`limitInflection`, `eo+26`, `_nv000255rm` -> `_nv053646rm` `+0x2c`).
    pub domgrp_p3: [u8; 32 * 4],
    /// Four LE `u32` `extPower` limits from VBIOS header `+15..+31` when `hsz >= 31` (`_nv000255rm`).
    pub ext_power_limits: [u8; 4 * 4],
    /// Packed 4-byte LE `u32` slots: `rm_type | (policy_idx << 8) | (weight_fxp4_12 << 16)`.
    pub rels: [u8; 32 * 4],
}

impl VbiosPwrPolicyTable {
    pub const EMPTY: Self = Self {
        read: false,
        version: 0,
        masks: [0; 4],
        policy_idxs: [0xff; 19],
        entries: [0; 32 * 32],
        domgrp_p3: [0; 32 * 4],
        ext_power_limits: [0; 4 * 4],
        rels: [0; 32 * 4],
    };

    pub const fn is_valid(&self) -> bool {
        self.read && self.masks[0] != 0
    }

    /// Clears `self` in place without synthesizing `memset`.
    #[inline(never)]
    pub fn reset(&mut self) {
        self.copy_from(&Self::EMPTY);
    }

    /// Copies `src` into `self` without synthesizing `memcpy`.
    #[inline(never)]
    pub fn copy_from(&mut self, src: &Self) {
        (self.read, self.version, self.masks) = (src.read, src.version, src.masks);
        crate::le::idx::copy(&mut self.policy_idxs, &src.policy_idxs);
        crate::le::idx::copy(&mut self.entries, &src.entries);
        crate::le::idx::copy(&mut self.domgrp_p3, &src.domgrp_p3);
        crate::le::idx::copy(&mut self.ext_power_limits, &src.ext_power_limits);
        crate::le::idx::copy(&mut self.rels, &src.rels);
    }
}

/// Decodes VBIOS Power Policy Table 2.0 (`BIT 'P'` `+0x2c`, `_nv000255rm`) into `out` for
/// `0x2080a618`. Returns `true` with `out.read == false` when absent or version `0x1x`;
/// resets `out` and returns `false` on PROM/PRI faults, empty v2.0 tables, or unsupported entries.
#[inline(never)]
pub fn try_read_prom_vbios_pwr_policy_table_into(
    mut try_rd32: impl FnMut(u64) -> Option<u32>,
    pri: bool,
    out: &mut VbiosPwrPolicyTable,
) -> bool {
    out.reset();
    let mut s = PromReadStatus::default();
    let ok = (|| -> Option<()> {
        use crate::le::idx::put_u32;
        let header = s.find_bit(&mut try_rd32, pri, true)?;
        let mut rd = s.pri(pri, &mut try_rd32);
        let Some(base) = prom_pwr_policy_table(&mut rd, header)? else {
            return Some(());
        };
        let [ver, hsz, esz, ecnt] =
            core::array::from_fn(|i| u32::from(prom_u8(&mut rd, base + i as u32)));
        let fam = (ver as u8) & 0xf0;
        if fam == 0x10 {
            return Some(());
        }
        let rel_base = base.checked_add(hsz)?.checked_add(ecnt.checked_mul(esz)?)?;
        (fam == 0x20 && hsz >= 7 && esz >= 22 && ecnt <= 32 && rel_base <= PROM_BYTES)
            .then_some(())?;
        out.version = 0x20;
        for &(slot, off, req) in &[(1, 9, 11), (0, 10, 11), (2, 13, 31), (3, 14, 31)] {
            if hsz >= req {
                out.policy_idxs[slot] = prom_u8(&mut rd, base + off);
            }
        }
        if hsz >= 31 {
            for i in 0..4 {
                put_u32(
                    &mut out.ext_power_limits,
                    i * 4,
                    prom_u32(&mut rd, base + 15 + 4 * i as u32),
                );
            }
        }
        let [rsz, rcnt] = if hsz >= 9 {
            [7, 8].map(|o| u32::from(prom_u8(&mut rd, base + o)))
        } else {
            [0, 0]
        };
        let rel_end = rel_base.checked_add(rcnt.checked_mul(rsz)?)?;
        (rcnt == 0 || (rcnt <= 32 && rsz >= 4 && rel_end <= PROM_BYTES)).then_some(())?;
        for slot in 0..ecnt {
            let eo = base + hsz + slot * esz;
            let f0 = prom_u8(&mut rd, eo);
            let (rm_type, grp) = match f0 & 0x0f {
                0 | 7 => continue,
                1 => (0, 2),
                2 => (1, 1),
                3 => (2, 1),
                4 => (3, 2),
                5 => (4, 2),
                _ => return None,
            };
            let e = &mut out.entries[slot as usize * 32..];
            let ch = u32::from(prom_u8(&mut rd, eo + 1));
            let flags1 = if esz >= 35 {
                prom_u8(&mut rd, eo + 34)
            } else {
                0
            };
            let domgrp_flag = if grp == 1 { u32::from(flags1 & 1) } else { 0 };
            let head = rm_type
                | (ch << 8)
                | (u32::from((f0 >> 4) & 1) << 16)
                | (domgrp_flag << 17)
                | (u32::from(f0) << 24);
            put_u32(e, 0, head);
            for i in 0..5 {
                put_u32(e, 4 + 4 * i, prom_u32(&mut rd, eo + 2 + 4 * i as u32));
            }
            if grp == 1 && esz >= 30 {
                put_u32(
                    &mut out.domgrp_p3,
                    slot as usize * 4,
                    prom_u32(&mut rd, eo + 26),
                );
            }
            if esz > 0x28 && (flags1 & 2) != 0 {
                put_u32(e, 24, prom_u32(&mut rd, eo + 35));
                put_u32(e, 28, u32::from(prom_u16(&mut rd, eo + 39)));
            }
            out.masks[0] |= 1u32 << slot;
            out.masks[grp] |= 1u32 << slot;
        }
        for r in 0..rcnt {
            let ro = rel_base + r * rsz;
            let rc = prom_u8(&mut rd, ro) & 0x0f;
            if rc == 0 {
                continue;
            }
            (rc == 1).then_some(())?;
            let rel = (u32::from(prom_u8(&mut rd, ro + 1)) << 8)
                | (u32::from(prom_u16(&mut rd, ro + 2)) << 16);
            put_u32(&mut out.rels, r as usize * 4, rel);
            out.masks[3] |= 1u32 << r;
        }
        (out.masks[0] != 0).then(|| out.read = true)
    })();
    if s.finish(ok).is_some() {
        return true;
    }
    out.reset();
    false
}

/// Serves `0x2080a618` (`_nv058593rm` -> `_nv051701rm`, 8,620 B) from a decoded
/// [`VbiosPwrPolicyTable`]. Pass `mobile` matching stock `pGpu+0x970 != 0` (`_nv053486rm`);
/// disabled `TOTAL_GPU` PFF words (`+0x40/+0x44`) stay zeroed (stock divergence SD-5141).
#[inline(never)]
pub fn pmgr_pwr_policy_info_with_vbios(
    table: &VbiosPwrPolicyTable,
    mobile: bool,
    params: &mut [u8],
) -> NvStatus {
    use crate::le::idx::{copy, put_u16, put_u32};
    if params.len() < LEN_PMGR_PWR_POLICY_GET_INFO {
        return status::INVALID_PARAM_STRUCT;
    }
    if !table.is_valid() {
        return status::NOT_SUPPORTED;
    }
    zero_slice(params);
    (params[0], params[1]) = (table.version, 1);
    let [pm, dm, lm, rm] = table.masks;
    for (o, v) in [(4, pm), (8, dm), (0x10, lm), (0x1cd8, rm)] {
        put_u32(params, o, v);
    }
    let idx = &table.policy_idxs;
    copy(&mut params[0x28..0x2b], &[idx[1], idx[0], idx[8]]);
    copy(&mut params[0x44..0x57], &table.policy_idxs);
    for slot in 0..32 {
        if (pm >> slot) & 1 == 0 {
            continue;
        }
        let ew = |w: usize| crate::le::idx::u32(&table.entries, slot * 32 + 4 * w);
        let s = &mut params[PWR_POLICY_ENTRY_BASE + slot * PWR_POLICY_ENTRY_STRIDE..];
        let (e0, p0, p1) = (ew(0), ew(4), ew(5));
        let (rm_type, f0) = (e0 as u8, (e0 >> 24) as u8);
        let (b0, b1, b2) = (p0 as u8, (p0 >> 8) as u8, ((p0 >> 16) & 1) as u8);
        s[0] = table.version;
        put_u32(s, 4, e0 & 0x0001_ffff);
        for i in 0..3 {
            put_u32(s, 8 + 4 * i, ew(1 + i));
            put_u32(s, 0x14 + 4 * i, u32::MAX);
        }
        put_u32(s, 0x20, ew(6));
        put_u16(s, 0x24, ew(7) as u16);
        match rm_type {
            0x00 => {
                // Stock divergence SD-5141: leave Table 2.0 disabled `TOTAL_GPU` `pff` words
                // (`s[0x40..0x48]`, absolute `0x260`/`0x264` in Slot 2) zeroed instead of copying
                // stock `_nv000255rm` -> `_nv053518rm`/`_nv015785rm` stale stack-union residue.
                (s[0x65], s[0x66]) = (b0, b1);
                put_u32(s, 0x84, p1);
                let inf = (f0 & 0x20) != 0;
                s[0x68] = u8::from(inf);
                put_u16(s, 0x6a, if inf { (p0 >> 16) as u8 as u16 } else { !0 });
                put_u16(s, 0x6c, if inf { (p0 >> 24) as u16 } else { !0 });
                put_u32(s, 0xb0, u32::MAX);
                s[0xd4] = 1;
            }
            0x01 | 0x02 => {
                // `_nv053646rm` (DOMGRP base): +0x28 inflection, +0x2c param3 (`limitInflection`,
                // `eo+26`), +0x30 `flags1 & 1` (`eo+34`). `_nv015786rm` (type 0x01) byte-swaps
                // low `p1` (`0x35d` -> `+0x34`, `0x35c` -> `+0x35`); `_nv015774rm`
                // (type 0x02) writes `p0 as u16` at `+0x34`.
                s[0x28] = (f0 >> 5) & 1;
                put_u32(s, 0x2c, crate::le::idx::u32(&table.domgrp_p3, slot * 4));
                s[0x30] = ((e0 >> 17) & 1) as u8;
                if rm_type == 0x01 {
                    (s[0x34], s[0x35]) = ((p1 >> 8) as u8, p1 as u8);
                } else {
                    put_u16(s, 0x34, p0 as u16);
                }
            }
            0x03 => (s[0x28], s[0x29], s[0x2a]) = (b0, b1, b2),
            0x04 => {
                (s[0x28], s[0x2a]) = (b0, b2);
                if b2 != 0 {
                    s[0x29] = b1;
                    put_u16(s, 0x2c, p1 as u16);
                }
            }
            _ => {}
        }
    }
    for r in 0..32 {
        if (rm >> r) & 1 != 0 {
            let rel = crate::le::idx::u32(&table.rels, r * 4);
            put_u16(params, 0x1cdc + r * 36, rel as u16);
            put_u16(params, 0x1ce2 + r * 36, (rel >> 16) as u16);
        }
    }
    // `_nv053486rm` initializes `OBJPMGR+0x100c..0x102c` (`0xff` every 8 B + `0x7fff_ffff`),
    // populates the four `extPower` limits at `+0x1010/+0x1018/+0x1020/+0x1028` from header
    // `+15..+31` (`_nv000255rm` when `hsz >= 31`), and on non-mobile GPUs (`pGpu+0x970 == 0`)
    // binds all four slots to `policy_idxs[3]` (replacing 0 limits with `u32::MAX`) when that
    // policy slot exists.
    let ext_idx = table.policy_idxs[3];
    let bind_ext = !mobile && ext_idx < 32 && ((pm >> ext_idx) & 1) != 0;
    for i in 0..4 {
        let lim = crate::le::idx::u32(&table.ext_power_limits, i * 4);
        params[0x215c + i * 8] = if bind_ext { ext_idx } else { 0xff };
        put_u32(
            params,
            0x2160 + i * 8,
            if bind_ext && lim == 0 { u32::MAX } else { lim },
        );
    }
    put_u32(params, 0x217c, 0x7fff_ffff);
    status::OK
}

/// Decoded VBIOS Power Equation Table 1.0/2.0 (`BIT 'P'` `+0x40`, `_nv000253rm`) entries
/// ready for `0x2080a616` (`NV2080_CTRL_CMD_PMGR_PWR_EQUATION_GET_INFO`, 1,168 B).
pub const LEN_PMGR_PWR_EQUATIONS_GET_INFO: usize = 1_168;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosPwrEquations {
    pub read: bool,
    pub iddq_scale: u8,
    pub eq_mask: u32,
    /// Per-slot `NV2080_CTRL_PMGR_PWR_EQUATION_INFO` 36-byte entries (`0x10 + slot * 0x24`).
    pub entries: [[u8; 36]; 32],
}

impl VbiosPwrEquations {
    pub const EMPTY: Self = Self {
        read: false,
        iddq_scale: 0,
        eq_mask: 0,
        entries: [[0; 36]; 32],
    };

    /// Returns `true` when decoded entries are present for `0x2080a616`.
    pub const fn is_valid(&self) -> bool {
        self.read && self.eq_mask != 0
    }

    /// Clears `self` in place without synthesizing `memset`.
    #[inline(never)]
    pub fn reset(&mut self) {
        (self.read, self.iddq_scale, self.eq_mask) = (false, 0, 0);
        for entry in &mut self.entries {
            crate::le::idx::zero(entry);
        }
    }
}

/// Decodes VBIOS Power Equation Table 1.0/2.0 (`BIT 'P'` `+0x40`, `_nv000253rm`) into `out` for
/// `0x2080a616`. Resets `out` and returns `false` on any PROM/PRI fault or unsupported entry.
#[inline(never)]
pub fn try_read_prom_vbios_pwr_equations_into(
    mut try_rd32: impl FnMut(u64) -> Option<u32>,
    pri: bool,
    out: &mut VbiosPwrEquations,
) -> bool {
    use crate::le::idx::{put_u16, put_u32};
    fn copy_leakage(rd: &mut impl FnMut(u64) -> u32, eo: u32, dst: &mut [u8; 36], cls: u8) {
        use crate::le::idx::{put_u16, put_u32};
        dst[0] = cls;
        put_u16(dst, 0x06, prom_u16(rd, eo + 1));
        put_u16(dst, 0x08, prom_u16(rd, eo + 3));
        for i in 0..4u32 {
            put_u32(dst, 0x0c + 4 * i as usize, prom_u32(rd, eo + 5 + 4 * i));
        }
    }
    fn copy_ba_fit(rd: &mut impl FnMut(u64) -> u32, eo: u32, dst: &mut [u8; 36], cls: u8) {
        use crate::le::idx::put_u32;
        dst[0] = cls;
        put_u32(dst, 0x08, prom_u32(rd, eo + 5));
        put_u32(dst, 0x0c, prom_u32(rd, eo + 9));
        put_u32(dst, 0x10, u32::from(prom_u16(rd, eo + 13)));
        put_u32(dst, 0x14, u32::from(prom_u16(rd, eo + 15)));
    }
    out.reset();
    let mut s = PromReadStatus::default();
    let ok = (|| -> Option<()> {
        let header = s.find_bit(&mut try_rd32, pri, true)?;
        let mut rd = s.pri(pri, &mut try_rd32);
        let tok = prom_perf_token_location(&mut rd, header, 0x44)?;
        let (base, ver, hs, es, ec) = prom_pwr_table_hdr(&mut rd, tok, 0x40, 5, 21)?;
        let end = base.checked_add(hs)?.checked_add(ec.checked_mul(es)?)?;
        let ver_ok = (ver & 0xf0 == 0x10 && es >= 21) || (ver & 0xf0 == 0x20 && es >= 25);
        (ver_ok && es <= 128 && end <= PROM_BYTES).then_some(())?;
        out.iddq_scale = prom_u8(&mut rd, base + 4) & 7;
        for slot in 0..ec {
            let eo = base + hs + slot * es;
            let ty = prom_u8(&mut rd, eo) & 0x0f;
            if ty == 0 {
                continue;
            }
            let dst = &mut out.entries[slot as usize];
            match ty {
                0x02 => copy_leakage(&mut rd, eo, dst, 0x01),
                0x03 => copy_ba_fit(&mut rd, eo, dst, 0x02),
                0x05 => {
                    copy_leakage(&mut rd, eo, dst, 0x04);
                    if es >= 25 {
                        (dst[0x1c], dst[0x1d]) =
                            (prom_u8(&mut rd, eo + 21), prom_u8(&mut rd, eo + 22));
                    }
                }
                0x06 => {
                    dst[0] = 0x05;
                    put_u32(dst, 0x08, prom_u32(&mut rd, eo + 5));
                }
                0x07 => {
                    copy_ba_fit(&mut rd, eo, dst, 0x06);
                    dst[0x18] = prom_u8(&mut rd, eo + 17);
                }
                0x08 => {
                    copy_leakage(&mut rd, eo, dst, 0x07);
                    if es >= 25 {
                        (dst[0x1c], dst[0x1d]) =
                            (prom_u8(&mut rd, eo + 21), prom_u8(&mut rd, eo + 22));
                        put_u16(dst, 0x20, prom_u16(&mut rd, eo + 23));
                    }
                    if es > 28 {
                        put_u16(dst, 0x22, prom_u16(&mut rd, eo + 25));
                    }
                }
                // `0x01` (IEEE-754 f32 -> UFXP20.12) and unknown classes fail closed.
                _ => return None,
            }
            out.eq_mask |= 1u32 << slot;
        }
        (out.eq_mask != 0).then(|| out.read = true)
    })();
    if s.finish(ok).is_some() {
        return true;
    }
    out.reset();
    false
}

/// Serves `0x2080a616` (`NV2080_CTRL_CMD_PMGR_PWR_EQUATION_GET_INFO`, 1,168 B) from decoded
/// VBIOS Power Equation Table entries (`_nv058585rm`).
#[inline(never)]
pub fn pmgr_pwr_equations_info(eqs: &VbiosPwrEquations, params: &mut [u8]) -> NvStatus {
    use crate::le::idx::{copy, put_u32};
    if params.len() < LEN_PMGR_PWR_EQUATIONS_GET_INFO {
        return status::INVALID_PARAM_STRUCT;
    }
    if !eqs.is_valid() {
        return status::NOT_SUPPORTED;
    }
    zero_slice(params);
    put_u32(params, 4, u32::from(eqs.iddq_scale));
    put_u32(params, 12, eqs.eq_mask);
    for (slot, entry) in eqs.entries.iter().enumerate() {
        if (eqs.eq_mask >> slot) & 1 != 0 {
            let at = 0x10 + slot * 0x24;
            copy(&mut params[at..at + 36], entry);
        }
    }
    status::OK
}

/// Reads the primary TI INA3221 power monitor's PMGR I2C port, 7-bit address, and
/// per-channel shunt resistances (mOhm) from VBIOS PROM tables through 32-bit BAR0
/// reads with no stack ROM buffer.
#[inline(never)]
pub fn read_prom_vbios_ina3221(mut rd32: impl FnMut(u64) -> u32) -> Option<VbiosIna3221> {
    const PWR_SENSORS_SLOT: u32 = 0x28;
    const PWR_DEV_CLASS_I2C: u8 = 0x01;
    const I2C_DEV_TYPE_INA3221: u8 = 0x4e;

    // 1. Locate DCB 4.x header (`0x36`), I2C port table (`DCB+0x04`), and I2C devices (`DCB+0x12`).
    let (dcb, i2c_devs, devs_hsz, devs_cnt, devs_esz) = prom_dcb_i2c_devices(&mut rd32)?;
    let i2c_ports = u32::from(prom_u16(&mut rd32, dcb + 4));
    if i2c_ports == 0 || i2c_ports.checked_add(4)? > PROM_BYTES {
        return None;
    }
    let ports_ver = prom_u8(&mut rd32, i2c_ports);
    let ports_hsz = u32::from(prom_u8(&mut rd32, i2c_ports + 1));
    let ports_cnt = u32::from(prom_u8(&mut rd32, i2c_ports + 2));
    let ports_esz = u32::from(prom_u8(&mut rd32, i2c_ports + 3));
    // The header is 5 bytes up to version 0x40 and 6 bytes from 0x41 on.
    let ports_v41 = ports_ver > 0x40;
    if ports_hsz < if ports_v41 { 6 } else { 5 }
        || ports_esz < 4
        || ports_cnt == 0
        || ports_cnt > 32
        || i2c_ports.checked_add(ports_hsz)? > PROM_BYTES
    {
        return None;
    }
    // The I2C port table header carries the primary and secondary logical I2C ports selected by bit
    // 20 of each DCB I2C Devices entry (`_nv060134rm` `0x25a8f2..0x25a915`). Up to version 0x40
    // both are in +4, bits 3:0 and 7:4 (`_nv059935rm` `0x25fbd6..0x25fc0f`); from 0x41 on they are
    // the bytes +4 and +5 (`0x25fdc0..0x25fe10`).
    let port_byte = prom_u8(&mut rd32, i2c_ports + 4);
    let primary_i2c_port = u32::from(port_byte & 0x0f);
    let secondary_i2c_port = u32::from(if ports_v41 {
        prom_u8(&mut rd32, i2c_ports + 5) & 0x0f
    } else {
        port_byte >> 4
    });

    // 2. Locate Power Sensors / Devices Table v2.0 at `BIT 'P'` slot `0x28`.
    if let Some(tok) = prom_bit_perf_v2_token(&mut rd32, PWR_SENSORS_SLOT + 4) {
        let (ptr, ver, hsz, esz, ecnt) = prom_pwr_table_hdr(&mut rd32, tok, 0x28, 4, 13)?;
        if ver < 0x20 {
            return None;
        }

        let mut idx = 0u32;
        while idx < ecnt {
            let eo = ptr.checked_add(hsz)?.checked_add(idx.checked_mul(esz)?)?;
            idx += 1;
            if eo.checked_add(13)? > PROM_BYTES {
                break;
            }
            if (prom_u8(&mut rd32, eo) & 0x0f) != PWR_DEV_CLASS_I2C {
                continue;
            }
            let dev_idx = u32::from(prom_u8(&mut rd32, eo + 1));
            if dev_idx >= devs_cnt {
                continue;
            }
            let dev_off = i2c_devs
                .checked_add(devs_hsz)?
                .checked_add(dev_idx.checked_mul(devs_esz)?)?;
            if dev_off.checked_add(4)? > PROM_BYTES {
                continue;
            }
            if prom_u8(&mut rd32, dev_off) != I2C_DEV_TYPE_INA3221 {
                continue;
            }
            let addr_8bit = prom_u8(&mut rd32, dev_off + 1);
            let addr_7bit = addr_8bit >> 1;
            if (addr_8bit & 1) != 0 || !(0x40..=0x43).contains(&addr_7bit) {
                continue;
            }
            let logical_port = if (prom_u8(&mut rd32, dev_off + 2) & 0x10) != 0 {
                secondary_i2c_port
            } else {
                primary_i2c_port
            };
            if logical_port == 0x0f || logical_port >= ports_cnt {
                continue;
            }
            let port_off = i2c_ports
                .checked_add(ports_hsz)?
                .checked_add(logical_port.checked_mul(ports_esz)?)?;
            if port_off.checked_add(4)? > PROM_BYTES {
                continue;
            }
            let raw_port = prom_u32(&mut rd32, port_off);
            let Some(port) =
                crate::gpu::rom_dcb::DcbI2cEntry::decode_for_version(ports_ver, raw_port)
                    .pmgr_i2c_port()
            else {
                continue;
            };
            // `_nv013039rm` `0x296f7d` / `_nv053413rm` `0x97ba1e..0x97bab2`: bit 8 of `d0`
            // (`entry[2] & 0x01`) selects UFXP8.8 mOhm (`1/256 mOhm`, Pascal/Volta) vs
            // integer mOhm (`0`, Maxwell). Normalize both encodings to UFXP8.8 mOhm.
            let use_fxp8_8 = (prom_u8(&mut rd32, eo + 2) & 0x01) != 0;
            let raw_shunts = [
                prom_u16(&mut rd32, eo + 5),
                prom_u16(&mut rd32, eo + 7),
                prom_u16(&mut rd32, eo + 9),
            ];
            let mut shunts_fxp8_8 = [0u16; 3];
            let mut valid = true;
            let mut c = 0usize;
            while c < 3 {
                let raw = raw_shunts[c];
                if use_fxp8_8 {
                    if raw > 100u16 << 8 {
                        valid = false;
                    }
                    shunts_fxp8_8[c] = raw;
                } else {
                    if raw > 100 {
                        valid = false;
                    }
                    shunts_fxp8_8[c] = raw.wrapping_shl(8);
                }
                c += 1;
            }
            let has_nonzero = shunts_fxp8_8.iter().any(|&s| s > 0);
            if valid && has_nonzero {
                return Some(VbiosIna3221 {
                    port,
                    addr_7bit,
                    shunts_fxp8_8,
                });
            }
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn read_prom_bios_version_parses_bit_biosdata() {
        let mut prom = [0u8; 0x300];
        // BIT header at 0x1b0 (matching live GV100 VBIOS 88.00.80.00.01).
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12; // header_size
        prom[0x1b9] = 6; // token_size
        prom[0x1ba] = 1; // token_entries
                         // Token 0 at 0x1bc: 'B' (0x42), ver=2, size=0x2c, ptr=0x023e
        prom[0x1bc..0x1c2].copy_from_slice(&[0x42, 0x02, 0x2c, 0x00, 0x3e, 0x02]);
        // BIOSDATA at 0x23e: bios_version = 0x8800_8000, oem_version = 0x01
        prom[0x23e..0x242].copy_from_slice(&0x8800_8000u32.to_le_bytes());
        prom[0x242] = 0x01;

        let got = read_prom_bios_version(|addr| {
            let off = (addr - 0x30_0000) as usize;
            if off + 4 <= prom.len() {
                u32::from_le_bytes([prom[off], prom[off + 1], prom[off + 2], prom[off + 3]])
            } else {
                0
            }
        });
        assert_eq!(got, Some((0x8800_8000, 0x01)));

        let mut params = [0u8; 16];
        params[0..4].copy_from_slice(&2u32.to_le_bytes());
        params[8..16].copy_from_slice(&0x1000u64.to_le_bytes());
        let mut nested = [0u8; 16];
        nested[0..4].copy_from_slice(&0u32.to_le_bytes());
        nested[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            bios_info_v1_with_version(0x8800_8000, 0x01, &params, &mut nested),
            status::OK
        );
        assert_eq!(
            u32::from_le_bytes([nested[4], nested[5], nested[6], nested[7]]),
            0x8800_8000
        );
        assert_eq!(
            u32::from_le_bytes([nested[12], nested[13], nested[14], nested[15]]),
            0x01
        );
    }

    /// PROM with a BIT header at 0x1b0 holding one token `(id, version, size, ptr)` whose
    /// data starts at 0x400 with byte 0x43 = `flags`.
    pub(crate) fn prom_with_token(id: u8, version: u8, size: u16, flags: u8) -> [u8; 0x600] {
        let mut prom = [0u8; 0x600];
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = 6;
        prom[0x1ba] = 1;
        let s = size.to_le_bytes();
        prom[0x1bc..0x1c2].copy_from_slice(&[id, version, s[0], s[1], 0x00, 0x04]);
        prom[0x400 + 0x43] = flags;
        prom
    }

    /// PROM with a checksummed BIT header, one `'P'` token (`version`, `size`) at 0x400 whose
    /// dword 17 is `table`, and `bytes` written at `table` when it falls inside the array.
    fn prom_with_perf_test_spec(version: u8, size: u16, table: u32, bytes: &[u8]) -> [u8; 0x600] {
        let mut prom = [0u8; 0x600];
        bit_header_at(&mut prom, 0x1b0, 12, 6, 1, true);
        let s = size.to_le_bytes();
        prom[0x1bc..0x1c2].copy_from_slice(&[b'P', version, s[0], s[1], 0x00, 0x04]);
        prom[0x444..0x448].copy_from_slice(&table.to_le_bytes());
        let at = table as usize;
        if at != 0 && at + bytes.len() <= prom.len() {
            prom[at..at + bytes.len()].copy_from_slice(bytes);
        }
        prom
    }

    /// The reply bytes for a PERF TEST SPEC table, or `None`.
    fn perf_test_spec_of(prom: &[u8]) -> Option<[u8; 20]> {
        read_prom_perf_test_spec(prom_reader(prom)).map(|spec| spec.reply)
    }

    fn hex20(text: &str) -> [u8; 20] {
        let mut out = [0u8; 20];
        for (index, byte) in text.split_whitespace().enumerate() {
            out[index] = u8::from_str_radix(byte, 16).unwrap();
        }
        out
    }

    /// Stock replies with the 2-byte padding shown as `00`: the Quadro K1200 and Tesla M10
    /// replies captured under stock by SAFry76 (#1382), and the GTX 750 Ti reply of stock's
    /// own instructions under Unicorn. The tables are rebuilt from those replies.
    #[test]
    fn perf_test_spec_matches_the_qualified_stock_replies() {
        let cases: [(&[u8], &str); 3] = [
            (
                &[
                    0x10, 0x0e, 0x4c, 0x00, 0x00, 0x3f, 0x42, 0x0f, 0x00, 0x01, 0x82, 0x00, 0x1e,
                    0x51,
                ],
                "00 4c 00 00 00 00 00 00 3f 42 0f 00 01 82 00 1e 00 51 00 00",
            ),
            (
                &[0x10, 0x0e, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                "00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
            ),
            (
                &[
                    0x10, 0x0e, 0x45, 0x00, 0x00, 0x3f, 0x42, 0x0f, 0x00, 0x02, 0x82, 0x00, 0x1e,
                    0x47,
                ],
                "00 45 00 00 00 00 00 00 3f 42 0f 00 02 82 00 1e 00 47 00 00",
            ),
        ];
        for (table, reply) in cases {
            let prom = prom_with_perf_test_spec(2, 0x68, 0x500, table);
            assert_eq!(perf_test_spec_of(&prom), Some(hex20(reply)));
        }
    }

    /// Stock (`_nv000248rm`) ignores the version byte, takes size 13 as the short form (no byte
    /// 13) and any size from 14 up as the long form.
    #[test]
    fn perf_test_spec_header_size_selects_the_form_and_the_version_is_ignored() {
        let long = [
            0x10, 0x0e, 0x45, 0x00, 0x00, 0x3f, 0x42, 0x0f, 0x00, 0x02, 0x82, 0x00, 0x1e, 0x47,
        ];
        let expected = hex20("00 45 00 00 00 00 00 00 3f 42 0f 00 02 82 00 1e 00 47 00 00");
        let mut short = long;
        short[1] = 0x0d;
        let mut short_reply = expected;
        short_reply[17] = 0;
        let prom = prom_with_perf_test_spec(2, 0x68, 0x500, &short);
        assert_eq!(perf_test_spec_of(&prom), Some(short_reply));
        let mut version = long;
        version[0] = 0x20;
        let prom = prom_with_perf_test_spec(2, 0x68, 0x500, &version);
        assert_eq!(perf_test_spec_of(&prom), Some(expected));
        let mut wide = long;
        wide[1] = 0x40;
        let prom = prom_with_perf_test_spec(2, 0x68, 0x500, &wide);
        assert_eq!(perf_test_spec_of(&prom), Some(expected));
    }

    /// No record, so the reply keeps zero fields: a header size below 13 (stock returns 0xffff
    /// and writes nothing), a table past the PROM window (stock's unpack fails), pointer 0
    /// (stock reads the image header at offset 0; not reproduced), a `'P'` token too short for
    /// dword 17, and a version 1 token.
    #[test]
    fn perf_test_spec_is_absent_for_unusable_tables() {
        let mut small = [0u8; 14];
        small[0] = 0x10;
        small[1] = 0x0c;
        assert_eq!(
            perf_test_spec_of(&prom_with_perf_test_spec(2, 0x68, 0x500, &small)),
            None
        );
        assert_eq!(
            perf_test_spec_of(&prom_with_perf_test_spec(2, 0x68, 0, &[])),
            None
        );
        assert_eq!(
            perf_test_spec_of(&prom_with_perf_test_spec(2, 0x68, PROM_BYTES - 10, &[])),
            None
        );
        let table = [0x10, 0x0e, 0x45, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x47];
        assert_eq!(
            perf_test_spec_of(&prom_with_perf_test_spec(2, 0x44, 0x500, &table)),
            None
        );
        assert_eq!(
            perf_test_spec_of(&prom_with_perf_test_spec(1, 0x68, 0x500, &table)),
            None
        );
        assert_eq!(read_prom_perf_test_spec(|_| 0), None);
    }

    pub(crate) fn prom_reader(prom: &[u8]) -> impl FnMut(u64) -> u32 + '_ {
        move |addr| {
            let off = (addr - 0x30_0000) as usize;
            if off + 4 <= prom.len() {
                u32::from_le_bytes([prom[off], prom[off + 1], prom[off + 2], prom[off + 3]])
            } else {
                0
            }
        }
    }

    /// Writes a BIT header at `off`. With `fix_checksum`, the last byte of `hdr_sz`
    /// makes the header sum to zero modulo 256.
    fn bit_header_at(
        prom: &mut [u8],
        off: usize,
        hdr_sz: u8,
        tok_sz: u8,
        tok_cnt: u8,
        fix_checksum: bool,
    ) {
        prom[off..off + 12].fill(0);
        prom[off..off + 6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[off + 8] = hdr_sz;
        prom[off + 9] = tok_sz;
        prom[off + 10] = tok_cnt;
        if fix_checksum && hdr_sz >= 12 {
            let mut sum = 0u8;
            let mut k = 0usize;
            while k < usize::from(hdr_sz) {
                sum = sum.wrapping_add(prom[off + k]);
                k += 1;
            }
            let last = off + usize::from(hdr_sz) - 1;
            prom[last] = prom[last].wrapping_sub(sum);
        }
    }

    #[test]
    fn gv100_nvlink_bridge_sweep_preserves_committed_pairs_after_a_read_failure() {
        use crate::gpu::legacy_hal::mmu_v1::NV_PTOP_DEVICE_INFO_BASE as PTOP;
        use crate::gpu::nvlink_gv100::IOCTRL_BASE;
        const IOCTRL: u64 = IOCTRL_BASE as u64;
        let mut prom = [0u8; 0x500];
        bit_header_at(&mut prom, 0x1b0, 12, 6, 1, true);
        prom[0x1bc..0x1c2].copy_from_slice(&[b'I', 1, 0x1e, 0, 0, 2]);
        prom[0x21c..0x21e].copy_from_slice(&0x400u16.to_le_bytes());
        prom[0x400..0x406].copy_from_slice(&[1, 0x10, 0, 0, 0x20, 0]);
        prom[0x36] = 0x40;
        prom[0x40..0x42].copy_from_slice(&[0x41, 35]);
        prom[0x46..0x4c].copy_from_slice(&[0xcb, 0xbd, 0xdc, 0x4e, 0, 3]);
        prom[0x300..0x304].copy_from_slice(&[0x41, 6, 3, 5]);
        for (pin, function) in [0xcd, 0xc3, 0xc4].into_iter().enumerate() {
            let row = 0x306 + 5 * pin;
            prom[row..row + 5].copy_from_slice(&[pin as u8, function, 0, 0, 0x40]);
        }

        let words: std::vec::Vec<_> =
            include_str!("../../../../tests/oracles/gv100-nvlink-discovery.txt")
                .split_ascii_whitespace()
                .map(|s| u32::from_str_radix(s, 16).unwrap())
                .collect();
        let caps = |prom: &[u8], failed| {
            let sampled_c3 = core::cell::Cell::new(false);
            read_gv100_nvlink_caps(|addr| match addr {
                addr if addr == failed && addr == u64::from(PTOP) => Some(u32::MAX),
                0xd610 if failed == 0xd610 => None,
                // Lose the GPIO table while resolving 0xc4, after sampling 0xc3 low.
                addr if addr == PROM_BASE + 0x300 && addr == failed && !sampled_c3.get() => {
                    Some(prom_reader(prom)(addr))
                }
                addr if addr == failed => Some(0xbad0_ffff),
                0xd610 => Some(0),
                0xd614 => {
                    sampled_c3.set(true);
                    Some(0)
                }
                0xd618 => Some(u32::MAX), // successful raw GPIO read is high
                addr if addr == u64::from(PTOP) + 0xa0 => Some(words[0]),
                addr if addr == u64::from(PTOP) + 0xa4 => Some(words[1]),
                addr if (u64::from(PTOP)..u64::from(PTOP) + 0xa0).contains(&addr) => Some(0),
                addr if (IOCTRL..IOCTRL + 0xdc).contains(&addr) => {
                    words.get(2 + ((addr - IOCTRL) / 4) as usize).copied()
                }
                addr => Some(prom_reader(prom)(addr)),
            })
        };
        for (failed, expected) in [
            (0, [0x1f, 0x0c, 0x3f, 0x0c]),
            (PROM_BASE + 0x300, [0x1f, 0x0f, 0x33, 0]),
            (0xd618, [0x1f, 0x0f, 0x3f, 0]),
            (0xd610, [0x1f, 0x1f, 0x30, 0]),
        ] {
            let c = caps(&prom, failed).unwrap();
            assert_eq!(
                [c.discovered, c.enabled, c.bridge_sensable, c.bridged],
                expected
            );
        }
        assert!(caps(&prom, PROM_BASE + 0x404).is_none());
        assert!(caps(&prom, u64::from(PTOP)).is_none());
        assert_eq!(caps(&prom, PROM_BASE + 0x304).unwrap().bridge_sensable, 0);
        let expected = caps(&prom, 0);
        let mut no_c4 = prom;
        no_c4[0x302] = 2;
        assert_eq!(caps(&no_c4, 0).unwrap().enabled, 0x0c);
        for (rows, padding) in [(3, 0x100..0x104), (5, 0x315..0x31f)] {
            let mut padded = prom;
            padded[0x302] = rows;
            padded[padding].fill(0xff);
            assert_eq!(caps(&padded, 0), expected);
        }
    }

    /// The unchecked scanner treats the first signature as authoritative and stops on
    /// unusable sizes; the checked scanner skips it and finds the next usable header.
    #[test]
    fn prom_bit_header_stops_where_the_checked_scan_continues() {
        let mut prom = [0u8; 0x1000];
        bit_header_at(&mut prom, 0x100, 0, 6, 1, false);
        bit_header_at(&mut prom, 0x200, 12, 6, 1, true);
        let mut rd = prom_reader(&prom);
        assert_eq!(prom_bit_header(&mut rd), None);
        let mut rd = prom_reader(&prom);
        assert_eq!(prom_bit_header_checked(&mut rd), Some((0x200, 12, 6, 1)));

        let mut prom = [0u8; 0x1000];
        bit_header_at(&mut prom, 0x100, 12, 5, 1, false);
        bit_header_at(&mut prom, 0x300, 12, 8, 2, true);
        let mut rd = prom_reader(&prom);
        assert_eq!(prom_bit_header(&mut rd), None);
        let mut rd = prom_reader(&prom);
        assert_eq!(prom_bit_header_checked(&mut rd), Some((0x300, 12, 8, 2)));
    }

    /// A sizes-valid header with a bad checksum is returned by the unchecked scanner
    /// but skipped by the checked one.
    #[test]
    fn prom_bit_header_checked_skips_a_bad_checksum_only() {
        let mut prom = [0u8; 0x1000];
        bit_header_at(&mut prom, 0x100, 12, 6, 1, false);
        bit_header_at(&mut prom, 0x240, 12, 6, 2, true);
        let mut rd = prom_reader(&prom);
        assert_eq!(prom_bit_header(&mut rd), Some((0x100, 12, 6, 1)));
        let mut rd = prom_reader(&prom);
        assert_eq!(prom_bit_header_checked(&mut rd), Some((0x240, 12, 6, 2)));

        let mut prom = [0u8; 0x1000];
        bit_header_at(&mut prom, 0x100, 12, 6, 1, false);
        let mut rd = prom_reader(&prom);
        assert_eq!(prom_bit_header_checked(&mut rd), None);
    }

    /// Both scanners accept a checksummed header at a live-VBIOS-like offset.
    #[test]
    fn prom_bit_header_accepts_a_checksummed_header() {
        let mut prom = [0u8; 0x1000];
        bit_header_at(&mut prom, 0x1b0, 16, 8, 64, true);
        let mut rd = prom_reader(&prom);
        assert_eq!(prom_bit_header(&mut rd), Some((0x1b0, 16, 8, 64)));
        let mut rd = prom_reader(&prom);
        assert_eq!(prom_bit_header_checked(&mut rd), Some((0x1b0, 16, 8, 64)));
    }

    #[test]
    fn checked_prom_skips_unsupported_counts_before_checksum() {
        const LARGE_HEADER: usize = 0xf80;
        let mut rom = [0u8; LARGE_HEADER + 0x90 + 65 * 6];
        bit_header_at(&mut rom, 0xf40, 12, 6, 0, true);
        // The usable header sits inside the larger header's cross-page checksum span.
        bit_header_at(&mut rom, 0xfc0, 12, 6, 1, true);
        bit_header_at(&mut rom, LARGE_HEADER, 0x90, 6, 65, true);
        assert_eq!(prom_bit_header(&mut prom_reader(&rom)), None);
        let mut read = prom_reader(&rom);
        assert_eq!(
            prom_bit_header_checked(&mut |addr| {
                assert!(addr < PROM_BASE + 0x1000);
                read(addr)
            }),
            Some((0xfc0, 12, 6, 1))
        );
        assert!(crate::gpu::rom_bit::is_valid_bit_header_at(
            &rom,
            LARGE_HEADER
        ));
        assert!(!crate::gpu::rom_bit::is_valid_bit_header_at(
            &rom[..rom.len() - 1],
            LARGE_HEADER
        ));
        assert!(!crate::gpu::rom_bit::is_valid_bit_header_at(
            &rom,
            usize::MAX
        ));
    }

    /// `_nv037435rm`: `'i'` v2 with more than 0x43 data bytes sets the gate from byte 0x43;
    /// anything else leaves it unset.
    #[test]
    fn read_prom_vbios_ecc_capable_follows_bit_info_v2_byte_0x43() {
        let p = prom_with_token(b'i', 2, 0x44, 0xfe);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_token(b'i', 2, 0x8b, 0x01);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(true));
        let p = prom_with_token(b'i', 2, 0x43, 0x00);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
        let p = prom_with_token(b'i', 1, 0x8b, 0x00);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
        let p = prom_with_token(b'B', 2, 0x8b, 0x00);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
        assert_eq!(read_prom_vbios_ecc_capable(|_| 0), None);
    }

    /// The identity readers read a BIT directory with these entries and this first header.
    fn identity_rom(first: [u8; 3], entries: &[[u8; 6]]) -> std::vec::Vec<u8> {
        let mut rom = std::vec![0u8; 0x800];
        for (at, [header, entry, count]) in [(0, first), (0x40, [12, 6, entries.len() as u8])] {
            rom[at..at + 6].copy_from_slice(b"\xff\xb8BIT\0");
            rom[at + 8..at + 11].copy_from_slice(&[header, entry, count]);
        }
        for (i, entry) in entries.iter().enumerate() {
            rom[0x4c + 6 * i..][..6].copy_from_slice(entry);
        }
        rom[0x100..0x105].copy_from_slice(&[1, 2, 3, 4, 5]);
        rom[0x10c..0x110].copy_from_slice(&0x110u32.to_le_bytes());
        rom[0x230..0x233].copy_from_slice(b"890");
        rom[0x243] = 1;
        rom
    }

    /// The first signature counts for the identity readers, also when its sizes are not usable.
    #[test]
    fn identity_readers_stop_at_the_first_bit_signature() {
        let entries = [[b'B', 2, 16, 0, 0, 1], [b'i', 2, 0x60, 0, 0, 2]];
        for first in [[12, 6, 0], [12, 6, 65], [11, 6, 1], [12, 5, 1]] {
            let rom = identity_rom(first, &entries);
            assert_eq!(read_prom_bios_version(prom_reader(&rom)), None);
            let flags = read_prom_nvenc_flags(|at| Some(prom_reader(&rom)(at)));
            assert_eq!(flags, Some(None));
            assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&rom)), None);
            assert_eq!(read_prom_chip_sku(prom_reader(&rom)), None);
        }
        let rom = &identity_rom([12, 6, 1], &entries)[0x40..];
        let mut moved = std::vec![0u8; 0x800];
        moved[..rom.len()].copy_from_slice(rom);
        moved[0x100..0x233].copy_from_slice(&identity_rom([0; 3], &[])[0x100..0x233]);
        let version = read_prom_bios_version(prom_reader(&moved));
        assert_eq!(version, Some((0x0403_0201, 5)));
    }

    /// The flags dword can lie across two words that both look good.
    #[test]
    fn nvenc_flags_are_unknown_when_the_joined_dword_is_a_failed_read() {
        for word in [u32::MAX, 0xbadf_5040] {
            let mut rom = identity_rom([12, 6, 1], &[]);
            rom[12..18].copy_from_slice(&[b'B', 2, 16, 0, 1, 1]);
            rom[0x10d..0x111].copy_from_slice(&word.to_le_bytes());
            let flags = read_prom_nvenc_flags(|at| Some(prom_reader(&rom)(at)));
            assert_eq!(flags, None, "{word:#x}");
        }
    }

    /// The pointer of a `B` token that is too short is not used, so its failed read changes nothing.
    #[test]
    fn nvenc_flags_do_not_need_the_pointer_of_a_short_token() {
        let mut rom = identity_rom([12, 8, 2], &[]);
        rom[12..20].copy_from_slice(&[b'B', 2, 16, 0, 0, 1, 0, 0]);
        rom[20..28].copy_from_slice(&[b'B', 2, 0, 0, 0, 1, 0, 0]);
        let flags =
            read_prom_nvenc_flags(|at| (at != PROM_BASE + 24).then(|| prom_reader(&rom)(at)));
        assert_eq!(flags, Some(Some(0x110)));
    }

    /// A failed read for a later board does not change a match.
    #[test]
    fn a_listed_board_stays_listed_when_a_later_read_fails() {
        let mut rom = identity_rom([12, 6, 1], &[]);
        rom[12..18].copy_from_slice(&[b'i', 2, 0x60, 0, 0, 2]);
        rom[0x234..0x23c].copy_from_slice(b"G5000200");
        let listed = |boards: &[(&[u8], u32)]| {
            let read = |at| (at != PROM_BASE + 0x230).then(|| prom_reader(&rom)(at));
            let mut image = open_prom_vbios_identity_image(read, false).unwrap();
            prom_board_listed_image(&mut image, boards)
        };
        let [short, long]: [(&[u8], u32); 2] = [(b"G5000200", 1), (b"G5000200890", 1)];
        assert_eq!(listed(&[short, long]), Ok(Some(true)));
        assert_eq!(listed(&[long, short]), Ok(None));
    }

    /// One read gives the ECC gate and the word that its caller checks, so a read that fails once
    /// can't give a gate from a word that looks good.
    #[test]
    fn the_ecc_gate_word_is_read_once() {
        let mut rom = identity_rom([12, 6, 1], &[]);
        rom[12..18].copy_from_slice(&[b'i', 2, 0x60, 0, 0, 2]);
        let mut reads = 0;
        let gate = read_prom_vbios_ecc_capable(|at| {
            reads += u32::from(at == PROM_BASE + 0x240);
            prom_reader(&rom)(at)
        });
        assert_eq!((gate, reads), (Some(true), 1));
    }

    /// A failed read in an entry that a reader does not use does not change its answer.
    #[test]
    fn identity_readers_do_not_read_the_pointer_of_other_tokens() {
        let mut rom = identity_rom([12, 6, 3], &[]);
        rom[12..18].copy_from_slice(&[b'2', 0, 0, 0, 0, 0]);
        rom[18..24].copy_from_slice(&[b'B', 2, 16, 0, 0, 1]);
        rom[24..30].copy_from_slice(&[b'i', 2, 0x60, 0, 0, 2]);
        // The word at 0x14 holds only the size and the pointer of `B`.
        let sku = read_prom_chip_sku(|at| match at {
            _ if at == PROM_BASE + 0x14 => u32::MAX,
            _ => prom_reader(&rom)(at),
        });
        assert_eq!(sku, Some(*b"890\0"));
    }

    /// ECC is on with all six unit bits, bit 4 of `0x9a050c` and a VBIOS gate that is not closed (`0x3f100` and `0x111`
    /// in stock's V100 trace [O]), and off only without any of the six and with a gate that is there and open.
    #[test]
    fn gv100_ecc_units_are_unknown_unless_every_read_agrees() {
        let open = prom_with_token(b'i', 2, 0x44, 0x01);
        let closed = prom_with_token(b'i', 2, 0x44, 0xfe);
        let missing = prom_with_token(b'i', 1, 0x44, 0x01);
        // All ones up to the BIT header, and as the word that holds the gate byte.
        let (mut padded, mut blank, mut fault) = (open, open, open);
        padded[..0x1b0].fill(0xff);
        blank[0x440..0x444].fill(0xff);
        // Data at 0x402: the gate is byte 1 of the word at 0x444, which is odd in this PRI error word.
        fault[0x1c0] = 0x02;
        fault[0x444..0x448].copy_from_slice(&0xbadf_1100u32.to_le_bytes());
        let read = |readout: Option<u32>, control: Option<u32>, prom: &[u8], fail: Option<u64>| {
            let mut asked = 0;
            let units = read_gv100_ecc_units(false, |addr| match addr {
                0x40_9660 => {
                    asked += 1;
                    readout
                }
                0x9a_050c => control,
                _ => (fail != Some(addr)).then(|| prom_reader(prom)(addr)),
            });
            assert_eq!(asked, 1);
            units
        };
        const ON: Option<u32> = Some(0x3_f100);
        const OFF: Option<u32> = Some(0x100);
        const CONTROL: Option<u32> = Some(0x111);
        // `disable_ecc=1`: no register is read.
        assert_eq!(read_gv100_ecc_units(true, |_| panic!()), None);
        let proms = [&open, &padded, &missing, &closed, &blank, &fault];
        let each = |readout| proms.map(|prom| read(readout, CONTROL, prom, None));
        assert_eq!(
            each(ON),
            [Some(true), Some(true), Some(true), None, None, None]
        );
        assert_eq!(
            each(OFF),
            [Some(false), Some(false), None, None, None, None]
        );
        assert_eq!(read(Some(0), CONTROL, &open, None), Some(false));
        for readout in [ON, OFF] {
            assert_eq!(read(readout, CONTROL, &open, Some(PROM_BASE)), None);
        }
        // Bit 4 of `0x9a050c`, not bit 0, and only for "on".
        assert_eq!(read(ON, Some(0x10), &open, None), Some(true));
        for control in [Some(0x101), None, Some(u32::MAX), Some(0xbadf_1110)] {
            assert_eq!(read(ON, control, &open, None), None, "{control:x?}");
            assert_eq!(read(OFF, control, &open, None), Some(false));
        }
        assert_eq!(read(None, CONTROL, &open, None), None);
        let mixed = (12..18).flat_map(|bit| [0x100 | 1 << bit, 0x3_f100 & !(1 << bit)]);
        for readout in mixed.chain([u32::MAX, 0xbad0_0000, 0xbadf_0100]) {
            let units = read(Some(readout), CONTROL, &open, None);
            assert_eq!(units, None, "{readout:#x}");
        }
    }

    /// GP102 (`_nv044321rm`): DRAM ECC state comes from `0x9a_0470` bit 0, gated by `0x9a_050c`
    /// bit 4 (`_nv044317rm`) when enabled and by the VBIOS ECC gate. Live P40/1080 Ti traces
    /// show `0x9a_0470 = 0x2000_0020` and `0x9a_050c = 0x1011` with ECC off [O].
    #[test]
    fn gp102_ecc_units_match_stock_9a0470_and_vbios_gate() {
        let open = prom_with_token(b'i', 2, 0x44, 0x01);
        let closed = prom_with_token(b'i', 2, 0x44, 0xfe);
        let missing = prom_with_token(b'i', 1, 0x44, 0x01);
        let (mut blank, mut fault) = (open, open);
        blank[0x440..0x444].fill(0xff);
        fault[0x1c0] = 0x02;
        fault[0x444..0x448].copy_from_slice(&0xbadf_1100u32.to_le_bytes());

        let mut token_fault_prom = open;
        token_fault_prom[0x1bc..0x1c0].copy_from_slice(&0xbadf_1100u32.to_le_bytes());
        let mut hdr_fault_prom = open;
        hdr_fault_prom[0x1b0..0x1b4].copy_from_slice(&0xbadf_1100u32.to_le_bytes());
        // 16-byte BIT header where `prom_bit_header` parses the signature, but header tail bytes
        // 12..16 hold a PRI-fault word (`0xbadf_1100`) before the token table at `0x1c0`.
        let mut hdr_tail_fault_prom = [0u8; 0x600];
        hdr_tail_fault_prom[0x1b0..0x1bc]
            .copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 16, 6, 1, 0]);
        hdr_tail_fault_prom[0x1bc..0x1c0].copy_from_slice(&0xbadf_1100u32.to_le_bytes());
        hdr_tail_fault_prom[0x1c0..0x1c6].copy_from_slice(&[b'i', 2, 0x44, 0, 0x00, 0x04]);
        hdr_tail_fault_prom[0x443] = 0x01;
        // Legitimate erased flash (`0xffff_ffff`) and unrelated `0xbad*` option-ROM payload words
        // before a valid BIT header must still succeed on GP102 and GV100.
        let mut erased_prefix_open = open;
        erased_prefix_open[0..0x100].fill(0xff);
        let mut bad_prefix_open = open;
        bad_prefix_open[0x80..0x84].copy_from_slice(&0xbadf_1100u32.to_le_bytes());

        let state = |units, vbios_ecc_capable| {
            Some(Gp102EccState {
                units,
                vbios_ecc_capable,
            })
        };
        let read = |ctrl_470: u32, status_50c: Option<u32>, prom: &[u8], fail: Option<u64>| {
            read_gp102_ecc_units(ctrl_470, |addr| match addr {
                0x9a_0470 => panic!("must reuse supplied 0x9a_0470 sample"),
                0x9a_050c => status_50c,
                _ => (fail != Some(addr)).then(|| prom_reader(prom)(addr)),
            })
        };
        // Live Tesla P40 ECC-on (`0x2000_0021`) and ECC-off (`0x2000_0020`) words.
        const ON: u32 = 0x2000_0021;
        const OFF: u32 = 0x2000_0020;
        const SCRUB_OK: Option<u32> = Some(0x1011);

        let proms = [
            &open,
            &missing,
            &closed,
            &blank,
            &fault,
            &token_fault_prom,
            &hdr_fault_prom,
            &hdr_tail_fault_prom,
        ];
        assert_eq!(
            proms.map(|prom| read(ON, SCRUB_OK, prom, None)),
            [
                state(Some(true), Some(Some(true))),
                state(Some(true), Some(None)),
                state(None, Some(Some(false))),
                None,
                None,
                None,
                None,
                None,
            ]
        );
        // Live P40 ECC off (open gate -> units Some(false)) vs missing/closed gate (units None ->
        // NOT_SUPPORTED in `ecc_units_enabled`) vs blank/PRI-fault PROM gate or token header
        // (None = transient failure), even when `0x9a_050c` reads `0x1011`.
        assert_eq!(
            proms.map(|prom| read(OFF, SCRUB_OK, prom, None)),
            [
                state(Some(false), Some(Some(true))),
                state(None, Some(None)),
                state(None, Some(Some(false))),
                None,
                None,
                None,
                None,
                None,
            ]
        );
        for ctrl in [ON, OFF] {
            assert_eq!(read(ctrl, SCRUB_OK, &open, Some(PROM_BASE)), None);
        }
        // Bit 4 of `0x9a_050c` is checked before PROM for ECC on and ignored for ECC off.
        let mut first_read = None;
        assert_eq!(
            read_gp102_ecc_units(ON, |addr| {
                first_read.get_or_insert(addr);
                match addr {
                    0x9a_050c => Some(0x10),
                    _ => Some(prom_reader(&open)(addr)),
                }
            }),
            state(Some(true), Some(Some(true)))
        );
        assert_eq!(first_read, Some(0x9a_050c));
        assert_eq!(
            read_gp102_ecc_units(ON, |addr| match addr {
                0x9a_050c => Some(0x1001),
                _ => panic!("must exit before PROM when 0x9a_050c bit 4 is clear"),
            }),
            state(Some(false), None)
        );
        for scrub in [None, Some(u32::MAX), Some(0xbadf_1110)] {
            assert_eq!(
                read_gp102_ecc_units(ON, |addr| match addr {
                    0x9a_050c => scrub,
                    _ => panic!("must exit before PROM when 0x9a_050c read fails"),
                }),
                None,
                "{scrub:x?}"
            );
            assert_eq!(
                read(OFF, scrub, &open, None),
                state(Some(false), Some(Some(true))),
                "{scrub:x?}"
            );
        }
        // Erased flash (`0xffff_ffff`) and unrelated `0xbad*` pre-BIT option-ROM words before a
        // valid BIT header still succeed on both GP102 and GV100.
        let gv100 = |readout: u32, prom: &[u8]| {
            read_gv100_ecc_units(false, |addr| match addr {
                0x40_9660 => Some(readout),
                0x9a_050c => Some(0x1011),
                _ => Some(prom_reader(prom)(addr)),
            })
        };
        for prefix_prom in [&erased_prefix_open, &bad_prefix_open] {
            assert_eq!(
                read(ON, SCRUB_OK, prefix_prom, None),
                state(Some(true), Some(Some(true)))
            );
            assert_eq!(
                read(OFF, SCRUB_OK, prefix_prom, None),
                state(Some(false), Some(Some(true)))
            );
            assert_eq!(gv100(0x3_f000, prefix_prom), Some(true));
            assert_eq!(gv100(0, prefix_prom), Some(false));
        }
        // Token and BIT-header PRI faults return `None` on GV100 as well.
        for bad_prom in [&token_fault_prom, &hdr_fault_prom, &hdr_tail_fault_prom] {
            assert_eq!(gv100(0x3_f000, bad_prom), None);
            assert_eq!(gv100(0, bad_prom), None);
        }
        // Stateful MMIO reader: a transient shifted-size header read on the initial scan followed
        // by clean reads on re-parse must use the validated closed-gate header (never turning a
        // closed gate into an absent gate or enabled units on GP102 or GV100).
        let mut gp102_hdr_reads = 0u32;
        assert_eq!(
            read_gp102_ecc_units(ON, |addr| match addr {
                0x9a_050c => SCRUB_OK,
                a if a == PROM_BASE + 0x1b8 => {
                    gp102_hdr_reads += 1;
                    if gp102_hdr_reads <= 3 {
                        Some(0x0001_0618) // bogus hdr_sz=24 shifting past token `'i'`
                    } else {
                        Some(prom_reader(&closed)(a))
                    }
                }
                _ => Some(prom_reader(&closed)(addr)),
            }),
            state(None, Some(Some(false)))
        );
        let mut gv100_hdr_reads = 0u32;
        assert_eq!(
            read_gv100_ecc_units(false, |addr| match addr {
                0x40_9660 => Some(0x3_f000),
                0x9a_050c => Some(0x1011),
                a if a == PROM_BASE + 0x1b8 => {
                    gv100_hdr_reads += 1;
                    if gv100_hdr_reads <= 3 {
                        Some(0x0001_0618)
                    } else {
                        Some(prom_reader(&closed)(a))
                    }
                }
                _ => Some(prom_reader(&closed)(addr)),
            }),
            None
        );
        // Reverse stateful MMIO reader: valid closed-gate initial scan followed by an invalid
        // non-PRI zero token count on re-parse must fail transiently (`None`) on GP102 and GV100.
        let mut gp102_bad_reparse = 0u32;
        assert_eq!(
            read_gp102_ecc_units(ON, |addr| match addr {
                0x9a_050c => SCRUB_OK,
                a if a == PROM_BASE + 0x1b8 => {
                    gp102_bad_reparse += 1;
                    if gp102_bad_reparse <= 3 {
                        Some(prom_reader(&closed)(a))
                    } else {
                        Some(0x0000_060c) // hdr_sz=12, tok_sz=6, tok_cnt=0 (invalid non-PRI)
                    }
                }
                _ => Some(prom_reader(&closed)(addr)),
            }),
            None
        );
        let mut gv100_bad_reparse = 0u32;
        assert_eq!(
            read_gv100_ecc_units(false, |addr| match addr {
                0x40_9660 => Some(0x3_f000),
                0x9a_050c => Some(0x1011),
                a if a == PROM_BASE + 0x1b8 => {
                    gv100_bad_reparse += 1;
                    if gv100_bad_reparse <= 3 {
                        Some(prom_reader(&closed)(a))
                    } else {
                        Some(0x0000_060c)
                    }
                }
                _ => Some(prom_reader(&closed)(addr)),
            }),
            None
        );
        // `read_prom_vbios_ecc_capable` also rejects a PRI-faulted or blank gate word (`None`)
        // so acquisition never caches a faulted read as a resolved closed gate.
        let mut pri_closed_gate = open;
        pri_closed_gate[0x440..0x444].copy_from_slice(&0xbad0_0000u32.to_le_bytes());
        assert_eq!(
            read_prom_vbios_ecc_capable(prom_reader(&pri_closed_gate)),
            None
        );
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&blank)), None);
        // PRI faults in `ecc_ctrl` return `None` without touching `rd32`.
        for bad_ctrl in [u32::MAX, 0xbad0_0000, 0xbadf_0100] {
            assert_eq!(
                read_gp102_ecc_units(bad_ctrl, |_| panic!()),
                None,
                "{bad_ctrl:#x}"
            );
        }
    }

    /// `0x20800133` as in stock `_nv057868rm`: the configured mode from `EEN`, the default from bit 3 of byte 0x25 of
    /// the `'i'` token that opened the ECC gate, NOT_SUPPORTED without a valid `EEN`, an open gate or a clean read.
    #[test]
    fn ecc_modes_come_from_een_and_the_vbios_default_bit() {
        use crate::gpu::gp100_inforom::Gp100InfoRom;
        const NONE: EccModes = Err(status::NOT_SUPPORTED);
        let [mut on, mut invalid] = [Gp100InfoRom::EMPTY; 2];
        (on.een_valid, on.een_on, invalid.een_on) = (true, Some(true), Some(true));
        let modes = |ir, prom: &[u8]| read_ecc_modes(ir, |a| Some(prom_reader(prom)(a)));
        let prom = |tokens: &[_], default: u8| {
            let mut prom = prom_with_tokens(6, tokens);
            prom[0x425] = default;
            prom
        };
        const OPEN: (u8, u8, u16, u32) = (b'i', 2, 0x60, 0x400);
        assert_eq!(modes(Some(&invalid), &prom(&[OPEN], 8)), NONE);
        assert_eq!(modes(None, &prom(&[OPEN], 8)), NONE);
        let closed = (b'i', 2, 0x60, 0x500); // the gate is open at 0x400 and closed at 0x500
        let (least, short) = ((b'i', 2, 0x44, 0x400), |v, size| (b'i', v, size, 0x500));
        for (tokens, want) in [
            (&[short(2, 0x43), least][..], Ok((true, Some(true)))),
            (&[closed, OPEN], Ok((true, Some(true)))),
            (&[OPEN, short(3, 0x60)], Ok((true, Some(true)))),
            (&[OPEN, closed], NONE),
            (&[OPEN, short(2, 0x25)], NONE),
            (&[(b'i', 2, 0x43, 0x400)], NONE),
            (&[(b'i', 1, 0x60, 0x400)], NONE),
            (&[], NONE),
        ] {
            assert_eq!(modes(Some(&on), &prom(tokens, 8)), want, "{tokens:x?}");
        }
        // A failed read, all ones or a PRI error word where one of the two bytes is, here 0x427 and 0x445.
        let mut good = prom(&[(b'i', 2, 0x60, 0x402)], 0);
        (good[0x427], good[0x445]) = (8, 1);
        assert_eq!(modes(Some(&on), &good), Ok((true, Some(true))));
        // Without the first, `EEN` and the gate are still known, but not the default.
        for (at, want) in [(0x424, Ok((true, None))), (0x444, NONE)] {
            for word in [u32::MAX, 0xbadf_1100] {
                let mut bad = good;
                bad[at..at + 4].copy_from_slice(&word.to_le_bytes());
                assert_eq!(modes(Some(&on), &bad), want, "{at:#x} {word:#x}");
            }
            let failing = |a| (a != PROM_BASE + at as u64).then(|| prom_reader(&good)(a));
            assert_eq!(read_ecc_modes(Some(&on), failing), want);
        }
    }

    /// PROM with a BIT header at 0x1b0 and `tok_sz`-byte token entries
    /// `(id, version, size, data pointer)`; byte 0x43 of the data at 0x400 is `0x01` and of
    /// the data at 0x500 is `0xfe`.
    fn prom_with_tokens(tok_sz: u8, tokens: &[(u8, u8, u16, u32)]) -> [u8; 0x600] {
        let mut prom = [0u8; 0x600];
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = tok_sz;
        prom[0x1ba] = tokens.len() as u8;
        let mut p = 0x1bc;
        for &(id, version, size, ptr) in tokens {
            let s = size.to_le_bytes();
            prom[p..p + 4].copy_from_slice(&[id, version, s[0], s[1]]);
            let ptr = ptr.to_le_bytes();
            let n = if tok_sz >= 8 { 4 } else { 2 };
            prom[p + 4..p + 4 + n].copy_from_slice(&ptr[..n]);
            p += usize::from(tok_sz);
        }
        prom[0x400 + 0x43] = 0x01;
        prom[0x500 + 0x43] = 0xfe;
        prom
    }

    /// 8-byte entries carry 32-bit pointers; an `'i'` token after other tokens is found;
    /// data that does not fit the 1 MiB PROM window is skipped.
    #[test]
    fn read_prom_vbios_ecc_capable_entry_layouts_and_bounds() {
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x500)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x400)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(true));
        let p = prom_with_tokens(
            6,
            &[
                (b'B', 2, 0x2c, 0x23e),
                (b'2', 1, 4, 0x300),
                (b'i', 2, 0x8b, 0x500),
            ],
        );
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x10_0000 - 0x43)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x10_0000 - 0x44)]);
        assert_eq!(
            read_prom_vbios_ecc_capable(|a| {
                if a == 0x30_0000 + 0x10_0000 - 4 {
                    0x0100_0000
                } else {
                    prom_reader(&p)(a)
                }
            }),
            Some(true)
        );
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x10_0000)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
    }

    /// `_nv037435rm` visits every token: +0x2c2 stays set once a v2 `'i'` token above 0x43
    /// bytes set it, +0x53c follows the last `'i'` token handled, version > 2 is skipped.
    #[test]
    fn read_prom_vbios_ecc_capable_follows_every_info_token() {
        let p = prom_with_tokens(6, &[(b'i', 2, 0x44, 0x400), (b'i', 2, 0x40, 0x400)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_tokens(6, &[(b'i', 2, 0x44, 0x400), (b'i', 1, 0x44, 0x400)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_tokens(6, &[(b'i', 2, 0x44, 0x500), (b'i', 2, 0x44, 0x400)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(true));
        let p = prom_with_tokens(6, &[(b'i', 2, 0x44, 0x400), (b'i', 3, 0x44, 0x500)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(true));
        let p = prom_with_tokens(6, &[(b'i', 2, 0x40, 0x400), (b'i', 3, 0x44, 0x500)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
    }

    /// P106-090 VBIOS `86.06.5B.00.0A` BIT `'P'` v2 slot `0x2c` Power Policy Table 3.x:
    /// header `30 27 36 14 14 00 14 00 0a 0f 02 ...` (`hs=0x27`, `es=0x36`, `n=0x14`,
    /// `tgpPolicyIdx=2`), entry 2 limits 60000 / 75000 / 75000 mW. Stock 580.196.07
    /// `nvidia-smi -q` reports Min 60.00 W, Default/Current/Max 75.00 W [O].
    #[test]
    fn read_prom_vbios_pwr_limits_reads_p106_tgp_policy_and_rejects_bad_tables() {
        fn put_u32(buf: &mut [u8], off: usize, value: u32) {
            buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
        let mut prom = [0u8; 0x1000];
        bit_header_at(&mut prom, 0x100, 12, 6, 2, true);
        // BIT 'P' v2, data size 0x9c, pointer 0x200: slot 0x2c -> table at 0x300.
        prom[0x10c..0x112].copy_from_slice(&[0x50, 2, 0x9c, 0x00, 0x00, 0x02]);
        prom[0x112..0x118].copy_from_slice(&[b'P', 2, 4, 0, 0x60, 0x02]);
        put_u32(&mut prom, 0x200 + 0x2c, 0x300);
        prom[0x300..0x30b].copy_from_slice(&[
            0x30, 0x27, 0x36, 0x14, 0x14, 0x00, 0x14, 0x00, 0x0a, 0x0f, 0x02,
        ]);
        let entry = 0x300 + 0x27 + 2 * 0x36;
        put_u32(&mut prom, entry + 2, 60_000);
        put_u32(&mut prom, entry + 6, 75_000);
        put_u32(&mut prom, entry + 10, 75_000);
        assert_eq!(
            read_prom_vbios_pwr_limits(prom_reader(&prom)),
            Some(PwrLimits {
                min_mw: 60_000,
                default_mw: 75_000,
                max_mw: 75_000,
            })
        );

        // Power Policy 2.x (`_nv000255rm` 0x20 arm): TGP index at header +0x09 and the same
        // entry fields. EVGA GTX 750 Ti 82.07.55.00.50 [E]: stock 0x2080a618 entry 2 is
        // 30000/52000/52000 mW and 0x2080a61f answers 52000.
        let mut prom2 = prom;
        prom2[0x300..0x304].copy_from_slice(&[0x20, 0x1f, 0x29, 0x03]);
        prom2[0x309] = 2;
        let e2 = 0x300 + 0x1f + 2 * 0x29;
        prom2[e2] = 0x11; // class 1
        put_u32(&mut prom2, e2 + 2, 30_000);
        put_u32(&mut prom2, e2 + 6, 52_000);
        put_u32(&mut prom2, e2 + 10, 60_000);
        assert_eq!(
            read_prom_vbios_pwr_limits(prom_reader(&prom2)),
            Some(PwrLimits {
                min_mw: 30_000,
                default_mw: 52_000,
                max_mw: 60_000,
            })
        );
        // 0xff leaves the index at +0x0e, here the empty entry 0; class 0 and 7 build no policy; class 10 rejects the table.
        for (idx, class) in [(0xff, 0x11), (2, 0x00), (2, 0x07), (2, 0x1a)] {
            let mut b = prom2;
            b[0x309] = idx;
            b[e2] = class;
            assert_eq!(read_prom_vbios_pwr_limits(prom_reader(&b)), None);
        }
        // A 2.x entry shorter than 22 bytes is not a policy entry.
        let mut short2 = prom2;
        short2[0x302] = 0x15;
        assert_eq!(read_prom_vbios_pwr_limits(prom_reader(&short2)), None);

        // Out-of-range tgpPolicyIdx, malformed bounds and absent slot fall back to None.
        let mut bad_idx = prom;
        bad_idx[0x30a] = 0x14;
        assert_eq!(read_prom_vbios_pwr_limits(prom_reader(&bad_idx)), None);
        let mut bad_bounds = prom;
        put_u32(&mut bad_bounds, entry + 6, 50_000);
        assert_eq!(read_prom_vbios_pwr_limits(prom_reader(&bad_bounds)), None);
        let mut no_slot = prom;
        put_u32(&mut no_slot, 0x200 + 0x2c, 0);
        assert_eq!(read_prom_vbios_pwr_limits(prom_reader(&no_slot)), None);
        let mut short = prom;
        short[0x10e] = 0x2c;
        assert_eq!(read_prom_vbios_pwr_limits(prom_reader(&short)), None);
    }

    /// Laptop boards without a TGP policy (index 0xff). The headers and entries are the bytes
    /// of the VBIOS images, and the limits are the entries that stock 580.178.04 `0x2080a618`
    /// returns for them offline [E]. GTX 850M `82.07.47.00.05` also prints 7.98 / 32.20 /
    /// 100.00 W under stock `nvidia-smi -q` [O].
    #[test]
    fn read_prom_vbios_pwr_policy_follows_nvml_past_a_missing_tgp_index() {
        const GTX_850M: (&[u8], u8, u32) = (
            &[
                0x20, 0x1f, 0x29, 0x09, 0x21, 0x00, 0x03, 0x0a, 0x06, 0xff, 0xff, 0xf4, 0x01, 0xff,
                0x00,
            ],
            0xc6,
            0,
        );
        const GTX_960M: (&[u8], u8, u32) = (
            &[
                0x30, 0x1e, 0x2e, 0x0f, 0x64, 0x00, 0x64, 0x00, 0x0a, 0x06, 0xff, 0xff, 0xff, 0x02,
            ],
            0x02,
            2,
        );
        const GTX_1050_TI_MAX_Q: (&[u8], u8, u32) = (
            &[
                0x30, 0x27, 0x36, 0x14, 0x14, 0x00, 0x14, 0x00, 0x0a, 0x0f, 0xff, 0xff, 0xff, 0x00,
            ],
            0x0a,
            0,
        );
        // Builds one table with one filled entry. `at` sets header bytes after the image bytes.
        let read = |(head, class, idx): (&[u8], u8, u32), lim: [u32; 3], at: &[(usize, u8)]| {
            let mut prom = [0u8; 0x1000];
            bit_header_at(&mut prom, 0x100, 12, 6, 2, true);
            prom[0x10c..0x112].copy_from_slice(&[b'P', 2, 0x9c, 0x00, 0x00, 0x02]);
            prom[0x112..0x118].copy_from_slice(&[b'P', 2, 4, 0, 0x60, 0x02]);
            prom[0x22c..0x230].copy_from_slice(&0x300u32.to_le_bytes());
            prom[0x300..0x300 + head.len()].copy_from_slice(head);
            if head[1] >= 0x27 {
                prom[0x326] = 0xff;
            }
            for &(off, value) in at {
                prom[0x300 + off] = value;
            }
            let entry = 0x300 + usize::from(prom[0x301]) + idx as usize * usize::from(prom[0x302]);
            prom[entry] = class;
            for (i, mw) in lim.iter().enumerate() {
                prom[entry + 2 + 4 * i..entry + 6 + 4 * i].copy_from_slice(&mw.to_le_bytes());
            }
            let policy = read_prom_vbios_pwr_policy(prom_reader(&prom));
            // Without a TGP policy the TGP-only reader gives nothing.
            assert_eq!(read_prom_vbios_pwr_limits(prom_reader(&prom)), None);
            policy.map(|p| {
                assert!(!p.tgp);
                [p.limits.min_mw, p.limits.default_mw, p.limits.max_mw]
            })
        };
        let gm107 = [7_980, 32_200, 100_000];
        let gm107_3x = [1, 200_000, 200_000];
        let gp107 = [1, 5_001_000, 5_001_000];
        assert_eq!(read(GTX_850M, gm107, &[]), Some(gm107));
        assert_eq!(read(GTX_960M, gm107_3x, &[]), Some(gm107_3x));
        assert_eq!(read(GTX_1050_TI_MAX_Q, gp107, &[]), Some(gp107));

        // Bit 4 of the entry is another unit: NVML gives an error (GTX 1050 86.07.3C.00.D4).
        let other_unit = (GTX_1050_TI_MAX_Q.0, 0x1a, 0);
        assert_eq!(read(other_unit, [1_000, 30_600, 30_600], &[]), None);
        // Every index 0xff, and a next index past the table: no limits.
        for idx in [0xff, 0x14] {
            assert_eq!(read(GTX_850M, gm107, &[(0x0e, idx)]), None);
            assert_eq!(read(GTX_1050_TI_MAX_Q, gp107, &[(0x0d, idx)]), None);
        }
        // A 2.x header below 0x1f bytes has no index at +0x0e.
        assert_eq!(read(GTX_850M, gm107, &[(1, 0x1e)]), None);
        // The index at +0x26 comes before +0x0d and decides alone, but only in a header that
        // holds it.
        let (head, class, _) = GTX_1050_TI_MAX_Q;
        let third = (head, class, 3);
        assert_eq!(read(third, gp107, &[(0x26, 3)]), Some(gp107));
        assert_eq!(read(GTX_1050_TI_MAX_Q, gp107, &[(0x26, 3)]), None);
        assert_eq!(read(GTX_1050_TI_MAX_Q, gp107, &[(1, 0x26)]), Some(gp107));
    }

    /// Three VBIOS images that give no limit under stock 580.178.04: `0x2080a618`
    /// answers OK with 0xff in each index [E]. A failed or unclear read is not "no limit".
    #[test]
    fn a_vbios_without_a_power_limit_is_not_a_failed_read() {
        // GTX 1080 86.04.17.00.F8 (no index), Fermi 70.26.23.00.01 (version 0x10).
        const NO_INDEX: &[u8] = &[
            0x30, 0x25, 0x2e, 0x14, 0x14, 0x00, 0x14, 0x00, 0x0a, 0x0f, 0xff, 0xff, 0xff, 0xff,
        ];
        const VERSION_10: &[u8] = &[0x10, 0x1d, 0x06];
        let image = |size: u8, ptr: u32, head: &[u8]| {
            let mut prom = [0u8; 0x600];
            bit_header_at(&mut prom, 0x100, 12, 6, 1, true);
            prom[0x10c..0x112].copy_from_slice(&[b'P', 2, size, 0x00, 0x00, 0x02]);
            prom[0x22c..0x230].copy_from_slice(&ptr.to_le_bytes());
            prom[0x300..0x300 + head.len()].copy_from_slice(head);
            prom
        };
        let read = |prom: &[u8]| try_read_prom_vbios_no_pwr_limit(try_prom_reader(prom));
        let no_index = image(0x9c, 0x300, NO_INDEX);
        assert_eq!(read(&no_index), Some(true));
        assert_eq!(read(&image(0x9c, 0x300, VERSION_10)), Some(true));
        // No table: Fermi 70.26.43.00.00 has a zero pointer; a short token has none.
        assert_eq!(read(&image(0x9c, 0, NO_INDEX)), Some(true));
        assert_eq!(read(&image(0x2c, 0x300, NO_INDEX)), Some(true));
        // A later full-size token that is refused (null pointer) may have held the table.
        for mut refused in [
            image(0x2c, 0x300, NO_INDEX),
            image(0x9c, 0, NO_INDEX),
            image(0x9c, 0x300, VERSION_10),
            no_index,
        ] {
            bit_header_at(&mut refused, 0x100, 12, 6, 2, true);
            refused[0x112..0x118].copy_from_slice(&[b'P', 2, 0x9c, 0x00, 0x00, 0x00]);
            assert_eq!(read(&refused), None);
        }
        // A table whose last entry ends at the end of the PROM window, and one that leaves it.
        let table = 0x25 + 0x14 * 0x2e;
        for (start, answer) in [(PROM_BYTES - table, Some(true)), (PROM_BYTES - 0x26, None)] {
            let mut prom = image(0x9c, start, &[]).to_vec();
            prom.resize(PROM_BYTES as usize, 0);
            let start = start as usize;
            prom[start..start + NO_INDEX.len()].copy_from_slice(NO_INDEX);
            assert_eq!(read(&prom), answer);
        }

        // An index, also one whose entry is not usable, is not "no limit".
        for off in [0x30a, 0x30d] {
            let mut prom = no_index;
            prom[off] = 2;
            assert_eq!(read(&prom), Some(false));
            assert_eq!(read_prom_vbios_pwr_policy(prom_reader(&prom)), None);
        }
        // Not known: no BIT header, a pointer outside the PROM, a version 0x40 table, a header
        // that stock refuses.
        assert_eq!(read(&[0; 0x600]), None);
        assert_eq!(read(&image(0x9c, u32::MAX, NO_INDEX)), None);
        for (off, value) in [(0x300, 0x40), (0x301, 0x1d)] {
            let mut prom = no_index;
            prom[off] = value;
            assert_eq!(read(&prom), None);
        }
        // Each read that fails makes the answer unknown, and so does a device that goes away
        // (all ones) after any read.
        for gone in [None, Some(u32::MAX)] {
            for from in 0.. {
                let (mut count, mut good) = (0, prom_reader(&no_index));
                let answer = try_read_prom_vbios_no_pwr_limit(|addr| {
                    count += 1;
                    if count > from {
                        gone
                    } else {
                        Some(good(addr))
                    }
                });
                if count <= from {
                    assert_eq!(answer, Some(true));
                    break;
                }
                assert_eq!(answer, None, "{gone:?} from read {from}");
            }
        }
    }

    #[test]
    fn gpu_oem_board_info_from_inforom_populates_live_obd_and_rejects_absent() {
        let mut params = [0xa5u8; 136];
        // Short buffer returns INVALID_PARAM_STRUCT.
        assert_eq!(
            gpu_oem_board_info_from_inforom(None, &mut params[..135]),
            status::INVALID_PARAM_STRUCT
        );
        // No InfoROM / no OBD returns NOT_SUPPORTED and zeroes params.
        assert_eq!(
            gpu_oem_board_info_from_inforom(None, &mut params),
            status::NOT_SUPPORTED
        );
        assert!(params.iter().all(|&b| b == 0));

        let mut ir = crate::gpu::inforom_spi::LiveInfoRom::empty();
        ir.valid = true;
        assert_eq!(
            gpu_oem_board_info_from_inforom(Some(&ir), &mut params),
            status::NOT_SUPPORTED
        );

        let mut obd = crate::gpu::vbios_devinit::InfoRomObd {
            header: crate::gpu::vbios_devinit::InfoRomObjectHeader {
                object_type: *b"OBD",
                version: 1,
                subversion: 1,
                size: 128,
                checksum: 0,
            },
            build_date: 0x2018_0615,
            marketing_name: [0; 24],
            serial_number: [0; 16],
            part_number: [0; 20],
        };
        obd.marketing_name[..10].copy_from_slice(b"Tesla V100");
        obd.serial_number[..13].copy_from_slice(b"0322718017841");
        obd.part_number[..15].copy_from_slice(b"699-2G503-0201-");
        ir.obd = Some(obd);

        assert_eq!(
            gpu_oem_board_info_from_inforom(Some(&ir), &mut params),
            status::OK
        );
        assert_eq!(
            u32::from_le_bytes([params[0], params[1], params[2], params[3]]),
            0x2018_0615
        );
        assert_eq!(&params[0x04..0x0e], b"Tesla V100");
        assert_eq!(&params[0x1c..0x29], b"0322718017841");
        assert_eq!(&params[0x44..0x53], b"699-2G503-0201-");
    }

    #[test]
    fn thermal_system_execute_v2_reports_gpu_internal_controller_and_indices() {
        let mut p = [0u8; 1432];
        put(&mut p, 0, 1);
        put(&mut p, 8, 0x2c);
        // Query sequence matching stock _nv059402rm / _nv058657rm for nvmlDeviceGetThermalSettings(ALL).
        let ops: [(u32, u32); 10] = [
            (0x100, 0),  // target count -> 1
            (0x300, 0),  // provider count -> 1
            (0x500, 0),  // sensor count -> 1
            (0x510, 0),  // sensor 0 provider index -> 0
            (0x520, 0),  // sensor 0 target index -> 0
            (0x301, 0),  // provider 0 type -> 1 (GPU_INTERNAL)
            (0x101, 0),  // target 0 type -> 1 (TARGET_GPU)
            (0x540, 0),  // sensor 0 range -> 0..127
            (0x1500, 0), // sensor 0 temp -> 42
            (0x301, 1),  // no provider 1 -> an error (never temp)
        ];
        put(&mut p, 20, ops.len() as u32);
        for (i, &(op, arg)) in ops.iter().enumerate() {
            let base = 24 + 44 * i;
            put(&mut p, base + 8, op);
            put(&mut p, base + 12, arg);
            put(&mut p, base + 16, 0xdead_beef);
        }
        assert_eq!(thermal_system_execute_v2(42, &mut p), status::OK);
        assert_eq!(get(&p, 16), 2); // 0x100 and 0x300, which stock does not cache
        assert_eq!(get(&p, 24 + 12), 1); // 0x100 count
        assert_eq!(get(&p, 24 + 44 + 12), 1); // 0x300 count
        assert_eq!(get(&p, 24 + 44 * 2 + 12), 1); // 0x500 count
        assert_eq!(get(&p, 24 + 44 * 3 + 16), 0); // 0x510(0) provider idx = 0
        assert_eq!(get(&p, 24 + 44 * 4 + 16), 0); // 0x520(0) target idx = 0
        assert_eq!(get(&p, 24 + 44 * 5 + 16), 1); // 0x301(0) GPU_INTERNAL = 1
        assert_eq!(get(&p, 24 + 44 * 6 + 16), 1); // 0x101(0) TARGET_GPU = 1
        assert_eq!(get(&p, 24 + 44 * 7 + 16), 0); // 0x540(0) min = 0
        assert_eq!(get(&p, 24 + 44 * 7 + 20), 127); // 0x540(0) max = 127
        assert_eq!(get(&p, 24 + 44 * 8 + 16), 42); // 0x1500(0) temp = 42
        assert_eq!(get(&p, 24 + 44 * 9), status::GENERIC.0); // 0x301(1)
        assert_eq!(get(&p, 24 + 44 * 9 + 4), 1);
        assert_eq!(get(&p, 24 + 44 * 9 + 16), 0xdead_beef);

        // Provider/target type stay 1 even when live temperature is absent (0), while 0x1500 fails.
        let mut p0 = [0u8; 1432];
        put(&mut p0, 0, 1);
        put(&mut p0, 8, 0x2c);
        put(&mut p0, 20, 3);
        put(&mut p0, 24 + 8, 0x301);
        put(&mut p0, 24 + 44 + 8, 0x101);
        put(&mut p0, 24 + 88 + 8, 0x1500);
        assert_eq!(thermal_system_execute_v2(0, &mut p0), status::OK);
        assert_eq!(get(&p0, 16), 0);
        assert_eq!(get(&p0, 24 + 16), 1);
        assert_eq!(get(&p0, 24 + 44 + 16), 1);
        assert_eq!(get(&p0, 24 + 88 + 4), 1);
        assert_eq!(get(&p0, 24 + 88), status::NOT_SUPPORTED.0);
    }

    /// Stock's order (`_nv058657rm`, then `_nv058656rm`): the cached answers, then the rest up to the first error, or
    /// all of it with bit 0 of the flags.
    #[test]
    fn thermal_system_execute_v2_stops_at_an_error_like_stock() {
        const ERROR: u32 = status::GENERIC.0;
        let run = |flags: u32, initial_count: u32, ops: &[(u32, u32)]| {
            let mut p = [0u8; 1432];
            for (at, value) in [
                (0, 1),
                (8, 0x2c),
                (12, flags),
                (16, initial_count),
                (20, ops.len() as u32),
            ] {
                put(&mut p, at, value);
            }
            for (i, &(op, arg)) in ops.iter().enumerate() {
                for (at, value) in [(0, 0xdead), (4, 1), (8, op), (12, arg)] {
                    put(&mut p, 24 + 44 * i + at, value);
                }
            }
            assert_eq!(thermal_system_execute_v2(42, &mut p), status::OK);
            let row = |i: usize| (get(&p, 24 + 44 * i), get(&p, 24 + 44 * i + 4));
            (
                (0..ops.len()).map(row).collect::<std::vec::Vec<_>>(),
                get(&p, 16),
            )
        };
        // `0xdead` with 0 is an instruction that was left alone.
        for (flags, ops, rows, count) in [
            (0, [(0x301, 1), (0x300, 0)], [(ERROR, 1), (0xdead, 0)], 0),
            (1, [(0x301, 1), (0x300, 0)], [(ERROR, 1), (0, 1)], 1),
            (0, [(0x300, 0), (0x301, 1)], [(0, 1), (ERROR, 1)], 1),
            (0, [(0x301, 1), (0x301, 0)], [(ERROR, 1), (0, 1)], 0), // the second one is cached
            (0, [(0x301, 0), (0x1500, 0)], [(0, 1), (0, 1)], 7), // both are: the caller's count goes on
            (
                0,
                [(0x7777, 0), (0x100, 0)],
                [(status::INVALID_ARGUMENT.0, 1), (0xdead, 0)],
                0,
            ),
            (
                1,
                [(0x7777, 0), (0x100, 0)],
                [(status::INVALID_ARGUMENT.0, 1), (0, 1)],
                1,
            ),
        ] {
            assert_eq!(
                run(flags, 5, &ops),
                (rows.to_vec(), count),
                "{flags} {ops:x?}"
            );
        }
        assert_eq!(run(0, u32::MAX, &[(0x500, 0)]), (std::vec![(0, 1)], 0));
        // Bit 1 alone does not allow execution past an error. The warm range was answered first.
        assert_eq!(
            run(2, 5, &[(0x301, 1), (0x540, 0), (0x100, 0)]),
            (std::vec![(ERROR, 1), (0, 1), (0xdead, 0)], 0)
        );
        for op in [0x101, 0x301, 0x510, 0x520, 0x540, 0x1500] {
            assert_eq!(run(0, 5, &[(op, 1)]), (std::vec![(ERROR, 1)], 0), "{op:#x}");
        }
    }

    #[test]
    fn telemetry_parsers_extract_live_gsp_rm_fields() {
        // 0x2080_0513 thermal execute v2
        let mut therm = [0u8; 1432];
        put(&mut therm, 0, 1);
        put(&mut therm, 8, 0x2c);
        put(&mut therm, 20, 1);
        put(&mut therm, 24 + 8, 0x1500);
        put(&mut therm, 24 + 12, 0);
        assert_eq!(thermal_system_execute_v2(50, &mut therm), status::OK);
        assert_eq!(parse_thermal_system_execute_v2_temp_c(&therm), Some(50));

        // 0x101 (GET_INFO_TARGET_TYPE) and 0x301 (GET_INFO_PROVIDER_TYPE) must not be treated as temps.
        for (op, arg, val) in [(0x101u32, 1u32, 2u32), (0x301u32, 1u32, 4u32)] {
            let mut q = [0u8; 1432];
            put(&mut q, 0, 1);
            put(&mut q, 8, 0x2c);
            put(&mut q, 20, 1);
            put(&mut q, 24, 0);
            put(&mut q, 24 + 4, 1);
            put(&mut q, 24 + 8, op);
            put(&mut q, 24 + 12, arg);
            put(&mut q, 24 + 16, val);
            assert_eq!(parse_thermal_system_execute_v2_temp_c(&q), None);
        }

        // 0x2080_8546 thermal slowdown (0x0d = 97 C) and shutdown (0x16 = 100 C)
        let mut ev = [0u8; 24];
        ev[0] = 0x0d;
        put(&mut ev, 4, 97u32 << 8);
        assert_eq!(parse_thermal_event_temp_c(&ev), Some((0x0d, 97)));
        ev[0] = 0x16;
        put(&mut ev, 4, 100u32 << 8);
        assert_eq!(parse_thermal_event_temp_c(&ev), Some((0x16, 100)));
        // R610 NVML asks event 0x15 for the shutdown threshold.
        ev[0] = 0x15;
        put(&mut ev, 4, 94u32 << 8);
        assert_eq!(parse_thermal_event_temp_c(&ev), Some((0x15, 94)));
        let mut filled = [0xffu8; 24];
        assert!(fill_thermal_event_temp_reply(&mut filled, 0x15, 94));
        assert_eq!(parse_thermal_event_temp_c(&filled), Some((0x15, 94)));
        assert_eq!(get(&filled, 0x0c), 1);
        assert_eq!(get(&filled, 0x10), 1);
        assert_eq!(filled[0x14], 0x7);
        assert!(!fill_thermal_event_temp_reply(&mut filled, 0x15, 0));

        // 0x2080_8546 on a Tesla P100 (GP100): fallback constants and captured registers
        let mut gp100_ev = [0u8; 24];
        gp100_ev[0] = 0x16;
        assert_eq!(thermal_event_temp_gp100(None, &mut gp100_ev), status::OK);
        assert_eq!(parse_thermal_event_temp_c(&gp100_ev), Some((0x16, 85)));
        assert_eq!(get(&gp100_ev, 0x0c), 1);
        assert_eq!(get(&gp100_ev, 0x10), 1);
        assert_eq!(gp100_ev[0x14], 0x7);
        let mut gp100_ev = [0u8; 24];
        gp100_ev[0] = 0x0d;
        assert_eq!(thermal_event_temp_gp100(None, &mut gp100_ev), status::OK);
        assert_eq!(parse_thermal_event_temp_c(&gp100_ev), Some((0x0d, 82)));
        assert_eq!(get(&gp100_ev, 0x0c), 0x80);
        assert_eq!(get(&gp100_ev, 0x10), 0x100);
        // Recorded P100 shutdown 0x5500 (85 C) and +20 C SW offset (0x1400); the slowdown
        // word 0x0200_5300 (83 C, slow_idx 2 -> factor_a 0x80, flags 0) distinguishes live
        // decoding from the 82 C fallback.
        let gp100_regs = ThermalEventRegs {
            shutdown_20054: 0x0000_5500,
            offset_204a0: 0x0000_1400,
            offset_206f8: 0,
            evt_ext_overt_2070c: 0,
            evt_thermal0_20714: 0,
            evt_thermal1_20718: 0x0200_5300,
        };
        let mut gp100_ev = [0u8; 24];
        gp100_ev[0] = 0x16;
        gp100_ev[8] = 1;
        assert_eq!(
            thermal_event_temp_gp100(Some(&gp100_regs), &mut gp100_ev),
            status::OK
        );
        assert_eq!(parse_thermal_event_temp_c(&gp100_ev), Some((0x16, 105)));
        assert_eq!(gp100_ev[0x14], 1);
        let mut gp100_ev = [0u8; 24];
        gp100_ev[0] = 0x0d;
        assert_eq!(
            thermal_event_temp_gp100(Some(&gp100_regs), &mut gp100_ev),
            status::OK
        );
        assert_eq!(parse_thermal_event_temp_c(&gp100_ev), Some((0x0d, 83)));
        assert_eq!(get(&gp100_ev, 0x0c), 0x80);
        assert_eq!(get(&gp100_ev, 0x10), 0x100);
        assert_eq!(gp100_ev[0x14], 0);
        gp100_ev[0] = 0x0a;
        assert_eq!(
            thermal_event_temp_gp100(Some(&gp100_regs), &mut gp100_ev),
            status::NOT_SUPPORTED
        );
        assert_eq!(
            thermal_event_temp_gp100(None, &mut gp100_ev),
            status::NOT_SUPPORTED
        );
        assert_eq!(
            thermal_event_temp_gp100(None, &mut [0u8; 23]),
            status::INVALID_PARAM_STRUCT
        );

        // 0x2080_a613 power monitor (10.05 W = 10050 mW)
        let mut pwr = [0u8; 64];
        put(&mut pwr, 0x008, 10_050);
        assert_eq!(parse_pmgr_pwr_monitor_mw(&pwr), Some(10_050));

        // 0x2080_a61f power policy limit (35.00 W = 35000 mW)
        let mut lim = [0u8; 8];
        put(&mut lim, 4, 35_000);
        assert_eq!(parse_pmgr_pwr_limit_mw(&lim), Some(35_000));

        // 0x2080_9004 clock info v2 (GPC 1057 MHz, MCLK 5500 MHz)
        let mut clk = [0u8; 8 + 2 * 48];
        put(&mut clk, 4, 2);
        put(&mut clk, 8 + 4, 0x0000_0001);
        put(&mut clk, 8 + 8, 1_057_000);
        put(&mut clk, 8 + 48 + 4, 0x0000_0010);
        put(&mut clk, 8 + 48 + 8, 5_500_000);
        assert_eq!(
            parse_clk_info_v2_khz(&clk),
            (Some(1_057_000), Some(5_500_000))
        );

        // 0x2080_a097 utilization v2 (GPU 42%, MEM 17%)
        let mut util = [0u8; 1168];
        put(&mut util, 0, 2);
        put(&mut util, 4, 0x1);
        put(&mut util, 8, 42);
        put(&mut util, 20, 0x10);
        put(&mut util, 24, 17);
        put(&mut util, 0x48c, 1);
        assert_eq!(parse_perf_util_v2_pct(&util), (Some(42), Some(17)));

        // GSP-RM 580.178.04 (e.g. AD106M) and GP100 stock populate samplingPeriodUs (+0x488) with bValid=0.
        put(&mut util, 0x48c, 0);
        put(&mut util, 0x488, 200_000);
        assert_eq!(parse_perf_util_v2_pct(&util), (Some(42), Some(17)));

        // Invalid / short buffers return None.
        assert_eq!(parse_thermal_system_execute_v2_temp_c(&[0u8; 16]), None);
        assert_eq!(parse_thermal_event_temp_c(&[0u8; 8]), None);
        assert_eq!(parse_pmgr_pwr_monitor_mw(&[0u8; 8]), None);
        assert_eq!(parse_pmgr_pwr_limit_mw(&[0u8; 4]), None);
        assert_eq!(parse_clk_info_v2_khz(&[0u8; 4]), (None, None));
        assert_eq!(parse_perf_util_v2_pct(&[0u8; 32]), (None, None));
    }

    #[test]
    fn gv11b_power_limits_enforce_xavier_envelope() {
        let gv11b = pwr_limits_for_arch([0x150, 0xb, 0xa2]);
        assert_eq!(gv11b, GV11B_PWR_LIMITS);
        assert_eq!(pwr_limits_for_arch([0x140, 0, 0xa1]), GV100_PWR_LIMITS);
        // Quadro RTX 6000 (TU102GL 10de:1e30): stock 580.178.04 reports min 100 W,
        // default/max 260 W [T]; a different Turing board keeps the generic fallback.
        assert_eq!(
            pwr_limits_for_board([0x160, 2, 0xa1], 0x1e30_10de),
            TU102_QUADRO_RTX_6000_PWR_LIMITS
        );
        assert_eq!(
            TU102_QUADRO_RTX_6000_PWR_LIMITS,
            PwrLimits {
                min_mw: 100_000,
                default_mw: 260_000,
                max_mw: 260_000,
            }
        );
        assert_eq!(
            pwr_limits_for_board([0x160, 2, 0xa1], 0x1e04_10de),
            GV100_PWR_LIMITS
        );

        let mut info = [0u8; 8620];
        assert_eq!(
            pmgr_pwr_policy_info_for_limits(gv11b, &mut info),
            status::OK
        );
        assert_eq!(get(&info, 0x03f0), 10_000);
        assert_eq!(get(&info, 0x03f4), 15_000);
        assert_eq!(get(&info, 0x03f8), 30_000);

        let mut slot = gv11b.default_mw;
        let mut req = [0u8; 12];
        put(&mut req, 4, 25_000);
        assert_eq!(
            pmgr_pwr_policy_limit_arb_input_set_for_limits(gv11b, &mut slot, &mut req),
            status::OK
        );
        assert_eq!(slot, 25_000);

        put(&mut req, 4, 5_000);
        assert_eq!(
            pmgr_pwr_policy_limit_arb_input_set_for_limits(gv11b, &mut slot, &mut req),
            status::INVALID_ARGUMENT
        );
        put(&mut req, 4, 40_000);
        assert_eq!(
            pmgr_pwr_policy_limit_arb_input_set_for_limits(gv11b, &mut slot, &mut req),
            status::INVALID_ARGUMENT
        );
        assert_eq!(slot, 25_000);

        put(&mut req, 4, 0xffff_ffff);
        assert_eq!(
            pmgr_pwr_policy_limit_arb_input_set_for_limits(gv11b, &mut slot, &mut req),
            status::OK
        );
        assert_eq!(slot, 15_000);
    }

    #[test]
    fn gv11b_power_limits_follow_dvfs_envelope() {
        use crate::gpu::gv11b_dvfs::{
            build_gv11b_hwmon_sample, max_gpcclk_for_power_mw, GV11B_GPCCLK_OPP_KHZ,
        };
        let l = GV11B_PWR_LIMITS;
        assert!(l.min_mw <= l.default_mw && l.default_mw <= l.max_mw);
        // The hwmon power cap and the RM policy envelope must agree at both ends.
        for mw in [l.min_mw, l.default_mw, l.max_mw] {
            let cap_uw = build_gv11b_hwmon_sample(None, None, None, mw).power_cap_uw;
            assert_eq!(cap_uw, u64::from(mw) * 1000);
            assert!(GV11B_GPCCLK_OPP_KHZ.contains(&max_gpcclk_for_power_mw(mw)));
        }
        // Only arch 0x150 / impl 0xb is GV11B; GV100 (0x140) and other impls are not.
        assert!(is_gv11b_arch([0x150, 0xb, 0]));
        assert!(!is_gv11b_arch([0x150, 0x0, 0]));
        assert!(!is_gv11b_arch([0x140, 0xb, 0]));
    }

    #[test]
    fn read_prom_vbios_p0_clocks_parses_pascal_p40_1080ti_and_volta_v100() {
        // Build a synthetic PCI ROM with a 0x1000-byte x86 image 0 + 0x0800-byte UEFI image 1
        // so BIT pointers > 0x1000 exercise the expansion-ROM delta shift (`_nv060069rm`).
        let build_rom = |clocks_hal: u8,
                         p0_gpc_nom: u16,
                         p0_gpc_max: u16,
                         p0_mclk: u16,
                         vp_base_gpc: Option<u16>,
                         vp_cuda_gpc: Option<u16>|
         -> [u8; 0x3000] {
            let mut rom = [0u8; 0x3000];
            // Image 0 at 0x0000: len = 0x1000 (8 * 512), code_type = 0x00, ind = 0x00
            rom[0] = 0x55;
            rom[1] = 0xaa;
            rom[0x18..0x1a].copy_from_slice(&0x0040u16.to_le_bytes());
            rom[0x40..0x44].copy_from_slice(b"PCIR");
            rom[0x50..0x52].copy_from_slice(&8u16.to_le_bytes());
            rom[0x54] = 0x00;
            rom[0x55] = 0x00;
            // Image 1 at 0x1000: len = 0x0800 (4 * 512), code_type = 0x03 (UEFI), ind = 0x80
            rom[0x1000] = 0x55;
            rom[0x1001] = 0xaa;
            rom[0x1018..0x101a].copy_from_slice(&0x0040u16.to_le_bytes());
            rom[0x1040..0x1044].copy_from_slice(b"PCIR");
            rom[0x1050..0x1052].copy_from_slice(&4u16.to_le_bytes());
            rom[0x1054] = 0x03;
            rom[0x1055] = 0x80;

            // BIT header at 0x100 with usable C/P followed by undersized duplicates
            rom[0x100..0x106].copy_from_slice(b"\xff\xb8BIT\x00");
            rom[0x108] = 12; // hdr_sz
            rom[0x109] = 6; // tok_sz
            rom[0x10a] = 4; // tok_cnt
            let cksum = rom[0x100..0x10b]
                .iter()
                .fold(0u8, |acc, &b| acc.wrapping_add(b));
            rom[0x10b] = 0u8.wrapping_sub(cksum);
            // Token 0: 'C' v2, size 12, dptr 0x200
            rom[0x10c] = 0x43;
            rom[0x10d] = 2;
            rom[0x10e..0x110].copy_from_slice(&12u16.to_le_bytes());
            rom[0x110..0x112].copy_from_slice(&0x0200u16.to_le_bytes());
            // Token 1: 'P' v2, size 0x40, dptr 0x220
            rom[0x112] = 0x50;
            rom[0x113] = 2;
            rom[0x114..0x116].copy_from_slice(&0x0040u16.to_le_bytes());
            rom[0x116..0x118].copy_from_slice(&0x0220u16.to_le_bytes());

            rom[0x118..0x124].copy_from_slice(&[b'C', 2, 11, 0, 0x60, 2, b'P', 2, 3, 0, 0x60, 2]);
            // BIT 'C'[2] clocks_table_ptr = 0x0400 (inside image 0, unshifted)
            rom[0x208..0x20c].copy_from_slice(&0x0400u32.to_le_bytes());
            rom[0x400] = 0x10; // ver
            rom[0x401] = 7; // hsz
            rom[0x402] = 9; // esz
            rom[0x403] = 10; // ecnt
            rom[0x404] = clocks_hal;

            // BIT 'P'[+0x00] perf_table_ptr = 0x1200 (raw > 0x1000 -> actual 0x1200 + 0x0800 = 0x1a00)
            rom[0x220..0x224].copy_from_slice(&0x1200u32.to_le_bytes());
            let p5 = 0x1a00usize;
            rom[p5] = 0x50; // ver 5.0
            rom[p5 + 1] = 10; // hsz
            rom[p5 + 2] = 3; // bsz
            rom[p5 + 3] = 2; // bcnt (entry 0 = 0xff skipped, entry 1 = 0x0f P0)
            rom[p5 + 4] = 6; // csz
            rom[p5 + 5] = 10; // ccnt
            let stride = 3 + 6 * 10;
            rom[p5 + 10] = 0xff; // skipped entry
            let p0 = p5 + 10 + stride;
            rom[p0] = 0x0f; // P0
            let mclk_idx: usize = if clocks_hal <= 1 { 3 } else { 2 };
            // clk[0] = GPC
            let gpc_off = p0 + 3;
            rom[gpc_off..gpc_off + 2].copy_from_slice(&p0_gpc_nom.to_le_bytes());
            let gpc_d1 = (u32::from(p0_gpc_max) << 14) | u32::from(p0_gpc_nom);
            rom[gpc_off + 2..gpc_off + 6].copy_from_slice(&gpc_d1.to_le_bytes());
            // clk[mclk_idx] = MCLK
            let mclk_off = p0 + 3 + mclk_idx * 6;
            rom[mclk_off..mclk_off + 2].copy_from_slice(&p0_mclk.to_le_bytes());
            let mclk_d1 = (u32::from(p0_mclk) << 14) | u32::from(p0_mclk);
            rom[mclk_off + 2..mclk_off + 6].copy_from_slice(&mclk_d1.to_le_bytes());

            // Optional VPSTATE 2.0 at raw 0x1400 -> actual 0x1c00
            if let (Some(base), Some(cuda)) = (vp_base_gpc, vp_cuda_gpc) {
                rom[0x220 + 0x38..0x220 + 0x3c].copy_from_slice(&0x1400u32.to_le_bytes());
                let vp = 0x1c00usize;
                rom[vp] = 0x20; // ver 2.0
                rom[vp + 1] = 18; // hsz
                rom[vp + 2] = 1; // bsz
                rom[vp + 3] = 2; // entry count
                rom[vp + 4] = 4; // csz
                rom[vp + 5] = 10; // clocks per entry
                rom[vp + 6] = 0; // RATED_TDP -> vp[0]
                rom[vp + 7] = 1; // TURBO_BOOST -> vp[1]
                rom[vp + 8] = 0; // BOOST -> vp[0]
                rom[vp + 11] = 1; // CUDA_MAX -> vp[1]
                let vstride = 1 + 4 * 10;
                rom[vp + 18] = 15;
                rom[vp + 18 + 1..vp + 18 + 5].copy_from_slice(&u32::from(base).to_le_bytes());
                rom[vp + 18 + vstride] = 15;
                rom[vp + 18 + vstride + 1..vp + 18 + vstride + 5]
                    .copy_from_slice(&u32::from(cuda).to_le_bytes());
            }
            rom
        };

        let read_rom = |rom: &[u8]| {
            read_prom_vbios_p0_clocks(|addr| {
                let off = (addr - PROM_BASE) as usize;
                if off + 4 <= rom.len() {
                    u32::from_le_bytes(rom[off..off + 4].try_into().unwrap())
                } else {
                    0xffff_ffff
                }
            })
        };

        // 1. Tesla P40 (GP102, clocksHAL=1 -> GPC2CLK/2, MCLK at clk[3]): 3062/2=1531 MHz, 3615 MHz MCLK.
        let p40 = build_rom(1, 2606, 3062, 3615, None, None);
        assert_eq!(
            read_rom(&p40),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_303_000,
                boost_gpc_khz: 1_531_000,
                cuda_max_gpc_khz: 1_531_000,
                p0_gpc_max_khz: 1_531_000,
                p0_mclk_khz: 3_615_000,
            })
        );

        // 2. Synthetic Pascal table (not a real board dump): base 1480 MHz, TURBO_BOOST and
        // CUDA_MAX 1607 MHz.
        let ti = build_rom(1, 2960, 3164, 5505, Some(2960), Some(3214));
        assert_eq!(
            read_rom(&ti),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_480_000,
                boost_gpc_khz: 1_607_000,
                cuda_max_gpc_khz: 1_607_000,
                p0_gpc_max_khz: 1_582_000,
                p0_mclk_khz: 5_505_000,
            })
        );

        // 3. Synthetic Tesla V100: clocksHAL=3 uses GPCCLK directly, so TURBO_BOOST is 1530 MHz.
        let v100 = build_rom(3, 555, 1530, 877, Some(1290), Some(1530));
        assert_eq!(
            read_rom(&v100),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_290_000,
                boost_gpc_khz: 1_530_000,
                cuda_max_gpc_khz: 1_530_000,
                p0_gpc_max_khz: 1_530_000,
                p0_mclk_khz: 877_000,
            })
        );
        // BAR0 PRI error or read failure on CUDA_MAX (5th/6th read of 0x1c3c) discards the parse.
        let v100_ok = read_rom(&v100);
        for (at, bad) in [(0, None), (5, None), (6, Some(0xbadf_0600)), (6, None)] {
            let mut hits = 0usize;
            let got = try_read_prom_vbios_clocks(|a| {
                let o = (a - PROM_BASE) as usize;
                hits += usize::from(o == 0x1c3c);
                (o != 0x1c3c || hits != at)
                    .then_some(crate::le::u32(&v100, o))
                    .or(bad)
            });
            assert_eq!(got, if at == 0 { v100_ok } else { None });
        }
        // Unrelated pre-BIT 0xbad* payload at 0x80 preserves 1530 MHz; moving the clock table to
        // 0x80 (with PCIR at 0x40) still rejects None or 0xbad* on the consumed reads.
        for word in [0xbadf_5040u32, 0xbad0_0000, 0xbadf_ffff] {
            let mut pre = v100;
            pre[0x80..0x84].copy_from_slice(&word.to_le_bytes());
            assert_eq!(read_rom(&pre), v100_ok, "{word:#x}");
            assert_eq!(
                try_read_prom_vbios_clocks(|a| Some(prom_reader(&pre)(a))),
                v100_ok
            );
        }
        // The scan for the header takes the first read of each of these words.
        let mut moved = v100;
        let clk_tbl = moved[0x400..0x408].to_vec();
        moved[0x80..0x88].copy_from_slice(&clk_tbl);
        moved[0x208..0x20c].copy_from_slice(&0x80u32.to_le_bytes());
        for (at, bad, ok) in [
            (0usize, None, true),
            (0x18, None, false),
            (0x18, Some(0xbadf_0040), false),
            (0x80, None, false),
            (0x80, Some(0xbad9_0710), false),
            (0x84, None, false),
            (0x84, Some(0xbadf_0003), false),
        ] {
            let mut hits = 0usize;
            let got = try_read_prom_vbios_clocks(|a| {
                let o = (a - PROM_BASE) as usize;
                hits += usize::from(at != 0 && o == at);
                if at != 0 && o == at && hits >= 2 {
                    bad
                } else {
                    Some(crate::le::u32(&moved, o))
                }
            });
            assert_eq!(
                got.map(|c| c.cuda_max_gpc_khz),
                ok.then_some(1_530_000),
                "read {at:#x} {bad:x?}"
            );
        }

        // 4. Corrupt BIT header checksum is rejected.
        let mut bad_cksum = v100;
        bad_cksum[0x10b] ^= 1;
        assert_eq!(read_rom(&bad_cksum), None);

        // 5. Maxwell P-state 4.0 (0x40) is rejected even when VPSTATE 2.0 is present.
        let mut maxwell_p4 = ti;
        maxwell_p4[0x1a00] = 0x40;
        assert_eq!(read_rom(&maxwell_p4), None);

        // 6. Empty / un-POSTed PROM safely returns None.
        assert_eq!(read_prom_vbios_p0_clocks(|_| 0xffff_ffff), None);

        // In these Pascal PROM dumps the table ends at the pointer in BIT 'P'+0x44.
        // Each 41-byte entry holds a P-state byte and ten four-byte clocks, with GPC2 first.
        // Entry MCLK is a fallback. P-state 5.0 supplies MCLK in all three cases.
        let put_vpstate =
            |rom: &mut [u8; 0x3000], hdr: &[u8], n: usize, ents: &[(u8, u16, usize, u16)]| {
                rom[0x220 + 0x38..0x220 + 0x3c].copy_from_slice(&0x1400u32.to_le_bytes());
                let vp = 0x1c00usize;
                rom[vp..vp + hdr.len()].copy_from_slice(hdr);
                let first = vp + usize::from(hdr[1]);
                for k in 0..n {
                    rom[first + k * 41] = 0xff;
                }
                for (k, &(ps, gpc2, mclk_idx, mclk)) in ents.iter().enumerate() {
                    let e = first + k * 41;
                    rom[e] = ps;
                    rom[e + 1..e + 5].copy_from_slice(&u32::from(gpc2).to_le_bytes());
                    if mclk != 0 {
                        let off = e + 1 + 4 * mclk_idx;
                        rom[off..off + 4].copy_from_slice(&u32::from(mclk).to_le_bytes());
                    }
                }
            };

        // 7. Tesla P40, clocksHAL=2 with MCLK at clk[2].
        let mut p40v = build_rom(2, 1139, 3062, 3615, None, None);
        put_vpstate(
            &mut p40v,
            &[
                0x20, 0x10, 0x01, 0x0f, 0x04, 0x0a, 0x00, 0x03, 0x02, 0xff, 0xff, 0x01, 0xff, 0xff,
                0xff, 0xff,
            ],
            15,
            &[
                (0x0f, 2607, 2, 3615),
                (0x0f, 3062, 0, 0),
                (0x0f, 2607, 0, 0),
                (0x0f, 3062, 0, 0),
            ],
        );
        assert_eq!(
            read_rom(&p40v),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_303_500,
                boost_gpc_khz: 1_531_000,
                cuda_max_gpc_khz: 1_531_000,
                p0_gpc_max_khz: 1_531_000,
                p0_mclk_khz: 3_615_000,
            })
        );

        // A disabled or invalid row can still contain a plausible TURBO_BOOST clock.
        let vp = 0x1c00;
        let stride = 41;
        let entries = vp + usize::from(p40v[vp + 1]);
        let invalid_row = entries + 4 * stride;
        p40v[invalid_row + 1..invalid_row + 5].copy_from_slice(&3200u32.to_le_bytes());
        p40v[vp + 7] = 4;
        for invalid_pstate in [0x00, 0x10, 0xff] {
            p40v[invalid_row] = invalid_pstate;
            assert_eq!(read_rom(&p40v).unwrap().boost_gpc_khz, 1_303_500);
        }

        // When CUDA_MAX is missing, neither graphics rating should use a malformed turbo clock.
        let turbo_gpc = entries + 3 * stride + 1;
        p40v[turbo_gpc..turbo_gpc + 4].copy_from_slice(&9000u32.to_le_bytes());
        p40v[vp + 7] = 3;
        p40v[vp + 11] = 0xff;
        let clocks = read_rom(&p40v).unwrap();
        assert_eq!(clocks.boost_gpc_khz, 1_303_500);
        assert_eq!(clocks.cuda_max_gpc_khz, 1_303_500);

        // 8. GTX 1080 Ti, using HAL 1 for this fixture. Stock reports 1_607_000 kHz.
        // The source of the extra 50 MHz in the GPC2 domain is unknown.
        let mut tiv = build_rom(1, 2961, 3164, 5505, None, None);
        put_vpstate(
            &mut tiv,
            &[
                0x20, 0x10, 0x01, 0x0f, 0x04, 0x0a, 0x00, 0x02, 0x01, 0x03, 0x08, 0xff, 0xff, 0xff,
                0xff, 0xff,
            ],
            15,
            &[
                (0x0f, 2961, 3, 5505),
                (0x0f, 2961, 0, 0),
                (0x0f, 3164, 0, 0),
                (0x07, 0, 0, 0),
            ],
        );
        assert_eq!(
            read_rom(&tiv),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_480_500,
                boost_gpc_khz: 1_582_000,
                cuda_max_gpc_khz: 1_582_000,
                p0_gpc_max_khz: 1_582_000,
                p0_mclk_khz: 5_505_000,
            })
        );

        // 9. Tesla P100 has equal counts and distinct BOOST and TURBO_BOOST entries.
        let mut p100 = build_rom(1, 2379, 2657, 715, None, None);
        put_vpstate(
            &mut p100,
            &[
                0x20, 0x12, 0x01, 0x0a, 0x04, 0x0a, 0x00, 0x02, 0x01, 0x04, 0x06, 0x03, 0xff, 0xff,
                0xff, 0xff, 0xff, 0xff,
            ],
            10,
            &[
                (0x0f, 2379, 3, 715),
                (0x0f, 2379, 0, 0),
                (0x0f, 2657, 0, 0),
                (0x0f, 2657, 0, 0),
            ],
        );
        assert_eq!(
            read_rom(&p100),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_189_500,
                boost_gpc_khz: 1_328_500,
                cuda_max_gpc_khz: 1_328_500,
                p0_gpc_max_khz: 1_328_500,
                p0_mclk_khz: 715_000,
            })
        );

        // Helper to populate Clock Domains 3.0 entries and a BIT 'P' +0x98 Factory OC v1.0 table.
        let put_factory_oc =
            |rom: &mut [u8; 0x3000], domains: &[(u8, i16, i16)], oc_bytes: &[u8]| {
                // Enlarge BIT 'P' token size from 0x40 to 0x9c so +0x98 is in bounds.
                rom[0x114..0x116].copy_from_slice(&0x009cu16.to_le_bytes());
                rom[0x403] = domains.len() as u8;
                for (idx, &(usage, dmin, dmax)) in domains.iter().enumerate() {
                    let off = 0x400 + 7 + idx * 9;
                    rom[off] = usage;
                    rom[off + 3..off + 5].copy_from_slice(&dmin.to_le_bytes());
                    rom[off + 5..off + 7].copy_from_slice(&dmax.to_le_bytes());
                }
                // Raw pointer 0x2000 (>= image0_end 0x1000) -> actual PROM offset 0x2800.
                rom[0x220 + 0x98..0x220 + 0x9c].copy_from_slice(&0x2000u32.to_le_bytes());
                rom[0x2800..0x2800 + oc_bytes.len()].copy_from_slice(oc_bytes);
            };

        let read_full_rom = |rom: &[u8]| {
            read_prom_vbios_clocks(|addr| {
                let off = (addr - PROM_BASE) as usize;
                if off + 4 <= rom.len() {
                    u32::from_le_bytes([rom[off], rom[off + 1], rom[off + 2], rom[off + 3]])
                } else {
                    0xffff_ffff
                }
            })
        };

        // 10. Real Zotac GTX 1070 AMP Extreme (GP104 19da:1435, VBIOS 86.04.50.00.98, clocksHAL=2):
        // Reference P0/VPSTATE has Base 3012 / Boost 3366 MHz GPC2CLK and 4004 MHz MCLK;
        // BIT 'P'+0x98 carries +254 MHz GPC2CLK delta, +100 MHz MCLK delta, and factory
        // Base 3265 MHz (1632.5 MHz SM) / Boost 3670 MHz (1835 MHz SM) VPSTATE targets.
        let mut zotac1070 = build_rom(2, 1139, 3822, 4004, None, None);
        let zotac_vpstate = [
            0x20, 0x10, 0x01, 0x0f, 0x04, 0x0a, 0x00, 0x02, 0x01, 0x03, 0x08, 0xff, 0xff, 0xff,
            0xff, 0xff,
        ];
        let zotac_vpstates = [
            (0x0f, 3012, 2, 4004),
            (0x0f, 3012, 0, 0),
            (0x0f, 3366, 0, 0),
        ];
        put_vpstate(&mut zotac1070, &zotac_vpstate, 15, &zotac_vpstates);
        let zotac_domains = [
            (1u8, -400i16, 2400i16), // dom[0]: GPC2CLK MASTER (OC slot 0)
            (2, 0, 0),               // dom[1]: XBAR2CLK SLAVE
            (1, -1000, 1000),        // dom[2]: MCLK MASTER (OC slot 1)
            (2, 0, 0),               // dom[3]: SYS2CLK SLAVE
            (2, 0, 0),               // dom[4]: HUB2CLK SLAVE
            (0, 600, 0),             // dom[5]: FIXED
            (0, 540, 0),             // dom[6]: FIXED
            (1, 0, 0),               // dom[7]: DISPCLK MASTER (not OC-capable)
            (2, 2, 0),               // dom[8]: HOSTCLK SLAVE
        ];
        let mut zotac_oc = [0u8; 26];
        zotac_oc[0..6].copy_from_slice(&[0x10, 6, 5, 2, 5, 2]);
        zotac_oc[6] = 1;
        zotac_oc[7..11].copy_from_slice(&254_000i32.to_le_bytes());
        zotac_oc[11] = 1;
        zotac_oc[12..16].copy_from_slice(&100_000i32.to_le_bytes());
        zotac_oc[16] = 1;
        zotac_oc[17..21].copy_from_slice(&3_265_000u32.to_le_bytes());
        zotac_oc[21] = 1;
        zotac_oc[22..26].copy_from_slice(&3_670_000u32.to_le_bytes());
        put_factory_oc(&mut zotac1070, &zotac_domains, &zotac_oc);
        // Baseline P0 decoder must never touch BIT 'P'+0x98 or the Factory OC table.
        let mut oc_touched_by_baseline = false;
        let baseline_zotac = read_prom_vbios_p0_clocks(|addr| {
            let off = (addr - PROM_BASE) as usize;
            if (0x220 + 0x98..0x220 + 0x9c).contains(&off) || (0x2800..0x281a).contains(&off) {
                oc_touched_by_baseline = true;
            }
            if off + 4 <= zotac1070.len() {
                u32::from_le_bytes([
                    zotac1070[off],
                    zotac1070[off + 1],
                    zotac1070[off + 2],
                    zotac1070[off + 3],
                ])
            } else {
                0xffff_ffff
            }
        });
        assert!(!oc_touched_by_baseline);
        assert_eq!(
            baseline_zotac,
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_506_000,
                boost_gpc_khz: 1_683_000,
                cuda_max_gpc_khz: 1_683_000,
                p0_gpc_max_khz: 1_911_000,
                p0_mclk_khz: 4_004_000,
            })
        );
        // A failed factory MCLK delta read discards every override and keeps the independent P0.
        for failure in [Some(0xbadf_5040), None] {
            let clocks = try_read_prom_vbios_clocks(|addr| {
                if addr == PROM_BASE + 0x280c {
                    failure
                } else {
                    Some(prom_reader(&zotac1070)(addr))
                }
            });
            assert_eq!(clocks, baseline_zotac, "{failure:?}");
        }
        assert_eq!(
            read_full_rom(&zotac1070),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_632_500,
                boost_gpc_khz: 1_835_000,
                cuda_max_gpc_khz: 1_835_000,
                p0_gpc_max_khz: 2_037_500,
                p0_mclk_khz: 4_104_000,
            })
        );

        // The graphics maximum with the factory delta of real boards. The expected values are the
        // results of stock 580.178.04, run offline for these P0 maxima and deltas (GPC2CLK MHz);
        // 152 is also a GTX 1060 3GB (nvidia-smi: 1987 MHz) and 127 a GTX 1060 6GB (1974 MHz).
        for (max, delta_mhz, stock) in [
            (3822u16, 26i32, 3847u32),
            (3822, 127, 3948),
            (3822, 152, 3974),
            (3823, 152, 3974),
            (3822, 203, 4024),
            (3822, 355, 4176),
            (3315, 152, 3467),
            (3822, -26, 3796),
        ] {
            let mut rom = build_rom(2, 1139, max, 4004, None, None);
            put_vpstate(&mut rom, &zotac_vpstate, 15, &zotac_vpstates);
            let mut oc = zotac_oc;
            oc[7..11].copy_from_slice(&(delta_mhz * 1000).to_le_bytes());
            (oc[16], oc[21]) = (0, 0); // No factory Base and Boost targets.
            put_factory_oc(&mut rom, &zotac_domains, &oc);
            let clocks = read_full_rom(&rom).unwrap();
            assert_eq!(clocks.p0_gpc_max_khz, stock * 500, "{max} {delta_mhz}");
            // The word that nvidia-smi shows as Max Clocks / Graphics.
            let mut status_params = std::vec![0u8; 19724];
            assert_eq!(
                perf_pstates_status_with_clocks(Some(clocks), &mut status_params),
                status::OK
            );
            assert_eq!(get(&status_params, 0x758), stock * 500);
        }
        // A disabled entry (type 0), a zero delta and a delta outside the limits of the clock
        // domain (-400 to 2400 MHz) leave the P0 maximum as it is.
        for (kind, delta_khz) in [(0u8, 152_000i32), (1, 0), (1, 2_401_000), (1, -401_000)] {
            let mut rom = zotac1070;
            rom[0x2806] = kind;
            rom[0x2807..0x280b].copy_from_slice(&delta_khz.to_le_bytes());
            let clocks = read_full_rom(&rom).unwrap();
            assert_eq!(clocks.p0_gpc_max_khz, 1_911_000, "{kind} {delta_khz}");
            assert_eq!(clocks.p0_mclk_khz, 4_104_000);
        }

        // A negative delta lowers the maximum also with no Virtual P-state Boost row, where
        // Boost is the P0 maximum, and with a Boost row at that maximum. 3796 is stock's result
        // above.
        for boost_row in [None, Some(3822)] {
            let mut rom = build_rom(2, 1139, 3822, 4004, None, None);
            if let Some(boost) = boost_row {
                let mut vpstates = zotac_vpstates;
                vpstates[2].1 = boost;
                put_vpstate(&mut rom, &zotac_vpstate, 15, &vpstates);
            }
            let mut oc = zotac_oc;
            oc[7..11].copy_from_slice(&(-26_000i32).to_le_bytes());
            (oc[16], oc[21]) = (0, 0);
            put_factory_oc(&mut rom, &zotac_domains, &oc);
            let clocks = read_full_rom(&rom).unwrap();
            assert_eq!(clocks.p0_gpc_max_khz, 1_898_000, "{boost_row:?}");
            let mut status_params = std::vec![0u8; 19724];
            assert_eq!(
                perf_pstates_status_with_clocks(Some(clocks), &mut status_params),
                status::OK
            );
            assert_eq!(get(&status_params, 0x758), 1_898_000, "{boost_row:?}");
        }
        // A refused graphics delta alone leaves the record as it was, also where the Boost clock
        // is above the P0 maximum. With a memory delta beside it, that one still applies.
        let above = VbiosP0Clocks {
            base_gpc_khz: 1_500_000,
            boost_gpc_khz: 3_100_000,
            cuda_max_gpc_khz: 3_100_000,
            p0_gpc_max_khz: 3_000_000,
            p0_mclk_khz: 4_004_000,
        };
        let refused = VbiosFactoryOcOverlay {
            gpc2_delta_khz: 2_400_000,
            ..VbiosFactoryOcOverlay::default()
        };
        assert_eq!(with_factory_oc(Some(above), Some(refused)), Some(above));
        let with_mclk = VbiosFactoryOcOverlay {
            mclk_delta_khz: 100_000,
            ..refused
        };
        assert_eq!(
            with_factory_oc(Some(above), Some(with_mclk)).map(|c| c.p0_mclk_khz),
            Some(4_104_000)
        );
        // The same rule for a small positive delta where Boost is above the P0 maximum (a
        // GTX 1080 Ti record): stock's maximum is P0 plus the delta, on its step.
        let boost_above = VbiosP0Clocks {
            base_gpc_khz: 1_480_500,
            boost_gpc_khz: 1_607_000,
            cuda_max_gpc_khz: 1_607_000,
            p0_gpc_max_khz: 1_582_000,
            p0_mclk_khz: 5_505_000,
        };
        let small = VbiosFactoryOcOverlay {
            gpc2_delta_khz: 26_000,
            ..VbiosFactoryOcOverlay::default()
        };
        let merged = with_factory_oc(Some(boost_above), Some(small));
        let mut status_params = std::vec![0u8; 19724];
        assert_eq!(
            perf_pstates_status_with_clocks(merged, &mut status_params),
            status::OK
        );
        assert_eq!(get(&status_params, 0x758), 1_594_500);
        // A delta below one step keeps this maximum, and Boost comes down to it.
        let step = VbiosFactoryOcOverlay {
            gpc2_delta_khz: 1_000,
            ..small
        };
        let merged = with_factory_oc(Some(boost_above), Some(step));
        assert_eq!(
            merged.map(|c| (c.p0_gpc_max_khz, c.boost_gpc_khz, c.cuda_max_gpc_khz)),
            Some((1_582_000, 1_582_000, 1_582_000))
        );
        // Tesla P40 (1b38) and Tesla P4 (1bb3) take no graphics delta: their own clock tables have no rule for one.
        for (device, delta) in [(0x1b06u16, Some(254_000)), (0x1b38, None), (0x1bb3, None)] {
            let mut rom = zotac1070;
            rom[0x46..0x48].copy_from_slice(&device.to_le_bytes());
            (rom[0x2800 + 11], rom[0x2800 + 16], rom[0x2800 + 21]) = (0, 0, 0);
            let overlay = read_prom_vbios_factory_oc(|addr| {
                let off = (addr - PROM_BASE) as usize;
                rom.get(off..off + 4)
                    .map_or(u32::MAX, |b| u32::from_le_bytes(b.try_into().unwrap()))
            });
            assert_eq!(overlay.map(|oc| oc.gpc2_delta_khz), delta, "{device:#x}");
        }
        // A graphics delta alone in the ACPI page does not hide the other values of BAR0.
        let acpi = VbiosFactoryOcOverlay {
            gpc2_delta_khz: 152_000,
            ..VbiosFactoryOcOverlay::default()
        };
        let bar0 = VbiosFactoryOcOverlay {
            boost_gpc_khz: Some(1_835_000),
            gpc2_delta_khz: 254_000,
            mclk_delta_khz: 100_000,
            ..VbiosFactoryOcOverlay::default()
        };
        assert_eq!(
            acpi_factory_oc_or(Some(acpi), || Some(bar0)),
            Some(VbiosFactoryOcOverlay {
                gpc2_delta_khz: 152_000,
                ..bar0
            })
        );
        assert_eq!(acpi_factory_oc_or(Some(acpi), || None), Some(acpi));
        assert_eq!(
            acpi_factory_oc_or(Some(with_mclk), || Some(bar0)),
            Some(with_mclk)
        );
        assert_eq!(acpi_factory_oc_or(None, || Some(bar0)), Some(bar0));

        // 11. Factory-overclocked GTX 1080 Ti (#631: raw VPSTATE TURBO_BOOST 3164 MHz GPC2,
        // BIT 'P'+0x98 sec2[1] = 3214000 kHz -> 1607000 kHz SM, MCLK untouched when disabled).
        let mut tiv_oc = tiv;
        let ti_domains = [
            (1u8, -400i16, 2400i16),
            (2, 0, 0),
            (2, 0, 0),
            (1, -1000, 1000), // HAL 1: MCLK at dom[3] (OC slot 1)
        ];
        let mut ti_oc_tbl = [0u8; 26];
        ti_oc_tbl[0..6].copy_from_slice(&[0x10, 6, 5, 2, 5, 2]);
        ti_oc_tbl[6] = 1;
        ti_oc_tbl[7..11].copy_from_slice(&50_000i32.to_le_bytes());
        ti_oc_tbl[11] = 0; // MCLK factory OC disabled
        ti_oc_tbl[16] = 0; // Base unchanged
        ti_oc_tbl[21] = 1;
        ti_oc_tbl[22..26].copy_from_slice(&3_214_000u32.to_le_bytes());
        put_factory_oc(&mut tiv_oc, &ti_domains, &ti_oc_tbl);
        assert_eq!(
            read_full_rom(&tiv_oc),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_480_500,
                boost_gpc_khz: 1_607_000,
                cuda_max_gpc_khz: 1_607_000,
                p0_gpc_max_khz: 1_607_000,
                p0_mclk_khz: 5_505_000,
            })
        );

        // 12. Out-of-range MCLK delta and invalid OC table version are ignored without failing
        // base VBIOS clock parsing; an unsupported version at 0x2fff stops before touching 0x3000.
        let mut bad_delta = zotac1070;
        bad_delta[0x2800 + 12..0x2800 + 16].copy_from_slice(&2_000_000i32.to_le_bytes());
        assert_eq!(
            read_full_rom(&bad_delta),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_632_500,
                boost_gpc_khz: 1_835_000,
                cuda_max_gpc_khz: 1_835_000,
                p0_gpc_max_khz: 2_037_500,
                p0_mclk_khz: 4_004_000,
            })
        );
        let mut bad_ver = zotac1070;
        bad_ver[0x2800] = 0x20;
        assert_eq!(
            read_full_rom(&bad_ver),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_506_000,
                boost_gpc_khz: 1_683_000,
                cuda_max_gpc_khz: 1_683_000,
                p0_gpc_max_khz: 1_911_000,
                p0_mclk_khz: 4_004_000,
            })
        );
        // Place unsupported version 0x20 at actual PROM offset 0x2fff (raw 0x27ff + delta 0x800).
        let mut cross_page_bad_ver = zotac1070;
        cross_page_bad_ver[0x220 + 0x98..0x220 + 0x9c].copy_from_slice(&0x27ffu32.to_le_bytes());
        cross_page_bad_ver[0x2fff] = 0x20;
        let mut crossed_into_page3 = false;
        assert_eq!(
            read_prom_vbios_factory_oc(|addr| {
                let off = (addr - PROM_BASE) as usize;
                if off >= 0x3000 {
                    crossed_into_page3 = true;
                }
                if off + 4 <= cross_page_bad_ver.len() {
                    u32::from_le_bytes([
                        cross_page_bad_ver[off],
                        cross_page_bad_ver[off + 1],
                        cross_page_bad_ver[off + 2],
                        cross_page_bad_ver[off + 3],
                    ])
                } else {
                    0xffff_ffff
                }
            }),
            None
        );
        assert!(!crossed_into_page3);

        // 13. Clock Domains 3.5 (ver=0x35, hsz=9, esz=11, clocksHAL=3 -> gpc_div2=false):
        // sec2 values are already 1x GPCCLK kHz, signed negative MCLK deltas subtract cleanly,
        // and a distinct VPSTATE CUDA_MAX entry is preserved when sec2[1] overrides TURBO_BOOST.
        let mut turing_oc = build_rom(3, 1200, 1650, 7000, None, None);
        put_vpstate(
            &mut turing_oc,
            &[
                0x20, 0x10, 0x01, 0x0f, 0x04, 0x0a, 0x00, 0x01, 0x00, 0xff, 0xff, 0x02, 0xff, 0xff,
                0xff, 0xff,
            ],
            15,
            &[
                (0x0f, 1470, 2, 7000), // vp[0] RATED_TDP
                (0x0f, 1650, 0, 0),    // vp[1] TURBO_BOOST
                (0x0f, 1800, 0, 0),    // vp[2] distinct CUDA_MAX
            ],
        );
        turing_oc[0x114..0x116].copy_from_slice(&0x009cu16.to_le_bytes());
        turing_oc[0x400..0x405].copy_from_slice(&[0x35, 9, 11, 3, 3]);
        for (idx, &(usage, dmin, dmax)) in [
            (1u8, -1000i16, 1000i16), // dom[0]: GPCCLK MASTER (OC slot 0)
            (2, 0, 0),                // dom[1]: XBARCLK SLAVE
            (1, -1000, 3000),         // dom[2]: MCLK MASTER (OC slot 1)
        ]
        .iter()
        .enumerate()
        {
            let off = 0x409 + idx * 11;
            turing_oc[off] = usage;
            turing_oc[off + 3..off + 5].copy_from_slice(&dmin.to_le_bytes());
            turing_oc[off + 5..off + 7].copy_from_slice(&dmax.to_le_bytes());
        }
        turing_oc[0x220 + 0x98..0x220 + 0x9c].copy_from_slice(&0x2000u32.to_le_bytes());
        let mut turing_tbl = [0u8; 26];
        turing_tbl[0..6].copy_from_slice(&[0x10, 6, 5, 2, 5, 2]);
        turing_tbl[6] = 1;
        turing_tbl[7..11].copy_from_slice(&45_000i32.to_le_bytes());
        turing_tbl[11] = 1;
        turing_tbl[12..16].copy_from_slice(&(-50_000i32).to_le_bytes());
        turing_tbl[16] = 1;
        turing_tbl[17..21].copy_from_slice(&1_515_000u32.to_le_bytes());
        turing_tbl[21] = 1;
        turing_tbl[22..26].copy_from_slice(&1_695_000u32.to_le_bytes());
        turing_oc[0x2800..0x2800 + turing_tbl.len()].copy_from_slice(&turing_tbl);
        assert_eq!(
            read_full_rom(&turing_oc),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_515_000,
                boost_gpc_khz: 1_695_000,
                cuda_max_gpc_khz: 1_800_000,
                p0_gpc_max_khz: 1_695_000,
                p0_mclk_khz: 6_950_000,
            })
        );
    }

    /// Neither Maxwell decoder nor the Factory OC decoder reads `BIT 'P'+0x98` on a P-state 4.0
    /// ROM even when `BIT 'P'` advertises `tsize >= 0x9c` crossing a page boundary.
    #[test]
    fn maxwell_pstate40_never_reads_factory_oc_pointer() {
        let mut prom = [0u8; 0x1100];
        bit_header_at(&mut prom, 0x1b0, 12, 8, 1, true);
        // BIT 'P' v2 with tsize=0x9c placed at 0x0fc0 so +0x98 falls on page 0x1000.
        prom[0x1bc..0x1c4].copy_from_slice(&[0x50, 0x02, 0x9c, 0x00, 0xc0, 0x0f, 0x00, 0x00]);
        prom[0x0fc0..0x0fc4].copy_from_slice(&0x0400u32.to_le_bytes());
        prom[0x0fc0 + 0x38..0x0fc0 + 0x3c].copy_from_slice(&0x0500u32.to_le_bytes());
        // P-state 4.0 at 0x400 with P0 MCLK = 900 MHz.
        prom[0x400..0x406].copy_from_slice(&[0x40, 6, 1, 4, 9, 1]);
        prom[0x406] = 0x0f;
        prom[0x407 + 3 * 4..0x409 + 3 * 4].copy_from_slice(&900u16.to_le_bytes());
        // VPSTATE 1.0 at 0x500 with boost = 901.5 MHz.
        prom[0x500..0x517].copy_from_slice(&VPSTATE_V10_HEADER);
        prom[0x517..0x51e].copy_from_slice(&[0x0f, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x07]);

        let mut page1_touched = false;
        let mut rd = |addr: u64| {
            let off = (addr - PROM_BASE) as usize;
            if off >= 0x1000 {
                page1_touched = true;
            }
            if off + 4 <= prom.len() {
                u32::from_le_bytes([prom[off], prom[off + 1], prom[off + 2], prom[off + 3]])
            } else {
                0
            }
        };
        assert_eq!(
            read_prom_vbios_p0_clocks(&mut rd).map(|c| c.p0_mclk_khz),
            Some(900_000)
        );
        assert_eq!(
            read_prom_vbios_vpstate_v10_khz(&mut rd, VpstateV10Clock::Boost),
            Some(901_500)
        );
        assert_eq!(read_prom_vbios_factory_oc(&mut rd), None);
        assert!(!page1_touched);
    }

    /// PROM with a checksummed BIT header and a `'P'` token whose data (at 0x300) points to a P-state Table 4.0 at
    /// 0x400 with the given (P-state, word of clock domain 3) entries: 1-byte base entries
    /// and 4-byte clock entries, as on GM107 VBIOS. Other clock domains hold a distinct value.
    fn prom_with_pstate40(version: u8, clock_count: u8, entries: &[(u8, u16)]) -> [u8; 0x600] {
        let mut prom = prom_with_tokens(8, &[(0x50, 2, 0x3c, 0x300)]);
        bit_header_at(&mut prom, 0x1b0, 12, 8, 1, true);
        prom[0x400 + 0x43] = 0;
        prom[0x500 + 0x43] = 0;
        prom[0x300..0x304].copy_from_slice(&0x0400u32.to_le_bytes());
        let stride = 1 + 4 * usize::from(clock_count);
        prom[0x400..0x406].copy_from_slice(&[version, 6, 1, 4, clock_count, entries.len() as u8]);
        for (i, (pstate, word)) in entries.iter().enumerate() {
            let e = 0x406 + i * stride;
            prom[e] = *pstate;
            for d in 0..usize::from(clock_count) {
                let w = if d == 3 { *word } else { 0x0438 };
                prom[e + 1 + d * 4..e + 3 + d * 4].copy_from_slice(&w.to_le_bytes());
            }
        }
        prom
    }

    /// The P0 memory clock comes from P-state 4.0 clock domain 3 (low 14 bits, MHz), and the
    /// graphics clocks stay "not provided". The P0 and P8 values are those read from VBIOS
    /// images of three GM107 boards whose stock `0x2080a026` MCLK answer equals the P0 value
    /// (#1251, #1279): GTX 850M (900 with bit 14 set; stock 900000 kHz), Tesla M10 (2600;
    /// stock 2600000 kHz on all four dies) and GTX 750 Ti (2700; stock 2700000 kHz).
    #[test]
    fn read_prom_vbios_p0_clocks_reads_maxwell_pstate40_p0_mclk() {
        for (p8, p0, khz) in [
            (405u16, 0x4000 | 900u16, 900_000u32),
            (405, 2600, 2_600_000),
            (405, 2700, 2_700_000),
            // MSI GeForce GTX 980 Ti (GM200, 10de:17c8 / 1462:3232, VBIOS 84.00.36.00.07):
            // P-state Table 4.0 P0 domain 3 word is 0x4db1 (low 14 bits = 3505 MHz).
            (405, 0x4000 | 3505, 3_505_000),
        ] {
            let prom = prom_with_pstate40(0x40, 9, &[(0x07, p8), (0x0f, p0)]);
            assert_eq!(
                read_prom_vbios_p0_clocks(prom_reader(&prom)),
                Some(VbiosP0Clocks {
                    base_gpc_khz: 0,
                    boost_gpc_khz: 0,
                    cuda_max_gpc_khz: 0,
                    p0_gpc_max_khz: 0,
                    p0_mclk_khz: khz,
                })
            );
        }
    }

    /// No P0 entry, too few clock domains, a clock of 0 or another table version give no
    /// memory clock: the result is `None`, as before this table was read.
    #[test]
    fn read_prom_vbios_p0_clocks_rejects_unusable_pstate40_tables() {
        for (version, count, rows) in [
            (0x40u8, 9u8, &[(0x07u8, 405u16), (0x0a, 800)][..]),
            (0x40, 3, &[(0x0f, 900)][..]),
            (0x40, 9, &[(0x0f, 0)][..]),
            (0x41, 9, &[(0x0f, 900)][..]),
        ] {
            let prom = prom_with_pstate40(version, count, rows);
            assert_eq!(read_prom_vbios_p0_clocks(prom_reader(&prom)), None);
        }
    }

    /// Synthetic PROM with a checksummed BIT header at 0x100 whose `'P'` v2 token points at
    /// 0x300, a virtual P-state table pointer at BIT `'P'`+0x38 of 0x500, and the given
    /// Virtual P-state Table 1.0 header bytes / clock entries there. Only these synthetic
    /// bytes are written, at the offsets in the header itself.
    fn prom_with_vpstate_v10(header: &[u8], entries: &[[u8; 7]]) -> [u8; 0x800] {
        let mut prom = [0u8; 0x800];
        bit_header_at(&mut prom, 0x100, 12, 6, 1, true);
        prom[0x10c] = 0x50; // 'P' v2
        prom[0x10d] = 2;
        prom[0x10e..0x110].copy_from_slice(&0x0040u16.to_le_bytes());
        prom[0x110..0x112].copy_from_slice(&0x0300u16.to_le_bytes());
        prom[0x300 + 0x38..0x300 + 0x3c].copy_from_slice(&0x0500u32.to_le_bytes());
        prom[0x500..0x500 + header.len()].copy_from_slice(header);
        let first = 0x500 + usize::from(header[1]);
        for (i, e) in entries.iter().enumerate() {
            prom[first + i * 7..first + i * 7 + 7].copy_from_slice(e);
        }
        prom
    }

    /// Virtual P-state Table 1.0 (Maxwell) header listing 41 entries, `0x400` entry 0.
    const VPSTATE_V10_HEADER: [u8; 0x17] = [
        0x10, 0x17, 0x05, 0x02, 0x01, 0x29, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff,
        0x00, 0x00, 0x00, 0xff, 0xff, 0x00, 0xff, 0x01,
    ];

    /// Synthetic `0x18`-byte header (GM20x later builds): the `0x17` bytes plus an `0xff` byte 23.
    fn vpstate_v10_header_0x18(rows: u8) -> [u8; 0x18] {
        let mut h = [0u8; 0x18];
        h[..0x17].copy_from_slice(&VPSTATE_V10_HEADER);
        h[1] = 0x18;
        h[5] = rows;
        h[23] = 0xff;
        h
    }

    /// A `0x18` header starts rows at `table + 0x18`: row 0 of 2582 MHz gives 1,291,000 kHz, and
    /// the selector byte keeps its position (byte 16).
    #[test]
    fn read_prom_vbios_p0_clocks_reads_vpstate_v10_header_0x18() {
        let row0 = [0x0f, 0x00, 0x00, 0x00, 0x00, 0x16, 0x0a]; // 0x0a16 = 2582
        let row1 = [0x0f, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x01]; // 270
        let prom = prom_with_vpstate_v10(&vpstate_v10_header_0x18(3), &[row0, row1]);
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)).map(|c| c.boost_gpc_khz),
            Some(1_291_000)
        );
        let mut h = vpstate_v10_header_0x18(3);
        h[16] = 1;
        let prom = prom_with_vpstate_v10(&h, &[row0, row1]);
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)).map(|c| c.boost_gpc_khz),
            Some(135_000)
        );
        // Rows read from table + 0x17 would start with the 0xff pad, not a P-state.
        let mut prom = prom_with_vpstate_v10(&vpstate_v10_header_0x18(1), &[row0]);
        assert_eq!(prom[0x517], 0xff);
        prom[0x517] = 0x0f; // a stray row at the 0x17 offset must not be used
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)).map(|c| c.boost_gpc_khz),
            Some(1_291_000)
        );
    }

    /// Header sizes other than `0x17`/`0x18` are rejected, and a `0x18` table is bounds-checked
    /// with its declared size.
    #[test]
    fn read_prom_vbios_p0_clocks_rejects_bad_vpstate_v10_header_size() {
        let row0 = [0x0f, 0x00, 0x00, 0x00, 0x00, 0x16, 0x0a];
        for size in [0x00u8, 0x10, 0x16, 0x19, 0x20, 0xff] {
            let mut h = vpstate_v10_header_0x18(1);
            h[1] = size;
            let prom = prom_with_vpstate_v10(&h, &[row0]);
            assert_eq!(
                read_prom_vbios_clocks(prom_reader(&prom)),
                None,
                "{size:#x}"
            );
        }
        // 0x18 header whose one row ends 1 byte past the PROM (a 0x17 header would just fit).
        extern crate std;
        let mut prom = std::vec![0u8; PROM_BYTES as usize];
        prom[..0x800].copy_from_slice(&prom_with_vpstate_v10(&vpstate_v10_header_0x18(1), &[row0]));
        let table = PROM_BYTES as usize - 0x18 - 6;
        prom[0x300 + 0x38..0x300 + 0x3c].copy_from_slice(&(table as u32).to_le_bytes());
        prom[table..table + 0x18].copy_from_slice(&vpstate_v10_header_0x18(1));
        assert_eq!(read_prom_vbios_clocks(prom_reader(&prom)), None);
    }

    /// The `0x17` path is unchanged: rows start at `table + 0x17`.
    #[test]
    fn read_prom_vbios_p0_clocks_keeps_vpstate_v10_header_0x17() {
        let prom = prom_with_vpstate_v10(
            &VPSTATE_V10_HEADER,
            &[[0x0f, 0x00, 0x00, 0x00, 0x00, 0x16, 0x0a]],
        );
        assert_eq!(prom[0x500 + 1], 0x17);
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)).map(|c| c.boost_gpc_khz),
            Some(1_291_000)
        );
    }

    /// A GTX 750 Ti (VBIOS 82.07.32.00.50; header bytes 15/16/17 = 02 00 01) gives the rated
    /// clock next to the boost clock, and NVML's virtual P-state replies carry it in the entry of
    /// "Applications Clocks". Expected values from stock: `0x2080a026` 2039000 kHz for `0x200` and
    /// 2169000 kHz for `0x400`, both twice the GPC clock; printed Applications Clocks 1019 MHz.
    #[test]
    fn maxwell_vpstate_v10_rated_clock_is_the_applications_clock() {
        let mut header = VPSTATE_V10_HEADER;
        (header[15], header[17]) = (2, 1);
        let rows = [
            [0x0f, 0x00, 0x00, 0x00, 0x00, 0x79, 0x08],
            [0x0f, 0x00, 0x00, 0x00, 0x00, 0xf7, 0x07],
            [0x0f, 0x00, 0x00, 0x00, 0x00, 0xf7, 0x07],
        ];
        let prom = prom_with_vpstate_v10(&header, &rows);
        let clocks = read_prom_vbios_clocks(prom_reader(&prom));
        assert_eq!(
            clocks.map(|c| (c.base_gpc_khz, c.boost_gpc_khz)),
            Some((2_039_000 / 2, 2_169_000 / 2))
        );
        let mhz = |p: &[u8], at: usize| u16::from_le_bytes([p[at], p[at + 1]]);
        let mut info = [0u8; 67396];
        assert_eq!(
            perf_vpstates_info_with_clocks(clocks, &mut info),
            status::OK
        );
        assert_eq!((mhz(&info, 0x52), mhz(&info, 0x15a)), (1019, 1084));
        let mut control = [0u8; 34720];
        assert_eq!(
            perf_vpstates_control_with_clocks(clocks, &mut control),
            status::OK
        );
        assert_eq!((mhz(&control, 0x2e), mhz(&control, 0xb6)), (1019, 1084));

        // Each clock stands on its own: a header without one of the rows keeps the other clock.
        for (byte, want) in [(15, (0, 1_084_500)), (16, (1_019_500, 0))] {
            let mut one = header;
            one[byte] = 0xff;
            let prom = prom_with_vpstate_v10(&one, &rows);
            assert_eq!(
                read_prom_vbios_clocks(prom_reader(&prom))
                    .map(|c| (c.base_gpc_khz, c.boost_gpc_khz)),
                Some(want)
            );
        }
    }

    /// A boost row below the rated row keeps its own clock. Stock, executed offline [E] on the image
    /// of a GTX 750 Ti with 2400 MHz in the rated row, answers 2400000 kHz for that row and
    /// 2169000 kHz for the boost row, in `0x2080a0a4` and in `0x2080a026`. With the two row numbers
    /// exchanged instead, `0x2080a0a6` too gives each row its own clock.
    #[test]
    fn maxwell_boost_below_the_rated_clock_is_not_raised() {
        let mut header = VPSTATE_V10_HEADER;
        (header[15], header[17]) = (2, 1);
        let rows = [
            [0x0f, 0x00, 0x00, 0x00, 0x00, 0x79, 0x08],
            [0x0f, 0x00, 0x00, 0x00, 0x00, 0xf7, 0x07],
            [0x0f, 0x00, 0x00, 0x00, 0x00, 0x60, 0x09],
        ];
        let prom = prom_with_vpstate_v10(&header, &rows);
        let clocks = read_prom_vbios_clocks(prom_reader(&prom));
        let mhz = |p: &[u8], at: usize| u16::from_le_bytes([p[at], p[at + 1]]);
        let mut info = [0u8; 67396];
        assert_eq!(
            perf_vpstates_info_with_clocks(clocks, &mut info),
            status::OK
        );
        assert_eq!((mhz(&info, 0x52), mhz(&info, 0x15a)), (1200, 1084));
        let mut control = [0u8; 34720];
        assert_eq!(
            perf_vpstates_control_with_clocks(clocks, &mut control),
            status::OK
        );
        assert_eq!((mhz(&control, 0x2e), mhz(&control, 0xb6)), (1200, 1084));
    }

    /// The answer of `read_prom_max_clocks` in 2x kHz, as stock's `0x2080a06b`. BOOST at 0x600 has the
    /// P8 and the P0 row of a GTX 750 Ti (VBIOS 82.07.32.00.50). CSTEP at 0x700 has a step that is not
    /// for P0, then `steps`: three for P0 and one after them. `change` replaces words.
    fn max_clocks_2x(steps: [u16; 4], change: &[(usize, u16)]) -> Option<(u32, u32)> {
        let mut prom = [0u8; 0x800];
        prom[..0x600].copy_from_slice(&prom_with_pstate40(0x40, 9, &[(7, 405), (15, 2700)]));
        (prom[0x331], prom[0x335]) = (0x06, 0x07);
        prom[0x600..0x606].copy_from_slice(&[0x11, 6, 6, 6, 2, 2]);
        prom[0x700..0x70b].copy_from_slice(&[0x10, 7, 8, 1, 5, 5, 0, 0xe0, 1, 1, 3]);
        let mut words = std::vec![(0x70f, 540)];
        words.extend((0..4).map(|i| (0x714 + 5 * i, steps[i])));
        // Domain and P-state, minimum, maximum; then the parts SYS (4) and XBAR (1): percentage,
        // minimum, maximum.
        for (at, pstate, max) in [(0x606, 7, 810), (0x618, 15, 2613)] {
            let (sys, xbar) = (90 << 8 | 4, 92 << 8 | 1);
            let row = [pstate << 5, 270, max, sys, 1080, 2613, xbar, 1080, 2613];
            words.extend((0..9).map(|i| (at + 2 * i, row[i])));
        }
        for (at, word) in words.iter().chain(change) {
            prom[*at..at + 2].copy_from_slice(&word.to_le_bytes());
        }
        let mut rd = prom_reader(&prom);
        let clocks = read_prom_max_clocks(GM107, |at| Some(rd(at)));
        clocks.map(|c| (c.gpc_khz * 2, c.video_khz * 2))
    }

    const GTX_750_TI_STEPS: [u16; 4] = [2535, 2561, 2587, 2700];
    const LIMIT: usize = 0x61c;
    const SYS_PART: usize = 0x61e;

    /// Expected values: what stock 580.178.04 gives [E]. Both clocks are from its `0x2080a06b`, for
    /// the VBIOS of the GTX 750 Ti and with one value changed. The others are from `_nv050946rm`.
    #[test]
    fn gm107_max_clocks_are_those_of_stock() {
        let ti = GTX_750_TI_STEPS;
        for (steps, change, expected) in [
            (ti, (LIMIT, 2613), (2_587_000, 2_328_300)),
            (
                [2457, 2483, 2509, 2535],
                (LIMIT, 2500),
                (2_483_000, 2_234_700),
            ),
            (ti, (SYS_PART, 80 << 8 | 4), (2_587_000, 2_069_600)),
            (ti, (SYS_PART + 4, 2000), (2_587_000, 2_000_000)),
            (ti, (SYS_PART + 2, 2400), (2_587_000, 2_400_000)),
        ] {
            assert_eq!(max_clocks_2x(steps, &[change]), Some(expected));
        }
        // Then a last step of 2600, and a Gigabyte GTX 750 Ti, a GTX 850M and a Quadro M2000M.
        for (steps, limit, expected) in [
            (ti, 2586, 2_561_000),
            ([2535, 2561, 2600, 2700], 2613, 2_600_000),
            ([2561, 2587, 2613, 2700], 2640, 2_613_000),
            ([2117, 2143, 2169, 2195], 2169, 2_169_000),
            ([2221, 2248, 2274, 2300], 2613, 2_274_000),
        ] {
            let clocks = max_clocks_2x(steps, &[(LIMIT, limit)]);
            assert_eq!(clocks.map(|(gpc, _)| gpc), Some(expected));
        }
    }

    /// Tables that are not in the known form give neither clock.
    #[test]
    fn gm107_max_clocks_refuse_other_tables() {
        for (what, at, word) in [
            ("no BOOST table", 0x330, 0),
            ("no CSTEP table", 0x334, 0),
            ("BOOST outside the VBIOS", 0x332, 0x10),
            ("BOOST version", 0x600, 0x0610),
            ("CSTEP version", 0x700, 0x0711),
            ("no P0 row in BOOST", 0x618, 10 << 5),
            ("two P0 rows in BOOST", 0x606, 15 << 5),
            ("P0 row of another domain", 0x618, 15 << 5 | 1),
            ("no P0 range in CSTEP", 0x707, 7 << 5),
            ("no P0 in the P-state table", 0x406 + 37, 10),
            ("range past the last step", 0x709, 5 << 8 | 1),
            ("empty range", 0x709, 1 << 8 | 3),
            ("steps not in order", 0x714 + 5 * 2, 2561),
            // 2535, 2700, 2587: the second step is already above the limit.
            ("steps above the limit not in order", 0x714 + 5, 2700),
            ("limit below the first step", LIMIT, 2500),
            ("minimum above the maximum", 0x61a, 2600),
            ("no SYS part", SYS_PART, 90 << 8 | 16),
            ("two SYS parts", SYS_PART + 6, 92 << 8 | 4),
            ("SYS percentage 0", SYS_PART, 4),
            ("SYS percentage 101", SYS_PART, 101 << 8 | 4),
            ("SYS minimum above the SYS limit", SYS_PART + 2, 2614),
        ] {
            assert_eq!(
                max_clocks_2x(GTX_750_TI_STEPS, &[(at, word)]),
                None,
                "{what}"
            );
        }
        // A step that does not mean "take the one before" counts only when the limit is inside it.
        let step = (0x714 + 5 * 2 + 2, 1 << 8 | 26);
        assert_eq!(
            max_clocks_2x(GTX_750_TI_STEPS, &[step]),
            Some((2_587_000, 2_328_300))
        );
        assert_eq!(
            max_clocks_2x(GTX_750_TI_STEPS, &[step, (LIMIT, 2586)]),
            None
        );
        assert_eq!(read_prom_max_clocks([0x120, 0], |_| panic!()), None);
        assert_eq!(read_prom_max_clocks(GM107, |_| None), None);
    }

    /// The PROM of a GP10x board for `read_prom_max_clocks`: P0 maxima `(GPC2CLK, SYS2CLK)`, the
    /// factory delta for GPC2CLK in kHz, and `(project and board SKU, chip SKU, build)`. The other
    /// numbers are those of a GTX 1070 (GPC2CLK program 12, SYS2CLK program 26).
    fn gp10x_prom(p0: (u16, u16), delta_khz: i32, board: (&[u8; 8], &[u8; 3], u32)) -> [u8; 0x900] {
        let mut prom = [0u8; 0x900];
        prom[..0x600].copy_from_slice(&prom_with_tokens(
            8,
            &[
                (0x43, 2, 16, 0x280),
                (0x50, 2, 0x9c, 0x300),
                (0x69, 2, 0x46, 0x3b0),
            ],
        ));
        bit_header_at(&mut prom, 0x1b0, 12, 8, 3, true);
        for (at, ptr) in [
            (0x288, 0x400u32),
            (0x28c, 0x600),
            (0x300, 0x480),
            (0x398, 0x5a0),
        ] {
            prom[at..at + 4].copy_from_slice(&ptr.to_le_bytes());
        }
        prom[0x400..0x5e0].fill(0);
        // Clock domains: GPC2CLK, XBAR2CLK, MCLK, SYS2CLK: usage, programs, limits of the delta.
        prom[0x400..0x405].copy_from_slice(&[0x10, 7, 9, 9, 2]);
        for (i, usage, program, limits) in [
            (0, 1, 12, [-400i16, 2400]),
            (1, 2, 25, [0; 2]),
            (2, 1, 7, [-1000, 1000]),
            (3, 2, 26, [0; 2]),
        ] {
            let at = 0x407 + 9 * i;
            prom[at..at + 3].copy_from_slice(&[usage, program, program]);
            prom[at + 3..at + 5].copy_from_slice(&limits[0].to_le_bytes());
            prom[at + 5..at + 7].copy_from_slice(&limits[1].to_le_bytes());
        }
        // P-states: P8, then P0 with nominal, minimum and maximum of nine clocks.
        prom[0x480..0x486].copy_from_slice(&[0x50, 10, 3, 2, 6, 9]);
        (prom[0x48a], prom[0x48a + 57]) = (7, 15);
        for (i, max) in [(0, p0.0), (2, 4004), (3, p0.1)] {
            let at = 0x48a + 57 + 3 + 6 * i;
            prom[at..at + 2].copy_from_slice(&1139u16.to_le_bytes());
            prom[at + 2..at + 6].copy_from_slice(&(1139 | u32::from(max) << 14).to_le_bytes());
        }
        // Clock programs: type and end, then the ratios of XBAR2CLK (1) and SYS2CLK (3).
        prom[0x600..0x608].copy_from_slice(&[0x10, 8, 5, 30, 3, 4, 2, 1]);
        prom[0x608 + 12 * 19..][..14]
            .copy_from_slice(&[0xa0, 0xee, 0x0e, 0, 0, 1, 97, 0, 3, 90, 0, 0xff, 0, 0]);
        prom[0x608 + 26 * 19..][..3].copy_from_slice(&[0x22, 0x59, 0x0d]);
        // Factory deltas: GPC2CLK, MCLK.
        prom[0x5a0..0x5a7].copy_from_slice(&[0x10, 6, 5, 2, 5, 0, 1]);
        prom[0x5a7..0x5ab].copy_from_slice(&delta_khz.to_le_bytes());
        prom[0x3b7..0x3bb].copy_from_slice(&board.2.to_le_bytes());
        prom[0x3e0..0x3e3].copy_from_slice(board.1);
        prom[0x3e4..0x3ec].copy_from_slice(board.0);
        prom
    }

    /// GTX 1070, and GTX 1080 Ti (VBIOS build of an Asus board).
    const GP104: ([u32; 2], (&[u8; 8], &[u8; 3], u32)) =
        ([0x130, 4], (b"G4110010", b"200", 0x0149_5fdb));
    const GP102_TI: ([u32; 2], (&[u8; 8], &[u8; 3], u32)) =
        ([0x130, 2], (b"G6110050", b"350", 0x0149_5fdb));

    fn gp10x_max_mhz(chip: [u32; 2], prom: &[u8]) -> Option<(u32, u32)> {
        let mut rd = prom_reader(prom);
        let clocks = read_prom_max_clocks(chip, |at| Some(rd(at)));
        clocks.map(|c| (c.gpc_khz / 500, c.video_khz / 500))
    }

    /// Expected values: the 2x clocks from stock 580.178.04, run offline [E] with the VBIOS of a GTX
    /// 1070 and of a GTX 1080 Ti, for these P0 maxima and deltas. 3974 and 3569 are also what a GTX
    /// 1060 3GB gave (`0x2080a0a8`; `nvidia-smi`: 1987 and 1784 MHz).
    #[test]
    fn gp10x_max_clocks_are_those_of_stock() {
        for (board, p0, delta_mhz, expected) in [
            (GP104, (3822, 3417), 0, (3822, 3417)),
            (GP104, (3822, 3417), 26, (3847, 3442)),
            (GP104, (3823, 3417), 127, (3948, 3543)),
            (GP104, (3822, 3417), 152, (3974, 3569)),
            (GP104, (3822, 3417), 203, (4024, 3619)),
            (GP104, (3315, 2986), 152, (3467, 3138)),
            (GP104, (3467, 3138), 355, (3822, 3442)),
            (GP104, (3037, 2733), 51, (3088, 2759)),
            (GP102_TI, (3822, 3417), 0, (3822, 3240)),
            (GP102_TI, (3822, 3417), 26, (3847, 3265)),
            (GP102_TI, (3823, 3417), 127, (3948, 3341)),
            (GP102_TI, (3822, 3417), 152, (3974, 3366)),
            (GP102_TI, (3822, 3417), 203, (4024, 3417)),
            (GP102_TI, (3315, 2986), 152, (3467, 3113)),
            (GP102_TI, (3037, 2733), 51, (3088, 2784)),
        ] {
            let prom = gp10x_prom(p0, delta_mhz * 1000, board.1);
            let clocks = gp10x_max_mhz(board.0, &prom);
            assert_eq!(clocks, Some(expected), "{board:?} {p0:?} {delta_mhz}");
        }
        // Stock's `delta / 1000` in `_nv020183rm` goes towards zero.
        for (delta_khz, expected) in [(-500, (3822, 3417)), (152_999, (3974, 3569))] {
            let prom = gp10x_prom((3822, 3417), delta_khz, GP104.1);
            let clocks = gp10x_max_mhz(GP104.0, &prom);
            assert_eq!(clocks, Some(expected), "{delta_khz} kHz");
        }
        // The lower SYS2CLK limit is only for GP102 boards in stock's list, up to a build number.
        for (chip, board, video) in [
            (6, (b"G6110050", b"350", 0x0149_5fdb), 3569),
            (2, (b"G6110050", b"350", 0x015d_87df), 3569),
            (2, (b"G6110050", b"400", 0x0149_5fdb), 3569),
            (2, (b"G6110010", b"350", 0x0149_5fdb), 3569),
            (2, (b"G6110032", b"450", 0x015d_adb2), 3366),
        ] {
            let prom = gp10x_prom((3822, 3417), 152_000, board);
            let clocks = gp10x_max_mhz([0x130, chip], &prom);
            assert_eq!(clocks, Some((3974, video)), "{chip} {board:?}");
        }
    }

    /// Tables that are not in the known form give neither clock, so the replies stay as they were.
    #[test]
    fn gp10x_max_clocks_refuse_other_tables() {
        let good = gp10x_prom((3822, 3417), 152_000, GP104.1);
        for (what, at, byte) in [
            ("no clock domains", 0x289, 0),
            ("no clock programs", 0x28d, 0),
            ("clock programs outside the VBIOS", 0x28e, 0x10),
            ("another clocks HAL", 0x404, 3),
            ("another P-state table", 0x480, 0x40),
            ("no P0", 0x48a + 57, 10),
            ("another clock program table", 0x600, 0x11),
            ("another row size of the programs", 0x602, 6),
            ("SYS2CLK program past the end", 0x603, 26),
            ("SYS2CLK with two programs", 0x407 + 27 + 2, 27),
            ("SYS2CLK is not a slave", 0x407 + 27, 1),
            ("another type of GPC2CLK program", 0x608 + 12 * 19, 0xa1),
            ("another type of SYS2CLK program", 0x608 + 26 * 19, 0x21),
            ("no ratio for SYS2CLK", 0x608 + 12 * 19 + 8, 4),
            ("ratio 0", 0x608 + 12 * 19 + 9, 0),
            ("ratio 101", 0x608 + 12 * 19 + 9, 101),
            ("another table of factory deltas", 0x5a0, 0x20),
        ] {
            let mut prom = good;
            prom[at] = byte;
            assert_eq!(gp10x_max_mhz([0x130, 4], &prom), None, "{what}");
        }
        // All rows of a table must be inside the VBIOS, also those that are not used: the P-state
        // table and the clock programs at the end of it, then with one row more in the count.
        let end = PROM_BYTES as usize;
        for (ptr, from, size) in [(0x300, 0x480, 10 + 2 * 57), (0x28c, 0x600, 8 + 30 * 19)] {
            let at = end - size;
            let mut prom = std::vec![0; end];
            prom[..0x900].copy_from_slice(&good);
            prom[at..].copy_from_slice(&good[from..from + size]);
            prom[ptr..ptr + 4].copy_from_slice(&(at as u32).to_le_bytes());
            let clocks = gp10x_max_mhz([0x130, 4], &prom);
            assert_eq!(clocks, Some((3974, 3569)), "{at:#x}");
            prom[at + 3] += 1;
            assert_eq!(gp10x_max_mhz([0x130, 4], &prom), None, "{at:#x}");
        }
        for chip in [[0x130, 0], [0x130, 5], [0x130, 9], [0x140, 0]] {
            assert_eq!(read_prom_max_clocks(chip, |_| panic!()), None);
        }
        // Any one failed read gives no value.
        let read = |fail: u32| {
            let (mut rd, mut reads) = (prom_reader(&good), 0);
            let clocks = read_prom_max_clocks([0x130, 4], |at| {
                reads += 1;
                (reads != fail).then(|| rd(at))
            });
            (clocks.is_some(), reads)
        };
        let (true, reads) = read(0) else { panic!() };
        for fail in 1..=reads {
            assert!(!read(fail).0, "read {fail} of {reads}");
        }
    }

    /// The answer of `run` with no failed read, then with each of its reads failed in turn.
    fn with_each_failed_read<T>(
        prom: &[u8],
        run: impl Fn(&mut dyn FnMut(u64) -> Option<u32>) -> T,
    ) -> std::vec::Vec<T> {
        let mut rd = prom_reader(prom);
        let mut answers = std::vec::Vec::new();
        let mut total = 0;
        while answers.len() <= total {
            let (fail, mut reads) = (answers.len(), 0);
            answers.push(run(&mut |at| {
                reads += 1;
                (reads != fail).then(|| rd(at))
            }));
            if fail == 0 {
                total = reads;
            }
        }
        answers
    }

    /// Checks `try_read_prom_vbios_clocks` with each read failed. Its steps are the start of the image,
    /// P0, Factory OC, and the boost and the rated clock of the Virtual P-state Table 1.0; `expected` has
    /// the answer for a failure in each of them, then the answer without one.
    fn check_failed_clock_reads(prom: &[u8], expected: [Option<VbiosP0Clocks>; 6]) {
        fn count<T>(prom: &[u8], run: impl Fn(&mut dyn FnMut(u64) -> Option<u32>) -> T) -> usize {
            with_each_failed_read(prom, run).len() - 1
        }
        let start = count(prom, |rd| open_clock_image(rd, true).is_ok());
        let vpstate = |clock| {
            count(prom, |rd| {
                let mut image = open_clock_image(rd, true).ok()?;
                vpstate_v10_khz(&mut image, clock).ok()
            })
        };
        let mut steps = [
            start,
            count(prom, |rd| try_read_prom_vbios_p0_clocks(rd)) - start,
            count(prom, |rd| try_read_prom_vbios_factory_oc(rd)) - start,
            vpstate(VpstateV10Clock::Boost) - start,
            vpstate(VpstateV10Clock::Rated) - start,
        ]
        .into_iter()
        .enumerate()
        .flat_map(|(step, reads)| std::iter::repeat_n(step, reads));
        let answers = with_each_failed_read(prom, |rd| try_read_prom_vbios_clocks(rd));
        assert_eq!(answers[0], expected[5]);
        for (read, answer) in answers.iter().enumerate().skip(1) {
            let step = steps.next().unwrap();
            assert_eq!(*answer, expected[step], "read {read}, step {step}");
        }
        assert_eq!(steps.next(), None);
    }

    /// A failed read costs P0 only where P0 is read: not in the factory overclock (GTX 1070 numbers of
    /// [`gp10x_prom`]: 1911 MHz, with the delta 1987 MHz).
    #[test]
    fn a_failed_factory_oc_read_keeps_the_pascal_p0_clocks() {
        let mut prom = gp10x_prom((3822, 3417), 152_000, GP104.1);
        prom[0x338..0x33c].copy_from_slice(&0x850u32.to_le_bytes());
        // Virtual P-states: row 0 rated, row 1 the others; GPC2CLK and MCLK are clocks 0 and 2.
        prom[0x850..0x85c].copy_from_slice(&[0x20, 12, 1, 2, 4, 4, 0, 1, 1, 0, 0, 1]);
        for (at, mhz) in [(0x85c, [3012u32, 0, 4004]), (0x86d, [3366, 0, 0])] {
            prom[at] = 0x0f;
            for (clock, mhz) in mhz.iter().enumerate() {
                prom[at + 1 + 4 * clock..][..4].copy_from_slice(&mhz.to_le_bytes());
            }
        }
        let p0 = VbiosP0Clocks {
            base_gpc_khz: 1_506_000,
            boost_gpc_khz: 1_683_000,
            cuda_max_gpc_khz: 1_683_000,
            p0_gpc_max_khz: 1_911_000,
            p0_mclk_khz: 4_004_000,
        };
        let full = Some(VbiosP0Clocks {
            p0_gpc_max_khz: 1_987_000,
            ..p0
        });
        // This board has no Virtual P-state Table 1.0, so nothing is lost there.
        check_failed_clock_reads(&prom, [None, None, Some(p0), full, full, full]);
        // A P-state table without the clock of the graphics or the memory is not used, so its rows are
        // not read. The Virtual P-states then give all but the P0 maximum.
        for clocks in [0, 2] {
            prom[0x485] = clocks;
            let mut rd = prom_reader(&prom);
            let answer =
                try_read_prom_vbios_p0_clocks(|at| (at & 0xf_ffff != 0x488).then(|| rd(at)));
            assert_eq!(
                answer,
                Some(VbiosP0Clocks {
                    p0_gpc_max_khz: 0,
                    ..p0
                }),
                "{clocks} clocks"
            );
        }
    }

    /// A Virtual P-state header of 11 bytes has no CUDA_MAX row, and the byte after it is not read: its failure
    /// does not cost the factory overclock.
    #[test]
    fn a_short_vpstate_header_keeps_the_factory_boost() {
        let mut prom = gp10x_prom((3822, 3417), 0, GP104.1);
        // Factory targets: none for the base clock, 1750 MHz for boost.
        prom[0x5a5] = 2;
        prom[0x5b5] = 1;
        prom[0x5b6..0x5ba].copy_from_slice(&3_500_000u32.to_le_bytes());
        prom[0x338..0x33c].copy_from_slice(&0x850u32.to_le_bytes());
        for (header, unread, distinct) in [
            // CUDA_MAX has row 0, TURBO_BOOST row 1; then both have row 1.
            (&[0x20, 12, 1, 2, 4, 4, 0, 1, 1, 0, 0, 0][..], None, true),
            (&[0x20, 12, 1, 2, 4, 4, 0, 1, 1, 0, 0, 1], None, false),
            (&[0x20, 11, 1, 2, 4, 4, 0, 1, 1, 0, 0], Some(0x858), false),
            // No clock domains: the P-state byte of the row is not needed.
            (
                &[0x20, 12, 1, 2, 4, 0, 0, 1, 1, 0, 0, 0],
                Some(0x85c),
                false,
            ),
        ] {
            prom[0x850..0x8a0].fill(0);
            prom[0x850..][..header.len()].copy_from_slice(header);
            for row in 0..2 {
                let at = 0x850 + header.len() + 17 * row;
                prom[at] = 0x0f;
                prom[at + 1..at + 5].copy_from_slice(&3012u32.to_le_bytes());
            }
            let mut rd = prom_reader(&prom);
            let overlay = try_read_prom_vbios_factory_oc(|addr| {
                (Some(addr & 0xf_ffff) != unread).then(|| rd(addr))
            });
            let overlay = overlay.unwrap();
            assert_eq!(overlay.boost_gpc_khz, Some(1_750_000));
            assert_eq!(overlay.preserve_cuda_max, distinct, "{header:?}");
        }
    }

    /// On Maxwell each of the memory, the boost and the rated clock is lost on its own. The rows are those
    /// of a GTX 750 Ti (2169, 2039 and 2039 MHz, rated row 2, boost row 0).
    #[test]
    fn a_failed_read_costs_only_its_own_maxwell_clock() {
        let mut prom = prom_with_pstate40(0x40, 9, &[(7, 405), (15, 2700)]);
        prom[0x338..0x33c].copy_from_slice(&0x500u32.to_le_bytes());
        let mut header = VPSTATE_V10_HEADER;
        header[5] = 3;
        header[15..18].copy_from_slice(&[2, 0, 1]);
        prom[0x500..0x517].copy_from_slice(&header);
        for (row, mhz) in [2169u16, 2039, 2039].iter().enumerate() {
            let at = 0x517 + 7 * row;
            prom[at..at + 7].fill(0);
            prom[at] = 0x0f;
            prom[at + 5..at + 7].copy_from_slice(&mhz.to_le_bytes());
        }
        let clocks = |base_gpc_khz, boost_gpc_khz, p0_mclk_khz| {
            Some(VbiosP0Clocks {
                base_gpc_khz,
                boost_gpc_khz,
                cuda_max_gpc_khz: 0,
                p0_gpc_max_khz: 0,
                p0_mclk_khz,
            })
        };
        let full = clocks(1_019_500, 1_084_500, 2_700_000);
        check_failed_clock_reads(
            &prom,
            [
                None,
                clocks(1_019_500, 1_084_500, 0),
                full,
                clocks(1_019_500, 0, 2_700_000),
                clocks(0, 1_084_500, 2_700_000),
                full,
            ],
        );
    }

    /// Header byte 23 of the Virtual P-state Table 1.0 names the row of "Max Customer Boost". Whether
    /// there is one is that of stock's `0x2080a0a4` (byte 0x3f is not `0xff`), executed offline [E] for
    /// the image of a GTX 750 Ti (`0x17` header) and copies with a `0x18` header.
    #[test]
    fn gm107_customer_boost_follows_the_vpstate_header() {
        let read = |header: &[u8], chip| {
            let mut row = [0x0f, 0, 0, 0, 0, 0xf7, 0x07];
            let used = [row, row, row];
            row[0] = 0xff;
            let prom = prom_with_vpstate_v10(header, &[used[0], used[1], used[2], row]);
            let mut rd = prom_reader(&prom);
            read_prom_no_customer_boost(chip, |at| Some(rd(at)))
        };
        assert_eq!(read(&VPSTATE_V10_HEADER, GM107), Some(true));
        for (row, none) in [
            (0xff, true),
            (1, false),
            (2, false),
            (3, true),
            (0x20, true),
        ] {
            let mut header = vpstate_v10_header_0x18(16);
            header[23] = row;
            assert_eq!(read(&header, GM107), Some(none), "{row:#x}");
        }
        // Byte 23 is read only when the header has it: here its word, 0x514, cannot be read.
        for (header, none) in [
            (&VPSTATE_V10_HEADER[..], Some(true)),
            (&vpstate_v10_header_0x18(16)[..], None),
        ] {
            let prom = prom_with_vpstate_v10(header, &[]);
            let mut rd = prom_reader(&prom);
            let answer =
                read_prom_no_customer_boost(GM107, |at| (at != PROM_BASE + 0x514).then(|| rd(at)));
            assert_eq!(answer, none, "{:#x}", header[1]);
        }
        // Another header, another chip and a failed read keep the old answer.
        let mut header = VPSTATE_V10_HEADER;
        header[1] = 0x16;
        assert_eq!(read(&header, GM107), None);
        assert_eq!(read(&VPSTATE_V10_HEADER, [0x110, 8]), None);
        assert_eq!(read_prom_no_customer_boost(GM107, |_| None), None);
    }

    #[test]
    fn pascal_customer_boost_follows_vpstate_v20_byte_11() {
        const GP104: [u32; 2] = [0x130, 4];
        const GP108: [u32; 2] = [0x130, 8];
        let image = |vhsz: u8, cuda_idx: u8, row1_pstate: u8, vbcnt: u8| {
            let mut prom = prom_with_pstate40(0x50, 4, &[(0x0f, 0x0438)]);
            prom[0x338..0x33c].copy_from_slice(&0x0440u32.to_le_bytes());
            let mut hdr = [0xffu8; 18];
            hdr[0] = 0x20;
            hdr[1] = vhsz;
            hdr[2] = 1; // vbsz
            hdr[3] = vbcnt;
            hdr[4] = 4; // vcsz
            hdr[5] = 2; // vccnt (stride = 9)
            hdr[6] = 0; // rated
            hdr[7] = 1; // turbo
            hdr[8] = 0; // boost
            hdr[11] = cuda_idx;
            let len = usize::from(vhsz);
            prom[0x440..0x440 + len].copy_from_slice(&hdr[..len]);
            let row0 = 0x440 + len;
            prom[row0] = 0x0f;
            prom[row0 + 9] = row1_pstate;
            prom
        };
        let eval = |chip, prom: &[u8]| {
            let mut rd = prom_reader(prom);
            read_prom_no_customer_boost(chip, |at| Some(rd(at)))
        };
        // GP108 GT 1030 shape: byte 11 == 0xff -> no customer boost.
        assert_eq!(eval(GP108, &image(18, 0xff, 0x0f, 2)), Some(true));
        // Short 11-byte header omitting byte 11 -> no customer boost.
        assert_eq!(eval(GP108, &image(11, 0x01, 0x0f, 2)), Some(true));
        // GP104 Quadro P4000 shape: byte 11 == 1 pointing at P0 row -> customer boost present.
        assert_eq!(eval(GP104, &image(18, 1, 0x0f, 2)), Some(false));
        // Version 0x21 header with valid P-state boundaries (0x01 and 0x0f) -> present;
        // out-of-range P-state bytes (0x00 and 0x10) -> absent.
        let mut v21 = image(18, 1, 0x01, 2);
        v21[0x440] = 0x21;
        assert_eq!(eval(GP104, &v21), Some(false));
        v21[0x440 + 18 + 9] = 0x0f;
        assert_eq!(eval(GP104, &v21), Some(false));
        v21[0x440 + 18 + 9] = 0x00;
        assert_eq!(eval(GP104, &v21), Some(true));
        v21[0x440 + 18 + 9] = 0x10;
        assert_eq!(eval(GP104, &v21), Some(true));
        // byte 11 == 1 pointing at inactive (0xff) row -> no customer boost.
        assert_eq!(eval(GP104, &image(18, 1, 0xff, 2)), Some(true));
        // Out-of-range row index -> no customer boost.
        assert_eq!(eval(GP104, &image(18, 2, 0x0f, 2)), Some(true));
        // Entry past PROM end -> None.
        let mut trunc = prom_with_pstate40(0x50, 4, &[(0x0f, 0x0438)]);
        let at = PROM_BYTES as usize - 18;
        trunc[0x338..0x33c].copy_from_slice(&(at as u32).to_le_bytes());
        let mut big = std::vec![0u8; PROM_BYTES as usize];
        big[..trunc.len()].copy_from_slice(&trunc);
        big[at..at + 12].copy_from_slice(&[0x20, 18, 1, 2, 4, 2, 0, 1, 0, 0xff, 0xff, 1]);
        assert_eq!(eval(GP104, &big), None);
        // Truncated row near PROM_BYTES - 1 whose first byte is 0x0f must still fail closed (None).
        let mut partial = std::vec![0u8; PROM_BYTES as usize];
        partial[..trunc.len()].copy_from_slice(&trunc);
        let pat = PROM_BYTES as usize - 19; // header ends at PROM_BYTES - 1, row 0 starts at PROM_BYTES - 1
        partial[0x338..0x33c].copy_from_slice(&(pat as u32).to_le_bytes());
        partial[pat..pat + 12].copy_from_slice(&[0x20, 18, 1, 1, 4, 2, 0, 1, 0, 0xff, 0xff, 0]);
        partial[PROM_BYTES as usize - 1] = 0x0f;
        assert_eq!(eval(GP104, &partial), None);
        // GP100 and read failure stay None.
        assert_eq!(eval([0x130, 0], &image(18, 1, 0x0f, 2)), None);
        assert_eq!(read_prom_no_customer_boost(GP104, |_| None), None);
    }

    /// Which Virtual P-state Tables fill Perf's container on Pascal and GV100. Every `Some` of a row with a
    /// table is the outcome of stock's own parser (`_nv013055rm` for `0x20`, `_nv013054rm` for `0x21`), run
    /// under Unicorn on the same table: whether it calls the container's insert [E].
    #[test]
    fn vpstate_presence_follows_the_stock_parsers() {
        const GP104: [u32; 2] = [0x130, 4];
        // A P-state table at 0x400 and the table under test at 0x440.
        let image = |table: &[u8]| {
            let mut prom = prom_with_pstate40(0x50, 4, &[(0x0f, 0x0438)]);
            prom[0x338..0x33c].copy_from_slice(&0x0440u32.to_le_bytes());
            prom[0x440..0x440 + table.len()].copy_from_slice(table);
            prom
        };
        // Two 4-byte clocks a row.
        let table = |version: u8, header: u8, pstates: &[u8]| {
            let mut bytes = std::vec![version, header, 1, pstates.len() as u8, 4, 2];
            bytes.resize(usize::from(header), 0);
            for &pstate in pstates {
                bytes.extend([pstate, 0x10, 0x27, 0, 0, 0x10, 0x27, 0, 0]);
            }
            bytes
        };
        let read = |prom: &[u8], arch| {
            let mut rd = prom_reader(prom);
            read_prom_has_vpstates(arch, |at| Some(rd(at)))
        };
        for (version, header, pstates, want) in [
            (0x20, 11, &[0x0f][..], true),
            (0x20, 10, &[0x0f], false),
            (0x20, 12, &[0, 0x10, 0xff], false),
            (0x20, 12, &[0, 0xff, 1], true),
            (0x20, 12, &[], false),
            (0x20, 0x16, &[8], true),
            (0x20, 0x18, &[8], true),
            (0x21, 0x16, &[0x0f], false),
            (0x21, 0x17, &[0x0f], true),
            (0x21, 0x17, &[0, 0x10], false),
            (0x21, 0x18, &[0xff, 8], true),
            // `_nv000271rm` hands no other version to a parser [A].
            (0x10, 0x17, &[0x0f], false),
            (0x40, 0x17, &[0x0f], false),
        ] {
            let prom = image(&table(version, header, pstates));
            let name = (version, header, pstates);
            assert_eq!(read(&prom, GP104), Some(want), "{name:x?}");
            assert_eq!(read(&prom, [0x140, 0]), Some(want), "{name:x?}");
            for arch in [[0x110, 7], [0x120, 4], [0x160, 2]] {
                assert_eq!(read(&prom, arch), None, "{name:x?} {arch:x?}");
            }
        }
        let good = table(0x20, 12, &[0x0f]);
        let mut no_base = good.clone();
        no_base[2] = 0;
        assert_eq!(read(&image(&no_base), GP104), Some(false));
        for size in 0..4 {
            let mut short = good.clone();
            short[4] = size;
            assert_eq!(read(&image(&short), GP104), Some(false), "{size}");
        }
        let mut no_clocks = good.clone();
        no_clocks[5] = 0;
        assert_eq!(read(&image(&no_clocks), GP104), None);
        // No table: stock's `_nv060072rm` finds no pointer.
        let mut prom = image(&good);
        prom[0x338..0x33c].fill(0);
        assert_eq!(read(&prom, GP104), Some(false));
        // No P-state table, no VBIOS, and any one failed read: not known.
        let mut prom = image(&good);
        prom[0x300..0x304].fill(0);
        assert_eq!(read(&prom, GP104), None);
        assert_eq!(read(&[0; 0x600], GP104), None);
        let prom = image(&good);
        // Row metadata at 0x44c, then clock words spanning 0x44d..0x455.
        for at in [0x1b0, 0x338, 0x440, 0x44c, 0x450, 0x454] {
            let mut rd = prom_reader(&prom);
            let answer =
                read_prom_has_vpstates(GP104, |addr| (addr != PROM_BASE + at).then(|| rd(addr)));
            assert_eq!(answer, None, "{at:#x}");
        }
    }

    /// `0x2080a080` `+0x0c` and `0x20808542` of a GTX 750 Ti: 0x0f and 0x68 in the recording of
    /// stock 580.178.04 [O], and in its handlers executed offline [E]. The header bytes are those of
    /// that card (row 2 rated, row 0 boost, row 1, a `0x17` header), and `NV_THERM_USE_A` is its
    /// 0x268.
    #[test]
    fn gm107_perf_points_and_thermal_events_follow_the_board() {
        let row = [0x0f, 0, 0, 0, 0, 0xf7, 0x07];
        let mut header = VPSTATE_V10_HEADER;
        (header[15], header[16], header[17]) = (2, 0, 1);
        let points = |header: &[u8]| {
            let prom = prom_with_vpstate_v10(header, &[row, row, row, row]);
            let mut rd = prom_reader(&prom);
            read_prom_perf_points(GM107, |at| Some(rd(at)))
        };
        assert_eq!(points(&header), Some(0x0f));
        header[16] = 0xff;
        assert_eq!(points(&header), Some(0x0d));
        let mut long = vpstate_v10_header_0x18(4);
        (long[15], long[16], long[17], long[23]) = (2, 0, 1, 3);
        assert_eq!(points(&long), Some(0x1f));

        let events = |chip, value| {
            pre_gsp_thermal_events(chip, |at| (at == EVENT_USE).then_some(value).flatten())
        };
        assert_eq!(events(GM107, Some(0x268)), Some(0x68));
        assert_eq!(events([0x110, 8], Some(0x268)), Some(0x68));
        assert_eq!(events([0x120, 4], Some(0x268)), Some(0x268));
        assert_eq!(events([0x130, 0], Some(0x186e)), Some(0x004c_3406));
        assert_eq!(events([0x130, 4], Some(0x186e)), Some(0x004c_3406));
        assert_eq!(events([0x130, 4], Some(0x0000)), Some(0x004c_0000));
        assert_eq!(events([0x140, 0], Some(0x186c)), Some(0x00cc_3404));
        assert_eq!(events([0x140, 0], Some(0x186e)), Some(0x00cc_3406));
        for bad in [None, Some(u32::MAX), Some(0xbadf_1100)] {
            assert_eq!(events(GM107, bad), None);
            assert_eq!(events([0x130, 4], bad), None);
        }
        assert_eq!(
            pre_gsp_thermal_events([0x160, 2], |_| panic!(
                "unsupported chip must not read BAR0"
            )),
            None
        );

        let mut params = [0xa5u8; 504];
        assert_eq!(thermal_event_stats(Some(0x68), &mut params), status::OK);
        assert_eq!(get(&params, 0), 0x68);
        assert!(params[4..].iter().all(|&byte| byte == 0));
        assert_eq!(thermal_event_stats(None, &mut params), status::OK);
        assert_eq!(get(&params, 0), 0x00cc_3404);
        for (points, want) in [(Some(0x0f), 0x0f), (None, 0x3f)] {
            let mut params = [0xa5u8; 52];
            assert_eq!(
                perf_current_clocks_throttle_reasons(points, &mut params),
                status::OK
            );
            let words = [0, 4, 8, 12, 16].map(|at| get(&params, at));
            assert_eq!(words, [0xff, 0x3f, 0x20, want, 0x3f]);
        }
    }

    /// Maxwell's Virtual P-state Table 1.0 supplies the 0x200 and 0x400 clocks on its own; the
    /// other fields stay 0 (not provided) for the caller's architecture defaults.
    #[test]
    fn read_prom_vbios_p0_clocks_reads_maxwell_vpstate_v10_boost() {
        let prom = prom_with_vpstate_v10(
            &VPSTATE_V10_HEADER,
            &[
                [0x0f, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x07],
                [0x0f, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x01],
            ],
        );
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)),
            Some(VbiosP0Clocks {
                base_gpc_khz: 901_500,
                boost_gpc_khz: 901_500,
                cuda_max_gpc_khz: 0,
                p0_gpc_max_khz: 0,
                p0_mclk_khz: 0,
            })
        );

        // A Tesla M10 header (30 entries, other slots 0xff) also names entry 0; the entry
        // bytes here are synthetic.
        let thirty: [u8; 0x17] = [
            0x10, 0x17, 0x05, 0x02, 0x01, 0x1e, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0x00, 0x00, 0x00, 0xff, 0xff, 0x00, 0xff, 0xff,
        ];
        let prom = prom_with_vpstate_v10(
            &thirty,
            &[
                [0x0f, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x07],
                [0x0f, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x01],
            ],
        );
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)).map(|c| c.boost_gpc_khz),
            Some(901_500)
        );

        // On the measured GTX 750 Ti (bytes 15/16/17 = 02 00 01), byte-16 row 0 resolves to
        // entry 0 (stock CLOCK_RATE 1084500), not the byte-17 BASE entry.
        let mut second = VPSTATE_V10_HEADER;
        second[15] = 2;
        second[17] = 1;
        let prom = prom_with_vpstate_v10(
            &second,
            &[
                [0x0f, 0x00, 0x00, 0x00, 0x00, 0x79, 0x08], // 2169
                [0x0f, 0x00, 0x00, 0x00, 0x00, 0xf7, 0x07], // 2039
            ],
        );
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)).map(|c| c.boost_gpc_khz),
            Some(1_084_500)
        );

        // Quadro M2000M (10de:13b0, Dell 1028:06d9), VBIOS 82.07.8F.00.1B. Source:
        // ruckc's ROM slice and SHA-256 in nvdriver issue #1337, comment 7640719623.
        // The supplied 44-byte slice has an 80-row header and three populated rows; rows 3..79
        // are the reported 0xff placeholders. The full table SHA-256 is
        // c6fc55826a167d30723ace5247e4fdf671fe105bfa3047dc64998af504a9c2fd.
        let m2000m: [u8; 0x17] = [
            0x10, 0x17, 0x05, 0x02, 0x01, 0x50, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff,
            0xff, 0x01, 0x00, 0x01, 0xff, 0xff, 0x00, 0xff, 0x02,
        ];
        let mut rows = [[0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]; 80];
        rows[0] = [0x0f, 0x00, 0x00, 0x00, 0x00, 0xe2, 0x08]; // 2274 => 1,137,000 kHz
        rows[1] = [0x0f, 0x00, 0x00, 0x00, 0x00, 0x94, 0x08]; // 2196 => 1,098,000 kHz
        rows[2] = [0x0f, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x01]; // 270 => 135,000 kHz
        let prom = prom_with_vpstate_v10(&m2000m, &rows);
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)).map(|c| c.boost_gpc_khz),
            Some(1_137_000)
        );
        for (row, expected_khz) in [(1, 1_098_000), (2, 135_000)] {
            let mut selected = m2000m;
            selected[16] = row;
            let prom = prom_with_vpstate_v10(&selected, &rows);
            assert_eq!(
                read_prom_vbios_clocks(prom_reader(&prom)).map(|c| c.boost_gpc_khz),
                Some(expected_khz)
            );
        }
    }

    /// An absent/out-of-range row, invalid P-state byte and clock outside the GPU range leave
    /// the table unusable.
    #[test]
    fn read_prom_vbios_p0_clocks_rejects_unusable_maxwell_vpstate_v10() {
        // Bytes 15 and 16 = 0xff (no key for 0x200 and 0x400).
        let mut no_index = VPSTATE_V10_HEADER;
        no_index[15..17].fill(0xff);
        let prom = prom_with_vpstate_v10(&no_index, &[[0x0f, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x07]]);
        assert_eq!(read_prom_vbios_clocks(prom_reader(&prom)), None);

        // Row 1 resolves directly, while the skipped/placeholder row 0 still counts in index.
        let mut second_row = VPSTATE_V10_HEADER;
        second_row[16] = 1;
        let prom = prom_with_vpstate_v10(
            &second_row,
            &[
                [0xff, 0x00, 0x00, 0x00, 0x00, 0, 0],
                [0x0f, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x01],
            ],
        );
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)).map(|c| c.boost_gpc_khz),
            Some(135_000)
        );

        // A key outside the available row count is also rejected.
        let mut out_of_range = VPSTATE_V10_HEADER;
        out_of_range[5] = 1;
        out_of_range[15..17].fill(5);
        let prom =
            prom_with_vpstate_v10(&out_of_range, &[[0x0f, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x07]]);
        assert_eq!(read_prom_vbios_clocks(prom_reader(&prom)), None);

        // Rows with P-state 0 or 0x10 are not registered; 0xff is a skipped placeholder.
        for pstate in [0x00, 0x10, 0xff] {
            let prom = prom_with_vpstate_v10(
                &VPSTATE_V10_HEADER,
                &[[pstate, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x07]],
            );
            assert_eq!(read_prom_vbios_clocks(prom_reader(&prom)), None);
        }

        // Clocks of 0 kHz and of 16_383 * 500 kHz are outside 100 MHz..=3.5 GHz.
        for clock in [[0x00, 0x00], [0xff, 0xff]] {
            let mut low = VPSTATE_V10_HEADER;
            low[5] = 1;
            let prom =
                prom_with_vpstate_v10(&low, &[[0x0f, 0x00, 0x00, 0x00, 0x00, clock[0], clock[1]]]);
            assert_eq!(read_prom_vbios_clocks(prom_reader(&prom)), None);
        }

        // A P-state 5.0 table keeps the 1.0 path off.
        let mut prom = prom_with_vpstate_v10(
            &VPSTATE_V10_HEADER,
            &[[0x0f, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x07]],
        );
        prom[0x300] = 0x00;
        prom[0x301] = 0x06;
        prom[0x600] = 0x50;
        assert_eq!(read_prom_vbios_clocks(prom_reader(&prom)), None);
    }

    /// The memory clock decoder never touches the Virtual P-state 1.0 table, so a failed page
    /// fetch for that table cannot discard the memory clock; the combined reader reports both.
    #[test]
    fn read_prom_vbios_p0_clocks_leaves_maxwell_vpstate_v10_unread() {
        let mut prom = prom_with_pstate40(0x40, 9, &[(0x0f, 900)]);
        prom[0x300 + 0x38..0x300 + 0x3c].copy_from_slice(&0x0500u32.to_le_bytes());
        prom[0x500..0x517].copy_from_slice(&VPSTATE_V10_HEADER);
        prom[0x517..0x51e].copy_from_slice(&[0x0f, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x07]);

        let mut table_read = false;
        let mut rd = prom_reader(&prom);
        let clocks = read_prom_vbios_p0_clocks(|addr| {
            table_read |= (PROM_BASE + 0x500..PROM_BASE + 0x51e).contains(&addr);
            rd(addr)
        });
        assert!(!table_read);
        assert_eq!(
            clocks.map(|c| (c.boost_gpc_khz, c.p0_mclk_khz)),
            Some((0, 900_000))
        );
        assert_eq!(
            read_prom_vbios_clocks(prom_reader(&prom)).map(|c| (c.boost_gpc_khz, c.p0_mclk_khz)),
            Some((901_500, 900_000))
        );
    }

    #[test]
    fn cached_prom_page_caches_valid_and_skips_failed_page_retries() {
        let mut buf = [0u8; 4096];
        let mut cache = CachedPromPage::new(&mut buf);
        let mut calls = 0u32;

        // Out-of-range reads do not invoke fetch_page.
        assert_eq!(
            cache.read32(PROM_BASE - 4, |_, _| {
                calls += 1;
                true
            }),
            0
        );
        assert_eq!(
            cache.read32(PROM_BASE + u64::from(PROM_BYTES), |_, _| {
                calls += 1;
                true
            }),
            0
        );
        assert_eq!(calls, 0);

        // A failing page-0 read is recorded and not retried across scanned offsets.
        let mut rd_fail = |addr: u64| {
            cache.read32(addr, |_pg, _dst| {
                calls += 1;
                false
            })
        };
        assert_eq!(read_prom_bios_version(&mut rd_fail), None);
        assert_eq!(calls, 1);

        // A subsequent valid page-1 read succeeds and caches across multiple words.
        calls = 0;
        assert_eq!(
            cache.read32(PROM_BASE + 0x1000, |pg, dst| {
                calls += 1;
                assert_eq!(pg, 0x1000);
                dst[0..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
                dst[4..8].copy_from_slice(&0x9abc_def0u32.to_le_bytes());
                true
            }),
            0x1234_5678
        );
        assert_eq!(
            cache.read32(PROM_BASE + 0x1004, |_, _| {
                calls += 1;
                true
            }),
            0x9abc_def0
        );
        assert_eq!(calls, 1);

        // Page 0 remains marked as failed until another page fails.
        assert_eq!(
            cache.read32(PROM_BASE + 0x10, |_, _| {
                calls += 1;
                true
            }),
            0
        );
        assert_eq!(calls, 1);
        assert!(cache.take_read_failure());
        assert!(!cache.take_read_failure());
    }

    #[test]
    fn cached_prom_page_invalidates_prior_page_when_next_fetch_fails() {
        let mut buf = [0u8; 4096];
        let mut cache = CachedPromPage::new(&mut buf);

        assert_eq!(
            cache.read32(PROM_BASE, |pg, dst| {
                assert_eq!(pg, 0);
                dst[0..4].copy_from_slice(&0x1122_3344u32.to_le_bytes());
                true
            }),
            0x1122_3344
        );
        assert!(!cache.take_read_failure());

        // A failing page-1 fetch that mutates `dst` must invalidate cached page 0
        // and record the read failure.
        assert_eq!(
            cache.read32(PROM_BASE + 0x1000, |pg, dst| {
                assert_eq!(pg, 0x1000);
                dst[0..4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
                false
            }),
            0
        );
        assert!(cache.take_read_failure());

        let mut refetched_page0 = false;
        assert_eq!(
            cache.read32(PROM_BASE, |pg, dst| {
                assert_eq!(pg, 0);
                refetched_page0 = true;
                dst[0..4].copy_from_slice(&0x1122_3344u32.to_le_bytes());
                true
            }),
            0x1122_3344
        );
        assert!(refetched_page0);
        assert!(!cache.take_read_failure());
    }

    #[test]
    fn gsp_pmgr_legacy_policy_remap_targets_legacy_rtp_only() {
        // AD106M / mobile Ada: boot telemetry found policy 0x08, then try 0x03 fallback.
        assert_eq!(
            gsp_pmgr_legacy_policy_remap_candidates(0x2080_e61e, 12, 0x01, Some(0x08)),
            [Some(0x08), Some(0x03), None]
        );
        // Paired ARB_INPUT_GET (nvmlDeviceGetPowerManagementLimit) also hardcodes 0x01.
        assert_eq!(
            gsp_pmgr_legacy_policy_remap_candidates(0x2080_a61d, 12, 0x01, Some(0x00)),
            [Some(0x00), Some(0x08), Some(0x03)]
        );
        // Without boot discovery, still falls back to [0x08, 0x03].
        assert_eq!(
            gsp_pmgr_legacy_policy_remap_candidates(0x2080_e61e, 12, 0x01, None),
            [Some(0x08), Some(0x03), None]
        );
        // Explicit non-0x01 policies, wrong commands, or short buffers are untouched.
        assert_eq!(
            gsp_pmgr_legacy_policy_remap_candidates(0x2080_e61e, 12, 0x08, Some(0x08)),
            [None, None, None]
        );
        assert_eq!(
            gsp_pmgr_legacy_policy_remap_candidates(0x2080_a61f, 8, 0x01, Some(0x08)),
            [None, None, None]
        );
        assert_eq!(
            gsp_pmgr_legacy_policy_remap_candidates(0x2080_e61e, 8, 0x01, Some(0x08)),
            [None, None, None]
        );
    }

    /// A PROM with one BIT `'P'` v2 token of `token_size` bytes at `0x200` whose dwords 26, 27
    /// and 28 point at the rail, device and policy tables. The table bytes are the headers and
    /// first entries of real Pascal/Volta images (`0x10` tables, see `read_prom_vbios_volt3x_built`).
    fn volt3x_prom(token_size: u16, rails: &[u8], devices: &[u8], policies: &[u8]) -> [u8; 0x600] {
        let mut prom = [0u8; 0x600];
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = 6;
        prom[0x1ba] = 1;
        let sum = prom[0x1b0..0x1bb]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        prom[0x1bb] = sum.wrapping_neg();
        let size = token_size.to_le_bytes();
        prom[0x1bc..0x1c2].copy_from_slice(&[b'P', 0x02, size[0], size[1], 0x00, 0x02]);
        for (slot, ptr, table) in [
            (26, 0x300u32, rails),
            (27, 0x340, devices),
            (28, 0x480, policies),
        ] {
            if !table.is_empty() {
                prom[0x200 + slot * 4..0x204 + slot * 4].copy_from_slice(&ptr.to_le_bytes());
                prom[ptr as usize..ptr as usize + table.len()].copy_from_slice(table);
            }
        }
        prom
    }

    // GV100 (TechPowerUp image `NVIDIA.TeslaV100.16384.170728.rom`): rail table `10 05 0c 01 00`, device table
    // `10 04 18 08` (one PWM device, type 2, then seven type 0), policy table `10 05 11 01 00`
    // (one policy of type 4).
    const GV100_RAILS: [u8; 17] = [
        0x10, 0x05, 0x0c, 0x01, 0x00, 0x00, 0x35, 0x0c, 0x00, 0x00, 0xff, 0x02, 0x00, 0x01, 0x03,
        0xff, 0x01,
    ];
    const GV100_POLICIES: [u8; 22] = [
        0x10, 0x05, 0x11, 0x01, 0x00, 0x04, 0x00, 0x00, 0xff, 0xff, 0xc8, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x50, 0xc3, 0x00, 0x00,
    ];
    // GP102 (GTX 1080 Ti, Tesla P40): one policy of type 1 in 9-byte entries.
    const GP102_POLICIES: [u8; 14] = [
        0x10, 0x05, 0x09, 0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00,
    ];

    fn volt3x_devices(types: [u8; 8]) -> [u8; 4 + 8 * 0x18] {
        let mut t = [0u8; 4 + 8 * 0x18];
        t[..4].copy_from_slice(&[0x10, 0x04, 0x18, 0x08]);
        for (i, ty) in types.iter().enumerate() {
            t[4 + i * 0x18] = *ty;
        }
        t
    }

    #[test]
    fn volt3x_built_on_volta_and_pascal_tables() {
        let devices = volt3x_devices([2, 0, 0, 0, 0, 0, 0, 0]);
        let gv100 = volt3x_prom(0xa0, &GV100_RAILS, &devices, &GV100_POLICIES);
        assert_eq!(
            read_prom_vbios_volt3x_built(prom_reader(&gv100)),
            Some(true)
        );
        let gp102 = volt3x_prom(0x9c, &GV100_RAILS, &devices, &GP102_POLICIES);
        assert_eq!(
            read_prom_vbios_volt3x_built(prom_reader(&gp102)),
            Some(true)
        );
    }

    #[test]
    fn volt3x_not_built_takes_the_legacy_path() {
        let devices = volt3x_devices([2, 0, 0, 0, 0, 0, 0, 0]);
        // GM107/GM200: a 0x68-byte token; `_nv037435rm` reads dwords 0..25 only.
        let short = volt3x_prom(0x68, &GV100_RAILS, &devices, &GV100_POLICIES);
        assert_eq!(
            read_prom_vbios_volt3x_built(prom_reader(&short)),
            Some(false)
        );
        // 0x73 bytes is still the `26d` format.
        let short = volt3x_prom(0x73, &GV100_RAILS, &devices, &GV100_POLICIES);
        assert_eq!(
            read_prom_vbios_volt3x_built(prom_reader(&short)),
            Some(false)
        );
        // A missing table, a table with no entry, or no entry of a type stock builds.
        for prom in [
            volt3x_prom(0xa0, &[], &devices, &GV100_POLICIES),
            volt3x_prom(0xa0, &GV100_RAILS, &[], &GV100_POLICIES),
            volt3x_prom(0xa0, &GV100_RAILS, &devices, &[]),
            volt3x_prom(
                0xa0,
                &[0x10, 0x05, 0x0c, 0x00, 0x00],
                &devices,
                &GV100_POLICIES,
            ),
            volt3x_prom(
                0xa0,
                &GV100_RAILS,
                &volt3x_devices([0, 3, 0, 0, 0, 0, 0, 0]),
                &GV100_POLICIES,
            ),
        ] {
            assert_eq!(
                read_prom_vbios_volt3x_built(prom_reader(&prom)),
                Some(false)
            );
        }
        let mut policy_type_6 = GV100_POLICIES;
        policy_type_6[5] = 6;
        let prom = volt3x_prom(0xa0, &GV100_RAILS, &devices, &policy_type_6);
        assert_eq!(
            read_prom_vbios_volt3x_built(prom_reader(&prom)),
            Some(false)
        );
    }

    /// A PROM with the BIT `'P'` v2 and `'V'` v1 tokens, field and register tables of the public
    /// GTX 750 Ti / GTX 980 Ti images, and `map` as the voltage map with `map[3]` mode 0 entries.
    fn legacy_volt_prom(map: &[u8]) -> std::vec::Vec<u8> {
        let mut prom = std::vec![0u8; 0x2000];
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = 6;
        prom[0x1ba] = 2;
        let sum = prom[0x1b0..0x1bb]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        prom[0x1bb] = sum.wrapping_neg();
        prom[0x1bc..0x1c2].copy_from_slice(&[b'P', 0x02, 0x68, 0x00, 0x00, 0x02]);
        prom[0x1c2..0x1c8].copy_from_slice(&[b'V', 0x01, 0x06, 0x00, 0x80, 0x02]);
        prom[0x220..0x224].copy_from_slice(&0x400u32.to_le_bytes());
        prom[0x280..0x286].copy_from_slice(&[0xa0, 0x02, 0xc0, 0x02, 0x00, 0x00]);
        // Field 7: register 1, bits 11:0. Field 8: register 2, bits 2:0.
        prom[0x2a0..0x2a9].copy_from_slice(&[0x10, 3, 2, 7, 0x60, 0x05, 8, 0x40, 0x08]);
        prom[0x2c0..0x2c3].copy_from_slice(&[0x10, 0x0d, 0x03]);
        for (index, address) in [(1usize, 0x2_14a8u32), (2, 0x2_14a0)] {
            let at = 0x2c3 + index * 0x0d;
            prom[at] = 0x34;
            prom[at + 1..at + 5].copy_from_slice(&address.to_le_bytes());
        }
        prom[0x400..0x400 + map.len()].copy_from_slice(map);
        prom
    }

    // GTX 750 Ti (GM107) and GTX 980 Ti (GM200) voltage-map headers.
    const GM107_MAP: [u8; 13] = [
        0x20, 0x0d, 0x22, 0x5a, 0x01, 0xc8, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x02,
    ];
    const GM200_MAP: [u8; 15] = [
        0x20, 0x0f, 0x22, 0x65, 0x01, 0xc8, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x02, 0xa0, 0x00,
    ];

    /// The two fuse words stock read on a GTX 750 Ti [O], with unrelated high bits added.
    fn gm107_fuse(address: u64) -> Option<u32> {
        match address {
            0x2_14a8 => Some(0x1230_0649),
            0x2_14a0 => Some(0x4560_0009),
            _ => panic!("unexpected register {address:#x}"),
        }
    }

    fn try_prom_reader(prom: &[u8]) -> impl FnMut(u64) -> Option<u32> + '_ {
        let mut read = prom_reader(prom);
        move |address| Some(read(address))
    }

    #[test]
    fn volt_legacy_block_reports_the_maxwell_speedo_and_map_header() {
        for (map, count) in [(&GM107_MAP[..], 90), (&GM200_MAP[..], 101)] {
            let prom = legacy_volt_prom(map);
            assert_eq!(
                read_prom_vbios_volt3x_built(prom_reader(&prom)),
                Some(false)
            );
            assert_eq!(
                read_prom_volt_legacy_block(try_prom_reader(&prom), gm107_fuse),
                Some([
                    0x49, 0x06, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0xc8, 0, count, 0xff, 0x01, 0x02,
                    0x00, 0x03,
                ])
            );
        }
    }

    #[test]
    fn volt_legacy_block_follows_the_header_size_and_speedo_override() {
        // A non-zero word 10 replaces the fused speedo.
        let mut map = GM107_MAP;
        map[10..12].copy_from_slice(&[0x34, 0x12]);
        let prom = legacy_volt_prom(&map);
        let block = read_prom_volt_legacy_block(try_prom_reader(&prom), gm107_fuse).unwrap();
        assert_eq!(block[..8], [0x34, 0x12, 0, 0, 1, 0, 0, 0]);
        // Fields the header is too small for: byte 12 below 13 bytes, byte 9 below 10.
        for (header_size, byte12, byte9) in [(12, 0xff, 0x03), (9, 0xff, 0xff)] {
            let mut map = GM107_MAP;
            map[1] = header_size;
            map[3] = 0;
            let prom = legacy_volt_prom(&map);
            let block = read_prom_volt_legacy_block(try_prom_reader(&prom), gm107_fuse).unwrap();
            assert_eq!(block[14..], [0, 0xff, 0x01, byte12, 0x00, byte9]);
        }
    }

    #[test]
    fn volt_legacy_block_needs_every_part() {
        let good = legacy_volt_prom(&GM107_MAP);
        let read = |prom: &[u8]| read_prom_volt_legacy_block(try_prom_reader(prom), gm107_fuse);
        assert!(read(&good).is_some());
        for (at, value) in [
            (0x1c2, b'W'), // no BIT 'V' token
            (0x1c3, 2),    // BIT 'V' of another version
            (0x2a3, 9),    // no field 7
            (0x2a6, 9),    // no field 8
            (0x2a5, 0x0d), // register index past the table
            (0x2d0, 0x54), // an indexed register access
            (0x2d3, 0x03), // a register outside the fuse range
            (0x400, 0x10), // a version 0x10 voltage map
            (0x40d, 0x04), // a voltage-map entry of an unknown mode
        ] {
            let mut prom = good.clone();
            prom[at] = value;
            assert_eq!(read(&prom), None, "offset {at:#x}");
        }
        for failed in [None, Some(0xbadf_1100), Some(u32::MAX)] {
            assert_eq!(
                read_prom_volt_legacy_block(try_prom_reader(&good), |_| failed),
                None
            );
        }
    }

    #[test]
    fn volt_legacy_block_rejects_a_failed_prom_read() {
        // Bytes 4..8 and 8..12 of the map header: the parser accepts zeros for all of them.
        let prom = legacy_volt_prom(&GM107_MAP);
        for failed in [0x404, 0x408] {
            let mut read = prom_reader(&prom);
            let block = read_prom_volt_legacy_block(
                |address| (address != PROM_BASE + failed).then(|| read(address)),
                gm107_fuse,
            );
            assert_eq!(block, None, "offset {failed:#x}");
        }
    }

    #[test]
    fn vfield_parts_append_below_the_previous_part() {
        // Field 7 in two parts: register 1 bits 11:4, then register 2 bits 2:0.
        let mut prom = legacy_volt_prom(&GM107_MAP);
        prom[0x2a0..0x2a9].copy_from_slice(&[0x10, 3, 2, 7, 0x64, 0x05, 7, 0x40, 0x08]);
        let value = prom_vfield_fuse(&mut prom_reader(&prom), (0x2a0, 0x2c0), 7, &mut gm107_fuse);
        assert_eq!(value, Some(0x64 << 3 | 1));
    }

    #[test]
    fn volt3x_tables_must_fit_the_prom_window() {
        let devices = volt3x_devices([2, 0, 0, 0, 0, 0, 0, 0]);
        let base = volt3x_prom(0xa0, &GV100_RAILS, &devices, &GV100_POLICIES);
        let mut prom = std::vec![0u8; PROM_BYTES as usize];
        prom[..base.len()].copy_from_slice(&base);
        assert_eq!(read_prom_vbios_volt3x_built(prom_reader(&prom)), Some(true));
        // A rail header that fits, with its first 12-byte entry past the end of the window.
        let rails_at = PROM_BYTES - 5;
        prom[0x200 + 26 * 4..0x204 + 26 * 4].copy_from_slice(&rails_at.to_le_bytes());
        prom[rails_at as usize..].copy_from_slice(&GV100_RAILS[..5]);
        assert_eq!(read_prom_vbios_volt3x_built(prom_reader(&prom)), None);
        // An empty rail table (count 0) whose declared 0x20-byte header runs past the window.
        prom[rails_at as usize..].copy_from_slice(&[0x10, 0x20, 0x0c, 0x00, 0x00]);
        assert_eq!(read_prom_vbios_volt3x_built(prom_reader(&prom)), None);
        // Rails back in place; a device table whose type-2 entry is cut by the end of the window.
        prom[0x200 + 26 * 4..0x204 + 26 * 4].copy_from_slice(&0x300u32.to_le_bytes());
        let devices_at = PROM_BYTES - 4 - 0x10;
        prom[0x200 + 27 * 4..0x204 + 27 * 4].copy_from_slice(&devices_at.to_le_bytes());
        prom[devices_at as usize..].copy_from_slice(&devices[..4 + 0x10]);
        assert_eq!(read_prom_vbios_volt3x_built(prom_reader(&prom)), None);
    }

    #[test]
    fn volt3x_unmodelled_tables_are_unknown() {
        let devices = volt3x_devices([2, 0, 0, 0, 0, 0, 0, 0]);
        let mut rails_v20 = GV100_RAILS;
        rails_v20[0] = 0x20;
        let mut rails_hal_2 = GV100_RAILS;
        rails_hal_2[4] = 2;
        let mut rails_entry_6 = GV100_RAILS;
        rails_entry_6[2] = 6;
        let mut devices_entry_17 = devices;
        devices_entry_17[2] = 0x17;
        let mut policies_v20 = GV100_POLICIES;
        policies_v20[0] = 0x20;
        let mut policies_entry_8 = GV100_POLICIES;
        policies_entry_8[2] = 8;
        for prom in [
            volt3x_prom(0xa0, &rails_v20, &devices, &GV100_POLICIES),
            volt3x_prom(0xa0, &rails_hal_2, &devices, &GV100_POLICIES),
            volt3x_prom(0xa0, &rails_entry_6, &devices, &GV100_POLICIES),
            volt3x_prom(0xa0, &GV100_RAILS, &devices_entry_17, &GV100_POLICIES),
            volt3x_prom(0xa0, &GV100_RAILS, &devices, &policies_v20),
            volt3x_prom(0xa0, &GV100_RAILS, &devices, &policies_entry_8),
        ] {
            assert_eq!(read_prom_vbios_volt3x_built(prom_reader(&prom)), None);
        }
    }

    fn fan_cooler_prom(token_size: u16, table_raw_ptr: u32, table: &[u8]) -> [u8; 0x500] {
        let mut prom = [0u8; 0x500];
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = 6;
        prom[0x1ba] = 1;
        let sum = prom[0x1b0..0x1bb]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        prom[0x1bb] = sum.wrapping_neg();
        let size = token_size.to_le_bytes();
        prom[0x1bc..0x1c2].copy_from_slice(&[b'P', 0x02, size[0], size[1], 0x00, 0x02]);
        if !table.is_empty() {
            prom[0x200 + 22 * 4..0x204 + 22 * 4].copy_from_slice(&table_raw_ptr.to_le_bytes());
            prom[table_raw_ptr as usize..table_raw_ptr as usize + table.len()]
                .copy_from_slice(table);
        }
        prom
    }

    #[test]
    fn fan_cooler_built_distinguishes_active_and_passive_pascal_tables() {
        // Exact Tesla P4 (GP104 passive) Fan Cooler Table at BIT 'P' slot 0x58:
        // ver=0x10, hsz=4, esz=0x1a (26), cnt=1, entry[0].type = 0 (INVALID).
        let passive_p4: [u8; 30] = [
            0x10, 0x04, 0x1a, 0x01, 0x00, 0x00, 0x14, 0x64, 0x3d, 0x02, 0x00, 0x10, 0x00, 0x00,
            0x09, 0x78, 0x69, 0x00, 0x78, 0x05, 0xc0, 0x12, 0x85, 0x0b, 0x88, 0x13, 0x00, 0x64,
            0x00, 0x00,
        ];
        assert_eq!(
            read_prom_vbios_fan_cooler_built(prom_reader(&fan_cooler_prom(
                0x9c,
                0x300,
                &passive_p4
            ))),
            Some(false)
        );

        // Expansion-ROM shifted image check (matching PCIR image0=0x400 + UEFI delta=0x400).
        extern crate std;
        let mut exp_prom = std::vec![0u8; 0xa00];
        let base = fan_cooler_prom(0x9c, 0x450, &[]);
        exp_prom[..base.len()].copy_from_slice(&base);
        exp_prom[0..2].copy_from_slice(&[0x55, 0xaa]);
        exp_prom[0x18..0x1a].copy_from_slice(&0x100u16.to_le_bytes());
        exp_prom[0x100..0x104].copy_from_slice(b"PCIR");
        exp_prom[0x110..0x112].copy_from_slice(&2u16.to_le_bytes()); // image0 = 0x400
        exp_prom[0x400..0x402].copy_from_slice(&[0x55, 0xaa]);
        exp_prom[0x418..0x41a].copy_from_slice(&0x20u16.to_le_bytes());
        exp_prom[0x420..0x424].copy_from_slice(b"PCIR");
        exp_prom[0x430..0x432].copy_from_slice(&2u16.to_le_bytes()); // delta = 0x400
        exp_prom[0x434] = 0x03;
        exp_prom[0x435] = 0x80;
        // The directory pointer is raw (0x700), while the table pointer (0x450) is shifted.
        exp_prom[0x1c0..0x1c2].copy_from_slice(&0x700u16.to_le_bytes());
        exp_prom[0x700 + 22 * 4..0x704 + 22 * 4].copy_from_slice(&0x450u32.to_le_bytes());
        exp_prom[0x850..0x850 + passive_p4.len()].copy_from_slice(&passive_p4);
        assert_eq!(
            read_prom_vbios_fan_cooler_built(prom_reader(&exp_prom)),
            Some(false)
        );
        exp_prom[0x854] = 2; // type = 2 (ACTIVE_PWM)
        assert_eq!(
            read_prom_vbios_fan_cooler_built(prom_reader(&exp_prom)),
            Some(true)
        );

        // Active (type=1) builds the cooler group.
        let mut active_type1 = passive_p4;
        active_type1[4] = 1;
        assert_eq!(
            read_prom_vbios_fan_cooler_built(prom_reader(&fan_cooler_prom(
                0x9c,
                0x300,
                &active_type1
            ))),
            Some(true)
        );

        // Short token (< 0x5c), zero slot pointer, cnt=0, or unbuilt type=3 -> Some(false).
        let mut type3 = passive_p4;
        type3[4] = 3;
        for prom in [
            fan_cooler_prom(0x58, 0x300, &active_type1),
            fan_cooler_prom(0x9c, 0, &[]),
            fan_cooler_prom(0x9c, 0x300, &[0x10, 0x04, 0x1a, 0x00]),
            fan_cooler_prom(0x9c, 0x300, &type3),
        ] {
            assert_eq!(
                read_prom_vbios_fan_cooler_built(prom_reader(&prom)),
                Some(false)
            );
        }

        // Unmodelled version/header/entry sizes or missing BIT 'P' v2 -> None.
        let mut bad_ver = active_type1;
        bad_ver[0] = 0x20;
        let mut bad_hsz = active_type1;
        bad_hsz[1] = 3;
        let mut bad_esz = active_type1;
        bad_esz[2] = 0x15;
        for prom in [
            fan_cooler_prom(0x9c, 0x300, &bad_ver),
            fan_cooler_prom(0x9c, 0x300, &bad_hsz),
            fan_cooler_prom(0x9c, 0x300, &bad_esz),
            [0u8; 0x500],
        ] {
            assert_eq!(read_prom_vbios_fan_cooler_built(prom_reader(&prom)), None);
        }
    }

    #[test]
    fn prom_read_status_reads_nothing_after_the_first_failure() {
        let mut asked = 0;
        let mut status = PromReadStatus::default();
        let words = [0, 4, 8, 0].map(status.reader(|addr| {
            asked += 1;
            (addr != 4).then_some(7)
        }));
        assert_eq!((words, asked), ([7, 0, 0, 0], 2));
        assert_eq!(status.finish(Some(())), None);

        let mut status = PromReadStatus::default();
        assert_eq!([0, 8].map(status.reader(|_| Some(7))), [7, 7]);
        assert_eq!(status.finish(Some(())), Some(()));
    }

    #[test]
    fn fan_cooler_built_checks_rpm_bounds_in_each_active_row() {
        let classify = |prom: &[u8]| try_read_prom_vbios_fan_cooler_built(try_prom_reader(prom));
        for (entry_size, cooler_type) in [(22, 1), (25, 2), (26, 2)] {
            let mut table = [0u8; 4 + 3 * 26];
            table[..4].copy_from_slice(&[0x10, 4, entry_size, 3]);
            let first = 4;
            let passive = first + usize::from(entry_size);
            let last = passive + usize::from(entry_size);
            for (entry, ty, bounds) in [
                (first, cooler_type, [1100u16, 3770]),
                (passive, 0, [4000, 1000]),
                (last, cooler_type, [1500, 1500]),
            ] {
                table[entry] = ty;
                table[entry + 14..entry + 16].copy_from_slice(&bounds[0].to_le_bytes());
                table[entry + 16..entry + 18].copy_from_slice(&bounds[1].to_le_bytes());
            }
            let mut prom = fan_cooler_prom(0x9c, 0x300, &table);
            assert_eq!(classify(&prom), Some(true));

            let rpm = 0x300 + last + 14;
            let unreadable = PROM_BASE + (rpm as u64 & !3);
            let mut read = prom_reader(&prom);
            assert_eq!(
                try_read_prom_vbios_fan_cooler_built(
                    move |addr| (addr != unreadable).then(|| read(addr))
                ),
                None
            );

            prom[rpm..rpm + 2].copy_from_slice(&1501u16.to_le_bytes());
            assert_eq!(classify(&prom), None);
            prom[0x300 + last] = 0;
            prom[0x300 + first] = 0;
            assert_eq!(classify(&prom), Some(false));
        }
    }

    #[test]
    fn fan_cooler_built_checks_the_declared_count_and_extent() {
        let classify = |prom: &[u8]| try_read_prom_vbios_fan_cooler_built(try_prom_reader(prom));
        let seed = fan_cooler_prom(0x9c, 0x300, &[0x10, 4, 0x16, 32]);
        let mut prom = std::vec![0; PROM_BYTES as usize];
        prom[..seed.len()].copy_from_slice(&seed);
        assert_eq!(classify(&prom), Some(false));
        prom[0x304 + 31 * 0x16] = 2;
        assert_eq!(classify(&prom), Some(true));
        prom[0x303] = 33;
        assert_eq!(classify(&prom), None);

        prom[0x304 + 31 * 0x16] = 0;
        assert_eq!(classify(&prom), Some(false));

        // The last row's type word must be readable to confirm passivity.
        let unreadable = PROM_BASE + 0x304 + 32 * 0x16;
        let mut read = prom_reader(&prom);
        assert_eq!(
            try_read_prom_vbios_fan_cooler_built(
                move |addr| (addr != unreadable).then(|| read(addr))
            ),
            None
        );

        // The final declared entry misses the window by one byte, even though entry 0 is active.
        let near = PROM_BYTES - (4 + 2 * 0x16) + 1;
        prom[0x258..0x25c].copy_from_slice(&near.to_le_bytes());
        prom[near as usize..near as usize + 5].copy_from_slice(&[0x10, 4, 0x16, 2, 2]);
        assert_eq!(classify(&prom), None);
    }

    #[test]
    fn fan_cooler_built_falls_back_when_the_later_perf_token_is_unreadable() {
        let mut prom = [0u8; 0x1008];
        // The earlier P token describes a passive cooler. The later one starts on the next page.
        prom[0xff8..0x1000].copy_from_slice(&[b'P', 2, 0x9c, 0, 0, 2, 0, 0]);
        prom[0x1000..0x1008].copy_from_slice(&[b'P', 2, 0x9c, 0, 0x80, 2, 0, 0]);
        prom[0x258..0x25c].copy_from_slice(&0x300u32.to_le_bytes());
        prom[0x2d8..0x2dc].copy_from_slice(&0x340u32.to_le_bytes());
        prom[0x300..0x305].copy_from_slice(&[0x10, 4, 0x16, 1, 0]);
        prom[0x340..0x345].copy_from_slice(&[0x10, 4, 0x16, 1, 2]);
        bit_header_at(&mut prom, 0xfec, 12, 8, 1, true);
        assert_eq!(
            try_read_prom_vbios_fan_cooler_built(try_prom_reader(&prom)),
            Some(false)
        );
        bit_header_at(&mut prom, 0xfec, 12, 8, 2, true);

        let mut page = [0; 0x1000];
        let mut cache = CachedPromPage::new(&mut page);
        let unreadable = PROM_BASE + 0x1000;
        let mut acpi_attempted = false;
        let acpi = try_read_prom_vbios_fan_cooler_built(|addr| {
            cache.try_read32(addr, |offset, data| {
                if offset == 0x1000 {
                    assert_eq!(addr, unreadable);
                    acpi_attempted = true;
                    return false;
                }
                assert_eq!(offset, 0);
                data.copy_from_slice(&prom[..0x1000]);
                true
            })
        });
        assert!(acpi_attempted);
        assert_eq!(acpi, None);
        assert_eq!(
            acpi.or_else(|| try_read_prom_vbios_fan_cooler_built(try_prom_reader(&prom))),
            Some(true)
        );

        let mut read_bar0 = prom_reader(&prom);
        let mut bar0_attempted = false;
        let built = acpi.or_else(|| {
            try_read_prom_vbios_fan_cooler_built(|addr| {
                bar0_attempted |= addr == unreadable;
                (addr != unreadable).then(|| read_bar0(addr))
            })
        });
        assert!(bar0_attempted);
        assert_eq!(built, None);
    }

    #[test]
    fn read_prom_vbios_volt_pwm_v50_parses_gm200_and_decodes_live_vid0() {
        // Exact MSI GTX 980 Ti GAMING 6G (GM200, VBIOS 84.00.36.00.07) Voltage Device Table 5.0
        // header (29 bytes) at BIT 'P' slot +0x0c.
        let mut prom = [0u8; 0x500];
        let mut bit_p = [0u8; 0x10];
        bit_p[0x0c..0x10].copy_from_slice(&0x380u32.to_le_bytes());
        prom[0x280..0x290].copy_from_slice(&bit_p);
        prom[0x380..0x39d].copy_from_slice(&[
            0x50, 0x1d, 0x04, 0x08, 0x03, 0x03, 0xf0, 0x41, 0x0f, 0xff, 0x1a, 0x28, 0x09, 0x00,
            0x78, 0x74, 0x13, 0x00, 0x1a, 0x28, 0x09, 0x01, 0x56, 0x4a, 0x0a, 0x00, 0x00, 0x80,
            0x00,
        ]);
        // BIT header at 0x1b0 with 1 token ('P' v2) and valid zero-sum checksum.
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = 6;
        prom[0x1ba] = 1;
        let sum = prom[0x1b0..0x1bb]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        prom[0x1bb] = sum.wrapping_neg();
        prom[0x1bc..0x1c2].copy_from_slice(&[b'P', 0x02, 0x10, 0x00, 0x80, 0x02]);

        let vp = read_prom_vbios_volt_pwm_v50(prom_reader(&prom)).expect("valid v5.0 PWM table");
        assert_eq!(
            vp,
            VbiosVoltPwmV50 {
                min_uv: 600_090,
                max_uv: 1_275_000,
                base_uv: 600_090,
                offset_scale_uv: 674_390,
            }
        );

        // Live GM200 P8 idle VID0 PWM: 0x20340 = 0x84 (period 132), 0x20344 = 0x49 (duty 73)
        // -> 600_090 + (73 * 674_390) / 132 = 973_048 uV.
        let uv = vp.live_volt_uv(|off| match off {
            0x2_0340 => 0x0000_0084,
            0x2_0344 => 0x0000_0049,
            _ => 0,
        });
        assert_eq!(uv, Some(973_048));

        // Reject bad PRI reads, zero period, duty > period.
        assert_eq!(vp.live_volt_uv(|_| 0xbadf_1234), None);
        assert_eq!(vp.live_volt_uv(|_| 0), None);
        assert_eq!(
            vp.live_volt_uv(|off| if off == 0x2_0340 { 100 } else { 101 }),
            None
        );

        // Non-PWM mode (byte4 & 0x0f != 3) or wrong version returns None.
        prom[0x384] = 0x01;
        assert_eq!(read_prom_vbios_volt_pwm_v50(prom_reader(&prom)), None);
        prom[0x384] = 0x03;
        prom[0x380] = 0x40;
        assert_eq!(read_prom_vbios_volt_pwm_v50(prom_reader(&prom)), None);
    }

    #[test]
    fn volt_pwm_v50_handles_negative_offset_scale_inversion() {
        // Signed 22-bit negative offset_scale_uv (-500_000 uV) inverts duty = period - raw_duty.
        let neg_raw = (-500_000i32 as u32) & 0x003f_ffff;
        assert_eq!(sign_extend_volt_v50_22(neg_raw), -500_000);

        let vp = VbiosVoltPwmV50 {
            min_uv: 700_000,
            max_uv: 1_250_000,
            base_uv: 1_200_000,
            offset_scale_uv: -500_000,
        };
        // period = 100, raw duty = 60 -> eff_duty = 40 -> 1_200_000 + (40 * -500_000) / 100 = 1_000_000 uV.
        let uv = vp.live_volt_uv(|off| match off {
            0x2_0340 => 100,
            0x2_0344 => 60,
            _ => 0,
        });
        assert_eq!(uv, Some(1_000_000));
    }

    fn gm107_gpc_volt_prom(token_size: u8, table: u16) -> std::vec::Vec<u8> {
        let mut prom = std::vec![0u8; 0x10000];
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0]);
        prom[0x1b8..0x1bb].copy_from_slice(&[12, 6, 1]);
        prom[0x1bc..0x1c2].copy_from_slice(&[b'C', 1, token_size, 0, 0x80, 0x02]);
        prom[0x28e..0x290].copy_from_slice(&table.to_le_bytes());
        let sum = prom[0x1b0..0x1bb]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        prom[0x1bb] = sum.wrapping_neg();
        prom
    }

    #[test]
    fn gm107_gpc_volt_enable_uses_clock_token_and_table_header() {
        let mut prom = gm107_gpc_volt_prom(16, 0x913d);
        prom[0x913d..0x915d].copy_from_slice(&[
            0x10, 0x0b, 0x07, 0x03, 0x01, 0x07, 0x52, 0xd8, 0x27, 0x05, 0x05, 0x00, 0x01, 0x00,
            0x3b, 0x0f, 0x24, 0x03, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ]);
        let classify =
            |image: &[u8]| try_read_prom_gm107_gpc_volt_flag(true, try_prom_reader(image));
        assert_eq!(classify(&prom), Some(true));
        // Stock's own code gives "off" for each of these one-byte changes.
        for (at, value) in [(4, 0), (0, 0x30), (1, 0x0a)] {
            let mut changed = prom.clone();
            changed[0x913d + at] = value;
            assert_eq!(classify(&changed), Some(false), "byte {at}");
        }
        for image in [gm107_gpc_volt_prom(16, 0), gm107_gpc_volt_prom(15, 0x913d)] {
            assert_eq!(classify(&image), Some(false));
        }
        assert_eq!(try_read_prom_gm107_gpc_volt_flag(true, |_| None), None);
        let bad_before_header = |addr| {
            if addr == PROM_BASE + 0x100 {
                Some(0xbad0_1234)
            } else {
                Some(prom_reader(&prom)(addr))
            }
        };
        assert_eq!(
            try_read_prom_gm107_gpc_volt_flag(true, bad_before_header),
            Some(true)
        );
        let mut bad_table = gm107_gpc_volt_prom(16, 0x9140);
        bad_table[0x9140..0x9144].copy_from_slice(&0xbad0_1234u32.to_le_bytes());
        assert_eq!(
            try_read_prom_gm107_gpc_volt_flag(true, try_prom_reader(&bad_table)),
            None
        );
        let outside = gm107_gpc_volt_prom(16, 0xffff);
        assert_eq!(
            try_read_prom_gm107_gpc_volt_flag(true, |addr| {
                let off = usize::try_from(addr.checked_sub(PROM_BASE)?).ok()?;
                let bytes = outside.get(off..off.checked_add(4)?)?;
                Some(u32::from_le_bytes(bytes.try_into().ok()?))
            }),
            None
        );
    }

    #[test]
    fn read_prom_vbios_volt_pwm_v50_parses_gm107_and_decodes_stock_vid_duties() {
        // EVGA GeForce GTX 750 Ti (GM107, 10de:1380, subsystem 3842:3751, VBIOS 82.07.32.00.50).
        // Voltage Device Table 5.0 header (29 bytes) at ROM 0x77eb, BIT 'P' v2 data 0x2c1,
        // slot +0x0c. ROM sha256 6c967247...d9ee1733 (166,912 bytes).
        let mut prom = [0u8; 0x500];
        let mut bit_p = [0u8; 0x10];
        bit_p[0x0c..0x10].copy_from_slice(&0x380u32.to_le_bytes());
        prom[0x280..0x290].copy_from_slice(&bit_p);
        prom[0x380..0x39d].copy_from_slice(&[
            0x50, 0x1d, 0x04, 0x08, 0x03, 0x03, 0x88, 0x2a, 0x11, 0xff, 0xc0, 0x27, 0x09, 0x00,
            0x80, 0x4f, 0x12, 0x00, 0xc0, 0x27, 0x09, 0x01, 0xc0, 0x27, 0x09, 0x00, 0x00, 0x80,
            0x00,
        ]);
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = 6;
        prom[0x1ba] = 1;
        let sum = prom[0x1b0..0x1bb]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        prom[0x1bb] = sum.wrapping_neg();
        prom[0x1bc..0x1c2].copy_from_slice(&[b'P', 0x02, 0x10, 0x00, 0x80, 0x02]);

        let vp = read_prom_vbios_volt_pwm_v50(prom_reader(&prom)).expect("valid v5.0 PWM table");
        assert_eq!(
            vp,
            VbiosVoltPwmV50 {
                min_uv: 600_000,
                max_uv: 1_200_000,
                base_uv: 600_000,
                offset_scale_uv: 600_000,
            }
        );

        // (0x20340, 0x20344) values that stock 580.178.04 read back on this board
        // (mmiotrace stock-clock.HCQg1REx). 600_000 / 96 = 6_250 uV per duty step, exact.
        for (period, duty, uv) in [
            (0x60, 0x36, 937_500),   // before the driver's first write (POST value)
            (0x60, 0x41, 1_006_250), // first write after load
            (0x60, 0x3a, 962_500),   // idle
            (0x60, 0x48, 1_050_000), // P0 step 42
            (0x60, 0x58, 1_150_000), // P0 step 50
            (0x60, 0x60, 1_200_000), // P0 step 52: duty == period gives max_uv
        ] {
            let got = vp.live_volt_uv(|off| match off {
                0x2_0340 => period,
                0x2_0344 => duty,
                _ => 0,
            });
            assert_eq!(got, Some(uv), "period {period:#x} duty {duty:#x}");
        }
    }

    /// The good reply is one that stock 580.178.04 gave on a Quadro GV100. Every byte that stock
    /// does not write keeps the client's 0xa5.
    #[test]
    fn fan_status_writes_only_what_stock_writes() {
        use crate::gpu::fan_cooler::{LiveFanCoolerIdentity, LiveFanCoolerInfo, LivePmuFanStatus};
        let request = |mask| {
            let mut params = [0xa5u8; 776];
            put(&mut params, 4, mask);
            params
        };
        let ask = |ty, control_unit, slot: u8, answered: bool, mask| {
            let identity = LiveFanCoolerIdentity {
                cooler_slot: slot,
                cooler_type: ty,
                info: LiveFanCoolerInfo {
                    control_unit,
                    ..LiveFanCoolerInfo::DEFAULT
                },
            };
            let pmu = LivePmuFanStatus {
                cooler_slot: slot,
                cooler_type: ty,
                fw_cooler_type: ty,
                control_unit,
                rpm_curr: 0x4a3,
                pwm_requested_fxp16: 0x4fa7,
                max_fan_active: false,
                pwm_actual_fxp16: 0x4a3,
                rpm_target: 0x4b7,
                rpm_last: 0,
                rpm_min: 1100,
                rpm_max: 3770,
                pwm_min_fxp16: 0,
                pwm_max_fxp16: 0,
                bounded_level_scale: false,
            };
            let mut params = request(mask);
            let (pwm, pmu) = (answered.then_some(0x4f9e), answered.then_some(pmu));
            let done = fan_cooler_get_status_with_pmu(pwm, Some(identity), pmu, &mut params);
            (done, params)
        };
        // Speed; minimum, maximum, current and target level; duty and wanted duty; max-fan flag.
        let level = [0x4ab2, 0x1_0000, 0x509a, 0x51f6];
        for (ty, unit, level, words) in [(2, 2, level, 11), (2, 0, [0; 4], 11), (1, 0, [0; 4], 8)] {
            for slot in [0u8, 3, 15] {
                let mask = 1 << slot;
                let mut expected = request(mask);
                expected[0] = 0xff;
                let row = &mut expected[8 + 48 * usize::from(slot)..][..48];
                row[..2].copy_from_slice(&[ty; 2]);
                let [min, max, current, target] = level;
                let fields = [
                    0x4a3, min, max, current, target, 0x4f9e, 0x4fa7, 0, 0x4a3, 0x4b7, 0,
                ];
                for (at, word) in (4..).step_by(4).zip(fields).take(words) {
                    let len = if at == 0x20 { 1 } else { 4 };
                    row[at..at + len].copy_from_slice(&u32::to_le_bytes(word)[..len]);
                }
                let reply = ask(ty, unit, slot, true, mask);
                assert_eq!(reply, (status::OK, expected), "{ty} {unit} {slot}");
            }
        }
        // The mask is checked before the PMU is asked, so its answer does not matter.
        for answered in [true, false] {
            assert_eq!(ask(2, 2, 3, answered, 0), (status::OK, request(0)));
            for wrong in [1, 9, 1 << 4, 1 << 16, 1 << 31, u32::MAX] {
                let reply = ask(2, 2, 3, answered, wrong);
                assert_eq!(reply, (status::INVALID_DATA, request(wrong)), "{wrong:#x}");
            }
        }
        // A fan known by its PWM output only (Maxwell, Pascal) answers as before.
        for (mask, done) in [(0, 0x1f), (2, 0x1f), (3, 0x1f), (1, 0)] {
            let (mut params, mut expected) = (request(mask), request(mask));
            if done == 0 {
                expected = [0u8; 776];
                for (at, word) in [(4, 1), (8, 3), (0x10, 0x8000), (0x18, 0x8000)] {
                    put(&mut expected, at, word);
                }
            }
            let reply = fan_cooler_get_status(Some(0x8000), &mut params);
            assert_eq!((reply.0, params), (done, expected), "{mask}");
        }
    }

    /// The words are the reply that stock 580.178.04 gave on two Quadro GV100 to a request full of
    /// 0xa5; without a fan it wrote nothing. For another slot only the masks and the place change.
    #[test]
    fn fan_info_writes_only_what_stock_writes() {
        use crate::gpu::fan_cooler::{LiveFanCoolerIdentity, LiveFanCoolerInfo};
        let ask = |pwm, identity| {
            let mut params = [0xa5u8; 528];
            let done = fan_cooler_get_info_with_pmu(pwm, identity, None, &mut params);
            (done, params)
        };
        let info = LiveFanCoolerInfo {
            flags: 0x47,
            tach_rate: 2,
            tach_supported: true,
            control_unit: 2,
            tach_pin: 13,
            pwm_source: 10,
            pwm_freq_hz: 27_000,
            max_fan_events: 0x60,
            max_fan_min_time_ms: 5_000,
            ..LiveFanCoolerInfo::DEFAULT
        };
        for (ty, slot) in [(2u8, 0u8), (2, 3), (1, 15)] {
            let mut expected = [0xa5u8; 528];
            for (at, word) in [
                (0, 0xa5a5_a5ff),
                (4, 1 << slot),
                (8, 1 << slot),
                (12, u32::MAX),
            ] {
                put(&mut expected, at, word);
            }
            let row = 0x10 + 32 * usize::from(slot);
            let fields = [
                0xa5a5_a500 | u32::from(ty),
                0x47,
                0x0d02_0102,
                0x1000,
                10,
                0x6978,
                0x60,
                0xa5a5_1388,
            ];
            for (at, word) in (row..).step_by(4).zip(fields) {
                put(&mut expected, at, word);
            }
            let identity = LiveFanCoolerIdentity {
                cooler_slot: slot,
                cooler_type: ty,
                info,
            };
            for pwm in [Some(0x4ccd), None] {
                assert_eq!(
                    ask(pwm, Some(identity)),
                    (status::OK, expected),
                    "{ty} {slot}"
                );
            }
        }
        assert_eq!(ask(None, None), (status::OK, [0xa5; 528]));
        // A fan known by its PWM output only (Maxwell, Pascal) answers as before.
        let mut expected = [0u8; 528];
        for (at, word) in [(4, 1), (8, 1), (0x10, 3)] {
            put(&mut expected, at, word);
        }
        assert_eq!(ask(Some(0x8000), None), (status::OK, expected));
    }

    #[test]
    fn fan_cooler_info_and_status_match_580_and_headless_contract() {
        // Headless board (None): info returns OK and writes nothing, status returns NOT_SUPPORTED.
        let mut info = [0xffu8; 528];
        assert_eq!(fan_cooler_get_info(None, &mut info), status::OK);
        assert!(info.iter().all(|&b| b == 0xff));

        let mut st = [0u8; 776];
        put(&mut st, 4, 1);
        assert_eq!(fan_cooler_get_status(None, &mut st), status::NOT_SUPPORTED);

        // Active PWM cooler (e.g. 50% = 0x8000): info reports cooler 0, status populates
        // levelCurrent (+0x10) and levelTarget (+0x18).
        assert_eq!(fan_cooler_get_info(Some(0x8000), &mut info), status::OK);
        assert_eq!(get(&info, 0x04), 1);
        assert_eq!(get(&info, 0x08), 1);
        assert_eq!(get(&info, 0x10), FAN_COOLER_TYPE_ACTIVE_PWM);

        put(&mut st, 4, 1);
        assert_eq!(fan_cooler_get_status(Some(0x8000), &mut st), status::OK);
        assert_eq!(get(&st, 0x04), 1);
        assert_eq!(get(&st, 0x08), FAN_COOLER_TYPE_ACTIVE_PWM);
        assert_eq!(get(&st, 0x10), 0x8000);
        assert_eq!(get(&st, 0x18), 0x8000);

        // Invalid cooler mask rejected.
        put(&mut st, 4, 2);
        assert_eq!(
            fan_cooler_get_status(Some(0x8000), &mut st),
            status::INVALID_ARGUMENT
        );

        // Type-2 Quadro RPM-controlled PMU status (`_nv018075rm` + `_nv027023rm` +
        // `_nv013269rm` 0x46619e..0x466404): carries host+fw type bytes (`02 02`), distinct
        // rpmCurr/rpmTarget/rpmLast, pwmCurrent/pwmRequested/pwmActual, bMaxFanActive, and
        // both ordinary max-ratio and `OBJPMU+0x91a` bounded `[0x4ccd, 0x10000]` level
        // conversions across R580 & R620.
        let quadro_info = crate::gpu::fan_cooler::LiveFanCoolerInfo {
            cooler_idx: [0xff; 4],
            flags: 0x47,
            tach_rate: 2,
            tach_supported: true,
            control_unit: 2,
            tach_pin: 13,
            pwm_scale_slope: 0x1000,
            pwm_scale_offset: 0,
            pwm_source: 10,
            pwm_freq_hz: 27_000,
            max_fan_events: 0x60,
            max_fan_min_time_ms: 5_000,
            ..crate::gpu::fan_cooler::LiveFanCoolerInfo::DEFAULT
        };
        let pmu_st = crate::gpu::fan_cooler::LivePmuFanStatus {
            cooler_slot: 0,
            cooler_type: 2,
            fw_cooler_type: 2,
            control_unit: 2,
            rpm_curr: 1320,
            pwm_requested_fxp16: 0x6666,
            max_fan_active: true,
            pwm_actual_fxp16: 0x51eb,
            rpm_target: 1885,
            rpm_last: 1290,
            rpm_min: 1100,
            rpm_max: 3770,
            pwm_min_fxp16: 0x3333,
            pwm_max_fxp16: 0x1_0000,
            bounded_level_scale: false,
        };
        // Independent expected values for ordinary `_nv013269rm` ratio mode (1100/3770,
        // 1320/3770, 1885/3770 rounded with `rem > (den >> 1)`).
        const EXP_ORD_RPM_MIN: u32 = 0x4ab2;
        const EXP_ORD_RPM_CURR: u32 = 0x59a2;
        const EXP_ORD_RPM_TARGET: u32 = 0x8000;

        let id0 = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
            cooler_slot: 0,
            cooler_type: 2,
            info: quadro_info,
        };
        // Full 528-byte R580 & 1,432-byte R620 stock Quadro GV100 GET_INFO parity
        // (`_nv057638rm` + `_nv017920rm` + `_nv027026rm` + `_nv027027rm`), both with and
        // without a live PWM sample.
        let mut expected_stock_info580 = [0u8; 528];
        crate::le::idx::copy(
            &mut expected_stock_info580[0x00..0x30],
            &[
                0xff, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xff, 0xff,
                0xff, 0xff, 0x02, 0x00, 0x00, 0x00, 0x47, 0x00, 0x00, 0x00, 0x02, 0x01, 0x02, 0x0d,
                0x00, 0x10, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x78, 0x69, 0x00, 0x00, 0x60, 0x00,
                0x00, 0x00, 0x88, 0x13, 0x00, 0x00,
            ],
        );
        let mut translated_info = [0u8; 1432];
        for pwm_opt in [Some(0x4ccd), None] {
            let mut info580 = [0u8; 528];
            assert_eq!(
                fan_cooler_get_info_with_pmu(pwm_opt, Some(id0), None, &mut info580),
                status::OK
            );
            assert_eq!(info580, expected_stock_info580);
            let mut info620 = [0xa5u8; 1432];
            assert_eq!(
                fan_cooler_get_info_with_pmu(pwm_opt, Some(id0), None, &mut info620),
                status::OK
            );
            crate::rmapi::r620_translate::decode_single_reply(
                crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_INFO,
                &expected_stock_info580,
                &mut translated_info,
            )
            .unwrap();
            assert_eq!(info620, translated_info);
        }

        // Empty `objMask == 0` GET_STATUS request on an active cooler returns `OK` with zero
        // mask on both R580 & R620 (matching stock `_nv017921rm` and saved Quadro captures),
        // even when PMU status or PWM sample is absent.
        for (pwm_opt, pmu_opt) in [(Some(0x4ccd), Some(pmu_st)), (None, None)] {
            let mut empty580 = [0u8; 776];
            assert_eq!(
                fan_cooler_get_status_with_pmu(pwm_opt, Some(id0), pmu_opt, &mut empty580),
                status::OK
            );
            assert!(empty580.iter().all(|&b| b == 0));
            let mut empty620 = [0u8; 844];
            assert_eq!(
                fan_cooler_get_status_with_pmu(pwm_opt, Some(id0), pmu_opt, &mut empty620),
                status::OK
            );
            let mut empty_translated = [0u8; 844];
            crate::rmapi::r620_translate::decode_single_reply(
                crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
                &empty580,
                &mut empty_translated,
            )
            .unwrap();
            assert_eq!(empty620, empty_translated);
        }

        let mut st580 = [0u8; 776];
        put(&mut st580, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id0), Some(pmu_st), &mut st580),
            status::OK
        );
        assert_eq!(get(&st580, 0x08), 0x0202); // host type 2 | (fw type 2 << 8)
        assert_eq!(get(&st580, 0x0c), 1320); // rpmCurr
        assert_eq!(get(&st580, 0x10), EXP_ORD_RPM_MIN);
        assert_eq!(get(&st580, 0x14), 0x1_0000); // levelMax
        assert_eq!(get(&st580, 0x18), EXP_ORD_RPM_CURR);
        assert_eq!(get(&st580, 0x1c), EXP_ORD_RPM_TARGET);
        assert_eq!(get(&st580, 0x20), 0x4ccd); // pwmCurrent
        assert_eq!(get(&st580, 0x24), 0x6666); // pwmRequested
        assert_eq!(st580[0x28], 1); // bMaxFanActive
        assert_eq!(get(&st580, 0x2c), 0x51eb); // pwmActual
        assert_eq!(get(&st580, 0x30), 1885); // rpmTarget
        assert_eq!(get(&st580, 0x34), 1290); // rpmLast

        let mut st620 = [0u8; 844];
        put(&mut st620, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id0), Some(pmu_st), &mut st620),
            status::OK
        );
        assert_eq!(get(&st620, 0x0c), 0x0202);
        assert_eq!(get(&st620, 0x14), 1320);
        assert_eq!(get(&st620, 0x18), EXP_ORD_RPM_MIN);
        assert_eq!(get(&st620, 0x1c), 0x1_0000);
        assert_eq!(get(&st620, 0x20), EXP_ORD_RPM_CURR);
        assert_eq!(get(&st620, 0x24), EXP_ORD_RPM_TARGET);
        assert_eq!(get(&st620, 0x28), 0x4ccd);
        assert_eq!(get(&st620, 0x2c), 0x6666);
        assert_eq!(st620[0x30], 1);
        assert_eq!(get(&st620, 0x34), 0x51eb);
        assert_eq!(get(&st620, 0x38), 1885);
        assert_eq!(get(&st620, 0x3c), 1290);

        let mut translated = [0u8; 844];
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
            &st580,
            &mut translated,
        )
        .unwrap();
        assert_eq!(translated, st620);

        // Stock `_nv027023rm` (`0x464a0a..0x464a0f`) copies `fw_cooler_type` verbatim into
        // entry byte `+1` with no substitution (including `0`, and distinct host vs fw bytes)
        // across both R580 and R620 ABIs.
        for (host_ty, fw_ty, exp_word) in [
            (2u8, 0u8, 0x0002u32),
            (3u8, 2u8, 0x0203u32),
            (2u8, 3u8, 0x0302u32),
        ] {
            let id_var = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
                cooler_slot: 0,
                cooler_type: host_ty,
                info: quadro_info,
            };
            let st_var = crate::gpu::fan_cooler::LivePmuFanStatus {
                cooler_type: host_ty,
                fw_cooler_type: fw_ty,
                ..pmu_st
            };
            let mut v580 = [0u8; 776];
            put(&mut v580, 4, 1);
            assert_eq!(
                fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id_var), Some(st_var), &mut v580),
                status::OK
            );
            assert_eq!(v580[0x08], host_ty);
            assert_eq!(v580[0x09], fw_ty);
            assert_eq!(get(&v580, 0x08), exp_word);
            let mut v620 = [0u8; 844];
            put(&mut v620, 4, 1);
            assert_eq!(
                fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id_var), Some(st_var), &mut v620),
                status::OK
            );
            assert_eq!(v620[0x0c], host_ty);
            assert_eq!(v620[0x0d], fw_ty);
            assert_eq!(get(&v620, 0x0c), exp_word);
            crate::rmapi::r620_translate::decode_single_reply(
                crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
                &v580,
                &mut translated,
            )
            .unwrap();
            assert_eq!(translated, v620);
        }

        // Alternate `OBJPMU+0x91a` (`_nv019486rm` `0x87108`) bounded level conversion mode:
        // RPM mode (`_nv013269rm` `0x4661ee..0x466404`): 1100..3770 RPM with 1320 curr and
        // 1885 target gives levelMin=0x4ccd, levelCurrent=0x5b8b, levelTarget=0x817a, plus
        // exact clamp edges (0 -> 0, <= min -> 0x4ccd, >= max -> 0x10000).
        let bounded_rpm_st = crate::gpu::fan_cooler::LivePmuFanStatus {
            bounded_level_scale: true,
            ..pmu_st
        };
        let mut b_st580 = [0u8; 776];
        put(&mut b_st580, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id0),
                Some(bounded_rpm_st),
                &mut b_st580
            ),
            status::OK
        );
        assert_eq!(get(&b_st580, 0x10), 0x4ccd); // levelMin
        assert_eq!(get(&b_st580, 0x14), 0x1_0000); // levelMax
        assert_eq!(get(&b_st580, 0x18), 0x5b8b); // levelCurrent (1320 RPM)
        assert_eq!(get(&b_st580, 0x1c), 0x817a); // levelTarget (1885 RPM)
        let mut b_st620 = [0u8; 844];
        put(&mut b_st620, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id0),
                Some(bounded_rpm_st),
                &mut b_st620
            ),
            status::OK
        );
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
            &b_st580,
            &mut translated,
        )
        .unwrap();
        assert_eq!(translated, b_st620);

        for (rpm_curr, rpm_target, exp_curr, exp_target) in [
            (0, 0, 0, 0),
            (900, 1100, 0x4ccd, 0x4ccd),
            (3770, 4000, 0x1_0000, 0x1_0000),
        ] {
            let edge = crate::gpu::fan_cooler::LivePmuFanStatus {
                rpm_curr,
                rpm_target,
                ..bounded_rpm_st
            };
            put(&mut b_st580, 4, 1);
            assert_eq!(
                fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id0), Some(edge), &mut b_st580),
                status::OK
            );
            assert_eq!(get(&b_st580, 0x18), exp_curr);
            assert_eq!(get(&b_st580, 0x1c), exp_target);
        }

        // PWM-controlled cooler (`control_unit == 1`, `_nv027022rm`): ordinary ratio mode
        // (`0x465b70..0x465bb2`) vs `OBJPMU+0x91a` bounded mode (`0x465b3e..0x465cad`) with
        // independent expected literals.
        let pwm_ord_st = crate::gpu::fan_cooler::LivePmuFanStatus {
            cooler_type: 1,
            fw_cooler_type: 1,
            control_unit: 1,
            bounded_level_scale: false,
            ..pmu_st
        };
        put(&mut b_st580, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), None, Some(pwm_ord_st), &mut b_st580),
            status::OK
        );
        assert_eq!(get(&b_st580, 0x08), 0x0101);
        assert_eq!(get(&b_st580, 0x10), 0x3333); // 0x3333 / 0x10000
        assert_eq!(get(&b_st580, 0x18), 0x4ccd); // 0x4ccd / 0x10000
        assert_eq!(get(&b_st580, 0x1c), 0x4ccd);
        let pwm_bounded_st = crate::gpu::fan_cooler::LivePmuFanStatus {
            bounded_level_scale: true,
            ..pwm_ord_st
        };
        put(&mut b_st580, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), None, Some(pwm_bounded_st), &mut b_st580),
            status::OK
        );
        assert_eq!(get(&b_st580, 0x10), 0x4ccd);
        assert_eq!(get(&b_st580, 0x18), 0x6333); // bounded 0x4ccd in [0x3333, 0x10000]
        assert_eq!(get(&b_st580, 0x1c), 0x6333);
        for (pwm_val, exp_lvl) in [
            (0, 0),
            (0x2000, 0x4ccd),
            (0x3333, 0x4ccd),
            (0x1_0000, 0x1_0000),
        ] {
            put(&mut b_st580, 4, 1);
            assert_eq!(
                fan_cooler_get_status_with_pmu(
                    Some(pwm_val),
                    None,
                    Some(pwm_bounded_st),
                    &mut b_st580
                ),
                status::OK
            );
            assert_eq!(get(&b_st580, 0x18), exp_lvl);
            assert_eq!(get(&b_st580, 0x1c), exp_lvl);
        }

        // Equal bounds in `OBJPMU+0x91a` bounded mode (`_nv013269rm` / `_nv027022rm`): clamp
        // checks run before computing `span`, so `min == max` still yields `levelMin = 0x4ccd`
        // and maps `0 -> 0`, `<= min -> 0x4ccd`, `> min -> 0x10000` on both R580 and R620.
        let eq_rpm = crate::gpu::fan_cooler::LivePmuFanStatus {
            rpm_min: 1500,
            rpm_max: 1500,
            rpm_curr: 1500,
            rpm_target: 1600,
            ..bounded_rpm_st
        };
        put(&mut b_st580, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x5000), Some(id0), Some(eq_rpm), &mut b_st580),
            status::OK
        );
        assert_eq!(get(&b_st580, 0x10), 0x4ccd);
        assert_eq!(get(&b_st580, 0x18), 0x4ccd);
        assert_eq!(get(&b_st580, 0x1c), 0x1_0000);
        put(&mut b_st620, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x5000), Some(id0), Some(eq_rpm), &mut b_st620),
            status::OK
        );
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
            &b_st580,
            &mut translated,
        )
        .unwrap();
        assert_eq!(translated, b_st620);

        let eq_pwm = crate::gpu::fan_cooler::LivePmuFanStatus {
            pwm_min_fxp16: 0x8000,
            pwm_max_fxp16: 0x8000,
            ..pwm_bounded_st
        };
        for (pwm_val, exp_lvl) in [(0, 0), (0x8000, 0x4ccd), (0x9000, 0x1_0000)] {
            b_st580 = [0u8; 776];
            put(&mut b_st580, 4, 1);
            assert_eq!(
                fan_cooler_get_status_with_pmu(Some(pwm_val), None, Some(eq_pwm), &mut b_st580),
                status::OK
            );
            assert_eq!(get(&b_st580, 0x10), 0x4ccd);
            assert_eq!(get(&b_st580, 0x18), exp_lvl);
            assert_eq!(get(&b_st580, 0x1c), exp_lvl);
            put(&mut b_st620, 4, 1);
            assert_eq!(
                fan_cooler_get_status_with_pmu(Some(pwm_val), None, Some(eq_pwm), &mut b_st620),
                status::OK
            );
            crate::rmapi::r620_translate::decode_single_reply(
                crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
                &b_st580,
                &mut translated,
            )
            .unwrap();
            assert_eq!(translated, b_st620);
        }

        // Sparse cooler slot 1 (`mask = 0b10`) preserves its real BOARDOBJ slot index and
        // static cooler metadata across both GET_INFO and GET_STATUS (R580, R620, and
        // r620_translate), accepts `objMask == 0`, and rejects requests targeting slot 0.
        let id1 = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
            cooler_slot: 1,
            cooler_type: 2,
            info: quadro_info,
        };
        let sparse_st = crate::gpu::fan_cooler::LivePmuFanStatus {
            cooler_slot: 1,
            ..pmu_st
        };
        let mut s_info580 = [0u8; 528];
        assert_eq!(
            fan_cooler_get_info_with_pmu(Some(0x4ccd), Some(id1), Some(sparse_st), &mut s_info580),
            status::OK
        );
        assert_eq!(s_info580[0x00], 0xff);
        assert_eq!(get(&s_info580, 0x04), 0b10);
        assert_eq!(get(&s_info580, 0x08), 0b10);
        assert_eq!(get(&s_info580, 0x0c), 0xffff_ffff);
        assert_eq!(get(&s_info580, 0x10), 0); // slot 0 empty
        assert_eq!(get(&s_info580, 0x10 + 32), 2); // slot 1 type 2
        assert_eq!(get(&s_info580, 0x10 + 32 + 0x04), 0x47);
        assert_eq!(get(&s_info580, 0x10 + 32 + 0x14), 27_000);
        let mut s_info620 = [0u8; 1432];
        assert_eq!(
            fan_cooler_get_info_with_pmu(Some(0x4ccd), Some(id1), Some(sparse_st), &mut s_info620),
            status::OK
        );
        assert_eq!(get(&s_info620, 0x10), 0xffff_ffff);
        assert_eq!(get(&s_info620, 0x18 + 88), 2);
        assert_eq!(get(&s_info620, 0x18 + 88 + 0x18), 27_000);
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_INFO,
            &s_info580,
            &mut translated_info,
        )
        .unwrap();
        assert_eq!(translated_info, s_info620);

        let mut s_st580 = [0u8; 776];
        put(&mut s_st580, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id1), Some(sparse_st), &mut s_st580),
            status::INVALID_DATA
        );
        put(&mut s_st580, 4, 0b10);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id1), Some(sparse_st), &mut s_st580),
            status::OK
        );
        assert_eq!(get(&s_st580, 0x04), 0b10);
        assert_eq!(get(&s_st580, 0x08), 0); // slot 0 untouched
        assert_eq!(get(&s_st580, 0x08 + 48), 0x0202);
        assert_eq!(get(&s_st580, 0x08 + 48 + 0x04), 1320);
        assert_eq!(get(&s_st580, 0x08 + 48 + 0x24), 0x51eb);
        assert_eq!(get(&s_st580, 0x08 + 48 + 0x28), 1885);
        let mut s_st620 = [0u8; 844];
        put(&mut s_st620, 4, 0b10);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id1), Some(sparse_st), &mut s_st620),
            status::OK
        );
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
            &s_st580,
            &mut translated,
        )
        .unwrap();
        assert_eq!(translated, s_st620);

        // Transient PMU GET_STATUS fallback on a type-2 tach-corrected cooler (`pmu_status == None`,
        // `cooler_identity == Some(id1)`): GET_INFO preserves slot 1 (`mask = 0b10`, type `2`,
        // and all static cooler metadata) even when BAR0 SCI_FAN PWM is also unreadable (`None`),
        // while GET_STATUS rejects wrong masks with `INVALID_DATA` and treats missing RPM
        // telemetry as `NOT_SUPPORTED` in both ABIs rather than fabricating zeroed RPM fields.
        for pwm_opt in [Some(0x4ccd), None] {
            let mut fb_info580 = [0u8; 528];
            assert_eq!(
                fan_cooler_get_info_with_pmu(pwm_opt, Some(id1), None, &mut fb_info580),
                status::OK
            );
            assert_eq!(fb_info580[0x00], 0xff);
            assert_eq!(get(&fb_info580, 0x04), 0b10);
            assert_eq!(get(&fb_info580, 0x08), 0b10);
            assert_eq!(get(&fb_info580, 0x0c), 0xffff_ffff);
            assert_eq!(get(&fb_info580, 0x10 + 32), 2);
            assert_eq!(get(&fb_info580, 0x10 + 32 + 0x04), 0x47);
            assert_eq!(get(&fb_info580, 0x10 + 32 + 0x14), 27_000);
            let mut fb_info620 = [0u8; 1432];
            assert_eq!(
                fan_cooler_get_info_with_pmu(pwm_opt, Some(id1), None, &mut fb_info620),
                status::OK
            );
            assert_eq!(get(&fb_info620, 0x18 + 88), 2);
            crate::rmapi::r620_translate::decode_single_reply(
                crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_INFO,
                &fb_info580,
                &mut translated_info,
            )
            .unwrap();
            assert_eq!(translated_info, fb_info620);
        }
        let mut fb_st580 = [0u8; 776];
        put(&mut fb_st580, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id1), None, &mut fb_st580),
            status::INVALID_DATA
        );
        put(&mut fb_st580, 4, 0b10);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id1), None, &mut fb_st580),
            status::NOT_SUPPORTED
        );
        let mut fb_st620 = [0u8; 844];
        put(&mut fb_st620, 4, 0b10);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id1), None, &mut fb_st620),
            status::NOT_SUPPORTED
        );
        assert_eq!(
            fan_cooler_get_status_with_pmu(None, Some(id1), None, &mut fb_st580),
            status::NOT_SUPPORTED
        );

        // Type-1 PWM-only cooler fallback (`cooler_type = 1`, `control_unit = 1`,
        // `pmu_status == None`, `Some(pwm)`) reports slot 1 PWM levels and `pwmCurrent`
        // across R580/R620/r620_translate.
        let id1_pwm = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
            cooler_slot: 1,
            cooler_type: 1,
            info: crate::gpu::fan_cooler::LiveFanCoolerInfo {
                control_unit: 1,
                ..crate::gpu::fan_cooler::LiveFanCoolerInfo::DEFAULT
            },
        };
        put(&mut fb_st580, 4, 0b10);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id1_pwm), None, &mut fb_st580),
            status::OK
        );
        assert_eq!(get(&fb_st580, 0x04), 0b10);
        assert_eq!(get(&fb_st580, 0x08 + 48), 0x0001);
        assert_eq!(get(&fb_st580, 0x08 + 48 + 0x0c), 0x1_0000);
        assert_eq!(get(&fb_st580, 0x08 + 48 + 0x10), 0x4ccd);
        assert_eq!(get(&fb_st580, 0x08 + 48 + 0x14), 0x4ccd);
        assert_eq!(get(&fb_st580, 0x08 + 48 + 0x18), 0x4ccd);
        put(&mut fb_st620, 4, 0b10);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id1_pwm), None, &mut fb_st620),
            status::OK
        );
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
            &fb_st580,
            &mut translated,
        )
        .unwrap();
        assert_eq!(translated, fb_st620);

        // Legacy BAR0 path (cooler_identity == None, pmu_status == None) preserves exact pre-existing layout.
        let mut legacy = [0u8; 776];
        put(&mut legacy, 4, 1);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x8000), None, None, &mut legacy),
            status::OK
        );
        assert_eq!(get(&legacy, 0x08), FAN_COOLER_TYPE_ACTIVE_PWM);
        assert_eq!(get(&legacy, 0x0c), 0);
        assert_eq!(get(&legacy, 0x10), 0x8000);
        assert_eq!(get(&legacy, 0x18), 0x8000);
        assert_eq!(get(&legacy, 0x20), 0);
        assert_eq!(get(&legacy, 0x24), 0);
        assert_eq!(legacy[0x28], 0);
        assert_eq!(get(&legacy, 0x2c), 0);

        // Authoritative `cooler_identity` consistency when `pmu_status` disagrees on slot or
        // resolved cooler type, plus sentinel-filled buffer preservation on every error path.
        let mut stale_slot0_pmu = pmu_st;
        stale_slot0_pmu.cooler_slot = 0; // conflicts with id1 (slot 1, type 2)
        let mut info_id1 = [0u8; 528];
        assert_eq!(
            fan_cooler_get_info_with_pmu(
                Some(0x4ccd),
                Some(id1),
                Some(stale_slot0_pmu),
                &mut info_id1
            ),
            status::OK
        );
        assert_eq!(get(&info_id1, 0x04), 0b10);

        // PMU-sample-only path (`cooler_identity == None`, `pmu_status == Some(sparse_st)`):
        // GET_INFO and GET_STATUS resolve the same effective cooler (slot 1, type 2), so
        // feeding the actual advertised GET_INFO mask straight into GET_STATUS succeeds on both
        // R580 and R620 with matching translated replies.
        let mut pmu_only_info580 = [0u8; 528];
        assert_eq!(
            fan_cooler_get_info_with_pmu(
                Some(0x4ccd),
                None,
                Some(sparse_st),
                &mut pmu_only_info580
            ),
            status::OK
        );
        let advertised_mask_580 = get(&pmu_only_info580, 0x04);
        assert_eq!(advertised_mask_580, 0b10);
        assert_eq!(get(&pmu_only_info580, 0x10 + 32), 2);
        assert_eq!(pmu_only_info580[0x10 + 32 + 0x04 + 0x06], 2); // control_unit = 2 (RPM)
        assert_eq!(pmu_only_info580[0x10 + 32 + 0x04 + 0x07], 0xff); // absent tach_pin sentinel
        let mut pmu_only_info620 = [0u8; 1432];
        assert_eq!(
            fan_cooler_get_info_with_pmu(
                Some(0x4ccd),
                None,
                Some(sparse_st),
                &mut pmu_only_info620
            ),
            status::OK
        );
        let advertised_mask_620 = get(&pmu_only_info620, 0x04);
        assert_eq!(advertised_mask_620, 0b10);
        assert_eq!(get(&pmu_only_info620, 0x18 + 88), 2);
        assert_eq!(pmu_only_info620[0x18 + 88 + 0x08 + 0x06], 2); // control_unit = 2 (RPM)
        assert_eq!(pmu_only_info620[0x18 + 88 + 0x08 + 0x07], 0xff); // absent tach_pin sentinel
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_INFO,
            &pmu_only_info580,
            &mut translated_info,
        )
        .unwrap();
        assert_eq!(translated_info, pmu_only_info620);

        let mut pmu_only_st580 = [0u8; 776];
        put(&mut pmu_only_st580, 4, advertised_mask_580);
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                None,
                Some(sparse_st),
                &mut pmu_only_st580
            ),
            status::OK
        );
        assert_eq!(get(&pmu_only_st580, 0x04), 0b10);
        assert_eq!(get(&pmu_only_st580, 0x08 + 48), 0x0202);
        assert_eq!(get(&pmu_only_st580, 0x08 + 48 + 0x04), 1320);
        assert_eq!(get(&pmu_only_st580, 0x08 + 48 + 0x08), EXP_ORD_RPM_MIN);
        assert_eq!(get(&pmu_only_st580, 0x08 + 48 + 0x10), EXP_ORD_RPM_CURR);
        assert_eq!(get(&pmu_only_st580, 0x08 + 48 + 0x14), EXP_ORD_RPM_TARGET);
        let mut pmu_only_st620 = [0u8; 844];
        put(&mut pmu_only_st620, 4, advertised_mask_620);
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                None,
                Some(sparse_st),
                &mut pmu_only_st620
            ),
            status::OK
        );
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
            &pmu_only_st580,
            &mut translated,
        )
        .unwrap();
        assert_eq!(translated, pmu_only_st620);

        // Slot mismatch on type-2 identity: wrong mask 0b01 -> INVALID_DATA (untouched),
        // matching mask 0b10 -> NOT_SUPPORTED (untouched), empty mask 0 -> OK (untouched).
        let mut sentinel580 = [0xa5u8; 776];
        put(&mut sentinel580, 4, 0b01);
        let snap = sentinel580;
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id1),
                Some(stale_slot0_pmu),
                &mut sentinel580
            ),
            status::INVALID_DATA
        );
        assert_eq!(sentinel580, snap);

        put(&mut sentinel580, 4, 0b10);
        let snap = sentinel580;
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id1),
                Some(stale_slot0_pmu),
                &mut sentinel580
            ),
            status::NOT_SUPPORTED
        );
        assert_eq!(sentinel580, snap);

        put(&mut sentinel580, 4, 0);
        let snap = sentinel580;
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id1),
                Some(stale_slot0_pmu),
                &mut sentinel580
            ),
            status::OK
        );
        assert_eq!(sentinel580, snap);

        // Type mismatch on same slot (slot 1 type-2 identity + slot 1 type-3 PMU sample):
        // dropped -> NOT_SUPPORTED, sentinel buffer preserved.
        let mut stale_type3_pmu = sparse_st;
        stale_type3_pmu.cooler_type = 3;
        let mut sentinel580 = [0xa5u8; 776];
        put(&mut sentinel580, 4, 0b10);
        let snap = sentinel580;
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id1),
                Some(stale_type3_pmu),
                &mut sentinel580
            ),
            status::NOT_SUPPORTED
        );
        assert_eq!(sentinel580, snap);

        // Type-3 identity (including raw type 0 resolved to 3, `control_unit = 1` PWM) ignores
        // mismatched PMU sample (wrong slot or wrong type) and falls back cleanly to retained
        // slot/type + live PWM without leaking mismatched PMU fields.
        let id1_ty3 = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
            cooler_slot: 1,
            cooler_type: 0, // resolves to FAN_COOLER_TYPE_ACTIVE_PWM (3)
            info: crate::gpu::fan_cooler::LiveFanCoolerInfo {
                control_unit: 1,
                ..crate::gpu::fan_cooler::LiveFanCoolerInfo::DEFAULT
            },
        };
        for mismatched in [stale_slot0_pmu, sparse_st] {
            let mut st3 = [0u8; 776];
            put(&mut st3, 4, 0b10);
            assert_eq!(
                fan_cooler_get_status_with_pmu(
                    Some(0x4ccd),
                    Some(id1_ty3),
                    Some(mismatched),
                    &mut st3
                ),
                status::OK
            );
            assert_eq!(get(&st3, 0x04), 0b10);
            assert_eq!(get(&st3, 0x08 + 48), 0x0003);
            assert_eq!(get(&st3, 0x08 + 48 + 0x04), 0); // rpmCurr not leaked
            assert_eq!(get(&st3, 0x08 + 48 + 0x0c), 0x1_0000);
            assert_eq!(get(&st3, 0x08 + 48 + 0x10), 0x4ccd);
            assert_eq!(get(&st3, 0x08 + 48 + 0x14), 0x4ccd);
            assert_eq!(get(&st3, 0x08 + 48 + 0x18), 0x4ccd);
            assert_eq!(get(&st3, 0x08 + 48 + 0x1c), 0); // pwmRequested not leaked
            assert_eq!(st3[0x08 + 48 + 0x20], 0); // bMaxFanActive not leaked
        }

        // Unsupported `(host_type, control_unit)` combinations (`_nv027021rm` `0x464d99..0x464da8`,
        // `_nv027022rm` `0x465b07`, `_nv013269rm` `0x4661b6`) leave all four normalized level
        // fields (`levelMin`, `levelMax`, `levelCurrent`, `levelTarget`) zero while preserving
        // raw telemetry (`rpmCurr`, `pwmCurrent`, `pwmRequested`, `bMaxFanActive`, and type-2
        // `pwmActual`/`rpmTarget`/`rpmLast`), on both R580 and R620.
        for (host_ty, fw_ty, unit) in [
            (2u8, 2u8, 0u8), // type-2 with unspecified unit
            (2u8, 2u8, 3u8), // type-2 with unsupported unit 3
            (1u8, 1u8, 0u8), // type-1 with unspecified unit
            (1u8, 1u8, 2u8), // non-type-2 with RPM unit 2
            (3u8, 3u8, 2u8), // type-3 with RPM unit 2
            (3u8, 3u8, 3u8), // type-3 with unsupported unit 3
        ] {
            let unsup_id = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
                cooler_slot: 1,
                cooler_type: host_ty,
                info: crate::gpu::fan_cooler::LiveFanCoolerInfo {
                    control_unit: unit,
                    ..quadro_info
                },
            };
            let unsup_pmu = crate::gpu::fan_cooler::LivePmuFanStatus {
                cooler_slot: 1,
                cooler_type: host_ty,
                fw_cooler_type: fw_ty,
                control_unit: unit,
                ..pmu_st
            };
            let mut u580 = [0u8; 776];
            put(&mut u580, 4, 0b10);
            assert_eq!(
                fan_cooler_get_status_with_pmu(
                    Some(0x4ccd),
                    Some(unsup_id),
                    Some(unsup_pmu),
                    &mut u580
                ),
                status::OK
            );
            let e = 0x08 + 48;
            assert_eq!(get(&u580, e), u32::from(host_ty) | (u32::from(fw_ty) << 8));
            assert_eq!(get(&u580, e + 0x04), 1320); // raw rpmCurr preserved
            assert_eq!(get(&u580, e + 0x08), 0); // levelMin zero
            assert_eq!(get(&u580, e + 0x0c), 0); // levelMax zero
            assert_eq!(get(&u580, e + 0x10), 0); // levelCurrent zero
            assert_eq!(get(&u580, e + 0x14), 0); // levelTarget zero
            assert_eq!(get(&u580, e + 0x18), 0x4ccd); // raw pwmCurrent preserved
            assert_eq!(get(&u580, e + 0x1c), 0x6666); // raw pwmRequested preserved
            assert_eq!(u580[e + 0x20], 1); // raw bMaxFanActive preserved
            if host_ty == 2 {
                assert_eq!(get(&u580, e + 0x24), 0x51eb);
                assert_eq!(get(&u580, e + 0x28), 1885);
                assert_eq!(get(&u580, e + 0x2c), 1290);
            }
            let mut u620 = [0u8; 844];
            put(&mut u620, 4, 0b10);
            assert_eq!(
                fan_cooler_get_status_with_pmu(
                    Some(0x4ccd),
                    Some(unsup_id),
                    Some(unsup_pmu),
                    &mut u620
                ),
                status::OK
            );
            crate::rmapi::r620_translate::decode_single_reply(
                crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
                &u580,
                &mut translated,
            )
            .unwrap();
            assert_eq!(translated, u620);

            // Identity-only fallback for non-type-2 coolers with non-PWM units (0, 2, 3)
            // keeps all four normalized level fields zero while still reporting raw `pwmCurrent`.
            if host_ty != 2 {
                let mut f580 = [0u8; 776];
                put(&mut f580, 4, 0b10);
                assert_eq!(
                    fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(unsup_id), None, &mut f580),
                    status::OK
                );
                assert_eq!(get(&f580, e), u32::from(host_ty));
                assert_eq!(get(&f580, e + 0x08), 0);
                assert_eq!(get(&f580, e + 0x0c), 0);
                assert_eq!(get(&f580, e + 0x10), 0);
                assert_eq!(get(&f580, e + 0x14), 0);
                assert_eq!(get(&f580, e + 0x18), 0x4ccd);
                let mut f620 = [0u8; 844];
                put(&mut f620, 4, 0b10);
                assert_eq!(
                    fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(unsup_id), None, &mut f620),
                    status::OK
                );
                crate::rmapi::r620_translate::decode_single_reply(
                    crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
                    &f580,
                    &mut translated,
                )
                .unwrap();
                assert_eq!(translated, f620);
            }
        }

        // Empty GET_INFO replies (both headless and out-of-range slot >= 16) match between
        // native R620 (`01 00 00 00` header version, zeroed body) and `r620_translate` of R580,
        // which writes nothing.
        let bad_slot_info_id = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
            cooler_slot: 16,
            ..id0
        };
        for (pwm_opt, id_opt) in [(None, None), (Some(0x4ccd), Some(bad_slot_info_id))] {
            let mut empty_info580 = [0xa5u8; 528];
            assert_eq!(
                fan_cooler_get_info_with_pmu(pwm_opt, id_opt, None, &mut empty_info580),
                status::OK
            );
            assert!(empty_info580.iter().all(|&b| b == 0xa5));
            // The translation starts from a zeroed R580 request.
            empty_info580 = [0; 528];
            let mut empty_info620 = [0xa5u8; 1432];
            assert_eq!(
                fan_cooler_get_info_with_pmu(pwm_opt, id_opt, None, &mut empty_info620),
                status::OK
            );
            assert_eq!(get(&empty_info620, 0x00), 1);
            assert!(empty_info620[4..].iter().all(|&b| b == 0));
            crate::rmapi::r620_translate::decode_single_reply(
                crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_INFO,
                &empty_info580,
                &mut translated_info,
            )
            .unwrap();
            assert_eq!(translated_info, empty_info620);
        }

        // Control-unit reconciliation invariant across both R580 and R620 ABIs:
        // 1) Type-2 identity (`control_unit = 2` RPM) + same-slot type-2 PMU sample with
        //    conflicting `control_unit = 1` (PWM): GET_INFO advertises `control_unit = 2`,
        //    GET_STATUS drops the conflicting sample and returns NOT_SUPPORTED with sentinel
        //    buffers untouched on both R580 and R620.
        let conflicting_pwm_unit = crate::gpu::fan_cooler::LivePmuFanStatus {
            control_unit: 1,
            ..sparse_st
        };
        let mut cu_info580 = [0u8; 528];
        assert_eq!(
            fan_cooler_get_info_with_pmu(
                Some(0x4ccd),
                Some(id1),
                Some(conflicting_pwm_unit),
                &mut cu_info580
            ),
            status::OK
        );
        assert_eq!(cu_info580[0x10 + 32 + 0x04 + 0x06], 2);
        let mut cu_info620 = [0u8; 1432];
        assert_eq!(
            fan_cooler_get_info_with_pmu(
                Some(0x4ccd),
                Some(id1),
                Some(conflicting_pwm_unit),
                &mut cu_info620
            ),
            status::OK
        );
        assert_eq!(cu_info620[0x18 + 88 + 0x08 + 0x06], 2);
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_INFO,
            &cu_info580,
            &mut translated_info,
        )
        .unwrap();
        assert_eq!(translated_info, cu_info620);
        let mut cu_sent580 = [0xa5u8; 776];
        put(&mut cu_sent580, 4, 0b10);
        let snap580 = cu_sent580;
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id1),
                Some(conflicting_pwm_unit),
                &mut cu_sent580
            ),
            status::NOT_SUPPORTED
        );
        assert_eq!(cu_sent580, snap580);
        let mut cu_sent620 = [0xa5u8; 844];
        put(&mut cu_sent620, 4, 0b10);
        let snap620 = cu_sent620;
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id1),
                Some(conflicting_pwm_unit),
                &mut cu_sent620
            ),
            status::NOT_SUPPORTED
        );
        assert_eq!(cu_sent620, snap620);

        // 2) Type-3 identity (`control_unit = 1` PWM) + same-slot type-3 PMU sample with
        //    conflicting `control_unit = 2` (RPM): GET_INFO advertises `control_unit = 1`,
        //    GET_STATUS drops the conflicting PMU sample and falls back cleanly to retained PWM
        //    without leaking PMU tach/RPM fields across both R580 and R620.
        let id1_ty3_pwm = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
            cooler_slot: 1,
            cooler_type: 3,
            info: crate::gpu::fan_cooler::LiveFanCoolerInfo {
                control_unit: 1,
                ..crate::gpu::fan_cooler::LiveFanCoolerInfo::DEFAULT
            },
        };
        let conflicting_ty3_rpm = crate::gpu::fan_cooler::LivePmuFanStatus {
            cooler_type: 3,
            fw_cooler_type: 3,
            control_unit: 2,
            ..sparse_st
        };
        assert_eq!(
            fan_cooler_get_info_with_pmu(
                Some(0x4ccd),
                Some(id1_ty3_pwm),
                Some(conflicting_ty3_rpm),
                &mut cu_info580
            ),
            status::OK
        );
        assert_eq!(cu_info580[0x10 + 32 + 0x04 + 0x06], 1);
        assert_eq!(
            fan_cooler_get_info_with_pmu(
                Some(0x4ccd),
                Some(id1_ty3_pwm),
                Some(conflicting_ty3_rpm),
                &mut cu_info620
            ),
            status::OK
        );
        assert_eq!(cu_info620[0x18 + 88 + 0x08 + 0x06], 1);
        let mut cu_fb580 = [0u8; 776];
        put(&mut cu_fb580, 4, 0b10);
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id1_ty3_pwm),
                Some(conflicting_ty3_rpm),
                &mut cu_fb580
            ),
            status::OK
        );
        assert_eq!(get(&cu_fb580, 0x08 + 48), 0x0003);
        assert_eq!(get(&cu_fb580, 0x08 + 48 + 0x04), 0); // rpmCurr not leaked
        assert_eq!(get(&cu_fb580, 0x08 + 48 + 0x10), 0x4ccd);
        assert_eq!(get(&cu_fb580, 0x08 + 48 + 0x14), 0x4ccd);
        assert_eq!(get(&cu_fb580, 0x08 + 48 + 0x1c), 0); // pwmRequested not leaked
        let mut cu_fb620 = [0u8; 844];
        put(&mut cu_fb620, 4, 0b10);
        assert_eq!(
            fan_cooler_get_status_with_pmu(
                Some(0x4ccd),
                Some(id1_ty3_pwm),
                Some(conflicting_ty3_rpm),
                &mut cu_fb620
            ),
            status::OK
        );
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
            &cu_fb580,
            &mut translated,
        )
        .unwrap();
        assert_eq!(translated, cu_fb620);

        // 3) Unspecified sample `control_unit = 0` inherits authoritative `id1.info.control_unit = 2`
        //    (and vice versa: `id.info.control_unit = 0` inherits sample `control_unit = 2`), so
        //    GET_INFO and GET_STATUS agree on RPM level conversion across both R580 and R620.
        let unspec_cu_pmu = crate::gpu::fan_cooler::LivePmuFanStatus {
            control_unit: 0,
            ..sparse_st
        };
        let id1_unspec_cu = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
            info: crate::gpu::fan_cooler::LiveFanCoolerInfo {
                control_unit: 0,
                ..quadro_info
            },
            ..id1
        };
        for (id_case, pmu_case) in [(id1, unspec_cu_pmu), (id1_unspec_cu, sparse_st)] {
            assert_eq!(
                fan_cooler_get_info_with_pmu(
                    Some(0x4ccd),
                    Some(id_case),
                    Some(pmu_case),
                    &mut cu_info580
                ),
                status::OK
            );
            assert_eq!(cu_info580[0x10 + 32 + 0x04 + 0x06], 2);
            assert_eq!(
                fan_cooler_get_info_with_pmu(
                    Some(0x4ccd),
                    Some(id_case),
                    Some(pmu_case),
                    &mut cu_info620
                ),
                status::OK
            );
            assert_eq!(cu_info620[0x18 + 88 + 0x08 + 0x06], 2);
            crate::rmapi::r620_translate::decode_single_reply(
                crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_INFO,
                &cu_info580,
                &mut translated_info,
            )
            .unwrap();
            assert_eq!(translated_info, cu_info620);

            let mut cu_ok580 = [0u8; 776];
            put(&mut cu_ok580, 4, 0b10);
            assert_eq!(
                fan_cooler_get_status_with_pmu(
                    Some(0x4ccd),
                    Some(id_case),
                    Some(pmu_case),
                    &mut cu_ok580
                ),
                status::OK
            );
            assert_eq!(get(&cu_ok580, 0x08 + 48), 0x0202);
            assert_eq!(get(&cu_ok580, 0x08 + 48 + 0x08), EXP_ORD_RPM_MIN);
            assert_eq!(get(&cu_ok580, 0x08 + 48 + 0x10), EXP_ORD_RPM_CURR);
            assert_eq!(get(&cu_ok580, 0x08 + 48 + 0x14), EXP_ORD_RPM_TARGET);
            let mut cu_ok620 = [0u8; 844];
            put(&mut cu_ok620, 4, 0b10);
            assert_eq!(
                fan_cooler_get_status_with_pmu(
                    Some(0x4ccd),
                    Some(id_case),
                    Some(pmu_case),
                    &mut cu_ok620
                ),
                status::OK
            );
            crate::rmapi::r620_translate::decode_single_reply(
                crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
                &cu_ok580,
                &mut translated,
            )
            .unwrap();
            assert_eq!(translated, cu_ok620);
        }

        // Sentinel-filled buffer preservation on remaining error paths (undersized, intermediate,
        // and oversized ABI sizes returning INVALID_ARGUMENT per stock `_nv015942rm` `0x97ee2..0x97ee5`,
        // headless, invalid slot, invalid/legacy-zero mask, missing PWM, missing type-2 PMU).
        for len in [527usize, 600, 1433] {
            let mut buf = [0xa5u8; 1433];
            let snap = buf;
            assert_eq!(
                fan_cooler_get_info_with_pmu(Some(0x4ccd), Some(id0), None, &mut buf[..len]),
                status::INVALID_ARGUMENT
            );
            assert_eq!(buf, snap);
            assert_eq!(
                fan_cooler_get_info_with_pmu(None, None, None, &mut buf[..len]),
                status::INVALID_ARGUMENT
            );
            assert_eq!(buf, snap);
        }
        for (len, req_mask) in [(775usize, 1u32), (777, 0), (777, 1), (845, 0), (845, 1)] {
            let mut buf = [0xa5u8; 845];
            put(&mut buf, 4, req_mask);
            let snap = buf;
            assert_eq!(
                fan_cooler_get_status_with_pmu(
                    Some(0x4ccd),
                    Some(id0),
                    Some(pmu_st),
                    &mut buf[..len]
                ),
                status::INVALID_ARGUMENT
            );
            assert_eq!(buf, snap);
            assert_eq!(
                fan_cooler_get_status_with_pmu(Some(0x8000), None, None, &mut buf[..len]),
                status::INVALID_ARGUMENT
            );
            assert_eq!(buf, snap);
            assert_eq!(
                fan_cooler_get_status_with_pmu(None, None, None, &mut buf[..len]),
                status::INVALID_ARGUMENT
            );
            assert_eq!(buf, snap);
        }
        let mut s_headless = [0xa5u8; 776];
        put(&mut s_headless, 4, 1);
        let snap = s_headless;
        assert_eq!(
            fan_cooler_get_status_with_pmu(None, None, None, &mut s_headless),
            status::NOT_SUPPORTED
        );
        assert_eq!(s_headless, snap);
        assert_eq!(
            fan_cooler_get_status_with_pmu(None, Some(id0), None, &mut s_headless),
            status::NOT_SUPPORTED
        );
        assert_eq!(s_headless, snap);
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(id0), None, &mut s_headless),
            status::NOT_SUPPORTED
        );
        assert_eq!(s_headless, snap);
        let bad_slot_id = crate::gpu::fan_cooler::LiveFanCoolerIdentity {
            cooler_slot: 16,
            ..id0
        };
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x4ccd), Some(bad_slot_id), None, &mut s_headless),
            status::INVALID_ARGUMENT
        );
        assert_eq!(s_headless, snap);
        put(&mut s_headless, 4, 0);
        let snap = s_headless;
        assert_eq!(
            fan_cooler_get_status_with_pmu(Some(0x8000), None, None, &mut s_headless),
            status::INVALID_ARGUMENT
        );
        assert_eq!(s_headless, snap);
    }

    #[test]
    fn read_prom_vbios_pwr_limits_parses_gm200_980ti_policy30() {
        let mut prom = prom_with_tokens(8, &[(0x50, 2, 0x30, 0x300)]);
        bit_header_at(&mut prom, 0x1b0, 12, 8, 1, true);
        prom[0x400 + 0x43] = 0;
        prom[0x500 + 0x43] = 0;
        // BIT 'P' +0x2c -> Power Policy Table 3.0 at 0x380.
        prom[0x300 + 0x2c..0x300 + 0x30].copy_from_slice(&0x0380u32.to_le_bytes());
        // Header from physical MSI GeForce GTX 980 Ti (GM200, 1462:3232, VBIOS 84.00.36.00.07):
        // ver=0x30, hdr_sz=31, ent_sz=46, ent_cnt=15, tgpPolicyIdx=5.
        prom[0x380] = 0x30;
        prom[0x381] = 31;
        prom[0x382] = 46;
        prom[0x383] = 15;
        prom[0x38a] = 5;
        let e5 = 0x380 + 31 + 5 * 46;
        prom[e5] = 0x21;
        prom[e5 + 1] = 0x03;
        prom[e5 + 2..e5 + 6].copy_from_slice(&150_000u32.to_le_bytes());
        prom[e5 + 6..e5 + 10].copy_from_slice(&275_000u32.to_le_bytes());
        prom[e5 + 10..e5 + 14].copy_from_slice(&300_000u32.to_le_bytes());

        assert_eq!(
            read_prom_vbios_pwr_limits(prom_reader(&prom)),
            Some(PwrLimits {
                min_mw: 150_000,
                default_mw: 275_000,
                max_mw: 300_000,
            })
        );

        // No TGP policy, and the next index (+0x0d) names the empty entry 0.
        prom[0x38a] = 0xff;
        assert_eq!(read_prom_vbios_pwr_limits(prom_reader(&prom)), None);

        // 0x4x has a separate stock parser that is not handled here.
        prom[0x38a] = 5;
        prom[0x380] = 0x40;
        assert_eq!(read_prom_vbios_pwr_limits(prom_reader(&prom)), None);
    }

    #[test]
    fn read_prom_vbios_ina3221_parses_gm200_dcb_and_pwr_sensors() {
        // Exact MSI GeForce GTX 980 Ti GAMING 6G (GM200, VBIOS 84.00.36.00.07) layout:
        // DCB 4.1 -> I2C ports (4.1, port[0] = 0x1000_03e0 -> PMGR port 0),
        // DCB+0x12 I2C devices (4.0, dev[0] = 4e 80 00 00 -> INA3221 @ 7-bit 0x40, port 0),
        // BIT 'P' +0x28 Power Sensors (2.0, entry[0] = type 1, dev 0, shunts [5, 5, 5] mOhm).
        let mut prom = [0u8; 0x600];
        // DCB pointer at 0x36 -> 0x200
        prom[0x36..0x38].copy_from_slice(&0x0200u16.to_le_bytes());
        prom[0x200] = 0x41;
        prom[0x201] = 27;
        prom[0x204..0x206].copy_from_slice(&0x0240u16.to_le_bytes()); // DCB+0x04 I2C ports
        prom[0x206..0x20a].copy_from_slice(&0x4edc_bdcbu32.to_le_bytes()); // "DCBN"
        prom[0x212..0x214].copy_from_slice(&0x0280u16.to_le_bytes()); // DCB+0x12 I2C devices

        // DCB I2C port table at 0x240: ver=0x41, hsz=6, cnt=3, esz=4, primary=2, secondary=0x0f
        prom[0x240..0x246].copy_from_slice(&[0x41, 0x06, 0x03, 0x04, 0x02, 0x0f]);
        prom[0x246..0x24a].copy_from_slice(&0x1000_03e0u32.to_le_bytes());
        prom[0x24a..0x24e].copy_from_slice(&0x8000_03e1u32.to_le_bytes());
        prom[0x24e..0x252].copy_from_slice(&0x8000_03e2u32.to_le_bytes());

        // DCB I2C devices table at 0x280: ver=0x40, hsz=5, cnt=2, esz=4
        prom[0x280..0x285].copy_from_slice(&[0x40, 0x05, 0x02, 0x04, 0x01]);
        prom[0x285..0x289].copy_from_slice(&[0x4e, 0x80, 0x00, 0x00]);
        prom[0x289..0x28d].copy_from_slice(&[0xff, 0x00, 0x00, 0x00]);

        // BIT 'P' data at 0x300 (0x30 bytes), slot +0x28 -> 0x400
        prom[0x328..0x32c].copy_from_slice(&0x0400u32.to_le_bytes());
        // Power Sensors Table v2.0 at 0x400: ver=0x20, hsz=8, esz=21, ecnt=1
        prom[0x400..0x408].copy_from_slice(&[0x20, 0x08, 0x15, 0x01, 0xff, 0x8b, 0x00, 0x00]);
        prom[0x408..0x41d].copy_from_slice(&[
            0x01, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0x05, 0x00, 0x05, 0x00, 0x07, 0x78, 0x00,
            0x00, 0x34, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]);

        // BIT header at 0x1b0 with 1 token ('P' v2) and zero-sum checksum.
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = 6;
        prom[0x1ba] = 1;
        let sum = prom[0x1b0..0x1bb]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        prom[0x1bb] = sum.wrapping_neg();
        prom[0x1bc..0x1c2].copy_from_slice(&[b'P', 0x02, 0x30, 0x00, 0x00, 0x03]);

        assert_eq!(
            read_prom_vbios_ina3221(prom_reader(&prom)),
            Some(VbiosIna3221 {
                port: 2,
                addr_7bit: 0x40,
                shunts_fxp8_8: [0x0500, 0x0500, 0x0500],
            })
        );

        // Pascal Tesla P40 (GP102, 10de:1b38) Power Sensors v2.0 entry: `entry[2] = 0x01`
        // (`bUseFx8_8 = true`) with UFXP8.8 shunts `[0x0500, 0x0500, 0x0500]` (5.0 mOhm).
        prom[0x408..0x41d].copy_from_slice(&[
            0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x05, 0x00, 0x05, 0x00, 0x05, 0x07, 0x74, 0x00,
            0x30, 0xcb, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]);
        assert_eq!(
            read_prom_vbios_ina3221(prom_reader(&prom)),
            Some(VbiosIna3221 {
                port: 2,
                addr_7bit: 0x40,
                shunts_fxp8_8: [0x0500, 0x0500, 0x0500],
            })
        );

        // Bit 20 (`entry[2] & 0x10`) selects secondary port (`DCB_I2C_HDR[5]`).
        prom[0x245] = 0x01;
        prom[0x287] = 0x10;
        assert_eq!(
            read_prom_vbios_ina3221(prom_reader(&prom)),
            Some(VbiosIna3221 {
                port: 1,
                addr_7bit: 0x40,
                shunts_fxp8_8: [0x0500, 0x0500, 0x0500],
            })
        );
        prom[0x245] = 0x0f;
        assert_eq!(read_prom_vbios_ina3221(prom_reader(&prom)), None);
        prom[0x287] = 0x00;

        // Non-INA3221 I2C device type (e.g. 0x45) -> None.
        prom[0x285] = 0x45;
        assert_eq!(read_prom_vbios_ina3221(prom_reader(&prom)), None);
        prom[0x285] = 0x4e;

        // Invalid 7-bit INA3221 address (outside 0x40..=0x43) -> None.
        prom[0x286] = 0x90;
        assert_eq!(read_prom_vbios_ina3221(prom_reader(&prom)), None);
        prom[0x286] = 0x80;

        // Tesla M10 (GM107, 10de:13bd): I2C port table 4.0 with a 5-byte header, both ports in +4
        // (primary=2, secondary=1), and sensor entry[0] with shunts [10, 10, 5] mOhm.
        prom[0x240..0x251].copy_from_slice(&[
            0x40, 0x05, 0x03, 0x04, 0x12, 0x80, 0x00, 0x00, 0x05, 0x81, 0x00, 0x00, 0xff, 0x82,
            0x00, 0x00, 0x05,
        ]);
        prom[0x408..0x41d].copy_from_slice(&[
            0x01, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x0a, 0x00, 0x05, 0x00, 0x07, 0x76, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]);
        let m10 = Some(VbiosIna3221 {
            port: 2,
            addr_7bit: 0x40,
            shunts_fxp8_8: [0x0a00, 0x0a00, 0x0500],
        });
        assert_eq!(read_prom_vbios_ina3221(prom_reader(&prom)), m10);
        // With the ports swapped, only the secondary one reaches the sensor.
        prom[0x244] = 0x21;
        assert_eq!(read_prom_vbios_ina3221(prom_reader(&prom)), None);
        prom[0x287] = 0x10;
        assert_eq!(read_prom_vbios_ina3221(prom_reader(&prom)), m10);
        // A 4.1 table needs the sixth header byte.
        prom[0x240] = 0x41;
        assert_eq!(read_prom_vbios_ina3221(prom_reader(&prom)), None);
        prom[0x240] = 0x40;

        // Corrupt DCB signature -> None.
        prom[0x206] = 0x00;
        assert_eq!(read_prom_vbios_ina3221(prom_reader(&prom)), None);
    }

    #[test]
    fn pmgr_pwr_monitor_status_with_mw_preserves_low_and_high_power() {
        let mut buf = [0u8; 16916];
        assert_eq!(
            pmgr_pwr_monitor_status_with_mw(0, &mut buf),
            status::NOT_SUPPORTED
        );
        for &mw in &[620u32, 19_270, 350_000] {
            buf.fill(0);
            assert_eq!(pmgr_pwr_monitor_status_with_mw(mw, &mut buf), status::OK);
            for &off in &[0x008usize, 0x010, 0x024] {
                assert_eq!(
                    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()),
                    mw
                );
            }
        }
    }

    #[test]
    fn perf_pstate_and_vpstate_with_clocks_scale_to_vbios_and_keep_gv100_baseline() {
        extern crate std;
        let word =
            |buf: &[u8], off: usize| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        let half = |buf: &[u8], off: usize| u16::from_le_bytes([buf[off], buf[off + 1]]);

        // 1. None preserves the four GV100 baseline tables byte-for-byte.
        let mut p_info_base = std::vec![0u8; 14988];
        let mut p_info_none = std::vec![0u8; 14988];
        assert_eq!(perf_pstates_info(&mut p_info_base), status::OK);
        assert_eq!(
            perf_pstates_info_with_clocks(None, &mut p_info_none),
            status::OK
        );
        assert_eq!(p_info_base, p_info_none);

        let mut p_stat_base = std::vec![0u8; 19724];
        let mut p_stat_none = std::vec![0u8; 19724];
        assert_eq!(perf_pstates_status(&mut p_stat_base), status::OK);
        assert_eq!(
            perf_pstates_status_with_clocks(None, &mut p_stat_none),
            status::OK
        );
        assert_eq!(p_stat_base, p_stat_none);

        let mut vp_info_base = std::vec![0u8; 67396];
        let mut vp_info_none = std::vec![0u8; 67396];
        assert_eq!(perf_vpstates_info(&mut vp_info_base), status::OK);
        assert_eq!(
            perf_vpstates_info_with_clocks(None, &mut vp_info_none),
            status::OK
        );
        assert_eq!(vp_info_base, vp_info_none);

        let mut vp_ctrl_base = std::vec![0u8; 34720];
        let mut vp_ctrl_none = std::vec![0u8; 34720];
        assert_eq!(perf_vpstates_control(&mut vp_ctrl_base), status::OK);
        assert_eq!(
            perf_vpstates_control_with_clocks(None, &mut vp_ctrl_none),
            status::OK
        );
        assert_eq!(vp_ctrl_base, vp_ctrl_none);

        // 2. GV100-SXM2-32GB VBIOS ratings match the GV100 baseline byte-for-byte.
        let gv100 = Some(VbiosP0Clocks {
            base_gpc_khz: 1_290_000,
            boost_gpc_khz: 1_530_000,
            cuda_max_gpc_khz: 1_530_000,
            p0_gpc_max_khz: 1_530_000,
            p0_mclk_khz: 877_000,
        });
        let mut gv_info = std::vec![0u8; 14988];
        let mut gv_stat = std::vec![0u8; 19724];
        let mut gv_vp_info = std::vec![0u8; 67396];
        let mut gv_vp_ctrl = std::vec![0u8; 34720];
        assert_eq!(
            perf_pstates_info_with_clocks(gv100, &mut gv_info),
            status::OK
        );
        assert_eq!(
            perf_pstates_status_with_clocks(gv100, &mut gv_stat),
            status::OK
        );
        assert_eq!(
            perf_vpstates_info_with_clocks(gv100, &mut gv_vp_info),
            status::OK
        );
        assert_eq!(
            perf_vpstates_control_with_clocks(gv100, &mut gv_vp_ctrl),
            status::OK
        );
        assert_eq!(gv_info, p_info_base);
        assert_eq!(gv_stat, p_stat_base);
        assert_eq!(gv_vp_info, vp_info_base);
        assert_eq!(gv_vp_ctrl, vp_ctrl_base);

        let quadro = Some(VbiosP0Clocks {
            boost_gpc_khz: 1_627_000,
            cuda_max_gpc_khz: 1_912_000,
            p0_gpc_max_khz: 2_000_000,
            base_gpc_khz: 1_132_000,
            p0_mclk_khz: 850_000,
        });
        assert_eq!(
            perf_vpstates_with_clocks(quadro, true, true, &mut gv_vp_info),
            status::OK
        );
        assert_eq!(
            perf_vpstates_with_clocks(quadro, false, true, &mut gv_vp_ctrl),
            status::OK
        );
        for (reply, customer, turbo) in [(&gv_vp_info, 0x154, 0x364), (&gv_vp_ctrl, 0xb0, 0x1c0)] {
            assert_eq!(half(reply, customer + 6), 1912);
            assert_eq!(half(reply, turbo + 6), 1627);
        }

        // 3. Tesla P4 VBIOS ratings (885.5 / 1113.5 MHz base/boost, 1531 MHz P0 max, 3003 MHz MCLK).
        let p4 = Some(VbiosP0Clocks {
            base_gpc_khz: 885_500,
            boost_gpc_khz: 1_113_500,
            cuda_max_gpc_khz: 1_113_500,
            p0_gpc_max_khz: 1_531_000,
            p0_mclk_khz: 3_003_000,
        });
        assert_eq!(perf_pstates_info_with_clocks(p4, &mut gv_info), status::OK);
        assert_eq!(
            perf_pstates_status_with_clocks(p4, &mut gv_stat),
            status::OK
        );
        for (buf, gpc_base) in [(&gv_info, 0x5a0usize), (&gv_stat, 0x750usize)] {
            assert_eq!(word(buf, gpc_base), 135_000);
            assert_eq!(word(buf, gpc_base + 4), 135_000);
            assert_eq!(word(buf, gpc_base + 8), 1_531_000);
            assert_eq!(word(buf, gpc_base + 12), 1_531_000);
            assert_eq!(word(buf, gpc_base + 16), 555_000);
            assert_eq!(word(buf, gpc_base + 20), 555_000);
            for i in 0..6 {
                assert_eq!(word(buf, gpc_base + 0x38 + i * 4), 3_003_000);
            }
        }
        assert_eq!(
            perf_vpstates_info_with_clocks(p4, &mut gv_vp_info),
            status::OK
        );
        for k in 0..4 {
            assert_eq!(half(&gv_vp_info, 0x4c + 6 + k * 2), 885);
            assert_eq!(half(&gv_vp_info, 0x4c + 6 + 16 + k * 2), 3003);
            assert_eq!(half(&gv_vp_info, 0x154 + 6 + k * 2), 1113);
            assert_eq!(half(&gv_vp_info, 0x25c + 6 + k * 2), 885);
            assert_eq!(half(&gv_vp_info, 0x364 + 6 + k * 2), 1531);
        }
        assert_eq!(
            perf_vpstates_control_with_clocks(p4, &mut gv_vp_ctrl),
            status::OK
        );
        for k in 0..2 {
            assert_eq!(half(&gv_vp_ctrl, 0x28 + 6 + k * 2), 885);
            assert_eq!(half(&gv_vp_ctrl, 0x28 + 6 + 8 + k * 2), 3003);
            assert_eq!(half(&gv_vp_ctrl, 0xb0 + 6 + k * 2), 1113);
            assert_eq!(half(&gv_vp_ctrl, 0x138 + 6 + k * 2), 885);
            assert_eq!(half(&gv_vp_ctrl, 0x1c0 + 6 + k * 2), 1531);
        }

        // 4. Maxwell partial VBIOS ratings (no P0 table / base=0 / cuda_max=0 / p0_gpc_max=0).
        let maxwell = Some(VbiosP0Clocks {
            base_gpc_khz: 0,
            boost_gpc_khz: 1_178_000,
            cuda_max_gpc_khz: 0,
            p0_gpc_max_khz: 0,
            p0_mclk_khz: 3_505_000,
        });
        assert_eq!(
            perf_pstates_info_with_clocks(maxwell, &mut gv_info),
            status::OK
        );
        assert_eq!(word(&gv_info, 0x5a0), 135_000);
        assert_eq!(word(&gv_info, 0x5a8), 1_178_000);
        assert_eq!(word(&gv_info, 0x5b0), 555_000);
        assert_eq!(word(&gv_info, 0x5d8), 3_505_000);
        assert_eq!(
            perf_vpstates_info_with_clocks(maxwell, &mut gv_vp_info),
            status::OK
        );
        assert_eq!(half(&gv_vp_info, 0x4c + 6), 1178);
        assert_eq!(half(&gv_vp_info, 0x4c + 6 + 16), 3505);
        assert_eq!(half(&gv_vp_info, 0x154 + 6), 1178);
        assert_eq!(half(&gv_vp_info, 0x364 + 6), 1178);
    }

    #[test]
    fn vbios_thermal_device_table_decodes_p4_and_multi_device_and_rejects_bad() {
        // Construct a synthetic expansion-ROM image resembling Tesla P4:
        // image 0 = 0x2000, image 1 = 0x1000 (`expansion_delta = 0x1000`), BIT 'P' v2 with
        // +0x14 pointing into image 1 (`raw = 0x2200 -> adj = 0x3200`).
        let mut prom = [0u8; 0x4000];
        prom[0..2].copy_from_slice(&[0x55, 0xaa]);
        prom[0x18..0x1a].copy_from_slice(&0x1cu16.to_le_bytes());
        prom[0x1c..0x20].copy_from_slice(b"PCIR");
        prom[0x1c + 0x10..0x1c + 0x12].copy_from_slice(&0x10u16.to_le_bytes()); // 0x2000
        prom[0x1c + 0x15] = 0x00;

        prom[0x2000..0x2002].copy_from_slice(&[0x55, 0xaa]);
        prom[0x2000 + 0x18..0x2000 + 0x1a].copy_from_slice(&0x1cu16.to_le_bytes());
        prom[0x201c..0x2020].copy_from_slice(b"PCIR");
        prom[0x201c + 0x10..0x201c + 0x12].copy_from_slice(&0x08u16.to_le_bytes()); // 0x1000
        prom[0x201c + 0x14] = 0x03;
        prom[0x201c + 0x15] = 0x80;

        bit_header_at(&mut prom, 0x100, 12, 6, 1, true);
        // Token 'P' (0x50), v2, size 0x20, dptr 0x200
        prom[0x10c] = 0x50;
        prom[0x10d] = 2;
        prom[0x10e..0x110].copy_from_slice(&0x20u16.to_le_bytes());
        prom[0x110..0x112].copy_from_slice(&0x200u16.to_le_bytes());
        prom[0x214..0x218].copy_from_slice(&0x2200u32.to_le_bytes());
        // Tesla P4 Thermal Device Table at 0x3200: 10 04 03 04 | 01 00 00 | 00 00 00 ...
        prom[0x3200..0x3208].copy_from_slice(&[0x10, 0x04, 0x03, 0x04, 0x01, 0x00, 0x00, 0x00]);

        let mut dev = VbiosThermalDevice::EMPTY;
        assert!(read_prom_vbios_thermal_device_into(
            prom_reader(&prom),
            &mut dev
        ));
        assert_eq!(dev.device_mask, 0x1);
        assert_eq!(
            dev.entries[0],
            VbiosThermalDeviceEntry {
                dev_type: 1,
                param0: 1
            }
        );

        let mut out = [0xffu8; 1812];
        assert_eq!(
            thermal_device_info_with_vbios(Some(&dev), &mut out),
            status::OK
        );
        assert_eq!(get(&out, 0x000), 1);
        assert_eq!(get(&out, 0x004), 1);
        assert_eq!(get(&out, 0x014), 1);
        assert_eq!(get(&out, 0x018), 0x100);
        assert!(out[0x01c..].iter().all(|&b| b == 0));

        // Multi-device v1.0 table with entry_size=4: GPU_SCI(flag=1), skipped(0), I2C(0x41 -> 0x09, idx=2),
        // GPU_GPC_COMBINED(0x03), GPU_GPC_SCI(0x70 -> 0x10, idx=3), HBM2(0x71 -> 0x11).
        prom[0x3200..0x3204].copy_from_slice(&[0x10, 0x04, 0x04, 0x06]);
        prom[0x3204..0x3208].copy_from_slice(&[0x01, 0x01, 0x00, 0x00]);
        prom[0x3208..0x320c].copy_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        prom[0x320c..0x3210].copy_from_slice(&[0x41, 0x02, 0x00, 0x00]);
        prom[0x3210..0x3214].copy_from_slice(&[0x03, 0x99, 0x00, 0x00]);
        prom[0x3214..0x3218].copy_from_slice(&[0x70, 0x03, 0x00, 0x00]);
        prom[0x3218..0x321c].copy_from_slice(&[0x71, 0x88, 0x00, 0x00]);
        assert!(read_prom_vbios_thermal_device_into(
            prom_reader(&prom),
            &mut dev
        ));
        assert_eq!(dev.device_mask, 0b11_1101);
        assert_eq!(
            thermal_device_info_with_vbios(Some(&dev), &mut out),
            status::OK
        );
        assert_eq!(get(&out, 0x004), 0x3d);
        assert_eq!((get(&out, 0x014), get(&out, 0x018)), (0x01, 0x100));
        assert_eq!((get(&out, 0x04c), get(&out, 0x050)), (0x00, 0x000));
        assert_eq!((get(&out, 0x084), get(&out, 0x088)), (0x09, 0x200));
        assert_eq!((get(&out, 0x0bc), get(&out, 0x0c0)), (0x03, 0x000));
        assert_eq!((get(&out, 0x0f4), get(&out, 0x0f8)), (0x10, 0x300));
        assert_eq!((get(&out, 0x12c), get(&out, 0x130)), (0x11, 0x000));

        // Slot 0x14 == 0 => valid empty table (device_mask = 0).
        prom[0x214..0x218].copy_from_slice(&0u32.to_le_bytes());
        assert!(read_prom_vbios_thermal_device_into(
            prom_reader(&prom),
            &mut dev
        ));
        assert_eq!(dev.device_mask, 0);

        // Unsupported v2.0 version (0x20), unsupported RM class (0x20 -> 0x06), or missing token => false.
        prom[0x214..0x218].copy_from_slice(&0x2200u32.to_le_bytes());
        prom[0x3200] = 0x20;
        assert!(!read_prom_vbios_thermal_device_into(
            prom_reader(&prom),
            &mut dev
        ));
        prom[0x3200..0x3208].copy_from_slice(&[0x10, 0x04, 0x03, 0x01, 0x20, 0x00, 0x00, 0x00]);
        assert!(!read_prom_vbios_thermal_device_into(
            prom_reader(&prom),
            &mut dev
        ));
        assert!(!read_prom_vbios_thermal_device_into(|_| 0, &mut dev));

        // None fallback keeps GV100 table intact.
        assert_eq!(thermal_device_info_with_vbios(None, &mut out), status::OK);
        assert_eq!(get(&out, 0x004), 0xfa7f);
    }

    fn assert_pwr_arb_cases(facts: &mut crate::rmapi::gpu::GpuFacts, cases: &[(u32, bool, u32)]) {
        let mut req = [0u8; 12];
        for &(mw, ok, expected_slot) in cases {
            put(&mut req, 4, mw);
            let st = pmgr_pwr_policy_limit_arb_input_set_for_limits(
                facts.pwr_limits(),
                &mut facts.power_limit_mw,
                &mut req,
            );
            assert_eq!(
                st,
                if ok {
                    status::OK
                } else {
                    status::INVALID_ARGUMENT
                }
            );
            assert_eq!(facts.power_limit_mw, expected_slot);
        }
    }

    #[test]
    fn gp102_1080_ti_pwr_limits_fallback_and_vbios_precedence() {
        use crate::rmapi::gpu::GpuFacts;

        const GP102_ARCH: [u32; 3] = [0x130, 0x2, 0x1];
        const GP102_1080TI_PCI: u32 = 0x1b06_10de;
        const GP102_P40_PCI: u32 = 0x1b38_10de;
        const DISTINCT_VBIOS_LIMITS: PwrLimits = PwrLimits {
            min_mw: 130_000,
            default_mw: 260_000,
            max_mw: 320_000,
        };

        let fallback = pwr_limits_for_board(GP102_ARCH, GP102_1080TI_PCI);
        assert_eq!(fallback, GP102_GTX_1080_TI_PWR_LIMITS);
        assert_eq!(
            (fallback.min_mw, fallback.default_mw, fallback.max_mw),
            (125_000, 250_000, 300_000)
        );
        // Other GP102 boards (e.g. Tesla P40) keep the generic fallback until observed.
        assert_eq!(
            pwr_limits_for_board(GP102_ARCH, GP102_P40_PCI),
            pwr_limits_for_arch(GP102_ARCH)
        );
        // Tesla P4 (GP104, 10de:1bb3) uses its 60..=75 W fallback envelope while other GP104
        // boards (e.g. GTX 1080 10de:1b80) stay on the generic GP10x fallback.
        const GP104_ARCH: [u32; 3] = [0x130, 4, 0xa1];
        assert_eq!(
            pwr_limits_for_board(GP104_ARCH, 0x1bb3_10de),
            GP104_TESLA_P4_PWR_LIMITS
        );
        assert_eq!(
            pwr_limits_for_board(GP104_ARCH, 0x1b80_10de),
            pwr_limits_for_arch(GP104_ARCH)
        );
        let mut p4_facts = GpuFacts::new(0x1340_00a1, 0x1bb3_10de, 0, 0xa1);
        assert_eq!(p4_facts.pwr_limits(), GP104_TESLA_P4_PWR_LIMITS);
        assert_eq!(p4_facts.power_limit_mw, 75_000);
        assert_pwr_arb_cases(
            &mut p4_facts,
            &[
                (75_000, true, 75_000),
                (76_000, false, 75_000),
                (59_000, false, 75_000),
                (60_000, true, 60_000),
            ],
        );

        // Before VBIOS limits are loaded, GpuFacts uses the 125..=300 W GTX 1080 Ti fallback
        // (default 250 W) and arbitration preserves the current cap on rejected requests.
        let mut facts = GpuFacts::new(0x1320_00a1, GP102_1080TI_PCI, 0, 0xa1);
        assert_eq!(facts.pwr_limits(), GP102_GTX_1080_TI_PWR_LIMITS);
        assert_eq!(facts.power_limit_mw, 250_000);
        assert_pwr_arb_cases(
            &mut facts,
            &[
                (300_000, true, 300_000),
                (301_000, false, 300_000),
                (124_000, false, 300_000),
                (125_000, true, 125_000),
            ],
        );

        // Synthetic expansion-ROM-shifted Power Policy v3.0 parser fixture (unit test only,
        // not captured VBIOS evidence) encoding a distinct SKU envelope (130 W / 260 W / 320 W)
        // at tgpPolicyIdx = 2 so we verify both PROM parsing and VBIOS-over-fallback precedence.
        let mut rom = [0u8; 0x3000];
        rom[0..2].copy_from_slice(&[0x55, 0xaa]);
        rom[0x18..0x1a].copy_from_slice(&0x100u16.to_le_bytes());
        rom[0x100..0x104].copy_from_slice(b"PCIR");
        rom[0x110..0x112].copy_from_slice(&8u16.to_le_bytes()); // image0_end = 0x1000
        rom[0x1000..0x1002].copy_from_slice(&[0x55, 0xaa]);
        rom[0x1018..0x101a].copy_from_slice(&0x20u16.to_le_bytes());
        rom[0x1020..0x1024].copy_from_slice(b"PCIR");
        rom[0x1030..0x1032].copy_from_slice(&4u16.to_le_bytes()); // delta = 0x0800
        rom[0x1034] = 0x03; // EFI
        rom[0x1035] = 0x80; // last image

        let bit = 0x200usize;
        rom[bit..bit + 6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        rom[bit + 8] = 12;
        rom[bit + 9] = 6;
        rom[bit + 10] = 1;
        let sum = rom[bit..bit + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit + 11] = sum.wrapping_neg();
        rom[bit + 12..bit + 18].copy_from_slice(&[b'P', 0x02, 0x40, 0x00, 0x00, 0x03]);
        rom[0x32c..0x330].copy_from_slice(&0x1200u32.to_le_bytes()); // +0x0800 -> 0x1a00

        let tbl = 0x1a00usize;
        rom[tbl] = 0x30;
        rom[tbl + 1] = 38;
        rom[tbl + 2] = 46;
        rom[tbl + 3] = 3;
        rom[tbl + 0x0a] = 2; // tgpPolicyIdx = 2
        let e2 = tbl + 38 + 2 * 46;
        rom[e2] = 0x21; // TOTAL_GPU
        rom[e2 + 2..e2 + 6].copy_from_slice(&DISTINCT_VBIOS_LIMITS.min_mw.to_le_bytes());
        rom[e2 + 6..e2 + 10].copy_from_slice(&DISTINCT_VBIOS_LIMITS.default_mw.to_le_bytes());
        rom[e2 + 10..e2 + 14].copy_from_slice(&DISTINCT_VBIOS_LIMITS.max_mw.to_le_bytes());

        let parsed = read_prom_vbios_pwr_limits(prom_reader(&rom))
            .expect("synthetic Power Policy v3.0 fixture should decode");
        assert_eq!(parsed, DISTINCT_VBIOS_LIMITS);

        // Loading VBIOS limits overrides the GP102 fallback through GpuFacts::pwr_limits()
        // and arbitration follows the distinct 130..=320 W envelope rather than 125..=300 W.
        facts.set_vbios_pwr_limits(parsed);
        assert_eq!(facts.pwr_limits(), DISTINCT_VBIOS_LIMITS);
        assert_eq!(facts.power_limit_mw, 260_000);
        assert_pwr_arb_cases(
            &mut facts,
            &[
                (130_000, true, 130_000),
                (125_000, false, 130_000),
                (321_000, false, 130_000),
                (320_000, true, 320_000),
            ],
        );

        // Clearing VBIOS limits while the cap is 320 W (above the 300 W fallback max)
        // restores the 125..=300 W fallback envelope and resets the active cap to 250 W.
        facts.clear_vbios_pwr_limits();
        assert_eq!(facts.pwr_limits(), GP102_GTX_1080_TI_PWR_LIMITS);
        assert_eq!(facts.power_limit_mw, 250_000);
    }

    /// The second request NVML sends for `nvmlDeviceGetThermalSettings`: four instructions, the first still marked
    /// as executed by the call before.
    #[test]
    fn thermal_execute_v2_request_loses_stale_executed_marks() {
        let mut request = [0u8; 1432];
        put(&mut request, 0, 1);
        put(&mut request, 8, 0x2c);
        put(&mut request, 16, 1);
        put(&mut request, 20, 4);
        for (i, opcode) in [0x540, 0x1500, 0x510, 0x520].into_iter().enumerate() {
            put(&mut request, 24 + 44 * i + 8, opcode);
        }
        let clean = request;
        put(&mut request, 24 + 4, 1);
        // Past the listed instructions nothing is touched.
        put(&mut request, 24 + 44 * 4 + 4, 1);
        thermal_system_execute_v2_clear_executed(&mut request);
        assert_eq!(get(&request, 24 + 44 * 4 + 4), 1);
        put(&mut request, 24 + 44 * 4 + 4, 0);
        assert_eq!(request, clean);
        // An impossible count and a short buffer stay in bounds.
        put(&mut request, 20, u32::MAX);
        thermal_system_execute_v2_clear_executed(&mut request);
        thermal_system_execute_v2_clear_executed(&mut [0xff; 24]);
    }

    fn build_prom_with_thermal_policy(
        slot50_val: u32,
        table_off: usize,
        table: &[u8],
    ) -> [u8; 0x1000] {
        let mut rom = [0u8; 0x1000];
        let bit_off = 0x100usize;
        let perf_off = 0x200usize;
        bit_header_at(&mut rom, bit_off, 12, 6, 1, true);
        let tok_off = bit_off + 12;
        rom[tok_off] = 0x50; // BIT 'P'
        rom[tok_off + 1] = 2; // v2
        rom[tok_off + 2..tok_off + 4].copy_from_slice(&0x58u16.to_le_bytes());
        rom[tok_off + 4..tok_off + 6].copy_from_slice(&(perf_off as u16).to_le_bytes());
        rom[perf_off + 0x50..perf_off + 0x54].copy_from_slice(&slot50_val.to_le_bytes());
        rom[table_off..table_off + table.len()].copy_from_slice(table);
        rom
    }

    #[test]
    fn gv100_hwmon_thermal_limits_require_a_complete_new_policy_and_event_capture() {
        // Post-init PCIe threshold words: Quadro GV100 and Tesla V100, respectively.
        for (slowdown, expected) in [(0x0260_6700, 88_000), (0x0260_6600, 87_000)] {
            let regs = ThermalEventRegs {
                shutdown_20054: 0x0864_6900,
                offset_204a0: 0x1400, // SW offset differs from the VBIOS hotspot offset.
                offset_206f8: 0,
                evt_ext_overt_2070c: 0x0e60_6900,
                evt_thermal0_20714: 0x0e60_6800,
                evt_thermal1_20718: slowdown,
            };
            let table = [
                0x10, 10, 28, 1, 0xff, 0xff, 0xff, 0xe0, 1, 0xff, // 15 C hotspot offset
                1, 0, 0, 0x0a, 0, 0x0a, 0, 0x0a, 0, 0, 0, 0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0,
            ];
            let mut rom = build_prom_with_thermal_policy(0x300, 0x300, &table);
            bit_header_at(&mut rom, 0x100, 12, 6, 2, true);
            crate::le::idx::copy(&mut rom[0x112..0x118], &[b'i', 2, 0x60, 0, 0, 5]);
            let decode = |rom: &[u8], fault: Option<(u64, Option<u32>)>| {
                let mut policy = VbiosThermalPolicy::EMPTY;
                let mut read = prom_reader(rom);
                try_read_prom_vbios_thermal_policy_into(
                    true,
                    true,
                    |at| match fault {
                        Some((addr, result)) if at == addr => result,
                        _ => Some(read(at)),
                    },
                    &mut policy,
                )
                .then_some(policy)
            };
            let policy = decode(&rom, None).unwrap();
            assert_eq!(
                regs.gv100_hwmon_limits(&policy),
                Some(Gv100HwmonLimits {
                    max_mc: expected,
                    crit_mc: 90_000,
                    thermal1_sets_max: true
                })
            );
            for fault in [None, Some(0xbadf_1002)] {
                // A late required row read fails after the offset has already been decoded.
                assert!(decode(&rom, Some((PROM_BASE + 0x320, fault))).is_none());
            }
            assert_eq!(regs.gv100_hwmon_limits(&VbiosThermalPolicy::EMPTY), None);
            for offset in [0u16, 255 * 32, 110 * 32] {
                crate::le::idx::put_u16(&mut rom, 0x307, offset);
                assert_eq!(regs.gv100_hwmon_limits(&decode(&rom, None).unwrap()), None);
            }
            for word in [0, u32::MAX, 0xbadf_1002, 0x0220_6700] {
                let invalid_slow = ThermalEventRegs {
                    evt_thermal1_20718: word,
                    ..regs
                };
                let invalid_crit = ThermalEventRegs {
                    shutdown_20054: word,
                    ..regs
                };
                assert_eq!(invalid_slow.gv100_hwmon_limits(&policy), None);
                assert_eq!(invalid_crit.gv100_hwmon_limits(&policy), None);
            }
            let already_average = ThermalEventRegs {
                evt_thermal1_20718: 0x0270_0000 | ((expected as u32 / 1000) << 8),
                shutdown_20054: 0x0874_5a00,
                ..regs
            };
            assert_eq!(
                already_average.gv100_hwmon_limits(&policy),
                Some(Gv100HwmonLimits {
                    max_mc: expected,
                    crit_mc: 90_000,
                    thermal1_sets_max: true
                })
            );
            let fractional = ThermalEventRegs {
                evt_thermal1_20718: slowdown + 0x10,
                shutdown_20054: 0x0864_6918,
                ..regs
            };
            let offset_fraction = VbiosThermalPolicy {
                hotspot_offset_fxp: policy.hotspot_offset_fxp + 8,
                ..policy
            };
            assert_eq!(
                fractional.gv100_hwmon_limits(&offset_fraction),
                Some(Gv100HwmonLimits {
                    max_mc: expected + 31,
                    crit_mc: 90_062,
                    thermal1_sets_max: true
                })
            );
            let earlier_slowdown = ThermalEventRegs {
                evt_thermal0_20714: 0x0e60_6500,
                ..regs
            };
            assert_eq!(
                earlier_slowdown.gv100_hwmon_limits(&policy),
                Some(Gv100HwmonLimits {
                    max_mc: 86_000,
                    crit_mc: 90_000,
                    thermal1_sets_max: false
                })
            );
            let tied = ThermalEventRegs {
                evt_thermal0_20714: slowdown,
                ..regs
            };
            assert_eq!(
                tied.gv100_hwmon_limits(&policy),
                Some(Gv100HwmonLimits {
                    max_mc: expected,
                    crit_mc: 90_000,
                    thermal1_sets_max: false
                })
            );
            let reversed = ThermalEventRegs {
                shutdown_20054: 0x0864_6400,
                ..regs
            };
            assert_eq!(reversed.gv100_hwmon_limits(&policy), None);
        }
    }

    #[test]
    fn pascal_hwmon_limits_decode_bare_metal_and_fail_closed() {
        // Quadro P4000 (GP104, pre_gp106 = true): stock 93 C slowdown / 96 C shutdown.
        let p4000 = ThermalEventRegs {
            shutdown_20054: 0x0840_6000,
            offset_204a0: 0x0000_0e00,
            offset_206f8: 0xbadf_5040,
            evt_ext_overt_2070c: 0x0e10_6e00,
            evt_thermal0_20714: 0x0e10_6d00,
            evt_thermal1_20718: 0x0210_6b00,
        };
        assert_eq!(p4000.pascal_hwmon_limits(true), Some((93_000, 96_000)));

        // GT 1030 DDR4 (GP108, pre_gp106 = false): stock 99 C slowdown / 102 C shutdown.
        let gt1030 = ThermalEventRegs {
            shutdown_20054: 0x0840_6600,
            offset_204a0: 0x0000_0800,
            offset_206f8: 0xbadf_5040,
            evt_ext_overt_2070c: 0x0e10_6e00,
            evt_thermal0_20714: 0x0e10_6d00,
            evt_thermal1_20718: 0x0210_6b00,
        };
        assert_eq!(gt1030.pascal_hwmon_limits(false), Some((99_000, 102_000)));

        // Tesla P4 (GP104, pre_gp106 = true): stock 91 C slowdown / 94 C shutdown.
        let p4 = ThermalEventRegs {
            shutdown_20054: 0x0000_5e00,
            offset_204a0: 0x0000_0b00,
            offset_206f8: 0,
            evt_ext_overt_2070c: 0x0e10_6900,
            evt_thermal0_20714: 0x0e10_6800,
            evt_thermal1_20718: 0x0210_6600,
        };
        assert_eq!(p4.pascal_hwmon_limits(true), Some((91_000, 94_000)));

        // Thermal event 0x0a (ext overt) supplying the minimum slowdown temperature independently.
        let ext_overt_min = ThermalEventRegs {
            evt_ext_overt_2070c: 0x0e10_6400, // 0x64 = 100 - 14 = 86 C
            evt_thermal0_20714: 0x0e10_6d00,  // 95 C
            evt_thermal1_20718: 0x0210_6b00,  // 93 C
            ..p4000
        };
        assert_eq!(
            ext_overt_min.pascal_hwmon_limits(true),
            Some((86_000, 96_000))
        );

        // Thermal event 0x0c (thermal0) supplying the minimum slowdown temperature independently.
        let thermal0_min = ThermalEventRegs {
            evt_ext_overt_2070c: 0x0e10_6e00, // 96 C
            evt_thermal0_20714: 0x0e10_6700,  // 0x67 = 103 - 14 = 89 C
            evt_thermal1_20718: 0x0210_6b00,  // 93 C
            ..p4000
        };
        assert_eq!(
            thermal0_min.pascal_hwmon_limits(true),
            Some((89_000, 96_000))
        );

        // Any faulted or unprogrammed register (or faulted 0x204a0 when flags == 1) fails closed.
        for bad in [
            ThermalEventRegs {
                shutdown_20054: 0xbadf_5040,
                ..p4000
            },
            ThermalEventRegs {
                shutdown_20054: 0,
                ..p4000
            },
            ThermalEventRegs {
                evt_ext_overt_2070c: 0xbadf_5040,
                ..p4000
            },
            ThermalEventRegs {
                evt_thermal0_20714: 0,
                ..p4000
            },
            ThermalEventRegs {
                evt_thermal1_20718: u32::MAX,
                ..p4000
            },
            ThermalEventRegs {
                offset_204a0: 0xbadf_5040,
                ..p4000
            },
            // Reversed order: slowdown (99 C) > shutdown (96 C).
            ThermalEventRegs {
                offset_204a0: 0x0000_0800,
                ..p4000
            },
        ] {
            assert_eq!(bad.pascal_hwmon_limits(true), None);
        }
    }

    /// Table headers of GV100 boards and `_nv059219rm`; a Tesla V100 PCIe answers like stock [O].
    #[test]
    #[rustfmt::skip]
    fn gv100_thermal_policy_headers_give_what_stock_takes() {
        let row = |ch: u8, c: u16, p: u32, last: u32| {
            let mut r = std::vec![u8::from(c != 0), ch]; r.extend([(c * 32).to_le_bytes(); 3].as_flattened());
            for w in [0x4013_0000 | p, 0x7fff_ffff, 0x20, last, 0x1388] { r.extend(w.to_le_bytes()); } r
        };
        const N: u32 = VbiosThermalPolicy::NO_HOTSPOT_OFFSET; const S: [u8; 8] = [0x10, 8, 28, 2, 0xff, 0xff, 1, 0]; const T: [u8; 9] = [0x10, 9, 28, 2, 0xff, 0xff, 1, 0xe0, 1]; const Q: [u8; 10] = [0x10, 10, 28, 2, 2, 0xff, 1, 0xe0, 1, 1];
        for (hdr, max_c, board, build, sz, offset, index) in [
            (&T[..], 83, b"G5000200", 0x0157_9fc4_u32, 0x60u8, 0xf00, 0), (&Q, 87, b"G5000500", 0x0162_ad26, 0x60, 0xf00, 1), (&S, 83, b"G5030202", 0x0157_3cce, 0x41, 0xf00, 0),
            (&S, 83, b"G5030202", 0x0157_3cce, 0x40, N, 0xff), (&S, 83, b"G5030202", 0x0157_3ccf, 0x60, N, 0), (&S, 83, b"G5030202", 0x015a_35d9, 0x60, N, 0),
            (&S, 83, b"G5030202", 0x015a_35da, 0x60, N, 0xff), (&S, 83, b"G5000500", 0x0157_3cce, 0x60, N, 0xff), (&Q, 0, b"G5030202", 0x0157_3ccf, 0x60, 0xf00, 1),
        ] {
            let mut tbl = hdr.to_vec(); tbl.extend(row(0, max_c, 0xc8, 0xffa0_ffe0)); tbl.extend(row(28, 85, 0x64, 0xff61_ffe0)); let mut rom = build_prom_with_thermal_policy(0x300, 0x300, &tbl);
            (rom[0x10a], rom[0x10b]) = (2, rom[0x10b].wrapping_sub(1)); rom[0x112..0x118].copy_from_slice(&[b'i', 2, sz, 0, 0, 5]); rom[0x507..0x50b].copy_from_slice(&build.to_le_bytes()); rom[0x534..0x53c].copy_from_slice(board);
            let (mut read, mut copy) = (VbiosThermalPolicy::EMPTY, VbiosThermalPolicy::EMPTY); assert!(try_read_prom_vbios_thermal_policy_into(true, true, |a| Some(prom_reader(&rom)(a)), &mut read));
            copy_vbios_thermal_policy(&mut copy, &read); assert_eq!((copy.hotspot_offset_fxp, copy.indices[3]), (offset, index));
            if hdr == T {
                let mut g = crate::rmapi::gpu::GpuFacts::new(0x1400_00a1, 0x1db4_10de, 0, 0xa1); g.vbios_pwr_limits = Some(GV100_PCIE_PWR_LIMITS); g.vbios_thermal_policy = Some(VbiosTableRef::Static(std::boxed::Box::leak(copy.into())));
                let [mut reply, mut stock] = [[0u8; 1784]; 2]; thermal_policy_info_for_gpu(&g, &mut reply); thermal_policy_info(&mut stock); assert!(reply == stock);
            }
        }
        // 8-byte BIT 'i' directory entry at 0x114 pointing at PROM_BYTES-0x40 with size 0x60 fails.
        let mut rom = build_prom_with_thermal_policy(0x300, 0x300, &[&S[..], &row(0, 83, 0xc8, 0xffa0_ffe0)].concat());
        (rom[0x109], rom[0x10a], rom[0x10b]) = (8, 2, rom[0x10b].wrapping_sub(3)); rom[0x10c..0x114].copy_from_slice(&[b'P', 2, 0x58, 0, 0, 2, 0, 0]);
        for (ptr, ok) in [(PROM_BYTES - 0x40, false), (PROM_BYTES - 0x60, true)] {
            rom[0x114..0x11c].copy_from_slice(&[b'i', 2, 0x60, 0, ptr as u8, (ptr >> 8) as u8, (ptr >> 16) as u8, 0]);
            let mut out = VbiosThermalPolicy::EMPTY;
            assert_eq!(try_read_prom_vbios_thermal_policy_into(true, true, |a| Some(if a < PROM_BASE + 0x600 { prom_reader(&rom)(a) } else { 0 }), &mut out), ok);
        }
    }

    #[test]
    fn gv100_thermal_policy_pwr_policy_header() {
        let mk_rom = |pwr_ptr: u32, pwr: &[u8]| {
            let mut tbl = std::vec![0x10, 10, 28, 2, 2, 0xff, 1, 0xe0, 1, 1];
            for (ch, max_c) in [(0u8, 87i16), (28, 95)] {
                let mut r = [0u8; 28];
                (r[0], r[1]) = (1, ch);
                for off in [2, 4, 6] {
                    r[off..off + 2].copy_from_slice(&(max_c << 5).to_le_bytes());
                }
                r[8..12].copy_from_slice(&0x4013_00c8_u32.to_le_bytes());
                tbl.extend_from_slice(&r);
            }
            let mut rom = build_prom_with_thermal_policy(0x300, 0x300, &tbl).to_vec();
            (rom[0x10a], rom[0x10b]) = (2, rom[0x10b].wrapping_sub(1));
            rom[0x112..0x118].copy_from_slice(&[b'i', 2, 0x60, 0, 0, 5]);
            rom[0x507..0x50b].copy_from_slice(&0x0157_3cce_u32.to_le_bytes());
            rom[0x534..0x53c].copy_from_slice(b"G5030202");
            rom[0x80..0x84].copy_from_slice(&0xbadf_5040u32.to_le_bytes());
            rom[0x22c..0x230].copy_from_slice(&pwr_ptr.to_le_bytes());
            if !pwr.is_empty() {
                let at = pwr_ptr as usize;
                rom.resize(rom.len().max(at + pwr.len()), 0);
                rom[at..at + pwr.len()].copy_from_slice(pwr);
            }
            rom
        };
        let pwr3 = |hdr_sz: u8, ent_sz: u8, cnt: u8, idx: u8, low: u8, high: u8| {
            let mut b = std::vec![0u8; hdr_sz as usize + cnt as usize * ent_sz as usize];
            b[..4].copy_from_slice(&[0x30, hdr_sz, ent_sz, cnt]);
            if hdr_sz > 0x20 {
                b[0x20] = idx;
            }
            if idx < cnt {
                let e = hdr_sz as usize + idx as usize * ent_sz as usize;
                b[e] = low;
                if high != 0 {
                    b.resize(b.len().max(e + 0x43), 0);
                    b[e + 0x42] = high;
                }
            }
            b
        };
        let decode = |rom: &[u8], fault: Option<(u64, Option<u32>)>| {
            let mut tp = VbiosThermalPolicy::EMPTY;
            let read = |addr| match fault {
                Some((at, value)) if addr == PROM_BASE + at => value,
                _ => Some(prom_reader(rom)(addr)),
            };
            try_read_prom_vbios_thermal_policy_into(true, true, read, &mut tp).then_some(tp)
        };
        let publish = |tp: &VbiosThermalPolicy| {
            let mut copied = VbiosThermalPolicy::EMPTY;
            copy_vbios_thermal_policy(&mut copied, tp);
            copied.entries[1].pwr_policy_type = 2;
            let mut gpu = crate::rmapi::gpu::GpuFacts::new(0x1400_00a1, 0x1dba_10de, 0, 0xa1);
            gpu.vbios_thermal_policy =
                Some(VbiosTableRef::Static(std::boxed::Box::leak(copied.into())));
            gpu
        };
        let association = |gpu: &crate::rmapi::gpu::GpuFacts| {
            let mut reply = [0u8; 1784];
            assert_eq!(thermal_policy_info_for_gpu(gpu, &mut reply), status::OK);
            (reply[0x8c], reply[0xf8])
        };
        // A malformed or unsupported power table leaves the association clear.
        #[rustfmt::skip]
        let cases = [
            ("absent", 0u32, std::vec![], 0u8),
            ("v1", 0x600, std::vec![0x10, 4, 4, 0], 0),
            ("v2", 0x600, std::vec![0x20, 4, 4, 0], 0),
            ("v3 no byte 0x20", 0x600, pwr3(0x20, 0x2e, 1, 0, 1, 0), 0),
            ("v3 idx 0xff", 0x600, pwr3(0x21, 0x2e, 1, 0xff, 1, 0), 0),
            ("v3 idx >= count", 0x600, pwr3(0x21, 0x2e, 1, 1, 1, 0), 0),
            ("v3 skip 0", 0x600, pwr3(0x21, 0x2e, 1, 0, 0, 0), 0),
            ("v3 skip 7", 0x600, pwr3(0x21, 0x2e, 1, 0, 7, 0), 0),
            ("v3 ent 0x42 no upper", 0x600, pwr3(0x21, 0x42, 1, 0, 0, 1), 0),
            ("v3 built 1", 0x600, pwr3(0x21, 0x2e, 1, 0, 1, 0), 1),
            ("v3 built 0x13", 0x600, pwr3(0x21, 0x43, 2, 1, 3, 1), 1),
            ("v3 hdr < 0x1e", 0x600, pwr3(0x1d, 0x2e, 1, 0, 1, 0), 0),
            ("v3 ent < 0x2e", 0x600, pwr3(0x21, 0x2d, 1, 0, 1, 0), 0),
            ("v3 unknown 0xb", 0x600, pwr3(0x21, 0x2e, 1, 0, 0xb, 0), 0),
            ("v4 unsupported", 0x600, std::vec![0x40, 0x21, 0x2e, 1], 0),
        ];
        for (label, ptr, pwr, want_bpp) in cases {
            let tp = decode(&mk_rom(ptr, &pwr), None).expect(label);
            assert_eq!(association(&publish(&tp)), (want_bpp, 0), "{label}");
        }
        let mut rom = mk_rom(PROM_BYTES - 0x40, &[]);
        rom.resize(PROM_BYTES as usize, 0);
        rom[(PROM_BYTES - 0x40) as usize..][..4].copy_from_slice(&[0x30, 0x21, 0x2e, 1]);
        assert!(decode(&rom, None).unwrap().no_thermal_pwr_policy);

        // The index names row 1. A failed read of that word must not end as index 0, a row that builds a policy.
        let mut pwr = pwr3(0x24, 0x2e, 2, 1, 1, 0);
        pwr[0x24] = 1;
        let rom = mk_rom(0x600, &pwr);
        assert!(!decode(&rom, None).unwrap().no_thermal_pwr_policy);
        for marker in [Some(0xbadf_5040), None] {
            assert!(
                decode(&rom, Some((0x620, marker)))
                    .unwrap()
                    .no_thermal_pwr_policy
            );
        }

        let rom = mk_rom(0x600, &pwr3(0x21, 0x2e, 1, 0, 1, 0));
        for marker in [Some(0xbadf_5040), None] {
            assert!(decode(&rom, Some((0x250, marker))).is_none());
            let gpu = publish(&decode(&rom, Some((0x22c, marker))).unwrap());
            assert_eq!(association(&gpu), (0, 0));
            for off in [4, 8] {
                for mask in [0u32, 1, 4] {
                    let mut ctrl = [0u8; 1440];
                    put(&mut ctrl, off, mask);
                    let result = thermal_policy_control_for_gpu(&gpu, &mut ctrl);
                    if mask == 4 {
                        assert_eq!(result, status::INVALID_ARGUMENT);
                    } else {
                        assert_eq!(result, status::OK);
                        assert_eq!((get(&ctrl, 4), get(&ctrl, 8)), (mask, mask));
                        assert_eq!(get(&ctrl, 0x24), if mask == 0 { 0 } else { 87 << 8 });
                        assert_eq!(get(&ctrl, 0x7c), 0);
                    }
                }
            }
        }
    }

    #[test]
    fn vbios_thermal_policy_tesla_p4_matches_stock_and_clears_gpu_max_operating() {
        // Exact Tesla P4 VBIOS Thermal Policy Table v1.0 bytes (BIT 'P' + 0x50 -> 0x3083f in image 0):
        // header 10 06 1c 04 ff ff + Entry 0 DTC_PWR (89.0 C = 0x0b20 << 3 = 0x5900), Entries 1..3 cls=0.
        #[rustfmt::skip]
        const P4_TABLE: [u8; 6 + 28 * 4] = [
            0x10, 0x06, 0x1c, 0x04, 0xff, 0xff,
            0x01, 0x00, 0x20, 0x0b, 0x20, 0x0b, 0x20, 0x0b, 0xc8, 0x00, 0x13, 0x40, 0xff, 0xff,
            0xff, 0x7f, 0x20, 0x00, 0x00, 0x00, 0xe0, 0xff, 0xa0, 0xff, 0x88, 0x13, 0x01, 0x00,
            0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let rom = build_prom_with_thermal_policy(0x300, 0x300, &P4_TABLE);
        let mut tp = VbiosThermalPolicy::EMPTY;
        assert!(read_prom_vbios_thermal_policy_into(
            prom_reader(&rom),
            &mut tp
        ));
        assert_eq!(tp.policy_mask, 1);
        assert_eq!(tp.therm_channel_mask, 1);
        assert_eq!(tp.indices, [0xff; 4]);

        let mut info = [0u8; 1784];
        assert_eq!(
            thermal_policy_info_with_vbios(Some(&tp), true, &mut info),
            status::OK
        );
        assert_eq!(get(&info, 0x00), 0xff);
        assert_eq!(get(&info, 0x04), 0x1);
        assert_eq!(get(&info, 0x08), 0x1);
        assert_eq!(get(&info, 0x10), 0xffff_ffff);
        assert_eq!(get(&info, 0x14), 0x1);
        assert_eq!(get(&info, 0x38), 0x4);
        assert_eq!(get(&info, 0x40), 0x5900);
        assert_eq!(get(&info, 0x44), 0x5900);
        assert_eq!(get(&info, 0x48), 0x5900);
        assert_eq!(get(&info, 0x50), 0xff);
        assert_eq!(get(&info, 0x54), 0x1);
        assert_eq!(get(&info, 0x60), 0xff);
        assert_eq!(get(&info, 0x64), 0x1);
        assert_eq!(get(&info, 0x70), 0xff);
        assert_eq!(get(&info, 0x74), 0x1);
        assert_eq!(get(&info, 0x80), 0x1);
        assert_eq!(get(&info, 0x88), 0x1388);
        assert_eq!(get(&info, 0x8c), 0x1);
        assert_eq!(get(&info, 0xa4), 0);

        // Without a TGP power policy table, `bPowerPolicy` (`+0x8c`) is 0 while flags/threshold remain.
        assert_eq!(
            thermal_policy_info_with_vbios(Some(&tp), false, &mut info),
            status::OK
        );
        assert_eq!(get(&info, 0x80), 0x1);
        assert_eq!(get(&info, 0x88), 0x1388);
        assert_eq!(get(&info, 0x8c), 0x0);

        // P40-style VBIOS row where `(d4 >> 16) & 0xff == 0xff`: `+0x80 = 0x101`, `+0x8c = 0x1` (not 0xff).
        let mut p40_table = P4_TABLE;
        p40_table[6 + 24 + 2] = 0xff;
        let p40_rom = build_prom_with_thermal_policy(0x300, 0x300, &p40_table);
        let mut p40_tp = VbiosThermalPolicy::EMPTY;
        assert!(read_prom_vbios_thermal_policy_into(
            prom_reader(&p40_rom),
            &mut p40_tp
        ));
        assert_eq!(p40_tp.entries[0].pwr_flags, 0b11);
        assert_eq!(p40_tp.entries[0].pwr_policy_type, 0);
        assert_eq!(
            thermal_policy_info_with_vbios(Some(&p40_tp), true, &mut info),
            status::OK
        );
        assert_eq!(get(&info, 0x80), 0x101);
        assert_eq!(get(&info, 0x88), 0x1388);
        assert_eq!(get(&info, 0x8c), 0x1);

        // Pre-Volta bit 31 in `d0` sets `pwr_policy_type` (`+0x8d`) to 1.
        let mut bit31_table = P4_TABLE;
        bit31_table[6 + 8 + 3] |= 0x80;
        let bit31_rom = build_prom_with_thermal_policy(0x300, 0x300, &bit31_table);
        let mut bit31_tp = VbiosThermalPolicy::EMPTY;
        assert!(read_prom_vbios_thermal_policy_into(
            prom_reader(&bit31_rom),
            &mut bit31_tp
        ));
        assert_eq!(bit31_tp.entries[0].pwr_policy_type, 1);
        assert_eq!(
            thermal_policy_info_with_vbios(Some(&bit31_tp), true, &mut info),
            status::OK
        );
        assert_eq!(get(&info, 0x8c), 0x0101);
        assert_eq!(
            thermal_policy_info_with_vbios(Some(&bit31_tp), false, &mut info),
            status::OK
        );
        assert_eq!(get(&info, 0x8c), 0x0100);

        // Zero objMask control call matches stock 0x2080852c dump byte-for-byte.
        let mut ctrl = [0u8; 1440];
        assert_eq!(
            thermal_policy_control_with_vbios(Some(&tp), &mut ctrl),
            status::OK
        );
        assert_eq!(get(&ctrl, 0x00), 0xff);
        assert_eq!(get(&ctrl, 0x04), 0);
        assert_eq!(get(&ctrl, 0x08), 0);
        for off in [0x0cusize, 0x10, 0x14, 0x18, 0x1c] {
            assert_eq!(get(&ctrl, off), 0xff00);
        }
        assert!(ctrl[0x20..].iter().all(|&b| b == 0));

        // Mask=0x1 populates entry 0 control block; unknown bit 0x2 rejects INVALID_ARGUMENT.
        ctrl[0x04..0x08].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            thermal_policy_control_with_vbios(Some(&tp), &mut ctrl),
            status::OK
        );
        assert_eq!(get(&ctrl, 0x04), 1);
        assert_eq!(get(&ctrl, 0x20), 0x4);
        assert_eq!(get(&ctrl, 0x24), 0x5900);
        assert_eq!(get(&ctrl, 0x2c), 0xc8);
        assert_eq!(get(&ctrl, 0x5c), 0xffff_0103);
        assert_eq!(get(&ctrl, 0x64), 0x5a00);
        assert_eq!(get(&ctrl, 0x68), 0x5900);
        assert_eq!(get(&ctrl, 0x6c), 0x5800);
        assert_eq!(get(&ctrl, 0x70), 0x5600);

        ctrl[0x04..0x08].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            thermal_policy_control_with_vbios(Some(&tp), &mut ctrl),
            status::INVALID_ARGUMENT
        );

        // BIT 'P' slot 0x50 == 0 resets a previously populated policy to EMPTY.
        let rom_empty = build_prom_with_thermal_policy(0, 0x300, &[]);
        assert!(read_prom_vbios_thermal_policy_into(
            prom_reader(&rom_empty),
            &mut tp
        ));
        assert_eq!(tp, VbiosThermalPolicy::EMPTY);

        // Per `_nv013046rm` (`0x2a140f..0x2a141a`, `0x2a16b2`), v1.0 rejects `cls` outside `0..=2`
        // (`0x40`) before reading trailing payload bytes and leaves `out` empty, whereas v2.0
        // (`_nv013047rm`) permits `cls == 3..=5` while rejecting `cls > 5` (`0x40`).
        let mut v1_cls3 = [0u8; 7 + 28 * 2];
        v1_cls3[..6].copy_from_slice(&P4_TABLE[..6]);
        v1_cls3[1] = 7;
        v1_cls3[3] = 2;
        v1_cls3[6] = 0xff;
        v1_cls3[7..7 + 28].copy_from_slice(&P4_TABLE[6..6 + 28]);
        v1_cls3[7 + 28] = 3;
        let rom_v1_cls3 = build_prom_with_thermal_policy(0x300, 0x300, &v1_cls3);
        let cls3_payload_off = PROM_BASE + 0x300u64 + 7 + 28 + 1;
        let mut tp_v1 = VbiosThermalPolicy::EMPTY;
        assert!(!read_prom_vbios_thermal_policy_into(
            |addr| {
                assert!(
                    addr < (cls3_payload_off & !3) || addr >= (PROM_BASE + 0x300 + 7 + 56),
                    "unexpected payload read at {addr:#x} for cls=3 in v1.0"
                );
                prom_reader(&rom_v1_cls3)(addr)
            },
            &mut tp_v1
        ));
        assert_eq!(tp_v1, VbiosThermalPolicy::EMPTY);

        let mut v2_cls3 = [0u8; 11 + 40 * 2];
        v2_cls3[0] = 0x20;
        v2_cls3[1] = 11;
        v2_cls3[2] = 40;
        v2_cls3[3] = 2;
        v2_cls3[5..11].copy_from_slice(&[0xe0, 1, 0xff, 0xff, 0xff, 0xff]);
        v2_cls3[11] = 2;
        v2_cls3[11 + 40] = 3;
        let rom_v2_cls3 = build_prom_with_thermal_policy(0x300, 0x300, &v2_cls3);
        let v2_payload_off = PROM_BASE + 0x300u64 + 11 + 40 + 1;
        let mut tp_v2 = VbiosThermalPolicy::EMPTY;
        assert!(read_prom_vbios_thermal_policy_into(
            |addr| {
                assert!(
                    addr < (v2_payload_off & !3) || addr >= (PROM_BASE + 0x300 + 11 + 80),
                    "unexpected payload read at {addr:#x} for cls=3 in v2.0"
                );
                prom_reader(&rom_v2_cls3)(addr)
            },
            &mut tp_v2
        ));
        assert_eq!((tp_v2.policy_mask, tp_v2.hotspot_offset_fxp), (1, 0xf00));

        let mut v2_cls6 = v2_cls3;
        v2_cls6[11 + 40] = 6;
        let rom_v2_cls6 = build_prom_with_thermal_policy(0x300, 0x300, &v2_cls6);
        let mut tp_v2_cls6 = VbiosThermalPolicy::EMPTY;
        assert!(!read_prom_vbios_thermal_policy_into(
            |addr| {
                assert!(
                    addr < (v2_payload_off & !3) || addr >= (PROM_BASE + 0x300 + 11 + 80),
                    "unexpected payload read at {addr:#x} for cls=6 in v2.0"
                );
                prom_reader(&rom_v2_cls6)(addr)
            },
            &mut tp_v2_cls6
        ));
        assert_eq!(tp_v2_cls6, VbiosThermalPolicy::EMPTY);

        // Unsupported `cls == 1` subtypes in both v1.0 (`_nv013046rm`) and v2.0 (`_nv013047rm`)
        // must fail closed (`false`, EMPTY) without reading remaining payload fields.
        let mut v1_sub5 = [0u8; 8 + 28 * 2];
        v1_sub5[..6].copy_from_slice(&P4_TABLE[..6]);
        v1_sub5[1] = 8;
        v1_sub5[3] = 2;
        v1_sub5[6..8].copy_from_slice(&[0xff, 0xff]);
        v1_sub5[8..8 + 28].copy_from_slice(&P4_TABLE[6..6 + 28]);
        let v1_sub_row = 8 + 28;
        v1_sub5[v1_sub_row] = 1;
        v1_sub5[v1_sub_row + 8..v1_sub_row + 12].copy_from_slice(&(5u32 << 28).to_le_bytes());
        let rom_v1_sub5 = build_prom_with_thermal_policy(0x300, 0x300, &v1_sub5);
        let v1_row_base = PROM_BASE + 0x300u64 + v1_sub_row as u64;
        let mut tp_v1_sub = VbiosThermalPolicy::EMPTY;
        assert!(!read_prom_vbios_thermal_policy_into(
            |addr| {
                let in_skipped_limits = addr >= v1_row_base + 4 && addr < v1_row_base + 8;
                let in_skipped_tail = addr >= v1_row_base + 16 && addr < v1_row_base + 28;
                assert!(
                    !in_skipped_limits && !in_skipped_tail,
                    "unexpected payload read at {addr:#x} for unsupported v1.0 subtype"
                );
                prom_reader(&rom_v1_sub5)(addr)
            },
            &mut tp_v1_sub
        ));
        assert_eq!(tp_v1_sub, VbiosThermalPolicy::EMPTY);

        let mut v2_sub4 = [0u8; 12 + 40 * 2];
        v2_sub4[0] = 0x20;
        v2_sub4[1] = 12;
        v2_sub4[2] = 40;
        v2_sub4[3] = 2;
        v2_sub4[7..11].copy_from_slice(&[0xff; 4]);
        v2_sub4[12] = 2;
        let v2_sub_row = 12 + 40;
        v2_sub4[v2_sub_row] = 1;
        v2_sub4[v2_sub_row + 24..v2_sub_row + 28].copy_from_slice(&4u32.to_le_bytes());
        let rom_v2_sub4 = build_prom_with_thermal_policy(0x300, 0x300, &v2_sub4);
        let v2_row_base = PROM_BASE + 0x300u64 + v2_sub_row as u64;
        let mut tp_v2_sub = VbiosThermalPolicy::EMPTY;
        assert!(!read_prom_vbios_thermal_policy_into(
            |addr| {
                let in_skipped_body = addr >= v2_row_base + 4 && addr < v2_row_base + 24;
                let in_skipped_d6 = addr >= v2_row_base + 32 && addr < v2_row_base + 40;
                assert!(
                    !in_skipped_body && !in_skipped_d6,
                    "unexpected payload read at {addr:#x} for unsupported v2.0 subtype"
                );
                prom_reader(&rom_v2_sub4)(addr)
            },
            &mut tp_v2_sub
        ));
        assert_eq!(tp_v2_sub, VbiosThermalPolicy::EMPTY);

        // Cross-page v2.0 unsupported subtype at offset 0xfff must not fetch page 0x1000.
        let mut cross_v2 = [0u8; 0x1000];
        let mut cross_tbl = [0u8; 12 + 40 * 2];
        cross_tbl[0] = 0x20;
        cross_tbl[1] = 12;
        cross_tbl[2] = 40;
        cross_tbl[3] = 2;
        cross_tbl[7..11].copy_from_slice(&[0xff; 4]);
        cross_tbl[12] = 1;
        cross_tbl[12 + 24] = 1; // row 0: cls=1, subtype=1
        cross_tbl[12 + 2..12 + 4].copy_from_slice(&0x0a60u16.to_le_bytes());
        cross_tbl[12 + 40] = 1;
        cross_tbl[12 + 40 + 24] = 4; // row 1: cls=1, unsupported subtype=4 at 0xfff
        let bit_off = 0x100usize;
        let perf_off = 0x200usize;
        let cross_off = 0xfb3usize; // 0xfb3 + 12 + 40 + 24 == 0xfff
        bit_header_at(&mut cross_v2, bit_off, 12, 6, 1, true);
        let tok_off = bit_off + 12;
        cross_v2[tok_off..tok_off + 6].copy_from_slice(&[
            0x50,
            2,
            0x58,
            0x00,
            (perf_off & 0xff) as u8,
            (perf_off >> 8) as u8,
        ]);
        cross_v2[perf_off + 0x50..perf_off + 0x54]
            .copy_from_slice(&(cross_off as u32).to_le_bytes());
        let in_page0 = 0x1000 - cross_off;
        cross_v2[cross_off..0x1000].copy_from_slice(&cross_tbl[..in_page0]);
        let mut page_buf = [0u8; 4096];
        let mut acpi_cache = CachedPromPage::new(&mut page_buf);
        let mut tp_cross = VbiosThermalPolicy::EMPTY;
        assert!(!read_prom_vbios_thermal_policy_into(
            |addr| {
                acpi_cache.read32(addr, |pg, dst| {
                    if pg == 0 {
                        dst.copy_from_slice(&cross_v2);
                        true
                    } else {
                        false
                    }
                })
            },
            &mut tp_cross
        ));
        assert!(!acpi_cache.take_read_failure());
        assert_eq!(tp_cross, VbiosThermalPolicy::EMPTY);

        // Tesla V100 PCIe v1.0 rows (class 1, power): 83 C on ch 0 and 85 C on ch 28.
        let mut v100 = [0u8; 9 + 28 * 2];
        v100[..9].copy_from_slice(&[0x10, 9, 28, 2, 0xff, 0xff, 1, 0xe0, 1]);
        let rows = [
            (0, 0, 83u16, 0x4013_00c8u32, 0xffa0_ffe0u32),
            (1, 28, 85, 0x4013_0064, 0xff61_ffe0),
        ];
        for (i, ch, lim, d0, d3) in rows {
            let r = &mut v100[9 + 28 * i..][..28];
            r[..2].copy_from_slice(&[1, ch]);
            for at in [2, 4, 6] {
                r[at..at + 2].copy_from_slice(&(lim * 32).to_le_bytes());
            }
            let ws = [
                (8, d0),
                (12, 0x7fff_ffff),
                (16, 0x20),
                (20, d3),
                (24, 0x1388),
            ];
            for (at, w) in ws {
                r[at..at + 4].copy_from_slice(&w.to_le_bytes());
            }
        }
        let rom = build_prom_with_thermal_policy(0x300, 0x300, &v100);
        let mut tp = VbiosThermalPolicy::EMPTY;
        assert!(read_prom_vbios_thermal_policy_into(
            prom_reader(&rom),
            &mut tp
        ));
        let m = tp.memory_power_policy().unwrap();
        let want = [86, 85, 84].map(NvTemp::from_celsius);
        assert_eq!([m.fast_above, m.down_above, m.hold_from], want);
        assert_eq!(m.release_below, NvTemp((85 * 32 - 159) << 3));
        assert_eq!([m.fast_mw, m.down_mw, m.up_mw], [15_000, 5_000, 5_000]);
        tp.policy_mask &= !(1 << 1);
        assert_eq!(tp.memory_power_policy(), None);
        tp.policy_mask |= 1 << 1;
        tp.indices[2] = 0xff;
        assert_eq!(tp.memory_power_policy(), None);

        // GP107-style v1.0 table: policy 1 has `cls=2` (skipped by `_nv013046rm`), while
        // policy 2 has `w0 = 0x0a60` (83 C rated), `w1 = 0x0820` (65 C min), `w2 = 0x0c20` (97 C max)
        // and `d0` bit 31 set (`+0x164 = 0x101`).
        let mut gp107_table = [0u8; 7 + 28 * 3];
        gp107_table[..6].copy_from_slice(&P4_TABLE[..6]);
        gp107_table[1] = 7;
        gp107_table[3] = 3;
        gp107_table[6] = 0xff;
        gp107_table[7..7 + 28].copy_from_slice(&P4_TABLE[6..6 + 28]);
        gp107_table[7 + 28] = 2;
        gp107_table[7 + 28 + 1] = 1;
        let row2 = 7 + 28 * 2;
        gp107_table[row2..row2 + 28].copy_from_slice(&P4_TABLE[6..6 + 28]);
        gp107_table[row2 + 2..row2 + 4].copy_from_slice(&0x0a60u16.to_le_bytes());
        gp107_table[row2 + 4..row2 + 6].copy_from_slice(&0x0820u16.to_le_bytes());
        gp107_table[row2 + 6..row2 + 8].copy_from_slice(&0x0c20u16.to_le_bytes());
        gp107_table[row2 + 8 + 3] |= 0x80;
        let gp107_rom = build_prom_with_thermal_policy(0x300, 0x300, &gp107_table);
        let mut gp107_tp = VbiosThermalPolicy::EMPTY;
        assert!(read_prom_vbios_thermal_policy_into(
            prom_reader(&gp107_rom),
            &mut gp107_tp
        ));
        assert_eq!(gp107_tp.policy_mask, 0x5);
        assert_eq!(gp107_tp.therm_channel_mask, 0x1);
        assert_eq!(gp107_tp.entries[1], VbiosThermalPolicyEntry::ZERO);
        assert_eq!(
            thermal_policy_info_with_vbios(Some(&gp107_tp), true, &mut info),
            status::OK
        );
        assert_eq!(get(&info, 0x04), 0x5);
        assert_eq!(get(&info, 0x14), 0x1);
        assert_eq!(get(&info, 0x8c), 0x1);
        assert_eq!(get(&info, 0xa4), 0x0);
        assert_eq!(get(&info, 0x118), 0x4100);
        assert_eq!(get(&info, 0x11c), 0x5300);
        assert_eq!(get(&info, 0x120), 0x6100);
        assert_eq!(get(&info, 0x164), 0x101);

        // Per `_nv059235rm` (`0xa7f62a..0xa7f71a`): primary mask at `+0x04` takes precedence over
        // legacy mask at `+0x08` whenever `+0x04 != 0`, and `+0x08` is only imported when
        // `+0x04 == 0`.
        let mut ctrl_prec = [0u8; 1440];
        ctrl_prec[0x08..0x0c].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            thermal_policy_control_with_vbios(Some(&p40_tp), &mut ctrl_prec),
            status::OK
        );
        assert_eq!(get(&ctrl_prec, 0x04), 1);
        assert_eq!(get(&ctrl_prec, 0x08), 1);
        assert_eq!(get(&ctrl_prec, 0x20), 0x4);

        let mut ctrl_conflict = [0u8; 1440];
        ctrl_conflict[0x04..0x08].copy_from_slice(&1u32.to_le_bytes());
        ctrl_conflict[0x08..0x0c].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            thermal_policy_control_with_vbios(Some(&p40_tp), &mut ctrl_conflict),
            status::OK
        );
        assert_eq!(get(&ctrl_conflict, 0x04), 1);
        assert_eq!(get(&ctrl_conflict, 0x08), 1);
        assert_eq!(get(&ctrl_conflict, 0x20), 0x4);

        let mut ctrl_bad_primary = [0u8; 1440];
        ctrl_bad_primary[0x04..0x08].copy_from_slice(&2u32.to_le_bytes());
        ctrl_bad_primary[0x08..0x0c].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            thermal_policy_control_with_vbios(Some(&p40_tp), &mut ctrl_bad_primary),
            status::INVALID_ARGUMENT
        );

        // Positive v2.0 class-1 fixture verifying subtype mapping (`2 -> policy_type=2`), named
        // indices (`+7..+11`), distinct limits/sampling/signed dtc deltas, and control descriptors.
        let mut v2_pos = [0u8; 11 + 40 * 2];
        v2_pos[0] = 0x20;
        v2_pos[1] = 11;
        v2_pos[2] = 40;
        v2_pos[3] = 2;
        v2_pos[7] = 0x01; // acoustic -> indices[1]
        v2_pos[8] = 0xff; // gps -> indices[0]
        v2_pos[9] = 0x01; // mem -> indices[2]
        v2_pos[10] = 0xff; // sw_slow -> indices[3]
        let e1 = 11 + 40; // entry idx 1 (entry 0 cls=0 skipped)
        v2_pos[e1] = 1; // cls = 1
        v2_pos[e1 + 1] = 3; // ch_idx = 3 -> therm_channel_mask = 0x8
        v2_pos[e1 + 2..e1 + 4].copy_from_slice(&(82i16 << 5).to_le_bytes()); // limit_rated = 82 C (0x0a40)
        v2_pos[e1 + 4..e1 + 6].copy_from_slice(&(62i16 << 5).to_le_bytes()); // limit_min = 62 C
        v2_pos[e1 + 6..e1 + 8].copy_from_slice(&(94i16 << 5).to_le_bytes()); // limit_max = 94 C
                                                                             // dtc_deltas_raw: d1 hi=[0]=+2 C (+64=0x0040), d1 lo=[1]=-1 C (-32=0xffe0);
                                                                             // d2 hi=[2]=-3 C (-96=0xffa0), d2 lo=[3]=-5 C (-160=0xff60).
        v2_pos[e1 + 12..e1 + 16].copy_from_slice(&0x0040_ffe0u32.to_le_bytes());
        v2_pos[e1 + 16..e1 + 20].copy_from_slice(&0xffa0_ff60u32.to_le_bytes());
        v2_pos[e1 + 24] = 2; // subtype = 2 -> policy_type = 2
        v2_pos[e1 + 32..e1 + 36].copy_from_slice(&400u32.to_le_bytes()); // sampling_period_ms = 400
        let rom_v2_pos = build_prom_with_thermal_policy(0x300, 0x300, &v2_pos);
        let mut tp_v2_pos = VbiosThermalPolicy::EMPTY;
        assert!(read_prom_vbios_thermal_policy_into(
            prom_reader(&rom_v2_pos),
            &mut tp_v2_pos
        ));
        assert_eq!(tp_v2_pos.policy_mask, 0x2);
        assert_eq!(tp_v2_pos.therm_channel_mask, 0x8);
        assert_eq!(tp_v2_pos.indices, [0xff, 0x01, 0x01, 0xff]);
        assert_eq!(tp_v2_pos.entries[1].policy_type, 2);
        assert_eq!(tp_v2_pos.entries[1].sampling_period_ms, 400);
        assert_eq!(tp_v2_pos.entries[1].dtc_deltas_raw, [64, -32, -96, -160]);
        let mut v2_info = [0u8; 1784];
        assert_eq!(
            thermal_policy_info_with_vbios(Some(&tp_v2_pos), true, &mut v2_info),
            status::OK
        );
        assert_eq!(get(&v2_info, 0x04), 0x2);
        assert_eq!(get(&v2_info, 0x08), 0x2);
        assert_eq!(get(&v2_info, 0x10), 0xff01_01ff);
        assert_eq!(get(&v2_info, 0x14), 0x8);
        let b1 = 0x38 + 0x6c;
        assert_eq!(get(&v2_info, b1), 0x0302);
        assert_eq!(get(&v2_info, b1 + 0x08), 62 << 8);
        assert_eq!(get(&v2_info, b1 + 0x0c), 82 << 8);
        assert_eq!(get(&v2_info, b1 + 0x10), 94 << 8);
        let mut v2_ctrl = [0u8; 1440];
        v2_ctrl[0x04..0x08].copy_from_slice(&0x2u32.to_le_bytes());
        assert_eq!(
            thermal_policy_control_with_vbios(Some(&tp_v2_pos), &mut v2_ctrl),
            status::OK
        );
        let c1 = 0x20 + 0x58;
        assert_eq!(get(&v2_ctrl, c1), 0x2);
        assert_eq!(get(&v2_ctrl, c1 + 0x04), 82 << 8);
        assert_eq!(get(&v2_ctrl, c1 + 0x0c), 400);
        assert_eq!(get(&v2_ctrl, c1 + 0x44), 84 << 8);
        assert_eq!(get(&v2_ctrl, c1 + 0x48), 81 << 8);
        assert_eq!(get(&v2_ctrl, c1 + 0x4c), 79 << 8);
        assert_eq!(get(&v2_ctrl, c1 + 0x50), 77 << 8);

        // CachedPromPage::read32_checked must return None when a page fetch fails.
        let mut buf = [0u8; 4096];
        let mut cache = CachedPromPage::new(&mut buf);
        assert_eq!(cache.read32_checked(PROM_BASE, |_, _| false), None);
        assert!(cache.take_read_failure());

        // Mixed Static/Live VbiosTableRef comparisons stay consistently non-equal for Eq transitivity.
        fn live_provider_a(_: u32, _: u64, cb: &mut dyn FnMut(Option<&VbiosThermalPolicy>)) {
            cb(Some(&VbiosThermalPolicy::EMPTY));
        }
        fn live_provider_b(_: u32, _: u64, cb: &mut dyn FnMut(Option<&VbiosThermalPolicy>)) {
            cb(Some(&VbiosThermalPolicy::EMPTY));
        }
        let static_ref = VbiosTableRef::Static(&VbiosThermalPolicy::EMPTY);
        let live_a = VbiosTableRef::Live {
            gpu_id: 0,
            generation: 1,
            with_table: live_provider_a,
        };
        let live_b = VbiosTableRef::Live {
            gpu_id: 1,
            generation: 2,
            with_table: live_provider_b,
        };
        assert_ne!(live_a, static_ref);
        assert_ne!(static_ref, live_b);
        assert_ne!(live_a, live_b);
        assert_eq!(live_a, live_a);
    }

    #[test]
    fn thermal_policy_info_and_control_fail_closed_on_unavailable_or_retired_handle() {
        fn retired_live(_: u32, _: u64, cb: &mut dyn FnMut(Option<&VbiosThermalPolicy>)) {
            cb(None);
        }
        let mut gpu = crate::rmapi::gpu::GpuFacts::new(0x1340_00a1, 0x1bb3_10de, 0, 0xa1);
        // `None` retains the legacy GV100 baseline for callers without a published handle.
        let mut info = [0xa5u8; 1784];
        assert_eq!(thermal_policy_info_for_gpu(&gpu, &mut info), status::OK);
        assert_eq!(get(&info, 0x04), 0x3);
        let mut ctrl = [0x5au8; 1440];
        assert_eq!(thermal_policy_control_for_gpu(&gpu, &mut ctrl), status::OK);
        assert_eq!(get(&ctrl, 0x04), 0x3);

        let handles = [
            VbiosTableRef::Unavailable,
            VbiosTableRef::Live {
                gpu_id: 1,
                generation: 99,
                with_table: retired_live,
            },
        ];
        for handle in handles {
            gpu.vbios_thermal_policy = Some(handle);
            let mut short_info = [0x77u8; 1783];
            assert_eq!(
                thermal_policy_info_for_gpu(&gpu, &mut short_info),
                status::INVALID_PARAM_STRUCT
            );
            assert!(short_info.iter().all(|&b| b == 0x77));

            let mut info_buf = [0x33u8; 1784];
            assert_eq!(
                thermal_policy_info_for_gpu(&gpu, &mut info_buf),
                status::INVALID_STATE
            );
            assert!(info_buf.iter().all(|&b| b == 0x33));

            let mut short_ctrl = [0x66u8; 1439];
            assert_eq!(
                thermal_policy_control_for_gpu(&gpu, &mut short_ctrl),
                status::INVALID_PARAM_STRUCT
            );
            assert!(short_ctrl.iter().all(|&b| b == 0x66));

            let mut ctrl_zero = [0x44u8; 1440];
            put(&mut ctrl_zero, 0x04, 0);
            put(&mut ctrl_zero, 0x08, 0);
            let snap_zero = ctrl_zero;
            assert_eq!(
                thermal_policy_control_for_gpu(&gpu, &mut ctrl_zero),
                status::INVALID_STATE
            );
            assert_eq!(ctrl_zero, snap_zero);

            for (r4, r8) in [(1u32, 0u32), (0u32, 2u32)] {
                let mut ctrl_req = [0x22u8; 1440];
                put(&mut ctrl_req, 0x04, r4);
                put(&mut ctrl_req, 0x08, r8);
                let snap_req = ctrl_req;
                assert_eq!(
                    thermal_policy_control_for_gpu(&gpu, &mut ctrl_req),
                    status::INVALID_ARGUMENT
                );
                assert_eq!(ctrl_req, snap_req);
            }
        }
    }

    #[test]
    fn read_prom_vbios_thermal_channel_matches_p4_and_rejects_bad_tables() {
        let mut hdr = [0u8; 0x400];
        // Expansion ROM: image 0 ends at 0xf200, code_type 0x03 UEFI image size 0x10800 -> delta 0x10800.
        hdr[0x00..0x02].copy_from_slice(&[0x55, 0xaa]);
        hdr[0x18..0x1a].copy_from_slice(&0x01a0u16.to_le_bytes());
        hdr[0x01a0..0x01a4].copy_from_slice(b"PCIR");
        hdr[0x01b0..0x01b2].copy_from_slice(&(0xf200u16 / 512).to_le_bytes());
        hdr[0x01b4] = 0x00;
        hdr[0x01b5] = 0x00;

        let mut uefi_hdr = [0u8; 0x40];
        uefi_hdr[0x00..0x02].copy_from_slice(&[0x55, 0xaa]);
        uefi_hdr[0x18..0x1a].copy_from_slice(&0x001cu16.to_le_bytes());
        uefi_hdr[0x1c..0x20].copy_from_slice(b"PCIR");
        uefi_hdr[0x2c..0x2e].copy_from_slice(&((0x1_0800u32 / 512) as u16).to_le_bytes());
        uefi_hdr[0x30] = 0x03;
        uefi_hdr[0x31] = 0x80;

        // BIT header at 0x1e2 with BIT 'P' v2 pointing to dptr=0x2ee.
        hdr[0x1e2..0x1e8].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        hdr[0x1ea] = 12;
        hdr[0x1eb] = 6;
        hdr[0x1ec] = 1;
        hdr[0x1ee..0x1f4].copy_from_slice(&[b'P', 0x02, 0x9c, 0x00, 0xee, 0x02]);
        let mut csum = 0u8;
        for b in &hdr[0x1e2..0x1ee] {
            csum = csum.wrapping_add(*b);
        }
        hdr[0x1ed] = csum.wrapping_neg();

        // BIT 'P' + 0x48 = Thermal Channel Table (0x0200c5 -> 0x0308c5) and +0x4c = Thermal
        // Adjustment Table (0x0200f6 -> 0x0308f6), matching Tesla P4 board.rom.
        hdr[0x2ee + 0x48..0x2ee + 0x4c].copy_from_slice(&0x0002_00c5u32.to_le_bytes());
        hdr[0x2ee + 0x4c..0x2ee + 0x50].copy_from_slice(&0x0002_00f6u32.to_le_bytes());
        let mut p4_table = [0u8; 80];
        let p4_bytes: [u8; 64] = [
            0x10, 0x09, 0x05, 0x08, 0x00, 0x01, 0xff, 0xff, 0xff, // header
            0x01, 0x00, 0x00, 0x00, 0xc1, // Ch0
            0x01, 0x00, 0x01, 0x01, 0x01, // Ch1
            0x00, 0x00, 0x00, 0x00, 0x00, // Ch2..Ch7 unused (class_id == 0)
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // pad to +0x31
            0x10, 0x04, 0x05,
            0x02, // slot 0x4c Thermal Adjustment Table 1.0 (2 entries @ 0x308f6)
            0x00, 0x00, 0x01, 0x00, 0x00, // Ch0: scaling=0x100, offset_hw=0
            0x01, 0x00, 0x01, 0x00, 0x00, // Ch1: scaling=0x100, offset_hw=0
            0x00,
        ];
        // Align storage at 0x03_08c4 because `prom_u8` reads 4-byte aligned dwords.
        p4_table[1..1 + p4_bytes.len()].copy_from_slice(&p4_bytes);

        fn rd_sparse<'a>(
            hdr: &'a [u8],
            uefi_hdr: &'a [u8],
            tbl: &'a [u8],
        ) -> impl FnMut(u64) -> u32 + 'a {
            move |addr: u64| -> u32 {
                let off = (addr - PROM_BASE) as usize;
                if off + 4 <= hdr.len() {
                    u32::from_le_bytes(hdr[off..off + 4].try_into().unwrap())
                } else if off >= 0xf200 && off + 4 <= 0xf200 + uefi_hdr.len() {
                    let i = off - 0xf200;
                    u32::from_le_bytes(uefi_hdr[i..i + 4].try_into().unwrap())
                } else if off >= 0x03_08c4 && off + 4 <= 0x03_08c4 + tbl.len() {
                    let i = off - 0x03_08c4;
                    u32::from_le_bytes(tbl[i..i + 4].try_into().unwrap())
                } else {
                    0
                }
            }
        }

        let mut ch = VbiosThermalChannel::EMPTY;
        assert!(read_prom_vbios_thermal_channel_into(
            rd_sparse(&hdr, &uefi_hdr, &p4_table),
            &mut ch
        ));
        assert_eq!(ch.channel_mask, 0x3);
        assert_eq!(ch.pri_ch_idx, [0x00, 0x01, 0xff, 0xff, 0xff]);
        assert_eq!(ch.entries[0].scaling_supported, 1);
        assert_eq!(ch.entries[1].scaling_supported, 1);

        let p4_regs = ThermalEventRegs::read_with(|off| {
            Some(match off {
                0x2_0054 => 0x0000_5e00,
                0x2_04a0 => 0x0000_0b00, // +11 C (Tesla P4)
                0x2_06f8 => 0x0000_0500, // +5 C provider 9
                0x2_070c => 0x0e10_6900,
                _ => 0,
            })
        })
        .unwrap();

        let mut gpu_die_dev = VbiosThermalDevice::EMPTY;
        gpu_die_dev.device_mask = 0x7;
        gpu_die_dev.entries[0].dev_type = 0x01; // GPU die internal
        gpu_die_dev.entries[1].dev_type = 0x03; // GPU die SCI
        gpu_die_dev.entries[2].dev_type = 0x30; // non-die I2C board sensor

        let mut info = [0xffu8; 1456];
        assert_eq!(
            thermal_channel_info_with_tables(
                Some(&ch),
                Some(&gpu_die_dev),
                Some(&p4_regs),
                &mut info,
            ),
            status::OK
        );
        let word = |b: &[u8], off: usize| u32::from_le_bytes(b[off..off + 4].try_into().unwrap());
        assert_eq!(word(&info, 0x000), 1);
        assert_eq!(word(&info, 0x004), 0x3);
        assert_eq!(word(&info, 0x024), 0xffff_0100);
        assert_eq!(word(&info, 0x028), 0xff);
        assert_eq!(word(&info, 0x030), 0x1);
        assert_eq!(word(&info, 0x034), 0x1);
        assert_eq!(word(&info, 0x038), 0xffff_d800);
        assert_eq!(word(&info, 0x03c), 0x8700);
        assert_eq!(word(&info, 0x040), 0x1);
        assert_eq!(word(&info, 0x044), 0x100);
        assert_eq!(word(&info, 0x050), 0x00c1_0000);
        assert_eq!(word(&info, 0x054), 0x0);
        assert_eq!(word(&info, 0x05c), 0x101);
        assert_eq!(word(&info, 0x060), 0x1);
        assert_eq!(word(&info, 0x064), 0xffff_0000);
        assert_eq!(word(&info, 0x068), 0xfff8);
        assert_eq!(word(&info, 0x06c), 0x1);
        assert_eq!(word(&info, 0x070), 0x100);
        assert_eq!(word(&info, 0x078), 0x0b00);
        assert_eq!(word(&info, 0x07c), 0x0001_0000);
        assert_eq!(word(&info, 0x080), 0x100);
        assert!(info[0x500..0x528].iter().all(|&b| b == 0));

        // P40-style case: only Ch1 listed in slot 0x4c and BAR0 0x204a0 = +10 C (0x0a00) ->
        // Ch0 +0x10 (`0x040`) = 0, Ch1 +0x10 (`0x06c`) = 1, Ch1 +0x1c (`0x078`) = 0x0a00.
        p4_table[1 + 0x31 + 3] = 1; // 1 entry in slot 0x4c
        p4_table[1 + 0x31 + 4..1 + 0x31 + 9].copy_from_slice(&[0x01, 0x00, 0x02, 0x00, 0x01]);
        let mut p40_ch = VbiosThermalChannel::EMPTY;
        assert!(read_prom_vbios_thermal_channel_into(
            rd_sparse(&hdr, &uefi_hdr, &p4_table),
            &mut p40_ch
        ));
        assert_eq!(p40_ch.entries[0].scaling_supported, 0);
        assert_eq!(p40_ch.entries[1].scaling_supported, 1);
        assert_eq!(p40_ch.entries[1].scaling, 0x0200);
        assert_eq!(p40_ch.entries[1].offset_hw_fxp, 0x0100);
        assert_eq!(p40_ch.entries[1].min_temp_fxp, (-256 << 8) * 2 + 0x0100);
        assert_eq!(p40_ch.entries[1].max_temp_fxp, 0xfff8 * 2 + 0x0100);
        // Stock `_nv016161rm` (`0xa779c2..0xa77a25`) sign-dependent rounding when bit 7 of the
        // product is set (`prod < 0` rounds away from zero by -1, matching `scale_bound`).
        assert_eq!(apply_channel_hw_scaling(1, -0x80, 0), -2);
        assert_eq!(apply_channel_hw_scaling(-1, 0x80, 0), -2);
        assert_eq!(apply_channel_hw_scaling(1, 0x80, 0), 1);
        assert_eq!(
            apply_channel_hw_scaling(-0x101, 0x80, 0x0100),
            (-0x81 - 1) + 0x0100
        );
        // Stock `_nv016161rm` uses 32-bit `imul` (`i32::wrapping_mul`): `0x8000` (`-32768`) with
        // `-65536` (`-256 C`) wraps 32-bit `0x8000_0000` (`i32::MIN`) -> `-8388608`, matching `scale_bound`.
        assert_eq!(apply_channel_hw_scaling(-65536, i16::MIN, 0), -8_388_608);
        let p40_regs = ThermalEventRegs {
            offset_204a0: 0x0000_0a00,
            ..p4_regs
        };
        assert_eq!(
            thermal_channel_info_with_tables(
                Some(&p40_ch),
                Some(&gpu_die_dev),
                Some(&p40_regs),
                &mut info,
            ),
            status::OK
        );
        assert_eq!(word(&info, 0x040), 0);
        assert_eq!(word(&info, 0x06c), 1);
        assert_eq!(word(&info, 0x070), 0x0200);
        assert_eq!(word(&info, 0x074), 0x0100);
        assert_eq!(word(&info, 0x078), 0x0a00);

        // Non-local (`tgt_gpu != 0`) and non-die (I2C/HBM2) provider 1/9 channels must NOT
        // inherit the local GPU's `0x204a0`/`0x206f8` SW offset in `0x2080853a` (`GET_INFO`).
        let mut mixed_ch = ch;
        mixed_ch.channel_mask = 0x3f;
        mixed_ch.entries[2] = VbiosThermalChannelEntry {
            ch_type: 1,
            rel_loc: 0,
            tgt_gpu: 1, // non-local provider 1
            flags: 0x01,
            therm_dev_idx: 0,
            therm_dev_prov_idx: 1,
            ..VbiosThermalChannelEntry::ZERO
        };
        mixed_ch.entries[3] = VbiosThermalChannelEntry {
            ch_type: 1,
            rel_loc: 0,
            tgt_gpu: 1, // non-local provider 9
            flags: 0x01,
            therm_dev_idx: 0,
            therm_dev_prov_idx: 9,
            ..VbiosThermalChannelEntry::ZERO
        };
        mixed_ch.entries[4] = VbiosThermalChannelEntry {
            ch_type: 1,
            rel_loc: 2,
            tgt_gpu: 0,
            flags: 0x01,
            therm_dev_idx: 2, // non-die I2C device, provider 1
            therm_dev_prov_idx: 1,
            ..VbiosThermalChannelEntry::ZERO
        };
        mixed_ch.entries[5] = VbiosThermalChannelEntry {
            ch_type: 1,
            rel_loc: 3,
            tgt_gpu: 0,
            flags: 0x01,
            therm_dev_idx: 2, // non-die I2C device, provider 9
            therm_dev_prov_idx: 9,
            ..VbiosThermalChannelEntry::ZERO
        };
        assert_eq!(
            thermal_channel_info_with_tables(
                Some(&mixed_ch),
                Some(&gpu_die_dev),
                Some(&p4_regs),
                &mut info,
            ),
            status::OK
        );
        // Local GPU die provider 1 still gets `0x204a0` (+0x0b00); non-local & non-die stay 0.
        assert_eq!(word(&info, 0x030 + 0x2c + 0x1c), 0x0b00);
        for skipped in 2..=5 {
            assert_eq!(word(&info, 0x030 + skipped * 0x2c + 0x1c), 0);
        }
        // Without device metadata (`vbios_device: None`), provider 1 also stays 0.
        assert_eq!(
            thermal_channel_info_with_tables(Some(&mixed_ch), None, Some(&p4_regs), &mut info),
            status::OK
        );
        assert_eq!(word(&info, 0x030 + 0x2c + 0x1c), 0);

        // Missing thermal-device table fails closed (returns 0 sampled channels instead of
        // fabricating die readings for unresolved sensors).
        let mut missing_dev_stat = [0xaa; 1832];
        missing_dev_stat[4..8].copy_from_slice(&0x3u32.to_le_bytes());
        assert_eq!(
            thermal_channel_status_with_tables(
                37,
                Some(&ch),
                None,
                Some(&p4_regs),
                &mut missing_dev_stat,
            ),
            status::OK
        );
        assert!(missing_dev_stat.iter().all(|&b| b == 0));

        // GP100 GET_STATUS must align with GP100 GET_INFO (channels 0 and 1 only): unsupported
        // mask bits such as `1 << 28` (memory) must return zeroed status instead of fabricating
        // a 37 C memory reading, and mixed masks (`0x1000_0003`) must report only `0x3`.
        let mut gp100_mem_only = [0xaa; 1832];
        gp100_mem_only[4..8].copy_from_slice(&(1u32 << 28).to_le_bytes());
        assert_eq!(
            thermal_channel_status_gp100(37, &mut gp100_mem_only),
            status::OK
        );
        assert!(gp100_mem_only.iter().all(|&b| b == 0));

        let mut gp100_mixed = [0u8; 1832];
        gp100_mixed[4..8].copy_from_slice(&0x1000_0003u32.to_le_bytes());
        assert_eq!(
            thermal_channel_status_gp100(37, &mut gp100_mixed),
            status::OK
        );
        assert_eq!(word(&gp100_mixed, 4), 0x3);
        assert_eq!(word(&gp100_mixed, 0x28 + 4), 37 << 8);
        assert_eq!(word(&gp100_mixed, 0x28 + 0x38 + 4), 37 << 8);
        assert_eq!(word(&gp100_mixed, 0x28 + 28 * 0x38), 0);
        assert_eq!(word(&gp100_mixed, 0x28 + 28 * 0x38 + 4), 0);

        // Status: zero effective objMask returns all zeroes (even when temp_celsius <= 0) when a
        // decoded VBIOS table is present, while non-zero active masks require temp_celsius > 0;
        // req_mask=0x1000_0003 filters to 0x3 with Ch1 +11 C / +10 C offset.
        let mut stat0 = [0xaa; 1832];
        stat0[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            thermal_channel_status_with_tables(
                0,
                Some(&ch),
                Some(&gpu_die_dev),
                Some(&p4_regs),
                &mut stat0
            ),
            status::OK
        );
        assert!(stat0.iter().all(|&b| b == 0));

        let mut stat0_active = [0xAAu8; 1832];
        stat0_active[4..8].copy_from_slice(&0x3u32.to_le_bytes());
        assert_eq!(
            thermal_channel_status_with_tables(
                0,
                Some(&ch),
                Some(&gpu_die_dev),
                Some(&p4_regs),
                &mut stat0_active
            ),
            status::NOT_SUPPORTED
        );
        // Failed `NOT_SUPPORTED` status checks must preserve caller's buffer untouched.
        assert!(stat0_active[..4].iter().all(|&b| b == 0xAA));
        assert_eq!(word(&stat0_active, 4), 0x3);
        assert!(stat0_active[8..].iter().all(|&b| b == 0xAA));
        assert_eq!(
            thermal_channel_status(0, &mut stat0_active),
            status::NOT_SUPPORTED
        );
        assert!(stat0_active[..4].iter().all(|&b| b == 0xAA));
        assert_eq!(word(&stat0_active, 4), 0x3);
        assert!(stat0_active[8..].iter().all(|&b| b == 0xAA));

        let mut stat0_valid = [0xaa; 1832];
        stat0_valid[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            thermal_channel_status_with_tables(
                37,
                Some(&ch),
                Some(&gpu_die_dev),
                Some(&p4_regs),
                &mut stat0_valid
            ),
            status::OK
        );
        assert_eq!(word(&stat0_valid, 0x00), 0);
        assert_eq!(word(&stat0_valid, 0x04), 0);

        // GP100 empty-mask responses must match legacy behavior:
        // temp > 0 with mask=0 returns OK and sets word[0]=1; temp <= 0 returns NOT_SUPPORTED
        // without touching the caller buffer.
        let mut gp100_empty_zero_temp = [0xaa; 1832];
        gp100_empty_zero_temp[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            thermal_channel_status_gp100(0, &mut gp100_empty_zero_temp),
            status::NOT_SUPPORTED
        );
        assert!(gp100_empty_zero_temp[..4].iter().all(|&b| b == 0xAA));
        assert_eq!(word(&gp100_empty_zero_temp, 0x04), 0);
        assert!(gp100_empty_zero_temp[8..].iter().all(|&b| b == 0xAA));

        let mut gp100_empty_ok = [0xaa; 1832];
        gp100_empty_ok[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            thermal_channel_status_gp100(37, &mut gp100_empty_ok),
            status::OK
        );
        assert_eq!(word(&gp100_empty_ok, 0x00), 1);
        assert_eq!(word(&gp100_empty_ok, 0x04), 0);

        let mut stat3 = [0u8; 1832];
        stat3[4..8].copy_from_slice(&0x1000_0003u32.to_le_bytes());
        assert_eq!(
            thermal_channel_status_with_tables(
                37,
                Some(&ch),
                Some(&gpu_die_dev),
                Some(&p4_regs),
                &mut stat3
            ),
            status::OK
        );
        assert_eq!(word(&stat3, 0x00), 1);
        assert_eq!(word(&stat3, 0x04), 0x3);
        assert_eq!(word(&stat3, 0x28), 1);
        assert_eq!(word(&stat3, 0x2c), 37 << 8);
        assert_eq!(word(&stat3, 0x60), 1);
        assert_eq!(word(&stat3, 0x64), (37 << 8) + 0x0b00);
        stat3[4..8].copy_from_slice(&0x3u32.to_le_bytes());
        assert_eq!(
            thermal_channel_status_with_tables(
                37,
                Some(&p40_ch),
                Some(&gpu_die_dev),
                Some(&p40_regs),
                &mut stat3
            ),
            status::OK
        );
        assert_eq!(word(&stat3, 0x64), (37 << 8) + 0x0a00);

        // Absent slot 0x4c (0) leaves scaling_supported=0 and preserves channel table.
        hdr[0x2ee + 0x4c..0x2ee + 0x50].copy_from_slice(&0u32.to_le_bytes());
        assert!(read_prom_vbios_thermal_channel_into(
            rd_sparse(&hdr, &uefi_hdr, &p4_table),
            &mut ch
        ));
        assert_eq!(ch.channel_mask, 0x3);
        assert_eq!(ch.entries[0].scaling_supported, 0);
        assert_eq!(ch.entries[1].scaling_supported, 0);

        // `raw == 0` -> empty channel table (`channel_mask == 0`), returning `true`.
        hdr[0x2ee + 0x48..0x2ee + 0x4c].copy_from_slice(&0u32.to_le_bytes());
        assert!(read_prom_vbios_thermal_channel_into(
            rd_sparse(&hdr, &uefi_hdr, &p4_table),
            &mut ch
        ));
        assert_eq!(ch.channel_mask, 0);
        assert_eq!(ch.pri_ch_idx, [0xff; 5]);

        // Unsupported v2.0 version -> returns `false` without claiming slot.
        hdr[0x2ee + 0x48..0x2ee + 0x4c].copy_from_slice(&0x0002_00c5u32.to_le_bytes());
        p4_table[1] = 0x20;
        assert!(!read_prom_vbios_thermal_channel_into(
            rd_sparse(&hdr, &uefi_hdr, &p4_table),
            &mut ch
        ));

        // Unreadable BIT 'C' token data must not prevent decoding a valid thermal channel table.
        let mut c_fail = [0u8; 0x1000];
        c_fail[0x00..0x02].copy_from_slice(&[0x55, 0xaa]);
        c_fail[0x1e2..0x1e8].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        c_fail[0x1ea] = 12;
        c_fail[0x1eb] = 6;
        c_fail[0x1ec] = 2; // 2 tokens: 'C' v2 pointing to unreadable page 0x1000, then 'P' v2.
        c_fail[0x1ee..0x1f4].copy_from_slice(&[b'C', 0x02, 0x0c, 0x00, 0x00, 0x10]);
        c_fail[0x1f4..0x1fa].copy_from_slice(&[b'P', 0x02, 0x4c, 0x00, 0xee, 0x02]);
        let mut csum2 = 0u8;
        for b in &c_fail[0x1e2..0x1ee] {
            csum2 = csum2.wrapping_add(*b);
        }
        c_fail[0x1ed] = csum2.wrapping_neg();
        c_fail[0x2ee + 0x48..0x2ee + 0x4c].copy_from_slice(&0x0000_0401u32.to_le_bytes());
        c_fail[0x401..0x401 + p4_bytes.len()].copy_from_slice(&p4_bytes);
        let mut page_buf = [0u8; 4096];
        let mut acpi_cache = CachedPromPage::new(&mut page_buf);
        let rd_c_fail = |cache: &mut CachedPromPage<'_>, addr: u64| {
            cache.read32(addr, |pg, dst| {
                if pg == 0 {
                    dst.copy_from_slice(&c_fail);
                    true
                } else {
                    false
                }
            })
        };
        prom_u8(&mut |addr| rd_c_fail(&mut acpi_cache, addr), 0x1000);
        assert!(acpi_cache.take_read_failure());
        let mut ch_c_fail = VbiosThermalChannel::EMPTY;
        assert!(read_prom_vbios_thermal_channel_into(
            |addr| rd_c_fail(&mut acpi_cache, addr),
            &mut ch_c_fail
        ));
        assert!(!acpi_cache.take_read_failure());
        assert_eq!(ch_c_fail.channel_mask, 0x3);

        // Unreadable PROM -> returns `false`.
        assert!(!read_prom_vbios_thermal_channel_into(
            |_| 0xffff_ffff,
            &mut ch
        ));

        // Clean zero offset reads (`0x204a0` / `0x206f8`) must retain `ThermalEventRegs` even
        // when all threshold registers are 0 or unreadable, while unprogrammed threshold events
        // still decode as `None` and all-unreadable/faulted captures return `None`.
        let zero_offset_only = ThermalEventRegs::read_with(|off| match off {
            0x2_04a0 => Some(0),
            0x2_0054 | 0x2_070c | 0x2_0714 | 0x2_0718 => Some(0),
            _ => None,
        })
        .expect("clean zero SW offset must retain ThermalEventRegs");
        assert_eq!(zero_offset_only.channel_offset_sw_fxp(1), Some(0));
        assert_eq!(zero_offset_only.channel_offset_sw_fxp(9), None);
        for ev in [0x0a, 0x0c, 0x0d, 0x15, 0x16] {
            assert!(zero_offset_only.decode_event(ev, false, false).is_none());
        }
        assert!(ThermalEventRegs::read_with(|_| Some(u32::MAX)).is_none());

        // Readable programmed offset registers retain `ThermalEventRegs` even when all thresholds
        // are 0/unreadable (preserving valid `0` in the sibling offset), while all-unreadable
        // captures return `None`.
        let mixed_offsets_only = ThermalEventRegs::read_with(|off| match off {
            0x2_0054 | 0x2_070c => Some(0),
            0x2_04a0 => Some(0),
            0x2_06f8 => Some(0x0000_0500),
            _ => None,
        })
        .expect("programmed offset register must retain ThermalEventRegs");
        assert_eq!(mixed_offsets_only.channel_offset_sw_fxp(1), Some(0));
        assert_eq!(mixed_offsets_only.channel_offset_sw_fxp(9), Some(0x0500));
        for ev in [0x0a, 0x0c, 0x0d, 0x16] {
            assert!(mixed_offsets_only.decode_event(ev, false, false).is_none());
        }

        let nonzero_offset_only = ThermalEventRegs::read_with(|off| match off {
            0x2_04a0 => Some(0x0000_0b00),
            _ => None,
        })
        .expect("readable nonzero offset must be retained");
        assert_eq!(nonzero_offset_only.channel_offset_sw_fxp(1), Some(0x0b00));
        assert!(ThermalEventRegs::read_with(|_| None).is_none());

        // Duplicate `0x4c` adjustment rows for the same `ch_idx` overwrite `(scaling, offset_hw)`
        // and apply the final scaling once to raw provider bounds rather than compounding them.
        let mut dup_adj = c_fail;
        dup_adj[0x1ec] = 1;
        dup_adj[0x1ed] = 0;
        dup_adj[0x1ee..0x1f4].copy_from_slice(&[b'P', 0x02, 0x50, 0x00, 0xee, 0x02]);
        let mut dup_csum = 0u8;
        for b in &dup_adj[0x1e2..0x1ee] {
            dup_csum = dup_csum.wrapping_add(*b);
        }
        dup_adj[0x1ed] = dup_csum.wrapping_neg();
        dup_adj[0x2ee + 0x4c..0x2ee + 0x50].copy_from_slice(&0x0000_0480u32.to_le_bytes());
        dup_adj[0x480..0x484].copy_from_slice(&[0x10, 0x04, 0x05, 0x02]);
        dup_adj[0x484..0x489].copy_from_slice(&[0x00, 0x00, 0x02, 0x00, 0x00]); // scale=0x200
        dup_adj[0x489..0x48e].copy_from_slice(&[0x00, 0x00, 0x02, 0x00, 0x01]); // offset_hw=+0x100
        let mut dup_ch = VbiosThermalChannel::EMPTY;
        assert!(read_prom_vbios_thermal_channel_into(
            |addr| {
                let idx = usize::try_from(addr.saturating_sub(PROM_BASE)).unwrap_or(usize::MAX);
                if idx + 4 <= dup_adj.len() {
                    u32::from_le_bytes([
                        dup_adj[idx],
                        dup_adj[idx + 1],
                        dup_adj[idx + 2],
                        dup_adj[idx + 3],
                    ])
                } else {
                    0
                }
            },
            &mut dup_ch
        ));
        assert_eq!(dup_ch.entries[0].scaling, 0x0200);
        assert_eq!(dup_ch.entries[0].offset_hw_fxp, 0x0100);
        assert_eq!(dup_ch.entries[0].min_temp_fxp, (-40 * 2 + 1) << 8);
        assert_eq!(dup_ch.entries[0].max_temp_fxp, (135 * 2 + 1) << 8);

        // Mixed Static/Live VbiosTableRef comparisons stay consistently non-equal for Eq transitivity.
        fn live_provider_a(_: u32, _: u64, cb: &mut dyn FnMut(Option<&VbiosThermalChannel>)) {
            cb(Some(&VbiosThermalChannel::EMPTY));
        }
        fn live_provider_b(_: u32, _: u64, cb: &mut dyn FnMut(Option<&VbiosThermalChannel>)) {
            cb(Some(&VbiosThermalChannel::EMPTY));
        }
        let static_ref = VbiosTableRef::Static(&VbiosThermalChannel::EMPTY);
        let live_a = VbiosTableRef::Live {
            gpu_id: 0,
            generation: 1,
            with_table: live_provider_a,
        };
        let live_b = VbiosTableRef::Live {
            gpu_id: 1,
            generation: 2,
            with_table: live_provider_b,
        };
        assert_ne!(live_a, static_ref);
        assert_ne!(static_ref, live_b);
        assert_ne!(live_a, live_b);
        assert_eq!(live_a, live_a);

        // Negative malformed-table fixtures:
        // (1) entry count > MAX_VBIOS_THERMAL_CHANNELS (33), (2) undersized hdr/ent,
        // (3) invalid rel_loc / bit 7, (4) truncated slot 0x4c adjustment table.
        let rd_vec = |buf: &[u8]| {
            let b = buf.to_vec();
            move |addr: u64| {
                let idx = usize::try_from(addr.saturating_sub(PROM_BASE)).unwrap_or(usize::MAX);
                if idx + 4 <= b.len() {
                    u32::from_le_bytes([b[idx], b[idx + 1], b[idx + 2], b[idx + 3]])
                } else {
                    0
                }
            }
        };
        let mut bad_base = dup_adj;
        bad_base[0x2ee + 0x48..0x2ee + 0x4c].copy_from_slice(&0x0000_0400u32.to_le_bytes());
        bad_base[0x2ee + 0x4c..0x2ee + 0x50].copy_from_slice(&0u32.to_le_bytes());
        bad_base[0x400..0x40e].copy_from_slice(&[
            0x10, 0x09, 0x05, 0x01, 0x00, 0xff, 0xff, 0xff, 0xff, // header
            0x01, 0x00, 0x00, 0x00, 0x00, // 1 valid entry
        ]);
        let mut bad_ch = VbiosThermalChannel::EMPTY;
        assert!(read_prom_vbios_thermal_channel_into(
            rd_vec(&bad_base),
            &mut bad_ch
        ));

        let mut too_many = bad_base;
        too_many[0x403] = 33;
        assert!(!read_prom_vbios_thermal_channel_into(
            rd_vec(&too_many),
            &mut bad_ch
        ));

        let mut short_hdr = bad_base;
        short_hdr[0x401] = 8;
        assert!(!read_prom_vbios_thermal_channel_into(
            rd_vec(&short_hdr),
            &mut bad_ch
        ));

        let mut short_ent = bad_base;
        short_ent[0x402] = 4;
        assert!(!read_prom_vbios_thermal_channel_into(
            rd_vec(&short_ent),
            &mut bad_ch
        ));

        let mut bad_rel_loc = bad_base;
        bad_rel_loc[0x40c] = 5; // rel_loc > 4
        assert!(!read_prom_vbios_thermal_channel_into(
            rd_vec(&bad_rel_loc),
            &mut bad_ch
        ));
        bad_rel_loc[0x40c] = 0x80; // bit 7 set
        assert!(!read_prom_vbios_thermal_channel_into(
            rd_vec(&bad_rel_loc),
            &mut bad_ch
        ));

        let mut trunc_adj = bad_base;
        trunc_adj[0x2ee + 0x4c..0x2ee + 0x50].copy_from_slice(&0x000f_fffcu32.to_le_bytes());
        let base_rd = rd_vec(&trunc_adj);
        assert!(!read_prom_vbios_thermal_channel_into(
            |addr| {
                if addr == PROM_BASE + 0x000f_fffc {
                    // Valid v1.0 adjustment header (hdr_sz=4, ent_sz=5, cnt=1) right at the PROM
                    // boundary so the entry extends past PROM_BYTES and hits the bounds check.
                    0x0105_0410u32
                } else {
                    base_rd(addr)
                }
            },
            &mut bad_ch
        ));
    }

    #[test]
    fn ecc_detailed_error_counts_preserves_lrf_when_dram_poll_unavailable() {
        let mut lrf = [0u8; 56];
        put(&mut lrf, 0, 0); // LRF
        assert_eq!(
            ecc_detailed_error_counts_with_dram(true, false, 0xffff, &[0; 16], &[0; 16], &mut lrf),
            status::OK
        );
        assert_eq!(get(&lrf, 0x10), 0x3);

        let mut dram = [0u8; 56];
        put(&mut dram, 0, 9); // DRAM FBPA (location 0 in-range)
        assert_eq!(
            ecc_detailed_error_counts_with_dram(true, false, 0xffff, &[0; 16], &[0; 16], &mut dram),
            status::NOT_SUPPORTED
        );

        // Past the last enabled FBPA (location 16 on 16-FBPA GV100): stock returns empty OK
        // even when no live DRAM ECC sample is present.
        let mut dram_past_end = [0u8; 56];
        put(&mut dram_past_end, 0, 9);
        put(&mut dram_past_end, 4, 16);
        assert_eq!(
            ecc_detailed_error_counts_with_dram(
                true,
                false,
                0xffff,
                &[0; 16],
                &[0; 16],
                &mut dram_past_end,
            ),
            status::OK
        );
        assert_eq!(get(&dram_past_end, 0x10), 0x1);
        assert_eq!(crate::le::idx::u64(&dram_past_end, 0x18), 0);
        assert_eq!(crate::le::idx::u64(&dram_past_end, 0x28), 0);

        // Nonzero sublocation (`subloc = 1`) does not consume live DRAM counters and must still
        // return an empty `OK` response even when `live_ecc_valid` is false.
        let mut dram_subloc1 = [0u8; 56];
        put(&mut dram_subloc1, 0, 9);
        put(&mut dram_subloc1, 4, 0);
        put(&mut dram_subloc1, 8, 1);
        assert_eq!(
            ecc_detailed_error_counts_with_dram(
                true,
                false,
                0xffff,
                &[0; 16],
                &[0; 16],
                &mut dram_subloc1,
            ),
            status::OK
        );
        assert_eq!(get(&dram_subloc1, 0x10), 0x1);
        assert_eq!(crate::le::idx::u64(&dram_subloc1, 0x18), 0);
        assert_eq!(crate::le::idx::u64(&dram_subloc1, 0x28), 0);
    }

    #[test]
    fn c0e1_aggregate_ecc_uses_logical_inforom_index_on_sparse_floorswept_mask() {
        // Sparse mask 0xf3 (physical FBPAs 0, 2, 3 active -> 3 logical partitions):
        // stock `_nv037265rm` (0xc0e10105) and `_nv037261rm` (0xc0e1010b) index InfoROM
        // ECC v4.1 linearly by logical partition `0..3`, not physical FBPA index.
        let geo = C0e1EccGeometry {
            partition_count: 3,
            subpartition_count: 2,
            ltc_slice_count: 2,
            dram_ecc_enabled: true,
            ltc_ecc_enabled: false,
            is_gp100: false,
            geometry_valid: true,
            ecc_disabled_known: false,
        };
        let mut v41 = [[0u32; 8]; 16];
        v41[0][4] = 10; // logical 0, subp 0 SBE
        v41[1][4] = 20; // logical 1, subp 0 SBE
        v41[1][6] = 21; // logical 1, subp 1 SBE
        v41[2][4] = 30; // logical 2, subp 0 SBE
        v41[3][4] = 99; // out of 3-partition range (must not be read)

        let mut agg = [0u8; 2112];
        assert_eq!(
            fb_c0e1_get_aggregate_ecc_counts(geo, 0xf3, true, &v41, &mut agg),
            status::OK
        );
        assert_eq!(get(&agg, 0x40), 10);
        assert_eq!(get(&agg, 0x60 + 0x40), 20);
        assert_eq!(get(&agg, 0x60 + 0x50), 21);
        assert_eq!(get(&agg, 0xc0 + 0x40), 30);
        assert_eq!(get(&agg, 0x120 + 0x40), 0);

        let mut fbpa = [0u8; 784];
        assert_eq!(
            fb_c0e1_get_fbpa_ecc_counts(
                geo,
                0xf3,
                true,
                true,
                &v41,
                false,
                &[[0; 2]; 16],
                &[[0; 2]; 16],
                &mut fbpa,
            ),
            status::OK
        );
        assert_eq!(get(&fbpa, 0x308), 4);
        assert_eq!(get(&fbpa, 0x08 + 8), 10);
        assert_eq!(get(&fbpa, 0x08 + 24 + 8), 20);
        assert_eq!(get(&fbpa, 0x08 + 2 * 24 + 8), 21);
        assert_eq!(get(&fbpa, 0x08 + 3 * 24 + 8), 30);
    }

    #[test]
    fn c0e1_ecc_addresses_accept_empty_reply_only_when_ecc_is_known_off() {
        let disabled = C0e1EccGeometry {
            partition_count: 1,
            subpartition_count: 2,
            ltc_slice_count: 2,
            dram_ecc_enabled: false,
            ltc_ecc_enabled: false,
            is_gp100: false,
            geometry_valid: true,
            ecc_disabled_known: true,
        };
        let counts = [[1u64; 2]; 16];
        let zero = [[0u64; 2]; 16];
        let mut addr = [0xa5u8; 76];
        put(&mut addr, 0, 0);
        put(&mut addr, 4, 0);
        assert_eq!(
            fb_c0e1_get_ecc_addresses(disabled, 0, false, &counts, &mut addr),
            status::OK
        );
        assert_eq!(get(&addr, 8), 0);
        assert_eq!(&addr[12..76], &[0xa5u8; 64]);
        let mut latest = [0xa5u8; 1544];
        assert_eq!(
            fb_c0e1_get_latest_ecc_addresses(disabled, 0, false, &counts, &counts, &mut latest),
            status::OK
        );
        assert!(latest.iter().all(|&byte| byte == 0));

        // Unknown ECC state keeps the fail-closed behavior even when the stored flag is false.
        let unknown = C0e1EccGeometry {
            ecc_disabled_known: false,
            ..disabled
        };
        let mut addr = [0x5au8; 76];
        put(&mut addr, 0, 0);
        put(&mut addr, 4, 0);
        assert_eq!(
            fb_c0e1_get_ecc_addresses(unknown, 0, false, &zero, &mut addr),
            status::NOT_SUPPORTED
        );
        assert_eq!(&addr[..8], &[0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(addr[8..].iter().all(|&byte| byte == 0x5a));
        let mut latest = [0x5au8; 1544];
        assert_eq!(
            fb_c0e1_get_latest_ecc_addresses(unknown, 0, false, &zero, &zero, &mut latest),
            status::NOT_SUPPORTED
        );
        assert!(latest.iter().all(|&byte| byte == 0x5a));
    }

    #[test]
    fn c0e1_latest_ecc_addresses_preserves_caller_buffer_on_not_supported() {
        let geo = C0e1EccGeometry {
            partition_count: 1,
            subpartition_count: 2,
            ltc_slice_count: 2,
            dram_ecc_enabled: true,
            ltc_ecc_enabled: false,
            is_gp100: false,
            geometry_valid: true,
            ecc_disabled_known: false,
        };
        let zero = [[0u64; 2]; 16];
        let mut sbe = [[0u64; 2]; 16];
        sbe[0][0] = 1;

        let mut buf = [0xa5u8; 1544];
        assert_eq!(
            fb_c0e1_get_latest_ecc_addresses(geo, 0x3, false, &zero, &zero, &mut buf),
            status::NOT_SUPPORTED
        );
        assert!(buf.iter().all(|&b| b == 0xa5));

        assert_eq!(
            fb_c0e1_get_latest_ecc_addresses(geo, 0x3, true, &sbe, &zero, &mut buf),
            status::NOT_SUPPORTED
        );
        assert!(buf.iter().all(|&b| b == 0xa5));

        assert_eq!(
            fb_c0e1_get_latest_ecc_addresses(geo, 0x3, true, &zero, &zero, &mut buf),
            status::OK
        );
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn pwr_limits_for_board_maps_quadro_gv100_to_250w_pcie_envelope() {
        assert_eq!(
            pwr_limits_for_board([0x140, 0, 0xa1], (0x1dba << 16) | 0x10de),
            GV100_PCIE_PWR_LIMITS
        );
        assert_eq!(
            pwr_limits_for_board([0x140, 0, 0xa1], (0x1db5 << 16) | 0x10de),
            GV100_PWR_LIMITS
        );
    }

    #[test]
    fn pmgr_pwr_monitor_info_for_gpu_handles_unavailable_and_live_refs() {
        fn retired_provider(_: u32, _: u64, cb: &mut dyn FnMut(Option<&VbiosPowerTopology>)) {
            cb(None);
        }
        let mut expected = std::vec![0u8; 11680];
        assert_eq!(pmgr_pwr_monitor_info(&mut expected), status::OK);
        let mut p100_expected = std::vec![0u8; 11680];
        assert_eq!(pmgr_pwr_monitor_info_gp100(&mut p100_expected), status::OK);
        assert_eq!(crate::le::u32(&p100_expected, 8), 0xcff);
        assert_eq!(p100_expected[0x10], 0);

        let refs = [
            None,
            Some(VbiosTableRef::Unavailable),
            Some(VbiosTableRef::Live {
                gpu_id: 0,
                generation: 1,
                with_table: retired_provider,
            }),
            Some(VbiosTableRef::Static(&VbiosPowerTopology::EMPTY)),
        ];
        let mut facts = crate::rmapi::gpu::GpuFacts::new(0x1340_00a1, 0x1bb3_10de, 0, 0xa1);
        for tref in refs {
            facts.vbios_pwr_topology = tref;
            let mut out = std::vec![0x5au8; 11680];
            assert_eq!(pmgr_pwr_monitor_info_for_gpu(&facts, &mut out), status::OK);
            assert_eq!(out, expected);
            let mut short = std::vec![0x5au8; 11679];
            assert_eq!(
                pmgr_pwr_monitor_info_for_gpu(&facts, &mut short),
                status::INVALID_PARAM_STRUCT
            );
            assert!(short.iter().all(|&b| b == 0x5a));
        }

        // The recorded Tesla P100 PCIe 16 GB gets its ten-channel fallback for the same refs; the
        // other recorded GP100 boards keep the GV100 reply.
        for (boot0, pci) in [
            (0x1300_00a1, 0x15f8_10de),
            (0x1300_00a1, 0x15f7_10de),
            (0x1400_00a1, 0x1db5_10de),
        ] {
            let recorded_p100 = pci == 0x15f8_10de;
            let mut facts = crate::rmapi::gpu::GpuFacts::new(boot0, pci, 0, 0xa1);
            for tref in refs {
                facts.vbios_pwr_topology = tref;
                let mut out = std::vec![0x5au8; 11680];
                assert_eq!(pmgr_pwr_monitor_info_for_gpu(&facts, &mut out), status::OK);
                let want = if recorded_p100 {
                    &p100_expected
                } else {
                    &expected
                };
                assert_eq!(&out, want);
                let mut short = std::vec![0x5au8; 11679];
                assert_eq!(
                    pmgr_pwr_monitor_info_for_gpu(&facts, &mut short),
                    status::INVALID_PARAM_STRUCT
                );
                assert!(short.iter().all(|&b| b == 0x5a));
            }
        }
    }

    #[test]
    fn vbios_pwr_policy_table_v20_matches_m10_and_fails_closed() {
        use crate::le::idx::{copy, put_u32, u32 as rd32};
        let mk = |tbl: &[u8]| {
            let mut r = std::vec![0u8; 0x800];
            bit_header_at(&mut r, 0x40, 12, 6, 1, true);
            copy(&mut r[0x4c..0x52], &[b'P', 2, 0x9c, 0, 0x80, 0]);
            if !tbl.is_empty() {
                put_u32(&mut r, 0xac, 0x200);
                copy(&mut r[0x200..0x200 + tbl.len()], tbl);
            }
            r
        };
        let mut m10 = std::vec![0u8; 371];
        let hdr = [0x20, 31, 41, 8, 0, 0, 0, 4, 3, 2, 0xff, 0, 0, 4, 5];
        copy(&mut m10[..15], &hdr);
        put_u32(&mut m10, 15, 0x0001_5f90);
        let rows = [
            (0x22u8, 3u8, [2_000u32, 64_000, 64_000, 0x1000_0800, 3]),
            (0x03, 1, [1_000, 30_000, 30_000, 0xccd, 0x0504]),
            (0x01, 2, [26_500, 53_000, 53_000, 1, 0x1770]),
            (0x04, 4, [1_000, 50_000, 50_000, 0x0001_0100, 0]),
            (0x15, 5, [1_000, 12_000, 12_000, 0x0001_0203, 0x0405]),
            (0x21, 6, [10_000, 40_000, 40_000, 0x0908_0201, 0x2222]),
            (0x05, 7, [1_000, 10_000, 10_000, 0x0000_0203, 0x0405]),
            (0x07, 0, [0; 5]),
        ];
        for (i, (f0, ch, ws)) in rows.into_iter().enumerate() {
            (m10[31 + i * 41], m10[32 + i * 41]) = (f0, ch);
            for (k, w) in ws.into_iter().enumerate() {
                put_u32(&mut m10, 33 + i * 41 + 4 * k, w);
            }
        }
        // Slot 0 (type 0x01): `p3` (`eo+26`) and `flags1` bit 0 (`eo+34`) via `_nv053646rm`.
        put_u32(&mut m10, 31 + 26, 0x0001_3880);
        m10[31 + 34] = 1;
        // Slot 1 (type 0x02): `p3` (`eo+26`) set while `flags1` bit 0 stays clear.
        put_u32(&mut m10, 31 + 41 + 26, 0x0000_7530);
        copy(&mut m10[147..154], &[2, 0x2b, 0x07, 0, 0x0c, 0x80, 0x10]);
        let rels = [1, 0, 0xcd, 0x0c, 0, 9, 0xaa, 0xbb, 1, 1, 0, 0x10];
        copy(&mut m10[359..371], &rels);
        let parse = |r: &[u8], d: &mut VbiosPwrPolicyTable| {
            try_read_prom_vbios_pwr_policy_table_into(try_prom_reader(r), false, d)
        };
        let rom_m10 = mk(&m10);
        let (mut tbl, mut cp) = (VbiosPwrPolicyTable::EMPTY, VbiosPwrPolicyTable::EMPTY);
        assert!(parse(&rom_m10, &mut tbl));
        cp.copy_from(&tbl);
        assert_eq!(cp, tbl);
        let mut out = std::vec![0xa5u8; LEN_PMGR_PWR_POLICY_GET_INFO];
        let call = |t: &VbiosPwrPolicyTable, mobile: bool, b: &mut [u8]| {
            pmgr_pwr_policy_info_with_vbios(t, mobile, b)
        };
        assert_eq!(call(&cp, false, &mut out), status::OK);
        let offs = [
            0, 4, 8, 0x10, 0x28, 0x44, 0x58, 0x5c, 0x60, 0x80, 0x84, 0x88, 0x8c, 0x140, 0x168,
            0x16c, 0x170, 0x224, 0x228, 0x22c, 0x240, 0x244, 0x284, 0x288, 0x28c, 0x2a4, 0x2d0,
            0x2f4, 0x308, 0x32c, 0x3ec, 0x410, 0x414, 0x534, 0x538, 0x5d8, 0x5dc, 0x694, 0x1cd8,
            0x1ce0, 0x1d00, 0x1d24, 0x1d28, 0x215c, 0x2160, 0x2164, 0x2168, 0x216c, 0x2170, 0x2174,
            0x2178, 0x217c,
        ];
        let exps = [
            0x120,
            0x7f,
            3,
            0x7c,
            0xff_ff02,
            0x504_02ff,
            0x20,
            0x301,
            0x7d0,
            1,
            0x0001_3880,
            1,
            0x300,
            0x102,
            0x0000_7530,
            0,
            0xccd,
            0x200,
            0x6784,
            0xcf08,
            0xc00_072b,
            0x1080,
            0x100,
            0xffff0000,
            0xffff,
            0x1770,
            0xffffffff,
            1,
            0x403,
            0x1_0100,
            0x1_0504,
            0x1_0203,
            0x0405,
            0x8_0001,
            9,
            3,
            0,
            0,
            5,
            0xccd_0000,
            0,
            0x100,
            0x10000000,
            5,
            0x0001_5f90,
            5,
            u32::MAX,
            5,
            u32::MAX,
            5,
            u32::MAX,
            0x7fff_ffff,
        ];
        for (off, exp) in offs.into_iter().zip(exps) {
            assert_eq!(rd32(&out, off), exp, "{off:#x}");
        }
        // Stock divergence SD-5141: Slot 2 (`TOTAL_GPU`, base `0x220`) disabled `pff` words at
        // slot-relative `+0x40/+0x44` (absolute `0x260`/`0x264`) stay zeroed, distinct from
        // integral control at `+0x20/+0x24` (`0x240`/`0x244`).
        assert_eq!(rd32(&out, 0x260), 0);
        assert_eq!(rd32(&out, 0x264), 0);
        // Mobile GPUs (`pGpu+0x970 != 0`) and valid `< 32` `policy_idxs[3]` slots absent from
        // `policy_mask` both skip `_nv053486rm` extPower binding, keeping `0xff` and raw limits.
        cp.copy_from(&tbl);
        cp.policy_idxs[3] = 7;
        for (src, mobile) in [(&tbl, true), (&cp, false)] {
            assert_eq!(call(src, mobile, &mut out), status::OK);
            for i in 0..4 {
                assert_eq!(rd32(&out, 0x215c + i * 8), 0xff);
                assert_eq!(
                    rd32(&out, 0x2160 + i * 8),
                    if i == 0 { 0x0001_5f90 } else { 0 }
                );
            }
            assert_eq!(rd32(&out, 0x217c), 0x7fff_ffff);
        }
        // Short 22-byte DOMGRP entry (`hsz = 7`, `policy_idxs[3] = 0xff`, class 2, `p1 = 0x0103`)
        // byte-swaps `p1` (`0x0301`) without reading past `esz = 22`, and keeps unbound `0xff`
        // extPower indices with zero limits.
        let mut short22 = std::vec![0u8; 7 + 22];
        copy(&mut short22[..7], &[0x20, 7, 22, 1, 0, 0, 0]);
        (short22[7], short22[8]) = (0x02, 0);
        put_u32(&mut short22, 7 + 14, 0x1000_0800);
        put_u32(&mut short22, 7 + 18, 0x0000_0103);
        let mut short_rom = mk(&short22);
        put_u32(&mut short_rom, 0x200 + 7 + 26, 0xdead_beef);
        short_rom[0x200 + 7 + 34] = 0xff;
        assert!(parse(&short_rom, &mut cp));
        assert_eq!(call(&cp, false, &mut out), status::OK);
        assert_eq!(rd32(&out, 0x84), 0);
        assert_eq!(rd32(&out, 0x88), 0);
        assert_eq!(rd32(&out, 0x8c), 0x0301);
        for i in 0..4 {
            assert_eq!(rd32(&out, 0x215c + i * 8), 0xff);
            assert_eq!(rd32(&out, 0x2160 + i * 8), 0);
        }
        assert_eq!(rd32(&out, 0x217c), 0x7fff_ffff);
        // Boundary `esz = 30` (`30 <= esz < 35`) with `hsz = 31` and unbound `policy_idxs[3] = 0xff`:
        // reads `p3` (`eo+26`) without reading `flags1` (`eo+34`), and keeps raw header limits.
        let mut mid30 = std::vec![0u8; 31 + 30];
        copy(
            &mut mid30[..15],
            &[0x20, 31, 30, 1, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff],
        );
        put_u32(&mut mid30, 15, 0x0000_abcd);
        (mid30[31], mid30[32]) = (0x02, 0);
        put_u32(&mut mid30, 31 + 26, 0x1234_5678);
        let mut mid_rom = mk(&mid30);
        mid_rom[0x200 + 31 + 34] = 0xff;
        assert!(parse(&mid_rom, &mut cp));
        assert_eq!(call(&cp, false, &mut out), status::OK);
        assert_eq!(rd32(&out, 0x84), 0x1234_5678);
        assert_eq!(rd32(&out, 0x88), 0);
        assert_eq!(rd32(&out, 0x215c), 0xff);
        assert_eq!(rd32(&out, 0x2160), 0x0000_abcd);
        assert_eq!(rd32(&out, 0x2164), 0xff);
        assert_eq!(rd32(&out, 0x2168), 0);
        for ok in [&[][..], &[0x10, 8, 22, 0]] {
            assert!(parse(&mk(ok), &mut cp) && cp == VbiosPwrPolicyTable::EMPTY);
        }
        let (mut bad_cls, mut bad_rel, mut oob) = (rom_m10.clone(), rom_m10, mk(&[0x20, 7, 22, 1]));
        (bad_cls[0x2c3], bad_rel[0x36f]) = (0x06, 0x02);
        put_u32(&mut oob, 0xac, PROM_BYTES - 8);
        let bad_h: &[&[u8]] = &[
            &[0x30, 37, 46, 0],
            &[0x20, 6, 22, 0],
            &[0x20, 7, 21, 1],
            &[0x20, 7, 22, 33],
            &[0x20, 7, 22, 1, 0, 0, 0],
            &[0x20, 9, 22, 0, 0, 0, 0, 3, 1],
            &[0x20, 9, 22, 0, 0, 0, 0, 4, 33],
        ];
        for rom in bad_h.iter().map(|t| mk(t)).chain([oob, bad_cls, bad_rel]) {
            cp.copy_from(&tbl);
            assert!(!parse(&rom, &mut cp) && cp == VbiosPwrPolicyTable::EMPTY);
        }
        cp.copy_from(&tbl);
        let read_fn = try_read_prom_vbios_pwr_policy_table_into;
        assert!(!read_fn(|_| None, false, &mut cp) && cp == VbiosPwrPolicyTable::EMPTY);
        let mut keep = std::vec![0x5au8; LEN_PMGR_PWR_POLICY_GET_INFO];
        assert_eq!(call(&cp, false, &mut keep), status::NOT_SUPPORTED);
        assert_eq!(
            call(&tbl, false, &mut keep[..16]),
            status::INVALID_PARAM_STRUCT
        );
        assert!(keep.iter().all(|&b| b == 0x5a));
    }
}
