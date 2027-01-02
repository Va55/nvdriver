/* SPDX-License-Identifier: MIT */
/*
 * Tracepoints of nvidia_rs, nvidia_rs_modeset and nvidia_rs_drm (system "nvidia_rs").
 * Defined once, in nvidia_rs.ko (nv_rs_trace.c); the sibling modules and the Rust core reach
 * them through the plain-C emitters in common/nv_rs_trace_emit.h. Default module
 * builds keep the exported emitter symbols as no-ops (stock divergence SD-5247: Linux
 * tracepoint registration symbols are EXPORT_SYMBOL_GPL); build with
 * -DNV_RS_GPL_TRACEPOINTS=1 (and a GPL-compatible MODULE_LICENSE) to record with
 * `trace-cmd record -e nvidia_rs`.
 */
#undef TRACE_SYSTEM
#define TRACE_SYSTEM nvidia_rs

#if !defined(NV_RS_TRACE_H) || defined(TRACE_HEADER_MULTI_READ)
#define NV_RS_TRACE_H

#include <linux/tracepoint.h>
#include "nv_rs_trace_emit.h"

/* __assign_str(dst, src) became __assign_str(dst) in 6.10 (compat_probes.mk). */
#ifdef NV_RS_ASSIGN_STR_ONE_ARG
#define nv_rs_assign_str(dst, src) __assign_str(dst)
#else
#define nv_rs_assign_str(dst, src) __assign_str(dst, src)
#endif

/* Export the enum values so trace-cmd/perf print the kind names. */
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_WAITER_REGISTER);
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_WAITER_FIRE);
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_SET_VALUE);
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_FENCE_CREATE);
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_FENCE_SIGNAL);
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_FENCE_TIMEOUT);
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_WAIT_ARM);
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_WAIT_ON);
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_WAIT_FIRE);
TRACE_DEFINE_ENUM(NV_RS_SEMSURF_ATTACH);
TRACE_DEFINE_ENUM(NV_RS_FLIP_COMMIT);
TRACE_DEFINE_ENUM(NV_RS_FLIP_DONE);
TRACE_DEFINE_ENUM(NV_RS_FLIP_FAIL);

#define NV_RS_SEMSURF_KINDS                                             \
	{ NV_RS_SEMSURF_WAITER_REGISTER, "waiter_register" },           \
	{ NV_RS_SEMSURF_WAITER_FIRE,     "waiter_fire" },               \
	{ NV_RS_SEMSURF_SET_VALUE,       "set_value" },                 \
	{ NV_RS_SEMSURF_FENCE_CREATE,    "fence_create" },              \
	{ NV_RS_SEMSURF_FENCE_SIGNAL,    "fence_signal" },              \
	{ NV_RS_SEMSURF_FENCE_TIMEOUT,   "fence_timeout" },             \
	{ NV_RS_SEMSURF_WAIT_ARM,        "wait_arm" },                  \
	{ NV_RS_SEMSURF_WAIT_ON,         "wait_on" },                   \
	{ NV_RS_SEMSURF_WAIT_FIRE,       "wait_fire" },                 \
	{ NV_RS_SEMSURF_ATTACH,          "attach" }

/* A semaphore-surface event: obj names the surface or fence context, a and b are event values
 * (register: wait value, current value; set_value: value; fence_*: wait value, fence seqno;
 * fence_timeout: wait value, held value, status -ETIMEDOUT or the errno of a failed read;
 * wait_arm, and wait_on with the awaited fence's context as obj: value to set, awaited seqno). */
TRACE_EVENT(semsurf,
	TP_PROTO(u32 kind, u64 obj, u64 index, u64 a, u64 b, s32 status),
	TP_ARGS(kind, obj, index, a, b, status),
	TP_STRUCT__entry(
		__field(u32, kind)
		__field(u64, obj)
		__field(u64, index)
		__field(u64, a)
		__field(u64, b)
		__field(s32, status)
	),
	TP_fast_assign(
		__entry->kind = kind;
		__entry->obj = obj;
		__entry->index = index;
		__entry->a = a;
		__entry->b = b;
		__entry->status = status;
	),
	TP_printk("%s obj=0x%llx index=%llu a=%llu b=%llu status=%d",
		  __print_symbolic(__entry->kind, NV_RS_SEMSURF_KINDS), __entry->obj,
		  __entry->index, __entry->a, __entry->b, __entry->status)
);

