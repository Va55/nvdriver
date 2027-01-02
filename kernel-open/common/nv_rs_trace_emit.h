/* SPDX-License-Identifier: MIT */
/*
 * Tracing and failure reporting shared by nvidia_rs, nvidia_rs_modeset and nvidia_rs_drm.
 *
 * The tracepoints live once, in nvidia_rs.ko (nvidia/nv_rs_trace.h); the other modules and the
 * Rust core call the exported nv_rs_trace_*() emitters declared here.
 *
 * Every error path reports itself through one of these (tools/check_silent_errors.py looks for others):
 *   NV_RS_FAIL(module, rc, fmt, ...)    log "module: function: message", trace it, yield rc
 *   NV_RS_CHECK(module, expr)           evaluate an int status; nonzero is logged and traced
 *   NV_RS_WAIT_TIMEOUT(module, expired, budget_ms, fmt, ...)
 *                                       a wait whose budget ran out says what it waited for
 * A path that is silent on purpose carries a `silent-ok: <reason>` comment.
 */
#ifndef NV_RS_TRACE_EMIT_H
#define NV_RS_TRACE_EMIT_H

#ifdef __KERNEL__
#include <linux/printk.h>
#include <linux/types.h>
#else
/* Host fixtures (the tests/ mocks) compile the shims without the kernel: report on stderr, no trace. */
#include <stdio.h>
#ifndef pr_warn_ratelimited
#define pr_warn_ratelimited(...) fprintf(stderr, __VA_ARGS__)
#endif
#define nv_rs_trace_fail(...) ((void)0)
#endif

enum nv_rs_semsurf_kind {
	NV_RS_SEMSURF_WAITER_REGISTER,
	NV_RS_SEMSURF_WAITER_FIRE,
	NV_RS_SEMSURF_SET_VALUE,
	NV_RS_SEMSURF_FENCE_CREATE,
	NV_RS_SEMSURF_FENCE_SIGNAL,
	NV_RS_SEMSURF_FENCE_TIMEOUT,
	NV_RS_SEMSURF_WAIT_ARM,
	NV_RS_SEMSURF_WAIT_ON,
	NV_RS_SEMSURF_WAIT_FIRE,
	NV_RS_SEMSURF_ATTACH,
};

enum nv_rs_flip_kind {
	NV_RS_FLIP_COMMIT,
	NV_RS_FLIP_DONE,
	NV_RS_FLIP_FAIL,
};

#ifdef __KERNEL__
void nv_rs_trace_semsurf(u32 kind, u64 obj, u64 index, u64 a, u64 b, s32 status);
void nv_rs_trace_kms_flip(u32 kind, u32 head, u64 a, u64 b, s32 status);
void nv_rs_trace_rm_op(u32 client, u32 escape, u32 id, u32 status);
void nv_rs_trace_rm_alloc(u32 client, u32 object, u32 class_id, u32 status, u64 size);
void nv_rs_trace_fail(const char *module, const char *func, s64 value, u32 budget_ms);
#else
#define nv_rs_trace_semsurf(...) ((void)0)
#define nv_rs_trace_kms_flip(...) ((void)0)
#define nv_rs_trace_rm_op(...) ((void)0)
#define nv_rs_trace_rm_alloc(...) ((void)0)
#endif

#define NV_RS_FAIL(module, rc, fmt, ...)                                                    \
	({                                                                                  \
		__typeof__(rc) __nv_rs_rc = (rc);                                           \
		pr_warn_ratelimited(module ": %s: " fmt "\n", __func__, ##__VA_ARGS__);     \
		nv_rs_trace_fail(module, __func__, (s64)__nv_rs_rc, 0);                     \
		__nv_rs_rc;                                                                 \
	})

#define NV_RS_CHECK(module, expr)                                                           \
	({                                                                                  \
		long __nv_rs_st = (long)(expr);                                             \
		if (__nv_rs_st) {                                                           \
			pr_warn_ratelimited(module ": %s: %s = %ld (0x%lx)\n", __func__,    \
					    #expr, __nv_rs_st, __nv_rs_st);                 \
			nv_rs_trace_fail(module, __func__, __nv_rs_st, 0);                  \
		}                                                                           \
		__nv_rs_st;                                                                 \
	})

/* `expired` is the wait's own expiry test (e.g. `ret == 0` after wait_event_timeout). */
#define NV_RS_WAIT_TIMEOUT(module, expired, budget_ms, fmt, ...)                            \
	({                                                                                  \
		bool __nv_rs_exp = (expired);                                               \
		if (__nv_rs_exp) {                                                          \
			u32 __nv_rs_budget = (u32)(budget_ms);                              \
			pr_warn_ratelimited(module ": %s: no " fmt " within %u ms\n",       \
					    __func__, ##__VA_ARGS__, __nv_rs_budget);       \
			nv_rs_trace_fail(module, __func__, -110, __nv_rs_budget);           \
			(void)__nv_rs_budget;                                               \
		}                                                                           \
		__nv_rs_exp;                                                                \
	})

#endif /* NV_RS_TRACE_EMIT_H */
