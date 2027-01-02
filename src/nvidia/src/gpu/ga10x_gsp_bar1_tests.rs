extern crate std;

use super::{
    activate_with_failure_diag, bar1_roundtrip_probe_with, Bar1FailureDiag, Bar1Invalidate,
    Bar1RootIo, Bar1RoundtripIo,
};
use crate::gpu::chip_arch::BootId;
use core::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::vec::Vec;

const ROOT: u64 = 0x2_f1ca_c000;
const INSTANCE: u64 = 0x2_f1cb_0000;
const BLOCK: u32 = 0xb8_0f40;
const STATUS: u32 = 0xb8_0f50;
const INVALIDATE: u32 = 0xb8_30b0;
const PBUS_BAR1_BLOCK: u32 = 0x1704;
const PBUS_BIND_STATUS: u32 = 0x1710;
const FAULT_ADDR_LO: u32 = 0xb8_3080;
const FAULT_ADDR_HI: u32 = 0xb8_3084;
const FAULT_INST_LO: u32 = 0xb8_3088;
const FAULT_INST_HI: u32 = 0xb8_308c;
const FAULT_INFO: u32 = 0xb8_3090;
const FAULT_STATUS: u32 = 0xb8_3094;
const BIND: u32 = 0x802f_1cb0;
const OLD: u64 = 0x0123_4562;
const NEW: u64 = 0x089a_bcd2;
const FB_LEN: u64 = 0x3_0000_0000;

// Stock open-gpu-kernel-modules 580.178.04: src/nvidia/src/kernel/mem_mgr/
// gpu_vaspace.c:1803-1812 (downgrade), :2320-2337 (non-link scope);
// src/nvidia/src/kernel/gpu/mmu/arch/maxwell/kern_gmmu_gm107.c:183-230
// (trigger, all VA, single PDB, BAR hub-only, downgrade hook);
// src/nvidia/generated/g_kern_gmmu_nvoc.c:577-596 and g_kern_gmmu_nvoc.h:2257-2259
// (GA10x downgrade hook is a no-op, unlike Turing);
// src/nvidia/src/kernel/gpu/mmu/arch/ampere/kern_gmmu_ga100.c:69-71 and
// src/common/inc/swref/published/ampere/ga100/dev_vm.h:63-92,122 (scope 2 at 16:15,
// ACK_NONE_REQUIRED and SYS_MEMBAR clear). This is a source-derived command,
// not a GA102 closed-driver capture.
const AMPERE_TRIGGER: u32 = 0x8001_0005;

#[derive(Debug, PartialEq, Eq)]
enum Op {
    Read(u32, u32),
    Write(u32, u32),
    ReadFb(u64),
    ReadRoot(u64),
    WriteRoot(u64, u64),
    FlushFb,
    Flush,
    Check,
    OnFailure,
}

use Op::*;

struct Mock {
    trace: RefCell<Vec<Op>>,
    status: RefCell<VecDeque<u32>>,
    flush_fb: RefCell<VecDeque<Result<(), i32>>>,
    stuck_status: u32,
    block: u32,
    pdb: u64,
    root: Cell<u64>,
    drop_new_write: bool,
}

impl Mock {
    fn new(status: &[u32]) -> Self {
        Self {
            trace: RefCell::default(),
            status: RefCell::new(status.iter().copied().collect()),
            flush_fb: RefCell::default(),
            stuck_status: 0,
            block: BIND,
            pdb: ROOT,
            root: Cell::new(OLD),
            drop_new_write: false,
        }
    }

    fn log(&self, op: Op) {
        self.trace.borrow_mut().push(op);
    }
}

impl Bar1RootIo for Mock {
    fn read_reg(&self, reg: u32) -> u32 {
        let value = match reg {
            BLOCK => self.block,
            0xb8_0f48 => BIND, // Deliberately plausible BAR2 data: the address must be checked.
            STATUS => self
                .status
                .borrow_mut()
                .pop_front()
                .unwrap_or(self.stuck_status),
            PBUS_BAR1_BLOCK => 0x802b_73c0,
            PBUS_BIND_STATUS => 0,
            FAULT_ADDR_LO => 0x0000_1001,
            FAULT_ADDR_HI => 0x0000_0002,
            FAULT_INST_LO => 0xb73c_0000,
            FAULT_INST_HI => 0x0000_0002,
            FAULT_INFO => 0x8000_0105,
            FAULT_STATUS => 0x8000_0001,
            _ => 0,
        };
        self.log(Read(reg, value));
        value
    }

    fn write_reg(&self, reg: u32, value: u32) {
        self.log(Write(reg, value));
    }

    fn flush_writes(&self) {
        self.log(Flush);
    }

    fn flush_fb(&mut self) -> Result<(), i32> {
        self.log(FlushFb);
        self.flush_fb.borrow_mut().pop_front().unwrap_or(Ok(()))
    }

