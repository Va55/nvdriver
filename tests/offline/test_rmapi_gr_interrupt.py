"""Exercise the kernel-only GR interrupt service with scripted PCI reads."""

import re
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
ENGINE = ROOT / "src/nvidia/kernel/rmapi_engine.rs"

# The kernel module cannot be linked in a host test. Compile the production
# methods against a PCI stub and record every MMIO access they issue.
HARNESS = r"""
use std::collections::VecDeque;

// The engine shares its checked PCI reader with other engines. Keep its
// unit-test hooks inactive so all operations reach the scripted PCI stub.
use Pci as c_void;
type NvStatus = u32;
mod status {
    pub const INVALID_STATE: u32 = 1;
}
fn is_pri_fault_word(word: u32) -> bool {
    word == u32::MAX || (word & 0xfff0_0000) == 0xbad0_0000
}
mod tests {
    use super::{NvStatus, Pci};
    pub fn mock_pci_read32(_: *mut Pci, _: u64) -> Option<Result<u32, NvStatus>> { None }
    pub fn mock_pci_write32(_: *mut Pci, _: u64, _: u32) -> Option<Result<(), NvStatus>> { None }
}

/* PCI_READER */

/* POLL_OUTCOME */

// The methods that go by class have their own tests.
fn gv100_trapped_class(_: &mut LiveEngine, _: u32) {}
fn serve_gv100_sw_method(_: &mut LiveEngine, _: u32, _: u32, _: ()) -> Result<Option<bool>, NvStatus> {
    Ok(None)
}

struct Pci {
    status: VecDeque<Option<u32>>,
    fail_write_reg: Option<u64>,
    accesses: Vec<(char, u64, u32)>,
}

unsafe fn nv_rs_pci_read32(pci: *mut Pci, reg: u64, out: *mut u32) -> i32 {
    let pci = unsafe { &mut *pci };
    let value = match reg {
        0x40_0100 => pci.status.pop_front().unwrap_or(Some(0)),
        0x40_0704 => Some(0x023c),
        0x40_0708 => Some(1),
        _ => Some(0),
    };
    pci.accesses.push(('r', reg, value.unwrap_or(0)));
    if let Some(value) = value {
        unsafe { *out = value };
        0
    } else {
        -5
    }
}

unsafe fn nv_rs_pci_write32(pci: *mut Pci, reg: u64, value: u32) -> i32 {
    let pci = unsafe { &mut *pci };
    pci.accesses.push(('w', reg, value));
    if pci.fail_write_reg == Some(reg) {
        -5
    } else {
        0
    }
}

#[derive(Clone, Copy)]
enum EngineArchMode {
    VoltaGv100,
}

struct FatalFaultBatch;

struct LiveEngine {
    active: bool,
    pci: *mut Pci,
    gpu_id: u32,
    runtime_gen: u64,
    arch_mode: EngineArchMode,
    pgraph_fifo_restore_pending: bool,
}

#[derive(Default)]
struct PgraphExceptionSummary {
    exception: u32,
    gpc_detail: u32,
}

impl PgraphExceptionSummary {
    fn fatal_xid_code(&self) -> Option<u32> { None }
    fn faulting_inst_ptr(&self) -> Option<u64> { None }
    fn requested_warp_esr(&self) -> u32 { 0 }
}

mod nv_rs_core {
    pub mod rmapi {
        pub mod channel {
            pub fn restarts() -> u64 { 0 }
        }
    }
}

unsafe fn nv_rs_rmapi_pgraph_rc_reserve_slot(_: u32, _: bool) -> u64 { 1 }
unsafe fn nv_rs_rmapi_pgraph_rc_release_slots(_: u32, _: u64, _: u32) {}

unsafe fn nv_rs_rmapi_schedule_pgraph_rc_fault(
    _: u32,
    _: u64,
    _: u64,
    _: u32,
    _: u32,
    _: u32,
    _: u32,
    _: u64,
    _: u64,
) {}

fn clear_pgraph_exceptions_into(
    _: &mut LiveEngine,
    _: bool,
    _: &mut PgraphExceptionSummary,
) -> Result<(), NvStatus> {
    panic!("fixture has no PGRAPH exception interrupt");
}

impl LiveEngine {
    fn adopt_irq_pgraph_fifo_restore_debt(&mut self) {}

    fn clear_pfifo_pbdma_intrs_outcome(
        &mut self,
        _: Option<&mut FatalFaultBatch>,
    ) -> PfifoPollOutcome {
        panic!("fixture has no PFIFO interrupt");
    }

    fn queue_gv100_non_replayable_mmu_fault(&self) {}

    /* ENGINE_METHODS */
}

fn service(status: Option<u32>) -> Vec<(char, u64, u32)> {
    let mut pci = Pci { status: [status, Some(0)].into(), fail_write_reg: None, accesses: Vec::new() };
    LiveEngine {
        active: true,
        pci: &mut pci,
        gpu_id: 0,
        runtime_gen: 1,
        arch_mode: EngineArchMode::VoltaGv100,
        pgraph_fifo_restore_pending: false,
    }
    .service_interrupts();
    pci.accesses
}

#[test]
fn invalid_status_stops_before_any_trap_read_or_write() {
    for status in [Some(0xbad0_0200), Some(0xbad0_0010), Some(u32::MAX), Some(0), None] {
        assert_eq!(service(status), [
            ('r', 0x2100, 0),
            ('r', 0x40_0100, status.unwrap_or(0)),
        ], "status {status:x?}");
    }
}

#[test]
fn valid_interrupts_keep_the_ack_and_fifo_enable() {
    for status in [0x200, 0x10] {
        let accesses = service(Some(status));
        let writes: Vec<_> = accesses.iter().copied()
            .filter(|&(op, _, _)| op == 'w').collect();
        let mut expected = vec![('w', 0x40_0100, status), ('w', 0x40_0500, 1)];
        if status == 0x10 {
            assert!(accesses.contains(&('r', 0x40_0704, 0x023c)));
            expected.insert(0, ('w', 0x40_7024, 0));
            expected.insert(0, ('w', 0x40_0500, 0x1_0000));
        }
        assert_eq!(writes, expected);
    }
}

#[test]
fn sw_method_write_error_restores_fifo_and_returns_retryable() {
    let mut pci = Pci {
        status: [Some(0x10), Some(0)].into(),
        fail_write_reg: Some(0x40_7024),
        accesses: Vec::new(),
    };
    let mut eng = LiveEngine {
        active: true,
        pci: &mut pci,
        gpu_id: 0,
        runtime_gen: 1,
        arch_mode: EngineArchMode::VoltaGv100,
        pgraph_fifo_restore_pending: false,
    };
    assert_eq!(eng.service_interrupts_outcome(None), PfifoPollOutcome::RetryableIoError);
    let writes: Vec<_> = pci.accesses.iter().copied().filter(|&(op, _, _)| op == 'w').collect();
    assert_eq!(writes, [('w', 0x40_0500, 0x1_0000), ('w', 0x40_7024, 0), ('w', 0x40_0500, 0)]);
}

#[test]
fn pending_fifo_restore_debt_retries_when_pgraph_intr_is_zero() {
    let mut pci = Pci { status: [Some(0)].into(), fail_write_reg: None, accesses: Vec::new() };
    let mut eng = LiveEngine {
        active: true,
        pci: &mut pci,
        gpu_id: 0,
        runtime_gen: 1,
        arch_mode: EngineArchMode::VoltaGv100,
        pgraph_fifo_restore_pending: true,
    };
    assert_eq!(eng.service_interrupts_outcome(None), PfifoPollOutcome::Complete);
    assert!(!eng.pgraph_fifo_restore_pending);
    assert!(pci.accesses.contains(&('w', 0x40_0500, 1)));
}

#[test]
fn budget_exhaustion_returns_budget_exhausted() {
    let mut pci = Pci {
        status: std::iter::repeat_n(Some(0x200), 65).collect(),
        fail_write_reg: None,
        accesses: Vec::new(),
    };
    let mut eng = LiveEngine {
        active: true,
        pci: &mut pci,
        gpu_id: 0,
        runtime_gen: 1,
        arch_mode: EngineArchMode::VoltaGv100,
        pgraph_fifo_restore_pending: false,
    };
    assert_eq!(eng.service_interrupts_outcome(None), PfifoPollOutcome::BudgetExhausted);
}
"""


