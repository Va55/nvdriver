//! Offline GK104 EVO v2.1 (`0x9170`) DisplayPort and TMDS mode-switch,
//! double-buffered vblank flip, and teardown orchestrator.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Sequences the hardware steps in MIT-licensed `nouveau` order (`gf119.c`,
//! `nv50.c`, `dispnv50/disp.c`, `nv50_sor_atomic_enable`): read the monitor's
//! preferred EDID mode (over DisplayPort AUX or PMGR DDC I2C), lay out the
//! instance block, push buffer, and single/double framebuffer in VRAM, take
//! over the display engine, train DisplayPort links when applicable, submit
//! EVO core methods, and poll the three supervisor stops to completion.
//! Closed-driver REA against the Kepler oracle (`470.256.02` `nv-kernel.o_binary`,
//! since `580.178.04` has no Kepler HAL) is pending before any runtime wiring.

use core::cell::RefCell;

use nv_rs_abi::NvStatus;

use crate::gpu::bar0_poll::read32_checked;
use crate::gpu::display::nvdisp_pushbuf::PushBuf;
use crate::gpu::display_kms::{parse_edid_preferred_mode, EdidMode};
use crate::gpu::display_outputs::BoardDisplayInfo;
use crate::gpu::evo_pushbuf::irq_regs::NV_PDISP_DSI_RM_INTR_EN0_SV;
use crate::gpu::evo_pushbuf::EvoEncodeError;
use crate::gpu::gk104_disp::{
    aux_dpcd_read, aux_hpd_plugged, aux_powerup, aux_read_edid, quiesce_evo, GK104_AUX_PORTS,
};
use crate::gpu::gk104_disp_channel::{
    enable_supervisor_irq, init_display, CoreChannel, DisplayInstance, DisplayMemory,
    NV_PDISP_EVO_CORE_GET, NV_PDISP_EVO_CORE_PUT, NV_PDISP_HEAD_STRIDE,
};
use crate::gpu::gk104_disp_memory::{DisplayLayout, Rect, VramWriter};
use crate::gpu::gk104_disp_modeset::{ModesetSteps, OutputSetup};
use crate::gpu::gk104_disp_super::{
    ack_supervisor_irq, dp_watermark, mask, run_supervisor, sor_control, SupervisorSteps, HEADS,
    SORS,
};
use crate::gpu::gk104_dp::{self, DpLink, DpMode, DpPort};
use crate::gpu::gk104_evo917d::{
    encode_evo917d_detach, encode_evo917d_flip, encode_evo917d_modeset, encode_linear_surface,
    m917d, Evo917dHeadConfig, DETACH_DWORDS, FLIP_DWORDS, MODESET_DWORDS,
};
use crate::gpu::gk104_vbios_script::ScriptHost;
use crate::gpu::pmgr_i2c::{self, I2cError, PMGR_I2C_MAX_PORTS};
use crate::gpu::registers::RegisterIo;
use crate::gpu::rom_bit;
use crate::gpu::rom_dcb::{Dcb4xDeviceEntry, DcbConnectorEntry, DcbI2cEntry};
use crate::le;
use crate::rmapi::status::{
    BUFFER_TOO_SMALL, INVALID_ARGUMENT, INVALID_DATA, INVALID_STATE, NOT_SUPPORTED, NO_MEMORY,
    OBJECT_NOT_FOUND, TIMEOUT,
};

const FRAMEBUFFER_HANDLE: u32 = 0xfb00_0001;

/// Empirical GK104 flip-latch deadline margin (lines before blank start).
/// K4200 CRC testing measured the latch deadline 19–31 lines before blank start;
/// 40 lines provides margin for a late scanline read.
const FLIP_DEADLINE_LINES: u32 = 40;
/// Lines after blank start by which a vblank handler has run, ensuring a flip
/// kicked afterwards belongs to the next vblank rather than racing the current one.
const FLIP_TICK_LINES: u32 = 16;

/// How many lines the beam must still advance before a flip may be kicked.
///
/// A kick in the window from [`FLIP_DEADLINE_LINES`] before `blank_start` to
/// [`FLIP_TICK_LINES`] after `blank_start` could latch one frame later than a
/// vblank event armed for the current frame. Returns `0` when outside the window
/// or when the mode geometry is unreadable/too small to separate the window.
pub fn lines_until_flip_safe(line: u32, total: u32, blank_start: u32) -> u32 {
    let window = u64::from(FLIP_DEADLINE_LINES + FLIP_TICK_LINES);
    let total64 = u64::from(total);
    let blank64 = u64::from(blank_start);
    let line64 = u64::from(line);
    if total64 <= window || blank64 >= total64 || line64 >= total64 {
        return 0;
    }
    let from = (blank64 + total64 - u64::from(FLIP_DEADLINE_LINES)) % total64;
    let into = (line64 + total64 - from) % total64;
    window.saturating_sub(into) as u32
}

/// Polls (10 us apart) for the engine to fetch a flip.
const FLIP_POLLS: u32 = 1_000;
const BITS_PER_PIXEL: u8 = 24;
const PUSH_CAPACITY: usize = MODESET_DWORDS + 36;

/// EVO core channel error status, enable, method diagnostic words, and clear mask
/// (`nouveau` `gf119_disp_chan_intr`).
const CHANNEL_ERROR: u32 = 0x0061_009c;
const NV_PDISP_CHANNEL_INTR_EN: u32 = 0x0061_00a0;
const CHANNEL_ERROR_CORE: u32 = 0x1;
const CHANNEL_ERROR_METHOD: u32 = 0x0061_01f0;
const CHANNEL_ERROR_CLEAR: u32 = 0x9000_0000;

/// Polls for all three supervisor stops (10 us per idle iteration).
const SERVICE_POLLS: u32 = 200_000;
const STOP_3: u32 = 0x4;

/// Extended CRTC register lock (`nvkm_lockvgac` from NV50); VBIOS display
/// scripts write registers guarded by it.
const CR_LOCK: u8 = 0x3f;
const CR_UNLOCK_KEY: u8 = 0x57;
const CR_LOCK_KEY: u8 = 0x99;

/// Head raster scanline counter (`nv50_head_rgpos`); reading the line locks pixel.
const RG_VLINE: u32 = 0x0061_6340;
/// Armed head timing and surface-offset registers (`0x640414` total,
/// `0x640420` blank start, `0x640460` 256-byte surface offset, stride `0x300`).
const ARMED_HEAD_TOTAL: u32 = 0x0064_0414;
const ARMED_HEAD_BLANK_START: u32 = 0x0064_0420;
const ARMED_HEAD_OFFSET: u32 = 0x0064_0460;
const ARMED_HEAD_STRIDE: u32 = 0x300;

/// Single-link TMDS maximum pixel clock (kHz, `nouveau` `nv50_sor_atomic_enable`).
const TMDS_SINGLE_LINK_KHZ: u32 = 165_000;
/// GK104 HDMI 1.4b / Dual-Link TMDS ceiling (kHz); GK104 has no HDMI 2.0 SCDC.
const GK104_TMDS_MAX_KHZ: u32 = 340_000;

/// Tries per DDC EDID read: a sleeping monitor may be slow to answer on DDC.
const DDC_TRIES: u32 = 3;
const DDC_RETRY_US: u32 = 50_000;

/// How far the sequence got before failing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Monitor,
    Memory,
    Training,
    Engine,
    Submit,
    Supervisor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub stage: Stage,
    pub status: NvStatus,
    /// The core channel's method status, data and code, if it reported one.
    pub channel: Option<[u32; 3]>,
}

fn evo_encode_status(err: EvoEncodeError) -> NvStatus {
    match err {
        EvoEncodeError::PushBuf(_) => BUFFER_TOO_SMALL,
        EvoEncodeError::InvalidHead
        | EvoEncodeError::InvalidSor
        | EvoEncodeError::InvalidTiming => INVALID_ARGUMENT,
    }
}

impl Fault {
    fn at(stage: Stage) -> impl Fn(NvStatus) -> Self {
        move |status| Self {
            stage,
            status,
            channel: None,
        }
    }
}

/// EDID 1.4 preferred mode together with Detailed Timing Descriptor #1 sync
/// offsets, pulse widths, polarities, and interlace flag needed by EVO `0x917d`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetailedMode {
    pub mode: EdidMode,
    pub hsync_offset: u16,
    pub hsync_width: u16,
    pub vsync_offset: u16,
    pub vsync_width: u16,
    pub hsync_positive: bool,
    pub vsync_positive: bool,
    pub interlaced: bool,
}

/// A TMDS (DVI/HDMI 1.4b) output and the DDC I2C bus of its connector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TmdsPort {
    pub sor: u8,
    /// DCB SOR link mask: `1` (Link A), `2` (Link B), or `3` (dual-link).
    pub link_mask: u8,
    /// Hardware PMGR I2C port (`0..10`) of the connector's DDC lines.
    pub i2c_port: u8,
    pub connector_type: u8,
}

/// Where a picture goes out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Dp(DpPort),
    Tmds(TmdsPort),
}

/// Which kind of output, as callers outside `nv-rs-core` name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputKind {
    Dp,
    Tmds,
}

impl OutputKind {
    /// `0` for DisplayPort, `1` for TMDS; anything else is not an output.
    pub const fn from_u32(kind: u32) -> Option<Self> {
        match kind {
            0 => Some(Self::Dp),
            1 => Some(Self::Tmds),
            _ => None,
        }
    }
}

/// Maps a DCB `sor_link_mask` (`1` = A, `2` = B, `3` = A+B) to link number `1` or `2`.
const fn dp_link_from_mask(sor_link_mask: u8) -> u8 {
    if (sor_link_mask & 2) != 0 && (sor_link_mask & 1) == 0 {
        2
    } else {
        1
    }
}

impl Output {
    pub const fn kind(&self) -> OutputKind {
        match self {
            Self::Dp(_) => OutputKind::Dp,
            Self::Tmds(_) => OutputKind::Tmds,
        }
    }

    pub const fn sor(&self) -> u8 {
        match self {
            Self::Dp(port) => port.sor,
            Self::Tmds(port) => port.sor,
        }
    }

    /// The link number (`1` or `2`) that VBIOS display scripts expect.
    pub const fn link(&self) -> u8 {
        match self {
            Self::Dp(port) => port.link,
            Self::Tmds(port) => dp_link_from_mask(port.link_mask),
        }
    }

    /// `(sor, link, bus)` for diagnostics: AUX port for DP, DDC I2C port for TMDS.
    pub const fn route(&self) -> (u8, u8, u8) {
        match self {
            Self::Dp(port) => (port.sor, port.link, port.aux_port),
            Self::Tmds(port) => (port.sor, self.link(), port.i2c_port),
        }
    }

    pub const fn connector_type(&self) -> u8 {
        match self {
            Self::Dp(port) => port.connector_type,
            Self::Tmds(port) => port.connector_type,
        }
    }

    fn validate(&self) -> Result<(), NvStatus> {
        match *self {
            Self::Dp(port) => {
                if port.sor >= SORS
                    || !matches!(port.link, 1 | 2)
                    || port.aux_port >= GK104_AUX_PORTS
                {
                    return Err(INVALID_ARGUMENT);
                }
            }
            Self::Tmds(port) => {
                if port.sor >= SORS
                    || !matches!(port.link_mask, 1..=3)
                    || u32::from(port.i2c_port) >= PMGR_I2C_MAX_PORTS
                {
                    return Err(INVALID_ARGUMENT);
                }
            }
        }
        Ok(())
    }

    /// The SOR protocol that carries a mode of `khz`.
    ///
    /// A single TMDS link tops out below 165 MHz (`nouveau`
    /// `nv50_sor_atomic_enable`), and GK104 TMDS caps at 340 MHz (no SCDC).
    fn protocol(&self, khz: u32) -> Option<u32> {
        if khz == 0 {
            return None;
        }
        match *self {
            Self::Dp(port) => match port.link {
                1 => Some(m917d::SOR_PROTO_DP_A),
                2 => Some(m917d::SOR_PROTO_DP_B),
                _ => None,
            },
            Self::Tmds(port) => {
                if khz > GK104_TMDS_MAX_KHZ {
                    return None;
                }
                match (port.link_mask, khz >= TMDS_SINGLE_LINK_KHZ) {
                    (3, true) => Some(m917d::SOR_PROTO_DUAL_TMDS),
                    (_, true) => None,
                    (2, false) => Some(m917d::SOR_PROTO_SINGLE_TMDS_B),
                    (1 | 3, false) => Some(m917d::SOR_PROTO_SINGLE_TMDS_A),
                    _ => None,
                }
            }
        }
    }
}

