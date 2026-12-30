extern crate std;

use super::*;
use crate::le::idx::{put_u16, put_u32, put_u64, u16 as get_u16, u32 as get_u32};
use std::vec;

#[test]
fn root_handlers_batch1() {
    // CMD_ROOT_0102
    assert_eq!(
        dispatch(CMD_ROOT_0102, &mut [0u8; 107]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b108 = vec![0xaa; 108];
    assert_eq!(dispatch(CMD_ROOT_0102, &mut b108), Some(status::OK));
    assert!(b108[0..93].iter().all(|&x| x == 0));
    assert_eq!(&b108[93..96], &[0xaa; 3]);
    assert!(b108[96..101].iter().all(|&x| x == 0));
    assert_eq!(&b108[101..104], &[0xaa; 3]);
    assert!(b108[104..108].iter().all(|&x| x == 0));

    // CMD_ROOT_0104
    assert_eq!(
        dispatch(CMD_ROOT_0104, &mut [0u8; 151]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b152 = vec![0x55; 152];
    assert_eq!(dispatch(CMD_ROOT_0104, &mut b152), Some(status::OK));
    assert_eq!(&b152[0..16], &[0xff; 16]);
    assert_eq!(&b152[16..20], &[0u8; 4]);
    for base in [20usize, 52, 84, 116] {
        assert_eq!(&b152[base..base + 8], b"Unknown\0");
    }
    assert_eq!(&b152[148..152], &[0u8; 4]);

    // CMD_ROOT_0106
    assert_eq!(
        dispatch(CMD_ROOT_0106, &mut vec![0u8; 863]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b864 = vec![0xee; 864];
    assert_eq!(dispatch(CMD_ROOT_0106, &mut b864), Some(status::OK));
    for i in 0..3 {
        let base = i * 0x120;
        assert_eq!(get_u32(&b864, base), 0);
        assert_eq!(get_u32(&b864, base + 4), 0);
        assert_eq!(b864[base + 8], 0);
        assert_eq!(b864[base + 9], 0xee);
        assert_eq!(get_u32(&b864, base + 0x10c), 0);
        assert_eq!(b864[base + 0x110], 0xee);
    }

    // CMD_ROOT_0108
    assert_eq!(
        dispatch(CMD_ROOT_0108, &mut [0u8; 131]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b132 = vec![0xdd; 132];
    assert_eq!(dispatch(CMD_ROOT_0108, &mut b132), Some(status::OK));
    let expected: [u32; 18] = [
        0x0011, 0x900e, 0x000f, 0x00f1, 0x0020, 0x90cd, 0x503b, 0x0060, 0x0080, 0x30f1, 0x90ce,
        0x00e0, 0x00f9, 0x00fb, 0x00fd, 0xc639, 0xc640, 0xcb33,
    ];
    for (i, &cls) in expected.iter().enumerate() {
        assert_eq!(get_u32(&b132, i * 4), cls);
    }
    assert!(b132[72..132].iter().all(|&x| x == 0));

    // CMD_ROOT_0110
    assert_eq!(
        dispatch(CMD_ROOT_0110, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_REQUEST),
        (1, status::OK),
        (2, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_ROOT_0110, &mut b), Some(want));
    }

    // CMD_ROOT_011A
    assert_eq!(
        dispatch(CMD_ROOT_011A, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b24 = [0xaa; 24];
    assert_eq!(
        dispatch(CMD_ROOT_011A, &mut b24),
        Some(status::INVALID_ARGUMENT)
    );
    assert_eq!(get_u32(&b24, 16), 0);

    // CMD_ROOT_011B
    assert_eq!(
        dispatch(CMD_ROOT_011B, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (ptr, sz, want) in [
        (0u64, 8000u32, status::INVALID_ARGUMENT),
        (0x1000, 3999, NvStatus(0x2)),
        (0x1000, 4000, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 24];
        put_u64(&mut b, 8, ptr);
        put_u32(&mut b, 16, sz);
        assert_eq!(dispatch(CMD_ROOT_011B, &mut b), Some(want));
        assert_eq!(get_u32(&b, 16), 0);
    }

    // CMD_ROOT_0124
    assert_eq!(
        dispatch(CMD_ROOT_0124, &mut vec![0u8; 2047]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b2048 = vec![0x33; 2048];
    assert_eq!(dispatch(CMD_ROOT_0124, &mut b2048), Some(status::OK));
    for i in 0..128 {
        assert_eq!(get_u32(&b2048, i * 16), u32::MAX);
        assert_eq!(&b2048[i * 16 + 4..i * 16 + 16], &[0x33; 12]);
    }

    // CMD_ROOT_0135
    assert_eq!(
        dispatch(CMD_ROOT_0135, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b1 = [0u8; 1];
    assert_eq!(dispatch(CMD_ROOT_0135, &mut b1), Some(status::OK));
    assert_eq!(b1[0], 5);

    // CMD_ROOT_0137
    assert_eq!(
        dispatch(CMD_ROOT_0137, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0xcc; 16];
    assert_eq!(dispatch(CMD_ROOT_0137, &mut b16), Some(status::OK));
    assert_eq!(get_u16(&b16, 0), 1);
    assert_eq!(get_u16(&b16, 2), 0x12);
    assert_eq!(get_u16(&b16, 4), 1);
    assert_eq!(get_u16(&b16, 6), 0x1a);
    assert_eq!(&b16[8..16], &[0u8; 8]);

    // CMD_ROOT_013D
    assert_eq!(
        dispatch(CMD_ROOT_013D, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0xbb; 16];
    assert_eq!(dispatch(CMD_ROOT_013D, &mut b16), Some(status::OK));
    assert_eq!(&b16[0..4], &[0u8; 4]);
    assert_eq!(&b16[4..8], &[0xbb; 4]);
    assert_eq!(&b16[8..16], &[0u8; 8]);

    // CMD_ROOT_013F
    assert_eq!(
        dispatch(CMD_ROOT_013F, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xaa; 8];
    put_u32(&mut b8, 0, 0);
    assert_eq!(dispatch(CMD_ROOT_013F, &mut b8), Some(status::OK));
    assert_eq!(get_u32(&b8, 4), 1);
    let mut b8 = [0xaa; 8];
    put_u32(&mut b8, 0, 1);
    assert_eq!(dispatch(CMD_ROOT_013F, &mut b8), Some(status::OK));
    assert_eq!(get_u32(&b8, 4), 0xaaaa_aaaa);
    put_u32(&mut b8, 0, 2);
    assert_eq!(
        dispatch(CMD_ROOT_013F, &mut b8),
        Some(status::INVALID_ARGUMENT)
    );
}

#[test]
fn root_handlers_batch2() {
    // CMD_ROOT_0141
    assert_eq!(
        dispatch(CMD_ROOT_0141, &mut [0u8; 135]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b136 = vec![0xaa; 136];
    put_u32(&mut b136, 0, 17);
    assert_eq!(
        dispatch(CMD_ROOT_0141, &mut b136),
        Some(status::INVALID_REQUEST)
    );
    put_u32(&mut b136, 0, 3);
    assert_eq!(dispatch(CMD_ROOT_0141, &mut b136), Some(status::OK));
    assert_eq!(get_u32(&b136, 4), 0);
    for i in 0..3 {
        assert_eq!(get_u32(&b136, 8 + i * 8 + 4), 0x8000_0000);
    }
    assert_eq!(get_u32(&b136, 8 + 3 * 8 + 4), 0xaaaa_aaaa);

    // CMD_ROOT_0146 and CMD_ROOT_0147
    for cmd in [CMD_ROOT_0146, CMD_ROOT_0147] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 147]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut b = vec![0xee; 148];
        put_u32(&mut b, 4, 4);
        assert_eq!(dispatch(cmd, &mut b), Some(status::NOT_SUPPORTED));
        put_u32(&mut b, 4, 3);
        assert_eq!(dispatch(cmd, &mut b), Some(status::OK));
        assert_eq!(&b[0..4], &[0xee; 4]);
        assert!(b[0x14..0x94].iter().all(|&x| x == 0));
    }

    // CMD_ROOT_0203
    assert_eq!(
        dispatch(CMD_ROOT_0203, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0u8; 8];
    assert_eq!(
        dispatch(CMD_ROOT_0203, &mut b8),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b8, 0, u32::MAX);
    assert_eq!(
        dispatch(CMD_ROOT_0203, &mut b8),
        Some(status::INVALID_STATE)
    );

    // CMD_ROOT_0204
    assert_eq!(
        dispatch(CMD_ROOT_0204, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(dispatch(CMD_ROOT_0204, &mut b4), Some(status::OK));
    assert_eq!(get_u32(&b4, 0), 1);

    // CMD_ROOT_0210
    assert_eq!(
        dispatch(CMD_ROOT_0210, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b24 = [0u8; 24];
    put_u32(&mut b24, 4, 9);
    assert_eq!(dispatch(CMD_ROOT_0210, &mut b24), Some(status::OK));
    assert_eq!(get_u32(&b24, 0), 1);
    assert_eq!(get_u32(&b24, 4), 0);

    let mut b24 = [0u8; 24];
    put_u32(&mut b24, 4, 1);
    put_u64(&mut b24, 8, 0x1000);
    assert_eq!(
        dispatch(CMD_ROOT_0210, &mut b24),
        Some(status::INVALID_ARGUMENT)
    );
    assert_eq!(get_u32(&b24, 0), 1);

    let mut b24 = [0u8; 24];
    put_u64(&mut b24, 8, 0x1000);
    assert_eq!(dispatch(CMD_ROOT_0210, &mut b24), Some(status::OK));
    assert_eq!(get_u32(&b24, 0), 1);

    // CMD_ROOT_0213 and CMD_ROOT_0489
    for cmd in [CMD_ROOT_0213, CMD_ROOT_0489] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 3]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut b = [0u8; 4];
        assert_eq!(dispatch(cmd, &mut b), Some(status::OK));
        put_u32(&mut b, 0, 1);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_ARGUMENT));
    }

    // CMD_ROOT_0217
    assert_eq!(
        dispatch(CMD_ROOT_0217, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b24 = [0u8; 24];
    put_u32(&mut b24, 0, 5);
    assert_eq!(dispatch(CMD_ROOT_0217, &mut b24), Some(status::OK));
    assert_eq!(get_u32(&b24, 0), 0);

    put_u64(&mut b24, 8, 0x2000);
    put_u32(&mut b24, 0, 1);
    assert_eq!(
        dispatch(CMD_ROOT_0217, &mut b24),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b24, 0, 0);
    assert_eq!(dispatch(CMD_ROOT_0217, &mut b24), Some(status::OK));

    // CMD_ROOT_021C
    assert_eq!(
        dispatch(CMD_ROOT_021C, &mut vec![0u8; 13323]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut big = vec![0x77; 13324];
    assert_eq!(dispatch(CMD_ROOT_021C, &mut big), Some(status::OK));
    assert_eq!(&big[0..4], &[0x77; 4]);
    assert!(big[4..13324].iter().all(|&x| x == 0));

    // CMD_ROOT_021D
    assert_eq!(
        dispatch(CMD_ROOT_021D, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0xcc; 16];
    assert_eq!(dispatch(CMD_ROOT_021D, &mut b16), Some(status::OK));
    assert_eq!(get_u32(&b16, 0), 1);
    assert_eq!(get_u32(&b16, 4), 0xcccc_cccc);
    assert_eq!(get_u32(&b16, 8), 0);
    assert_eq!(get_u32(&b16, 12), 0xcccc_cccc);

    // CMD_ROOT_0278, 0281, 0283, 0286, 0488, 0501, 0603, 0A02, 0D06, 3D05
    assert_eq!(
        dispatch(CMD_ROOT_0278, &mut [0u8; 11]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b12 = [0u8; 12];
    assert_eq!(
        dispatch(CMD_ROOT_0278, &mut b12),
        Some(status::INVALID_ARGUMENT)
    );
    put_u32(&mut b12, 4, 1);
    assert_eq!(
        dispatch(CMD_ROOT_0278, &mut b12),
        Some(status::NOT_SUPPORTED)
    );

    assert_eq!(
        dispatch(CMD_ROOT_0281, &mut [0u8; 31]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b32 = [0u8; 32];
    assert_eq!(
        dispatch(CMD_ROOT_0281, &mut b32),
        Some(status::INVALID_DEVICE)
    );
    put_u32(&mut b32, 0, u32::MAX);
    assert_eq!(
        dispatch(CMD_ROOT_0281, &mut b32),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_ROOT_0283, &mut [0u8; 47]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b48 = [0u8; 48];
    assert_eq!(dispatch(CMD_ROOT_0283, &mut b48), Some(status::OK));
    put_u32(&mut b48, 0, 1);
    assert_eq!(
        dispatch(CMD_ROOT_0283, &mut b48),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_ROOT_0286, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    assert_eq!(dispatch(CMD_ROOT_0286, &mut [0x84]), Some(status::OK));
    assert_eq!(
        dispatch(CMD_ROOT_0286, &mut [0x85]),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_ROOT_0488, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::OK),
        (2, status::OK),
        (3, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_ROOT_0488, &mut b), Some(want));
    }

    assert_eq!(
        dispatch(CMD_ROOT_0501, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::INVALID_STATE),
        (3, status::INVALID_STATE),
        (4, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 8];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_ROOT_0501, &mut b), Some(want));
    }

    assert_eq!(
        dispatch(CMD_ROOT_0603, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0xaa; 16];
    b16[8] = 3;
    assert_eq!(dispatch(CMD_ROOT_0603, &mut b16), Some(status::OK));
    assert_eq!(get_u32(&b16, 0), 0x000f_4242);
    assert_eq!(get_u32(&b16, 4), 0);
    b16[8] = 4;
    assert_eq!(
        dispatch(CMD_ROOT_0603, &mut b16),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_ROOT_0A02, &mut [0u8; 139]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (cnt, want) in [
        (0u32, status::OUT_OF_RANGE),
        (33, status::OUT_OF_RANGE),
        (1, status::OBJECT_NOT_FOUND),
        (32, status::OBJECT_NOT_FOUND),
    ] {
        let mut b = vec![0u8; 140];
        put_u32(&mut b, 0, cnt);
        assert_eq!(dispatch(CMD_ROOT_0A02, &mut b), Some(want));
        assert_eq!(get_u32(&b, 0x84), u32::MAX);
    }

    assert_eq!(
        dispatch(CMD_ROOT_0D06, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0u8; 16];
    put_u16(&mut b16, 12, 7);
    assert_eq!(
        dispatch(CMD_ROOT_0D06, &mut b16),
        Some(status::OBJECT_NOT_FOUND)
    );
    put_u16(&mut b16, 12, 8);
    assert_eq!(
        dispatch(CMD_ROOT_0D06, &mut b16),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_ROOT_3D05, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (w0, w16, b20, want) in [
        (1u32, 0u32, 0u8, status::OBJECT_NOT_FOUND),
        (1, 0, 1, status::INVALID_PARAMETER),
        (0, 0, 0, status::INVALID_PARAMETER),
        (1, u32::MAX, 0, status::INVALID_PARAMETER),
    ] {
        let mut b = [0u8; 24];
        put_u32(&mut b, 0, w0);
        put_u32(&mut b, 16, w16);
        b[20] = b20;
        assert_eq!(dispatch(CMD_ROOT_3D05, &mut b), Some(want));
    }
}

#[test]
fn dev_and_subdev_handlers() {
    // CMD_DEV_0201
    assert_eq!(
        dispatch(CMD_DEV_0201, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0u8; 16];
    assert_eq!(dispatch(CMD_DEV_0201, &mut b16), Some(status::OK));
    assert_eq!(get_u32(&b16, 0), 108);
    for (cnt, want) in [
        (0u32, status::INVALID_ARGUMENT),
        (109, status::INVALID_ARGUMENT),
        (1, status::INVALID_POINTER),
        (108, status::INVALID_POINTER),
    ] {
        let mut b = [0u8; 16];
        put_u32(&mut b, 0, cnt);
        put_u64(&mut b, 8, 0x4000);
        assert_eq!(dispatch(CMD_DEV_0201, &mut b), Some(want));
    }

    // CMD_DEV_0291
    assert_eq!(
        dispatch(CMD_DEV_0291, &mut [0u8; 79]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b80 = vec![0xaa; 80];
    assert_eq!(dispatch(CMD_DEV_0291, &mut b80), Some(status::OK));
    assert_eq!(b80[67], 0);
    assert_eq!(b80[66], 0xaa);
    assert_eq!(b80[68], 0xaa);

    // CMD_DEV_0293
    assert_eq!(
        dispatch(CMD_DEV_0293, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xee; 8];
    put_u32(&mut b8, 0, 0);
    assert_eq!(dispatch(CMD_DEV_0293, &mut b8), Some(status::OK));
    assert_eq!(get_u32(&b8, 4), 0x2000);
    put_u32(&mut b8, 0, 1);
    assert_eq!(
        dispatch(CMD_DEV_0293, &mut b8),
        Some(status::OBJECT_NOT_FOUND)
    );

    // CMD_DEV_1104
    assert_eq!(
        dispatch(CMD_DEV_1104, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (cnt, ptr, want) in [
        (1u32, 0u64, status::INVALID_ARGUMENT),
        (0, 0x1000, status::INVALID_ARGUMENT),
        (0x3b, 0x1000, status::INVALID_ARGUMENT),
        (1, 0x1000, status::INVALID_POINTER),
        (0x3a, 0x1000, status::INVALID_POINTER),
    ] {
        let mut b = [0u8; 16];
        put_u32(&mut b, 0, cnt);
        put_u64(&mut b, 8, ptr);
        assert_eq!(dispatch(CMD_DEV_1104, &mut b), Some(want));
    }

    // CMD_DEV_1306
    assert_eq!(
        dispatch(CMD_DEV_1306, &mut [0u8; 79]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b80 = vec![0x99; 80];
    assert_eq!(dispatch(CMD_DEV_1306, &mut b80), Some(status::OK));
    assert_eq!(b80[38], 2);
    assert!(b80[..38].iter().all(|&x| x == 0));
    assert!(b80[39..].iter().all(|&x| x == 0));

    // CMD_DEV_200A
    assert_eq!(
        dispatch(CMD_DEV_200A, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0u8; 8];
    assert_eq!(
        dispatch(CMD_DEV_200A, &mut b8),
        Some(status::INSUFFICIENT_PERMISSIONS)
    );
    put_u32(&mut b8, 0, 1);
    assert_eq!(
        dispatch(CMD_DEV_200A, &mut b8),
        Some(status::OBJECT_NOT_FOUND)
    );

    // CMD_SUBDEV_0125, 0155, 01A6, 01E6, 01E8, 0303, 0404, 0407
    assert_eq!(
        dispatch(CMD_SUBDEV_0125, &mut [0u8; 11]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b12 = [0u8; 12];
    assert_eq!(dispatch(CMD_SUBDEV_0125, &mut b12), Some(status::OK));
    put_u32(&mut b12, 0, 1);
    assert_eq!(
        dispatch(CMD_SUBDEV_0125, &mut b12),
        Some(status::OBJECT_NOT_FOUND)
    );

    assert_eq!(
        dispatch(CMD_SUBDEV_0155, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::NOT_SUPPORTED),
        (1, status::NOT_SUPPORTED),
        (2, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 8];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_SUBDEV_0155, &mut b), Some(want));
    }

    assert_eq!(
        dispatch(CMD_SUBDEV_01A6, &mut vec![0u8; 1831]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (w0, w12, want) in [
        (0u32, 0u32, status::INVALID_PARAM_STRUCT),
        (1, 0x33, status::INVALID_PARAM_STRUCT),
        (1, 0x32, status::INVALID_OBJECT_HANDLE),
    ] {
        let mut b = vec![0u8; 1832];
        put_u32(&mut b, 0, w0);
        put_u32(&mut b, 12, w12);
        assert_eq!(dispatch(CMD_SUBDEV_01A6, &mut b), Some(want));
    }

    assert_eq!(
        dispatch(CMD_SUBDEV_01E6, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(dispatch(CMD_SUBDEV_01E6, &mut b4), Some(status::OK));
    assert_eq!(get_u32(&b4, 0), 0x0b);

    assert_eq!(
        dispatch(CMD_SUBDEV_01E8, &mut [0u8; 31]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (w0, w4, want) in [
        (0u32, 0u32, NvStatus(0x7e)),
        (1, 0, status::INVALID_ARGUMENT),
        (0, 1, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 32];
        put_u32(&mut b, 0, w0);
        put_u32(&mut b, 4, w4);
        assert_eq!(dispatch(CMD_SUBDEV_01E8, &mut b), Some(want));
    }

    assert_eq!(
        dispatch(CMD_SUBDEV_0303, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    put_u32(&mut b4, 0, 0);
    assert_eq!(dispatch(CMD_SUBDEV_0303, &mut b4), Some(status::OK));
    put_u32(&mut b4, 0, 1);
    assert_eq!(
        dispatch(CMD_SUBDEV_0303, &mut b4),
        Some(status::OBJECT_NOT_FOUND)
    );

    assert_eq!(
        dispatch(CMD_SUBDEV_0404, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(dispatch(CMD_SUBDEV_0404, &mut b4), Some(status::OK));
    assert_eq!(get_u32(&b4, 0), 0x9000);

    assert_eq!(
        dispatch(CMD_SUBDEV_0407, &mut []),
        Some(status::INVALID_PARAM_STRUCT)
    );
    assert_eq!(
        dispatch(CMD_SUBDEV_0407, &mut [0]),
        Some(status::ILLEGAL_ACTION)
    );
    assert_eq!(dispatch(CMD_SUBDEV_0407, &mut [1]), Some(status::NO_MEMORY));
}

#[test]
fn subdev_remaining_handlers_and_flush_gpu_cache() {
    // CMD_SUBDEV_0803 and CMD_SUBDEV_080E
    for cmd in [CMD_SUBDEV_0803, CMD_SUBDEV_080E] {
        assert_eq!(
            dispatch(cmd, &mut vec![0u8; 1063]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut b = vec![0u8; 1064];
        put_u32(&mut b, 4, 0x100);
        put_u32(&mut b, 0x20c, 0x100);
        assert_eq!(dispatch(cmd, &mut b), Some(status::NOT_SUPPORTED));
        put_u32(&mut b, 4, 0x101);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_PARAMETER));
        put_u32(&mut b, 4, 0);
        put_u32(&mut b, 0x20c, 0x101);
        assert_eq!(dispatch(cmd, &mut b), Some(status::INVALID_PARAMETER));
    }

    // CMD_SUBDEV_0806
    assert_eq!(
        dispatch(CMD_SUBDEV_0806, &mut [0u8; 39]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b40 = [0u8; 40];
    put_u16(&mut b40, 0, 0xffff);
    assert_eq!(dispatch(CMD_SUBDEV_0806, &mut b40), Some(status::OK));
    assert_eq!(get_u16(&b40, 32), 0xfffb);
    assert_eq!(get_u16(&b40, 34), 0xffff);
    put_u16(&mut b40, 0, 0);
    assert_eq!(
        dispatch(CMD_SUBDEV_0806, &mut b40),
        Some(status::NOT_SUPPORTED)
    );
    put_u16(&mut b40, 0, 1);
    assert_eq!(
        dispatch(CMD_SUBDEV_0806, &mut b40),
        Some(status::UNKNOWN_ESCAPE)
    );

    // CMD_SUBDEV_1108, 110B, 110D, 1113/1120, 1119
    assert_eq!(
        dispatch(CMD_SUBDEV_1108, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xaa; 8];
    assert_eq!(dispatch(CMD_SUBDEV_1108, &mut b8), Some(status::OK));
    assert_eq!(get_u32(&b8, 0), u32::MAX);
    assert_eq!(get_u32(&b8, 4), 0);

    assert_eq!(
        dispatch(CMD_SUBDEV_110B, &mut vec![0u8; 535]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (cnt, want) in [
        (0u32, status::INVALID_PARAM_STRUCT),
        (0x41, status::INVALID_PARAM_STRUCT),
        (1, status::OBJECT_NOT_FOUND),
        (0x40, status::OBJECT_NOT_FOUND),
    ] {
        let mut b = vec![0u8; 536];
        put_u32(&mut b, 0, cnt);
        assert_eq!(dispatch(CMD_SUBDEV_110B, &mut b), Some(want));
    }

    assert_eq!(
        dispatch(CMD_SUBDEV_110D, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xee; 8];
    assert_eq!(dispatch(CMD_SUBDEV_110D, &mut b8), Some(status::OK));
    assert_eq!(get_u32(&b8, 0), 0);
    assert_eq!(get_u32(&b8, 4), 2);

    for cmd in [CMD_SUBDEV_1113, CMD_SUBDEV_1120] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 11]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        for (v, want) in [
            (0u32, status::INVALID_ARGUMENT),
            (u32::MAX, status::INVALID_ARGUMENT),
            (1, status::OBJECT_NOT_FOUND),
        ] {
            let mut b = [0u8; 12];
            put_u32(&mut b, 0, v);
            assert_eq!(dispatch(cmd, &mut b), Some(want));
        }
    }

    assert_eq!(
        dispatch(CMD_SUBDEV_1119, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(dispatch(CMD_SUBDEV_1119, &mut b4), Some(status::OK));
    put_u32(&mut b4, 0, 1);
    assert_eq!(
        dispatch(CMD_SUBDEV_1119, &mut b4),
        Some(status::OUT_OF_RANGE)
    );

    // CMD_SUBDEV_130C, 1313, 1337, 1342, 1354
    assert_eq!(
        dispatch(CMD_SUBDEV_130C, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b24 = [0xcc; 24];
    assert_eq!(dispatch(CMD_SUBDEV_130C, &mut b24), Some(status::OK));
    assert_eq!(&b24[0..4], &[0xcc; 4]);
    assert_eq!(get_u32(&b24, 4), 0);
    assert_eq!(get_u32(&b24, 8), 0);
    assert_eq!(&b24[12..24], &[0xcc; 12]);

    assert_eq!(
        dispatch(CMD_SUBDEV_1313, &mut [0u8; 11]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b12 = [0xaa; 12];
    put_u32(&mut b12, 0, 0);
    assert_eq!(dispatch(CMD_SUBDEV_1313, &mut b12), Some(status::OK));
    assert_eq!(get_u32(&b12, 8), 1);
    let mut b12 = [0xaa; 12];
    put_u32(&mut b12, 0, 1);
    assert_eq!(dispatch(CMD_SUBDEV_1313, &mut b12), Some(status::OK));
    assert_eq!(get_u32(&b12, 8), 0);
    put_u32(&mut b12, 0, 2);
    assert_eq!(
        dispatch(CMD_SUBDEV_1313, &mut b12),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_SUBDEV_1337, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for (v, want) in [
        (0u32, status::OK),
        (1, status::OK),
        (2, status::INVALID_ARGUMENT),
    ] {
        let mut b = [0u8; 4];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_SUBDEV_1337, &mut b), Some(want));
    }

    assert_eq!(
        dispatch(CMD_SUBDEV_1342, &mut [0u8; 55]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b56 = [0u8; 56];
    assert_eq!(dispatch(CMD_SUBDEV_1342, &mut b56), Some(status::OK));
    assert_eq!((b56[7], b56[42], b56[52]), (1, 1, 5));
    put_u32(&mut b56, 0, 1);
    assert_eq!(
        dispatch(CMD_SUBDEV_1342, &mut b56),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_SUBDEV_1354, &mut [0u8; 23]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b24 = [0xdd; 24];
    assert_eq!(dispatch(CMD_SUBDEV_1354, &mut b24), Some(status::OK));
    assert_eq!(b24[0], 0);
    assert_eq!(b24[1], 1);
    assert_eq!(&b24[2..8], &[0xdd; 6]);
    assert_eq!(&b24[8..24], &[0u8; 16]);

    // CMD_SUBDEV_1829, 2401, 2402, 240C, 2606/2607, 270D, 3502, 9067, A0B9
    assert_eq!(
        dispatch(CMD_SUBDEV_1829, &mut [0u8; 11]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    for v in [0u32, 1] {
        let mut b = [0xaa; 12];
        put_u32(&mut b, 0, v);
        assert_eq!(dispatch(CMD_SUBDEV_1829, &mut b), Some(status::OK));
        assert_eq!(get_u32(&b, 8), 0);
    }
    let mut b12 = [0u8; 12];
    put_u32(&mut b12, 0, 2);
    assert_eq!(
        dispatch(CMD_SUBDEV_1829, &mut b12),
        Some(status::NOT_SUPPORTED)
    );

    assert_eq!(
        dispatch(CMD_SUBDEV_2401, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xaa; 8];
    put_u32(&mut b8, 0, 0);
    assert_eq!(dispatch(CMD_SUBDEV_2401, &mut b8), Some(status::OK));
    assert_eq!(get_u32(&b8, 4), 2);
    put_u32(&mut b8, 0, 1);
    assert_eq!(dispatch(CMD_SUBDEV_2401, &mut b8), Some(NvStatus(0x4a)));
    put_u32(&mut b8, 0, 2);
    assert_eq!(
        dispatch(CMD_SUBDEV_2401, &mut b8),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_SUBDEV_2402, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0u8; 16];
    assert_eq!(dispatch(CMD_SUBDEV_2402, &mut b16), Some(NvStatus(0x2)));
    put_u32(&mut b16, 0, u32::MAX);
    assert_eq!(
        dispatch(CMD_SUBDEV_2402, &mut b16),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_SUBDEV_240C, &mut [0u8; 168]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b169 = vec![0xbb; 169];
    assert_eq!(dispatch(CMD_SUBDEV_240C, &mut b169), Some(status::OK));
    assert_eq!(b169[88], 0);
    assert_eq!(b169[168], 0);
    assert_eq!(b169[87], 0xbb);
    assert_eq!(b169[167], 0xbb);

    for cmd in [CMD_SUBDEV_2606, CMD_SUBDEV_2607] {
        assert_eq!(
            dispatch(cmd, &mut [0u8; 15]),
            Some(status::INVALID_PARAM_STRUCT)
        );
        for (cnt, ptr, want) in [
            (0u32, 0u64, status::OK),
            (0, 0x1000, status::INVALID_ARGUMENT),
            (65, 0x1000, status::INVALID_ARGUMENT),
            (1, 0x1000, status::INVALID_POINTER),
            (64, 0x1000, status::INVALID_POINTER),
        ] {
            let mut b = [0u8; 16];
            put_u32(&mut b, 0, cnt);
            put_u64(&mut b, 8, ptr);
            assert_eq!(dispatch(cmd, &mut b), Some(want));
        }
    }

    assert_eq!(
        dispatch(CMD_SUBDEV_270D, &mut [0u8; 3]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b4 = [0u8; 4];
    assert_eq!(dispatch(CMD_SUBDEV_270D, &mut b4), Some(status::OK));
    put_u32(&mut b4, 0, 1);
    assert_eq!(
        dispatch(CMD_SUBDEV_270D, &mut b4),
        Some(status::NOT_SUPPORTED)
    );

    assert_eq!(
        dispatch(CMD_SUBDEV_3502, &mut [0u8; 15]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b16 = [0u8; 16];
    assert_eq!(
        dispatch(CMD_SUBDEV_3502, &mut b16),
        Some(status::NOT_SUPPORTED)
    );
    put_u32(&mut b16, 0, u32::MAX);
    assert_eq!(
        dispatch(CMD_SUBDEV_3502, &mut b16),
        Some(status::INVALID_ARGUMENT)
    );

    assert_eq!(
        dispatch(CMD_SUBDEV_9067, &mut [0u8; 7]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b8 = [0xee; 8];
    assert_eq!(dispatch(CMD_SUBDEV_9067, &mut b8), Some(status::OK));
    assert_eq!(b8[0], 0);
    assert_eq!(&b8[1..4], &[0xee; 3]);
    assert_eq!(get_u32(&b8, 4), 0);

    assert_eq!(
        dispatch(CMD_SUBDEV_A0B9, &mut [0u8; 2]),
        Some(status::INVALID_PARAM_STRUCT)
    );
    let mut b3 = [0x99; 3];
    assert_eq!(
        dispatch(CMD_SUBDEV_A0B9, &mut b3),
        Some(status::INVALID_STATE)
    );
    assert_eq!(b3, [1, 0, 0]);

    // Public flush_gpu_cache_evicts_sysmem
    assert_eq!(
        flush_gpu_cache_evicts_sysmem(&vec![0u8; 4023]),
        Err(status::INVALID_PARAM_STRUCT)
    );
    assert_eq!(
        flush_gpu_cache_evicts_sysmem(&vec![0u8; 4025]),
        Err(status::INVALID_PARAM_STRUCT)
    );

    // Undefined aperture (3) -> INVALID_ARGUMENT
    let mut p = vec![0u8; 4024];
    put_u32(&mut p, 4016, 3);
    assert_eq!(
        flush_gpu_cache_evicts_sysmem(&p),
        Err(status::INVALID_ARGUMENT)
    );

    // Address list > 500 without full_cache flag -> INVALID_ARGUMENT
    let mut p = vec![0u8; 4024];
    put_u32(&mut p, 4000, 501);
    put_u32(&mut p, 4016, 1 | (1 << 2));
    assert_eq!(
        flush_gpu_cache_evicts_sysmem(&p),
        Err(status::INVALID_ARGUMENT)
    );

    // With full_cache flag (bit 4), address count > 500 is ignored; sysmem + write_back -> true
    put_u32(&mut p, 4016, 1 | (1 << 2) | (1 << 4));
    assert_eq!(flush_gpu_cache_evicts_sysmem(&p), Ok(true));

    // Sysmem without write_back/invalidate/fb_flush -> false
    let mut p = vec![0u8; 4024];
    put_u32(&mut p, 4016, 1);
    assert_eq!(flush_gpu_cache_evicts_sysmem(&p), Ok(false));

    // Sysmem + invalidate (bit 3) -> true
    put_u32(&mut p, 4016, 1 | (1 << 3));
    assert_eq!(flush_gpu_cache_evicts_sysmem(&p), Ok(true));

    // Vidmem (0) + write_back -> false, but + fb_flush (bit 5) -> true
    put_u32(&mut p, 4016, 1 << 2);
    assert_eq!(flush_gpu_cache_evicts_sysmem(&p), Ok(false));
    put_u32(&mut p, 4016, 1 << 5);
    assert_eq!(flush_gpu_cache_evicts_sysmem(&p), Ok(true));
}

#[test]
fn fill_zero_and_constant_status_dispatch_table() {
    // zero_and_return arms
    for (cmd, len, want) in [
        (CMD_ROOT_0111, 4usize, status::OK),
        (CMD_ROOT_0134, 65, status::OK),
        (CMD_ROOT_0139, 8, status::OK),
        (CMD_ROOT_0144, 513, status::OK),
        (CMD_ROOT_0276, 1, status::OK),
        (CMD_ROOT_0287, 2, status::OK),
        (CMD_ROOT_0A01, 1, status::OK),
        (CMD_DEV_1E02, 32, status::OK),
        (CMD_SUBDEV_015A, 1, status::OK),
        (CMD_SUBDEV_1360, 4, status::OK),
        (CMD_SUBDEV_A099, 4, status::OK),
        (CMD_SUBDEV_E09A, 4, status::OK),
        (CMD_SUBDEV_182D, 168, status::NOT_SUPPORTED),
        (CMD_SUBDEV_3D07, 1, status::OK),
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

    // fill_and_return arms
    for (cmd, len) in [(CMD_ROOT_0219, 1152usize), (CMD_ROOT_0301, 16)] {
        let mut short = vec![0x33; len - 1];
        assert_eq!(
            dispatch(cmd, &mut short),
            Some(status::INVALID_PARAM_STRUCT)
        );
        let mut full = vec![0x33; len + 4];
        assert_eq!(dispatch(cmd, &mut full), Some(status::OK));
        assert!(full[..len].iter().all(|&x| x == 0xff));
        assert_eq!(&full[len..], &[0x33; 4]);
    }

    let groups: &[(&[u32], NvStatus)] = &[
        (
            &[CMD_SUBDEV_2A05, CMD_SUBDEV_2A0D],
            status::INSUFFICIENT_RESOURCES,
        ),
        (
            &[
                CMD_ROOT_012B,
                CMD_ROOT_0138,
                CMD_ROOT_0211,
                CMD_ROOT_0212,
                CMD_ROOT_0218,
                CMD_ROOT_021A,
                CMD_ROOT_0230,
                CMD_ROOT_0240,
                CMD_ROOT_0250,
                CMD_ROOT_0273,
                CMD_ROOT_0302,
                CMD_ROOT_0604,
                CMD_ROOT_0605,
                CMD_ROOT_0606,
                CMD_ROOT_0B01,
                CMD_ROOT_0B03,
                CMD_ROOT_0B04,
                CMD_ROOT_0B05,
                CMD_SUBDEV_A305,
                CMD_SUBDEV_A306,
            ],
            status::INVALID_ARGUMENT,
        ),
        (
            &[CMD_ROOT_0130, CMD_ROOT_0133, CMD_ROOT_013B, CMD_ROOT_0140],
            status::INVALID_REQUEST,
        ),
        (
            &[
                CMD_ROOT_0607,
                CMD_SUBDEV_0301,
                CMD_SUBDEV_1822,
                CMD_SUBDEV_9040,
                CMD_SUBDEV_A304,
                CMD_SUBDEV_A625,
                CMD_SUBDEV_A626,
                CMD_SUBDEV_E627,
            ],
            status::INVALID_STATE,
        ),
        (
            &[
                CMD_ROOT_0107,
                CMD_ROOT_0109,
                CMD_ROOT_011F,
                CMD_ROOT_0121,
                CMD_ROOT_0142,
                CMD_ROOT_0143,
                CMD_ROOT_0145,
                CMD_ROOT_0275,
                CMD_ROOT_0282,
                CMD_ROOT_0285,
                CMD_ROOT_0502,
                CMD_ROOT_0601,
                CMD_ROOT_0602,
                CMD_ROOT_0901,
                CMD_ROOT_0902,
                CMD_ROOT_0A03,
                CMD_ROOT_0C02,
                CMD_ROOT_0C03,
                CMD_ROOT_0C04,
                CMD_ROOT_0C05,
                CMD_ROOT_0D02,
                CMD_ROOT_0D03,
                CMD_ROOT_0D05,
                CMD_ROOT_0D07,
                CMD_ROOT_0D08,
                CMD_ROOT_3D02,
                CMD_ROOT_3D06,
                CMD_ROOT_3D08,
                CMD_ROOT_3D0A,
                CMD_ROOT_3D0B,
                CMD_ROOT_3D0C,
                CMD_DEV_0104,
                CMD_DEV_0296,
                CMD_DEV_1304,
                CMD_DEV_1711,
                CMD_DEV_1712,
                CMD_DEV_1801,
                CMD_DEV_1802,
                CMD_DEV_1809,
                CMD_DEV_180C,
                CMD_DEV_180E,
                CMD_DEV_180F,
                CMD_DEV_1812,
                CMD_DEV_1816,
                CMD_DEV_9907,
                CMD_SUBDEV_0122,
                CMD_SUBDEV_0174,
                CMD_SUBDEV_0175,
                CMD_SUBDEV_0177,
                CMD_SUBDEV_0198,
                CMD_SUBDEV_01A9,
                CMD_SUBDEV_01AE,
                CMD_SUBDEV_01E9,
                CMD_SUBDEV_0309,
                CMD_SUBDEV_030A,
                CMD_SUBDEV_0401,
                CMD_SUBDEV_0A28,
                CMD_SUBDEV_0A3E,
                CMD_SUBDEV_1102,
                CMD_SUBDEV_110C,
                CMD_SUBDEV_1111,
                CMD_SUBDEV_1115,
                CMD_SUBDEV_1219,
                CMD_SUBDEV_1238,
                CMD_SUBDEV_1310,
                CMD_SUBDEV_133D,
                CMD_SUBDEV_133E,
                CMD_SUBDEV_133F,
                CMD_SUBDEV_1340,
                CMD_SUBDEV_1350,
                CMD_SUBDEV_1355,
                CMD_SUBDEV_170E,
                CMD_SUBDEV_1814,
                CMD_SUBDEV_2502,
                CMD_SUBDEV_3401,
                CMD_SUBDEV_900B,
                CMD_SUBDEV_900F,
                CMD_SUBDEV_9011,
                CMD_SUBDEV_901A,
                CMD_SUBDEV_902A,
                CMD_SUBDEV_902B,
                CMD_SUBDEV_902C,
                CMD_SUBDEV_9032,
                CMD_SUBDEV_A015,
                CMD_SUBDEV_A091,
                CMD_SUBDEV_A098,
                CMD_SUBDEV_A0AC,
                CMD_SUBDEV_A0AD,
                CMD_SUBDEV_A0D2,
                CMD_SUBDEV_A642,
                CMD_SUBDEV_D02D,
            ],
            status::NOT_SUPPORTED,
        ),
        (&[CMD_SUBDEV_1117], status::NO_MEMORY),
        (
            &[
                CMD_ROOT_0206,
                CMD_ROOT_0274,
                CMD_SUBDEV_0304,
                CMD_SUBDEV_0305,
                CMD_SUBDEV_0306,
            ],
            status::OBJECT_NOT_FOUND,
        ),
        (
            &[
                CMD_SUBDEV_130E,
                CMD_ROOT_0122,
                CMD_ROOT_0123,
                CMD_ROOT_012A,
                CMD_ROOT_012C,
                CMD_ROOT_012D,
                CMD_ROOT_012E,
                CMD_ROOT_012F,
                CMD_ROOT_0132,
                CMD_ROOT_013C,
                CMD_ROOT_0277,
                CMD_ROOT_0290,
                CMD_DEV_0105,
                CMD_SUBDEV_0308,
                CMD_SUBDEV_0A69,
            ],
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
