#!/usr/bin/env python3
"""Original engine-info instructions in isolated Unicorn with initialized fixture tables."""
import hashlib,json,struct,warnings
from _binary_path import resolve_580_binary
from pathlib import Path
warnings.filterwarnings('ignore',category=UserWarning,module='unicorn')
from elftools.elf.elffile import ELFFile
from unicorn import Uc,UC_ARCH_X86,UC_MODE_64,UC_HOOK_CODE
from unicorn.x86_const import *
R=Path(__file__).resolve().parents[1];P=resolve_580_binary()
TEXT=0x10000000;RO=0x20000000;DATA=0x30000000;STACK=0x40000000;STUB=0x50000000;STOP=0x60000000
names=['_nv040255rm','_nv040256rm','_nv040300rm','_nv040329rm','_nv027812rm','_nv028098rm','_nv031279rm','_nv031280rm','_nv027765rm'];hooks={};max_subcontexts=8
with P.open('rb') as f:
 e=ELFFile(f);symbols=list(e.get_section_by_name('.symtab').iter_symbols());defined={s.name:s for s in symbols};text=bytearray(e.get_section_by_name('.text').data());ro=e.get_section_by_name('.rodata').data();ti=e.get_section_index('.text');ri=e.get_section_index('.rodata');functions={n:(defined[n]['st_value'],defined[n]['st_size']) for n in names};undef={}
 for r in e.get_section_by_name('.rela.text').iter_relocations():
  off=r['r_offset']
  if not any(a<=off<a+size for a,size in functions.values()):continue
  s=symbols[r['r_info_sym']]
  if s['st_shndx']==ti:target=TEXT+s['st_value']
  elif s['st_shndx']==ri:target=RO+s['st_value']
  elif s['st_shndx']=='SHN_UNDEF':target=undef.setdefault(s.name,STUB+0x100+len(undef)*16);hooks[target]=s.name
  else:raise AssertionError((s.name,s['st_shndx']))
  kind=r['r_info_type'];assert kind in [2,4,11];value=target+r['r_addend']-(TEXT+off) if kind in [2,4] else target+r['r_addend'];struct.pack_into('<i',text,off,value)
 for name in ['_nv047869rm','_nv046745rm','_nv046747rm','_nv017883rm','_nv017901rm','_nv017897rm']:hooks[TEXT+defined[name]['st_value']]=name
uc=Uc(UC_ARCH_X86,UC_MODE_64)
for base,blob in [(TEXT,text),(RO,ro)]:uc.mem_map(base,(len(blob)+4095)&~4095);uc.mem_write(base,bytes(blob))
uc.mem_map(DATA,0x60000);uc.mem_map(STACK,0x10000);uc.mem_map(STUB,0x10000);uc.mem_map(STOP,4096);hooks[STUB+0x10]='max_subcontexts'
def ret(value):
 sp=uc.reg_read(UC_X86_REG_RSP);addr=struct.unpack('<Q',uc.mem_read(sp,8))[0];uc.reg_write(UC_X86_REG_RAX,value);uc.reg_write(UC_X86_REG_RSP,sp+8);uc.reg_write(UC_X86_REG_RIP,addr)
def code(emu,addr,size,user):
 name=hooks.get(addr)
 if not name:return
 if name.startswith('__x86_indirect_thunk_'):reg={'rax':UC_X86_REG_RAX,'r9':UC_X86_REG_R9}[name.rsplit('_',1)[1]];emu.reg_write(UC_X86_REG_RIP,emu.reg_read(reg));return
 if name=='max_subcontexts':ret(max_subcontexts)
 elif name=='_nv017883rm':emu.mem_write(emu.reg_read(UC_X86_REG_RDI),bytes(64));ret(0)
 elif name in ['_nv017901rm','_nv017897rm']:
  base=emu.reg_read(UC_X86_REG_RDI);bit=emu.reg_read(UC_X86_REG_RDX);assert bit<512;offset=bit//8;value=emu.mem_read(base+offset,1)[0];mask=1<<(bit%8)
  if name=='_nv017897rm':emu.mem_write(base+offset,bytes([value|mask]));ret(0)
  else:ret(int(bool(value&mask)))
 elif name in ['_nv047869rm','_nv046745rm','_nv046747rm']:ret(0)
 else:raise AssertionError(name)
