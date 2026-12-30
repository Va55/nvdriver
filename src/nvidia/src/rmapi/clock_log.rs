//! The log behind "Clock samples" of `nvidia-smi -q`, `0x20809040` (`_nv057543rm`).
use crate::le::idx::{put_u32, put_u64};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

const RECORDS: usize = 100;
const RECORD_BYTES: usize = 0x30;
/// Memory clock domain, as `0x20809064` names it.
const MCLK_DOMAIN: u32 = 0x10;

#[derive(Clone, Copy)]
struct Record {
    /// PTIMER time; NVML converts it with `0x20800406`.
    time_ns: u64,
    gpc_khz: u32,
    mclk_khz: u32,
}

/// A ring of the last clock changes of one GPU. Like stock's (`_nv031349rm`), its place starts
/// again at 0 after the last record and unused records of the reply are zero.
///
/// Stock logs a change when it programs the clocks. This log holds the changes that the live
/// telemetry reads (stock divergence SD-168).
pub struct ClockLog {
    records: [Record; RECORDS],
    /// Where the next record goes.
    place: usize,
    /// How many records are in the ring; they are the first ones.
    used: usize,
}

impl ClockLog {
    pub const EMPTY: Self = Self {
        records: [Record {
            time_ns: 0,
            gpc_khz: 0,
            mclk_khz: 0,
        }; RECORDS],
        place: 0,
        used: 0,
    };

    pub fn clear(&mut self) {
        self.place = 0;
        self.used = 0;
    }

    /// Adds clocks that were just read, if they differ from the last record. `now` reads PTIMER;
    /// without a time there is no record.
    pub fn note(&mut self, gpc_khz: u32, mclk_khz: u32, now: impl FnOnce() -> Option<u64>) {
        let last = &self.records[(self.place + RECORDS - 1) % RECORDS];
        if self.used != 0 && (last.gpc_khz, last.mclk_khz) == (gpc_khz, mclk_khz) {
            return;
        }
        let Some(time_ns) = now() else {
            return;
        };
        self.records[self.place] = Record {
            time_ns,
            gpc_khz,
            mclk_khz,
        };
        self.place = (self.place + 1) % RECORDS;
        self.used = (self.used + 1).min(RECORDS);
    }

