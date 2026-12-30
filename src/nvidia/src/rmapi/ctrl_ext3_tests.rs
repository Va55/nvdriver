extern crate std;

use super::*;
use crate::le::idx::{put_u32, put_u64, u16 as get_u16, u32 as get_u32, u64 as get_u64};
use std::vec;

#[test]
fn dev_os_and_bif_and_gr_handlers() {
    // CMD_DEV_OS_1E01
    let mut short = [0u8; 3];
    assert_eq!(
        dispatch(CMD_DEV_OS_1E01, &mut short),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (mode, want) in [
        (0u32, status::INVALID_ARGUMENT),
        (1, status::INVALID_ARGUMENT),
        (2, status::INVALID_ARGUMENT),
        (3, status::OK),
        (4, status::INVALID_ARGUMENT),
    ] {
        let mut buf = [0u8; 4];
        put_u32(&mut buf, 0, mode);
        assert_eq!(dispatch(CMD_DEV_OS_1E01, &mut buf), Some(want));
    }

    // CMD_DEV_BIF_0102
    assert_eq!(
        dispatch(CMD_DEV_BIF_0102, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut buf = [0u8; 4];
    put_u32(&mut buf, 0, 1);
    assert_eq!(
        dispatch(CMD_DEV_BIF_0102, &mut buf),
        Some(status::NOT_SUPPORTED)
    );
    put_u32(&mut buf, 0, 0);
    assert_eq!(
        dispatch(CMD_DEV_BIF_0102, &mut buf),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_DEV_GR_1110
    assert_eq!(
        dispatch(CMD_DEV_GR_1110, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (count, want) in [
        (0u32, status::INVALID_ARGUMENT),
        (1, status::INVALID_STATE),
        (0x3a, status::INVALID_STATE),
        (0x3b, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, count);
        assert_eq!(dispatch(CMD_DEV_GR_1110, &mut b), Some(want));
    }
}

#[test]
fn gpu_basic_and_bitmask_handlers() {
    // CMD_GPU_0112
    assert_eq!(
        dispatch(CMD_GPU_0112, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (mask, want) in [
        (0u32, status::INVALID_POINTER),
        (0xe0ff_fffe, status::INVALID_POINTER),
        (0x0000_0001, status::OK),
        (0x0100_0000, status::OK),
        (0x1000_0000, status::OK),
        (0x1f00_0001, status::OK),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, mask);
        assert_eq!(dispatch(CMD_GPU_0112, &mut b), Some(want));
    }

    // CMD_GPU_0124
    assert_eq!(
        dispatch(CMD_GPU_0124, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (eng, want) in [
        (0u32, status::INVALID_ARGUMENT),
        (0xffff_ffff, status::INVALID_ARGUMENT),
        (1, status::INVALID_POINTER),
        (0x1234, status::INVALID_POINTER),
    ] {
        let mut b = [0u8; 16];
        put_u32(&mut b, 0, eng);
        assert_eq!(dispatch(CMD_GPU_0124, &mut b), Some(want));
    }

    // CMD_GPU_013B
    assert_eq!(
        dispatch(CMD_GPU_013B, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    put_u32(&mut b4, 0, 1);
    assert_eq!(dispatch(CMD_GPU_013B, &mut b4), Some(status::NOT_SUPPORTED));
    put_u32(&mut b4, 0, 2);
    assert_eq!(
        dispatch(CMD_GPU_013B, &mut b4),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_GPU_0147
    assert_eq!(
        dispatch(CMD_GPU_0147, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0xaa; 16];
    put_u32(&mut b16, 0, 1);
    assert_eq!(
        dispatch(CMD_GPU_0147, &mut b16),
        Some(status::NOT_SUPPORTED)
    );
    assert_eq!(get_u32(&b16, 12), 0);
    assert_eq!(&b16[4..12], &[0xaa; 8]);
    put_u32(&mut b16, 0, 0);
    put_u32(&mut b16, 12, 0xdead_beef);
    assert_eq!(
        dispatch(CMD_GPU_0147, &mut b16),
        Some(status::INVALID_ARGUMENT)
    );
    assert_eq!(get_u32(&b16, 12), 0);

    // CMD_GPU_014D
    assert_eq!(
        dispatch(CMD_GPU_014D, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_ARGUMENT),
        (1, status::NOT_SUPPORTED),
        (5, status::NOT_SUPPORTED),
        (6, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_GPU_014D, &mut b), Some(want));
    }
}

#[test]
fn gpu_field_writers_and_zero_checks() {
    // CMD_GPU_015B
    assert_eq!(
        dispatch(CMD_GPU_015B, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b = [0x55u8; 4];
    assert_eq!(dispatch(CMD_GPU_015B, &mut b), Some(status::OK));
    assert_eq!(b, [0, 0x55, 0x55, 0x55]);

    // CMD_GPU_0162
    assert_eq!(
        dispatch(CMD_GPU_0162, &mut [0u8; 17]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b18 = [0x77u8; 18];
    assert_eq!(dispatch(CMD_GPU_0162, &mut b18), Some(status::OK));
    assert_eq!(b18[0], 0);
    assert_eq!(&b18[1..17], &[0x77u8; 16]);
    assert_eq!(b18[17], 1);

    // CMD_GPU_018C
    assert_eq!(
        dispatch(CMD_GPU_018C, &mut [0u8; 19]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b24 = [0xffu8; 24];
    assert_eq!(dispatch(CMD_GPU_018C, &mut b24), Some(status::OK));
    assert_eq!(get_u32(&b24, 0), 2);
    assert_eq!(&b24[4..20], &[0u8; 16]);
    assert_eq!(&b24[20..24], &[0xffu8; 4]);

    // CMD_GPU_019B and CMD_GPU_01AF
    for cmd in [CMD_GPU_019B, CMD_GPU_01AF] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut buf = [0xeeu8; 8];
        assert_eq!(dispatch(cmd, &mut buf), Some(status::OK));
        assert_eq!(get_u32(&buf, 0), 0);
        assert_eq!(&buf[4..8], &[0xeeu8; 4]);
    }

    // CMD_GPU_0194 and CMD_FB_133B
    for cmd in [CMD_GPU_0194, CMD_FB_133B] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut buf = [0u8; 4];
        assert_eq!(dispatch(cmd, &mut buf), Some(status::NOT_SUPPORTED));
        put_u32(&mut buf, 0, 1);
        assert_eq!(dispatch(cmd, &mut buf), Some(status::INVALID_ARGUMENT));
    }

    // CMD_FB_1320
    assert_eq!(
        dispatch(CMD_FB_1320, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0x99u8; 8];
    assert_eq!(dispatch(CMD_FB_1320, &mut b8), Some(status::NOT_SUPPORTED));
    assert_eq!(get_u32(&b8, 0), 0);
    assert_eq!(&b8[4..8], &[0x99u8; 4]);
}

#[test]
fn gpu_0182_and_018e_array_handlers() {
    // CMD_GPU_0182
    assert_eq!(
        dispatch(CMD_GPU_0182, &mut vec![0u8; 563]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b = vec![0xaa; 564];
    put_u32(&mut b, 0, 0);
    assert_eq!(
        dispatch(CMD_GPU_0182, &mut b),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b, 0, 33);
    assert_eq!(
        dispatch(CMD_GPU_0182, &mut b),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b, 0, 3);
    assert_eq!(dispatch(CMD_GPU_0182, &mut b), Some(status::OK));
    for i in 0..3 {
        assert_eq!(get_u32(&b, 8 + i * 16), 0);
    }
    assert_eq!(get_u32(&b, 8 + 3 * 16), 0xaaaa_aaaa);

    put_u32(&mut b, 0, 32);
    assert_eq!(dispatch(CMD_GPU_0182, &mut b), Some(status::OK));
    for i in 0..32 {
        assert_eq!(get_u32(&b, 8 + i * 16), 0);
    }

    // CMD_GPU_018E
    assert_eq!(
        dispatch(CMD_GPU_018E, &mut vec![0u8; 14407]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut big = vec![0xcc; 14408];
    put_u32(&mut big, 0, 0);
    assert_eq!(
        dispatch(CMD_GPU_018E, &mut big),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut big, 0, 201);
    assert_eq!(
        dispatch(CMD_GPU_018E, &mut big),
        Some(status::INVALID_ARGUMENT)
    );

    // count = 2: entry 0 has u32@12 == 0 (clears 24..72), entry 1 has u32@12 != 0 (preserves 24..72)
    put_u32(&mut big, 0, 2);
    put_u32(&mut big, 12, 0);
    put_u32(&mut big, 72 + 12, 7);
    assert_eq!(dispatch(CMD_GPU_018E, &mut big), Some(status::OK));

    assert_eq!(get_u32(&big, 16), 0x1f);
    assert_eq!(&big[24..72], &[0u8; 48]);
    assert_eq!(get_u32(&big, 72), 0xffff_ffff);
    assert_eq!(get_u32(&big, 76), 0xffff_ffff);

    assert_eq!(get_u32(&big, 72 + 16), 0x1f);
    assert_eq!(&big[72 + 24..72 + 72], &[0xccu8; 48]);
    assert_eq!(get_u32(&big, 144), 0xffff_ffff);
    assert_eq!(get_u32(&big, 148), 0xffff_ffff);

    // Max count = 200 stays within 14408 bytes without out-of-bounds access.
    put_u32(&mut big, 0, 200);
    assert_eq!(dispatch(CMD_GPU_018E, &mut big), Some(status::OK));
    assert_eq!(get_u32(&big, 199 * 72 + 76), 0xffff_ffff);
    assert_eq!(get_u32(&big, 199 * 72 + 16), 0x1f);
}

#[test]
fn internal_handlers() {
    // CMD_INTERNAL_0A42
    assert_eq!(
        dispatch(CMD_INTERNAL_0A42, &mut [0u8; 1]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (bytes, want) in [
        ([0u8, 0], status::OK),
        ([0, 1], status::OK),
        ([1, 0], status::OK),
        ([1, 1], status::INVALID_ARGUMENT),
        ([2, 1], status::OK),
    ] {
        let mut b = bytes;
        assert_eq!(dispatch(CMD_INTERNAL_0A42, &mut b), Some(want));
    }

    // CMD_INTERNAL_0A91
    assert_eq!(
        dispatch(CMD_INTERNAL_0A91, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0u8; 8];
    put_u32(&mut b8, 0, 0x1234_5678);
    assert_eq!(dispatch(CMD_INTERNAL_0A91, &mut b8), Some(status::OK));
    put_u32(&mut b8, 4, 1);
    assert_eq!(
        dispatch(CMD_INTERNAL_0A91, &mut b8),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_INTERNAL_0AB3
    assert_eq!(
        dispatch(CMD_INTERNAL_0AB3, &mut [0u8; 143]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b144 = vec![0u8; 144];
    for i in 0..9 {
        // Non-zero bytes in the second u64 of each 16-byte stride are ignored.
        put_u64(&mut b144, i * 16 + 8, 0xdead_beef_cafe_babe);
    }
    assert_eq!(
        dispatch(CMD_INTERNAL_0AB3, &mut b144),
        Some(status::INVALID_STATE)
    );
    for i in 0..9 {
        let mut case = vec![0u8; 144];
        put_u64(&mut case, i * 16, 1);
        assert_eq!(
            dispatch(CMD_INTERNAL_0AB3, &mut case),
            Some(status::INVALID_OBJECT)
        );
    }

    // CMD_INTERNAL_0ADC
    assert_eq!(
        dispatch(CMD_INTERNAL_0ADC, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b24 = [0xdd; 24];
    assert_eq!(
        dispatch(CMD_INTERNAL_0ADC, &mut b24),
        Some(status::NOT_SUPPORTED)
    );
    assert_eq!(&b24[0..8], &[0xdd; 8]);
    assert_eq!(b24[8], 0);
    assert_eq!(&b24[9..12], &[0xdd; 3]);
    assert_eq!(get_u32(&b24, 12), 0);
    assert_eq!(b24[16], 0);
    assert_eq!(&b24[17..20], &[0xdd; 3]);
    assert_eq!(get_u32(&b24, 20), 0);

    // CMD_INTERNAL_0AFE
    assert_eq!(
        dispatch(CMD_INTERNAL_0AFE, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b1 = [0u8; 1];
    assert_eq!(dispatch(CMD_INTERNAL_0AFE, &mut b1), Some(status::OK));
    b1[0] = 1;
    assert_eq!(
        dispatch(CMD_INTERNAL_0AFE, &mut b1),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_INTERNAL_0AFF
    assert_eq!(
        dispatch(CMD_INTERNAL_0AFF, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0u8; 8];
    assert_eq!(dispatch(CMD_INTERNAL_0AFF, &mut b8), Some(status::OK));
    put_u64(&mut b8, 0, 1u64 << 63);
    assert_eq!(
        dispatch(CMD_INTERNAL_0AFF, &mut b8),
        Some(status::INVALID_STATE)
    );
}

#[test]
fn one_fb_region_populates_entries_and_preserves_padding() {
    assert_eq!(
        one_fb_region(&mut vec![0u8; 0x387], 0, 0xfff, 8),
        status::INVALID_PARAM_STRUCT
    );

    let mut buf = vec![0xaa; 0x388];
    let first = 0x0010_0000_0000u64;
    let last = 0x0013_ffff_ffffu64;
    let perf = 32u32;
    assert_eq!(one_fb_region(&mut buf, first, last, perf), status::OK);

    assert_eq!(get_u32(&buf, 0), 1);
    assert_eq!(&buf[4..8], &[0xaa; 4]);

    let e0 = &buf[8..8 + 0x38];
    assert_eq!(get_u64(e0, 0), first);
    assert_eq!(get_u64(e0, 8), last);
    assert_eq!(get_u64(e0, 0x10), 0);
    assert_eq!(get_u32(e0, 0x18), perf);
    assert_eq!(get_u16(e0, 0x1c), 0x0101);
    assert_eq!(e0[0x1e], 0);
    assert_eq!(&e0[0x1f..0x31], &[0u8; 18]);
    assert_eq!(&e0[0x31..0x38], &[0xaa; 7]);

    for idx in 1..16 {
        let e = &buf[8 + idx * 0x38..8 + (idx + 1) * 0x38];
        assert_eq!(get_u64(e, 0), 0);
        assert_eq!(get_u64(e, 8), 0);
        assert_eq!(get_u64(e, 0x10), 0);
        assert_eq!(get_u32(e, 0x18), 0);
        assert_eq!(get_u16(e, 0x1c), 0);
        assert_eq!(e[0x1e], 0);
        assert_eq!(&e[0x1f..0x31], &[1u8; 18]);
        assert_eq!(&e[0x31..0x38], &[0xaa; 7]);
    }
}

#[test]
fn gpio_cipher_fb_dma_pmgr_lpwr_bif_handlers() {
    // CMD_GPIO_0610
    assert_eq!(
        dispatch(CMD_GPIO_0610, &mut [0u8; 39]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (w0, w1, want) in [
        (0u32, 0u32, status::UNKNOWN_ESCAPE),
        (0xffff_ffff, 0, status::INVALID_ARGUMENT),
        (0xffff_ffff, 1, status::INVALID_ARGUMENT),
        (0, 1, status::STATE_IN_USE),
        (1, 0, status::STATE_IN_USE),
    ] {
        let mut b = [0u8; 40];
        put_u32(&mut b, 0, w0);
        put_u32(&mut b, 4, w1);
        assert_eq!(dispatch(CMD_GPIO_0610, &mut b), Some(want));
    }

    // CMD_CIPHER_0906
    assert_eq!(
        dispatch(CMD_CIPHER_0906, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(dispatch(CMD_CIPHER_0906, &mut b4), Some(status::OK));
    assert_eq!(get_u32(&b4, 0), 1);
    assert_eq!(
        dispatch(CMD_CIPHER_0906, &mut b4),
        Some(status::INVALID_ARGUMENT)
    );
    assert_eq!(get_u32(&b4, 0), 1);

    // CMD_FB_1336
    assert_eq!(
        dispatch(CMD_FB_1336, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0u8; 16];
    put_u64(&mut b16, 0, 0x1111_2222);
    assert_eq!(dispatch(CMD_FB_1336, &mut b16), Some(status::OK));
    put_u64(&mut b16, 8, 1);
    assert_eq!(
        dispatch(CMD_FB_1336, &mut b16),
        Some(status::INVALID_POINTER)
    );

    // CMD_DMA_2503
    assert_eq!(
        dispatch(CMD_DMA_2503, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (cnt, want) in [
        (0u32, status::OK),
        (1, status::INVALID_ARGUMENT),
        (0x100, status::INVALID_ARGUMENT),
        (0x101, status::INVALID_PARAM_STRUCT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, cnt);
        assert_eq!(dispatch(CMD_DMA_2503, &mut b), Some(want));
    }

    // CMD_PMGR26_2609
    assert_eq!(
        dispatch(CMD_PMGR26_2609, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xeeu8; 8];
    assert_eq!(dispatch(CMD_PMGR26_2609, &mut b8), Some(status::OK));
    assert_eq!(get_u32(&b8, 0), 0);
    assert_eq!(b8[4], 2);
    assert_eq!(&b8[5..8], &[0xee; 3]);

    // CMD_LPWR_2801
    assert_eq!(
        dispatch(CMD_LPWR_2801, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::OK),
        (1, status::NOT_SUPPORTED),
        (2, status::OK),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_LPWR_2801, &mut b), Some(want));
    }

    // CMD_BIF3B_3B01 and CMD_BIF3B_3B02
    for cmd in [CMD_BIF3B_3B01, CMD_BIF3B_3B02] {
        assert_eq!(
            dispatch(cmd, &mut vec![0u8; 267]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut b = vec![0u8; 268];
        put_u32(&mut b, 0, 1);
        put_u32(&mut b, 0x104, 0x1234);
        put_u32(&mut b, 0x108, 0x99);
        assert_eq!(dispatch(cmd, &mut b), Some(status::OK));
        assert_eq!(get_u32(&b, 0x104), 0x1234);

        put_u32(&mut b, 0, 0);
        put_u32(&mut b, 0x108, 0x21);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_ARGUMENT));
        assert_eq!(get_u32(&b, 0x104), 0x1234);

        put_u32(&mut b, 0x108, 0x20);
        assert_eq!(dispatch(cmd, &mut b), Some(status::NOT_SUPPORTED));
        assert_eq!(get_u32(&b, 0x104), 0x56);
    }
}

#[test]
fn ce_and_hshub_handlers() {
    // CMD_CE_2A12
    assert_eq!(
        dispatch(CMD_CE_2A12, &mut [0u8; 4]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xbb; 8];
    assert_eq!(dispatch(CMD_CE_2A12, &mut b8), Some(status::OK));
    assert_eq!(&b8[0..4], &[0xbb; 4]);
    assert_eq!(b8[4], 0);
    assert_eq!(&b8[5..8], &[0xbb; 3]);

    // CMD_CE_2A02: GV100 LCE 0..7 PCE masks and bounds
    assert_eq!(
        dispatch(CMD_CE_2A02, &mut [0u8; 7]),
        Some(status::INVALID_ARGUMENT)
    );
    for invalid_eng in [0u32, 8, 29, u32::MAX] {
        let mut b = [0u8; 8];
        put_u32(&mut b, 0, invalid_eng);
        assert_eq!(
            dispatch(CMD_CE_2A02, &mut b),
            Some(status::INVALID_ARGUMENT)
        );
    }
    let expected_masks = [0x0cu32, 0x30, 0x01, 0x102, 0x0c, 0x30, 0x40, 0x80];
    for (lce, want_mask) in expected_masks.iter().enumerate() {
        let mut b = [0xffu8; 8];
        put_u32(&mut b, 0, 9 + lce as u32);
        assert_eq!(dispatch(CMD_CE_2A02, &mut b), Some(status::OK));
        assert_eq!(get_u32(&b, 4), *want_mask);
    }
    for unsupported_eng in [17u32, 28] {
        let mut b = [0u8; 8];
        put_u32(&mut b, 0, unsupported_eng);
        assert_eq!(dispatch(CMD_CE_2A02, &mut b), Some(status::NOT_SUPPORTED));
    }

    // CMD_HSHUB_3D01 and CMD_HSHUB_3D02
    for cmd in [CMD_HSHUB_3D01, CMD_HSHUB_3D02] {
        assert_eq!(dispatch(cmd, &mut [0u8; 3]), Some(status::INVALID_ARGUMENT));
        for (action, want) in [
            (0u32, status::INVALID_ARGUMENT),
            (1, status::OK),
            (2, status::OK),
            (3, status::INVALID_ARGUMENT),
            (0xaaaa_aaaa, status::INVALID_ARGUMENT),
        ] {
            let mut b = [0u8; 4];
            put_u32(&mut b, 0, action);
            assert_eq!(dispatch(cmd, &mut b), Some(want));
        }
    }
}

#[test]
fn nvlink_handlers() {
    // CMD_NVLINK_3003
    assert_eq!(
        dispatch(CMD_NVLINK_3003, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b28 = [0xaa; 28];
    assert_eq!(dispatch(CMD_NVLINK_3003, &mut b28), Some(status::OK));
    assert_eq!(get_u32(&b28, 0), 0);
    assert_eq!(&b28[4..8], &[0xaa; 4]);
    assert_eq!(&b28[8..24], &[0u8; 16]);
    assert_eq!(&b28[24..28], &[0xaa; 4]);

    // CMD_NVLINK_3011
    assert_eq!(
        dispatch(CMD_NVLINK_3011, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0u8; 16];
    assert_eq!(dispatch(CMD_NVLINK_3011, &mut b16), Some(NvStatus(0x2)));
    put_u32(&mut b16, 0, 0xffff_ffff);
    assert_eq!(
        dispatch(CMD_NVLINK_3011, &mut b16),
        Some(status::INVALID_ARGUMENT)
    );

    // CMD_NVLINK_3004 / 3005 / 3015
    for cmd in [CMD_NVLINK_3004, CMD_NVLINK_3005, CMD_NVLINK_3015] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut b = [0u8; 4];
        assert_eq!(dispatch(cmd, &mut b), Some(status::OK));
        put_u32(&mut b, 0, 1);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_ARGUMENT));
    }

    // CMD_NVLINK_3050 / 3051 / 3081 / 3082
    for cmd in [
        CMD_NVLINK_3050,
        CMD_NVLINK_3051,
        CMD_NVLINK_3081,
        CMD_NVLINK_3082,
    ] {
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

    // CMD_NVLINK_3039
    assert_eq!(
        dispatch(CMD_NVLINK_3039, &mut [0u8; 0xa9]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b = vec![0xee; 0xb0];
    assert_eq!(dispatch(CMD_NVLINK_3039, &mut b), Some(status::OK));
    assert_eq!(&b[0..0x60], &[0xee; 0x60]);
    assert_eq!(get_u32(&b, 0x60), 0);
    assert_eq!(&b[0x64..0x68], &[0xee; 4]);
    assert_eq!(b[0x68], 1);
    assert_eq!(&b[0x69..0x70], &[0xee; 7]);
    assert_eq!(get_u64(&b, 0x70), 0);
    assert_eq!(get_u64(&b, 0x78), 0);
    assert_eq!(b[0x80], 1);
    assert_eq!(&b[0x81..0x88], &[0xee; 7]);
    assert_eq!(get_u64(&b, 0x88), 0);
    assert_eq!(get_u32(&b, 0x90), 0);
    assert_eq!(&b[0x94..0x98], &[0xee; 4]);
    assert_eq!(b[0x98], 1);
    assert_eq!(&b[0x99..0xa0], &[0xee; 7]);
    assert_eq!(get_u64(&b, 0xa0), 0);
    assert_eq!(b[0xa8], 0);
    assert_eq!(b[0xa9], 0);
    assert_eq!(&b[0xaa..0xb0], &[0xee; 6]);

    // CMD_NVLINK_303E
    assert_eq!(
        dispatch(CMD_NVLINK_303E, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0u8; 8];
    put_u32(&mut b8, 0, 0x5000);
    put_u32(&mut b8, 4, u32::MAX);
    assert_eq!(dispatch(CMD_NVLINK_303E, &mut b8), Some(status::OK));
    put_u32(&mut b8, 4, 0);
    put_u32(&mut b8, 0, 0x2000);
    assert_eq!(
        dispatch(CMD_NVLINK_303E, &mut b8),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b8, 0, 0x1fff);
    assert_eq!(
        dispatch(CMD_NVLINK_303E, &mut b8),
        Some(status::NOT_SUPPORTED)
    );
}

#[test]
fn zero_and_return_and_constant_status_dispatch_table() {
    // zero_and_return arms
    for (cmd, len, want) in [
        (CMD_NVLINK_3010, 84usize, status::OK),
        (CMD_INTERNAL_0AAF, 3, status::OK),
        (CMD_FB_1357, 4, status::NOT_SUPPORTED),
        (CMD_GPU_01B0, 1284, status::OK),
        (CMD_GPU_017C, 13316, status::OK),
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
            &[CMD_CE_2A08, CMD_CE_2A09, CMD_CE_2A0E, CMD_CE_2A0F],
            status::INSUFFICIENT_RESOURCES,
        ),
        (
            &[
                CMD_DEV_GR_1102,
                CMD_GPU_013D,
                CMD_GPIO_0620,
                CMD_INTERNAL_0A1D,
                CMD_INTERNAL_0A4E,
                CMD_INTERNAL_0A64,
                CMD_INTERNAL_0ACD,
                CMD_INTERNAL_0AD9,
                CMD_RC_2204,
                CMD_CE_2A07,
                CMD_CE_2A0C,
                CMD_FIFO_3101,
                CMD_FIFO_3118,
            ],
            status::INVALID_ARGUMENT,
        ),
        (&[CMD_GR_1124], status::INVALID_PARAMETER),
        (
            &[CMD_INTERNAL_0ACE, CMD_INTERNAL_0ACF],
            status::INVALID_POINTER,
        ),
        (
            &[
                CMD_INTERNAL_0A1B,
                CMD_INTERNAL_0A79,
                CMD_INTERNAL_0A88,
                CMD_INTERNAL_0A8A,
                CMD_INTERNAL_0A8B,
                CMD_INTERNAL_0A8C,
                CMD_INTERNAL_0A8D,
                CMD_GR_1123,
                CMD_GR12_1213,
                CMD_GR12_121E,
                CMD_GR12_122D,
                CMD_GR12_1230,
                CMD_GR12_1239,
                CMD_GR12_123C,
                CMD_GR12_123D,
            ],
            status::INVALID_STATE,
        ),
        (
            &[
                CMD_DEV_CIPHER_1204,
                CMD_DEV_DMA_1815,
                CMD_GPU_0149,
                CMD_GPU_0164,
                CMD_GPU_0185,
                CMD_GPU_0186,
                CMD_GPU_0187,
                CMD_GPU_0191,
                CMD_GPU_0197,
                CMD_I2C_0522,
                CMD_INTERNAL_0A76,
                CMD_INTERNAL_0A77,
                CMD_INTERNAL_0AA3,
                CMD_INTERNAL_0AA5,
                CMD_INTERNAL_0AA8,
                CMD_INTERNAL_0AAA,
                CMD_INTERNAL_0AE1,
                CMD_INTERNAL_0AE2,
                CMD_INTERNAL_0AED,
                CMD_GR_1118,
                CMD_GR12_1206,
                CMD_BUS_1825,
                CMD_NVD_2300,
                CMD_NVD_2301,
                CMD_NVD_2302,
                CMD_NVD_2303,
                CMD_NVLINK_3009,
                CMD_NVLINK_3018,
                CMD_NVLINK_303C,
                CMD_NVLINK_303D,
                CMD_NVLINK_3052,
                CMD_FIFO_3120,
                CMD_FIFO_3122,
                CMD_FIFO_3123,
                CMD_FIFO_3126,
                CMD_FIFO_3127,
                CMD_FIFO_3128,
                CMD_FIFO_3129,
                CMD_FIFO_3130,
                CMD_ECC_3402,
                CMD_ECC_3406,
                CMD_NVJPG_3504,
            ],
            status::NOT_SUPPORTED,
        ),
        (
            &[
                CMD_INTERNAL_0A7F,
                CMD_INTERNAL_0AB1,
                CMD_NVD24_240B,
                CMD_FLA_270C,
                CMD_CE_2A0B,
                CMD_NVLINK_303F,
            ],
            status::OK,
        ),
    ];

    for &(cmds, want) in groups {
        for &cmd in cmds {
            assert_eq!(dispatch(cmd, &mut []), Some(want), "cmd={cmd:#010x}");
        }
    }

    // Unhandled / out-of-batch commands return None.
    for unknown in [
        0x0000_0000u32,
        0xffff_ffff,
        CMD_DEV_FB_1301,
        CMD_DEV_HOST_1401,
        CMD_DEV_FIFO_1701,
        CMD_GPU_0123,
        CMD_GPU_016E,
    ] {
        assert_eq!(dispatch(unknown, &mut []), None, "cmd={unknown:#010x}");
    }
}
