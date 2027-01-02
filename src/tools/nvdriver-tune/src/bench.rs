//! Zero-link-dependency GPU microbenchmark engine (`dlopen("libcuda.so.1")` + embedded PTX).
//!
//! Launches short, interruptible HBM streaming-verify and SM local-register-file (LRF) FMA
//! stress slices with bounded event-polling synchronization while checking for:
//! - Any user process opening the GPU (immediate yield, even while a slice is in flight).
//! - Live clock telemetry verification so an unapplied/gated rung is never certified.
//! - Data verification mismatches (silent bit flips).
//! - NVML DRAM/SM ECC counter increments (via optional `dlopen("libnvidia-ml.so.1")`).
//! - Kernel `/dev/kmsg` Xid 13/48/63/64/94/95 or HBM adaptive backoff events.
//! - Thermal safety guard (`temp >= 80 C` or missing telemetry).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_char, c_int, c_uint, c_ulonglong, c_void, CString};
use std::ptr;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::sys;

#[derive(Default)]
struct TeardownRegistry {
    /// Active background teardown count per BDF.
    pending: BTreeMap<String, usize>,
    /// BDFs whose teardown retry budget expired with `cuCtxDestroy` still unconfirmed.
    exhausted: BTreeSet<String>,
    /// Unconfirmed CUDA context handles retained after retry exhaustion so ownership is never
    /// dropped while the GPU remains quarantined.
    retained: Vec<TeardownHandles>,
}

static TEARDOWN_REGISTRY: OnceLock<Mutex<TeardownRegistry>> = OnceLock::new();

fn teardown_registry() -> &'static Mutex<TeardownRegistry> {
    TEARDOWN_REGISTRY.get_or_init(|| Mutex::new(TeardownRegistry::default()))
}

/// True if a prior probe on `bdf` exited with an unconfirmed `cuCtxDestroy`; callers treat the
/// GPU as ineligible for new probes until teardown is confirmed.
pub fn is_gpu_teardown_pending(bdf: &str) -> bool {
    teardown_registry()
        .lock()
        .map(|reg| reg.pending.get(bdf).copied().unwrap_or(0) > 0 || reg.exhausted.contains(bdf))
        .unwrap_or(true)
}

/// Returns BDFs whose background CUDA teardown retry budget expired without confirming
/// `cuCtxDestroy`, allowing callers (e.g. `watch`) to surface a terminal restartable error.
pub fn exhausted_teardown_gpus() -> Vec<String> {
    teardown_registry()
        .lock()
        .map(|reg| reg.exhausted.iter().cloned().collect())
        .unwrap_or_default()
}

fn mark_teardown_pending(bdf: &str) {
    if let Ok(mut reg) = teardown_registry().lock() {
        *reg.pending.entry(bdf.to_string()).or_insert(0) += 1;
    }
}

impl TeardownRegistry {
    fn decrement_pending(&mut self, bdf: &str) {
        if let Some(count) = self.pending.get_mut(bdf) {
            if *count > 1 {
                *count -= 1;
            } else {
                self.pending.remove(bdf);
            }
        }
    }
}

fn clear_teardown_pending(bdf: &str) {
    if let Ok(mut reg) = teardown_registry().lock() {
        reg.decrement_pending(bdf);
    }
}

fn retain_exhausted_teardown(handles: TeardownHandles) {
    if let Ok(mut reg) = teardown_registry().lock() {
        let bdf = handles.bdf.clone();
        reg.decrement_pending(&bdf);
        reg.exhausted.insert(bdf);
        reg.retained.push(handles);
    }
}

/// Default SM stress iteration count per slice (~100 ms on GV100).
pub const SM_PROBE_ITERS: u32 = 4096;
/// Contractive FMA coefficient (`|alpha| < 0.5`) guaranteeing every accumulator stays strictly
/// bounded inside `(-2.0, +2.0)` at all iteration counts while every forward and reverse FMA
/// directly feeds the final checksum.
pub const SM_PROBE_ALPHA: f32 = -0.499_511_72;

const CUDA_SUCCESS: c_int = 0;
const CUDA_ERROR_NOT_READY: c_int = 600;
const CU_EVENT_DISABLE_TIMING: c_uint = 0x2;
const SLICE_TIMEOUT: Duration = Duration::from_secs(5);
const SLICE_POLL_INTERVAL: Duration = Duration::from_millis(5);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Outcome of probing a single `(domain, ndiv)` rung on a GPU.
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeOutcome {
    /// Rung completed cleanly with verified clock readback, 0 mismatches, 0 ECC deltas, 0 Xids.
    Passed { metric: f32 },
    /// Rung failed stability/integrity (ECC delta, Xid, checksum mismatch, or runtime CUDA error).
    Failed { reason: String },
    /// Benchmark setup failed before launching slices (`cuInit`, PTX load, allocation).
    /// Callers restore the previous setting without blacklisting the rung.
    SetupError { reason: String },
    /// The requested clock rung was not confirmed by live hwmon telemetry (gated/deferred/capped).
    /// Callers restore without certifying or blacklisting the rung.
    ClockNotApplied {
        requested_mhz: f32,
        observed_mhz: Option<u32>,
    },
    /// A launched CUDA slice exceeded the bounded synchronization deadline.
    TimedOut { reason: String },
    /// Another process opened the GPU or thermal/telemetry guard triggered; abort without blacklisting.
    YieldedBusy,
    /// `libcuda.so.1` is unavailable on this host; skip synthetic probes gracefully.
    Unavailable,
}

/// Embedded PTX 6.0 HBM streaming write + read-verify kernel (targets `sm_60`+, JIT'd by libcuda).
///
/// Writes `pattern(idx, seed)` across `n_words` `u32` elements in pass 1 (`mode == 0`),
/// then reads and verifies every element in pass 2 (`mode == 1`), atomically adding mismatches
/// to `*err_out`.
pub const PTX_HBM_STREAM_VERIFY: &str = r#".version 6.0
.target sm_60
.address_size 64

.visible .entry hbm_stream_verify(
    .param .u64 p_buf,
    .param .u32 p_nwords,
    .param .u32 p_seed,
    .param .u32 p_mode,
    .param .u64 p_err
)
{
    .reg .pred %p<4>;
    .reg .b32  %r<12>;
    .reg .b64  %rd<8>;

    ld.param.u64 %rd1, [p_buf];
    ld.param.u32 %r1,  [p_nwords];
    ld.param.u32 %r2,  [p_seed];
    ld.param.u32 %r3,  [p_mode];
    ld.param.u64 %rd2, [p_err];

    mov.u32 %r4, %ctaid.x;
    mov.u32 %r5, %ntid.x;
    mov.u32 %r6, %tid.x;
    mad.lo.u32 %r7, %r4, %r5, %r6;
    mov.u32 %r8, %nctaid.x;
    mul.lo.u32 %r9, %r8, %r5;

LOOP:
    setp.ge.u32 %p1, %r7, %r1;
    @%p1 bra DONE;

    // expected = (idx * 2654435761) ^ seed ^ (idx >> 3)
    mul.lo.u32 %r10, %r7, 2654435761;
    shr.u32    %r11, %r7, 3;
    xor.b32    %r10, %r10, %r2;
    xor.b32    %r10, %r10, %r11;

    mul.wide.u32 %rd3, %r7, 4;
    add.u64 %rd4, %rd1, %rd3;

    setp.eq.u32 %p2, %r3, 0;
    @%p2 bra DO_WRITE;

    ld.global.u32 %r11, [%rd4];
    setp.eq.u32 %p3, %r11, %r10;
    @%p3 bra NEXT;
    atom.global.add.u32 %r11, [%rd2], 1;
    bra NEXT;

DO_WRITE:
    st.global.u32 [%rd4], %r10;

NEXT:
    add.u32 %r7, %r7, %r9;
    bra LOOP;

DONE:
    ret;
}
"#;

/// Embedded PTX 6.0 SM Local Register File (LRF) + FMA stress kernel (`sm_60`+).
///
/// Keeps 16 live `.reg .f32` accumulators active across `iters` tightly unrolled contractive
/// `fma.rn.f32` rounds (64 FLOPs per iteration per thread), folds intermediate IEEE-754 bits into
/// an undamped running 32-bit signature every iteration so early transient SM/LRF flips cannot
/// decay away, and writes `(checksum_bits, running_sig)` (`u64` / 2x `u32`) per thread.
pub const PTX_SM_LRF_FMA_STRESS: &str = r#".version 6.0
.target sm_60
.address_size 64

