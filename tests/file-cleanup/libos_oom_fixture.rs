//! Execute the actual native LibOS builder against dirty, faultable CPU backing.
extern crate nv_rs_core;
use nv_rs_core::dma::BackendError as Errno;
use nv_rs_core::gpu::{ga10x_gsp as fw, gsp_boot::GspFirmwareChipFamily, gsp_gmc};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr;
use std::rc::Rc;

const GSP_PAGE: u64 = fw::GSP_PAGE;
const QUEUE_BYTES: u64 = 3 * GSP_PAGE;

fn fw_errno(_: fw::Error) -> i32 { -22 }

#[derive(Default)]
struct State {
    calls: usize,
    fail: usize,
    pages: BTreeMap<u64, Vec<u8>>,
    flushed: Vec<u64>,
    published: bool,
}
struct LinuxDma(Rc<RefCell<State>>);
impl LinuxDma {
    fn step(&self) -> Result<(), i32> {
        let mut s = self.0.borrow_mut();
        s.calls += 1;
        if s.calls == s.fail { Err(-5) } else { Ok(()) }
    }
    // Also compile the unmodified baseline, which has no OOM initialization fence.
    #[allow(dead_code)]
    fn flush_backing(&self, backing: &u64) -> Result<(), Errno> {
        self.step().map_err(Errno)?;
        self.0.borrow_mut().flushed.push(*backing);
        Ok(())
    }
    unsafe fn shared_cpu_ptr(&self, _: &u64, _: &u64) -> Result<(*mut u8, usize), Errno> {
        // Exercise the builder's supported uncached-CPU-pointer path; no MMIO.
        Err(Errno(-5))
    }
}
#[derive(Clone, Copy, Default)]
struct DmaBuf { backing: u64, mapping: u64 }
impl DmaBuf {
    fn alloc_into(&mut self, dma: &mut LinuxDma, bytes: u64) -> Result<(), i32> {
        assert_eq!(self.backing, 0);
        dma.step()?;
        let mut s = dma.0.borrow_mut();
        self.backing = 0x1000_0000 + s.pages.len() as u64 * 0x100_0000;
        self.mapping = self.backing;
        assert!(s.pages.insert(self.backing, vec![0xa5; bytes as usize]).is_none());
        Ok(())
    }
    fn addr(&self) -> u64 { self.mapping }
    fn write(&self, dma: &mut LinuxDma, offset: u64, bytes: &[u8]) -> Result<(), i32> {
        dma.step()?;
        let mut s = dma.0.borrow_mut();
        for e in bytes.chunks_exact(fw::LIBOS_ARG_BYTES) {
            if fw::rd64(e, 0).unwrap() == fw::libos_id8(b"OOMRPT") {
                let pa = fw::rd64(e, 8).unwrap();
                assert_eq!(fw::rd64(e, 16).unwrap(), 16 * 1024);
                assert_eq!(&e[24..], &[1, 1, 0, 0, 0, 0, 0, 0]);
                assert_eq!(s.pages[&pa], vec![0; 16 * 1024]);
                assert!(s.flushed.contains(&pa), "publication before checked initialization fence");
                s.published = true;
            }
        }
        let page = s.pages.get_mut(&self.backing).unwrap();
        page[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }
}
struct Ga10xGsp {
    dma: LinuxDma,
    libos: DmaBuf,
    logs: [DmaBuf; 8],
    shm: DmaBuf,
    rmargs: DmaBuf,
    oom_report: DmaBuf,
    elem: *mut u8,
    shm_cpu: *mut u8,
    shm_bytes: usize,
    queues: fw::Queues,
    #[cfg(zero_fb_heap)]
    zero_fb_heap: DmaBuf,
    gmc: bool,
    strict: bool,
    fw_family: GspFirmwareChipFamily,
    pci: *mut c_void,
    log_mirror: [*mut u8; 8],
    log_seen: [u64; 8],
}
// libos_init's retained-capture and mirror calls. No capture is retained here, and no host mirror is allocated, so
// each ring is served live, as when a mirror cannot be had.
unsafe fn nv_rs_pci_gpu_id(_: *mut c_void) -> u32 { 0 }
fn drop_retained_logs_for_new_boot(_: u32) {}
fn alloc_zeroed(_: usize) -> *mut u8 { ptr::null_mut() }
impl Ga10xGsp {
    fn tu_falcons(&self) -> bool { fw::uses_tu_falcons(self.fw_family) }
    fn queues_init_gmc(&mut self) -> Result<(), i32> { self.dma.step() }
    fn note(&self, _: &[u8], _: u64, _: u64, _: u64, _: u64) {}
    #[allow(dead_code)]
    fn error(&self, _: &[u8], _: u64, _: u64, _: u64, _: u64) {}
}
include!("libos_oom_production.inc");

/// The calls made, and whether a failure was absorbed (boot continued without the OOM region).
fn run(profile: Option<usize>, fw_family: GspFirmwareChipFamily, fail: usize, strict: bool) -> (usize, bool) {
    let turing = fw::is_turing(fw_family);
    let zero_fb = fw::is_zero_fb_family(fw_family);
    nv_rs_core::profile::select(profile);
    let state = Rc::new(RefCell::new(State { fail, ..Default::default() }));
    let mut scratch = vec![0x5a; fw::MAX_ELEMENT_BYTES];
    let mut g = Ga10xGsp {
        dma: LinuxDma(state.clone()), libos: DmaBuf::default(), logs: [DmaBuf::default(); 8],
        shm: DmaBuf::default(), rmargs: DmaBuf::default(), oom_report: DmaBuf::default(),
        elem: scratch.as_mut_ptr(), shm_cpu: ptr::null_mut(), shm_bytes: 0,
        queues: fw::Queues::new(QUEUE_BYTES),
        #[cfg(zero_fb_heap)]
        zero_fb_heap: DmaBuf::default(),
        gmc: profile.is_some(), strict, fw_family,
        pci: ptr::null_mut(), log_mirror: [ptr::null_mut(); 8], log_seen: [0; 8],
    };
    assert!(!zero_fb || cfg!(zero_fb_heap));
    let result = g.libos_init();
    let s = state.borrow();
    // As stock, a failed OOM report setup only leaves the region out; gsp_strict=1 fails the boot instead.
    let absorbed = fail != 0 && result.is_ok();
    if absorbed {
        assert!(!strict, "gsp_strict=1 absorbed failure {fail} (profile={profile:?})");
        assert!(!s.published, "OOMRPT published after its setup failed");
        let args = &s.pages[&g.libos.addr()];
        assert!(args.chunks_exact(fw::LIBOS_ARG_BYTES).all(|e| fw::rd64(e, 0).unwrap() != fw::libos_id8(b"OOMRPT")));
    } else if fail != 0 {
        assert_eq!(result, Err(-5), "profile={profile:?} failure={fail}");
        assert_eq!(s.calls, fail, "continued after failure");
    } else {
        assert_eq!(result, Ok(()));
        #[cfg(zero_fb_heap)]
        if zero_fb {
            let heap = g.zero_fb_heap.addr();
            assert_ne!(heap, 0);
            let rm = &s.pages[&g.rmargs.addr()];
            assert_eq!(fw::rd64(rm, 0x48).unwrap(), heap);
            assert_eq!(fw::rd64(rm, 0x50).unwrap(), ZERO_FB_GSP_HEAP_BYTES);
            assert_eq!(s.pages[&heap].len() as u64, ZERO_FB_GSP_HEAP_BYTES);
        }
        let args = &s.pages[&g.libos.addr()];
        // LibOS2 (Turing): LOGINIT, LOGRM; LibOS3: the 580 path's three, a GMCAPI profile's eight
        let logs = if turing { 2 } else if profile.is_some() { 8 } else { 3 };
        let rmarg = &args[logs * 32..(logs + 1) * 32];
        assert_eq!(fw::rd64(rmarg, 0).unwrap(), fw::libos_id8(b"RMARGS"));
        assert_eq!(fw::rd64(rmarg, 8).unwrap(), g.rmargs.addr());
        let entry = &args[(logs + 1) * 32..(logs + 2) * 32];
        // every R620+ release appends the region (GSP_OOM_REPORT_BUFFER_SIZE), 615.71.09 has none
        if profile.is_some_and(|i| !nv_rs_core::profile::PROFILES[i].version.starts_with("615.")) {
            assert_eq!(fw::rd64(entry, 0).unwrap(), fw::libos_id8(b"OOMRPT"), "R620 missing OOMRPT");
            assert_eq!(fw::rd64(entry, 8).unwrap(), g.oom_report.addr());
            assert_ne!(g.oom_report.addr(), 0);
            assert!(s.published);
            assert!(args[(logs + 2) * 32..].iter().all(|&b| b == 0));
        } else {
            assert_eq!(g.oom_report.addr(), 0);
            assert!(!s.published);
            assert!(args[(logs + 1) * 32..].iter().all(|&b| b == 0));
        }
    }
    // The actual owner holds partial backing through an error. This fixture
    // never pretends to prove GPU quiescence or executes the native destructor.
    if g.oom_report.addr() != 0 { assert!(s.pages.contains_key(&g.oom_report.addr())); }
    (s.calls, absorbed)
}
fn main() {
    let mut runs = 0;
    let mut absorbed = 0;
    let cases = core::iter::once(None)
        .chain((0..nv_rs_core::profile::PROFILES.len()).map(Some))
        .flat_map(|profile| {
            [GspFirmwareChipFamily::Ad10x, GspFirmwareChipFamily::Tu10x].map(|family| (profile, family))
        });
    #[cfg(zero_fb_heap)]
    let cases = cases.chain([(None, GspFirmwareChipFamily::Gb20y)]);
    for (profile, family) in cases {
        for strict in [true, false] {
            let (calls, _) = run(profile, family, 0, strict);
            runs += 1;
            for fail in 1..=calls {
                absorbed += usize::from(run(profile, family, fail, strict).1);
                runs += 1;
            }
        }
    }
    assert!(absorbed > 0, "no OOM report setup failure was left out of the arguments");
    nv_rs_core::profile::select(None);
    println!("actual LibOS/OOM builder: {runs} success/failure cases passed ({absorbed} OOM setup failures left the region out); CPU backing only");
}
