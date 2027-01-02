extern crate std;
use super::*;
use std::collections::BTreeMap;
use std::vec::Vec;

/// RTX 2080 on 620.73.04: the 76 MiB pool at the bottom of video memory.
const FLOOR: u64 = 0x240_0000;
const TOP: u64 = 0x700_0000;
const WINDOW: u64 = 0x600_0000;
const BLOCK: u64 = TOP - BLOCK_BYTES;

/// Video memory, GSP-RM's root entry, and a BAR2 that translates through them as the MMU does.
#[derive(Default)]
struct Gpu {
    words: BTreeMap<u64, u32>,
    root: u64,
    mapped: bool,
    flushed: bool,
    sent: Vec<u64>,
    bar2_accesses: u32,
    bar2_writes: u32,
    /// Fail this step with its error.
    refuse: Option<(Step, i32)>,
    refuse_withdraw: bool,
    /// The invalidate after a withdrawal fails.
    refuse_withdraw_invalidate: bool,
    /// GSP-RM answers OK to the withdrawal and keeps the entry.
    ignore_withdraw: bool,
    /// GSP-RM answers OK without storing the entry.
    ignore_entry: bool,
    /// The PTEs point this far beside their page.
    skew: u64,
}

impl Gpu {
    fn entry(&self, pa: u64) -> u64 {
        let word = |a| u64::from(self.words.get(&a).copied().unwrap_or(0));
        word(pa) | (word(pa + 4) << 32)
    }

    fn table(entry: u64) -> u64 {
        assert_eq!(entry & 0xff, 2, "video memory directory entry");
        (entry >> 8) << 12
    }

    fn translate(&self, va: u64) -> u64 {
        let pd2 = Self::table(self.root);
        let pd1 = Self::table(self.entry(pd2 + (va >> 38) * 8));
        let pd0 = Self::table(self.entry(pd1 + ((va >> 29) & 0x1ff) * 8));
        let table = Self::table(self.entry(pd0 + ((va >> 21) & 0xff) * 16 + 8));
        let pte = self.entry(table + ((va >> 12) & 0x1ff) * 8);
        assert_eq!(pte & 0xff, 1, "valid, video memory, read-write");
        ((pte >> 8) << 12) + (va & 0xfff) + self.skew
    }

    fn step(&self, step: Step) -> Result<(), i32> {
        match self.refuse {
            Some((s, e)) if s == step => Err(e),
            _ => Ok(()),
        }
    }
}

impl Io for Gpu {
    fn write_table(&mut self, pa: u64, entry: u64) -> Result<(), i32> {
        self.step(Step::Tables)?;
        assert!((BLOCK..TOP).contains(&pa) && pa.is_multiple_of(8));
        assert_eq!(self.root, 0, "tables are written before GSP-RM links them");
        self.flushed = false;
        self.words.insert(pa, entry as u32);
        self.words.insert(pa + 4, (entry >> 32) as u32);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), i32> {
        self.flushed = true;
        Ok(())
    }
    fn update_root(&mut self, entry: u64) -> Result<(), i32> {
        assert!(self.flushed && !self.mapped);
        self.sent.push(entry);
        if entry == 0 {
            if self.refuse_withdraw {
                return Err(-110);
            }
        } else {
            self.step(Step::UpdateRoot)?;
        }
        if !self.ignore_entry && !(entry == 0 && self.ignore_withdraw) {
            self.root = entry;
        }
        Ok(())
    }
    fn read_root(&mut self) -> u64 {
        self.root
    }
    fn invalidate(&mut self) -> Result<(), i32> {
        if self.root == 0 {
            return if self.refuse_withdraw_invalidate {
                Err(-110)
            } else {
                Ok(())
            };
        }
        self.step(Step::Invalidate)
    }
    fn map_bar2(&mut self, window: u64) -> Result<(), i32> {
        self.step(Step::Map)?;
        assert!(!self.mapped);
        assert_eq!(window, WINDOW, "the window's own start, not the pool's");
        self.mapped = true;
        Ok(())
    }
    fn unmap_bar2(&mut self) {
        assert!(self.mapped);
        self.mapped = false;
    }
    fn read_bar2(&mut self, offset: u32) -> Result<u32, i32> {
        assert!(self.mapped);
        self.bar2_accesses += 1;
        self.step(Step::Check)?;
        let pa = self.translate(u64::from(offset));
        Ok(self.words.get(&pa).copied().unwrap_or(0))
    }
    fn write_bar2(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        assert!(self.mapped);
        self.bar2_accesses += 1;
        self.bar2_writes += 1;
        let pa = self.translate(u64::from(offset));
        self.words.insert(pa, value);
        Ok(())
    }
    fn read_bar0(&mut self, pa: u64) -> Result<u32, i32> {
        Ok(self.words.get(&pa).copied().unwrap_or(0))
    }
    fn write_bar0(&mut self, pa: u64, value: u32) -> Result<(), i32> {
        self.words.insert(pa, value);
        Ok(())
    }
}

#[test]
fn the_window_is_the_top_of_the_pool() {
    assert_eq!(window_base(FLOOR, TOP), Some(WINDOW));
    assert_eq!(window_base(TOP - WINDOW_BYTES, TOP), Some(WINDOW));
    assert_eq!(window_base(TOP - WINDOW_BYTES + 1, TOP), None);
    assert_eq!(window_base(0, WINDOW_BYTES - 1), None);
}

