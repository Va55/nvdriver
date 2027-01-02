/* SPDX-License-Identifier: MIT */
/* Linux primitives only. Callback data and GPU/module lifetime belong to Rust. */
#include <linux/slab.h>
#include <linux/errno.h>
#include <linux/hrtimer.h>
#include <linux/ktime.h>
#include <linux/timer.h>
#include <linux/jiffies.h>
#include <linux/mutex.h>
#include <linux/spinlock.h>
#include <linux/version.h>
#include "clock_store_adapter.h"
#include "nano_timer_adapter.h"
struct nv_rs_nano_timer {
#ifndef KBUILD_MODNAME
    struct hrtimer timer;
#endif
    struct timer_list jiffy_timer;
    bool jiffy;
    struct mutex stop_lock;
    spinlock_t state_lock;
    nv_rs_nano_callback callback;
    void *payload;
    bool stopping,closed;
};
static inline int nv_rs_timer_delete_sync(struct timer_list *t)
{
#if defined(NV_RS_HAVE_TIMER_DELETE_SYNC) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 2, 0)
    return timer_delete_sync(t);
#else
    return del_timer_sync(t);
#endif
}
void *nv_rs_nano_payload_alloc(size_t bytes)
{
    if (!nv_rs_clock_store_process_context() || !bytes) return NULL;
    return kzalloc(bytes,GFP_KERNEL);
}
void nv_rs_nano_payload_free(void *payload) { kfree(payload); }
#ifndef KBUILD_MODNAME
static enum hrtimer_restart fire(struct hrtimer *timer)
{
    struct nv_rs_nano_timer *owner=container_of(timer,struct nv_rs_nano_timer,timer);
    /* No state lock is held through client code. cancel/destroy joins this
     * callback before payload ownership can be returned to Rust. */
    owner->callback(owner->payload);
    return HRTIMER_NORESTART;
}
#endif
static void fire_jiffy(struct timer_list *timer)
{
    /* Match stock 580.178.04 common/inc/nv-timer.h: container_of works on all kernel versions. */
    struct nv_rs_nano_timer *owner=container_of(timer,struct nv_rs_nano_timer,jiffy_timer);
    owner->callback(owner->payload);
}
static int create(nv_rs_nano_callback callback,void *payload,
                      struct nv_rs_nano_timer **out,bool jiffy)
{
    struct nv_rs_nano_timer *owner;
    if (!out) return -EINVAL;
    *out=NULL;
    if (!callback || !payload) return -EINVAL;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    owner=kzalloc(sizeof(*owner),GFP_KERNEL);
    if (!owner) return -ENOMEM;
    mutex_init(&owner->stop_lock);
    spin_lock_init(&owner->state_lock);
    owner->callback=callback;owner->payload=payload;
    owner->jiffy=jiffy;
#ifdef KBUILD_MODNAME
    timer_setup(&owner->jiffy_timer,fire_jiffy,0);
#else
    if(jiffy)timer_setup(&owner->jiffy_timer,fire_jiffy,0);
#if defined(NV_RS_HAVE_HRTIMER_SETUP) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 15, 0)
    else hrtimer_setup(&owner->timer,fire,CLOCK_MONOTONIC,HRTIMER_MODE_REL);
#else
    else {hrtimer_init(&owner->timer,CLOCK_MONOTONIC,HRTIMER_MODE_REL);owner->timer.function=fire;}
#endif
#endif
    *out=owner;return 0;
}
int nv_rs_nano_create(nv_rs_nano_callback callback,void *payload,struct nv_rs_nano_timer **out)
{return create(callback,payload,out,false);}
int nv_rs_nano_create_jiffy(nv_rs_nano_callback callback,void *payload,struct nv_rs_nano_timer **out)
{return create(callback,payload,out,true);}
int nv_rs_nano_start(struct nv_rs_nano_timer *owner,u64 ns)
{
    unsigned long flags;
    if (!owner) return -EINVAL;
    spin_lock_irqsave(&owner->state_lock,flags);
    if (owner->closed || owner->stopping) {
        spin_unlock_irqrestore(&owner->state_lock,flags);return -EBUSY;
    }
    /* Closed580 selects jiffies: truncate quotient to u32 BEFORE converting.
     * The separate hrtimer primitive clamps u64 ns to KTIME_MAX so values
     * with bit 63 set cannot wrap into a negative ktime_t. */
#ifdef KBUILD_MODNAME
    /* stock divergence SD-5220: GPL hrtimer is unavailable under KBUILD_MODNAME, so
     * the quotient saturates to u32 instead of truncating (2^32 ms would wrap to 0). */
    mod_timer(&owner->jiffy_timer,jiffies+usecs_to_jiffies((u32)min_t(u64,ns/1000,(u64)(u32)~0U)));
#else
    if(owner->jiffy)mod_timer(&owner->jiffy_timer,jiffies+usecs_to_jiffies((u32)(ns/1000)));
    else hrtimer_start(&owner->timer,ns_to_ktime(min_t(u64,ns,(u64)KTIME_MAX)),HRTIMER_MODE_REL);
#endif
    spin_unlock_irqrestore(&owner->state_lock,flags);return 0;
}
int nv_rs_nano_cancel(struct nv_rs_nano_timer *owner,u32 *was_active)
{
    unsigned long flags;
    int active;
    if (!owner || !was_active) return -EINVAL;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    mutex_lock(&owner->stop_lock);
    spin_lock_irqsave(&owner->state_lock,flags);
    if (owner->closed) {
        spin_unlock_irqrestore(&owner->state_lock,flags);
        mutex_unlock(&owner->stop_lock);return -EINVAL;
    }
    owner->stopping=true;
    spin_unlock_irqrestore(&owner->state_lock,flags);
#ifdef KBUILD_MODNAME
    active=nv_rs_timer_delete_sync(&owner->jiffy_timer);
#else
    active=owner->jiffy?nv_rs_timer_delete_sync(&owner->jiffy_timer):hrtimer_cancel(&owner->timer);
#endif
    spin_lock_irqsave(&owner->state_lock,flags);
    owner->stopping=false;
    spin_unlock_irqrestore(&owner->state_lock,flags);
    mutex_unlock(&owner->stop_lock);
    *was_active=!!active;return 0;
}
int nv_rs_nano_destroy(struct nv_rs_nano_timer *owner)
{
    unsigned long flags;
    if (!owner) return -EINVAL;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    /* Owning Rust requires exclusive access and prevents further API calls
     * after this point. Serialized cancel/destroy must not run from fire(). */
    mutex_lock(&owner->stop_lock);
    spin_lock_irqsave(&owner->state_lock,flags);
    owner->closed=true;owner->stopping=true;
    spin_unlock_irqrestore(&owner->state_lock,flags);
#ifdef KBUILD_MODNAME
    nv_rs_timer_delete_sync(&owner->jiffy_timer);
#else
    if(owner->jiffy)nv_rs_timer_delete_sync(&owner->jiffy_timer);else hrtimer_cancel(&owner->timer);
#endif
    mutex_unlock(&owner->stop_lock);
    kfree(owner);return 0;
}
