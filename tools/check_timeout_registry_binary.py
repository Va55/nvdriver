#!/usr/bin/env python3
"""Execute whole closed580059508/059485 with scripted registry/log/assert.
No kernel load, physical GPU access or NBSI fallback implementation is implied.
"""
import argparse, hashlib, itertools, json, struct, warnings
from _binary_path import resolve_580_binary
from pathlib import Path
warnings.filterwarnings('ignore',category=UserWarning,module='unicorn')
from elftools.elf.elffile import ELFFile
from unicorn import Uc, UC_ARCH_X86, UC_MODE_64, UC_HOOK_CODE
from unicorn.x86_const import *
p=argparse.ArgumentParser();p.add_argument('--check',action='store_true');a=p.parse_args()
R=Path(__file__).resolve().parents[1]
P=resolve_580_binary()
EXPECTED='5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b'
assert hashlib.sha256(P.read_bytes()).hexdigest()==EXPECTED
TEXT=0x10000000;GLOBAL=0x20000000;GPU=0x30000000;STACK=0x40000000;STOP=0x50000000;RODATA=0x60000000;DATA=GPU+0x1e08
NAMES=['_nv059508rm','_nv059485rm']
with P.open('rb') as f:
 e=ELFFile(f);symbols=list(e.get_section_by_name('.symtab').iter_symbols());d={s.name:s for s in symbols};text=bytearray(e.get_section_by_name('.text').data());ro=e.get_section_by_name('.rodata').data();ti=e.get_section_index('.text');ri=e.get_section_index('.rodata');spans=[(d[n]['st_value'],d[n]['st_size']) for n in NAMES]
 for rel in e.get_section_by_name('.rela.text').iter_relocations():
  off=rel['r_offset']
  if not any(x<=off<x+z for x,z in spans):continue
  s=symbols[rel['r_info_sym']];kind=rel['r_info_type']
  if s['st_shndx']==ti:target=TEXT+s['st_value']
  elif s['st_shndx']==ri:target=RODATA+s['st_value']
  else:assert s.name=='_nv059471rm';target=GLOBAL+s['st_value']
  assert kind in (2,11)
  value=target+rel['r_addend']-(TEXT+off) if kind==2 else target+rel['r_addend']
  struct.pack_into('<i',text,off,value)
 DB=GLOBAL+d['_nv059471rm']['st_value']
u=Uc(UC_ARCH_X86,UC_MODE_64)
for address,size in [(TEXT,(len(text)+4095)&~4095),(GLOBAL,0x10000),(GPU,0x20000),(STACK,0x10000),(STOP,4096),(RODATA,(len(ro)+4095)&~4095)]:u.mem_map(address,size)
u.mem_write(TEXT,bytes(text));u.mem_write(RODATA,ro)
def w32(p,v):u.mem_write(p,struct.pack('<I',v&0xffffffff))
def w64(p,v):u.mem_write(p,struct.pack('<Q',v))
def r32(p):return struct.unpack('<I',u.mem_read(p,4))[0]
def r64(p):return struct.unpack('<Q',u.mem_read(p,8))[0]
def cstring(p):
 result=bytearray()
 for i in range(100):
  c=bytes(u.mem_read(p+i,1))
  if c==b'\0':return result.decode()
  result.extend(c)
 raise AssertionError('unterminated registry key')
KEYS=['RmOverrideInternalTimeoutsMs','RmDefaultTimeout','RmDefaultTimeoutFlags','RmThreadStateSetupFlags']
trace=[];reads=[];mutate=False;keys_seen=set()
def ret(v):
 sp=u.reg_read(UC_X86_REG_RSP);pc=r64(sp);u.reg_write(UC_X86_REG_RSP,sp+8);u.reg_write(UC_X86_REG_RAX,v);u.reg_write(UC_X86_REG_RIP,pc)
