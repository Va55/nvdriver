//! `/proc/driver/nvidia-uvm` of the built-in UVM: the entries stock 580 creates without
//! `uvm_enable_debug_procfs`.
//!
//! - `uvm_procfs.c` `uvm_procfs_init`: `driver/nvidia-uvm`, `gpus` and `cpu`, all
//!   `NV_CREATE_PROC_DIR` (mode 0555). `cpu` holds only debug files, so it stays empty.
//! - `uvm_gpu.c` `init_parent_procfs_dir`: `gpus/GPU-<uuid>` for each parent GPU.
//! - `uvm_gpu.c` `init_procfs_dirs`: `gpus/GPU-<uuid>/<sub-processor index>`, the symlinks
//!   `gpus/<gpu id>` and `gpus/GI-<instance uuid>` to it (`proc_symlink`, relative target).
//! - `uvm_gpu.c` `init_procfs_files`: its `info` file (`NV_CREATE_PROC_FILE`, mode 0444),
//!   printed by `gpu_info_print_common` up to `if (!uvm_procfs_is_debug_enabled()) return;`.
//!
//! Stock creates a GPU's entries when the first VA space retains it
//! (`uvm_gpu_retain_by_uuid` -> `add_gpu`) and removes them when the last retain is
//! released (`uvm_gpu_release_locked` -> `remove_gpu`). The parent slots and retain counts are
//! [`super::gpu_slots::GpuSlots`] (`find_unused_gpu_id` picks the lowest free parent slot,
//! independent of the device minor), which also records whether a retained GPU's entries
//! exist: creating them may fail or be skipped (a foreign tree owns the path), and the GPU
//! then stays retained without entries and is offered for publication later.
//! [`gpu_id_value`] follows `uvm_processors.h` for the resulting ID.
//! `kernel-open/nvidia/uvm_node.c` creates the entries and prints `info` through
//! [`format_gpu_info`].
//!
//! nvdriver has no MIG, so every GPU is sub-processor 0 of its parent and its GPU-instance
//! UUID is the GPU UUID (`nvGpuOpsGetGpuInfo` copies the GPU UUID unless SMC is enabled).

use crate::gpu::gsp_boot::format_libos_record;
use crate::le::idx;
use crate::rmapi::gpu::write_uuid_text;

/// `UVM_PARENT_ID_MAX_SUB_PROCESSORS` (`uvm_types.h`).
const MAX_SUB_PROCESSORS: u32 = 8;
/// `UVM_ID_GPU0_VALUE`: id value 0 is the CPU.
const GPU0_ID_VALUE: u32 = 1;
/// The sub-processor index of a GPU without MIG partitions.
const SUB_PROCESSOR_INDEX: u32 = 0;

/// `uvm_id_value` of the GPU in parent slot `slot`
/// (`uvm_gpu_id_from_sub_processor_index(slot, 0)` in stock 580's `uvm_processors.h`):
/// `slot * 8 + 1`.
pub const fn gpu_id_value(slot: u8) -> u32 {
    slot as u32 * MAX_SUB_PROCESSORS + SUB_PROCESSOR_INDEX + GPU0_ID_VALUE
}

/// The NUL-terminated names of one GPU's entries, laid out for `uvm_node.c`
/// (`struct nv_rs_uvm_procfs_names`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryNames {
    /// `GPU-<uuid>` under `gpus` (`init_parent_procfs_dir`).
    pub parent_dir: [u8; 48],
    /// `<sub-processor index>` under `parent_dir`.
    pub gpu_dir: [u8; 16],
    /// `<gpu id>` under `gpus`, a symlink to `link_target`.
    pub id_link: [u8; 16],
    /// `GI-<instance uuid>` under `gpus`, a symlink to `link_target`.
    pub instance_link: [u8; 48],
    /// `GPU-<uuid>/<sub-processor index>`.
    pub link_target: [u8; 64],
}

impl EntryNames {
    pub const EMPTY: Self = Self {
        parent_dir: [0; 48],
        gpu_dir: [0; 16],
        id_link: [0; 16],
        instance_link: [0; 48],
        link_target: [0; 64],
    };

