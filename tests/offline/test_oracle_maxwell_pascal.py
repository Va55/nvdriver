#!/usr/bin/env python3
"""Offline tests for tools/oracle_maxwell_pascal.py hwref discovery and golden vectors."""
from __future__ import annotations

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/oracle_maxwell_pascal.py"
sys.path.insert(0, str(ROOT / "tools"))

import oracle_maxwell_pascal as omp  # noqa: E402

SUBPROCESS_TIMEOUT = 60


def _run_script(
    *args: str, env: dict[str, str] | None = None
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-O", str(SCRIPT), *args],
        capture_output=True,
        text=True,
        check=False,
        timeout=SUBPROCESS_TIMEOUT,
        env=env,
    )


class OracleMaxwellPascalTests(unittest.TestCase):
    def test_help_works_without_unicorn(self) -> None:
        proc = _run_script("--help")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("--kernel-src", proc.stdout)
        self.assertIn("--check-offline", proc.stdout)

    def test_explicit_missing_kernel_src_fails_without_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = pathlib.Path(tmp) / "does-not-exist"
            proc = _run_script("--check-offline", "--kernel-src", str(missing), "--json")
            self.assertNotEqual(proc.returncode, 0)
            payload = json.loads(proc.stdout)
            self.assertFalse(payload["passed"])
            self.assertTrue(any("not found" in d for r in payload["results"] for d in r["diffs"]))

            env = dict(os.environ, NV_RS_KERNEL_SRC=str(missing))
            proc_env = _run_script("--check-offline", "--json", env=env)
            self.assertNotEqual(proc_env.returncode, 0)
            payload_env = json.loads(proc_env.stdout)
            self.assertFalse(payload_env["passed"])

            # Explicitly empty --kernel-src "" and NV_RS_KERNEL_SRC="" must fail instead of falling back.
            proc_empty = _run_script("--check-offline", "--kernel-src", "", "--json")
            self.assertNotEqual(proc_empty.returncode, 0)
            self.assertFalse(json.loads(proc_empty.stdout)["passed"])

            proc_empty_env = _run_script(
                "--check-offline",
                "--json",
                env=dict(os.environ, NV_RS_KERNEL_SRC=""),
            )
            self.assertNotEqual(proc_empty_env.returncode, 0)
            self.assertFalse(json.loads(proc_empty_env.stdout)["passed"])

    def test_detects_hwref_macro_drift(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            gm107 = root / omp.GM107_DEV_MMU_REL
            gp100 = root / omp.GP100_DEV_MMU_REL
            gm107.parent.mkdir(parents=True)
            gp100.parent.mkdir(parents=True)
            # Trailing suffix like +1 must NOT match the expected bit range.
            gm107.write_text("#define NV_MMU_PDE_APERTURE_BIG (0*32+1):(0*32+0)+1 /* RWXVF */\n")
            gp100.write_text("#define NV_MMU_VER2_PDE_IS_PDE 0:0+1 /* RWXVF */\n")

            gm_diffs = omp.check_gm107_dev_mmu_hwref(root)
            gp_diffs = omp.check_gp100_dev_mmu_hwref(root)
            self.assertTrue(any("NV_MMU_PDE_APERTURE_BIG" in d for d in gm_diffs))
            self.assertTrue(any("NV_MMU_VER2_PDE_IS_PDE" in d for d in gp_diffs))

    def test_offline_success_with_analysis_root_and_blocked_unicorn(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            td = pathlib.Path(tmp)
            kernel_root = td / "analysis" / "extracted/kernel"
            gm107 = kernel_root / omp.GM107_DEV_MMU_REL
            gp100 = kernel_root / omp.GP100_DEV_MMU_REL
            gm107.parent.mkdir(parents=True)
            gp100.parent.mkdir(parents=True)
            gm107.write_text(
                "".join(f"#define {m} {bits} /* RWXVF */\n" for m, bits in omp.GM107_EXPECTED_DEFS.items())
            )
            gp100.write_text(
                "".join(f"#define {m} {bits} /* RWXVF */\n" for m, bits in omp.GP100_EXPECTED_DEFS)
            )
            # Shadow unicorn with an ImportError stub so this also proves --check-offline is unicorn-free.
            blocker = td / "block_unicorn"
            blocker.mkdir()
            (blocker / "unicorn.py").write_text('raise ImportError("unicorn intentionally blocked")\n')
            env = {k: v for k, v in os.environ.items() if k != "NV_RS_KERNEL_SRC"}
            env["NV_RS_ANALYSIS_ROOT"] = str(td / "analysis")
            env["PYTHONPATH"] = f"{blocker}{os.pathsep}{env.get('PYTHONPATH', '')}".rstrip(os.pathsep)
            proc = _run_script("--check-offline", "--require-hwref", "--json", env=env)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            payload = json.loads(proc.stdout)
            self.assertTrue(payload["passed"], payload)
            self.assertEqual(payload["passed_count"], 2)

    def test_live_shipped_headers_when_present(self) -> None:
        hdr_gm, _ = omp.discover_hwref_header(omp.GM107_DEV_MMU_REL)
        hdr_gp, _ = omp.discover_hwref_header(omp.GP100_DEV_MMU_REL)
        if hdr_gm is None or hdr_gp is None:
            self.skipTest("shipped 580.178.04 dev_mmu.h headers not present")
        proc = _run_script("--check-offline", "--require-hwref", "--json")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        payload = json.loads(proc.stdout)
        self.assertTrue(payload["passed"], payload)
        self.assertEqual(payload["passed_count"], 2)


if __name__ == "__main__":
    unittest.main()
