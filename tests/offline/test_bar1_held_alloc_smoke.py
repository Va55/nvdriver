"""Check the held-allocation BAR1 smoke verdict with CPU-only CUDA replies."""

import contextlib
import io
from pathlib import Path
import sys
import time
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "vm"))

import bar1_held_alloc_smoke as held  # noqa: E402


def answers_ok(worker_id, replies):
    replies.put((worker_id, "OK"))


def never_answers(worker_id, replies):
    time.sleep(120)


def exits_without_answer(worker_id, replies):
    sys.exit(3)


class MockedContextTests(unittest.TestCase):
    def test_exit_zero_without_reply_is_an_error(self):
        spawn = Mock()
        proc = spawn.Process.return_value
        proc.is_alive.return_value = False
        proc.exitcode = 0
        spawn.Queue.return_value.get.side_effect = held.queue.Empty
        with patch.object(held.mp, "get_context", return_value=spawn):
            self.assertEqual(held.run_contexts(1), [
                (1, "ERR:exited with code 0 and no reply"),
            ])


class RunContextsTests(unittest.TestCase):
    """Real spawned processes with stand-in workers: no CUDA involved."""

    def test_each_context_reply_is_collected_in_order(self):
        with patch.object(held.smoke, "_worker", answers_ok):
            self.assertEqual(held.run_contexts(2, timeout=30), [(1, "OK"), (2, "OK")])

    def test_a_stalled_context_is_stopped_and_reported(self):
        started = time.monotonic()
        with patch.object(held.smoke, "_worker", never_answers):
            replies = held.run_contexts(1, timeout=1)
        self.assertEqual(len(replies), 1)
        self.assertEqual(replies[0][0], 1)
        self.assertTrue(replies[0][1].startswith("ERR:no reply within 1 s"), replies)
        self.assertLess(time.monotonic() - started, 15)  # terminated, not waited out

    def test_a_context_that_dies_silently_is_reported(self):
        with patch.object(held.smoke, "_worker", exits_without_answer):
            replies = held.run_contexts(1, timeout=30)
        self.assertEqual(replies, [(1, "ERR:exited with code 3 and no reply")])


class FakeCuda:
    """Every CUDA call succeeds, except that device memory runs out after `capacity_mib`."""

    def __init__(self, capacity_mib=1 << 20):
        self.capacity = capacity_mib * held.MIB
        self.allocated = 0
        self.frees = 0

    def __getattr__(self, name):
        if name.startswith("cu"):
            return lambda *args: 0
        raise AttributeError(name)

    def cuMemAlloc_v2(self, address, size):
        if self.allocated + size > self.capacity:
            return 2  # CUDA_ERROR_OUT_OF_MEMORY
        self.allocated += size
        return 0

    def cuMemFree_v2(self, handle):
        self.frees += 1
        return 0


