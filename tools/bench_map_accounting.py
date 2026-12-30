#!/usr/bin/env python3
"""Paired host-only accounting benchmarks; run from any directory with a baseline ref."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import statistics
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
SOURCE = 'src/nvidia/src/rmapi/alloc_registry.rs'
FLAGS = ['--edition=2024', '-C', 'opt-level=2', '-C', 'overflow-checks=yes', '-C', 'codegen-units=1']
HARNESS = r'''
#[path="ledger.rs"] mod ledger;
use ledger::AllocLedger;
use std::{hint::black_box,time::Instant};
fn main() {
    let n: usize=std::env::args().nth(1).unwrap().parse().unwrap();
    let mode=std::env::args().nth(2).unwrap();
    let mut l=AllocLedger::new(); let mut s=vec![None;n];
    let tokens:Vec<_>=(0..n).map(|i| l.insert(&mut s, (i+1)*4096, 4, 4, 2, false).unwrap()).collect();
    let initial=l; let records=s.clone();
    let ops=if n>=1024 {1024} else {32768};
    for sample in 0..12 {
        let t=Instant::now(); let mut sum=0u64;
        for k in 0..ops {
            let i=(k*7919+sample*17)%n;
            let token=black_box(tokens[i]);
            let key=black_box(KEY);
            let (pages,cap)=if mode=="refuse" {(3,n as u64*6)} else {(2,u64::MAX)};
            let got=black_box(&mut l).charge_map(black_box(&mut s),key,pages,false,0,cap,cap);
            if mode=="refuse" {assert_eq!(got,None);} else {
                let took=got.unwrap(); assert_eq!(took,2); sum+=took;
                black_box(&mut l).return_map_charge(black_box(&mut s),token,took,false);
            }
        }
        let ns=t.elapsed().as_nanos(); black_box(sum);
        assert_eq!(l,initial); assert_eq!(s,records);
        if sample>0 {println!("{}",ns as f64/ops as f64);}
    }
}
'''

def sha(data):
    return hashlib.sha256(data).hexdigest()

def parse_samples(output, *, name, records, mode, pair):
    case = f'{name}, records={records}, mode={mode}, pair={pair}'
    try:
        samples = [float(value) for value in output.split()]
    except ValueError as error:
        raise SystemExit(f'{case}: invalid timing output') from error
    if len(samples) != 11:  # The harness emits 12 batches minus its warmup.
        raise SystemExit(f'{case}: expected 11 timed batches, got {len(samples)}')
    if any(not math.isfinite(sample) or sample < 0 for sample in samples):
        raise SystemExit(f'{case}: invalid timing output')
    return samples


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('base_ref'); parser.add_argument('--pairs', type=int, default=9)
    args=parser.parse_args()
    if args.pairs < 1:
        parser.error('--pairs must be at least 1')
    base=subprocess.check_output(['git','rev-parse',args.base_ref],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip()
    old=subprocess.check_output(['git','show',f'{base}:{SOURCE}'],cwd=ROOT,timeout=GIT_TIMEOUT)
    new=(ROOT/SOURCE).read_bytes()
    cpu=min(os.sched_getaffinity(0)); os.sched_setaffinity(0,{cpu})
    cases=[]
    with tempfile.TemporaryDirectory() as tmp:
        bins={}
        for name,src,key in [('baseline',old,'(i+1)*4096'),('candidate',new,'token')]:
            d=Path(tmp)/name; d.mkdir(); (d/'ledger.rs').write_bytes(src)
            (d/'bench.rs').write_text(HARNESS.replace('KEY',key))
            binary=d/'bench'; run_in_process_group(['rustc',*FLAGS,'-A','dead_code',str(d/'bench.rs'),'-o',str(binary)],timeout=COMPILE_TIMEOUT)
            bins[name]=binary
        for n in [1,8,64,1024,9000]:
            for mode in ['refund','refuse']:
                pairs=[]
                for i in range(args.pairs):
                    row={}
                    for name in (['baseline','candidate'] if i%2==0 else ['candidate','baseline']):
                        output = subprocess.check_output([str(bins[name]), str(n), mode], text=True, timeout=BENCH_TIMEOUT)
                        row[name] = parse_samples(output, name=name, records=n, mode=mode, pair=i + 1)
                    pairs.append(row)
                summary={}
                for name in bins:
                    samples=sorted(x for pair in pairs for x in pair[name])
                    summary[name]={'median_ns':statistics.median(samples),'p99_batch_mean_ns':samples[(99*len(samples)+99)//100-1]}
                cases.append({'records':n,'mode':mode,'pairs':pairs,'summary':summary})
    print(json.dumps({'base':base,'candidate_head':subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip(),'baseline_sha256':sha(old),'candidate_sha256':sha(new),'script_sha256':sha(Path(__file__).read_bytes()),'rustc':subprocess.check_output(['rustc','--version','--verbose'],text=True,timeout=TOOL_TIMEOUT),'flags':FLAGS,'cpu':cpu,'host':platform.platform(),'method':'alternating paired processes, one warmup, 11 timed batches per process, matching final records and ledger, p99 of batch means not individual operations','cases':cases},indent=2))

if __name__=='__main__':
    main()
