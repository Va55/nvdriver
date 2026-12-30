//! Pure PRAMIN window-batching and sparse zero-run planners.
//!
//! Intended for the kernel RM API engine, which will turn a host-RAM golden GR
//! context shadow into window-batched BAR0 bulk-zero (`ZeroRun`) and non-zero
//! word-write (`WriteRun`) operations, and zero or verify-zero VRAM ranges with
//! one `NV_PBUS_BAR0_WINDOW` (`0x1700`) select per 64 KiB window.
//!
//! That integration has not happened yet: nothing outside this module's own tests
//! calls these planners, and none of them touches a register.

/// Size in bytes of a single `NV_PBUS_BAR0_WINDOW` PRAMIN window (64 KiB).
pub const PRAMIN_WINDOW_BYTES: u64 = 0x1_0000;

/// Bitmask for offsets within a 64 KiB PRAMIN window.
pub const PRAMIN_WINDOW_MASK: u64 = PRAMIN_WINDOW_BYTES - 1;

/// Largest address `NV_PBUS_BAR0_WINDOW` can select. Its `23:0` field is the
/// window base, so the last reachable byte address is `(1 << 40) - 1`; bits
/// `25:24` are the target select that `mmu::pramin` clears to pick VID_MEM, so a
/// larger value would retarget the window instead of moving it.
pub const PRAMIN_WINDOW_SELECTOR_MAX: u32 = 0x00ff_ffff;

/// Validation error returned when a PRAMIN plan's address or length is invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PraminPlanError {
    /// Physical address is not 4-byte aligned.
    Unaligned,
    /// Byte length or final address overflows `u64` or the 32-bit PRAMIN window selector.
    Overflow,
}

/// One operation emitted by [`PraminWritePlanner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PraminWriteOp {
    /// Program `NV_PBUS_BAR0_WINDOW` to `window` (emitted at most once per
    /// window transition).
    SelectWindow(u32),
    /// Bulk-zero `word_count` consecutive 32-bit words starting at `win_offset`
    /// inside the currently selected 64 KiB PRAMIN window.
    ///
    /// Always satisfies `word_count >= 1`, `win_offset & 3 == 0`, and
    /// `u64::from(win_offset) + u64::from(word_count) * 4 <= PRAMIN_WINDOW_BYTES`.
    ZeroRun { win_offset: u32, word_count: u32 },
    /// Write `word_count` consecutive non-zero 32-bit words from
    /// `words[start_word..start_word + word_count as usize]` starting at
    /// `win_offset` inside the currently selected 64 KiB PRAMIN window.
    ///
    /// Always satisfies `word_count >= 1`, `win_offset & 3 == 0`, and
    /// `u64::from(win_offset) + u64::from(word_count) * 4 <= PRAMIN_WINDOW_BYTES`.
    WriteRun {
        win_offset: u32,
        start_word: usize,
        word_count: u32,
    },
}

/// Pure, zero-allocation planner that converts `(dst_phys, words)` into a
/// stream of [`PraminWriteOp`]s with one window select per 64 KiB window and
/// contiguous zero/non-zero runs clipped to window boundaries.
#[derive(Debug, Clone)]
pub struct PraminWritePlanner<'a> {
    words: &'a [u32],
    dst_phys: u64,
    index: usize,
    current_window: Option<u32>,
}

impl<'a> PraminWritePlanner<'a> {
    /// Validates alignment and address-range bounds (overflow-safe, and against
    /// the 24-bit window address field, which caps the range at the 40-bit byte
    /// address `(1 << 40) - 1`) and constructs a planner for `words` targeted at
    /// `dst_phys`.
    pub fn new(dst_phys: u64, words: &'a [u32]) -> Result<Self, PraminPlanError> {
        if dst_phys & 3 != 0 {
            return Err(PraminPlanError::Unaligned);
        }
        let byte_len = (words.len() as u64)
            .checked_mul(4)
            .ok_or(PraminPlanError::Overflow)?;
        let end_phys = dst_phys
            .checked_add(byte_len)
            .ok_or(PraminPlanError::Overflow)?;
        if byte_len > 0 {
            let last_word_phys = end_phys - 4;
            if (last_word_phys >> 16) > u64::from(PRAMIN_WINDOW_SELECTOR_MAX) {
                return Err(PraminPlanError::Overflow);
            }
        }
        Ok(Self {
            words,
            dst_phys,
            index: 0,
            current_window: None,
        })
    }
}