/// Bridges a single `&mut H` (`ScriptHost`) into separate `RegisterIo` /
/// `ScriptHost` and `FnMut(u32)` delay arguments required by AUX/I2C/DP helpers.
///
/// Register accesses and delay callbacks never overlap, so `RefCell::borrow_mut`
/// is never re-entered.
struct SharedHost<'a, H>(&'a RefCell<&'a mut H>);

impl<H: ScriptHost> RegisterIo for SharedHost<'_, H> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.borrow_mut().read32(offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.borrow_mut().write32(offset, value)
    }
}

impl<H: ScriptHost> ScriptHost for SharedHost<'_, H> {
    fn delay_us(&mut self, us: u32) {
        self.0.borrow_mut().delay_us(us);
    }

    fn crtc_read(&mut self, head: u8, index: u8) -> Result<u8, NvStatus> {
        self.0.borrow_mut().crtc_read(head, index)
    }

    fn crtc_write(&mut self, head: u8, index: u8, value: u8) -> Result<(), NvStatus> {
        self.0.borrow_mut().crtc_write(head, index, value)
    }

    fn dpcd_read(&mut self, aux_port: u8, addr: u32) -> Result<u8, NvStatus> {
        self.0.borrow_mut().dpcd_read(aux_port, addr)
    }

    fn dpcd_write(&mut self, aux_port: u8, addr: u32, value: u8) -> Result<(), NvStatus> {
        self.0.borrow_mut().dpcd_write(aux_port, addr, value)
    }
}

/// A display left running.
pub struct Lit {
    pub output: Output,
    pub head: u8,
    pub link: DpLink,
    pub mode: DetailedMode,
    pub layout: DisplayLayout,
    channel: CoreChannel,
    /// Which framebuffer (`0` or `1`) is being scanned out; always `0` without a second.
    front: u8,
    /// Set when a double-buffered flip fails after submission so hardware's
    /// active buffer identity is unknown until [`Self::reconcile_front`] succeeds.
    front_uncertain: bool,
    /// Target buffer (`0` or `1`) of a submitted flip whose vblank latch has not
    /// yet been observed in `ARMED_HEAD_OFFSET`. Drawing is blocked until
    /// [`Self::poll_flip_latch`] (or [`Self::reconcile_front`]) confirms the latch.
    pending_flip: Option<u8>,
    /// What each framebuffer lacks of the picture the screen should show.
    dirty: [Option<Rect>; 2],
}

impl Lit {
    /// Submits `words` and waits (about 10 ms at most) for the engine to fetch them.
    fn send_words<H: ScriptHost, M: DisplayMemory>(
        &mut self,
        io: &mut H,
        memory: &mut M,
        words: &[u32],
    ) -> Result<(), NvStatus> {
        self.channel.submit(io, memory, words)?;
        let mut waited = 0;
        while !self.channel.is_idle(io)? {
            if waited >= FLIP_POLLS {
                return Err(TIMEOUT);
            }
            io.delay_us(10);
            waited += 1;
        }
        Ok(())
    }

    /// `2` when pictures are drawn into a hidden buffer and flipped in, else `1`.
    pub const fn buffers(&self) -> u32 {
        if self.layout.second.is_some() {
            2
        } else {
            1
        }
    }

    /// Whether the active scanned-out buffer is currently unknown after a failed
    /// flip; callers must call [`Self::reconcile_front`] before drawing again.
    pub const fn front_uncertain(&self) -> bool {
        self.front_uncertain
    }

    /// Whether a submitted flip is still waiting for its vblank latch in
    /// `ARMED_HEAD_OFFSET`; callers must call [`Self::poll_flip_latch`] before
    /// drawing into the previous front buffer.
    pub const fn flip_pending(&self) -> bool {
        self.pending_flip.is_some()
    }

    /// The layout whose framebuffer is the hidden back buffer to draw into, or
    /// `None` while [`Self::front_uncertain`] or [`Self::flip_pending`] is set.
    pub fn back_layout(&self) -> Option<DisplayLayout> {
        if self.front_uncertain || self.pending_flip.is_some() {
            return None;
        }
        Some(self.layout.buffer(if self.layout.second.is_some() {
            1 - self.front
        } else {
            0
        }))
    }

    /// Notes that `damage` of the picture changed and returns what to copy into
    /// the hidden buffer (the damage since it was last drawn), or `None` while
    /// [`Self::front_uncertain`] or [`Self::flip_pending`] is set. Nothing is
    /// cleared until [`Self::end_frame`] succeeds, so a failed copy is repeated.
    pub fn begin_frame(&mut self, damage: Rect) -> Option<Rect> {
        if self.front_uncertain || self.pending_flip.is_some() {
            return None;
        }
        if self.layout.second.is_none() {
            return Some(damage);
        }
        for slot in &mut self.dirty {
            *slot = Some(slot.map_or(damage, |old| old.union(damage)));
        }
        Some(self.dirty[usize::from(1 - self.front)].unwrap_or(damage))
    }

    /// Checks whether a submitted flip has latched in `ARMED_HEAD_OFFSET`.
    /// Returns `Ok(true)` once no flip is pending (switching `self.front` to the
    /// latched target), `Ok(false)` while the previous front buffer is still
    /// being scanned out, or marks [`Self::front_uncertain`] on an unexpected
    /// armed offset or read fault.
    pub fn poll_flip_latch<H: ScriptHost>(&mut self, io: &mut H) -> Result<bool, Fault> {
        let Some(target) = self.pending_flip else {
            return Ok(true);
        };
        let submit = Fault::at(Stage::Submit);
        let reg = ARMED_HEAD_OFFSET + u32::from(self.head) * ARMED_HEAD_STRIDE;
        let armed = read32_checked(io, reg).map_err(&submit)?;
        let target_off = (self.layout.buffer(target).framebuffer >> 8) as u32;
        let current_off = (self.layout.buffer(self.front).framebuffer >> 8) as u32;
        if armed == target_off {
            self.front = target;
            self.pending_flip = None;
            Ok(true)
        } else if armed == current_off {
            Ok(false)
        } else {
            self.pending_flip = None;
            self.front_uncertain = true;
            self.dirty = [Some(Rect::full(&self.layout)); 2];
            Err(submit(INVALID_STATE))
        }
    }

    /// Reconciles `self.front` against hardware's armed head surface offset
    /// (`ARMED_HEAD_OFFSET`) after a failed flip (call once the channel is idle
    /// and any in-flight vblank latch has settled). Clears `front_uncertain`
    /// and `pending_flip` only when the armed offset matches buffer `0` or buffer `1`.
    pub fn reconcile_front<H: ScriptHost>(&mut self, io: &mut H) -> Result<(), Fault> {
        let submit = Fault::at(Stage::Submit);
        if self.layout.second.is_none() {
            self.front = 0;
            self.front_uncertain = false;
            self.pending_flip = None;
            return Ok(());
        }
        let reg = ARMED_HEAD_OFFSET + u32::from(self.head) * ARMED_HEAD_STRIDE;
        let armed = read32_checked(io, reg).map_err(&submit)?;
        let buf0 = (self.layout.buffer(0).framebuffer >> 8) as u32;
        let buf1 = (self.layout.buffer(1).framebuffer >> 8) as u32;
        let matched = if armed == buf0 {
            0
        } else if armed == buf1 {
            1
        } else {
            return Err(submit(INVALID_STATE));
        };
        let was_uncertain = self.front_uncertain;
        self.front = matched;
        self.front_uncertain = false;
        self.pending_flip = None;
        if was_uncertain {
            self.dirty = [Some(Rect::full(&self.layout)); 2];
        }
        Ok(())
    }

    /// Flushes any pending WC framebuffer writes and switches the screen to the
    /// buffer just drawn. Core-channel offset updates latch at vblank; drawing
    /// stays blocked until [`Self::poll_flip_latch`] observes the latch.
    pub fn end_frame<H: ScriptHost, M: DisplayMemory + VramWriter>(
        &mut self,
        io: &mut H,
        memory: &mut M,
    ) -> Result<(), Fault> {
        let submit = Fault::at(Stage::Submit);
        if self.front_uncertain || self.pending_flip.is_some() {
            return Err(submit(INVALID_STATE));
        }
        memory.flush().map_err(&submit)?;
        if self.layout.second.is_none() {
            return Ok(());
        }
        let back = 1 - self.front;
        let target = self.layout.buffer(back);
        let surf = encode_linear_surface(
            FRAMEBUFFER_HANDLE,
            target.framebuffer,
            target.pitch,
            target.width as u16,
            target.height as u16,
        )
        .map_err(&submit)?;
        // `black_box` keeps LLVM from lowering this array fill to `memset`, which
        // the kernel module must not call (AGENTS.md §4).
        let mut words = [core::hint::black_box(0u32); FLIP_DWORDS];
        let bytes = {
            let mut pb = PushBuf::new(&mut words);
            encode_evo917d_flip(&mut pb, u32::from(self.head), &surf)
                .map_err(evo_encode_status)
                .map_err(&submit)?
        };
        let len = (bytes / 4) as usize;
        // Avoid the window where the flip would miss this vblank while its event would not.
        self.wait_for_flip_window(io);
        // Channel errors are reported only while the channel's enable bit is set.
        // Retry once on failure; if both fail, mark `front_uncertain` and both
        // buffers dirty so drawing is blocked until `reconcile_front` establishes
        // which buffer hardware is scanning out.
        mask(io, NV_PDISP_CHANNEL_INTR_EN, 0, CHANNEL_ERROR_CORE).map_err(&submit)?;
        let mut result = Err(submit(TIMEOUT));
        for _ in 0..2 {
            result = self.send_flip(io, memory, &words[..len]).map_err(&submit);
            if result.is_ok() {
                break;
            }
        }
        let unmasked = mask(io, NV_PDISP_CHANNEL_INTR_EN, CHANNEL_ERROR_CORE, 0).map_err(&submit);
        // A failed unmask after a submitted flip reports an error, so treat the
        // front buffer as uncertain too; `reconcile_front` settles it.
        if result.is_err() || unmasked.is_err() {
            self.front_uncertain = true;
            self.pending_flip = None;
            self.dirty = [Some(Rect::full(&self.layout)); 2];
        } else {
            self.dirty[usize::from(back)] = None;
            self.pending_flip = Some(back);
        }
        result.and(unmasked)
    }

    /// Waits until the beam is outside [`lines_until_flip_safe`]'s window, for at
    /// most 64 rounds of up to 56 lines at 13 us each (about 46 ms worst case).
    /// Unreadable or PRI-faulting registers stop waiting immediately.
    fn wait_for_flip_window<H: ScriptHost>(&self, io: &mut H) {
        let armed = u32::from(self.head) * ARMED_HEAD_STRIDE;
        let beam = u32::from(self.head) * NV_PDISP_HEAD_STRIDE;
        for _ in 0..64 {
            let (Ok(line), Ok(total), Ok(blank)) = (
                read32_checked(io, RG_VLINE + beam),
                read32_checked(io, ARMED_HEAD_TOTAL + armed),
                read32_checked(io, ARMED_HEAD_BLANK_START + armed),
            ) else {
                return;
            };
            let lines = lines_until_flip_safe(line & 0xffff, total >> 16, blank >> 16);
            if lines == 0 {
                return;
            }
            io.delay_us(lines.saturating_mul(13));
        }
    }

    /// One flip: submit, wait up to ~10 ms for fetch, and check for a channel error.
    fn send_flip<H: ScriptHost, M: DisplayMemory>(
        &mut self,
        io: &mut H,
        memory: &mut M,
        words: &[u32],
    ) -> Result<(), NvStatus> {
        self.send_words(io, memory, words)?;
        match channel_error(io)? {
            None => Ok(()),
            Some(_) => Err(INVALID_DATA),
        }
    }
}

/// Tracks whether the core channel is known to be running, confirmed stopped by
/// `quiesce_evo`, or unknown after a failed quiesce attempt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChannelState {
    #[default]
    Running,
    Stopped,
    Unknown,
}

/// The display of one GPU between calls: dark, lit and holding the running
/// core channel, or awaiting a retried teardown after a failed cleanup step.
#[derive(Default)]
pub struct Display {
    lit: Option<Lit>,
    /// Set when [`Self::disable`] could not finish all cleanup steps (unlock,
    /// detach, DP disable, or EVO quiesce), blocking draws and re-enable until
    /// retry completes every step.
    teardown_pending: bool,
    /// Confirmed state of the EVO core channel during teardown recovery.
    /// `CoreChannel::start` is only called when this is `Stopped`.
    channel_state: ChannelState,
    /// Tracks which individual teardown steps have already succeeded so retries
    /// skip completed steps and keep `self.lit` until all three finish.
    detached_ok: bool,
    dp_disabled_ok: bool,
    quiesced_ok: bool,
}

impl Display {
    pub const fn new() -> Self {
        Self {
            lit: None,
            teardown_pending: false,
            channel_state: ChannelState::Running,
            detached_ok: false,
            dp_disabled_ok: false,
            quiesced_ok: false,
        }
    }

