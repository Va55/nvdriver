#!/usr/bin/env python3
"""Build and compare actual pinned arena implementations, with a mock backend."""
import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests/offline"))

ROOT=Path(__file__).resolve().parents[1]
HARNESS=ROOT/'tools/bench_gsp_sections.rs'
PROCESS_HELPER='tests/offline/_process_group.py'
SRC='src/nvidia/src/gpu/gsp_image.rs'
GIT_TIMEOUT=60
CARGO_TIMEOUT=300
BENCH_TIMEOUT=120

def sha(x):return hashlib.sha256(x).hexdigest()
def validate_oracle(proof):
 cases={line.partition(b':')[0] for line in proof['baseline'].splitlines() if b':' in line}
 if proof['baseline'] != proof['candidate'] or cases != {str(i).encode() for i in range(1024)}:
  raise ValueError('differential oracle output mismatch or incomplete coverage')

def run_process_group(cmd,**kwargs):
 from _process_group import run_process_group as run, termination_as_exit
 with termination_as_exit():
  return run(cmd,termination_grace=0.25,**kwargs)
def _run_cargo_build(cmd,cwd,timeout=CARGO_TIMEOUT):
 run_process_group(cmd,cwd=cwd,stdout=subprocess.DEVNULL,timeout=timeout,check=True)

def git_blob(revision,path):
 return subprocess.check_output(['git','show',f'{revision}:{path}'],cwd=ROOT,timeout=GIT_TIMEOUT)

def staged_source_hash(root,revision):
 raw=(root/SRC).read_bytes()
 if raw!=git_blob(revision,SRC):raise ValueError('staged source differs from pinned revision')
 return sha(raw)

def stage_harness(root,data):
 example=root/'src/nvidia/examples/bench_gsp_sections.rs';example.parent.mkdir(exist_ok=True)
 if example.exists():raise RuntimeError('benchmark example path already exists')
 with example.open('xb') as f:f.write(data)
 return example

def worktree_list():
 # The output and its record separator. Git before 2.36 has no -z (usage error, 129) and only lists lines.
 command=['git','worktree','list','--porcelain']
 run=subprocess.run([*command,'-z'],cwd=ROOT,capture_output=True,check=False,timeout=GIT_TIMEOUT)
 if run.returncode==129:return subprocess.check_output(command,cwd=ROOT,timeout=GIT_TIMEOUT),b'\n'
 if run.returncode:sys.stderr.write(os.fsdecode(run.stderr))
 run.check_returncode()
 return run.stdout,b'\0'

def registered_paths():
 raw,end=worktree_list()
 return [Path(os.fsdecode(field[len(b'worktree '):])).resolve() for field in raw.split(end) if field.startswith(b'worktree ')]

def registered_worktree(path):
 return path.resolve() in registered_paths()

@contextmanager
def private_workspace():
 d=Path(tempfile.mkdtemp(prefix='nvdriver-gsp-bench-')).resolve()
 try:
  yield d
 finally:
  # Do not let Python erase a checkout Git refused to remove. A failed
  # registration query is also insufficient evidence that deletion is safe.
  try:
   retained=[p for p in registered_paths() if p==d or p.is_relative_to(d)]
  except (OSError,subprocess.CalledProcessError,subprocess.TimeoutExpired) as exc:
   raise RuntimeError(f'Cannot verify Git cleanup; workspace retained at {d}') from exc
  if retained:
   raise RuntimeError(f'Git cleanup incomplete; workspace retained at {d}; registrations: {retained}')
  shutil.rmtree(d)


def worktree_identity(path):
 # The checkout inode and Git administrative directory jointly distinguish
 # a replacement registration at the same path from the owned checkout.
 if path.is_symlink() or not registered_worktree(path):
  raise RuntimeError(f'worktree registration missing or rebound: {path}')
 checkout=path.stat();gitfile=path/'.git';link=gitfile.stat()
 gitdir=Path(subprocess.check_output(['git','-C',str(path),'rev-parse','--absolute-git-dir'],text=True,timeout=GIT_TIMEOUT).strip()).resolve(strict=True)
 admin=gitdir.stat()
 return (checkout.st_dev,checkout.st_ino,link.st_dev,link.st_ino,gitfile.read_bytes(),str(gitdir),admin.st_dev,admin.st_ino)


def remove_owned_worktree(path,identity):
 if worktree_identity(path)!=identity:
  raise RuntimeError(f'worktree identity changed; retain {path}')
 subprocess.run(['git','worktree','remove','--force',str(path)],cwd=ROOT,check=True,timeout=GIT_TIMEOUT)


