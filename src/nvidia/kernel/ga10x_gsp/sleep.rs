//! GSP-RM saves itself to system memory for a sleep and goes on from there: with the 580 GSP ABI on GPUs that boot
//! through FSP and on Turing, with the 615 one (620 has the same) on Turing, GA10x and AD10x. On Turing, 615 and 620
//! need #1818, which boots them there; without it this is not reached. On all but the FSP ones Booter saves WPR2 and
//! loads it again (`kgspTeardown_TU102`, `kgspBootstrap_TU102`: the HALs of Turing to Ada, 615.71.09
//! `g_kernel_gsp_nvoc.c`).
//! The formats are in `nv_rs_core::gpu::gsp_sleep`.
use super::*;
use nv_rs_core::gpu::gsp_sleep;

impl Radix3 {
    /// Zeroed system memory that GSP-RM may write, under a radix3 table.
    fn alloc_save_area(pci: *mut c_void, bytes: u64) -> Result<Self, i32> {
        let (mut addr, mut handle) = (0u64, ptr::null_mut());
        // SAFETY: `pci` is the live adapter handle; a null image asks for zeroed pages.
        let rc = unsafe { nv_rs_gsp_radix3_alloc(pci, ptr::null(), bytes as usize, &mut addr, &mut handle) };
        if rc != 0 {
            return Err(rc);
        }
        Ok(Self { addr, bytes, handle })
    }

    fn page(&self, index: u64) -> u64 {
        // SAFETY: `handle` is null or a live table of this type.
        unsafe { nv_rs_gsp_radix3_page(self.handle, index as usize) }
    }
}

/// The system memory a sleep needs besides that for the clients' video memory.
#[derive(Clone, Copy)]
pub(crate) struct SaveArea {
    /// WPR2, under the table that `meta` points to.
    wpr: Radix3,
    /// GSP-RM's own video memory below WPR2, and the VGA workspace.
    heap: Radix3,
    /// `GspFwSRMeta`.
    meta: DmaBuf,
    /// GSP-RM was told about `heap`, so that stays until the teardown.
    heap_registered: bool,
    /// Saved for a hibernation, not for a suspend.
    hibernate: bool,
}

impl SaveArea {
    pub(super) fn free(&mut self, dma: &mut LinuxDma) {
        self.wpr.free();
        self.heap.free();
        self.heap_registered = false;
        self.meta.free(dma);
    }

    pub(super) fn abandon_pci(&mut self) {
        self.wpr.abandon_pci();
        self.heap.abandon_pci();
    }
}

/// The bytes of the `ALLOC_MEMORY` message for a list of `pages` pages.
fn heap_list_bytes(pages: u64) -> usize {
    nv_rs_core::gpu::gsp_rpc::AllocMemoryHeader::wire_header_bytes() + pages as usize * 8
}

/// Memory for one [`Ga10xGsp::sleep_register_heap`]: the page list, then the message.
pub(crate) struct HeapRequest(Bytes);

impl Ga10xGsp {
    /// A whole sleep, with the programs' memory: on GPUs that boot through FSP, and on AD10x. The other GPUs of
    /// [`Self::saves_itself`] have only the self-test so far.
    pub(crate) fn sleep_supported(&self) -> bool {
        self.saves_itself() && (!self.sleeps_through_booter() || self.fw_family == GspFirmwareChipFamily::Ad10x)
    }

    /// GSP-RM can save itself and boot from there.
    fn saves_itself(&self) -> bool {
        use nv_rs_core::gpu::gsp_boot::GspFirmwareChipFamily::{Ad10x, Ga10x};
        if self.gmc {
            return self.turing() || matches!(self.fw_family, Ga10x | Ad10x);
        }
        (self.turing() || fsp::boots_through_cot(self.fw_family)) && !fw::is_zero_fb_family(self.fw_family)
    }

    /// Of the GPUs that [`Self::saves_itself`] names, those whose WPR2 Booter saves and restores.
    fn sleeps_through_booter(&self) -> bool {
        !fsp::boots_through_cot(self.fw_family)
    }

