#define NV_RS_PCI_HOST_FIXTURE
#include "../../../kernel-open/nvidia/pci_adapter.c"
#include <stdio.h>
static struct pci_driver own={"nvidia_rs"},other={"nvidia"};
static unsigned int checks;
#define CHECK(v) do{assert(v);checks++;}while(0)
static struct pci_dev initial(void){struct pci_dev p={0};p.driver=&own;p.vendor=0x10de;p.class=0x030200;p.references=1;p.start=0x100000;p.length=sizeof mmio;p.flags=IORESOURCE_MEM;return p;}
static void clean(struct pci_dev*p){CHECK(p->references==1&&p->enables==0&&p->region==0&&p->mappings==0&&allocations==0);}
static void record_call_unless_revoked(void *ctx){(*(unsigned int*)ctx)++;}
static void record_before_mmio_write(void *ctx){u32 *s=(u32*)ctx;CHECK(mmio[1]==s[1]);s[0]++;}
int main(void){
 struct pci_dev p=initial();struct nv_rs_pci *lease=(void*)1;current=&p;(void)current;
 p.driver=&other;CHECK(nv_rs_pci_open(&p,&lease)==-EPERM&&lease==NULL);clean(&p);
 p=initial();p.class=0x030100;CHECK(nv_rs_pci_open(&p,&lease)==-ENODEV);clean(&p);
 p=initial();p.length=0xa00;CHECK(nv_rs_pci_open(&p,&lease)==-ENXIO);clean(&p);
 for(fail_at=1;fail_at<=5;fail_at++){p=initial();lease=(void*)1;CHECK(nv_rs_pci_open(&p,&lease)!=0&&lease==NULL);clean(&p);}fail_at=0;
 p=initial();CHECK(!nv_rs_pci_open(&p,&lease));CHECK(p.references==2&&p.region&&p.enables==1&&p.mappings==1);CHECK(p.dev.mask==UINT32_MAX);
 struct pci_dev second=initial();
 struct nv_rs_pci *second_lease=NULL;
 CHECK(!nv_rs_pci_open(&second,&second_lease));
 unsigned long first_flags=nv_rs_pci_timer_irq_lock(lease);
 CHECK(lease->timer_irq.held&&!second_lease->timer_irq.held);
 unsigned long fifo_flags=nv_rs_pci_fifo_irq_lock(lease);
 CHECK(lease->fifo_irq.held&&!second_lease->fifo_irq.held);
 nv_rs_pci_fifo_irq_unlock(lease,fifo_flags);
 CHECK(!lease->fifo_irq.held&&lease->timer_irq.held);
 unsigned long second_flags=nv_rs_pci_timer_irq_lock(second_lease);
 nv_rs_pci_timer_irq_unlock(lease,first_flags);
 CHECK(!lease->timer_irq.held&&second_lease->timer_irq.held);
 nv_rs_pci_timer_irq_unlock(second_lease,second_flags);
 CHECK(!second_lease->timer_irq.held);
 nv_rs_pci_put(second_lease);
 CHECK(second.references==1&&!second.enables&&!second.region&&!second.mappings&&allocations==2);
 u64 mapped=1,physical=2,extent=3;
 CHECK(!nv_rs_pci_bar0_info(lease,&mapped,&physical,&extent));
 CHECK(mapped==(u64)(unsigned long)mmio&&physical==p.start&&extent==p.length);
 CHECK(mmio_reads==0&&mmio_writes==0);
 CHECK(nv_rs_pci_bar0_info(lease,NULL,&physical,&extent)==-EINVAL);
 CHECK(nv_rs_pci_bar0_info(NULL,&mapped,&physical,&extent)==-EINVAL);
 p.disconnected=true;CHECK(nv_rs_pci_bar0_info(lease,&mapped,&physical,&extent)==-ENODEV);p.disconnected=false;
 /* Fresh Linux geometry must not be paired with an older CPU BAR0 mapping. */
 mapped=11;physical=22;extent=33;
 p.start+=0x100000;
 CHECK(nv_rs_pci_bar0_info(lease,&mapped,&physical,&extent)==-EIO);
 CHECK(mapped==11&&physical==22&&extent==33);
 p.start-=0x100000;
 p.length-=4096;
 CHECK(nv_rs_pci_bar0_info(lease,&mapped,&physical,&extent)==-EIO);
 CHECK(mapped==11&&physical==22&&extent==33);
 p.length+=4096;
 void *saved_bar0=lease->bar0;lease->bar0=NULL;
 CHECK(nv_rs_pci_bar0_info(lease,&mapped,&physical,&extent)==-EIO);
 CHECK(mapped==11&&physical==22&&extent==33);
 lease->bar0=saved_bar0;
 CHECK(!nv_rs_pci_bar0_info(lease,&mapped,&physical,&extent));
 CHECK(mapped==(u64)(unsigned long)mmio&&physical==p.start&&extent==p.length);
 CHECK(mmio_reads==0&&mmio_writes==0&&p.references==2&&p.mappings==1);
 /* Lookup never acquires resources or changes another driver's device. */
 struct pci_dev target=initial();target.driver=&other;target.domain=0x12345;target.bus=255;target.slot=31;target.function=7;lookup_device=&target;
 bool present=true;unsigned int queries=lookup_calls;
 CHECK(!nv_rs_pci_function_present(lease,target.domain,target.bus,target.slot,target.function,&present)&&present);
 CHECK(target.references==1&&lookup_gets==1&&lookup_puts==1&&target.enables==0&&target.region==0&&target.mappings==0&&target.driver==&other);
 CHECK(mmio_reads==0&&mmio_writes==0);
 CHECK(!nv_rs_pci_function_present(lease,target.domain,target.bus,target.slot,6,&present)&&!present);CHECK(lookup_calls==queries+2&&lookup_gets==1&&lookup_puts==1);
 target.disconnected=true;CHECK(!nv_rs_pci_function_present(lease,target.domain,target.bus,target.slot,target.function,&present)&&!present);CHECK(target.references==1&&lookup_gets==lookup_puts);target.disconnected=false;
 queries=lookup_calls;
 const u32 bad[][4]={{0x80000000u,0,0,0},{UINT32_MAX,0,0,0},{0,256,0,0},{0,0,32,0},{0,0,0,8}};
 for(unsigned int i=0;i<sizeof bad/sizeof bad[0];i++){present=true;CHECK(nv_rs_pci_function_present(lease,bad[i][0],bad[i][1],bad[i][2],bad[i][3],&present)==-EINVAL&&!present);}
 CHECK(lookup_calls==queries);CHECK(nv_rs_pci_function_present(lease,0,0,0,0,NULL)==-EINVAL);CHECK(nv_rs_pci_function_present(NULL,0,0,0,0,&present)==-EINVAL&&!present);
 target.domain=INT_MAX;CHECK(!nv_rs_pci_function_present(lease,target.domain,target.bus,target.slot,target.function,&present)&&present);CHECK(target.references==1&&lookup_gets==lookup_puts);
 /* Config reads are separate from presence and preserve absent/error values. */
 u32 cfg=0;config_space[0xffc/4]=UINT32_MAX;
 CHECK(!nv_rs_pci_read_config32(lease,target.domain,target.bus,target.slot,target.function,0xffc,&cfg)&&cfg==UINT32_MAX);
 CHECK(target.references==1&&lookup_gets==lookup_puts&&config_reads==1);
 cfg=123;CHECK(nv_rs_pci_read_config32(lease,target.domain,target.bus,target.slot,6,0,&cfg)==-ENOENT&&cfg==0);
 target.disconnected=true;cfg=123;CHECK(nv_rs_pci_read_config32(lease,target.domain,target.bus,target.slot,target.function,0,&cfg)==-ENODEV&&cfg==0);target.disconnected=false;
 config_read_error=0x86;cfg=123;CHECK(nv_rs_pci_read_config32(lease,target.domain,target.bus,target.slot,target.function,0,&cfg)==-EIO&&cfg==0);config_read_error=0;
 CHECK(target.references==1&&lookup_gets==lookup_puts);
 queries=lookup_calls;CHECK(nv_rs_pci_read_config32(lease,target.domain,target.bus,target.slot,target.function,1,&cfg)==-EINVAL);CHECK(nv_rs_pci_read_config32(lease,target.domain,target.bus,target.slot,target.function,0x1000,&cfg)==-ERANGE);
 for(unsigned int i=0;i<sizeof bad/sizeof bad[0];i++)CHECK(nv_rs_pci_read_config32(lease,bad[i][0],bad[i][1],bad[i][2],bad[i][3],0,&cfg)==-EINVAL);
 CHECK(lookup_calls==queries);CHECK(nv_rs_pci_read_config32(lease,0,0,0,0,0,NULL)==-EINVAL);
 CHECK(!mmio_reads&&!mmio_writes&&target.enables==0&&target.region==0&&target.mappings==0);
 /* Looking up our own owned device balances its extra temporary reference too. */
 lookup_device=&p;CHECK(!nv_rs_pci_function_present(lease,0,0,0,0,&present)&&present);CHECK(p.references==2);
 lookup_device=NULL;
 u32 v=0xabcdef;CHECK(nv_rs_pci_read32(lease,1,&v)==-EINVAL&&v==0xabcdef);CHECK(nv_rs_pci_read32(lease,sizeof mmio,&v)==-ERANGE);
 CHECK(!nv_rs_pci_write32(lease,4,0x12345678));CHECK(!nv_rs_pci_read32(lease,4,&v)&&v==0x12345678);CHECK(!nv_rs_pci_flush32(lease,4,&v));
 CHECK(!nv_rs_pci_dma_acquire(lease,48));CHECK(!nv_rs_pci_dma_acquire(lease,48));CHECK(nv_rs_pci_negotiate_dma(lease,32)==-EBUSY);CHECK(nv_rs_pci_dma_acquire(lease,32)==-EBUSY);CHECK(p.dev.mask==((1ULL<<48)-1));
 nv_rs_pci_dma_release(lease);CHECK(nv_rs_pci_negotiate_dma(lease,32)==-EBUSY);nv_rs_pci_dma_release(lease);CHECK(!nv_rs_pci_negotiate_dma(lease,32));
 CHECK(nv_rs_pci_negotiate_dma(lease,0)==-EINVAL);CHECK(nv_rs_pci_negotiate_dma(lease,65)==-EINVAL);
 /* Widening raises only the streaming mask: 32-bit leases, old and new, and the coherent mask stay. */
 CHECK(!nv_rs_pci_dma_acquire(lease,32));CHECK(!nv_rs_pci_widen_dma(lease,47));CHECK(p.dev.stream==((1ULL<<47)-1)&&p.dev.mask==UINT32_MAX);
 CHECK(!nv_rs_pci_dma_acquire(lease,32));CHECK(!nv_rs_pci_widen_dma(lease,40));CHECK(p.dev.stream==((1ULL<<47)-1));CHECK(nv_rs_pci_widen_dma(lease,65)==-EINVAL);
 /* One log line when the mask is raised; a refused raise keeps the mask and warns once per device. */
 CHECK(dev_infos==1&&dev_warns==0);fail_at=6;CHECK(nv_rs_pci_widen_dma(lease,64)==-EIO);CHECK(nv_rs_pci_widen_dma(lease,64)==-EIO);fail_at=0;
 CHECK(dev_warns==1&&dev_infos==1&&p.dev.stream==((1ULL<<47)-1));
 nv_rs_pci_dma_release(lease);nv_rs_pci_dma_release(lease);
 p.pcie = true;
 CHECK(!nv_rs_pci_is_suspend_dma_revoked(NULL));
 nv_rs_pci_revoke_bus_master_for_suspend(NULL);
 CHECK(!nv_rs_pci_is_suspend_dma_revoked(lease));
 u64 generation = nv_rs_pci_suspend_dma_gen(lease);
 CHECK(!nv_rs_pci_bus_master(lease, true) && p.master);
 nv_rs_pci_advance_suspend_dma_gen(lease);
 CHECK(nv_rs_pci_suspend_dma_gen(lease) == generation + 1);
 CHECK(!nv_rs_pci_is_suspend_dma_revoked(lease) && p.master);
 CHECK(nv_rs_pci_bus_master_disable_for_gen(lease, generation) == -ESTALE && p.master);
 generation++;
 nv_rs_pci_revoke_bus_master_for_suspend(lease);
 CHECK(nv_rs_pci_is_suspend_dma_revoked(lease) && !p.master);
 CHECK(nv_rs_pci_suspend_dma_gen(lease) == generation + 1);
 CHECK(nv_rs_pci_bus_master(lease, true) == -EACCES && !p.master);
 CHECK(!nv_rs_pci_bus_master(lease, false) && !p.master);
 CHECK(nv_rs_pci_write32_unless_suspend_revoked(NULL, 4, 0xdeadbeef) == -EINVAL);
 CHECK(nv_rs_pci_write32_unless_suspend_revoked(lease, 1, 0xdeadbeef) == -EINVAL);
 CHECK(nv_rs_pci_write32_unless_suspend_revoked(lease, 4, 0xdeadbeef) == -EIO);
 CHECK(!nv_rs_pci_read32(lease, 4, &v) && v == 0x12345678);
 unsigned int ready_calls = 0;
 u32 shared_wptr = 0x11223344u;
 CHECK(nv_rs_pci_call_unless_suspend_revoked(NULL, record_call_unless_revoked, &ready_calls) == -EINVAL && ready_calls == 0);
 CHECK(nv_rs_pci_call_unless_suspend_revoked(lease, record_call_unless_revoked, &ready_calls) == -EIO && ready_calls == 0);
 u32 before_write_state[2] = {0, 0x12345678u};
 CHECK(nv_rs_pci_write32_after_unless_suspend_revoked(lease, 4, 0xdeadbeef, record_before_mmio_write, before_write_state) == -EIO && before_write_state[0] == 0);
 CHECK(nv_rs_pci_store_u32_release_unless_suspend_revoked(NULL, &shared_wptr, 7) == -EINVAL && shared_wptr == 0x11223344u);
 CHECK(nv_rs_pci_store_u32_release_unless_suspend_revoked(lease, NULL, 7) == -EINVAL);
 CHECK(nv_rs_pci_store_u32_release_unless_suspend_revoked(lease, &shared_wptr, 7) == -EIO && shared_wptr == 0x11223344u);
 u32 slot_state = 1;
 CHECK(nv_rs_pci_store_u32_release_for_gen(lease, &slot_state, 2, generation + 1) == -EIO && slot_state == 1);
 CHECK(!nv_rs_pci_clear_suspend_dma_revoked(NULL));
 CHECK(nv_rs_pci_clear_suspend_dma_revoked(lease));
 CHECK(nv_rs_pci_suspend_dma_gen(lease) == generation + 2);
 CHECK(nv_rs_pci_store_u32_release_for_gen(lease, &slot_state, 2, generation) == -ESTALE && slot_state == 1);
 CHECK(!nv_rs_pci_store_u32_release_for_gen(lease, &slot_state, 2, generation + 2) && slot_state == 2);
 CHECK(!nv_rs_pci_bus_master(lease, true) && p.master);
 unsigned int master_clears = p.master_clears;
 CHECK(nv_rs_pci_bus_master_disable_for_gen(lease, generation) == -ESTALE);
 CHECK(p.master && p.master_clears == master_clears);
 CHECK(!nv_rs_pci_bus_master_disable_for_gen(lease, generation + 2) && !p.master);
 CHECK(!nv_rs_pci_clear_suspend_dma_revoked(lease));
 CHECK(!nv_rs_pci_is_suspend_dma_revoked(lease));
 CHECK(!nv_rs_pci_call_unless_suspend_revoked(lease, record_call_unless_revoked, &ready_calls) && ready_calls == 1);
 CHECK(!nv_rs_pci_call_unless_suspend_revoked(lease, NULL, NULL));
 CHECK(!nv_rs_pci_store_u32_release_unless_suspend_revoked(lease, &shared_wptr, 9) && shared_wptr == 9u);
 /* Runtime-PM disabled branch decision matrix: intentional disable takes noresume;
  * in-flight recovery retries once then returns -EAGAIN rather than noresume; stopping returns -ENODEV. */
 CHECK(nv_rs_pci_pm_runtime_disabled_action(false, false, false) == NV_RS_PM_DISABLED_NORESUME);
 CHECK(nv_rs_pci_pm_runtime_disabled_action(false, true, false) == NV_RS_PM_DISABLED_NORESUME);
 CHECK(nv_rs_pci_pm_runtime_disabled_action(true, false, false) == NV_RS_PM_DISABLED_RETRY);
 CHECK(nv_rs_pci_pm_runtime_disabled_action(true, true, false) == NV_RS_PM_DISABLED_EAGAIN);
 CHECK(nv_rs_pci_pm_runtime_disabled_action(false, false, true) == NV_RS_PM_DISABLED_ENODEV);
 CHECK(nv_rs_pci_pm_runtime_disabled_action(true, true, true) == NV_RS_PM_DISABLED_EAGAIN);
 CHECK(nv_rs_pci_check_bar0_write32(NULL, 4) == -EINVAL);
 CHECK(nv_rs_pci_check_bar0_write32(lease, 1) == -EINVAL);
 CHECK(nv_rs_pci_check_bar0_write32(lease, sizeof mmio) == -ERANGE);
 CHECK(!nv_rs_pci_check_bar0_write32(lease, 4));
 CHECK(nv_rs_pci_write32_unless_suspend_revoked(lease, sizeof mmio, 0xdeadbeef) == -ERANGE);
 CHECK(nv_rs_pci_write32_after_unless_suspend_revoked(lease, sizeof mmio, 0xdeadbeef, record_before_mmio_write, before_write_state) == -ERANGE && before_write_state[0] == 0);
 CHECK(!nv_rs_pci_write32_after_unless_suspend_revoked(lease, 4, 0x55aa1234, record_before_mmio_write, before_write_state) && before_write_state[0] == 1);
 CHECK(!nv_rs_pci_read32(lease, 4, &v) && v == 0x55aa1234);
 before_write_state[1] = 0x55aa1234u;
 CHECK(!nv_rs_pci_write32_irq_after(lease, 4, 0x55aa5678, record_before_mmio_write, before_write_state) && before_write_state[0] == 2);
 CHECK(!nv_rs_pci_read32(lease, 4, &v) && v == 0x55aa5678);
 CHECK(!nv_rs_pci_write32_unless_suspend_revoked(lease, 4, 0x55aa1234));
 CHECK(!nv_rs_pci_read32(lease, 4, &v) && v == 0x55aa1234);
 CHECK(!nv_rs_pci_bus_master(lease, true) && p.master);
 CHECK(nv_rs_pci_save_state_master_disabled(&p)==-EIO&&!p.state_saved&&p.saves==0);
 CHECK(!nv_rs_pci_quiesce_dma(lease) && !p.master);
 CHECK(!nv_rs_pci_save_state_master_disabled(&p)&&p.state_saved&&p.saves==1);
 p.command_read_error=-EIO;
 CHECK(nv_rs_pci_save_state_master_disabled(&p)==-EIO&&!p.state_saved&&p.saves==1);
 p.command_read_error=0;
 p.save_corrupts_command = true;
 CHECK(nv_rs_pci_save_state_master_disabled(&p) == -EIO && !p.state_saved && p.saves == 2);
 p.save_corrupts_command = false;
 p.ignore_set_master = true;
 CHECK(nv_rs_pci_bus_master(lease, true) == -EIO && !p.master);
 p.ignore_set_master = false;
 p.command_read_error = -EIO;
 CHECK(nv_rs_pci_bus_master(lease, true) == -EIO && p.master);
 CHECK(nv_rs_pci_bus_master(lease, false) == -EIO && !p.master);
 p.command_read_error = 0;
 CHECK(!nv_rs_pci_bus_master(lease, false) && !p.master);
 CHECK(!nv_rs_pci_bus_master(lease, true) && p.master);
 p.pending_timeout = true;
 CHECK(nv_rs_pci_quiesce_dma(lease) == -ETIMEDOUT);
 p.pending_timeout = false;
 p.device_status = PCI_EXP_DEVSTA_TRPND;
 CHECK(nv_rs_pci_quiesce_dma(lease) == -EIO);
 p.device_status = U16_MAX;
 CHECK(nv_rs_pci_quiesce_dma(lease) == -EIO);
 p.device_status = 0;
 p.device_status_read_error = -EIO;
 CHECK(nv_rs_pci_quiesce_dma(lease) == -EIO);
 p.device_status_read_error = 0;
 p.pcie = false;
 CHECK(nv_rs_pci_quiesce_dma(lease) == -ENODEV);
 p.disconnected = true;
 CHECK(nv_rs_pci_quiesce_dma(lease) == 0);
 p.disconnected = false;
 CHECK(!nv_rs_pci_bus_master(lease,true)&&p.master);CHECK(nv_rs_pci_get(lease));nv_rs_pci_mark_removed(lease);CHECK(nv_rs_pci_is_removed(lease));CHECK(nv_rs_pci_read32(lease,0,&v)==-ENODEV);CHECK(nv_rs_pci_write32(lease,0,0)==-ENODEV);CHECK(nv_rs_pci_write32_unless_suspend_revoked(lease,0,0)==-ENODEV);CHECK(nv_rs_pci_write32_after_unless_suspend_revoked(lease,4,0,record_before_mmio_write,before_write_state)==-ENODEV&&before_write_state[0]==2);CHECK(nv_rs_pci_write32_irq_after(lease,4,0,record_before_mmio_write,before_write_state)==-ENODEV&&before_write_state[0]==2);CHECK(nv_rs_pci_call_unless_suspend_revoked(lease,record_call_unless_revoked,&ready_calls)==-ENODEV&&ready_calls==1);CHECK(nv_rs_pci_store_u32_release_unless_suspend_revoked(lease,&shared_wptr,13)==-ENODEV&&shared_wptr==9u);CHECK(nv_rs_pci_dma_acquire(lease,32)==-ENODEV);CHECK(nv_rs_pci_bus_master(lease,true)==-ENODEV);
 queries=lookup_calls;present=true;CHECK(nv_rs_pci_function_present(lease,0,0,0,0,&present)==-ENODEV&&!present&&lookup_calls==queries);
 mapped=11;physical=22;extent=33;CHECK(nv_rs_pci_bar0_info(lease,&mapped,&physical,&extent)==-ENODEV);
 CHECK(mapped==11&&physical==22&&extent==33);
 nv_rs_pci_put(lease);CHECK(p.references==2&&p.region==1);nv_rs_pci_put(lease);clean(&p);CHECK(!p.master);CHECK(warnings==0);
 /* Exercise the real remove and deferred-drain paths. */
 p=initial();p.pcie=true;
 CHECK(!nv_rs_pci_open(&p,&lease));
 nv_rs_pci_retain_devinit_dma(lease);
 nv_rs_pci_retain_devinit_dma(lease);
 CHECK(fixture_pci_module_refs==1);
 p.pending_timeout=true;
 nv_rs_pci_mark_removed(lease);
 p.driver=NULL;
 CHECK(nv_rs_pci_drain_removed_dma(lease)==-ETIMEDOUT);
 CHECK(nv_rs_pci_drain_removed_dma(lease)==-ETIMEDOUT);
 p.pending_timeout=false;p.master=true;p.dev.locked=true;
 CHECK(nv_rs_pci_drain_removed_dma(lease)==-EBUSY&&p.master);
 p.dev.locked=false;p.driver=&other;
 CHECK(nv_rs_pci_drain_removed_dma(lease)==-EBUSY&&p.master);
 p.driver=NULL;
 CHECK(!nv_rs_pci_drain_removed_dma(lease)&&!p.master);
 /* A new driver can enable DMA before the drained owner's last put. */
 p.driver=&other;
 CHECK(!pci_enable_device_mem(&p));
 pci_set_master(&p);
 nv_rs_pci_put(lease);
 CHECK(p.master&&p.enables==1);
 pci_disable_device(&p);clean(&p);
 CHECK(fixture_pci_module_refs==0);

 /* A rebinding probe owns the device lock. It can drain the old binding
  * before BAR setup, even though the unbound worker cannot take that lock. */
 p=initial();p.pcie=true;p.pending_timeout=true;
 CHECK(!nv_rs_pci_open(&p,&lease));
 nv_rs_pci_retain_devinit_dma(lease);
 nv_rs_pci_mark_removed(lease);
 p.dev.locked=true;
 CHECK(nv_rs_pci_open(&p,&second_lease)==-ETIMEDOUT&&!second_lease);
 CHECK(fixture_pci_module_refs==1&&p.region==1&&p.mappings==1);
 p.pending_timeout=false;
 CHECK(nv_rs_pci_open(&p,&second_lease)==-EAGAIN&&!second_lease);
 CHECK(!nv_rs_pci_drain_removed_dma(lease));
 nv_rs_pci_put(lease);clean(&p);CHECK(fixture_pci_module_refs==0);
 CHECK(!nv_rs_pci_open(&p,&second_lease));
 nv_rs_pci_mark_removed(second_lease);nv_rs_pci_put(second_lease);clean(&p);

 p=initial();p.pcie=true;
 CHECK(!nv_rs_pci_open(&p,&lease));
 CHECK(nv_rs_pci_get(lease));
 p.pending_timeout=true;
 CHECK(nv_rs_pci_quiesce_retained_dma(lease)==-ETIMEDOUT);
 nv_rs_pci_mark_removed(lease);
 CHECK(nv_rs_pci_is_removed(lease)&&!nv_rs_pci_is_disconnected(lease));
 p.disconnected=true;CHECK(nv_rs_pci_is_disconnected(lease));p.disconnected=false;
 nv_rs_pci_put(lease);
 CHECK(nv_rs_pci_open(&p,&second_lease)==-ETIMEDOUT&&!second_lease);
 CHECK(nv_rs_pci_quiesce_dma(lease)==-ENODEV);
 p.driver=NULL;
 CHECK(nv_rs_pci_quiesce_retained_dma(lease)==-ETIMEDOUT);
 CHECK(p.region==1&&p.references==2&&fixture_pci_module_refs==0);
 p.pending_timeout=false;p.driver=&other;p.master=true;
 CHECK(nv_rs_pci_quiesce_retained_dma(lease)==-EBUSY&&p.master);
 p.driver=NULL;
 CHECK(!nv_rs_pci_quiesce_retained_dma(lease)&&!p.master);
 nv_rs_pci_put(lease);
 clean(&p);

 /* The DMA owner blocks unload from activation through drain or disconnect. */
 for (unsigned int recover = 0; recover < 2; recover++) {
     p=initial();p.pcie=true;
     CHECK(!nv_rs_pci_open(&p,&lease));
     CHECK(fixture_pci_module_refs==0);
     fixture_pci_module_going=true;
     CHECK(nv_rs_pci_bus_master(lease,true)==-ENODEV&&!p.master);
     fixture_pci_module_going=false;
     CHECK(!nv_rs_pci_bus_master(lease,true)&&p.master);
     CHECK(fixture_pci_module_refs==1);
     p.command_read_error=-EIO;
     CHECK(nv_rs_pci_bus_master(lease,true)==-EIO&&fixture_pci_module_refs==1);
     nv_rs_pci_retain_removed_dma(lease);
     nv_rs_pci_mark_removed(lease);
     p.driver=NULL;
     CHECK(nv_rs_pci_drain_removed_dma(lease)==-EIO);
     nv_rs_pci_put(lease);
     CHECK(p.region==1&&p.references==2&&p.mappings==1&&fixture_pci_module_refs==1);
     if (recover) {
         p.command_read_error=0;
         CHECK(!nv_rs_pci_drain_removed_dma(lease));
     } else {
         CHECK(nv_rs_pci_drain_removed_dma(lease)==-EIO);
         CHECK(p.region==1&&p.mappings==1);
         p.disconnected=true;
         CHECK(!nv_rs_pci_drain_removed_dma(lease));
     }
     CHECK(fixture_pci_module_refs==1);
     nv_rs_pci_put(lease);
     clean(&p);
     CHECK(fixture_pci_module_refs==0);
 }

 /* A permanent config error must keep the pin and mappings until disconnect. */
 p=initial();p.pcie=true;p.command_read_error=-EIO;
 CHECK(!nv_rs_pci_open(&p,&lease));
 nv_rs_pci_retain_devinit_dma(lease);nv_rs_pci_mark_removed(lease);p.driver=NULL;
 CHECK(nv_rs_pci_drain_removed_dma(lease)==-EIO&&fixture_pci_module_refs==1);
 p.disconnected=true;
 CHECK(!nv_rs_pci_drain_removed_dma(lease));
 nv_rs_pci_put(lease);clean(&p);CHECK(fixture_pci_module_refs==0);
 /* The FLR of an unbound GPU: each refusal comes before the reset, and success needs a function that answers after it
  * without a sign of GSP-RM. The GPU starts as the failed teardown left it: WPR2 set, the core active. */
 p=initial();p.pcie=true;p.master=true;p.d3=true;p.length=SZ_2M;p.pm_cap=0x60;p.pmcsr=3|PCI_PM_CTRL_NO_SOFT_RESET;
 u32 *gsp=&mmio[NV_RS_MOCK_GSP_REG/4];
 const u32 gone[5]={1,1,0x3ff,0,0};
#define KEPT_GSP() (mmio[0]=0x164000a1,gsp[0]=0,gsp[1]=1,gsp[2]=0x3ff,gsp[3]=0x1ffee00,gsp[4]=1)
#define AFTER(boot0,halted,a,b,c,d) (p.boot0_after_reset=(boot0),p.gsp_after_reset[0]=(halted),p.gsp_after_reset[1]=(a),p.gsp_after_reset[2]=(b),p.gsp_after_reset[3]=(c),p.gsp_after_reset[4]=(d))
 KEPT_GSP();AFTER(0x164000a1,1,1,0x3ff,0,0);
 CHECK(nv_rs_pci_flr_unbound(&p)==-EBUSY&&p.master);
 p.driver=NULL;p.no_flr=true;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EOPNOTSUPP&&p.master);
 p.no_flr=false;p.pmcsr=3;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EOPNOTSUPP&&p.d3);
 p.pmcsr=0xffff;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EIO&&p.d3);
 p.pmcsr=3|PCI_PM_CTRL_NO_SOFT_RESET;p.power_error=-EIO;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EIO&&p.d3);
 p.power_error=0;fail_at=4;
 CHECK(nv_rs_pci_flr_unbound(&p)==-ENOMEM);clean(&p);
 fail_at=0;mmio[0]=0x140000a1;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EOPNOTSUPP);clean(&p);
 KEPT_GSP();mmio[0]=UINT32_MAX;
 CHECK(nv_rs_pci_flr_unbound(&p)==-ENODEV);clean(&p);
 KEPT_GSP();p.command_read_error=-EIO;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EIO&&!p.master);clean(&p);
 CHECK(p.resets==0);
 p.command_read_error=0;p.reset_error=-ENOTTY;
 CHECK(nv_rs_pci_flr_unbound(&p)==-ENOTTY&&p.resets==1&&!p.state_saved);
 KEPT_GSP();p.reset_error=0;p.dead_after_reset=true;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EIO&&p.resets==2);
 KEPT_GSP();p.dead_after_reset=false;p.command_read_error=0;p.pending_timeout=true;
 CHECK(nv_rs_pci_flr_unbound(&p)==-ETIMEDOUT&&p.resets==3);
 p.pending_timeout=false;
 /* The FLR "succeeds", but WPR2 stays set, the core stays active, or BAR0 is gone. */
 KEPT_GSP();AFTER(0x164000a1,1,1,0x3ff,0x1ffee00,0);
 CHECK(nv_rs_pci_flr_unbound(&p)==-EIO&&p.resets==4);
 KEPT_GSP();AFTER(0x164000a1,1,1,0x3ff,0,1);
 CHECK(nv_rs_pci_flr_unbound(&p)==-EIO&&p.resets==5);
 KEPT_GSP();AFTER(UINT32_MAX,UINT32_MAX,UINT32_MAX,UINT32_MAX,UINT32_MAX,UINT32_MAX);
 CHECK(nv_rs_pci_flr_unbound(&p)==-ENODEV&&p.resets==6);
 /* The GPU never finishes its own boot: bounded wait, not a pass. */
 KEPT_GSP();AFTER(0x164000a1,1,0,0,0,0);slept_ms=0;
 CHECK(nv_rs_pci_flr_unbound(&p)==-ETIMEDOUT&&p.resets==7&&slept_ms==4000);
 /* The boot progress still reads complete, but the GSP falcon never halts. The state before the reset, where it runs
  * too, is only logged: no wait there. */
 KEPT_GSP();AFTER(0x164000a1,1,1,0x3ff,0,0);p.gsp_after_reset[0]=0;slept_ms=0;
 CHECK(nv_rs_pci_flr_unbound(&p)==-ETIMEDOUT&&p.resets==8&&slept_ms==4000);
 clean(&p);
 KEPT_GSP();AFTER(0x164000a1,1,1,0x3ff,0,0);p.master=true;p.d3=true;
 CHECK(!nv_rs_pci_flr_unbound(&p)&&p.resets==9&&!p.master&&!p.d3&&!memcmp(gsp,gone,sizeof gone));
 clean(&p);
 /* The witness: bit 0 of scratch 30 is set before the reset and read after it. It never decides the result. */
 u32 *scratch=&mmio[0x1478/4];
