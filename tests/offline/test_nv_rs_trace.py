"""Host C unit and parity tests for nv_rs_trace.c, nv_rs_trace.h, and nv_rs_trace_emit.h.

Verifies:
1. Unmodified kernel-open/nvidia/nv_rs_trace.c compiles cleanly against real
   nv_rs_trace.h and kernel-open/common/nv_rs_trace_emit.h in both 2-arg and
   1-arg (Linux >= 6.10 NV_RS_ASSIGN_STR_ONE_ARG) __assign_str modes, and every
   exported nv_rs_trace_*() emitter forwards all arguments identically to its
   trace_*() hook.
2. NV_RS_FAIL (rc), NV_RS_CHECK (expr), and NV_RS_WAIT_TIMEOUT (expired) macros
   evaluate their primary status/condition argument exactly once, return the
   expected value, log/trace only on failure/expiry, and pass -110 (-ETIMEDOUT)
   + budget_ms on timeout (tested under both __KERNEL__ and non-kernel builds).
3. Symbol and enum parity across nv_rs_trace.c (EXPORT_SYMBOL),
   nv_rs_trace_emit.h (__KERNEL__ prototypes + non-kernel stubs), and
   nv_rs_trace.h (TRACE_EVENT + TRACE_DEFINE_ENUM + __print_symbolic tables).
"""

from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
NVIDIA_DIR = ROOT / "kernel-open/nvidia"
COMMON_DIR = ROOT / "kernel-open/common"
TRACE_C = NVIDIA_DIR / "nv_rs_trace.c"
TRACE_H = NVIDIA_DIR / "nv_rs_trace.h"
EMIT_H = COMMON_DIR / "nv_rs_trace_emit.h"
SUBPROCESS_TIMEOUT = 60


MOCK_TYPES_H = r"""
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
#endif
"""

MOCK_PRINTK_H = r"""
#ifndef _MOCK_LINUX_PRINTK_H
#define _MOCK_LINUX_PRINTK_H
void mock_pr_warn(const char *fmt, ...);
#define pr_warn_ratelimited(fmt, ...) mock_pr_warn((fmt), ##__VA_ARGS__)
#endif
"""

MOCK_MODULE_H = r"""
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
#define EXPORT_SYMBOL(sym)
#endif
"""

MOCK_TRACEPOINT_H = r"""
#ifndef _MOCK_LINUX_TRACEPOINT_H
#define _MOCK_LINUX_TRACEPOINT_H
#include <linux/types.h>
#include <stdarg.h>

#define TRACE_DEFINE_ENUM(x)
#define TP_PROTO(...) __VA_ARGS__
#define TP_ARGS(...) __VA_ARGS__
#define TP_STRUCT__entry(...) __VA_ARGS__
#define TP_fast_assign(...) __VA_ARGS__
#define TP_printk(...)

void mock_record_semsurf(u32 kind, u64 obj, u64 index, u64 a, u64 b, s32 status);
void mock_record_kms_flip(u32 kind, u32 head, u64 a, u64 b, s32 status);
void mock_record_rm_op(u32 client, u32 escape, u32 id, u32 status);
void mock_record_rm_alloc(u32 client, u32 object, u32 class_id, u32 status, u64 size);
void mock_record_fail(const char *module, const char *func, s64 value, u32 budget_ms);

/* Expand TRACE_EVENT(name, proto, args, struct_entry, fast_assign, printk) into
 * a real trace_<name>(proto) function that also type-checks fast_assign! */
#define __field(type, item) type item;
#define __string(item, src) const char *item;
#define __get_str(item) (__entry->item)
#ifdef NV_RS_ASSIGN_STR_ONE_ARG
#define __assign_str(dst) (__entry->dst = (dst))
#else
#define __assign_str(dst, src) (__entry->dst = (src))
#endif

#define TRACE_EVENT(name, proto, args, tstruct, assign, print)             \
    static inline void trace_##name(proto)                                 \
    {                                                                      \
        struct { tstruct } __entry_val = { 0 };                            \
        typeof(&__entry_val) __entry = &__entry_val;                       \
        (void)__entry;                                                     \
        assign;                                                            \
        mock_record_##name(args);                                          \
    }
#endif
"""