.visible .entry sm_lrf_fma_stress(
    .param .u64 p_out,
    .param .u32 p_iters,
    .param .f32 p_alpha
)
{
    .reg .pred %p<2>;
    .reg .b32  %r<10>;
    .reg .f32  %f<20>;
    .reg .b64  %rd<4>;

    ld.param.u64 %rd1, [p_out];
    ld.param.u32 %r1,  [p_iters];
    ld.param.f32 %f18, [p_alpha];
    mov.f32 %f17, 0f3E800000; // 0.25f32

    mov.u32 %r2, %ctaid.x;
    mov.u32 %r3, %ntid.x;
    mov.u32 %r4, %tid.x;
    mad.lo.u32 %r5, %r2, %r3, %r4;

    add.u32 %r2, %r4, 1;
    cvt.rn.f32.u32 %f19, %r2;
    mul.rn.f32 %f19, %f19, 0f3B800000; // (tid + 1) / 256 in (0, 1]

    mov.f32 %f0,  %f19;
    add.rn.f32 %f1,  %f0,  0f3D000000;
    add.rn.f32 %f2,  %f1,  0f3D000000;
    add.rn.f32 %f3,  %f2,  0f3D000000;
    add.rn.f32 %f4,  %f3,  0f3D000000;
    add.rn.f32 %f5,  %f4,  0f3D000000;
    add.rn.f32 %f6,  %f5,  0f3D000000;
    add.rn.f32 %f7,  %f6,  0f3D000000;
    add.rn.f32 %f8,  %f7,  0f3D000000;
    add.rn.f32 %f9,  %f8,  0f3D000000;
    add.rn.f32 %f10, %f9,  0f3D000000;
    add.rn.f32 %f11, %f10, 0f3D000000;
    add.rn.f32 %f12, %f11, 0f3D000000;
    add.rn.f32 %f13, %f12, 0f3D000000;
    add.rn.f32 %f14, %f13, 0f3D000000;
    add.rn.f32 %f15, %f14, 0f3D000000;

    mov.u32 %r2, 0;
    mov.b32 %r6, 0; // undamped running bit-signature across all iterations
LOOP:
    setp.ge.u32 %p1, %r2, %r1;
    @%p1 bra STORE;

    // Contractive two-pass FMA recurrence where every forward and coupling result feeds directly
    // into the cyclic chain and final checksum while staying strictly bounded (`|f| < 3.5`).
    fma.rn.f32 %f0,  %f0,  %f17, %f19;
    fma.rn.f32 %f1,  %f1,  %f17, %f19;
    fma.rn.f32 %f2,  %f2,  %f17, %f19;
    fma.rn.f32 %f3,  %f3,  %f17, %f19;
    fma.rn.f32 %f4,  %f4,  %f17, %f19;
    fma.rn.f32 %f5,  %f5,  %f17, %f19;
    fma.rn.f32 %f6,  %f6,  %f17, %f19;
    fma.rn.f32 %f7,  %f7,  %f17, %f19;
    fma.rn.f32 %f8,  %f8,  %f17, %f19;
    fma.rn.f32 %f9,  %f9,  %f17, %f19;
    fma.rn.f32 %f10, %f10, %f17, %f19;
    fma.rn.f32 %f11, %f11, %f17, %f19;
    fma.rn.f32 %f12, %f12, %f17, %f19;
    fma.rn.f32 %f13, %f13, %f17, %f19;
    fma.rn.f32 %f14, %f14, %f17, %f19;
    fma.rn.f32 %f15, %f15, %f17, %f19;

    // Fold forward-pass accumulators into `%r6` BEFORE the coupling pass so forward-pass
    // transients that coupling could round away still alter the signature.
    shl.b32 %r7, %r6, 1;
    shr.b32 %r8, %r6, 31;
    or.b32  %r6, %r7, %r8;
    mov.b32 %r9, %f0;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f1;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f2;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f3;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f4;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f5;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f6;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f7;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f8;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f9;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f10; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f11; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f12; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f13; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f14; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f15; xor.b32 %r6, %r6, %r9;

    fma.rn.f32 %f0,  %f0,  %f18, %f1;
    fma.rn.f32 %f1,  %f1,  %f18, %f2;
    fma.rn.f32 %f2,  %f2,  %f18, %f3;
    fma.rn.f32 %f3,  %f3,  %f18, %f4;
    fma.rn.f32 %f4,  %f4,  %f18, %f5;
    fma.rn.f32 %f5,  %f5,  %f18, %f6;
    fma.rn.f32 %f6,  %f6,  %f18, %f7;
    fma.rn.f32 %f7,  %f7,  %f18, %f8;
    fma.rn.f32 %f8,  %f8,  %f18, %f9;
    fma.rn.f32 %f9,  %f9,  %f18, %f10;
    fma.rn.f32 %f10, %f10, %f18, %f11;
    fma.rn.f32 %f11, %f11, %f18, %f12;
    fma.rn.f32 %f12, %f12, %f18, %f13;
    fma.rn.f32 %f13, %f13, %f18, %f14;
    fma.rn.f32 %f14, %f14, %f18, %f15;
    fma.rn.f32 %f15, %f15, %f18, %f0;

    // Fold every accumulator's IEEE-754 bit pattern into the undamped running signature `%r6`
    // (rotl 1 + xor) so transient errors at any iteration survive until the host verifies.
    shl.b32 %r7, %r6, 1;
    shr.b32 %r8, %r6, 31;
    or.b32  %r6, %r7, %r8;
    mov.b32 %r9, %f0;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f1;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f2;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f3;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f4;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f5;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f6;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f7;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f8;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f9;  xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f10; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f11; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f12; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f13; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f14; xor.b32 %r6, %r6, %r9;
    mov.b32 %r9, %f15; xor.b32 %r6, %r6, %r9;

    add.u32 %r2, %r2, 1;
    bra LOOP;

STORE:
    add.rn.f32 %f0, %f0, %f1;
    add.rn.f32 %f2, %f2, %f3;
    add.rn.f32 %f4, %f4, %f5;
    add.rn.f32 %f6, %f6, %f7;
    add.rn.f32 %f8, %f8, %f9;
    add.rn.f32 %f10, %f10, %f11;
    add.rn.f32 %f12, %f12, %f13;
    add.rn.f32 %f14, %f14, %f15;
    add.rn.f32 %f0, %f0, %f2;
    add.rn.f32 %f4, %f4, %f6;
    add.rn.f32 %f8, %f8, %f10;
    add.rn.f32 %f12, %f12, %f14;
    add.rn.f32 %f0, %f0, %f4;
    add.rn.f32 %f8, %f8, %f12;
    add.rn.f32 %f0, %f0, %f8;

    mul.wide.u32 %rd2, %r5, 8;
    add.u64 %rd3, %rd1, %rd2;
    st.global.f32 [%rd3], %f0;
    st.global.u32 [%rd3+4], %r6;
    ret;
}
"#;

/// Exact IEEE-754 single-rounding FMA reference model for `sm_lrf_fma_stress` lane `tid`.
/// Returns `(final_checksum, running_bit_signature)`.
pub fn sm_lrf_reference_lane(tid: u32, iters: u32, alpha: f32) -> (f32, u32) {
    let f18 = alpha;
    let f17 = 0.25f32;
    let f19 = ((tid + 1) as f32) * (1.0f32 / 256.0f32);
    let step = f32::from_bits(0x3D00_0000); // 1/32 = 0.03125
    let mut f = [0.0f32; 16];
    f[0] = f19;
    for i in 1..16 {
        f[i] = f[i - 1] + step;
    }
    let mut sig: u32 = 0;
    for _ in 0..iters {
        for slot in &mut f {
            *slot = slot.mul_add(f17, f19);
        }
        sig = sig.rotate_left(1);
        for slot in &f {
            sig ^= slot.to_bits();
        }
        for i in 0..15 {
            f[i] = f[i].mul_add(f18, f[i + 1]);
        }
        f[15] = f[15].mul_add(f18, f[0]);
        sig = sig.rotate_left(1);
        for slot in &f {
            sig ^= slot.to_bits();
        }
    }
    let a = (f[0] + f[1]) + (f[2] + f[3]);
    let b = (f[4] + f[5]) + (f[6] + f[7]);
    let c = (f[8] + f[9]) + (f[10] + f[11]);
    let d = (f[12] + f[13]) + (f[14] + f[15]);
    ((a + b) + (c + d), sig)
}

/// RAII guard for a `dlopen` handle so partial initialization errors always call `dlclose`.
struct DlHandle(*mut c_void);

// SAFETY: glibc/POSIX `dlopen` handles are process-global opaque pointers that can be shared
// across threads for `dlsym` and released once on drop.
unsafe impl Send for DlHandle {}
// SAFETY: concurrent `dlsym` calls on a live shared-library handle are thread-safe.
unsafe impl Sync for DlHandle {}