    fn read_fb32(&self, addr: u64) -> u32 {
        self.log(ReadFb(addr));
        match addr {
            a if a == INSTANCE + 0x200 => self.pdb as u32 | 0xc00,
            a if a == INSTANCE + 0x204 => (self.pdb >> 32) as u32,
            _ => 0,
        }
    }

    fn read_root(&self, addr: u64) -> u64 {
        self.log(ReadRoot(addr));
        self.root.get()
    }

    fn write_root(&self, addr: u64, entry: u64) {
        self.log(WriteRoot(addr, entry));
        if !(self.drop_new_write && entry == NEW) {
            self.root.set(entry);
        }
    }

    fn poll_bind(&self, mut done: impl FnMut() -> bool) -> bool {
        (0..4).any(|_| done())
    }

    fn invalidate_wait(&self) -> Result<(), i32> {
        assert_eq!(self.read_reg(INVALIDATE), 0);
        Ok(())
    }
}

fn turing() -> Bar1Invalidate {
    Bar1Invalidate::from_boot(BootId::from_pmc_boot(0x1620_00a1, 0x1620_0000))
}

fn ga102() -> Bar1Invalidate {
    Bar1Invalidate::from_boot(BootId::from_pmc_boot(0x1720_00a1, 0x1720_0000))
}

fn rebind_and_invalidate_writes(io: &Mock) -> Vec<(u32, u32)> {
    io.trace
        .borrow()
        .iter()
        .filter_map(|op| match *op {
            Write(reg, value) => Some((reg, value)),
            _ => None,
        })
        .collect()
}

#[test]
fn bar1_remap_issues_only_the_selected_invalidate() {
    let io = Mock::new(&[]);
    ga102().issue(&io, ROOT).unwrap();
    assert_eq!(
        *io.trace.borrow(),
        [
            Read(INVALIDATE, 0),
            Write(0xb8_30a0, 0x02f1_cac0),
            Write(0xb8_30a4, 0),
            Write(INVALIDATE, AMPERE_TRIGGER),
            Read(INVALIDATE, 0),
        ]
    );
    // The zeroed Ga10xMem still selects the generic path, as does GA100.
    assert_eq!(core::mem::size_of::<Bar1Invalidate>(), 1);
    assert_eq!(Bar1Invalidate::AllPdbs as u8, 0);
    let ga100 = BootId::from_pmc_boot(0x1700_00a1, 0x1700_0000);
    let io = Mock::new(&[]);
    Bar1Invalidate::from_boot(ga100).issue(&io, ROOT).unwrap();
    assert_eq!(
        *io.trace.borrow(),
        [
            Read(INVALIDATE, 0),
            Write(INVALIDATE, 0x8000_0003),
            Read(INVALIDATE, 0)
        ]
    );
}

#[test]
fn ga102_bar1_root_waits_for_both_bind_bits_before_and_after_block() {
    let mut io = Mock::new(&[1, 2, 4, 3, 2, 8]);
    assert_eq!(ga102().update_bar1_root(&mut io, ROOT, NEW, FB_LEN), Ok(()));
    // TU102 bind HAL inherited by the GA10x VF: kern_bus_tu102.c:275-325 (write, flush, poll).
    // The wait before the write is not the original's: it protects a retry after a bind timed out.
    assert_eq!(
        *io.trace.borrow(),
        [
            WriteRoot(ROOT, NEW),
            ReadRoot(ROOT),
            FlushFb,
            Read(BLOCK, BIND),
            ReadFb(INSTANCE + 0x204),
            ReadFb(INSTANCE + 0x200),
            Read(STATUS, 1),
            Read(STATUS, 2),
            Read(STATUS, 4),
            Write(BLOCK, BIND),
            Flush,
            Read(STATUS, 3),
            Read(STATUS, 2),
            Read(STATUS, 8),
            Read(INVALIDATE, 0),
            Write(0xb8_30a0, 0x02f1_cac0),
            Write(0xb8_30a4, 0),
            Write(INVALIDATE, AMPERE_TRIGGER),
            Read(INVALIDATE, 0),
        ]
    );
}

#[test]
fn ga102_bar1_rejects_bad_block_and_both_pdb_word_mismatches() {
    for (block, pdb, len, fb_reads) in [
        (BIND & !(1 << 31), ROOT, FB_LEN, 0), // MODE: physical
        (BIND | (2 << 28), ROOT, FB_LEN, 0),  // TARGET: coherent system memory
        (BIND, ROOT, INSTANCE + 0x207, 0),    // PTR: PDB high DWORD outside FB
        (BIND, ROOT ^ 0x1000, FB_LEN, 2),     // PDB low address mismatch
        (BIND, ROOT ^ (1 << 32), FB_LEN, 2),  // PDB high address mismatch
    ] {
        let mut io = Mock::new(&[]);
        io.block = block;
        io.pdb = pdb;
        assert_eq!(ga102().update_bar1_root(&mut io, ROOT, NEW, len), Err(-5));
        assert_eq!(io.trace.borrow().len(), 4 + fb_reads);
        assert!(rebind_and_invalidate_writes(&io).is_empty());
    }
}