uc.hook_add(UC_HOOK_CODE,code)
records=[]
for index,desc in enumerate([0xd334df00,0x793ceb02,0x95a6f500]):
 words=[0x1000+index*0x100+col for col in range(21)];words[0]=desc;words[1]=[0,2,0xffffffff][index];words[3]=[2,3,3][index];words[4]=[0x80,0x10,0xffffffff][index];words[12]=int(index!=2);words[16:20]=[[0,1,0x20,0x21],[1,0,0x21,0],[1,0,0x21,0]][index];words[20]=[2,1,1][index];name=['GRAPHICS','CE2','SOFTWARE'][index].encode().ljust(16,b'\0');records.append(struct.pack('<21I',*words)+name)
fixture=b''.join(records);uc.mem_write(DATA+0x20000,fixture);uc.mem_write(DATA+0x10000+0x340,struct.pack('<I',3));uc.mem_write(DATA+0x10000+0x348,struct.pack('<Q',DATA+0x20000));uc.mem_write(DATA+0x10000+0x170,struct.pack('<Q',STUB+0x10))
def run(name,args):
 for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R10,UC_X86_REG_R11,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:uc.reg_write(reg,0)
 uc.reg_write(UC_X86_REG_RSP,STACK+0xfff8);uc.reg_write(UC_X86_REG_RBP,STACK+0x8000);uc.mem_write(STACK+0xfff8,struct.pack('<Q',STOP))
 for reg,value in zip([UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8,UC_X86_REG_R9],args,strict=False):uc.reg_write(reg,value)
 uc.emu_start(TEXT+functions[name][0],STOP,count=3000);assert uc.reg_read(UC_X86_REG_RIP)==STOP
 return uc.reg_read(UC_X86_REG_RAX)&0xffffffff
rows=[];out=DATA+0x48000
for input_type in [*range(15),16,17]:
 if input_type<15:values=[struct.unpack_from('<I',record,input_type*4)[0] for record in records]+[0xdeadbeef]
 elif input_type==16:values=[0,1,2,3]
 else:values=[0,1,2,0xdeadbeef]
 for value in values:
  for output_type in [0,1,3,4,12,14]:
   uc.mem_write(out,struct.pack('<I',0xaabbccdd));status=run('_nv040255rm',[DATA,DATA+0x10000,input_type,value,output_type,out]);result=struct.unpack('<I',uc.mem_read(out,4))[0];rows.append((input_type,value,output_type,status,result))
pbdmas=[]
for input_type in [0,3,16]:
 for value in ([0xd334df00,0x793ceb02,0xdeadbeef] if input_type==0 else [0,1,2,3,4]):
  uc.mem_write(out,struct.pack('<QI',0xaabbccdd,0xeeff));status=run('_nv040300rm',[DATA,DATA+0x10000,input_type,value,out,out+8]);pointer,count=struct.unpack('<QI',uc.mem_read(out,12));ids=struct.unpack('<'+'I'*count,uc.mem_read(pointer,count*4)) if status==0 else ();pbdmas.append((input_type,value,status,list(ids)))
faults=[]
for count in [0,2,8,0xffffffff]:
 max_subcontexts=count
 for fault in [0x7f,0x80,0x81,0x87,0x88,0x10,0xffffffff]:
  for output_type in [0,3,12]:
   uc.mem_write(out,struct.pack('<I',0xaabbccdd));status=run('_nv040256rm',[DATA,DATA+0x10000,4,fault,output_type,out]);faults.append((fault,count,output_type,status,struct.unpack('<I',uc.mem_read(out,4))[0]))