    /// The payload bytes of one RPC record.
    fn rpc_record_bytes(&self) -> usize {
        use nv_rs_core::gpu::gsp_rpc::RPC_HEADER_BYTES;
        if self.gmc {
            // as `rpc_gmc` splits a request
            (gsp_gmc::gmc::max_rpc_size() as usize)
                .min(fw::MAX_ELEMENT_BYTES - ELEM_PAYLOAD)
                .saturating_sub(RPC_HEADER_BYTES)
        } else {
            fw::max_rpc_payload(RPC_ABI)
        }
    }

    /// Allocates the save area. GSP-RM's own video memory begins at `heap_end`; `comptag_bytes` is
    /// the size of its compression backing store.
    #[inline(never)]
    pub(crate) fn sleep_prepare(&mut self, heap_end: u64, comptag_bytes: u64) -> Result<(), i32> {
        if !self.saves_itself() {
            return Err(EOPNOTSUPP);
        }
        let mut page = Bytes::zeroed(gsp_sleep::SR_META_BYTES)?;
        let page = page.get();
        for off in (0..page.len()).step_by(4) {
            let word = self.wpr_meta.try_rd32(&self.dma, off as u64)?;
            fw::wr32(page, off, word).map_err(fw_errno)?;
        }
        // before FSP the driver chose the layout at the boot, so its `GspFwWprMeta` has the offsets
        if !self.sleeps_through_booter() {
            let [non_wpr_heap, frts] = self.wpr_offsets;
            gsp_sleep::set_layout_offsets(page, non_wpr_heap, frts);
        }
        let [non_wpr_heap, frts] = [0x60, 0x98].map(|at| fw::rd64(page, at).unwrap_or(0));
        let sizes = gsp_sleep::save_area_bytes(page).zip(gsp_sleep::heap_bytes(page, heap_end));
        self.note(
            b"sleep: non-WPR heap, FRTS, WPR2 bytes to save, heap bytes to save\0",
            non_wpr_heap,
            frts,
            sizes.map_or(0, |s| s.0),
            sizes.map_or(0, |s| s.1),
        );
        // AD10x needs the scrubber after it lost its power, when no file can be read yet; stock keeps its image from
        // the boot on (`kgspPrepareScrubberImageIfNeeded_TU102`)
        self.scrubber_load()?;
        let (wpr, heap) = sizes.ok_or(EINVAL)?;
        let heap = heap.checked_add(fw::align_up(comptag_bytes, GSP_PAGE)).ok_or(EINVAL)?;
        if fw::rpc_records_for(heap_list_bytes(heap.div_ceil(GSP_PAGE)), self.rpc_record_bytes())
            > fw::RPC_LARGE_MAX_RECORDS {
            return Err(E2BIG);
        }
        let flags = if self.gmc { page[0xf1] & gsp_sleep::SR_META_FLAG_CLOCK_BOOST } else { page[0xf1] };
        let out: &mut [u8; gsp_sleep::SR_META_BYTES] = page.try_into().map_err(|_| EINVAL)?;
        // As in stock, the area for GSP-RM's own video memory stays for as long as GSP-RM knows it from an earlier save;
        // the rest is of use for one resume only (`kgspFreeSuspendResumeData_TU102`).
        let known = self.save.heap.bytes == heap;
        if self.save.wpr.bytes != wpr {
            self.save.wpr.free();
        }
        self.save.meta.free(&mut self.dma);
        if !known {
            self.save.heap.free();
        }
        let allocated = self.sleep_allocate(wpr, heap, flags, out);
        if allocated.is_err() {
            self.save.wpr.free();
            self.save.meta.free(&mut self.dma);
            if !known {
                self.save.heap.free();
            }
        }
        allocated
    }

    /// After a sleep, also one without a save: frees what [`Self::sleep_prepare`] allocated and GSP-RM does not know.
    pub(crate) fn sleep_release(&mut self) {
        self.save.wpr.free();
        self.save.meta.free(&mut self.dma);
        self.frts.buf.free(&mut self.dma); // the scrubber's image, if the resume did not run it
        if !self.save.heap_registered {
            self.save.heap.free();
        }
    }