impl Iterator for PraminWritePlanner<'_> {
    type Item = PraminWriteOp;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.words.len() {
            return None;
        }
        let addr = self.dst_phys + (self.index as u64) * 4;
        let window = (addr >> 16) as u32;
        debug_assert!(window <= PRAMIN_WINDOW_SELECTOR_MAX);
        if self.current_window != Some(window) {
            self.current_window = Some(window);
            return Some(PraminWriteOp::SelectWindow(window));
        }

        let win_offset = (addr & PRAMIN_WINDOW_MASK) as u32;
        let words_to_win_end = ((PRAMIN_WINDOW_BYTES as u32 - win_offset) / 4) as usize;
        let max_words = (self.words.len() - self.index).min(words_to_win_end);

        let start = self.index;
        let is_zero = self.words[start] == 0;
        let mut run = 1usize;
        while run < max_words && (self.words[start + run] == 0) == is_zero {
            run += 1;
        }
        self.index = start + run;

        if is_zero {
            Some(PraminWriteOp::ZeroRun {
                win_offset,
                word_count: run as u32,
            })
        } else {
            Some(PraminWriteOp::WriteRun {
                win_offset,
                start_word: start,
                word_count: run as u32,
            })
        }
    }
}

/// One window-aligned 32-bit word span inside a 64 KiB PRAMIN window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PraminWindowSpan {
    /// `NV_PBUS_BAR0_WINDOW` value (`phys >> 16`).
    pub window: u32,
    /// Byte offset inside the 64 KiB PRAMIN window (`phys & 0xffff`, 4-byte aligned).
    pub win_offset: u32,
    /// Number of 32-bit words (`1..=16384`), never crossing the window end.
    pub word_count: u32,
}

/// Splits a VRAM physical range `[phys, phys + bytes)` into 64 KiB PRAMIN
/// window spans covering `bytes.div_ceil(4)` 32-bit words (matching
/// `(0..bytes).step_by(4)`).
#[derive(Debug, Clone)]
pub struct PraminWindowSpanIter {
    cur_phys: u64,
    remaining_words: u64,
}

impl PraminWindowSpanIter {
    /// Validates alignment and bounds and constructs a window-span iterator.
    ///
    /// When `bytes == 0`, returns an empty iterator regardless of `phys`
    /// alignment (matching `(0..0).step_by(4)`). For `bytes > 0`, `phys` must
    /// be 4-byte aligned and the final 32-bit word must land inside the 24-bit
    /// window address field (`last_word >> 16 <= PRAMIN_WINDOW_SELECTOR_MAX`,
    /// i.e. below the 40-bit byte address `1 << 40`).
    pub fn new(phys: u64, bytes: u64) -> Result<Self, PraminPlanError> {
        if bytes == 0 {
            return Ok(Self {
                cur_phys: phys,
                remaining_words: 0,
            });
        }
        if phys & 3 != 0 {
            return Err(PraminPlanError::Unaligned);
        }
        let total_words = bytes.div_ceil(4);
        let byte_span = total_words
            .checked_mul(4)
            .ok_or(PraminPlanError::Overflow)?;
        let end_phys = phys
            .checked_add(byte_span)
            .ok_or(PraminPlanError::Overflow)?;
        let last_word_phys = end_phys - 4;
        if (last_word_phys >> 16) > u64::from(PRAMIN_WINDOW_SELECTOR_MAX) {
            return Err(PraminPlanError::Overflow);
        }
        Ok(Self {
            cur_phys: phys,
            remaining_words: total_words,
        })
    }
}

impl Iterator for PraminWindowSpanIter {
    type Item = PraminWindowSpan;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining_words == 0 {
            return None;
        }
        let window = (self.cur_phys >> 16) as u32;
        debug_assert!(window <= PRAMIN_WINDOW_SELECTOR_MAX);
        let win_offset = (self.cur_phys & PRAMIN_WINDOW_MASK) as u32;
        let words_to_win_end = (PRAMIN_WINDOW_BYTES - u64::from(win_offset)) / 4;
        let word_count = self.remaining_words.min(words_to_win_end);
        self.cur_phys += word_count * 4;
        self.remaining_words -= word_count;
        Some(PraminWindowSpan {
            window,
            win_offset,
            word_count: word_count as u32,
        })
    }
}