MOCK_DEFINE_TRACE_H = "/* mock trace/define_trace.h */\n"

HARNESS_KERNEL_C_HEAD = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <linux/printk.h>
#include <linux/types.h>
#include "nv_rs_trace_emit.h"

void mock_record_semsurf(u32 kind, u64 obj, u64 index, u64 a, u64 b, s32 status);
void mock_record_kms_flip(u32 kind, u32 head, u64 a, u64 b, s32 status);
void mock_record_rm_op(u32 client, u32 escape, u32 id, u32 status);
void mock_record_rm_alloc(u32 client, u32 object, u32 class_id, u32 status, u64 size);
void mock_record_fail(const char *module, const char *func, s64 value, u32 budget_ms);

static int warn_calls = 0;
void mock_pr_warn(const char *fmt, ...)
{
    (void)fmt;
    warn_calls++;
}

static struct {
    int calls;
    u32 kind;
    u64 obj, index, a, b;
    s32 status;
} last_semsurf;

void mock_record_semsurf(u32 kind, u64 obj, u64 index, u64 a, u64 b, s32 status)
{
    last_semsurf.calls++;
    last_semsurf.kind = kind;
    last_semsurf.obj = obj;
    last_semsurf.index = index;
    last_semsurf.a = a;
    last_semsurf.b = b;
    last_semsurf.status = status;
}

static struct {
    int calls;
    u32 kind, head;
    u64 a, b;
    s32 status;
} last_flip;

void mock_record_kms_flip(u32 kind, u32 head, u64 a, u64 b, s32 status)
{
    last_flip.calls++;
    last_flip.kind = kind;
    last_flip.head = head;
    last_flip.a = a;
    last_flip.b = b;
    last_flip.status = status;
}

static struct {
    int calls;
    u32 client, escape, id, status;
} last_rm;

void mock_record_rm_op(u32 client, u32 escape, u32 id, u32 status)
{
    last_rm.calls++;
    last_rm.client = client;
    last_rm.escape = escape;
    last_rm.id = id;
    last_rm.status = status;
}

static struct {
    int calls;
    u32 client, object, class_id, status;
    u64 size;
} last_alloc;

void mock_record_rm_alloc(u32 client, u32 object, u32 class_id, u32 status, u64 size)
{
    last_alloc.calls++;
    last_alloc.client = client;
    last_alloc.object = object;
    last_alloc.class_id = class_id;
    last_alloc.status = status;
    last_alloc.size = size;
}

static struct {
    int calls;
    const char *module;
    const char *func;
    s64 value;
    u32 budget_ms;
} last_fail;

void mock_record_fail(const char *module, const char *func, s64 value, u32 budget_ms)
{
    last_fail.calls++;
    last_fail.module = module;
    last_fail.func = func;
    last_fail.value = value;
    last_fail.budget_ms = budget_ms;
}
"""

EVAL_HELPERS_C = r"""
static int side_effect_count = 0;
static int eval_once(int val)
{
    side_effect_count++;
    return val;
}

static bool eval_bool_once(bool val)
{
    side_effect_count++;
    return val;
}
"""

HARNESS_KERNEL_C = (
    HARNESS_KERNEL_C_HEAD
    + EVAL_HELPERS_C
    + r"""
