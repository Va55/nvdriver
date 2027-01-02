#define NV_RS_DMA_HOST_FIXTURE
#include <stdatomic.h>
#define nv_rs_dma_context_close fixture_dma_context_close_inner
#define nv_rs_dma_map fixture_dma_map_inner
#define nv_rs_dma_unmap fixture_dma_unmap_inner
#define nv_rs_dma_release fixture_dma_release_inner
#define nv_rs_dma_sync_cpu fixture_dma_sync_cpu_inner
#define nv_rs_pci_is_removed fixture_pci_is_removed
#define nv_rs_pci_put fixture_pci_put
#include "../../kernel-open/nvidia/dma_adapter.c"
#undef nv_rs_dma_context_close
#undef nv_rs_dma_map
#undef nv_rs_dma_unmap
#undef nv_rs_dma_release
#undef nv_rs_dma_sync_cpu
#undef nv_rs_pci_is_removed
#undef nv_rs_pci_put

bool nv_rs_pci_is_removed(struct nv_rs_pci *pci) { return !pci || fixture_pci_is_removed(pci); }
bool nv_rs_pci_is_disconnected(struct nv_rs_pci *pci) { return !pci || pci->disconnected; }
void nv_rs_pci_put(struct nv_rs_pci *pci) { if (pci) fixture_pci_put(pci); }
static atomic_bool fixture_dma_revoked;

int nv_rs_pci_bus_master(struct nv_rs_pci *pci, bool enabled)
{
    if (nv_rs_pci_is_removed(pci) || (enabled && pci->aer_mmio_blocked))
        return -ENODEV;
    if (enabled && (pci->aer_recovering || pci->suspend_dma_revoked || atomic_load(&fixture_dma_revoked)))
        return -EACCES;
    pci->bus_master = enabled;
    return 0;
}
int nv_rs_pci_aer_enable_mmu_flush(struct nv_rs_pci *pci)
{
    if (nv_rs_pci_is_removed(pci) || !pci->aer_recovering ||
        pci->aer_mmio_blocked || pci->bus_master)
        return -EACCES;
    pci->bus_master = true;
    return 0;
}
void fixture_pci_set_aer_recovering(struct nv_rs_pci *pci, bool recovering)
{
    pci->aer_recovering = recovering;
    if (recovering)
        pci->bus_master = false;
}
void fixture_pci_set_suspend_dma_revoked(struct nv_rs_pci *pci, bool revoked)
{
    pci->suspend_dma_revoked = revoked;
    if (revoked)
        pci->bus_master = false;
}
static unsigned fixture_close_failures, fixture_unmap_failures;
static unsigned fixture_dma_unmaps, fixture_dma_release_calls, fixture_dma_closes, fixture_dma_sync_cpus;
static int fixture_next_map_error;
int nv_rs_dma_map(struct nv_rs_dma_context *context,
                  const struct nv_rs_dma_backing *backing,
                  struct nv_rs_dma_mapping *result)
{
    int rc;
    if (fixture_next_map_error) {
        rc = fixture_next_map_error;
        fixture_next_map_error = 0;
        return rc;
    }
    return fixture_dma_map_inner(context, backing, result);
}
void fixture_fail_next_dma_map(int err) { fixture_next_map_error = err; }
void fixture_next_dma_zero(void) { mock_address_zero = true; }
int nv_rs_dma_context_close(struct nv_rs_dma_context *context)
{
    fixture_dma_closes++;
    if (fixture_close_failures) { fixture_close_failures--; return -EBUSY; }
    return fixture_dma_context_close_inner(context);
}
int nv_rs_dma_unmap(struct nv_rs_dma_context *context,
                    const struct nv_rs_dma_backing *backing,
                    const struct nv_rs_dma_mapping *mapping)
{
    fixture_dma_unmaps++;
    if (fixture_unmap_failures) { fixture_unmap_failures--; return -EBUSY; }
    return fixture_dma_unmap_inner(context, backing, mapping);
}
int nv_rs_dma_release(struct nv_rs_dma_context *context,
                      const struct nv_rs_dma_backing *backing)
{
    fixture_dma_release_calls++;
    return fixture_dma_release_inner(context, backing);
}
int nv_rs_dma_sync_cpu(struct nv_rs_dma_context *context,
                       const struct nv_rs_dma_backing *backing,
                       const struct nv_rs_dma_mapping *mapping,
                       u64 offset, u64 bytes)
{
    fixture_dma_sync_cpus++;
    return fixture_dma_sync_cpu_inner(context, backing, mapping, offset, bytes);
}
void fixture_dma_counts_reset(void)
{
    fixture_dma_unmaps = fixture_dma_release_calls = fixture_dma_closes = fixture_dma_sync_cpus = 0;
}
unsigned fixture_dma_unmap_count(void) { return fixture_dma_unmaps; }
unsigned fixture_dma_release_count(void) { return fixture_dma_release_calls; }
unsigned fixture_dma_close_count(void) { return fixture_dma_closes; }
unsigned fixture_dma_sync_cpu_count(void) { return fixture_dma_sync_cpus; }
void fixture_fail_context_closes(unsigned count){fixture_close_failures=count;}
void fixture_fail_unmaps(unsigned count){fixture_unmap_failures=count;}
bool nv_rs_pci_is_aer_mmio_blocked(struct nv_rs_pci *p) { return p && p->aer_mmio_blocked; }
void fixture_pci_set_aer_mmio_blocked(struct nv_rs_pci *p, bool blocked) { p->aer_mmio_blocked = blocked; }
void fixture_pci_remove(void *value){((struct nv_rs_pci*)value)->removed=true;}
/* Unplugged, not only unbound. */
void fixture_pci_disconnect(void *value){struct nv_rs_pci*p=value;p->removed=p->disconnected=true;}
static bool fixture_dma_pending;
void fixture_set_dma_pending(bool pending){fixture_dma_pending=pending;}
void nv_rs_pci_retain_devinit_dma(struct nv_rs_pci *pci){assert(!pci->removed);}
int nv_rs_pci_drain_removed_dma(struct nv_rs_pci *pci)
{
    return pci->removed && !fixture_dma_pending ? 0 : -EBUSY;
}
static atomic_uint fixture_module_references;
static atomic_uint fixture_failed_module_gets;
bool nv_rs_gpu_module_get(void)
{
    if (atomic_load(&fixture_failed_module_gets)) {
        atomic_fetch_sub(&fixture_failed_module_gets,1);return false;
    }
    atomic_fetch_add(&fixture_module_references,1);return true;
}
void nv_rs_gpu_module_put(void){atomic_fetch_sub(&fixture_module_references,1);}
bool nv_rs_gpu_module_init_committed(void){return true;}
bool nv_rs_is_runtime_kthread(void){return false;}
unsigned fixture_module_pins(void){return atomic_load(&fixture_module_references);}
void fixture_fail_module_gets(unsigned n){atomic_store(&fixture_failed_module_gets,n);}
void *fixture_pci_create(void){struct nv_rs_pci*p=calloc(1,sizeof(*p));if(!p)return NULL;p->refs=1;p->mask=DMA_BIT_MASK(40);p->dev.dma_mask=&p->mask;p->dev.coherent_dma_mask=p->mask;mock_pci=p;return p;}
int fixture_pci_close(void *value){struct nv_rs_pci*p=value;if(p->refs!=1||p->dma_users||mock_live_allocations)return -EBUSY;free(p);return 0;}
unsigned fixture_live_dma(void){return mock_live_allocations;}
/* What the PCI claim frees once the GPU is unplugged. */
unsigned fixture_free_retained(void *value){struct nv_rs_pci*p=value;unsigned n=nv_rs_dma_context_reap_abandoned(p->abandoned_dma);p->abandoned_dma=NULL;return n;}

