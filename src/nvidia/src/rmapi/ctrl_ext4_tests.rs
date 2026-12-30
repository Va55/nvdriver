extern crate std;

use super::*;
use crate::le::idx::{put_u32, u32 as get_u32};
use std::vec;

#[test]
fn vgpu_hshub_smc_and_ecc_handlers() {
    // CMD_VGPU_4003
    assert_eq!(
        dispatch(CMD_VGPU_4003, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::OK),
        (0x80, status::OK),
        (0x81, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 8];
        put_u32(&mut b, 4, v);
        assert_eq!(dispatch(CMD_VGPU_4003, &mut b), Some(want));
    }

    // CMD_HSHUB41_4101
    assert_eq!(
        dispatch(CMD_HSHUB41_4101, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xaa; 8];
    assert_eq!(dispatch(CMD_HSHUB41_4101, &mut b8), Some(status::OK));
    assert_eq!(get_u32(&b8, 0), 1);
    assert_eq!(get_u32(&b8, 4), 0);

    // CMD_SMC_4201
    assert_eq!(
        dispatch(CMD_SMC_4201, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::OK),
        (1, status::OK),
        (2, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_SMC_4201, &mut b), Some(want));
    }

    // CMD_ECC_B4_B401
    assert_eq!(
        dispatch(CMD_ECC_B4_B401, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(
        dispatch(CMD_ECC_B4_B401, &mut b4),
        Some(status::NOT_SUPPORTED)
    );
    put_u32(&mut b4, 0, u32::MAX);
    assert_eq!(
        dispatch(CMD_ECC_B4_B401, &mut b4),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_ECC_B4_B407
    assert_eq!(
        dispatch(CMD_ECC_B4_B407, &mut [0u8; 31]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b32 = [0xdd; 32];
    put_u32(&mut b32, 0, 0);
    assert_eq!(dispatch(CMD_ECC_B4_B407, &mut b32), Some(status::OK));
    assert_eq!(get_u32(&b32, 20), 0xdddd_dddd);
    assert_eq!(get_u32(&b32, 24), 0xdddd_dddd);

    put_u32(&mut b32, 0, 1);
    assert_eq!(dispatch(CMD_ECC_B4_B407, &mut b32), Some(status::OK));
    assert_eq!(get_u32(&b32, 20), 1);
    assert_eq!(get_u32(&b32, 24), 1);
    assert_eq!(&b32[28..32], &[0xdd; 4]);

    put_u32(&mut b32, 0, 2);
    assert_eq!(
        dispatch(CMD_ECC_B4_B407, &mut b32),
        Some(status::INVALID_ARGUMENT)
    );
}

#[test]
fn therm_and_clk_handlers() {
    // CMD_THERM_C5_C52D (CMD_THERM_852B moved to rmapi/therm in #4926)
    assert_eq!(
        dispatch(CMD_THERM_C5_C52D, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b = [0u8; 4];
    assert_eq!(
        dispatch(CMD_THERM_C5_C52D, &mut b),
        Some(status::INVALID_STATE)
    );
    put_u32(&mut b, 0, 1);
    assert_eq!(
        dispatch(CMD_THERM_C5_C52D, &mut b),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_THERM_8545 (dispatched through therm_8545_ms)
    assert_eq!(
        dispatch(CMD_THERM_8545, &mut [0u8; 11]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b12 = [0xaa; 12];
    put_u32(&mut b12, 0, 0);
    assert_eq!(dispatch(CMD_THERM_8545, &mut b12), Some(status::OK));
    assert_eq!(get_u32(&b12, 4), 0x100);
    assert_eq!(get_u32(&b12, 8), 0x100);
    let mut b12 = [0xaa; 12];
    put_u32(&mut b12, 0, 1);
    assert_eq!(dispatch(CMD_THERM_8545, &mut b12), Some(status::OK));
    assert_eq!(get_u32(&b12, 4), 0x100);
    assert_eq!(get_u32(&b12, 8), 0x100);
    let mut b12 = [0xaa; 12];
    put_u32(&mut b12, 0, u32::MAX);
    assert_eq!(dispatch(CMD_THERM_8545, &mut b12), Some(status::OK));
    assert_eq!(get_u32(&b12, 4), 1);
    assert_eq!(get_u32(&b12, 8), 1);

    // CMD_CLK_9005, CMD_CLK_9006, CMD_CLK_9018
    for cmd in [CMD_CLK_9005, CMD_CLK_9006, CMD_CLK_9018] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut b = [0u8; 4];
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_ARGUMENT));
        put_u32(&mut b, 0, 1);
        assert_eq!(dispatch(cmd, &mut b), Some(status::NOT_SUPPORTED));
        put_u32(&mut b, 0, 2);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_ARGUMENT));
    }

    // CMD_CLK_9042
    assert_eq!(
        dispatch(CMD_CLK_9042, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_ARGUMENT),
        (1, status::OK),
        (2, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_CLK_9042, &mut b), Some(want));
    }

    // CMD_CLK_9062
    assert_eq!(
        dispatch(CMD_CLK_9062, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_PARAM_STRUCT),
        (1, status::NOT_SUPPORTED),
        (2, status::INVALID_PARAM_STRUCT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_CLK_9062, &mut b), Some(want));
    }

    // CMD_CLK_9063
    assert_eq!(
        dispatch(CMD_CLK_9063, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_PARAM_STRUCT),
        (1, status::NOT_SUPPORTED),
        (0x20, status::NOT_SUPPORTED),
        (0x21, status::INVALID_PARAM_STRUCT),
    ] {
        let mut b = [0u8; 8];
        put_u32(&mut b, 4, v);
        assert_eq!(dispatch(CMD_CLK_9063, &mut b), Some(want));
    }
}

#[test]
fn perf_handlers() {
    // CMD_PERF_A027 (delegates to ctrl_ext2::perf_check_counts_a09f)
    assert_eq!(
        dispatch(CMD_PERF_A027, &mut vec![0u8; 0x20f]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b210 = vec![0u8; 0x210];
    put_u32(&mut b210, 8, 0x20);
    put_u32(&mut b210, 0x20c, 0x20);
    assert_eq!(
        dispatch(CMD_PERF_A027, &mut b210),
        Some(status::NOT_SUPPORTED)
    );
    put_u32(&mut b210, 8, 0x21);
    assert_eq!(
        dispatch(CMD_PERF_A027, &mut b210),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b210, 8, 0);
    put_u32(&mut b210, 0x20c, 0x21);
    assert_eq!(
        dispatch(CMD_PERF_A027, &mut b210),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_PERF_A06B
    assert_eq!(
        dispatch(CMD_PERF_A06B, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (c4, c8, c12, want) in [
        (16u32, 32u32, 32u32, status::OK),
        (17, 0, 0, status::INVALID_ARGUMENT),
        (0, 33, 0, status::INVALID_ARGUMENT),
        (0, 0, 33, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0xffu8; 16];
        put_u32(&mut b, 4, c4);
        put_u32(&mut b, 8, c8);
        put_u32(&mut b, 12, c12);
        assert_eq!(dispatch(CMD_PERF_A06B, &mut b), Some(want));
        if want == status::OK {
            assert_eq!(get_u32(&b, 0), 0);
        } else {
            assert_eq!(get_u32(&b, 0), u32::MAX);
        }
    }

    // CMD_PERF_A070 and CMD_PERF_A071
    for cmd in [CMD_PERF_A070, CMD_PERF_A071] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut b = [0u8; 4];
        assert_eq!(dispatch(cmd, &mut b), Some(status::OK));
        put_u32(&mut b, 0, 1);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_ARGUMENT));
    }

    // CMD_PERF_A072
    assert_eq!(
        dispatch(CMD_PERF_A072, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want, expect_w4) in [
        (0u32, status::INVALID_ARGUMENT, 0xaaaa_aaaa),
        (1, status::OK, 1),
        (2, status::OK, 1),
        (3, status::INVALID_ARGUMENT, 0xaaaa_aaaa),
    ] {
        let mut b = [0xaa; 8];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_PERF_A072, &mut b), Some(want));
        assert_eq!(get_u32(&b, 4), expect_w4);
    }

    // CMD_PERF_A077
    assert_eq!(
        dispatch(CMD_PERF_A077, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    assert_eq!(
        dispatch(CMD_PERF_A077, &mut [0u8; 1]),
        Some(status::INVALID_STATE)
    );
    assert_eq!(
        dispatch(CMD_PERF_A077, &mut [1u8; 1]),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_PERF_A0BE and CMD_PERF_A0BF
    for cmd in [CMD_PERF_A0BE, CMD_PERF_A0BF] {
        assert_eq!(
            dispatch(cmd, &mut vec![0u8; 0xff7]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut b = vec![0u8; 0xff8];
        assert_eq!(dispatch(cmd, &mut b), Some(status::OK));
        put_u32(&mut b, 0, 1);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_ARGUMENT));
        put_u32(&mut b, 0, 0);
        put_u32(&mut b, 0xff4, 1);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_ARGUMENT));
    }

    // CMD_PERF_E0_E06C
    assert_eq!(
        dispatch(CMD_PERF_E0_E06C, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (c4, c8, c12, want) in [
        (16u32, 32u32, 32u32, status::OK),
        (17, 0, 0, status::INVALID_ARGUMENT),
        (0, 33, 0, status::INVALID_ARGUMENT),
        (0, 0, 33, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 16];
        put_u32(&mut b, 4, c4);
        put_u32(&mut b, 8, c8);
        put_u32(&mut b, 12, c12);
        assert_eq!(dispatch(CMD_PERF_E0_E06C, &mut b), Some(want));
    }

    // CMD_PERF_E0_E0D6 (dispatched through perf_e0d6_ms)
    assert_eq!(
        dispatch(CMD_PERF_E0_E0D6, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (b0, b1, want) in [
        (0u8, 1u8, status::INVALID_STATE),
        (1, 9, status::INVALID_ARGUMENT),
        (1, 0, status::NOT_SUPPORTED),
        (1, 1, status::OK),
        (1, 8, status::OK),
    ] {
        let mut b = [b0, b1, 0, 0];
        assert_eq!(dispatch(CMD_PERF_E0_E0D6, &mut b), Some(want));
    }

    // Direct check of helper perf_e0d6
    assert_eq!(perf_e0d6(&mut [0u8; 67]), status::INVALID_PARAM_STRUCT);
    let mut b68 = vec![0u8; 68];
    assert_eq!(perf_e0d6(&mut b68), status::INVALID_STATE);
    b68[0] = 1;
    b68[1] = 9;
    assert_eq!(perf_e0d6(&mut b68), status::INVALID_ARGUMENT);
    b68[1] = 8;
    assert_eq!(perf_e0d6(&mut b68), status::OK);
    b68[4 + 7 * 8] = 1;
    assert_eq!(perf_e0d6(&mut b68), status::NOT_SUPPORTED);
}

#[test]
fn lpwr_and_pmgr_handlers() {
    // CMD_LPWR_A7_A703
    assert_eq!(
        dispatch(CMD_LPWR_A7_A703, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0xee; 16];
    assert_eq!(dispatch(CMD_LPWR_A7_A703, &mut b16), Some(status::OK));
    assert_eq!(get_u32(&b16, 0), 0xff);
    assert_eq!(get_u32(&b16, 4), 0xeeee_eeee);
    assert_eq!(get_u32(&b16, 8), 0);
    assert_eq!(get_u32(&b16, 12), 0x7b);

    // CMD_LPWR_A7_A707
    assert_eq!(
        dispatch(CMD_LPWR_A7_A707, &mut [0u8; 27]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b28 = [0xcc; 28];
    put_u32(&mut b28, 0, 0);
    assert_eq!(dispatch(CMD_LPWR_A7_A707, &mut b28), Some(status::OK));
    assert_eq!(&b28[4..28], &[0xcc; 24]);

    put_u32(&mut b28, 0, 1);
    assert_eq!(dispatch(CMD_LPWR_A7_A707, &mut b28), Some(status::OK));
    assert_eq!(&b28[4..28], &[0u8; 24]);

    b28[4] = 0x99;
    put_u32(&mut b28, 0, 2);
    assert_eq!(
        dispatch(CMD_LPWR_A7_A707, &mut b28),
        Some(status::NOT_SUPPORTED)
    );
    assert_eq!(b28[4], 0x99);

    // CMD_LPWR_A8_A801
    assert_eq!(
        dispatch(CMD_LPWR_A8_A801, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut a8 = [0xaa; 16];
    put_u32(&mut a8, 0, 65);
    assert_eq!(
        dispatch(CMD_LPWR_A8_A801, &mut a8),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut a8, 0, 0);
    assert_eq!(dispatch(CMD_LPWR_A8_A801, &mut a8), Some(status::OK));
    assert_eq!(&a8[10..14], &[0xaa; 4]);
    put_u32(&mut a8, 0, 64);
    assert_eq!(dispatch(CMD_LPWR_A8_A801, &mut a8), Some(status::OK));
    assert_eq!(&a8[10..14], &[0xaa; 4]);
    put_u32(&mut a8, 0, 1);
    assert_eq!(dispatch(CMD_LPWR_A8_A801, &mut a8), Some(status::OK));
    assert_eq!(&a8[4..10], &[0xaa; 6]);
    assert_eq!(&a8[10..14], &[1, 0, 0, 0]);
    assert_eq!(&a8[14..16], &[0xaa; 2]);

    // CMD_LPWR_E8_E802
    assert_eq!(
        dispatch(CMD_LPWR_E8_E802, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::OK),
        (0x3f, status::OK),
        (0x40, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_LPWR_E8_E802, &mut b), Some(want));
    }

    // CMD_PMGR_A61C
    assert_eq!(
        dispatch(CMD_PMGR_A61C, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(
        dispatch(CMD_PMGR_A61C, &mut b4),
        Some(status::INVALID_STATE)
    );
    put_u32(&mut b4, 0, u32::MAX);
    assert_eq!(
        dispatch(CMD_PMGR_A61C, &mut b4),
        Some(status::NOT_SUPPORTED)
    );

    // CMD_PMGR_A638
    assert_eq!(
        dispatch(CMD_PMGR_A638, &mut vec![0u8; 1295]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut p = vec![0x77; 1300];
    assert_eq!(dispatch(CMD_PMGR_A638, &mut p), Some(status::OK));
    assert_eq!(p[0], 0xff);
    assert!(p[1..1296].iter().all(|&x| x == 0));
    assert_eq!(&p[1296..1300], &[0x77; 4]);

    // CMD_PMGR_E6_E61E
    assert_eq!(
        dispatch(CMD_PMGR_E6_E61E, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    put_u32(&mut b4, 0, 0);
    assert_eq!(
        dispatch(CMD_PMGR_E6_E61E, &mut b4),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b4, 0, u32::MAX);
    assert_eq!(
        dispatch(CMD_PMGR_E6_E61E, &mut b4),
        Some(status::NOT_SUPPORTED)
    );

    // CMD_PMGR_E6_E62A
    assert_eq!(
        dispatch(CMD_PMGR_E6_E62A, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    put_u32(&mut b4, 0, 0);
    assert_eq!(
        dispatch(CMD_PMGR_E6_E62A, &mut b4),
        Some(status::NOT_SUPPORTED)
    );
    put_u32(&mut b4, 0, 1);
    assert_eq!(
        dispatch(CMD_PMGR_E6_E62A, &mut b4),
        Some(status::INVALID_ARGUMENT)
    );
}

#[test]
fn zero_and_return_and_constant_status_dispatch_table() {
    for (cmd, len, want) in [
        (CMD_PMGR_A616, 16usize, status::OK),
        (CMD_THERM_853E, 4, status::OK),
        (CMD_VGPU_400A, 1, status::OK),
        (CMD_LPWR_A7_A702, 4, status::OK),
        (CMD_CLK_9045, 1096, status::NOT_SUPPORTED),
        (CMD_PERF_A03F, 2316, status::NOT_SUPPORTED),
        (CMD_PERF_E0_E0AB, 2316, status::NOT_SUPPORTED),
        (CMD_PERF_A03D, 2572, status::OK),
        (CMD_PERF_A03E, 6412, status::NOT_SUPPORTED),
        (CMD_CLK_D0_D047, 8264, status::NOT_SUPPORTED),
    ] {
        let mut short = vec![0x5a; len - 1];
        assert_eq!(
            dispatch(cmd, &mut short),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut full = vec![0x5a; len + 4];
        assert_eq!(dispatch(cmd, &mut full), Some(want));
        assert!(full[..len].iter().all(|&x| x == 0));
        assert_eq!(&full[len..], &[0x5a; 4]);
    }

    let groups: &[(&[u32], NvStatus)] = &[
        (
            &[CMD_CLK_9014, CMD_PERF_A00C, CMD_PERF_A010, CMD_CLK_D0_D041],
            status::INVALID_ARGUMENT,
        ),
        (&[CMD_THERM_8513], status::INVALID_PARAM_STRUCT),
        (
            &[
                CMD_HSHUB41_4102,
                CMD_CLK_9029,
                CMD_CLK_9030,
                CMD_PERF_A023,
                CMD_PERF_A02D,
                CMD_PERF_A079,
                CMD_PERF_A082,
                CMD_PERF_A0A9,
                CMD_PERF_A0B3,
                CMD_PERF_A0B6,
                CMD_PERF_A0C1,
                CMD_PERF_A0C4,
                CMD_PERF_A0D7,
                CMD_PMGR_A601,
                CMD_PMGR_A602,
                CMD_LPWR_A7_A70A,
                CMD_VOLT_B2_B217,
                CMD_VOLT_B2_B218,
                CMD_CLK_D0_D031,
                CMD_PERF_E0_E0AA,
                CMD_PERF_E0_E0AE,
                CMD_PERF_E0_E0AF,
                CMD_PERF_E0_E0B4,
                CMD_PERF_E0_E0B7,
                CMD_VOLT_F2_F219,
            ],
            status::INVALID_STATE,
        ),
        (
            &[
                CMD_THERM_8501,
                CMD_THERM_8530,
                CMD_THERM_8534,
                CMD_THERM_8537,
                CMD_THERM_8539,
                CMD_THERM_8543,
                CMD_THERM_8544,
                CMD_CLK_901E,
                CMD_CLK_9026,
                CMD_CLK_9027,
                CMD_CLK_9037,
                CMD_CLK_90A1,
                CMD_CLK_90B1,
                CMD_PERF_A021,
                CMD_PERF_A036,
                CMD_PERF_A03C,
                CMD_PERF_A095,
                CMD_PERF_A0D1,
                CMD_PERF_A0D5,
                CMD_PERF_A0E9,
                CMD_PERF_A0F1,
                CMD_PERF_A0F2,
                CMD_PERF_A0F3,
                CMD_PMGR_A3_A30C,
                CMD_PMGR_A60B,
                CMD_PMGR_A610,
                CMD_PMGR_A611,
                CMD_PMGR_A619,
                CMD_PMGR_A620,
                CMD_PMGR_A621,
                CMD_PMGR_A624,
                CMD_PMGR_A629,
                CMD_PMGR_A62B,
                CMD_PMGR_A630,
                CMD_PMGR_A631,
                CMD_PMGR_A632,
                CMD_PMGR_A637,
                CMD_PMGR_A63C,
                CMD_PMGR_A63D,
                CMD_PMGR_A63E,
                CMD_VOLT_B2_B202,
                CMD_VOLT_B2_B210,
                CMD_VOLT_B2_B216,
                CMD_THERM_C5_C531,
                CMD_THERM_C5_C535,
                CMD_THERM_C5_C541,
                CMD_CLK_D0_D020,
                CMD_CLK_D0_D024,
                CMD_CLK_D0_D028,
                CMD_CLK_D0_D073,
                CMD_CLK_D0_D0A3,
                CMD_CLK_D0_D0B3,
                CMD_PERF_E0_E0E4,
                CMD_PERF_E0_E0E5,
                CMD_PERF_E0_E0F4,
                CMD_PMGR_E6_E61B,
                CMD_PMGR_E6_E63B,
                CMD_VOLT_F2_F212,
                CMD_VOLT_F2_F214,
            ],
            status::NOT_SUPPORTED,
        ),
        (
            &[
                CMD_THERM_852E,
                CMD_THERM_8532,
                CMD_CLK_901D,
                CMD_CLK_901F,
                CMD_CLK_9023,
                CMD_CLK_9025,
                CMD_CLK_90A0,
                CMD_CLK_90A2,
                CMD_CLK_90B0,
                CMD_CLK_90B2,
                CMD_PERF_A035,
                CMD_PERF_A037,
                CMD_PERF_A075,
                CMD_PERF_A08B,
            ],
            status::OK,
        ),
        (&[CMD_PERF_A064, CMD_PERF_A07F], status::UNKNOWN_ESCAPE),
    ];

    for &(cmds, want) in groups {
        for &cmd in cmds {
            assert_eq!(dispatch(cmd, &mut []), Some(want), "cmd={cmd:#010x}");
        }
    }

    assert_eq!(dispatch(0x0000_0000, &mut []), None);
    assert_eq!(dispatch(0xffff_ffff, &mut []), None);
}