impl DlHandle {
    fn open(name: &std::ffi::CStr) -> Option<Self> {
        // SAFETY: `name` is a valid NUL-terminated C string and `RTLD_LAZY | RTLD_LOCAL` are valid
        // Linux `dlopen(3)` flags.
        let ptr = unsafe { sys::dlopen(name.as_ptr(), sys::RTLD_LAZY | sys::RTLD_LOCAL) };
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    unsafe fn load_sym<T: Copy>(&self, name: &std::ffi::CStr) -> Option<T> {
        const {
            assert!(std::mem::size_of::<T>() == std::mem::size_of::<*mut c_void>());
        }
        // SAFETY: `self.0` is a live `dlopen` handle owned by `self`, and `name` is NUL-terminated.
        let ptr = unsafe { sys::dlsym(self.0, name.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is non-null, `T` is verified above to have pointer size, and the caller
        // guarantees the resolved symbol has the exact ABI signature of `T` and outlives use via `self`.
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
}

impl Drop for DlHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by `dlopen` and is closed at most once in `Drop`.
            unsafe {
                sys::dlclose(self.0);
            }
        }
    }
}

type CuHandle = *mut c_void;
type CuInitFn = unsafe extern "C" fn(c_uint) -> c_int;
type CuDevByBusFn = unsafe extern "C" fn(*mut c_int, *const c_char) -> c_int;
type CuDevAttrFn = unsafe extern "C" fn(*mut c_int, c_int, c_int) -> c_int;
type CuCtxCreateFn = unsafe extern "C" fn(*mut CuHandle, c_uint, c_int) -> c_int;
type CuCtxDestroyFn = unsafe extern "C" fn(CuHandle) -> c_int;
type CuEventCreateFn = unsafe extern "C" fn(*mut CuHandle, c_uint) -> c_int;
type CuEventDestroyFn = unsafe extern "C" fn(CuHandle) -> c_int;
type CuEventRecordFn = unsafe extern "C" fn(CuHandle, CuHandle) -> c_int;
type CuEventQueryFn = unsafe extern "C" fn(CuHandle) -> c_int;
type CuModLoadDataFn = unsafe extern "C" fn(*mut CuHandle, *const c_void) -> c_int;
type CuModUnloadFn = unsafe extern "C" fn(CuHandle) -> c_int;
type CuModGetFn = unsafe extern "C" fn(*mut CuHandle, CuHandle, *const c_char) -> c_int;
type CuMemAllocFn = unsafe extern "C" fn(*mut u64, usize) -> c_int;
type CuMemFreeFn = unsafe extern "C" fn(u64) -> c_int;
type CuMemsetD32Fn = unsafe extern "C" fn(u64, c_uint, usize) -> c_int;
type CuMemcpyDtoHFn = unsafe extern "C" fn(*mut c_void, u64, usize) -> c_int;
type CuLaunchKernelFn = unsafe extern "C" fn(
    CuHandle,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    CuHandle,
    *mut *mut c_void,
    *mut *mut c_void,
) -> c_int;

const CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT: c_int = 16;

struct CudaApi {
    _lib: DlHandle,
    cu_init: CuInitFn,
    cu_dev_by_bus: CuDevByBusFn,
    cu_dev_attr: CuDevAttrFn,
    cu_ctx_create: CuCtxCreateFn,
    cu_ctx_destroy: CuCtxDestroyFn,
    cu_event_create: CuEventCreateFn,
    cu_event_destroy: CuEventDestroyFn,
    cu_event_record: CuEventRecordFn,
    cu_event_query: CuEventQueryFn,
    cu_mod_load_data: CuModLoadDataFn,
    cu_mod_unload: CuModUnloadFn,
    cu_mod_get_fn: CuModGetFn,
    cu_mem_alloc: CuMemAllocFn,
    cu_mem_free: CuMemFreeFn,
    cu_memset_d32: CuMemsetD32Fn,
    cu_memcpy_dtoh: CuMemcpyDtoHFn,
    cu_launch_kernel: CuLaunchKernelFn,
}

impl CudaApi {
    fn open() -> Option<Arc<Self>> {
        let lib = DlHandle::open(c"libcuda.so.1")?;
        // SAFETY: each symbol is part of the stable `libcuda.so.1` Driver API ABI matching its
        // function pointer type alias, and `_lib` stays alive inside `Self` for all calls.
        let api = unsafe {
            Self {
                cu_init: lib.load_sym(c"cuInit")?,
                cu_dev_by_bus: lib.load_sym(c"cuDeviceGetByPCIBusId")?,
                cu_dev_attr: lib.load_sym(c"cuDeviceGetAttribute")?,
                cu_ctx_create: lib.load_sym(c"cuCtxCreate_v2")?,
                cu_ctx_destroy: lib.load_sym(c"cuCtxDestroy_v2")?,
                cu_event_create: lib.load_sym(c"cuEventCreate")?,
                cu_event_destroy: lib.load_sym(c"cuEventDestroy_v2")?,
                cu_event_record: lib.load_sym(c"cuEventRecord")?,
                cu_event_query: lib.load_sym(c"cuEventQuery")?,
                cu_mod_load_data: lib.load_sym(c"cuModuleLoadData")?,
                cu_mod_unload: lib.load_sym(c"cuModuleUnload")?,
                cu_mod_get_fn: lib.load_sym(c"cuModuleGetFunction")?,
                cu_mem_alloc: lib.load_sym(c"cuMemAlloc_v2")?,
                cu_mem_free: lib.load_sym(c"cuMemFree_v2")?,
                cu_memset_d32: lib.load_sym(c"cuMemsetD32_v2")?,
                cu_memcpy_dtoh: lib.load_sym(c"cuMemcpyDtoH_v2")?,
                cu_launch_kernel: lib.load_sym(c"cuLaunchKernel")?,
                _lib: lib,
            }
        };
        Some(Arc::new(api))
    }
}

// Optional NVML dynamic loader for direct DRAM/SM ECC delta checks.
type NvmlInitFn = unsafe extern "C" fn() -> c_int;
type NvmlShutdownFn = unsafe extern "C" fn() -> c_int;
type NvmlDevByBusFn = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
type NvmlTotalEccFn = unsafe extern "C" fn(*mut c_void, c_int, c_int, *mut c_ulonglong) -> c_int;
type NvmlMaxClockFn = unsafe extern "C" fn(*mut c_void, c_int, *mut c_uint) -> c_int;
/// `NVML_CLOCK_SM` in `nvmlClockType_t`.
const NVML_CLOCK_SM: c_int = 1;

/// Snapshot of volatile single-bit + double-bit ECC counters from NVML (when installed).
/// Each counter tracks its own validity (`Option<u64>`) so a failed read is never treated as 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EccSnapshot {
    pub corrected: Option<u64>,
    pub uncorrected: Option<u64>,
}

impl EccSnapshot {
    /// Returns `Some((sbe_delta, dbe_delta))` only when at least one counter succeeded on BOTH
    /// baseline and follow-up reads and strictly increased.
    pub fn delta_against(&self, before: &Self) -> Option<(u64, u64)> {
        let sbe = match (before.corrected, self.corrected) {
            (Some(b), Some(a)) if a > b => a - b,
            _ => 0,
        };
        let dbe = match (before.uncorrected, self.uncorrected) {
            (Some(b), Some(a)) if a > b => a - b,
            _ => 0,
        };
        if sbe > 0 || dbe > 0 {
            Some((sbe, dbe))
        } else {
            None
        }
    }
}

struct NvmlApi {
    shutdown: NvmlShutdownFn,
    dev_by_bus: NvmlDevByBusFn,
    total_ecc: NvmlTotalEccFn,
    /// `nvmlDeviceGetMaxClockInfo`, optional so a library without it still serves ECC reads.
    max_clock: Option<NvmlMaxClockFn>,
    // Dropped AFTER `Drop::drop` calls `shutdown`.
    _lib: DlHandle,
}

impl NvmlApi {
    fn open() -> Option<Self> {
        let lib = DlHandle::open(c"libnvidia-ml.so.1")?;
        let (init, shutdown, dev_by_bus, total_ecc): (
            NvmlInitFn,
            NvmlShutdownFn,
            NvmlDevByBusFn,
            NvmlTotalEccFn,
        ) =
            // SAFETY: each symbol is part of the stable `libnvidia-ml.so.1` C ABI matching its
            // function pointer type alias, and `lib` remains alive across `init` and inside `Self`.
            unsafe {
                (
                    lib.load_sym(c"nvmlInit_v2")?,
                    lib.load_sym(c"nvmlShutdown")?,
                    lib.load_sym(c"nvmlDeviceGetHandleByPciBusId_v2")?,
                    lib.load_sym(c"nvmlDeviceGetTotalEccErrors")?,
                )
            };
        // SAFETY: `nvmlDeviceGetMaxClockInfo` is part of the stable `libnvidia-ml.so.1` C ABI
        // matching `NvmlMaxClockFn`, and `lib` stays alive inside `Self`.
        let max_clock: Option<NvmlMaxClockFn> =
            unsafe { lib.load_sym(c"nvmlDeviceGetMaxClockInfo") };
        // SAFETY: `init` is `nvmlInit_v2` loaded from `libnvidia-ml.so.1` and takes no arguments.
        if unsafe { init() } != 0 {
            // `lib` drops here and calls `dlclose`.
            return None;
        }
        Some(Self {
            shutdown,
            dev_by_bus,
            total_ecc,
            max_clock,
            _lib: lib,
        })
    }

