//! The BAR2 window of a Turing GPU run by GSP-RM: set up and checked at boot, taken back before GSP-RM stops.
//! `gsp_bar2_window=1` only checks it, 2 also times it, 3 writes the GPU's page tables through it. With the parameter
//! off nothing here touches the GPU or sends an RPC.
//! The tables and the check are [`gsp_bar2`].

use core::ffi::c_void;

use nv_rs_core::gpu::chip_arch::ArchFamily;
use nv_rs_core::gpu::ga10x_gsp::VfTlbInvalidate;
use nv_rs_core::mmu::gsp_bar2::{self, Step};

use crate::bar2_io;
use crate::ga10x::Ga10xGpu;
use crate::ga10x_gsp::{error, note, now_ns};
use crate::ga10x_mem::PtPath;
use crate::ga10x_objects::free_space;

const EIO: i32 = -5;
const ENOMEM: i32 = -12;

unsafe extern "C" {
    fn nv_rs_gsp_bar2_window_param() -> u32;
    fn nv_rs_pci_bar2_map(pci: *mut c_void, bytes: u64) -> i32;
    fn nv_rs_pci_bar2_unmap(pci: *mut c_void);
}

struct Bar2<'a>(&'a mut Ga10xGpu);

impl gsp_bar2::Io for Bar2<'_> {
    fn write_table(&mut self, pa: u64, entry: u64) -> Result<(), i32> {
        self.0.mem.try_wr64(pa, entry).map_err(|_| EIO)
    }
    fn flush(&mut self) -> Result<(), i32> {
        self.0.mem.fb_flush()
    }
    fn update_root(&mut self, entry: u64) -> Result<(), i32> {
        self.0.update_bar2_root(entry)
    }
    fn read_root(&mut self) -> u64 {
        self.0.mem.rd64(self.0.mem.info.bar2_pde)
    }
    fn invalidate(&mut self) -> Result<(), i32> {
        let mem = &self.0.mem;
        VfTlbInvalidate::TuringBar2(mem.info.bar2_pde).issue(
            || mem.invalidate_wait(),
            |reg, value| mem.regs.wr(reg, value),
        )
    }
    fn map_bar2(&mut self, _window: u64) -> Result<(), i32> {
        // The probe reads through `bar2_io`, which reaches BAR2 offset 0 through the adapter's uncached BAR2 mapping.
        // The write-combined window for page tables is a separate mapping (`Ga10xMem::map_pt_bar2`).
        // SAFETY: `pci` is the GPU's live adapter handle; the C side checks the range against the BAR.
        match unsafe { nv_rs_pci_bar2_map(self.0.pci, gsp_bar2::WINDOW_BYTES) } {
            0 => Ok(()),
            e => Err(e),
        }
    }
    fn unmap_bar2(&mut self) {
        // SAFETY: `pci` is the GPU's live adapter handle; the mapping is the one `map_bar2` made.
        unsafe { nv_rs_pci_bar2_unmap(self.0.pci) }
    }
    fn read_bar2(&mut self, offset: u32) -> Result<u32, i32> {
        bar2_io::read32(self.0.pci, offset).map_err(|_| EIO)
    }
    fn write_bar2(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        bar2_io::write32(self.0.pci, offset, value).map_err(|_| EIO)
    }
    fn read_bar0(&mut self, pa: u64) -> Result<u32, i32> {
        self.0.mem.try_rd32(pa)
    }
    fn write_bar0(&mut self, pa: u64, value: u32) -> Result<(), i32> {
        self.0.mem.try_wr32(pa, value)
    }
}