    /// Whether a previous [`Self::disable`] failed before completing teardown.
    pub const fn teardown_pending(&self) -> bool {
        self.teardown_pending
    }

    /// Frame bookkeeping on the lit display; `None` while dark, while
    /// [`Lit::front_uncertain`] or [`Lit::flip_pending`] is set, or while
    /// [`Self::teardown_pending`] is set. See [`Lit::begin_frame`].
    pub fn begin_frame(&mut self, damage: Rect) -> Option<Rect> {
        if self.teardown_pending {
            return None;
        }
        self.lit.as_mut()?.begin_frame(damage)
    }

    /// [`Lit::poll_flip_latch`] on the lit display; `None` while dark or while
    /// [`Self::teardown_pending`] is set.
    pub fn poll_flip_latch<H: ScriptHost>(&mut self, io: &mut H) -> Option<Result<bool, Fault>> {
        if self.teardown_pending {
            return None;
        }
        Some(self.lit.as_mut()?.poll_flip_latch(io))
    }

    /// [`Lit::reconcile_front`] on the lit display; `None` while dark or while
    /// [`Self::teardown_pending`] is set.
    pub fn reconcile_front<H: ScriptHost>(&mut self, io: &mut H) -> Option<Result<(), Fault>> {
        if self.teardown_pending {
            return None;
        }
        Some(self.lit.as_mut()?.reconcile_front(io))
    }

    /// [`Lit::end_frame`] on the lit display; `None` while dark or while
    /// [`Self::teardown_pending`] is set.
    pub fn end_frame<H: ScriptHost, M: DisplayMemory + VramWriter>(
        &mut self,
        io: &mut H,
        memory: &mut M,
    ) -> Option<Result<(), Fault>> {
        if self.teardown_pending {
            return None;
        }
        Some(self.lit.as_mut()?.end_frame(io, memory))
    }

    pub const fn lit(&self) -> Option<&Lit> {
        self.lit.as_ref()
    }

    /// [`light_up`] with the CRTC registers unlocked. Refused while already lit
    /// or while [`Self::teardown_pending`] is set.
    pub fn enable<H: ScriptHost, M: DisplayMemory + VramWriter>(
        &mut self,
        rom: &[u8],
        io: &mut H,
        memory: &mut M,
        edid: &mut [u8; 256],
        target: Target,
        paint: impl FnOnce(&mut M, &DisplayLayout) -> Result<(), NvStatus>,
    ) -> Result<&Lit, Fault> {
        let engine = Fault::at(Stage::Engine);
        if self.lit.is_some() || self.teardown_pending {
            return Err(engine(NvStatus::STATE_IN_USE));
        }
        target.validate().map_err(&engine)?;
        let locked = unlock_vga(io).map_err(&engine)?;
        let lit = light_up(rom, io, memory, edid, target, paint);
        // A failed relock changes nothing about the picture.
        crate::discard::status(restore_vga(io, locked));
        let lit = lit?;
        self.channel_state = ChannelState::Running;
        self.detached_ok = false;
        self.dp_disabled_ok = false;
        self.quiesced_ok = false;
        Ok(self.lit.insert(lit))
    }

    /// [`turn_off`] with the CRTC registers unlocked. Does nothing while dark.
    /// If unlock, detach, DP disable, or EVO quiescing fails, retains recovery
    /// state (keeping `self.lit` and setting `teardown_pending`) so drawing and
    /// re-enable stay blocked and a later `disable` retries only incomplete steps.
    /// The core channel is restarted only after `quiesce_evo` has confirmed it stopped.
    pub fn disable<H: ScriptHost, M: DisplayMemory>(
        &mut self,
        rom: &[u8],
        io: &mut H,
        memory: &mut M,
    ) -> Result<(), Fault> {
        if self.lit.is_none() {
            return Ok(());
        }
        let engine = Fault::at(Stage::Engine);
        let mut channel_state = self.channel_state;
        let mut detached_ok = self.detached_ok;
        let mut dp_disabled_ok = self.dp_disabled_ok;
        let mut quiesced_ok = self.quiesced_ok;
        // Turn off in place, avoiding moving `Lit` on the kernel stack.
        let result = match self.lit.as_mut() {
            None => Ok(()),
            Some(lit) => {
                let locked = unlock_vga(io);
                let out = match locked {
                    Ok(_) => {
                        let detach_res = if detached_ok {
                            Ok(())
                        } else {
                            // If a prior stop attempt left channel state unknown, confirm
                            // quiesce succeeded before restarting `CoreChannel` (which
                            // clears the push buffer).
                            let ready = match channel_state {
                                ChannelState::Running => Ok(()),
                                ChannelState::Unknown => match quiesce_evo(io) {
                                    Ok(_) => {
                                        channel_state = ChannelState::Stopped;
                                        Ok(())
                                    }
                                    Err(status) => Err(engine(status)),
                                },
                                ChannelState::Stopped => Ok(()),
                            };
                            let started = ready.and_then(|()| {
                                if channel_state == ChannelState::Stopped {
                                    // `CoreChannel::start` can enable the channel before failing,
                                    // so invalidate both stop records up front and let the final
                                    // quiesce re-establish channel state either way.
                                    quiesced_ok = false;
                                    channel_state = ChannelState::Unknown;
                                    match CoreChannel::start(io, memory, lit.layout.push) {
                                        Ok(ch) => {
                                            lit.channel = ch;
                                            channel_state = ChannelState::Running;
                                            Ok(())
                                        }
                                        Err(status) => Err(engine(status)),
                                    }
                                } else {
                                    Ok(())
                                }
                            });
                            started.and_then(|()| {
                                quiesced_ok = false;
                                let res = detach_lit(rom, io, memory, lit);
                                if res.is_ok() {
                                    detached_ok = true;
                                }
                                res
                            })
                        };
                        let dp_res = if dp_disabled_ok {
                            Ok(())
                        } else {
                            let res = match lit.output {
                                Output::Dp(port) => {
                                    gk104_dp::disable(rom, io, port).map_err(&engine)
                                }
                                Output::Tmds(_) => Ok(()),
                            };
                            if res.is_ok() {
                                dp_disabled_ok = true;
                            }
                            res
                        };
                        let quiesce_res = if quiesced_ok {
                            Ok(())
                        } else {
                            match quiesce_evo(io) {
                                Ok(_) => {
                                    channel_state = ChannelState::Stopped;
                                    quiesced_ok = true;
                                    Ok(())
                                }
                                Err(status) => {
                                    channel_state = ChannelState::Unknown;
                                    Err(engine(status))
                                }
                            }
                        };
                        detach_res.and(dp_res).and(quiesce_res)
                    }
                    Err(status) => {
                        match quiesce_evo(io) {
                            Ok(_) => channel_state = ChannelState::Stopped,
                            Err(_) => channel_state = ChannelState::Unknown,
                        }
                        Err(engine(status))
                    }
                };
                if let Ok(locked) = locked {
                    crate::discard::status(restore_vga(io, locked));
                }
                out
            }
        };
        if detached_ok && dp_disabled_ok && quiesced_ok {
            self.lit = None;
            self.teardown_pending = false;
            self.channel_state = ChannelState::Stopped;
            self.detached_ok = false;
            self.dp_disabled_ok = false;
            self.quiesced_ok = false;
        } else {
            self.teardown_pending = true;
            self.channel_state = channel_state;
            self.detached_ok = detached_ok;
            self.dp_disabled_ok = dp_disabled_ok;
            self.quiesced_ok = quiesced_ok;
        }
        result
    }
}

/// Unlocks the extended CRTC registers and returns whether they were locked.
pub fn unlock_vga<H: ScriptHost>(io: &mut H) -> Result<bool, NvStatus> {
    let locked = io.crtc_read(0, CR_LOCK)? == 0;
    io.crtc_write(0, CR_LOCK, CR_UNLOCK_KEY)?;
    Ok(locked)
}

/// Restores the CRTC lock as [`unlock_vga`] found it.
pub fn restore_vga<H: ScriptHost>(io: &mut H, locked: bool) -> Result<(), NvStatus> {
    if locked {
        io.crtc_write(0, CR_LOCK, CR_LOCK_KEY)?;
    }
    Ok(())
}

/// Hardware telemetry sampled while a picture should be on screen. A register
/// or AUX status that could not be read (or returned a PRI fault) is `u32::MAX`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Evidence {
    /// DPCD `0x202..0x204`: lane status and interlane alignment (`0` for TMDS).
    pub lane_status: u32,
    /// Scan line read twice 2 ms apart; advances on a running head.
    pub lines: [u32; 2],
    pub core_get: u32,
    pub core_put: u32,
}

pub fn evidence<H: ScriptHost>(io: &mut H, lit: &Lit) -> Evidence {
    let mut status = [0u8; 3];
    let lanes = match lit.output {
        Output::Dp(port) => {
            let host = RefCell::new(&mut *io);
            let mut shared = SharedHost(&host);
            match aux_dpcd_read(&mut shared, port.aux_port, 0x202, &mut status, |us| {
                host.borrow_mut().delay_us(us);
            }) {
                Ok(3) => Ok(()),
                Ok(_) => Err(INVALID_DATA),
                Err(e) => Err(e),
            }
        }
        Output::Tmds(_) => Ok(()),
    };
    let reg = RG_VLINE + u32::from(lit.head) * NV_PDISP_HEAD_STRIDE;
    let line = |io: &mut H| read32_checked(io, reg).map_or(u32::MAX, |v| v & 0xffff);
    let first = line(io);
    io.delay_us(2_000);
    Evidence {
        lane_status: lanes.map_or(u32::MAX, |()| {
            u32::from(status[0]) | (u32::from(status[1]) << 8) | (u32::from(status[2]) << 16)
        }),
        lines: [first, line(io)],
        core_get: read32_checked(io, NV_PDISP_EVO_CORE_GET).unwrap_or(u32::MAX),
        core_put: read32_checked(io, NV_PDISP_EVO_CORE_PUT).unwrap_or(u32::MAX),
    }
}

/// The board's first DisplayPort output with a monitor attached.
pub fn connected_dp_port(info: &BoardDisplayInfo, io: &mut impl RegisterIo) -> Option<DpPort> {
    for i in 0..info.outputs.output_count() {
        let Some(out) = info.outputs.get(i) else {
            continue;
        };
        let Some(aux_port) = info.aux_port_for_output(i).filter(|_| out.is_dp()) else {
            continue;
        };
        if out.entry.or_mask == 0 {
            continue;
        }
        let sor = out.entry.or_mask.trailing_zeros() as u8;
        if sor >= SORS || aux_port >= GK104_AUX_PORTS {
            continue;
        }
        let plugged = aux_powerup(io, aux_port).and_then(|()| aux_hpd_plugged(io, aux_port));
        if matches!(plugged, Ok(true)) {
            return Some(DpPort {
                sor,
                link: dp_link_from_mask(out.entry.sor_link_mask),
                aux_port,
                connector_type: out.connector.map_or(0xff, |c| c.connector_type),
            });
        }
    }
    None
}

/// Whether the sink of a lit DisplayPort output on `aux_port` still asserts HPD.
/// Reads the status register only; an unreadable/PRI-faulting register counts as
/// still attached so a transient read fault does not tear down a healthy display.
pub fn dp_still_attached(io: &mut impl RegisterIo, aux_port: u8) -> bool {
    !matches!(aux_hpd_plugged(io, aux_port), Ok(false))
}

/// Whether DPCD `0x202..0x204` (`status`, packed low byte first) shows `lanes`
/// lanes with clock recovery, equalization, and symbol lock, plus interlane
/// alignment for multi-lane links.
pub fn link_trained(status: u32, lanes: u8) -> bool {
    let lanes = u32::from(lanes.clamp(1, 4));
    let locked = (0..lanes).all(|n| ((status >> (4 * n)) & 0x7) == 0x7);
    let aligned = lanes == 1 || ((status >> 16) & 1) == 1;
    locked && aligned
}

/// Whether the link of a lit DisplayPort output has dropped out of training
/// while HPD stayed up. A status that cannot be read (or returns a short read)
/// is not taken for a lost link so a healthy screen will not flap.
pub fn dp_link_lost(
    io: &mut impl RegisterIo,
    aux_port: u8,
    lanes: u8,
    delay_us: impl FnMut(u32),
) -> bool {
    let mut status = [0u8; 3];
    if !matches!(
        aux_dpcd_read(io, aux_port, 0x202, &mut status, delay_us),
        Ok(3)
    ) {
        return false;
    }
    let packed = u32::from(status[0]) | (u32::from(status[1]) << 8) | (u32::from(status[2]) << 16);
    !link_trained(packed, lanes)
}

