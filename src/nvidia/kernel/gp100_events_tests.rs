use super::*;

unsafe extern "C" {
    fn fixture_pci_create() -> *mut c_void;
    fn fixture_pci_close(pci: *mut c_void) -> i32;
    fn fixture_gsp_regs(on: bool);
    fn fixture_gsp_regs_of(pci: *mut c_void);
    fn fixture_gsp_read_fails_once(offset: u64, rc: i32);
    safe fn nv_rs_test_pci_gpu_id_set(gpu_id: u32);
    fn fixture_gp100_events_set(mask: u32);
    fn fixture_gp102_irq_mock(enable: bool, prepare_rc: i32, arm_rc: i32, close_rc: i32);
    fn fixture_gp102_irq_prepare_masks(enable: bool);
    fn fixture_gp102_irq_counts(prepares: *mut u32, arms: *mut u32, closes: *mut u32);
    fn fixture_gp102_irq_last_ctx() -> *mut c_void;
    fn fixture_registry_msi_options(enable: u32, global: *const i8, per_device: *const i8);
    fn fixture_gp102_engine_events_set(rc: i32);
    fn fixture_gp102_engine_events_hook(hook: Option<extern "C" fn()>);
    fn fixture_gp102_engine_events_counts(
        posts: *mut u32,
        last_mask: *mut u32,
        later: *mut u32,
    );
    fn fixture_access_count() -> u32;
    fn fixture_access_reset();
    fn fixture_access(i: u32, kind: *mut u32, offset: *mut u64, value: *mut u32) -> bool;
}

fn reset_all_slots() {
    let _lock = EventsLock::acquire();
    for e in GP100.0.iter() {
        if e.pci.load(Ordering::Acquire) != core::ptr::null_mut() {
            release(e);
        }
    }
}

struct TestFixture {
    pci: *mut c_void,
}

impl TestFixture {
    fn new(gpu_id: u32, mask: u32) -> Self {
        reset_all_slots();
        crate::rmapi_node::test_locks::TRYLOCK_BUSY.set(false);
        crate::rmapi_node::test_locks::TRYLOCK_BUSY_COUNT.set(0);
        crate::rmapi_node::test_locks::AFTER_TRYLOCK.set(None);
        // SAFETY: Single-threaded host test fixture initialization.
        let pci = unsafe {
            let pci = fixture_pci_create();
            assert!(!pci.is_null());
            fixture_gsp_read_fails_once(0, 0);
            fixture_gsp_regs(true);
            fixture_gsp_regs_of(pci);
            fixture_gp100_events_set(mask);
            fixture_gp102_irq_mock(true, 0, 0, 0);
            fixture_gp102_engine_events_set(0);
            pci
        };
        nv_rs_test_pci_gpu_id_set(gpu_id);
        Self { pci }
    }
}

impl Drop for TestFixture {
    fn drop(&mut self) {
        stop(self.pci);
        reset_all_slots();
        crate::rmapi_node::test_locks::TRYLOCK_BUSY.set(false);
        crate::rmapi_node::test_locks::TRYLOCK_BUSY_COUNT.set(0);
        crate::rmapi_node::test_locks::AFTER_TRYLOCK.set(None);
        // SAFETY: Restores all global host fixture state even if a test panics.
        unsafe {
            fixture_gp102_engine_events_hook(None);
            fixture_gp102_engine_events_set(0);
            fixture_gp102_irq_prepare_masks(false);
            fixture_gp102_irq_mock(false, 0, 0, 0);
            fixture_registry_msi_options(1, core::ptr::null(), core::ptr::null());
            fixture_gp100_events_set(0);
            fixture_gsp_read_fails_once(0, 0);
            fixture_gsp_regs(false);
            assert_eq!(fixture_pci_close(self.pci), 0);
        }
    }
}