    fn sleep_allocate(
        &mut self,
        wpr: u64,
        heap: u64,
        flags: u8,
        meta: &mut [u8; gsp_sleep::SR_META_BYTES],
    ) -> Result<(), i32> {
        if self.save.wpr.bytes != wpr {
            self.save.wpr = Radix3::alloc_save_area(self.pci, wpr)?;
        }
        if self.save.heap.bytes != heap {
            self.save.heap = Radix3::alloc_save_area(self.pci, heap)?;
        }
        self.save.meta.alloc_into(&mut self.dma, GSP_PAGE)?;
        gsp_sleep::write_sr_meta(meta, self.save.wpr.addr(), wpr, flags);
        self.save.meta.write(&mut self.dma, 0, meta)
    }

    /// For the save area that [`Self::sleep_prepare`] allocated.
    pub(crate) fn sleep_heap_request(&self) -> Result<HeapRequest, i32> {
        let pages = self.save.heap.pages();
        let message = heap_list_bytes(pages).max(fw::MAX_ELEMENT_BYTES);
        Bytes::zeroed(pages as usize * 8 + message).map(HeapRequest)
    }

    /// `ALLOC_MEMORY` of the save area for GSP-RM's own video memory as the object `memory`; the RM status. Allocates
    /// no memory: it runs in the suspend callback too.
    #[inline(never)]
    pub(crate) fn sleep_register_heap(
        &mut self,
        client: u32,
        parent: u32,
        memory: u32,
        request: &mut HeapRequest,
    ) -> Result<u32, i32> {
        use nv_rs_core::gpu::gsp_rpc::{func, AllocMemoryHeader};
        let pages = self.save.heap.pages();
        let len = heap_list_bytes(pages);
        // nothing prepared, or a request for another save area
        if self.save.meta.addr() == 0 || request.0.get().len() != pages as usize * 8 + len.max(fw::MAX_ELEMENT_BYTES) {
            return Err(EINVAL);
        }
        let (list, buf) = request.0.get().split_at_mut(pages as usize * 8);
        // SAFETY: the allocation is 8-byte aligned kernel memory, initialized, and starts with `pages` words.
        let list = unsafe { core::slice::from_raw_parts_mut(list.as_mut_ptr().cast::<u64>(), pages as usize) };
        for (index, slot) in list.iter_mut().enumerate() {
            *slot = self.save.heap.page(index as u64);
        }
        let header = AllocMemoryHeader {
            client,
            device: parent,
            memory,
            class: 0x81,        // NV01_MEMORY_LIST_SYSTEM
            flags: 0x4000_0010, // MAPPING_NO_MAP, COHERENCY_UNCACHED, LOCATION_PCI, PHYSICALITY_NONCONTIGUOUS
            pte_adjust: 0,
            format: 0,
            length: self.save.heap.bytes,
            page_count: pages as u32,
        };
        header.encode(list, buf).map_err(|_| E2BIG)?;
        self.save.heap_registered = true; // also when the reply is lost
        self.rpc_inplace(func::ALLOC_MEMORY, buf, len).map(|(status, _)| status)
    }

    fn core_halted(&self) -> bool {
        let v = self.frd(GSP, RV + 0x388);
        v != u32::MAX && v & 0x10 != 0
    }

    /// After a resume that failed: whether the teardown has to ask GSP-RM to stop. Before FSP the teardown resets the
    /// core itself, and GSP-RM that did not start answers no RPC (as after a failed `boot`).
    fn may_run(&self) -> bool {
        !self.sleeps_through_booter() && !self.core_halted()
    }

    pub(crate) fn sleep_meta(&self) -> u64 {
        self.save.meta.addr()
    }

    /// What the next save is for.
    pub(crate) fn sleep_kind(&mut self, hibernate: bool) {
        self.save.hibernate = hibernate;
    }

