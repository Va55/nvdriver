/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_THREAD_ADAPTER_H
#define NV_RS_THREAD_ADAPTER_H
#include <linux/types.h>
struct nv_rs_thread_context {
    u64 thread_id;
    u32 cpu;
    u32 in_interrupt;
};
int nv_rs_thread_current(struct nv_rs_thread_context *out);
u32 nv_rs_thread_cpu_id_limit(void);
u64 nv_rs_current_thread_token(void);
#endif
