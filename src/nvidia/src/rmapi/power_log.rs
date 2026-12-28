//! The physical GPU board-power samples returned by 0x2080a60b.

use crate::le::idx::{put_u32, put_u64, zero};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

const RECORDS: usize = 120;
const RECORD_BYTES: usize = 16;
const HEADER_BYTES: usize = 8;

/// The existing tick's board power readings, in PTIMER order (stock divergence SD-282).
pub struct PowerLog {
    times_ns: [u64; RECORDS],
    power_mw: [u32; RECORDS],
    place: usize,
    used: usize,
}

impl PowerLog {
    pub const EMPTY: Self = Self {
        times_ns: [0; RECORDS],
        power_mw: [0; RECORDS],
        place: 0,
        used: 0,
    };

    pub fn is_empty(&self) -> bool {
        self.used == 0
    }

    pub fn clear(&mut self) {
        self.place = 0;
        self.used = 0;
    }

    pub fn note(&mut self, time_ns: u64, power_mw: u32) {
        self.times_ns[self.place] = time_ns;
        self.power_mw[self.place] = power_mw;
        self.place = (self.place + 1) % RECORDS;
        self.used = (self.used + 1).min(RECORDS);
    }

    /// Copies the ring in place order and reports the byte position of the next record.
    pub fn reply(&self, params: &mut [u8]) -> NvStatus {
        if params.len() != HEADER_BYTES + RECORDS * RECORD_BYTES {
            return status::INVALID_PARAM_STRUCT;
        }
        zero(&mut params[4..]);
        put_u32(params, 4, (self.place * RECORD_BYTES) as u32);
        for i in 0..self.used {
            let at = HEADER_BYTES + i * RECORD_BYTES;
            put_u64(params, at, self.times_ns[i]);
            put_u32(params, at + 8, 1);
            put_u32(params, at + 12, self.power_mw[i]);
        }
        status::OK
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::le::idx::{u32 as get_u32, u64 as get_u64};

    const REPLY_BYTES: usize = HEADER_BYTES + RECORDS * RECORD_BYTES;

    #[test]
    fn note_clear_and_reply_encode_header_records_and_unused_zeroing() {
        let mut log = PowerLog::EMPTY;
        assert!(log.is_empty());

        let mut buf = [0xaau8; REPLY_BYTES];
        put_u32(&mut buf, 0, 0xfeed_face);
        assert_eq!(log.reply(&mut buf), status::OK);
        assert_eq!(get_u32(&buf, 0), 0xfeed_face);
        assert_eq!(get_u32(&buf, 4), 0);
        assert!(buf[HEADER_BYTES..].iter().all(|&b| b == 0));

        // Identical consecutive power samples are both recorded.
        log.note(1_000, 75_000);
        log.note(2_000, 75_000);
        assert!(!log.is_empty());

        let mut buf = [0xbbu8; REPLY_BYTES];
        put_u32(&mut buf, 0, 0x1122_3344);
        assert_eq!(log.reply(&mut buf), status::OK);
        assert_eq!(get_u32(&buf, 0), 0x1122_3344);
        assert_eq!(get_u32(&buf, 4), (2 * RECORD_BYTES) as u32);
        for (i, (t, mw)) in [(1_000u64, 75_000u32), (2_000, 75_000)].iter().enumerate() {
            let at = HEADER_BYTES + i * RECORD_BYTES;
            assert_eq!(get_u64(&buf, at), *t);
            assert_eq!(get_u32(&buf, at + 8), 1);
            assert_eq!(get_u32(&buf, at + 12), *mw);
        }
        assert!(buf[HEADER_BYTES + 2 * RECORD_BYTES..]
            .iter()
            .all(|&b| b == 0));

        log.clear();
        assert!(log.is_empty());
        assert_eq!(log.reply(&mut buf), status::OK);
        assert_eq!(get_u32(&buf, 4), 0);
        assert!(buf[HEADER_BYTES..].iter().all(|&b| b == 0));
    }

    #[test]
    fn reply_rejects_wrong_buffer_size_and_wraps_ring_past_capacity() {
        let mut log = PowerLog::EMPTY;
        let mut short = [0x33u8; REPLY_BYTES - 1];
        assert_eq!(log.reply(&mut short), status::INVALID_PARAM_STRUCT);
        assert!(short.iter().all(|&b| b == 0x33));

        let mut long = [0x44u8; REPLY_BYTES + 1];
        assert_eq!(log.reply(&mut long), status::INVALID_PARAM_STRUCT);
        assert!(long.iter().all(|&b| b == 0x44));

        for i in 0..123u32 {
            log.note(u64::from(i) * 100 + 5, 40_000 + i * 10);
        }
        let mut buf = [0u8; REPLY_BYTES];
        assert_eq!(log.reply(&mut buf), status::OK);
        assert_eq!(get_u32(&buf, 4), (3 * RECORD_BYTES) as u32);

        // Slots 0..3 hold wrapped samples 120..123; slots 3..120 retain samples 3..120.
        for slot in 0..RECORDS {
            let expected_idx = if slot < 3 {
                (RECORDS + slot) as u32
            } else {
                slot as u32
            };
            let at = HEADER_BYTES + slot * RECORD_BYTES;
            assert_eq!(get_u64(&buf, at), u64::from(expected_idx) * 100 + 5);
            assert_eq!(get_u32(&buf, at + 8), 1);
            assert_eq!(get_u32(&buf, at + 12), 40_000 + expected_idx * 10);
        }
    }
}