    /// Writes the names stock's `init_parent_procfs_dir` and `init_procfs_dirs` build for
    /// the GPU in parent slot `slot` with UUID `uuid`. Every byte is written in place (no
    /// by-value struct, so the kernel object gets no `memcpy`/`memset` call) and each name
    /// ends in at least one NUL.
    pub fn write(&mut self, slot: u8, uuid: &[u8; 16]) {
        let sub_index = u64::from(SUB_PROCESSOR_INDEX);
        c_string(&mut self.parent_dir, |out| {
            write_uuid_text(out, b"GPU-", uuid)
        });
        c_string(&mut self.gpu_dir, |out| write_decimal(out, sub_index));
        c_string(&mut self.id_link, |out| {
            write_decimal(out, u64::from(gpu_id_value(slot)))
        });
        c_string(&mut self.instance_link, |out| {
            write_uuid_text(out, b"GI-", uuid)
        });
        c_string(&mut self.link_target, |out| {
            let mut n = write_uuid_text(out, b"GPU-", uuid);
            n += put(&mut out[n..], b"/");
            n + write_decimal(&mut out[n..], sub_index)
        });
    }
}

/// Lets `write` fill `field` except its last byte, then zeroes the rest of `field`.
fn c_string(field: &mut [u8], write: impl FnOnce(&mut [u8]) -> usize) {
    let end = field.len().saturating_sub(1);
    let n = write(&mut field[..end]);
    idx::zero(&mut field[n..]);
}

/// What `info` prints for one GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuInfo {
    /// `uvm_id_value(gpu->id)` ([`gpu_id_value`]).
    pub id_value: u32,
    /// The GPU UUID, which is also the GPU-instance UUID without MIG.
    pub uuid: [u8; 16],
    /// `uvm_gpu_retained_count(gpu)`.
    pub retained_count: u64,
    /// `parent->closest_cpu_numa_node`: `dev_to_node()` of the GPU device, -1 for none.
    pub closest_cpu_numa_node: i32,
}

/// Size of a buffer that holds every [`format_gpu_info`] output.
pub const INFO_TEXT_MAX: usize = 320;

/// The non-debug part of stock `gpu_info_print_common`:
///
/// ```text
/// GPU ID <id>: GPU-<uuid> GI-<uuid>
/// retained_count                         <count>
/// nvlink status and recovery             disabled
/// closest_cpu_numa_node                  <node or n/a>
/// ```
///
/// Stock prints `ecc  enabled|disabled` between `retained_count` and the NVLink line, from
/// `nvUvmInterfaceGetEccInfo`. The built-in UVM has no source for a GPU's ECC mode on most
/// GPUs (GSP-RM owns it from Turing on), so that line is left out rather than guessed.
/// NVLink error recovery (`nvUvmInterfaceGetNvlinkInfo`) is never enabled by the built-in
/// UVM, so that line reports it disabled, which is also what stock prints for every GPU
/// without NVLink. Returns the bytes written to `out`; output stops at `out.len()`.
pub fn format_gpu_info(info: &GpuInfo, out: &mut [u8]) -> usize {
    // "GPU %s\n" with gpu->name = "ID %u: GPU-%s GI-%s" (`uvm_gpu.c` `init_gpu`).
    let mut n = put(out, b"GPU ID ");
    n += write_decimal(&mut out[n..], u64::from(info.id_value));
    n += put(&mut out[n..], b": ");
    n += write_uuid_text(&mut out[n..], b"GPU-", &info.uuid);
    n += put(&mut out[n..], b" ");
    n += write_uuid_text(&mut out[n..], b"GI-", &info.uuid);
    n += put(&mut out[n..], b"\nretained_count                         ");
    n += write_decimal(&mut out[n..], info.retained_count);
    n += put(
        &mut out[n..],
        b"\nnvlink status and recovery             disabled\
          \nclosest_cpu_numa_node                  ",
    );
    if info.closest_cpu_numa_node == -1 {
        n += put(&mut out[n..], b"n/a");
    } else {
        let node = i64::from(info.closest_cpu_numa_node) as u64;
        n += format_libos_record(b"%d", &[node], &mut out[n..]);
    }
    n + put(&mut out[n..], b"\n")
}

/// Copies `text` to the start of `out`; returns the bytes copied (at most `out.len()`).
fn put(out: &mut [u8], text: &[u8]) -> usize {
    idx::copy(out, text);
    text.len().min(out.len())
}

