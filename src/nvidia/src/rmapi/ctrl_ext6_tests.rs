extern crate std;

use super::*;
use crate::le::idx::{put_u16, put_u32, u16 as get_u16, u32 as get_u32};
use std::vec;

#[test]
fn fifo_and_gr_handlers() {
    // fifo_info (public) & CMD_FIFO_1109
    assert_eq!(
        fifo_info(&mut [0u8; 3], &|_| 0),
        status::INVALID_PARAM_STRUCT
    );
    let mut b4 = [0u8; 4];
    put_u32(&mut b4, 0, 0x101);
    assert_eq!(fifo_info(&mut b4, &|_| 0), status::INVALID_PARAM_STRUCT);

    let mut short_entries = [0u8; 11];
    put_u32(&mut short_entries, 0, 1);
    assert_eq!(
        fifo_info(&mut short_entries, &|_| 0),
        status::INVALID_PARAM_STRUCT
    );

    let mut entries = [0u8; 4 + 3 * 8];
    put_u32(&mut entries, 0, 3);
    put_u32(&mut entries, 4, 0);
    put_u32(&mut entries, 12, 5);
    put_u32(&mut entries, 20, 10);
    assert_eq!(fifo_info(&mut entries, &|idx| 100 + idx), status::OK);
    assert_eq!(get_u32(&entries, 8), 100);
    assert_eq!(get_u32(&entries, 16), 105);
    assert_eq!(get_u32(&entries, 24), 110);

    // Out-of-range index (> 10) returns INVALID_ARGUMENT.
    put_u32(&mut entries, 12, 11);
    assert_eq!(
        fifo_info(&mut entries, &|idx| 100 + idx),
        status::INVALID_ARGUMENT
    );

    // Via dispatch(CMD_FIFO_1109), writes 0 for valid indices.
    put_u32(&mut entries, 12, 5);
    assert_eq!(dispatch(CMD_FIFO_1109, &mut entries), Some(status::OK));
    assert_eq!(get_u32(&entries, 8), 0);
    assert_eq!(get_u32(&entries, 16), 0);
    assert_eq!(get_u32(&entries, 24), 0);

    // Direct check of helper fifo_1109
    assert_eq!(fifo_1109(&mut [0u8; 3]), status::INVALID_PARAM_STRUCT);
    for (v, want) in [
        (0u32, status::OK),
        (1, status::INVALID_ARGUMENT),
        (0x100, status::INVALID_ARGUMENT),
        (0x101, status::INVALID_PARAM_STRUCT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(fifo_1109(&mut b), want);
    }

    // CMD_FIFO_110E
    assert_eq!(
        dispatch(CMD_FIFO_110E, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_ARGUMENT),
        (u32::MAX, status::INVALID_ARGUMENT),
        (1, status::OBJECT_NOT_FOUND),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_FIFO_110E, &mut b), Some(want));
    }

    // CMD_FIFO_111A
    assert_eq!(
        dispatch(CMD_FIFO_111A, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_PARAM_STRUCT),
        (u32::MAX, status::INVALID_ARGUMENT),
        (1, status::OBJECT_NOT_FOUND),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_FIFO_111A, &mut b), Some(want));
    }

    // CMD_FIFO_1121 (dispatch arm) and direct helper fifo_1121
    assert_eq!(
        dispatch(CMD_FIFO_1121, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (w0, w1, want) in [
        (0u32, 0u32, status::NOT_SUPPORTED),
        (0, 9, status::NOT_SUPPORTED),
        (1, 1, status::NOT_SUPPORTED),
        (1, 0, status::INVALID_ARGUMENT),
        (2, 1, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 8];
        put_u32(&mut b, 0, w0);
        put_u32(&mut b, 4, w1);
        assert_eq!(dispatch(CMD_FIFO_1121, &mut b), Some(want));
    }
    assert_eq!(fifo_1121(&mut [0u8; 3]), status::INVALID_PARAM_STRUCT);
    assert_eq!(fifo_1121(&mut [0u8; 4]), status::NOT_SUPPORTED);
    put_u32(&mut b4, 0, 1);
    assert_eq!(fifo_1121(&mut b4), status::INVALID_ARGUMENT);

    // CMD_GR_120A
    assert_eq!(
        dispatch(CMD_GR_120A, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::OK),
        (1, status::INVALID_ARGUMENT),
        (2, status::NOT_SUPPORTED),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_GR_120A, &mut b), Some(want));
    }

    // CMD_GR_120E
    assert_eq!(
        dispatch(CMD_GR_120E, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::NOT_SUPPORTED),
        (1, status::OBJECT_NOT_FOUND),
        (2, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_GR_120E, &mut b), Some(want));
    }

    // CMD_GR_1228
    assert_eq!(
        dispatch(CMD_GR_1228, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_ARGUMENT),
        (1, status::INVALID_STATE),
        (2, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_GR_1228, &mut b), Some(want));
    }
}

