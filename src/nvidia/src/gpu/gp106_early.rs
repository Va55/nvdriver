//! The GP106 early-boot timeout effects: the skipped journal record and the
//! flush-recovery register sequence.
//!
//! GP106 has no `OBJJSNV` before the RM software objects exist, so the original
//! journal record `_nv053823rm` returns `0x40` and the void wrapper
//! `_nv059488rm` discards it: the timeout that reached it still bubbles up as
//! `0x65` and nothing becomes a service error (wiring spec section C).
//!
//! The flush diagnostic is `GPU+1a0` = `_nv030987rm` -> `_nv013562rm(gpu, 1)`
//! (wiring spec section D): read the old enable bit of BAR0 `0x15f8`
//! (`_nv030900rm` -> `_nv030690rm` -> `_nv031108rm(0x1e)`), then set it and
//! write it back (`_nv031191rm` -> `_nv031108rm` / `_nv031269rm`). `0x15f8` is
//! `0x1580 + 0x1e * 4`. Only the first timeout queues the recovery action
//! (`GPU+0x198` -> `_nv031146rm` -> `_nv031135rm(gpu, 0)` -> `_nv013555rm`);
//! a later one still writes the bit but must not count a second request.
use super::{bar0_poll::read32_checked, registers::RegisterIo, timeout::GpuId};
use nv_rs_abi::NvStatus;

/// BAR0 register `0x1580 + 0x1e * 4`.
pub const FLUSH_RECOVERY: u32 = 0x15f8;

/// Counters the owner records without changing the original's control flow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Audit {
    /// Timeouts whose journal record was skipped because OBJJSNV is absent.
    pub journal_absent: u32,
    pub last_journal_line: u32,
    /// First flush timeouts that asked for the recovery action.
    pub recovery_requested: u32,
    /// Later flush timeouts that found the bit already set (idempotent).
    pub recovery_already_set: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EarlyHooks {
    pub audit: Audit,
}