/// Programs a valid GP100 PTOP table: GR0 at intr bit 12, LCE0 at intr bit 22, LCE1 at 5,
/// LCE2 at 6.
fn program_valid_ptop(pci: *mut c_void) {
    const CHAIN: u32 = 0x8000_0000;
    let engine_type = |kind: u32| (kind << 2) | 3 | CHAIN;
    let data = |inst: u32| (inst << 26) | 1 | CHAIN;
    let enum_intr = |intr: u32| (intr << 15) | 8 | 2;
    let mut io = Io(pci);
    io.wr(ns::PTOP_DEVICE_INFO, engine_type(0x00));
    io.wr(ns::PTOP_DEVICE_INFO + 4, data(0));
    io.wr(ns::PTOP_DEVICE_INFO + 8, enum_intr(12));
    io.wr(ns::PTOP_DEVICE_INFO + 12, engine_type(0x13));
    io.wr(ns::PTOP_DEVICE_INFO + 16, data(0));
    io.wr(ns::PTOP_DEVICE_INFO + 20, enum_intr(22));
    io.wr(ns::PTOP_DEVICE_INFO + 24, engine_type(0x13));
    io.wr(ns::PTOP_DEVICE_INFO + 28, data(1));
    io.wr(ns::PTOP_DEVICE_INFO + 32, enum_intr(5));
    io.wr(ns::PTOP_DEVICE_INFO + 36, engine_type(0x13));
    io.wr(ns::PTOP_DEVICE_INFO + 40, data(2));
    io.wr(ns::PTOP_DEVICE_INFO + 44, enum_intr(6));
    io.wr(ns::PTOP_DEVICE_INFO + 48, 0);
}

fn access_log() -> std::vec::Vec<(u32, u64, u32)> {
    // SAFETY: reads the single-threaded fixture's access log entries.
    let n = unsafe { fixture_access_count() }.min(512);
    (0..n)
        .map(|i| {
            let (mut kind, mut off, mut value) = (0u32, 0u64, 0u32);
            // SAFETY: `i` is below the count and the out-pointers are live locals.
            assert!(unsafe { fixture_access(i, &mut kind, &mut off, &mut value) });
            (kind, off, value)
        })
        .collect()
}

#[test]
fn foreign_only_stall_does_not_exhaust_engine_budget() {
    let f = TestFixture::new(31, mode::NONSTALL | mode::GR_STALL);
    program_valid_ptop(f.pci);
    start(f.pci);
    // SAFETY: Host test fixture query on the active fixture entry.
    let ctx = unsafe { fixture_gp102_irq_last_ctx() };
    assert!(!ctx.is_null());

    // An enabled foreign stall source (bit 9, e.g. the replayable-fault source) stays
    // pending; none of our non-stall or stall sources fired.
    const FOREIGN: u32 = 1 << 9;
    Io(f.pci).wr(ns::PMC_INTR_STALL, FOREIGN);
    Io(f.pci).wr(ns::PMC_INTR_EN_STALL, FOREIGN);
    Io(f.pci).wr(ns::PMC_INTR_NONSTALL, 0);

    for _ in 0..=ns::STORM_LIMIT {
        // SAFETY: Host test fixture log reset before each foreign-only pass.
        unsafe { fixture_access_reset() };
        // SAFETY: Callback invocation on the active fixture context.
        assert_eq!(unsafe { gp100_top(ctx, 0) }, NONE);
        let log = access_log();
        assert!(
            log.iter().all(|a| a.0 == b'r' as u32),
            "foreign-only pass must not write any register (MSI re-arm, enables, clear): {log:?}"
        );
        assert_eq!(Io(f.pci).rd(ns::PMC_INTR_STALL), FOREIGN);
        assert_eq!(Io(f.pci).rd(ns::PMC_INTR_EN_STALL), FOREIGN);
    }
    {
        let _lock = EventsLock::acquire();
        // SAFETY: `ctx` is the live fixture entry pointer and `EventsLock` is held.
        let e = unsafe { &*ctx.cast::<Entry>() };
        assert!(!e.tripped.load(Ordering::Acquire), "storm guard must not trip on foreign-only traffic");
        assert_eq!(e.irqs.load(Ordering::Relaxed), 0);
        assert_eq!(e.foreign.load(Ordering::Relaxed), FOREIGN);
    }

    // Our own non-stall source is still serviced normally afterwards.
    Io(f.pci).wr(ns::PMC_INTR_STALL, 0);
    Io(f.pci).wr(ns::PMC_INTR_EN_STALL, 0);
    Io(f.pci).wr(ns::PMC_INTR_NONSTALL, 1 << 12);
    Io(f.pci).wr(ns::GR_NONSTALL_STATUS, ns::NONSTALL_BIT);
    // SAFETY: Host test fixture log reset before the owned pass.
    unsafe { fixture_access_reset() };
    // SAFETY: Callback invocation on the active fixture context.
    unsafe {
        assert_eq!(gp100_top(ctx, 0), WAKE_THREAD);
        gp100_thread(ctx, 0);
    }
    let log = access_log();
    assert!(
        log.iter()
            .any(|a| a.0 == b'w' as u32 && a.1 == u64::from(ns::MSI_REARM) && a.2 == 0),
        "owned interrupt re-arms the MSI"
    );
    let mut posts = 0;
    let mut last_mask = 0;
    let mut later = 0;
    // SAFETY: Host test fixture query.
    unsafe {
        fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
    }
    assert_eq!((posts, last_mask, later), (1, 1 << ns::SLOT_GR0, 0));
    stop(f.pci);
}