    /// GSP-RM saves itself and stops.
    #[inline(never)]
    pub(crate) fn sleep_unload(&mut self) -> Result<(), i32> {
        let t0 = now_ns();
        let (reply, suspended) = if self.gmc {
            // fire-and-forget: no status comes back
            let suspended = self.suspend_gmc(gsp_sleep::suspend_flags(self.save.hibernate));
            (Ok((0, 0)), suspended)
        } else {
            let mut none = [0u8; 0];
            let request = gsp_sleep::unload_for_sleep(self.save.hibernate);
            let reply = self.rpc(function::UNLOADING_GUEST_DRIVER, &request, &mut none);
            (reply, poll_sleep(5_000_000, || self.frd(GSP, 0x040) == 0x8000_0000))
        };
        let halted = if self.sleeps_through_booter() {
            // `kgspTeardown_TU102` in `KGSP_UNLOAD_MODE_SR_SUSPEND`: Booter Unload saves WPR2. GSP-RM that did not
            // suspend is not saved; the teardown stops it (stock divergence SD-311).
            let meta = self.save.meta.addr();
            suspended && matches!(reply, Ok((0, _))) && self.wpr2_down([meta as u32, (meta >> 32) as u32])
        } else {
            poll_sleep(5_000_000, || self.core_halted())
        };
        self.note(
            b"sleep: GSP-RM unloaded (RPC result, suspended, halted, ms)\0",
            reply.map_or_else(|e| e as u64, |(status, _)| u64::from(status)),
            u64::from(suspended),
            u64::from(halted),
            (now_ns() - t0) / 1_000_000,
        );
        // a core that may still run gets the stop of the teardown
        self.running &= !halted;
        if halted && matches!(reply, Ok((0, _))) {
            Ok(())
        } else {
            self.dump(b"sleep: GSP-RM did not save itself\0");
            Err(EIO)
        }
    }

    /// After a sleep that kept this GSP-RM: powering the GPU on started a new generation of its DMA (`suspend_gen`). The
    /// next teardown refuses to turn bus mastering off for another generation than its own, and quarantines the GPU.
    pub(crate) fn sleep_adopt_dma_generation(&mut self) {
        // SAFETY: `pci` is the live adapter handle of this transport.
        self.suspend_gen = unsafe { crate::pci::nv_rs_pci_suspend_dma_gen(self.pci) };
    }

    /// The arguments of the last boot in system memory become those of a resume; the rest of the page stays. No memory
    /// is allocated: the programs' state is saved by now, and a failure here would lose it. The copy ends with the
    /// arguments of a resume, so it is small enough for the compiler to clear it without a `memset` call.
    #[inline(never)]
    fn sleep_resume_args(&mut self) -> Result<(), i32> {
        let mut args = [0u8; 0x60];
        let end = if self.gmc { gsp_gmc::rm_args::sr_init() + 8 } else { 0x2c };
        let args = args.get_mut(..end).ok_or(EINVAL)?;
        for off in (0..args.len()).step_by(4) {
            let word = self.rmargs.try_rd32(&self.dma, off as u64)?;
            fw::wr32(args, off, word).map_err(fw_errno)?;
        }
        if self.gmc {
            gsp_sleep::set_resume_args_gmc(args, self.save.hibernate).map_err(fw_errno)?;
        } else {
            gsp_sleep::set_resume_args(args, self.save.hibernate);
        }
        for off in (0..args.len()).step_by(4) {
            self.rmargs.wr32(&self.dma, off as u64, fw::rd32(args, off).map_err(fw_errno)?)?;
        }
        Ok(())
    }

    /// `kgspWaitForRmResumeDone_IMPL`: GSP-RM's events are handled until its `GSP_RESUME_DONE`.
    #[inline(never)]
    fn wait_resume_done_gmc(&mut self) -> Result<(), i32> {
        let end = now_ns() + INIT_DONE_TIMEOUT_MS * 1_000_000;
        while !self.resume_done_gmc(end)? {
            if now_ns() > end {
                return Err(ETIMEDOUT);
            }
            sleep_us(100);
        }
        Ok(())
    }

    /// One round of [`Self::wait_resume_done_gmc`]: whether GSP-RM has resumed. Its event counts only once the status
    /// queue is empty: another event that is queued with it, or still being written, can stop the transport or mark
    /// GSP-RM fatal, and then it did not resume.
    fn resume_done_gmc(&mut self, end: u64) -> Result<bool, i32> {
        let mut out = DrainOut::default();
        self.drain_gmc(u32::MAX, 0, end, &mut out)?;
        if self.rpc_refused() {
            return Err(ENODEV);
        }
        // taken, as stock resets `bResumeDoneEventReceived` here for the next resume
        Ok(out.empty && core::mem::take(&mut self.resume_done))
    }

