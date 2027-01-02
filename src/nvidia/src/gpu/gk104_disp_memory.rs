//! VRAM layout and CPU write helpers for GK104 display scanout: block
//! placement, `PRAMIN` window writes/reads via [`crate::mmu::pramin`], optional
//! write-combined `BAR1` fast path, and test-pattern/damage blitting.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! The caller owns the VRAM range and must hold whatever serializes other users
//! of the `PRAMIN` window (`NV_PBUS_BAR0_WINDOW`) across each call.

use nv_rs_abi::NvStatus;

use crate::le;
use crate::mmu::bar1_setup::{BAR1_BLOCK, BAR1_BLOCK_ENABLE};
use crate::mmu::pramin;
use crate::rmapi::status::INVALID_ARGUMENT;

use super::bar0_poll::{is_pri_fault_word, read32_checked};
use super::gk104_disp_channel::{DisplayMemory, INSTANCE_BYTES, PUSH_BYTES};
use super::registers::RegisterIo;

/// PFIFO's record of the last MMU fault of fault unit 4 (BAR1): instance block,
/// virtual address low and high, and status (`nouveau` `gk104_fifo_intr_fault`:
/// `0x2800 + unit * 0x10`). Nothing clears it, so a change between two reads
/// signals a new fault.
pub const BAR1_FAULT: u32 = 0x2800 + 4 * 0x10;

/// Linear scanout pitch and framebuffer start alignment.
const PITCH_ALIGN: u32 = 0x100;
const FRAMEBUFFER_ALIGN: u64 = 0x1_0000;
/// GK104 PRAMIN and EVO instance/pushbuffer addressing ceiling (40-bit VRAM).
const VRAM_40BIT_LIMIT: u64 = 1u64 << 40;
/// Bytes of one test-picture row written per window operation.
const SPAN: usize = 256;

/// Where the display blocks sit inside a VRAM region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayLayout {
    pub instance: u64,
    pub push: u64,
    pub framebuffer: u64,
    /// Original buffer-0 address so [`Self::buffer`] round-trips `buffer(1).buffer(0)`.
    first: u64,
    /// A second framebuffer of the same size when it fits, allowing off-screen
    /// drawing and vblank page flips.
    pub second: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
}

impl DisplayLayout {
    /// Lays out an instance block, a push buffer, and one XRGB8888 framebuffer
    /// in `bytes` of VRAM at `base` (within GK104's 40-bit VRAM addressing
    /// ceiling), and a second framebuffer (`second`) when it fits. Returns
    /// `None` when not even one fits.
    pub fn plan(base: u64, bytes: u64, width: u32, height: u32) -> Option<Self> {
        if base == 0
            || base >= VRAM_40BIT_LIMIT
            || width == 0
            || height == 0
            || width > 4096
            || height > 4096
        {
            return None;
        }
        let align = |value: u64, to: u64| value.checked_add(to - 1).map(|v| v & !(to - 1));
        let instance = align(base, INSTANCE_BYTES)?;
        let push = instance.checked_add(INSTANCE_BYTES)?;
        let framebuffer = align(push.checked_add(PUSH_BYTES)?, FRAMEBUFFER_ALIGN)?;
        let pitch = (width * 4).next_multiple_of(PITCH_ALIGN);
        let mut layout = Self {
            instance,
            push,
            framebuffer,
            first: framebuffer,
            second: None,
            width,
            height,
            pitch,
        };
        let limit = base.checked_add(bytes)?.min(VRAM_40BIT_LIMIT);
        let end = framebuffer.checked_add(layout.framebuffer_bytes())?;
        if end > limit {
            return None;
        }
        layout.second = align(end, FRAMEBUFFER_ALIGN).and_then(|second| {
            second
                .checked_add(layout.framebuffer_bytes())
                .filter(|&second_end| second_end <= limit)
                .map(|_| second)
        });
        Some(layout)
    }

    /// End of the last framebuffer: the picture memory the display must be
    /// allowed to read.
    pub fn end(&self) -> u64 {
        self.second
            .unwrap_or(self.first)
            .saturating_add(self.framebuffer_bytes())
    }

    /// The layout with framebuffer `index` (0 or 1) as the one to draw in.
    pub fn buffer(&self, index: u8) -> Self {
        Self {
            framebuffer: if index == 0 {
                self.first
            } else {
                self.second.unwrap_or(self.first)
            },
            ..*self
        }
    }

    pub fn framebuffer_bytes(&self) -> u64 {
        u64::from(self.pitch) * u64::from(self.height)
    }
}

/// Part of a framebuffer, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// The whole framebuffer of `layout`.
    pub const fn full(layout: &DisplayLayout) -> Self {
        Self {
            x: 0,
            y: 0,
            width: layout.width,
            height: layout.height,
        }
    }

    /// The smallest rectangle holding both (copying more than needed is
    /// harmless). Empty rectangles act as the identity element, and coordinates
    /// saturate rather than overflow.
    pub fn union(self, other: Self) -> Self {
        if self.width == 0 || self.height == 0 {
            return other;
        }
        if other.width == 0 || other.height == 0 {
            return self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self
            .x
            .saturating_add(self.width)
            .max(other.x.saturating_add(other.width));
        let bottom = self
            .y
            .saturating_add(self.height)
            .max(other.y.saturating_add(other.height));
        Self {
            x,
            y,
            width: right - x,
            height: bottom - y,
        }
    }
}

const BLACK_BAR: usize = 7;

