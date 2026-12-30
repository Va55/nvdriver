#!/usr/bin/env python3
"""Build and compare actual pinned arena implementations, with a mock backend."""
import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests/offline"))
from _process_group import run_process_group, termination_as_exit  # noqa: E402

ROOT=Path(__file__).resolve().parents[1]
HARNESS=ROOT/'tools/bench_mmu_arena_zero.rs'
SRC='src/nvidia/src/mmu/arena_tables.rs'
GIT_TIMEOUT = 60
CARGO_BUILD_TIMEOUT = 300
BENCH_TIMEOUT = 120
TOOL_TIMEOUT = 30
PAGE_BYTES = 4096  # Page size of the Rust harness's mock backend.

def sha(x):return hashlib.sha256(x).hexdigest()


def validate_sample(writes, byte_count, tables):
    if any(type(count) is not int or count <= 0 for count in (writes, byte_count, tables)):
        raise ValueError('operation counts must be positive integers')
    # Each table is cleared in full, and one backend write cannot span pages.
    if not tables * PAGE_BYTES <= byte_count <= writes * PAGE_BYTES:
        raise ValueError('byte count is incompatible with page table or write count')


def validated_counts(counts):
 if len(counts)!=1:
  raise ValueError('inconsistent operation counts')
 sample=next(iter(counts))
 validate_sample(*sample)
 return sample
def validate_reduction(b,c):
 for result in (b,c):
  validate_sample(result['writes'],result['bytes'],result['tables'])
 if b['tables']!=c['tables'] or b['bytes']!=c['bytes']:
  raise ValueError('page table or byte count mismatch')
 if b['writes']-c['writes']!=63*c['tables']:
  raise ValueError('unexpected write count reduction')


def _run_cargo_build(cmd, cwd):
 with termination_as_exit():
  run_process_group(cmd, cwd=cwd, stdout=subprocess.DEVNULL, check=True, timeout=CARGO_BUILD_TIMEOUT)

@contextmanager
def baseline_worktree(base):
 with termination_as_exit():
  d=Path(tempfile.mkdtemp(prefix='nvdriver-mmu-bench-'))
  old=d/'baseline'
  added=False
  primary=None
  try:
   run_process_group(['git','worktree','add','--detach',str(old),base],cwd=ROOT,
                     check=True,stdout=subprocess.DEVNULL,timeout=GIT_TIMEOUT)
   added=True
   yield d,old
  except BaseException as exc:
   primary=exc
   raise
  finally:
   # An interrupted add can leave Git's initialization lock on this private path.
   force=['--force'] if added else ['--force','--force']
   try:
    try:
     run_process_group(['git','worktree','remove',*force,str(old)],cwd=ROOT,
                       check=True,stdout=subprocess.DEVNULL,stderr=subprocess.PIPE,
                       encoding='utf-8',errors='replace',
                       env={**os.environ,'LC_ALL':'C'},timeout=GIT_TIMEOUT)
    except subprocess.CalledProcessError as exc:
     if added or old.exists() or 'is not a working tree' not in (exc.stderr or ''):
      raise
    shutil.rmtree(d)
   except (OSError,subprocess.CalledProcessError,subprocess.TimeoutExpired) as exc:
    detail=f': {exc.stderr.strip()}' if isinstance(exc,subprocess.CalledProcessError) and exc.stderr else ''
    message=f'Baseline cleanup failed; inspect worktree {old}: {exc}{detail}'
    if primary is None:
     raise RuntimeError(message) from exc
    print(message,file=sys.stderr)
def main():
 with termination_as_exit():
  p=argparse.ArgumentParser(description=__doc__);p.add_argument('base');p.add_argument('--pairs',type=int,default=9);a=p.parse_args();base=subprocess.check_output(['git','rev-parse',a.base],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();head=subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();cpu=min(os.sched_getaffinity(0));cases=[]
  with baseline_worktree(base) as (d,old):
    bins={}
    for name,src in [('baseline',old),('candidate',ROOT)]:
     target=d/f'target-{name}'
     example=src/'src/nvidia/examples/bench_mmu_arena_zero.rs';example.parent.mkdir(exist_ok=True)
     if example.exists():raise RuntimeError('benchmark example path already exists')
     example.write_bytes(HARNESS.read_bytes())
     try:
      _run_cargo_build(['cargo','build','-p','nv-rs-core','--release','--example','bench_mmu_arena_zero','--target-dir',str(target)],cwd=src)
      b=d/name if name!='baseline' else d/'baseline-bin'
      shutil.copy2(target/'release/examples/bench_mmu_arena_zero',b);bins[name]=b
     finally:example.unlink()
    os.sched_setaffinity(0,{cpu})
    for n in [1,8,64,256]:
     pairs=[]
     for i in range(a.pairs):
      row={}
      for name in (['baseline','candidate'] if i%2==0 else ['candidate','baseline']):
       row[name]=[[float(z) if j==0 else int(z) for j,z in enumerate(x.split(','))] for x in subprocess.check_output([str(bins[name]),str(n)],text=True,timeout=BENCH_TIMEOUT).splitlines()]
      pairs.append(row)
     summary={}
     for name in bins:
      xs=[v for pair in pairs for v in pair[name]];times=sorted(v[0] for v in xs);counts={tuple(v[1:]) for v in xs};writes,byte_count,tables=validated_counts(counts);summary[name]={'median_ns':statistics.median(times),'p99_batch_mean_ns':times[(99*len(times)+99)//100-1],'writes':writes,'bytes':byte_count,'tables':tables}
     b,c=(summary[k] for k in ('baseline','candidate'));validate_reduction(b,c);cases.append({'leaf_ranges':n,'pairs':pairs,'summary':summary})
  print(json.dumps({'base':base,'candidate_head':head,'base_source_sha256':sha(subprocess.check_output(['git','show',f'{base}:{SRC}'],cwd=ROOT,timeout=GIT_TIMEOUT)),'candidate_source_sha256':sha((ROOT/SRC).read_bytes()),'harness_sha256':sha(HARNESS.read_bytes()),'script_sha256':sha(Path(__file__).read_bytes()),'cpu':cpu,'host':platform.platform(),'rustc':subprocess.check_output(['rustc','--version','--verbose'],text=True,timeout=TOOL_TIMEOUT),'method':'alternating paired actual arena implementation, mock dirty-page backend, full bytes/write counts and sparse mapping validated, p99 batch means, no physical DMA measurements','cases':cases},indent=2))
if __name__=='__main__':main()
