#!/usr/bin/env python3
"""Compare the production selected Falcon parent to original028470 transcripts."""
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
    records = json.loads((R / 'reports/gpu-falcon-boot-parent-oracle.json').read_text(encoding='utf-8'))['cases']
    s = '''use nv_rs_core::gpu::{falcon_boot::*,acr_image::ServiceError,registers::RegisterIo};use nv_rs_abi::NvStatus;
struct Loader{metadata:&'static[u8],code:&'static[u8]}
struct Io{state:EngineState,events:Vec<Vec<u64>>,descriptors:Vec<String>,outcome:u32,dmem_status:u32,missing:Option<u64>,missing_clock:bool,register_failure:bool}
impl Io{fn step(&mut self,event:Vec<u64>)->Result<(),()>{let tag=event[0];self.events.push(event);if self.missing==Some(tag){Err(())}else{Ok(())}}}
impl RegisterIo for Io{fn read32(&mut self,offset:u32)->Result<u32,NvStatus>{let v=match offset{4=>0xabcde098,0x108=>256,_=>0};self.events.push(vec![5,offset as u64,v]);Ok(v as u32)}fn write32(&mut self,o:u32,v:u32)->Result<(),NvStatus>{if self.register_failure{return Err(NvStatus(0x40))}self.events.push(vec![4,o as u64,v as u64]);Ok(())}}
impl BootIo for Io{type Unavailable=();type Bootloader=Loader;type Image=u32;type Vm=u32;type Mapping=u64;
 fn engine(&mut self)->&mut EngineState{&mut self.state}
 fn clock_present(&mut self)->Result<bool,()>{if self.missing_clock{Err(())}else{Ok(true)}}
 fn bootloader(&mut self)->ServiceResult<Loader,()>{Ok(Loader{metadata:include_bytes!(METADATA),code:include_bytes!(CODE)})}
 fn metadata(b:&Loader)->&[u8]{b.metadata}fn code(b:&Loader)->&[u8]{b.code}
 fn gate_clock(&mut self)->Result<(),()>{self.step(vec![1])}
 fn reset_hold(&mut self,b:bool)->Result<(),()>{self.step(vec![2,b as u64])}
 fn delay_one_microsecond(&mut self)->Result<(),()>{self.step(vec![3,1])}
 fn create_vm(&mut self)->ServiceResult<u32,()>{self.step(vec![6]).map_err(ServiceError::Unavailable)?;if self.outcome==2{Err(ServiceError::Executed(NvStatus(7)))}else{Ok(7)}}
 fn map_image(&mut self,vm:&mut u32,image:&u32)->ServiceResult<u64,()>{assert_eq!((*vm,*image),(7,9));self.step(vec![7]).map_err(ServiceError::Unavailable)?;if self.outcome==3{Err(ServiceError::Executed(NvStatus(8)))}else{Ok(0x12340000)}}
 fn mapped_address(mapping:&u64)->u64{*mapping}
 fn bind_instance(&mut self,vm:&mut u32,index:u32)->Result<(),()>{assert_eq!(*vm,7);self.step(vec![8,index as u64])}
 fn legacy_dma_setup(&mut self)->Result<(),()>{panic!("unexpected legacy route")}
 fn copy_dmem(&mut self,bytes:&[u8;84])->ServiceResult<NvStatus,()>{self.descriptors.push(bytes.iter().map(|b|format!("{b:02x}")).collect());self.step(vec![9,self.dmem_status as u64]).map_err(ServiceError::Unavailable)?;Ok(NvStatus(self.dmem_status))}
 fn start(&mut self)->Result<(),()>{self.step(vec![10])}
 fn wait_finish(&mut self,ownership:&mut Ownership<u32,u64>)->ServiceResult<NvStatus,()>{let status=if self.outcome==1{0x65}else{0};self.step(vec![11,status]).map_err(ServiceError::Unavailable)?;if status==0{ownership.image=None;ownership.vm=None;self.state.virtual_dma=false;self.state.running=false;}Ok(NvStatus(status as u32))}
}
fn io(privileged:bool,a:bool,b:bool,outcome:u32,dmem_status:u32)->Io{Io{state:EngineState{busy:false,privileged,reset_flag_a:a,reset_flag_b:b,virtual_dma:false,second_mapping:false,running:false},events:vec![],descriptors:vec![],outcome,dmem_status,missing:None,missing_clock:false,register_failure:false}}
fn descriptor()->[u8;84]{let mut d=[0;84];d[0x20..0x24].copy_from_slice(&1u32.to_le_bytes());d[0x40..0x44].copy_from_slice(&0x2f00u32.to_le_bytes());d}
#[test]fn original64_parent_transcripts_status_fields_and_owners(){
'''.replace('METADATA', json.dumps(str(R / 'analysis/sec2-580/11401d8-12.decoded'))).replace('CODE', json.dumps(str(R / 'analysis/sec2-580/11401d8-23.decoded')))
    for r in records:
        outcome = {'success': 0, 'timeout': 1, 'vm_error': 2, 'map_error': 3}[r['outcome']]
        fields = r['fields']
        e = 'vec![' + ','.join('vec![' + ','.join(map(str, event)) + ']' for event in r['events']) + ']'
        descriptor = '[' + ','.join(map(str, bytes.fromhex(r['descriptor']))) + ']'
        actual_fields = [fields[hex(k)] != 0 for k in [0x3A5, 0x3A7, 0x3AA, 0x628, 0x638, 0x3B1]]
        s += '''{let mut owner=Bootstrap::new(io(PRIV,A,B,OUT,DMEM));let mut descriptor=descriptor();let result=owner.launch(&mut descriptor,&9,128);MATCH;assert_eq!(owner.io().events,EVENTS);assert_eq!(descriptor,DESCRIPTOR);let f=&owner.io().state;assert_eq!([f.privileged,f.reset_flag_a,f.reset_flag_b,f.virtual_dma,f.second_mapping,f.running],FIELDS);assert_eq!(owner.ownership().vm.is_some(),VM);assert_eq!(owner.ownership().image.is_some(),MAPPING);assert_eq!(owner.io().descriptors,DESCVEC);assert_eq!(owner.phase(),PHASE);}
'''.replace('PRIV', str(r['privileged']).lower()).replace('DMEM', str(r['dmem_status'])).replace('OUT', str(outcome)).replace('A,', str(r['flag_a']).lower() + ',').replace('B,', str(r['flag_b']).lower() + ',').replace('MATCH', ('assert_eq!(result.unwrap(),Receipt{executed_status:NvStatus(%d),dmem_status:NvStatus(%d)})' % (r['status'], r['dmem_status'])) if outcome in [0, 1] else ('assert_eq!(result,Err(Error::Service(ServiceError::Executed(NvStatus(%d)))))' % r['status'])).replace('EVENTS', e).replace('DESCRIPTOR', descriptor).replace('FIELDS', '[' + ','.join(str(x).lower() for x in actual_fields) + ']').replace('VM', str(r['vm_retained']).lower()).replace('MAPPING', str(outcome in [0, 1] and r['vm_retained']).lower()).replace('DESCVEC', 'vec![' + ','.join(json.dumps(x) + '.to_string()' for x in r['copied_descriptors']) + ']' if r['copied_descriptors'] else 'Vec::<String>::new()').replace('PHASE', 'Phase::Complete' if outcome == 0 else 'Phase::Failed')
    s += '''}
#[test]fn unavailable_children_and_register_failures_quarantine_retained_owners(){
 for missing in [1,2,3,6,7,8,9,10,11]{let mut io=io(true,true,true,0,0);io.missing=Some(missing);let mut owner=Bootstrap::new(io);assert!(owner.launch(&mut descriptor(),&9,128).is_err());assert_eq!(owner.phase(),Phase::Failed);let before=owner.io().events.len();assert_eq!(owner.launch(&mut descriptor(),&9,128),Err(Error::Quarantined));assert_eq!(owner.io().events.len(),before);if missing>=8{assert!(owner.ownership().image.is_some());}if missing==7{assert!(owner.ownership().vm.is_some());assert!(owner.ownership().image.is_none());}let mut recovered=false;owner.with_recovery(|_,_|recovered=true);assert!(recovered);assert_eq!(owner.phase(),Phase::Failed);}
 let mut io=io(false,true,true,0,0);io.register_failure=true;let mut owner=Bootstrap::new(io);assert_eq!(owner.launch(&mut descriptor(),&9,128),Err(Error::Register(NvStatus(0x40))));assert_eq!(owner.phase(),Phase::Failed);assert!(owner.ownership().vm.is_none());
}
'''
    with tempfile.TemporaryDirectory(prefix='nv-falcon-parent-') as d:
        d = Path(d)
        (d / 'test.rs').write_text(s, encoding='utf-8')
        (d / 'Cargo.toml').write_text(
            '[package]\nname="nv-falcon-parent-test"\nversion="0.1.0"\nedition="2024"\n'
            '[dependencies]\nnv-rs-core={path=' + json.dumps(str(R / 'src/nvidia')) + '}\n'
            'nv-rs-abi={path=' + json.dumps(str(R / 'src/common/abi')) + '}\n'
            '[[test]]\nname="parent"\npath="test.rs"\n',
            encoding='utf-8',
        )
        run_cargo_test(find_cargo(), d / 'Cargo.toml')
    print('64 whole-original selected028470 parent cases;9 unavailable children and register failure retention checks')


if __name__ == '__main__':
    main()