def private_worktree(stack,path,revision):
 if '\n' in str(path) and worktree_list()[1]==b'\n':
  raise RuntimeError('git before 2.36 cannot list a worktree path with a line break')
 if path.exists() or path.is_symlink() or registered_worktree(path):
  raise RuntimeError('private worktree path already exists')
 try:
  run_process_group(['git','worktree','add','--detach',str(path),revision],cwd=ROOT,check=True,stdout=subprocess.DEVNULL,timeout=GIT_TIMEOUT)
 except BaseException as exc:
  # A failed checkout hook may already have registered this unique private
  # path. Without a recorded creation identity retain it for recovery.
  try:
   registered=registered_worktree(path)
  except (OSError,subprocess.CalledProcessError,subprocess.TimeoutExpired) as query_error:
   raise RuntimeError(f'Cannot verify failed checkout registration; retain {path}: {query_error}') from exc
  if registered:
   raise RuntimeError(f'failed checkout registered {path}; retain for recovery') from exc
  raise
 stack.callback(remove_owned_worktree,path,worktree_identity(path))
 return path


def main():
 p=argparse.ArgumentParser(description=__doc__);p.add_argument('base');p.add_argument('--pairs',type=int,default=9);a=p.parse_args();base=subprocess.check_output(['git','rev-parse',a.base],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();head=subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();cases=[]
 harness=git_blob(head,'tools/bench_gsp_sections.rs')
 script=git_blob(head,'tools/bench_gsp_sections.py')
 if script!=Path(__file__).read_bytes():raise ValueError('benchmark script differs from pinned HEAD')
 process_helper=git_blob(head,PROCESS_HELPER)
 if process_helper!=(ROOT/PROCESS_HELPER).read_bytes():raise ValueError('process helper differs from pinned HEAD')
 cpu=min(os.sched_getaffinity(0))
 with private_workspace() as d:
  bins={};compilers={};source_hashes={};binary_hashes={}
  with ExitStack() as stack:
   for name,revision in [('baseline',base),('candidate',head)]:
    src=private_worktree(stack,d/(name+'-source'),revision)
    source_hashes[name]=staged_source_hash(src,revision)
    compilers[name]=subprocess.check_output(['rustc','--version','--verbose'],cwd=src,text=True,timeout=GIT_TIMEOUT)
    target=d/f'target-{name}'
    example=stage_harness(src,harness)
    try:
     _run_cargo_build(['cargo','build','-p','nv-rs-core','--release','--example','bench_gsp_sections','--target-dir',str(target)],cwd=src)
     b=d/name if name!='baseline' else d/'baseline-bin'
     shutil.copy2(target/'release/examples/bench_gsp_sections',b);bins[name]=b
     binary_hashes[name]=sha(b.read_bytes())
     if staged_source_hash(src,revision)!=source_hashes[name] or example.read_bytes()!=harness:
      raise ValueError('build inputs changed during compilation')
    finally:example.unlink()
   os.sched_setaffinity(0,{cpu})
   proof={name:subprocess.check_output([str(b),'verify'],timeout=BENCH_TIMEOUT) for name,b in bins.items()}
   validate_oracle(proof)
   for n,long,pattern in [(1,0,'hit'),(1,0,'miss'),(4,0,'hit'),(4,0,'miss'),(32,0,'hit'),(32,0,'miss'),(126,0,'hit'),(126,0,'miss'),(32,256,'hit'),(32,256,'miss')]:
    pairs=[]
    for i in range(a.pairs):
     row={}
     for name in (['baseline','candidate'] if i%2==0 else ['candidate','baseline']):row[name]=list(map(float,subprocess.check_output([str(bins[name]),str(n),str(long),pattern],text=True,timeout=BENCH_TIMEOUT).split()))
     pairs.append(row)
    summary={}
    for name in bins:
     x=sorted(v for p in pairs for v in p[name]);summary[name]={'median_ns':statistics.median(x),'p99_batch_mean_ns':x[(99*len(x)+99)//100-1]}
    cases.append({'sections':n,'extra_name_bytes':long,'pattern':pattern,'pairs':pairs,'summary':summary})
 print(json.dumps({'base':base,'candidate_head':head,'base_source_sha256':source_hashes['baseline'],'candidate_source_sha256':source_hashes['candidate'],'harness_sha256':sha(harness),'script_sha256':sha(script),'process_helper_sha256':sha(process_helper),'binary_sha256':binary_hashes,'cpu':cpu,'host':platform.platform(),'rustc':compilers['candidate'],'compilers':compilers,'oracle_comparisons':1024,'oracle_sha256':sha(proof['baseline']),'method':'actual ELF section lookup, synthetic valid and malformed fixtures, alternating paired processes, p99 batch means; no GPU measurements','cases':cases},indent=2))
if __name__=='__main__':main()