static void test_macros(void)
{
    /* NV_RS_FAIL evaluates rc once, warns, traces with budget_ms=0, and yields rc. */
    side_effect_count = 0;
    warn_calls = 0;
    last_fail.calls = 0;
    int rc = NV_RS_FAIL("nvidia_rs", eval_once(-19), "code=%d", 7);
    assert(rc == -19 && side_effect_count == 1 && warn_calls == 1 && last_fail.calls == 1);
    assert(strcmp(last_fail.module, "nvidia_rs") == 0);
    assert(strcmp(last_fail.func, "test_macros") == 0);
    assert(last_fail.value == -19 && last_fail.budget_ms == 0);

    /* NV_RS_CHECK: zero does not warn or trace; nonzero warns & traces once. */
    side_effect_count = 0;
    long ok = NV_RS_CHECK("nvidia_rs_drm", eval_once(0));
    assert(ok == 0 && side_effect_count == 1 && warn_calls == 1 && last_fail.calls == 1);

    long err = NV_RS_CHECK("nvidia_rs_drm", eval_once(-5));
    assert(err == -5 && side_effect_count == 2 && warn_calls == 2 && last_fail.calls == 2);
    assert(strcmp(last_fail.module, "nvidia_rs_drm") == 0 && last_fail.value == -5 && last_fail.budget_ms == 0);

    /* NV_RS_WAIT_TIMEOUT: false does nothing; true traces -110 (-ETIMEDOUT) and budget_ms. */
    side_effect_count = 0;
    bool exp0 = NV_RS_WAIT_TIMEOUT("nvidia_rs_modeset", eval_bool_once(false), 500, "vblank head=%u", 1u);
    assert(!exp0 && side_effect_count == 1 && warn_calls == 2 && last_fail.calls == 2);

    bool exp1 = NV_RS_WAIT_TIMEOUT("nvidia_rs_modeset", eval_bool_once(true), 500, "vblank head=%u", 1u);
    assert(exp1 && side_effect_count == 2 && warn_calls == 3 && last_fail.calls == 3);
    assert(strcmp(last_fail.module, "nvidia_rs_modeset") == 0);
    assert(last_fail.value == -110 && last_fail.budget_ms == 500);
}

int main(void)
{
    nv_rs_trace_semsurf(NV_RS_SEMSURF_FENCE_TIMEOUT, 0x1234ULL, 5ULL, 100ULL, 99ULL, -110);
    assert(last_semsurf.calls == 1 && last_semsurf.kind == NV_RS_SEMSURF_FENCE_TIMEOUT);
    assert(last_semsurf.obj == 0x1234ULL && last_semsurf.index == 5ULL);
    assert(last_semsurf.a == 100ULL && last_semsurf.b == 99ULL && last_semsurf.status == -110);

    nv_rs_trace_kms_flip(NV_RS_FLIP_COMMIT, 2u, 0xfeedULL, 0xbeefULL, 0);
    assert(last_flip.calls == 1 && last_flip.kind == NV_RS_FLIP_COMMIT && last_flip.head == 2u);
    assert(last_flip.a == 0xfeedULL && last_flip.b == 0xbeefULL && last_flip.status == 0);

    nv_rs_trace_kms_flip(NV_RS_FLIP_FAIL, 3u, 0x1111ULL, 0x2222ULL, -22);
    assert(last_flip.calls == 2 && last_flip.kind == NV_RS_FLIP_FAIL && last_flip.head == 3u);
    assert(last_flip.a == 0x1111ULL && last_flip.b == 0x2222ULL && last_flip.status == -22);

    nv_rs_trace_rm_op(0xc1d00001u, 0x2au, 0x20800101u, 0x56u);
    assert(last_rm.calls == 1 && last_rm.client == 0xc1d00001u && last_rm.escape == 0x2au);
    assert(last_rm.id == 0x20800101u && last_rm.status == 0x56u);

    nv_rs_trace_rm_alloc(0xc1d00001u, 0x5c000001u, 0x40u, 0x51u, 0x123456789ULL);
    assert(last_alloc.calls == 1 && last_alloc.client == 0xc1d00001u && last_alloc.object == 0x5c000001u);
    assert(last_alloc.class_id == 0x40u && last_alloc.status == 0x51u && last_alloc.size == 0x123456789ULL);

    nv_rs_trace_fail("nvidia_rs", "probe", -22, 250u);
    assert(last_fail.calls == 1 && strcmp(last_fail.module, "nvidia_rs") == 0);
    assert(strcmp(last_fail.func, "probe") == 0 && last_fail.value == -22 && last_fail.budget_ms == 250u);

    test_macros();
    puts("OK");
    return 0;
}
"""
)

HARNESS_NONKERNEL_C = (
    r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

typedef uint32_t u32;
typedef int64_t s64;

static int warn_calls = 0;
#define pr_warn_ratelimited(...) ((void)(warn_calls++))
#include "nv_rs_trace_emit.h"
"""
    + EVAL_HELPERS_C
    + r"""
int main(void)
{
    nv_rs_trace_semsurf(NV_RS_SEMSURF_ATTACH, 1, 2, 3, 4, 0);
    nv_rs_trace_kms_flip(NV_RS_FLIP_DONE, 0, 0, 0, 0);
    nv_rs_trace_rm_op(1, 2, 3, 0);
    nv_rs_trace_rm_alloc(1, 2, 3, 0, 4);

    side_effect_count = 0;
    assert(NV_RS_FAIL("host", eval_once(-12), "oom") == -12);
    assert(side_effect_count == 1 && warn_calls == 1);

    assert(NV_RS_CHECK("host", eval_once(0)) == 0);
    assert(side_effect_count == 2 && warn_calls == 1);

    assert(NV_RS_CHECK("host", eval_once(-5)) == -5);
    assert(side_effect_count == 3 && warn_calls == 2);

    assert(NV_RS_WAIT_TIMEOUT("host", eval_bool_once(false), 100, "ack") == false);
    assert(side_effect_count == 4 && warn_calls == 2);

    assert(NV_RS_WAIT_TIMEOUT("host", eval_bool_once(true), 100, "ack") == true);
    assert(side_effect_count == 5 && warn_calls == 3);

    puts("OK");
    return 0;
}
"""
)


