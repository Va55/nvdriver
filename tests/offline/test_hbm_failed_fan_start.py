"""Record the memory clock writes of a GV100 open, from the HBM start through its teardown."""

from pathlib import Path
import unittest

if __package__:
    from ._pmu_bringup_harness import BRINGUP_RS, ROOT, compile_and_run
else:
    from _pmu_bringup_harness import BRINGUP_RS, ROOT, compile_and_run

FUNCTIONS = ("runtime_hbm_startup", "runtime_hbm_teardown", "log_hbm_outcome")


def item(source: str, marker: str) -> str:
    start = source.index(marker)
    return source[start:source.index("\n}", start) + 2]


class HbmFailedFanStartTests(unittest.TestCase):
    def test_memory_clock_writes(self):
        bringup = BRINGUP_RS.read_text(encoding="utf-8")
        chunks = [item(bringup, f"fn {name}(") for name in FUNCTIONS]
        admission = item(bringup, "fn runtime_prepare_ce_and_video(")
        admission = admission.split(") -> bool {", 1)[1].split("\n    if nvlink_ready", 1)[0]
        chunks.append(
            "#[allow(unused_variables)]\n"
            "fn hbm_work_allowed_with_fan(hbm_session: &HbmSession, regs: &LockedGpuRegisters, fan_alive: bool, "
            "runtime_result: &mut Result<(), bar1_bringup::RuntimeHoldError>) -> bool {"
            + "\n    let hbm_verified = hbm_session.is_clock_verified(UNKNOWN.get()) && regs.retained_gv100_hbm().is_none();" + admission + "\n    true\n}\n"
            "fn hbm_work_allowed(hbm_session: &HbmSession, regs: &LockedGpuRegisters, "
            "runtime_result: &mut Result<(), bar1_bringup::RuntimeHoldError>) -> bool {\n"
            "    hbm_work_allowed_with_fan(hbm_session, regs, true, runtime_result)\n}"
        )
        # Reuse the core's model of the memory clock registers.
        core = (ROOT / "src/nvidia/src/gpu/hbm_clock.rs").read_text(encoding="utf-8")
        core = "\n".join(line.removeprefix("    ") for line in core[core.index("mod tests {"):].splitlines())
        chunks += [item(core, marker) for marker in (
            "struct MockGv100 {", "impl MockGv100 {", "impl RegisterIo for MockGv100 {")]
        harness = Path(__file__).with_suffix(".rs").read_text(encoding="utf-8")
        compile_and_run(
            harness.replace("/* PRODUCTION */", "\n\n".join(chunks)),
            "hbm_failed_fan_start",
            test_args=("--test-threads=1",),
        )

    def test_slot_reservation_and_reuse(self):
        source = (ROOT / "src/nvidia/kernel/rmapi_node.rs").read_text(encoding="utf-8")
        start = source.index("struct HbmInstabilitySlot")
        end = source.index("#[inline]\npub(crate) fn take_hbm_instability_reasons", start)
        fixture = Path(__file__).with_name("test_hbm_slot.rs").read_text(encoding="utf-8")
        helpers = [item(source, marker) for marker in (
            'pub unsafe extern "C" fn nv_rs_rmapi_hbm_slot_reclaim(',
            "pub(crate) fn hbm_clock_unknown(",
            "pub(crate) fn set_hbm_clock_unknown(",
        )]
        compile_and_run(fixture.replace("/* SLOTS */", source[start:end] + "\n".join(helpers)),
                        "hbm_slot", test_args=("--test-threads=1",))

    def test_the_published_state_ends_also_when_the_runtime_did_not_start(self):
        runtime = item(BRINGUP_RS.read_text(encoding="utf-8"), "fn run_runtime_engines(")
        start = runtime.index("if ce_ready {")
        indent = runtime[runtime.rindex("\n", 0, start):start]
        after = runtime[runtime.index(indent + "}", start):]
        self.assertIn(indent + "crate::rmapi_node::end_live_state(", after)
        # The runtime, and with it the first client, starts only if the clock check of this start passed.
        check = runtime.index("let ce_ready = runtime_prepare_ce_and_video(")
        self.assertIn("hbm_verified,", runtime[check:start])
        self.assertLess(runtime.index("let hbm_verified = tick_aux.hbm_session.is_clock_verified("), check)
        self.assertIn("&& io.registers.retained_gv100_hbm().is_none();", runtime)
        self.assertIn("let precharged = goes_on && io.registers.device_id().is_ok_and(|id| runtime_hbm_precharge(io, id));", BRINGUP_RS.read_text(encoding="utf-8"))
        self.assertLess(start, runtime.index("crate::bar1_bringup::run_runtime_hold("))


if __name__ == "__main__":
    unittest.main()