    /// The reply: the byte place in the ring at +4 and all records from +8. Stock leaves the word
    /// at +0 alone. `gpc_domain` runs at `gpc_scale` times GPCCLK. The flags and the source of
    /// each clock stay 0: flags 0 is how stock marks a clock that it read and did not program.
    pub fn reply(&self, gpc_domain: u32, gpc_scale: u32, params: &mut [u8]) -> NvStatus {
        if params.len() != 8 + RECORDS * RECORD_BYTES {
            return status::INVALID_PARAM_STRUCT;
        }
        crate::le::idx::zero(&mut params[4..]);
        put_u32(params, 4, (self.place * RECORD_BYTES) as u32);
        for (i, record) in self.records.iter().take(self.used).enumerate() {
            let at = 8 + i * RECORD_BYTES;
            let gpc_khz = record.gpc_khz.saturating_mul(gpc_scale);
            put_u64(params, at, record.time_ns);
            put_u32(params, at + 0x0c, gpc_domain);
            put_u32(params, at + 0x10, gpc_khz);
            put_u32(params, at + 0x14, gpc_khz);
            put_u32(params, at + 0x20, MCLK_DOMAIN);
            put_u32(params, at + 0x24, record.mclk_khz);
            put_u32(params, at + 0x28, record.mclk_khz);
        }
        status::OK
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::le::idx::{u32 as get_u32, u64 as get_u64};

    const REPLY_BYTES: usize = 8 + RECORDS * RECORD_BYTES;

    #[test]
    fn note_deduplicates_lazily_handles_missing_time_and_clear() {
        let mut log = ClockLog::EMPTY;
        let mut now_calls = 0usize;

        // First note of (0, 0) must still record even though EMPTY records are zeroed.
        log.note(0, 0, || {
            now_calls += 1;
            Some(100)
        });
        assert_eq!(now_calls, 1);

        // Identical clocks do not invoke `now` and do not advance the ring.
        log.note(0, 0, || {
            now_calls += 1;
            Some(200)
        });
        assert_eq!(now_calls, 1);

        // Missing timestamp drops the sample without suppressing a later retry of the same clocks.
        log.note(1_200_000, 877_000, || {
            now_calls += 1;
            None
        });
        assert_eq!(now_calls, 2);
        log.note(1_200_000, 877_000, || {
            now_calls += 1;
            Some(300)
        });
        assert_eq!(now_calls, 3);

        // Verify reply preserves header word +0, writes place at +4, and encodes both records.
        let mut buf = [0xaau8; REPLY_BYTES];
        put_u32(&mut buf, 0, 0x1234_5678);
        assert_eq!(log.reply(0x01, 2, &mut buf), status::OK);
        assert_eq!(get_u32(&buf, 0), 0x1234_5678);
        assert_eq!(get_u32(&buf, 4), (2 * RECORD_BYTES) as u32);
        assert_eq!(get_u64(&buf, 8), 100);
        assert_eq!(get_u32(&buf, 8 + 0x0c), 0x01);
        assert_eq!(get_u32(&buf, 8 + 0x10), 0);
        assert_eq!(get_u32(&buf, 8 + 0x20), MCLK_DOMAIN);

        let r1 = 8 + RECORD_BYTES;
        assert_eq!(get_u64(&buf, r1), 300);
        assert_eq!(get_u32(&buf, r1 + 0x0c), 0x01);
        assert_eq!(get_u32(&buf, r1 + 0x10), 2_400_000);
        assert_eq!(get_u32(&buf, r1 + 0x14), 2_400_000);
        assert_eq!(get_u32(&buf, r1 + 0x20), MCLK_DOMAIN);
        assert_eq!(get_u32(&buf, r1 + 0x24), 877_000);
        assert_eq!(get_u32(&buf, r1 + 0x28), 877_000);
        // Unused records are zeroed.
        assert!(buf[8 + 2 * RECORD_BYTES..].iter().all(|&b| b == 0));

        // Clear resets place and used, allowing identical clocks to be recorded again.
        log.clear();
        log.note(1_200_000, 877_000, || {
            now_calls += 1;
            Some(400)
        });
        assert_eq!(now_calls, 4);
        assert_eq!(log.reply(0x01, 1, &mut buf), status::OK);
        assert_eq!(get_u32(&buf, 4), RECORD_BYTES as u32);
        assert_eq!(get_u64(&buf, 8), 400);
        assert!(buf[8 + RECORD_BYTES..].iter().all(|&b| b == 0));
    }

    #[test]
    fn reply_rejects_wrong_size_saturates_gpc_scale_and_wraps_ring() {
        let mut log = ClockLog::EMPTY;
        let mut short = [0x55u8; REPLY_BYTES - 1];
        assert_eq!(log.reply(1, 1, &mut short), status::INVALID_PARAM_STRUCT);
        assert!(short.iter().all(|&b| b == 0x55));

        let mut long = [0x55u8; REPLY_BYTES + 1];
        assert_eq!(log.reply(1, 1, &mut long), status::INVALID_PARAM_STRUCT);
        assert!(long.iter().all(|&b| b == 0x55));

        // Insert 100 distinct samples so the cursor wraps to place=0 while previous sample is slot 99.
        for i in 0..100u32 {
            log.note(1_000 + i, 500 + i, || Some(u64::from(i) * 10 + 1));
        }
        let mut wrap_dup_called = false;
        log.note(1_099, 599, || {
            wrap_dup_called = true;
            Some(888_888)
        });
        assert!(!wrap_dup_called);
        let mut buf = [0u8; REPLY_BYTES];
        assert_eq!(log.reply(0x20, 2, &mut buf), status::OK);
        assert_eq!(get_u32(&buf, 4), 0);

        // Insert 2 more distinct samples (100 and 101): advances to place=2, overwriting slots 0 and 1.
        for i in 100..102u32 {
            let gpc = if i == 101 { u32::MAX - 10 } else { 1_000 + i };
            log.note(gpc, 500 + i, || Some(u64::from(i) * 10 + 1));
        }
        // Duplicate of slot 1 (the last inserted sample) is ignored after overwriting.
        let mut dup_called = false;
        log.note(u32::MAX - 10, 601, || {
            dup_called = true;
            Some(999_999)
        });
        assert!(!dup_called);

        assert_eq!(log.reply(0x20, 2, &mut buf), status::OK);
        assert_eq!(get_u32(&buf, 4), (2 * RECORD_BYTES) as u32);
        // Slot 0 now holds sample 100.
        assert_eq!(get_u64(&buf, 8), 1001);
        assert_eq!(get_u32(&buf, 8 + 0x10), 2_200);
        assert_eq!(get_u32(&buf, 8 + 0x24), 600);
        // Slot 1 holds sample 101 with gpc_scale saturating at u32::MAX.
        let s1 = 8 + RECORD_BYTES;
        assert_eq!(get_u64(&buf, s1), 1011);
        assert_eq!(get_u32(&buf, s1 + 0x10), u32::MAX);
        assert_eq!(get_u32(&buf, s1 + 0x14), u32::MAX);
        assert_eq!(get_u32(&buf, s1 + 0x24), 601);
        // Slot 2 still holds sample 2 (oldest remaining entry).
        let s2 = 8 + 2 * RECORD_BYTES;
        assert_eq!(get_u64(&buf, s2), 21);
        assert_eq!(get_u32(&buf, s2 + 0x10), 2_004);
    }
}
