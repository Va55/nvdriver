//! HDMI 2.1 Fixed Rate Link capacity, NV0073 control 0x7302a8.
//! Offsets follow ctrl0073specific.h. R580 uses software binary32 for
//! clocks and times. Keep the operation order, including intermediate
//! roundings and 32-bit wrap in the packet and line counts.
use crate::binary32::Scalar;
use crate::le::idx::{put_u32, u32 as u32_at, zero};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

#[cfg(test)]
mod tests;

fn units(n: u32) -> Scalar {
    Scalar::from(n)
}

/// _nv025539rm. Offsets in individual calculations are relative to the
/// input and result, which are disjoint substructures of the packet.
#[inline(never)]
pub(super) fn capacity(p: &mut [u8]) -> NvStatus {
    if p.len() < 132 {
        return status::INVALID_PARAM_STRUCT;
    }
    match p[0] {
        cmd @ (1 | 2) => {
            let (params, tail) = p.split_at_mut(60);
            let input = &params[4..];
            let out = &mut tail[..36];
            zero(out);
            let line = Line::new(input, cmd == 2);
            if cmd == 1 {
                line.uncompressed(input, out);
            } else {
                line.compressed(input, out);
            }
        }
        3..=5 => query_preset(p),
        6 => select_slices(p),
        _ => return status::INVALID_ARGUMENT,
    }
    status::OK
}

// _nv022138rm. Compute the required decoder throughput in whole MHz
// before applying the half-clock factor for subsampled encodings.
// At most 16 slices are possible, so all relevant comparisons are exact
// in integers (the largest threshold here is 2 * 400 * 16 MHz).
fn select_slices(p: &mut [u8]) {
    let mhz = u32_at(p, 12) / 100;
    let divisor = if matches!(u32_at(p, 28), 2 | 3) { 2 } else { 1 };
    let per_slice = divisor * if mhz <= 2720 * divisor { 340 } else { 400 };
    let limit = u32_at(p, 120).min(16);
    let active = u32_at(p, 20);
    zero(&mut p[48..56]);
    p[128] = 0;
    let mut required = mhz.div_ceil(per_slice);
    for count in [1, 2, 4, 8, 12, 16] {
        if required > limit {
            return;
        }
        if count < required {
            continue;
        }
        let width = active.wrapping_add(count - 1) / count;
        if width <= 2720 {
            put_u32(p, 48, count);
            put_u32(p, 52, width);
            p[128] = u8::from(width <= u32_at(p, 124));
            return;
        }
        required = count + 1;
    }
}

struct Timing {
    rate: Scalar,
    active_time: Scalar,
    blank_time: Scalar,
    needed: Scalar,
}

struct Line {
    lanes: Scalar,
    pixel_hz: Scalar,
    total: Scalar,
    active: Scalar,
    blank: Scalar,
    period: Scalar,
    lane_hz: Scalar,
    overhead: Scalar,
    capacity: u32,
    packets: i32,
    audio_min: i32,
}

// _nv017064rm. Scale the audio packet rate by packet type and channel
// count. Compressed video budgets a minimum rate even for NO_AUDIO.
fn audio_budget(input: &[u8], period: Scalar, compressed: bool) -> (i32, i32) {
    let kind = u32_at(input, 28);
    let channels = u32_at(input, 32) as i32;
    let scale = match kind {
        0 | 1 if channels != 2 => units(1),
        3..=5 => units(1),
        6 | 7 => units(if channels <= 10 {
            2
        } else if channels <= 22 {
            3
        } else {
            4
        }),
        8 => units(0),
        _ => units(25) / units(100),
    };
    let mut rate = units(u32_at(input, 36).wrapping_mul(1000)) * scale;
    if compressed && rate <= units(192000) {
        rate = units(192000);
    }
    if kind != 8 {
        rate = rate + units(3000);
    }
    let packets = ((rate + rate * units(1000) / units(1_000_000)) * period).ceil();
    (packets, packets.wrapping_add(1).wrapping_mul(32))
}

impl Line {
    // Common line budget: _nv022137rm (coding overhead) and
    // _nv021468rm (line time, per-lane character rate and slots).
    #[inline(never)]
    fn new(input: &[u8], compressed: bool) -> Self {
        let lanes = units(u32_at(input, 0));
        let gbps = units(u32_at(input, 4));
        let pixel_hz = units(u32_at(input, 8)) * units(10000) * (units(1) + units(5) / units(1000));
        let total = units(u32_at(input, 12));
        let active = units(u32_at(input, 16));
        let blank = total - active;
        let block = units(2040) + lanes;
        let overhead = lanes / block
            + units(32) / block
            + (units(5) / units(2)) / block
            + units(3) / units(1000);
        let period = total / pixel_hz;
        let lane_hz = gbps * units(999700) * units(1000) / units(18);
        let capacity = (period * lane_hz * lanes).floor() as u32;
        let (packets, audio_min) = audio_budget(input, period, compressed);
        Self {
            lanes,
            pixel_hz,
            total,
            active,
            blank,
            period,
            lane_hz,
            overhead,
            capacity,
            packets,
            audio_min,
        }
    }