/// Reads and parses the monitor's preferred mode over DisplayPort AUX.
pub fn monitor_mode<H: ScriptHost>(
    io: &mut H,
    aux_port: u8,
    edid: &mut [u8; 256],
) -> Result<DetailedMode, NvStatus> {
    let host = RefCell::new(io);
    let mut shared = SharedHost(&host);
    aux_powerup(&mut shared, aux_port)?;
    if !aux_hpd_plugged(&mut shared, aux_port)? {
        return Err(OBJECT_NOT_FOUND);
    }
    aux_read_edid(&mut shared, aux_port, edid, |us| {
        host.borrow_mut().delay_us(us);
    })?;
    preferred_mode(edid)
}

/// Parses EDID 1.4 DTD #1 (active, blanking, sync, polarity, interlace) and
/// rejects interlaced or out-of-bounds sync timings.
pub fn preferred_mode(edid: &[u8; 256]) -> Result<DetailedMode, NvStatus> {
    let block: &[u8; 128] = edid.first_chunk().ok_or(INVALID_DATA)?;
    let mode = parse_edid_preferred_mode(block)?;

    let high = u16::from(block[65]);
    let hsync_offset = u16::from(block[62]) | ((high & 0xc0) << 2);
    let hsync_width = u16::from(block[63]) | ((high & 0x30) << 4);
    let vsync_offset = u16::from(block[64] >> 4) | ((high & 0x0c) << 2);
    let vsync_width = u16::from(block[64] & 0x0f) | ((high & 0x03) << 4);
    // Descriptor byte 17: polarity bits are defined for digital separate sync only.
    let flags = block[71];
    let separate = (flags & 0x18) == 0x18;
    let interlaced = (flags & 0x80) != 0;

    let fits = |offset: u16, width: u16, blank: u16| {
        width != 0 && u32::from(offset) + u32::from(width) <= u32::from(blank)
    };
    if interlaced
        || !fits(hsync_offset, hsync_width, mode.hblank)
        || !fits(vsync_offset, vsync_width, mode.vblank)
    {
        return Err(NOT_SUPPORTED);
    }
    Ok(DetailedMode {
        mode,
        hsync_offset,
        hsync_width,
        vsync_offset,
        vsync_width,
        hsync_positive: separate && (flags & 0x02) != 0,
        vsync_positive: separate && (flags & 0x04) != 0,
        interlaced,
    })
}

/// Reads the monitor's preferred mode over the DDC I2C lines of a TMDS connector.
///
/// Retries transient I2C errors (`NoAck`, `Timeout`, `BusBusy`, `InvalidSample`)
/// for a sleeping monitor, but fails fast on `InvalidPort` or `BusError`.
pub fn ddc_monitor_mode<H: ScriptHost>(
    io: &mut H,
    i2c_port: u8,
    edid: &mut [u8; 256],
) -> Result<DetailedMode, NvStatus> {
    if u32::from(i2c_port) >= PMGR_I2C_MAX_PORTS {
        return Err(INVALID_ARGUMENT);
    }
    let host = RefCell::new(io);
    for attempt in 0..DDC_TRIES {
        if attempt != 0 {
            host.borrow_mut().delay_us(DDC_RETRY_US);
        }
        match pmgr_i2c::i2c_read_edid(&mut SharedHost(&host), u32::from(i2c_port), edid, |us| {
            host.borrow_mut().delay_us(us);
        }) {
            Ok(_) => return preferred_mode(edid),
            Err(I2cError::InvalidPort) => return Err(INVALID_ARGUMENT),
            Err(I2cError::BusError) => return Err(INVALID_STATE),
            // Transient: retry until the attempts run out.
            Err(
                I2cError::NoAck | I2cError::Timeout | I2cError::BusBusy | I2cError::InvalidSample,
            ) => {}
        }
    }
    Err(OBJECT_NOT_FOUND)
}

/// The board's first valid TMDS output that has a PMGR DDC I2C bus.
pub fn tmds_port(info: &BoardDisplayInfo) -> Option<TmdsPort> {
    for i in 0..info.outputs.output_count() {
        let Some(out) = info.outputs.get(i).filter(|out| out.is_tmds()) else {
            continue;
        };
        let Some(i2c_port) = info.pmgr_i2c_port_for_output(i) else {
            continue;
        };
        if out.entry.or_mask == 0 || !matches!(out.entry.sor_link_mask, 1..=3) {
            continue;
        }
        let sor = out.entry.or_mask.trailing_zeros() as u8;
        if sor >= SORS || u32::from(i2c_port) >= PMGR_I2C_MAX_PORTS {
            continue;
        }
        return Some(TmdsPort {
            sor,
            link_mask: out.entry.sor_link_mask,
            i2c_port,
            connector_type: out.connector.map_or(0xff, |c| c.connector_type),
        });
    }
    None
}

fn head_config(
    output: Output,
    head: u8,
    detailed: &DetailedMode,
    layout: &DisplayLayout,
) -> Result<Evo917dHeadConfig, NvStatus> {
    let mode = &detailed.mode;
    let hsync_start = mode
        .hactive
        .checked_add(detailed.hsync_offset)
        .ok_or(INVALID_ARGUMENT)?;
    let hsync_end = hsync_start
        .checked_add(detailed.hsync_width)
        .ok_or(INVALID_ARGUMENT)?;
    let htotal = mode
        .hactive
        .checked_add(mode.hblank)
        .ok_or(INVALID_ARGUMENT)?;
    let vsync_start = mode
        .vactive
        .checked_add(detailed.vsync_offset)
        .ok_or(INVALID_ARGUMENT)?;
    let vsync_end = vsync_start
        .checked_add(detailed.vsync_width)
        .ok_or(INVALID_ARGUMENT)?;
    let vtotal = mode
        .vactive
        .checked_add(mode.vblank)
        .ok_or(INVALID_ARGUMENT)?;
    let sor_protocol = output.protocol(mode.pixel_clock_khz).ok_or(NOT_SUPPORTED)?;
    Ok(Evo917dHeadConfig {
        head: u32::from(head),
        sor: u32::from(output.sor()),
        sor_protocol,
        pixel_clock_khz: mode.pixel_clock_khz,
        hdisplay: mode.hactive,
        hsync_start,
        hsync_end,
        htotal,
        vdisplay: mode.vactive,
        vsync_start,
        vsync_end,
        vtotal,
        nhsync: !detailed.hsync_positive,
        nvsync: !detailed.vsync_positive,
        ctx_dma_iso: FRAMEBUFFER_HANDLE,
        fb_vram_offset: layout.framebuffer,
        fb_pitch_bytes: layout.pitch,
        fb_width: mode.hactive,
        fb_height: mode.vactive,
    })
}

fn channel_error<H: ScriptHost>(io: &mut H) -> Result<Option<[u32; 3]>, NvStatus> {
    if (read32_checked(io, CHANNEL_ERROR)? & CHANNEL_ERROR_CORE) == 0 {
        return Ok(None);
    }
    let mut error = [0u32; 3];
    for (i, word) in error.iter_mut().enumerate() {
        *word = io.read32(CHANNEL_ERROR_METHOD + (i as u32) * 4)?;
    }
    io.write32(CHANNEL_ERROR, CHANNEL_ERROR_CORE)?;
    io.write32(CHANNEL_ERROR_METHOD, CHANNEL_ERROR_CLEAR)?;
    Ok(Some(error))
}

/// Submits `words` and serves the three supervisor stops the update raises.
///
/// Always disables channel-error and supervisor interrupt enables on exit,
/// preserving any primary submit/method/supervisor error over cleanup errors.
fn update<H: ScriptHost, M: DisplayMemory, S: SupervisorSteps<H>>(
    io: &mut H,
    memory: &mut M,
    channel: &mut CoreChannel,
    words: &[u32],
    steps: &mut S,
) -> Result<(), Fault> {
    let submit = Fault::at(Stage::Submit);
    let stops = Fault::at(Stage::Supervisor);

    mask(io, NV_PDISP_CHANNEL_INTR_EN, 0, CHANNEL_ERROR_CORE).map_err(&submit)?;
    let run_res: Result<(), Fault> = (|| {
        enable_supervisor_irq(io).map_err(&submit)?;
        channel.submit(io, memory, words).map_err(&submit)?;

        let mut first = Ok(());
        let mut rejected = None;
        let mut finished = false;
        for _ in 0..SERVICE_POLLS {
            if let Some(error) = channel_error(io).map_err(&stops)? {
                rejected.get_or_insert(error);
            }
            let pending = ack_supervisor_irq(io).map_err(&stops)?;
            if pending == 0 {
                io.delay_us(10);
                continue;
            }
            first = first.and(run_supervisor(io, pending, steps));
            if (pending & STOP_3) != 0 {
                finished = true;
                break;
            }
        }
        if rejected.is_some() {
            return Err(Fault {
                channel: rejected,
                ..stops(INVALID_DATA)
            });
        }
        first.map_err(&stops)?;
        if !finished {
            return Err(stops(TIMEOUT));
        }
        channel.wait_idle(io).map_err(&stops)
    })();

    // Always mask channel-error and supervisor IRQs before returning.
    let dis_chan = mask(io, NV_PDISP_CHANNEL_INTR_EN, CHANNEL_ERROR_CORE, 0).map_err(&stops);
    let dis_sv = io.write32(NV_PDISP_DSI_RM_INTR_EN0_SV, 0).map_err(&stops);
    run_res.and(dis_chan).and(dis_sv)
}

/// Where to show a picture.
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub output: Output,
    pub head: u8,
    /// VRAM to scan out from, as `(start, length)`.
    pub vram: (u64, u64),
}

impl Target {
    fn validate(&self) -> Result<(), NvStatus> {
        if self.head >= HEADS {
            return Err(INVALID_ARGUMENT);
        }
        self.output.validate()
    }
}

/// Lights the DisplayPort or TMDS monitor of `target` at its preferred mode.
///
/// `edid` provides scratch space for the monitor's EDID (kept off the kernel
/// stack) and `paint` fills the initial framebuffer before scanout. Flushes any
/// write-combined framebuffer writes via [`VramWriter::flush`] before starting
/// the core channel.
pub fn light_up<H: ScriptHost, M: DisplayMemory + VramWriter>(
    rom: &[u8],
    io: &mut H,
    memory: &mut M,
    edid: &mut [u8; 256],
    target: Target,
    paint: impl FnOnce(&mut M, &DisplayLayout) -> Result<(), NvStatus>,
) -> Result<Lit, Fault> {
    target.validate().map_err(Fault::at(Stage::Monitor))?;
    let Target { output, head, vram } = target;
    let detailed = match output {
        Output::Dp(port) => monitor_mode(io, port.aux_port, edid),
        Output::Tmds(port) => ddc_monitor_mode(io, port.i2c_port, edid),
    }
    .map_err(Fault::at(Stage::Monitor))?;

    let placing = Fault::at(Stage::Memory);
    let (width, height) = (
        u32::from(detailed.mode.hactive),
        u32::from(detailed.mode.vactive),
    );
    let layout =
        DisplayLayout::plan(vram.0, vram.1, width, height).ok_or_else(|| placing(NO_MEMORY))?;
    let mut instance = DisplayInstance::new(memory, layout.instance).map_err(&placing)?;
    instance
        .bind_framebuffer(memory, FRAMEBUFFER_HANDLE, 0, layout.end())
        .map_err(&placing)?;
    paint(memory, &layout).map_err(&placing)?;
    memory.flush().map_err(&placing)?;

    let engine = Fault::at(Stage::Engine);
    let result = init_display(io, &instance)
        .map_err(&engine)
        .and_then(|()| CoreChannel::start(io, memory, layout.push).map_err(&engine))
        .and_then(|mut channel| {
            let link = show(
                rom,
                io,
                memory,
                &mut channel,
                output,
                head,
                &detailed,
                &layout,
            )?;
            Ok((channel, link))
        });
    match result {
        Ok((channel, link)) => Ok(Lit {
            output,
            head,
            link,
            mode: detailed,
            layout,
            channel,
            front: 0,
            front_uncertain: false,
            pending_flip: None,
            dirty: [Some(Rect::full(&layout)); 2],
        }),
        Err(fault) => {
            crate::discard::status(quiesce_evo(io).map(|_| ()));
            Err(fault)
        }
    }
}