class GrInterruptServiceTests(unittest.TestCase):
    def test_mmio_accesses(self):
        engine = ENGINE.read_text()
        live = engine.split("impl LiveEngine {", 1)[1].split("\n}", 1)[0]
        methods = re.findall(
            r"^    (?:pub(?:\(crate\))? )?fn (?:pci_read32_checked|pci_write32_checked|"
            r"read_pci_checked|read_pri_register|restore_pgraph_fifo_access|"
            r"service_interrupts_outcome|service_interrupts)\(.*?^    \}",
            live, re.MULTILINE | re.DOTALL,
        )
        reader = re.search(
            r"^pub\(crate\) fn pci_read32_checked\(.*?^pub\(crate\) fn pci_write32_checked\(.*?^\}",
            engine, re.MULTILINE | re.DOTALL,
        )
        self.assertIsNotNone(reader)
        poll_outcome = re.search(
            r"^#\[derive\(Clone, Copy, Debug, PartialEq, Eq\)\]\npub\(crate\) enum PfifoPollOutcome \{.*?^impl PfifoPollOutcome \{.*?^\}",
            engine, re.MULTILINE | re.DOTALL,
        )
        self.assertIsNotNone(poll_outcome)
        harness = HARNESS.replace("/* PCI_READER */", reader.group()).replace(
            "/* POLL_OUTCOME */", poll_outcome.group()
        )
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "gr_interrupt.rs"
            runner = Path(directory) / "gr_interrupt"
            source.write_text(harness.replace("/* ENGINE_METHODS */", "\n".join(methods)))
            subprocess.run(
                ["rustc", "--edition=2024", "--test", source, "-o", runner],
                cwd=ROOT, check=True,
            )
            subprocess.run([runner], check=True)


if __name__ == "__main__":
    unittest.main()
