//! Replay selected power-control bytes from stock 580.178.04 PCIe GV100 captures.
//! The reply windows and archive hashes are recorded beside the offline fixture.

extern crate std;

use crate::gpu::hwmon_12vhpwr::{
    decode_pwr_monitor_rail_status, parse_pwr_monitor_rail_channels, PIN_SOURCE_PMGR_RAIL,
};
use crate::gpu::hwmon_telemetry as ht;

use crate::le::idx::put_u32;
use crate::rmapi::nvml_ctrl;
use std::{vec, vec::Vec};

fn stock_pcie_monitor_info(quadro: bool) -> Vec<u8> {
    let mut info = vec![0; ht::LEN_PMGR_PWR_MONITOR_GET_INFO];
    let mask = if quadro { 0x87ff } else { 0x83ff };
    put_u32(&mut info, 8, mask);
    for (channel, descriptor) in [
        (0, [0x01, 0xf5]),
        (1, [0x01, 0xf6]),
        (2, [0x03, 0xf7]),
        (3, [0x03, 0xff]),
        (4, [0x03, 0xfc]),
        (5, [0x03, 0xfa]),
        (6, [0x01, 0xfb]),
        (7, [0x01, 0xf1]),
        (8, [0x03, 0xff]),
        (9, [0x03, 0xfa]),
        (10, if quadro { [0x03, 0xfb] } else { [0, 0] }),
        (15, [0x03, 0xfc]),
    ] {
        let offset = 0x1c + 316 * channel;
        info[offset..offset + 2].copy_from_slice(&descriptor);
    }
    info
}

fn put_monitor_tuple(reply: &mut [u8], channel: usize, tuple: [u32; 3]) {
    for (index, word) in tuple.into_iter().enumerate() {
        put_u32(reply, 0x10 + 0x204 * channel + 4 * index, word);
    }
}

#[test]
fn stock_power_monitor_replays_distinct_discovery_and_status_masks() {
    // Byte excerpts from the capture. The rest of each reconstructed buffer is unused.
    let mut info = stock_pcie_monitor_info(false);
    assert_eq!(ht::parse_pwr_monitor_info(&info), Some(0x83ff));
    let rails = parse_pwr_monitor_rail_channels(&info);
    // This selector admits HBM and the duplicate rail codes on distinct VRM channels.
    // The selected status rows below are the ones eligible for this publication.
    assert_eq!(rails.channels, [2, 3, 4, 5, 8, 9]);

    let mut status = vec![0; ht::LEN_PMGR_PWR_MONITOR_GET_STATUS];
    status[..12].copy_from_slice(&[0xff, 0, 0, 0, 0x39, 0, 0, 0, 0xff, 0x91, 0, 0]);
    // Exact little-endian words from the selected instantaneous PMGR tuples.
    for (channel, tuple) in [
        (0, [37_375, 3_072, 12_166_000]),
        (3, [11_727, 960, 12_216_000]),
        (4, [7_578, 624, 12_144_000]),
        (5, [18_070, 1_488, 12_144_000]),
    ] {
        put_monitor_tuple(&mut status, channel, tuple);
    }
    let mut power = ht::HwmonSample::default();
    assert!(ht::mirror_control_reply_with_rails(
        ht::CMD_PMGR_PWR_MONITOR_GET_STATUS,
        &status,
        ht::ThermalChannelMap::default(),
        None,
        Some(&rails),
        &mut power,
    ));
    assert_eq!(power.valid_mask, ht::VALID_POWER | ht::VALID_PIN_TELEMETRY);
    assert_eq!(power.power_uw, 37_375_000);
    assert_eq!(power.pin_source, PIN_SOURCE_PMGR_RAIL);
    assert_eq!(power.pin_valid_mask, 0b1110);
    assert_eq!(power.curr_pin_ma[1..4], [960, 624, 1_488]);
    assert_eq!(power.in_pin_mv[1..4], [12_216, 12_144, 12_144]);

    // A rediscovery with a different rail descriptor for channel 4 leaves that slot unconfirmed.
    info[0x1c + 316 * 4 + 1] = 0xfa;
    let (_, rediscovered) = rails.rediscovered(&info).unwrap();
    assert_eq!(rediscovered.channels, rails.channels);
    assert_eq!(
        decode_pwr_monitor_rail_status(&status, &rediscovered).valid_mask,
        0b1010
    );

    // A different reply mask with the same saved words cannot refresh either auxiliary shunt.
    put_u32(&mut status, 0x04, 1 << 3);
    assert_eq!(ht::decode_pwr_monitor_status(&status), Some(37_375_000));
    let filtered = decode_pwr_monitor_rail_status(&status, &rails);
    assert_eq!(filtered.valid_mask, 0b0010);
    assert_eq!(filtered.curr_ma[2..4], [0, 0]);
    put_u32(&mut status, 0x04, 0);
    assert_eq!(ht::decode_pwr_monitor_status(&status), Some(37_375_000));
    assert_eq!(
        decode_pwr_monitor_rail_status(&status, &rails).valid_mask,
        0
    );
}