#[test]
fn turing_bar1_root_flushes_rebinds_and_invalidates() {
    let mut io = Mock::new(&[]);
    assert_eq!(
        turing().update_bar1_root(&mut io, ROOT, NEW, FB_LEN),
        Ok(())
    );
    assert_eq!(
        *io.trace.borrow(),
        [
            WriteRoot(ROOT, NEW),
            ReadRoot(ROOT),
            FlushFb,
            Read(BLOCK, BIND),
            ReadFb(INSTANCE + 0x204),
            ReadFb(INSTANCE + 0x200),
            Read(STATUS, 0),
            Write(BLOCK, BIND),
            Flush,
            Read(STATUS, 0),
            Read(INVALIDATE, 0),
            Write(0xb8_30a0, 0x02f1_cac0),
            Write(0xb8_30a4, 0),
            Write(INVALIDATE, 0x8000_00c5),
            Read(INVALIDATE, 0),
        ]
    );
}

#[test]
fn turing_bar1_restore_root_writes_old_and_invalidates() {
    let mut io = Mock::new(&[]);
    let turing = turing();
    // The mock starts with OLD in the root; install NEW first so the restore writes a change.
    assert_eq!(turing.update_bar1_root(&mut io, ROOT, NEW, FB_LEN), Ok(()));
    io.trace.borrow_mut().clear();
    assert_eq!(turing.restore_bar1_root(&mut io, ROOT, OLD, FB_LEN), Ok(()));
    assert_eq!(
        *io.trace.borrow(),
        [
            WriteRoot(ROOT, OLD),
            ReadRoot(ROOT),
            FlushFb,
            Read(BLOCK, BIND),
            ReadFb(INSTANCE + 0x204),
            ReadFb(INSTANCE + 0x200),
            Read(STATUS, 0),
            Write(BLOCK, BIND),
            Flush,
            Read(STATUS, 0),
            Read(INVALIDATE, 0),
            Write(0xb8_30a0, 0x02f1_cac0),
            Write(0xb8_30a4, 0),
            Write(INVALIDATE, 0x8000_00c5),
            Read(INVALIDATE, 0),
        ]
    );
    assert_eq!(io.root.get(), OLD);
}

#[test]
fn ga102_bar1_restore_root_fails_on_rebind_pdb_mismatch() {
    let mut io = Mock::new(&[]);
    io.root.set(NEW);
    io.pdb = ROOT ^ (1 << 32);
    // The restored root is written, but the instance block no longer names this PDB: the
    // restore must report failure instead of pretending the root is back in service.
    assert_eq!(
        ga102().restore_bar1_root(&mut io, ROOT, OLD, FB_LEN),
        Err(-5)
    );
    assert_eq!(io.root.get(), OLD);
}

#[test]
fn turing_bar1_root_check_failure_rolls_back_with_flush_bind_and_invalidate() {
    let mut io = Mock::new(&[]);
    assert_eq!(
        turing().replace_bar1_root(
            &mut io,
            ROOT,
            OLD,
            NEW,
            FB_LEN,
            |io| {
                assert_eq!(io.root.get(), NEW);
                assert_eq!(
                    rebind_and_invalidate_writes(io).last(),
                    Some(&(INVALIDATE, 0x8000_00c5))
                );
                io.log(Check);
                Err(-5)
            },
            |io| {
                assert_eq!(io.root.get(), NEW);
                io.log(OnFailure);
            },
        ),
        Err((-5, Ok(())))
    );
    assert_eq!(io.root.get(), OLD);
    assert_eq!(
        io.trace
            .borrow()
            .iter()
            .filter(|op| matches!(op, FlushFb))
            .count(),
        2
    );
    assert_eq!(
        io.trace
            .borrow()
            .iter()
            .filter(|op| matches!(op, WriteRoot(..) | Check | OnFailure))
            .collect::<Vec<_>>(),
        [
            &WriteRoot(ROOT, NEW),
            &Check,
            &OnFailure,
            &WriteRoot(ROOT, OLD),
        ]
    );
    assert_eq!(
        rebind_and_invalidate_writes(&io),
        [
            (BLOCK, BIND),
            (0xb8_30a0, 0x02f1_cac0),
            (0xb8_30a4, 0),
            (INVALIDATE, 0x8000_00c5),
            (BLOCK, BIND),
            (0xb8_30a0, 0x02f1_cac0),
            (0xb8_30a4, 0),
            (INVALIDATE, 0x8000_00c5),
        ]
    );
}

