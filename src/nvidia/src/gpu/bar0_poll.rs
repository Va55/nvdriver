//! Shared `no_std` BAR0/MMIO PRI-fault classification and bounded polling helpers.

use super::registers::RegisterIo;
use crate::rmapi::status::{INVALID_ARGUMENT, INVALID_STATE, TIMEOUT};
use nv_rs_abi::NvStatus;

/// Returns `true` for PCIe bus-loss (`0xffff_ffff`), indicating the GPU has
/// fallen off the bus or BAR0 is unmapped.
#[inline]
pub const fn is_bus_loss_word(v: u32) -> bool {
    v == u32::MAX
}

/// Returns `true` for an NVIDIA PRI error readback (`0xbad0_0000..=0xbadf_ffff`)
/// without treating `0xffff_ffff` (PCIe bus-loss) as a PRI error.
///
/// Use this when `0xffff_ffff` is a valid register value (such as an all-open
/// PLM register) or must be handled differently from a PRI error.
#[inline]
pub const fn is_pri_error_word(v: u32) -> bool {
    (v & 0xfff0_0000) == 0xbad0_0000
}

/// Returns `true` for PCIe bus-loss (`0xffff_ffff`) or NVIDIA PRI error
/// (`0xbad0_0000..=0xbadf_ffff`) MMIO readbacks.
///
/// Matches the canonical PRI-fault mask used across `gpu::gr_golden` and
/// `gpu::hbm_clock`.
#[inline]
pub const fn is_pri_fault_word(v: u32) -> bool {
    // Spelled out, not `is_bus_loss_word(v) || is_pri_error_word(v)`: the parity
    // ledger (tools/build_parity_ledger.py `_PRI_FAULT_HELPER`) matches this body.
    v == u32::MAX || (v & 0xfff0_0000) == 0xbad0_0000
}

/// Runs `read` and fails closed with `INVALID_STATE` on PCIe bus-loss or
/// NVIDIA PRI-error words ([`is_pri_fault_word`]). For callers whose `Io`
/// trait is not [`RegisterIo`].
pub fn checked_read(read: impl FnOnce() -> Result<u32, NvStatus>) -> Result<u32, NvStatus> {
    let val = read()?;
    if is_pri_fault_word(val) {
        return Err(INVALID_STATE);
    }
    Ok(val)
}

/// Reads a BAR0 register via `io` and fails closed with `INVALID_STATE` on
/// PCIe bus-loss or NVIDIA PRI-error words ([`is_pri_fault_word`]).
pub fn read32_checked<R: RegisterIo>(io: &mut R, offset: u32) -> Result<u32, NvStatus> {
    checked_read(|| io.read32(offset))
}

/// Reads a BAR0 register via `io`, failing closed with `GPU_IS_LOST` (`0x0f`) on
/// PCIe bus loss (`0xffff_ffff`) and `INVALID_STATE` (`0x40`) on NVIDIA PRI errors
/// (`0xbad0_0000..=0xbadf_ffff`).
pub fn read32_checked_gpu_lost<R: RegisterIo>(io: &mut R, offset: u32) -> Result<u32, NvStatus> {
    let val = io.read32(offset)?;
    match checked(val) {
        Ok(v) => Ok(v),
        Err(WaitError::GpuGone) => Err(super::stage::GPU_IS_LOST),
        Err(WaitError::ReadFailed(_)) => Err(INVALID_STATE),
        Err(WaitError::Status(status)) => Err(status),
        Err(WaitError::TimeOver(_)) => Err(TIMEOUT),
    }
}

/// Returns `(read(stat_reg) & read(mask_reg)) != 0` via [`read32_checked`] on both reads,
/// failing closed on PRI faults and bus loss (`_nv028543rm`, shared by NVENC and NVDEC).
pub fn is_masked_pending<R: RegisterIo>(
    io: &mut R,
    stat_reg: u32,
    mask_reg: u32,
) -> Result<bool, NvStatus> {
    let stat = read32_checked(io, stat_reg)?;
    let mask = read32_checked(io, mask_reg)?;
    Ok((stat & mask) != 0)
}

/// Why a wait ended without the awaited word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitError {
    /// The time is over. The last word is kept.
    TimeOver(u32),
    /// The register answered with a PRI error.
    ReadFailed(u32),
    /// The GPU no longer answers.
    GpuGone,
    /// The read itself, or the caller, gave this status.
    Status(NvStatus),
}

