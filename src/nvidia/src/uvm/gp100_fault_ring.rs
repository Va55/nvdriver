//! Registers of Pascal's replayable MMU fault ring (class `MAXWELL_FAULT_BUFFER_A`, `0xb069`).
//!
//! `ReplayableFaultRing` runs on this ring as on GV100's. What differs is the hardware side:
//!
//! - The base address (`0x2a70`, `0x2a74`) is a BAR2 virtual address of 40 bits with an enable
//!   bit. It has no aperture field, so a physical address cannot be given.
//! - The hardware fixes the number of entries (`0x2a78`, on a Tesla P100 `0x1200`). The driver has to
//!   provide them all.
//! - `GET` (`0x2a7c`) and `PUT` (`0x2a80`) are plain indices, which keep their values while the ring
//!   is off. The flags are in `INFO` (`0x2a84`) and are cleared by writing 1.
//! - The interrupt is enabled in PMC (`0x160`, `0x180`), not in the MMU hub.
//!
//! Sources: nouveau `nvkm/subdev/fault/gp100.c` and `mc/gp100.c` (addresses, order of the writes,
//! BAR2 address), NVIDIA open-gpu-kernel-modules `uvm_pascal_fault_buffer.c` (`GET`, `PUT`, PMC)
//! and nvgpu `hw_fifo_gp106.h` (field widths, `INFO`). All are under the MIT licence.
use super::replayable_faults::{FaultBufferRegMap, PutStatus};
use super::status::{INVALID_ARGUMENT, INVALID_STATE};
use crate::gpu::gv11b_acr::is_pri_error;
use crate::gpu::registers::RegisterIo;
use crate::mmu::gp106::FAULT_BUFFER_ENTRIES;
use nv_rs_abi::NvStatus;

const REGS: FaultBufferRegMap = FaultBufferRegMap::gp100();
/// Base address bits 31:12 and the enable bit.
pub const FAULT_BUFFER_LO: u32 = 0x2a70;
/// Base address bits 39:32.
pub const FAULT_BUFFER_HI: u32 = 0x2a74;
pub const LO_ENABLE: u32 = 1;
const LO_FIELDS: u32 = 0xffff_f000 | LO_ENABLE;
/// The size, `GET` and `PUT` fields are 14 bits wide.
const INDEX_MASK: u32 = 0x3fff;
/// One past the highest BAR2 address that the base registers hold.
const BASE_LIMIT: u64 = 1 << 40;
/// The ring was full.
pub const INFO_OVERFLOW: u32 = 1 << 0;
/// The write of an entry was refused.
pub const INFO_WRITE_NACK: u32 = 1 << 24;
/// A fault came while the ring was off.
pub const INFO_FAULT_WHILE_DISABLED: u32 = 1 << 28;
/// Each of these means that there was a fault which the ring does not hold.
pub const INFO_LOST_FAULT: u32 = INFO_OVERFLOW | INFO_WRITE_NACK | INFO_FAULT_WHILE_DISABLED;

fn read(io: &mut impl RegisterIo, offset: u32) -> Result<u32, NvStatus> {
    let value = io.read32(offset)?;
    if is_pri_error(value) {
        return Err(INVALID_STATE);
    }
    Ok(value)
}

fn read_index(io: &mut impl RegisterIo, offset: u32, entries: u32) -> Result<u32, NvStatus> {
    let index = read(io, offset)?;
    if index >= entries {
        return Err(INVALID_STATE);
    }
    Ok(index)
}

/// Entries of 32 bytes that the hardware writes before it wraps. The ring must have this many.
pub fn hardware_entries(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let entries = read(io, FAULT_BUFFER_ENTRIES)?;
    if entries == 0 || entries > INDEX_MASK {
        return Err(INVALID_STATE);
    }
    Ok(entries)
}

/// Refuses a ring that [`start`] cannot use. Writes nothing.
pub fn check(io: &mut impl RegisterIo, bar2_va: u64, ring_entries: u32) -> Result<(), NvStatus> {
    let bytes = u64::from(ring_entries) * super::fault_packet::ENTRY_BYTES as u64;
    // A base of `0xbad.....` would read back like a PRI error, so nobody could tell whether it is on.
    if bar2_va & 0xfff != 0
        || bar2_va >= BASE_LIMIT
        || bytes > BASE_LIMIT - bar2_va
        || is_pri_error(bar2_va as u32)
    {
        return Err(INVALID_ARGUMENT);
    }
    if hardware_entries(io)? != ring_entries {
        return Err(INVALID_ARGUMENT);
    }
    Ok(())
}

