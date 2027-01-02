// SPDX-License-Identifier: LicenseRef-MITNC-1.1
#include <linux/errno.h>
#include <linux/interrupt.h>
#include <linux/sched.h>
#include <linux/smp.h>
#include <linux/cpumask.h>
#include "thread_adapter.h"
int nv_rs_thread_current(struct nv_rs_thread_context *out)
{
    unsigned int cpu;
    if (!out)
        return -EINVAL;
    cpu = get_cpu();
    out->cpu = cpu;
    out->in_interrupt = !!in_interrupt();
    /* Match exact580 os_get_current_thread: ISR uses zero, process current PID.
     * This is an identity snapshot, not a task reference or PID-reuse guard. */
    out->thread_id = out->in_interrupt ? 0 : (u64)current->pid;
    put_cpu();
    return 0;
}

u32 nv_rs_thread_cpu_id_limit(void)
{
    return nr_cpu_ids;
}

u64 nv_rs_current_thread_token(void)
{
    return (u64)(uintptr_t)current;
}