/// Writes `value` in decimal (`%llu`) to the start of `out`; returns the bytes written (at
/// most `out.len()`, keeping the leading digits).
fn write_decimal(out: &mut [u8], value: u64) -> usize {
    format_libos_record(b"%llu", &[value], out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_UUID: [u8; 16] = [
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ];
    const SAMPLE_UUID_STR: &[u8] = b"01234567-89ab-cdef-fedc-ba9876543210";

    fn assert_c_field(field: &[u8], expected: &[u8]) {
        assert!(expected.len() < field.len());
        assert_eq!(&field[..expected.len()], expected);
        assert!(field[expected.len()..].iter().all(|&b| b == 0));
    }

    #[test]
    fn gpu_id_value_and_entry_names_write_nul_terminate_and_zero_tail() {
        assert_eq!(gpu_id_value(0), 1);
        assert_eq!(gpu_id_value(1), 9);
        assert_eq!(gpu_id_value(2), 17);
        assert_eq!(gpu_id_value(31), 249);

        // Start from dirty 0xff bytes so trailing NUL zeroing is genuinely verified.
        let mut names = EntryNames {
            parent_dir: [0xff; 48],
            gpu_dir: [0xff; 16],
            id_link: [0xff; 16],
            instance_link: [0xff; 48],
            link_target: [0xff; 64],
        };
        names.write(2, &SAMPLE_UUID);

        let mut want_parent = [0u8; 40];
        want_parent[..4].copy_from_slice(b"GPU-");
        want_parent[4..].copy_from_slice(SAMPLE_UUID_STR);
        let mut want_inst = [0u8; 39];
        want_inst[..3].copy_from_slice(b"GI-");
        want_inst[3..].copy_from_slice(SAMPLE_UUID_STR);
        let mut want_target = [0u8; 42];
        want_target[..40].copy_from_slice(&want_parent);
        want_target[40..].copy_from_slice(b"/0");

        assert_c_field(&names.parent_dir, &want_parent);
        assert_c_field(&names.gpu_dir, b"0");
        assert_c_field(&names.id_link, b"17");
        assert_c_field(&names.instance_link, &want_inst);
        assert_c_field(&names.link_target, &want_target);
    }

    #[test]
    fn format_gpu_info_formats_numa_node_na_and_truncates_safely() {
        let info_na = GpuInfo {
            id_value: gpu_id_value(0),
            uuid: SAMPLE_UUID,
            retained_count: 3,
            closest_cpu_numa_node: -1,
        };
        let mut full = [0u8; INFO_TEXT_MAX];
        let n = format_gpu_info(&info_na, &mut full);
        let expected_na = b"GPU ID 1: GPU-01234567-89ab-cdef-fedc-ba9876543210 GI-01234567-89ab-cdef-fedc-ba9876543210\nretained_count                         3\nnvlink status and recovery             disabled\nclosest_cpu_numa_node                  n/a\n";
        assert_eq!(&full[..n], expected_na);
        assert!(n <= INFO_TEXT_MAX);

        let info_node = GpuInfo {
            id_value: gpu_id_value(2),
            uuid: SAMPLE_UUID,
            retained_count: 42,
            closest_cpu_numa_node: 1,
        };
        let mut buf = [0u8; INFO_TEXT_MAX];
        let m = format_gpu_info(&info_node, &mut buf);
        let expected_node = b"GPU ID 17: GPU-01234567-89ab-cdef-fedc-ba9876543210 GI-01234567-89ab-cdef-fedc-ba9876543210\nretained_count                         42\nnvlink status and recovery             disabled\nclosest_cpu_numa_node                  1\n";
        assert_eq!(&buf[..m], expected_node);

        // Short buffers truncate to exact prefixes without panicking.
        for cap in [0usize, 1, 10, 50, n - 1] {
            let mut small = [0xaau8; INFO_TEXT_MAX];
            let written = format_gpu_info(&info_na, &mut small[..cap]);
            assert_eq!(written, cap);
            assert_eq!(&small[..cap], &full[..cap]);
            assert!(small[cap..].iter().all(|&b| b == 0xaa));
        }
    }
}
