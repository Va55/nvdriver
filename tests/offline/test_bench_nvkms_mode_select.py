import importlib.util
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
spec=importlib.util.spec_from_file_location('bench',Path(__file__).resolve().parents[2]/'tools/bench_nvkms_mode_select.py')
mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
class ReviewRegressionTests(unittest.TestCase):
 def test_rustc_exit_status(self):
  mod._run_rustc([sys.executable, '-c', 'pass'])
  with self.assertRaises(subprocess.CalledProcessError) as raised:
   mod._run_rustc([sys.executable, '-c', 'raise SystemExit(7)'])
  self.assertEqual(raised.exception.returncode, 7)
 def test_rustc_timeout_kills_group_and_bounds_reap(self):
  cmd = ['rustc']
  timeout = subprocess.TimeoutExpired(cmd, mod.COMPILE_TIMEOUT)
  proc = Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
  proc.poll.return_value = None
  proc.communicate.side_effect = [timeout, subprocess.TimeoutExpired(cmd, 5), AssertionError('unbounded reap')]
  proc.wait.side_effect = subprocess.TimeoutExpired(cmd, 1)
  with (
   patch.object(subprocess, 'Popen', return_value=proc) as popen,
   patch.object(os, 'waitid', create=True),
   patch.object(os, 'killpg') as kill,
   self.assertRaises(subprocess.TimeoutExpired) as raised,
  ):
   mod._run_rustc(cmd)
  self.assertIs(raised.exception, timeout)
  self.assertTrue(popen.call_args.kwargs['start_new_session'])
  kill.assert_called_once_with(1234, signal.SIGKILL)
  proc.wait.assert_called_once_with(timeout=1)
 def test_oracle(self):
  row = b'0:NvkmsModeTiming { pixel_clock_khz: 17 }\n'
  good = row * (32768 + len(mod.TIMED_CASES))
  mod.validate_oracle({'baseline': good, 'candidate': good})
  for a,b in [(good,good+b'wrong'),(b'',b''),(row * 32768, row * 32768)]:
   with self.assertRaises(ValueError):mod.validate_oracle({'baseline':a,'candidate':b})
  for tail in (b'\n', row[:-3] + b'\n', row.rstrip(b'\n')):
   with self.subTest(tail=tail), self.assertRaises(ValueError):
    incomplete = good[:-len(row)] + tail
    mod.validate_oracle({'baseline': incomplete, 'candidate': incomplete})

 def test_current_fixture(self):
  source=(mod.ROOT/mod.SRC).read_bytes()
  fixture=mod.base_fixture('HEAD',source)
  self.assertEqual(bytes(fixture[:8]),bytes.fromhex('00 ff ff ff ff ff ff 00'))
  self.assertEqual(len(fixture),128)
  self.assertEqual(sum(fixture) % 256,0)

 def test_historical_embedded_fixture(self):
  data=[1,255]+[0]*126
  literal=', '.join(f'0x{x:02x}' for x in data)
  source=f'const VIRTUAL_EDID: [u8; 128] = [{literal}];'.encode()
  self.assertEqual(mod.base_fixture('unused',source),data)


class BenchmarkSourceTests(unittest.TestCase):
    def test_empty_edid_fallback_is_compared(self):
        selector = b"""
#[derive(Debug, Default)]
pub struct NvkmsModeTiming { pub pixel_clock_khz: u32 }
pub fn validate_mode_index_from_edid(edid: &[u8], index: u32, _: &mut NvkmsModeTiming) -> i32 {
    if edid.is_empty() && index == 4 { -7 } else { 0 }
}
"""
        with tempfile.TemporaryDirectory() as work:
            binary = mod.build_benchmark(Path(work) / 'candidate', selector, str([0] * 128))
            result = subprocess.check_output([str(binary), 'verify'], timeout=mod.BENCH_TIMEOUT)
        mod.validate_oracle({'baseline': result, 'candidate': result})
        self.assertEqual(result.count(b'-7:'), 1)
        with self.assertRaisesRegex(ValueError, 'differential oracle output mismatch'):
            mod.validate_oracle({'baseline': result.replace(b'-7:', b'0:'), 'candidate': result})

    def test_revision_and_working_tree_use_their_own_helpers(self):
        for standalone in (False, True):
            with self.subTest(standalone=standalone), tempfile.TemporaryDirectory() as work:
                self.check_sources(Path(work), standalone)

    def check_sources(self, root, standalone):
        # The two selectors differ only in the value read through le.rs.
        selector = b"""
#[derive(Debug, Default)]
pub struct NvkmsModeTiming { pub pixel_clock_khz: u32 }
pub fn validate_mode_index_from_edid(_: &[u8], _: u32, _: &mut NvkmsModeTiming) -> i32 {
    crate::le::VALUE
}
"""
        current = root / mod.SRC
        current.parent.mkdir(parents=True)
        helper = 'src/nvidia/src/le.rs'
        stored = {'pinned:' + mod.SRC: selector}
        if standalone:
            stored['pinned:' + mod.SRC] = selector.replace(b'crate::le::VALUE', b'11')
            selector = selector.replace(b'crate::le::VALUE', b'22')
        else:
            stored['pinned:' + helper] = b'pub const VALUE: i32 = 11;'
            (root / helper).write_bytes(b'pub const VALUE: i32 = 22;')
        current.write_bytes(selector)

        run = subprocess.check_output
        seen = {}

        def check_output(cmd, **kwargs):
            if cmd[:2] == ['git', 'rev-parse']:
                return 'pinned\n'
            if cmd[:2] == ['git', 'show']:
                return stored[cmd[2]]
            self.assertEqual(cmd[1:], ['verify'])
            rows = run(cmd, **kwargs)
            seen[Path(cmd[0]).parent.name] = rows.partition(b':')[0]
            return rows

        with (
            patch.object(mod, 'ROOT', root),
            patch.object(mod, 'base_fixture', return_value=[0] * 128),
            patch.object(sys, 'argv', ['bench', 'selected']),
            patch.object(os, 'sched_setaffinity'),
            patch.object(subprocess, 'check_output', side_effect=check_output),
            self.assertRaisesRegex(ValueError, 'differential oracle output mismatch'),
        ):
            mod.main()
        self.assertEqual(seen, {'baseline': b'11', 'candidate': b'22'})
