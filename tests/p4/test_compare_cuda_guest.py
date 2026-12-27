#!/usr/bin/env python3
"""Check deterministic matching, capacity reporting, and rejection of bad evidence."""

import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from compare_cuda_guest import CUDA_CHECKS, LLM_DIGESTS, SEEDS, main


def serial(arm, memory):
    lines = [f"P4_INPUTS_SHA256={'0' * 64}", f"P4_MODE={arm} KERNEL=5.15.0-204-generic BDF=0000:01:00.0",
             "P4_WORKLOAD_SET=cuda"]

    def step(name, *output):
        lines.extend((f"P4_STEP_BEGIN {name}", *output, f"P4_STEP_END {name} rc=0"))

    step("nvidia-smi", f"Tesla P4, 580.178.04, {memory} MiB")
    for seed in SEEDS:
        step(f"native-hello-{seed}", json.dumps({"passed": True, "seed": seed, "verified_words": 64,
                                                 "context_destroyed": True, "driver_api_version": 13000}))
    timing = "1.000" if arm == "stock" else "2.000"
    step("cuda-smoke", "SMOKE: devices=1",
         'SMOKE: gpu="Tesla P4" cc=6.1 smem_per_block=49152 memclock=3003 MHz buswidth=256',
         f"SMOKE: totalGlobalMem={memory} MiB", "SMOKE: driver_api=13000 runtime=11080",
         f"SMOKE: vadd n=1048576 mismatches=0 time={timing} ms (1 GB/s)",
         f"SMOKE: sgemm 256x256 time={timing} ms 1 GFLOPS expect=256 got=256", "SMOKE: PASS")
    step("cuda-parity", json.dumps({"passed": True, "total_mem": memory << 20,
                                   "ipc_unsupported": False, "kernel_digests": ["0x12345678"] * 4,
                                   **dict.fromkeys(CUDA_CHECKS, True)}))
    step("cuda-llm", json.dumps({"passed": True, "device_count": 1, "tp_gpus": 1,
                                "workload": "nvcc_llama_4layer_llm_engine_parity",
                                "mp_all_gpus_synced": True, "generated_tokens": [0, 2047] + [1974] * 30,
                                **dict.fromkeys(LLM_DIGESTS, "0x123456789abcdef0")}))
    return "\r\n".join((*lines, "P4_CUDA_PASS", "P4_TEARDOWN_EXIT=0", "P4_GUEST_EXIT=0", ""))