impl From<NvStatus> for WaitError {
    fn from(status: NvStatus) -> Self {
        Self::Status(status)
    }
}

/// `word`, or how the read of it failed. Not for registers where such a word is a legal value.
#[inline]
pub const fn checked(word: u32) -> Result<u32, WaitError> {
    if is_bus_loss_word(word) {
        Err(WaitError::GpuGone)
    } else if is_pri_error_word(word) {
        Err(WaitError::ReadFailed(word))
    } else {
        Ok(word)
    }
}

/// The limit of a wait: up to `tries` reads, with `step_us` between two of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wait {
    pub tries: u32,
    pub step_us: u32,
}

impl Wait {
    /// Reads until `ready` accepts the word, and returns that word.
    ///
    /// The first read has no delay before it, and the last one has none after it. An error of `read`
    /// ends the wait at once. So `read` decides what a failed read does: with [`checked`] it ends
    /// the wait, without it `ready` gets the word. No tries at all are an invalid argument.
    ///
    /// Both closures get `io`, because one host often does the reads and the delays.
    pub fn until<I: ?Sized>(
        self,
        io: &mut I,
        mut read: impl FnMut(&mut I) -> Result<u32, WaitError>,
        mut delay: impl FnMut(&mut I, u32),
        mut ready: impl FnMut(u32) -> bool,
    ) -> Result<u32, WaitError> {
        let mut last = Err(WaitError::Status(NvStatus::INVALID_ARGUMENT));
        for left in (0..self.tries).rev() {
            let word = read(io)?;
            if ready(word) {
                return Ok(word);
            }
            last = Err(WaitError::TimeOver(word));
            if left != 0 {
                delay(io, self.step_us);
            }
        }
        last
    }
}