    /// Boots GSP-RM from the save area. It restores its queues and objects itself: no init RPC is sent
    /// (`kgspBootstrap_GH100` and `kgspBootstrap_TU102` with `KGSP_BOOT_MODE_SR_RESUME`).
    #[inline(never)]
    pub(crate) fn sleep_resume(&mut self) -> Result<(), i32> {
        let t0 = now_ns();
        self.program_sysmem_flush(self.sysmem_flush.addr())?;
        self.sleep_resume_args()?;
        // of a resume that failed after its event
        self.resume_done = false;
        let booted = if self.sleeps_through_booter() {
            // no FWSEC-FRTS, no reset into RISC-V and no LibOS address: Booter restores WPR2 and starts the core. AD10x
            // runs the scrubber first when the GPU lost power (`KGSP_BOOT_MODE_SR_RESUME`)
            let meta = self.save.meta.addr();
            self.wait_gfw_boot_and_set_time()
                .and_then(|()| self.run_ad10x_scrubber_if_needed())
                .and_then(|()| self.booter_load(meta))
        } else {
            // the core is halted, so the boot firmware of the last boot is not read any more
            self.fmc.free(&mut self.dma);
            self.fmc_args.free(&mut self.dma);
            self.fsp_boot(self.save.meta.addr(), true)
        };
        if let Err(e) = booted {
            self.running = self.may_run();
            return Err(e);
        }
        self.running = true;
        let mut none = [0u8; 0];
        let done = if self.gmc {
            self.wait_resume_done_gmc().map(|()| (0, 0))
        } else {
            self.wait(function::EVENT_GSP_INIT_DONE, u32::MAX, &mut none, INIT_DONE_TIMEOUT_MS)
        };
        match done {
            Ok((0, _)) => {
                self.note(b"sleep: GSP-RM resumed (ms)\0", (now_ns() - t0) / 1_000_000, 0, 0, 0);
                Ok(())
            }
            r => {
                self.running = self.may_run();
                let (status, errno) = r.map_or_else(|e| (0, e), |(status, _)| (status, EIO));
                self.error(b"sleep: GSP-RM did not resume (status, errno)\0", u64::from(status), errno as u64, 0, 0);
                self.dump(b"sleep: resume failed\0");
                if self.gmc {
                    self.dump_gmc();
                }
                self.dump_libos_logs();
                Err(errno)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_rs_core::gpu::gsp_boot::GspFirmwareChipFamily as Family;

    #[test]
    fn fsp_gpus_and_ad10x_with_615_sleep_whole() {
        let mut state = alloc_state().unwrap();
        let gsp = state.get();
        for (gmc, family, saves, sleeps) in [
            (false, Family::Tu10x, true, false),
            (false, Family::Ga10x, false, false),
            (false, Family::Ad10x, false, false),
            (false, Family::Gb20x, true, true),
            (true, Family::Tu10x, true, false),
            (true, Family::Tu11x, true, false),
            (true, Family::Ga10x, true, false),
            (true, Family::Ad10x, true, true),
            (true, Family::Gb20x, false, false),
        ] {
            (gsp.gmc, gsp.fw_family) = (gmc, family);
            assert_eq!((gsp.saves_itself(), gsp.sleep_supported()), (saves, sleeps), "615 {gmc}, {family:?}");
        }
    }

    /// The GPU's clock is set once its own boot has completed, and GSP-RM is not started before that.
    #[test]
    fn a_start_without_fsp_waits_for_the_gpu_boot_and_sets_its_clock() {
        with_test_gmc_pci(&[], |gsp| {
            gsp.fw_family = Family::Ad10x;
            let [cpuctl, plm, progress, ..] = fw::gsp_after_reset_regs(Family::Ad10x).unwrap();
            for (reg, value) in [(cpuctl, 0x10), (plm, 1), (progress, 0x7f), (timer_init::CONTROL, 0x10)] {
                gsp.wr(reg, value);
            }
            assert_eq!(gsp.wait_gfw_boot_and_set_time(), Err(ETIMEDOUT));
            assert_eq!((gsp.rd(0x9410), gsp.rd(0x9400)), (0, 0));
            gsp.wr(progress, 0xff);
            assert_eq!(gsp.wait_gfw_boot_and_set_time(), Ok(()));
            // the fixture's system time is 7 s and 8 us
            assert_eq!(u64::from(gsp.rd(0x9410)) << 32 | u64::from(gsp.rd(0x9400)), 7_000_008_000);
            // a clock that may not be written is left alone, and the start goes on
            gsp.wr(timer_init::CONTROL, 0);
            gsp.wr(0x9400, 1);
            assert_eq!(gsp.wait_gfw_boot_and_set_time(), Ok(()));
            assert_eq!(gsp.rd(0x9400), 1);
            // through FSP the boot is another one
            gsp.fw_family = Family::Gb20x;
            gsp.wr(progress, 0);
            assert_eq!(gsp.wait_gfw_boot_and_set_time(), Ok(()));
        });
    }

    /// A GPU that comes out of D3cold has no memory size before its own boot is over: that is no size of 0.
    #[test]
    fn the_memory_size_is_read_after_the_gpu_boot() {
        with_test_gmc_pci(&[], |gsp| {
            for (family, reg, value, mb) in [
                (Family::Ga10x, 0x11_83a4, 0x4000, 0x4000),
                (Family::Tu10x, 0x10_0ce0, 0x8a, 0x2000),
            ] {
                gsp.fw_family = family;
                let [cpuctl, plm, progress, ..] = fw::gsp_after_reset_regs(family).unwrap();
                for (reg, value) in [(cpuctl, 0x10), (plm, 1), (progress, 1), (reg, 0)] {
                    gsp.wr(reg, value);
                }
                assert_eq!(gsp.read_fb_mb(), Err(ETIMEDOUT), "{family:?}");
                gsp.wr(progress, 0xff);
                gsp.wr(reg, value);
                assert_eq!(gsp.read_fb_mb(), Ok(mb), "{family:?}");
            }
        });
    }

    /// The record of a GMCAPI event with 8 bytes of data.
    fn gmc_event(command: u32) -> [u8; nv_rs_core::gpu::gsp_rpc::GMCAPI_HEADER_BYTES + 8] {
        let mut event = [0u8; nv_rs_core::gpu::gsp_rpc::GMCAPI_HEADER_BYTES + 8];
        nv_rs_core::gpu::gsp_rpc::GmcApiHeader::request(command, 8, 1, 0).encode(&mut event).unwrap();
        event
    }

    /// `GSP_RESUME_DONE` ends the wait of a 615 resume, and the event of an earlier one does not.
    #[test]
    fn a_615_resume_ends_with_its_event() {
        use nv_rs_core::gpu::gsp_rpc::{gmcapi_cmd::GSP_RESUME_DONE, NVDM_TYPE_GMCAPI};
        with_test_gmc_pci(&[(NVDM_TYPE_GMCAPI, &gmc_event(GSP_RESUME_DONE))], |gsp| {
            assert_eq!(gsp.wait_resume_done_gmc(), Ok(()));
            assert_eq!(gsp.wait_resume_done_gmc(), Err(ETIMEDOUT));
            gsp.fatal = true;
            assert_eq!(gsp.wait_resume_done_gmc(), Err(ENODEV));
        });
    }

    /// #3594 review (JoshyDo, randomchaos7800-hub): a resume whose event comes in one round with the end of the
    /// transport fails, whichever of the two is first.
    #[test]
    fn a_615_resume_fails_when_the_transport_ends_with_its_event() {
        /// The tests run without a driver profile, and 580.178.04 has no `PMU_HALTED`.
        struct Gmc;
        impl Drop for Gmc {
            fn drop(&mut self) {
                nv_rs_core::profile::select(None);
            }
        }
        use nv_rs_core::gpu::gsp_rpc::{
            event::PMU_HALTED,
            gmcapi_cmd::{EXEC_HS_BINARY, GSP_RESUME_DONE},
            NVDM_TYPE_GMCAPI, NVDM_TYPE_RM_RPC,
        };
        let done = gmc_event(GSP_RESUME_DONE);
        // a request that nvdriver cannot carry out: the drain itself fails and the transport stops
        let refused = gmc_event(EXEC_HS_BINARY);
        // GSP-RM is marked fatal and the drain goes on
        nv_rs_core::profile::select(Some(0));
        let _release = Gmc;
        let mut halted = test_gmc_rpc_header(PMU_HALTED, 0);
        let length = halted.len() as u32;
        fw::wr32(&mut halted, 8, length).unwrap();
        for records in [
            [(NVDM_TYPE_GMCAPI, &done[..]), (NVDM_TYPE_GMCAPI, &refused[..])],
            [(NVDM_TYPE_GMCAPI, &refused[..]), (NVDM_TYPE_GMCAPI, &done[..])],
            [(NVDM_TYPE_GMCAPI, &done[..]), (NVDM_TYPE_RM_RPC, &halted[..])],
            [(NVDM_TYPE_RM_RPC, &halted[..]), (NVDM_TYPE_GMCAPI, &done[..])],
        ] {
            with_test_gmc_pci(&records, |gsp| {
                gsp.strict = true;
                assert_eq!(gsp.wait_resume_done_gmc(), Err(ENODEV));
            });
            // a deadline that has passed ends a round after one record, with the other one still queued
            with_test_gmc_pci(&records, |gsp| {
                gsp.strict = true;
                let first = gsp.resume_done_gmc(0);
                assert_ne!(first, Ok(true));
                if first == Ok(false) {
                    assert_eq!(gsp.resume_done_gmc(0), Err(ENODEV));
                }
            });
        }
    }

    #[test]
    fn failed_falcon_command_stops_default_transport() {
        with_test_gmc_pci(&[], |gsp| {
            assert!(!gsp.strict);
            assert_eq!(gsp.gmc_falcon_result(b"done\0", Err(super::super::NV_ERR_TIMEOUT)), Err(ENODEV));
            assert!(!gsp.running);
        });
    }

    /// GSP-RM that waits for a refused falcon request shows the mailbox bit of a suspend: Booter must not save it.
    #[test]
    fn a_615_suspend_is_not_confirmed_after_a_refused_falcon_request() {
        use nv_rs_core::gpu::gsp_rpc::{gmcapi_cmd::EXEC_HS_BINARY, NVDM_TYPE_GMCAPI};
        with_test_gmc_pci(&[(NVDM_TYPE_GMCAPI, &gmc_event(EXEC_HS_BINARY))], |gsp| {
            gsp.fwr(GSP, 0x040, 0x8000_0000);
            assert!(!gsp.suspend_gmc(0));
            assert!(!gsp.running);
            assert_eq!(gsp.send_gmc(nv_rs_core::gpu::gsp_rpc::NVDM_TYPE_RM_RPC, 0), Err(ENODEV));
        });
    }

    /// #3594 review (randomchaos7800-hub): a GPU that is lost after `GSP_SUSPEND` was sent has not suspended, whatever
    /// its mailbox said just before; Booter would save its WPR2 next.
    #[test]
    fn a_615_suspend_is_not_confirmed_by_a_gpu_that_is_lost() {
        unsafe extern "C" {
            fn fixture_gsp_read_loses_gpu(offset: u64);
        }
        with_test_gmc_pci(&[], |gsp| {
            gsp.fwr(GSP, 0x040, 0x8000_0000);
            assert!(gsp.suspend_gmc(0));
            let _restore = TestDmaRevoked;
            // SAFETY: a switch of the single-threaded register fixture
            unsafe { fixture_gsp_read_loses_gpu(u64::from(GSP + 0x040)) };
            assert!(!gsp.suspend_gmc(0), "lost after the mailbox was read");
            assert!(gsp.gpu_gone());
        });
        with_test_gmc_pci(&[], |gsp| {
            gsp.fwr(GSP, 0x040, 0x8000_0000);
            gsp.fatal = true;
            assert!(!gsp.suspend_gmc(0), "GSP-RM marked fatal");
        });
    }

    /// The event ends the wait once the queue is empty, also when its round ended before that.
    #[test]
    fn a_615_resume_ends_with_an_empty_queue() {
        use nv_rs_core::gpu::gsp_rpc::{gmcapi_cmd::GSP_RESUME_DONE, NVDM_TYPE_GMCAPI};
        let done = gmc_event(GSP_RESUME_DONE);
        with_test_gmc_pci(&[(NVDM_TYPE_GMCAPI, &done), (NVDM_TYPE_GMCAPI, &done)], |gsp| {
            assert_eq!(gsp.resume_done_gmc(0), Ok(false), "one of two records read");
            assert_eq!(gsp.resume_done_gmc(0), Ok(false), "both read, the queue not seen empty");
            assert_eq!(gsp.resume_done_gmc(0), Ok(true));
            assert_eq!(gsp.resume_done_gmc(0), Ok(false), "the event is taken");
        });
    }
}