/// One span of each bar colour, kept as data so drawing needs no buffer
/// (filling one at run time would emit a `memset` call).
static BAR_SPANS: [[u8; SPAN]; 8] = bar_spans([
    0x00ff_ffff,
    0x00ff_ff00,
    0x0000_ffff,
    0x0000_ff00,
    0x00ff_00ff,
    0x00ff_0000,
    0x0000_00ff,
    0x0000_0000,
]);

const fn bar_spans(colors: [u32; 8]) -> [[u8; SPAN]; 8] {
    let mut spans = [[0u8; SPAN]; 8];
    let mut bar = 0;
    while bar < 8 {
        let mut i = 0;
        while i < SPAN {
            spans[bar][i] = (colors[bar] >> ((i % 4) * 8)) as u8;
            i += 1;
        }
        bar += 1;
    }
    spans
}

struct Registers<'a, R: RegisterIo>(&'a mut R);

impl<R: RegisterIo> pramin::Registers for Registers<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if offset == pramin::WINDOW {
            read32_checked(self.0, offset)
        } else {
            self.0.read32(offset)
        }
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}

fn pramin_status(e: pramin::Error) -> NvStatus {
    match e {
        pramin::Error::Register(status) => status,
        _ => INVALID_ARGUMENT,
    }
}

fn validate_layout_geometry(layout: &DisplayLayout) -> Result<(), NvStatus> {
    let min_pitch = u64::from(layout.width) * 4;
    if (layout.framebuffer & 3) != 0
        || (layout.pitch & 3) != 0
        || u64::from(layout.pitch) < min_pitch
    {
        return Err(INVALID_ARGUMENT);
    }
    Ok(())
}

/// VRAM access through the `PRAMIN` window, which is observed and restored on
/// every call via [`pramin::Window`]. A restore that fails stays pending and is
/// completed before the next call looks at the window.
pub struct PraminMemory<R: RegisterIo> {
    io: R,
    window: pramin::Window,
}

impl<R: RegisterIo> PraminMemory<R> {
    pub const fn new(io: R) -> Self {
        Self {
            io,
            window: pramin::Window::new(),
        }
    }

    /// Reads a BAR0 register through the same access as the window.
    pub fn register(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.io.read32(offset)
    }

    fn with_window(
        &mut self,
        op: impl FnOnce(&mut pramin::Window, &mut Registers<'_, R>) -> Result<(), pramin::Error>,
    ) -> Result<(), NvStatus> {
        // Finish an earlier restore before observing the window: otherwise the
        // window's changed base would be taken as the one to put back.
        {
            let mut registers = Registers(&mut self.io);
            self.window.recover(&mut registers).map_err(pramin_status)?;
        }
        let raw = read32_checked(&mut self.io, pramin::WINDOW)?;
        self.window.observe_window(raw).map_err(pramin_status)?;
        let mut registers = Registers(&mut self.io);
        let result = op(&mut self.window, &mut registers);
        if result.is_err() {
            // Put the window back; the original failure is what matters. If this
            // fails too, the restore stays pending for the next call.
            crate::discard::status(self.window.recover(&mut registers));
        }
        result.map_err(pramin_status)
    }

    /// Reads the 4-byte-aligned word at VRAM `address` through `pramin::Window`.
    pub fn read32(&mut self, address: u64) -> Result<u32, NvStatus> {
        let mut word = [0u8; 4];
        self.with_window(|window, registers| window.read(registers, address, &mut word))?;
        Ok(le::idx::u32(&word, 0))
    }

    /// Writes `bytes` (non-empty, a multiple of four) at 4-byte-aligned VRAM `address`.
    pub fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), NvStatus> {
        self.with_window(|window, registers| window.write(registers, address, bytes))
    }
}

impl<R: RegisterIo> VramWriter for PraminMemory<R> {
    fn get32(&mut self, address: u64) -> Result<u32, NvStatus> {
        self.read32(address)
    }

    fn put(&mut self, address: u64, bytes: &[u8]) -> Result<(), NvStatus> {
        self.write(address, bytes)
    }
}

/// CPU writes of picture data to VRAM, however they reach it.
pub trait VramWriter {
    /// Writes `bytes` (non-empty, a multiple of four) at 4-byte-aligned VRAM `address`.
    fn put(&mut self, address: u64, bytes: &[u8]) -> Result<(), NvStatus>;

    /// Drains any buffered/write-combined CPU writes so subsequent `PRAMIN`
    /// readbacks or display scanout observe them. Callers using write-combined
    /// BAR1 mappings should call `flush` before triggering scanout/page flips.
    fn flush(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }

    /// Reads the word at VRAM `address` (e.g. reading back display notifier words).
    fn get32(&mut self, _address: u64) -> Result<u32, NvStatus> {
        Err(INVALID_ARGUMENT)
    }

    /// Eight vertical colour bars: white, yellow, cyan, green, magenta, red,
    /// blue, black.
    fn draw_color_bars(&mut self, layout: &DisplayLayout) -> Result<(), NvStatus> {
        validate_layout_geometry(layout)?;
        let width = u64::from(layout.width);
        for (bar, span) in BAR_SPANS.iter().enumerate() {
            // The pixels `x` with `x * 8 / width == bar`.
            let first = ((bar as u64) * width).div_ceil(8) as usize;
            let end = (((bar + 1) as u64) * width).div_ceil(8) as usize;
            self.fill_columns(layout, first, end, span)?;
        }
        Ok(())
    }

