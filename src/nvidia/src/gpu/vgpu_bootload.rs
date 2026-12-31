//! `NV2080_CTRL_CMD_VGPU_MGR_INTERNAL_BOOTLOAD_GSP_VGPU_PLUGIN_TASK` (0x20804001), as the 580.178.04 host wrapper
//! `_nv040185rm` builds it from the host vGPU device: the guest FB segments, the plugin heap, the three log
//! ranges and the control buffer inside the heap, and the per-engine ChID offsets.

use crate::le::idx::{put_u32, put_u64, zero};
use crate::rmapi::status;

pub const CTRL_CMD_BOOTLOAD_GSP_VGPU_PLUGIN_TASK: u32 = 0x2080_4001;
/// `NV2080_CTRL_CMD_VGPU_MGR_INTERNAL_SET_VGPU_MGR_CONFIG`, which the 580.178.04 `gpuStatePostLoad` (`_nv031219rm`)
/// sends on a vGPU host. GSP-RM's handler (ELF text 0x1459254) only records the flag in its vGPU manager.
pub const CTRL_CMD_SET_VGPU_MGR_CONFIG: u32 = 0x2080_400b;
/// `NV2080_CTRL_VGPU_MGR_INTERNAL_SET_VGPU_MGR_CONFIG_PARAMS`: `bSupportHeterogeneousTimeSlicedVgpuTypes` alone.
pub const SET_VGPU_MGR_CONFIG_PARAMS_BYTES: usize = 1;
pub const BOOTLOAD_PARAMS_BYTES: usize = 0x19d8;
/// `NV2080_ENGINE_TYPE_LAST`: `chidOffset[]` entries, indexed by NV2080 engine type.
pub const BOOTLOAD_ENGINES: usize = 0x54;
/// `NVA084_MAX_VMMU_SEGMENTS`.
pub const MAX_GUEST_FB_SEGMENTS: usize = 0x180;
/// `KMIGMGR_SWIZZID_INVALID`: the swizzle ID of a vGPU outside MIG.
pub const SWIZZID_NONE: u32 = u32::MAX;

const GFID: usize = 0x04;
const SWIZZ_ID: usize = 0x10;
const CHID_OFFSET: usize = 0x1c;
const NUM_SEGMENTS: usize = 0x170;
const SEGMENT_ADDR: usize = 0x178;
const SEGMENT_LEN: usize = 0xd78;
const HEAP_ADDR: usize = 0x1978;
const HEAP_LEN: usize = 0x1980;
const CTRL_BUFF: usize = 0x1988;
const LOGS: usize = 0x1990;
const PROFILING: usize = 0x19d0;

const _: () = {
    assert!(BOOTLOAD_ENGINES <= 3 * 32);
    assert!(CHID_OFFSET + BOOTLOAD_ENGINES * 4 <= NUM_SEGMENTS);
    assert!(SEGMENT_ADDR + MAX_GUEST_FB_SEGMENTS * 8 == SEGMENT_LEN);
    assert!(SEGMENT_LEN + MAX_GUEST_FB_SEGMENTS * 8 == HEAP_ADDR);
    assert!(LOGS + 3 * 16 <= PROFILING);
    assert!(PROFILING < BOOTLOAD_PARAMS_BYTES);
};

/// A range inside the plugin heap, as an offset from the heap base.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HeapRange {
    pub offset: u64,
    pub bytes: u64,
}

/// One guest's plugin boot request; FB and heap addresses are GPU physical.
#[derive(Clone, Copy, Debug)]
pub struct VgpuBootload<'a> {
    pub gfid: u32,
    pub swizz_id: u32,
    /// The NV2080 engine types the guest has channels on, as a bitmask; each gets `chid_base` as its ChID offset.
    pub engines: [u32; 3],
    pub chid_base: u32,
    pub fb_segments: &'a [HeapRange],
    pub segment_bytes: u64,
    pub heap: HeapRange,
    pub ctrl_offset: u64,
    /// The init-task, vGPU-task and kernel log ranges, in that order.
    pub logs: [HeapRange; 3],
    pub profiling: bool,
}

impl VgpuBootload<'_> {
    /// Encodes the request into `out`, refusing what `_nv040185rm` refuses (`NV_ERR_INVALID_ARGUMENT`): a segment
    /// count outside 1..=384, a non-power-of-two VMMU segment size, an empty/unaligned/overflowing segment,
    /// an overflowing heap, a log range not inside the heap, or a control buffer offset past it.
    pub fn encode(&self, out: &mut [u8]) -> Result<(), u32> {
        let segments = self.fb_segments;
        if out.len() < BOOTLOAD_PARAMS_BYTES
            || segments.is_empty()
            || segments.len() > MAX_GUEST_FB_SEGMENTS
            || !self.segment_bytes.is_power_of_two()
            || self.heap.offset.checked_add(self.heap.bytes).is_none()
            || self.ctrl_offset >= self.heap.bytes
        {
            return Err(status::INVALID_ARGUMENT.0);
        }
        let align = self.segment_bytes - 1;
        if segments.iter().any(|s| {
            s.bytes == 0
                || (s.offset | s.bytes) & align != 0
                || s.offset.checked_add(s.bytes).is_none()
        }) || self.logs.iter().any(|l| {
            l.offset
                .checked_add(l.bytes)
                .is_none_or(|end| end >= self.heap.bytes)
                || self.heap.offset.checked_add(l.offset).is_none()
        }) {
            return Err(status::INVALID_ARGUMENT.0);
        }
        let out = &mut out[..BOOTLOAD_PARAMS_BYTES];
        zero(out);
        put_u32(out, GFID, self.gfid);
        put_u32(out, SWIZZ_ID, self.swizz_id);
        for i in (0..BOOTLOAD_ENGINES).filter(|&i| self.engines[i / 32] & (1 << (i % 32)) != 0) {
            put_u32(out, CHID_OFFSET + i * 4, self.chid_base);
        }
        put_u32(out, NUM_SEGMENTS, segments.len() as u32);
        for (i, s) in segments.iter().enumerate() {
            put_u64(out, SEGMENT_ADDR + i * 8, s.offset);
            put_u64(out, SEGMENT_LEN + i * 8, s.bytes);
        }
        put_u64(out, HEAP_ADDR, self.heap.offset);
        put_u64(out, HEAP_LEN, self.heap.bytes);
        put_u64(out, CTRL_BUFF, self.ctrl_offset);
        for (i, l) in self.logs.iter().enumerate() {
            let log_addr = self
                .heap
                .offset
                .checked_add(l.offset)
                .ok_or(status::INVALID_ARGUMENT.0)?;
            let base = LOGS + i * 16;
            put_u64(out, base, log_addr);
            put_u64(out, base + 8, l.bytes);
        }
        out[PROFILING] = u8::from(self.profiling);
        Ok(())
    }
}

/// `SET_VGPU_MGR_CONFIG` as `_gpuSetVgpuMgrConfig` fills it: `kvgpumgrIsHeterogeneousVgpuTypeSupported`
/// (`_nv042363rm`) is true on a KVM host whose vGPU VFIO driver is present, which a VFIO-mediated PF always is.
pub fn encode_set_vgpu_mgr_config(out: &mut [u8]) -> Result<(), u32> {
    let [heterogeneous, ..] = out else {
        return Err(status::INVALID_ARGUMENT.0);
    };
    *heterogeneous = 1;
    Ok(())
}

#[cfg(test)]
#[path = "vgpu_bootload_tests.rs"]
mod tests;