unsigned fixture_full_barriers(void){return mock_full_barriers;}
/* MMIO dispatch mocks for GPU lifetime integration. Actual PCI adapter access
 * and removal serialization are exercised in the EDU guest instead. */
static unsigned fixture_register_calls;
static u32 fixture_register_value;
static bool fixture_mmio_enabled;
static struct fixture_mmio_reg { u64 offset; u32 value; bool used; } fixture_mmio_regs[512];
static unsigned fixture_mmio_write_count;
static const uint8_t *fixture_prom_bytes;
static size_t fixture_prom_size;
static unsigned fixture_prom_read_count;
static size_t fixture_prom_max_read_offset;
static size_t fixture_prom_glitch_offset;
static u32 fixture_prom_glitch_bits;
void fixture_prom_set(const uint8_t *bytes,size_t size){fixture_prom_bytes=bytes;fixture_prom_size=size;fixture_prom_read_count=0;fixture_prom_max_read_offset=0;fixture_prom_glitch_bits=0;}
/* The next read of the word at `offset` returns it with `bits` inverted, once. */
void fixture_prom_glitch_once(size_t offset,u32 bits){fixture_prom_glitch_offset=offset;fixture_prom_glitch_bits=bits;}
unsigned fixture_prom_reads(void){return fixture_prom_read_count;}
size_t fixture_prom_max_read(void){return fixture_prom_max_read_offset;}
static u64 fixture_mmio_fail_read_offset;
static u64 fixture_mmio_fail_read_again_offset;
static u64 fixture_mmio_fail_read_nth_offset, fixture_mmio_after_reads_offset, fixture_mmio_halt_on_write_offset;
static u64 fixture_mmio_fail_after_write_offset;
static unsigned fixture_mmio_fail_read_nth_value, fixture_mmio_fail_read_nth_count;
static unsigned fixture_mmio_after_reads_value, fixture_mmio_after_reads_count, fixture_mmio_after_reads_seen;
static u64 fixture_mmio_after_reads2_offset;
static unsigned fixture_mmio_after_reads2_value, fixture_mmio_after_reads2_count, fixture_mmio_after_reads2_seen;
static u32 fixture_mmio_halt_on_write_mask;
static bool fixture_mmio_fail_read_enabled;
static bool fixture_mmio_fail_read_again_enabled;
static bool fixture_mmio_fail_read_nth_enabled, fixture_mmio_after_reads_enabled, fixture_mmio_halt_on_write_enabled;
static bool fixture_mmio_after_reads2_enabled;
static bool fixture_mmio_fail_after_write_enabled, fixture_mmio_fail_after_write_armed;
void fixture_mmio_enable(void)
{
 memset(fixture_mmio_regs,0,sizeof(fixture_mmio_regs));
 fixture_mmio_enabled=true;fixture_mmio_write_count=0;
 fixture_mmio_fail_read_enabled=fixture_mmio_fail_read_again_enabled=false;
 fixture_mmio_fail_read_nth_enabled=fixture_mmio_after_reads_enabled=fixture_mmio_halt_on_write_enabled=false;
 fixture_mmio_after_reads2_enabled=false;
 fixture_mmio_fail_after_write_enabled=fixture_mmio_fail_after_write_armed=false;
 fixture_mmio_fail_read_offset=fixture_mmio_fail_read_again_offset=0;
 fixture_mmio_fail_read_nth_offset=fixture_mmio_after_reads_offset=fixture_mmio_halt_on_write_offset=0;
 fixture_mmio_after_reads2_offset=0;
 fixture_mmio_fail_after_write_offset=0;
 fixture_mmio_fail_read_nth_value=fixture_mmio_fail_read_nth_count=0;
 fixture_mmio_after_reads_value=fixture_mmio_after_reads_count=fixture_mmio_after_reads_seen=0;
 fixture_mmio_after_reads2_value=fixture_mmio_after_reads2_count=fixture_mmio_after_reads2_seen=0;
 fixture_mmio_halt_on_write_mask=0;
}
void fixture_mmio_disable(void){fixture_mmio_enabled=false;fixture_mmio_fail_read_enabled=fixture_mmio_fail_read_again_enabled=false;}
void fixture_mmio_set(u64 offset,u32 value)
{
 for(unsigned i=0;i<sizeof(fixture_mmio_regs)/sizeof(fixture_mmio_regs[0]);i++)
  if(!fixture_mmio_regs[i].used||fixture_mmio_regs[i].offset==offset){fixture_mmio_regs[i]=(struct fixture_mmio_reg){offset,value,true};return;}
 abort();
}
u32 fixture_mmio_get(u64 offset)
{
 for(unsigned i=0;i<sizeof(fixture_mmio_regs)/sizeof(fixture_mmio_regs[0]);i++)
  if(fixture_mmio_regs[i].used&&fixture_mmio_regs[i].offset==offset)return fixture_mmio_regs[i].value;
 return 0;
}
void fixture_mmio_fail_read(u64 offset){fixture_mmio_fail_read_enabled=true;fixture_mmio_fail_read_offset=offset;}
void fixture_mmio_fail_read_again(u64 offset){fixture_mmio_fail_read_again_enabled=true;fixture_mmio_fail_read_again_offset=offset;}
void fixture_mmio_fail_read_nth(u64 offset,unsigned nth){fixture_mmio_fail_read_nth_enabled=true;fixture_mmio_fail_read_nth_offset=offset;fixture_mmio_fail_read_nth_value=nth;fixture_mmio_fail_read_nth_count=0;}
void fixture_mmio_after_reads(u64 offset,unsigned reads,u32 value){fixture_mmio_after_reads_enabled=true;fixture_mmio_after_reads_offset=offset;fixture_mmio_after_reads_count=reads;fixture_mmio_after_reads_value=value;fixture_mmio_after_reads_seen=0;}
unsigned fixture_mmio_after_reads_seen_count(void){return fixture_mmio_after_reads_seen;}
void fixture_mmio_after_reads_second(u64 offset,unsigned reads,u32 value){fixture_mmio_after_reads2_enabled=true;fixture_mmio_after_reads2_offset=offset;fixture_mmio_after_reads2_count=reads;fixture_mmio_after_reads2_value=value;fixture_mmio_after_reads2_seen=0;}
void fixture_mmio_halt_on_write(u64 offset,u32 mask){fixture_mmio_halt_on_write_enabled=true;fixture_mmio_halt_on_write_offset=offset;fixture_mmio_halt_on_write_mask=mask;}
void fixture_mmio_fail_after_write(u64 offset){fixture_mmio_fail_after_write_enabled=true;fixture_mmio_fail_after_write_offset=offset;fixture_mmio_fail_after_write_armed=false;}
unsigned fixture_mmio_writes(void){return fixture_mmio_write_count;}
static bool fixture_fault_size_enabled, fixture_fault_size_held;
static u32 fixture_fault_size_value, fixture_fault_size_default;
static unsigned fixture_fault_size_writes, fixture_fault_size_fail_at;
void fixture_fault_size_config(u32 value,u32 capacity,unsigned fail_at)
{ fixture_fault_size_enabled=true;fixture_fault_size_held=false;mock_require_op_allocation=true;fixture_fault_size_value=value;
  fixture_fault_size_default=capacity;fixture_fault_size_writes=0;fixture_fault_size_fail_at=fail_at; }