    fn device(&self, bdf: &str) -> Option<*mut c_void> {
        let c_bdf = CString::new(bdf).ok()?;
        let mut dev: *mut c_void = ptr::null_mut();
        // SAFETY: NVML is initialized for the lifetime of `self`, `c_bdf` is NUL-terminated, and
        // `dev` is a valid out-pointer.
        if unsafe { (self.dev_by_bus)(c_bdf.as_ptr(), &mut dev) } != 0 || dev.is_null() {
            return None;
        }
        Some(dev)
    }

    /// The card's maximum SM clock as NVML reports it (the VBIOS boost clock), in MHz.
    fn read_max_sm_clock_mhz(&self, bdf: &str) -> Option<u32> {
        let max_clock = self.max_clock?;
        let dev = self.device(bdf)?;
        let mut mhz: c_uint = 0;
        // SAFETY: `dev` is a valid NVML device handle returned above and `mhz` is a valid out-pointer.
        let rc = unsafe { max_clock(dev, NVML_CLOCK_SM, &mut mhz) };
        (rc == 0 && mhz != 0).then_some(mhz)
    }

    fn read_volatile_ecc(&self, bdf: &str) -> Option<EccSnapshot> {
        let dev = self.device(bdf)?;
        let mut sbe: c_ulonglong = 0;
        let mut dbe: c_ulonglong = 0;
        // NVML_MEMORY_ERROR_TYPE_CORRECTED = 0, UNCORRECTED = 1; NVML_VOLATILE_ECC = 0.
        // SAFETY: `dev` is a valid NVML device handle returned above and `sbe` is a valid out-pointer.
        let rc0 = unsafe { (self.total_ecc)(dev, 0, 0, &mut sbe) };
        // SAFETY: `dev` is a valid NVML device handle returned above and `dbe` is a valid out-pointer.
        let rc1 = unsafe { (self.total_ecc)(dev, 1, 0, &mut dbe) };
        if rc0 != 0 && rc1 != 0 {
            return None;
        }
        Some(EccSnapshot {
            corrected: (rc0 == 0).then_some(sbe),
            uncorrected: (rc1 == 0).then_some(dbe),
        })
    }
}

impl Drop for NvmlApi {
    fn drop(&mut self) {
        // SAFETY: `nvmlInit_v2` succeeded in `NvmlApi::open` and `_lib` is dropped after `Drop::drop`.
        unsafe {
            (self.shutdown)();
        }
    }
}

/// The card's rated maximum SM (GPC) clock in MHz from `nvmlDeviceGetMaxClockInfo`, which the
/// driver answers from the card's own VBIOS. `None` when NVML or the query is unavailable.
pub fn read_max_sm_clock_mhz(bdf: &str) -> Option<u32> {
    NvmlApi::open()?.read_max_sm_clock_mhz(bdf)
}

struct TeardownHandles {
    api: Arc<CudaApi>,
    bdf: String,
    ctx: CuHandle,
    module: CuHandle,
    event: CuHandle,
    bufs: Vec<u64>,
}

// SAFETY: ownership of the CUDA handles is exclusively transferred to the teardown thread after
// the probe stops touching them.
unsafe impl Send for TeardownHandles {}

impl TeardownHandles {
    /// Releases all CUDA resources. Returns `true` only when `cuCtxDestroy` succeeded (or no
    /// context was created). When `cuCtxDestroy` fails, keeps `self.ctx` non-null so the teardown
    /// worker can retry destruction cleanly.
    fn destroy_step(&mut self) -> bool {
        // SAFETY: `self` uniquely owns each non-null resource created on `self.ctx` via `self.api`.
        // Synchronous cleanup runs with that context current; the teardown worker does not make
        // it current. Each resource release is best-effort and attempted once before clearing
        // the handle. Context destruction reclaims any remaining resources.
        unsafe {
            if !self.event.is_null() {
                let _ = (self.api.cu_event_destroy)(self.event);
                self.event = ptr::null_mut();
            }
            for b in self.bufs.drain(..) {
                let _ = (self.api.cu_mem_free)(b);
            }
            if !self.module.is_null() {
                let _ = (self.api.cu_mod_unload)(self.module);
                self.module = ptr::null_mut();
            }
            if !self.ctx.is_null() {
                if (self.api.cu_ctx_destroy)(self.ctx) == CUDA_SUCCESS {
                    self.ctx = ptr::null_mut();
                    return true;
                }
                return false;
            }
        }
        true
    }
}

struct CuContextGuard {
    api: Arc<CudaApi>,
    bdf: String,
    ctx: CuHandle,
    module: CuHandle,
    event: CuHandle,
    bufs: Vec<u64>,
    /// True whenever GPU work may still be in flight (set before launch, cleared only after
    /// `cuEventQuery` reports completion) so ANY early exit uses bounded teardown.
    work_in_flight: bool,
    /// Pre-spawned teardown worker acquired BEFORE GPU allocation so bounded teardown can never
    /// fail to spawn or fall back to a blocking CUDA call on the watcher thread.
    teardown_tx: Option<mpsc::Sender<(TeardownHandles, mpsc::Sender<bool>)>>,
}

const TEARDOWN_RETRY_COUNT: usize = 60;
const TEARDOWN_RETRY_INTERVAL: Duration = Duration::from_secs(1);

fn run_teardown_worker(
    mut handles: TeardownHandles,
    done_tx: mpsc::Sender<bool>,
    max_retries: usize,
    retry_delay: Duration,
) {
    let bdf_key = handles.bdf.clone();
    if handles.destroy_step() {
        clear_teardown_pending(&bdf_key);
        let _ = done_tx.send(true);
        return;
    }
    let _ = done_tx.send(false);
    // Keep retrying `cuCtxDestroy` in the background until cleanup is confirmed so quarantined
    // GPUs always have an active cleanup owner.
    for _ in 0..max_retries {
        if !retry_delay.is_zero() {
            thread::sleep(retry_delay);
        }
        if handles.destroy_step() {
            clear_teardown_pending(&bdf_key);
            return;
        }
    }
    eprintln!(
        "nvdriver-tune: CUDA context teardown on {bdf_key} remained unconfirmed after {max_retries} retries; retaining context and surfacing terminal teardown state"
    );
    retain_exhausted_teardown(handles);
}

impl CuContextGuard {
    fn create(api: Arc<CudaApi>, bdf: &str) -> Result<(Self, i32), String> {
        let (teardown_tx, teardown_rx) = mpsc::channel::<(TeardownHandles, mpsc::Sender<bool>)>();
        thread::Builder::new()
            .name("nvdriver-tune-cu-teardown".into())
            .spawn(move || {
                if let Ok((handles, done_tx)) = teardown_rx.recv() {
                    run_teardown_worker(
                        handles,
                        done_tx,
                        TEARDOWN_RETRY_COUNT,
                        TEARDOWN_RETRY_INTERVAL,
                    );
                }
            })
            .map_err(|e| format!("failed to spawn CUDA teardown worker: {e}"))?;

        // SAFETY: `cu_init` is `cuInit` from `libcuda.so.1`; flags = 0 is the only valid value.
        let st = unsafe { (api.cu_init)(0) };
        if st != CUDA_SUCCESS {
            return Err(format!("cuInit failed: {st}"));
        }
        let c_bdf = CString::new(bdf).map_err(|_| "invalid BDF".to_string())?;
        let mut dev: c_int = 0;
        // SAFETY: `cuInit` succeeded above, `dev` is a valid out-pointer, and `c_bdf` is NUL-terminated.
        let st = unsafe { (api.cu_dev_by_bus)(&mut dev, c_bdf.as_ptr()) };
        if st != CUDA_SUCCESS {
            return Err(format!("cuDeviceGetByPCIBusId({bdf}) failed: {st}"));
        }
        let mut sm_count: c_int = 16;
        // SAFETY: `dev` is a valid CUDA device ordinal and `sm_count` is a valid out-pointer.
        let _ = unsafe {
            (api.cu_dev_attr)(&mut sm_count, CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT, dev)
        };
        let mut ctx: CuHandle = ptr::null_mut();
        // SAFETY: `dev` is a valid CUDA device ordinal and `ctx` is a valid out-pointer.
        let st = unsafe { (api.cu_ctx_create)(&mut ctx, 0, dev) };
        if st != CUDA_SUCCESS {
            return Err(format!("cuCtxCreate_v2 failed: {st}"));
        }
        let mut guard = Self {
            api,
            bdf: bdf.to_string(),
            ctx,
            module: ptr::null_mut(),
            event: ptr::null_mut(),
            bufs: Vec::new(),
            work_in_flight: false,
            teardown_tx: Some(teardown_tx),
        };
        let mut ev: CuHandle = ptr::null_mut();
        // SAFETY: `guard.ctx` is current on this thread and `ev` is a valid out-pointer.
        let st = unsafe { (guard.api.cu_event_create)(&mut ev, CU_EVENT_DISABLE_TIMING) };
        if st != CUDA_SUCCESS {
            return Err(format!("cuEventCreate failed: {st}"));
        }
        guard.event = ev;
        Ok((guard, sm_count.max(1)))
    }