/// Turns the ring on at `bar2_va`, where the caller has mapped `entries` zeroed entries, after
/// [`check`] has accepted them.
///
/// No channel may run yet: entries from before this call are skipped (`GET` is set to `PUT`),
/// since their memory is not this ring. Returns the index that `GET` and `PUT` share. After an
/// error the ring may be on, and the caller has to [`disable`] it.
pub fn start(
    io: &mut impl RegisterIo,
    bar2_va: u64,
    entries: u32,
    enable_intr: bool,
) -> Result<u32, NvStatus> {
    let lo = bar2_va as u32;
    io.write32(FAULT_BUFFER_HI, (bar2_va >> 32) as u32)?;
    io.write32(FAULT_BUFFER_LO, lo)?;
    io.write32(FAULT_BUFFER_LO, lo | LO_ENABLE)?;
    if read(io, FAULT_BUFFER_LO)? & LO_FIELDS != lo | LO_ENABLE {
        return Err(INVALID_STATE);
    }
    io.write32(REGS.info, INFO_LOST_FAULT)?;
    let put = read_index(io, REGS.put, entries)?;
    if read_index(io, REGS.get, entries)? != put {
        write_get(io, put)?;
    }
    if enable_intr {
        io.write32(REGS.intr_en_set, REGS.replayable_mask)?;
    }
    Ok(put)
}

/// Masks the interrupt and turns the ring off. After an error the hardware may still write to the
/// ring, so its memory must stay mapped.
pub fn disable(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    io.write32(REGS.intr_en_clear, REGS.replayable_mask)?;
    let lo = read(io, FAULT_BUFFER_LO)?;
    io.write32(FAULT_BUFFER_LO, lo & !LO_ENABLE)?;
    if read(io, FAULT_BUFFER_LO)? & LO_ENABLE != 0 {
        return Err(INVALID_STATE);
    }
    Ok(())
}

/// Reads `PUT`, and reads and clears the flags of lost faults (`overflow`).
pub fn read_put(io: &mut impl RegisterIo, entries: u32) -> Result<PutStatus, NvStatus> {
    let index = read_index(io, REGS.put, entries)?;
    let lost = read(io, REGS.info)? & INFO_LOST_FAULT;
    if lost != 0 {
        io.write32(REGS.info, lost)?;
    }
    Ok(PutStatus {
        index,
        getptr_corrupted: false,
        overflow: lost != 0,
    })
}

/// Reads `GET` and `PUT` without touching `INFO`, whose flags the next [`read_put`] reports.
pub fn read_cursors(io: &mut impl RegisterIo, entries: u32) -> Result<(u32, u32), NvStatus> {
    Ok((
        read_index(io, REGS.get, entries)?,
        read_index(io, REGS.put, entries)?,
    ))
}