#[test]
fn bar1_root_fb_flush_failure_skips_rebind_and_verify_and_rolls_back() {
    let mut io = Mock::new(&[]);
    io.flush_fb = RefCell::new([Err(-110), Ok(())].into());
    let mut failed_root = None;
    assert_eq!(
        turing().replace_bar1_root(
            &mut io,
            ROOT,
            OLD,
            NEW,
            FB_LEN,
            |_| panic!("flush_fb failed"),
            |io| {
                failed_root = Some(io.root.get());
                io.log(OnFailure);
            },
        ),
        Err((-110, Ok(())))
    );
    assert_eq!(failed_root, Some(NEW));
    assert_eq!(io.root.get(), OLD);
    assert_eq!(
        io.trace
            .borrow()
            .iter()
            .filter(|op| matches!(op, WriteRoot(..) | OnFailure))
            .collect::<Vec<_>>(),
        [&WriteRoot(ROOT, NEW), &OnFailure, &WriteRoot(ROOT, OLD)]
    );
    assert_eq!(
        rebind_and_invalidate_writes(&io),
        [
            (BLOCK, BIND),
            (0xb8_30a0, 0x02f1_cac0),
            (0xb8_30a4, 0),
            (INVALIDATE, 0x8000_00c5),
        ]
    );

    let mut io = Mock::new(&[]);
    io.flush_fb = RefCell::new([Err(-110), Err(-110)].into());
    let mut failed_root = None;
    assert_eq!(
        turing().replace_bar1_root(
            &mut io,
            ROOT,
            OLD,
            NEW,
            FB_LEN,
            |_| panic!("flush_fb failed"),
            |io| {
                failed_root = Some(io.root.get());
                io.log(OnFailure);
            },
        ),
        Err((-110, Err(-110)))
    );
    assert_eq!(failed_root, Some(NEW));
    assert_eq!(io.root.get(), OLD);
    assert_eq!(
        io.trace
            .borrow()
            .iter()
            .filter(|op| matches!(op, WriteRoot(..) | OnFailure))
            .collect::<Vec<_>>(),
        [&WriteRoot(ROOT, NEW), &OnFailure, &WriteRoot(ROOT, OLD)]
    );
    assert!(rebind_and_invalidate_writes(&io).is_empty());
}

#[test]
fn all_pdbs_bar1_root_flushes_fb_and_invalidates_without_rebinding() {
    let ga100 = Bar1Invalidate::from_boot(BootId::from_pmc_boot(0x1700_00a1, 0x1700_0000));
    let mut io = Mock::new(&[]);
    assert_eq!(ga100.update_bar1_root(&mut io, ROOT, NEW, FB_LEN), Ok(()));
    assert_eq!(
        *io.trace.borrow(),
        [
            WriteRoot(ROOT, NEW),
            ReadFb(ROOT),
            FlushFb,
            Read(INVALIDATE, 0),
            Write(INVALIDATE, 0x8000_0003),
            Read(INVALIDATE, 0),
        ]
    );
}

#[test]
fn ga102_bar1_root_check_failure_rolls_back_with_a_second_bind_and_invalidate() {
    let mut io = Mock::new(&[]);
    assert_eq!(
        ga102().replace_bar1_root(
            &mut io,
            ROOT,
            OLD,
            NEW,
            FB_LEN,
            |io| {
                assert_eq!(io.root.get(), NEW);
                assert_eq!(
                    rebind_and_invalidate_writes(io).last(),
                    Some(&(INVALIDATE, AMPERE_TRIGGER))
                );
                io.log(Check);
                Err(-5)
            },
            |io| {
                assert_eq!(io.root.get(), NEW);
                io.log(OnFailure);
            },
        ),
        Err((-5, Ok(())))
    );
    assert_eq!(io.root.get(), OLD);
    assert_eq!(
        rebind_and_invalidate_writes(&io),
        [
            (BLOCK, BIND),
            (0xb8_30a0, 0x02f1_cac0),
            (0xb8_30a4, 0),
            (INVALIDATE, AMPERE_TRIGGER),
            (BLOCK, BIND),
            (0xb8_30a0, 0x02f1_cac0),
            (0xb8_30a4, 0),
            (INVALIDATE, AMPERE_TRIGGER),
        ]
    );
    assert_eq!(
        io.trace
            .borrow()
            .iter()
            .filter(|op| matches!(op, WriteRoot(..) | Check | OnFailure))
            .collect::<Vec<_>>(),
        [
            &WriteRoot(ROOT, NEW),
            &Check,
            &OnFailure,
            &WriteRoot(ROOT, OLD),
        ]
    );
}