def on_code(emu,pc,size,user):
 if pc==STOP:emu.emu_stop();return
 if pc==TEXT+d['_nv049786rm']['st_value']:
  assert emu.reg_read(UC_X86_REG_RDI)==GPU
  key=cstring(emu.reg_read(UC_X86_REG_RSI));assert key in KEYS;keys_seen.add(key);k=KEYS.index(key);status,value=reads[k];trace.append([0,k,status,value]);w32(emu.reg_read(UC_X86_REG_RDX),value);ret(status)
 elif pc==TEXT+d['_nv047869rm']['st_value']:
  message=emu.reg_read(UC_X86_REG_RSI)&0xffffffff;value=emu.reg_read(UC_X86_REG_RDX)&0xffffffff
  if message==0x1321100:trace.append([2,value,emu.reg_read(UC_X86_REG_RCX)&0xffffffff,0])
  else:
   code={0x951000:0,0xae1000:1,0xb00000:2,0xb41000:4}[message];trace.append([1,code,value if code in (0,1,4) else 0,0])
  ret(0)
 elif pc==TEXT+d['_nv046745rm']['st_value']:
  assert emu.reg_read(UC_X86_REG_RDI)==0xb0;trace.append([1,3,0,0])
  if mutate:w32(DATA+0xc,0x77)
  ret(0)
u.hook_add(UC_HOOK_CODE,on_code)
def call(name,params):
 for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:u.reg_write(reg,0)
 for reg,val in zip([UC_X86_REG_RDI,UC_X86_REG_RSI],params,strict=False):u.reg_write(reg,val)
 w64(STACK+0xff00,STOP);u.reg_write(UC_X86_REG_RSP,STACK+0xff00);u.reg_write(UC_X86_REG_RBP,STACK+0x8000);u.emu_start(TEXT+d[name]['st_value'],STOP,count=2000);assert u.reg_read(UC_X86_REG_RIP)==STOP
first=list(itertools.product([0,0x57,0xffff],[0,1,0x80000000,0x80000001,0x80418937,0x80418938,0x80ffffff,0x7fffffff,0xffffffff]))
second=[(0,0),(0,1),(0,4294967),(0,4294968),(0,0xffffffff),(0x57,55)]
flags=list(itertools.product([0,0x57],[0,4,8,16,0xffffffff]))
rows=[]
for v,(one,two,three) in enumerate(itertools.product(first,second,flags)):
 reads=[one,two,three,([0,0x57,0xffff][v%3],(v*0x1234567)&0xffffffff)];mutate=bool(v&1);trace=[];u.mem_write(GPU,bytes(0x20000));u.mem_write(DATA,bytes([v&1,(v>>1)&1]));w32(DATA+4,0x1234);w32(DATA+8,0x5678);w32(DATA+0xc,0x20);w32(DATA+0x10,99);w64(DATA+0x18,GPU);w32(GPU+0x1e28,0xabcd);w32(DB,0x87)
 call('_nv059508rm',[DATA,GPU]);call('_nv059485rm',[GPU])
 observed=list(u.mem_read(DATA,2))+[r32(DATA+4),r32(DATA+8),r32(DATA+0xc),r32(DATA+0x10),int(r64(DATA+0x18)==GPU),r32(GPU+0x1e28),r32(DB)]
 rows.append((v,reads,observed,trace))
assert keys_seen==set(KEYS)
fixture='// Whole original059508/059485; scripted registry, logger and assertion.\n'
fixture+='pub const CASES: &[Case] = &[\n'
for v,inputs,expected,events in rows:
 fixture+=f'    Case {{ variant: {v}, reads: '+str([list(x) for x in inputs])+', expected: '+str(expected)+', events: &'+str(events)+' },\n'
fixture+='];\n'
report={'passed':True,'cases':len(rows),'whole_original_functions':NAMES,'artifact_sha256':EXPECTED,'vectors_sha256':hashlib.sha256(fixture.encode()).hexdigest(),'keys_verified_from_original_relocations':KEYS,'rea_source_evidence':'reports/timer-timeout-provenance.json','scope':'Whole original059508/059485 instruction execution with scripted registry DWORD results, logger/assertion boundaries and optional assertion-side flag mutation. No actual registry/NBSI provider, hardware access or initialized GPU graph claim.'}
for path,value in [(R/'src/nvidia/src/gpu/timeout/config/registry/vectors.rs',fixture),(R/'reports/timeout-registry-binary.json',json.dumps(report,indent=2)+'\n')]:
 if a.check:assert path.read_text()==value,str(path)+' differs'
 else:path.write_text(value)
print(json.dumps(report,indent=2))
