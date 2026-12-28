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
GPU=DATA;FIFO=DATA+0x10000;KF=DATA+0x14000;RC=DATA+0x16000;ENGINE=DATA+0x18000;DEVICE=DATA+0x1a000;GROUPS=DATA+0x20000;KERNELS=DATA+0x30000;USERS=DATA+0x40000;TABLE=DATA+0x50000;REFS=DATA+0x52000;DESCS=DATA+0x60000
names=['_nv028131rm','_nv028060rm','_nv028132rm','_nv027719rm','_nv028125rm','_nv039864rm','_nv040361rm','_nv021457rm','_nv021443rm','_nv021390rm','_nv012953rm','_nv013344rm','_nv040815rm'];hooks={}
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
 for name in ['_nv030608rm', '_nv031390rm', '_nv031448rm', '_nv028266rm', '_nv019351rm', '_nv039989rm', '_nv019564rm', '_nv005245rm', '_nv019368rm', '_nv053912rm', '_nv043255rm', '_nv021450rm', '_nv059509rm', '_nv059505rm', '_nv037739rm', '_nv049819rm', '_nv040209rm', '_nv043721rm', '_nv043705rm', '_nv047869rm', '_nv046745rm', '_nv046747rm', '_nv047868rm']:hooks[TEXT+defined[name]['st_value']]=name



uc=Uc(UC_ARCH_X86,UC_MODE_64)
for base,size in [(TEXT,(len(text)+4095)&~4095),(DATA,0x90000),(STACK,0x20000),(STUB,0x10000),(STOP,4096)]:uc.mem_map(base,size)
uc.mem_write(TEXT,bytes(text));hooks[STUB+0x10]='engine_owner'
def put(address,value,width=8):uc.mem_write(address,value.to_bytes(width,'little'))
def get(address,width=8):return int.from_bytes(uc.mem_read(address,width),'little')
def ret(value):
 sp=uc.reg_read(UC_X86_REG_RSP);addr=get(sp);uc.reg_write(UC_X86_REG_RAX,value);uc.reg_write(UC_X86_REG_RSP,sp+8);uc.reg_write(UC_X86_REG_RIP,addr)
failure_kind=0;events=[];messages=[];cursors={};managed=[False,False];gpu_index=0;wait_status=0;wait_group=0;memdescs={}

def group_index(pointer):assert pointer in [GROUPS,GROUPS+0x1000];return (pointer-GROUPS)//0x1000
def hook(emu,address,size,user):
 global wait_group
 if address==STOP:emu.emu_stop();return
 name=hooks.get(address)
 if not name:return
 args=[emu.reg_read(reg) for reg in [UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8,UC_X86_REG_R9]]
 if name=='__x86_indirect_thunk_rax':emu.reg_write(UC_X86_REG_RIP,emu.reg_read(UC_X86_REG_RAX));return
 if name=='_nv030608rm':ret(KF)
 elif name=='_nv031390rm':ret(0)
 elif name=='_nv031448rm':ret(gpu_index)
 elif name=='_nv028266rm':events.append((0,group_index(args[2]),args[3],args[4]));ret(0x55 if failure_kind==1 else 0)
 elif name in ['_nv019351rm','_nv039989rm']:
  scope=1 if name=='_nv019351rm' else 2;cursors[scope]=0;put(args[0]+0xe8,scope);ret(0)
 elif name=='_nv019564rm':
  scope=args[0];i=cursors[scope]
  if i==2:ret(0)
  else:
   ref=REFS+scope*0x100+i*0x20;put(ref+8,(USERS+i*0x1000) if scope==1 else(KERNELS+i*0x3000));put(args[1]+0x100,ref);cursors[scope]=i+1;ret(1)
 elif name=='_nv005245rm':ret(args[0])
 elif name=='_nv019368rm':i=(args[1]-KERNELS-0x800)//0x3000;assert i in [0,1];events.append((2,i,args[2],args[3]));ret(0x55 if failure_kind==2 else 0)
 elif name=='_nv053912rm':events.append((1,args[3],args[4],0));ret(0)
 elif name=='_nv043255rm':i=args[1]-3;assert i in [0,1];pointer=DESCS+0x5000+i;put(pointer,int(managed[i]),1);ret(pointer)
 elif name=='engine_owner':ret(ENGINE+0x2000)
 elif name=='_nv021450rm':
  raw=bytes(emu.mem_read(args[1],120));header=int.from_bytes(raw[:2],'little');op=raw[4];messages.append(raw.hex());events.append((3,header,op,0))
  if header==0xa04 and op in [10,11]:
   wait_group=group_index(get(args[1]+104));assert get(args[1]+96)==TEXT+defined['_nv012955rm']['st_value']
  ret(0x55 if (failure_kind,op) in [(3,10),(4,4),(5,12)] else 0)
 elif name=='_nv059509rm':events.append((4,0,0,0));ret(0)
 elif name=='_nv059505rm':events.append((5,0,0,0));ret(wait_status)
 elif name=='_nv037739rm':events.append((6,0,0,0));put(GROUPS+wait_group*0x1000+0x238,3,4);ret(0)
 elif name=='_nv049819rm':events.append((7,0,0,0));ret(0)
 elif name=='_nv040209rm':i=(args[2]-KERNELS-0x1000)//0x3000;assert i in [0,1] and args[3]==1;put(args[4],DESCS+i*0x100);ret(0)
 elif name=='_nv043721rm':assert args[1:3]==[1,0];ret(memdescs[args[0]][0])
 elif name=='_nv043705rm':ret(memdescs[args[0]][1])
 elif name in ['_nv047869rm','_nv046745rm','_nv046747rm','_nv047868rm']:ret(0)
 else:raise AssertionError(name)