#[test]
fn stock_pcie_monitor_excludes_a_selected_external_subtotal_from_the_shunt_map() {
    // Sample 15 on each stock 580.178.04 VFIO board, during the CUDA step.
    for (quadro, tuples) in [
        (
            true,
            [
                [103_884, 8_512, 12_204_000],
                [80_083, 6_562, 12_204_000],
                [5_117, 420, 12_184_000],
                [33_694, 2_760, 12_208_000],
                [23_635, 1_936, 12_208_000],
                [46_555, 3_816, 12_200_000],
                [70_190, 5_752, 12_203_000],
            ],
        ),
        (
            false,
            [
                [83_976, 6_912, 12_149_000],
                [72_186, 5_952, 12_128_000],
                [4_800, 396, 12_120_000],
                [20_523, 1_680, 12_216_000],
                [21_345, 1_760, 12_128_000],
                [42_108, 3_472, 12_128_000],
                [63_453, 5_232, 12_128_000],
            ],
        ),
    ] {
        let info = stock_pcie_monitor_info(quadro);
        let rails = parse_pwr_monitor_rail_channels(&info);
        let mut status = vec![0; ht::LEN_PMGR_PWR_MONITOR_GET_STATUS];
        put_u32(&mut status, 4, 0x7f);
        put_u32(&mut status, 8, tuples[0][0]);
        for (channel, tuple) in tuples.into_iter().enumerate() {
            put_monitor_tuple(&mut status, channel, tuple);
        }
        assert_eq!(
            ht::decode_pwr_monitor_status(&status),
            Some(u64::from(tuples[0][0]) * 1000)
        );
        let snapshot = decode_pwr_monitor_rail_status(&status, &rails);
        assert_eq!(snapshot.valid_mask, 0b1111);
        let shunts: [[u32; 3]; 4] = tuples[2..6].try_into().unwrap();
        assert_eq!(snapshot.curr_ma[..4], shunts.map(|tuple| tuple[1]));
        assert_eq!(snapshot.volt_mv[..4], shunts.map(|tuple| tuple[2] / 1000));
    }
}

#[test]
fn policy_request_and_arbitrated_output_have_separate_sources() {
    // Synthetic wire replies exercise a request distinct from the arbitration output.
    let mut policy_info = [0xff; 0x48];
    policy_info[0x2a] = 2;
    let selected = ht::parse_pwr_policy_info(&policy_info).unwrap();
    assert_eq!(selected, 8);

    let mut request = [0; 12];
    request[0] = selected;
    put_u32(&mut request, 4, 225_000);
    let (mut operator_request, mut configured_limit) = (0, 0);
    assert_eq!(
        nvml_ctrl::pmgr_pwr_policy_limit_arb_input_set_for_limits_with_request(
            nvml_ctrl::PwrLimits {
                min_mw: 100_000,
                default_mw: 250_000,
                max_mw: 250_000,
            },
            &mut configured_limit,
            &mut operator_request,
            &mut request,
        )
        .0,
        0
    );
    assert_eq!(operator_request, 225_000);
    assert_eq!(configured_limit, 225_000);

    let mut output = [0; ht::LEN_PMGR_PWR_POLICY_LIMIT_GET];
    assert!(ht::encode_pwr_policy_limit_req(&mut output, selected));
    assert_eq!(ht::decode_pwr_policy_limit(&output), None);
    put_u32(&mut output, 4, 190_000);

    let mut cap = ht::HwmonSample::default();
    assert!(ht::mirror_control_reply_with_rails(
        ht::CMD_PMGR_PWR_POLICY_LIMIT_GET,
        &output,
        ht::ThermalChannelMap::default(),
        None,
        None,
        &mut cap,
    ));
    assert_eq!(cap.valid_mask, ht::VALID_POWER_CAP);
    assert_eq!(cap.power_cap_uw, 190_000_000);
}