#define WITNESS(before,survives,after) (KEPT_GSP(),*scratch=(before),p.scratch30_survives=(survives),p.scratch30_after_reset=(after),mmio_writes=0,dev_warns=0)
 WITNESS(2,false,0);
 CHECK(!nv_rs_pci_flr_unbound(&p)&&p.scratch30_at_reset==3&&*scratch==0&&mmio_writes==1&&!dev_warns);
 /* It survives: still released, and the old value is back. */
 WITNESS(2,true,0);
 CHECK(!nv_rs_pci_flr_unbound(&p)&&p.scratch30_at_reset==3&&*scratch==2&&mmio_writes==2&&!dev_warns);
 /* Set before us: not written, and kept if it survives. */
 WITNESS(3,true,0);
 CHECK(!nv_rs_pci_flr_unbound(&p)&&*scratch==3&&!mmio_writes&&!dev_warns);
 WITNESS(3,false,0);
 CHECK(!nv_rs_pci_flr_unbound(&p)&&*scratch==0&&!mmio_writes);
 /* An unreadable register is never written, before or after the reset. */
 WITNESS(UINT32_MAX,true,0);
 CHECK(!nv_rs_pci_flr_unbound(&p)&&*scratch==UINT32_MAX&&!mmio_writes);
 WITNESS(0xbadf1100,true,0);
 CHECK(!nv_rs_pci_flr_unbound(&p)&&*scratch==0xbadf1100&&!mmio_writes);
 /* Unreadable before, set after: not our mark. */
 WITNESS(0xbadf1100,false,1);
 CHECK(!nv_rs_pci_flr_unbound(&p)&&*scratch==1&&!mmio_writes);
 WITNESS(0,false,0xbadf1101);
 CHECK(!nv_rs_pci_flr_unbound(&p)&&*scratch==0xbadf1101&&mmio_writes==1&&dev_warns==1);
 /* Taken back after a failed reset and after failed checks, but not through a function that does not answer. */
 WITNESS(0,true,0);p.reset_error=-ENOTTY;
 CHECK(nv_rs_pci_flr_unbound(&p)==-ENOTTY&&p.scratch30_at_reset==1&&*scratch==0&&mmio_writes==2);
 WITNESS(0,true,0);p.reset_error=0;p.pending_timeout=true;
 CHECK(nv_rs_pci_flr_unbound(&p)==-ETIMEDOUT&&*scratch==0&&mmio_writes==2);
 WITNESS(0,true,0);p.pending_timeout=false;p.gsp_after_reset[4]=1;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EIO&&*scratch==0&&mmio_writes==2);
 WITNESS(0,true,0);p.gsp_after_reset[4]=0;p.dead_after_reset=true;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EIO&&mmio_writes==1&&dev_warns==1);
 /* A state that cannot be saved: no reset, so no mark either. */
 WITNESS(0,true,0);p.dead_after_reset=false;
 CHECK(nv_rs_pci_flr_unbound(&p)==-EIO&&!mmio_writes&&*scratch==0);
 p.command_read_error=0;
 CHECK(!strcmp(nv_rs_pci_witness_result(1,0),"cleared")&&!strcmp(nv_rs_pci_witness_result(1,1),"survived"));
 CHECK(!strcmp(nv_rs_pci_witness_result(0,0),"could not be set")&&!strcmp(nv_rs_pci_witness_result(0xbadf1101,0),"could not be set"));
 CHECK(!strcmp(nv_rs_pci_witness_result(1,0xbadf1100),"unreadable after the reset"));
 clean(&p);
 printf("{\"production_pci_mock_checks\":%u,\"physical_device_access\":false}\n",checks);return 0;
}