int fixture_fault_size_lock(void)
{ if(fixture_fault_size_held)return -EBUSY;fixture_fault_size_held=true;mock_op_allocation_held=true;return 0; }
void fixture_fault_size_unlock(void){assert(fixture_fault_size_held);fixture_fault_size_held=false;mock_op_allocation_held=false;}
unsigned fixture_fault_size_issued(void){return fixture_fault_size_writes;}
bool fixture_fault_size_locked(void){return fixture_fault_size_held;}
void fixture_fault_size_disable(void){assert(!fixture_fault_size_held);fixture_fault_size_enabled=false;mock_require_op_allocation=false;}


static bool fixture_bind_enabled,fixture_bind_fail_write;
static u32 fixture_bind_word,fixture_bind_states[8];
static unsigned fixture_bind_count,fixture_bind_cursor,fixture_bind_reads,fixture_bind_fence;
void fixture_bind_config(const u32 *states,unsigned count,bool fail_write)
{assert(count&&count<=8);fixture_bind_enabled=true;fixture_bind_fail_write=fail_write;
 memcpy(fixture_bind_states,states,count*sizeof(u32));fixture_bind_count=count;
 fixture_bind_cursor=fixture_bind_reads=0;fixture_bind_word=0;fixture_bind_fence=mock_full_barriers;}
