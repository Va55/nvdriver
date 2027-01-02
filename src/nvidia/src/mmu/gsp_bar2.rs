//! The CPU driver's half of the BAR2 page tables on a GPU run by GSP-RM (MMU format version 2).
//!
//! GSP-RM owns the BAR2 root directory the hardware uses. Its entry 0 belongs to the CPU driver, which builds the
//! tables below it and passes the entry in the RPC `UPDATE_BAR_PDE`; entry 1 is GSP-RM's own
//! (`kbusPatchBar2Pdb_GSPCLIENT`, kern_bus.c:839-903 in 620.85.02, the same in 580.178.04). Before GSP-RM stops the
//! CPU driver passes 0 (`kbusTeardownBar2GpuVaSpace_GM107`, kern_bus_gm107.c:2113-2120).
//!
//! stock divergence SD-2320: stock maps memory into this space on demand; here one fixed range is mapped at BAR2
//! offset 0. [`install`] checks that it works; with `gsp_bar2_window=3` the page tables are written through it.

use super::bar1_dynamic::leaf_pte;
use super::bar2_setup::directory_pointer;
use crate::le;

const PAGE: u64 = 0x1000;
const ENTRIES: u64 = 512;
const TABLES: u64 = WINDOW_BYTES / (ENTRIES * PAGE);
/// PD2, PD1 and PD0, one page each.
const DIRECTORIES: u64 = 3;
/// The part of BAR2 stock's driver uses on Turing, Ampere and Ada (`BUS_BAR2_RM_APERTURE_MB`, g_kern_bus_nvoc.h:186).
pub const WINDOW_BYTES: u64 = 16 << 20;
/// Zeroed video memory [`install`] takes: PD2, PD1, PD0, the page tables, and one page for the check.
pub const BLOCK_BYTES: u64 = (DIRECTORIES + TABLES + 1) * PAGE;
/// `UpdateBarPde_v15_00` (g_sdk-structures.h).
pub const UPDATE_BAR_PDE_BYTES: usize = 24;

const TO_BAR0: u32 = 0xba20_0001;
const TO_BAR2: u32 = 0xba20_0002;
const EIO: i32 = -5;

/// Device access. Errors are a negative errno, or the positive RM status GSP-RM answered.
pub trait Io {
    fn write_table(&mut self, pa: u64, entry: u64) -> Result<(), i32>;
    /// Makes earlier video memory writes visible to the GPU's page walker.
    fn flush(&mut self) -> Result<(), i32>;
    /// `UPDATE_BAR_PDE` for entry 0 of GSP-RM's BAR2 root.
    fn update_root(&mut self, entry: u64) -> Result<(), i32>;
    /// Entry 0 of GSP-RM's BAR2 root, read through the BAR0 window.
    fn read_root(&mut self) -> u64;
    fn invalidate(&mut self) -> Result<(), i32>;
    /// Maps the BAR2 window that starts at video memory address `window` at BAR2 offset 0.
    fn map_bar2(&mut self, window: u64) -> Result<(), i32>;
    fn unmap_bar2(&mut self);
    fn read_bar2(&mut self, offset: u32) -> Result<u32, i32>;
    fn write_bar2(&mut self, offset: u32, value: u32) -> Result<(), i32>;
    /// Video memory through the BAR0 window (PRAMIN).
    fn read_bar0(&mut self, pa: u64) -> Result<u32, i32>;
    fn write_bar0(&mut self, pa: u64, value: u32) -> Result<(), i32>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Tables,
    UpdateRoot,
    Invalidate,
    /// GSP-RM accepted the entry, but its root directory does not hold it.
    RootEntry,
    Map,
    Check,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub step: Step,
    pub error: i32,
    /// [`Step::Check`]: the word read through BAR0 (high half) and the one read through BAR2 (low half).
    pub words: u64,
    /// Entry 0 of GSP-RM's root when the step failed.
    pub root_entry: u64,
    /// The hardware no longer reaches the tables, so their memory may be reused.
    pub withdrawn: bool,
}

/// The mapped range: the top [`WINDOW_BYTES`] of the kernel-side pool `[int_floor, int_top)`.
pub const fn window_base(int_floor: u64, int_top: u64) -> Option<u64> {
    match int_top.checked_sub(WINDOW_BYTES) {
        Some(base) if base >= int_floor => Some(base),
        _ => None,
    }
}

/// `UpdateBarPde_v15_00` for BAR2: barType `NV_RPC_UPDATE_PDE_BAR_2` (rpc_headers.h), the entry, and the lowest VA bit
/// the root directory decodes (47).
pub fn update_bar_pde(entry: u64) -> [u8; UPDATE_BAR_PDE_BYTES] {
    const BAR_2: u32 = 1;
    const ROOT_SHIFT: u64 = 47;
    let mut out = [0; UPDATE_BAR_PDE_BYTES];
    le::idx::put_u32(&mut out, 0, BAR_2);
    le::idx::put_u64(&mut out, 8, entry);
    le::idx::put_u64(&mut out, 16, ROOT_SHIFT);
    out
}

