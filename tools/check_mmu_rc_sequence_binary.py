#!/usr/bin/env python3
"""Original instance/GFID channel search with deterministic descriptor/iterator services."""
import hashlib,json,struct,warnings
from _binary_path import resolve_580_binary
from pathlib import Path
warnings.filterwarnings('ignore',category=UserWarning,module='unicorn')
from elftools.elf.elffile import ELFFile
from unicorn import Uc,UC_ARCH_X86,UC_MODE_64,UC_HOOK_CODE
from unicorn.x86_const import *
ROOT=Path(__file__).resolve().parents[1];ARTIFACT=resolve_580_binary(verify=True)
TEXT=0x10000000;DATA=0x30000000;STACK=0x40000000;STUB=0x50000000;STOP=0x60000000
GPU=DATA;RC=DATA+0x10000;FIFO=DATA+0x12000;GR=DATA+0x20000;REQUEST=DATA+0x30000;TIMER=DATA+0x31000;NODES=DATA+0x40000;OBJECTS=DATA+0x42000
names=['_nv053812rm','_nv053822rm','_nv017883rm','_nv017897rm','_nv017885rm','_nv017901rm','_nv017894rm','_nv017882rm','_nv017903rm','_nv017898rm'];hooks={}
with ARTIFACT.open('rb') as stream:
 elf=ELFFile(stream);symbols=list(elf.get_section_by_name('.symtab').iter_symbols());defined={s.name:s for s in symbols};text=bytearray(elf.get_section_by_name('.text').data());ti=elf.get_section_index('.text');functions={name:(defined[name]['st_value'],defined[name]['st_size']) for name in names};undef={}
 for rel in elf.get_section_by_name('.rela.text').iter_relocations():
  offset=rel['r_offset']
  if not any(start<=offset<start+size for start,size in functions.values()):continue
  sym=symbols[rel['r_info_sym']];kind=rel['r_info_type']
  if sym['st_shndx']==ti:target=TEXT+sym['st_value']
  elif sym['st_shndx']=='SHN_UNDEF':target=undef.setdefault(sym.name,STUB+0x100+len(undef)*16);hooks[target]=sym.name
  else:target=STUB+0x8000
  assert kind in (2,4,11)
  value=target+rel['r_addend']-(TEXT+offset) if kind in (2,4) else target+rel['r_addend'];struct.pack_into('<i',text,offset,value)
 for name in ['_nv031390rm', '_nv031482rm', '_nv034063rm', '_nv034062rm', '_nv000333rm', '_nv030544rm', '_nv042693rm', '_nv042701rm', '_nv005245rm', '_nv026836rm', '_nv026835rm', '_nv030608rm', '_nv028131rm', '_nv052705rm', '_nv047868rm', '_nv047869rm', '_nv046745rm', '_nv046747rm']:hooks[TEXT+defined[name]['st_value']]=name



uc=Uc(UC_ARCH_X86,UC_MODE_64)
for base,size in [(TEXT,(len(text)+4095)&~4095),(DATA,0x60000),(STACK,0x20000),(STUB,0x10000),(STOP,4096)]:uc.mem_map(base,size)
uc.mem_write(TEXT,bytes(text));hooks[STUB+0x10]='operation';hooks[STUB+0x20]='translate';hooks[STUB+0x30]='remaining_reset'
def put(addr,value,width=8):uc.mem_write(addr,value.to_bytes(width,'little'))
def get(addr):return struct.unpack('<Q',uc.mem_read(addr,8))[0]
def ret(value):
 sp=uc.reg_read(UC_X86_REG_RSP);addr=get(sp);uc.reg_write(UC_X86_REG_RAX,value);uc.reg_write(UC_X86_REG_RSP,sp+8);uc.reg_write(UC_X86_REG_RIP,addr)