metadata=[]
for device_type in range(25):metadata.append(('device',device_type,run('_nv031279rm',[DATA,device_type])))
for descriptor in [row[0] for row in json.loads((R/'reports/engine-discovery-data.json').read_text())['metadata']]+[0xdeadbeef]:uc.mem_write(out,struct.pack('<I',0xaabbccdd));status=run('_nv031280rm',[DATA,descriptor,out]);metadata.append(('rm',descriptor,status,struct.unpack('<I',uc.mem_read(out,4))[0]))
device_data=[]
for instance in range(16):
 for fault in [0,1,127]:
  for invalid in range(4):
   raw=(instance<<26)|(fault<<3)|1|((invalid&1)<<30)|((0 if invalid&2 else 1)<<2)
   decoded_instance=run('_nv027812rm',[DATA,0,raw]);uc.mem_write(out+16,struct.pack('<I',0xaabbccdd));status=run('_nv028098rm',[DATA,0,raw,out]);decoded_fault=struct.unpack('<I',uc.mem_read(out+16,4))[0];device_data.append((raw,decoded_instance,status,decoded_fault))
normalized=[]
for candidate_ids in [[0,1],[1,0],[2,3]]:
 source=[]
 for i in range(4):
  record=bytearray(records[1]);struct.pack_into('<I',record,0,0x793ceb00+i);struct.pack_into('<II',record,64,*candidate_ids);struct.pack_into('<II',record,72,0x20+candidate_ids[0],0x20+candidate_ids[1]);struct.pack_into('<I',record,80,2);source.append(record)
 original=b''.join(source);uc.mem_write(DATA+0x20000,original);run('_nv027765rm',[DATA,DATA+0x10000,DATA+0x20000,4]);after=bytes(uc.mem_read(DATA+0x20000,len(original)));normalized.append((list(original),list(after)))
lines=['// Original engine-info machine instruction outputs; isolated Unicorn fixtures.','#[rustfmt::skip]','pub const FIXTURE: &[u8] = &['+','.join(str(v) for v in fixture)+'];','pub type Xlate = (u8, u32, u8, u32, u32);','#[rustfmt::skip]','pub const XLATE:&[Xlate]=&[']+[str(row).replace(' ','')+',' for row in rows]+['];','pub type Fault = (u32, u32, u8, u32, u32);','#[rustfmt::skip]','pub const FAULT:&[Fault]=&[']+[str(row).replace(' ','')+',' for row in faults]+['];','pub type Pbdma = (u8, u32, u32, &\'static [u32]);','#[rustfmt::skip]','pub const PBDMAS:&[Pbdma]=&[']+[f'({ty},{value},{status},&{ids}),' for ty,value,status,ids in pbdmas]+['];']
lines += ['pub type DeviceData = (u32, u8, u32, u32);','#[rustfmt::skip]','pub const DEVICE_DATA: &[DeviceData] = &['+','.join(str(row).replace(' ','') for row in device_data)+'];']
lines += ['#[rustfmt::skip]','pub const NORMALIZED: &[(&[u8],&[u8])] = &['+','.join('(&'+str(before)+',&'+str(after)+')' for before,after in normalized)+'];']
lines += ['#[rustfmt::skip]','pub const DEVICE: &[(u32,u32)] = &['+','.join('(%d,%d)'%(row[1],row[2]) for row in metadata if row[0]=='device')+'];','#[rustfmt::skip]','pub const RM: &[(u32,u32,u32)] = &['+','.join('(%d,%d,%d)'%(row[1],row[2],row[3]) for row in metadata if row[0]=='rm')+'];']
(R/'src/nvidia/src/mmu/engine_discovery_vectors.rs').write_text('\n'.join(lines)+'\n');(R/'reports/engine-discovery-binary.json').write_text(json.dumps({'passed':True,'artifact_sha256':hashlib.sha256(P.read_bytes()).hexdigest(),'translation_vectors':len(rows),'pbdma_vectors':len(pbdmas),'GV100_fault_range_vectors':len(faults),'metadata_cases':metadata,'device_data_cases':len(device_data),'CE_normalization_cases':len(normalized),'normalization_mocking':'Original bitvector clear/test/set helpers intercepted with exact512-bit in-emulator memory operations; complete constructor not executed.','execution':'Original instruction emulation only; preinitialized engine-info fixture, original rodata, intercepted diagnostics and max-subcontext HAL. No native/GPU execution; constructor/init not executed.'},indent=2)+'\n');print(len(rows)+len(faults)+len(pbdmas),'original instruction-emulated engine lookup vectors')
