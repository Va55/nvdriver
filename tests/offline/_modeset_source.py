"""Shared source-extraction and host-C test helpers for offline modeset/DRM tests."""

import re
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Sequence
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
MODESET_INCLUDE_DIR = REPO_ROOT / "kernel-open/nvidia-modeset"
VM_TEST_INCLUDE_DIR = REPO_ROOT / "tests/vm"
if str(VM_TEST_INCLUDE_DIR) not in sys.path:
    sys.path.insert(0, str(VM_TEST_INCLUDE_DIR))
from cc_helper import (  # noqa: F401
    KMS_FAIL_NOOP_STUB,
    KMS_DP_SLEEP_RESTORE_STUBS,
    KMS_HDMI_COMMIT_NOOP_STUBS,
    KMS_HW_DETACH_HEAD_CORE_STUB,
    KMS_HW_QUIESCE_HEADS_FOR_ENABLE_STUB,
    cc_cmd,
    extract_block,
    run_probe,
)


def extract_function(source: str, signature_prefix: str) -> str:
    """Extract a complete C function definition starting with signature_prefix."""
    pattern = re.compile(
        rf"(?m)^{re.escape(signature_prefix)}[^;]*?\n\{{[\s\S]*?\n\}}$"
    )
    match = pattern.search(source)
    if match is None:
        raise AssertionError(f"function not found: {signature_prefix}")
    return match.group(0)


def compile_and_run_c(
    case: unittest.TestCase,
    name: str,
    source: str,
    extra_cflags: Sequence[str] = (),
) -> None:
    """Compile a host-C test harness with strict warnings and run it."""
    with tempfile.TemporaryDirectory() as tmpdir:
        src_path = Path(tmpdir) / f"{name}.c"
        bin_path = Path(tmpdir) / name
        src_path.write_text(source, encoding="utf-8")
        compile_res = subprocess.run(
            [
                *cc_cmd(),
                "-std=gnu11",
                "-Wall",
                "-Wextra",
                "-Werror",
                f"-I{MODESET_INCLUDE_DIR}",
                f"-I{VM_TEST_INCLUDE_DIR}",
                *extra_cflags,
                str(src_path),
                "-o",
                str(bin_path),
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        case.assertEqual(
            compile_res.returncode,
            0,
            f"compile failed:\nSTDOUT:\n{compile_res.stdout}\nSTDERR:\n{compile_res.stderr}",
        )
        run_res = subprocess.run([str(bin_path)], check=False, capture_output=True, text=True)
        case.assertEqual(
            run_res.returncode,
            0,
            f"test binary failed:\nSTDOUT:\n{run_res.stdout}\nSTDERR:\n{run_res.stderr}",
        )
