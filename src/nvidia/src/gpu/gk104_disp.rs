//! Kepler GK104 GF119/GK104 DisplayPort AUX engine (`0x00e4c0`, stride `0x50`)
//! and EVO v2.1 (`0x9170`) head vblank IRQ & quiesce helpers.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Follows NVIDIA's published PMGR DP AUX hardware register layout
//! (`NVIDIA/open-gpu-doc` `manuals/turing/tu104/dev_pmgr.ref.txt`:
//! `NV_PMGR_DP_AUXCTL` `CMDLEN` `7:0`, `ADDRESS_ONLY` `8:8`, `CMD` `15:12`,
//! `TRANSACTREQ` `16:16`, `SEMA_REQUEST` `22:20`, `SEMA_GRANT` `26:24`,
//! `RESET` `31:31`) and MIT-licensed `nouveau` `subdev/i2c/auxg94.c`,
//! `subdev/i2c/padg94.c`, and `engine/disp/gf119.c` for GF119/GK104 base
//! offsets (`0x0000_e4c0`, stride `0x50`). Closed-driver REA against the
//! Kepler oracle (`470.256.02` `nv-kernel.o_binary`, since `580.178.04` has
//! no Kepler HAL) is pending before any runtime wiring. Reuses
//! [`super::bar0_poll::read32_checked`] for control/status register reads and
//! [`super::evo_pushbuf::irq_regs`] for shared EVO supervisor interrupt offsets.

use nv_rs_abi::NvStatus;

use crate::le;
use crate::rmapi::status::{BUSY_RETRY, INVALID_DATA, OBJECT_NOT_FOUND, TIMEOUT};

use super::bar0_poll::{poll_register, read32_checked, Wait, WaitError};
use super::display_kms::EvoVblankError;
use super::evo_pushbuf::{irq_regs, EVO_MAX_HEADS};
use super::registers::RegisterIo;

// ---------------------------------------------------------------------------
// 1. Kepler GF119/GK104 PMGR DisplayPort AUX registers (0x00e4c0 + port*0x50)
// ---------------------------------------------------------------------------

/// Number of GF119/GK104 PMGR DisplayPort AUX ports (`0..4`).
pub const GK104_AUX_PORTS: u8 = 4;

pub const NV_PMGR_DP_AUX_BASE_GK104: u32 = 0x0000_e4c0;
pub const NV_PMGR_DP_AUX_STRIDE_GK104: u32 = 0x50;
pub const GK104_AUX_DATA_OUT_0: u32 = 0x00;
pub const GK104_AUX_DATA_IN_0: u32 = 0x10;
pub const GK104_AUX_ADDR: u32 = 0x20;
pub const GK104_AUX_CTL: u32 = 0x24;
pub const GK104_AUX_STAT: u32 = 0x28;
pub const GK104_AUX_HYBRID_PADCTL: u32 = 0x40;
pub const GK104_AUX_HYBRID_SPARE: u32 = 0x4c;

pub const GK104_AUX_CTL_TRANSACTREQ: u32 = 1 << 16;
/// Zero-byte address-only AUX request bit (`NV_PMGR_DP_AUXCTL_ADDRESS_ONLY`,
/// bit `8:8` in NVIDIA `open-gpu-doc` `tu104/dev_pmgr.ref.txt`; identical
/// `0x0000_0100` encoding in `nouveau` `auxg94.c`; pending R470 `470.256.02`
/// closed-driver REA before runtime wiring).
pub const GK104_AUX_CTL_ADDRESS_ONLY: u32 = 1 << 8;
pub const GK104_AUX_CTL_RESET: u32 = 1 << 31;
pub const GK104_AUX_STAT_HPD_PLUGGED: u32 = 1 << 28;
/// Reply code in `AUX_STAT` bits `[19:16]`: zero is ACK (`auxg94.c`).
pub const GK104_AUX_STAT_REPLY_MASK: u32 = 0x000f_0000;
pub const GK104_AUX_STAT_REPLY_ACK: u32 = 0;
/// Received byte count in `AUX_STAT` bits `[4:0]` (`auxg94.c`).
pub const GK104_AUX_STAT_RECV_SIZE_MASK: u32 = 0x0000_001f;
/// Timeout (bit 8) and transfer errors (bits `[11:9]`).
pub const GK104_AUX_STAT_ERROR_MASK: u32 = 0x0000_0f00;
/// Delay before retrying a NACK/DEFER AUX reply (`auxg94.c`, 400 µs).
pub const GK104_AUX_DEFER_DELAY_US: u32 = 400;

const GK104_AUX_CTL_OWN_REQUEST: u32 = 0x0010_0000;
const GK104_AUX_CTL_OWN_REPLY: u32 = 0x0100_0000;
/// Full 3-bit `NV_PMGR_DP_AUXCTL_SEMA_REQUEST` (`22:20`) and `SEMA_GRANT` (`26:24`) fields.
const GK104_AUX_CTL_OWN_MASK: u32 = 0x0070_0000;
const GK104_AUX_CTL_OWN_REPLY_MASK: u32 = 0x0700_0000;
/// Bits that must be clear before requesting channel ownership (`g94_i2c_aux_init`).
/// Covers the whole ownership field, so a request bit held by another owner counts as busy.
const GK104_AUX_CTL_IDLE_MASK: u32 =
    GK104_AUX_CTL_OWN_MASK | GK104_AUX_CTL_OWN_REPLY_MASK | GK104_AUX_CTL_TRANSACTREQ;
/// `CTL` bits that describe one request: command, size, start.
const GK104_AUX_CTL_REQUEST_MASK: u32 = 0x0001_f1ff;
/// Hybrid pad mode field and its AUX value (`padg94.c`).
const GK104_AUX_PAD_MODE_MASK: u32 = 0x0000_c003;
const GK104_AUX_PAD_MODE_AUX: u32 = 0x0000_0002;

pub const DP_AUX_CMD_I2C_WRITE: u8 = 0x0;
pub const DP_AUX_CMD_I2C_READ: u8 = 0x1;
pub const DP_AUX_CMD_I2C_WRITE_MOT: u8 = 0x4;
pub const DP_AUX_CMD_I2C_READ_MOT: u8 = 0x5;
pub const DP_AUX_CMD_NATIVE_WRITE: u8 = 0x8;
pub const DP_AUX_CMD_NATIVE_READ: u8 = 0x9;

// ---------------------------------------------------------------------------
// 2. Kepler EVO v2.1 (0x9170) head vblank IRQ & core-channel control registers
// ---------------------------------------------------------------------------

/// Head interrupt status (`+ head * 0x800`, W1C).
pub const NV_PDISP_DSI_RM_INTR_HEAD_BASE: u32 = 0x0061_00bc;
/// Head vblank interrupt enable (`+ head * 0x800`).
pub const NV_PDISP_DSI_RM_INTR_EN0_HEAD_BASE: u32 = 0x0061_00c0;
pub const NV_PDISP_HEAD_STRIDE: u32 = 0x0800;
pub const PDISP_INTR_HEAD_VBLANK: u32 = 1 << 0;

/// EVO Core channel control (`0x610490`).
pub const NV_PDISP_CHNCTL_CORE: u32 = 0x0061_0490;

const CHNCTL_CORE_CONNECT: u32 = 0x0000_0010;
const CHNCTL_CORE_RUN: u32 = 0x0000_0003;
const CHNCTL_CORE_STATE: u32 = 0x001e_0000;

/// What [`quiesce_evo`] found enabled and turned off.
pub const EVO_QUIESCED_INTR: u32 = 1 << 0;
pub const EVO_QUIESCED_VBLANK: u32 = 1 << 1;
pub const EVO_QUIESCED_CORE: u32 = 1 << 2;

// ---------------------------------------------------------------------------
// 3. Kepler GF119/GK104 DisplayPort AUX operations
// ---------------------------------------------------------------------------

#[inline]
const fn aux_base(port: u8) -> u32 {
    NV_PMGR_DP_AUX_BASE_GK104 + (port as u32) * NV_PMGR_DP_AUX_STRIDE_GK104
}

#[inline]
fn aux_base_checked(port: u8) -> Result<u32, NvStatus> {
    if port >= GK104_AUX_PORTS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(aux_base(port))
}

#[inline]
const fn aux_cmd_matches_direction(cmd: u8, is_write: bool) -> bool {
    match cmd {
        DP_AUX_CMD_I2C_WRITE | DP_AUX_CMD_I2C_WRITE_MOT | DP_AUX_CMD_NATIVE_WRITE => is_write,
        DP_AUX_CMD_I2C_READ | DP_AUX_CMD_I2C_READ_MOT | DP_AUX_CMD_NATIVE_READ => !is_write,
        _ => false,
    }
}