    fn load_ptx(&mut self, ptx: &str, entry: &str) -> Result<CuHandle, String> {
        let c_ptx = CString::new(ptx).map_err(|_| "PTX contains NUL".to_string())?;
        let mut module: CuHandle = ptr::null_mut();
        // SAFETY: `self.ctx` is current, `c_ptx` is NUL-terminated PTX source, and `module` is a
        // valid out-pointer.
        let st = unsafe { (self.api.cu_mod_load_data)(&mut module, c_ptx.as_ptr().cast()) };
        if st != CUDA_SUCCESS {
            return Err(format!("cuModuleLoadData failed: {st}"));
        }
        self.module = module;
        let c_entry = CString::new(entry).map_err(|_| "invalid entry".to_string())?;
        let mut func: CuHandle = ptr::null_mut();
        // SAFETY: `module` was returned by `cuModuleLoadData` above, `c_entry` is NUL-terminated,
        // and `func` is a valid out-pointer.
        let st = unsafe { (self.api.cu_mod_get_fn)(&mut func, module, c_entry.as_ptr()) };
        if st != CUDA_SUCCESS {
            return Err(format!("cuModuleGetFunction({entry}) failed: {st}"));
        }
        Ok(func)
    }

    fn alloc(&mut self, bytes: usize) -> Result<u64, String> {
        let mut ptr_dev = 0u64;
        // SAFETY: `self.ctx` is current on this thread and `ptr_dev` is a valid out-pointer.
        let st = unsafe { (self.api.cu_mem_alloc)(&mut ptr_dev, bytes) };
        if st != CUDA_SUCCESS {
            return Err(format!("cuMemAlloc_v2({bytes}) failed: {st}"));
        }
        self.bufs.push(ptr_dev);
        Ok(ptr_dev)
    }

    /// Bounded event-polling wait on the default stream so a stalled kernel cannot wedge the
    /// watcher or hold `StateLock` indefinitely, while checking busy/fault/clock mid-slice.
    fn wait_slice_bounded<FBusy, FFault, FReadClock, FAcceptClock>(
        &mut self,
        label: &str,
        is_busy: &mut FBusy,
        check_fault: &mut FFault,
        read_clock: &mut FReadClock,
        accept_clock: &mut FAcceptClock,
    ) -> Result<(), ProbeOutcome>
    where
        FBusy: FnMut() -> bool,
        FFault: FnMut() -> Option<String>,
        FReadClock: FnMut() -> Option<u32>,
        FAcceptClock: FnMut(u32),
    {
        // SAFETY: `self.event` is a live event created on `self.ctx` and null stream is the
        // CUDA default stream.
        let st = unsafe { (self.api.cu_event_record)(self.event, ptr::null_mut()) };
        if st != CUDA_SUCCESS {
            return Err(ProbeOutcome::Failed {
                reason: format!("cuEventRecord({label}) failed: {st}"),
            });
        }
        let deadline = Instant::now() + SLICE_TIMEOUT;
        loop {
            // SAFETY: `self.event` is a live event owned by `self` and recorded above.
            let st = unsafe { (self.api.cu_event_query)(self.event) };
            match st {
                CUDA_SUCCESS => {
                    self.work_in_flight = false;
                    // Do NOT call `read_clock()` after `CUDA_SUCCESS`: only samples confirmed in
                    // flight both before AND after the read count as in-work evidence.
                    return Ok(());
                }
                CUDA_ERROR_NOT_READY => {
                    let sampled = read_clock();
                    // Re-check the event AFTER reading the clock so a sample captured after the
                    // slice completed between `cuEventQuery` and `read_clock` is discarded.
                    // SAFETY: `self.event` remains live for the duration of `wait_slice_bounded`.
                    match unsafe { (self.api.cu_event_query)(self.event) } {
                        CUDA_ERROR_NOT_READY => {
                            if let Some(clk) = sampled {
                                accept_clock(clk);
                            }
                        }
                        CUDA_SUCCESS => {
                            self.work_in_flight = false;
                            return Ok(());
                        }
                        other => {
                            return Err(ProbeOutcome::Failed {
                                reason: format!("cuEventQuery({label}) failed: {other}"),
                            });
                        }
                    }
                    if let Some(reason) = check_fault() {
                        return Err(ProbeOutcome::Failed { reason });
                    }
                    if is_busy() {
                        return Err(ProbeOutcome::YieldedBusy);
                    }
                    if Instant::now() >= deadline {
                        return Err(ProbeOutcome::TimedOut {
                            reason: format!(
                                "{label} slice exceeded {} s synchronization deadline",
                                SLICE_TIMEOUT.as_secs()
                            ),
                        });
                    }
                    thread::sleep(SLICE_POLL_INTERVAL);
                }
                other => {
                    return Err(ProbeOutcome::Failed {
                        reason: format!("cuEventQuery({label}) failed: {other}"),
                    });
                }
            }
        }
    }

    fn hand_off_teardown(&mut self, handles: TeardownHandles) {
        let bdf = handles.bdf.clone();
        // Quarantine the GPU until the teardown worker confirms `cuCtxDestroy == CUDA_SUCCESS`.
        mark_teardown_pending(&bdf);
        match self.teardown_tx.take() {
            Some(tx) => {
                let (done_tx, done_rx) = mpsc::channel();
                match tx.send((handles, done_tx)) {
                    Ok(()) => {
                        // Bounded wait; the worker clears pending iff `destroy_step()` succeeds.
                        let _ = done_rx.recv_timeout(TEARDOWN_TIMEOUT);
                    }
                    Err(mpsc::SendError((unconfirmed, _))) => {
                        retain_exhausted_teardown(unconfirmed);
                    }
                }
            }
            None => {
                retain_exhausted_teardown(handles);
            }
        }
    }
}

impl Drop for CuContextGuard {
    fn drop(&mut self) {
        let bdf = self.bdf.clone();
        let mut handles = TeardownHandles {
            api: Arc::clone(&self.api),
            bdf,
            ctx: std::mem::replace(&mut self.ctx, ptr::null_mut()),
            module: std::mem::replace(&mut self.module, ptr::null_mut()),
            event: std::mem::replace(&mut self.event, ptr::null_mut()),
            bufs: std::mem::take(&mut self.bufs),
        };
        if self.work_in_flight {
            self.hand_off_teardown(handles);
            return;
        }
        // Normal synchronous cleanup when all GPU work has cleanly completed. If `cuCtxDestroy`
        // unexpectedly fails, hand the remaining context to the pre-spawned teardown worker so
        // the quarantine always has an active cleanup owner (and retains ownership if exhausted).
        if !handles.destroy_step() {
            self.hand_off_teardown(handles);
            return;
        }
        drop(self.teardown_tx.take());
    }
}

fn check_ecc_delta(
    nvml: Option<&NvmlApi>,
    bdf: &str,
    ecc_before: Option<EccSnapshot>,
    label: &str,
) -> Option<ProbeOutcome> {
    let before = ecc_before?;
    let after = nvml?.read_volatile_ecc(bdf)?;
    let (sbe, dbe) = after.delta_against(&before)?;
    Some(ProbeOutcome::Failed {
        reason: format!("{label} ECC delta (+{sbe} corrected, +{dbe} uncorrected)"),
    })
}