/// Sets the window up and logs one line with the result. A failure leaves the GPU as without the parameter.
#[inline(never)]
pub(crate) fn open(g: &mut Ga10xGpu) {
    // SAFETY: reads a module parameter.
    let mode = unsafe { nv_rs_gsp_bar2_window_param() };
    if mode == 0 || g.boot_id().arch_family() != Some(ArchFamily::Turing) {
        return;
    }
    let pci = g.pci;
    let block = g.mem.alloc_top(gsp_bar2::BLOCK_BYTES, 0x1000).unwrap_or(0);
    let window = gsp_bar2::window_base(g.mem.int_floor, g.mem.int_top).filter(|&w| block >= w);
    let (Some(window), true) = (window, g.mem.info.bar2_pde != 0) else {
        if block != 0 {
            g.mem.free(block, gsp_bar2::BLOCK_BYTES);
        }
        error(
            pci,
            b"BAR2 window: disabled, no room or no BAR2 root (tables, pool from, pool to, root)\0",
            block,
            g.mem.int_floor,
            g.mem.int_top,
            g.mem.info.bar2_pde,
        );
        return;
    };
    g.bar2_tables = block;
    match gsp_bar2::install(&mut Bar2(g), window, block) {
        Ok(entry) => {
            note(
                pci,
                b"BAR2 window: check passed (video memory, bytes, tables, root entry)\0",
                window,
                gsp_bar2::WINDOW_BYTES,
                block,
                entry,
            );
            match mode {
                2 => measure(g, window),
                3 => use_for_tables(g, window),
                _ => {}
            }
        }
        Err(f) => {
            // tables the hardware may still reach stay allocated; `close` tries again
            if f.withdrawn {
                g.mem.free(block, gsp_bar2::BLOCK_BYTES);
                g.bar2_tables = 0;
            }
            let what: &'static [u8] = match f.step {
                Step::Tables => b"BAR2 window: disabled, table write failed (error, words, root entry, withdrawn)\0",
                Step::UpdateRoot => b"BAR2 window: disabled, UPDATE_BAR_PDE failed (error or RM status, words, root entry, withdrawn)\0",
                Step::Invalidate => b"BAR2 window: disabled, TLB invalidate failed (error, words, root entry, withdrawn)\0",
                Step::RootEntry => b"BAR2 window: disabled, GSP-RM's root lacks the entry (error, words, root entry, withdrawn)\0",
                Step::Map => b"BAR2 window: disabled, BAR2 not mapped (error, words, root entry, withdrawn)\0",
                Step::Check => b"BAR2 window: disabled, check failed (error, words, root entry, withdrawn)\0",
            };
            error(
                pci,
                what,
                f.error as u64,
                f.words,
                f.root_entry,
                u64::from(f.withdrawn),
            );
        }
    }
}

/// Page table access moves to the window. If that fails it stays where it was, on BAR1 or PRAMIN.
fn use_for_tables(g: &mut Ga10xGpu, window: u64) {
    match g.mem.map_pt_bar2(window) {
        Ok(()) => note(
            g.pci,
            b"BAR2 window: page tables use it (from, BAR1 window beside it)\0",
            window,
            u64::from(g.mem.pt_bar1_covers(window)),
            0,
            0,
        ),
        Err(e) => error(
            g.pci,
            b"BAR2 window: disabled, not mapped write-combined, page tables stay as without it (error)\0",
            e as u64,
            0,
            0,
            0,
        ),
    }
}

/// Bytes one timed mapping covers.
const TIMED_BYTES: u64 = 1 << 30;
const TIMED_ROUNDS: u32 = 3;

