#!/usr/bin/env python3
"""Compare production WPR CPU-shadow gather against original016753/016932 oracle cases."""
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile

# Each standalone script needs this bootstrap when loaded by file path
# before the shared tools module is importable.
_TOOLS_DIR = str(Path(__file__).resolve().parent)
if _TOOLS_DIR not in sys.path:
    sys.path.insert(0, _TOOLS_DIR)
from _cargo_test_runner import run_cargo_test  # noqa: E402

R = Path(__file__).resolve().parents[1]


def find_cargo() -> str:
    if os.environ.get('CARGO'):
        return os.environ['CARGO']
    which = shutil.which('cargo')
    if which:
        return which
    cargo_home = os.environ.get('CARGO_HOME')
    if cargo_home:
        candidate = Path(cargo_home) / 'bin/cargo'
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    try:
        home_cargo = Path.home() / '.cargo/bin/cargo'
    except RuntimeError:
        home_cargo = None
    if home_cargo is not None and home_cargo.is_file() and os.access(home_cargo, os.X_OK):
        return str(home_cargo)
    raise SystemExit('cargo not found; set CARGO, CARGO_HOME, or add cargo to PATH')


def main() -> None:
    rows = json.loads((R / 'reports/gpu-wpr-cpu-shadow-oracle.json').read_text(encoding='utf-8'))['cases']
    tags = {'physical': 1, 'buffer': 2, 'group': 3, 'map': 4, 'copy': 5, 'unmap': 6, 'free': 7, 'request_info': 8}
    s = '''use nv_rs_core::gpu::{wpr_shadow::*};use nv_rs_abi::NvStatus;use std::num::NonZeroU64;
struct Io{events:Vec<Vec<u64>>,storage:Vec<Vec<u8>>,count:u32,found:bool,fail_map:u32,fail_unmap:bool}
fn regions(count:u32)->[Option<Region<u32>>;2]{[Some(Region{primary:1,shadow:Some(2),attributes:[15,12,4]}),if count==2{Some(Region{primary:3,shadow:Some(4),attributes:[16,13,8]})}else{None}]}
impl CpuCopyIo for Io{type Allocation=u32;type Mapping=u32;type Buffer=Vec<u8>;type Group=u32;type Gpu=u32;type Unavailable=();
 fn parent_identity(&self)->Option<NonZeroU64>{NonZeroU64::new(0x24000000)}
 fn bytes(&self,a:&u32)->Result<u64,()>{Ok(if *a<=2{512}else{768})}
 fn physical_at(&mut self,a:&u32,offset:u64)->Result<u64,()>{self.events.push(vec![1,*a as u64,offset]);Ok(if *a==5{0x100100+offset}else{u64::from(*a)*0x100000+offset})}
 fn allocate_buffer(&mut self,n:u32)->Result<Option<Vec<u8>>,()>{self.events.push(vec![2,n as u64]);Ok(Some(vec![0;n as usize]))}
 fn release_buffer(&mut self,_:&mut Vec<u8>)->Result<(),()>{self.events.push(vec![7]);Ok(())}
 fn begin_group(&mut self)->Result<u32,()>{self.events.push(vec![3,1]);Ok(0)}
 fn next_gpu(&mut self,g:&mut u32)->Result<Option<u32>,()>{let p=*g;*g+=1;Ok(if p==0{Some(0)}else{None})}
 fn should_copy(&mut self,_:&mut u32,_:&u32)->Result<bool,()>{Ok(true)}
 fn end_group(&mut self,_:&mut u32)->Result<(),()>{self.events.push(vec![3,0]);Ok(())}
 fn map(&mut self,_:&u32,a:&mut u32)->Result<Option<u32>,()>{self.events.push(vec![4,*a as u64]);Ok(if self.fail_map==*a{None}else{Some(*a)})}
 fn read(&mut self,m:&mut u32,b:&mut Vec<u8>,n:u32)->Result<(),()>{self.events.push(vec![5,0,*m as u64,n as u64]);b.copy_from_slice(&self.storage[*m as usize-1]);Ok(())}
 fn write(&mut self,m:&mut u32,b:&Vec<u8>,n:u32)->Result<(),()>{self.events.push(vec![5,*m as u64,0,n as u64]);self.storage[*m as usize-1].copy_from_slice(b);Ok(())}
 fn unmap(&mut self,a:&mut u32,m:&mut u32,f:u32)->Result<(),()>{assert_eq!(*a,*m);self.events.push(vec![6,*m as u64,f as u64]);if self.fail_unmap{Err(())}else{Ok(())}}
 fn request_info(&mut self,_:&[Option<Region<u32>>;2])->ServiceResult<RequestInfo,()>{self.events.push(vec![8]);let regions=regions(self.count);let allocation=5;let request=Request{id:1,state:1,region:1,allocation:&allocation};let requests=if self.found{&[request][..]}else{&[]};Ok(request_id_one(self,&regions,requests).unwrap())}
}
fn io(count:u32,found:bool,fail_map:u32)->Io{Io{events:vec![],storage:vec![(0..512).map(|i|((i*13)&255)as u8).collect(),vec![0;512],(0..768).map(|i|((i*13+1)&255)as u8).collect(),vec![0;768]],count,found,fail_map,fail_unmap:false}}
fn limits()->Limits{Limits{max_copy_bytes:4096,max_group_gpus:32}}
#[test]fn original12_cpu_shadow_parent_metadata_copies_cleanup_and_status(){
'''
    for r in rows:
        ev = 'vec![' + ','.join('vec![' + ','.join(map(str, [tags[event[0]], *event[1:]])) + ']' for event in r['events']) + ']'
        expected = '[' + ','.join(map(str, bytes.fromhex(r['output']))) + ']'
        sh = 'vec![' + ','.join('vec![' + ','.join(map(str, bytes.fromhex(data))) + ']' for data in r['shadows']) + ']'
        status_check = (
            'assert_eq!(result.err(),Some(Error::Executed(NvStatus(0x1a))))'
            if r['fail_map']
            else 'let receipt=result.unwrap();assert_eq!(receipt.regions,%d);assert_eq!(receipt.copied_gpus,%d);assert_eq!(receipt.request_info_status,NvStatus(%d))'
            % (r['region_count'], r['region_count'], 0 if r['request_kind'] == 'found' else 0x57)
        )
        s += '''{let mut session=Gather::new(io(COUNT,FOUND,FAIL),regions(COUNT));let mut output=[0xa5;0x78];let result=session.run_cpu_shadow(&mut output,limits());STATUS;assert_eq!(output,EXPECTED);assert_eq!(session.io().events,EVENTS);let actual:Vec<Vec<u8>>=session.io().storage.iter().enumerate().filter(|(i,_)|i%2==1).take(COUNT as usize).map(|(_,s)|s.clone()).collect();assert_eq!(actual,SHADOWS);assert!(session.owners().mapping.is_none());assert!(session.owners().buffer.is_none());assert!(session.owners().group.is_none());assert_eq!(session.phase(),PHASE);}
'''.replace('COUNT', str(r['region_count'])).replace('FOUND', str(r['request_kind'] == 'found').lower()).replace('FAIL', str(r['fail_map'])).replace('STATUS', status_check).replace('EXPECTED', expected).replace('EVENTS', ev).replace('SHADOWS', sh).replace('PHASE', 'Phase::Failed' if r['fail_map'] else 'Phase::Complete')
    s += '''}
#[test]fn unavailable_unmap_retains_tokens_quarantines_and_allows_actual_cleanup(){let mut backend=io(1,true,0);backend.fail_unmap=true;let mut session=Gather::new(backend,regions(1));let mut output=[0xa5;0x78];assert_eq!(session.run_cpu_shadow(&mut output,limits()).err(),Some(Error::Unavailable(())));assert!(session.owners().mapping.is_some());assert!(session.owners().group.is_some());assert!(session.owners().buffer.is_some());let count=session.io().events.len();assert_eq!(session.run_cpu_shadow(&mut output,limits()).err(),Some(Error::Quarantined));assert_eq!(session.io().events.len(),count);session.with_recovery(|io,owners,regions|{io.fail_unmap=false;io.unmap(&mut regions[0].as_mut().unwrap().primary,owners.mapping.as_mut().unwrap(),16).unwrap();owners.mapping=None;io.end_group(owners.group.as_mut().unwrap()).unwrap();owners.group=None;io.release_buffer(owners.buffer.as_mut().unwrap()).unwrap();owners.buffer=None;});assert_eq!(session.phase(),Phase::Failed);assert!(session.owners().mapping.is_none());}
'''
    with tempfile.TemporaryDirectory(prefix='nv-wpr-shadow-') as d:
        d = Path(d)
        (d / 'test.rs').write_text(s, encoding='utf-8')
        (d / 'Cargo.toml').write_text(
            '[package]\nname="nv-wpr-shadow-test"\nversion="0.1.0"\nedition="2024"\n'
            '[dependencies]\nnv-rs-core={path=' + json.dumps(str(R / 'src/nvidia')) + '}\n'
            'nv-rs-abi={path=' + json.dumps(str(R / 'src/common/abi')) + '}\n'
            '[[test]]\nname="shadow"\npath="test.rs"\n',
            encoding='utf-8',
        )
        run_cargo_test(find_cargo(), d / 'Cargo.toml')
    print('12 actual016753 +016932 CPU-shadow parent cases;failed-unmap ownership retention/quarantine/recovery')


if __name__ == '__main__':
    main()
