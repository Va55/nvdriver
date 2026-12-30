//! The TPC partition mode of a channel group's graphics context on a GV100.
//!
//! `NV0080_CTRL_CMD_GR_SET_TPC_PARTITION_MODE` (0x00801108, sent by the CUDA MPS server) ends in
//! Graphics+1160 `_nv031756rm`. NVIDIA 580.178.04, [D] and [E]:
//!
//! 1. `_nv022242rm` forwards 0x00802003, `_nv022228rm` sends 0x00900101 with the mode and the "all TPCs"
//!    flag to the channel group, `_nv033782rm` calls Graphics+1160 and then `_nv031740rm`;
//! 2. while the context has not been loaded, Graphics+1160 only keeps the mode as pending;
//! 3. Graphics+1198 `_nv031754rm` calls Graphics+1160 again with the pending mode;
//! 4. on a loaded context the group is stopped, and the context's patch buffer gets the TPC table of each
//!    subcontext (Graphics+1178 `_nv033684rm`) and the new mode (Graphics+1170 `_nv031764rm`).
//!
//! Not connected to the RM control yet: 0x00801108 still answers NOT_SUPPORTED on a GV100, because no patch
//! buffer of a live context can take these writes and a group of several clients does not exist (#2570).
//! `tpc_partition_vectors.txt` holds what the original instructions do.
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// `NV0080_CTRL_GR_TPC_PARTITION_MODE_*`. Stock does not refuse other values.
pub const MODE_NONE: u32 = 0;
pub const MODE_STATIC: u32 = 1;
pub const MODE_DYNAMIC: u32 = 2;

/// A GV100 has 6 GPCs with 7 TPCs.
pub const MAX_TPCS: usize = 42;

/// The mode (bits 1:0), the kind of table that follows (bits 3:2) and its subcontext (bits 21:16).
const PATCH_MODE: u32 = 0x40_5b2c;
/// The words of the table that `PATCH_MODE` announced.
const PATCH_TABLE: u32 = 0x40_5b30;
const TABLE_ENABLES: u32 = 4;
const TABLE_SM_IDS: u32 = 8;
/// The most entries that a table request can have.
const MAX_REQUEST: usize = 0x100;

/// The partition words of the graphics context (+94, +98 and +9c of its record).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Partition {
    /// The mode that the context image has.
    pub current: u32,
    /// The mode to put into it.
    pub pending: u32,
    /// Every subcontext can use every TPC, so none has a table of its own.
    pub all_tpcs: bool,
}

/// The TPCs of a subcontext: bit `i` of `enabled`, and the SM id that a static partition gives to TPC `i`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    pub enabled: u64,
    pub sm_ids: [u16; MAX_TPCS],
}

impl Table {
    /// Each of the `tpcs` TPCs is on and has its own number.
    pub fn full(tpcs: usize) -> Self {
        Self {
            enabled: (1 << tpcs) - 1,
            sm_ids: core::array::from_fn(|tpc| tpc as u16),
        }
    }

    fn is_on(&self, tpc: usize) -> bool {
        self.enabled >> tpc & 1 != 0
    }
}

/// What a context share adds: its subcontext and the table for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subcontext {
    pub id: u32,
    /// The context image does not have `table` yet.
    pub dirty: bool,
    pub table: Option<Table>,
}

/// One entry of a table request: a TPC that the subcontext can use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub tpc: u16,
    pub sm_id: u16,
}

/// The channel group and the patch buffer of its graphics context.
pub trait Io {
    /// `_nv027682rm`: the context has been loaded.
    fn loaded(&self) -> bool;
    /// The group has channels without a context share (+191).
    fn legacy(&self) -> bool;
    /// Graphics+c90. At most [`MAX_TPCS`].
    fn tpcs(&self) -> usize;
    /// KernelFifo+180.
    fn max_subcontexts(&self) -> u32;
    /// `_nv013615rm`: the group is off the hardware.
    fn stop(&mut self) -> Result<(), NvStatus>;
    /// The FIFO's +648.
    fn resume(&mut self) -> Result<(), NvStatus>;
    /// `_nv033833rm`: a register write for the next load of the context.
    fn patch(&mut self, register: u32, value: u32) -> Result<(), NvStatus>;
    /// Room for the table of one subcontext.
    fn reserve_table(&mut self) -> bool;
}

fn status_of(result: Result<(), NvStatus>) -> NvStatus {
    result.err().unwrap_or(status::OK)
}

/// Graphics+1160 `_nv031756rm`. `subcontexts` are the context shares of the group by ascending subcontext.
pub fn set_mode<I: Io>(
    io: &mut I,
    partition: &mut Partition,
    subcontexts: &mut [Subcontext],
    mode: u32,
    all_tpcs: bool,
) -> NvStatus {
    partition.all_tpcs = all_tpcs;
    if partition.current == mode {
        return status::OK;
    }
    if io.legacy() {
        return status::NOT_SUPPORTED;
    }
    if (partition.current, mode) == (MODE_DYNAMIC, MODE_STATIC) {
        // Stock goes through "none" and does not look at the result.
        let _ = switch(io, partition, subcontexts, MODE_NONE);
    }
    status_of(switch(io, partition, subcontexts, mode))
}