/// Powers up the GF119/GK104 hybrid pad in DisplayPort AUX mode (`SPARE bit 0 = 0`,
/// `PADCTL bit 0 = 0 (AUX), bit 1 = 1 (AUX_INPUT_RCV)`).
pub fn aux_powerup(io: &mut impl RegisterIo, port: u8) -> Result<(), NvStatus> {
    let b = aux_base_checked(port)?;
    let spare = read32_checked(io, b + GK104_AUX_HYBRID_SPARE)?;
    io.write32(b + GK104_AUX_HYBRID_SPARE, spare & !1)?;
    let pad = read32_checked(io, b + GK104_AUX_HYBRID_PADCTL)?;
    io.write32(
        b + GK104_AUX_HYBRID_PADCTL,
        (pad & !GK104_AUX_PAD_MODE_MASK) | GK104_AUX_PAD_MODE_AUX,
    )
}

/// Returns `true` if the DisplayPort sink on `port` (`0..4`) asserts HPD (`AUX_STAT bit 28`).
pub fn aux_hpd_plugged(io: &mut impl RegisterIo, port: u8) -> Result<bool, NvStatus> {
    let b = aux_base_checked(port)?;
    let stat = read32_checked(io, b + GK104_AUX_STAT)?;
    Ok((stat & GK104_AUX_STAT_HPD_PLUGGED) != 0)
}

/// Bounded retries when reading `AUX_CTL` during ownership cleanup.
const GK104_AUX_RELEASE_READ_RETRIES: usize = 3;

