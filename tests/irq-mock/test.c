#define NV_RS_IRQ_HOST_FIXTURE
#include "irq_mock.h"
#include "../../kernel-open/nvidia/irq_adapter.c"
bool nv_rs_pci_get(struct nv_rs_pci*p){if(!p||p->refs<=0)return false;p->refs++;return true;}
void nv_rs_pci_put(struct nv_rs_pci*p){p->refs--;assert(p->refs>=1);}
struct device*nv_rs_pci_device(struct nv_rs_pci*p){return &p->pdev.dev;}
bool nv_rs_pci_is_removed(struct nv_rs_pci*p){return !p||p->removed;}
static bool aer_mmio_blocked;
bool nv_rs_pci_is_aer_mmio_blocked(struct nv_rs_pci*p){return p && aer_mmio_blocked;}
static struct nv_rs_irq *expected_retired;
static struct nv_rs_irq *temporary_owner;
struct ctx {int mask_error,post_sync_mask_error,unmask_error,top_result,masks,unmasks,temporary_arms,tops,threads,fail_mask_on_call;bool remove_on_mask,remove_on_post_sync_mask,remove_on_unmask,remove_on_fail_mask_call,latch_all_bank_on_unmask;unsigned int active_mask,stuck_mask,effective_en;};
static int mask(void*x){struct ctx*c=x;c->masks++;if(c->remove_on_mask)expected_retired->pci->removed=true;if(c->fail_mask_on_call&&c->masks==c->fail_mask_on_call){if(c->remove_on_fail_mask_call)expected_retired->pci->removed=true;return -EIO;}if(c->post_sync_mask_error&&c->masks>=2){if(c->remove_on_post_sync_mask)expected_retired->pci->removed=true;int e=c->post_sync_mask_error;c->post_sync_mask_error=0;return e;}if(c->mask_error)return c->mask_error;c->effective_en&=~(c->active_mask|c->stuck_mask);return 0;}
static int unmask(void*x){struct ctx*c=x;c->unmasks++;assert(requested_handlers>0);assert(!temporary_owner || !temporary_owner->top_lock.locked);if(c->remove_on_unmask)expected_retired->pci->removed=true;if(c->latch_all_bank_on_unmask)expected_retired->all_bank_fail_closed=true;if(c->unmask_error)return c->unmask_error;unsigned int healthy=c->active_mask&~c->stuck_mask;if(c->active_mask&&!healthy)return -EIO;c->effective_en|=healthy;return 0;}
static int unmask_temporary(void *x)
{
    struct ctx *c = x;
    assert(temporary_owner && temporary_owner->top_lock.locked);
    c->temporary_arms++;
    return c->unmask_error;
}
static unsigned int top(void*x,unsigned int i){struct ctx*c=x;(void)i;c->tops++;return c->top_result;}
static void thread(void*x,unsigned int i){struct ctx*c=x;(void)i;c->threads++;}
static const struct nv_rs_irq_ops ops={mask,unmask,top,thread};
static void reset(void){assert(module_refs==0&&allocated_vectors==0&&requested_handlers==0);memset(handlers,0,sizeof(handlers));syncs=hard_syncs=enables=disables=nosync_disables=intx_disabled=intx_enabled=top_lock_acquires=0;top_lock_hook=NULL;attempt_count=rejected_modes=0;fail_alloc=0;fail_request=-1;vector_result=2;choose_mode=PCI_IRQ_MSIX;module_available=1;runtime_kthread=false;on_enable_irq=NULL;temporary_owner=NULL;}
static struct nv_rs_irq *quiesce_race_irq;
static void disarm_before_top_lock(spinlock_t *lock)
{
    (void)lock;
    assert(quiesce_race_irq != NULL);
    assert(!nv_rs_irq_quiesce_hardirq_lost(quiesce_race_irq));
}
static void assert_armed_on_enable(int irq){struct handler*h=&handlers[irq-100];assert(h->used&&h->top(irq,h->cookie)==IRQ_WAKE_THREAD);}
static unsigned int retire_calls;