    fn timing(&self, active: u32, blank: u32) -> Timing {
        Timing {
            rate: self.pixel_hz / self.total * units(active.wrapping_add(blank)),
            active_time: self.period * self.active / self.total,
            blank_time: self.period * self.blank / self.total,
            needed: self.payload_time(units(active) * units(3) / units(2)),
        }
    }

    fn payload_time(&self, count: Scalar) -> Scalar {
        count / self.lanes / self.lane_hz / (units(1) - self.overhead)
    }

    fn remaining(&self, active: u32, blank: u32) -> Scalar {
        let coded = active.wrapping_mul(3).wrapping_add(1) / 2;
        units(1) - (units(coded.wrapping_add(blank)) / units(self.capacity) + self.overhead)
    }

    // _nv018692rm. 422 always has the 8-bpc RGB character rate.
    // 420 halves the deep-color rate. Blank and active data are
    // independently rounded, then checked for disparity and metering.
    #[inline(never)]
    fn uncompressed(&self, input: &[u8], out: &mut [u8]) {
        let packing = u32_at(input, 24);
        let depth = if packing == 2 {
            units(1)
        } else {
            units(u32_at(input, 20)) / units(8)
        };
        let divisor = units(if packing == 3 { 2 } else { 1 });
        let blank_slots = self.blank * depth / divisor;
        let reserved = self.packets.wrapping_mul(32).wrapping_add(7);
        let free = blank_slots - units(reserved as u32);
        let free = if free < units(0) { units(0) } else { free };
        let reclaim = (units(7) * free / units(8) - units(4)).floor() as u32;

        let bits = units(24) * depth / divisor;
        let active = (bits * self.active / units(8) / units(3)).ceil() as u32;
        let blank = blank_slots.ceil() as u32;
        out[9] = u8::from(self.audio_min <= blank as i32);

        let Timing {
            rate,
            active_time,
            blank_time,
            needed,
        } = self.timing(active, blank);
        if !self.payload_time(units(blank)).le(&blank_time) {
            return;
        }
        let extra = if needed <= active_time {
            units(0)
        } else if active_time < needed {
            needed - active_time
        } else {
            return;
        };
        out[10] = 1;
        let borrow = (extra * rate).ceil() as u32;
        if borrow > 400 {
            return;
        }
        out[11] = 1;
        if units(0) <= self.remaining(active, blank.wrapping_sub(reclaim)) {
            out[12] = 1;
            put_u32(out, 16, borrow);
        }
    }

    // _nv018691rm. Each DSC slice rounds up to whole bytes before
    // multiplication. Only the complete line is rounded to tri-bytes.
    #[inline(never)]
    fn compressed(&self, input: &[u8], out: &mut [u8]) {
        let bpp = units(u32_at(input, 40)) / units(16);
        let slices = u32_at(input, 44);
        let width = units(u32_at(input, 48));
        let bytes = slices.wrapping_mul((bpp * width / units(8)).ceil() as u32);
        // R580 compares directly with the supplied dscTotalChunkKBytes
        // word. The caller has already converted the EDID value.
        if bytes > u32_at(input, 52) {
            return;
        }
        let active = bytes.wrapping_add(2) / 3;
        let budget = (units(self.capacity) * (units(1) - self.overhead)).floor() as u32;
        let nominal = (units(active) * (self.blank / self.active))
            .ceil()
            .max(self.audio_min);
        let spare = units(budget) - units(active) * units(3) / units(2);
        let allowed = if units(nominal as u32) < spare {
            units(nominal as u32)
        } else {
            spare
        };
        let blank = (allowed / units(4)).floor().wrapping_mul(4) as u32;
        out[9] = u8::from(self.audio_min <= blank as i32);

        let Timing {
            rate,
            active_time,
            blank_time,
            needed,
        } = self.timing(active, blank);
        let nominal_time = units(active) / rate;
        let used = if needed < nominal_time {
            nominal_time
        } else {
            needed
        };
        let left = self.period - used;
        let shift = if used == active_time && left == blank_time {
            units(0)
        } else if active_time < used {
            used - active_time
        } else {
            left - blank_time
        };
        if !(shift * rate).le(&units(400)) {
            return;
        }
        out[11] = 1;
        if self.remaining(active, blank) < units(0) {
            return;
        }
        out[8] = 1;
        out[10] = 1;
        out[12] = 1;
        put_u32(out, 20, bytes);
        put_u32(out, 24, active);
        put_u32(out, 28, blank);
        put_u32(
            out,
            32,
            (units(1000) * (left / (used + left))).ceil() as u32,
        );
    }
}

