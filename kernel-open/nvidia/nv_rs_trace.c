// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* The nvidia_rs tracepoints (nv_rs_trace.h) and their exported emitters (nv_rs_trace_emit.h). */
#include <linux/module.h>

/* stock divergence SD-5247: default KBUILD_MODNAME builds disable tracepoint registration unless -DNV_RS_GPL_TRACEPOINTS=1. */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_TRACEPOINTS)
#define CREATE_TRACE_POINTS
#include "nv_rs_trace.h"
#else
#include "nv_rs_trace_emit.h"
#endif

void nv_rs_trace_semsurf(u32 kind, u64 obj, u64 index, u64 a, u64 b, s32 status)
{
/* stock divergence SD-5247: default KBUILD_MODNAME builds disable tracepoint registration unless -DNV_RS_GPL_TRACEPOINTS=1. */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_TRACEPOINTS)
	trace_semsurf(kind, obj, index, a, b, status);
#else
	(void)kind; (void)obj; (void)index; (void)a; (void)b; (void)status;
#endif
}
EXPORT_SYMBOL(nv_rs_trace_semsurf);

void nv_rs_trace_kms_flip(u32 kind, u32 head, u64 a, u64 b, s32 status)
{
/* stock divergence SD-5247: default KBUILD_MODNAME builds disable tracepoint registration unless -DNV_RS_GPL_TRACEPOINTS=1. */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_TRACEPOINTS)
	trace_kms_flip(kind, head, a, b, status);
#else
	(void)kind; (void)head; (void)a; (void)b; (void)status;
#endif
}
EXPORT_SYMBOL(nv_rs_trace_kms_flip);

void nv_rs_trace_rm_op(u32 client, u32 escape, u32 id, u32 status)
{
/* stock divergence SD-5247: default KBUILD_MODNAME builds disable tracepoint registration unless -DNV_RS_GPL_TRACEPOINTS=1. */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_TRACEPOINTS)
	trace_rm_op(client, escape, id, status);
#else
	(void)client; (void)escape; (void)id; (void)status;
#endif
}
EXPORT_SYMBOL(nv_rs_trace_rm_op);

void nv_rs_trace_fail(const char *module, const char *func, s64 value, u32 budget_ms)
{
/* stock divergence SD-5247: default KBUILD_MODNAME builds disable tracepoint registration unless -DNV_RS_GPL_TRACEPOINTS=1. */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_TRACEPOINTS)
	trace_fail(module, func, value, budget_ms);
#else
	(void)module; (void)func; (void)value; (void)budget_ms;
#endif
}
EXPORT_SYMBOL(nv_rs_trace_fail);

void nv_rs_trace_rm_alloc(u32 client, u32 object, u32 class_id, u32 status, u64 size)
{
/* stock divergence SD-5247: default KBUILD_MODNAME builds disable tracepoint registration unless -DNV_RS_GPL_TRACEPOINTS=1. */
#if !defined(KBUILD_MODNAME) || defined(NV_RS_GPL_TRACEPOINTS)
	trace_rm_alloc(client, object, class_id, status, size);
#else
	(void)client; (void)object; (void)class_id; (void)status; (void)size;
#endif
}
EXPORT_SYMBOL(nv_rs_trace_rm_alloc);