u32 fixture_bind_last_word(void){return fixture_bind_word;}
unsigned fixture_bind_status_reads(void){return fixture_bind_reads;}
void fixture_bind_disable(void){assert(!fixture_fault_size_held);fixture_bind_enabled=false;}
static bool fixture_tlb_enabled,fixture_tlb_fail,fixture_tlb_busy;
static unsigned fixture_tlb_stage,fixture_tlb_flushes;
static u32 fixture_tlb_low,fixture_tlb_high,fixture_tlb_command,fixture_tlb_ack;
void fixture_tlb_config(bool fail,bool busy) {fixture_tlb_enabled=true;fixture_tlb_fail=fail;fixture_tlb_busy=busy;fixture_tlb_stage=fixture_tlb_flushes=0;fixture_tlb_low=fixture_tlb_high=fixture_tlb_command=0;fixture_tlb_ack=0x8000;}
void fixture_tlb_set_ack(u32 value){fixture_tlb_ack=value;}
void fixture_tlb_disable(void){assert(!fixture_fault_size_held);fixture_tlb_enabled=false;}
unsigned fixture_tlb_flush_count(void){return fixture_tlb_flushes;}
u32 fixture_tlb_target_low(void){return fixture_tlb_low;}
u32 fixture_tlb_target_high(void){return fixture_tlb_high;}
u32 fixture_tlb_trigger(void){return fixture_tlb_command;}