uc.hook_add(UC_HOOK_CODE,hook)
rows=[]
for failure_kind in range(6):
 for managed0 in [False,True]:
  for managed1 in [False,True]:
   for skip in [False,True]:
    for wait_status in [0,0x65]:
     for gpu_index in [0,1]:
      uc.mem_write(DATA,bytes(0x90000));events=[];messages=[];cursors={};managed=[managed0,managed1];memdescs={}
      put(GPU+0x2100,RC);put(GPU+0x52f3,1,1);put(GPU+0x4ddf,int(skip),1);put(RC+0x289,0 if skip else 1,1)
      put(FIFO+0x860,ENGINE);put(FIFO+0x368,TEXT+defined['_nv027719rm']['st_value']);put(FIFO+0x2c8,TEXT+defined['_nv028125rm']['st_value']);put(ENGINE+0x128,DEVICE);put(DEVICE+0xe0,GPU);put(ENGINE+0x148,STUB+0x10);put(ENGINE+0x2000+0x610,DATA+0x70000)
      for i in range(2):
       group=GROUPS+i*0x1000;kernel=KERNELS+i*0x3000;fifo_channel=kernel+0x800;physical=kernel+0x1000
       put(group+0x128,2+i,4);put(group+0x12c,3+i,4);put(group+0x134,4+i,4);put(group+0x190,1,1);put(group+0x22c,6+i,4);put(group+0x230,5+i,4);put(group+0x238,1,4)
       put(kernel+0x260,fifo_channel);put(kernel+0x140,DATA+0x54000);put(DATA+0x54000+0x48,TABLE);put(TABLE,DATA+0x55000);put(TABLE+24,DATA+0x56000)
       put(fifo_channel+0x110,DATA+0x54000);put(fifo_channel+0x398,group);put(fifo_channel+0x470,physical);put(fifo_channel+0x378+gpu_index*4,0x13,4);put(fifo_channel+0x3d8+gpu_index*4,2,4);put(fifo_channel+0x408+gpu_index*8,107+i*2);put(fifo_channel+0x448+gpu_index*4,1,4)
       put(physical+0x274,7+i*2,4);put(physical+0x3c4,1,4);put(physical+0x3c0,2,4);put(physical+0x310+gpu_index*8,DESCS+0x1000+i*0x100);put(physical+0x3a4,7,4);put(physical+0x3a8,8,4)
       memdescs[DESCS+i*0x100]=(0x12345000,1);put(DESCS+i*0x100+0x7c,0,4);memdescs[DESCS+0x1000+i*0x100]=(0x23456000,1);put(DESCS+0x1000+i*0x100+0x7c,1,4)
      put(RC+0x178,KERNELS+0x800)
      for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:uc.reg_write(reg,0)
      uc.reg_write(UC_X86_REG_RSP,STACK+0x1fff8);put(STACK+0x1fff8,STOP);uc.reg_write(UC_X86_REG_RBP,STACK+0x10000)
      for reg,val in zip([UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX],[GPU,FIFO,DATA+0x80000,KERNELS],strict=True):uc.reg_write(reg,val)
      uc.emu_start(TEXT+functions['_nv028131rm'][0],STOP,count=30000);assert uc.reg_read(UC_X86_REG_RIP)==STOP
      status=uc.reg_read(UC_X86_REG_RAX)&0xffffffff;assert status==0
      state=[(get(KERNELS+i*0x3000+0x800+0x378+gpu_index*4,4),get(KERNELS+i*0x3000+0x800+0x3d8+gpu_index*4,4))for i in range(2)]
      scheduler=[(get(GROUPS+i*0x1000+0x234,4),get(GROUPS+i*0x1000+0x238,4))for i in range(2)]
      users=[get(USERS+i*0x1000+0x4c0,1)for i in range(2)];assert users==[1,1]
      rows.append({'failure_kind':failure_kind,'managed':managed.copy(),'skip':skip,'timeout_status':wait_status,'gpu_index':gpu_index,'status':status,'member_state':state,'scheduler':scheduler,'users':users,'events':events.copy(),'messages':messages.copy(),'strict_resume_error':managed1 and (not managed0 or failure_kind==3) and not skip})
