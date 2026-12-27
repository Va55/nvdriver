import importlib.util
import io
import os
from pathlib import Path
import unittest
import tempfile
import subprocess
from contextlib import ExitStack, redirect_stderr
from unittest.mock import patch
spec=importlib.util.spec_from_file_location('bench',Path(__file__).resolve().parents[2]/'tools/bench_gsp_sections.py')
mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
SUBPROCESS_TIMEOUT=30
_REAL_RUN=subprocess.run
def _bounded_run(command,*args,**kwargs):
 if kwargs.get('timeout') is None:kwargs['timeout']=SUBPROCESS_TIMEOUT
 return _REAL_RUN(command,*args,**kwargs)
def _git(*args):
 return _bounded_run(['git',*args],check=True)
class ReviewRegressionTests(unittest.TestCase):
 def setUp(self):
  # Fixture Git commands (including those inside the benchmark helper) must
  # not inherit developer hooks, signing, or injected configuration.
  env=patch.dict(os.environ,{'GIT_CONFIG_NOSYSTEM':'1','GIT_CONFIG_GLOBAL':os.devnull,'GIT_CONFIG_COUNT':'0'})
  env.start();self.addCleanup(env.stop)
  run_patch=patch.object(mod.subprocess,'run',_bounded_run)
  run_patch.start();self.addCleanup(run_patch.stop)
  for name in subprocess.check_output(['git','rev-parse','--local-env-vars'],text=True,timeout=SUBPROCESS_TIMEOUT).splitlines():
   os.environ.pop(name,None)
  os.environ['GIT_CONFIG_COUNT']='0'

 def init_fixture(self,root):
  root.mkdir()
  _git('init','-q',str(root))
  hooks=root/'.git/hooks';hooks.mkdir(exist_ok=True)
  _git('-C',str(root),'config','core.hooksPath',str(hooks))
  _git('-C',str(root),'config','commit.gpgsign','false')
  _git('-C',str(root),'-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','--allow-empty','-qm','fixture')

 def test_oracle(self):
  good=b'x\n'*1024;mod.validate_oracle({'baseline':good,'candidate':good})
  for a,b in [(good,good+b'wrong'),(b'',b'')]:
   with self.assertRaises(ValueError):mod.validate_oracle({'baseline':a,'candidate':b})

 def test_stage_hashes_actual_bytes_and_rejects_mismatch(self):
  with tempfile.TemporaryDirectory() as t:
   root=Path(t);source=root/mod.SRC;source.parent.mkdir(parents=True);source.write_bytes(b'committed source')
   with patch.object(mod,'git_blob',return_value=b'committed source'):
    self.assertEqual(mod.staged_source_hash(root,'head'),mod.sha(b'committed source'))
    source.write_bytes(b'dirty source')
    with self.assertRaises(ValueError):mod.staged_source_hash(root,'head')
 def test_harness_snapshot_is_not_reread_from_live_tree(self):
  with tempfile.TemporaryDirectory() as t:
   root=Path(t);(root/'src/nvidia').mkdir(parents=True);data=b'pinned harness';example=mod.stage_harness(root,data)
   self.assertEqual(example.read_bytes(),data)
   with self.assertRaises(RuntimeError):mod.stage_harness(root,b'changed harness')
   self.assertEqual(example.read_bytes(),data)

 def test_failed_checkout_hook_retains_uncertain_registration(self):
  with tempfile.TemporaryDirectory() as t:
   root=Path(t)/'repo';self.init_fixture(root)
   hook=root/'.git/hooks/post-checkout';hook.write_text('#!/bin/sh\nexit 19\n');hook.chmod(0o755)
   owned=Path(t)/'owned'
   with patch.object(mod,'ROOT',root):
    with self.assertRaisesRegex(RuntimeError,'retain for recovery'), ExitStack() as stack:
     mod.private_worktree(stack,owned,'HEAD')
   listing=subprocess.check_output(['git','-C',str(root),'worktree','list','--porcelain'],text=True,timeout=SUBPROCESS_TIMEOUT)
   self.assertIn(str(owned),listing)
   self.assertTrue(owned.exists())
   _git('-C',str(root),'worktree','remove','--force',str(owned))

 def test_success_cleanup_and_existing_path_refusal(self):
  with tempfile.TemporaryDirectory() as t:
   root=Path(t)/'repo';self.init_fixture(root)
   owned=Path(t)/'owned';other=Path(t)/'other';other.mkdir();(other/'keep').write_text('keep')
   with patch.object(mod,'ROOT',root):
    with ExitStack() as stack:
     self.assertEqual(mod.private_worktree(stack,owned,'HEAD'),owned)
     with self.assertRaises(RuntimeError):mod.private_worktree(stack,other,'HEAD')
    self.assertFalse(owned.exists());self.assertEqual((other/'keep').read_text(),'keep')

 def test_locked_worktree_is_preserved_with_local_changes(self):
  with tempfile.TemporaryDirectory() as t:
   root=Path(t)/'repo';self.init_fixture(root)
   with patch.object(mod,'ROOT',root), patch.object(mod.tempfile,'tempdir',t):
    with self.assertRaises(RuntimeError):
     with mod.private_workspace() as d:
      with ExitStack() as stack:
       owned=mod.private_worktree(stack,d/'source','HEAD')
       (owned/'local-change').write_text('must survive')
       _git('-C',str(root),'worktree','lock',str(owned))
    self.assertTrue(mod.registered_worktree(owned))
    self.assertEqual((owned/'local-change').read_text(),'must survive')
    _git('-C',str(root),'worktree','unlock',str(owned))
    _git('-C',str(root),'worktree','remove','--force',str(owned))

 def test_private_workspace_cleanup_after_success(self):
  with tempfile.TemporaryDirectory() as t:
   root=Path(t)/'repo';self.init_fixture(root)
   with patch.object(mod,'ROOT',root), patch.object(mod.tempfile,'tempdir',t):
    with mod.private_workspace() as d:
     with ExitStack() as stack:mod.private_worktree(stack,d/'source','HEAD')
    self.assertFalse(d.exists())

 def git_fails_with_nul(self,status,message=b''):
  # Stands in for a git that ends with `status` when it is given -z; every other command runs for real.
  def run(command,*args,**kwargs):
   if '-z' in command:return subprocess.CompletedProcess(command,status,b'',message)
   return _bounded_run(command,*args,**kwargs)
  return patch.object(mod.subprocess,'run',run)

 def test_git_without_nul_output(self):
  with tempfile.TemporaryDirectory() as t:
   root=Path(t)/'repo';self.init_fixture(root)
   with self.git_fails_with_nul(129), patch.object(mod,'ROOT',root), patch.object(mod.tempfile,'tempdir',t):
    with mod.private_workspace() as d:
     with ExitStack() as stack:
      owned=mod.private_worktree(stack,d/'source','HEAD');self.assertTrue(mod.registered_worktree(owned))
    self.assertFalse(d.exists())
    with self.assertRaisesRegex(RuntimeError,'line break'):
     with mod.private_workspace() as d:
      with ExitStack() as stack:mod.private_worktree(stack,d/'a\nb','HEAD')
    self.assertFalse(d.exists())
    self.assertEqual(mod.registered_paths(),[root.resolve()])

 def test_git_error_is_shown(self):
  with tempfile.TemporaryDirectory() as t:
   root=Path(t)/'repo';self.init_fixture(root);err=io.StringIO()
   with self.git_fails_with_nul(128,b'fatal: fixture'), patch.object(mod,'ROOT',root), redirect_stderr(err):
    with self.assertRaises(subprocess.CalledProcessError):mod.registered_paths()
   self.assertIn('fatal: fixture',err.getvalue())

 def test_replaced_registration_is_not_force_removed(self):
  with tempfile.TemporaryDirectory() as t:
   root=Path(t)/'repo';self.init_fixture(root)
   with patch.object(mod,'ROOT',root), patch.object(mod.tempfile,'tempdir',t):
    with self.assertRaises(RuntimeError):
     with mod.private_workspace() as d:
      with ExitStack() as stack:
       owned=mod.private_worktree(stack,d/'source','HEAD');moved=Path(t)/'moved'
       _git('-C',str(root),'worktree','move',str(owned),str(moved))
       _git('-C',str(root),'worktree','add','--detach',str(owned),'HEAD')
       (owned/'foreign-change').write_text('must survive')
    self.assertTrue(mod.registered_worktree(owned))
    self.assertTrue(mod.registered_worktree(moved))
    self.assertEqual((owned/'foreign-change').read_text(),'must survive')
    for path in (owned,moved):_git('-C',str(root),'worktree','remove','--force',str(path))
