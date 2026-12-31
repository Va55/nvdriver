"""Both activation paths read the InfoROM flash file system.

No host test can run an activation, so this checks the source order of the calls."""

import re
import unittest
from pathlib import Path

KERNEL = Path(__file__).resolve().parents[2] / "src/nvidia/kernel"


class FlashInfoRomActivationTests(unittest.TestCase):
    def calls(self, name, file="rmapi_node.rs"):
        """The InfoROM steps the function `name` calls, in source order, comments left out."""
        functions = re.findall(
            rf"^(?:pub\S* )?(?:unsafe )?fn {name}\(.*?^}}$", (KERNEL / file).read_text(encoding="utf-8"), re.M | re.S
        )
        self.assertEqual(len(functions), 1, name)
        code = re.sub(r"//[^\n]*|/\*.*?\*/", "", functions[0].split(f"{name}(", 1)[1], flags=re.S)
        return re.findall(
            r"\b((?:populate_live_inforom_located|populate_live_inforom|refresh_flash_inforom|seed_legacy_inforom|read_legacy_inforom"
            r"|activate_tesla_clocks|activate_gp100_inforom|gp100_inforom_release_slot|run_without_node_lock|refresh_ecc_enabled|refresh_legacy_ecc_state"
            r"|apply_live_inforom_retired_pages|apply_gv100_retired_pages|engines\.activate|read_gv100_ecc_units)(?=\()"
            r"|facts\.vbios_tesla_clocks(?= = None;)|let Some\(function\) = function else"
            r"|classes\.memory\.retired_pages\(|(?:f|facts)\.ecc_enabled(?= =)|facts\.video(?= =)|rd\(0x9a_050c\)"
            r"|(?:if [^{}]* \{ )?f\.gv100_ecc_units = [^;]*; \}?|refresh_ecc_modes\([^;]*;)",
            " ".join(code.split()),
        )

    def test_gv100_applies_the_retired_pages_before_the_first_allocation(self):
        self.assertEqual(
            self.calls("activate_runtime"),
            ["apply_gv100_retired_pages", "engines.activate", "classes.memory.retired_pages(", "facts.video"],
        )
        self.assertEqual(
            self.calls("apply_gv100_retired_pages"),
            ["populate_live_inforom", "refresh_ecc_enabled", "apply_live_inforom_retired_pages"],
        )

    def test_gv100_reads_the_flash_and_the_ecc_units_after_it(self):
        self.assertEqual(
            self.calls("finish_runtime_activation"),
            ["refresh_flash_inforom", "activate_tesla_clocks", "refresh_ecc_modes(f, ecc_report_disabled(), try_rd);",
             "if f.is_gv100() { f.gv100_ecc_units = nv_rs_core::rmapi::nvml_ctrl::"
             "read_gv100_ecc_units( ecc_report_disabled(), try_rd, ); }"],
        )

    def test_gv100_withdraws_the_clocks_before_releasing_the_inforom_slot(self):
        self.assertEqual(
            self.calls("refresh_flash_inforom"),
            ["facts.vbios_tesla_clocks", "let Some(function) = function else", "gp100_inforom_release_slot"],
        )

    def test_pascal_reads_it_once_before_the_flat_scan(self):
        self.assertEqual(
            self.calls("activate_legacy_runtime"),
            [
                "facts.video",
                "seed_legacy_inforom",
                "read_legacy_inforom",
                "refresh_ecc_modes(facts, ecc_report_disabled(), try_rd);",
                "refresh_legacy_ecc_state",
                "populate_live_inforom_located",
                "apply_live_inforom_retired_pages",
            ],
        )
        self.assertEqual(
            self.calls("refresh_legacy_ecc_state"),
            ["refresh_ecc_enabled"],
        )
        self.assertEqual(
            self.calls("seed_legacy_inforom", "rmapi_inforom.rs"), ["activate_tesla_clocks"]
        )
        self.assertEqual(
            self.calls("read_legacy_inforom", "rmapi_inforom.rs"),
            ["run_without_node_lock", "activate_gp100_inforom"],
        )

    def test_both_paths_clear_the_logs_of_the_live_telemetry(self):
        source = (KERNEL / "rmapi_node.rs").read_text(encoding="utf-8")
        for name in ("finish_runtime_activation", "activate_legacy_runtime"):
            body = re.search(rf"unsafe fn {name}\(.*?^}}$", source, re.M | re.S)[0]
            for log in ("clock_log_mut", "util_log_mut"):
                self.assertRegex(body, log + r"\(gpu_id\) \{\n +log\.clear\(\);", name)

    def test_every_pascal_board_reads_the_list_of_retired_pages(self):
        code = " ".join((KERNEL / "rmapi_node.rs").read_text(encoding="utf-8").split())
        self.assertIn("|f| (f.known_ecc_enabled(), f.has_flash_page_list()));", code)
        self.assertIn("(&mut *node, gpu_id, legacy_ecc_enabled, pci, flash_list);", code)


if __name__ == "__main__":
    unittest.main()