/// Verifies that every 32-bit word in `[phys, phys + bytes)` reads as `0`
/// through PRAMIN, saving `NV_PBUS_BAR0_WINDOW` once, selecting each 64 KiB
/// window once (with readback verification), reading all words in the window,
/// and restoring and verifying `NV_PBUS_BAR0_WINDOW` once at the end.
///
/// The restore is always attempted once `saved` has been read, even if a
/// window select, data read, or non-zero check fails. A restore that fails
/// afterwards never replaces that first error: the two are evaluated separately
/// and combined with `result.and(restore)`, so the first verification error
/// (selector readback mismatch or non-zero data word — both return `-5`) always
/// takes precedence over a subsequent restoration error.
///
/// Caller ownership contract: the caller must serialize every PRAMIN selector
/// access from this save through this restore, because the value written back is
/// the one read at entry. On `Err` the selector may be left on a window this
/// function selected, or on `saved` when only the restore verification failed,
/// so the caller must re-establish a known selector state before resuming any
/// dependent work.
pub fn verify_zero_pascal_with<RWin, WWin, RData>(
    phys: u64,
    bytes: u64,
    mut read_window: RWin,
    mut write_window: WWin,
    mut read_data: RData,
) -> Result<(), i32>
where
    RWin: FnMut() -> Option<u32>,
    WWin: FnMut(u32) -> Result<(), i32>,
    RData: FnMut(u32) -> Option<u32>,
{
    let spans = PraminWindowSpanIter::new(phys, bytes).map_err(|_| -22)?;
    let saved = read_window().ok_or(-5)?;
    let result = (|| {
        for span in spans {
            write_window(span.window)?;
            if read_window() != Some(span.window) {
                return Err(-5);
            }
            for i in 0..span.word_count {
                if read_data(span.win_offset + i * 4) != Some(0) {
                    return Err(-5);
                }
            }
        }
        Ok(())
    })();
    let restore = write_window(saved).and_then(|()| {
        if read_window() == Some(saved) {
            Ok(())
        } else {
            Err(-5)
        }
    });
    result.and(restore)
}

#[cfg(test)]
mod tests {
    extern crate alloc;
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    /// Applies a `PraminWritePlanner` stream into a byte-exact simulated VRAM
    /// array starting at `base_phys`, returning `(window_selects, zero_runs, write_runs)`.
    fn replay_plan(
        dst_phys: u64,
        words: &[u32],
        init_word: u32,
    ) -> (Vec<u32>, usize, usize, usize) {
        let mut vram = vec![init_word; words.len()];
        let planner = PraminWritePlanner::new(dst_phys, words).expect("valid plan");
        let mut current_window: Option<u32> = None;
        let mut selects = 0usize;
        let mut zero_runs = 0usize;
        let mut write_runs = 0usize;

        for op in planner {
            match op {
                PraminWriteOp::SelectWindow(win) => {
                    assert_ne!(current_window, Some(win), "redundant window select");
                    current_window = Some(win);
                    selects += 1;
                }
                PraminWriteOp::ZeroRun {
                    win_offset,
                    word_count,
                } => {
                    let win = current_window.expect("window selected before zero run");
                    assert!(word_count >= 1);
                    assert_eq!(win_offset & 3, 0);
                    assert!(
                        u64::from(win_offset) + u64::from(word_count) * 4 <= PRAMIN_WINDOW_BYTES
                    );
                    let start_phys = (u64::from(win) << 16) + u64::from(win_offset);
                    let start_idx = ((start_phys - dst_phys) / 4) as usize;
                    for slot in &mut vram[start_idx..start_idx + word_count as usize] {
                        *slot = 0;
                    }
                    zero_runs += 1;
                }
                PraminWriteOp::WriteRun {
                    win_offset,
                    start_word,
                    word_count,
                } => {
                    let win = current_window.expect("window selected before write run");
                    assert!(word_count >= 1);
                    assert_eq!(win_offset & 3, 0);
                    assert!(
                        u64::from(win_offset) + u64::from(word_count) * 4 <= PRAMIN_WINDOW_BYTES
                    );
                    let start_phys = (u64::from(win) << 16) + u64::from(win_offset);
                    let start_idx = ((start_phys - dst_phys) / 4) as usize;
                    assert_eq!(start_idx, start_word);
                    for i in 0..word_count as usize {
                        let w = words[start_word + i];
                        assert_ne!(w, 0, "WriteRun must contain only non-zero words");
                        vram[start_idx + i] = w;
                    }
                    write_runs += 1;
                }
            }
        }
        assert_eq!(
            vram.as_slice(),
            words,
            "replayed VRAM must match shadow bit-for-bit"
        );
        (vram, selects, zero_runs, write_runs)
    }

