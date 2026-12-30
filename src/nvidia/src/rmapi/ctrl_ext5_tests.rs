extern crate std;

use super::*;
use crate::le::idx::{put_u32, u32 as get_u32};
use std::vec;

#[test]
fn fifo_caps_v2_and_device_handlers() {
    // fifo_caps_v2 per-architecture capability bytes
    assert_eq!(
        fifo_caps_v2(0x140, &mut [0u8; 1]),
        status::INVALID_PARAM_STRUCT
    );
    for (arch, want_b1) in [
        (0x110u32, 0x10u8),
        (0x120, 0x10),
        (0x130, 0x00),
        (0x140, 0x20),
        (0x170, 0x20),
    ] {
        let mut b = [0xaa; 4];
        assert_eq!(fifo_caps_v2(arch, &mut b), status::OK);
        assert_eq!(b, [0x06, want_b1, 0xaa, 0xaa]);
    }
    // CMD_DEV_FIFO17_1713 is intentionally excluded from chip-blind batch dispatch.
    assert_eq!(dispatch(CMD_DEV_FIFO17_1713, &mut [0u8; 4]), None);

    // CMD_DEV_FIFO17_1707
    assert_eq!(
        dispatch(CMD_DEV_FIFO17_1707, &mut [0u8; 11]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_ADDRESS),
        (u32::MAX, status::INVALID_ARGUMENT),
        (1, status::NOT_SUPPORTED),
    ] {
        let mut b = [0u8; 12];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_DEV_FIFO17_1707, &mut b), Some(want));
    }

    // CMD_DEV_FIFO17_1714
    assert_eq!(
        dispatch(CMD_DEV_FIFO17_1714, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::OK),
        (512, status::OK),
        (513, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_DEV_FIFO17_1714, &mut b), Some(want));
    }

    // Direct check of helper check_u32_0_ok_inv
    assert_eq!(
        check_u32_0_ok_inv(&mut [0u8; 3]),
        status::INVALID_PARAM_STRUCT
    );
    assert_eq!(check_u32_0_ok_inv(&mut [0u8; 4]), status::OK);
    let mut b4 = [0u8; 4];
    put_u32(&mut b4, 0, 1);
    assert_eq!(check_u32_0_ok_inv(&mut b4), status::INVALID_ARGUMENT);

    // CMD_DEV_INTERNAL_2007 (dispatch arm) and direct helper dev_2007
    assert_eq!(
        dispatch(CMD_DEV_INTERNAL_2007, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (b0, want) in [
        (0u8, status::INVALID_REQUEST),
        (1, status::INVALID_STATE),
        (2, status::OK),
    ] {
        assert_eq!(dispatch(CMD_DEV_INTERNAL_2007, &mut [b0]), Some(want));
    }
    assert_eq!(dev_2007(&mut []), status::INVALID_PARAM_STRUCT);
    assert_eq!(dev_2007(&mut [0]), status::INVALID_REQUEST);
    assert_eq!(dev_2007(&mut [1]), status::INVALID_STATE);
    assert_eq!(dev_2007(&mut [2]), status::INVALID_STATE);

    // CMD_DEV_INTERNAL_2009
    assert_eq!(
        dispatch(CMD_DEV_INTERNAL_2009, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    assert_eq!(
        dispatch(CMD_DEV_INTERNAL_2009, &mut [0]),
        Some(status::INVALID_REQUEST)
    );
    assert_eq!(dispatch(CMD_DEV_INTERNAL_2009, &mut [1]), Some(status::OK));

    // CMD_DEV_PERF99_9908
    assert_eq!(
        dispatch(CMD_DEV_PERF99_9908, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    put_u32(&mut b4, 0, 0);
    assert_eq!(
        dispatch(CMD_DEV_PERF99_9908, &mut b4),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b4, 0, 1);
    assert_eq!(dispatch(CMD_DEV_PERF99_9908, &mut b4), Some(status::OK));

    // CMD_DEV_PERF99_9910
    assert_eq!(
        dispatch(CMD_DEV_PERF99_9910, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b2 = [0xee; 2];
    assert_eq!(dispatch(CMD_DEV_PERF99_9910, &mut b2), Some(status::OK));
    assert_eq!(b2, [2, 0xee]);
}

#[test]
fn gpu_i2c_mc_and_internal_handlers() {
    // CMD_GPU_0134
    assert_eq!(
        dispatch(CMD_GPU_0134, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(dispatch(CMD_GPU_0134, &mut b4), Some(status::NOT_SUPPORTED));
    put_u32(&mut b4, 0, u32::MAX);
    assert_eq!(
        dispatch(CMD_GPU_0134, &mut b4),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_GPU_0153
    assert_eq!(
        dispatch(CMD_GPU_0153, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0x77; 8];
    assert_eq!(dispatch(CMD_GPU_0153, &mut b8), Some(status::OK));
    assert_eq!(&b8[0..4], &[0x77; 4]);
    assert_eq!(b8[4], 0);
    assert_eq!(&b8[5..8], &[0x77; 3]);

    // CMD_GPU_015F
    assert_eq!(
        dispatch(CMD_GPU_015F, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b28 = [0xcc; 28];
    assert_eq!(dispatch(CMD_GPU_015F, &mut b28), Some(status::OK));
    assert_eq!(get_u32(&b28, 0), 1);
    assert_eq!(&b28[4..24], &[0u8; 20]);
    assert_eq!(&b28[24..28], &[0xcc; 4]);

    // CMD_GPU_016B
    assert_eq!(
        dispatch(CMD_GPU_016B, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    put_u32(&mut b4, 0, 0);
    assert_eq!(dispatch(CMD_GPU_016B, &mut b4), Some(status::OK));
    put_u32(&mut b4, 0, 1);
    assert_eq!(dispatch(CMD_GPU_016B, &mut b4), Some(status::NOT_SUPPORTED));

    // CMD_GPU_016C
    assert_eq!(
        dispatch(CMD_GPU_016C, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (enc, want, expect_cap) in [
        (0u32, status::OK, 100u32),
        (1, status::OK, 100),
        (2, status::NOT_SUPPORTED, 0xaaaa_aaaa),
        (3, status::INVALID_ARGUMENT, 0xaaaa_aaaa),
    ] {
        let mut b = [0xaa; 8];
        put_u32(&mut b, 0, enc);
        assert_eq!(dispatch(CMD_GPU_016C, &mut b), Some(want));
        assert_eq!(get_u32(&b, 4), expect_cap);
    }

    // CMD_GPU_018B
    assert_eq!(
        dispatch(CMD_GPU_018B, &mut [0u8; 39]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b40 = [0xbb; 40];
    assert_eq!(
        dispatch(CMD_GPU_018B, &mut b40),
        Some(status::NOT_SUPPORTED)
    );
    assert_eq!(&b40[0..0x24], &[0xbb; 0x24]);
    assert_eq!(get_u32(&b40, 0x24), 0);

    // CMD_I2C_0601..0604
    for cmd in [CMD_I2C_0601, CMD_I2C_0602, CMD_I2C_0603, CMD_I2C_0604] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        put_u32(&mut b4, 0, 0);
        assert_eq!(dispatch(cmd, &mut b4), Some(status::STATE_IN_USE));
        put_u32(&mut b4, 0, u32::MAX);
        assert_eq!(dispatch(cmd, &mut b4), Some(status::INVALID_ARGUMENT));
    }

    // CMD_MC_0810
    assert_eq!(
        dispatch(CMD_MC_0810, &mut [0u8; 123]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b124 = vec![0xaa; 124];
    put_u32(&mut b124, 0, 0);
    assert_eq!(
        dispatch(CMD_MC_0810, &mut b124),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b124, 0, 15);
    assert_eq!(
        dispatch(CMD_MC_0810, &mut b124),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b124, 0, 3);
    assert_eq!(dispatch(CMD_MC_0810, &mut b124), Some(status::OK));
    for i in 0..3 {
        assert_eq!(get_u32(&b124, 8 + i * 8), 0);
        assert_eq!(get_u32(&b124, 12 + i * 8), 0xaaaa_aaaa);
    }
    assert_eq!(get_u32(&b124, 8 + 3 * 8), 0xaaaa_aaaa);
    put_u32(&mut b124, 0, 14);
    assert_eq!(dispatch(CMD_MC_0810, &mut b124), Some(status::OK));
    for i in 0..14 {
        assert_eq!(get_u32(&b124, 8 + i * 8), 0);
    }

    // CMD_INTERNAL_0A04
    assert_eq!(
        dispatch(CMD_INTERNAL_0A04, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b24 = [0u8; 24];
    assert_eq!(
        dispatch(CMD_INTERNAL_0A04, &mut b24),
        Some(status::NOT_SUPPORTED)
    );
    put_u32(&mut b24, 0, 1);
    assert_eq!(
        dispatch(CMD_INTERNAL_0A04, &mut b24),
        Some(status::INVALID_OBJECT_HANDLE)
    );

    // CMD_INTERNAL_0A81
    assert_eq!(
        dispatch(CMD_INTERNAL_0A81, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xee; 8];
    assert_eq!(dispatch(CMD_INTERNAL_0A81, &mut b8), Some(status::OK));
    assert_eq!(get_u32(&b8, 0), 1);
    assert_eq!(&b8[4..8], &[0xee; 4]);

    // CMD_INTERNAL_0A98
    assert_eq!(
        dispatch(CMD_INTERNAL_0A98, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    assert_eq!(
        dispatch(CMD_INTERNAL_0A98, &mut [0]),
        Some(status::ILLEGAL_ACTION)
    );
    assert_eq!(dispatch(CMD_INTERNAL_0A98, &mut [1]), Some(status::OK));

    // CMD_INTERNAL_0ABF
    assert_eq!(
        dispatch(CMD_INTERNAL_0ABF, &mut [0u8; 95]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (w30, w48, want) in [
        (0u32, 0u32, status::INVALID_ARGUMENT),
        (1, 0, status::INVALID_ARGUMENT),
        (0, 1, status::INVALID_ARGUMENT),
        (1, 1, status::INVALID_STATE),
    ] {
        let mut b = vec![0u8; 96];
        put_u32(&mut b, 0x30, w30);
        put_u32(&mut b, 0x48, w48);
        assert_eq!(dispatch(CMD_INTERNAL_0ABF, &mut b), Some(want));
    }
}

#[test]
fn zero_and_return_and_constant_status_dispatch_table() {
    for (cmd, len, want) in [
        (CMD_DEV_GPU_0294, 4usize, status::OK),
        (CMD_GPU_0140, 4, status::OK),
        (CMD_DEV_PERF99_9905, 1, status::OK),
        (CMD_DEV_PERF99_9906, 1, status::OK),
        (CMD_MC_0809, 8, status::OK),
        (CMD_MC_0808, 44, status::OK),
        (CMD_INTERNAL_0A14, 4, status::OK),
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
        (&[CMD_INTERNAL_0AD1], NvStatus(0x2c)),
        (
            &[
                CMD_DEV_INTERNAL_2008,
                CMD_INTERNAL_0A43,
                CMD_INTERNAL_0A4D,
                CMD_INTERNAL_0A58,
                CMD_INTERNAL_0A9B,
            ],
            status::INVALID_ARGUMENT,
        ),
        (&[CMD_DEV_INTERNAL_2004], status::INVALID_REQUEST),
        (
            &[
                CMD_DEV_GR_CAPS_V2,
                CMD_GPU_01A2,
                CMD_GPU_01E5,
                CMD_INTERNAL_0A06,
                CMD_INTERNAL_0A0E,
                CMD_INTERNAL_0A37,
                CMD_INTERNAL_0A38,
                CMD_INTERNAL_0A39,
                CMD_INTERNAL_0A3A,
                CMD_INTERNAL_0A3B,
                CMD_INTERNAL_0A6D,
            ],
            status::INVALID_STATE,
        ),
        (
            &[
                CMD_DEV_GPU_028D,
                CMD_DEV_GPU_0297,
                CMD_DEV_FIFO_1107,
                CMD_DEV_FIFO_1108,
                CMD_DEV_FB_1303,
                CMD_DEV_FIFO17_170E,
                CMD_DEV_DMA_1813,
                CMD_DEV_DMA_1814,
                CMD_DEV_GR1B_1B02,
                CMD_DEV_BSP_1C02,
                CMD_DEV_MSENC_1F02,
                CMD_DEV_INTERNAL_2002,
                CMD_DEV_INTERNAL_2003,
                CMD_DEV_INTERNAL_2005,
                CMD_DEV_INTERNAL_2045,
                CMD_DEV_INTERNAL_2046,
                CMD_GPU_012D,
                CMD_GPU_0136,
                CMD_GPU_0154,
                CMD_GPU_0168,
                CMD_GPU_016F,
                CMD_GPU_0179,
                CMD_GPU_017A,
                CMD_GPU_0181,
                CMD_GPU_019F,
                CMD_GPU_01A0,
                CMD_GPU_01F5,
                CMD_INTERNAL_0A02,
                CMD_INTERNAL_0A03,
                CMD_INTERNAL_0A05,
                CMD_INTERNAL_0A07,
                CMD_INTERNAL_0A08,
                CMD_INTERNAL_0A09,
                CMD_INTERNAL_0A0A,
                CMD_INTERNAL_0A0C,
                CMD_INTERNAL_0A0F,
                CMD_INTERNAL_0A10,
                CMD_INTERNAL_0A11,
                CMD_INTERNAL_0A12,
                CMD_INTERNAL_0A13,
                CMD_INTERNAL_0A17,
                CMD_INTERNAL_0A1C,
                CMD_INTERNAL_0A1E,
                CMD_INTERNAL_0A1F,
                CMD_INTERNAL_0A20,
                CMD_INTERNAL_0A21,
                CMD_INTERNAL_0A22,
                CMD_INTERNAL_0A23,
                CMD_INTERNAL_0A24,
                CMD_INTERNAL_0A25,
                CMD_INTERNAL_0A26,
                CMD_INTERNAL_0A27,
                CMD_INTERNAL_0A2A,
                CMD_INTERNAL_0A2B,
                CMD_INTERNAL_0A2C,
                CMD_INTERNAL_0A2D,
                CMD_INTERNAL_0A2E,
                CMD_INTERNAL_0A2F,
                CMD_INTERNAL_0A30,
                CMD_INTERNAL_0A31,
                CMD_INTERNAL_0A32,
                CMD_INTERNAL_0A33,
                CMD_INTERNAL_0A34,
                CMD_INTERNAL_0A35,
                CMD_INTERNAL_0A36,
                CMD_INTERNAL_0A3C,
                CMD_INTERNAL_0A3D,
                CMD_INTERNAL_0A3F,
                CMD_INTERNAL_0A40,
                CMD_INTERNAL_0A41,
                CMD_INTERNAL_0A44,
                CMD_INTERNAL_0A46,
                CMD_INTERNAL_0A47,
                CMD_INTERNAL_0A48,
                CMD_INTERNAL_0A49,
                CMD_INTERNAL_0A4A,
                CMD_INTERNAL_0A4F,
                CMD_INTERNAL_0A50,
                CMD_INTERNAL_0A51,
                CMD_INTERNAL_0A52,
                CMD_INTERNAL_0A53,
                CMD_INTERNAL_0A54,
                CMD_INTERNAL_0A56,
                CMD_INTERNAL_0A59,
                CMD_INTERNAL_0A5A,
                CMD_INTERNAL_0A5B,
                CMD_INTERNAL_0A5D,
                CMD_INTERNAL_0A5E,
                CMD_INTERNAL_0A5F,
                CMD_INTERNAL_0A60,
                CMD_INTERNAL_0A61,
                CMD_INTERNAL_0A62,
                CMD_INTERNAL_0A63,
                CMD_INTERNAL_0A65,
                CMD_INTERNAL_0A66,
                CMD_INTERNAL_0A67,
                CMD_INTERNAL_0A68,
                CMD_INTERNAL_0A6A,
                CMD_INTERNAL_0A6B,
                CMD_INTERNAL_0A6C,
                CMD_INTERNAL_0A6E,
                CMD_INTERNAL_0A6F,
                CMD_INTERNAL_0A70,
                CMD_INTERNAL_0A71,
                CMD_INTERNAL_0A72,
                CMD_INTERNAL_0A73,
                CMD_INTERNAL_0A74,
                CMD_INTERNAL_0A75,
                CMD_INTERNAL_0A78,
                CMD_INTERNAL_0A7A,
                CMD_INTERNAL_0A7B,
                CMD_INTERNAL_0A82,
                CMD_INTERNAL_0A83,
                CMD_INTERNAL_0A84,
                CMD_INTERNAL_0A85,
                CMD_INTERNAL_0A86,
                CMD_INTERNAL_0A87,
                CMD_INTERNAL_0A89,
                CMD_INTERNAL_0A8F,
                CMD_INTERNAL_0A90,
                CMD_INTERNAL_0A92,
                CMD_INTERNAL_0A93,
                CMD_INTERNAL_0A94,
                CMD_INTERNAL_0A95,
                CMD_INTERNAL_0A97,
                CMD_INTERNAL_0A99,
                CMD_INTERNAL_0A9A,
                CMD_INTERNAL_0A9D,
                CMD_INTERNAL_0A9E,
                CMD_INTERNAL_0AA0,
                CMD_INTERNAL_0AA2,
                CMD_INTERNAL_0AA6,
                CMD_INTERNAL_0AA7,
                CMD_INTERNAL_0AA9,
                CMD_INTERNAL_0AAB,
                CMD_INTERNAL_0AAC,
                CMD_INTERNAL_0AAD,
                CMD_INTERNAL_0AB2,
                CMD_INTERNAL_0AB5,
                CMD_INTERNAL_0AB6,
                CMD_INTERNAL_0AB7,
                CMD_INTERNAL_0AB8,
                CMD_INTERNAL_0AB9,
                CMD_INTERNAL_0ABA,
                CMD_INTERNAL_0ABB,
                CMD_INTERNAL_0ABE,
                CMD_INTERNAL_0AC2,
                CMD_INTERNAL_0AC3,
                CMD_INTERNAL_0AC4,
                CMD_INTERNAL_0AC5,
                CMD_INTERNAL_0ACA,
                CMD_INTERNAL_0ACB,
                CMD_INTERNAL_0ACC,
                CMD_INTERNAL_0AD0,
                CMD_INTERNAL_0AD2,
                CMD_INTERNAL_0AD3,
                CMD_INTERNAL_0AD8,
                CMD_INTERNAL_0ADB,
                CMD_INTERNAL_0ADD,
                CMD_INTERNAL_0ADF,
                CMD_INTERNAL_0AE5,
                CMD_INTERNAL_0AE6,
                CMD_INTERNAL_0AE8,
                CMD_INTERNAL_0AEA,
                CMD_INTERNAL_0AEB,
                CMD_INTERNAL_0AEC,
                CMD_INTERNAL_0AEE,
                CMD_INTERNAL_0AEF,
                CMD_INTERNAL_0AF1,
                CMD_INTERNAL_0AF2,
                CMD_INTERNAL_0AF3,
                CMD_INTERNAL_0AFB,
                CMD_INTERNAL_0AFC,
                CMD_INTERNAL_0AFD,
                CMD_INTERNAL_0B_0B02,
                CMD_INTERNAL_0B_0B03,
                CMD_INTERNAL_0B_0B04,
                CMD_INTERNAL_0B_0B05,
            ],
            status::NOT_SUPPORTED,
        ),
        (&[CMD_INTERNAL_0A9F], status::OBJECT_NOT_FOUND),
        (
            &[
                CMD_DEV_DMA_1805,
                CMD_DEV_PERF99_9904,
                CMD_INTERNAL_0A9C,
                CMD_INTERNAL_0AC0,
                CMD_INTERNAL_0AC6,
            ],
            status::OK,
        ),
        (
            &[CMD_INTERNAL_0AC1, CMD_INTERNAL_0AC9],
            status::UNKNOWN_ESCAPE,
        ),
    ];

    for &(cmds, want) in groups {
        for &cmd in cmds {
            assert_eq!(dispatch(cmd, &mut []), Some(want), "cmd={cmd:#010x}");
        }
    }

    for unknown in [0x0000_0000u32, 0xffff_ffff, CMD_GPU_0188] {
        assert_eq!(dispatch(unknown, &mut []), None, "cmd={unknown:#010x}");
    }
}