#[test]
fn fb_bus_perf_pmgr_and_ecc_handlers() {
    // CMD_FB_1328
    assert_eq!(
        dispatch(CMD_FB_1328, &mut [0u8; 19]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b24 = [0xee; 24];
    assert_eq!(dispatch(CMD_FB_1328, &mut b24), Some(status::OK));
    assert_eq!(&b24[0..4], &[0xee; 4]);
    assert_eq!(&b24[4..20], &[0u8; 16]);
    assert_eq!(&b24[20..24], &[0xee; 4]);

    // CMD_FB_1346 (dispatch arm) and direct helper fb_1346
    assert_eq!(
        dispatch(CMD_FB_1346, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0xcc; 16];
    put_u32(&mut b16, 0, 0);
    assert_eq!(dispatch(CMD_FB_1346, &mut b16), Some(NvStatus(0x10006)));
    put_u32(&mut b16, 0, 1);
    assert_eq!(dispatch(CMD_FB_1346, &mut b16), Some(status::OK));
    assert_eq!(get_u32(&b16, 12), 0);
    assert_eq!(&b16[4..12], &[0xcc; 8]);
    put_u32(&mut b16, 0, 2);
    assert_eq!(
        dispatch(CMD_FB_1346, &mut b16),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(fb_1346(&mut [0u8; 1]), status::INVALID_PARAM_STRUCT);
    for (v, want) in [
        (0u16, NvStatus(0x10006)),
        (1, status::NOT_SUPPORTED),
        (0x78, status::NOT_SUPPORTED),
        (0x79, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 2];
        put_u16(&mut b, 0, v);
        assert_eq!(fb_1346(&mut b), want);
    }

    // CMD_FB_1351
    assert_eq!(
        dispatch(CMD_FB_1351, &mut [0u8; 27]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::OK),
        (0x40, status::OK),
        (0x41, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 28];
        put_u32(&mut b, 24, v);
        assert_eq!(dispatch(CMD_FB_1351, &mut b), Some(want));
    }

    // CMD_FB_1356 and CMD_BIF3B_3B03
    for cmd in [CMD_FB_1356, CMD_BIF3B_3B03] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut b = [0u8; 4];
        assert_eq!(dispatch(cmd, &mut b), Some(status::NOT_SUPPORTED));
        put_u32(&mut b, 0, u32::MAX);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_ARGUMENT));
    }

    // CMD_BUS_1805
    assert_eq!(
        dispatch(CMD_BUS_1805, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(
        dispatch(CMD_BUS_1805, &mut b4),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b4, 0, 1);
    assert_eq!(dispatch(CMD_BUS_1805, &mut b4), Some(status::NOT_SUPPORTED));

    // CMD_PERF20_205A and public perf_205a
    assert_eq!(
        perf_205a(&mut [0u8; 3], false),
        status::INVALID_PARAM_STRUCT
    );
    let mut b4 = [0xff; 4];
    assert_eq!(dispatch(CMD_PERF20_205A, &mut b4), Some(status::OK));
    assert_eq!(get_u32(&b4, 0), 0);
    assert_eq!(perf_205a(&mut b4, true), status::OK);
    assert_eq!(get_u32(&b4, 0), 1);

    // CMD_PERF20_205D
    assert_eq!(
        dispatch(CMD_PERF20_205D, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    put_u32(&mut b4, 0, 0);
    assert_eq!(
        dispatch(CMD_PERF20_205D, &mut b4),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b4, 0, 1);
    assert_eq!(dispatch(CMD_PERF20_205D, &mut b4), Some(status::OK));

    // CMD_PERF20_206F
    assert_eq!(
        dispatch(CMD_PERF20_206F, &mut [0u8; 11]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for invalid_client in [0u32, 5] {
        let mut b = [0u8; 12];
        put_u32(&mut b, 0, invalid_client);
        assert_eq!(
            dispatch(CMD_PERF20_206F, &mut b),
            Some(status::INVALID_ARGUMENT)
        );
    }
    let mut p6f = [0u8; 12];
    put_u32(&mut p6f, 0, 2);
    put_u32(&mut p6f, 4, 0);
    put_u32(&mut p6f, 8, 7);
    assert_eq!(dispatch(CMD_PERF20_206F, &mut p6f), Some(status::OK));
    assert_eq!(get_u32(&p6f, 8), 0);
    put_u32(&mut p6f, 0, 4);
    put_u32(&mut p6f, 4, 1);
    put_u32(&mut p6f, 8, 1);
    assert_eq!(
        dispatch(CMD_PERF20_206F, &mut p6f),
        Some(status::NOT_SUPPORTED)
    );
    assert_eq!(get_u32(&p6f, 8), 1);

    // CMD_PERF20_2093 (dispatch arm) and direct helper perf_2093
    assert_eq!(
        dispatch(CMD_PERF20_2093, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    assert_eq!(
        dispatch(CMD_PERF20_2093, &mut [0]),
        Some(status::ILLEGAL_ACTION)
    );
    assert_eq!(dispatch(CMD_PERF20_2093, &mut [1]), Some(status::OK));
    assert_eq!(
        dispatch(CMD_PERF20_2093, &mut [2]),
        Some(status::STATE_IN_USE)
    );
    assert_eq!(perf_2093(&mut []), status::INVALID_PARAM_STRUCT);
    assert_eq!(perf_2093(&mut [0]), status::ILLEGAL_ACTION);
    assert_eq!(perf_2093(&mut [2]), status::OK);

    // CMD_PMGR26_2608
    assert_eq!(
        dispatch(CMD_PMGR26_2608, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (count, ptr_lo, ptr_hi, want) in [
        (0u32, 0u32, 0u32, status::OK),
        (99, 0, 0, status::OK),
        (0, 1, 0, status::INVALID_ARGUMENT),
        (65, 0, 1, status::INVALID_ARGUMENT),
        (1, 1, 0, status::INVALID_POINTER),
        (64, 0, 1, status::INVALID_POINTER),
    ] {
        let mut b = [0u8; 16];
        put_u32(&mut b, 0, count);
        put_u32(&mut b, 8, ptr_lo);
        put_u32(&mut b, 12, ptr_hi);
        assert_eq!(dispatch(CMD_PMGR26_2608, &mut b), Some(want));
    }

    // CMD_ECC34_3405 (dispatch arm) and direct helper ecc_3405
    assert_eq!(
        dispatch(CMD_ECC34_3405, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut e8 = [0u8; 8];
    assert_eq!(dispatch(CMD_ECC34_3405, &mut e8), Some(status::OK));
    assert_eq!(get_u32(&e8, 4), 0x101);
    put_u32(&mut e8, 0, 1);
    assert_eq!(dispatch(CMD_ECC34_3405, &mut e8), Some(status::OK));
    assert_eq!(get_u32(&e8, 4), 0x100);
    put_u32(&mut e8, 0, 2);
    assert_eq!(
        dispatch(CMD_ECC34_3405, &mut e8),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(ecc_3405(&mut [0u8; 7]), status::INVALID_PARAM_STRUCT);
    let mut e8 = [0u8; 8];
    assert_eq!(ecc_3405(&mut e8), status::OK);
    assert_eq!((e8[4], e8[5]), (1, 1));
    put_u32(&mut e8, 0, 1);
    assert_eq!(ecc_3405(&mut e8), status::INVALID_ARGUMENT);

    // CMD_PERF_A042
    assert_eq!(
        dispatch(CMD_PERF_A042, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut p4 = [0u8; 4];
    assert_eq!(dispatch(CMD_PERF_A042, &mut p4), Some(status::OK));
    assert_eq!(get_u32(&p4, 0), 10);

    // Direct checks of private helpers check_u32_0_ok_inv / check_u32_0_ok_unsup
    assert_eq!(
        check_u32_0_ok_inv(&mut [0u8; 3]),
        status::INVALID_PARAM_STRUCT
    );
    assert_eq!(check_u32_0_ok_inv(&mut [0u8; 4]), status::OK);
    put_u32(&mut p4, 0, 1);
    assert_eq!(check_u32_0_ok_inv(&mut p4), status::INVALID_ARGUMENT);

    assert_eq!(
        check_u32_0_ok_unsup(&mut [0u8; 3]),
        status::INVALID_PARAM_STRUCT
    );
    assert_eq!(check_u32_0_ok_unsup(&mut [0u8; 4]), status::OK);
    assert_eq!(check_u32_0_ok_unsup(&mut p4), status::NOT_SUPPORTED);
}

#[test]
fn nvlink_and_shared_predicate_handlers() {
    // CMD_NVLINK_303B
    assert_eq!(
        dispatch(CMD_NVLINK_303B, &mut [0u8; 31]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b32 = [0xaa; 32];
    assert_eq!(dispatch(CMD_NVLINK_303B, &mut b32), Some(status::OK));
    assert_eq!(&b32[0..8], &[0xaa; 8]);
    assert_eq!(b32[8], 1);
    assert_eq!(&b32[9..20], &[0xaa; 11]);
    assert_eq!(get_u32(&b32, 20), 0);
    assert_eq!(&b32[24..32], &[0xaa; 8]);

    // CMD_NVLINK_3044
    assert_eq!(
        dispatch(CMD_NVLINK_3044, &mut vec![0u8; 1559]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b1560 = vec![0x77; 1560];
    assert_eq!(dispatch(CMD_NVLINK_3044, &mut b1560), Some(status::OK));
    assert_eq!(&b1560[0..8], &[0x77; 8]);
    assert_eq!(&b1560[8..21], &[0u8; 13]);
    assert_eq!(&b1560[21..24], &[0x77; 3]);
    assert!(b1560[24..1560].iter().all(|&x| x == 0));

    // nvlink_local_device_info (public) & CMD_NVLINK_3088
    assert_eq!(
        nvlink_local_device_info(&mut [0u8; 55], (0, 0, 0), 0),
        status::INVALID_PARAM_STRUCT
    );
    // With pci_device_id == 0 (CMD_NVLINK_3088): does not overwrite deviceIdFlags (+0) or UUID/padding.
    let mut b56 = [0xdd; 56];
    assert_eq!(dispatch(CMD_NVLINK_3088, &mut b56), Some(status::OK));
    assert_eq!(get_u32(&b56, 0), 0xdddd_dddd);
    assert_eq!(get_u32(&b56, 4), 0);
    assert_eq!(get_u32(&b56, 8), 0);
    assert_eq!(&b56[12..14], &[0, 0]);
    assert_eq!(&b56[14..16], &[0xdd; 2]);
    assert_eq!(get_u32(&b56, 16), 0);
    assert_eq!(&b56[20..24], &[0xdd; 4]);
    assert_eq!(get_u32(&b56, 24), 2);
    assert_eq!(get_u32(&b56, 28), 0);
    assert_eq!(&b56[32..48], &[0xdd; 16]);
    assert_eq!(get_u32(&b56, 48), 0);
    assert_eq!(&b56[52..56], &[0xdd; 4]);

    // With non-zero pci_device_id and PCI coordinates: sets deviceIdFlags = 1 and encodes domain/bus/dev.
    let mut b56 = [0xee; 56];
    assert_eq!(
        nvlink_local_device_info(&mut b56, (0x12, 0x00b3, 0x0007), 0x1db4_10de),
        status::OK
    );
    assert_eq!(get_u32(&b56, 0), 1);
    assert_eq!(get_u32(&b56, 4), 0x12);
    assert_eq!(get_u16(&b56, 8), 0x00b3);
    assert_eq!(get_u16(&b56, 10), 0x0007);
    assert_eq!(get_u16(&b56, 12), 0);
    assert_eq!(get_u32(&b56, 16), 0x1db4_10de);
    assert_eq!(get_u32(&b56, 24), 2);
    assert_eq!(get_u32(&b56, 28), 0);
    assert_eq!(get_u32(&b56, 48), 0);
    assert_eq!(&b56[32..48], &[0xee; 16]);

    // check_le1_ok_inv commands
    for cmd in [CMD_FIFO_1110, CMD_GR_1212, CMD_PERF20_205B, CMD_RC_220D] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        for (v, want) in [
            (0u32, status::OK),
            (1, status::OK),
            (2, status::INVALID_ARGUMENT),
        ] {
            let mut b = [0u8; 4];
            put_u32(&mut b, 0, v);
            assert_eq!(dispatch(cmd, &mut b), Some(want));
        }
    }

    // check_0ok_1unsup_inv commands
    for cmd in [
        CMD_BUS_1804,
        CMD_NVLINK_3014,
        CMD_CTRL_2080C6_C601,
        CMD_CTRL_2080C7_C701,
    ] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        for (v, want) in [
            (0u32, status::OK),
            (1, status::NOT_SUPPORTED),
            (2, status::INVALID_ARGUMENT),
        ] {
            let mut b = [0u8; 4];
            put_u32(&mut b, 0, v);
            assert_eq!(dispatch(cmd, &mut b), Some(want));
        }
    }
}

#[test]
fn zero_and_return_and_constant_status_dispatch_table() {
    for (cmd, len, want) in [
        (CMD_GR_1236, 4usize, status::OK),
        (CMD_RC_220E, 4, status::OK),
        (CMD_BUS_1830, 4, status::OK),
        (CMD_NVLINK_308B, 1, status::OK),
        (CMD_PERF_A0F5, 1, status::OK),
        (CMD_VGPU_400D, 1, status::OK),
        (CMD_ECC_B4_B406, 1544, status::OK),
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
        (&[CMD_FIFO_111B], status::INVALID_ARGUMENT),
        (
            &[
                CMD_GR_120F,
                CMD_GR_1232,
                CMD_GR_1233,
                CMD_FB_1338,
                CMD_BUS_1831,
                CMD_BUS_1832,
                CMD_NVD_2409,
                CMD_HSHUB82_8203,
                CMD_PMGR_A622,
                CMD_PMGR_E6_E623,
                CMD_PMGR_E6_E633,
            ],
            status::INVALID_STATE,
        ),
        (
            &[
                CMD_FIFO_1112,
                CMD_FIFO_1116,
                CMD_GR_1205,
                CMD_GR_1207,
                CMD_GR_1208,
                CMD_GR_1209,
                CMD_GR_1211,
                CMD_GR_1215,
                CMD_GR_121C,
                CMD_GR_121D,
                CMD_GR_121F,
                CMD_GR_1220,
                CMD_GR_1221,
                CMD_GR_1222,
                CMD_GR_122C,
                CMD_GR_1231,
                CMD_GR_1235,
                CMD_GR_123B,
                CMD_FB_133C,
                CMD_FB_1344,
                CMD_FB_1347,
                CMD_FB_1348,
                CMD_FB_1358,
                CMD_FB_1362,
                CMD_MC17_170D,
                CMD_BUS_1812,
                CMD_BUS_1815,
                CMD_BUS_1816,
                CMD_BUS_1818,
                CMD_BUS_1820,
                CMD_BUS_1824,
                CMD_BUS_1826,
                CMD_BUS_1827,
                CMD_BUS_1828,
                CMD_BUS_182E,
                CMD_BUS_182F,
                CMD_PERF20_200B,
                CMD_PERF20_2092,
                CMD_PERF20_2096,
                CMD_PMGR26_2621,
                CMD_CE_2A01,
                CMD_CE_2A03,
                CMD_NVLINK_3028,
                CMD_NVLINK_3029,
                CMD_NVLINK_3042,
                CMD_NVLINK_3043,
                CMD_NVLINK_3046,
                CMD_LPWR31_3124,
                CMD_LPWR31_3125,
                CMD_FLA_3501,
                CMD_FLA_3503,
                CMD_VGPU_4004,
                CMD_VGPU_4005,
                CMD_VGPU_4006,
                CMD_VGPU_4007,
                CMD_VGPU_4009,
                CMD_VGPU_400C,
                CMD_VGPU_400E,
                CMD_VGPU_400F,
                CMD_PERF_A043,
                CMD_PERF_A0AB,
                CMD_PERF_A0BC,
                CMD_PERF_A0C5,
                CMD_PERF_A0CD,
                CMD_PERF_A0E6,
                CMD_PERF_A0E8,
                CMD_PMGR_A643,
                CMD_PMGR_A644,
                CMD_PMGR_A645,
                CMD_CTRL_2080A7_A7D7,
                CMD_CTRL_2080B7_B703,
                CMD_PERF_E0_E019,
                CMD_PERF_E0_E08A,
                CMD_PERF_E0_E0E1,
                CMD_PMGR_E6_E634,
                CMD_PMGR_E6_E635,
                CMD_PMGR_E6_E639,
            ],
            status::NOT_SUPPORTED,
        ),
        (
            &[CMD_FIFO_1104, CMD_FIFO_1122, CMD_HSHUB3D_3D03],
            status::OK,
        ),
    ];

    for &(cmds, want) in groups {
        for &cmd in cmds {
            assert_eq!(dispatch(cmd, &mut []), Some(want), "cmd={cmd:#010x}");
        }
    }

    assert_eq!(dispatch(0x0000_0000, &mut []), None);
    assert_eq!(dispatch(0xffff_ffff, &mut []), None);
}