impl EarlyHooks {
    /// `_nv059488rm`: record that the journal is absent, never fail the wait.
    pub fn journal_timeout(&mut self, _gpu: Option<GpuId>, line: u32) -> Result<(), NvStatus> {
        // _nv059488rm: the record's 0x40 is discarded; only the diagnostic is
        // kept. The caller's 0x65 is never replaced here.
        self.audit.journal_absent = self.audit.journal_absent.saturating_add(1);
        self.audit.last_journal_line = line;
        Ok(())
    }
    /// `GPU+1a0` -> `_nv013562rm(gpu, 1)`.
    pub fn flush_timeout_diagnostic<R: RegisterIo>(
        &mut self,
        registers: &mut R,
        _gpu: GpuId,
    ) -> Result<(), NvStatus> {
        // _nv030690rm: old = read(0x15f8) & 1, returned through a byte.
        // stock divergence SD-5362: fail closed on PRI faults / bus loss before
        // touching recovery state or issuing the unconditional 0x15f8 write.
        let previous = read32_checked(registers, FLUSH_RECOVERY)? & 1;
        // _nv031191rm: read again, set the bit unconditionally, write it back.
        let value = read32_checked(registers, FLUSH_RECOVERY)?;
        registers.write32(FLUSH_RECOVERY, value | 1)?;
        if previous == 0 {
            self.audit.recovery_requested = self.audit.recovery_requested.saturating_add(1);
        } else {
            self.audit.recovery_already_set = self.audit.recovery_already_set.saturating_add(1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::rmapi::status::INVALID_STATE;
    use std::vec::Vec;

    #[derive(Default)]
    struct Bus {
        value: u32,
        read_sequence: Vec<u32>,
        reads: u32,
        writes: Vec<(u32, u32)>,
        fail: bool,
    }
    impl RegisterIo for Bus {
        fn read32(&mut self, address: u32) -> Result<u32, NvStatus> {
            assert_eq!(address, FLUSH_RECOVERY);
            let idx = self.reads as usize;
            self.reads += 1;
            if self.fail {
                return Err(NvStatus(0x43));
            }
            if let Some(&val) = self.read_sequence.get(idx) {
                return Ok(val);
            }
            Ok(self.value)
        }
        fn write32(&mut self, address: u32, value: u32) -> Result<(), NvStatus> {
            assert_eq!(address, FLUSH_RECOVERY);
            self.value = value;
            self.writes.push((address, value));
            Ok(())
        }
    }

    #[test]
    fn first_timeout_reads_twice_sets_the_bit_and_counts_one_request() {
        let mut hooks = EarlyHooks::default();
        let mut bus = Bus::default();
        hooks.flush_timeout_diagnostic(&mut bus, GpuId(0)).unwrap();
        assert_eq!(bus.reads, 2, "old value then the value that is written");
        assert_eq!(bus.writes.as_slice(), &[(FLUSH_RECOVERY, 1)]);
        assert_eq!(hooks.audit.recovery_requested, 1);
        assert_eq!(hooks.audit.recovery_already_set, 0);
    }

    #[test]
    fn a_second_timeout_writes_the_bit_again_without_a_new_request() {
        let mut hooks = EarlyHooks::default();
        let mut bus = Bus {
            value: 1,
            ..Bus::default()
        };
        hooks.flush_timeout_diagnostic(&mut bus, GpuId(0)).unwrap();
        assert_eq!(bus.writes.as_slice(), &[(FLUSH_RECOVERY, 1)]);
        assert_eq!(hooks.audit.recovery_requested, 0);
        assert_eq!(hooks.audit.recovery_already_set, 1);
    }

    #[test]
    fn other_bits_of_the_register_are_preserved() {
        let mut hooks = EarlyHooks::default();
        let mut bus = Bus {
            value: 0xffff_fffe,
            ..Bus::default()
        };
        hooks.flush_timeout_diagnostic(&mut bus, GpuId(0)).unwrap();
        assert_eq!(bus.writes.as_slice(), &[(FLUSH_RECOVERY, 0xffff_ffff)]);
        assert_eq!(hooks.audit.recovery_requested, 1);
    }

    #[test]
    fn a_register_failure_is_returned_and_nothing_is_counted() {
        let mut hooks = EarlyHooks::default();
        let mut bus = Bus {
            fail: true,
            ..Bus::default()
        };
        assert_eq!(
            hooks.flush_timeout_diagnostic(&mut bus, GpuId(0)),
            Err(NvStatus(0x43))
        );
        assert_eq!(hooks.audit.recovery_requested, 0);
        assert!(bus.writes.is_empty());
    }

    #[test]
    fn the_absent_journal_is_recorded_and_never_fails_the_timeout() {
        let mut hooks = EarlyHooks::default();
        hooks.journal_timeout(Some(GpuId(0)), 0x76).unwrap();
        hooks.journal_timeout(Some(GpuId(0)), 0x2a3).unwrap();
        assert_eq!(hooks.audit.journal_absent, 2);
        assert_eq!(hooks.audit.last_journal_line, 0x2a3);
    }

    #[test]
    fn first_read_pri_fault_and_bus_loss_fail_closed() {
        for fault in [0xffff_ffff, 0xbad0_0000, 0xbadf_5040, 0xbadf_ffff] {
            let mut hooks = EarlyHooks::default();
            let mut bus = Bus {
                value: fault,
                ..Bus::default()
            };
            assert_eq!(
                hooks.flush_timeout_diagnostic(&mut bus, GpuId(0)),
                Err(INVALID_STATE)
            );
            assert_eq!(bus.reads, 1);
            assert!(bus.writes.is_empty());
            assert_eq!(hooks.audit.recovery_requested, 0);
            assert_eq!(hooks.audit.recovery_already_set, 0);
        }
    }

    #[test]
    fn second_read_pri_fault_and_bus_loss_fail_closed() {
        for first in [0, 1] {
            for fault in [0xffff_ffff, 0xbad0_0000, 0xbadf_5041, 0xbadf_ffff] {
                let mut hooks = EarlyHooks::default();
                let mut bus = Bus {
                    read_sequence: std::vec![first, fault],
                    ..Bus::default()
                };
                assert_eq!(
                    hooks.flush_timeout_diagnostic(&mut bus, GpuId(0)),
                    Err(INVALID_STATE)
                );
                assert_eq!(bus.reads, 2);
                assert!(bus.writes.is_empty());
                assert_eq!(hooks.audit.recovery_requested, 0);
                assert_eq!(hooks.audit.recovery_already_set, 0);
            }
        }
    }

    #[test]
    fn non_fault_values_adjacent_to_pri_error_range_still_proceed() {
        for ok_val in [0xbacf_ffff, 0xbae0_0000] {
            let mut hooks = EarlyHooks::default();
            let mut bus = Bus {
                value: ok_val,
                ..Bus::default()
            };
            hooks.flush_timeout_diagnostic(&mut bus, GpuId(0)).unwrap();
            assert_eq!(bus.reads, 2);
            assert_eq!(bus.writes.as_slice(), &[(FLUSH_RECOVERY, ok_val | 1)]);
            let expected_req = u32::from((ok_val & 1) == 0);
            let expected_set = u32::from((ok_val & 1) != 0);
            assert_eq!(hooks.audit.recovery_requested, expected_req);
            assert_eq!(hooks.audit.recovery_already_set, expected_set);
        }
    }
}