#[test]
fn ga102_bar1_root_readback_failure_skips_check_and_rolls_back() {
    let mut io = Mock::new(&[]);
    io.drop_new_write = true;
    assert_eq!(
        ga102().replace_bar1_root(
            &mut io,
            ROOT,
            OLD,
            NEW,
            FB_LEN,
            |_| panic!("root readback failed"),
            |io| io.log(OnFailure),
        ),
        Err((-5, Ok(())))
    );
    assert_eq!(io.root.get(), OLD);
    assert_eq!(
        io.trace
            .borrow()
            .iter()
            .filter(|op| matches!(op, WriteRoot(..) | OnFailure))
            .collect::<Vec<_>>(),
        [&WriteRoot(ROOT, NEW), &OnFailure, &WriteRoot(ROOT, OLD)]
    );
    assert_eq!(
        rebind_and_invalidate_writes(&io),
        [
            (BLOCK, BIND),
            (0xb8_30a0, 0x02f1_cac0),
            (0xb8_30a4, 0),
            (INVALIDATE, AMPERE_TRIGGER)
        ]
    );
}

#[test]
fn ga102_bar1_root_bind_timeout_does_not_overwrite_pending_bind_on_rollback() {
    let mut io = Mock::new(&[0]);
    io.stuck_status = 2;
    let mut failed_root = None;
    assert_eq!(
        ga102().replace_bar1_root(
            &mut io,
            ROOT,
            OLD,
            NEW,
            FB_LEN,
            |_| panic!("bind timed out"),
            |io| failed_root = Some(io.root.get()),
        ),
        Err((-110, Err(-110)))
    );
    assert_eq!(failed_root, Some(NEW));
    assert_eq!(io.root.get(), OLD);
    assert_eq!(rebind_and_invalidate_writes(&io), [(BLOCK, BIND)]);
}

#[test]
fn ga102_bar1_root_pri_error_during_bind_does_not_invalidate() {
    for status in [0xbad0_0000, 0xbadf_1100, 0xbadf_5040, u32::MAX] {
        let mut io = Mock::new(&[0, status]);
        assert_eq!(
            ga102().update_bar1_root(&mut io, ROOT, NEW, FB_LEN),
            Err(-5)
        );
        assert_eq!(rebind_and_invalidate_writes(&io), [(BLOCK, BIND)]);
        // a busy read first: the error still ends the wait
        let mut io = Mock::new(&[0, 3, status]);
        assert_eq!(
            ga102().update_bar1_root(&mut io, ROOT, NEW, FB_LEN),
            Err(-5)
        );
        assert_eq!(rebind_and_invalidate_writes(&io), [(BLOCK, BIND)]);
        // before the write: nothing is written
        let mut io = Mock::new(&[status]);
        assert_eq!(
            ga102().update_bar1_root(&mut io, ROOT, NEW, FB_LEN),
            Err(-5)
        );
        assert!(rebind_and_invalidate_writes(&io).is_empty());
    }
}

#[test]
fn ga102_bar1_root_rejects_all_ones_in_either_word() {
    for entry in [0x3456_7890_ffff_ffff, 0xffff_ffff_1234_5678, u64::MAX] {
        assert!(!ga102().root_entry_readable(entry));
    }
    assert!(ga102().root_entry_readable(OLD));
    assert!(Bar1Invalidate::AllPdbs.root_entry_readable(u64::MAX));
}

#[test]
fn bar1_failure_diag_reads_bind_and_vf_fault_regs_on_turing_and_ampere() {
    for kind in [turing(), ga102()] {
        let io = Mock::new(&[0x3]);
        assert_eq!(
            kind.read_failure_diag(&io),
            Some(Bar1FailureDiag {
                vf_bar1_block: BIND,
                vf_bind_status: 0x3,
                pbus_bar1_block: 0x802b_73c0,
                pbus_bind_status: 0,
                fault_addr: 0x0000_0002_0000_1001,
                fault_inst: 0x0000_0002_b73c_0000,
                fault_info: 0x8000_0105,
                fault_status: 0x8000_0001,
            })
        );
        assert_eq!(
            *io.trace.borrow(),
            [
                Read(BLOCK, BIND),
                Read(STATUS, 0x3),
                Read(PBUS_BAR1_BLOCK, 0x802b_73c0),
                Read(PBUS_BIND_STATUS, 0),
                Read(FAULT_STATUS, 0x8000_0001),
                Read(FAULT_INFO, 0x8000_0105),
                Read(FAULT_ADDR_LO, 0x0000_1001),
                Read(FAULT_ADDR_HI, 0x0000_0002),
                Read(FAULT_INST_LO, 0xb73c_0000),
                Read(FAULT_INST_HI, 0x0000_0002),
            ]
        );
    }
}

#[test]
fn bar1_failure_diag_skips_all_pdbs_with_zero_reads() {
    let io = Mock::new(&[]);
    assert_eq!(Bar1Invalidate::AllPdbs.read_failure_diag(&io), None);
    assert!(io.trace.borrow().is_empty());
}

