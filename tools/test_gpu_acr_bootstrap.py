#!/usr/bin/env python3
"""Original IMEM instruction transcripts + real production packaging state tests."""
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
    rows = json.loads((R / 'reports/gpu-falcon-imem-oracle.json').read_text(encoding='utf-8'))['cases']
    s = '''use nv_rs_core::gpu::{falcon_imem::*,registers::RegisterIo};use nv_rs_abi::NvStatus;
struct Io{events:Vec<(u32,u32)>,fail:Option<usize>}
impl RegisterIo for Io{fn read32(&mut self,_:u32)->Result<u32,NvStatus>{panic!("unexpected read")}fn write32(&mut self,o:u32,v:u32)->Result<(),NvStatus>{if self.fail==Some(self.events.len()){return Err(NvStatus(0x40))}self.events.push((o,v));Ok(())}}
#[test]fn original96_imem_transcripts_and_error_progress(){let source:Vec<u8>=(0..2048).map(|i|((i*37+3)&255)as u8).collect();
'''
    for r in rows:
        events = str([tuple(v) for v in r['writes']])
        s += '''{let mut io=Io{events:vec![],fail:None};let t=Transfer{destination:DEST,bytes:SIZE,secure:SEC,tag:TAG,port:PORT};let expected:&[(u32,u32)]=&EVENTS;assert_eq!(load(&mut io,&source,t,10000),Ok(expected.len()as u32));assert_eq!(io.events,expected);for fail in [0,1,expected.len()-1]{let mut io=Io{events:vec![],fail:Some(fail)};assert_eq!(load(&mut io,&source,t,10000),Err(Error::Transport{status:NvStatus(0x40),writes_completed:fail as u32}));assert_eq!(&io.events,&expected[..fail]);}}
'''.replace('DEST', str(r['destination'])).replace('SIZE', str(r['bytes'])).replace('SEC', str(r['secure'])).replace('TAG', str(r['tag'])).replace('PORT', str(r['port'])).replace('EVENTS', events)
    s += '''let mut io=Io{events:vec![],fail:None};let t=Transfer{destination:0,bytes:512,secure:0,tag:0,port:0};assert_eq!(load(&mut io,&source,t,127),Err(Error::Budget));assert_eq!(load(&mut io,&source,Transfer{destination:1,..t},1000),Err(Error::Unaligned));assert_eq!(load(&mut io,&source[..2],t,1000),Err(Error::Bounds));assert!(io.events.is_empty());}
'''
    s += '''
#[test]fn actual_packaging_order_partial_copy_and_failed_unmap_are_retained(){
use nv_rs_core::gpu::acr_image::{self,Image,Request,ServiceError,VramIo};
struct Vram{events:Vec<u32>,bytes:Vec<u8>,fail:Option<u32>}
impl Vram{fn step(&mut self,n:u32)->Result<(),ServiceError<()>>{self.events.push(n);if self.fail==Some(n){Err(ServiceError::Unavailable(()))}else{Ok(())}}}
impl VramIo for Vram{type Allocation=u32;type Mapping=u32;type Unavailable=();
fn create(&mut self,r:Request)->Result<u32,ServiceError<()>>{assert_eq!(r,Request{bytes:512,alignment:256,contiguous:true,cache_type:1,flags:0,usage:0x82});self.step(1)?;Ok(7)}
fn allocate(&mut self,a:&mut u32)->Result<(),ServiceError<()>>{assert_eq!(*a,7);self.step(2)}
fn map_cpu(&mut self,a:&mut u32)->Result<u32,ServiceError<()>>{assert_eq!(*a,7);self.step(3)?;Ok(9)}
fn copy(&mut self,m:&mut u32,b:&[u8])->Result<(),ServiceError<()>>{assert_eq!(*m,9);self.bytes.extend_from_slice(b);self.step(4)}
fn unmap_cpu(&mut self,a:&mut u32,m:&mut u32,f:u32)->Result<(),ServiceError<()>>{assert_eq!((*a,*m,f),(7,9,16));self.step(5)}
fn release(&mut self,a:&mut u32)->Result<(),ServiceError<()>>{assert_eq!(*a,7);self.step(6)}}
let mut source=[0xa5;512];source[..257].fill(0x31);
for fail in [None,Some(1),Some(2),Some(3),Some(4),Some(5)]{
 let mut io=Vram{events:vec![],bytes:vec![],fail};let result=Image::prepare(&mut io,257,&source);
 let mut owner=match result{Ok(owner)=>{assert!(fail.is_none());assert_eq!(owner.bytes(),512);assert_eq!(owner.allocation(),Some(&7));assert_eq!(io.bytes,source);assert_eq!(io.events,[1,2,3,4,5]);owner},Err(f)=>{assert!(fail.is_some());assert_eq!(f.error,acr_image::Error::Service(ServiceError::Unavailable(())));assert!(f.retained.allocation().is_none());f.retained}};
 io.fail=None;owner.close(&mut io).unwrap();assert!(owner.allocation().is_none());
 if fail==Some(4)||fail==Some(5){assert_eq!(&io.events[io.events.len()-2..],&[5,6]);}
}
let mut io=Vram{events:vec![],bytes:vec![],fail:None};let f=Image::prepare(&mut io,257,&source[..511]).err().unwrap();assert_eq!(f.error,acr_image::Error::Padding);assert!(io.events.is_empty());
}
'''
    s += '\n#[test]fn actual580_sec2_bootloader_metadata_placement(){let metadata=include_bytes!(' + json.dumps(str(R / 'analysis/sec2-580/11401d8-12.decoded')) + ');let code=include_bytes!(' + json.dumps(str(R / 'analysis/sec2-580/11401d8-23.decoded')) + ');for pages in [2,128,256,511]{let(t,entry)=bootloader_transfer(metadata,code,pages|0x80000000).unwrap();assert_eq!(entry,0xfd00);assert_eq!(t.destination,(pages-2)*256);assert_eq!(t.bytes,512);assert_eq!(t.tag,0xfd00);assert_eq!(t.port,0);}assert_eq!(bootloader_transfer(metadata,code,1),Err(Error::Bounds));assert_eq!(bootloader_transfer(metadata,&code[..511],256),Err(Error::Bounds));}\n'
    s += '\n#[test]fn original016953_framebuffer_region_requests_and_swap(){use nv_rs_core::gpu::acr_image::*;struct Backend{expected:Vec<Request>,next:usize,released:Vec<u32>}impl VramIo for Backend{type Allocation=u32;type Mapping=();type Unavailable=();fn create(&mut self,r:Request)->Result<u32,ServiceError<()>>{assert_eq!(r,self.expected[self.next]);self.next+=1;Ok(r.usage)}fn allocate(&mut self,_:&mut u32)->Result<(),ServiceError<()>>{Ok(())}fn map_cpu(&mut self,_:&mut u32)->Result<(),ServiceError<()>>{panic!("region allocation must not CPU-map")}fn copy(&mut self,_:&mut(),_:&[u8])->Result<(),ServiceError<()>>{unreachable!()}fn unmap_cpu(&mut self,_:&mut u32,_:&mut(),_:u32)->Result<(),ServiceError<()>>{unreachable!()}fn release(&mut self,a:&mut u32)->Result<(),ServiceError<()>>{self.released.push(*a);Ok(())}}'
    for r in json.loads((R / 'reports/gpu-acr-region-allocate-oracle.json').read_text(encoding='utf-8'))['cases']:
        if r['system_primary']:
            continue
        requests = []
        for i, event in enumerate(r['events']):
            if event[0] == 'create':
                usage = r['events'][i + 1][1]
                requests.append('Request{bytes:%d,alignment:%d,contiguous:%s,cache_type:%d,flags:%d,usage:%d}' % (event[1], event[2], str(event[3] != 0).lower(), event[5], event[6], usage))
        s += '{{let mut io=Backend{{expected:vec![{}],next:0,released:vec![]}};let mut region=Region::allocate_framebuffer(&mut io,RegionSpec{{bytes:{},alignment:{},shadow:{},backup:{}}}).unwrap_or_else(|_|panic!("valid owned region"));assert_eq!(region.bytes(),0x20000);assert_eq!(region.primary(),Some(&{}));assert_eq!(region.shadow(),{});assert_eq!(io.next,io.expected.len());region.close(&mut io).unwrap();assert!(region.primary().is_none());assert_eq!(io.released.len(),io.expected.len());}}'.format(','.join(requests), r['declared'], r['alignment'], str(r['shadow']).lower(), str(r['backup']).lower(), 0x18 if r['backup'] else 0x16, 'Some(&0x17)' if r['shadow'] else 'None')
    s += '}\n'
    with tempfile.TemporaryDirectory(prefix='nv-acr-bootstrap-') as d:
        d = Path(d)
        (d / 'test.rs').write_text(s, encoding='utf-8')
        (d / 'Cargo.toml').write_text(
            '[package]\nname="nv-acr-bootstrap-test"\nversion="0.1.0"\nedition="2024"\n'
            '[dependencies]\nnv-rs-core={path=' + json.dumps(str(R / 'src/nvidia')) + '}\n'
            'nv-rs-abi={path=' + json.dumps(str(R / 'src/common/abi')) + '}\n'
            '[[test]]\nname="bootstrap"\npath="test.rs"\n',
            encoding='utf-8',
        )
        run_cargo_test(find_cargo(), d / 'Cargo.toml')
    print('96 original IMEM transcripts;288 injected MMIO failures;6 packaging transaction/retention cases')


if __name__ == '__main__':
    main()