#[test]
fn every_page_of_the_window_translates_to_the_pool() {
    let mut gpu = Gpu::default();
    assert_eq!(install(&mut gpu, WINDOW, BLOCK), Ok(gpu.root));
    assert_eq!(gpu.sent, [directory_pointer(BLOCK)]);
    assert!(!gpu.mapped);
    for offset in (0..WINDOW_BYTES).step_by(PAGE as usize) {
        assert_eq!(gpu.translate(offset), WINDOW + offset);
    }
    // the entry after the last table is absent
    let pd0 = BLOCK + 2 * PAGE;
    assert_eq!(gpu.entry(pd0 + TABLES * 16 + 8), 0);
    // the check wrote only its own page
    assert!(gpu.words.keys().all(|&pa| (BLOCK..TOP).contains(&pa)));

    assert_eq!(withdraw(&mut gpu), Ok(()));
    assert_eq!(gpu.sent, [directory_pointer(BLOCK), 0]);
}

#[test]
fn a_failed_step_takes_the_entry_back() {
    for (step, error) in [
        (Step::UpdateRoot, 0x56),
        (Step::Invalidate, -110),
        (Step::Map, -6),
        (Step::Check, -19),
    ] {
        let mut gpu = Gpu {
            refuse: Some((step, error)),
            ..Gpu::default()
        };
        let failure = install(&mut gpu, WINDOW, BLOCK).unwrap_err();
        assert_eq!((failure.step, failure.error), (step, error));
        assert!(failure.withdrawn);
        assert_eq!(gpu.sent, [directory_pointer(BLOCK), 0], "{step:?}");
        assert!(!gpu.mapped && gpu.root == 0);
    }
}

#[test]
fn tables_that_could_not_be_written_are_never_announced() {
    let mut gpu = Gpu {
        refuse: Some((Step::Tables, -5)),
        ..Gpu::default()
    };
    let failure = install(&mut gpu, WINDOW, BLOCK).unwrap_err();
    assert_eq!((failure.step, failure.withdrawn), (Step::Tables, true));
    assert!(gpu.sent.is_empty());
}

#[test]
fn bar2_is_not_touched_when_gsp_rm_did_not_store_the_entry() {
    let mut gpu = Gpu {
        ignore_entry: true,
        ..Gpu::default()
    };
    let failure = install(&mut gpu, WINDOW, BLOCK).unwrap_err();
    assert_eq!((failure.step, failure.root_entry), (Step::RootEntry, 0));
    assert_eq!(gpu.bar2_accesses, 0);
}

#[test]
fn a_wrong_translation_fails_the_check() {
    let mut gpu = Gpu {
        skew: 0x10,
        ..Gpu::default()
    };
    let failure = install(&mut gpu, WINDOW, BLOCK).unwrap_err();
    assert_eq!((failure.step, failure.words), (Step::Check, 0));
    assert_eq!(failure.root_entry, directory_pointer(BLOCK));
    assert!(failure.withdrawn);
    // a store through BAR2 would have hit somebody else's memory
    assert_eq!(gpu.bar2_writes, 0);
}

#[test]
fn a_root_update_without_an_answer_is_not_followed_by_another_rpc() {
    // timed out, or the wait ended early because a posted event had no room (ENOMEM)
    for error in [-110, -12] {
        let mut gpu = Gpu {
            refuse: Some((Step::UpdateRoot, error)),
            ..Gpu::default()
        };
        let failure = install(&mut gpu, WINDOW, BLOCK).unwrap_err();
        assert_eq!((failure.step, failure.withdrawn), (Step::UpdateRoot, false));
        assert_eq!(gpu.sent, [directory_pointer(BLOCK)]);
    }
}

#[test]
fn a_refused_withdrawal_keeps_the_tables() {
    let mut gpu = Gpu {
        refuse: Some((Step::Map, -6)),
        refuse_withdraw: true,
        ..Gpu::default()
    };
    assert!(!install(&mut gpu, WINDOW, BLOCK).unwrap_err().withdrawn);
}

#[test]
fn a_failed_invalidate_after_the_withdrawal_keeps_the_tables() {
    let mut gpu = Gpu {
        refuse: Some((Step::Map, -6)),
        refuse_withdraw_invalidate: true,
        ..Gpu::default()
    };
    assert!(!install(&mut gpu, WINDOW, BLOCK).unwrap_err().withdrawn);
    assert_eq!(gpu.root, 0);
}

#[test]
fn a_withdrawal_that_leaves_the_entry_keeps_the_tables() {
    let mut gpu = Gpu {
        refuse: Some((Step::Map, -6)),
        ignore_withdraw: true,
        ..Gpu::default()
    };
    assert!(!install(&mut gpu, WINDOW, BLOCK).unwrap_err().withdrawn);
}

#[test]
fn update_bar_pde_names_bar2_the_entry_and_the_root_level() {
    let p = update_bar_pde(0x1122_3344_5566_7702);
    assert_eq!(p[..8], [1, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(p[8..16], 0x1122_3344_5566_7702u64.to_le_bytes());
    assert_eq!(p[16..], 47u64.to_le_bytes());
}
