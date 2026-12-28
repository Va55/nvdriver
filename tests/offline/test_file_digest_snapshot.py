import hashlib
import os
import sys
import tempfile
import unittest
import subprocess
import weakref
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import _file_digest as fd  # noqa: E402


class FileDigestSnapshotTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def candidate(self, name, data):
        path = self.root / name
        path.write_bytes(data)
        return path

    def wrap_stream(self, mutate):
        real_fdopen = fd.os.fdopen
        seek_count = [0]
        self.seek_count = seek_count

        class Stream:
            def __init__(self, raw):
                self.raw = raw

            def __enter__(self):
                self.raw.__enter__()
                return self

            def __exit__(self, *args):
                return self.raw.__exit__(*args)

            def read(self, size=-1):
                return mutate(self.raw, size)

            def seek(self, *args):
                seek_count[0] += 1
                return self.raw.seek(*args)

        return mock.patch.object(fd.os, "fdopen", lambda number, mode: Stream(real_fdopen(number, mode)))

    def test_growth_after_pass_one_rejects_and_falls_through(self):
        initial = b"pinned data"
        grow = self.candidate("grow.o", initial)
        good = self.candidate("good.o", initial)
        changed = False

        def mutate(raw, size):
            nonlocal changed
            block = raw.read(size)
            if not changed and raw.tell() == len(initial):
                with grow.open("ab") as writer:
                    writer.write(b"extra")
                changed = True
            return block

        with self.wrap_stream(mutate):
            path, snapshot, _ = fd.pinned_object_snapshot([grow, good], hashlib.sha256(initial).hexdigest(), {})
        self.assertEqual(path, good)
        self.assertEqual(snapshot, initial)
        self.assertEqual(self.seek_count[0], 1, "growing first candidate entered retain pass")

    def test_growth_during_pass_two_is_rejected(self):
        data = b"pinned data"
        path = self.candidate("grow-second.o", data)
        stage = 0
        appended = False

        def mutate(raw, size):
            nonlocal stage, appended
            if stage == 1 and raw.tell() == len(data) and not appended:
                with path.open("ab") as writer:
                    writer.write(b"extra")
                appended = True
            return raw.read(size)

        class StagedStream:
            pass

        real_fdopen = fd.os.fdopen
        class Wrapper:
            def __init__(self, raw): self.raw = raw
            def __enter__(self): self.raw.__enter__(); return self
            def __exit__(self, *args): return self.raw.__exit__(*args)
            def seek(self, *args):
                nonlocal stage
                stage = 1
                return self.raw.seek(*args)
            def read(self, size=-1): return mutate(self.raw, size)
        with mock.patch.object(fd.os, "fdopen", lambda number, mode: Wrapper(real_fdopen(number, mode))):
            with self.assertRaisesRegex(FileNotFoundError, "grew during snapshot pass"):
                fd.pinned_object_snapshot([path], hashlib.sha256(data).hexdigest(), {})

    def test_truncation_after_pass_one_is_rejected(self):
        data = b"pinned data"
        path = self.candidate("short.o", data)
        real_fdopen = fd.os.fdopen
        class Wrapper:
            def __init__(self, raw): self.raw = raw
            def __enter__(self): self.raw.__enter__(); return self
            def __exit__(self, *args): return self.raw.__exit__(*args)
            def seek(self, *args):
                result = self.raw.seek(*args)
                path.write_bytes(b"x")
                return result
            def read(self, size=-1): return self.raw.read(size)
        with mock.patch.object(fd.os, "fdopen", lambda number, mode: Wrapper(real_fdopen(number, mode))):
            with self.assertRaisesRegex(FileNotFoundError, "truncated during snapshot pass"):
                fd.pinned_object_snapshot([path], hashlib.sha256(data).hexdigest(), {})

    def test_data_beyond_expected_digest_length_is_rejected(self):
        data = b"the originally sized object"
        path = self.candidate("long.o", data)
        real_fdopen = fd.os.fdopen
        appended = False
        class Wrapper:
            def __init__(self, raw): self.raw = raw
            def __enter__(self): self.raw.__enter__(); return self
            def __exit__(self, *args): return self.raw.__exit__(*args)
            def read(self, size=-1):
                nonlocal appended
                block = self.raw.read(size)
                if not appended and self.raw.tell() == len(data):
                    with path.open("ab") as writer:
                        writer.write(b"beyond st_size")
                    appended = True
                return block
            def seek(self, *args): return self.raw.seek(*args)
        with mock.patch.object(fd.os, "fdopen", lambda number, mode: Wrapper(real_fdopen(number, mode))):
            with self.assertRaisesRegex(FileNotFoundError, "grew during digest pass"):
                fd.pinned_object_snapshot([path], hashlib.sha256(data).hexdigest(), {})

    def test_private_anonymous_snapshot_is_hashable_and_writable_to_private_copy(self):
        data = b"snapshot for path-only consumer"
        path = self.candidate("bytes-like.o", data)
        real_mmap = fd.mmap.mmap
        def checked_private_map(*args, **kwargs):
            self.assertEqual(kwargs.get("flags"), fd.mmap.MAP_PRIVATE | fd.mmap.MAP_ANONYMOUS)
            return real_mmap(*args, **kwargs)
        with mock.patch.object(fd.mmap, "mmap", side_effect=checked_private_map):
            selected, snapshot, digest = fd.pinned_object_snapshot(
                [path], hashlib.sha256(data).hexdigest(), {})
        self.assertIsInstance(snapshot, memoryview)
        self.assertEqual(hashlib.sha256(snapshot).hexdigest(), digest)
        private = fd.private_object_copy(snapshot)
        try:
            self.assertEqual(private.read_bytes(), data)
        finally:
            private.unlink()

    def test_final_hash_catches_snapshot_buffer_tampering(self):
        data = b"pinned data"
        path = self.candidate("tamper.o", data)
        real_hash = fd.hashlib.sha256
        calls = 0
        buffer = None
        def hash_factory(*args, **kwargs):
            nonlocal calls
            calls += 1
            if calls == 3 and buffer is not None:
                buffer[0] ^= 1
            return real_hash(*args, **kwargs)
        def allocate(*_args):
            nonlocal buffer
            buffer = bytearray(len(data))
            return buffer
        expected = real_hash(data).hexdigest()
        with mock.patch.object(fd, "_private_snapshot_mapping", side_effect=lambda _size: allocate()), \
             mock.patch.object(fd.hashlib, "sha256", side_effect=hash_factory):
            with self.assertRaisesRegex(FileNotFoundError, "changed while reading verified snapshot"):
                fd.pinned_object_snapshot([path], expected, {})

    def test_explicit_error_releases_mapping_despite_exception_traceback(self):
        data = b"verified then tampered"
        path = self.candidate("explicit-tamper.o", data)
        real_mapper = fd._private_snapshot_mapping
        mappings = []
        def track_mapping(size):
            mapping = real_mapper(size)
            mappings.append(weakref.ref(mapping))
            return mapping
        real_hash = fd.hashlib.sha256
        calls = 0
        class WrongDigest:
            def hexdigest(self): return "0" * 64
        def hash_factory(*args, **kwargs):
            nonlocal calls
            calls += 1
            if calls == 3: return WrongDigest()
            return real_hash(*args, **kwargs)
        expected = real_hash(data).hexdigest()
        with mock.patch.object(fd, "_private_snapshot_mapping", side_effect=track_mapping), \
             mock.patch.object(fd.hashlib, "sha256", side_effect=hash_factory):
            with self.assertRaisesRegex(ValueError, "explicit NV_KERNEL_O_BINARY"):
                fd.pinned_object_snapshot([], expected,
                                          {"NV_KERNEL_O_BINARY": str(path)})
        self.assertEqual(len(mappings), 1)
        self.assertIsNone(mappings[0](), "exception traceback retained the failed mapping")

    def test_close_failure_releases_verified_snapshot(self):
        data = b"verified before close failure"
        path = self.candidate("close-fails.o", data)
        real_fdopen = fd.os.fdopen
        class ClosingStream:
            def __init__(self, raw): self.raw = raw
            def __enter__(self): self.raw.__enter__(); return self
            def __exit__(self, *args):
                self.raw.__exit__(*args)
                raise OSError("injected close failure")
            def read(self, size=-1): return self.raw.read(size)
            def seek(self, *args): return self.raw.seek(*args)
        mappings = []
        real_mapper = fd._private_snapshot_mapping
        def track_mapping(size):
            mapping = real_mapper(size)
            mappings.append(weakref.ref(mapping))
            return mapping
        caught = None
        with mock.patch.object(fd.os, "fdopen",
                               lambda number, mode: ClosingStream(real_fdopen(number, mode))), \
             mock.patch.object(fd, "_private_snapshot_mapping", side_effect=track_mapping):
            try:
                fd.pinned_object_snapshot([], hashlib.sha256(data).hexdigest(),
                                          {"NV_KERNEL_O_BINARY": str(path)})
            except ValueError as error:
                caught = error
        self.assertIsNotNone(caught)
        self.assertIn("explicit NV_KERNEL_O_BINARY object is unreadable", str(caught))
        self.assertEqual(len(mappings), 1)
        self.assertIsNone(mappings[0](), "close failure retained the verified snapshot")

    def test_override_expansion_only_touches_selected_value(self):
        data = b"override"
        path = self.candidate("valid.o", data)
        selected = {"NV_KERNEL_O_BINARY": str(path), "NV_RS_RM_OBJECT": "~nosuchuser/x"}
        result = fd.pinned_object_snapshot([], hashlib.sha256(data).hexdigest(), selected)
        self.assertEqual(result[0], path)
        with self.assertRaisesRegex(ValueError, "NV_KERNEL_O_BINARY"):
            fd.pinned_object_snapshot([], hashlib.sha256(data).hexdigest(),
                                      {"NV_KERNEL_O_BINARY": "~nosuchuser/x"})

    def test_path_and_snapshot_share_candidate_open_digest_helper(self):
        data = b"shared resolver candidate"
        path = self.candidate("shared.o", data)
        with mock.patch.object(fd, "_verified_candidate", wraps=fd._verified_candidate) as checked:
            self.assertEqual(fd.pinned_object_path([path], hashlib.sha256(data).hexdigest(), {}), path)
            selected, snapshot, _digest = fd.pinned_object_snapshot(
                [path], hashlib.sha256(data).hexdigest(), {})
        self.assertEqual(selected, path)
        self.assertEqual(snapshot, data)
        self.assertEqual(checked.call_count, 2)

    def test_named_bad_selected_override_through_consumers(self):
        script = "\n".join((
            "from _gpu_bar1_engine_oracle_check import require",
            "import rmapi_binary_emulator as r",
            "require(not r.ORIGINAL.is_file(), 'bad selected override resolved a file')",
            "try: r._resolve_original()",
            "except RuntimeError as error: require('NV_KERNEL_O_BINARY' in str(error), str(error))",
            "else: raise AssertionError('bad selected override succeeded')",
            "import first_open_coverage as f",
            "try: f.stock_object_snapshot()",
            "except SystemExit as error: require('NV_KERNEL_O_BINARY' in str(error), str(error))",
            "else: raise AssertionError('bad selected override succeeded')",
        ))
        environment = dict(os.environ, PYTHONPATH=str(ROOT / "tools"),
                           NV_KERNEL_O_BINARY="~nosuchuser/x", NV_RS_RM_OBJECT="")
        result = subprocess.run([sys.executable, "-c", script], env=environment,
                                capture_output=True, text=True, check=False, timeout=10)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_original_lookup_caches_missing_path_sentinel(self):
        candidate = self.candidate("wrong-version.o", b"not pinned")
        script = "\n".join((
            "from pathlib import Path",
            "from _gpu_bar1_engine_oracle_check import require",
            "import rmapi_binary_emulator as r",
            f"r.stock_object_candidates = lambda: [Path({str(candidate)!r})]",
            "p = r.ORIGINAL",
            "require(isinstance(p, Path), 'ORIGINAL is not a Path')",
            "require(p == Path('/nonexistent/nv-kernel.o_binary'), f'unexpected sentinel {p}')",
            "require(not p.is_file(), 'sentinel unexpectedly exists')",
            "require(r.ORIGINAL is p, 'ORIGINAL lookup is not cached')",
            "try: r.__missing_name__",
            "except AttributeError: pass",
            "else: raise AssertionError('unknown module name did not raise AttributeError')",
        ))
        environment = dict(os.environ, PYTHONPATH=str(ROOT / "tools"),
                           NV_KERNEL_O_BINARY="", NV_RS_RM_OBJECT="")
        result = subprocess.run([sys.executable, "-c", script], env=environment,
                                capture_output=True, text=True, check=False, timeout=10)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_child_scripts_do_not_rely_on_optimization_elidable_asserts(self):
        source = Path(__file__).read_text()
        offenders = [f"line {number}: {line.strip()}"
                     for number, line in enumerate(source.splitlines(), 1)
                     if line.lstrip().startswith("assert ")
                     or (line.lstrip().startswith('"') and "assert " in line)]
        self.assertEqual(offenders, [],
                         "child scripts must use require() so -O cannot drop their checks")

    def test_bad_automatic_path_environment_is_skipped(self):
        candidates = fd.stock_object_candidates({
            "NV_RS_KERNEL_SRC": "~nosuchuser/src",
            "NV_RS_ANALYSIS_ROOT": "~nosuchuser/analysis",
        })
        self.assertTrue(candidates)
        self.assertTrue(all("nosuchuser" not in str(path) for path in candidates))

    def test_missing_home_does_not_break_stock_candidate_list(self):
        with mock.patch.object(Path, "home", side_effect=RuntimeError("no home")):
            candidates = fd.stock_object_candidates({})
        self.assertEqual(candidates, [
            Path("/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary"),
            Path("/usr/src/nvidia-srv-580.178.04/nvidia/nv-kernel.o_binary"),
        ])

    def test_explicit_override_skips_bad_automatic_environment(self):
        import rmapi_binary_emulator
        valid = self.candidate("explicit.o", b"explicit test bytes")
        state = (rmapi_binary_emulator.ORIGINAL, rmapi_binary_emulator.ORIGINAL_BYTES,
                 rmapi_binary_emulator.ORIGINAL_SHA256)
        try:
            with mock.patch.dict(os.environ, {"NV_KERNEL_O_BINARY": str(valid),
                                              "NV_RS_KERNEL_SRC": "~nosuchuser/src"}, clear=True), \
                 mock.patch.object(rmapi_binary_emulator, "pinned_object_snapshot",
                            return_value=(valid, memoryview(b"verified"), "digest")), \
                 mock.patch.object(rmapi_binary_emulator, "stock_object_candidates",
                            side_effect=AssertionError("automatic candidates built")):
                self.assertEqual(rmapi_binary_emulator._resolve_original(), valid)
        finally:
            (rmapi_binary_emulator.ORIGINAL, rmapi_binary_emulator.ORIGINAL_BYTES,
             rmapi_binary_emulator.ORIGINAL_SHA256) = state

    def test_explicit_snapshot_growth_error_has_one_named_prefix(self):
        data = b"pinned data"
        path = self.candidate("explicit-grow.o", data)
        real_fdopen = fd.os.fdopen
        class Wrapper:
            def __init__(self, raw): self.raw = raw
            def __enter__(self): self.raw.__enter__(); return self
            def __exit__(self, *args): return self.raw.__exit__(*args)
            def read(self, size=-1):
                block = self.raw.read(size)
                if self.raw.tell() == len(data):
                    with path.open("ab") as writer: writer.write(b"extra")
                return block
            def seek(self, *args): return self.raw.seek(*args)
        env = {"NV_KERNEL_O_BINARY": str(path)}
        with mock.patch.object(fd.os, "fdopen", lambda number, mode: Wrapper(real_fdopen(number, mode))):
            with self.assertRaisesRegex(ValueError, r"explicit NV_KERNEL_O_BINARY object .*grew during digest pass") as caught:
                fd.pinned_object_snapshot([], hashlib.sha256(data).hexdigest(), env)
        self.assertEqual(str(caught.exception).count("explicit NV_KERNEL_O_BINARY"), 1)

        truncated = self.candidate("explicit-short.o", data)
        class TruncatingWrapper:
            def __init__(self, raw): self.raw = raw
            def __enter__(self): self.raw.__enter__(); return self
            def __exit__(self, *args): return self.raw.__exit__(*args)
            def read(self, size=-1): return self.raw.read(size)
            def seek(self, *args):
                result = self.raw.seek(*args)
                truncated.write_bytes(b"x")
                return result
        with mock.patch.object(fd.os, "fdopen",
                               lambda number, mode: TruncatingWrapper(real_fdopen(number, mode))):
            with self.assertRaisesRegex(ValueError,
                                        r"explicit NV_KERNEL_O_BINARY object .*truncated during snapshot pass") as caught:
                fd.pinned_object_snapshot([], hashlib.sha256(data).hexdigest(),
                                          {"NV_KERNEL_O_BINARY": str(truncated)})
        self.assertEqual(str(caught.exception).count("explicit NV_KERNEL_O_BINARY"), 1)

    def test_changed_same_size_candidate_falls_through(self):
        data = b"pinned data"
        changed = self.candidate("changed.o", data)
        valid = self.candidate("valid-after-change.o", data)
        real_fdopen = fd.os.fdopen
        class Wrapper:
            def __init__(self, raw): self.raw = raw
            def __enter__(self): self.raw.__enter__(); return self
            def __exit__(self, *args): return self.raw.__exit__(*args)
            def read(self, size=-1): return self.raw.read(size)
            def seek(self, *args):
                result = self.raw.seek(*args)
                changed.write_bytes(b"changed dat")
                return result
        with mock.patch.object(fd.os, "fdopen", lambda number, mode: Wrapper(real_fdopen(number, mode))):
            selected, snapshot, _digest = fd.pinned_object_snapshot(
                [changed, valid], hashlib.sha256(data).hexdigest(), {})
        self.assertEqual(selected, valid)
        self.assertEqual(snapshot, data)

    def test_failed_candidate_mapping_is_released_before_fallback(self):
        size = 32 * 1024 * 1024
        bad = self.root / "large-changed.o"
        good = self.root / "large-valid.o"
        block = b"a" * (1 << 20)
        for path in (bad, good):
            with path.open("wb") as output:
                for _ in range(size // len(block)):
                    output.write(block)
        script = r'''import hashlib,os,sys
from pathlib import Path
import weakref
sys.path.insert(0,sys.argv[1])
import _file_digest as d
bad,good=Path(sys.argv[2]),Path(sys.argv[3]); expected=sys.argv[4]
real=d.os.fdopen; changed=False
real_map=d._private_snapshot_mapping; mappings=[]
def hwm(): return next(int(x.split()[1]) for x in open('/proc/self/status') if x.startswith('VmHWM:'))
before=hwm()
def checked_map(size):
 if mappings and mappings[-1]() is not None: raise RuntimeError('rejected candidate mapping still live')
 mapping=real_map(size); mappings.append(weakref.ref(mapping)); return mapping
d._private_snapshot_mapping=checked_map
class Wrapper:
 def __init__(self,raw): self.raw=raw
 def __enter__(self): self.raw.__enter__(); return self
 def __exit__(self,*args): return self.raw.__exit__(*args)
 def read(self,size=-1): return self.raw.read(size)
 def seek(self,*args):
  global changed
  result=self.raw.seek(*args)
  if not changed:
   block=b'b'*(1<<20)
   count=bad.stat().st_size//len(block)
   with bad.open('wb') as output:
    for _ in range(count): output.write(block)
   changed=True
  return result
d.os.fdopen=lambda number,mode: Wrapper(real(number,mode))
selected,view,_=d.pinned_object_snapshot([bad,good],expected,{})
print(int(selected==good),len(view),(hwm()-before)*1024/bad.stat().st_size)
'''
        expected = hashlib.sha256(block * (size // len(block))).hexdigest()
        result = subprocess.run([sys.executable, "-c", script, str(ROOT / "tools"),
                                 str(bad), str(good), expected], capture_output=True,
                                text=True, check=False, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        selected_ok, actual_size, multiple = result.stdout.split()
        self.assertEqual(selected_ok, "1")
        self.assertEqual(int(actual_size), size)
        self.assertLess(float(multiple), 1.5,
                        "rejected mapping remained live during fallback")

    def test_imports_do_not_open_automatic_stock_object_without_unicorn(self):
        candidate = self.candidate("stock.o", b"valid automatic object")
        script = r'''import builtins, os, sys
from pathlib import Path
valid=Path(sys.argv[1]).resolve(); opened=[]
real_open=builtins.open; real_os_open=os.open
def guard(path):
 try: match=Path(path).resolve()==valid
 except (TypeError,OSError): match=False
 if match: opened.append(str(path)); raise AssertionError("stock bytes opened during import")
def safe_open(path,*a,**k): guard(path); return real_open(path,*a,**k)
def safe_os_open(path,*a,**k): guard(path); return real_os_open(path,*a,**k)
builtins.open=safe_open; os.open=safe_os_open
class BlockUnicorn:
 def find_spec(self,name,*args):
  if name=="unicorn" or name.startswith("unicorn."): raise ImportError("unicorn unavailable")
sys.meta_path.insert(0,BlockUnicorn())
import _file_digest as digest
digest.stock_object_candidates=lambda:[valid]
if sys.argv[2]=="rbe": import rmapi_binary_emulator
elif sys.argv[2]=="modeset": import oracle_display_modeset
elif sys.argv[2]=="advanced": import oracle_display_advanced_e2e
else: import check_rmapi_binary
if opened: raise AssertionError(opened)
'''
        for module in ("rbe", "check", "modeset", "advanced"):
            env = dict(os.environ, PYTHONPATH=str(ROOT / "tools"),
                       NV_KERNEL_O_BINARY="", NV_RS_RM_OBJECT="")
            result = subprocess.run([sys.executable, "-c", script, str(candidate), module],
                                    env=env, capture_output=True, text=True, check=False, timeout=10)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
