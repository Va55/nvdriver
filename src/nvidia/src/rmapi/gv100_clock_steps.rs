//! Clock steps of GV100, Tesla P100, and Tesla P40/P4 for control `0x2080901a` (580.178.04
//! `_nv057526rm`, 2052 bytes).
//! `libnvidia-ml` makes the list of `nvidia-smi -q -d SUPPORTED_CLOCKS` from it and cuts it to
//! the range of P0.
//!
//! Byte 0 is the position of the clock domain in `0x20809019`. The reply has the number of steps
//! at 2 (u16) and the steps from 4 (u32, MHz, ascending).
use super::nvml_ctrl::{TeslaDomainSteps, VbiosP0Clocks, VbiosTeslaClocks};
use super::status;
use crate::gpu::gv100_p0_boost::ndiv_to_1x_mhz;
use crate::le::idx::{put_u16, put_u32};
use nv_rs_abi::NvStatus;

const BYTES: usize = 2052;
/// GPC maximum of the VBIOS clock programs (stock divergence SD-158).
const GPC_MAX_MHZ: u16 = 1912;
/// The first step that `_nv020628rm` gives.
const FIRST_NDIV: u16 = 2;

/// Answers for the board whose VBIOS clocks are `clocks`. An error leaves `params` as it is.
pub(super) fn reply(clocks: Option<VbiosP0Clocks>, params: &mut [u8]) -> NvStatus {
    if params.len() < BYTES {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(clocks) = clocks else {
        return status::NOT_SUPPORTED;
    };
    match params[0] {
        0 => put_steps(params, grid(100)), // GPC
        1 => put_steps(params, grid(95)),  // XBAR
        2 if clocks.p0_mclk_khz >= 1000 => put_steps(params, [clocks.p0_mclk_khz / 1000]),
        3 => put_steps(params, grid(93)), // SYS
        4 => put_steps(params, [540]),
        5 => put_steps(params, grid(90)), // NVD
        7 => put_steps(params, [810, 1080, 1325]),
        // No memory clock was read, or a domain without steps (`_nv012518rm`). Only a Titan V has
        // steps at 8, which are not answered (stock divergence SD-158).
        2 | 6 | 8 | 9 => status::NOT_SUPPORTED,
        _ => status::INVALID_ARGUMENT,
    }
}

/// The last GPC2CLK step that stock 580.178.04 gave on two Tesla P100 PCIe 16 GB (10de:15f8).
const P100_GPC2_MAX_MHZ: u32 = 3822;

/// Answers for the Tesla P100 PCIe 16 GB as stock did: GPC2CLK, twice the GPC clock, in steps of
/// 405/16 MHz that are cut to whole MHz. Nobody recorded the other domains, so they get
/// `NOT_SUPPORTED` (stock divergence SD-158). An error leaves `params` as it is.
pub(super) fn reply_p100(params: &mut [u8]) -> NvStatus {
    if params.len() < BYTES {
        return status::INVALID_PARAM_STRUCT;
    }
    if params[0] != 0 {
        return status::NOT_SUPPORTED;
    }
    put_steps(params, nafll_2x_steps(P100_GPC2_MAX_MHZ))
}

/// Answers for Tesla P40/P4 from VBIOS Clock Programming Table 1.0 (`_nv057526rm` ->
/// `_nv012515rm` -> `_nv020730rm`). Fixed domains return `NOT_SUPPORTED`; out-of-range
/// indices return `INVALID_ARGUMENT`. An error leaves `params` as it is.
#[inline(never)]
pub(super) fn reply_tesla(clocks: &VbiosTeslaClocks, params: &mut [u8]) -> NvStatus {
    if params.len() < BYTES {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(steps) = clocks.clock_steps.get(usize::from(params[0])) else {
        return status::INVALID_ARGUMENT;
    };
    match steps.kind {
        TeslaDomainSteps::KIND_NAFLL_2X => {
            put_steps(params, nafll_2x_steps(u32::from(steps.value(0))))
        }
        TeslaDomainSteps::KIND_DISCRETE => put_steps(
            params,
            (0..usize::from(steps.len)).map(|i| u32::from(steps.value(i))),
        ),
        _ => status::NOT_SUPPORTED,
    }
}

/// 2x NAFLL clock steps (`_nv014138rm`): `ndiv * 405 / 16` for `ndiv >= 2` up to `max_mhz`.
fn nafll_2x_steps(max_mhz: u32) -> impl Iterator<Item = u32> {
    (u32::from(FIRST_NDIV)..)
        .map(|ndiv| ndiv * 405 / 16)
        .take_while(move |&mhz| mhz <= max_mhz)
}

/// The steps of a domain that runs at up to `percent` of the GPC clock (`_nv012735rm`).
fn grid(percent: u16) -> impl Iterator<Item = u32> {
    let max = u32::from(GPC_MAX_MHZ) * u32::from(percent) / 100;
    (FIRST_NDIV..)
        .map(|ndiv| u32::from(ndiv_to_1x_mhz(ndiv)))
        .take_while(move |&mhz| mhz <= max)
}

fn put_steps(params: &mut [u8], steps: impl IntoIterator<Item = u32>) -> NvStatus {
    let mut count = 0;
    for (at, mhz) in (4..BYTES).step_by(4).zip(steps) {
        put_u32(params, at, mhz);
        count += 1;
    }
    put_u16(params, 2, count);
    status::OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::le::idx::{u16 as get_u16, u32 as get_u32};

    fn sample_p0(mclk_khz: u32) -> VbiosP0Clocks {
        VbiosP0Clocks {
            base_gpc_khz: 1_245_000,
            boost_gpc_khz: 1_380_000,
            cuda_max_gpc_khz: 1_530_000,
            p0_gpc_max_khz: 1_530_000,
            p0_mclk_khz: mclk_khz,
        }
    }

    #[test]
    fn reply_covers_all_gv100_domains_and_preserves_buffer_on_error() {
        let mut short = [0x5au8; BYTES - 1];
        assert_eq!(
            reply(Some(sample_p0(877_000)), &mut short),
            status::INVALID_PARAM_STRUCT
        );
        assert!(short.iter().all(|&b| b == 0x5a));

        let mut buf = [0x5au8; BYTES];
        buf[0] = 0;
        let before = buf;
        assert_eq!(reply(None, &mut buf), status::NOT_SUPPORTED);
        assert_eq!(buf, before);

        // Grid domains 0 (100%), 1 (95%), 3 (93%), 5 (90%).
        for (domain, pct) in [(0u8, 100u16), (1, 95), (3, 93), (5, 90)] {
            let mut params = [0u8; BYTES];
            params[0] = domain;
            assert_eq!(reply(Some(sample_p0(877_000)), &mut params), status::OK);
            let count = usize::from(get_u16(&params, 2));
            assert!(count > 10);
            let max_mhz = u32::from(GPC_MAX_MHZ) * u32::from(pct) / 100;
            let first = get_u32(&params, 4);
            let last = get_u32(&params, 4 + (count - 1) * 4);
            assert_eq!(first, u32::from(ndiv_to_1x_mhz(FIRST_NDIV)));
            assert!(last <= max_mhz);
            assert!(u32::from(ndiv_to_1x_mhz(FIRST_NDIV + count as u16)) > max_mhz);
            for i in 1..count {
                assert!(get_u32(&params, 4 + (i - 1) * 4) < get_u32(&params, 4 + i * 4));
            }
        }

        // Domain 2: MCLK >= 1000 kHz succeeds; < 1000 kHz returns NOT_SUPPORTED untouched.
        let mut params = [0u8; BYTES];
        params[0] = 2;
        assert_eq!(reply(Some(sample_p0(877_500)), &mut params), status::OK);
        assert_eq!(get_u16(&params, 2), 1);
        assert_eq!(get_u32(&params, 4), 877);

        let mut untouched = [0x33u8; BYTES];
        untouched[0] = 2;
        let before = untouched;
        assert_eq!(
            reply(Some(sample_p0(999)), &mut untouched),
            status::NOT_SUPPORTED
        );
        assert_eq!(untouched, before);

        // Fixed domains 4 and 7.
        let mut params = [0u8; BYTES];
        params[0] = 4;
        assert_eq!(reply(Some(sample_p0(877_000)), &mut params), status::OK);
        assert_eq!(get_u16(&params, 2), 1);
        assert_eq!(get_u32(&params, 4), 540);

        params[0] = 7;
        assert_eq!(reply(Some(sample_p0(877_000)), &mut params), status::OK);
        assert_eq!(get_u16(&params, 2), 3);
        assert_eq!(
            [
                get_u32(&params, 4),
                get_u32(&params, 8),
                get_u32(&params, 12)
            ],
            [810, 1080, 1325]
        );

        // Unsupported domains 6, 8, 9 and out-of-range domains 10, 255 leave params untouched.
        for (domain, expected) in [
            (6u8, status::NOT_SUPPORTED),
            (8, status::NOT_SUPPORTED),
            (9, status::NOT_SUPPORTED),
            (10, status::INVALID_ARGUMENT),
            (255, status::INVALID_ARGUMENT),
        ] {
            let mut p = [0x77u8; BYTES];
            p[0] = domain;
            let before = p;
            assert_eq!(reply(Some(sample_p0(877_000)), &mut p), expected);
            assert_eq!(p, before);
        }
    }

    #[test]
    fn reply_p100_emits_nafll_2x_grid_for_domain_zero_and_rejects_others() {
        let mut short = [0x22u8; BYTES - 1];
        assert_eq!(reply_p100(&mut short), status::INVALID_PARAM_STRUCT);
        assert!(short.iter().all(|&b| b == 0x22));

        for domain in [1u8, 2, 9, 255] {
            let mut p = [0x44u8; BYTES];
            p[0] = domain;
            let before = p;
            assert_eq!(reply_p100(&mut p), status::NOT_SUPPORTED);
            assert_eq!(p, before);
        }

        let mut params = [0u8; BYTES];
        params[0] = 0;
        assert_eq!(reply_p100(&mut params), status::OK);
        let count = usize::from(get_u16(&params, 2));
        // ndiv = 2..=151 => 150 steps; 151 * 405 / 16 == 3822, 152 * 405 / 16 == 3847 > 3822.
        assert_eq!(count, 150);
        assert_eq!(get_u32(&params, 4), 50);
        assert_eq!(get_u32(&params, 4 + (count - 1) * 4), P100_GPC2_MAX_MHZ);
    }

    #[test]
    fn reply_tesla_handles_nafll_2x_discrete_cap_and_error_domains() {
        let mut clocks = VbiosTeslaClocks::EMPTY;
        // Domain 0: NAFLL 2x capped at 200 MHz -> ndiv 2..=7 -> [50, 75, 101, 126, 151, 177].
        clocks.clock_steps[0].kind = TeslaDomainSteps::KIND_NAFLL_2X;
        put_u16(&mut clocks.clock_steps[0].values_le, 0, 200);
        // Domain 1: Discrete steps [405, 810, 1531].
        clocks.clock_steps[1].kind = TeslaDomainSteps::KIND_DISCRETE;
        clocks.clock_steps[1].len = 3;
        put_u16(&mut clocks.clock_steps[1].values_le, 0, 405);
        put_u16(&mut clocks.clock_steps[1].values_le, 2, 810);
        put_u16(&mut clocks.clock_steps[1].values_le, 4, 1531);
        // Domain 2: Huge NAFLL 2x max tests put_steps truncation at 512 entries without overflow.
        clocks.clock_steps[2].kind = TeslaDomainSteps::KIND_NAFLL_2X;
        put_u16(&mut clocks.clock_steps[2].values_le, 0, u16::MAX);
        // Domain 3: Unknown kind -> NOT_SUPPORTED.
        clocks.clock_steps[3].kind = 99;

        let mut short = [0x11u8; BYTES - 1];
        assert_eq!(
            reply_tesla(&clocks, &mut short),
            status::INVALID_PARAM_STRUCT
        );
        assert!(short.iter().all(|&b| b == 0x11));

        let mut params = [0u8; BYTES];
        params[0] = 0;
        assert_eq!(reply_tesla(&clocks, &mut params), status::OK);
        assert_eq!(get_u16(&params, 2), 6);
        let expected_nafll = [50u32, 75, 101, 126, 151, 177];
        for (i, &want) in expected_nafll.iter().enumerate() {
            assert_eq!(get_u32(&params, 4 + i * 4), want);
        }

        params[0] = 1;
        assert_eq!(reply_tesla(&clocks, &mut params), status::OK);
        assert_eq!(get_u16(&params, 2), 3);
        assert_eq!(
            [
                get_u32(&params, 4),
                get_u32(&params, 8),
                get_u32(&params, 12)
            ],
            [405, 810, 1531]
        );

        params[0] = 2;
        assert_eq!(reply_tesla(&clocks, &mut params), status::OK);
        assert_eq!(get_u16(&params, 2), ((BYTES - 4) / 4) as u16);

        for (domain, expected) in [
            (3u8, status::NOT_SUPPORTED),
            (4, status::NOT_SUPPORTED),
            (9, status::INVALID_ARGUMENT),
            (255, status::INVALID_ARGUMENT),
        ] {
            let mut p = [0x66u8; BYTES];
            p[0] = domain;
            let before = p;
            assert_eq!(reply_tesla(&clocks, &mut p), expected);
            assert_eq!(p, before);
        }
    }
}