static HOOK_CTX: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static HOOK_NEW_GPU: AtomicU32 = AtomicU32::new(0);
static HOOK_NEW_PENDING: AtomicU32 = AtomicU32::new(0);

/// Runs inside `nv_rs_rmapi_engine_events`: a complete stop/start of the slot with a new
/// GPU and pending word lands between `post`'s pending swap and its failure restore.
extern "C" fn stop_start_between_swap_and_restore() {
    // SAFETY: The test set `HOOK_CTX` to the live fixture entry before arming the hook.
    let e = unsafe { &*HOOK_CTX.load(Ordering::Acquire).cast::<Entry>() };
    let pci = e.pci();
    stop(pci);
    // Single-threaded fixture configuration for the new activation.
    nv_rs_test_pci_gpu_id_set(HOOK_NEW_GPU.load(Ordering::Acquire));
    start(pci);
    let _lock = EventsLock::acquire();
    e.pending
        .store(HOOK_NEW_PENDING.load(Ordering::Acquire), Ordering::Release);
}

#[test]
fn retry_drops_word_across_generation_change() {
    let f = TestFixture::new(11, mode::NONSTALL | mode::GR_STALL);
    program_valid_ptop(f.pci);
    start(f.pci);
    // SAFETY: Host test fixture query on the active fixture entry.
    let ctx = unsafe { fixture_gp102_irq_last_ctx() };
    assert!(!ctx.is_null());
    {
        let _lock = EventsLock::acquire();
        // SAFETY: `ctx` is the live fixture entry pointer and `EventsLock` is held.
        let e = unsafe { &*ctx.cast::<Entry>() };
        e.pending.store(0x1, Ordering::Release);
    }
    let mut got = (0u32, 0u32);
    retry(&mut |gpu, mask| {
        got = (gpu, mask);
        // A complete stop/start with a new GPU and word lands before `retry` reacquires
        // the lock to account the post.
        let pci = f.pci;
        stop(pci);
        nv_rs_test_pci_gpu_id_set(22);
        start(pci);
        let _lock = EventsLock::acquire();
        // SAFETY: `ctx` is the live fixture entry pointer and `EventsLock` is held.
        let e = unsafe { &*ctx.cast::<Entry>() };
        e.pending.store(0x2, Ordering::Release);
    });
    assert_eq!(got, (11, 0x1));
    {
        let _lock = EventsLock::acquire();
        // SAFETY: `ctx` is the live fixture entry pointer and `EventsLock` is held.
        let e = unsafe { &*ctx.cast::<Entry>() };
        assert_eq!(
            e.posts.load(Ordering::Relaxed),
            0,
            "old post is not counted into the new activation"
        );
        assert_eq!(e.pending.load(Ordering::Acquire), 0x2);
    }
    // The new activation's own word is posted to the new GPU.
    let mut next = (0u32, 0u32);
    retry(&mut |gpu, mask| next = (gpu, mask));
    assert_eq!(next, (22, 0x2));
    stop(f.pci);
}