/// Runs the HBM streaming write+verify probe on `bdf` for `duration` (e.g. 1.5 s), verifying
/// that live `read_mem_clock_mhz()` matches `expected_mhz` within `clock_tol_mhz`.
pub fn run_hbm_probe<FBusy, FFault, FClk>(
    bdf: &str,
    duration: Duration,
    expected_mhz: f32,
    clock_tol_mhz: f32,
    mut is_busy: FBusy,
    mut check_fault: FFault,
    mut read_mem_clock_mhz: FClk,
) -> ProbeOutcome
where
    FBusy: FnMut() -> bool,
    FFault: FnMut() -> Option<String>,
    FClk: FnMut() -> Option<u32>,
{
    if is_gpu_teardown_pending(bdf) {
        return ProbeOutcome::SetupError {
            reason: format!("prior CUDA context teardown on {bdf} is still unconfirmed"),
        };
    }
    let Some(cuda) = CudaApi::open() else {
        return ProbeOutcome::Unavailable;
    };
    let nvml = NvmlApi::open();
    let ecc_before = nvml.as_ref().and_then(|n| n.read_volatile_ecc(bdf));

    let (mut guard, sm_count) = match CuContextGuard::create(Arc::clone(&cuda), bdf) {
        Ok(v) => v,
        Err(reason) => return ProbeOutcome::SetupError { reason },
    };
    let func = match guard.load_ptx(PTX_HBM_STREAM_VERIFY, "hbm_stream_verify") {
        Ok(f) => f,
        Err(reason) => return ProbeOutcome::SetupError { reason },
    };

    // 128 MiB streaming buffer (33,554,432 u32 words) + 4-byte error counter.
    let n_words: u32 = 32 * 1024 * 1024;
    let buf_bytes = (n_words as usize) * 4;
    let mut d_buf = match guard.alloc(buf_bytes) {
        Ok(p) => p,
        Err(reason) => return ProbeOutcome::SetupError { reason },
    };
    let mut d_err = match guard.alloc(4) {
        Ok(p) => p,
        Err(reason) => return ProbeOutcome::SetupError { reason },
    };
    let blocks = (sm_count as u32).saturating_mul(16).max(64);
    let threads = 256u32;

    let start = Instant::now();
    let mut total_bytes: u64 = 0;
    let mut seed: u32 = 0x5631_3030;
    let mut passes = 0u32;
    let mut slice_clock_matched = false;
    let mut last_slice_clock_mhz: Option<u32> = None;

    while passes < 2 || start.elapsed() < duration {
        if is_busy() {
            return ProbeOutcome::YieldedBusy;
        }
        if let Some(reason) = check_fault() {
            return ProbeOutcome::Failed { reason };
        }
        // SAFETY: `d_err` is a live 4-byte device allocation created via `guard.alloc(4)`.
        let st = unsafe { (cuda.cu_memset_d32)(d_err, 0, 1) };
        if st != CUDA_SUCCESS {
            return ProbeOutcome::Failed {
                reason: format!("cuMemsetD32 failed: {st}"),
            };
        }
        for mode in [0u32, 1u32] {
            let mut m = mode;
            let mut n = n_words;
            let mut s = seed;
            let mut params: [*mut c_void; 5] = [
                (&raw mut d_buf).cast(),
                (&raw mut n).cast(),
                (&raw mut s).cast(),
                (&raw mut m).cast(),
                (&raw mut d_err).cast(),
            ];
            guard.work_in_flight = true;
            // SAFETY: `func` is `hbm_stream_verify` on `guard`'s current context, and `params`
            // points to five valid stack arguments matching its PTX parameter signature.
            let st = unsafe {
                (cuda.cu_launch_kernel)(
                    func,
                    blocks,
                    1,
                    1,
                    threads,
                    1,
                    1,
                    0,
                    ptr::null_mut(),
                    params.as_mut_ptr(),
                    ptr::null_mut(),
                )
            };
            if st != CUDA_SUCCESS {
                return ProbeOutcome::Failed {
                    reason: format!("cuLaunchKernel(hbm) failed: {st}"),
                };
            }
        }
        if let Err(outcome) = guard.wait_slice_bounded(
            "hbm",
            &mut is_busy,
            &mut check_fault,
            &mut read_mem_clock_mhz,
            &mut |clk| {
                last_slice_clock_mhz = Some(clk);
                if (clk as f32 - expected_mhz).abs() <= clock_tol_mhz {
                    slice_clock_matched = true;
                }
            },
        ) {
            return outcome;
        }
        let mut errs: u32 = 0;
        // SAFETY: `errs` is a valid 4-byte host destination and `d_err` is a live 4-byte device buffer.
        let st = unsafe { (cuda.cu_memcpy_dtoh)((&raw mut errs).cast(), d_err, 4) };
        if st != CUDA_SUCCESS {
            return ProbeOutcome::Failed {
                reason: format!("cuMemcpyDtoH(err) failed: {st}"),
            };
        }
        if errs != 0 {
            return ProbeOutcome::Failed {
                reason: format!("HBM verify detected {errs} corrupted words"),
            };
        }
        if let Some(fail) = check_ecc_delta(nvml.as_ref(), bdf, ecc_before, "HBM") {
            return fail;
        }
        // Each pass writes 128 MiB + reads 128 MiB = 256 MiB.
        total_bytes = total_bytes.saturating_add((buf_bytes as u64) * 2);
        seed = seed.wrapping_add(0x9e37_79b9);
        passes += 1;
    }

    if let Some(reason) = check_fault() {
        return ProbeOutcome::Failed { reason };
    }
    if is_busy() {
        return ProbeOutcome::YieldedBusy;
    }
    // Require BOTH a matching sample observed during a verified slice AND a fresh matching
    // post-verification read (never let a post-work read satisfy the slice check or reuse a
    // stale reading if the final read fails).
    let final_clock_mhz = read_mem_clock_mhz();
    let final_matches =
        final_clock_mhz.is_some_and(|c| (c as f32 - expected_mhz).abs() <= clock_tol_mhz);
    if !slice_clock_matched || !final_matches {
        return ProbeOutcome::ClockNotApplied {
            requested_mhz: expected_mhz,
            observed_mhz: final_clock_mhz.or(last_slice_clock_mhz),
        };
    }
    let secs = start.elapsed().as_secs_f64().max(1e-6);
    let gbps = (total_bytes as f64 / 1e9 / secs) as f32;
    ProbeOutcome::Passed { metric: gbps }
}