/// Trains a DisplayPort link (if applicable) and submits the modeset update.
#[allow(clippy::too_many_arguments)]
fn show<H: ScriptHost, M: DisplayMemory>(
    rom: &[u8],
    io: &mut H,
    memory: &mut M,
    channel: &mut CoreChannel,
    output: Output,
    head: u8,
    detailed: &DetailedMode,
    layout: &DisplayLayout,
) -> Result<DpLink, Fault> {
    let training = Fault::at(Stage::Training);
    let link = match output {
        Output::Dp(port) => {
            let wanted = DpMode {
                khz: detailed.mode.pixel_clock_khz,
                bits_per_pixel: BITS_PER_PIXEL,
            };
            let host = RefCell::new(&mut *io);
            let mut shared = SharedHost(&host);
            let link = match gk104_dp::train(rom, &mut shared, port, wanted, |us| {
                host.borrow_mut().delay_us(us);
            }) {
                Ok(link) => link,
                Err(err) => {
                    // Undo any partial link programming (e.g. `AfterLinkTraining` failure)
                    // while preserving the original training error.
                    crate::discard::status(gk104_dp::disable(rom, io, port));
                    return Err(training(err));
                }
            };
            if dp_watermark(wanted.khz, u32::from(BITS_PER_PIXEL), link.lanes, link.bw).is_none() {
                crate::discard::status(gk104_dp::disable(rom, io, port));
                return Err(training(NOT_SUPPORTED));
            }
            link
        }
        Output::Tmds(_) => DpLink { lanes: 0, bw: 0 },
    };

    let target_setup = [output_setup(output, link)];
    let armed_setup = armed_output_setup(rom, io, head, output);
    let detach_setups: &[OutputSetup] = armed_setup.as_slice();
    let detach_slice = if detach_setups.is_empty() {
        &target_setup[..]
    } else {
        detach_setups
    };

    let mut submitted = false;
    // `black_box` keeps LLVM from lowering this array fill to `memset`, which
    // the kernel module must not call (AGENTS.md §4).
    let mut words = [core::hint::black_box(0u32); PUSH_CAPACITY];
    let committed = head_config(output, head, detailed, layout)
        .and_then(|config| {
            let mut pb = PushBuf::new(&mut words);
            encode_evo917d_modeset(&mut pb, &config).map_err(evo_encode_status)
        })
        .map_err(Fault::at(Stage::Submit))
        .and_then(|bytes| {
            let count = (bytes / 4) as usize;
            let mut steps = RouteSteps {
                rom,
                detach: detach_slice,
                attach: &target_setup,
            };
            submitted = true;
            update(io, memory, channel, &words[..count], &mut steps)
        });
    if let Err(fault) = committed {
        if submitted {
            // Best-effort scanout detach before `light_up` quiesces the core channel
            // (preserving the original modeset error).
            let mut detach_words = [0u32; DETACH_DWORDS];
            let detach_bytes = {
                let mut pb = PushBuf::new(&mut detach_words);
                encode_evo917d_detach(&mut pb, u32::from(head), u32::from(output.sor()))
                    .map_err(evo_encode_status)
            };
            if let Ok(bytes) = detach_bytes {
                let count = (bytes / 4) as usize;
                // Re-resolve against the currently armed route: if the modeset armed
                // `output` before a later failure, rollback must detach `output` with
                // `output`'s metadata rather than the pre-submission `detach_slice`.
                let rollback_armed = armed_output_setup(rom, io, head, output);
                let rollback_detach = match rollback_armed.as_ref() {
                    Some(setup) => core::slice::from_ref(setup),
                    None => &target_setup[..],
                };
                let mut steps = RouteSteps {
                    rom,
                    detach: rollback_detach,
                    attach: &target_setup,
                };
                if let Err(detach_err) =
                    update(io, memory, channel, &detach_words[..count], &mut steps)
                {
                    crate::discard::status(detach_err.status);
                }
            }
        }
        if let Output::Dp(port) = output {
            crate::discard::status(gk104_dp::disable(rom, io, port));
        }
        return Err(fault);
    }
    Ok(link)
}

/// Dispatches supervisor detach calls with the armed output's metadata and
/// clock/attach/finish calls with the target output's metadata, so switching
/// protocols on the same `(sor, link)` (for example DP -> TMDS) never mixes
/// their connector type or AUX port.
struct RouteSteps<'a> {
    rom: &'a [u8],
    detach: &'a [OutputSetup],
    attach: &'a [OutputSetup],
}

impl<I: ScriptHost> SupervisorSteps<I> for RouteSteps<'_> {
    fn detach(&mut self, io: &mut I, head: u8, stage: u8) -> Result<(), NvStatus> {
        let mut steps = ModesetSteps {
            rom: self.rom,
            setups: self.detach,
        };
        steps.detach(io, head, stage)
    }

    fn set_pixel_clock(&mut self, io: &mut I, head: u8, khz: u32) -> Result<(), NvStatus> {
        let mut steps = ModesetSteps {
            rom: self.rom,
            setups: self.attach,
        };
        steps.set_pixel_clock(io, head, khz)
    }

    fn attach(&mut self, io: &mut I, head: u8, khz: u32) -> Result<(), NvStatus> {
        let mut steps = ModesetSteps {
            rom: self.rom,
            setups: self.attach,
        };
        steps.attach(io, head, khz)
    }

    fn finish(&mut self, io: &mut I, head: u8, khz: u32) -> Result<(), NvStatus> {
        let mut steps = ModesetSteps {
            rom: self.rom,
            setups: self.attach,
        };
        steps.finish(io, head, khz)
    }
}

/// Resolves `(sor, link)` metadata for a currently armed output on `head` when it
/// differs from `target` in `(sor, link)` or protocol (e.g. DP -> TMDS on the same
/// SOR/link), so supervisor detach scripts (`OffInt1`/`OffInt2`) receive that
/// route's connector type and AUX port.
fn armed_output_setup<H: ScriptHost>(
    rom: &[u8],
    io: &mut H,
    head: u8,
    target: Output,
) -> Option<OutputSetup> {
    if head >= HEADS || rom.len() < 0x40 || rom[0] != 0x55 || rom[1] != 0xaa {
        return None;
    }
    let dcb = usize::from(le::get::u16(rom, 0x36)?);
    if dcb < 0x40 || dcb.checked_add(23)? > rom.len() || (*rom.get(dcb)? & 0xf0) != 0x40 {
        return None;
    }
    let hdr_len = usize::from(*rom.get(dcb + 1)?);
    let count = usize::from(*rom.get(dcb + 2)?);
    let size = usize::from(*rom.get(dcb + 3)?);
    if hdr_len < 23 || size != 8 || le::get::u32(rom, dcb + 6)? != 0x4edc_bdcb {
        return None;
    }
    let i2c_ptr = usize::from(le::get::u16(rom, dcb + 4)?);
    let conn_ptr = if hdr_len >= 22 {
        usize::from(le::get::u16(rom, dcb + 20)?)
    } else {
        0
    };
    for sor in 0..SORS {
        let Ok(ctrl) = sor_control(io, sor, false) else {
            continue;
        };
        if (ctrl.heads & (1 << head)) == 0 {
            continue;
        }
        let link: u8 = if matches!(ctrl.protocol, 2 | 9) { 2 } else { 1 };
        let armed_is_dp = matches!(ctrl.protocol, 8 | 9);
        let target_is_dp = matches!(target, Output::Dp(_));
        if (sor, link, armed_is_dp) == (target.sor(), target.link(), target_is_dp) {
            return None;
        }
        let (dev_type, link_mask_need) = match ctrl.protocol {
            1 => (2u8, 1u8),
            2 => (2u8, 2u8),
            5 => (2u8, 3u8),
            8 => (6u8, 1u8),
            9 => (6u8, 2u8),
            _ => return None,
        };
        for i in 0..count {
            let at = rom_bit::table_entry_offset(rom.len(), dcb, hdr_len, size, count, i)?;
            let raw0 = le::get::u32(rom, at)?;
            let raw1 = le::get::u32(rom, at.checked_add(4)?)?;
            if raw0 == 0 {
                break;
            }
            let entry = Dcb4xDeviceEntry::decode(raw0, raw1);
            if entry.is_eol() {
                break;
            }
            if entry.is_skip()
                || entry.location != 0
                || entry.dev_type != dev_type
                || (entry.or_mask & (1 << sor)) == 0
                || (entry.sor_link_mask & link_mask_need) != link_mask_need
            {
                continue;
            }
            let connector_type = dcb_connector_type(rom, conn_ptr, entry.connector_index);
            let aux_port = if dev_type == 6 {
                dcb_aux_port(rom, i2c_ptr, entry.i2c_port)
            } else {
                None
            };
            return Some(OutputSetup {
                sor,
                link,
                connector_type,
                aux_port,
                lanes: 0,
                link_bw: 0,
                bits_per_pixel: BITS_PER_PIXEL,
            });
        }
        return None;
    }
    None
}

fn dcb_connector_type(rom: &[u8], conn_ptr: usize, idx: u8) -> u8 {
    // Table pointers below 0x40 are inside the ROM header; a zero version byte
    // marks an absent connector table.
    if conn_ptr < 0x40 || matches!(rom.get(conn_ptr).copied(), None | Some(0)) {
        return 0xff;
    }
    let Some(chdr) = rom.get(conn_ptr + 1).copied().map(usize::from) else {
        return 0xff;
    };
    let Some(ccnt) = rom.get(conn_ptr + 2).copied().map(usize::from) else {
        return 0xff;
    };
    let Some(csz) = rom.get(conn_ptr + 3).copied().map(usize::from) else {
        return 0xff;
    };
    if chdr < 4 || csz != 4 {
        return 0xff;
    }
    let Some(off) =
        rom_bit::table_entry_offset(rom.len(), conn_ptr, chdr, 4, ccnt, usize::from(idx))
    else {
        return 0xff;
    };
    let Some(raw) = le::get::u32(rom, off) else {
        return 0xff;
    };
    let entry = DcbConnectorEntry::decode(raw);
    if entry.is_skip() {
        0xff
    } else {
        entry.connector_type
    }
}

fn dcb_aux_port(rom: &[u8], i2c_ptr: usize, port_idx: u8) -> Option<u8> {
    if i2c_ptr == 0 || i2c_ptr < 0x40 {
        return (port_idx < GK104_AUX_PORTS).then_some(port_idx);
    }
    let ver = *rom.get(i2c_ptr)?;
    let ihdr = usize::from(*rom.get(i2c_ptr + 1)?);
    let icnt = usize::from(*rom.get(i2c_ptr + 2)?);
    let isz = usize::from(*rom.get(i2c_ptr + 3)?);
    if ihdr < 4 || isz < 4 {
        return None;
    }
    let off =
        rom_bit::table_entry_offset(rom.len(), i2c_ptr, ihdr, isz, icnt, usize::from(port_idx))?;
    let raw = le::get::u32(rom, off)?;
    DcbI2cEntry::decode_for_version(ver, raw)
        .aux_port()
        .filter(|&p| p < GK104_AUX_PORTS)
}

fn output_setup(output: Output, link: DpLink) -> OutputSetup {
    OutputSetup {
        sor: output.sor(),
        link: output.link(),
        connector_type: output.connector_type(),
        aux_port: match output {
            Output::Dp(port) => Some(port.aux_port),
            Output::Tmds(_) => None,
        },
        lanes: link.lanes,
        link_bw: link.bw,
        bits_per_pixel: BITS_PER_PIXEL,
    }
}

fn detach_lit<H: ScriptHost, M: DisplayMemory>(
    rom: &[u8],
    io: &mut H,
    memory: &mut M,
    lit: &mut Lit,
) -> Result<(), Fault> {
    let engine = Fault::at(Stage::Engine);
    let mut words = [0u32; DETACH_DWORDS];
    {
        let mut pb = PushBuf::new(&mut words);
        encode_evo917d_detach(&mut pb, u32::from(lit.head), u32::from(lit.output.sor()))
            .map_err(evo_encode_status)
    }
    .map_err(&engine)
    .and_then(|bytes| {
        let count = (bytes / 4) as usize;
        let setups = [output_setup(lit.output, lit.link)];
        let mut steps = ModesetSteps {
            rom,
            setups: &setups,
        };
        update(io, memory, &mut lit.channel, &words[..count], &mut steps)
    })
}