/// Polls the BAR0 register `reg` with [`read32_checked`] until `ready` accepts it.
///
/// Zero `max_polls` is `INVALID_ARGUMENT` and touches no register. A timeout is `TIMEOUT`,
/// and a PRI fault or bus loss on any read is `INVALID_STATE`.
pub fn poll_register<R: RegisterIo, D: FnMut(u32)>(
    io: &mut R,
    reg: u32,
    max_polls: u32,
    delay_us: u32,
    mut delay: D,
    ready: impl FnMut(u32) -> bool,
) -> Result<u32, NvStatus> {
    if max_polls == 0 {
        return Err(INVALID_ARGUMENT);
    }
    Wait {
        tries: max_polls,
        step_us: delay_us,
    }
    .until(
        io,
        |io| Ok(read32_checked(io, reg)?),
        |_, us| delay(us),
        ready,
    )
    .map_err(|error| match error {
        WaitError::Status(status) => status,
        WaitError::TimeOver(_) => TIMEOUT,
        WaitError::ReadFailed(_) | WaitError::GpuGone => INVALID_STATE,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::stage::GPU_IS_LOST;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn pri_fault_word_classifies_bus_loss_and_pri_error_family() {
        assert!(is_bus_loss_word(u32::MAX));
        assert!(!is_pri_error_word(u32::MAX));
        assert!(is_pri_fault_word(u32::MAX));

        for pri_err in [
            0xbad0_0000,
            0xbad0_ffff,
            0xbad1_2345,
            0xbadf_0000,
            0xbadf_1100,
            0xbadf_5040,
            0xbadf_ffff,
        ] {
            assert!(
                !is_bus_loss_word(pri_err),
                "unexpected bus-loss for {pri_err:#010x}"
            );
            assert!(
                is_pri_error_word(pri_err),
                "expected PRI error for {pri_err:#010x}"
            );
            assert!(
                is_pri_fault_word(pri_err),
                "expected fault for {pri_err:#010x}"
            );
        }

        for valid in [
            0x0000_0000,
            0x0000_0001,
            0xbacf_ffff,
            0xbae0_0000,
            0xdead_beef,
            0xffff_fffe,
        ] {
            assert!(
                !is_bus_loss_word(valid),
                "unexpected bus-loss for {valid:#010x}"
            );
            assert!(
                !is_pri_error_word(valid),
                "unexpected PRI error for {valid:#010x}"
            );
            assert!(
                !is_pri_fault_word(valid),
                "expected non-fault for {valid:#010x}"
            );
        }
    }

    /// The result of a wait for bit 4, and its reads (`r`) and delays (`d`) in their order.
    fn run(tries: u32, words: &[Result<u32, NvStatus>]) -> (Result<u32, WaitError>, Vec<char>) {
        struct Fake<'a>(core::slice::Iter<'a, Result<u32, NvStatus>>, Vec<char>);
        let mut fake = Fake(words.iter(), Vec::new());
        let result = Wait { tries, step_us: 7 }.until(
            &mut fake,
            |fake| {
                fake.1.push('r');
                checked((*fake.0.next().expect("a read too many"))?)
            },
            |fake, us| {
                assert_eq!(us, 7);
                fake.1.push('d');
            },
            |word| word & 0x10 != 0,
        );
        (result, fake.1)
    }

    #[test]
    fn a_wait_reads_first_and_delays_only_between_two_reads() {
        for (tries, words, result, order) in [
            (1, &[Ok(0x10)][..], Ok(0x10), "r"),
            (5, &[Ok(0x11)], Ok(0x11), "r"),
            (3, &[Ok(0), Ok(1), Ok(0x10)], Ok(0x10), "rdrdr"),
            (1, &[Ok(2)], Err(WaitError::TimeOver(2)), "r"),
            (
                3,
                &[Ok(1), Ok(2), Ok(3)],
                Err(WaitError::TimeOver(3)),
                "rdrdr",
            ),
        ] {
            assert_eq!(run(tries, words), (result, order.chars().collect()));
        }
    }

    #[test]
    fn a_failed_read_ends_the_wait_at_once_and_says_how() {
        // 0xbadf_5050 and 0xffff_ffff have the awaited bit.
        for (word, error) in [
            (Ok(0xbadf_5050), WaitError::ReadFailed(0xbadf_5050)),
            (Ok(0xbad0_0010), WaitError::ReadFailed(0xbad0_0010)),
            (Ok(u32::MAX), WaitError::GpuGone),
            (Err(GPU_IS_LOST), WaitError::Status(GPU_IS_LOST)),
        ] {
            assert_eq!(run(5, &[word]), (Err(error), vec!['r']));
            assert_eq!(run(5, &[Ok(0), word]), (Err(error), vec!['r', 'd', 'r']));
        }
    }

    #[test]
    fn a_wait_without_tries_touches_nothing() {
        let invalid = WaitError::Status(NvStatus::INVALID_ARGUMENT);
        assert_eq!(run(0, &[]), (Err(invalid), vec![]));
    }

    #[test]
    fn without_the_check_the_caller_sees_the_failed_word() {
        // How a wait goes on over a register that does not answer yet.
        let mut words = [0xbadf_1100, u32::MAX, 0x10].into_iter();
        let mut seen = Vec::new();
        let result = Wait {
            tries: 3,
            step_us: 1,
        }
        .until(
            &mut words,
            |words| Ok(words.next().expect("a read too many")),
            |_, _| {},
            |word| {
                seen.push(word);
                !is_pri_fault_word(word) && word & 0x10 != 0
            },
        );
        assert_eq!(result, Ok(0x10));
        assert_eq!(seen, [0xbadf_1100, u32::MAX, 0x10]);
    }

    #[test]
    fn read32_checked_gpu_lost_separates_bus_loss_from_pri_error() {
        struct OneWord(Result<u32, NvStatus>);
        impl RegisterIo for OneWord {
            fn read32(&mut self, _offset: u32) -> Result<u32, NvStatus> {
                self.0
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }

        assert_eq!(
            read32_checked_gpu_lost(&mut OneWord(Ok(0x1234)), 0),
            Ok(0x1234)
        );
        assert_eq!(
            read32_checked_gpu_lost(&mut OneWord(Ok(u32::MAX)), 0),
            Err(GPU_IS_LOST)
        );
        for pri in [0xbad0_0000, 0xbadf_5040] {
            assert_eq!(
                read32_checked_gpu_lost(&mut OneWord(Ok(pri)), 0),
                Err(INVALID_STATE)
            );
        }
        assert_eq!(
            read32_checked_gpu_lost(&mut OneWord(Err(NvStatus(0x55))), 0),
            Err(NvStatus(0x55))
        );
    }
}