/// Releases AUX channel ownership request and transaction-start bits.
///
/// Retries transient failed control-register reads up to
/// `GK104_AUX_RELEASE_READ_RETRIES` times so a single hiccup does not leave
/// `OWN_REQUEST` asserted and block subsequent transfers.
fn aux_release(io: &mut impl RegisterIo, b: u32) -> Result<(), NvStatus> {
    let mut last_err = BUSY_RETRY;
    for _ in 0..=GK104_AUX_RELEASE_READ_RETRIES {
        match read32_checked(io, b + GK104_AUX_CTL) {
            Ok(ctl) => {
                return io.write32(
                    b + GK104_AUX_CTL,
                    ctl & !(GK104_AUX_CTL_OWN_MASK | GK104_AUX_CTL_TRANSACTREQ),
                );
            }
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

/// Takes the AUX channel from hardware/firmware (`nouveau` `g94_i2c_aux_init`).
///
/// Waits for `TRANSACTREQ` and the 3-bit ownership request/grant fields (`0x0771_0000`)
/// to clear before writing `OWN_REQUEST`, and releases `OWN_REQUEST` on any poll error
/// or timeout so the channel is never left claimed on failure.
fn aux_acquire(io: &mut impl RegisterIo, b: u32) -> Result<(), NvStatus> {
    let ctl = Wait {
        tries: 4096,
        step_us: 0,
    }
    .until(
        io,
        |io| Ok(read32_checked(io, b + GK104_AUX_CTL)?),
        |_, _| {},
        |cur| (cur & GK104_AUX_CTL_IDLE_MASK) == 0,
    )
    .map_err(|err| match err {
        WaitError::Status(status) => status,
        WaitError::TimeOver(_) => BUSY_RETRY,
        WaitError::ReadFailed(_) | WaitError::GpuGone => crate::rmapi::status::INVALID_STATE,
    })?;
    io.write32(
        b + GK104_AUX_CTL,
        (ctl & !GK104_AUX_CTL_OWN_MASK) | GK104_AUX_CTL_OWN_REQUEST,
    )?;
    poll_register(
        io,
        b + GK104_AUX_CTL,
        4096,
        0,
        |_| {},
        |cur| (cur & GK104_AUX_CTL_OWN_REPLY_MASK) == GK104_AUX_CTL_OWN_REPLY,
    )
    .map(|_| ())
    .inspect_err(|_| {
        let _ = aux_release(io, b);
    })
}

/// Validates one AUX request and returns its transfer length.
///
/// Exactly one of `write_data` or `read_out` must be non-empty, each at most 16 bytes,
/// the address must fit in 20 bits, and `cmd` must match the direction.
fn aux_request_len(
    cmd: u8,
    addr: u32,
    write_data: &[u8],
    read_out: &[u8],
) -> Result<usize, NvStatus> {
    let both_empty = write_data.is_empty() && read_out.is_empty();
    let both_non_empty = !write_data.is_empty() && !read_out.is_empty();
    let is_write = !write_data.is_empty();
    if addr >= (1 << 20)
        || write_data.len() > 16
        || read_out.len() > 16
        || both_empty
        || both_non_empty
        || !aux_cmd_matches_direction(cmd, is_write)
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    Ok(if is_write {
        write_data.len()
    } else {
        read_out.len()
    })
}

/// Executes a single 1..=16-byte Kepler DP AUX transaction (native or I2C-over-AUX).
///
/// Exactly one of `write_data` or `read_out` must be non-empty. Always attempts to
/// release AUX ownership after acquisition, preserving any earlier request error.
pub fn aux_xfer(
    io: &mut impl RegisterIo,
    port: u8,
    cmd: u8,
    addr: u32,
    write_data: &[u8],
    read_out: &mut [u8],
) -> Result<u32, NvStatus> {
    let b = aux_base_checked(port)?;
    let len = aux_request_len(cmd, addr, write_data, read_out)?;
    aux_transact(io, b, cmd, addr, len, write_data, read_out)
}

/// Acquires the channel, runs one request, then releases it. A request error wins
/// over a release error; a release error is returned only when the request succeeded.
fn aux_transact(
    io: &mut impl RegisterIo,
    b: u32,
    cmd: u8,
    addr: u32,
    len: usize,
    write_data: &[u8],
    read_out: &mut [u8],
) -> Result<u32, NvStatus> {
    aux_transact_tracked(io, b, cmd, addr, len, write_data, read_out).0
}

/// Like [`aux_transact`], also returning whether `TRANSACTREQ` was actually written
/// (so callers know whether an I2C-over-AUX MOT transaction may have reached the bus).
fn aux_transact_tracked(
    io: &mut impl RegisterIo,
    b: u32,
    cmd: u8,
    addr: u32,
    len: usize,
    write_data: &[u8],
    read_out: &mut [u8],
) -> (Result<u32, NvStatus>, bool) {
    if let Err(err) = aux_acquire(io, b) {
        return (Err(err), false);
    }
    let mut submitted = false;
    let res = aux_request(io, b, cmd, addr, len, write_data, read_out, &mut submitted);
    let rel = aux_release(io, b);
    let out = match res {
        Ok(stat) => match rel {
            Ok(()) => Ok(stat),
            Err(err) => Err(err),
        },
        Err(err) => Err(err),
    };
    (out, submitted)
}

#[allow(clippy::too_many_arguments)]
fn aux_request(
    io: &mut impl RegisterIo,
    b: u32,
    cmd: u8,
    addr: u32,
    len: usize,
    write_data: &[u8],
    read_out: &mut [u8],
    submitted: &mut bool,
) -> Result<u32, NvStatus> {
    if !write_data.is_empty() {
        let mut idx = 0usize;
        while idx < write_data.len() {
            io.write32(
                b + GK104_AUX_DATA_OUT_0 + (idx as u32),
                le::u32(write_data, idx),
            )?;
            idx += 4;
        }
    }

    io.write32(b + GK104_AUX_ADDR, addr)?;
    let owned = read32_checked(io, b + GK104_AUX_CTL)? & !GK104_AUX_CTL_REQUEST_MASK;
    let len_bits = if len == 0 {
        GK104_AUX_CTL_ADDRESS_ONLY
    } else {
        ((len as u32) - 1) & 0xf
    };
    let ctrl = owned | ((u32::from(cmd) & 0xf) << 12) | len_bits;
    io.write32(b + GK104_AUX_CTL, ctrl | GK104_AUX_CTL_RESET)?;
    io.write32(b + GK104_AUX_CTL, ctrl)?;
    *submitted = true;
    io.write32(b + GK104_AUX_CTL, ctrl | GK104_AUX_CTL_TRANSACTREQ)?;

    poll_register(
        io,
        b + GK104_AUX_CTL,
        4096,
        0,
        |_| {},
        |c| (c & GK104_AUX_CTL_TRANSACTREQ) == 0,
    )?;

    let stat = read32_checked(io, b + GK104_AUX_STAT)?;
    if (stat & GK104_AUX_STAT_ERROR_MASK) != 0 {
        return Err(TIMEOUT);
    }

    if !read_out.is_empty() && (stat & GK104_AUX_STAT_REPLY_MASK) == GK104_AUX_STAT_REPLY_ACK {
        let recv = (stat & GK104_AUX_STAT_RECV_SIZE_MASK) as usize;
        if recv > read_out.len() {
            return Err(INVALID_DATA);
        }
        let mut idx = 0usize;
        while idx < recv {
            // Payload words are raw monitor EDID/DPCD bytes and may legitimately
            // match `0xffff_ffff` or `0xbad?_????`, so do not PRI-filter `DATA_IN`.
            let w = io.read32(b + GK104_AUX_DATA_IN_0 + (idx as u32))?;
            let bytes = [w as u8, (w >> 8) as u8, (w >> 16) as u8, (w >> 24) as u8];
            le::idx::copy(&mut read_out[idx..recv], &bytes);
            idx += 4;
        }
    }

    Ok(stat)
}

/// Repeats an AUX transaction up to `attempts` times on non-ACK replies (NACK/DEFER),
/// sleeping [`GK104_AUX_DEFER_DELAY_US`] (400 µs) between retries, while propagating
/// hard transport/PRI/timeout errors immediately. Returns `(result, submitted)`.
/// `retry` is `(attempts, delay_us)`.
fn aux_xfer_ack_retry_tracked(
    io: &mut impl RegisterIo,
    port: u8,
    cmd: u8,
    addr: u32,
    write_data: &[u8],
    read_out: &mut [u8],
    retry: (usize, &mut impl FnMut(u32)),
) -> (Result<u32, NvStatus>, bool) {
    let b = match aux_base_checked(port) {
        Ok(b) => b,
        Err(err) => return (Err(err), false),
    };
    let len = match aux_request_len(cmd, addr, write_data, read_out) {
        Ok(len) => len,
        Err(err) => return (Err(err), false),
    };
    let (attempts, delay_us) = retry;
    let mut ever_submitted = false;
    for attempt in 0..attempts {
        let (res, submitted) = aux_transact_tracked(io, b, cmd, addr, len, write_data, read_out);
        ever_submitted |= submitted;
        match res {
            Ok(stat) if (stat & GK104_AUX_STAT_REPLY_MASK) == GK104_AUX_STAT_REPLY_ACK => {
                return (Ok(stat), ever_submitted);
            }
            Ok(_) => {
                if attempt + 1 < attempts {
                    delay_us(GK104_AUX_DEFER_DELAY_US);
                }
            }
            Err(err) => return (Err(err), ever_submitted),
        }
    }
    (Err(INVALID_DATA), ever_submitted)
}

fn aux_xfer_ack_retry(
    io: &mut impl RegisterIo,
    port: u8,
    cmd: u8,
    addr: u32,
    write_data: &[u8],
    read_out: &mut [u8],
    retry: (usize, &mut impl FnMut(u32)),
) -> Result<u32, NvStatus> {
    aux_xfer_ack_retry_tracked(io, port, cmd, addr, write_data, read_out, retry).0
}

/// Reads up to `out.len()` (`1..=16`) bytes of DPCD register space on Kepler AUX `port`,
/// returning the actual byte count reported in `AUX_STAT & 0x1f`.
pub fn aux_dpcd_read(
    io: &mut impl RegisterIo,
    port: u8,
    dpcd_addr: u32,
    out: &mut [u8],
    mut delay_us: impl FnMut(u32),
) -> Result<usize, NvStatus> {
    let stat = aux_xfer_ack_retry(
        io,
        port,
        DP_AUX_CMD_NATIVE_READ,
        dpcd_addr,
        &[],
        out,
        (8, &mut delay_us),
    )?;
    Ok((stat & GK104_AUX_STAT_RECV_SIZE_MASK) as usize)
}

/// Writes `1..=16` bytes of DPCD register space on Kepler AUX `port`.
pub fn aux_dpcd_write(
    io: &mut impl RegisterIo,
    port: u8,
    dpcd_addr: u32,
    data: &[u8],
    mut delay_us: impl FnMut(u32),
) -> Result<usize, NvStatus> {
    let _ = aux_xfer_ack_retry(
        io,
        port,
        DP_AUX_CMD_NATIVE_WRITE,
        dpcd_addr,
        data,
        &mut [],
        (8, &mut delay_us),
    )?;
    Ok(data.len())
}

/// Sends a zero-byte address-only I2C-over-AUX STOP (`DP_AUX_CMD_I2C_READ` with
/// MOT cleared and `GK104_AUX_CTL_ADDRESS_ONLY` set, matching VESA DP 1.2+
/// I2C-over-AUX STOP, `NV_PMGR_DP_AUXCTL_ADDRESS_ONLY` bit `8:8`, and `nouveau`
/// `auxg94.c`) to terminate an open MOT transaction.
///
/// Retries up to 16 times on non-ACK replies (e.g. `AUX_DEFER`), sleeping
/// [`GK104_AUX_DEFER_DELAY_US`] between attempts, and succeeds only once the
/// sink ACKs the STOP. The channel is acquired first; if another owner holds
/// it, `aux_acquire` returns `BUSY_RETRY` without writing.
fn aux_i2c_stop(
    io: &mut impl RegisterIo,
    port: u8,
    addr: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<u32, NvStatus> {
    const STOP_ATTEMPTS: usize = 16;
    let b = aux_base_checked(port)?;
    for attempt in 0..STOP_ATTEMPTS {
        let stat = aux_transact(io, b, DP_AUX_CMD_I2C_READ, addr, 0, &[], &mut [])?;
        if (stat & GK104_AUX_STAT_REPLY_MASK) == GK104_AUX_STAT_REPLY_ACK {
            return Ok(stat);
        }
        if attempt + 1 < STOP_ATTEMPTS {
            delay_us(GK104_AUX_DEFER_DELAY_US);
        }
    }
    Err(INVALID_DATA)
}

fn read_edid_block_body(
    io: &mut impl RegisterIo,
    port: u8,
    block: &mut [u8; 128],
    delay_us: &mut impl FnMut(u32),
) -> Result<(), NvStatus> {
    const MAX_ZERO_READS: usize = 16;
    let mut off = 0usize;
    let mut zero_reads = 0usize;
    // Keep MOT=1 across the entire data loop so a short ACK on the final chunk
    // cannot prematurely STOP the I2C transaction and lose the EEPROM offset.
    while off < 128 {
        let want = (128 - off).min(16);
        let stat = aux_xfer_ack_retry(
            io,
            port,
            DP_AUX_CMD_I2C_READ_MOT,
            0x50,
            &[],
            &mut block[off..off + want],
            (16, &mut *delay_us),
        )?;
        let got = (stat & GK104_AUX_STAT_RECV_SIZE_MASK) as usize;
        if got == 0 {
            zero_reads += 1;
            if zero_reads >= MAX_ZERO_READS {
                return Err(INVALID_DATA);
            }
            delay_us(GK104_AUX_DEFER_DELAY_US);
        } else {
            zero_reads = 0;
            off += got;
        }
    }
    Ok(())
}

enum EdidBlockOutcome {
    /// Block read and (if a MOT transaction was submitted) STOP succeeded.
    Ok,
    /// Block read failed with `INVALID_DATA`, and STOP succeeded (or no MOT
    /// was submitted), so an optional extension may safely fall back.
    RecoverableDataError,
    /// Hard transport/PRI error, or STOP cleanup failed (preserving the
    /// original read error when both read and STOP fail).
    Fatal(NvStatus),
}

fn read_edid_block(
    io: &mut impl RegisterIo,
    port: u8,
    start_offset: u8,
    block: &mut [u8; 128],
    delay_us: &mut impl FnMut(u32),
) -> EdidBlockOutcome {
    let (opened, submitted) = aux_xfer_ack_retry_tracked(
        io,
        port,
        DP_AUX_CMD_I2C_WRITE_MOT,
        0x50,
        &[start_offset],
        &mut [],
        (16, &mut *delay_us),
    );
    let res = opened.and_then(|_| read_edid_block_body(io, port, block, delay_us));
    let stop = if submitted {
        // Always terminate an open MOT transaction with an address-only I2C STOP.
        aux_i2c_stop(io, port, 0x50, delay_us).map(|_| ())
    } else {
        Ok(())
    };
    match (res, stop) {
        (Ok(()), Ok(())) => EdidBlockOutcome::Ok,
        (Ok(()), Err(stop_err)) => EdidBlockOutcome::Fatal(stop_err),
        (Err(INVALID_DATA), Ok(())) => EdidBlockOutcome::RecoverableDataError,
        (Err(read_err), _) => EdidBlockOutcome::Fatal(read_err),
    }
}

/// Reads a 128-byte (or 256-byte with 1 valid VESA EDID extension) EDID over
/// I2C-over-AUX (`0x50`).
///
/// Validates the 8-byte EDID 1.4 header (`00 ff ff ff ff ff ff 00`) and 8-bit checksum
/// before copying into `out`. When an optional extension block is advertised
/// (`base[126] >= 1`), validates both its extension tag and checksum; if the
/// extension is unreadable (`INVALID_DATA`) with clean STOP cleanup or has an
/// invalid tag/checksum, falls back to a self-consistent 128-byte base EDID with
/// `out[126] = 0` and an updated `out[127]` checksum (and clamps `out[126] = 1`
/// with updated checksum when returning 256 bytes for a display that advertised
/// more than one extension). Hard transport/PRI errors and failed STOP cleanup
/// propagate and leave `out` untouched.
pub fn aux_read_edid(
    io: &mut impl RegisterIo,
    port: u8,
    out: &mut [u8; 256],
    mut delay_us: impl FnMut(u32),
) -> Result<usize, NvStatus> {
    aux_powerup(io, port)?;
    if !aux_hpd_plugged(io, port)? {
        return Err(OBJECT_NOT_FOUND);
    }

    let mut base = [0u8; 128];
    match read_edid_block(io, port, 0, &mut base, &mut delay_us) {
        EdidBlockOutcome::Ok => {}
        EdidBlockOutcome::RecoverableDataError => return Err(INVALID_DATA),
        EdidBlockOutcome::Fatal(err) => return Err(err),
    }

    const EDID_HDR: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if !le::idx::eq(&base[0..8], &EDID_HDR) || edid_checksum(&base) != 0 {
        return Err(INVALID_DATA);
    }

    // Read optional first extension block (bytes 128..256) if advertised.
    if base[126] >= 1 {
        let mut ext = [0u8; 128];
        match read_edid_block(io, port, 128, &mut ext, &mut delay_us) {
            EdidBlockOutcome::Ok if is_valid_edid_ext_tag(ext[0]) && edid_checksum(&ext) == 0 => {
                set_edid_ext_count(&mut base, 1);
                le::idx::copy(&mut out[0..128], &base);
                le::idx::copy(&mut out[128..256], &ext);
                return Ok(256);
            }
            EdidBlockOutcome::Ok | EdidBlockOutcome::RecoverableDataError => {
                set_edid_ext_count(&mut base, 0);
            }
            EdidBlockOutcome::Fatal(err) => return Err(err),
        }
    }

    le::idx::copy(&mut out[0..128], &base);
    Ok(128)
}

/// Known VESA EDID 1.4 extension block tags (rejects `0x00` all-zero blocks).
const fn is_valid_edid_ext_tag(tag: u8) -> bool {
    matches!(tag, 0x02 | 0x10 | 0x40 | 0x50 | 0x60 | 0x70 | 0xf0 | 0xff)
}

/// Updates the advertised extension count in `base[126]` while preserving the
/// 8-bit base-block checksum in `base[127]`.
fn set_edid_ext_count(base: &mut [u8; 128], count: u8) {
    let old = base[126];
    if old != count {
        base[126] = count;
        base[127] = base[127].wrapping_add(old.wrapping_sub(count));
    }
}

const fn edid_checksum(block: &[u8]) -> u8 {
    let mut sum = 0u8;
    let mut i = 0usize;
    while i < block.len() {
        sum = sum.wrapping_add(block[i]);
        i += 1;
    }
    sum
}

// ---------------------------------------------------------------------------
// 4. Kepler EVO head vblank IRQ & engine quiesce helpers
// ---------------------------------------------------------------------------

/// Reads all 4 EVO head vblank interrupt status registers (`0x6100bc + head * 0x800`)
/// first, then acknowledges pending heads W1C. Reading all heads before writing ensures
/// a PRI fault on a later head never discards an already-cleared vblank; if a read or
/// W1C write fails, returns [`EvoVblankError`] carrying both the failing status and any
/// heads already W1C-acknowledged (matching [`super::display_kms::service_evo_vblank_irqs`]).
pub fn service_evo_vblank_irqs(io: &mut impl RegisterIo) -> Result<u8, EvoVblankError> {
    let mut pending = 0u8;
    for h in 0..EVO_MAX_HEADS {
        let reg = NV_PDISP_DSI_RM_INTR_HEAD_BASE + h * NV_PDISP_HEAD_STRIDE;
        let stat = read32_checked(io, reg).map_err(|status| EvoVblankError {
            acknowledged_heads: 0,
            status,
        })?;
        if (stat & PDISP_INTR_HEAD_VBLANK) != 0 {
            pending |= 1u8 << h;
        }
    }
    let mut acked = 0u8;
    for h in 0..EVO_MAX_HEADS {
        if (pending & (1u8 << h)) != 0 {
            let reg = NV_PDISP_DSI_RM_INTR_HEAD_BASE + h * NV_PDISP_HEAD_STRIDE;
            if let Err(status) = io.write32(reg, PDISP_INTR_HEAD_VBLANK) {
                return Err(EvoVblankError {
                    acknowledged_heads: acked,
                    status,
                });
            }
            acked |= 1u8 << h;
        }
    }
    Ok(acked)
}

/// Arms or disarms EVO head vblank interrupt generation on `head` (`0..4`).
pub fn set_evo_head_vblank_irq(
    io: &mut impl RegisterIo,
    head: u8,
    enable: bool,
) -> Result<(), NvStatus> {
    if u32::from(head) >= EVO_MAX_HEADS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let reg = NV_PDISP_DSI_RM_INTR_EN0_HEAD_BASE + u32::from(head) * NV_PDISP_HEAD_STRIDE;
    let cur = read32_checked(io, reg)?;
    let next = if enable {
        cur | PDISP_INTR_HEAD_VBLANK
    } else {
        cur & !PDISP_INTR_HEAD_VBLANK
    };
    io.write32(reg, next)
}

/// Stops the display engine from interrupting and fetching methods before the
/// driver lets go of the card (`nouveau` `gf119_disp_fini` and `gf119_disp_core_fini`,
/// MIT). Writes only where something is enabled.
///
/// This does not detach a lit head; that requires a core-channel update and
/// supervisor handling. Returns `EVO_QUIESCED_*` bits.
pub fn quiesce_evo(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let mut found = 0;
    if read32_checked(io, irq_regs::NV_PDISP_DSI_RM_INTR_EN0_SV)? != 0 {
        io.write32(irq_regs::NV_PDISP_DSI_RM_INTR_EN0_SV, 0)?;
        found |= EVO_QUIESCED_INTR;
    }
    for head in 0..EVO_MAX_HEADS {
        let reg = NV_PDISP_DSI_RM_INTR_EN0_HEAD_BASE + head * NV_PDISP_HEAD_STRIDE;
        let enable = read32_checked(io, reg)?;
        if (enable & PDISP_INTR_HEAD_VBLANK) != 0 {
            io.write32(reg, enable & !PDISP_INTR_HEAD_VBLANK)?;
            found |= EVO_QUIESCED_VBLANK;
        }
    }
    let pending = read32_checked(io, irq_regs::NV_PDISP_DSI_RM_INTR_SV)? & irq_regs::SV_INTR_ALL;
    if pending != 0 {
        io.write32(irq_regs::NV_PDISP_DSI_RM_INTR_SV, pending)?;
    }

    let ctl = read32_checked(io, NV_PDISP_CHNCTL_CORE)?;
    let active = (ctl & (CHNCTL_CORE_CONNECT | CHNCTL_CORE_RUN)) != 0;
    if active {
        io.write32(NV_PDISP_CHNCTL_CORE, ctl & !CHNCTL_CORE_CONNECT)?;
        io.write32(
            NV_PDISP_CHNCTL_CORE,
            ctl & !(CHNCTL_CORE_CONNECT | CHNCTL_CORE_RUN),
        )?;
    }
    if active || (ctl & CHNCTL_CORE_STATE) != 0 {
        poll_register(
            io,
            NV_PDISP_CHNCTL_CORE,
            200_000,
            0,
            |_| {},
            |v| (v & CHNCTL_CORE_STATE) == 0,
        )?;
        found |= EVO_QUIESCED_CORE;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmapi::status::INVALID_STATE;

    /// Display registers that log every write.
    struct MockPdisp {
        intr: u32,
        head_stat: [u32; 4],
        vblank_en: [u32; 4],
        pending: u32,
        ctl: u32,
        stuck: bool,
        fail_write_at: Option<u32>,
        writes: [(u32, u32); 12],
        count: usize,
    }

    impl MockPdisp {
        fn new(intr: u32, vblank1: u32, pending: u32, ctl: u32) -> Self {
            Self {
                intr,
                head_stat: [0; 4],
                vblank_en: [0, vblank1, 0, 0],
                pending,
                ctl,
                stuck: false,
                fail_write_at: None,
                writes: [(0, 0); 12],
                count: 0,
            }
        }
    }

    impl RegisterIo for MockPdisp {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                irq_regs::NV_PDISP_DSI_RM_INTR_EN0_SV => self.intr,
                irq_regs::NV_PDISP_DSI_RM_INTR_SV => self.pending,
                NV_PDISP_CHNCTL_CORE => self.ctl,
                0x0061_00bc => self.head_stat[0],
                0x0061_08bc => self.head_stat[1],
                0x0061_10bc => self.head_stat[2],
                0x0061_18bc => self.head_stat[3],
                0x0061_00c0 => self.vblank_en[0],
                0x0061_08c0 => self.vblank_en[1],
                0x0061_10c0 => self.vblank_en[2],
                0x0061_18c0 => self.vblank_en[3],
                _ => 0,
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_write_at == Some(offset) {
                return Err(NvStatus(0x59));
            }
            self.writes[self.count] = (offset, value);
            self.count += 1;
            if offset == NV_PDISP_CHNCTL_CORE {
                self.ctl = if self.stuck {
                    value
                } else {
                    value & !CHNCTL_CORE_STATE
                };
            }
            for (h, stat) in self.head_stat.iter_mut().enumerate() {
                if offset == NV_PDISP_DSI_RM_INTR_HEAD_BASE + (h as u32) * NV_PDISP_HEAD_STRIDE {
                    *stat &= !value;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn quiesce_writes_nothing_on_an_idle_engine() {
        let mut io = MockPdisp::new(0, 0, 0, 0x4000_0000);
        assert_eq!(quiesce_evo(&mut io), Ok(0));
        assert_eq!(io.count, 0);
    }

    #[test]
    fn quiesce_stops_interrupts_then_the_core_channel() {
        // The core channel control value recorded on a K4200 under stock R470.
        let mut io = MockPdisp::new(0x307, 1, 2, 0x490a_009b);
        assert_eq!(
            quiesce_evo(&mut io),
            Ok(EVO_QUIESCED_INTR | EVO_QUIESCED_VBLANK | EVO_QUIESCED_CORE)
        );
        let expected = [
            (irq_regs::NV_PDISP_DSI_RM_INTR_EN0_SV, 0),
            (0x0061_08c0, 0),
            (irq_regs::NV_PDISP_DSI_RM_INTR_SV, 2),
            (NV_PDISP_CHNCTL_CORE, 0x490a_008b),
            (NV_PDISP_CHNCTL_CORE, 0x490a_0088),
        ];
        assert_eq!(io.count, expected.len());
        for (i, write) in expected.iter().enumerate() {
            assert_eq!(io.writes[i], *write, "write {i}");
        }
    }

    #[test]
    fn quiesce_reports_a_stuck_channel_and_an_unpowered_engine() {
        let mut io = MockPdisp::new(0, 0, 0, 0x000a_0013);
        io.stuck = true;
        assert_eq!(quiesce_evo(&mut io), Err(TIMEOUT));
        let writes_after_first = io.count;
        // Retrying while CONNECT/RUN are clear but STATE is still busy must still
        // time out rather than reporting Ok(0), without repeating the control writes.
        assert_eq!(io.ctl, 0x000a_0000);
        assert_eq!(quiesce_evo(&mut io), Err(TIMEOUT));
        assert_eq!(io.count, writes_after_first);

        for bad in [0xbadf_1000, u32::MAX] {
            let mut io = MockPdisp::new(bad, 0, 0, 0);
            assert_eq!(quiesce_evo(&mut io), Err(INVALID_STATE));
            assert_eq!(io.count, 0);
        }
    }

    #[test]
    fn vblank_irq_service_and_arm_validate_head_and_pri_faults() {
        let mut io = MockPdisp::new(0, 0, 0, 0);
        io.head_stat[0] = PDISP_INTR_HEAD_VBLANK;
        io.head_stat[2] = PDISP_INTR_HEAD_VBLANK;
        assert_eq!(service_evo_vblank_irqs(&mut io), Ok(0b0101));
        assert_eq!(&io.writes[..io.count], [(0x0061_00bc, 1), (0x0061_10bc, 1)]);

        // PRI fault on head 1 read must not acknowledge head 0 before failing.
        let mut io = MockPdisp::new(0, 0, 0, 0);
        io.head_stat[0] = PDISP_INTR_HEAD_VBLANK;
        io.head_stat[1] = 0xbadf_1100;
        assert_eq!(
            service_evo_vblank_irqs(&mut io),
            Err(EvoVblankError {
                acknowledged_heads: 0,
                status: INVALID_STATE,
            })
        );
        assert_eq!(io.count, 0);

        // Write fault on head 2 after head 0 was already W1C-cleared reports both the
        // error and head 0's acknowledged mask; retrying after clearing the fault sees
        // only head 2 still asserted and clears it.
        let mut io = MockPdisp::new(0, 0, 0, 0);
        io.head_stat[0] = PDISP_INTR_HEAD_VBLANK;
        io.head_stat[2] = PDISP_INTR_HEAD_VBLANK;
        io.fail_write_at = Some(0x0061_10bc);
        assert_eq!(
            service_evo_vblank_irqs(&mut io),
            Err(EvoVblankError {
                acknowledged_heads: 0b0001,
                status: NvStatus(0x59),
            })
        );
        assert_eq!(&io.writes[..io.count], [(0x0061_00bc, 1)]);
        assert_eq!(io.head_stat[0], 0);
        assert_eq!(io.head_stat[2], PDISP_INTR_HEAD_VBLANK);
        io.fail_write_at = None;
        assert_eq!(service_evo_vblank_irqs(&mut io), Ok(0b0100));
        assert_eq!(io.head_stat[2], 0);

        let mut io = MockPdisp::new(0, 0, 0, 0);
        assert_eq!(
            set_evo_head_vblank_irq(&mut io, 4, true),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        set_evo_head_vblank_irq(&mut io, 1, true).unwrap();
        assert_eq!(&io.writes[..io.count], [(0x0061_08c0, 1)]);

        let mut io = MockPdisp::new(0, 0xbadf_1100, 0, 0);
        assert_eq!(
            set_evo_head_vblank_irq(&mut io, 1, false),
            Err(INVALID_STATE)
        );
        assert_eq!(io.count, 0);
    }

    struct MockGk104Aux {
        edid: [u8; 256],
        edid_off: usize,
        i2c_open: bool,
        dpcd_addr: u32,
        last_cmd: u8,
        last_address_only: bool,
        data_in: [u32; 4],
        padctl: u32,
        spare: u32,
        ctl_read: u32,
        ctl_reads: usize,
        fail_ctl_read_at: Option<usize>,
        /// Number of consecutive `AUX_CTL` reads to fail starting at `fail_ctl_read_at`.
        fail_ctl_read_len: usize,
        /// Optional distinct status for reads after `fail_ctl_read_at` (to distinguish
        /// transfer errors from cleanup errors).
        fail_ctl_read_follow_status: Option<NvStatus>,
        /// Number of `AUX_CTL` reads after `OWN_REQUEST` before `OWN_REPLY` appears.
        grant_delay_reads: usize,
        grant_pending: usize,
        /// When true, `OWN_REPLY` is never granted after `OWN_REQUEST`.
        withhold_grant: bool,
        last_ctl_write: u32,
        ctl_writes: usize,
        stat: u32,
        last_recv: u32,
        short_read_len: Option<usize>,
        recv_override: Option<u32>,
        ext_started: bool,
        ext_stat_override: Option<u32>,
        hpd: bool,
        stat_override: Option<u32>,
        /// Number of address-only I2C STOP requests to answer with `AUX_DEFER` (`0x0002_0000`).
        stop_defer_remaining: usize,
        ext_stop_defer_remaining: usize,
        stop_deferred: bool,
        stop_attempts: usize,
        ctl_attempts: usize,
    }

    impl MockGk104Aux {
        fn new(edid: [u8; 256]) -> Self {
            Self {
                edid,
                edid_off: 0,
                i2c_open: false,
                dpcd_addr: 0,
                last_cmd: 0,
                last_address_only: false,
                data_in: [0; 4],
                padctl: 0x2462,
                spare: 1,
                ctl_read: 0,
                ctl_reads: 0,
                fail_ctl_read_at: None,
                fail_ctl_read_len: 1,
                fail_ctl_read_follow_status: None,
                grant_delay_reads: 0,
                grant_pending: 0,
                withhold_grant: false,
                last_ctl_write: 0,
                ctl_writes: 0,
                stat: GK104_AUX_STAT_REPLY_ACK,
                last_recv: 0,
                short_read_len: None,
                recv_override: None,
                ext_started: false,
                ext_stat_override: None,
                hpd: true,
                stat_override: None,
                stop_defer_remaining: 0,
                ext_stop_defer_remaining: 0,
                stop_deferred: false,
                stop_attempts: 0,
                ctl_attempts: 0,
            }
        }
    }

    impl RegisterIo for MockGk104Aux {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let b = aux_base(1);
            match offset {
                x if x == b + GK104_AUX_HYBRID_PADCTL => Ok(self.padctl),
                x if x == b + GK104_AUX_HYBRID_SPARE => Ok(self.spare),
                x if x == b + GK104_AUX_CTL => {
                    self.ctl_reads += 1;
                    if let Some(start) = self.fail_ctl_read_at {
                        if (start..start.saturating_add(self.fail_ctl_read_len))
                            .contains(&self.ctl_reads)
                        {
                            if self.ctl_reads > start {
                                if let Some(err) = self.fail_ctl_read_follow_status {
                                    return Err(err);
                                }
                            }
                            return Err(NvStatus(0x59));
                        }
                    }
                    if self.grant_pending > 0 {
                        self.grant_pending -= 1;
                        if self.grant_pending == 0 {
                            self.ctl_read = GK104_AUX_CTL_OWN_REQUEST | GK104_AUX_CTL_OWN_REPLY;
                        }
                    }
                    Ok(self.ctl_read)
                }
                x if x == b + GK104_AUX_STAT => {
                    if let Some(v) = self.stat_override {
                        return Ok(v);
                    }
                    if self.ext_started {
                        if let Some(v) = self.ext_stat_override {
                            return Ok(v);
                        }
                    }
                    let hpd = if self.hpd {
                        GK104_AUX_STAT_HPD_PLUGGED
                    } else {
                        0
                    };
                    let reply = if self.last_address_only && self.stop_deferred {
                        0x0002_0000
                    } else {
                        self.stat
                    };
                    let recv = self.recv_override.unwrap_or(self.last_recv);
                    Ok(hpd | reply | (recv & GK104_AUX_STAT_RECV_SIZE_MASK))
                }
                x if x == b + GK104_AUX_DATA_IN_0 => Ok(self.data_in[0]),
                x if x == b + GK104_AUX_DATA_IN_0 + 4 => Ok(self.data_in[1]),
                x if x == b + GK104_AUX_DATA_IN_0 + 8 => Ok(self.data_in[2]),
                x if x == b + GK104_AUX_DATA_IN_0 + 12 => Ok(self.data_in[3]),
                _ => Ok(0),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            let b = aux_base(1);
            if offset == b + GK104_AUX_HYBRID_PADCTL {
                self.padctl = value;
            } else if offset == b + GK104_AUX_HYBRID_SPARE {
                self.spare = value;
            } else if offset == b + GK104_AUX_ADDR {
                self.dpcd_addr = value;
            } else if offset == b + GK104_AUX_DATA_OUT_0 {
                // Capture I2C offset byte written before TRANSACTREQ.
                self.edid_off = (value & 0xff) as usize;
                if self.edid_off >= 128 {
                    self.ext_started = true;
                }
            } else if offset == b + GK104_AUX_CTL {
                self.last_ctl_write = value;
                self.ctl_writes += 1;
                if (value & GK104_AUX_CTL_OWN_MASK) == 0 {
                    self.ctl_read = 0;
                    self.grant_pending = 0;
                } else if (value & GK104_AUX_CTL_OWN_MASK) == GK104_AUX_CTL_OWN_REQUEST {
                    if self.withhold_grant {
                        self.ctl_read = GK104_AUX_CTL_OWN_REQUEST;
                    } else if self.grant_delay_reads > 0 {
                        self.ctl_read = GK104_AUX_CTL_OWN_REQUEST;
                        self.grant_pending = self.grant_delay_reads;
                    } else {
                        self.ctl_read = GK104_AUX_CTL_OWN_REQUEST | GK104_AUX_CTL_OWN_REPLY;
                    }
                }
                if (value & GK104_AUX_CTL_TRANSACTREQ) != 0 {
                    self.ctl_attempts += 1;
                    self.last_cmd = ((value >> 12) & 0xf) as u8;
                    self.last_address_only = (value & GK104_AUX_CTL_ADDRESS_ONLY) != 0;
                    if self.last_address_only {
                        self.stop_attempts += 1;
                        let defer_counter = if self.ext_started {
                            &mut self.ext_stop_defer_remaining
                        } else {
                            &mut self.stop_defer_remaining
                        };
                        self.stop_deferred = *defer_counter > 0;
                        if self.stop_deferred {
                            *defer_counter -= 1;
                        } else if self.last_cmd == DP_AUX_CMD_I2C_READ {
                            self.i2c_open = false;
                        }
                        self.last_recv = 0;
                        return Ok(());
                    }
                    let req_len = ((value & 0xf) + 1) as usize;
                    let recv = self.short_read_len.map_or(req_len, |n| n.min(req_len));
                    self.last_recv = recv as u32;
                    if self.last_cmd == DP_AUX_CMD_I2C_WRITE_MOT {
                        self.i2c_open = true;
                    } else if self.last_cmd == DP_AUX_CMD_I2C_READ_MOT
                        || self.last_cmd == DP_AUX_CMD_I2C_READ
                    {
                        if !self.i2c_open {
                            // A premature STOP resets the EEPROM cursor to 0.
                            self.edid_off = 0;
                        }
                        let mut tmp = [0u8; 16];
                        let avail = (256usize.saturating_sub(self.edid_off)).min(recv);
                        le::idx::copy(&mut tmp[..avail], &self.edid[self.edid_off..]);
                        for (i, word) in self.data_in.iter_mut().enumerate() {
                            *word = le::idx::u32(&tmp, i * 4);
                        }
                        self.edid_off = (self.edid_off + avail).min(256);
                        if self.last_cmd == DP_AUX_CMD_I2C_READ {
                            self.i2c_open = false;
                        }
                    } else if self.last_cmd == DP_AUX_CMD_NATIVE_READ {
                        self.data_in[0] = if self.dpcd_addr == 0 {
                            // Payload of 0xffff_ffff must not trigger PRI filtering.
                            u32::MAX
                        } else {
                            0x1122_3344
                        };
                    }
                }
            }
            Ok(())
        }
    }

    fn make_test_edid(with_ext: bool) -> [u8; 256] {
        let mut edid = [0u8; 256];
        edid[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[54..56].copy_from_slice(&15400u16.to_le_bytes()); // 154 MHz
        edid[56] = (1920 & 0xff) as u8;
        edid[57] = (160 & 0xff) as u8;
        edid[58] = (((1920 >> 8) as u8) << 4) | ((160 >> 8) as u8);
        edid[59] = (1200 & 0xff) as u8;
        edid[60] = (35 & 0xff) as u8;
        edid[61] = (((1200 >> 8) as u8) << 4) | ((35 >> 8) as u8);
        edid[126] = u8::from(with_ext);
        let csum0 = 0u8.wrapping_sub(edid[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b)));
        edid[127] = csum0;
        if with_ext {
            edid[128] = 0x02; // CTA extension tag
            edid[129] = 0x03;
            let csum1 =
                0u8.wrapping_sub(edid[128..255].iter().fold(0u8, |a, &b| a.wrapping_add(b)));
            edid[255] = csum1;
        }
        edid
    }

    #[test]
    fn aux_xfer_validates_args_waits_for_idle_and_releases_on_errors() {
        let mut regs = MockGk104Aux::new([0u8; 256]);
        let mut buf = [0u8; 4];
        assert_eq!(
            aux_xfer(&mut regs, 4, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        // Unsupported opcodes and command/buffer direction mismatches are rejected
        // before touching MMIO.
        for bad_cmd in [0x2, 0x3, 0x6, 0xa, 0xf, 0x10] {
            assert_eq!(
                aux_xfer(&mut regs, 1, bad_cmd, 0, &[], &mut buf),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert_eq!(
                aux_xfer(&mut regs, 1, bad_cmd, 0, &[1], &mut []),
                Err(NvStatus::INVALID_ARGUMENT)
            );
        }
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_WRITE, 0, &[], &mut buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_I2C_WRITE_MOT, 0x50, &[], &mut buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_READ, 0, &[1], &mut []),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_I2C_READ, 0x50, &[1], &mut []),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut []),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_WRITE, 0, &[1], &mut buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(regs.ctl_writes, 0);

        // Busy channel (TRANSACTREQ, 3-bit SEMA_REQUEST bit 22, or 3-bit SEMA_GRANT
        // bit 26) fails with BUSY_RETRY before writing OWN_REQUEST.
        for busy in [
            GK104_AUX_CTL_OWN_REPLY | GK104_AUX_CTL_TRANSACTREQ,
            GK104_AUX_CTL_OWN_REQUEST,
            0x0040_0000,
            0x0400_0000,
        ] {
            regs.ctl_read = busy;
            assert_eq!(
                aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut buf),
                Err(BUSY_RETRY)
            );
            assert_eq!(regs.ctl_writes, 0);
            assert_eq!(regs.ctl_read, busy);
        }

        // Delayed ownership grant succeeds after polling, and a withheld grant
        // times out while releasing OWN_REQUEST.
        let mut delayed = MockGk104Aux::new([0u8; 256]);
        delayed.grant_delay_reads = 3;
        assert!(aux_xfer(&mut delayed, 1, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut buf).is_ok());
        assert!(delayed.ctl_reads >= 5);
        assert_eq!(delayed.last_ctl_write & GK104_AUX_CTL_OWN_MASK, 0);

        let mut withheld = MockGk104Aux::new([0u8; 256]);
        withheld.withhold_grant = true;
        assert_eq!(
            aux_xfer(&mut withheld, 1, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut buf),
            Err(TIMEOUT)
        );
        assert_eq!(withheld.last_ctl_write & GK104_AUX_CTL_OWN_MASK, 0);

        // Acquisition poll read error attempts release and preserves poll error.
        let mut regs = MockGk104Aux::new([0u8; 256]);
        regs.fail_ctl_read_at = Some(2); // 1st read = idle check, 2nd = acquire poll
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut buf),
            Err(NvStatus(0x59))
        );
        assert_eq!(regs.last_ctl_write & GK104_AUX_CTL_OWN_MASK, 0);

        // Request timeout still releases ownership bits in AUX_CTL.
        let mut regs = MockGk104Aux::new([0u8; 256]);
        regs.stat = 0x0100;
        assert_eq!(
            aux_xfer(&mut regs, 1, DP_AUX_CMD_NATIVE_READ, 0, &[], &mut buf),
            Err(TIMEOUT)
        );
        assert_eq!(regs.last_ctl_write & GK104_AUX_CTL_OWN_MASK, 0);
    }

    #[test]
    fn kepler_aux_handles_short_reads_defer_delays_and_edid_errors() {
        let edid = make_test_edid(true);
        let mut regs = MockGk104Aux::new(edid);
        // Exercise short-chunk EDID reads (8 bytes per ACK instead of 16).
        regs.short_read_len = Some(8);
        let mut out = [0u8; 256];
        let mut delays = 0u32;
        let n = aux_read_edid(&mut regs, 1, &mut out, |us| delays += us).expect("EDID read");
        assert_eq!(n, 256);
        assert_eq!(out, edid);
        assert!(!regs.i2c_open);
        assert!(regs.last_address_only);
        assert_eq!(delays, 0);
        assert_eq!(regs.spare, 0);
        assert_eq!(regs.padctl & 3, 2); // AUX mode + RX enable
        let mode =
            crate::gpu::display_kms::parse_edid_preferred_mode(out[..128].try_into().unwrap())
                .expect("valid EDID");
        assert_eq!(mode.hactive, 1920);
        assert_eq!(mode.vactive, 1200);
        assert_eq!(mode.refresh_hz, 60);

        // Short 4-byte DPCD ACK returning 1 byte copies only 1 byte and reports Ok(1).
        regs.short_read_len = Some(1);
        let mut short_dpcd = [0xaa; 4];
        assert_eq!(
            aux_dpcd_read(&mut regs, 1, 1, &mut short_dpcd, |_| {}),
            Ok(1)
        );
        assert_eq!(short_dpcd, [0x44, 0xaa, 0xaa, 0xaa]);

        // Bogus received count larger than requested is rejected.
        regs.short_read_len = None;
        regs.recv_override = Some(8);
        assert_eq!(
            aux_dpcd_read(&mut regs, 1, 1, &mut short_dpcd, |_| {}),
            Err(INVALID_DATA)
        );
        regs.recv_override = None;

        // DPCD payload of 0xffff_ffff must succeed without false PRI rejection.
        let mut dpcd = [0u8; 4];
        assert_eq!(aux_dpcd_read(&mut regs, 1, 0, &mut dpcd, |_| {}), Ok(4));
        assert_eq!(dpcd, [0xff; 4]);

        // DEFER reply sleeps 400 us between attempts (7 gaps for 8 attempts).
        regs.stat = 0x0002_0000;
        let mut defer_delays = 0u32;
        assert_eq!(
            aux_dpcd_read(&mut regs, 1, 0, &mut [0u8; 1], |us| defer_delays += us),
            Err(INVALID_DATA)
        );
        assert_eq!(defer_delays, 7 * GK104_AUX_DEFER_DELAY_US);

        // PRI fault on AUX_STAT fails closed immediately without retrying.
        regs.stat = GK104_AUX_STAT_REPLY_ACK;
        regs.ctl_attempts = 0;
        regs.stat_override = Some(0xbadf_1100);
        assert_eq!(
            aux_dpcd_read(&mut regs, 1, 0, &mut [0u8; 1], |_| {}),
            Err(INVALID_STATE)
        );
        assert_eq!(regs.ctl_attempts, 1);

        // Hard TIMEOUT or PRI fault during optional extension block propagates
        // and leaves caller's `out` buffer untouched.
        for (ext_stat, want) in [
            (GK104_AUX_STAT_HPD_PLUGGED | 0x0100, TIMEOUT),
            (0xbadf_1100, INVALID_STATE),
        ] {
            let mut regs = MockGk104Aux::new(edid);
            regs.ext_stat_override = Some(ext_stat);
            let mut untouched = [0x5a; 256];
            assert_eq!(
                aux_read_edid(&mut regs, 1, &mut untouched, |_| {}),
                Err(want)
            );
            assert_eq!(untouched, [0x5a; 256]);
        }

        // Zero-byte ACK stall after opening MOT write issues an address-only I2C STOP
        // (MOT=0) and preserves INVALID_DATA.
        let mut regs = MockGk104Aux::new(edid);
        regs.short_read_len = Some(0);
        let mut untouched = [0x5a; 256];
        assert_eq!(
            aux_read_edid(&mut regs, 1, &mut untouched, |_| {}),
            Err(INVALID_DATA)
        );
        assert_eq!(regs.last_cmd, DP_AUX_CMD_I2C_READ);
        assert!(regs.last_address_only);
        assert_eq!(untouched, [0x5a; 256]);

        // Opening MOT write ACKed whose release fails persistently (exhausting retries)
        // refuses to blind-write AUX_CTL, preserves the release error, leaves `out`
        // untouched, and does not steal the channel back for STOP while OWN_REQUEST
        // remains asserted.
        let mut regs = MockGk104Aux::new(edid);
        regs.fail_ctl_read_at = Some(5);
        regs.fail_ctl_read_len = 1 + GK104_AUX_RELEASE_READ_RETRIES;
        let mut untouched = [0x5a; 256];
        assert_eq!(
            aux_read_edid(&mut regs, 1, &mut untouched, |_| {}),
            Err(NvStatus(0x59))
        );
        assert_eq!(regs.stop_attempts, 0);
        assert_eq!(
            regs.ctl_read & GK104_AUX_CTL_IDLE_MASK,
            GK104_AUX_CTL_OWN_REQUEST | GK104_AUX_CTL_OWN_REPLY
        );
        assert_eq!(untouched, [0x5a; 256]);

        // All-zero extension block (tag 0x00, checksum 0), unknown extension tag
        // with valid checksum, and bad-checksum extension all fall back to a
        // self-consistent 128-byte EDID (`out[126] == 0`, valid checksum).
        let mut zero_ext = make_test_edid(true);
        zero_ext[128..256].fill(0);
        let mut unknown_tag_ext = make_test_edid(true);
        unknown_tag_ext[128..256].fill(0);
        unknown_tag_ext[128] = 0x99;
        unknown_tag_ext[255] = 0u8.wrapping_sub(0x99);
        let mut corrupt_ext = make_test_edid(true);
        corrupt_ext[255] ^= 1;
        for bad_ext in [zero_ext, unknown_tag_ext, corrupt_ext] {
            let mut regs = MockGk104Aux::new(bad_ext);
            let mut out = [0x5a; 256];
            assert_eq!(aux_read_edid(&mut regs, 1, &mut out, |_| {}), Ok(128));
            assert_eq!(out[126], 0);
            assert_eq!(edid_checksum(&out[..128]), 0);
        }

        // Advertising 2 extensions returns 256 bytes with `out[126]` clamped to 1
        // and the base checksum re-balanced.
        let mut two_ext = make_test_edid(true);
        two_ext[126] = 2;
        two_ext[127] = two_ext[127].wrapping_sub(1);
        let mut regs = MockGk104Aux::new(two_ext);
        let mut out = [0u8; 256];
        assert_eq!(aux_read_edid(&mut regs, 1, &mut out, |_| {}), Ok(256));
        assert_eq!(out[126], 1);
        assert_eq!(edid_checksum(&out[..128]), 0);

        // Opening MOT write NACK exhaustion sends bounded-retry address-only I2C STOP
        // (15 delays on opening write + 15 delays on cleanup STOP) and preserves INVALID_DATA.
        let mut regs = MockGk104Aux::new(edid);
        regs.stat = 0x0001_0000;
        let mut nack_delays = 0u32;
        let mut untouched = [0x5a; 256];
        assert_eq!(
            aux_read_edid(&mut regs, 1, &mut untouched, |us| nack_delays += us),
            Err(INVALID_DATA)
        );
        assert_eq!(nack_delays, 30 * GK104_AUX_DEFER_DELAY_US);
        assert_eq!(regs.stop_attempts, 16);
        assert_eq!(regs.last_cmd, DP_AUX_CMD_I2C_READ);
        assert!(regs.last_address_only);
        assert_eq!(untouched, [0x5a; 256]);

        // Deferred address-only STOP retries on AUX_DEFER and succeeds once ACKed.
        let mut regs = MockGk104Aux::new(make_test_edid(false));
        regs.stop_defer_remaining = 3;
        let mut stop_delays = 0u32;
        let mut out = [0u8; 256];
        assert_eq!(
            aux_read_edid(&mut regs, 1, &mut out, |us| stop_delays += us),
            Ok(128)
        );
        assert_eq!(regs.stop_attempts, 4);
        assert_eq!(stop_delays, 3 * GK104_AUX_DEFER_DELAY_US);
        assert!(!regs.i2c_open);

        // Exhausted deferred STOP fails closed with INVALID_DATA and leaves `out` untouched.
        let mut regs = MockGk104Aux::new(make_test_edid(false));
        regs.stop_defer_remaining = usize::MAX;
        let mut exhaust_delays = 0u32;
        let mut untouched = [0x5a; 256];
        assert_eq!(
            aux_read_edid(&mut regs, 1, &mut untouched, |us| exhaust_delays += us),
            Err(INVALID_DATA)
        );
        assert_eq!(regs.stop_attempts, 16);
        assert_eq!(exhaust_delays, 15 * GK104_AUX_DEFER_DELAY_US);
        assert_eq!(untouched, [0x5a; 256]);

        // Base STOP ACKs, optional extension reads cleanly, but extension STOP exhausts
        // retries: must propagate INVALID_DATA (no fallback to Ok(128)) and leave `out` untouched.
        let mut regs = MockGk104Aux::new(make_test_edid(true));
        regs.ext_stop_defer_remaining = usize::MAX;
        let mut ext_stop_delays = 0u32;
        let mut untouched = [0x5a; 256];
        assert_eq!(
            aux_read_edid(&mut regs, 1, &mut untouched, |us| ext_stop_delays += us),
            Err(INVALID_DATA)
        );
        assert_eq!(regs.stop_attempts, 17);
        assert_eq!(ext_stop_delays, 15 * GK104_AUX_DEFER_DELAY_US);
        assert_eq!(untouched, [0x5a; 256]);

        // Both extension read and extension STOP fail (NACK): must preserve INVALID_DATA
        // without falling back to base-only EDID, leaving `out` untouched.
        let mut regs = MockGk104Aux::new(make_test_edid(true));
        regs.ext_stat_override = Some(GK104_AUX_STAT_HPD_PLUGGED | 0x0001_0000);
        let mut untouched = [0x5a; 256];
        assert_eq!(
            aux_read_edid(&mut regs, 1, &mut untouched, |_| {}),
            Err(INVALID_DATA)
        );
        assert_eq!(regs.stop_attempts, 17);
        assert_eq!(untouched, [0x5a; 256]);
    }

    #[test]
    fn aux_i2c_stop_leaves_a_channel_held_by_another_owner_alone() {
        // OWN_REQUEST|OWN_REPLY held by someone else, no TRANSACTREQ. The opening
        // write gets BUSY_RETRY before any CTL write, and so must the cleanup STOP.
        let mut regs = MockGk104Aux::new(make_test_edid(false));
        regs.ctl_read = GK104_AUX_CTL_OWN_REQUEST | GK104_AUX_CTL_OWN_REPLY;
        let mut untouched = [0x5a; 256];
        assert_eq!(
            aux_read_edid(&mut regs, 1, &mut untouched, |_| {}),
            Err(BUSY_RETRY)
        );
        assert_eq!(regs.ctl_writes, 0);
        assert_eq!(regs.ctl_attempts, 0);
        assert_eq!(
            regs.ctl_read,
            GK104_AUX_CTL_OWN_REQUEST | GK104_AUX_CTL_OWN_REPLY
        );
        assert_eq!(untouched, [0x5a; 256]);

        // A BAR0/PRI error during the initial CTL idle check never acquired or
        // submitted MOT, so it must NOT issue an unsolicited I2C STOP either.
        let mut regs = MockGk104Aux::new(make_test_edid(false));
        regs.fail_ctl_read_at = Some(1);
        assert_eq!(
            aux_read_edid(&mut regs, 1, &mut untouched, |_| {}),
            Err(NvStatus(0x59))
        );
        assert_eq!(regs.ctl_writes, 0);
        assert_eq!(regs.ctl_attempts, 0);
        assert_eq!(untouched, [0x5a; 256]);
    }

    #[test]
    fn aux_release_retries_transient_ctl_read_failure_and_unblocks_next_transfer() {
        let mut regs = MockGk104Aux::new(make_test_edid(false));
        let mut buf = [0u8; 4];
        // Normal DPCD read reads CTL: (1) idle check, (2) grant poll, (3) RMW before
        // TRANSACTREQ, (4) done poll, (5) release.
        regs.fail_ctl_read_at = Some(5);
        assert_eq!(aux_dpcd_read(&mut regs, 1, 0x0, &mut buf, |_| {}), Ok(4));
        assert_eq!(regs.ctl_reads, 6);
        assert_eq!(regs.ctl_read & GK104_AUX_CTL_OWN_MASK, 0);
        // Subsequent transfer must not hit BUSY_RETRY.
        regs.fail_ctl_read_at = None;
        assert_eq!(aux_dpcd_read(&mut regs, 1, 0x0, &mut buf, |_| {}), Ok(4));

        // Transfer error wins over exhausted release read retries: fail read 4
        // (transfer) with 0x59 and all 4 cleanup reads 5..=8 with 0x5a.
        let mut regs = MockGk104Aux::new(make_test_edid(false));
        regs.fail_ctl_read_at = Some(4);
        regs.fail_ctl_read_len = 1 + (1 + GK104_AUX_RELEASE_READ_RETRIES);
        regs.fail_ctl_read_follow_status = Some(NvStatus(0x5a));
        assert_eq!(
            aux_dpcd_read(&mut regs, 1, 0x0, &mut buf, |_| {}),
            Err(NvStatus(0x59))
        );
        assert_eq!(regs.ctl_reads, 8);
        assert_eq!(
            regs.ctl_read & GK104_AUX_CTL_IDLE_MASK,
            GK104_AUX_CTL_OWN_REQUEST | GK104_AUX_CTL_OWN_REPLY
        );
    }
}
