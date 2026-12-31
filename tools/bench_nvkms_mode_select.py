#!/usr/bin/env python3
"""Differential EDID mode selection and host-only paired latency measurement."""
import argparse, hashlib, json, os, platform, re, statistics, subprocess, sys, tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests/offline"))
from _process_group import run_process_group  # noqa: E402
ROOT=Path(__file__).resolve().parents[1]
SRC='src/nvidia/src/nvkms/modes.rs'
FLAGS=['--edition=2024','-C','opt-level=2','-C','overflow-checks=yes','-C','codegen-units=1']
GIT_TIMEOUT = 60
COMPILE_TIMEOUT = 120
BENCH_TIMEOUT = 120
TOOL_TIMEOUT = 30
# Extension count 256 denotes an empty EDID for the fallback list.
TIMED_CASES = [
    (256, 0), (256, 4), (256, 5),
    (0, 0), (0, 3), (0, 63),
    (1, 0), (1, 7), (1, 63),
    (8, 0), (8, 7), (8, 63),
]
ORACLE_ROWS = 512 * 64 + len(TIMED_CASES)
HARNESS=r'''
const EINVAL:i32=-22;
#[path="modes.rs"] mod modes;
use modes::{validate_mode_index_from_edid as select,NvkmsModeTiming};
use std::{hint::black_box,time::Instant};
const BASE:[u8;128]=BASE_BYTES;
fn checksum(b:&mut[u8]) {b[127]=0;b[127]=0u8.wrapping_sub(b[..127].iter().fold(0u8,|a,&x|a.wrapping_add(x)));}
fn edid(ext:usize)->Vec<u8>{let mut b=BASE.to_vec();b[126]=ext as u8;checksum(&mut b);for i in 0..ext {let mut e=[0u8;128];e[0]=2;e[1]=3;e[2]=36;e[4]=0x5f;for j in 0..31{e[5+j]=1+((i*31+j)%107) as u8;}checksum(&mut e);b.extend_from_slice(&e);}b}
fn timed_edid(ext: usize) -> Vec<u8> {
    if ext == 256 { Vec::new() } else { edid(ext) }
}
fn main(){
 let arg=std::env::args().nth(1).unwrap();
 if arg=="verify" {
    let mut seed = 123u64;
    for i in 0..512 {
        let mut e = edid(i % 9);
        if i > 8 {
            for _ in 0..4 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let j = ((seed >> 32) as usize) % e.len();
                e[j] ^= (seed >> 24) as u8;
            }
            if i % 3 == 0 {
                for b in e.chunks_exact_mut(128) {
                    checksum(b);
                }
            }
            if i % 7 == 0 {
                e.truncate((seed as usize) % e.len());
            }
        }
        for k in 0..64 {
            let mut m = NvkmsModeTiming { pixel_clock_khz: 17, ..Default::default() };
            let r = select(&e, k, &mut m);
            println!("{r}:{m:?}");
        }
    }
    // Also compare each timed input with a fresh output. The generated
    // EDIDs above never exercise the empty fallback list.
    for (ext, index) in TIMED_INPUTS {
        let mut mode = NvkmsModeTiming::default();
        let rc = select(&timed_edid(ext), index, &mut mode);
        println!("{rc}:{mode:?}");
    }
    return;
 }
 let ext:usize=arg.parse().unwrap();let index:u32=std::env::args().nth(2).unwrap().parse().unwrap();let e=timed_edid(ext);let mut expected=NvkmsModeTiming::default();let rc=select(&e,index,&mut expected);let ops=if ext>=8 && ext<256 {2048}else{16384};
 for sample in 0..12 {let start=Instant::now();let mut sum=0u64;for _ in 0..ops {let mut m=NvkmsModeTiming::default();let r=select(black_box(&e),black_box(index),&mut m);sum+=black_box(m.pixel_clock_khz as u64+r as u64);}let elapsed=start.elapsed().as_nanos();assert_eq!(sum,(expected.pixel_clock_khz as u64+rc as u64)*ops);if sample>0 {println!("{}",elapsed as f64/ops as f64);}}
}
'''
def sha(x):return hashlib.sha256(x).hexdigest()
def validate_oracle(proof):
    baseline = proof['baseline']
    rows = baseline.splitlines(keepends=True)
    record = re.compile(rb'-?[0-9]+:NvkmsModeTiming \{ [^{}\r\n]+ \}\n')
    if (baseline != proof['candidate'] or len(rows) != ORACLE_ROWS
            or any(not record.fullmatch(row) for row in rows)):
        raise ValueError('differential oracle output mismatch or incomplete coverage')