/// Runs the SM local-register-file + FMA stress probe on `bdf` for `duration` (e.g. 2.0 s),
/// verifying that active `read_gpc_clock_mhz()` matches `expected_mhz` within `clock_tol_mhz`.
pub fn run_sm_probe<FBusy, FFault, FClk>(
    bdf: &str,
    duration: Duration,
    expected_mhz: f32,
    clock_tol_mhz: f32,
    mut is_busy: FBusy,
    mut check_fault: FFault,
    mut read_gpc_clock_mhz: FClk,
) -> ProbeOutcome
where
    FBusy: FnMut() -> bool,
    FFault: FnMut() -> Option<String>,
    FClk: FnMut() -> Option<u32>,
{
    if is_gpu_teardown_pending(bdf) {
        return ProbeOutcome::SetupError {
            reason: format!("prior CUDA context teardown on {bdf} is still unconfirmed"),
        };
    }
    let Some(cuda) = CudaApi::open() else {
        return ProbeOutcome::Unavailable;
    };
    let nvml = NvmlApi::open();
    let ecc_before = nvml.as_ref().and_then(|n| n.read_volatile_ecc(bdf));

    let (mut guard, sm_count) = match CuContextGuard::create(Arc::clone(&cuda), bdf) {
        Ok(v) => v,
        Err(reason) => return ProbeOutcome::SetupError { reason },
    };
    let func = match guard.load_ptx(PTX_SM_LRF_FMA_STRESS, "sm_lrf_fma_stress") {
        Ok(f) => f,
        Err(reason) => return ProbeOutcome::SetupError { reason },
    };

    let blocks = (sm_count as u32).saturating_mul(8).max(64);
    let threads = 256u32;
    let total_threads = (blocks as usize) * (threads as usize);
    // Each thread writes `[checksum_bits: u32, running_sig: u32]` (8 bytes).
    let mut d_out = match guard.alloc(total_threads * 8) {
        Ok(p) => p,
        Err(reason) => return ProbeOutcome::SetupError { reason },
    };
    let mut host_out = vec![[0u32; 2]; total_threads];
    let mut baseline: Option<Vec<[u32; 2]>> = None;

    let mut iters: u32 = SM_PROBE_ITERS;
    let mut alpha: f32 = SM_PROBE_ALPHA;
    let ref_pairs: Vec<[u32; 2]> = (0..threads)
        .map(|lane| {
            let (chk, sig) = sm_lrf_reference_lane(lane, iters, alpha);
            [chk.to_bits(), sig]
        })
        .collect();
    let start = Instant::now();
    // Wait past one 1 Hz hwmon refresh window before accepting `gpc_clock_mhz` samples so a
    // stale reading published before the candidate write and probe launch can never certify a rung.
    let gpc_fresh_after = (duration / 2).min(Duration::from_millis(1100));
    let mut total_flops: f64 = 0.0;
    let mut slices = 0u32;
    let mut peak_gpc_mhz: Option<u32> = None;

    while slices < 2 || start.elapsed() < duration {
        if is_busy() {
            return ProbeOutcome::YieldedBusy;
        }
        if let Some(reason) = check_fault() {
            return ProbeOutcome::Failed { reason };
        }
        let mut params: [*mut c_void; 3] = [
            (&raw mut d_out).cast(),
            (&raw mut iters).cast(),
            (&raw mut alpha).cast(),
        ];
        guard.work_in_flight = true;
        // SAFETY: `func` is `sm_lrf_fma_stress` on `guard`'s current context, and `params`
        // points to three valid stack arguments matching its PTX parameter signature.
        let st = unsafe {
            (cuda.cu_launch_kernel)(
                func,
                blocks,
                1,
                1,
                threads,
                1,
                1,
                0,
                ptr::null_mut(),
                params.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        if st != CUDA_SUCCESS {
            return ProbeOutcome::Failed {
                reason: format!("cuLaunchKernel(sm) failed: {st}"),
            };
        }
        if let Err(outcome) = guard.wait_slice_bounded(
            "sm",
            &mut is_busy,
            &mut check_fault,
            &mut || {
                if slices >= 1 && start.elapsed() >= gpc_fresh_after {
                    read_gpc_clock_mhz()
                } else {
                    None
                }
            },
            &mut |clk| {
                peak_gpc_mhz = Some(peak_gpc_mhz.map_or(clk, |p| p.max(clk)));
            },
        ) {
            return outcome;
        }
        // SAFETY: `host_out` has `total_threads` elements of `[u32; 2]` (8 bytes each), matching
        // `d_out`'s `total_threads * 8` byte allocation, and `wait_slice_bounded` confirmed completion.
        let st = unsafe {
            (cuda.cu_memcpy_dtoh)(host_out.as_mut_ptr().cast(), d_out, total_threads * 8)
        };
        if st != CUDA_SUCCESS {
            return ProbeOutcome::Failed {
                reason: format!("cuMemcpyDtoH(sm) failed: {st}"),
            };
        }
        // Every block executes identical per-lane math (`tid.x`), so all blocks MUST produce
        // bit-identical finite checksums AND undamped running bit-signatures matching the CPU
        // reference and repeating identically across slices.
        for pair in &host_out {
            if !f32::from_bits(pair[0]).is_finite() {
                return ProbeOutcome::Failed {
                    reason: "SM LRF stress produced non-finite output".into(),
                };
            }
        }
        let first_block: Vec<[u32; 2]> = host_out[..threads as usize].to_vec();
        if first_block != ref_pairs {
            return ProbeOutcome::Failed {
                reason: "SM LRF checksum or running signature did not match reference recurrence"
                    .into(),
            };
        }
        for blk in 1..blocks as usize {
            let off = blk * (threads as usize);
            for lane in 0..threads as usize {
                if host_out[off + lane] != first_block[lane] {
                    return ProbeOutcome::Failed {
                        reason: format!("SM LRF checksum mismatch on block {blk} lane {lane}"),
                    };
                }
            }
        }
        if let Some(ref exp) = baseline {
            if exp != &first_block {
                return ProbeOutcome::Failed {
                    reason: "SM LRF checksum diverged across slices".into(),
                };
            }
        } else {
            baseline = Some(first_block);
        }

        if let Some(fail) = check_ecc_delta(nvml.as_ref(), bdf, ecc_before, "SM/DRAM") {
            return fail;
        }
        total_flops += (total_threads as f64) * f64::from(iters) * 64.0;
        slices += 1;
    }

    if let Some(reason) = check_fault() {
        return ProbeOutcome::Failed { reason };
    }
    if is_busy() {
        return ProbeOutcome::YieldedBusy;
    }
    if peak_gpc_mhz.is_none_or(|c| (c as f32 - expected_mhz).abs() > clock_tol_mhz) {
        return ProbeOutcome::ClockNotApplied {
            requested_mhz: expected_mhz,
            observed_mhz: peak_gpc_mhz,
        };
    }
    let secs = start.elapsed().as_secs_f64().max(1e-6);
    let gflops = (total_flops / 1e9 / secs) as f32;
    ProbeOutcome::Passed { metric: gflops }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_ptx_kernels_are_well_formed() {
        assert!(PTX_HBM_STREAM_VERIFY.contains(".entry hbm_stream_verify"));
        assert!(PTX_HBM_STREAM_VERIFY.contains("atom.global.add.u32"));
        assert!(PTX_SM_LRF_FMA_STRESS.contains(".entry sm_lrf_fma_stress"));
        assert!(PTX_SM_LRF_FMA_STRESS.contains("fma.rn.f32"));
        assert!(!PTX_HBM_STREAM_VERIFY.contains('\0'));
        assert!(!PTX_SM_LRF_FMA_STRESS.contains('\0'));
    }

    #[test]
    fn sm_stress_recurrence_stays_finite_for_all_256_lanes_at_configured_iters() {
        let mut prev = None;
        for lane in 0..256u32 {
            let (val, sig) = sm_lrf_reference_lane(lane, SM_PROBE_ITERS, SM_PROBE_ALPHA);
            assert!(
                val.is_finite() && val.abs() > 1e-6 && val.abs() < 64.0,
                "lane {lane} produced invalid checksum {val}"
            );
            assert_ne!(sig, 0, "lane {lane} running bit-signature collapsed to 0");
            if let Some((p_val, p_sig)) = prev {
                assert_ne!(
                    val.to_bits(),
                    p_val,
                    "lane {lane} collapsed to previous lane"
                );
                assert_ne!(
                    sig, p_sig,
                    "lane {lane} signature collapsed to previous lane"
                );
            }
            prev = Some((val.to_bits(), sig));
        }
    }

    #[test]
    fn sm_stress_signature_detects_forward_pass_low_bit_transient() {
        let (_, ref_sig) = sm_lrf_reference_lane(0, SM_PROBE_ITERS, SM_PROBE_ALPHA);
        // Inject a single 1-ULP flip in forward-pass accumulator `f[0]` on iteration 0 and verify
        // the signature captures it even though later contractive steps damp the final float.
        let f18 = SM_PROBE_ALPHA;
        let f17 = 0.25f32;
        let f19 = 1.0f32 / 256.0f32;
        let step = f32::from_bits(0x3D00_0000);
        let mut f = [0.0f32; 16];
        f[0] = f19;
        for i in 1..16 {
            f[i] = f[i - 1] + step;
        }
        let mut sig: u32 = 0;
        for iter in 0..SM_PROBE_ITERS {
            for slot in &mut f {
                *slot = slot.mul_add(f17, f19);
            }
            if iter == 0 {
                f[0] = f32::from_bits(f[0].to_bits() ^ 1);
            }
            sig = sig.rotate_left(1);
            for slot in &f {
                sig ^= slot.to_bits();
            }
            for i in 0..15 {
                f[i] = f[i].mul_add(f18, f[i + 1]);
            }
            f[15] = f[15].mul_add(f18, f[0]);
            sig = sig.rotate_left(1);
            for slot in &f {
                sig ^= slot.to_bits();
            }
        }
        assert_ne!(sig, ref_sig);
    }

    #[test]
    fn ecc_snapshot_ignores_failed_reads_and_catches_real_deltas() {
        // Failed baseline corrected read + valid follow-up `5` must NOT report a false 0->5 delta.
        let before = EccSnapshot {
            corrected: None,
            uncorrected: Some(0),
        };
        let after = EccSnapshot {
            corrected: Some(5),
            uncorrected: Some(0),
        };
        assert_eq!(after.delta_against(&before), None);

        // Real 0 -> 5 increase MUST fail.
        let before_ok = EccSnapshot {
            corrected: Some(0),
            uncorrected: Some(0),
        };
        assert_eq!(after.delta_against(&before_ok), Some((5, 0)));
    }

    mod mock_cuda {
        use super::*;
        use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

        pub static QUERY_SEQ: Mutex<Vec<c_int>> = Mutex::new(Vec::new());
        pub static DESTROY_FAIL_COUNT: AtomicUsize = AtomicUsize::new(0);
        pub static DESTROY_CALLS: AtomicUsize = AtomicUsize::new(0);
        pub static DESTROY_RC: AtomicI32 = AtomicI32::new(CUDA_SUCCESS);

        unsafe extern "C" fn ok_init(_: c_uint) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_dev_by_bus(_: *mut c_int, _: *const c_char) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_dev_attr(_: *mut c_int, _: c_int, _: c_int) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_ctx_create(_: *mut CuHandle, _: c_uint, _: c_int) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn mock_ctx_destroy(_: CuHandle) -> c_int {
            let n = DESTROY_CALLS.fetch_add(1, Ordering::SeqCst);
            let fails = DESTROY_FAIL_COUNT.load(Ordering::SeqCst);
            if n < fails {
                DESTROY_RC.load(Ordering::SeqCst)
            } else {
                CUDA_SUCCESS
            }
        }
        unsafe extern "C" fn ok_ev_create(_: *mut CuHandle, _: c_uint) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_ev_destroy(_: CuHandle) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_ev_record(_: CuHandle, _: CuHandle) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn mock_ev_query(_: CuHandle) -> c_int {
            let mut seq = QUERY_SEQ.lock().unwrap();
            if seq.is_empty() {
                CUDA_SUCCESS
            } else {
                seq.remove(0)
            }
        }
        unsafe extern "C" fn ok_mod_load(_: *mut CuHandle, _: *const c_void) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_mod_unload(_: CuHandle) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_mod_get(_: *mut CuHandle, _: CuHandle, _: *const c_char) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_mem_alloc(_: *mut u64, _: usize) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_mem_free(_: u64) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_memset(_: u64, _: c_uint, _: usize) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_memcpy(_: *mut c_void, _: u64, _: usize) -> c_int {
            CUDA_SUCCESS
        }
        unsafe extern "C" fn ok_launch(
            _: CuHandle,
            _: c_uint,
            _: c_uint,
            _: c_uint,
            _: c_uint,
            _: c_uint,
            _: c_uint,
            _: c_uint,
            _: CuHandle,
            _: *mut *mut c_void,
            _: *mut *mut c_void,
        ) -> c_int {
            CUDA_SUCCESS
        }

        pub fn api() -> Arc<CudaApi> {
            Arc::new(CudaApi {
                _lib: DlHandle(ptr::null_mut()),
                cu_init: ok_init,
                cu_dev_by_bus: ok_dev_by_bus,
                cu_dev_attr: ok_dev_attr,
                cu_ctx_create: ok_ctx_create,
                cu_ctx_destroy: mock_ctx_destroy,
                cu_event_create: ok_ev_create,
                cu_event_destroy: ok_ev_destroy,
                cu_event_record: ok_ev_record,
                cu_event_query: mock_ev_query,
                cu_mod_load_data: ok_mod_load,
                cu_mod_unload: ok_mod_unload,
                cu_mod_get_fn: ok_mod_get,
                cu_mem_alloc: ok_mem_alloc,
                cu_mem_free: ok_mem_free,
                cu_memset_d32: ok_memset,
                cu_memcpy_dtoh: ok_memcpy,
                cu_launch_kernel: ok_launch,
            })
        }
    }

    static MOCK_CUDA_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn wait_slice_bounded_discards_clock_sample_if_event_completes_during_read() {
        let _guard = MOCK_CUDA_TEST_LOCK.lock().unwrap();
        let api = mock_cuda::api();
        mock_cuda::DESTROY_FAIL_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);
        mock_cuda::DESTROY_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);

        // First query: NOT_READY -> clock reads 1053 -> post-read query: SUCCESS -> MUST discard!
        *mock_cuda::QUERY_SEQ.lock().unwrap() = vec![CUDA_ERROR_NOT_READY, CUDA_SUCCESS];
        let mut ctx_guard = CuContextGuard {
            api: Arc::clone(&api),
            bdf: "0000:fa:00.0".into(),
            ctx: ptr::null_mut(),
            module: ptr::null_mut(),
            event: ptr::null_mut(),
            bufs: Vec::new(),
            work_in_flight: true,
            teardown_tx: None,
        };
        let mut accepted = Vec::new();
        ctx_guard
            .wait_slice_bounded(
                "hbm",
                &mut || false,
                &mut || None,
                &mut || Some(1053),
                &mut |clk| accepted.push(clk),
            )
            .unwrap();
        assert!(
            accepted.is_empty(),
            "post-completion clock sample must be discarded"
        );
        assert!(!ctx_guard.work_in_flight);

        // First query: NOT_READY -> clock reads 1053 -> post-read query: NOT_READY -> accepted!
        // Next poll: SUCCESS.
        *mock_cuda::QUERY_SEQ.lock().unwrap() =
            vec![CUDA_ERROR_NOT_READY, CUDA_ERROR_NOT_READY, CUDA_SUCCESS];
        ctx_guard.work_in_flight = true;
        ctx_guard
            .wait_slice_bounded(
                "sm",
                &mut || false,
                &mut || None,
                &mut || Some(1425),
                &mut |clk| accepted.push(clk),
            )
            .unwrap();
        assert_eq!(accepted, vec![1425]);
    }

    #[test]
    fn teardown_retry_exhaustion_retains_owner_and_surfaces_terminal_state() {
        let _guard = MOCK_CUDA_TEST_LOCK.lock().unwrap();
        let api = mock_cuda::api();
        let dummy_ctx = 0x1000usize as CuHandle;

        // Helper to spawn a fast test worker (3 retries, 0 ms delay) and join it.
        let spawn_fast_worker = || {
            let (tx, rx) = mpsc::channel::<(TeardownHandles, mpsc::Sender<bool>)>();
            let handle = thread::spawn(move || {
                if let Ok((h, done_tx)) = rx.recv() {
                    run_teardown_worker(h, done_tx, 3, Duration::ZERO);
                }
            });
            (tx, handle)
        };

        // 1) In-flight teardown exhausting retries retains handle & marks exhausted.
        let bdf_inflight = "0000:fb:00.0";
        mock_cuda::DESTROY_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
        mock_cuda::DESTROY_FAIL_COUNT.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        mock_cuda::DESTROY_RC.store(999, std::sync::atomic::Ordering::SeqCst);
        let (tx1, worker1) = spawn_fast_worker();
        {
            let _cg = CuContextGuard {
                api: Arc::clone(&api),
                bdf: bdf_inflight.into(),
                ctx: dummy_ctx,
                module: ptr::null_mut(),
                event: ptr::null_mut(),
                bufs: Vec::new(),
                work_in_flight: true,
                teardown_tx: Some(tx1),
            };
        }
        worker1.join().unwrap();
        assert!(is_gpu_teardown_pending(bdf_inflight));
        assert!(exhausted_teardown_gpus().contains(&bdf_inflight.to_string()));
        {
            let reg = teardown_registry().lock().unwrap();
            assert!(reg
                .retained
                .iter()
                .any(|h| h.bdf == bdf_inflight && h.ctx == dummy_ctx));
        }

        // 2) Synchronous teardown whose initial destroy fails hands off and retains on exhaustion.
        let bdf_sync = "0000:fc:00.0";
        mock_cuda::DESTROY_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
        mock_cuda::DESTROY_FAIL_COUNT.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        let (tx2, worker2) = spawn_fast_worker();
        {
            let _cg = CuContextGuard {
                api: Arc::clone(&api),
                bdf: bdf_sync.into(),
                ctx: dummy_ctx,
                module: ptr::null_mut(),
                event: ptr::null_mut(),
                bufs: Vec::new(),
                work_in_flight: false,
                teardown_tx: Some(tx2),
            };
        }
        worker2.join().unwrap();
        assert!(is_gpu_teardown_pending(bdf_sync));
        assert!(exhausted_teardown_gpus().contains(&bdf_sync.to_string()));
        {
            let reg = teardown_registry().lock().unwrap();
            assert!(reg
                .retained
                .iter()
                .any(|h| h.bdf == bdf_sync && h.ctx == dummy_ctx));
        }

        // 3) Retry that succeeds on attempt 2 clears quarantine and does NOT retain or mark exhausted.
        let bdf_recover = "0000:fd:00.0";
        mock_cuda::DESTROY_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
        mock_cuda::DESTROY_FAIL_COUNT.store(2, std::sync::atomic::Ordering::SeqCst);
        let (tx3, worker3) = spawn_fast_worker();
        {
            let _cg = CuContextGuard {
                api: Arc::clone(&api),
                bdf: bdf_recover.into(),
                ctx: dummy_ctx,
                module: ptr::null_mut(),
                event: ptr::null_mut(),
                bufs: Vec::new(),
                work_in_flight: true,
                teardown_tx: Some(tx3),
            };
        }
        worker3.join().unwrap();
        assert!(!is_gpu_teardown_pending(bdf_recover));
        assert!(!exhausted_teardown_gpus().contains(&bdf_recover.to_string()));

        // Clean up test entries from global registry so sibling tests see clean state.
        let mut reg = teardown_registry().lock().unwrap();
        reg.exhausted.remove(bdf_inflight);
        reg.exhausted.remove(bdf_sync);
        reg.retained
            .retain(|h| h.bdf != bdf_inflight && h.bdf != bdf_sync);
    }
}
