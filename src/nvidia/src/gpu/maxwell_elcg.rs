//! Clean-room Maxwell (`GM107`–`GM206`) engine-level clock gating (ELCG).
//!
//! Register range, init/enable/disable masks, and idle-filter writes match
//! 580.178.04 HAL binder `_nv005862rm` (bitmask `0x1f00_0000`, chip indices
//! `0x18..=0x1c`), init routine `_nv019186rm`, and slot control `_nv019184rm`.
//! Original slot values and idle-filter words are saved before any write and
//! restored in reverse order on teardown.

use crate::gpu::hbm_clock::is_bus_error;
use crate::gpu::registers::RegisterIo;

pub const ELCG_BASE: u32 = 0x0002_0200;
pub const ELCG_SLOT_COUNT: usize = 24;
pub const ELCG_STOCK_ACTIVE_SLOTS: usize = 8;
pub const ELCG_IDLE_FILTER_0: u32 = 0x0002_0288;
pub const ELCG_IDLE_FILTER_1: u32 = 0x0002_028c;

/// Opt-in Maxwell ELCG policy selected by module parameter `gm107_elcg`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElcgMode {
    Off = 0,
    EnableAll = 1,
    StockFirstEight = 2,
    InitOnly = 3,
}

impl ElcgMode {
    pub const fn from_param(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Off),
            1 => Some(Self::EnableAll),
            2 => Some(Self::StockFirstEight),
            3 => Some(Self::InitOnly),
            _ => None,
        }
    }

    pub const fn writes_hardware(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Saved Maxwell ELCG register baseline for reverse-order teardown restoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ElcgSaved {
    pub mode: ElcgMode,
    pub valid_mask: u32,
    pub enabled_mask: u32,
    pub orig: [u32; ELCG_SLOT_COUNT],
    pub idle0: Option<u32>,
    pub idle1: Option<u32>,
}

impl ElcgSaved {
    pub const fn zeroed() -> Self {
        Self {
            mode: ElcgMode::Off,
            valid_mask: 0,
            enabled_mask: 0,
            orig: [0; ELCG_SLOT_COUNT],
            idle0: None,
            idle1: None,
        }
    }
}

/// `_nv019186rm` slot init transform (`0x20200..=0x2025c`).
#[inline]
pub const fn elcg_init_value(v: u32) -> u32 {
    (v & 0xff00_00cc) | 0x0000_2210
}

/// `_nv019184rm` slot enable transform.
#[inline]
pub const fn elcg_enable_value(v: u32) -> u32 {
    (v & !0x33) | 0x01
}

/// `_nv019184rm` slot disable transform.
#[inline]
pub const fn elcg_disable_value(v: u32) -> u32 {
    (v & !0x33) | 0x10
}

#[inline]
const fn slot_reg(index: usize) -> u32 {
    ELCG_BASE + (index as u32) * 4
}

/// Applies Maxwell ELCG per `mode`, saving each readable non-faulting slot and
/// idle-filter word before modifying it. Faulting or unreadable slots are skipped.
pub fn apply_maxwell_elcg<I: RegisterIo>(io: &mut I, mode: ElcgMode) -> ElcgSaved {
    let mut saved = ElcgSaved::zeroed();
    if !mode.writes_hardware() {
        return saved;
    }
    saved.mode = mode;

    for i in 0..ELCG_SLOT_COUNT {
        let reg = slot_reg(i);
        let Ok(orig) = io.read32(reg) else {
            continue;
        };
        if is_bus_error(orig) {
            continue;
        }
        let init = elcg_init_value(orig);
        if io.write32(reg, init).is_err() {
            continue;
        }
        saved.orig[i] = orig;
        saved.valid_mask |= 1u32 << i;

        let enable = match mode {
            ElcgMode::EnableAll => true,
            ElcgMode::StockFirstEight => i < ELCG_STOCK_ACTIVE_SLOTS,
            ElcgMode::InitOnly | ElcgMode::Off => false,
        };
        if enable && io.write32(reg, elcg_enable_value(init)).is_ok() {
            saved.enabled_mask |= 1u32 << i;
        }
    }

    if let Ok(idle0) = io.read32(ELCG_IDLE_FILTER_0) {
        if !is_bus_error(idle0) && io.write32(ELCG_IDLE_FILTER_0, 0).is_ok() {
            saved.idle0 = Some(idle0);
        }
    }
    if let Ok(idle1) = io.read32(ELCG_IDLE_FILTER_1) {
        if !is_bus_error(idle1) && io.write32(ELCG_IDLE_FILTER_1, 0).is_ok() {
            saved.idle1 = Some(idle1);
        }
    }

    saved
}

/// Disables enabled slots in reverse order, restores idle filters, then restores
/// saved slot baselines in reverse order with readback verification. Does not
/// short-circuit on failure so all remaining registers are still restored.
/// Returns `(writes_issued, had_failure)`.
pub fn restore_maxwell_elcg<I: RegisterIo>(io: &mut I, saved: &ElcgSaved) -> (u32, bool) {
    if !saved.mode.writes_hardware() {
        return (0, false);
    }
    let mut writes = 0u32;
    let mut failed = false;

    for i in (0..ELCG_SLOT_COUNT).rev() {
        if (saved.enabled_mask & (1u32 << i)) == 0 {
            continue;
        }
        let reg = slot_reg(i);
        match io.read32(reg) {
            Ok(cur) if !is_bus_error(cur) => {
                if io.write32(reg, elcg_disable_value(cur)).is_ok() {
                    writes = writes.saturating_add(1);
                } else {
                    failed = true;
                }
            }
            _ => failed = true,
        }
    }

    if let Some(idle1) = saved.idle1 {
        if io.write32(ELCG_IDLE_FILTER_1, idle1).is_ok() {
            writes = writes.saturating_add(1);
        } else {
            failed = true;
        }
        match io.read32(ELCG_IDLE_FILTER_1) {
            Ok(rb) if !is_bus_error(rb) && rb == idle1 => {}
            _ => failed = true,
        }
    }
    if let Some(idle0) = saved.idle0 {
        if io.write32(ELCG_IDLE_FILTER_0, idle0).is_ok() {
            writes = writes.saturating_add(1);
        } else {
            failed = true;
        }
        match io.read32(ELCG_IDLE_FILTER_0) {
            Ok(rb) if !is_bus_error(rb) && rb == idle0 => {}
            _ => failed = true,
        }
    }

    for i in (0..ELCG_SLOT_COUNT).rev() {
        if (saved.valid_mask & (1u32 << i)) == 0 {
            continue;
        }
        let reg = slot_reg(i);
        if io.write32(reg, saved.orig[i]).is_ok() {
            writes = writes.saturating_add(1);
        } else {
            failed = true;
        }
        match io.read32(reg) {
            Ok(rb) if !is_bus_error(rb) && rb == saved.orig[i] => {}
            _ => failed = true,
        }
    }

    (writes, failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_rs_abi::NvStatus;

    struct MockRegs {
        slots: [u32; ELCG_SLOT_COUNT],
        idle0: u32,
        idle1: u32,
        writes: usize,
        fail_reg: Option<u32>,
    }

    impl MockRegs {
        fn k2200_boot() -> Self {
            Self {
                slots: [0x2200_2254; ELCG_SLOT_COUNT],
                idle0: 0x1234_5678,
                idle1: 0x9abc_def0,
                writes: 0,
                fail_reg: None,
            }
        }
    }

    impl RegisterIo for MockRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == ELCG_IDLE_FILTER_0 {
                return Ok(self.idle0);
            }
            if offset == ELCG_IDLE_FILTER_1 {
                return Ok(self.idle1);
            }
            if offset >= ELCG_BASE && offset < ELCG_BASE + (ELCG_SLOT_COUNT as u32) * 4 {
                let idx = ((offset - ELCG_BASE) / 4) as usize;
                return Ok(self.slots[idx]);
            }
            Err(NvStatus::INVALID_ARGUMENT)
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_reg == Some(offset) {
                return Err(NvStatus(0x40));
            }
            self.writes += 1;
            if offset == ELCG_IDLE_FILTER_0 {
                self.idle0 = value;
                return Ok(());
            }
            if offset == ELCG_IDLE_FILTER_1 {
                self.idle1 = value;
                return Ok(());
            }
            if offset >= ELCG_BASE && offset < ELCG_BASE + (ELCG_SLOT_COUNT as u32) * 4 {
                let idx = ((offset - ELCG_BASE) / 4) as usize;
                self.slots[idx] = value;
                return Ok(());
            }
            Err(NvStatus::INVALID_ARGUMENT)
        }
    }

    #[test]
    fn param_decoding_rejects_out_of_range() {
        assert_eq!(ElcgMode::from_param(0), Some(ElcgMode::Off));
        assert_eq!(ElcgMode::from_param(1), Some(ElcgMode::EnableAll));
        assert_eq!(ElcgMode::from_param(2), Some(ElcgMode::StockFirstEight));
        assert_eq!(ElcgMode::from_param(3), Some(ElcgMode::InitOnly));
        assert_eq!(ElcgMode::from_param(4), None);
    }

    #[test]
    fn off_mode_performs_zero_writes() {
        let mut io = MockRegs::k2200_boot();
        let saved = apply_maxwell_elcg(&mut io, ElcgMode::Off);
        assert_eq!(io.writes, 0);
        assert_eq!(restore_maxwell_elcg(&mut io, &saved), (0, false));
        assert_eq!(io.writes, 0);
    }

    #[test]
    fn k2200_stock_first_eight_apply_and_exact_restore() {
        let mut io = MockRegs::k2200_boot();
        let saved = apply_maxwell_elcg(&mut io, ElcgMode::StockFirstEight);
        assert_eq!(saved.valid_mask, (1u32 << ELCG_SLOT_COUNT) - 1);
        assert_eq!(saved.enabled_mask, (1u32 << ELCG_STOCK_ACTIVE_SLOTS) - 1);
        for &slot in &io.slots[..ELCG_STOCK_ACTIVE_SLOTS] {
            assert_eq!(slot, 0x2200_2245);
        }
        for &slot in &io.slots[ELCG_STOCK_ACTIVE_SLOTS..] {
            assert_eq!(slot, 0x2200_2254);
        }
        assert_eq!(io.idle0, 0);
        assert_eq!(io.idle1, 0);

        let (writes, failed) = restore_maxwell_elcg(&mut io, &saved);
        assert!(!failed);
        assert_eq!(writes, 8 + 2 + 24);
        assert_eq!(io.slots, [0x2200_2254; ELCG_SLOT_COUNT]);
        assert_eq!(io.idle0, 0x1234_5678);
        assert_eq!(io.idle1, 0x9abc_def0);
    }

    #[test]
    fn skips_pri_fault_and_tracks_restore_error() {
        let mut io = MockRegs::k2200_boot();
        io.slots[5] = 0xbadf_5040;
        let saved = apply_maxwell_elcg(&mut io, ElcgMode::EnableAll);
        assert_eq!(saved.valid_mask & (1 << 5), 0);
        assert_eq!(saved.enabled_mask & (1 << 5), 0);
        assert_eq!(io.slots[5], 0xbadf_5040);

        io.fail_reg = Some(slot_reg(3));
        let (_, failed) = restore_maxwell_elcg(&mut io, &saved);
        assert!(failed);
        assert_eq!(io.slots[0], 0x2200_2254);
    }

    #[test]
    fn init_only_never_enables_slots() {
        let mut io = MockRegs::k2200_boot();
        io.slots[0] = 0x2200_0000;
        let saved = apply_maxwell_elcg(&mut io, ElcgMode::InitOnly);
        assert_eq!(saved.enabled_mask, 0);
        assert_eq!(io.slots[0], elcg_init_value(0x2200_0000));
        assert_eq!(io.slots[0], 0x2200_2210);
        let (_, failed) = restore_maxwell_elcg(&mut io, &saved);
        assert!(!failed);
        assert_eq!(io.slots[0], 0x2200_0000);
    }

    #[test]
    fn restore_detects_readback_mismatch() {
        struct StaleReadback {
            inner: MockRegs,
            override_reg: u32,
            override_val: u32,
        }
        impl RegisterIo for StaleReadback {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == self.override_reg {
                    return Ok(self.override_val);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }
        let saved = {
            let mut io = MockRegs::k2200_boot();
            apply_maxwell_elcg(&mut io, ElcgMode::StockFirstEight)
        };
        for (override_reg, override_val) in [
            (slot_reg(3), 0x2200_2245),
            (slot_reg(4), 0xbadf_5040),
            (ELCG_IDLE_FILTER_0, 0),
        ] {
            let mut io = MockRegs::k2200_boot();
            let _ = apply_maxwell_elcg(&mut io, ElcgMode::StockFirstEight);
            let mut stale = StaleReadback {
                inner: io,
                override_reg,
                override_val,
            };
            let (_, failed) = restore_maxwell_elcg(&mut stale, &saved);
            assert!(failed, "expected readback failure for {override_reg:#x}");
            // Other registers must still have been restored despite the mismatch.
            assert_eq!(stale.inner.slots[0], 0x2200_2254);
            assert_eq!(stale.inner.idle1, 0x9abc_def0);
        }
    }
}