def _run_rustc(cmd):
 run_process_group(cmd, timeout=COMPILE_TIMEOUT, check=True)


def build_benchmark(directory, modes_source, fixture, revision=None):
    directory.mkdir()
    (directory / 'modes.rs').write_bytes(modes_source)
    harness = HARNESS.replace('BASE_BYTES', fixture).replace('TIMED_INPUTS', repr(TIMED_CASES))
    # Older selectors are standalone. A selector using crate::le needs
    # the helper from its own revision, including local candidate edits.
    if re.search(rb'\bcrate::le\b', modes_source):
        path = 'src/nvidia/src/le.rs'
        if revision is None:
            helper = (ROOT / path).read_bytes()
        else:
            helper = subprocess.check_output(['git', 'show', f'{revision}:{path}'],
                                             cwd=ROOT, timeout=GIT_TIMEOUT)
        (directory / 'le.rs').write_bytes(helper)
        harness = 'mod le;\n' + harness
    src = directory / 'bench.rs'
    src.write_text(harness)
    binary = directory / 'bench'
    _run_rustc(['rustc', *FLAGS, '-A', 'dead_code', str(src), '-o', str(binary)])
    return binary


def base_fixture(revision, modes_source):
    embedded = re.search(rb"const VIRTUAL_EDID: \[u8; 128\] = \[(.*?)\];", modes_source, re.S)
    if embedded:
        text = embedded.group(1)
    else:
        path = 'kernel-open/nvidia-modeset/virtual_edid.inc'
        text = subprocess.check_output(['git', 'show', f'{revision}:{path}'], cwd=ROOT, timeout=GIT_TIMEOUT)
    data = bytes(int(byte, 16) for byte in re.findall(rb'\b0x([0-9a-fA-F]{2})\b', text))
    if len(data) != 128 or sum(data) % 256:
        raise ValueError(f'{revision}: expected a checksummed 128-byte virtual EDID')
    return list(data)

def main():
 p=argparse.ArgumentParser(description=__doc__);p.add_argument('base');p.add_argument('--pairs',type=int,default=15);a=p.parse_args()
 if a.pairs <= 0:
  p.error('--pairs must be positive')
 base=subprocess.check_output(['git','rev-parse',a.base],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();old=subprocess.check_output(['git','show',f'{base}:{SRC}'],cwd=ROOT,timeout=GIT_TIMEOUT);new=(ROOT/SRC).read_bytes();fixture=str(base_fixture(base, old));cpu=min(os.sched_getaffinity(0));os.sched_setaffinity(0,{cpu});cases=[]
 with tempfile.TemporaryDirectory() as tmp:
  bins={};proof={}
  for name,src in [('baseline',old),('candidate',new)]:
   bins[name] = build_benchmark(Path(tmp) / name, src, fixture, base if name == 'baseline' else None)
   proof[name] = subprocess.check_output([str(bins[name]), 'verify'], timeout=BENCH_TIMEOUT)
  validate_oracle(proof)
  for ext,index in TIMED_CASES:
   pairs=[]
   for i in range(a.pairs):
    row={}
    for name in (['baseline','candidate'] if i%2==0 else ['candidate','baseline']):row[name]=list(map(float,subprocess.check_output([str(bins[name]),str(ext),str(index)],text=True,timeout=BENCH_TIMEOUT).split()))
    pairs.append(row)
   summary={}
   for name in bins:
    x=sorted(v for p in pairs for v in p[name]);summary[name]={'median_ns':statistics.median(x),'p99_batch_mean_ns':x[(99*len(x)+99)//100-1]}
   cases.append({'extensions':ext,'index':index,'pairs':pairs,'summary':summary})
 print(json.dumps({'base':base,'candidate_head':subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip(),'baseline_sha256':sha(old),'candidate_sha256':sha(new),'script_sha256':sha(Path(__file__).read_bytes()),'oracle_comparisons':ORACLE_ROWS,'oracle_sha256':sha(proof['baseline']),'flags':FLAGS,'cpu':cpu,'host':platform.platform(),'rustc':subprocess.check_output(['rustc','--version','--verbose'],text=True,timeout=TOOL_TIMEOUT),'cases':cases},indent=2))
if __name__=='__main__':main()