#[test]
fn post_failure_drops_old_word_across_stop_and_start() {
    let f = TestFixture::new(11, mode::NONSTALL | mode::GR_STALL);
    program_valid_ptop(f.pci);
    start(f.pci);
    // SAFETY: Host test fixture query on the active fixture entry.
    let ctx = unsafe { fixture_gp102_irq_last_ctx() };
    assert!(!ctx.is_null());
    let old_gen = {
        let _lock = EventsLock::acquire();
        // SAFETY: `ctx` is the live fixture entry pointer and `EventsLock` is held.
        let e = unsafe { &*ctx.cast::<Entry>() };
        let gen0 = e.generation.load(Ordering::Acquire);
        e.pending.store(0x1, Ordering::Release);
        gen0
    };
    HOOK_CTX.store(ctx, Ordering::Release);
    HOOK_NEW_GPU.store(22, Ordering::Release);
    HOOK_NEW_PENDING.store(0x2, Ordering::Release);
    // The post fails, so its failure path is the one that would restore the word.
    // SAFETY: Host test fixture configuration; the hook runs once inside the events call.
    unsafe {
        fixture_gp102_engine_events_set(-16);
        fixture_gp102_engine_events_hook(Some(stop_start_between_swap_and_restore));
        gp100_thread(ctx, 0);
    }
    let mut posts = 0;
    let mut last_mask = 0;
    let mut later = 0;
    // SAFETY: Host test fixture query.
    unsafe {
        fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
    }
    assert_eq!(posts, 1);
    assert_eq!(last_mask, 0x1);
    assert_eq!(later, 0, "changed activation must not schedule a deferred retry");
    {
        let _lock = EventsLock::acquire();
        // SAFETY: `ctx` is the live fixture entry pointer and `EventsLock` is held.
        let e = unsafe { &*ctx.cast::<Entry>() };
        assert_ne!(e.generation.load(Ordering::Acquire), old_gen);
        assert_eq!(
            e.pending.load(Ordering::Acquire),
            0x2,
            "the old activation's word is dropped, never merged into or restored on the new one"
        );
        assert_eq!(e.posts.load(Ordering::Relaxed), 0);
    }
    // The new activation's own word is posted by the deferred retry to the new GPU.
    let mut got = (0u32, 0u32);
    retry(&mut |gpu, mask| {
        got = (gpu, mask);
    });
    assert_eq!(got, (22, 0x2));
    stop(f.pci);
}

fn start_note() -> u32 {
    crate::rmapi_engine::take_test_notes()
        .into_iter()
        .filter(|&(code, _)| code == note::START)
        .map(|(_, value)| value)
        .last()
        .unwrap_or(u32::MAX)
}

#[test]
fn effective_enable_msi_gate_excludes_runtime_msi_request() {
    for (enable, global, per_device) in [
        (0u32, None, None),
        (1, Some(c"EnableMSI=0"), None),
        (1, None, Some(c"pci=0:0.0;EnableMSI=0")),
    ] {
        let f = TestFixture::new(17, mode::NONSTALL | mode::GR_STALL);
        program_valid_ptop(f.pci);
        let global_ptr = global.map_or(core::ptr::null(), |s| s.as_ptr());
        let per_device_ptr = per_device.map_or(core::ptr::null(), |s| s.as_ptr());
        // SAFETY: single-threaded fixture configuration with static NUL-terminated strings.
        unsafe {
            fixture_registry_msi_options(enable, global_ptr, per_device_ptr);
            fixture_access_reset();
            let _ = crate::rmapi_engine::take_test_notes();
        }
        start(f.pci);
        let mut prepares = 0;
        let mut arms = 0;
        let mut closes = 0;
        // SAFETY: host fixture counters.
        unsafe { fixture_gp102_irq_counts(&mut prepares, &mut arms, &mut closes) };
        assert_eq!((prepares, arms, closes), (0, 0, 0));
        assert_eq!(start_note(), 1, "EnableMSI excludes MSI: polling note");
        assert!(
            access_log()
                .iter()
                .all(|a| a.0 == b'r' as u32),
            "no register write when MSI is excluded"
        );
        drop(f);
    }
}