    #[test]
    fn empty_image_emits_no_ops() {
        let ops: Vec<_> = PraminWritePlanner::new(0x2_b78a_8000, &[])
            .unwrap()
            .collect();
        assert!(ops.is_empty());
    }

    #[test]
    fn all_zero_single_window_and_multi_window() {
        let single = vec![0u32; 1024];
        let (_, selects, zero_runs, write_runs) = replay_plan(0x2_b78a_8000, &single, 0xdead_beef);
        assert_eq!(selects, 1);
        assert_eq!(zero_runs, 1);
        assert_eq!(write_runs, 0);

        // 1.3 MiB-like all-zero image starting mid-window (0x2_b78a_8000 -> offset 0x8000)
        // 334,144 words = 1,336,576 bytes = 0x14_6500 bytes
        // Starts at window 0x2b78a + 0x8000 (0x8000 bytes left in first window)
        // Remaining: 0x13_e500 bytes = 19 full windows + 0xe500 tail = 21 windows total.
        let big = vec![0u32; 1_336_576 / 4];
        let (_, selects, zero_runs, write_runs) = replay_plan(0x2_b78a_8000, &big, 0xaaaa_5555);
        assert_eq!(selects, 21);
        assert_eq!(zero_runs, 21);
        assert_eq!(write_runs, 0);
    }

    #[test]
    fn all_nonzero_single_and_crossing_window() {
        let words: Vec<u32> = (1..=20_000).collect();
        let (_, selects, zero_runs, write_runs) = replay_plan(0x10_fff8, &words, 0);
        // Window 0x10: 2 words; Window 0x11: 16384 words; Window 0x12: 3614 words => 3 windows.
        assert_eq!(selects, 3);
        assert_eq!(zero_runs, 0);
        assert_eq!(write_runs, 3);
    }

    #[test]
    fn zero_run_crossing_64k_window_boundary() {
        // Starts 16 bytes (4 words) before window 0x11 boundary, 10 zero words total.
        let words = [0u32; 10];
        let ops: Vec<_> = PraminWritePlanner::new(0x10_fff0, &words)
            .unwrap()
            .collect();
        assert_eq!(
            ops,
            vec![
                PraminWriteOp::SelectWindow(0x10),
                PraminWriteOp::ZeroRun {
                    win_offset: 0xfff0,
                    word_count: 4,
                },
                PraminWriteOp::SelectWindow(0x11),
                PraminWriteOp::ZeroRun {
                    win_offset: 0x0,
                    word_count: 6,
                },
            ]
        );
        replay_plan(0x10_fff0, &words, 0x1234_5678);
    }

    #[test]
    fn nonzero_run_crossing_64k_window_boundary() {
        let words = [1u32, 2, 3, 4, 5];
        let ops: Vec<_> = PraminWritePlanner::new(0x10_fff8, &words)
            .unwrap()
            .collect();
        assert_eq!(
            ops,
            vec![
                PraminWriteOp::SelectWindow(0x10),
                PraminWriteOp::WriteRun {
                    win_offset: 0xfff8,
                    start_word: 0,
                    word_count: 2,
                },
                PraminWriteOp::SelectWindow(0x11),
                PraminWriteOp::WriteRun {
                    win_offset: 0x0,
                    start_word: 2,
                    word_count: 3,
                },
            ]
        );
        replay_plan(0x10_fff8, &words, 0);
    }