    /// Paints the whole picture black.
    fn clear(&mut self, layout: &DisplayLayout) -> Result<(), NvStatus> {
        self.fill_columns(layout, 0, layout.width as usize, &BAR_SPANS[BLACK_BAR])
    }

    /// Repeats `span` over every row of the pixel columns `first..end`.
    fn fill_columns(
        &mut self,
        layout: &DisplayLayout,
        first: usize,
        end: usize,
        span: &[u8; SPAN],
    ) -> Result<(), NvStatus> {
        validate_layout_geometry(layout)?;
        if end > layout.width as usize {
            return Err(INVALID_ARGUMENT);
        }
        for x in (first..end).step_by(SPAN / 4) {
            let bytes = (end - x).min(SPAN / 4) * 4;
            let x_bytes = u64::try_from(x)
                .ok()
                .and_then(|px| px.checked_mul(4))
                .ok_or(INVALID_ARGUMENT)?;
            // Every row is the same, so one span serves the whole column.
            for row in 0..layout.height {
                let row_off = u64::from(row) * u64::from(layout.pitch);
                let at = layout
                    .framebuffer
                    .checked_add(row_off)
                    .and_then(|v| v.checked_add(x_bytes))
                    .ok_or(INVALID_ARGUMENT)?;
                self.put(at, &span[..bytes])?;
            }
        }
        Ok(())
    }

    /// Copies `rect` of `source`, a whole XRGB8888 picture with rows `pitch`
    /// bytes apart, to the same place in the framebuffer. The rectangle is
    /// clipped to the picture; nothing is written if `source` or `pitch` is
    /// invalid.
    fn blit(
        &mut self,
        layout: &DisplayLayout,
        source: &[u8],
        pitch: usize,
        rect: Rect,
    ) -> Result<(), NvStatus> {
        validate_layout_geometry(layout)?;
        if layout.width == 0 || layout.height == 0 {
            return Err(INVALID_ARGUMENT);
        }
        // Validate full declared source picture geometry up front so a narrow
        // damage rect cannot slip past an undersized pitch or truncated source.
        let full_row_bytes = usize::try_from(layout.width)
            .ok()
            .and_then(|w| w.checked_mul(4))
            .ok_or(INVALID_ARGUMENT)?;
        if pitch < full_row_bytes {
            return Err(INVALID_ARGUMENT);
        }
        let full_last_row = usize::try_from(layout.height - 1).map_err(|_| INVALID_ARGUMENT)?;
        let min_source = full_last_row
            .checked_mul(pitch)
            .and_then(|at| at.checked_add(full_row_bytes));
        if min_source.is_none_or(|need| need > source.len()) {
            return Err(INVALID_ARGUMENT);
        }
        let width = rect.width.min(layout.width.saturating_sub(rect.x)) as usize;
        let height = rect.height.min(layout.height.saturating_sub(rect.y)) as usize;
        if width == 0 || height == 0 {
            return Ok(());
        }
        let (x, y) = (rect.x as usize, rect.y as usize);
        let x_bytes = x.checked_mul(4).ok_or(INVALID_ARGUMENT)?;
        let row_bytes = width.checked_mul(4).ok_or(INVALID_ARGUMENT)?;
        for row in y..y + height {
            let from = row * pitch + x_bytes;
            let bytes = source.get(from..from + row_bytes).ok_or(INVALID_ARGUMENT)?;
            let row_off = (row as u64) * u64::from(layout.pitch);
            let at = layout
                .framebuffer
                .checked_add(row_off)
                .and_then(|v| v.checked_add(x_bytes as u64))
                .ok_or(INVALID_ARGUMENT)?;
            self.put(at, bytes)?;
        }
        Ok(())
    }
}

/// A write-combined CPU mapping of part of BAR1, written at offsets relative to
/// its start.
pub trait WcWindow {
    fn write_wc(&mut self, offset: u64, bytes: &[u8]) -> Result<(), NvStatus>;

    /// Drains CPU write-combining buffers / posts prior `write_wc` writes to
    /// VRAM (e.g., `sfence` / BAR0 flush) before `PRAMIN` readback or scanout.
    fn flush_wc(&mut self) -> Result<(), NvStatus>;
}

/// VRAM `[base, base + len)` as the write-combined BAR1 mapping `writer` shows it.
pub struct WcRegion<W: WcWindow> {
    pub base: u64,
    pub len: u64,
    pub writer: W,
}

/// Window memory that sends picture data through BAR1 when it can: BAR1 is a
/// plain mirror of VRAM only while no address space is bound to it (or while a
/// verified identity address space is bound), so every write checks hardware
/// first and falls back to the `PRAMIN` window otherwise. Instance blocks and
/// the push buffer always use `PRAMIN`.
///
/// Caller contract: the caller must serialize any changes to `NV_PBUS_BAR1_BLOCK`
/// across `put()` (checking `bar1_is_identity()` + `write_wc()`) and `flush()`,
/// and invoke [`VramWriter::flush`] before display scanout or page flips (since
/// `CoreChannel::kick`'s `UFLUSH_FB_FLUSH` only guarantees `PRAMIN` pushbuffer
/// ordering). [`VramWriter::get32`] flushes any pending WC writes automatically
/// before reading back through `PRAMIN`.
pub struct FastMemory<R: RegisterIo, W: WcWindow> {
    window: PraminMemory<R>,
    wc: Option<WcRegion<W>>,
    wc_bytes: u64,
    wc_dirty: bool,
    /// `BAR1_BLOCK` value of a bound address space that maps the display range
    /// one to one (e.g. a compute BAR1 page-table identity mapping), if any.
    identity_block: Option<u32>,
}