#[test]
fn prepare_or_arm_failure_restores_the_prior_pmc_enables() {
    const OWNED_STALL: u32 = (1 << 12) | ns::PFIFO_STALL_BIT;
    const OWNED_NONSTALL: u32 = (1 << 12) | (1 << 22) | (1 << 5) | (1 << 6);
    const FOREIGN_STALL: u32 = 1 << 9;
    const FOREIGN_NONSTALL: u32 = 1 << 3;
    for (prepare_rc, arm_rc, expected_note) in [
        (-16, 0, 0x8000_0000 | 16),
        (0, ENODEV, 0x8000_0000 | 19),
    ] {
        let f = TestFixture::new(19, mode::NONSTALL | mode::GR_STALL);
        program_valid_ptop(f.pci);
        // What the cold Pascal owner had enabled before this start.
        let prior_stall = OWNED_STALL | FOREIGN_STALL;
        let prior_nonstall = OWNED_NONSTALL | FOREIGN_NONSTALL;
        {
            let mut io = Io(f.pci);
            io.wr(ns::PMC_INTR_EN_STALL, prior_stall);
            io.wr(ns::PMC_INTR_EN_NONSTALL, prior_nonstall);
            assert_eq!(io.rd(ns::PMC_INTR_EN_STALL), prior_stall);
            assert_eq!(io.rd(ns::PMC_INTR_EN_NONSTALL), prior_nonstall);
        }
        // SAFETY: single-threaded fixture configuration.
        unsafe {
            fixture_gp102_irq_mock(true, prepare_rc, arm_rc, 0);
            fixture_gp102_irq_prepare_masks(true);
            fixture_access_reset();
            let _ = crate::rmapi_engine::take_test_notes();
        }
        start(f.pci);
        let mut prepares = 0;
        let mut arms = 0;
        let mut closes = 0;
        // SAFETY: host fixture counters.
        unsafe { fixture_gp102_irq_counts(&mut prepares, &mut arms, &mut closes) };
        assert_eq!(prepares, 1);
        assert_eq!(arms, u32::from(arm_rc != 0));
        assert_eq!(closes, u32::from(arm_rc != 0));
        assert_eq!(start_note(), expected_note);
        let log = access_log();
        assert!(
            log.iter()
                .any(|&(kind, off, value)| kind == b'w' as u32
                    && off == u64::from(ns::PMC_INTR_EN_SET_STALL)
                    && value == OWNED_STALL),
            "restores the overlapping stall enables: {log:?}"
        );
        assert!(
            log.iter()
                .any(|&(kind, off, value)| kind == b'w' as u32
                    && off == u64::from(ns::PMC_INTR_EN_SET_NONSTALL)
                    && value == OWNED_NONSTALL),
            "restores the overlapping non-stall enables: {log:?}"
        );
        let mut io = Io(f.pci);
        assert_eq!(io.rd(ns::PMC_INTR_EN_STALL), prior_stall);
        assert_eq!(io.rd(ns::PMC_INTR_EN_NONSTALL), prior_nonstall);
        assert!(find(f.pci).is_none(), "failed start releases the slot");
        drop(f);
    }
}

#[test]
fn table_entries_use_shared_refs_and_reset_only_after_release() {
    // Distinct fake PCI token; kernel unit tests run single-threaded.
    let pci = 0x1000usize as *mut c_void;
    let _lock = EventsLock::acquire();
    let e = claim(pci).expect("slot claimed");
    e.gpu.store(7, Ordering::Release);
    e.set_routing(Routing {
        gr_bit: 3,
        ce_bit: [4; ns::MAX_LCE],
    });
    e.owned_stall.store(ns::PFIFO_STALL_BIT, Ordering::Release);
    // Both references are shared: the found entry alias is legal alongside `e`.
    let found = find(pci).expect("entry found");
    assert_eq!(found.gpu.load(Ordering::Acquire), 7);
    assert_eq!(found.routing().gr_bit, 3);
    assert_eq!(found.owned_stall_mask(), ns::PFIFO_STALL_BIT);
    release(found);
    assert!(find(pci).is_none());
    assert_eq!(found.gpu.load(Ordering::Acquire), 0);
    assert_eq!(found.owned_stall_mask(), 0);
    assert_eq!(found.routing(), Routing::NONE);
    // The released slot can be claimed again and starts zeroed.
    let again = claim(pci).expect("slot reclaimed");
    assert_eq!(again.owned_stall_mask(), 0);
    release(again);
    assert!(find(pci).is_none());
}