report={'passed':True,'artifact_sha256':hashlib.sha256(ARTIFACT.read_bytes()).hexdigest(),'cases':rows,'scope':'Whole original028131/028060 with selected027719/028125, forced state028132, real policy040361/039864 and scheduling021457/021443/021390/012953/013344/040815. Resource-server iterator/cast, direct group-use, PDB rewrite, policy map, AT_GPU descriptors, scheduler submission/reply/timeout and MMIO are mocks. Actual two-GPU lane projections and messages recorded; no real channel/reset execution. Original outer ignores executed helper errors; Rust records those statuses while preserving outer issue return. Missing services remain unavailable, not executed failures.'}
(ROOT/'reports/group-recovery-binary.json').write_text(json.dumps(report,indent=2)+'\n')
lines=['// Original whole group orchestration; explicit service mocks in report.','pub type Vector = (u8, [bool; 2], bool, u32, bool, [(u32, u32); 2], [(u32, u32); 2], &\'static [(u8, u64, u64, u64)]);','#[rustfmt::skip]','pub const VECTORS: &[Vector] = &[']
for row in rows:
 events='&['+','.join('(%d,%d,%d,%d)'%tuple(e)for e in row['events'])+']'
 state='['+','.join('(%d,%d)'%tuple(x)for x in row['member_state'])+']';scheduler='['+','.join('(%d,%d)'%tuple(x)for x in row['scheduler'])+']'
 lines.append('(%d,[%s],%s,%d,%s,%s,%s,%s),'%(row['failure_kind'],','.join(str(x).lower()for x in row['managed']),str(row['skip']).lower(),row['timeout_status'],str(row['strict_resume_error']).lower(),state,scheduler,events))
lines+= ['];','pub type MessageVector = ([u8; 120], bool);','#[rustfmt::skip]','pub const MESSAGES: &[MessageVector] = &[']
seen=set()
for row in rows:
 for raw in row['messages']:
  bytes_=bytearray.fromhex(raw);completion=any(bytes_[96:112]);bytes_[96:112]=bytes(16);key=(bytes(bytes_),completion)
  if key in seen:continue
  seen.add(key);lines.append('(%s,%s),'%(str(list(bytes_)),str(completion).lower()))
lines[1]="pub type Vector = (\n    u8,\n    [bool; 2],\n    bool,\n    u32,\n    bool,\n    [(u32, u32); 2],\n    [(u32, u32); 2],\n    &'static [(u8, u64, u64, u64)],\n);"
lines.append('];');(ROOT/'src/nvidia/src/mmu/group_recovery_vectors.rs').write_text('\n'.join(lines)+'\n');print(len(rows),'original whole group recovery cases;',len(seen),'unique message byte fixtures passed')