static void retire(void *owner)
{
    struct nv_rs_irq *o = owner;
    assert(o == expected_retired);
    assert(o->closing);
    assert(requested_handlers == 0);
    assert(allocated_vectors == 1 && module_refs == 1);
    assert(expected_retired->pci->refs == 2);
    /* Once handler teardown begins, concurrent arm/quiesce/bind/fail_closed must be fenced. */
    assert(nv_rs_irq_arm(o) == -ENODEV);
    assert(nv_rs_irq_arm_with(o, unmask, unmask_temporary) == -ENODEV);
    assert(nv_rs_irq_quiesce(o) == -ENODEV);
    assert(nv_rs_irq_quiesce_hardirq_lost(o) == -ENODEV);
    assert(nv_rs_irq_bind(o, &ops, o->context ? o->context : (void *)1) == -ENODEV);
    assert(nv_rs_irq_fail_closed(o) == -ENODEV);
    retire_calls++;
}

int main(void){unsigned tests=0;struct nv_rs_pci pci={.refs=1};struct ctx c={.top_result=NV_RS_IRQ_WAKE_THREAD};struct nv_rs_irq*irq=NULL;
 reset();assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));assert(c.masks==1&&pci.refs==2&&module_refs==1);assert(nv_rs_irq_vectors(irq)==2&&nv_rs_irq_mode(irq)==1);assert(handlers[0].top(100,handlers[0].cookie)==IRQ_NONE&&c.tops==0);assert(!nv_rs_irq_arm(irq)&&enables==2);assert(handlers[0].top(100,handlers[0].cookie)==IRQ_WAKE_THREAD);assert(handlers[0].thread(100,handlers[0].cookie)==IRQ_HANDLED&&c.threads==1);assert(nv_rs_irq_arm(irq)==-EBUSY);assert(!nv_rs_irq_close(irq)&&pci.refs==1&&disables==2);tests++;
 reset();fail_alloc=1;assert(nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq)==-ENOSPC&&!irq&&pci.refs==1);tests++;
 reset();fail_request=1;assert(nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq)==-EBUSY&&!irq&&requested_handlers==0&&syncs==1&&pci.refs==1);tests++;
 reset();c.mask_error=-EIO;assert(nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq)==-EIO&&!irq&&pci.refs==1);c.mask_error=0;tests++;
 reset();choose_mode=PCI_IRQ_LEGACY;vector_result=1;assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));assert(handlers[0].flags==IRQF_SHARED);assert(!nv_rs_irq_arm(irq)&&enables==0);assert(!nv_rs_irq_quiesce(irq)&&disables==0);assert(!nv_rs_irq_close(irq));tests++;
 reset();
 choose_mode = PCI_IRQ_MSI;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(nv_rs_irq_mode(irq) == NV_RS_IRQ_MSI);
 assert(!nv_rs_irq_arm(irq));
 expected_retired = irq;
 c.mask_error = -EIO;
 assert(nv_rs_irq_close_notify(irq, retire) == -EIO);
 assert(retire_calls == 0 && pci.refs == 2 && requested_handlers == 1 && module_refs == 1);
 c.mask_error = 0;
 assert(!nv_rs_irq_close_notify(irq, retire));
 assert(retire_calls == 1 && pci.refs == 1);
 tests++;
 reset();assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));c.unmask_error=-EIO;assert(nv_rs_irq_arm(irq)==-EIO&&enables==2&&disables==2);c.unmask_error=0;assert(!nv_rs_irq_arm(irq)&&enables==4);assert(!nv_rs_irq_close(irq));tests++;
 reset();assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));c.unmask_error=-EIO;c.mask_error=-EBUSY;assert(nv_rs_irq_arm(irq)==-EBUSY&&!irq->armed&&!irq->lines_enabled&&irq->mask_required&&disables==2&&syncs==2&&requested_handlers==2);c.unmask_error=c.mask_error=0;assert(!nv_rs_irq_close(irq));tests++;
 reset();assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));assert(!nv_rs_irq_arm(irq));pci.removed=true;assert(handlers[0].top(100,handlers[0].cookie)==IRQ_NONE);c.mask_error=-EIO;assert(!nv_rs_irq_close(irq));pci.removed=false;c.mask_error=0;tests++;
 reset();module_available=0;assert(nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq)==-ENODEV&&pci.refs==1);tests++;
 reset();assert(nv_rs_irq_prepare(&pci,0,4,&ops,&c,&irq)==-EINVAL);assert(nv_rs_irq_prepare(&pci,7,9,&ops,&c,&irq)==-EINVAL);assert(nv_rs_irq_prepare(&pci,7,4,&ops,NULL,&irq)==-EINVAL);tests++;
 reset();c.top_result=99;assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));assert(!nv_rs_irq_arm(irq));assert(handlers[0].top(100,handlers[0].cookie)==IRQ_NONE);assert(!nv_rs_irq_close(irq));tests++;
 reset();
 vector_result = 8;
 assert(!nv_rs_irq_prepare_cold_pci(&pci, 1, 32, true, true, &ops, &c, &irq));
 assert(attempt_count == 1 && attempt_flags[0] == PCI_IRQ_MSIX);
 assert(attempt_min[0] == 8 && attempt_max[0] == 8);
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 rejected_modes = PCI_IRQ_MSIX | PCI_IRQ_MSI;
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare_cold_pci(&pci, 1, 4, true, true, &ops, &c, &irq));
 assert(attempt_count == 3);
 assert(attempt_flags[0] == PCI_IRQ_MSIX && attempt_min[0] == 4 && attempt_max[0] == 4);
 assert(attempt_flags[1] == PCI_IRQ_MSI && attempt_min[1] == 1 && attempt_max[1] == 1);
 assert(attempt_flags[2] == PCI_IRQ_LEGACY && attempt_min[2] == 1 && attempt_max[2] == 1);
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 fail_request = 1;
 assert(nv_rs_irq_prepare_cold_pci(&pci, 1, 2, true, true, &ops, &c, &irq) == -EBUSY);
 assert(attempt_count == 1 && !irq && !requested_handlers && !allocated_vectors);
 tests++;

 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare_cold_pci(&pci, 2, 4, true, true, &ops, &c, &irq));
 assert(attempt_count == 1 && attempt_flags[0] == PCI_IRQ_LEGACY);
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 assert(nv_rs_irq_prepare_cold_pci(&pci, 0, 4, true, false, &ops, &c, &irq) == -EIO);
 assert(attempt_count == 0 && !irq);
 tests++;

 reset();
 assert(!nv_rs_irq_register_cold_pci(&pci, 1, 2, true, true, &irq));
 assert(requested_handlers == 2 && nv_rs_irq_arm(irq) == -EOPNOTSUPP);
 assert(handlers[0].top(100, handlers[0].cookie) == IRQ_NONE);
 assert(handlers[0].thread(100, handlers[0].cookie) == IRQ_NONE);
 assert(enables == 0 && !nv_rs_irq_close(irq));
 assert(pci.refs == 1 && syncs >= 2);
 tests++;

 reset();
 assert(!nv_rs_irq_register_cold_pci(&pci, 1, 2, true, true, &irq));
 c.mask_error = -ESTALE;
 assert(nv_rs_irq_bind(irq, &ops, &c) == -ESTALE);
 assert(irq->mask_required && nv_rs_irq_arm(irq) == -EOPNOTSUPP);
 assert(nv_rs_irq_close(irq) == -EIO && requested_handlers == 2);
 c.mask_error = 0;
 assert(!nv_rs_irq_close(irq) && pci.refs == 1);
 tests++;

 reset();
 assert(!nv_rs_irq_register_cold_pci(&pci, 1, 2, true, true, &irq));
 c.mask_error = -EIO;
 assert(nv_rs_irq_bind(irq, &ops, &c) == -EIO);
 assert(nv_rs_irq_arm(irq) == -EOPNOTSUPP && enables == 0);
 c.mask_error = 0;
 assert(!nv_rs_irq_bind(irq, &ops, &c));
 assert(nv_rs_irq_bind(irq, &ops, &c) == -EBUSY);
 c.top_result = NV_RS_IRQ_WAKE_THREAD;
 assert(!nv_rs_irq_arm(irq));
 assert(handlers[0].top(100, handlers[0].cookie) == IRQ_WAKE_THREAD);
 assert(handlers[0].thread(100, handlers[0].cookie) == IRQ_HANDLED);
 assert(!nv_rs_irq_close(irq) && pci.refs == 1);
 tests++;

 reset();
 fail_request = 1;
 assert(nv_rs_irq_register_cold_pci(&pci, 1, 2, true, true, &irq) == -EBUSY);
 assert(!irq && !requested_handlers && !allocated_vectors && pci.refs == 1);
 tests++;

 reset();
 runtime_kthread = true;
 choose_mode = PCI_IRQ_MSI;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(module_refs == 0 && pci.refs == 2 && requested_handlers == 1);
 assert(!nv_rs_irq_arm(irq));
 c.mask_error = -EIO;
 assert(nv_rs_irq_close(irq) == -EIO && module_refs == 1 && requested_handlers == 1);
 c.mask_error = 0;
 assert(!nv_rs_irq_close(irq) && module_refs == 0 && pci.refs == 1 && requested_handlers == 0);
 tests++;

 reset();
 runtime_kthread = true;
 choose_mode = PCI_IRQ_MSI;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(module_refs == 0 && pci.refs == 2 && requested_handlers == 1);
 assert(!nv_rs_irq_arm(irq));
 c.mask_error = -EIO;
 module_available = 0;
 assert(!nv_rs_irq_close(irq) && module_refs == 0 && pci.refs == 1 && requested_handlers == 0 && allocated_vectors == 0);
 c.mask_error = 0;
 tests++;

 reset();
 runtime_kthread = true;
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(module_refs == 0 && pci.refs == 2 && requested_handlers == 1);
 assert(!nv_rs_irq_arm(irq));
 c.mask_error = -EIO;
 module_available = 0;
 assert(!nv_rs_irq_close(irq) && module_refs == 0 && pci.refs == 1 && requested_handlers == 0 && allocated_vectors == 0 && intx_disabled == 1 && disables == 0);
 c.mask_error = 0;
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 int masks = c.masks;
 c.mask_error = -EIO;
 assert(!nv_rs_irq_close_lost(irq));
 assert(c.masks == masks && disables == 2 && syncs >= 2);
 assert(pci.refs == 1 && requested_handlers == 0 && allocated_vectors == 0);
 c.mask_error = 0;
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 c.masks = 0;
 c.unmasks = 0;
 c.tops = 0;
 c.post_sync_mask_error = -EIO;
 on_enable_irq = assert_armed_on_enable;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 on_enable_irq = NULL;
 assert(c.masks == 2 && c.tops == 2 && c.unmasks == 1);
 assert(!nv_rs_irq_quiesce(irq));
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 expected_retired = irq;
 c.mask_error = -EIO;
 c.remove_on_mask = true;
 syncs = 0;
 disables = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(disables == 2 && syncs == 2);
 c.remove_on_mask = false;
 c.mask_error = 0;
 pci.removed = false;
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 expected_retired = irq;
 c.masks = 0;
 c.unmasks = 0;
 c.post_sync_mask_error = -EIO;
 c.remove_on_post_sync_mask = true;
 syncs = 0;
 disables = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(c.masks == 2 && c.unmasks == 0 && disables == 2 && syncs == 2);
 c.remove_on_post_sync_mask = false;
 pci.removed = false;
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 c.masks = 0;
 c.unmask_error = -EIO;
 c.post_sync_mask_error = -EBUSY;
 assert(nv_rs_irq_arm(irq) == -EBUSY);
 assert(enables == 2 && disables == 2 && syncs == 2 && c.masks == 2);
 c.unmask_error = 0;
 c.mask_error = -EBUSY;
 assert(nv_rs_irq_close(irq) == -EBUSY);
 assert(requested_handlers == 2 && allocated_vectors == 2 && pci.refs == 2);
 c.mask_error = 0;
 assert(!nv_rs_irq_close(irq));
 assert(requested_handlers == 0 && allocated_vectors == 0 && pci.refs == 1);
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 expected_retired = irq;
 c.masks = 0;
 c.unmasks = 0;
 c.post_sync_mask_error = -EIO;
 c.unmask_error = -EIO;
 c.remove_on_unmask = true;
 syncs = 0;
 disables = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(!irq->armed && !irq->lines_enabled && !irq->mask_required);
 assert(c.masks == 2 && c.unmasks == 1 && disables == 4 && syncs == 4);
 c.unmask_error = 0;
 c.remove_on_unmask = false;
 pci.removed = false;
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 expected_retired = irq;
 c.masks = 0;
 c.unmasks = 0;
 c.post_sync_mask_error = -EIO;
 c.unmask_error = -EIO;
 c.fail_mask_on_call = 4;
 c.remove_on_fail_mask_call = true;
 syncs = 0;
 disables = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(!irq->armed && !irq->lines_enabled && !irq->mask_required);
 assert(c.masks == 4 && c.unmasks == 1 && disables == 4 && syncs == 4);
 c.unmask_error = 0;
 c.fail_mask_on_call = 0;
 c.remove_on_fail_mask_call = false;
 pci.removed = false;
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* Final rollback unmask failure must disarm C state and keep mask_required set. */
 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 c.masks = 0;
 c.unmasks = 0;
 c.post_sync_mask_error = -EIO;
 c.unmask_error = -EIO;
 c.fail_mask_on_call = 4;
 syncs = 0;
 disables = 0;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(!irq->armed && !irq->lines_enabled && irq->mask_required);
 assert(c.masks == 4 && c.unmasks == 2);
 c.unmask_error = 0;
 c.fail_mask_on_call = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(!irq->armed && !irq->lines_enabled && !irq->mask_required);
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* Rollback unmask failure followed by mask #3 failure must also disarm C state. */
 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 c.masks = 0;
 c.unmasks = 0;
 c.post_sync_mask_error = -EIO;
 c.unmask_error = -EIO;
 c.fail_mask_on_call = 3;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(!irq->armed && !irq->lines_enabled && irq->mask_required);
 assert(c.masks == 3 && c.unmasks == 1);
 c.unmask_error = 0;
 c.fail_mask_on_call = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(!irq->armed && !irq->lines_enabled && !irq->mask_required);
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* First-mask -ESTALE (restore failed in Rust) must disarm C, sync lines, and latch mask_required. */
 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 c.masks = 0;
 c.unmasks = 0;
 c.mask_error = -ESTALE;
 syncs = 0;
 disables = 0;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(!irq->armed && !irq->lines_enabled && irq->mask_required);
 assert(c.masks == 1 && c.unmasks == 0 && disables == 2 && syncs == 2);
 c.mask_error = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(!irq->armed && !irq->lines_enabled && !irq->mask_required);
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* INTx owner on first-mask -ESTALE must inhibit device INTx without disabling
  * the shared Linux IRQ line, and restore device INTx on successful re-arm or retry quiesce. */
 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 c.mask_error = -ESTALE;
 syncs = 0;
 disables = 0;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(!irq->armed && !irq->lines_enabled && irq->mask_required && irq->intx_inhibited);
 assert(disables == 0 && syncs == 1 && intx_disabled == 1 && intx_enabled == 0);
 c.mask_error = 0;
 assert(!nv_rs_irq_arm(irq));
 assert(irq->armed && !irq->mask_required && !irq->intx_inhibited && intx_enabled == 1);
 c.mask_error = -ESTALE;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(!irq->armed && irq->mask_required && irq->intx_inhibited && intx_disabled == 2);
 c.mask_error = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(!irq->armed && !irq->mask_required && !irq->intx_inhibited && intx_enabled == 2);
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* INTx owner in nv_rs_irq_arm when unmask fails, first mask succeeds, and post-sync
  * mask fails must inhibit device INTx without touching the shared Linux IRQ line,
  * latch mask_required, and restore device INTx on clean recovery. */
 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 c.masks = 0;
 c.unmask_error = -EIO;
 c.post_sync_mask_error = -EIO;
 disables = 0;
 syncs = 0;
 assert(nv_rs_irq_arm(irq) == -EIO);
 assert(!irq->armed && !irq->lines_enabled && irq->mask_required && irq->intx_inhibited);
 assert(disables == 0 && intx_disabled == 1 && intx_enabled == 0);
 c.unmask_error = 0;
 c.post_sync_mask_error = 0;
 assert(!nv_rs_irq_arm(irq));
 assert(irq->armed && !irq->mask_required && !irq->intx_inhibited && intx_enabled == 1);
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* INTx owner in nv_rs_irq_arm when unmask fails AND first rollback mask fails must
  * also use the unified fail-closed disarm helper: inhibit device INTx without touching
  * the shared Linux IRQ line, keep C/Rust disarmed, latch mask_required, and restore
  * device INTx cleanly on recovery. */
 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 c.masks = 0;
 c.unmask_error = -EIO;
 c.mask_error = -EBUSY;
 disables = 0;
 syncs = 0;
 assert(nv_rs_irq_arm(irq) == -EBUSY);
 assert(!irq->armed && !irq->lines_enabled && irq->mask_required && irq->intx_inhibited);
 assert(disables == 0 && syncs == 1 && intx_disabled == 1 && intx_enabled == 0);
 c.unmask_error = 0;
 c.mask_error = 0;
 assert(!nv_rs_irq_arm(irq));
 assert(irq->armed && !irq->mask_required && !irq->intx_inhibited && intx_enabled == 1);
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* Partial-quarantine rollback (healthy PGRAPH=0x1000, quarantined PFIFO=0x100):
  * when post-sync mask fails during nv_rs_irq_quiesce, rollback unmask must restore
  * healthy PGRAPH while leaving quarantined PFIFO masked and keeping armed=true. */
 reset();
 c.active_mask = 0x1000u;
 c.stuck_mask = 0x0100u;
 c.effective_en = 0u;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 assert(c.effective_en == 0x1000u && irq->armed);
 c.masks = 0;
 c.unmasks = 0;
 c.post_sync_mask_error = -EIO;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(irq->armed && irq->lines_enabled && !irq->mask_required);
 assert(c.masks == 2 && c.unmasks == 1 && c.effective_en == 0x1000u);
 assert(!nv_rs_irq_quiesce(irq));
 assert(!irq->armed && c.effective_en == 0u);
 assert(!nv_rs_irq_close(irq));
 c.active_mask = c.stuck_mask = c.effective_en = 0u;
 tests++;

 /* Post-rearm caller all-bank mask failure on INTx: after nv_rs_irq_arm fails
  * unmask and succeeds rollback mask (leaving armed=false, mask_required=false,
  * intx_inhibited=false), nv_rs_irq_fail_closed inhibits INTx and latches
  * mask_required=true + all_bank_fail_closed=true. Calling nv_rs_irq_quiesce,
  * nv_rs_irq_close, or nv_rs_irq_arm while all_bank_fail_closed is still set
  * MUST fail with -EIO and keep INTx inhibited even when ops.mask returns 0,
  * until nv_rs_irq_clear_all_bank_fail_closed confirms all-bank masking. */
 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 c.unmask_error = -EIO;
 assert(nv_rs_irq_arm(irq) == -EIO);
 assert(!irq->armed && !irq->mask_required && !irq->intx_inhibited && intx_disabled == 0 && intx_enabled == 0);
 assert(nv_rs_irq_fail_closed(irq) == -EIO);
 assert(!irq->armed && irq->mask_required && irq->all_bank_fail_closed && nv_rs_irq_is_all_bank_fail_closed(irq));
 assert(irq->intx_inhibited && intx_disabled == 1 && intx_enabled == 0);
 c.unmask_error = 0;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(irq->mask_required && irq->intx_inhibited && intx_enabled == 0);
 assert(nv_rs_irq_close(irq) == -EIO);
 assert(irq->mask_required && irq->intx_inhibited && intx_enabled == 0);
 assert(nv_rs_irq_arm(irq) == -EIO);
 assert(!irq->armed && irq->intx_inhibited && intx_enabled == 0);
 nv_rs_irq_clear_all_bank_fail_closed(irq);
 assert(!nv_rs_irq_is_all_bank_fail_closed(irq));
 assert(!nv_rs_irq_arm(irq));
 assert(irq->armed && !irq->mask_required && !irq->intx_inhibited && intx_disabled == 1 && intx_enabled == 1);
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* nv_rs_irq_close_lost (hardware_live == false) on an INTx-inhibited owner
  * must NOT re-enable device INTx right before freeing handlers. */
 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(nv_rs_irq_fail_closed(irq) == -EIO);
 assert(!irq->armed && irq->mask_required && irq->all_bank_fail_closed && irq->intx_inhibited && intx_disabled == 1 && intx_enabled == 0);
 assert(!nv_rs_irq_close_lost(irq));
 assert(intx_disabled == 1 && intx_enabled == 0 && requested_handlers == 0 && allocated_vectors == 0);
 tests++;

 /* Fail-closing an unbound cold owner (ops.mask == NULL, context == NULL) must
  * inhibit INTx and latch mask_required + all_bank_fail_closed without crashing
  * irq_quiesce/close. Even after nv_rs_irq_bind verifies ops.mask, INTx remains
  * inhibited and quiesce/close stay refused until nv_rs_irq_clear_all_bank_fail_closed
  * confirms all-bank PMC masking succeeded. */
 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_register_cold_pci(&pci, 0, 0, false, true, &irq));
 assert(nv_rs_irq_fail_closed(irq) == -EIO);
 assert(!irq->armed && irq->mask_required && irq->all_bank_fail_closed && irq->intx_inhibited && intx_disabled == 1 && intx_enabled == 0);
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(nv_rs_irq_close(irq) == -EIO);
 assert(!nv_rs_irq_bind(irq, &ops, &c));
 assert(irq->mask_required && irq->intx_inhibited && intx_disabled == 1 && intx_enabled == 0);
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(nv_rs_irq_close(irq) == -EIO);
 nv_rs_irq_clear_all_bank_fail_closed(irq);
 assert(!nv_rs_irq_quiesce(irq));
 assert(!irq->mask_required && !irq->intx_inhibited && intx_disabled == 1 && intx_enabled == 1);
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* Non-ESTALE ops.mask failure during irq_quiesce while armed must latch
  * mask_required=true (leaving armed/lines_enabled intact until recovered),
  * and a subsequent quiesce after mask recovers must clear mask_required and close. */
 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 c.mask_error = -EIO;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 assert(irq->armed && irq->lines_enabled && irq->mask_required);
 c.mask_error = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(!irq->armed && !irq->lines_enabled && !irq->mask_required);
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* Removed device clears all_bank_fail_closed without restoring INTx so hot-unplug
  * teardown completes cleanly. */
 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(nv_rs_irq_fail_closed(irq) == -EIO);
 assert(irq->all_bank_fail_closed && irq->intx_inhibited && intx_disabled == 1 && intx_enabled == 0);
 pci.removed = true;
 assert(!nv_rs_irq_close(irq));
 assert(intx_disabled == 1 && intx_enabled == 0 && requested_handlers == 0 && allocated_vectors == 0);
 tests++;

 /* If all_bank_fail_closed is latched during nv_rs_irq_arm's unmask-failure rollback,
  * stall-only ops.mask succeeding must keep mask_required=true and leave INTx inhibited. */
 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 pci.removed = false;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(nv_rs_irq_fail_closed(irq) == -EIO);
 nv_rs_irq_clear_all_bank_fail_closed(irq);
 assert(irq->intx_inhibited && intx_disabled == 1 && intx_enabled == 0);
 expected_retired = irq;
 c.latch_all_bank_on_unmask = true;
 c.unmask_error = -EIO;
 assert(nv_rs_irq_arm(irq) == -EIO);
 c.latch_all_bank_on_unmask = false;
 c.unmask_error = 0;
 assert(!irq->armed && irq->all_bank_fail_closed && irq->mask_required && irq->intx_inhibited && intx_enabled == 0);
 nv_rs_irq_clear_all_bank_fail_closed(irq);
 assert(!nv_rs_irq_close(irq));
 assert(intx_disabled == 1 && intx_enabled == 1);
 tests++;

 reset();
 c.mask_error = 0;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 int original = c.unmasks;
 temporary_owner = irq;
 assert(!nv_rs_irq_arm_with(irq, unmask, unmask_temporary));
 assert(c.temporary_arms == 1 && c.unmasks == original);
 assert(!nv_rs_irq_quiesce(irq));
 assert(!nv_rs_irq_arm_with(irq, unmask_temporary, unmask_temporary));
 assert(c.temporary_arms == 1 && c.unmasks == original + 1);
 assert(!nv_rs_irq_quiesce(irq));
 masks = c.masks;
 c.unmask_error = -EIO;
 assert(nv_rs_irq_arm_with(irq, unmask, unmask_temporary) == -EIO);
 /* Pre-sync + post-sync mask on unmask failure rollback increments c.masks by 2. */
 assert(c.temporary_arms == 2 && c.masks == masks + 2 && disables == 6 && !irq->top_lock.locked);
 c.unmask_error = 0;
 assert(!nv_rs_irq_arm(irq) && c.unmasks == original + 2);
 temporary_owner = NULL;
 assert(!nv_rs_irq_close(irq));
 tests++;

 /* Test 45: failed close keeps !closing so retry/rearm still work; once close
  * begins freeing handlers, closing=true fences arm/quiesce/bind/fail_closed
  * inside retire without invoking unmask or enabling vectors. */
 reset();
 choose_mode = PCI_IRQ_MSI;
 vector_result = 1;
 c.mask_error = 0;
 c.unmask_error = 0;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 c.mask_error = -EIO;
 expected_retired = irq;
 retire_calls = 0;
 assert(nv_rs_irq_close_notify(irq, retire) == -EIO);
 assert(!irq->closing && retire_calls == 0 && requested_handlers == 1);
 c.mask_error = 0;
 int unmasks_before_close = c.unmasks;
 int enables_before_close = enables;
 assert(!nv_rs_irq_close_notify(irq, retire));
 assert(retire_calls == 1 && c.unmasks == unmasks_before_close && enables == enables_before_close);
 tests++;

 reset();
 c.mask_error = 0;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 masks = c.masks;
 c.mask_error = -EIO;
 assert(!nv_rs_irq_quiesce_hardirq_lost(irq));
 assert(c.masks == masks && nosync_disables == 2 && hard_syncs == 2 && disables == 0 && syncs == 0);
 assert(handlers[0].top(100, handlers[0].cookie) == IRQ_NONE);
 assert(requested_handlers == 2 && allocated_vectors == 2 && pci.refs == 2);
 /* Idempotent: second hardirq quiesce must not double-disable lines. */
 assert(!nv_rs_irq_quiesce_hardirq_lost(irq));
 assert(nosync_disables == 2 && hard_syncs == 4 && disables == 0 && syncs == 0);
 /* Deferred close joins IRQ threads without disabling already-disabled lines. */
 assert(!nv_rs_irq_close_lost(irq));
 assert(c.masks == masks && disables == 0 && nosync_disables == 2 && syncs >= 2);
 assert(pci.refs == 1 && requested_handlers == 0 && allocated_vectors == 0);
 c.mask_error = 0;
 tests++;

 /* Simulate forced IRQ threading: nv_rs_irq_top passes the unlocked armed check,
  * then nv_rs_irq_quiesce_hardirq_lost runs and disarms under top_lock before
  * nv_rs_irq_top acquires top_lock. The recheck inside top_lock must prevent
  * ops.top from running. */
 reset();
 c.mask_error = 0;
 c.tops = 0;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 quiesce_race_irq = irq;
 top_lock_hook = disarm_before_top_lock;
 assert(handlers[0].top(100, handlers[0].cookie) == IRQ_NONE);
 assert(c.tops == 0 && top_lock_acquires == 2 && nosync_disables == 2 && hard_syncs == 2);
 quiesce_race_irq = NULL;
 assert(!nv_rs_irq_close_lost(irq));
 assert(pci.refs == 1 && requested_handlers == 0 && allocated_vectors == 0);
 tests++;

 reset();
 /* The frozen link joins Linux handlers without claiming GPU masking.
  * Normal quiescence after reset must retry the deferred mask. */
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 masks = c.masks;
 aer_mmio_blocked = true;
 assert(nv_rs_irq_quiesce(irq) == -EAGAIN);
 assert(!irq->armed && !irq->lines_enabled && irq->mask_required);
 assert(c.masks == masks && disables == 2 && syncs >= 2);
 aer_mmio_blocked = false;
 assert(!nv_rs_irq_quiesce(irq) && !irq->mask_required && c.masks > masks);
 assert(!nv_rs_irq_close(irq));
 tests++;
 reset();
 return tests == 49 ? 0 : 1;
}