def _parse_enum_members(src: str, enum_name: str) -> set[str]:
    match = re.search(rf"\benum\s+{re.escape(enum_name)}\s*\{{([^}}]*)\}}", src, re.S)
    if match is None:
        raise AssertionError(f"enum {enum_name} not found")
    body = re.sub(r"/\*.*?\*/|//[^\n]*", "", match.group(1), flags=re.S)
    members: set[str] = set()
    for raw_entry in body.split(","):
        entry = raw_entry.strip()
        if not entry:
            continue
        ident = re.match(r"([A-Za-z_][A-Za-z0-9_]*)\b(?:\s*=\s*.+)?$", entry, re.S)
        if ident is None:
            raise AssertionError(f"unparseable enum member in {enum_name}: {entry!r}")
        members.add(ident.group(1))
    return members


def _write_mock_headers(inc_dir: Path) -> None:
    (inc_dir / "linux").mkdir(parents=True)
    (inc_dir / "trace").mkdir(parents=True)
    (inc_dir / "linux/types.h").write_text(MOCK_TYPES_H, encoding="utf-8")
    (inc_dir / "linux/printk.h").write_text(MOCK_PRINTK_H, encoding="utf-8")
    (inc_dir / "linux/module.h").write_text(MOCK_MODULE_H, encoding="utf-8")
    (inc_dir / "linux/tracepoint.h").write_text(MOCK_TRACEPOINT_H, encoding="utf-8")
    (inc_dir / "trace/define_trace.h").write_text(MOCK_DEFINE_TRACE_H, encoding="utf-8")