#[test]
fn turing_bar1_root_bind_timeout_captures_diag_before_rollback_restores_root() {
    let mut io = Mock::new(&[0, 2, 2, 2, 2, 2, 0, 0]);
    let mut failed_root = None;
    let mut failed_diag = None;
    assert_eq!(
        turing().replace_bar1_root(
            &mut io,
            ROOT,
            OLD,
            NEW,
            FB_LEN,
            |_| panic!("bind timed out"),
            |io| {
                failed_root = Some(io.root.get());
                failed_diag = turing().read_failure_diag(io);
                io.log(OnFailure);
            },
        ),
        Err((-110, Ok(())))
    );
    assert_eq!(io.root.get(), OLD);
    assert_eq!(failed_root, Some(NEW));
    assert_eq!(failed_diag.map(|d| d.vf_bind_status), Some(2));
    assert_eq!(
        io.trace
            .borrow()
            .iter()
            .filter(|op| matches!(op, WriteRoot(..) | OnFailure))
            .collect::<Vec<_>>(),
        [&WriteRoot(ROOT, NEW), &OnFailure, &WriteRoot(ROOT, OLD)]
    );
}

#[test]
fn turing_bar1_root_success_skips_on_failure() {
    let mut io = Mock::new(&[]);
    assert_eq!(
        turing().replace_bar1_root(
            &mut io,
            ROOT,
            OLD,
            NEW,
            FB_LEN,
            |_| Ok(()),
            |_| panic!("success must not invoke on_failure"),
        ),
        Ok(())
    );
    assert_eq!(io.root.get(), NEW);
    assert!(!io
        .trace
        .borrow()
        .iter()
        .any(|op| matches!(op, Read(FAULT_STATUS, _))));
}

const PROBE_PHYS: u64 = 0x1_2345_0000;
const PROBE_VA: u64 = 0x2_0000_0000;
const PROBE_BAR0_PATTERN: u32 = 0x6a10_2b1a;
const PROBE_BAR1_PATTERN: u32 = 0x51de_0ba1;

#[derive(Debug, PartialEq, Eq)]
enum ProbeOp {
    Bar1Map(u64, u64),
    Bar1Unmap,
    Bar1Read32(u64),
    Bar1Write32(u64, u32),
    Bar0Read32(u64),
    Bar0Write32(u64, u32),
    FlushFb,
}

struct RoundtripMock {
    phys: u64,
    word0: u32,
    word1: u32,
    map_rc: i32,
    flush_rc: Result<(), i32>,
    bar1_read0_rc: i32,
    bar1_write4_rc: i32,
    bar1_read4_rc: i32,
    bar1_write4_mutates_on_err: bool,
    word1_cleared_before_flush: Option<bool>,
    trace: Vec<ProbeOp>,
}

impl RoundtripMock {
    fn new(word0: u32, word1: u32) -> Self {
        Self {
            phys: PROBE_PHYS,
            word0,
            word1,
            map_rc: 0,
            flush_rc: Ok(()),
            bar1_read0_rc: 0,
            bar1_write4_rc: 0,
            bar1_read4_rc: 0,
            bar1_write4_mutates_on_err: false,
            word1_cleared_before_flush: None,
            trace: Vec::new(),
        }
    }
}

impl Bar1RoundtripIo for RoundtripMock {
    fn bar1_map(&mut self, bar1_va: u64, bytes: u64) -> i32 {
        self.trace.push(ProbeOp::Bar1Map(bar1_va, bytes));
        self.map_rc
    }

    fn bar1_unmap(&mut self) {
        self.trace.push(ProbeOp::Bar1Unmap);
    }

    fn bar1_read32(&mut self, offset: u64, value: &mut u32) -> i32 {
        self.trace.push(ProbeOp::Bar1Read32(offset));
        match offset {
            0 => {
                if self.bar1_read0_rc == 0 {
                    *value = self.word0;
                }
                self.bar1_read0_rc
            }
            4 => {
                if self.bar1_read4_rc == 0 {
                    *value = self.word1;
                }
                self.bar1_read4_rc
            }
            _ => -22,
        }
    }

    fn bar1_write32(&mut self, offset: u64, value: u32) -> i32 {
        self.trace.push(ProbeOp::Bar1Write32(offset, value));
        if offset != 4 {
            return -22;
        }
        if self.bar1_write4_rc == 0 || self.bar1_write4_mutates_on_err {
            self.word1 = value;
        }
        self.bar1_write4_rc
    }

    fn bar0_read32(&mut self, phys: u64) -> u32 {
        self.trace.push(ProbeOp::Bar0Read32(phys));
        if phys == self.phys {
            self.word0
        } else if phys == self.phys + 4 {
            self.word1
        } else {
            0
        }
    }