/// A paused-owner restore that lands after a concurrent unmask stored `on` and read `pending`
/// as 0 must schedule the deferred pass itself, so the restored word is not lost until the
/// next interrupt; the generation checks still drop a word whose activation changed.
#[test]
fn restore_schedules_deferred_pass_when_owner_resumes_meanwhile() {
    let pci = 0x1002usize as *mut c_void;
    let e = {
        let _lock = EventsLock::acquire();
        claim(pci).expect("slot claimed")
    };
    e.gpu.store(7, Ordering::Release);
    e.on.store(true, Ordering::Release);
    e.generation.store(1, Ordering::Release);
    e.pending.store(0x5, Ordering::Release);
    // SAFETY: host test fixture counters are reset for this test's later-call check.
    unsafe {
        fixture_gp102_engine_events_set(0);
    }
    let got = take_pending_generation_with_restore_hook(
        &e.gpu,
        &e.on,
        &e.pending,
        &e.generation,
        || {
            // Owner masks between the generation load and the swap.
            e.on.store(false, Ordering::Release);
        },
        || {},
        || {
            // Unmask resumes after its own `pending` read: it only stores `on`.
            e.on.store(true, Ordering::Release);
        },
    );
    assert_eq!(got, None, "the paused owner keeps the word");
    assert_eq!(e.pending.load(Ordering::Acquire), 0x5);
    let (mut posts, mut last_mask, mut later) = (0u32, 0u32, 0u32);
    // SAFETY: host test fixture query.
    unsafe {
        fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
    }
    assert_eq!(later, 1, "resumed owner must get a deferred pass for the restored word");
    assert_eq!(posts, 0, "the restore itself must not post");
    // The deferred pass takes the restored word for the same activation.
    assert_eq!(
        take_pending_generation(&e.gpu, &e.on, &e.pending, &e.generation),
        Some((7, 0x5))
    );
    // Same activation: the paused-owner restore keeps the new word even when the owner
    // resumed in the restore hook, and schedules one more deferred pass for it.
    e.pending.store(0x9, Ordering::Release);
    // SAFETY: host test fixture configuration.
    unsafe {
        fixture_gp102_engine_events_set(0);
    }
    let got = take_pending_generation_with_restore_hook(
        &e.gpu,
        &e.on,
        &e.pending,
        &e.generation,
        || {
            e.on.store(false, Ordering::Release);
        },
        || {},
        || {
            e.on.store(true, Ordering::Release);
        },
    );
    assert_eq!(got, None);
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0x9,
        "same activation keeps the word"
    );
    // SAFETY: host test fixture query.
    unsafe {
        fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
    }
    assert_eq!(later, 1, "one more deferred pass for the resumed owner");
    assert_eq!(posts, 0, "the restore itself still does not post");
    assert_eq!(
        take_pending_generation(&e.gpu, &e.on, &e.pending, &e.generation),
        Some((7, 0x9)),
        "the deferred pass takes the restored word for the same activation"
    );
    // A generation change in the restore window drops the word instead of restoring the
    // old activation's pending bits into the new one, and schedules no deferred pass.
    e.pending.store(0xb, Ordering::Release);
    // SAFETY: host test fixture configuration.
    unsafe {
        fixture_gp102_engine_events_set(0);
    }
    let got = take_pending_generation_with_restore_hook(
        &e.gpu,
        &e.on,
        &e.pending,
        &e.generation,
        || {
            e.on.store(false, Ordering::Release);
        },
        || {
            e.generation.fetch_add(1, Ordering::AcqRel);
        },
        || {
            e.on.store(true, Ordering::Release);
        },
    );
    assert_eq!(got, None, "an old activation's word is dropped");
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0,
        "a word swapped before the generation change is not restored"
    );
    // SAFETY: host test fixture query.
    unsafe {
        fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
    }
    assert_eq!(later, 0, "no deferred pass for a dropped word");
    assert_eq!(posts, 0, "no post for a dropped word");
    let _lock = EventsLock::acquire();
    release(e);
}