class NvRsTraceTests(unittest.TestCase):
    def _compile_and_run_kernel(self, extra_defines: list[str]) -> None:
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            harness = td / "harness.c"
            harness.write_text(HARNESS_KERNEL_C, encoding="utf-8")
            binary = td / "nv_rs_trace_test"
            cmd = [
                compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wmissing-prototypes",
                "-Wstrict-prototypes",
                "-D__KERNEL__",
                *extra_defines,
                "-I",
                str(inc_dir),
                "-I",
                str(COMMON_DIR),
                "-I",
                str(NVIDIA_DIR),
                str(TRACE_C),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
            self.assertEqual(res.stdout.strip(), "OK")

    def test_kernel_emitters_two_arg_assign_str(self) -> None:
        self._compile_and_run_kernel([])

    def test_kernel_emitters_one_arg_assign_str(self) -> None:
        self._compile_and_run_kernel(["-DNV_RS_ASSIGN_STR_ONE_ARG=1"])

    def test_default_module_build_compiles_without_tracepoints(self) -> None:
        # Default module builds define KBUILD_MODNAME and leave the tracepoint header out; every emitter must still compile.
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            # A default build must never reach the tracepoint machinery: poison both headers so any inclusion fails.
            (inc_dir / "linux/tracepoint.h").write_text('#error "tracepoint.h included in default build"\n', encoding="utf-8")
            (inc_dir / "trace/define_trace.h").write_text('#error "define_trace.h included in default build"\n', encoding="utf-8")
            obj = td / "nv_rs_trace.o"
            cmd = [
                compiler,
                "-std=gnu11",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wmissing-prototypes",
                "-Wstrict-prototypes",
                "-D__KERNEL__",
                '-DKBUILD_MODNAME="nvidia_rs"',
                "-I",
                str(inc_dir),
                "-I",
                str(COMMON_DIR),
                "-I",
                str(NVIDIA_DIR),
                "-c",
                str(TRACE_C),
                "-o",
                str(obj),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            nm = shutil.which("nm")
            if nm:
                res = subprocess.run([nm, "-u", str(obj)], check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
                undefined = [line.split()[-1] for line in res.stdout.splitlines() if line.strip()]
                leaked = [sym for sym in undefined if re.search(r"tracepoint|traceiter|do_trace", sym)]
                self.assertEqual(leaked, [], "default build references kernel tracepoint symbols")

    def test_nonkernel_host_fixture_stubs_and_macros(self) -> None:
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            harness = td / "host_harness.c"
            harness.write_text(HARNESS_NONKERNEL_C, encoding="utf-8")
            binary = td / "nv_rs_trace_host_test"
            cmd = [
                compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-I",
                str(COMMON_DIR),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
            self.assertEqual(res.stdout.strip(), "OK")

    def test_trace_symbol_and_enum_parity(self) -> None:
        trace_c = TRACE_C.read_text(encoding="utf-8")
        trace_h = TRACE_H.read_text(encoding="utf-8")
        emit_h = EMIT_H.read_text(encoding="utf-8")

        exported = set(re.findall(r"EXPORT_SYMBOL\((nv_rs_trace_\w+)\)", trace_c))
        declared = set(re.findall(r"^void\s+(nv_rs_trace_\w+)\(", emit_h, re.M))
        stubbed = set(re.findall(r"^#define\s+(nv_rs_trace_\w+)\(\.\.\.\)", emit_h, re.M))
        events = set(re.findall(r"^TRACE_EVENT\((\w+),", trace_h, re.M))

        self.assertEqual(exported, declared)
        self.assertEqual(exported, stubbed)
        self.assertEqual(exported, {f"nv_rs_trace_{e}" for e in events})
        self.assertEqual(len(exported), 5)

        semsurf_enums = _parse_enum_members(emit_h, "nv_rs_semsurf_kind")
        flip_enums = _parse_enum_members(emit_h, "nv_rs_flip_kind")
        all_enums = semsurf_enums | flip_enums
        defined_enums = set(re.findall(r"TRACE_DEFINE_ENUM\((\w+)\)", trace_h))
        printed_enums = set(re.findall(r"\{\s*(NV_RS_(?:SEMSURF|FLIP)_[A-Z0-9_]+)\s*,", trace_h))

        self.assertEqual(defined_enums, all_enums)
        self.assertEqual(printed_enums, all_enums)

        # Ensure explicit values and omitted trailing commas are parsed as members too.
        self.assertEqual(
            _parse_enum_members("enum sample { A, B = 7, C = (1 << 3) };", "sample"),
            {"A", "B", "C"},
        )


if __name__ == "__main__":
    unittest.main()