    #[test]
    fn run_ending_exactly_at_window_boundary() {
        // Case A: buffer ends right at 0x11_0000 -> no spurious SelectWindow(0x11).
        let exact_end = [0u32, 0, 7, 8];
        let ops: Vec<_> = PraminWritePlanner::new(0x10_fff0, &exact_end)
            .unwrap()
            .collect();
        assert_eq!(
            ops,
            vec![
                PraminWriteOp::SelectWindow(0x10),
                PraminWriteOp::ZeroRun {
                    win_offset: 0xfff0,
                    word_count: 2,
                },
                PraminWriteOp::WriteRun {
                    win_offset: 0xfff8,
                    start_word: 2,
                    word_count: 2,
                },
            ]
        );
        replay_plan(0x10_fff0, &exact_end, 0xffff_ffff);

        // Case B: zero run ends right at 0x11_0000, non-zero starts right at 0x11_0000.
        let split_at_boundary = [0u32, 0, 0, 0, 0xaa, 0xbb];
        let ops: Vec<_> = PraminWritePlanner::new(0x10_fff0, &split_at_boundary)
            .unwrap()
            .collect();
        assert_eq!(
            ops,
            vec![
                PraminWriteOp::SelectWindow(0x10),
                PraminWriteOp::ZeroRun {
                    win_offset: 0xfff0,
                    word_count: 4,
                },
                PraminWriteOp::SelectWindow(0x11),
                PraminWriteOp::WriteRun {
                    win_offset: 0x0,
                    start_word: 4,
                    word_count: 2,
                },
            ]
        );
        replay_plan(0x10_fff0, &split_at_boundary, 0x5555_5555);
    }

    #[test]
    fn sparse_alternating_runs_use_one_select_per_window() {
        let mut words = vec![0u32; 16_384];
        words[0] = 0x11;
        words[1] = 0x22;
        words[100] = 0x33;
        words[16_383] = 0x44;
        let (_, selects, zero_runs, write_runs) = replay_plan(0x20_0000, &words, 0x9999_9999);
        assert_eq!(selects, 1);
        assert_eq!(zero_runs, 2);
        assert_eq!(write_runs, 3);
    }

    #[test]
    fn odd_tail_word_counts_and_unaligned_window_start() {
        for len in [1usize, 3, 5, 63, 65, 16_383, 16_385] {
            let mut words = vec![0u32; len];
            words[0] = 1;
            words[len - 1] = 2;
            replay_plan(0x30_0004, &words, 0xdead_0000);
        }
    }