/// Detaches the head and output, runs the link's disable script (for DP), and
/// quiesces the display engine. Always runs all cleanup steps and reports the
/// first failure.
pub fn turn_off<H: ScriptHost, M: DisplayMemory>(
    rom: &[u8],
    io: &mut H,
    memory: &mut M,
    lit: &mut Lit,
) -> Result<(), Fault> {
    let engine = Fault::at(Stage::Engine);
    let detached = detach_lit(rom, io, memory, lit);
    let disabled = match lit.output {
        Output::Dp(port) => gk104_dp::disable(rom, io, port).map_err(&engine),
        Output::Tmds(_) => Ok(()),
    };
    let quiesced = quiesce_evo(io).map(|_| ()).map_err(&engine);
    detached.and(disabled).and(quiesced)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::collections::BTreeMap;
    use std::vec;
    use std::vec::Vec;

    use super::*;
    use crate::gpu::gk104_disp::{
        GK104_AUX_CTL_ADDRESS_ONLY, GK104_AUX_CTL_RESET, GK104_AUX_CTL_TRANSACTREQ,
        GK104_AUX_STAT_HPD_PLUGGED,
    };
    use crate::gpu::gk104_disp_channel::NV_PDISP_OUTPUTS;
    use crate::gpu::pmgr_i2c::{
        DDC_EDID_ADDR, OFF_OVERRIDE, OVERRIDE_SCL_IN, OVERRIDE_SCL_OUT, OVERRIDE_SDA_IN,
        OVERRIDE_SDA_OUT, OVERRIDE_SIGNALS_ENABLE, PMGR_I2C_BASE, PMGR_I2C_STRIDE,
    };

    const DCB_MAGIC: u32 = 0x4edc_bdcb;

    #[derive(Default)]
    struct Vram {
        words: BTreeMap<u64, u32>,
        flushes: usize,
    }

    impl DisplayMemory for Vram {
        fn write32(&mut self, address: u64, value: u32) -> Result<(), NvStatus> {
            self.words.insert(address, value);
            Ok(())
        }
    }

    impl VramWriter for Vram {
        fn put(&mut self, address: u64, bytes: &[u8]) -> Result<(), NvStatus> {
            for (i, &chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
                self.words
                    .insert(address + (i as u64) * 4, u32::from_le_bytes(chunk));
            }
            Ok(())
        }

        fn flush(&mut self) -> Result<(), NvStatus> {
            self.flushes += 1;
            Ok(())
        }
    }

    /// Minimal DDC I2C bit-bang slave answering EDID reads at `0x50`.
    struct MockDdcBus {
        ovr_reg: u32,
        prev_scl: bool,
        prev_sda: bool,
        sda_drive_low: bool,
        phase: u8,
        bit_idx: u8,
        cur_byte: u8,
        addr: u8,
        rx_count: usize,
        edid_offset: u8,
        edid: [u8; 256],
    }

    impl MockDdcBus {
        fn new(port: u32) -> Self {
            Self {
                ovr_reg: PMGR_I2C_BASE + port * PMGR_I2C_STRIDE + OFF_OVERRIDE,
                prev_scl: true,
                prev_sda: true,
                sda_drive_low: false,
                phase: 0,
                bit_idx: 0,
                cur_byte: 0,
                addr: 0,
                rx_count: 0,
                edid_offset: 0,
                edid: [0u8; 256],
            }
        }

        fn next_read_byte(&mut self) -> u8 {
            if self.addr == DDC_EDID_ADDR {
                let idx = usize::from(self.edid_offset);
                self.edid_offset = self.edid_offset.wrapping_add(1);
                self.edid.get(idx).copied().unwrap_or(0)
            } else {
                0
            }
        }
    }

    impl RegisterIo for MockDdcBus {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset != self.ovr_reg {
                return Ok(0);
            }
            let sda_in = if self.sda_drive_low {
                0
            } else {
                OVERRIDE_SDA_IN
            };
            Ok(OVERRIDE_SCL_IN | sda_in)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset != self.ovr_reg || (value & OVERRIDE_SIGNALS_ENABLE) == 0 {
                return Ok(());
            }
            let scl = (value & OVERRIDE_SCL_OUT) != 0;
            let sda = (value & OVERRIDE_SDA_OUT) != 0;

            if self.prev_scl && scl && self.prev_sda && !sda {
                self.phase = 1;
                self.bit_idx = 0;
                self.cur_byte = 0;
                self.rx_count = 0;
                self.sda_drive_low = false;
            } else if self.prev_scl && scl && !self.prev_sda && sda {
                self.phase = 0;
                self.sda_drive_low = false;
            } else if !self.prev_scl && scl {
                match self.phase {
                    1 | 2 => {
                        if self.bit_idx < 8 {
                            self.cur_byte = (self.cur_byte << 1) | u8::from(sda);
                            self.bit_idx += 1;
                        } else {
                            self.bit_idx = 0;
                            if self.phase == 1 {
                                self.addr = self.cur_byte >> 1;
                                if (self.cur_byte & 1) != 0 {
                                    self.phase = 3;
                                    self.cur_byte = self.next_read_byte();
                                } else {
                                    self.phase = 2;
                                    self.cur_byte = 0;
                                }
                            } else {
                                if self.addr == DDC_EDID_ADDR && self.rx_count == 0 {
                                    self.edid_offset = self.cur_byte;
                                }
                                self.rx_count += 1;
                                self.cur_byte = 0;
                            }
                        }
                    }
                    3 => {
                        if self.bit_idx < 8 {
                            self.bit_idx += 1;
                        } else {
                            self.bit_idx = 0;
                            if !sda {
                                self.cur_byte = self.next_read_byte();
                            } else {
                                self.phase = 0;
                            }
                        }
                    }
                    _ => {}
                }
            } else if self.prev_scl && !scl {
                match self.phase {
                    1 => {
                        self.sda_drive_low =
                            self.bit_idx == 8 && (self.cur_byte >> 1) == DDC_EDID_ADDR;
                    }
                    2 => self.sda_drive_low = self.bit_idx == 8,
                    3 if self.bit_idx < 8 => {
                        let bit = (self.cur_byte >> (7 - self.bit_idx)) & 1;
                        self.sda_drive_low = bit == 0;
                    }
                    _ => self.sda_drive_low = false,
                }
            }
            self.prev_scl = scl;
            self.prev_sda = sda;
            Ok(())
        }
    }

    /// 1920x1200 reduced blanking at 154 MHz, +hsync -vsync.
    fn wuxga_edid() -> [u8; 128] {
        let mut edid = [0u8; 128];
        edid[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        edid[54..72].copy_from_slice(&[
            0x28, 0x3c, 0x80, 0xa0, 0x70, 0xb0, 0x23, 0x40, 48, 32, 0x36, 0, 0, 0, 0, 0, 0, 0x1a,
        ]);
        let sum = edid.iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
        edid[127] = 0u8.wrapping_sub(sum);
        edid
    }

    fn put_rom(rom: &mut [u8], at: usize, bytes: &[u8]) {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// Synthetic ROM with DCB 4.0 DP output (SOR 2 Link A), DP info table `v0x40`,
    /// 40-entry drive table, BIT `d`/`U` headers, and output script table `v0x21`.
    fn full_board() -> Vec<u8> {
        let mut rom = vec![0u8; 0x1000];
        put_rom(&mut rom, 0x36, &0x100u16.to_le_bytes());
        put_rom(&mut rom, 0x100, &[0x40, 10, 1, 8, 0, 0]);
        put_rom(&mut rom, 0x106, &DCB_MAGIC.to_le_bytes());
        put_rom(&mut rom, 0x10a, &0x0400_0f06u32.to_le_bytes());
        put_rom(&mut rom, 0x10e, &0x0f40_0010u32.to_le_bytes());

        put_rom(&mut rom, 0x40, b"\xff\xb8BIT\x00");
        put_rom(&mut rom, 0x48, &[12, 6, 2]);
        rom[0x4b] = rom[0x40..0x4b]
            .iter()
            .fold(0u8, |sum, &b| sum.wrapping_sub(b));
        put_rom(&mut rom, 0x4c, &[b'd', 1, 2, 0, 0x80, 0]);
        put_rom(&mut rom, 0x52, &[b'U', 1, 2, 0, 0x82, 0]);
        put_rom(&mut rom, 0x80, &0x200u16.to_le_bytes());
        put_rom(&mut rom, 0x82, &0x600u16.to_le_bytes());

        // DP table v0x40: 1 output entry, 40 drive entries x 4 bytes x 1 block.
        put_rom(&mut rom, 0x200, &[0x40, 8, 2, 1, 18, 40, 4, 1]);
        put_rom(&mut rom, 0x208, &0x300u16.to_le_bytes());
        put_rom(&mut rom, 0x300, &[6, 0, 0x44, 0x0f, 1]);
        for (at, script) in [
            (5usize, 0x400u16),
            (7, 0x410),
            (9, 0x380),
            (11, 0x420),
            (13, 0x430),
            (15, 0x440),
        ] {
            put_rom(&mut rom, 0x300 + at, &script.to_le_bytes());
        }
        put_rom(&mut rom, 0x380, &[0x14, 0x50, 0x04, 0x06, 0x60, 0x04]);
        for n in 0..8u32 {
            let at = 0x400 + (n as usize) * 0x10;
            rom[at] = 0x7a;
            put_rom(&mut rom, at + 1, &(0x61_0100 + n * 4).to_le_bytes());
            put_rom(&mut rom, at + 5, &n.to_le_bytes());
            rom[at + 9] = 0x71;
        }
        for i in 0..40usize {
            put_rom(
                &mut rom,
                0x20a + i * 4,
                &[0, 0x10 + i as u8, 0x20 + i as u8, 0x30],
            );
        }

        // BIT 'U' display output script table v0x21.
        put_rom(&mut rom, 0x600, &[0x21, 5, 2, 1, 12]);
        put_rom(&mut rom, 0x605, &0x620u16.to_le_bytes());
        put_rom(&mut rom, 0x620, &6u16.to_le_bytes());
        put_rom(&mut rom, 0x622, &0x0100_0f44u32.to_le_bytes());
        put_rom(&mut rom, 0x628, &0x700u16.to_le_bytes());
        put_rom(&mut rom, 0x62a, &0x720u16.to_le_bytes());
        put_rom(&mut rom, 0x62c, &[8, 0, 0x60, 0x06, 0x70, 0x06]);
        put_rom(&mut rom, 0x660, &[0x74, 0x40, 0x40, 0x07, 0, 0, 0x60, 0x07]);
        put_rom(&mut rom, 0x670, &[0, 0, 0x80, 0x07]);
        for at in [0x700, 0x720, 0x740, 0x760, 0x780] {
            rom[at] = 0x71;
        }
        rom
    }

    /// Mock GPU + DP sink + EVO supervisor engine + optional DDC bus.
    struct Card {
        regs: BTreeMap<u32, u32>,
        dpcd: BTreeMap<u32, u8>,
        edid: [u8; 128],
        cursor: usize,
        needs_swing: u8,
        sor: u8,
        control: u32,
        stop: u32,
        clock_change: bool,
        detaching: bool,
        reject: bool,
        /// When true, `ack_supervisor_irq` fails with PRI fault on first poll.
        fault_sv_ack: bool,
        /// When true, reads of `NV_PDISP_DSI_RM_INTR_SV` (`0x6100ac`) fail with PRI fault.
        fault_sv_status: bool,
        served: Vec<u32>,
        ctl_read: u32,
        last_recv: u32,
        ddc: Option<MockDdcBus>,
        delays: Vec<u32>,
    }

    impl Card {
        fn new(sor: u8, link: u8, clock_change: bool) -> Self {
            Self::with_protocol(sor, 7 + u32::from(link), clock_change)
        }

        fn tmds(sor: u8, protocol: u32, i2c: u32, clock_change: bool) -> Self {
            let mut card = Self::with_protocol(sor, protocol, clock_change);
            let mut bus = MockDdcBus::new(i2c);
            bus.edid[..128].copy_from_slice(&wuxga_edid());
            card.ddc = Some(bus);
            card
        }

        fn with_protocol(sor: u8, protocol: u32, clock_change: bool) -> Self {
            let mut regs = BTreeMap::new();
            regs.insert(NV_PDISP_OUTPUTS, 0x100 << sor);
            let mut dpcd = BTreeMap::new();
            for (addr, val) in [(0, 0x12), (1, 0x14), (2, 0x84), (3, 0x01)] {
                dpcd.insert(addr, val);
            }
            Self {
                regs,
                dpcd,
                edid: wuxga_edid(),
                cursor: 0,
                needs_swing: 1,
                sor,
                control: (protocol << 8) | 1,
                stop: 0,
                clock_change,
                detaching: false,
                reject: false,
                fault_sv_ack: false,
                fault_sv_status: false,
                served: Vec::new(),
                ctl_read: 0,
                last_recv: 0,
                ddc: None,
                delays: Vec::new(),
            }
        }

        fn sink_byte(&self, addr: u32) -> u8 {
            self.dpcd.get(&addr).copied().unwrap_or(0)
        }

        fn dpcd_answer(&self, addr: u32) -> u8 {
            let pattern = self.sink_byte(0x102) & 0x0f;
            let recovered = (self.sink_byte(0x103) & 3) >= self.needs_swing;
            let equalized = recovered && pattern >= 2;
            let lane = u8::from(recovered) | if equalized { 0x06 } else { 0 };
            match addr {
                0x202 | 0x203 => lane * 0x11,
                0x204 => u8::from(equalized),
                0x206 | 0x207 => self.needs_swing * 0x11,
                _ => self.sink_byte(addr),
            }
        }

        fn aux_transfer(&mut self, ctl: u32) {
            let cmd = (ctl >> 12) & 0xf;
            if (ctl & GK104_AUX_CTL_ADDRESS_ONLY) != 0 {
                self.last_recv = 0;
                return;
            }
            let len = (ctl & 0xf) + 1;
            self.last_recv = len;
            let address = self.regs.get(&0xe530).copied().unwrap_or(0);
            if cmd == 4 {
                self.cursor = (self.regs.get(&0xe510).copied().unwrap_or(0) & 0xff) as usize;
                return;
            }
            if cmd == 1 || cmd == 5 {
                for word in 0..4u32 {
                    let mut bytes = [0u8; 4];
                    for byte in &mut bytes {
                        *byte = self.edid.get(self.cursor).copied().unwrap_or(0);
                        self.cursor += 1;
                    }
                    self.regs
                        .insert(0xe520 + word * 4, u32::from_le_bytes(bytes));
                }
                return;
            }
            for i in 0..len {
                let reg = (i / 4) * 4;
                let shift = (i % 4) * 8;
                if cmd == 9 {
                    let byte = u32::from(self.dpcd_answer(address + i));
                    let word = self.regs.entry(0xe520 + reg).or_insert(0);
                    *word = (*word & !(0xff << shift)) | (byte << shift);
                } else if cmd == 8 {
                    let byte =
                        (self.regs.get(&(0xe510 + reg)).copied().unwrap_or(0) >> shift) as u8;
                    self.dpcd.insert(address + i, byte);
                }
            }
        }

        fn raise(&mut self) {
            self.regs.insert(0x61_0088, 1 << 20);
            self.regs.insert(0x61_00ac, 1 << (self.stop - 1));
            let change = 0x1000 | if self.clock_change { 0x1_0000 } else { 0 };
            self.regs.insert(0x61_01d4, change);
        }
    }

    impl RegisterIo for Card {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if let Some(bus) = self
                .ddc
                .as_mut()
                .filter(|_| (0xd000..0xd200).contains(&offset))
            {
                return bus.read32(offset);
            }
            if offset == 0x61_0088 && self.fault_sv_ack {
                return Ok(0xbadf_1100);
            }
            if offset == 0x61_00ac && self.fault_sv_status {
                return Ok(0xbadf_1100);
            }
            let value = self.regs.get(&offset).copied().unwrap_or(0);
            Ok(match offset {
                0xe534 => self.ctl_read,
                0xe538 => GK104_AUX_STAT_HPD_PLUGGED | (self.last_recv & 0x1f),
                0x07_0000 => 0,
                o if (o & 0xffff_c7ff) == 0x0061_c004 => value & 0x7fff_ffff,
                _ => value,
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if let Some(bus) = self
                .ddc
                .as_mut()
                .filter(|_| (0xd000..0xd200).contains(&offset))
            {
                return bus.write32(offset, value);
            }
            if offset == 0xe534 {
                if (value & 0x0070_0000) == 0 {
                    self.ctl_read = 0;
                } else if (value & 0x0070_0000) == 0x0010_0000 {
                    self.ctl_read = 0x0100_0000;
                }
                if (value & GK104_AUX_CTL_TRANSACTREQ) != 0 && (value & GK104_AUX_CTL_RESET) == 0 {
                    self.aux_transfer(value);
                }
                return Ok(());
            }
            if (offset & 0xffff_e7ff) == 0x0061_c034 {
                return Ok(());
            }
            if offset == CHANNEL_ERROR {
                let cur = self.regs.get(&offset).copied().unwrap_or(0);
                self.regs.insert(offset, cur & !value);
                return Ok(());
            }
            self.regs.insert(offset, value);
            if offset == NV_PDISP_EVO_CORE_PUT && value == 0 {
                self.regs.insert(NV_PDISP_EVO_CORE_GET, 0);
            } else if offset == NV_PDISP_EVO_CORE_PUT && value != 0 {
                self.regs.insert(NV_PDISP_EVO_CORE_GET, value);
                if self.reject {
                    self.regs.insert(CHANNEL_ERROR, 1);
                    self.regs.insert(CHANNEL_ERROR_METHOD, 0x1414);
                    return Ok(());
                }
                let base = 0x64_0200 + u32::from(self.sor) * 0x20;
                let control = if self.detaching { 0 } else { self.control };
                let armed = if self.detaching { self.control } else { 0 };
                self.regs.insert(base, armed);
                self.regs.insert(base + 0x2_0000, control);
                self.regs.insert(0x66_0450, 154_000_000);
                self.stop = 1;
                self.raise();
            } else if offset == 0x61_00ac {
                self.regs.insert(offset, 0);
                self.regs.insert(0x61_0088, 0);
            } else if offset == 0x61_01d0 {
                self.served.push(self.stop);
                if self.stop < 3 {
                    self.stop += 1;
                    self.raise();
                }
            }
            Ok(())
        }
    }

    impl ScriptHost for Card {
        fn delay_us(&mut self, us: u32) {
            self.delays.push(us);
        }

        fn crtc_read(&mut self, _: u8, _: u8) -> Result<u8, NvStatus> {
            Ok(0)
        }

        fn crtc_write(&mut self, _: u8, _: u8, _: u8) -> Result<(), NvStatus> {
            Ok(())
        }

        fn dpcd_read(&mut self, _: u8, addr: u32) -> Result<u8, NvStatus> {
            Ok(self.sink_byte(addr))
        }

        fn dpcd_write(&mut self, _: u8, addr: u32, value: u8) -> Result<(), NvStatus> {
            self.dpcd.insert(addr, value);
            Ok(())
        }
    }

    const PORT: DpPort = DpPort {
        sor: 2,
        link: 1,
        aux_port: 1,
        connector_type: 0x46,
    };
    const TMDS: TmdsPort = TmdsPort {
        sor: 0,
        link_mask: 1,
        i2c_port: 2,
        connector_type: 0x30,
    };
    const VRAM: (u64, u64) = (0x0100_0000, 0x0200_0000);

    fn target(output: Output, vram: (u64, u64)) -> Target {
        Target {
            output,
            head: 0,
            vram,
        }
    }

    fn painted(memory: &mut Vram, layout: &DisplayLayout) -> Result<(), NvStatus> {
        memory.write32(layout.framebuffer, 0x00ff_ffff)
    }

    #[test]
    fn flip_window_wraps_cleanly_and_handles_edge_geometries() {
        let wait = |line| lines_until_flip_safe(line, 1235, 1231);
        assert_eq!(wait(600), 0);
        assert_eq!(wait(1190), 0);
        assert_eq!(wait(1191), 56);
        assert_eq!(wait(1231), 16);
        assert_eq!(wait(1234), 13);
        assert_eq!(wait(0), 12);
        assert_eq!(wait(11), 1);
        assert_eq!(wait(12), 0);
        assert_eq!(wait(100), 0);

        // Blank start near line 0 wraps modulo total instead of clamping to 0.
        assert_eq!(lines_until_flip_safe(970, 1000, 10), 56);
        assert_eq!(lines_until_flip_safe(969, 1000, 10), 0);
        assert_eq!(lines_until_flip_safe(25, 1000, 10), 1);
        assert_eq!(lines_until_flip_safe(26, 1000, 10), 0);

        // Degenerate / out-of-range inputs return 0 without overflowing or deadlocking.
        assert_eq!(lines_until_flip_safe(5, 0, 0), 0);
        assert_eq!(lines_until_flip_safe(5, 56, 50), 0);
        assert_eq!(lines_until_flip_safe(1235, 1235, 1231), 0);
        assert_eq!(
            lines_until_flip_safe(u32::MAX - 1, u32::MAX, u32::MAX - 2),
            15
        );
    }

    #[test]
    fn lights_the_monitor_flips_double_buffered_and_turns_off() {
        let rom = full_board();
        let (mut io, mut vram) = (Card::new(2, 1, false), Vram::default());
        let mut lit = light_up(
            &rom,
            &mut io,
            &mut vram,
            &mut [0; 256],
            target(Output::Dp(PORT), VRAM),
            painted,
        )
        .unwrap_or_else(|fault| panic!("{fault:?}"));
        assert_eq!(lit.link, DpLink { lanes: 4, bw: 0x14 });
        assert_eq!((lit.mode.mode.hactive, lit.mode.mode.vactive), (1920, 1200));
        assert_eq!(io.served, [1, 2, 3]);
        assert_eq!(vram.words[&lit.layout.framebuffer], 0x00ff_ffff);
        // `light_up` flushed WC writes before starting the channel.
        assert_eq!(vram.flushes, 1);

        let descriptor = lit.layout.instance + 0x1000;
        let end = lit.layout.end();
        assert_eq!(vram.words[&(descriptor + 4)], 0);
        assert_eq!(u64::from(vram.words[&(descriptor + 8)]), (end - 1) >> 8);
        let framebuffer = (lit.layout.framebuffer >> 8) as u32;

        let pushed: BTreeMap<u32, u32> = (0..PUSH_CAPACITY as u64 / 2)
            .filter_map(|i| {
                let at = lit.layout.push + i * 8;
                let header = *vram.words.get(&at)?;
                (header != 0).then(|| (header & 0x3ffc, vram.words[&(at + 4)]))
            })
            .collect();
        for (method, value) in [
            (0x0240, 0x0801),
            (0x0404, 0x0000_0150),
            (0x0408, 0x31ec_6000),
            (0x0414, (1235 << 16) | 2080),
            (0x0418, (5 << 16) | 31),
            (0x041c, (31 << 16) | 111),
            (0x0420, (1231 << 16) | 2031),
            (0x0424, 1),
            (0x0450, 154_000_000),
            (0x0460, framebuffer),
            (0x046c, 0x0100_1e00),
            (0x0474, FRAMEBUFFER_HANDLE),
            (0x04d0, 0),
            (0x0498, 0x0004_0000),
            (0x04d4, 0x0000_0100),
            (0x0080, 0),
        ] {
            assert_eq!(pushed.get(&method), Some(&value), "method {method:#x}");
        }

        let seen = evidence(&mut io, &lit);
        assert_eq!(seen.lane_status & 0xffff, 0x1111);
        assert_eq!(seen.core_get, seen.core_put);
        assert_eq!(unlock_vga(&mut io), Ok(true));
        assert_eq!(restore_vga(&mut io, true), Ok(()));
        assert_eq!(io.regs[&0x61_d004] & 0x1, 1);
        assert_eq!(io.regs[&NV_PDISP_DSI_RM_INTR_EN0_SV], 0);
        assert_eq!(io.regs[&NV_PDISP_CHANNEL_INTR_EN], 0);

        // Double-buffered frame bookkeeping & WC flush per `end_frame`.
        assert_eq!(lit.buffers(), 2);
        let full = Rect::full(&lit.layout);
        let (d1, d2) = (
            Rect {
                x: 4,
                y: 8,
                width: 16,
                height: 2,
            },
            Rect {
                x: 40,
                y: 100,
                width: 8,
                height: 8,
            },
        );
        assert_eq!(
            lit.back_layout().unwrap().framebuffer,
            lit.layout.second.unwrap()
        );
        assert_eq!(lit.begin_frame(d1), Some(full));
        assert_eq!(lit.end_frame(&mut io, &mut vram), Ok(()));
        assert_eq!(vram.flushes, 2);
        // Until ARMED_HEAD_OFFSET latches buffer 1, the old front buffer stays off-limits.
        assert!(lit.flip_pending());
        assert_eq!(lit.back_layout(), None);
        assert_eq!(lit.begin_frame(d2), None);
        io.regs.insert(
            ARMED_HEAD_OFFSET,
            (lit.layout.buffer(0).framebuffer >> 8) as u32,
        );
        assert_eq!(lit.poll_flip_latch(&mut io), Ok(false));
        assert!(lit.flip_pending());
        io.regs.insert(
            ARMED_HEAD_OFFSET,
            (lit.layout.buffer(1).framebuffer >> 8) as u32,
        );
        assert_eq!(lit.poll_flip_latch(&mut io), Ok(true));
        assert!(!lit.flip_pending());
        assert_eq!(
            lit.back_layout().unwrap().framebuffer,
            lit.layout.framebuffer
        );
        assert_eq!(lit.begin_frame(d2), Some(full));
        assert_eq!(lit.end_frame(&mut io, &mut vram), Ok(()));
        assert_eq!(vram.flushes, 3);
        io.regs.insert(
            ARMED_HEAD_OFFSET,
            (lit.layout.buffer(0).framebuffer >> 8) as u32,
        );
        assert_eq!(lit.poll_flip_latch(&mut io), Ok(true));
        assert_eq!(lit.begin_frame(d1), Some(d2.union(d1)));

        // A failed flip blocks further draws until `reconcile_front` resolves
        // which buffer hardware is scanning out.
        io.reject = true;
        assert_eq!(
            lit.end_frame(&mut io, &mut vram).err().map(|f| f.status),
            Some(INVALID_DATA)
        );
        io.reject = false;
        assert!(lit.front_uncertain());
        assert_eq!(lit.back_layout(), None);
        assert_eq!(lit.begin_frame(d1), None);
        assert_eq!(
            lit.end_frame(&mut io, &mut vram).err().map(|f| f.status),
            Some(INVALID_STATE)
        );
        // Unknown armed offset keeps drawing blocked; matching buffer 1 reconciles.
        io.regs.insert(ARMED_HEAD_OFFSET, 0xdead);
        assert_eq!(
            lit.reconcile_front(&mut io).err().map(|f| f.status),
            Some(INVALID_STATE)
        );
        assert!(lit.front_uncertain());
        io.regs.insert(
            ARMED_HEAD_OFFSET,
            (lit.layout.buffer(1).framebuffer >> 8) as u32,
        );
        assert_eq!(lit.reconcile_front(&mut io), Ok(()));
        assert!(!lit.front_uncertain());
        assert_eq!(
            lit.back_layout().unwrap().framebuffer,
            lit.layout.buffer(0).framebuffer
        );
        assert_eq!(lit.begin_frame(d1), Some(full));

        io.detaching = true;
        io.served.clear();
        assert_eq!(turn_off(&rom, &mut io, &mut vram, &mut lit), Ok(()));
        assert_eq!(io.served, [1, 2, 3]);
    }

    #[test]
    fn display_enable_disable_cycles_twice() {
        let rom = full_board();
        let mut io = Card::new(2, 1, false);
        let (mut vram, mut edid, mut display) = (Vram::default(), [0; 256], Display::new());
        for _ in 0..2 {
            io.detaching = false;
            io.served.clear();
            let lit = display
                .enable(
                    &rom,
                    &mut io,
                    &mut vram,
                    &mut edid,
                    target(Output::Dp(PORT), VRAM),
                    painted,
                )
                .unwrap();
            assert_eq!(
                evidence(&mut io, lit).core_get,
                evidence(&mut io, lit).core_put
            );
            assert_eq!(io.served, [1, 2, 3]);

            assert_eq!(
                display
                    .enable(
                        &rom,
                        &mut io,
                        &mut vram,
                        &mut edid,
                        target(Output::Dp(PORT), VRAM),
                        painted,
                    )
                    .err()
                    .map(|f| f.status),
                Some(NvStatus::STATE_IN_USE)
            );

            io.detaching = true;
            io.served.clear();
            assert_eq!(display.disable(&rom, &mut io, &mut vram), Ok(()));
            assert_eq!(io.served, [1, 2, 3]);
            assert!(display.lit().is_none());
            io.served.clear();
            assert_eq!(display.disable(&rom, &mut io, &mut vram), Ok(()));
            assert!(io.served.is_empty());
        }
    }

    #[test]
    fn teardown_retries_only_incomplete_steps() {
        let rom = full_board();
        let mut io = Card::new(2, 1, false);
        let (mut vram, mut edid, mut display) = (Vram::default(), [0; 256], Display::new());
        assert!(display
            .enable(
                &rom,
                &mut io,
                &mut vram,
                &mut edid,
                target(Output::Dp(PORT), VRAM),
                painted,
            )
            .is_ok());

        // Supervisor status unreadable: the detach step fails, and the quiesce
        // step reads the same status, so the core channel cannot be confirmed stopped.
        io.fault_sv_status = true;
        io.detaching = true;
        assert!(display.disable(&rom, &mut io, &mut vram).is_err());
        assert!(display.teardown_pending());
        assert!(display.lit().is_some());
        assert!(!display.detached_ok);
        assert_eq!(display.channel_state, ChannelState::Unknown);

        // While teardown is pending, draws, flips and re-enable are refused.
        let damage = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        assert!(display.begin_frame(damage).is_none());
        assert!(display.end_frame(&mut io, &mut vram).is_none());
        assert_eq!(
            display
                .enable(
                    &rom,
                    &mut io,
                    &mut vram,
                    &mut edid,
                    target(Output::Dp(PORT), VRAM),
                    painted,
                )
                .err()
                .map(|f| f.status),
            Some(NvStatus::STATE_IN_USE)
        );

        // Once the status reads cleanly, the retry confirms the channel stopped,
        // restarts it, detaches, and finishes the quiesce.
        io.fault_sv_status = false;
        io.served.clear();
        assert_eq!(display.disable(&rom, &mut io, &mut vram), Ok(()));
        assert_eq!(io.served, [1, 2, 3]);
        assert!(display.lit().is_none());
        assert!(!display.teardown_pending());
        assert_eq!(display.channel_state, ChannelState::Stopped);
    }

    #[test]
    fn reports_stages_validates_targets_and_cleans_up_irqs_and_dp_on_error() {
        let rom = full_board();
        let run = |io: &mut Card, t: Target| {
            let (mut memory, mut edid) = (Vram::default(), [0; 256]);
            light_up(&rom, io, &mut memory, &mut edid, t, painted)
                .err()
                .map(|fault| (fault.stage, fault.status, fault.channel))
        };

        // Invalid head/sor/link/aux/i2c targets fail closed before touching hardware.
        for bad in [
            Target {
                head: 4,
                ..target(Output::Dp(PORT), VRAM)
            },
            target(Output::Dp(DpPort { sor: 4, ..PORT }), VRAM),
            target(Output::Dp(DpPort { link: 0, ..PORT }), VRAM),
            target(
                Output::Dp(DpPort {
                    aux_port: 4,
                    ..PORT
                }),
                VRAM,
            ),
            target(
                Output::Tmds(TmdsPort {
                    link_mask: 0,
                    ..TMDS
                }),
                VRAM,
            ),
            target(
                Output::Tmds(TmdsPort {
                    i2c_port: 10,
                    ..TMDS
                }),
                VRAM,
            ),
        ] {
            let mut io = Card::new(2, 1, false);
            assert_eq!(
                run(&mut io, bad),
                Some((Stage::Monitor, INVALID_ARGUMENT, None))
            );
        }

        let mut io = Card::new(2, 1, false);
        io.edid[0] = 1;
        assert_eq!(
            run(&mut io, target(Output::Dp(PORT), VRAM)),
            Some((Stage::Monitor, INVALID_DATA, None))
        );
        assert_eq!(
            run(
                &mut Card::new(2, 1, false),
                target(Output::Dp(PORT), (0x0100_0000, 0x1_0000))
            ),
            Some((Stage::Memory, NO_MEMORY, None))
        );
        let mut io = Card::new(2, 1, false);
        io.needs_swing = 4;
        assert_eq!(
            run(&mut io, target(Output::Dp(PORT), VRAM)),
            Some((Stage::Training, gk104_dp::STATUS_TRAINING_FAILED, None))
        );
        let mut io = Card::new(2, 1, false);
        io.reject = true;
        assert_eq!(
            run(&mut io, target(Output::Dp(PORT), VRAM)),
            Some((Stage::Supervisor, INVALID_DATA, Some([0x1414, 0, 0])))
        );
        // Post-training failure runs DP disable script (mark 4 at 0x61_0110) and masks IRQs.
        assert_eq!(io.regs.get(&0x61_0110), Some(&4));
        assert_eq!(io.regs.get(&NV_PDISP_CHANNEL_INTR_EN), Some(&0));
        assert_eq!(io.regs.get(&NV_PDISP_DSI_RM_INTR_EN0_SV), Some(&0));

        // Early PRI fault during supervisor polling still masks both IRQ enables.
        let mut fault_io = Card::new(2, 1, false);
        fault_io.fault_sv_ack = true;
        assert_eq!(
            run(&mut fault_io, target(Output::Dp(PORT), VRAM)),
            Some((Stage::Supervisor, INVALID_STATE, None))
        );
        assert_eq!(fault_io.regs.get(&NV_PDISP_CHANNEL_INTR_EN), Some(&0));
        assert_eq!(fault_io.regs.get(&NV_PDISP_DSI_RM_INTR_EN0_SV), Some(&0));

        // Failure inside `init_display` still runs `quiesce_evo` (disabling active SV IRQ).
        let mut init_fail_io = Card::new(2, 1, false);
        init_fail_io.regs.insert(NV_PDISP_DSI_RM_INTR_EN0_SV, 0x307);
        init_fail_io.regs.insert(NV_PDISP_OUTPUTS, 0xbadf_1100);
        assert_eq!(
            run(&mut init_fail_io, target(Output::Dp(PORT), VRAM)),
            Some((Stage::Engine, INVALID_STATE, None))
        );
        assert_eq!(
            init_fail_io.regs.get(&NV_PDISP_DSI_RM_INTR_EN0_SV),
            Some(&0)
        );
    }

    #[test]
    fn tmds_ddc_protocol_limits_and_link_health_helpers() {
        let mut card = Card::tmds(0, 1, 2, false);
        let mut edid = [0; 256];
        let detailed = ddc_monitor_mode(&mut card, 2, &mut edid).unwrap();
        assert_eq!(
            (
                detailed.mode.hactive,
                detailed.mode.vactive,
                detailed.mode.pixel_clock_khz
            ),
            (1920, 1200, 154_000)
        );
        // Invalid I2C port fails fast with INVALID_ARGUMENT (zero retry delays).
        card.delays.clear();
        assert_eq!(
            ddc_monitor_mode(&mut card, 10, &mut [0; 256]),
            Err(INVALID_ARGUMENT)
        );
        assert!(card.delays.is_empty());
        // Empty bus reports OBJECT_NOT_FOUND; corrupt EDID reports INVALID_DATA.
        assert_eq!(
            ddc_monitor_mode(&mut card, 3, &mut [0; 256]),
            Err(OBJECT_NOT_FOUND)
        );
        card.ddc.as_mut().unwrap().edid[20] ^= 1;
        assert_eq!(
            ddc_monitor_mode(&mut card, 2, &mut [0; 256]),
            Err(INVALID_DATA)
        );

        let tmds = |link_mask| Output::Tmds(TmdsPort { link_mask, ..TMDS });
        assert_eq!(
            tmds(1).protocol(154_000),
            Some(m917d::SOR_PROTO_SINGLE_TMDS_A)
        );
        assert_eq!(
            tmds(3).protocol(154_000),
            Some(m917d::SOR_PROTO_SINGLE_TMDS_A)
        );
        assert_eq!(
            tmds(2).protocol(154_000),
            Some(m917d::SOR_PROTO_SINGLE_TMDS_B)
        );
        assert_eq!(tmds(3).protocol(165_000), Some(m917d::SOR_PROTO_DUAL_TMDS));
        assert_eq!(tmds(3).protocol(340_000), Some(m917d::SOR_PROTO_DUAL_TMDS));
        // >340 MHz HDMI 2.0 is rejected on GK104 (no SCDC).
        assert_eq!(tmds(3).protocol(340_001), None);
        assert_eq!(tmds(1).protocol(165_000), None);
        assert_eq!(tmds(0).protocol(154_000), None);
        assert_eq!(
            Output::Dp(PORT).protocol(241_500),
            Some(m917d::SOR_PROTO_DP_A)
        );

        // Single-link TMDS rejects a 241.5 MHz mode at Stage::Submit.
        let mut vram = Vram::default();
        let mut card = Card::tmds(0, 1, 2, false);
        let mut high_edid = wuxga_edid();
        high_edid[54..56].copy_from_slice(&24_150u16.to_le_bytes());
        let sum = high_edid[..127]
            .iter()
            .fold(0u8, |sum, &b| sum.wrapping_add(b));
        high_edid[127] = 0u8.wrapping_sub(sum);
        card.ddc.as_mut().unwrap().edid[..128].copy_from_slice(&high_edid);
        let fault = light_up(
            &full_board(),
            &mut card,
            &mut vram,
            &mut [0; 256],
            target(Output::Tmds(TMDS), VRAM),
            painted,
        )
        .err()
        .expect("refused");
        assert_eq!((fault.stage, fault.status), (Stage::Submit, NOT_SUPPORTED));

        // HPD and link-training health helpers.
        struct Stat(u32);
        impl RegisterIo for Stat {
            fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
                Ok(self.0)
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                panic!("hotplug check must not write");
            }
        }
        assert!(dp_still_attached(&mut Stat(0x1000_0000), 1));
        assert!(!dp_still_attached(&mut Stat(0), 1));
        assert!(dp_still_attached(&mut Stat(u32::MAX), 1));
        assert!(dp_still_attached(&mut Stat(0), 9));

        assert!(link_trained(0x01_7777, 4));
        assert!(link_trained(0x00_0007, 1));
        assert!(!link_trained(0x01_7737, 4));
        assert!(!link_trained(0x00_7777, 4));
        assert!(!link_trained(0, 4));

        struct Dead;
        impl RegisterIo for Dead {
            fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
                Err(OBJECT_NOT_FOUND)
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                Err(OBJECT_NOT_FOUND)
            }
        }
        assert!(!dp_link_lost(&mut Dead, 1, 4, |_| {}));
    }
}