impl<R: RegisterIo, W: WcWindow> FastMemory<R, W> {
    pub const fn new(
        window: PraminMemory<R>,
        wc: Option<WcRegion<W>>,
        identity_block: Option<u32>,
    ) -> Self {
        Self {
            window,
            wc,
            wc_bytes: 0,
            wc_dirty: false,
            identity_block,
        }
    }

    /// Bytes of picture data that went through BAR1 since this was made.
    pub const fn wc_bytes(&self) -> u64 {
        self.wc_bytes
    }

    #[cfg(test)]
    fn io_mut(&mut self) -> &mut R {
        &mut self.window.io
    }

    /// The four BAR1 MMU fault words, or `None` when the registers cannot be
    /// read or indicate a lost card / PRI fault across all words.
    pub fn bar1_fault(&mut self) -> Option<[u32; 4]> {
        let mut words = [0u32; 4];
        for (i, word) in words.iter_mut().enumerate() {
            *word = self.window.register(BAR1_FAULT + 4 * i as u32).ok()?;
        }
        (!words.iter().all(|&w| is_pri_fault_word(w))).then_some(words)
    }

    /// Whether BAR1 offsets are VRAM addresses right now: no address space is
    /// bound, or the bound one is exactly the verified identity block. A read
    /// error or PRI fault fails closed (`false`).
    fn bar1_is_identity(&mut self) -> bool {
        let identity = self.identity_block;
        read32_checked(&mut self.window.io, BAR1_BLOCK)
            .is_ok_and(|block| (block & BAR1_BLOCK_ENABLE) == 0 || Some(block) == identity)
    }
}

impl<R: RegisterIo, W: WcWindow> VramWriter for FastMemory<R, W> {
    fn flush(&mut self) -> Result<(), NvStatus> {
        if self.wc_dirty {
            if let Some(wc) = self.wc.as_mut() {
                wc.writer.flush_wc()?;
            }
            self.wc_dirty = false;
        }
        Ok(())
    }

    fn get32(&mut self, address: u64) -> Result<u32, NvStatus> {
        self.flush()?;
        self.window.read32(address)
    }

    fn put(&mut self, address: u64, bytes: &[u8]) -> Result<(), NvStatus> {
        let end = address
            .checked_add(bytes.len() as u64)
            .ok_or(INVALID_ARGUMENT)?;
        if bytes.is_empty()
            || (bytes.len() & 3) != 0
            || (address & 3) != 0
            || end > VRAM_40BIT_LIMIT
        {
            return Err(INVALID_ARGUMENT);
        }
        let inside = |wc: &WcRegion<W>| {
            let wc_end = wc.base.checked_add(wc.len)?;
            Some(address >= wc.base && end <= wc_end)
        };
        if self.wc.as_ref().and_then(inside) == Some(true) && self.bar1_is_identity() {
            if let Some(wc) = self.wc.as_mut() {
                // Mark dirty before invoking `write_wc` so a partial buffered
                // prefix remains pending for `flush()`/`get32()` on error.
                self.wc_dirty = true;
                wc.writer.write_wc(address - wc.base, bytes)?;
                self.wc_bytes = self.wc_bytes.saturating_add(bytes.len() as u64);
                return Ok(());
            }
        }
        self.flush()?;
        self.window.write(address, bytes)
    }
}

impl<R: RegisterIo, W: WcWindow> DisplayMemory for FastMemory<R, W> {
    fn write32(&mut self, address: u64, value: u32) -> Result<(), NvStatus> {
        self.flush()?;
        self.window.write32(address, value)
    }
}

impl<R: RegisterIo> DisplayMemory for PraminMemory<R> {
    fn write32(&mut self, address: u64, value: u32) -> Result<(), NvStatus> {
        let mut word = [0u8; 4];
        le::idx::put_u32(&mut word, 0, value);
        self.write(address, &word)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::vec;
    use std::vec::Vec;

    use super::*;
    use crate::rmapi::status::INVALID_STATE;

    /// Window register plus the VRAM behind it.
    #[derive(Default)]
    struct Card {
        window: u32,
        vram: BTreeMap<u64, u32>,
        /// `NV_PBUS_BAR1_BLOCK`, and whether reading it fails.
        block: u32,
        block_fails: bool,
        /// Writes that succeed before every later write fails, if set.
        fail_after: Option<usize>,
        /// Window read count and optional read index that returns a PRI fault.
        window_reads: usize,
        fault_window_read_at: Option<usize>,
        /// Optional shared event log to verify ordering between WC flushes and PRAMIN accesses.
        events: Option<Rc<RefCell<Vec<&'static str>>>>,
    }

    impl Card {
        fn at(&self, offset: u32) -> u64 {
            (u64::from(self.window & 0x00ff_ffff) << 16) + u64::from(offset - 0x70_0000)
        }
    }

    impl RegisterIo for &mut Card {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                pramin::WINDOW => {
                    self.window_reads += 1;
                    if self.fault_window_read_at == Some(self.window_reads) {
                        0xbadf_1100
                    } else {
                        self.window
                    }
                }
                BAR1_BLOCK if self.block_fails => return Err(NvStatus(0x0f)),
                BAR1_BLOCK => self.block,
                _ => {
                    if let Some(events) = &self.events {
                        events.borrow_mut().push("pramin_read");
                    }
                    self.vram.get(&self.at(offset)).copied().unwrap_or(0)
                }
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if let Some(left) = self.fail_after.as_mut() {
                if *left == 0 {
                    return Err(NvStatus(0x65));
                }
                *left -= 1;
            }
            if offset == pramin::WINDOW {
                self.window = value;
            } else {
                if let Some(events) = &self.events {
                    events.borrow_mut().push("pramin_write");
                }
                let at = self.at(offset);
                self.vram.insert(at, value);
            }
            Ok(())
        }
    }