/// Frees the entries before `index`. `GET` has no flags to clear, so this is one write.
pub fn write_get(io: &mut impl RegisterIo, index: u32) -> Result<(), NvStatus> {
    io.write32(REGS.get, index)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockRegs {
        entries: u32,
        lo: u32,
        hi: u32,
        get: u32,
        put: u32,
        info: u32,
        lo_sticky: Option<u32>,
        writes: [(u32, u32); 16],
        write_len: usize,
    }

    impl MockRegs {
        fn new(entries: u32) -> Self {
            Self {
                entries,
                lo: 0,
                hi: 0,
                get: 0,
                put: 0,
                info: 0,
                lo_sticky: None,
                writes: [(0, 0); 16],
                write_len: 0,
            }
        }

        fn writes(&self) -> &[(u32, u32)] {
            &self.writes[..self.write_len]
        }
    }

    impl RegisterIo for MockRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                o if o == FAULT_BUFFER_ENTRIES => Ok(self.entries),
                FAULT_BUFFER_LO => Ok(self.lo_sticky.unwrap_or(self.lo)),
                FAULT_BUFFER_HI => Ok(self.hi),
                o if o == REGS.get => Ok(self.get),
                o if o == REGS.put => Ok(self.put),
                o if o == REGS.info => Ok(self.info),
                _ => Err(INVALID_ARGUMENT),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes[self.write_len] = (offset, value);
            self.write_len += 1;
            match offset {
                FAULT_BUFFER_LO => self.lo = value,
                FAULT_BUFFER_HI => self.hi = value,
                o if o == REGS.get => self.get = value,
                o if o == REGS.info => self.info &= !value,
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn hardware_entries_and_check_enforce_bounds_alignment_pri_word_and_zero_writes() {
        for bad_entries in [0u32, INDEX_MASK + 1, 0xbadf_1200] {
            let mut regs = MockRegs::new(bad_entries);
            assert_eq!(hardware_entries(&mut regs), Err(INVALID_STATE));
        }

        let mut regs = MockRegs::new(0x1200);
        assert_eq!(hardware_entries(&mut regs), Ok(0x1200));

        // Unaligned, >= BASE_LIMIT, crossing BASE_LIMIT, PRI-error low bits, and count mismatch.
        assert_eq!(check(&mut regs, 0x1001, 0x1200), Err(INVALID_ARGUMENT));
        assert_eq!(check(&mut regs, BASE_LIMIT, 0x1200), Err(INVALID_ARGUMENT));
        assert_eq!(
            check(&mut regs, BASE_LIMIT - 0x1000, 0x1200),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(
            check(&mut regs, 0x1_bad0_0000, 0x1200),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(check(&mut regs, 0x0020_0000, 0x1000), Err(INVALID_ARGUMENT));
        assert_eq!(check(&mut regs, 0x12_3456_7000, 0x1200), Ok(()));
        assert_eq!(regs.writes(), &[]);
    }

    #[test]
    fn start_and_disable_program_registers_in_order_and_verify_readback() {
        // Start with GET != PUT and enable_intr = true programs HI, LO, LO|EN, INFO, GET, INTR.
        let mut regs = MockRegs::new(64);
        regs.get = 3;
        regs.put = 11;
        let va = 0xab_cdef_0000u64;
        assert_eq!(start(&mut regs, va, 64, true), Ok(11));
        assert_eq!(
            regs.writes(),
            &[
                (FAULT_BUFFER_HI, 0xab),
                (FAULT_BUFFER_LO, 0xcdef_0000),
                (FAULT_BUFFER_LO, 0xcdef_0000 | LO_ENABLE),
                (REGS.info, INFO_LOST_FAULT),
                (REGS.get, 11),
                (REGS.intr_en_set, REGS.replayable_mask),
            ]
        );

        // Start with GET == PUT and enable_intr = false skips GET and INTR writes.
        let mut regs = MockRegs::new(64);
        regs.get = 5;
        regs.put = 5;
        assert_eq!(start(&mut regs, va, 64, false), Ok(5));
        assert_eq!(
            regs.writes(),
            &[
                (FAULT_BUFFER_HI, 0xab),
                (FAULT_BUFFER_LO, 0xcdef_0000),
                (FAULT_BUFFER_LO, 0xcdef_0000 | LO_ENABLE),
                (REGS.info, INFO_LOST_FAULT),
            ]
        );

        // Disable masks interrupt and clears LO_ENABLE preserving base address bits.
        regs.write_len = 0;
        assert_eq!(disable(&mut regs), Ok(()));
        assert_eq!(
            regs.writes(),
            &[
                (REGS.intr_en_clear, REGS.replayable_mask),
                (FAULT_BUFFER_LO, 0xcdef_0000),
            ]
        );

        // Readback mismatch on start or sticky LO_ENABLE on disable returns INVALID_STATE.
        let mut stuck_off = MockRegs::new(64);
        stuck_off.lo_sticky = Some(0xcdef_0000);
        assert_eq!(start(&mut stuck_off, va, 64, false), Err(INVALID_STATE));

        let mut stuck_on = MockRegs::new(64);
        stuck_on.lo_sticky = Some(0xcdef_0000 | LO_ENABLE);
        assert_eq!(disable(&mut stuck_on), Err(INVALID_STATE));

        // Out-of-range PUT during start returns INVALID_STATE.
        let mut bad_put = MockRegs::new(64);
        bad_put.put = 64;
        assert_eq!(start(&mut bad_put, va, 64, false), Err(INVALID_STATE));
    }

    #[test]
    fn read_put_read_cursors_and_write_get_handle_overflow_and_bounds() {
        // Non-lost INFO bits do not trigger overflow or INFO write.
        let mut regs = MockRegs::new(32);
        regs.get = 4;
        regs.put = 9;
        regs.info = 1 << 8;
        assert_eq!(read_cursors(&mut regs, 32), Ok((4, 9)));
        assert_eq!(regs.writes(), &[]);

        assert_eq!(
            read_put(&mut regs, 32),
            Ok(PutStatus {
                index: 9,
                getptr_corrupted: false,
                overflow: false,
            })
        );
        assert_eq!(regs.writes(), &[]);

        // Lost-fault bits set overflow = true and write back only the set lost bits.
        regs.info = INFO_OVERFLOW | INFO_WRITE_NACK | (1 << 8);
        assert_eq!(
            read_put(&mut regs, 32),
            Ok(PutStatus {
                index: 9,
                getptr_corrupted: false,
                overflow: true,
            })
        );
        assert_eq!(
            regs.writes(),
            &[(REGS.info, INFO_OVERFLOW | INFO_WRITE_NACK)]
        );
        assert_eq!(regs.info, 1 << 8);

        // write_get updates GET; out-of-range GET/PUT fails with INVALID_STATE.
        assert_eq!(write_get(&mut regs, 9), Ok(()));
        assert_eq!(regs.get, 9);
        regs.get = 32;
        assert_eq!(read_cursors(&mut regs, 32), Err(INVALID_STATE));
        regs.get = 0;
        regs.put = 32;
        assert_eq!(read_put(&mut regs, 32), Err(INVALID_STATE));
    }
}