fn switch<I: Io>(
    io: &mut I,
    partition: &mut Partition,
    subcontexts: &mut [Subcontext],
    mode: u32,
) -> Result<(), NvStatus> {
    partition.pending = mode;
    if !io.loaded() {
        return Ok(());
    }
    if let Err(status) = io.stop() {
        partition.pending = partition.current;
        return Err(status);
    }
    let count = io.max_subcontexts();
    if partition.all_tpcs {
        // Stock leaves these two with the group stopped and the new mode pending.
        if mode == MODE_NONE {
            return Err(status::INVALID_ARGUMENT);
        }
        if io.tpcs() == 0 {
            return Err(status::INVALID_STATE);
        }
    }
    if let Err(status) = write_mode(io, partition, subcontexts, count) {
        partition.pending = partition.current;
        let _ = io.resume();
        return Err(status);
    }
    partition.current = partition.pending;
    io.resume()
}

/// The tables, and after them the mode alone.
fn write_mode<I: Io>(
    io: &mut I,
    partition: &Partition,
    subcontexts: &mut [Subcontext],
    count: u32,
) -> Result<(), NvStatus> {
    if partition.all_tpcs {
        if !io.reserve_table() {
            return Err(status::NO_MEMORY);
        }
        let table = Table::full(io.tpcs());
        for id in 0..count {
            write_table(io, partition, id, &table)?;
        }
    } else {
        for subcontext in subcontexts {
            update_subcontext(io, partition, subcontext, None)?;
        }
    }
    io.patch(PATCH_MODE, partition.pending & 3)
}

/// Graphics+1168 `_nv033681rm` for a new context share (`None`) or a table that the client gives.
pub fn set_table<I: Io>(
    io: &mut I,
    partition: &Partition,
    subcontext: &mut Subcontext,
    request: Option<&[Entry]>,
) -> NvStatus {
    status_of(update_subcontext(io, partition, subcontext, request))
}

fn update_subcontext<I: Io>(
    io: &mut I,
    partition: &Partition,
    subcontext: &mut Subcontext,
    request: Option<&[Entry]>,
) -> Result<(), NvStatus> {
    let tpcs = io.tpcs();
    if partition.all_tpcs || tpcs == 0 {
        return Err(status::INVALID_STATE);
    }
    if io.legacy() {
        return Err(status::NOT_SUPPORTED);
    }
    if let Some(entries) = request {
        take_request(io, partition, subcontext, entries, tpcs)?;
    } else if partition.pending != MODE_NONE {
        if subcontext.table.is_none() {
            if !io.reserve_table() {
                return Err(status::NO_MEMORY);
            }
            subcontext.table = Some(Table::full(tpcs));
            subcontext.dirty = true;
        } else if partition.current == MODE_NONE || partition.pending == MODE_STATIC {
            subcontext.dirty = true;
        }
    }
    let (true, true, Some(table)) = (subcontext.dirty, io.loaded(), subcontext.table) else {
        return Ok(());
    };
    subcontext.dirty = false;
    if partition.current != partition.pending {
        // `set_mode` has stopped the group.
        return write_table(io, partition, subcontext.id, &table);
    }
    io.stop()?;
    let written = write_table(io, partition, subcontext.id, &table);
    let resumed = io.resume();
    written.and(resumed)
}

/// After a refused entry the table keeps the entries before it, and the dirty flag keeps its previous value.
fn take_request<I: Io>(
    io: &mut I,
    partition: &Partition,
    subcontext: &mut Subcontext,
    entries: &[Entry],
    tpcs: usize,
) -> Result<(), NvStatus> {
    if entries.len() > MAX_REQUEST || entries.len() > tpcs {
        return Err(status::INVALID_PARAMETER);
    }
    if partition.pending == MODE_NONE {
        return Err(status::INVALID_STATE);
    }
    if subcontext.table.is_none() && !io.reserve_table() {
        return Err(status::NO_MEMORY);
    }
    let table = subcontext.table.insert(Table {
        enabled: 0,
        ..Table::full(tpcs)
    });
    for entry in entries {
        let tpc = usize::from(entry.tpc);
        let Some(sm_id) = table.sm_ids.get_mut(tpc).filter(|_| tpc < tpcs) else {
            return Err(status::INVALID_PARAMETER);
        };
        *sm_id = if partition.pending == MODE_STATIC {
            entry.sm_id
        } else {
            0
        };
        table.enabled |= 1 << tpc;
    }
    subcontext.dirty = true;
    Ok(())
}

/// Graphics+1178 `_nv033684rm`. The mode in these words is the one the context still has.
fn write_table<I: Io>(
    io: &mut I,
    partition: &Partition,
    id: u32,
    table: &Table,
) -> Result<(), NvStatus> {
    let tpcs = io.tpcs();
    let head = (id & 0x3f) << 16 | partition.current & 3;
    io.patch(PATCH_MODE, head | TABLE_ENABLES)?;
    for first in (0..tpcs).step_by(32) {
        let on = (first..tpcs.min(first + 32)).filter(|&tpc| table.is_on(tpc));
        let word = on.fold(0, |word, tpc| word | 1u32 << (tpc - first));
        io.patch(PATCH_TABLE, word)?;
    }
    if partition.pending != MODE_STATIC {
        return Ok(());
    }
    io.patch(PATCH_MODE, head | TABLE_SM_IDS)?;
    for first in (0..tpcs).step_by(4) {
        let on = (first..tpcs.min(first + 4)).filter(|&tpc| table.is_on(tpc));
        // Stock does not cut an id to its 8 bits.
        let word = on.fold(0, |word, tpc| {
            let sm_id = table.sm_ids.get(tpc).copied().unwrap_or(0);
            word | u32::from(sm_id) << (8 * (tpc - first))
        });
        io.patch(PATCH_TABLE, word)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tpc_partition_tests.rs"]
mod tests;