control_error=False;selected=0;events=[];descriptors=[];set_access_calls=0;reset_clear=0;direct_init=[];operation_timeouts=[]
rc_map={0xd334df00:51,0x793ceb02:25}
def hook(emu,address,size,user):
 global selected,set_access_calls
 if address==STOP:emu.emu_stop();return
 if address==TEXT+defined['_nv017883rm']['st_value']:
  caller=get(emu.reg_read(UC_X86_REG_RSP));start,length=functions['_nv053812rm']
  if TEXT+start<=caller<TEXT+start+length:direct_init.append(emu.reg_read(UC_X86_REG_RDI))
 name=hooks.get(address)
 if not name:return
 args=[emu.reg_read(reg) for reg in [UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8,UC_X86_REG_R9]]
 if name=='__x86_indirect_thunk_rax':emu.reg_write(UC_X86_REG_RIP,emu.reg_read(UC_X86_REG_RAX));return
 if name=='_nv031390rm':ret(1)
 elif name=='_nv031482rm':events.append((0 if set_access_calls==0 else 9,0));assert args[1]==(0 if set_access_calls==0 else 1);set_access_calls+=1;ret(0)
 elif name=='_nv034063rm':put(args[4],selected,4);selected=args[3];events.append((1,selected));ret(0x40 if control_error else 0)
 elif name=='_nv034062rm':selected=struct.unpack('<I',emu.mem_read(args[3],4))[0];events.append((3,0));ret(0x55 if control_error else 0)
 elif name=='_nv000333rm':ret(GR)
 elif name=='_nv030544rm':ret(RC)
 elif name=='_nv030608rm':ret(FIFO)
 elif name=='operation':
  timeout=get(emu.reg_read(UC_X86_REG_RSP)+8);operation_timeouts.append(timeout)
  if args[3]==GR+0x1000:events.append((2,args[5]))
  else:
   i=(args[3]-OBJECTS)//0x100;assert 0<=i<len(descriptors);events.append((4,(i<<32)|args[5]))
  ret(0)
 elif name=='_nv042693rm':assert args[0]==RC+0x260;ret(NODES if descriptors else 0)
 elif name=='_nv042701rm':i=(args[1]-NODES)//0x20+1;ret(NODES+i*0x20 if i<len(descriptors) else 0)
 elif name=='_nv005245rm':ret(args[0])
 elif name=='_nv026836rm':ret(args[0]+0x80)
 elif name=='_nv026835rm':ret(descriptors[(args[0]-OBJECTS)//0x100])
 elif name=='translate':
  assert args[2]==0 and args[4]==5
  if args[3] in rc_map:put(args[5],rc_map[args[3]],4);ret(0)
  else:ret(0x57)
 elif name=='_nv028131rm':events.append((6,0));ret(0)
 elif name=='remaining_reset':assert args[3]==1;events.append((7,0));put(args[2],get(args[2])&~reset_clear);ret(0)
 elif name=='_nv052705rm':emu.mem_write(args[0],bytes([args[1]&255])*args[2]);ret(args[0])
 elif name=='_nv047868rm':
  caller=get(emu.reg_read(UC_X86_REG_RSP));start,length=functions['_nv053822rm']
  if TEXT+start<=caller<TEXT+start+length:events.append((10,(args[2]<<32)|0x57))
  else:events.append((8,1<<args[2]))
  ret(0)
 elif name=='_nv046745rm':
  if args[0]==0x4e4:events.append((5,get(REQUEST)&0x38))
  else:raise AssertionError(('unexpected assertion',hex(args[0])))
  ret(0)
 elif name in ['_nv047869rm','_nv046747rm']:ret(0)
 else:raise AssertionError(name)
uc.hook_add(UC_HOOK_CODE,hook)
rows=[]
for control_error in [False,True]:
 for extra in [0,1<<52,1<<58,0xff<<51]:
  for engine_bit in [0,1<<25]:
   for unknown in [0,1<<10,0x38]:
    for alternate in [False,True]:
     for list_kind in range(3):
      requested=(1<<51)|(1<<6)|extra|engine_bit|unknown;reset_clear=unknown if alternate else 0
      descriptors=[0xd334df00,0x793ceb02]+([0xd334df00] if list_kind==1 else [0x12345678] if list_kind==2 else [])
      uc.mem_write(DATA,bytes(0x60000));selected=0;events=[];set_access_calls=0;direct_init=[];operation_timeouts=[]
      put(GPU+0x1fb8,GR+0x2000);put(GR+0x198,GR+0x1000);put(RC+0x100,STUB+0x10);put(RC+0x2c0,STUB+0x30);put(RC+0x170,DATA+0x50000);put(FIFO+0x1b8,STUB+0x20);put(REQUEST,requested)
      for i in range(len(descriptors)):put(NODES+i*0x20,OBJECTS+i*0x100)
      for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:uc.reg_write(reg,0)
      uc.reg_write(UC_X86_REG_RSP,STACK+0x1fff8);put(STACK+0x1fff8,STOP);uc.reg_write(UC_X86_REG_RBP,STACK+0x10000)
      for reg,val in zip([UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8],[GPU,RC,REQUEST,int(alternate),TIMER],strict=True):uc.reg_write(reg,val)
      uc.emu_start(TEXT+functions['_nv053812rm'][0],STOP,count=100000);assert uc.reg_read(UC_X86_REG_RIP)==STOP
      assert set_access_calls==2 and len(direct_init)==2
      assert all(value==TIMER for value in operation_timeouts)
      rows.append({'control_error':control_error,'requested':requested,'alternate':alternate,'descriptors':descriptors.copy(),'reset_clear':reset_clear,'processed':get(direct_init[0]),'remaining':get(REQUEST),'unhandled':get(direct_init[1]),'events':events.copy(),'operation_timeout_arguments':operation_timeouts.copy()})
report={'passed':True,'artifact_sha256':hashlib.sha256(ARTIFACT.read_bytes()).hexdigest(),'cases':rows,'scope':'Complete original053812 and053822 with actual original61-bit primitives executed. Global access, GR selection, RC+100 operations, actual list iterator/resource getter, column5 translation and bit6 channel service are mocked. Alternate reset clears declared input bits in fixture. Not real HAL/reset completion; failure stopping/retention is separately tested in Rust.'}
(ROOT/'reports/mmu-rc-sequence-binary.json').write_text(json.dumps(report,indent=2)+'\n')
lines=['// Original053812/053822 and61-bit primitive instruction observations.','pub type Vector = (bool, u64, bool, [u32; 3], usize, u64, u64, u64, u64, &\'static [(u8, u64)]);','#[rustfmt::skip]','pub const VECTORS: &[Vector] = &[']
for row in rows:
 descriptors=row['descriptors']+[0]*(3-len(row['descriptors']));events='&['+','.join('(%d,%d)'%tuple(e) for e in row['events'])+']'
 lines.append('(%s,%d,%s,%s,%d,%d,%d,%d,%d,%s),'%(str(row['control_error']).lower(),row['requested'],str(row['alternate']).lower(),str(descriptors),len(row['descriptors']),row['reset_clear'],row['processed'],row['remaining'],row['unhandled'],events))
lines[1]="pub type Vector = (\n    bool,\n    u64,\n    bool,\n    [u32; 3],\n    usize,\n    u64,\n    u64,\n    u64,\n    u64,\n    &'static [(u8, u64)],\n);"
lines.append('];');(ROOT/'src/nvidia/src/mmu/mmu_rc_sequence_vectors.rs').write_text('\n'.join(lines)+'\n');print(len(rows),'original complete MMU RC issue-sequence cases passed')