class HeldAllocSmokeTests(unittest.TestCase):
    def run_main(self, argv, cuda, replies):
        calls = []

        def run_contexts(count):
            calls.append(count)
            return replies

        output = io.StringIO()
        with patch.object(held.smoke, "load_cuda", return_value=cuda), \
                patch.object(held, "run_contexts", run_contexts), contextlib.redirect_stdout(output):
            status = held.main(argv)
        return status, output.getvalue(), calls

    def test_all_contexts_ok_while_holding_passes(self):
        cuda = FakeCuda()
        status, out, calls = self.run_main(["--hold-mib", "1024", "--contexts", "2"], cuda, [(1, "OK"), (2, "OK")])
        self.assertEqual(status, 0)
        self.assertEqual(calls, [2])
        self.assertIn("holding 1024 of 1024 MiB", out)
        self.assertTrue(out.rstrip().endswith("BAR1_HELD_ALLOC_PASS"))
        self.assertEqual((cuda.allocated, cuda.frees), (1024 * held.MIB, 4))  # four 256 MiB chunks, all freed

    def test_a_context_that_fails_while_holding_fails_the_run(self):
        replies = [(1, "OK"), (2, "ERR:cuCtxCreate_v2 failed with CUresult=1"), (3, "OK")]
        status, out, _ = self.run_main([], FakeCuda(), replies)
        self.assertEqual(status, 1)
        self.assertIn("context 2: ERR:cuCtxCreate_v2 failed with CUresult=1", out)
        self.assertTrue(out.rstrip().endswith("BAR1_HELD_ALLOC_FAIL"))

    def test_a_short_hold_fails_even_when_every_context_is_ok(self):
        # Only 512 of 3072 MiB could be held: low memory is not occupied, so OK contexts prove nothing.
        cuda = FakeCuda(capacity_mib=600)
        status, out, calls = self.run_main([], cuda, [(1, "OK"), (2, "OK"), (3, "OK")])
        self.assertEqual(status, 1)
        self.assertEqual(calls, [3])
        self.assertIn("holding 512 of 3072 MiB", out)
        self.assertEqual(cuda.frees, 2)

    def test_nothing_held_starts_no_context(self):
        status, out, calls = self.run_main([], FakeCuda(capacity_mib=100), [(1, "OK")])
        self.assertEqual((status, calls), (1, []))
        self.assertIn("holding 0 of 3072 MiB", out)

    def test_a_missing_reply_fails_the_run(self):
        status, _, _ = self.run_main(["--contexts", "3"], FakeCuda(), [(1, "OK"), (2, "OK")])
        self.assertEqual(status, 1)

    def test_a_hold_that_is_a_multiple_of_a_custom_chunk_passes(self):
        cuda = FakeCuda()
        status, out, _ = self.run_main(["--hold-mib", "1000", "--chunk-mib", "125", "--contexts", "1"], cuda, [(1, "OK")])
        self.assertEqual(status, 0)
        self.assertIn("holding 1000 of 1000 MiB", out)
        self.assertEqual(cuda.frees, 8)

    def test_a_failed_setup_step_prints_the_fail_verdict(self):
        cuda = FakeCuda()
        cuda.cuCtxCreate_v2 = lambda *args: 1
        status, out, calls = self.run_main([], cuda, [(1, "OK")])
        self.assertEqual((status, calls), (1, []))
        self.assertIn("error: cuCtxCreate_v2 failed with CUresult=1", out)
        self.assertTrue(out.rstrip().endswith("BAR1_HELD_ALLOC_FAIL"))

    def test_memory_is_released_when_starting_contexts_raises(self):
        for error in (RuntimeError("spawn failed"), OSError("cannot fork")):  # smoke.ck, or the OS refusing
            cuda = FakeCuda(capacity_mib=600)
            output = io.StringIO()

            def boom(count, error=error):
                raise error

            with self.subTest(error=error), patch.object(held.smoke, "load_cuda", return_value=cuda), \
                    patch.object(cuda, "cuCtxDestroy_v2", return_value=0) as destroy, \
                    patch.object(held, "run_contexts", boom), contextlib.redirect_stdout(output):
                status = held.main(["--hold-mib", "768"])
                self.assertEqual((status, cuda.frees), (1, 2))
                destroy.assert_called_once()
                self.assertIn("holding 512 of 768 MiB", output.getvalue())
                self.assertIn(f"error: {error}", output.getvalue())
                self.assertTrue(output.getvalue().rstrip().endswith("BAR1_HELD_ALLOC_FAIL"))

    def test_a_missing_libcuda_prints_the_fail_verdict(self):
        output = io.StringIO()
        with patch.object(held.smoke, "load_cuda", side_effect=OSError("libcuda.so.1: cannot open")), \
                contextlib.redirect_stdout(output):
            status = held.main([])
        self.assertEqual(status, 1)
        self.assertTrue(output.getvalue().rstrip().endswith("BAR1_HELD_ALLOC_FAIL"))

    def test_a_refused_free_fails_the_run_after_trying_every_release(self):
        cuda = FakeCuda()
        frees = []
        cuda.cuMemFree_v2 = lambda handle: frees.append(handle) or (1 if len(frees) == 1 else 0)
        status, out, _ = self.run_main(["--hold-mib", "768", "--contexts", "1"], cuda, [(1, "OK")])
        self.assertEqual((status, len(frees)), (1, 3))
        self.assertIn("a free or the context destroy failed", out)

    def test_bad_arguments_are_refused(self):
        wraps = str((1 << 44) + 1)  # MiB; the byte count would wrap to 1 MiB in a 64-bit size_t
        for argv in (["--hold-mib", "100"], ["--contexts", "0"], ["--chunk-mib", "0"], ["--hold-mib", "1000"],
                     ["--hold-mib", wraps, "--chunk-mib", wraps]):
            with self.subTest(argv=argv), self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                self.run_main(argv, FakeCuda(), [])


if __name__ == "__main__":
    unittest.main()