    #[test]
    fn planner_rejects_unaligned_and_overflowing_destinations() {
        assert!(PraminWritePlanner::new(0x1001, &[1]).is_err());
        assert!(PraminWritePlanner::new(0x1002, &[]).is_err());
        assert!(PraminWritePlanner::new(u64::MAX - 3, &[1]).is_err());
        // A selector past the 24-bit address field would reach bits 25:24, which
        // select the target rather than widening the window.
        assert!(PraminWritePlanner::new(1u64 << 48, &[1]).is_err());
        assert!(PraminWritePlanner::new(1u64 << 40, &[1]).is_err());
        assert!(PraminWritePlanner::new(
            ((u64::from(PRAMIN_WINDOW_SELECTOR_MAX) + 1) << 16) - 4,
            &[1, 2]
        )
        .is_err());
        // Last valid 32-bit word in the 40-bit PRAMIN address space:
        let max_valid = (u64::from(PRAMIN_WINDOW_SELECTOR_MAX) << 16) + 0xfffc;
        assert_eq!(max_valid, (1u64 << 40) - 4);
        let ops: Vec<_> = PraminWritePlanner::new(max_valid, &[0x42])
            .unwrap()
            .collect();
        assert_eq!(
            ops,
            vec![
                PraminWriteOp::SelectWindow(PRAMIN_WINDOW_SELECTOR_MAX),
                PraminWriteOp::WriteRun {
                    win_offset: 0xfffc,
                    start_word: 0,
                    word_count: 1,
                },
            ]
        );
        // One more word crosses the 24-bit window selector.
        assert!(PraminWritePlanner::new(max_valid, &[0x42, 0x43]).is_err());
        // No accepted plan may emit a selector that spills into the target bits.
        for count in 0..=2 {
            let selectors: Vec<u32> = PraminWritePlanner::new(max_valid, &vec![0x42; count])
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|op| match op {
                    PraminWriteOp::SelectWindow(w) => Some(w),
                    _ => None,
                })
                .collect();
            assert!(selectors.iter().all(|&w| w <= PRAMIN_WINDOW_SELECTOR_MAX));
        }
    }

    #[test]
    fn window_span_iter_handles_boundaries_and_odd_byte_tails() {
        // Empty span
        assert!(PraminWindowSpanIter::new(0x1000, 0)
            .unwrap()
            .next()
            .is_none());
        // Single 4 KiB page (USERD block)
        let page: Vec<_> = PraminWindowSpanIter::new(0x2_b700_3000, 0x1000)
            .unwrap()
            .collect();
        assert_eq!(
            page,
            vec![PraminWindowSpan {
                window: 0x2b700,
                win_offset: 0x3000,
                word_count: 1024,
            }]
        );
        // Crossing 64 KiB boundary with an odd byte tail (21 bytes => 6 words = 24 bytes)
        let odd_tail: Vec<_> = PraminWindowSpanIter::new(0x10_fff4, 21).unwrap().collect();
        assert_eq!(
            odd_tail,
            vec![
                PraminWindowSpan {
                    window: 0x10,
                    win_offset: 0xfff4,
                    word_count: 3,
                },
                PraminWindowSpan {
                    window: 0x11,
                    win_offset: 0x0,
                    word_count: 3,
                },
            ]
        );
        // Rejects unaligned phys for non-zero bytes, and window overflow: a
        // selector past the 24-bit address field would reach the target bits.
        assert!(PraminWindowSpanIter::new(0x1002, 4).is_err());
        assert!(PraminWindowSpanIter::new(1u64 << 48, 4).is_err());
        assert!(PraminWindowSpanIter::new(1u64 << 40, 4).is_err());
        // The last valid word sits at `(1 << 40) - 4` and selects 0x00ff_ffff.
        let spans: Vec<_> = PraminWindowSpanIter::new((1u64 << 40) - 4, 4)
            .unwrap()
            .collect();
        assert_eq!(
            spans,
            vec![PraminWindowSpan {
                window: PRAMIN_WINDOW_SELECTOR_MAX,
                win_offset: 0xfffc,
                word_count: 1,
            }]
        );
        assert!(PraminWindowSpanIter::new((1u64 << 40) - 4, 8).is_err());
    }

    #[test]
    fn verify_zero_pascal_batches_window_and_preserves_failure_semantics() {
        use core::cell::Cell;

        // 4 KiB page at 0x2_b700_3000: expect 1 save + 1 select write + 1 select read
        // + 1024 data reads + 1 restore write + 1 restore read.
        let saved_win = 0x1234u32;
        let target_win = 0x2b700u32;
        let cur_win = Cell::new(saved_win);
        let mut win_reads = 0usize;
        let mut win_writes = 0usize;
        let mut data_reads = 0usize;
        let res = verify_zero_pascal_with(
            0x2_b700_3000,
            0x1000,
            || {
                win_reads += 1;
                Some(cur_win.get())
            },
            |w| {
                win_writes += 1;
                cur_win.set(w);
                Ok(())
            },
            |off| {
                assert_eq!(cur_win.get(), target_win);
                assert!((0x3000..0x4000).contains(&off));
                assert_eq!(off & 3, 0);
                data_reads += 1;
                Some(0)
            },
        );
        assert_eq!(res, Ok(()));
        assert_eq!(cur_win.get(), saved_win);
        assert_eq!(win_reads, 3); // save, verify select, verify restore
        assert_eq!(win_writes, 2); // select, restore
        assert_eq!(data_reads, 1024);

        // Non-zero word at first, middle, and last word: must fail with -5 and restore saved window.
        for bad_idx in [0u32, 511, 1023] {
            let cur_win = Cell::new(saved_win);
            let mut restored = false;
            let mut seen_reads = 0u32;
            let res = verify_zero_pascal_with(
                0x2_b700_3000,
                0x1000,
                || Some(cur_win.get()),
                |w| {
                    if w == saved_win {
                        restored = true;
                    }
                    cur_win.set(w);
                    Ok(())
                },
                |off| {
                    let idx = (off - 0x3000) / 4;
                    seen_reads += 1;
                    Some(if idx == bad_idx { 1 } else { 0 })
                },
            );
            assert_eq!(res, Err(-5));
            assert!(restored);
            assert_eq!(cur_win.get(), saved_win);
            assert_eq!(seen_reads, bad_idx + 1);
        }

        // Data read failure (`None`) mid-page: must fail with -5 and restore saved window.
        {
            let cur_win = Cell::new(saved_win);
            let mut restored = false;
            let res = verify_zero_pascal_with(
                0x2_b700_3000,
                0x1000,
                || Some(cur_win.get()),
                |w| {
                    if w == saved_win {
                        restored = true;
                    }
                    cur_win.set(w);
                    Ok(())
                },
                |off| if off == 0x3010 { None } else { Some(0) },
            );
            assert_eq!(res, Err(-5));
            assert!(restored);
            assert_eq!(cur_win.get(), saved_win);
        }

        // Select readback mismatch: must not read any data and must restore saved window.
        {
            let cur_win = Cell::new(saved_win);
            let mut data_reads = 0usize;
            let mut restore_writes = 0usize;
            let res = verify_zero_pascal_with(
                0x2_b700_3000,
                0x1000,
                || Some(cur_win.get()),
                |w| {
                    if w == saved_win {
                        restore_writes += 1;
                        cur_win.set(w);
                    }
                    // Simulate stuck window register on select
                    Ok(())
                },
                |_| {
                    data_reads += 1;
                    Some(0)
                },
            );
            assert_eq!(res, Err(-5));
            assert_eq!(data_reads, 0);
            assert_eq!(restore_writes, 1);
        }

        // Restore verify failure after clean data reads: must return Err(-5).
        {
            let cur_win = Cell::new(saved_win);
            let mut reads = 0usize;
            let res = verify_zero_pascal_with(
                0x2_b700_3000,
                16,
                || {
                    reads += 1;
                    if reads == 3 {
                        Some(0xbad0_0000)
                    } else {
                        Some(cur_win.get())
                    }
                },
                |w| {
                    cur_win.set(w);
                    Ok(())
                },
                |_| Some(0),
            );
            assert_eq!(res, Err(-5));
        }

        // Multi-window verification: crosses 64 KiB boundary (2 selects, 1 save, 1 restore).
        {
            let cur_win = Cell::new(saved_win);
            let mut selects = Vec::new();
            let mut data_reads = 0usize;
            let res = verify_zero_pascal_with(
                0x10_fff8,
                16,
                || Some(cur_win.get()),
                |w| {
                    selects.push(w);
                    cur_win.set(w);
                    Ok(())
                },
                |off| {
                    data_reads += 1;
                    if cur_win.get() == 0x10 {
                        assert!(off == 0xfff8 || off == 0xfffc);
                    } else {
                        assert_eq!(cur_win.get(), 0x11);
                        assert!(off == 0 || off == 4);
                    }
                    Some(0)
                },
            );
            assert_eq!(res, Ok(()));
            assert_eq!(selects, vec![0x10, 0x11, saved_win]);
            assert_eq!(data_reads, 4);
        }

        // Save read failure: returns -5 without writing window or reading data.
        {
            let mut writes = 0usize;
            let res = verify_zero_pascal_with(
                0x2_b700_3000,
                0x1000,
                || None,
                |_| {
                    writes += 1;
                    Ok(())
                },
                |_| Some(0),
            );
            assert_eq!(res, Err(-5));
            assert_eq!(writes, 0);
        }
    }

    #[test]
    fn verify_zero_pascal_restore_failure_keeps_the_first_error() {
        use core::cell::Cell;

        // A non-zero data read (-5) followed by a restore write that fails with a
        // distinct error (-121): the restore is still attempted, and the
        // verification verdict is what the caller gets back.
        let saved_win = 0x1234u32;
        let cur_win = Cell::new(saved_win);
        let mut restore_attempts = 0usize;
        let mut data_reads = 0usize;
        let res = verify_zero_pascal_with(
            0x2_b700_3000,
            0x1000,
            || Some(cur_win.get()),
            |w| {
                if w == saved_win {
                    restore_attempts += 1;
                    return Err(-121);
                }
                cur_win.set(w);
                Ok(())
            },
            |off| {
                data_reads += 1;
                Some(if off == 0x3004 { 7 } else { 0 })
            },
        );
        assert_eq!(res, Err(-5));
        assert_eq!(restore_attempts, 1, "restore must be attempted anyway");
        assert_eq!(data_reads, 2, "verification stops at the first bad word");

        // The same restore path still reports its own error when the data reads
        // were clean, so a stuck selector is not silently forgiven.
        let cur_win = Cell::new(saved_win);
        let mut restore_attempts = 0usize;
        let res = verify_zero_pascal_with(
            0x2_b700_3000,
            16,
            || Some(cur_win.get()),
            |w| {
                if w == saved_win {
                    restore_attempts += 1;
                    return Err(-121);
                }
                cur_win.set(w);
                Ok(())
            },
            |_| Some(0),
        );
        assert_eq!(res, Err(-121));
        assert_eq!(restore_attempts, 1);
    }
}