#define NV_RS_FLIP_KINDS                                \
	{ NV_RS_FLIP_COMMIT, "commit" },                \
	{ NV_RS_FLIP_DONE,   "done" },                  \
	{ NV_RS_FLIP_FAIL,   "fail" }

/* A display flip on head hd (perf's macros reserve `head`): a = memory handle id or fb, b = flags or in-fence; status = errno. */
TRACE_EVENT(kms_flip,
	TP_PROTO(u32 kind, u32 hd, u64 a, u64 b, s32 status),
	TP_ARGS(kind, hd, a, b, status),
	TP_STRUCT__entry(
		__field(u32, kind)
		__field(u32, head)
		__field(u64, a)
		__field(u64, b)
		__field(s32, status)
	),
	TP_fast_assign(
		__entry->kind = kind;
		__entry->head = hd;
		__entry->a = a;
		__entry->b = b;
		__entry->status = status;
	),
	TP_printk("%s head=%u a=0x%llx b=0x%llx status=%d",
		  __print_symbolic(__entry->kind, NV_RS_FLIP_KINDS), __entry->head,
		  __entry->a, __entry->b, __entry->status)
);

/* An RM_ALLOC, RM_CONTROL or RM_VID_HEAP_CONTROL ioctl that ended with an RM error: id = class, command or function. */
TRACE_EVENT(rm_op,
	TP_PROTO(u32 client, u32 escape, u32 id, u32 status),
	TP_ARGS(client, escape, id, status),
	TP_STRUCT__entry(
		__field(u32, client)
		__field(u32, escape)
		__field(u32, id)
		__field(u32, status)
	),
	TP_fast_assign(
		__entry->client = client;
		__entry->escape = escape;
		__entry->id = id;
		__entry->status = status;
	),
	TP_printk("client=0x%x escape=0x%x id=0x%x status=0x%x", __entry->client,
		  __entry->escape, __entry->id, __entry->status)
);

/* One event per userspace RM_ALLOC with a decodable RM status at copy_top,
 * including RM failures. The ioctl must have succeeded at that point, so
 * dispatcher rejections such as -EINVAL are excluded. The final copy to
 * userspace can still fail after the event. The client is hRoot, or
 * hObjectNew for a successful root allocation with zero hRoot. */
TRACE_EVENT(rm_alloc,
	TP_PROTO(u32 client, u32 object, u32 class_id, u32 status, u64 size),
	TP_ARGS(client, object, class_id, status, size),
	TP_STRUCT__entry(
		__field(u32, client)
		__field(u32, object)
		__field(u32, class_id)
		__field(u32, status)
		__field(u64, size)
	),
	TP_fast_assign(
		__entry->client = client;
		__entry->object = object;
		__entry->class_id = class_id;
		__entry->status = status;
		__entry->size = size;
	),
	TP_printk("client=0x%x object=0x%x class_id=0x%x status=0x%x size=%llu", __entry->client,
		  __entry->object, __entry->class_id, __entry->status, __entry->size)
);

/* A reported failure (NV_RS_FAIL / NV_RS_CHECK / NV_RS_WAIT_TIMEOUT): where and the value. */
TRACE_EVENT(fail,
	TP_PROTO(const char *module, const char *func, s64 value, u32 budget_ms),
	TP_ARGS(module, func, value, budget_ms),
	TP_STRUCT__entry(
		__string(module, module)
		__string(func, func)
		__field(s64, value)
		__field(u32, budget_ms)
	),
	TP_fast_assign(
		nv_rs_assign_str(module, module);
		nv_rs_assign_str(func, func);
		__entry->value = value;
		__entry->budget_ms = budget_ms;
	),
	TP_printk("%s %s value=%lld budget_ms=%u", __get_str(module), __get_str(func),
		  __entry->value, __entry->budget_ms)
);

#endif /* NV_RS_TRACE_H */

#undef TRACE_INCLUDE_PATH
#define TRACE_INCLUDE_PATH .
#undef TRACE_INCLUDE_FILE
#define TRACE_INCLUDE_FILE nv_rs_trace
#include <trace/define_trace.h>
