/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_FILE_CLEANUP_H
#define NV_RS_FILE_CLEANUP_H
/* Retained final-fput cleanup. Successful close destroys its complete context;
 * failure preserves all Rust/OS ownership and one independent module pin.
 * Queue destruction must follow admission shutdown and joins the last worker
 * even when that worker has just released its final module reference. */
#ifndef NV_RS_FILE_CLEANUP_HOST_FIXTURE
#include <linux/module.h>
#include <linux/workqueue.h>
#include "nv_rs_wq.h"
#endif
struct nv_rs_file_cleanup_queue {struct workqueue_struct *work;};
struct nv_rs_file_cleanup {
    struct delayed_work retry;
    struct nv_rs_file_cleanup_queue *queue;
    void *context;
    int (*close)(void *);
    void (*destroy)(void *);
};
static void nv_rs_file_cleanup_worker(struct work_struct *work)
{
    struct nv_rs_file_cleanup *item=container_of(to_delayed_work(work),struct nv_rs_file_cleanup,retry);
    int result=item->close(item->context);
    if(result) {
        pr_warn_ratelimited("nvidia_rs: retaining RM file for failed-close retry (%d)\n",result);
        /* This is the sole retry owner. Requeue before returning, with its
         * existing pin; no additional reference is acquired for a retry. */
        WARN_ON_ONCE(!queue_delayed_work(item->queue->work,&item->retry,msecs_to_jiffies(100)));
        return;
    }
    /* destroy may free the embedded delayed_work. No item/context access after
     * this handoff. Exit's destroy_workqueue joins the returning worker. */
    item->destroy(item->context);
    module_put(THIS_MODULE);
}
static int nv_rs_file_cleanup_queue_init(struct nv_rs_file_cleanup_queue *queue)
{
#ifdef __KERNEL__
    /* Non-GPL: flush_workqueue is EXPORT_SYMBOL, so the shared system queue is used. */
    queue->work = NV_RS_SYSTEM_PERCPU_WQ;
    return 0;
#else
    queue->work=alloc_ordered_workqueue("nvidia_rs_file_cleanup",WQ_MEM_RECLAIM);
    return queue->work?0:-ENOMEM;
#endif
}
static void nv_rs_file_cleanup_queue_destroy(struct nv_rs_file_cleanup_queue *queue)
{
#ifdef __KERNEL__
    if (queue->work) {
        flush_workqueue(queue->work);
        queue->work = NULL;
    }
#else
    if(queue->work){destroy_workqueue(queue->work);queue->work=NULL;}
#endif
}
static void nv_rs_file_cleanup_init(struct nv_rs_file_cleanup *item,
        struct nv_rs_file_cleanup_queue *queue,void *context,
        int (*close)(void *),void (*destroy)(void *))
{
    INIT_DELAYED_WORK(&item->retry,nv_rs_file_cleanup_worker);
    item->queue=queue;item->context=context;item->close=close;item->destroy=destroy;
}
/* Called once, in the active VFS module context. Caller removes private_data
 * before transfer. A successful synchronous close needs no extra module pin.
 * On failure the complete item becomes workqueue-owned, including its state. */
static int nv_rs_file_cleanup_retire(struct nv_rs_file_cleanup *item)
{
    int result=item->close(item->context);
    if(!result){item->destroy(item->context);return 0;}
    /* The current .owner-protected VFS operation proves module liveness. */
    __module_get(THIS_MODULE);
    WARN_ON_ONCE(!queue_delayed_work(item->queue->work,&item->retry,msecs_to_jiffies(100)));
    return result;
}
#endif