/// Maps `[window, window + WINDOW_BYTES)` at BAR2 offset 0 with tables in the zeroed `block` ([`BLOCK_BYTES`], inside
/// the window), and checks one page of it in both directions. Returns GSP-RM's root entry. After a failure entry 0 is
/// taken back ([`withdraw`]), unless no reply to it was read: the RPC that takes it back could wait as long again.
#[inline(never)]
pub fn install<I: Io>(io: &mut I, window: u64, block: u64) -> Result<u64, Failure> {
    let fail = |step, error| Failure {
        step,
        error,
        words: 0,
        root_entry: 0,
        withdrawn: true,
    };
    // nothing points at the tables yet
    build(io, window, block).map_err(|e| fail(Step::Tables, e))?;
    let entry = directory_pointer(block);
    let mut words = 0;
    let probe = block + (DIRECTORIES + TABLES) * PAGE;
    match link_and_check(io, entry, window, probe, &mut words) {
        Ok(()) => Ok(entry),
        Err((step, error)) => {
            let root_entry = io.read_root();
            // GSP-RM's refusal is a positive RM status; an errno means that no reply was read
            let unanswered = step == Step::UpdateRoot && error < 0;
            let withdrawn = !unanswered && withdraw(io).is_ok();
            Err(Failure {
                words,
                root_entry,
                withdrawn,
                ..fail(step, error)
            })
        }
    }
}

/// Takes entry 0 back. Until this succeeded the tables must stay allocated.
#[inline(never)]
pub fn withdraw<I: Io>(io: &mut I) -> Result<(), i32> {
    io.update_root(0)?;
    io.invalidate()?;
    // as in `link_and_check`: GSP-RM's OK alone does not show that its root changed
    if io.read_root() != 0 {
        return Err(EIO);
    }
    Ok(())
}

fn build<I: Io>(io: &mut I, window: u64, block: u64) -> Result<(), i32> {
    let (pd2, pd1, pd0) = (block, block + PAGE, block + 2 * PAGE);
    let table = block + DIRECTORIES * PAGE;
    let mut i = 0;
    while i < TABLES * ENTRIES {
        io.write_table(table + i * 8, leaf_pte(window + i * PAGE, false))?;
        i += 1;
    }
    i = 0;
    while i < TABLES {
        // the 4 KiB half of the 16-byte PD0 entry
        io.write_table(pd0 + i * 16 + 8, directory_pointer(table + i * PAGE))?;
        i += 1;
    }
    io.write_table(pd1, directory_pointer(pd0))?;
    io.write_table(pd2, directory_pointer(pd1))?;
    io.flush()
}

fn link_and_check<I: Io>(
    io: &mut I,
    entry: u64,
    window: u64,
    probe: u64,
    words: &mut u64,
) -> Result<(), (Step, i32)> {
    io.update_root(entry).map_err(|e| (Step::UpdateRoot, e))?;
    io.invalidate().map_err(|e| (Step::Invalidate, e))?;
    // an access through a root without our entry would fault, so look before touching BAR2
    if io.read_root() != entry {
        return Err((Step::RootEntry, EIO));
    }
    io.map_bar2(window).map_err(|e| (Step::Map, e))?;
    let checked = exchange(io, (probe - window) as u32, probe);
    io.unmap_bar2();
    let (bar0, bar2) = checked.map_err(|e| (Step::Check, e))?;
    if (bar0, bar2) == (TO_BAR0, TO_BAR2) {
        return Ok(());
    }
    *words = (u64::from(bar0) << 32) | u64::from(bar2);
    Err((Step::Check, EIO))
}

/// One word written through BAR0 and read through BAR2, then one the other way. The first shows that BAR2 reaches the
/// page: if it does not, nothing is written through BAR2 (the second word stays 0). The read after each write, on the
/// same path, makes sure it arrived.
fn exchange<I: Io>(io: &mut I, offset: u32, pa: u64) -> Result<(u32, u32), i32> {
    io.write_bar0(pa + 4, TO_BAR2)?;
    io.read_bar0(pa + 4)?;
    let bar2 = io.read_bar2(offset + 4)?;
    if bar2 != TO_BAR2 {
        return Ok((0, bar2));
    }
    io.write_bar2(offset, TO_BAR0)?;
    io.read_bar2(offset)?;
    Ok((io.read_bar0(pa)?, bar2))
}

#[cfg(test)]
#[path = "gsp_bar2_tests.rs"]
mod tests;