/// Times page table work through each path with the driver's own map and unmap code, and logs one line a path. The
/// tables hang under a root that no VA space uses, so the GPU never walks them and the mapped addresses do not matter.
/// Runs before the pool has users: the part below the window is held meanwhile, so all paths use tables in the window.
#[inline(never)]
fn measure(g: &mut Ga10xGpu, window: u64) {
    let pci = g.pci;
    let below = window - g.mem.int_floor;
    let filler = if !g.mem.pt_bar1_covers(window) {
        None
    } else if below == 0 {
        Some(0)
    } else {
        g.mem.alloc(below, 0x1000)
    };
    let Some(filler) = filler else {
        error(
            pci,
            b"BAR2 window: not timed, no BAR1 window over it or pool in use\0",
            below,
            0,
            0,
            0,
        );
        return;
    };
    let paths: [(PtPath, &'static [u8]); 3] = [
        (
            PtPath::Bar1,
            b"page table time, BAR1, 1 GiB (ns: map 4K, unmap 4K, map 64K, unmap 64K)\0",
        ),
        (
            PtPath::Pramin,
            b"page table time, PRAMIN, 1 GiB (ns: map 4K, unmap 4K, map 64K, unmap 64K)\0",
        ),
        (
            PtPath::Bar2,
            b"page table time, BAR2, 1 GiB (ns: map 4K, unmap 4K, map 64K, unmap 64K)\0",
        ),
    ];
    for (path, what) in paths {
        let on_path = match path {
            PtPath::Bar1 => Ok(()),
            PtPath::Pramin => {
                g.mem.drain_pt_writes();
                g.mem.unmap_pt_bar1();
                Ok(())
            }
            PtPath::Bar2 => g.mem.map_pt_bar2(window),
        };
        // the odd start keeps the mapping code from using larger pages
        match on_path.and_then(|()| Ok((time_map(g, 0x1000)?, time_map(g, 0x1_0000)?))) {
            Ok((small, big)) => note(pci, what, small.0, small.1, big.0, big.1),
            Err(e) => error(
                pci,
                b"BAR2 window: timing failed (error)\0",
                e as u64,
                0,
                0,
                0,
            ),
        }
    }
    g.mem.drain_pt_writes();
    g.mem.unmap_pt_bar2();
    if let Err(e) = g.mem.remap_pt_bar1() {
        error(
            pci,
            b"BAR2 window: BAR1 page table window not mapped again, using PRAMIN (error)\0",
            e as u64,
            0,
            0,
            0,
        );
    }
    if filler != 0 {
        g.mem.free(filler, below);
    }
}

/// The shortest of [`TIMED_ROUNDS`] map and unmap times in ns for [`TIMED_BYTES`] from physical address `phys`, table
/// allocation and the flush that ends each update included, the TLB invalidate not.
#[inline(never)]
fn time_map(g: &mut Ga10xGpu, phys: u64) -> Result<(u64, u64), i32> {
    const VA: u64 = 0x10_0000_0000;
    const PAGES: u64 = TIMED_BYTES >> 12;
    let mut best = (u64::MAX, u64::MAX);
    for _ in 0..TIMED_ROUNDS {
        let root = g.mem.alloc(0x1000, 0x1000).ok_or(ENOMEM)?;
        // mapping and `free_space` need the root's table list
        if let Err(e) = g.mem.register_vas_pages(root, &[root]) {
            g.mem.free(root, 0x1000);
            return Err(e);
        }
        let start = now_ns();
        let mapped = g
            .mem
            .map4k_range_vram(root, VA, phys, PAGES, 0)
            .and_then(|()| g.flush_pt_writes());
        let middle = now_ns();
        let unmapped = mapped
            .and_then(|()| g.mem.unmap4k_range(root, VA, PAGES))
            .and_then(|()| g.flush_pt_writes());
        let end = now_ns();
        g.mem.invalidate_pd0_cache_root(root);
        free_space(g, root);
        unmapped?;
        best = (best.0.min(middle - start), best.1.min(end - middle));
    }
    Ok(best)
}

/// Moves page table access off the window, then takes the root entry back while GSP-RM still runs. UVM no longer writes
/// or frees its tables in the window (`nv_rs_uvm_vid_area_ending`); they stay there until the pool goes. The tables the
/// caller still changes afterwards (dynamic BAR1) go the way they went without the window. The caller drops the pool and
/// stops GSP-RM next, so a failure is only logged. The RPC waits up to 10 s for a stuck GSP-RM. It is not sent if an RPC
/// timed out and none was answered since, or if it could cost GSP-RM the unload request (one more timeout would make it
/// fatal, or only one page of the command queue is free): that leaves the entry in place, as a timeout here would, and
/// nothing accesses BAR2 any more. After an `open` that got no reply for another reason, this sends the first withdrawal.
#[inline(never)]
pub(crate) fn close(g: &mut Ga10xGpu) {
    let block = core::mem::take(&mut g.bar2_tables);
    if block == 0 {
        return;
    }
    let live = g.mem.bar1_hw_live();
    if g.mem.pt_bar2_in_use() {
        let [inside, below, uvm, bar1] = g.mem.pt_counts;
        note(
            g.pci,
            b"BAR2 window: page tables made (in it, below it, UVM's in it, dynamic BAR1's)\0",
            inside,
            below,
            uvm,
            bar1,
        );
        if live {
            g.mem.drain_pt_writes();
        }
        g.mem.unmap_pt_bar2();
    }
    let running = g.transport_running();
    if !g.transport_answers() || !live {
        // the question stops a transport whose status queue is stuck, but the unload request is still sent into it
        if running {
            g.keep_transport_for_unload();
        }
        note(
            g.pci,
            b"BAR2 window: not taken back, GSP-RM or the GPU does not answer (tables)\0",
            block,
            0,
            0,
            0,
        );
        return;
    }
    let taken_back = gsp_bar2::withdraw(&mut Bar2(g));
    g.keep_transport_for_unload();
    match taken_back {
        Ok(()) => {
            g.mem.free(block, gsp_bar2::BLOCK_BYTES);
            note(g.pci, b"BAR2 window: taken back (tables)\0", block, 0, 0, 0);
        }
        Err(e) => error(
            g.pci,
            b"BAR2 window: not taken back before GSP-RM stops (error or RM status, tables)\0",
            e as u64,
            block,
            0,
            0,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ga10x::{get, with_test_control_gpu};
    use crate::ga10x_gsp::{
        set_test_bar2_param, with_test_gmc_pci, with_test_malformed_reply_transport, with_test_rm_replies,
        with_test_running_no_send_transport,
    };
    use nv_rs_core::gpu::ga10x_gsp::{StaticInfo, SysmembarFlush};
    use nv_rs_core::gpu::gsp_rpc::func::UPDATE_BAR_PDE;

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_gsp_regs(on: bool);
        fn fixture_gsp_regs_of(pci: *mut c_void);
    }

    /// The kernel-unit adapter aborts on a register access, so reaching the end proves there was none.
    #[test]
    fn off_or_not_turing_touches_nothing() {
        const TU104: u32 = 0x1640_0000;
        const AD102: u32 = 0x1920_0000;
        let gpu = 0x7777_0041;
        for (mode, boot42) in [(0, TU104), (1, AD102), (2, AD102), (3, AD102)] {
            // asserts that no RPC was sent
            with_test_running_no_send_transport(|gsp| {
                gsp.set_test_boot42(boot42);
                with_test_control_gpu(gpu, gsp, || {
                    let g = get(gpu).expect("test gpu");
                    // a pool with room for the window, and a BAR2 root: only the gate can stop `open`
                    // SAFETY: the fixture's handle is owned here until the close below.
                    let pci = unsafe { fixture_pci_create() };
                    g.sys.open(pci, 0x1000).unwrap();
                    let info = StaticInfo {
                        bar2_pde: 0x1_0000,
                        ..StaticInfo::default()
                    };
                    g.mem
                        .init_zero_fb(pci, info, false, false, &mut g.sys)
                        .unwrap();
                    set_test_bar2_param(mode);
                    open(g);
                    set_test_bar2_param(0);
                    assert_eq!((g.bar2_tables, g.mem.int_used), (0, 0));
                    close(g);
                    g.mem.fini();
                    g.mem.free_sys_pool_after_gsp_stop(&mut g.sys);
                    assert!(g.sys.close());
                    // SAFETY: the pool is gone and the handle is still owned here.
                    assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
                });
            });
        }
    }

    /// The timed root is not one of `vas_server_pdes`: without its own table list nothing can be mapped into it.
    #[test]
    fn timing_maps_into_its_own_root_and_frees_every_table() {
        with_test_running_no_send_transport(|gsp| {
            with_test_control_gpu(0x7777_0047, gsp, || {
                let g = get(0x7777_0047).expect("test gpu");
                // SAFETY: the fixture's handle is owned here until the close below.
                let pci = unsafe { fixture_pci_create() };
                g.sys.open(pci, 0x1000).unwrap();
                g.mem
                    .init_zero_fb(pci, StaticInfo::default(), false, false, &mut g.sys)
                    .unwrap();
                g.mem.flush_mode = SysmembarFlush::LegacyUflush;
                // SAFETY: flags of the single-threaded test adapter; the handle stays open until they are off.
                unsafe { (fixture_gsp_regs(true), fixture_gsp_regs_of(pci)) };
                let timed = time_map(g, 0x1000);
                // SAFETY: as above.
                unsafe { fixture_gsp_regs(false) };
                assert!(timed.is_ok(), "{timed:?}");
                assert_eq!((g.mem.int_used, g.mem.test_vas_pages_len()), (0, 0));
                g.mem.fini();
                g.mem.free_sys_pool_after_gsp_stop(&mut g.sys);
                assert!(g.sys.close());
                // SAFETY: the pool is gone and the handle is still owned here.
                assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
            });
        });
    }

    #[test]
    fn a_full_queue_counts_as_a_timeout_for_rpc_too() {
        set_test_bar2_param(1);
        with_test_running_no_send_transport(|gsp| {
            gsp.set_test_cmdq_full(true);
            assert_eq!(gsp.rpc(UPDATE_BAR_PDE, &[0; 24], &mut [0; 24]), Err(crate::ga10x_gsp::ETIMEDOUT));
            assert!(gsp.rpc_timed_out);
        });
        set_test_bar2_param(0);
    }

    /// Suspend and unload must not wait for a stuck GSP-RM once more than the RPCs before did.
    #[test]
    fn close_sends_nothing_after_an_rpc_that_timed_out() {
        set_test_bar2_param(1);
        // asserts that no RPC was sent
        with_test_running_no_send_transport(|gsp| {
            assert!(gsp.may_send_optional_rpc());
            gsp.set_test_cmdq_full(true);
            with_test_control_gpu(0x7777_0045, gsp, || {
                let g = get(0x7777_0045).expect("test gpu");
                assert_eq!(g.update_bar2_root(0), Err(crate::ga10x_gsp::ETIMEDOUT));
                assert!(g.transport_running() && !g.transport_answers());
            });
            // room again: an RPC would be sent now
            gsp.set_test_cmdq_full(false);
            // an RPC refused before it is sent says nothing about GSP-RM: the timeout still counts
            let mut large = std::vec![0u8; 8 << 20];
            let len = large.len();
            assert_eq!(gsp.rpc_inplace(UPDATE_BAR_PDE, &mut large, len), Err(crate::ga10x_gsp::E2BIG));
            with_test_control_gpu(0x7777_0045, gsp, || {
                let g = get(0x7777_0045).expect("test gpu");
                // SAFETY: the fixture's handle is owned here until the close below.
                let pci = unsafe { fixture_pci_create() };
                g.sys.open(pci, 0x1000).unwrap();
                g.mem
                    .init_zero_fb(pci, StaticInfo::default(), false, false, &mut g.sys)
                    .unwrap();
                assert!(g.mem.bar1_hw_live());
                g.bar2_tables = g.mem.alloc_top(gsp_bar2::BLOCK_BYTES, 0x1000).unwrap();
                close(g);
                assert_eq!((g.bar2_tables, g.mem.int_used), (0, gsp_bar2::BLOCK_BYTES));
                g.mem.fini();
                g.mem.free_sys_pool_after_gsp_stop(&mut g.sys);
                assert!(g.sys.close());
                // SAFETY: the pool is gone and the handle is still owned here.
                assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
            });
        });
        set_test_bar2_param(0);
    }

    /// A status record that is never published whole stops the transport already when `close` asks whether it answers.
    #[test]
    fn a_stuck_status_queue_leaves_the_transport_up_for_the_unload_request() {
        use nv_rs_core::gpu::gsp_rpc::NVDM_TYPE_RM_RPC;
        for running in [true, false] {
            with_test_gmc_pci(&[(NVDM_TYPE_RM_RPC, &[0; 0x1800])], |gsp| {
                gsp.set_test_rx_stalled(running);
                with_test_control_gpu(0x7777_0047, gsp, || {
                    let g = get(0x7777_0047).expect("test gpu");
                    g.bar2_tables = 0x1000;
                    close(g);
                    assert_eq!((g.bar2_tables, g.transport_running()), (0, running));
                });
            });
        }
    }

    /// The reply to the withdrawal has a header that can be neither read nor skipped, which stops the transport.
    #[test]
    fn a_malformed_withdrawal_reply_leaves_the_transport_up_for_the_unload_request() {
        with_test_malformed_reply_transport(|gsp| {
            with_test_control_gpu(0x7777_0046, gsp, || {
                let g = get(0x7777_0046).expect("test gpu");
                // SAFETY: the fixture's handle is owned here until the close below.
                let pci = unsafe { fixture_pci_create() };
                g.sys.open(pci, 0x1000).unwrap();
                g.mem
                    .init_zero_fb(pci, StaticInfo::default(), false, false, &mut g.sys)
                    .unwrap();
                g.bar2_tables = g.mem.alloc_top(gsp_bar2::BLOCK_BYTES, 0x1000).unwrap();
                close(g);
                // not taken back: the tables stay allocated
                assert_eq!((g.bar2_tables, g.mem.int_used), (0, gsp_bar2::BLOCK_BYTES));
                assert!(g.transport_running());
                g.mem.fini();
                g.mem.free_sys_pool_after_gsp_stop(&mut g.sys);
                assert!(g.sys.close());
                // SAFETY: the pool is gone and the handle is still owned here.
                assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
            });
        });
    }

    /// Dynamic BAR1 still changes tables after `close`, so they must not go through BAR2 by then, lost GPU or not.
    #[test]
    fn close_moves_page_tables_off_the_window_even_when_the_gpu_is_gone() {
        with_test_running_no_send_transport(|gsp| {
            with_test_control_gpu(0x7777_0044, gsp, || {
                let g = get(0x7777_0044).expect("test gpu");
                // no adapter handle: `bar1_hw_live` is false
                (g.mem.int_floor, g.mem.int_top) = (0x200_0000, 0x6c0_0000);
                // SAFETY: a flag of the single-threaded test adapter.
                unsafe { fixture_gsp_regs(true) };
                g.mem.map_pt_bar2(0x5c0_0000).unwrap();
                g.bar2_tables = 0x6b0_0000;
                close(g);
                assert_eq!((g.mem.pt_bar2_in_use(), g.bar2_tables), (false, 0));
                let kinds: std::string::String =
                    crate::ga10x_mem::fixture_log::accesses().iter().map(|a| a.0 as char).collect();
                assert_eq!(kinds, "mu", "no access to a GPU that is gone");
                // SAFETY: as above.
                unsafe { fixture_gsp_regs(false) };
            });
        });
    }

    /// The probe reads through the BAR2 mapping `map_bar2` makes, and a read after `unmap_bar2` fails.
    #[test]
    fn the_probe_reads_only_through_its_own_mapping() {
        use nv_rs_core::mmu::gsp_bar2::Io as _;
        with_test_running_no_send_transport(|gsp| {
            with_test_control_gpu(0x7777_0048, gsp, || {
                let g = get(0x7777_0048).expect("test gpu");
                let mut io = Bar2(g);
                assert_eq!(io.read_bar2(0x10), Err(EIO), "no mapping yet");
                io.map_bar2(0x600_0000).unwrap();
                assert_eq!(io.read_bar2(0x10), Ok(0));
                assert_eq!(io.write_bar2(0x10, 1), Ok(()));
                io.unmap_bar2();
                assert_eq!(io.read_bar2(0x10), Err(EIO), "unmapped");
            });
        });
    }

    #[test]
    fn the_root_entry_goes_out_in_update_bar_pde() {
        with_test_rm_replies(
            &[(UPDATE_BAR_PDE, &[0; 24]), (UPDATE_BAR_PDE, &[0; 24])],
            |gsp| {
                with_test_control_gpu(0x7777_0042, gsp, || {
                    let g = get(0x7777_0042).expect("test gpu");
                    assert_eq!(g.update_bar2_root(0x006f_f402), Ok(()));
                    assert_eq!(g.update_bar2_root(0), Ok(()));
                });
                for (page, entry) in [(0, 0x006f_f402), (1, 0)] {
                    assert_eq!(
                        gsp.test_cmdq_payload(page, 24),
                        gsp_bar2::update_bar_pde(entry)
                    );
                }
            },
        );
    }
}