static bool fixture_gp104_enabled,fixture_gp104_fail_uuid,fixture_gp104_fail_devinit,fixture_gp104_sec2_halted;
static bool fixture_gp104_fail_pramin_write,fixture_gp104_pmu_halted;
static u32 fixture_gp104_boot0,fixture_gp104_devinit_word,fixture_gp104_fuse_seed;
static u32 fixture_gp104_display_fuse,fixture_gp104_pmc_enable,fixture_gp104_fecs_dmactl,fixture_gp104_gpccs_dmactl;
static u32 fixture_gp104_wpr_idx,fixture_gp104_wpr_words[4],fixture_gp104_sec2_irq,fixture_gp104_pramin_win;
static u32 fixture_gp104_mmu_pdb_lo,fixture_gp104_mmu_pdb_hi,fixture_gp104_unmap_pdb_lo,fixture_gp104_unmap_pdb_hi;
static unsigned fixture_gp104_carve_writes,fixture_gp104_unmaps,fixture_gp104_pramin_writes,fixture_gp104_fail_pramin_at;
static u32 fixture_gp104_mmu_ctrl_script[16];
static unsigned fixture_gp104_mmu_ctrl_len,fixture_gp104_mmu_ctrl_idx;
static bool fixture_gp104_mmu_ctrl_hold_last;
static unsigned fixture_gp104_mmu_ctrl_reads,fixture_gp104_mmu_ctrl_reads_before_trigger;
void fixture_gp104_enable(u32 boot0,u32 devinit_word,u32 fuse_seed,bool sec2_halted)
{
 fixture_gp104_enabled=true;
 fixture_gp104_fail_uuid=false;
 fixture_gp104_fail_devinit=false;
 fixture_gp104_sec2_halted=sec2_halted;
 fixture_gp104_fail_pramin_write=false;
 fixture_gp104_pmu_halted=false;
 fixture_gp104_fail_pramin_at=0;
 fixture_gp104_boot0=boot0;
 fixture_gp104_devinit_word=devinit_word;
 fixture_gp104_fuse_seed=fuse_seed;
 fixture_gp104_display_fuse=0;
 fixture_gp104_pmc_enable=0;
 fixture_gp104_fecs_dmactl=0;
 fixture_gp104_gpccs_dmactl=0;
 fixture_gp104_wpr_idx=0;
 memset(fixture_gp104_wpr_words,0,sizeof(fixture_gp104_wpr_words));
 fixture_gp104_sec2_irq=0;
 fixture_gp104_pramin_win=0;
 fixture_gp104_mmu_pdb_lo=0;
 fixture_gp104_mmu_pdb_hi=0;
 fixture_gp104_unmap_pdb_lo=0;
 fixture_gp104_unmap_pdb_hi=0;
 fixture_gp104_carve_writes=0;
 fixture_gp104_unmaps=0;
 fixture_gp104_pramin_writes=0;
 fixture_gp104_mmu_ctrl_len=0;
 fixture_gp104_mmu_ctrl_idx=0;
 fixture_gp104_mmu_ctrl_hold_last=false;
 fixture_gp104_mmu_ctrl_reads=0;
 fixture_gp104_mmu_ctrl_reads_before_trigger=0;
}
void fixture_gp104_disable(void){fixture_gp104_enabled=false;fixture_gp104_pmu_halted=false;fixture_gp104_display_fuse=0;fixture_gp104_pmc_enable=0;fixture_gp104_fecs_dmactl=0;fixture_gp104_gpccs_dmactl=0;fixture_gp104_mmu_ctrl_len=0;fixture_gp104_mmu_ctrl_idx=0;fixture_gp104_mmu_ctrl_hold_last=false;fixture_gp104_mmu_ctrl_reads=0;fixture_gp104_mmu_ctrl_reads_before_trigger=0;}
void fixture_gp104_set_mmu_ctrl_script(const u32 *vals,unsigned len,bool hold_last)
{
 assert(len<=16);
 for(unsigned i=0;i<len;i++)fixture_gp104_mmu_ctrl_script[i]=vals[i];
 fixture_gp104_mmu_ctrl_len=len;
 fixture_gp104_mmu_ctrl_idx=0;
 fixture_gp104_mmu_ctrl_hold_last=hold_last;
 fixture_gp104_mmu_ctrl_reads=0;
 fixture_gp104_mmu_ctrl_reads_before_trigger=0;
}
void fixture_gp104_clear_mmu_ctrl_script(void)
{
 fixture_gp104_mmu_ctrl_len=0;
 fixture_gp104_mmu_ctrl_idx=0;
 fixture_gp104_mmu_ctrl_hold_last=false;
 fixture_gp104_mmu_ctrl_reads=0;
 fixture_gp104_mmu_ctrl_reads_before_trigger=0;
}
unsigned fixture_gp104_mmu_ctrl_reads_count(void){return fixture_gp104_mmu_ctrl_reads;}
unsigned fixture_gp104_mmu_ctrl_reads_before_trigger_count(void){return fixture_gp104_mmu_ctrl_reads_before_trigger;}
void fixture_gp104_set_fail_uuid(bool fail){fixture_gp104_fail_uuid=fail;}
void fixture_gp104_set_fail_devinit(bool fail){fixture_gp104_fail_devinit=fail;}
void fixture_gp104_set_display_fuse(u32 word){fixture_gp104_display_fuse=word;}
void fixture_gp104_set_pmc_enable(u32 word){fixture_gp104_pmc_enable=word;}
u32 fixture_gp104_pmc_enable_value(void){return fixture_gp104_pmc_enable;}
void fixture_gp104_set_gr_dmactl(u32 fecs,u32 gpccs){fixture_gp104_fecs_dmactl=fecs;fixture_gp104_gpccs_dmactl=gpccs;}
void fixture_gp104_set_pmu_halted(bool halted){fixture_gp104_pmu_halted=halted;}
void fixture_gp104_set_devinit(u32 word){fixture_gp104_devinit_word=word;}
void fixture_gp104_set_sec2_halted(bool halted){fixture_gp104_sec2_halted=halted;}
void fixture_gp104_set_pramin_window(u32 win,bool fail_write,unsigned fail_at)
{
 fixture_gp104_pramin_win=win;
 fixture_gp104_fail_pramin_write=fail_write;
 fixture_gp104_fail_pramin_at=fail_at;
}
u32 fixture_gp104_pramin_window(void){return fixture_gp104_pramin_win;}
void fixture_gp104_set_wpr_words(u32 i0,u32 i1,u32 i2,u32 i3)
{
 fixture_gp104_wpr_words[0]=i0;fixture_gp104_wpr_words[1]=i1;
 fixture_gp104_wpr_words[2]=i2;fixture_gp104_wpr_words[3]=i3;
}
void fixture_gp104_reset_counters(void)
{
 fixture_gp104_carve_writes=0;fixture_gp104_unmaps=0;fixture_gp104_pramin_writes=0;
 fixture_gp104_mmu_pdb_lo=0;fixture_gp104_mmu_pdb_hi=0;
 fixture_gp104_unmap_pdb_lo=0;fixture_gp104_unmap_pdb_hi=0;
}
unsigned fixture_gp104_carve_writes_count(void){return fixture_gp104_carve_writes;}
unsigned fixture_gp104_pramin_writes_count(void){return fixture_gp104_pramin_writes;}
unsigned fixture_gp104_unmaps_count(void){return fixture_gp104_unmaps;}
u32 fixture_gp104_mmu_pdb_lo_value(void){return fixture_gp104_unmap_pdb_lo;}
u32 fixture_gp104_mmu_pdb_hi_value(void){return fixture_gp104_unmap_pdb_hi;}
u32 fixture_gp104_sec2_irq_value(void){return fixture_gp104_sec2_irq;}
static int fixture_gp104_read(u64 offset,u32 *value)
{
 if(offset==0x2240c){
  if(fixture_gp104_fail_devinit)return -EIO;
  *value=fixture_gp104_devinit_word;return 0;
 }
 if(offset==0x1373a0){*value=0x8;return 0;}
 if(offset==0x21c04){*value=fixture_gp104_display_fuse;return 0;}
 if(offset==0x0){*value=fixture_gp104_boot0;return 0;}
 if(offset==0x200){*value=fixture_gp104_pmc_enable;return 0;}
 if(offset==0x40910c){*value=fixture_gp104_fecs_dmactl;return 0;}
 if(offset==0x41a10c){*value=fixture_gp104_gpccs_dmactl;return 0;}
 if(offset==0xa00){*value=0x140a1000;return 0;}
 if(offset>=0x2125c && offset<=0x21274){
  if(fixture_gp104_fail_uuid)return -EIO;
  *value=fixture_gp104_fuse_seed+(u32)((offset-0x2125c)/4);return 0;
 }
 if(offset==0x87100){*value=fixture_gp104_sec2_halted?0x10:0;return 0;}
 if(offset==0x87004){*value=fixture_gp104_sec2_irq;return 0;}
 if(offset==0x100c80){
  fixture_gp104_mmu_ctrl_reads++;
  if(fixture_gp104_mmu_ctrl_len>0){
   unsigned pos=fixture_gp104_mmu_ctrl_idx;
   if(pos>=fixture_gp104_mmu_ctrl_len)
    pos=fixture_gp104_mmu_ctrl_hold_last?(fixture_gp104_mmu_ctrl_len-1):0;
   else
    fixture_gp104_mmu_ctrl_idx++;
   *value=fixture_gp104_mmu_ctrl_script[pos];
  }else{
   *value=0x00208001;
  }
  return 0;
 }
 if(offset==0x100cbc){*value=0;return 0;}
 if(offset==0x100cd4){*value=fixture_gp104_wpr_words[fixture_gp104_wpr_idx&3];return 0;}
 if(offset==0x1700){*value=fixture_gp104_pramin_win;return 0;}
 if(offset>=0x700000 && offset<0x800000){*value=0;return 0;}
 if(offset==0x12006c || offset==0x1221fc || offset==0x10a3c0){*value=0;return 0;}
 if(offset==0x10a3c4){*value=0x10;return 0;}
 if(offset==0x10a480 || offset==0x10a484 || offset==0x10a4a0 || offset==0x10a4a4){*value=0;return 0;}
 if(offset==0x10ac08){*value=0;return 0;}
 if(fixture_gp104_pmu_halted && offset==0x10a100){*value=0x10;return 0;}
 if(fixture_gp104_pmu_halted && offset==0x10a10c){*value=0;return 0;}
 return -EINVAL;
}
static int fixture_gp104_write(u64 offset,u32 value)
{
 if(offset==0x200){fixture_gp104_pmc_enable=value;return 0;}
 if(offset==0x87004){fixture_gp104_sec2_irq=value;return 0;}
 if(offset==0x100cb8){fixture_gp104_mmu_pdb_lo=value;return 0;}
 if(offset==0x100cec){fixture_gp104_mmu_pdb_hi=value;return 0;}
 if(offset==0x100cbc){
  fixture_gp104_unmaps++;
  fixture_gp104_mmu_ctrl_reads_before_trigger=fixture_gp104_mmu_ctrl_reads;
  fixture_gp104_unmap_pdb_lo=fixture_gp104_mmu_pdb_lo;
  fixture_gp104_unmap_pdb_hi=fixture_gp104_mmu_pdb_hi;
  return 0;
 }
 if(offset==0x100cd4){fixture_gp104_wpr_idx=value;return 0;}
 if(offset==0x1700){
  if(fixture_gp104_fail_pramin_write){
   if(fixture_gp104_fail_pramin_at<=1){
    fixture_gp104_fail_pramin_write=false;
    return -EIO;
   }
   fixture_gp104_fail_pramin_at--;
  }
  fixture_gp104_pramin_win=value;
  fixture_gp104_pramin_writes++;
  return 0;
 }
 if((offset>=0x700000 && offset<0x800000) || offset==0x87100 || offset==0x87130){
  fixture_gp104_carve_writes++;
  return 0;
 }
 return 0;
}
void fixture_register_reset(void){fixture_register_calls=0;fixture_register_value=0;}
unsigned fixture_register_accesses(void){return fixture_register_calls;}
#include "vram_model.h"
u64 nv_rs_pci_dsn(struct nv_rs_pci *p){return p ? p->dsn : 0;}
void fixture_pci_set_dsn(struct nv_rs_pci *p,u64 dsn){p->dsn=dsn;}
int nv_rs_pci_upstream_identity(struct nv_rs_pci *p,u64 *bdf_key_out,u32 *vid_did_out,u64 *dsn_out)
{
 (void)p;
 if(bdf_key_out)*bdf_key_out=(1ULL<<63)|0x0010ULL;
 if(vid_did_out)*vid_did_out=0x80861234u;
 if(dsn_out)*dsn_out=0;
 return 0;
}
int nv_rs_pci_bridge_identity_present(u32 expected_vid_did,u64 expected_dsn)
{
 (void)expected_dsn;
 if(expected_vid_did==0||expected_vid_did==~0u)return -22;
 return 0;
}
static atomic_uint fixture_dma_revoke_after;
void fixture_suspend_dma_revoke(bool revoked)
{
 atomic_store(&fixture_dma_revoke_after,0);
 atomic_store(&fixture_dma_revoked,revoked);
}
void fixture_suspend_dma_revoke_after(unsigned checks)
{
 atomic_store(&fixture_dma_revoked,false);
 atomic_store(&fixture_dma_revoke_after,checks);
}
bool nv_rs_pci_is_suspend_dma_revoked(struct nv_rs_pci *p)
{
 if(!p)return false;
 if(p->suspend_dma_revoked || atomic_load(&fixture_dma_revoked))return true;
 unsigned left=atomic_load(&fixture_dma_revoke_after);
 while(left){
  if(atomic_compare_exchange_weak(&fixture_dma_revoke_after,&left,left-1)){
   if(left==1)atomic_store(&fixture_dma_revoked,true);
   break;
  }
 }
 return false;
}
u64 nv_rs_pci_suspend_dma_gen(struct nv_rs_pci *p){(void)p;return 0;}
int nv_rs_pci_bus_master_disable_for_gen(struct nv_rs_pci *p,u64 generation)
{
 return generation ? -ESTALE : nv_rs_pci_quiesce_dma(p);
}
int nv_rs_pci_read32(struct nv_rs_pci *p,u64 offset,u32 *value)
{
 fixture_register_calls++;
 if(p->removed || p->aer_mmio_blocked)return -ENODEV;
 if(offset==0x88004){*value=p->bus_master ? 4 : 0;return 0;}
 if(fixture_mmio_enabled) {
  if(fixture_mmio_fail_after_write_enabled&&fixture_mmio_fail_after_write_armed&&offset==fixture_mmio_fail_after_write_offset){fixture_mmio_fail_after_write_enabled=false;fixture_mmio_fail_after_write_armed=false;return -EIO;}
  if(fixture_mmio_after_reads_enabled&&offset==fixture_mmio_after_reads_offset&&++fixture_mmio_after_reads_seen>=fixture_mmio_after_reads_count){fixture_mmio_set(offset,fixture_mmio_after_reads_value);fixture_mmio_after_reads_enabled=false;}
  if(fixture_mmio_after_reads2_enabled&&offset==fixture_mmio_after_reads2_offset&&++fixture_mmio_after_reads2_seen>=fixture_mmio_after_reads2_count){fixture_mmio_set(offset,fixture_mmio_after_reads2_value);fixture_mmio_after_reads2_enabled=false;}
  if(fixture_mmio_fail_read_nth_enabled&&offset==fixture_mmio_fail_read_nth_offset&&++fixture_mmio_fail_read_nth_count==fixture_mmio_fail_read_nth_value){fixture_mmio_fail_read_nth_enabled=false;return -EIO;}
  if((fixture_mmio_fail_read_enabled&&offset==fixture_mmio_fail_read_offset)||
     (fixture_mmio_fail_read_again_enabled&&offset==fixture_mmio_fail_read_again_offset))return -EIO;
  for(unsigned i=0;i<sizeof(fixture_mmio_regs)/sizeof(fixture_mmio_regs[0]);i++)
   if(fixture_mmio_regs[i].used&&fixture_mmio_regs[i].offset==offset){*value=fixture_mmio_regs[i].value;return 0;}
  if(offset>=0x300000&&offset<0x400000){
   size_t at=(size_t)(offset-0x300000);fixture_prom_read_count++;
   if(at>fixture_prom_max_read_offset)fixture_prom_max_read_offset=at;
  }
  if(fixture_prom_bytes&&offset>=0x300000&&offset-0x300000+4<=fixture_prom_size){
   size_t at=(size_t)(offset-0x300000);*value=(u32)fixture_prom_bytes[at]|(u32)fixture_prom_bytes[at+1]<<8|
    (u32)fixture_prom_bytes[at+2]<<16|(u32)fixture_prom_bytes[at+3]<<24;
   if(fixture_prom_glitch_bits&&at==fixture_prom_glitch_offset){*value^=fixture_prom_glitch_bits;fixture_prom_glitch_bits=0;}
   return 0;
  }
  *value=0;return 0;
 }
 if(fixture_gp104_enabled)return fixture_gp104_read(offset,value);
 if(fixture_vram_enabled)return fixture_vram_read(offset,value);
 if(fixture_fault_size_enabled && offset==0x100e34) {
  if(!fixture_fault_size_held)return -EPERM;
  *value=fixture_fault_size_value;return 0;
 }
 if(fixture_bind_enabled && offset==0x1710) {
  if(!fixture_fault_size_held || mock_full_barriers<=fixture_bind_fence)return -EPERM;
  fixture_bind_reads++;*value=fixture_bind_states[fixture_bind_cursor];
  if(fixture_bind_cursor+1<fixture_bind_count)fixture_bind_cursor++;
  return 0;
 }
 if(fixture_tlb_enabled && (offset==0x100c80 || offset==0x70000)) {
  if(!fixture_fault_size_held)return -EPERM;
  if(offset==0x100c80){assert(fixture_tlb_stage==0 || fixture_tlb_stage==3);*value=fixture_tlb_stage==0?0x10000:fixture_tlb_ack;}
  else {assert(fixture_tlb_flushes>0);*value=fixture_tlb_busy?3:0;}
  return 0;
 }
 if(offset!=0x50)return -EINVAL;
 *value=fixture_register_value;return 0;
}
int nv_rs_pci_write32(struct nv_rs_pci *p,u64 offset,u32 value)
{
 fixture_register_calls++;
 if(p->removed)return -ENODEV;
 if(fixture_mmio_enabled) {
  if(fixture_mmio_write_count>=512)return -ENOSPC;
  fixture_mmio_write_count++;
  if(fixture_mmio_halt_on_write_enabled&&offset==fixture_mmio_halt_on_write_offset)value|=fixture_mmio_halt_on_write_mask;
  if(fixture_mmio_fail_after_write_enabled&&offset==fixture_mmio_fail_after_write_offset)fixture_mmio_fail_after_write_armed=true;
  fixture_mmio_set(offset,value);return 0;
 }
 if(fixture_gp104_enabled)return fixture_gp104_write(offset,value);
 if(fixture_vram_enabled)return fixture_vram_write(offset,value);
 if(fixture_fault_size_enabled && offset==0x100e34) {
  if(!fixture_fault_size_held)return -EPERM;
  fixture_fault_size_writes++;
  if(fixture_fault_size_writes==fixture_fault_size_fail_at)return -EIO;
  fixture_fault_size_value=(value&0x40000000)?((value&0xfff00000)|fixture_fault_size_default):value;
  return 0;
 }
 if(fixture_bind_enabled && offset==0x1714) {
  if(!fixture_fault_size_held)return -EPERM;
  fixture_bind_fence=mock_full_barriers;
  if(fixture_bind_fail_write)return -EIO;
  fixture_bind_word=value;return 0;
 }
 if(fixture_tlb_enabled && (offset==0x100cb8 || offset==0x100cec || offset==0x100cbc || offset==0x70000)) {
  if(!fixture_fault_size_held)return -EPERM;
  if(offset==0x100cb8){assert(fixture_tlb_stage==0);fixture_tlb_low=value;fixture_tlb_stage=1;}
  else if(offset==0x100cec){assert(fixture_tlb_stage==1);fixture_tlb_high=value;fixture_tlb_stage=2;}
  else if(offset==0x100cbc){assert(fixture_tlb_stage==2);fixture_tlb_command=value;fixture_tlb_stage=3;if(fixture_tlb_fail)return -EIO;}
  else {assert(fixture_tlb_stage==3);assert(value==1);fixture_tlb_flushes++;}
  return 0;
 }
 if(offset!=0x50)return -EINVAL;
 fixture_register_value=value;return 0;
}
int nv_rs_pci_write32_after_unless_suspend_revoked(struct nv_rs_pci *p,u64 offset,u32 value,
                                                   void (*before_write)(void *),void *ctx)
{
 if(!p || (offset & 3))return -EINVAL;
 if(p->removed)return -ENODEV;
 if(nv_rs_pci_is_suspend_dma_revoked(p))return -EIO;
 if(!fixture_mmio_enabled && !fixture_gp104_enabled && !fixture_vram_enabled &&
    !(fixture_fault_size_enabled && offset==0x100e34) &&
    !(fixture_bind_enabled && offset==0x1714) &&
    !(fixture_tlb_enabled && (offset==0x100cb8 || offset==0x100cec || offset==0x100cbc || offset==0x70000)) &&
    offset!=0x50)
  return -EINVAL;
 if(before_write)before_write(ctx);
 return nv_rs_pci_write32(p,offset,value);
}
int nv_rs_pci_write32_unless_suspend_revoked(struct nv_rs_pci *p,u64 offset,u32 value)
{
 return nv_rs_pci_write32_after_unless_suspend_revoked(p,offset,value,NULL,NULL);
}