    #[test]
    fn a_second_framebuffer_is_planned_when_it_fits_and_rectangles_merge() {
        // 48 MiB at 1920x1200: two buffers fit, and `end()` covers both.
        let layout = DisplayLayout::plan(16 << 20, 48 << 20, 1920, 1200).unwrap();
        let second = layout.second.expect("two buffers fit");
        assert_eq!(second % FRAMEBUFFER_ALIGN, 0);
        assert!(second >= layout.framebuffer + layout.framebuffer_bytes());
        assert_eq!(layout.end(), second + layout.framebuffer_bytes());
        assert!(layout.end() <= 64 << 20);
        assert_eq!(layout.buffer(0).framebuffer, layout.framebuffer);
        assert_eq!(layout.buffer(1).framebuffer, second);
        assert_eq!(layout.buffer(1).buffer(0), layout);
        assert_eq!(layout.buffer(1).end(), layout.end());

        // One 3840x2160 buffer fits, two do not: single-buffer fallback.
        let big = DisplayLayout::plan(16 << 20, 48 << 20, 3840, 2160).unwrap();
        assert_eq!(big.second, None);
        assert_eq!(big.end(), big.framebuffer + big.framebuffer_bytes());
        assert_eq!(big.buffer(1).framebuffer, big.framebuffer);
        assert_eq!(big.buffer(1).buffer(0), big);

        // Damage merges into its bounding box without overflowing.
        let a = Rect {
            x: 10,
            y: 20,
            width: 30,
            height: 5,
        };
        let b = Rect {
            x: 0,
            y: 40,
            width: 8,
            height: 8,
        };
        assert_eq!(
            a.union(b),
            Rect {
                x: 0,
                y: 20,
                width: 40,
                height: 28,
            }
        );
        assert_eq!(a.union(a), a);
        let empty = Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        assert_eq!(empty.union(a), a);
        assert_eq!(a.union(empty), a);
        let huge = Rect {
            x: 10,
            y: 2,
            width: u32::MAX,
            height: u32::MAX,
        };
        assert_eq!(
            a.union(huge),
            Rect {
                x: 10,
                y: 2,
                width: u32::MAX - 10,
                height: u32::MAX - 2,
            }
        );
        assert_eq!(
            Rect::full(&layout),
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1200,
            }
        );
    }

    #[test]
    fn layout_aligns_blocks_enforces_40bit_ceiling_and_refuses_small_regions() {
        let layout = DisplayLayout::plan(0x100_1000, 0x200_0000, 1920, 1200).unwrap();
        assert_eq!(
            (layout.instance, layout.push, layout.framebuffer),
            (0x101_0000, 0x102_0000, 0x103_0000)
        );
        assert_eq!(
            (layout.pitch, layout.framebuffer_bytes()),
            (7680, 9_216_000)
        );
        assert_eq!(DisplayLayout::plan(0x100_0000, 0x8e_0000, 1920, 1200), None);
        assert_eq!(DisplayLayout::plan(0, 0x200_0000, 640, 480), None);
        assert_eq!(
            DisplayLayout::plan(VRAM_40BIT_LIMIT, 0x200_0000, 640, 480),
            None
        );
        // Region right at the 40-bit ceiling fits one buffer without failing on optional second.
        let top_base = VRAM_40BIT_LIMIT - 0x3_0000;
        let top = DisplayLayout::plan(top_base, 0x3_0000, 64, 4).unwrap();
        assert_eq!(top.second, None);
        assert!(top.end() <= VRAM_40BIT_LIMIT);
    }

    #[test]
    fn pramin_writes_and_reads_restore_window_and_refuse_invalid_states() {
        let mut card = Card {
            window: 0x42,
            ..Card::default()
        };
        PraminMemory::new(&mut card)
            .write32(0x0123_fffc, 0xaabb_ccdd)
            .unwrap();
        assert_eq!(card.vram.get(&0x0123_fffc), Some(&0xaabb_ccdd));
        assert_eq!(card.window, 0x42);

        let got = PraminMemory::new(&mut card).read32(0x0123_fffc).unwrap();
        assert_eq!(got, 0xaabb_ccdd);
        assert_eq!(card.window, 0x42);

        // Unaligned or >= 40-bit addresses are refused on read32 without clobbering window.
        assert_eq!(
            PraminMemory::new(&mut card).read32(0x1002),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(
            PraminMemory::new(&mut card).read32(VRAM_40BIT_LIMIT),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(card.window, 0x42);

        // A window pointing at system memory belongs to someone else.
        card.window = 0x0200_0001;
        assert_eq!(
            PraminMemory::new(&mut card).write32(0x1000, 1),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(
            PraminMemory::new(&mut card).read32(0x1000),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(card.window, 0x0200_0001);

        // PRI fault on NV_PBUS_BAR0_WINDOW fails closed with INVALID_STATE.
        card.window = 0xbadf_1100;
        assert_eq!(
            PraminMemory::new(&mut card).read32(0x1000),
            Err(INVALID_STATE)
        );

        // A PRI fault on a later `pramin::Window` register read fails closed and
        // preserves the original window, while PRI-like VRAM payload words remain valid.
        let mut fault_card = Card {
            window: 0x42,
            fault_window_read_at: Some(2),
            ..Card::default()
        };
        assert_eq!(
            PraminMemory::new(&mut fault_card).write32(0x1234_0000, 1),
            Err(INVALID_STATE)
        );
        assert_eq!(fault_card.window, 0x42);

        let mut payload_card = Card {
            window: 0x42,
            ..Card::default()
        };
        payload_card.vram.insert(0x1000, 0xbadf_1100);
        payload_card.vram.insert(0x1004, 0xffff_ffff);
        assert_eq!(
            PraminMemory::new(&mut payload_card).read32(0x1000),
            Ok(0xbadf_1100)
        );
        assert_eq!(
            PraminMemory::new(&mut payload_card).read32(0x1004),
            Ok(0xffff_ffff)
        );
    }

    #[test]
    fn a_failed_window_restore_is_finished_before_the_next_window_is_observed() {
        let mut card = Card {
            window: 0x42,
            ..Card::default()
        };
        let mut memory = PraminMemory::new(&mut card);
        // Two window stores succeed, then the data store and the restore fail.
        memory.io.fail_after = Some(2);
        assert!(memory.write32(0x1234_0000, 1).is_err());
        assert_eq!(memory.io.window, 0x1234);

        // The next call restores 0x42 first, so its write lands in the right window
        // and the window is left at 0x42, not at 0x1234.
        memory.io.fail_after = None;
        memory.write32(0x0010_0000, 2).unwrap();
        assert_eq!(memory.io.window, 0x42);
        assert_eq!(memory.io.vram.get(&0x0010_0000), Some(&2));
    }

    #[test]
    fn color_bars_fill_every_row() {
        let layout = DisplayLayout::plan(0x100_0000, 0x100_0000, 80, 2).unwrap();
        let mut card = Card::default();
        PraminMemory::new(&mut card)
            .draw_color_bars(&layout)
            .unwrap();
        for row in 0..2u64 {
            let pixel = |x: u64| card.vram[&(layout.framebuffer + row * 512 + x * 4)];
            assert_eq!(
                [pixel(0), pixel(10), pixel(50), pixel(79)],
                [0xff_ffff, 0xff_ff00, 0xff_0000, 0]
            );
        }
        // Nothing past the last pixel of a row.
        assert!(!card.vram.contains_key(&(layout.framebuffer + 80 * 4)));

        PraminMemory::new(&mut card).clear(&layout).unwrap();
        assert!(card.vram.values().all(|&pixel| pixel == 0));
    }

    #[test]
    fn blit_copies_only_the_clipped_rectangle() {
        let layout = DisplayLayout::plan(0x100_0000, 0x100_0000, 80, 4).unwrap();
        // A source with its own, wider pitch; each pixel names its position.
        let pitch = 400;
        let mut source = vec![0u8; pitch * 4];
        for y in 0..4u32 {
            for x in 0..80u32 {
                let at = y as usize * pitch + x as usize * 4;
                source[at..at + 4].copy_from_slice(&(y << 16 | x).to_le_bytes());
            }
        }
        let rect = Rect {
            x: 78,
            y: 2,
            width: 10,
            height: u32::MAX,
        };
        let mut card = Card::default();
        PraminMemory::new(&mut card)
            .blit(&layout, &source, pitch, rect)
            .unwrap();
        let row = |y: u64| layout.framebuffer + y * u64::from(layout.pitch);
        let expected: BTreeMap<u64, u32> = [(2, 78), (2, 79), (3, 78), (3, 79)]
            .into_iter()
            .map(|(y, x)| (row(y) + x * 4, (y << 16 | x) as u32))
            .collect();
        assert_eq!(card.vram, expected);

        // Short source or undersized pitch writes nothing, even for a narrow
        // damage rect at the origin; valid source with outside rect is Ok(()).
        let mut card = Card::default();
        let mut memory = PraminMemory::new(&mut card);
        let origin_pixel = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        assert_eq!(
            memory.blit(&layout, &source[..pitch * 3], pitch, origin_pixel),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(
            memory.blit(&layout, &source, 316, origin_pixel),
            Err(INVALID_ARGUMENT)
        );
        let outside = Rect { x: 80, ..rect };
        assert_eq!(memory.blit(&layout, &source, pitch, outside), Ok(()));
        assert!(card.vram.is_empty());
    }

    /// A BAR1 mapping of VRAM from `base`, kept where the test can see it.
    #[derive(Clone, Default)]
    struct Mirror {
        data: Rc<RefCell<Vec<u8>>>,
        flushes: Rc<RefCell<usize>>,
        fail_write: Rc<RefCell<bool>>,
        fail_flush: Rc<RefCell<bool>>,
        events: Option<Rc<RefCell<Vec<&'static str>>>>,
    }

    impl WcWindow for Mirror {
        fn write_wc(&mut self, offset: u64, bytes: &[u8]) -> Result<(), NvStatus> {
            if *self.fail_write.borrow() {
                return Err(INVALID_STATE);
            }
            let mut data = self.data.borrow_mut();
            let at = offset as usize;
            data[at..at + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }

        fn flush_wc(&mut self) -> Result<(), NvStatus> {
            if *self.fail_flush.borrow() {
                return Err(INVALID_STATE);
            }
            if let Some(events) = &self.events {
                events.borrow_mut().push("flush");
            }
            *self.flushes.borrow_mut() += 1;
            Ok(())
        }
    }

    const MIRROR_BASE: u64 = 0x100_0000;
    const MIRROR_LEN: u64 = 0x20_0000;

    fn fast<'a>(card: &'a mut Card, mirror: &Mirror) -> FastMemory<&'a mut Card, Mirror> {
        mirror.data.borrow_mut().resize(MIRROR_LEN as usize, 0);
        FastMemory::new(
            PraminMemory::new(card),
            Some(WcRegion {
                base: MIRROR_BASE,
                len: MIRROR_LEN,
                writer: mirror.clone(),
            }),
            None,
        )
    }

    #[test]
    fn the_bar1_fault_words_are_four_registers_and_a_lost_card_reads_as_none() {
        struct Faults(u32);
        impl RegisterIo for Faults {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    o if o == BAR1_FAULT + 12 => self.0,
                    o if (BAR1_FAULT..BAR1_FAULT + 12).contains(&o) => 0,
                    _ => u32::MAX,
                })
            }

            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }
        let mut memory =
            FastMemory::<_, Mirror>::new(PraminMemory::new(Faults(0x8000_0042)), None, None);
        assert_eq!(memory.bar1_fault(), Some([0, 0, 0, 0x8000_0042]));

        struct Fixed(u32);
        impl RegisterIo for Fixed {
            fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
                Ok(self.0)
            }

            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }
        for bad in [u32::MAX, 0xbadf_1100] {
            let mut lost = FastMemory::<_, Mirror>::new(PraminMemory::new(Fixed(bad)), None, None);
            assert_eq!(lost.bar1_fault(), None);
        }
    }

    #[test]
    fn a_bound_identity_block_is_written_through_and_any_other_is_not() {
        let layout = DisplayLayout::plan(MIRROR_BASE, MIRROR_LEN, 80, 4).unwrap();
        let source = picture(80, 4);
        let rect = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 4,
        };
        let identity = BAR1_BLOCK_ENABLE | 0x1234;
        for (block, via_bar1) in [
            (identity, true),
            (identity + 1, false),
            (0, true),
            (0xbadf_1234, false),
        ] {
            let (mut card, mirror) = (Card::default(), Mirror::default());
            card.block = block;
            mirror.data.borrow_mut().resize(MIRROR_LEN as usize, 0);
            let mut memory = FastMemory::new(
                PraminMemory::new(&mut card),
                Some(WcRegion {
                    base: MIRROR_BASE,
                    len: MIRROR_LEN,
                    writer: mirror.clone(),
                }),
                Some(identity),
            );
            memory.blit(&layout, &source, 320, rect).unwrap();
            assert_eq!(memory.wc_bytes() > 0, via_bar1, "block {block:#x}");
        }
    }

    /// A picture whose pixel names its position.
    fn picture(width: u32, height: u32) -> Vec<u8> {
        let mut source = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let at = ((y * width + x) * 4) as usize;
                source[at..at + 4].copy_from_slice(&(y << 16 | x).to_le_bytes());
            }
        }
        source
    }

    #[test]
    fn a_picture_comes_out_the_same_whichever_way_each_band_went() {
        let layout = DisplayLayout::plan(MIRROR_BASE, MIRROR_LEN, 80, 4).unwrap();
        let source = picture(80, 4);
        let band = |y, height| Rect {
            x: 0,
            y,
            width: 80,
            height,
        };
        let (mut card, mirror) = (Card::default(), Mirror::default());

        // Reuse one FastMemory across the BAR1 binding change so identity is
        // verified per write rather than cached at construction.
        let mut memory = fast(&mut card, &mirror);
        memory.blit(&layout, &source, 320, band(0, 2)).unwrap();
        assert_eq!(memory.wc_bytes(), 2 * 320);
        memory.io_mut().block = BAR1_BLOCK_ENABLE | 0x1234;
        memory.blit(&layout, &source, 320, band(2, 2)).unwrap();
        assert_eq!(memory.wc_bytes(), 2 * 320);

        let mirrored = mirror.data.borrow();
        for y in 0..4u64 {
            for x in 0..80u64 {
                let want = (y << 16 | x) as u32;
                let at = layout.framebuffer + y * u64::from(layout.pitch) + x * 4;
                let seen = if y < 2 {
                    let i = (at - MIRROR_BASE) as usize;
                    u32::from_le_bytes(mirrored[i..i + 4].try_into().unwrap())
                } else {
                    card.vram[&at]
                };
                assert_eq!(seen, want, "pixel {x},{y}");
            }
        }
        // Nothing of rows 0-1 reached the window, nothing of 2-3 the mirror.
        assert!(card
            .vram
            .keys()
            .all(|&at| at >= layout.framebuffer + 2 * u64::from(layout.pitch)));
        let row2 = (layout.framebuffer + 2 * u64::from(layout.pitch) - MIRROR_BASE) as usize;
        assert!(mirrored[row2..row2 + 320].iter().all(|&b| b == 0));
    }

    #[test]
    fn only_the_mapped_region_and_only_with_a_readable_free_bar1_goes_through_it() {
        let mirror = Mirror::default();
        let mut card = Card::default();
        let mut memory = fast(&mut card, &mirror);
        // Inside, at the edges, and outside the region.
        memory.put(MIRROR_BASE, &[1, 0, 0, 0]).unwrap();
        memory
            .put(MIRROR_BASE + MIRROR_LEN - 4, &[2, 0, 0, 0])
            .unwrap();
        assert_eq!(memory.wc_bytes(), 8);
        // Misaligned / empty writes are refused consistently on the WC path.
        assert_eq!(
            memory.put(MIRROR_BASE + 2, &[1, 0, 0, 0]),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(memory.put(MIRROR_BASE, &[1, 0]), Err(INVALID_ARGUMENT));
        assert_eq!(memory.put(MIRROR_BASE, &[]), Err(INVALID_ARGUMENT));

        memory.put(MIRROR_BASE - 4, &[3, 0, 0, 0]).unwrap();
        memory.put(MIRROR_BASE + MIRROR_LEN, &[4, 0, 0, 0]).unwrap();
        // Straddling the end is not inside.
        memory
            .put(MIRROR_BASE + MIRROR_LEN - 4, &[5, 0, 0, 0, 6, 0, 0, 0])
            .unwrap();
        assert_eq!(memory.wc_bytes(), 8);
        // BASE-4, BASE+LEN-4 and BASE+LEN (written twice).
        assert_eq!(card.vram.len(), 3);

        // A BAR1 register that cannot be read counts as bound.
        card.block_fails = true;
        let mut memory = fast(&mut card, &mirror);
        memory.put(MIRROR_BASE + 8, &[7, 0, 0, 0]).unwrap();
        assert_eq!(memory.wc_bytes(), 0);
        assert_eq!(card.vram[&(MIRROR_BASE + 8)], 7);
    }

    #[test]
    fn fast_memory_flushes_wc_before_get32_and_enforces_40bit_ceiling() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let mirror = Mirror {
            events: Some(events.clone()),
            ..Mirror::default()
        };
        let mut card = Card {
            events: Some(events.clone()),
            ..Card::default()
        };
        card.vram.insert(MIRROR_BASE, 0x1234_5678);
        let mut memory = fast(&mut card, &mirror);

        // Reading without any WC writes does not invoke flush_wc.
        assert_eq!(memory.get32(MIRROR_BASE), Ok(0x1234_5678));
        assert_eq!(*mirror.flushes.borrow(), 0);
        assert_eq!(&*events.borrow(), &["pramin_read"]);
        events.borrow_mut().clear();

        // After a WC write, get32() flushes WC strictly BEFORE PRAMIN readback,
        // and a second get32() does not redundantly flush.
        memory.put(MIRROR_BASE, &[1, 0, 0, 0]).unwrap();
        assert_eq!(*mirror.flushes.borrow(), 0);
        assert_eq!(memory.get32(MIRROR_BASE), Ok(0x1234_5678));
        assert_eq!(*mirror.flushes.borrow(), 1);
        assert_eq!(&*events.borrow(), &["flush", "pramin_read"]);
        events.borrow_mut().clear();
        assert_eq!(memory.get32(MIRROR_BASE), Ok(0x1234_5678));
        assert_eq!(*mirror.flushes.borrow(), 1);
        assert_eq!(&*events.borrow(), &["pramin_read"]);
        events.borrow_mut().clear();

        // PRAMIN fallback in put() flushes pending WC writes BEFORE writing
        // through PRAMIN; a flush failure aborts before touching PRAMIN.
        memory.put(MIRROR_BASE, &[3, 0, 0, 0]).unwrap();
        *mirror.fail_flush.borrow_mut() = true;
        assert_eq!(
            memory.put(MIRROR_BASE - 4, &[4, 0, 0, 0]),
            Err(INVALID_STATE)
        );
        assert!(events.borrow().is_empty());
        *mirror.fail_flush.borrow_mut() = false;
        assert_eq!(memory.put(MIRROR_BASE - 4, &[4, 0, 0, 0]), Ok(()));
        // `pramin::Window::write` may issue a trailing posting read after the write;
        // verify `flush` runs strictly before the first PRAMIN write.
        assert_eq!(&events.borrow()[..2], &["flush", "pramin_write"]);
        assert_eq!(*mirror.flushes.borrow(), 2);
        events.borrow_mut().clear();

        // A failing write_wc() still leaves wc_dirty set so flush() drains any
        // buffered prefix during recovery.
        *mirror.fail_write.borrow_mut() = true;
        assert_eq!(
            memory.put(MIRROR_BASE + 4, &[5, 0, 0, 0]),
            Err(INVALID_STATE)
        );
        *mirror.fail_write.borrow_mut() = false;
        assert_eq!(memory.flush(), Ok(()));
        assert_eq!(*mirror.flushes.borrow(), 3);
        assert_eq!(&*events.borrow(), &["flush"]);

        // 40-bit VRAM ceiling is enforced on the WC path too.
        let high_mirror = Mirror::default();
        high_mirror.data.borrow_mut().resize(16, 0);
        let mut high_card = Card::default();
        let mut high_mem = FastMemory::new(
            PraminMemory::new(&mut high_card),
            Some(WcRegion {
                base: VRAM_40BIT_LIMIT - 8,
                len: 16,
                writer: high_mirror,
            }),
            None,
        );
        assert_eq!(high_mem.put(VRAM_40BIT_LIMIT - 4, &[1, 0, 0, 0]), Ok(()));
        assert_eq!(high_mem.wc_bytes(), 4);
        assert_eq!(
            high_mem.put(VRAM_40BIT_LIMIT - 4, &[1, 0, 0, 0, 2, 0, 0, 0]),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(
            high_mem.put(VRAM_40BIT_LIMIT, &[3, 0, 0, 0]),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(high_mem.wc_bytes(), 4);
    }
}
