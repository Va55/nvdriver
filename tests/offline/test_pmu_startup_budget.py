"""Run the actual level-9 caller and NVDEC sequence with scripted time and IO."""

from pathlib import Path
import unittest

if __package__:
    from ._pmu_bringup_harness import BRINGUP_RS, compile_and_run
else:
    from _pmu_bringup_harness import BRINGUP_RS, compile_and_run


class StartupBudgetTests(unittest.TestCase):
    def test_startup(self):
        source = BRINGUP_RS.read_text(encoding="utf-8")

        # Like test_rmapi_gr_interrupt.py, link only the kernel code under test.
        # Omit unrelated engine setup between the NVDEC and shared video passes.
        def between(start, end, text=source):
            first = text.index(start)
            return text[first:text.index(end, first)]

        def function(name):
            return between(f"fn {name}(", "\n}\n") + "\n}"

        fbq = source.split("impl pmu_fbq::Io for PmuIo", 1)[1]
        runtime = source.split("fn run_runtime_engines(", 1)[1].split(") {", 1)[1]
        production = "\n".join([
            between("const STEP_FILLS:", "const PAGE:"),
            function("status_code"),
            between("macro_rules! field", "/// Register, BAR2"),
            "impl PmuIo<'_, '_> {",
            between("    fn deadline(", "    fn expired("),
            between("    fn write32(", "    fn surface_read(", fbq),
            "}",
            function("runtime_nvdec_boot"),
            between("const NVENC_FALCON_BASES:", "fn runtime_video_mask"),
            function("runtime_video_mask"),
            function("runtime_video_unload"),
            "impl Start<'_> { fn run(&mut self, guard: &mut Registers, loaded: (), reload: ()) {",
            between("        if self.steps & STEP_FILLS", "\n}\n") + "\n}",
            "fn run_runtime_engines(io: &mut PmuIo, nvdec_wpr_addr: Option<u64>,"
            " _: (), _: (), _: (), _: &mut ()) {",
            # Start at NVDEC, after the independent V100 DBI admission check.
            between("if let Some(nvdec_wpr_addr) = nvdec_wpr_addr {", "let mut nvlink_ready", runtime),
            between("let video_mask = runtime_video_mask", "\n    true\n}"),
            "    steady_state(io); }",
            "fn reset_budget(mut reset_io: &mut PmuIo, loaded: ()) -> bool {",
            between("*field!(reset_io, budget) = Some", "// Clear PFIFO TRIGGER"),
            "    fecs_ok }",
        ])
        compile_and_run(
            production + Path(__file__).with_suffix(".rs").read_text(encoding="utf-8"),
            "startup",
        )


if __name__ == "__main__":
    unittest.main()