    fn bar0_write32(&mut self, phys: u64, value: u32) {
        self.trace.push(ProbeOp::Bar0Write32(phys, value));
        if phys == self.phys {
            self.word0 = value;
        } else if phys == self.phys + 4 {
            self.word1 = value;
        }
    }

    fn flush_fb(&mut self) -> Result<(), i32> {
        self.trace.push(ProbeOp::FlushFb);
        self.word1_cleared_before_flush = Some(self.word1 == 0);
        self.flush_rc
    }
}

#[test]
fn bar1_roundtrip_probe_passing_trace_clears_phys4_before_flush_and_zeroes_both_words() {
    let mut io = RoundtripMock::new(0xdead_beef, PROBE_BAR1_PATTERN);
    assert_eq!(
        bar1_roundtrip_probe_with(&mut io, PROBE_PHYS, PROBE_VA),
        Ok((PROBE_BAR0_PATTERN, PROBE_BAR1_PATTERN))
    );
    assert_eq!(io.word1_cleared_before_flush, Some(true));
    assert_eq!(io.word0, 0);
    assert_eq!(io.word1, 0);
    assert_eq!(
        io.trace,
        [
            ProbeOp::Bar1Map(PROBE_VA, 0x1000),
            ProbeOp::Bar0Write32(PROBE_PHYS, PROBE_BAR0_PATTERN),
            ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
            ProbeOp::Bar0Read32(PROBE_PHYS),
            ProbeOp::FlushFb,
            ProbeOp::Bar1Read32(0),
            ProbeOp::Bar1Write32(4, PROBE_BAR1_PATTERN),
            ProbeOp::Bar1Read32(4),
            ProbeOp::Bar1Unmap,
            ProbeOp::Bar0Read32(PROBE_PHYS + 4),
            ProbeOp::Bar0Write32(PROBE_PHYS, 0),
            ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
        ]
    );
}

#[test]
fn bar1_roundtrip_probe_map_failure_returns_eio_without_bar0_or_unmap() {
    let mut io = RoundtripMock::new(0x1111_2222, 0x3333_4444);
    io.map_rc = -19;
    assert_eq!(
        bar1_roundtrip_probe_with(&mut io, PROBE_PHYS, PROBE_VA),
        Err(-5)
    );
    assert_eq!(io.trace, [ProbeOp::Bar1Map(PROBE_VA, 0x1000)]);
    assert_eq!(io.word0, 0x1111_2222);
    assert_eq!(io.word1, 0x3333_4444);
}

#[test]
fn bar1_roundtrip_probe_flush_failure_unmaps_and_zeroes_both_words() {
    let mut io = RoundtripMock::new(0x1111_2222, PROBE_BAR1_PATTERN);
    io.flush_rc = Err(-110);
    assert_eq!(
        bar1_roundtrip_probe_with(&mut io, PROBE_PHYS, PROBE_VA),
        Err(-110)
    );
    assert_eq!(io.word1_cleared_before_flush, Some(true));
    assert_eq!(io.word0, 0);
    assert_eq!(io.word1, 0);
    assert_eq!(
        io.trace,
        [
            ProbeOp::Bar1Map(PROBE_VA, 0x1000),
            ProbeOp::Bar0Write32(PROBE_PHYS, PROBE_BAR0_PATTERN),
            ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
            ProbeOp::Bar0Read32(PROBE_PHYS),
            ProbeOp::FlushFb,
            ProbeOp::Bar1Unmap,
            ProbeOp::Bar0Write32(PROBE_PHYS, 0),
            ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
        ]
    );
}

#[test]
fn bar1_roundtrip_probe_write32_failure_with_stale_phys4_aborts_unmaps_and_zeroes() {
    for mutates_on_err in [false, true] {
        let mut io = RoundtripMock::new(0, PROBE_BAR1_PATTERN);
        io.bar1_write4_rc = -5;
        io.bar1_write4_mutates_on_err = mutates_on_err;
        assert_eq!(
            bar1_roundtrip_probe_with(&mut io, PROBE_PHYS, PROBE_VA),
            Err(-5)
        );
        assert_eq!(io.word1_cleared_before_flush, Some(true));
        assert_eq!(io.word0, 0);
        assert_eq!(io.word1, 0);
        assert_eq!(
            io.trace,
            [
                ProbeOp::Bar1Map(PROBE_VA, 0x1000),
                ProbeOp::Bar0Write32(PROBE_PHYS, PROBE_BAR0_PATTERN),
                ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
                ProbeOp::Bar0Read32(PROBE_PHYS),
                ProbeOp::FlushFb,
                ProbeOp::Bar1Read32(0),
                ProbeOp::Bar1Write32(4, PROBE_BAR1_PATTERN),
                ProbeOp::Bar1Unmap,
                ProbeOp::Bar0Write32(PROBE_PHYS, 0),
                ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
            ]
        );
    }
}

