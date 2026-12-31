use super::*;
use crate::le::idx::{u32 as rd32, u64 as rd64};

const SEG: u64 = 32 << 20;

fn request(segments: &[HeapRange]) -> VgpuBootload<'_> {
    VgpuBootload {
        gfid: 2,
        swizz_id: SWIZZID_NONE,
        engines: [1 << 1, 0, 1 << (0x53 - 64)],
        chid_base: 384,
        fb_segments: segments,
        segment_bytes: SEG,
        heap: HeapRange {
            offset: 0x1_0000_0000,
            bytes: 0x400_0000,
        },
        ctrl_offset: 0x3_0000,
        logs: [
            HeapRange {
                offset: 0,
                bytes: 0x1_0000,
            },
            HeapRange {
                offset: 0x1_0000,
                bytes: 0x1_0000,
            },
            HeapRange {
                offset: 0x2_0000,
                bytes: 0x1_0000,
            },
        ],
        profiling: true,
    }
}

#[test]
fn encodes_the_r580_request_layout() {
    let segments = [
        HeapRange {
            offset: 4 * SEG,
            bytes: 2 * SEG,
        },
        HeapRange {
            offset: 9 * SEG,
            bytes: SEG,
        },
    ];
    let mut out = [0xa5u8; BOOTLOAD_PARAMS_BYTES + 8];
    request(&segments).encode(&mut out).unwrap();
    assert_eq!(rd32(&out, 0x04), 2);
    assert_eq!(rd32(&out, 0x10), u32::MAX);
    let chids: [u32; BOOTLOAD_ENGINES] = core::array::from_fn(|i| rd32(&out, 0x1c + i * 4));
    assert!(chids
        .iter()
        .enumerate()
        .all(|(i, &c)| c == if i == 1 || i == 0x53 { 384 } else { 0 }));
    assert_eq!(rd32(&out, 0x170), 2);
    assert_eq!((rd64(&out, 0x178), rd64(&out, 0xd78)), (4 * SEG, 2 * SEG));
    assert_eq!((rd64(&out, 0x180), rd64(&out, 0xd80)), (9 * SEG, SEG));
    assert_eq!(
        (rd64(&out, 0x1978), rd64(&out, 0x1980)),
        (0x1_0000_0000, 0x400_0000)
    );
    assert_eq!(rd64(&out, 0x1988), 0x3_0000);
    assert_eq!(
        (rd64(&out, 0x1990), rd64(&out, 0x1998)),
        (0x1_0000_0000, 0x1_0000)
    );
    assert_eq!(
        (rd64(&out, 0x19a0), rd64(&out, 0x19a8)),
        (0x1_0001_0000, 0x1_0000)
    );
    assert_eq!(
        (rd64(&out, 0x19b0), rd64(&out, 0x19b8)),
        (0x1_0002_0000, 0x1_0000)
    );
    assert_eq!(out[0x19d0], 1);
    assert_eq!(rd32(&out, 0), 0);
    assert_eq!(&out[BOOTLOAD_PARAMS_BYTES..], &[0xa5; 8]);
}

#[test]
fn encodes_profiling_false_and_ignores_extra_engine_bits() {
    let one = [HeapRange {
        offset: 0,
        bytes: SEG,
    }];
    let mut r = request(&one);
    r.profiling = false;
    r.engines[2] = u32::MAX;
    let mut out = [0xffu8; BOOTLOAD_PARAMS_BYTES];
    r.encode(&mut out).unwrap();
    assert_eq!(out[0x19d0], 0);
    assert_eq!(rd32(&out, 0x170), 1);
    assert_eq!(rd32(&out, 0x1c + (BOOTLOAD_ENGINES - 1) * 4), 384);
}

#[test]
fn refuses_what_the_host_wrapper_refuses() {
    let one = [HeapRange {
        offset: 0,
        bytes: SEG,
    }];
    let invalid = Err(status::INVALID_ARGUMENT.0);
    let mut out = [0u8; BOOTLOAD_PARAMS_BYTES];
    assert_eq!(request(&[]).encode(&mut out), invalid);
    let many = [one[0]; MAX_GUEST_FB_SEGMENTS + 1];
    assert_eq!(request(&many).encode(&mut out), invalid);
    assert!(request(&many[..MAX_GUEST_FB_SEGMENTS])
        .encode(&mut out)
        .is_ok());
    for bad in [
        HeapRange {
            offset: SEG / 2,
            bytes: SEG,
        },
        HeapRange {
            offset: 0,
            bytes: SEG + 0x1000,
        },
        HeapRange {
            offset: 0,
            bytes: 0,
        },
        HeapRange {
            offset: u64::MAX - SEG + 1,
            bytes: SEG,
        },
    ] {
        assert_eq!(request(&[bad]).encode(&mut out), invalid);
    }
    for bad_seg_size in [0, 3, SEG + 0x1000] {
        let mut r = request(&one);
        r.segment_bytes = bad_seg_size;
        assert_eq!(r.encode(&mut out), invalid);
    }
    let mut r = request(&one);
    r.heap.offset = u64::MAX - 0x1000;
    let mut untouched = [0x5au8; BOOTLOAD_PARAMS_BYTES];
    assert_eq!(r.encode(&mut untouched), invalid);
    assert!(untouched.iter().all(|&b| b == 0x5a));
    let mut r = request(&one);
    r.ctrl_offset = r.heap.bytes;
    assert_eq!(r.encode(&mut out), invalid);
    for i in 0..3 {
        let mut r = request(&one);
        r.logs[i] = HeapRange {
            offset: r.heap.bytes - 0x1000,
            bytes: 0x1000,
        };
        assert_eq!(r.encode(&mut out), invalid);
        r.logs[i] = HeapRange {
            offset: u64::MAX,
            bytes: 2,
        };
        assert_eq!(r.encode(&mut out), invalid);
    }
    assert_eq!(
        request(&one).encode(&mut out[..BOOTLOAD_PARAMS_BYTES - 1]),
        invalid
    );
}

#[test]
fn vgpu_mgr_config_matches_the_r580_post_load_call() {
    // _nv031219rm 0x5dbc70..0x5dbca5: byte 0x38(%rbp) = _nv042363rm(), r9 = 1, ecx = 0x2080400b
    let mut out = [0u8; SET_VGPU_MGR_CONFIG_PARAMS_BYTES];
    encode_set_vgpu_mgr_config(&mut out).unwrap();
    assert_eq!((CTRL_CMD_SET_VGPU_MGR_CONFIG, out), (0x2080_400b, [1]));
    let mut padded = [0xaa, 0xbb];
    encode_set_vgpu_mgr_config(&mut padded).unwrap();
    assert_eq!(padded, [1, 0xbb]);
    assert!(encode_set_vgpu_mgr_config(&mut []).is_err());
}