class ComparisonTest(unittest.TestCase):
    def compare_bytes(self, rust_bytes):
        with tempfile.TemporaryDirectory() as temporary:
            stock_path, rust_path = (Path(temporary) / arm for arm in ("stock", "rust"))
            stock_path.write_text(serial("stock", 7599), encoding="utf-8")
            rust_path.write_bytes(rust_bytes)
            with patch("sys.argv", ["compare_cuda_guest.py", str(stock_path), str(rust_path)]), contextlib.redirect_stdout(io.StringIO()) as output:
                result = main()
        return result, json.loads(output.getvalue())

    def compare(self, rust):
        return self.compare_bytes(rust.encode("utf-8"))
    def assert_rejected(self, rust):
        raw = rust if isinstance(rust, bytes) else rust.encode("utf-8")
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as ctx:
            self.compare_bytes(raw)
        self.assertEqual(ctx.exception.code, 1)
    def test_capacity_delta_separate_from_workload_match(self):
        rust = serial("rust", 7168).replace("expect=256 got=256", "expect=256.0 got=256.00", 1)
        status, report = self.compare(rust)
        self.assertEqual((status, report["compute_match"], report["full_match"]), (0, True, False))
        self.assertEqual(report["memory"]["cuda_driver_bytes"]["rust_minus_stock"], -431 << 20)
        self.assertEqual(report["stock_results"]["smoke"]["sgemm"], [256, 256, "256"])
    def test_distinct_deterministic_result_fails(self):
        for key, before, after in (
            ("cuda_parity", '"0x12345678"', '"0x87654321"'),
            ("input_manifest_sha256", "0" * 64, "f" * 64),
            ("guest_bdf", "BDF=0000:01:00.0", "BDF=0000:02:00.0"),
            ("smoke", "expect=256 got=256", "expect=256.000000000000000000000000000001 got=256.000000000000000000000000000001"),
        ):
            with self.subTest(diff=key):
                status, report = self.compare(serial("rust", 7599).replace(before, after, 1))
                self.assertEqual((status, report["compute_match"], report["capacity_match"]), (1, False, True))
                self.assertEqual(set(report["differences"]), {key})
    def test_invalid_ipc_or_teardown_rejected(self):
        for before, after in (
            ("P4_TEARDOWN_EXIT=0", "P4_TEARDOWN_EXIT=1"),
            ('"ipc_event_ok": true', '"ipc_event_ok": false'),
            ('"ipc_event_ok": true', '"ipc_event_ok": false, "ipc_event_ok": true'),
            ("P4_WORKLOAD_SET=cuda\r\n", "P4_WORKLOAD_SET=cuda\r\nP4_WORKLOAD_SET=other\r\n"),
            ("P4_WORKLOAD_SET=cuda", "P4_WORKLOAD_SET=other"),
        ):
            with self.subTest(field=before, after=after):
                self.assert_rejected(serial("rust", 7599).replace(before, after, 1))
    def test_invalid_utf8_rejected(self):
        self.assert_rejected(b"guest-log: \xff\r\n" + serial("rust", 7599).encode("utf-8"))
    def test_boolean_llm_counts_rejected(self):
        for before, after in (('"device_count": 1', '"device_count": true'), ('"tp_gpus": 1', '"tp_gpus": true')):
            with self.subTest(field=before):
                self.assert_rejected(serial("rust", 7599).replace(before, after))
    def test_step_sequence_anomalies_rejected(self):
        text = serial("rust", 7599)
        extra_step = text.replace("P4_STEP_BEGIN cuda-llm\r\n",
                                  "P4_STEP_BEGIN unexpected\r\nP4_STEP_END unexpected rc=1\r\nP4_STEP_BEGIN cuda-llm\r\n", 1)
        missing_step = text[:text.index("P4_STEP_BEGIN cuda-llm\r\n")] + text[text.index("P4_CUDA_PASS\r\n"):]
        parity_start, llm_start, pass_start = (text.index(m) for m in ("P4_STEP_BEGIN cuda-parity\r\n", "P4_STEP_BEGIN cuda-llm\r\n", "P4_CUDA_PASS\r\n"))
        reordered = text[:parity_start] + text[llm_start:pass_start] + text[parity_start:llm_start] + text[pass_start:]
        for label, bad in (("extra_failed_step", extra_step), ("missing_step", missing_step), ("reordered_steps", reordered)):
            with self.subTest(case=label):
                self.assert_rejected(bad)
    def test_out_of_order_terminal_markers_rejected(self):
        text = serial("rust", 7599)
        early = text.replace("P4_CUDA_PASS\r\n", "", 1).replace("P4_WORKLOAD_SET=cuda\r\n", "P4_WORKLOAD_SET=cuda\r\nP4_CUDA_PASS\r\n", 1)
        early_teardown = text.replace("P4_TEARDOWN_EXIT=0\r\n", "", 1).replace("P4_CUDA_PASS\r\n", "P4_TEARDOWN_EXIT=0\r\nP4_CUDA_PASS\r\n", 1)
        for label, bad in (("pass_before_steps", early), ("teardown_before_pass", early_teardown)):
            with self.subTest(case=label):
                self.assert_rejected(bad)

    def test_malformed_generated_tokens_rejected(self):
        good = json.dumps([0, 2047] + [1974] * 30)
        for bad in ("[1974]", json.dumps([True] * 32), json.dumps([-1] * 32), json.dumps([2048] * 32), '"bad"'):
            with self.subTest(tokens=bad):
                self.assert_rejected(serial("rust", 7599).replace(good, bad))

    def test_strict_json_sgemm_and_nvml_parsing(self):
        text = serial("rust", 7599)
        for label, before, after in (
            ("leading_ws_extra_json", "P4_STEP_END cuda-parity rc=0", ' {"passed": false}\r\nP4_STEP_END cuda-parity rc=0'),
            ("sgemm_dots", "expect=256 got=256", "expect=. got=."),
            ("sgemm_multi_dot", "expect=256 got=256", "expect=1.2.3 got=1.2.3"),
            ("sgemm_valid_plus_bad", "expect=256 got=256", "expect=256 got=256\r\nSMOKE: sgemm 256x256 time=1.0 ms 1 GFLOPS expect=. got=."),
            ("memclock_valid_plus_bad", "memclock=3003 MHz buswidth=256", 'memclock=3003 MHz buswidth=256\r\nSMOKE: gpu="Tesla P4" cc=6.1 smem_per_block=49152 memclock=. MHz buswidth=256'),
            ("non_json_constant", '"driver_api_version": 13000', '"driver_api_version": Infinity'),
            ("malformed_bdf", "BDF=0000:01:00.0", "BDF=."),
            ("invalid_pci_dev", "BDF=0000:01:00.0", "BDF=0000:01:20.0"),
            ("extra_nvml_device", "Tesla P4, 580.178.04, 7599 MiB", "Tesla P4, 580.178.04, 7599 MiB\r\nTesla V100, 580.178.04, 16384 MiB"),
            ("contradictory_smoke_fail", "SMOKE: PASS", "SMOKE: FAIL bad\r\nSMOKE: PASS"),
            ("zero_vadd", "vadd n=1048576", "vadd n=0"),
            ("zero_sgemm", "sgemm 256x256", "sgemm 0x256"),
            ("vadd_trailing_mismatch", "(1 GB/s)", "(1 GB/s) mismatches=9"),
            ("sgemm_injected_mismatch", "1 GFLOPS expect=256 got=256", "1 GFLOPS expect=0 got=1 expect=256 got=256"),
        ):
            with self.subTest(case=label):
                self.assert_rejected(text.replace(before, after, 1))


if __name__ == "__main__":
    unittest.main()