// R580 _nv034619rm, _nv029346rm and _nv029345rm. Group VICs with
// identical responses to the three public pre-calculation queries.
// Columns are RGB/444 and 420 at 8, 10 and other bpc, then compressed
// (rate, bpp x 16) for RGB/444, 422 and 420. Rate 7 means unspecified.
struct Preset([u8; 3], [u8; 3], [(u8, u8); 3]);

fn frl_preset(vic: u32) -> Option<&'static Preset> {
    Some(match vic {
        63 | 64 | 77 | 78 | 93..=95 | 98..=100 | 103..=105 => {
            &Preset([1, 2, 2], [0, 0, 0], [(7, 0), (7, 0), (7, 0)])
        }
        96 | 97 | 101 | 102 | 106 | 107 | 114..=116 => {
            &Preset([2, 3, 3], [1, 2, 2], [(1, 192), (1, 192), (1, 192)])
        }
        117 | 119 => &Preset([4, 5, 6], [2, 3, 3], [(2, 192), (1, 137), (1, 137)]),
        118 | 120 => &Preset([4, 5, 6], [2, 3, 3], [(2, 192), (1, 113), (1, 113)]),
        121..=123 => &Preset([2, 2, 2], [0, 0, 0], [(7, 0), (7, 0), (7, 0)]),
        124 | 125 => &Preset([3, 4, 4], [2, 2, 2], [(1, 192), (1, 192), (1, 192)]),
        126 => &Preset([3, 4, 4], [2, 2, 2], [(1, 173), (1, 173), (1, 173)]),
        127 => &Preset([5, 0, 0], [3, 4, 4], [(2, 192), (2, 192), (2, 192)]),
        193 => &Preset([5, 0, 0], [3, 4, 4], [(2, 175), (2, 175), (2, 175)]),
        194 | 195 | 202 | 203 => &Preset([4, 5, 6], [2, 3, 3], [(2, 192), (1, 123), (1, 123)]),
        196 | 204 => &Preset([4, 5, 6], [2, 3, 3], [(2, 192), (1, 118), (1, 118)]),
        197 | 198 | 205 | 206 => &Preset([0, 0, 0], [4, 5, 6], [(3, 157), (2, 123), (2, 123)]),
        199 | 207 => &Preset([0, 0, 0], [4, 5, 6], [(3, 159), (2, 119), (2, 119)]),
        200 | 208 => &Preset([0, 0, 0], [0, 0, 0], [(5, 134), (5, 134), (4, 112)]),
        201 | 209 => &Preset([0, 0, 0], [0, 0, 0], [(5, 130), (5, 130), (4, 103)]),
        210 => &Preset([5, 0, 0], [3, 4, 4], [(2, 182), (2, 182), (1, 98)]),
        211 => &Preset([5, 0, 0], [3, 4, 4], [(2, 181), (2, 181), (1, 98)]),
        212 => &Preset([5, 0, 0], [3, 4, 4], [(2, 177), (2, 177), (2, 177)]),
        213 => &Preset([0, 0, 0], [5, 0, 0], [(4, 163), (3, 126), (2, 98)]),
        214 => &Preset([0, 0, 0], [5, 0, 0], [(4, 162), (3, 125), (3, 125)]),
        215 => &Preset([0, 0, 0], [5, 0, 0], [(4, 157), (3, 117), (3, 117)]),
        216 => &Preset([0, 0, 0], [0, 0, 0], [(0, 0), (6, 125), (5, 107)]),
        217 => &Preset([0, 0, 0], [0, 0, 0], [(0, 0), (6, 117), (5, 97)]),
        218 => &Preset([4, 5, 6], [2, 3, 3], [(2, 192), (2, 192), (1, 129)]),
        219 => &Preset([4, 5, 6], [2, 3, 3], [(2, 192), (2, 192), (1, 106)]),
        _ => return None,
    })
}

fn query_preset(p: &mut [u8]) {
    let entry = frl_preset(u32_at(p, 96));
    if p[0] == 3 {
        p[116] = u8::from(entry.is_some());
        return;
    }
    // A lookup for an unknown VIC must preserve both output words.
    let Some(preset) = entry else {
        return;
    };
    let packing = u32_at(p, 100);
    let rate = if p[0] == 4 {
        let depth = match u32_at(p, 104) {
            8 => 0,
            10 => 1,
            _ => 2,
        };
        match packing {
            2 => preset.0[0],
            3 => preset.1[depth],
            _ => preset.0[depth],
        }
    } else {
        let kind = match packing {
            2 => 1,
            3 => 2,
            _ => 0,
        };
        let (rate, bpp) = preset.2[kind];
        put_u32(p, 112, u32::from(bpp));
        rate
    };
    put_u32(p, 108, u32::from(rate));
}