/* Device producer model targets the last actual coherent allocation. The test
 * writes payload, then valid; it is not an independent fake Rust backing. */
int fixture_fault_produce(unsigned index, const u32 *packet)
{
 size_t offset=(size_t)index*32;
 if(!mock_last_cpu || offset>mock_last_bytes || mock_last_bytes-offset<32)return -EINVAL;
 memcpy((char*)mock_last_cpu+offset,packet,28);
 dma_wmb();
 WRITE_ONCE(*(u32*)((char*)mock_last_cpu+offset+28),packet[7]);
 return 0;
}
int fixture_fault_word(unsigned index, unsigned word, u32 *value)
{
 size_t offset=(size_t)index*32+(size_t)word*4;
 if(!mock_last_cpu || word>=8 || offset>mock_last_bytes || mock_last_bytes-offset<4)return -EINVAL;
 *value=READ_ONCE(*(u32*)((char*)mock_last_cpu+offset));return 0;
}
void fixture_on_dma_rmb(void (*hook)(void)){mock_on_dma_rmb=hook;}
unsigned fixture_dma_acquires(void){return mock_cpu_barriers;}
unsigned fixture_dma_releases(void){return mock_device_barriers;}

static bool fault_cpu_alloc_fail;
static unsigned fault_cpu_free_fail, fault_cpu_live;
void fixture_fault_cpu_fail_alloc(bool fail){fault_cpu_alloc_fail=fail;}
void fixture_fault_cpu_fail_free(unsigned count){fault_cpu_free_fail=count;}
unsigned fixture_fault_cpu_live(void){return fault_cpu_live;}
void *nv_rs_clock_store_alloc(size_t bytes){void*p;if(fault_cpu_alloc_fail)return NULL;p=calloc(1,bytes);if(p)fault_cpu_live++;return p;}
int nv_rs_clock_store_free(void *p){if(fault_cpu_free_fail){fault_cpu_free_fail--;return -EAGAIN;}if(p){assert(fault_cpu_live>0);fault_cpu_live--;free(p);}return 0;}
static bool event_process=true;
void fixture_event_process(bool value){event_process=value;}
bool nv_rs_clock_store_process_context(void){return event_process;}

/* Device-producer model writes the real coherent allocation identified by its
 * DMA mapping, independently of Rust's unpublished CPU writer API. */
int fixture_small_vm_produce(u64 address, unsigned index, u32 value)
{
    for(unsigned i=0;i<256;i++) {
        struct mock_dma_record *r=&mock_dma_records[i];
        if(r->cpu && r->address==address && (u64)index*4+4<=r->bytes) {
            WRITE_ONCE(((u32*)r->cpu)[index],value);dma_wmb();return 0;
        }
    }
    return -EINVAL;
}

void fixture_fail_nth_dma(unsigned n){mock_alloc_fail_at=n?mock_alloc_calls+n:0;}
