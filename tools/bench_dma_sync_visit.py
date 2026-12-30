#!/usr/bin/env python3
"""Compare actual allocation-scoped DMA visitor sources; host only."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import math
import random
import subprocess
import sys
import tempfile

_TOOLS_DIR = str(Path(__file__).resolve().parent)
if _TOOLS_DIR not in sys.path:
    sys.path.insert(0, _TOOLS_DIR)
from _bench_subprocess import (  # noqa: E402
    BENCH_TIMEOUT,
    COMPILE_TIMEOUT,
    GIT_TIMEOUT,
    TOOL_TIMEOUT,
    run_in_process_group,
)

ROOT = Path(__file__).resolve().parents[1]
SRC = 'src/nvidia/src/rmapi/alloc_registry.rs'
FLAGS = ['--edition=2024', '-C', 'opt-level=2', '-C', 'overflow-checks=yes', '-C', 'codegen-units=1']
HARNESS = r'''
#[path="ledger.rs"] mod ledger;
use ledger::DmaMapLedger as D;
use std::{hint::black_box,time::Instant};
fn main() {
    let n:usize=std::env::args().nth(1).unwrap().parse().unwrap();
    let mode=std::env::args().nth(2).unwrap();
    let mut slots=vec![None;2*n.max(32)];
    for i in 0..n { assert!(D::insert(&mut slots,(i+1)*4096,1,1,i+1)); }
    let ops=if n>=1024 {2048} else {65536};
    for sample in 0..12 {
        let t=Instant::now(); let mut sum=0usize; let mut expected=0usize;
        for k in 0..ops {
            let i=(k*7919+sample*17)%n;
            let ptr=if mode=="hit" {(i+1)*4096} else {(i+1+n)*4096};
            D::for_each_for_alloc(black_box(&slots),black_box(ptr),|dm|sum+=black_box(dm));
            if mode=="hit" {expected+=i+1;}
        }
        let ns=t.elapsed().as_nanos(); assert_eq!(sum,expected); black_box(sum);
        if sample>0 {println!("{}",ns as f64/ops as f64);}
    }
}
'''

def sha(data): return hashlib.sha256(data).hexdigest()

def summarize_side(pairs,name):
 samples=[pair[name] for pair in pairs]
 if not samples or any(not x or any(not math.isfinite(y) or y<=0 for y in x) for x in samples):
  raise ValueError('invalid timing samples')
 flat=sorted(y for x in samples for y in x)
 return {'median_ns':statistics.median(statistics.median(x) for x in samples),'p99_batch_mean_ns':flat[(99*len(flat)+99)//100-1]}
def summarize_pairs(pairs):
 if len(pairs)<2:raise ValueError('need two or more process pairs')
 for index, pair in enumerate(pairs, start=1):
  if 'baseline' not in pair or 'candidate' not in pair:
   raise ValueError(f'pair {index}: missing baseline or candidate samples')
  if len(pair['baseline']) != len(pair['candidate']):
   raise ValueError(f'pair {index}: baseline and candidate sample counts differ')
 for name in ('baseline','candidate'):summarize_side(pairs,name)
 ratios=[math.log(statistics.median(p['baseline']))-math.log(statistics.median(p['candidate'])) for p in pairs]
 rng=random.Random(20261207);draws=sorted(statistics.median(rng.choices(ratios,k=len(ratios))) for _ in range(10000))
 return {'pairs':len(pairs),'paired_speedup':math.exp(statistics.median(ratios)),'ci95':[math.exp(draws[249]),math.exp(draws[9749])],'method':'pointwise percentile bootstrap of paired process medians; conditional on recorded runs; p99 is batch means, not operation latency'}

def main():
    p=argparse.ArgumentParser(description=__doc__); p.add_argument('base'); p.add_argument('--pairs',type=int,default=9); args=p.parse_args()
    base=subprocess.check_output(['git','rev-parse',args.base],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip()
    old=subprocess.check_output(['git','show',f'{base}:{SRC}'],cwd=ROOT,timeout=GIT_TIMEOUT); new=(ROOT/SRC).read_bytes()
    cpu=min(os.sched_getaffinity(0)); os.sched_setaffinity(0,{cpu}); cases=[]
    with tempfile.TemporaryDirectory() as tmp:
        bins={}
        for name,src in [('baseline',old),('candidate',new)]:
            d=Path(tmp)/name; d.mkdir(); (d/'ledger.rs').write_bytes(src); (d/'bench.rs').write_text(HARNESS)
            b=d/'bench'; run_in_process_group(['rustc',*FLAGS,'-A','dead_code',str(d/'bench.rs'),'-o',str(b)],timeout=COMPILE_TIMEOUT); bins[name]=b
        for n in [1,8,64,1024,9000]:
            for mode in ['hit','miss']:
                pairs=[]
                for i in range(args.pairs):
                    row={}
                    for name in (['baseline','candidate'] if i%2==0 else ['candidate','baseline']):
                        row[name]=list(map(float,subprocess.check_output([str(bins[name]),str(n),mode],text=True,timeout=BENCH_TIMEOUT).split()))
                    pairs.append(row)
                summary={}
                for name in bins:
                    summary[name]=summarize_side(pairs,name)
                summary['paired']=summarize_pairs(pairs)
                cases.append({'records':n,'mode':mode,'pairs':pairs,'summary':summary})
    print(json.dumps({'base':base,'candidate_head':subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip(),'baseline_sha256':sha(old),'candidate_sha256':sha(new),'script_sha256':sha(Path(__file__).read_bytes()),'flags':FLAGS,'cpu':cpu,'host':platform.platform(),'rustc':subprocess.check_output(['rustc','--version','--verbose'],text=True,timeout=TOOL_TIMEOUT),'cases':cases},indent=2))

if __name__=='__main__': main()