#[test]
fn bar1_roundtrip_probe_bar1_read_failures_abort_unmap_zero_and_skip_verify_readback() {
    let mut read0_fail = RoundtripMock::new(0, PROBE_BAR1_PATTERN);
    read0_fail.bar1_read0_rc = -5;
    assert_eq!(
        bar1_roundtrip_probe_with(&mut read0_fail, PROBE_PHYS, PROBE_VA),
        Err(-5)
    );
    assert_eq!(read0_fail.word0, 0);
    assert_eq!(read0_fail.word1, 0);
    assert_eq!(
        read0_fail.trace,
        [
            ProbeOp::Bar1Map(PROBE_VA, 0x1000),
            ProbeOp::Bar0Write32(PROBE_PHYS, PROBE_BAR0_PATTERN),
            ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
            ProbeOp::Bar0Read32(PROBE_PHYS),
            ProbeOp::FlushFb,
            ProbeOp::Bar1Read32(0),
            ProbeOp::Bar1Unmap,
            ProbeOp::Bar0Write32(PROBE_PHYS, 0),
            ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
        ]
    );

    let mut read4_fail = RoundtripMock::new(0, PROBE_BAR1_PATTERN);
    read4_fail.bar1_read4_rc = -19;
    assert_eq!(
        bar1_roundtrip_probe_with(&mut read4_fail, PROBE_PHYS, PROBE_VA),
        Err(-5)
    );
    assert_eq!(read4_fail.word0, 0);
    assert_eq!(read4_fail.word1, 0);
    assert_eq!(
        read4_fail.trace,
        [
            ProbeOp::Bar1Map(PROBE_VA, 0x1000),
            ProbeOp::Bar0Write32(PROBE_PHYS, PROBE_BAR0_PATTERN),
            ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
            ProbeOp::Bar0Read32(PROBE_PHYS),
            ProbeOp::FlushFb,
            ProbeOp::Bar1Read32(0),
            ProbeOp::Bar1Write32(4, PROBE_BAR1_PATTERN),
            ProbeOp::Bar1Read32(4),
            ProbeOp::Bar1Unmap,
            ProbeOp::Bar0Write32(PROBE_PHYS, 0),
            ProbeOp::Bar0Write32(PROBE_PHYS + 4, 0),
        ]
    );
}

#[test]
fn activate_with_failure_diag_runs_on_failure_before_recover_and_returns_recover_result() {
    #[derive(Default)]
    struct DynState {
        dyn_live: bool,
        events: RefCell<Vec<&'static str>>,
    }

    for (inner_diag, recover_res, expected) in [
        (Some(0xDEAD_0001u32), Ok(()), Ok(())),
        (None, Err(-22), Err(-22)),
    ] {
        let mut ctx = DynState::default();
        let mut seen_diag = None;
        let res = activate_with_failure_diag(
            &mut ctx,
            |s| {
                s.dyn_live = inner_diag.is_none();
                s.events.borrow_mut().push("activate");
                Err((-5, inner_diag))
            },
            |s, diag| {
                if inner_diag.is_none() {
                    assert!(s.dyn_live, "fallback capture must run before teardown");
                }
                seen_diag = Some(diag);
                s.events.borrow_mut().push("on_failure");
            },
            |s, err| {
                assert_eq!(err, -5);
                s.dyn_live = false;
                s.events.borrow_mut().push("recover");
                recover_res
            },
        );
        assert_eq!(res, expected);
        assert_eq!(seen_diag, Some(inner_diag));
        assert!(!ctx.dyn_live);
        assert_eq!(*ctx.events.borrow(), ["activate", "on_failure", "recover"]);
    }
}

#[test]
fn activate_with_failure_diag_skips_diag_and_recover_on_success() {
    let mut events = Vec::new();
    let res: Result<(), i32> = activate_with_failure_diag::<_, i32, u32>(
        &mut events,
        |log| {
            log.push("activate");
            Ok(())
        },
        |_, _| panic!("success must not invoke on_failure diagnostics"),
        |_, _| panic!("success must not invoke recover"),
    );
    assert_eq!(res, Ok(()));
    assert_eq!(events, ["activate"]);
}

#[test]
fn turing_bar2_invalidate_is_hub_only_without_the_bar1_barrier() {
    let mut writes = Vec::new();
    super::VfTlbInvalidate::TuringBar2(ROOT)
        .issue(|| Ok::<(), i32>(()), |reg, value| writes.push((reg, value)))
        .unwrap();
    assert_eq!(
        writes,
        [
            (0xb8_30a0, 0x02f1_cac0),
            (0xb8_30a4, 0),
            (INVALIDATE, 0x8000_0005)
        ]
    );
}
