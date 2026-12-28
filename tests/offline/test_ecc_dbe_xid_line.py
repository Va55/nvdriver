"""Host check of the double-bit error line: the place that nv_rs_ecc_dbe_xid_log names for each bit, and its caller."""

from pathlib import Path
import re
import subprocess
import tempfile
import unittest

if __package__:
    from ._pmu_bringup_harness import BRINGUP_RS, ROOT, compile_and_run
else:
    from _pmu_bringup_harness import BRINGUP_RS, ROOT, compile_and_run
MAIN = r"""
#include <stdio.h>
typedef unsigned int u32;
typedef unsigned long long u64;
#define scnprintf snprintf /* the same as long as the text fits, which all 32 places at once show */
#define pr_err printf
%s
int main(void)
{
    for (u32 i = 0; i < 34; i++)
        nv_rs_ecc_dbe_xid_log(0x8100, 3, 7, 11, 82, i < 32 ? 1u << i : i == 32 ? ~0u : 0);
}
"""


class EccDbeXidLine(unittest.TestCase):
    def test_each_place_all_places_and_none(self):
        owner = (ROOT / "kernel-open/nvidia/gpu_owner.c").read_text(encoding="utf-8")
        function = re.search(r"(?m)^void nv_rs_ecc_dbe_xid_log\([^{]*\{[\s\S]*?\n\}", owner).group()
        with tempfile.TemporaryDirectory() as tmp:
            build = ["cc", "-Wall", "-Wextra", "-Werror", "-fsanitize=address", "-x", "c", "-", "-o", f"{tmp}/xid"]
            subprocess.run(build, input=MAIN % function, text=True, check=True)
            out = subprocess.run([f"{tmp}/xid"], check=True, timeout=5, capture_output=True, text=True).stdout
        places = [f"{i // 2}/{i % 2}" for i in range(32)]
        self.assertEqual(out.splitlines(), [
            "NVRM: Xid (GPU:0x00008100): 48, An uncorrectable double bit error (DBE) has been detected on GPU in the "
            f"framebuffer at partition/subpartition {place} (delta=3 total_dbe=7 total_sbe=11 hbm_ndiv=82)"
            for place in (*places, ",".join(places), "unknown")])

    def test_per_partition_backoff(self):
        source = BRINGUP_RS.read_text(encoding="utf-8")
        items = ("struct HbmEccHistory", "struct HbmEccPoll", "fn init_hbm_ecc",
                 "fn report_hbm_ecc_backoff", "fn poll_and_publish_ecc")
        poll = "\n".join(
            re.search(rf"(?m)^{item}[^{{]*\{{[\s\S]*?\n\}}", source).group() for item in items
        )
        start = source[source.index("fn runtime_init_tick_aux("):source.index("struct RuntimeP0State {")]
        seed = "poll_and_publish_ecc(io.registers, history, true)"
        seeds_bracket_raise = (start.index(seed) < start.index("runtime_hbm_startup(")
                               < start.index("seed_power_cap_gov(") < start.rindex(seed))
        fixture = Path(__file__).with_suffix(".rs").read_text(encoding="utf-8")
        fixture = fixture.replace("/* POLL */", poll).replace("/* STARTUP_SEEDS */ false", str(seeds_bracket_raise).lower())
        compile_and_run(fixture, "hbm_ecc_backoff")

    def test_caller_passes_and_keeps_the_counts(self):
        rust = " ".join((ROOT / "src/nvidia/kernel/pmu_bringup.rs").read_text(encoding="utf-8").split())
        for code in ("total_sbe: u64, active_ndiv: u32, risen_subps: u32, );",
                     "report_hbm_ecc_backoff( regs, hbm_ecc, this_gpu_id,"):
            self.assertIn(code, rust)


if __name__ == "__main__":
    unittest.main()