#[test]
fn take_pending_rejects_slot_reused_between_load_and_swap() {
    let pci = 0x1001usize as *mut c_void;
    let e = {
        let _lock = EventsLock::acquire();
        claim(pci).expect("slot claimed")
    };
    assert_eq!(e.gpu.load(Ordering::Acquire), 0);
    e.on.store(true, Ordering::Release);

    // The deferred snapshot loads the fresh slot's generation; `start` then claims/reuses
    // the slot, stores the GPU, and the IRQ sets a pending word before the swap. The word
    // belongs to the new activation and the old snapshot must neither post it nor restore it.
    let got = take_pending_generation_with(&e.gpu, &e.on, &e.pending, &e.generation, || {
        e.generation.fetch_add(1, Ordering::AcqRel);
        e.gpu.store(9, Ordering::Release);
        e.pending.fetch_or(0x5, Ordering::AcqRel);
    });
    assert_eq!(
        got, None,
        "a reused slot must not pair the new pending word with GPU 0"
    );
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0,
        "the old snapshot drops the mixed word instead of restoring it into the new activation"
    );

    // With the generation stable, the snapshot returns the slot's own GPU and word.
    e.pending.store(0x7, Ordering::Release);
    assert_eq!(
        take_pending_generation(&e.gpu, &e.on, &e.pending, &e.generation),
        Some((9, 0x7))
    );

    // A stop between the generation load and the swap bumps the generation and clears
    // `on`; the swapped word is dropped and never restored.
    e.pending.store(0x9, Ordering::Release);
    let got = take_pending_generation_with(&e.gpu, &e.on, &e.pending, &e.generation, || {
        e.on.store(false, Ordering::Release);
        e.generation.fetch_add(1, Ordering::AcqRel);
        e.gpu.store(0, Ordering::Release);
    });
    assert_eq!(got, None);
    assert_eq!(e.pending.load(Ordering::Acquire), 0);

    // A complete stop/start between the generation load and the swap: a word set by the
    // new activation is taken by the swap and must be discarded, not posted for the old one
    // and not restored into the new activation (a later deferred post would read the new GPU).
    e.gpu.store(9, Ordering::Release);
    e.on.store(true, Ordering::Release);
    e.pending.store(0x3, Ordering::Release);
    let got = take_pending_generation_with(&e.gpu, &e.on, &e.pending, &e.generation, || {
        e.on.store(false, Ordering::Release);
        e.generation.fetch_add(1, Ordering::AcqRel);
        e.gpu.store(11, Ordering::Release);
        e.pending.store(0x5, Ordering::Release);
        e.on.store(true, Ordering::Release);
    });
    assert_eq!(got, None);
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0,
        "no post and no restore for a word whose activation changed"
    );
    // The new activation's own next word is still delivered to its GPU.
    e.pending.store(0x6, Ordering::Release);
    assert_eq!(
        take_pending_generation(&e.gpu, &e.on, &e.pending, &e.generation),
        Some((11, 0x6))
    );

    // A pause (generation stable, `on` false) keeps the word: the same activation resumes
    // and posts it later.
    e.gpu.store(9, Ordering::Release);
    e.on.store(true, Ordering::Release);
    e.pending.store(0x5, Ordering::Release);
    assert_eq!(
        take_pending_generation_with(&e.gpu, &e.on, &e.pending, &e.generation, || {
            e.on.store(false, Ordering::Release);
        }),
        None
    );
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0x5,
        "a paused owner keeps its pending word"
    );
    assert_eq!(
        take_pending_generation(&e.gpu, &e.on, &e.pending, &e.generation),
        None
    );
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0x5,
        "a paused slot does not consume its word"
    );
    // A new activation (generation changed, `on` true) does not restore the old word.
    e.on.store(true, Ordering::Release);
    e.pending.store(0x5, Ordering::Release);
    assert_eq!(
        take_pending_generation_with(&e.gpu, &e.on, &e.pending, &e.generation, || {
            e.generation.fetch_add(1, Ordering::AcqRel);
        }),
        None
    );
    assert_eq!(e.pending.load(Ordering::Acquire), 0);
    let _lock = EventsLock::acquire();
    release(e);
}
