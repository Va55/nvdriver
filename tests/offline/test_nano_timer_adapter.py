"""Exercise kernel-open/nvidia/nano_timer_adapter.c across legacy and 6.15+ timer APIs."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

_VM_TESTS = str(Path(__file__).resolve().parents[2] / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]

PRELUDE = r"""
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;
typedef s64 ktime_t;

#define KTIME_MAX ((s64)~((u64)1 << 63))
#define GFP_KERNEL 0
#define CLOCK_MONOTONIC 1
#define HRTIMER_MODE_REL 1

#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))

struct nv_rs_nano_timer;
typedef void (*nv_rs_nano_callback)(void *payload);

enum hrtimer_restart {
    HRTIMER_NORESTART = 0,
    HRTIMER_RESTART = 1,
};

struct hrtimer {
    enum hrtimer_restart (*function)(struct hrtimer *);
    ktime_t last_delay;
    bool active;
    bool setup_used;
    bool init_used;
};

struct timer_list {
    void (*function)(struct timer_list *);
    unsigned long expires;
    bool active;
};

struct mutex { int locked; };
typedef struct { int locked; } spinlock_t;

static unsigned long jiffies = 1000;
static bool process_ctx = true;
static bool fail_kzalloc = false;
static int allocations = 0;
static u32 last_usecs_arg = 0;
static int del_timer_calls = 0;
static int timer_delete_calls = 0;
static int hrtimer_cancel_calls = 0;
static void (*on_cancel_hook)(struct nv_rs_nano_timer *owner);
static struct nv_rs_nano_timer *hook_owner;

static bool nv_rs_clock_store_process_context(void) { return process_ctx; }

static void *kzalloc(size_t n, int flags)
{
    (void)flags;
    if (fail_kzalloc)
        return NULL;
    void *p = calloc(1, n);
    assert(p);
    ++allocations;
    return p;
}

static void kfree(void *p)
{
    if (!p)
        return;
    assert(allocations > 0);
    --allocations;
    free(p);
}

static inline void mutex_init(struct mutex *m) { m->locked = 0; }
static inline void mutex_lock(struct mutex *m) { assert(m->locked == 0); m->locked = 1; }
static inline void mutex_unlock(struct mutex *m) { assert(m->locked == 1); m->locked = 0; }

static inline void spin_lock_init(spinlock_t *l) { l->locked = 0; }
#define spin_lock_irqsave(l, flags) do { (flags) = 0x55UL; assert((l)->locked == 0); (l)->locked = 1; } while (0)
#define spin_unlock_irqrestore(l, flags) do { assert((flags) == 0x55UL && (l)->locked == 1); (l)->locked = 0; } while (0)

static inline ktime_t ns_to_ktime(u64 ns) { return (ktime_t)ns; }

static inline unsigned long usecs_to_jiffies(const unsigned int u)
{
    last_usecs_arg = u;
    return (unsigned long)(u / 1000U + 1U);
}

static inline void timer_setup(struct timer_list *t, void (*fn)(struct timer_list *), unsigned int flags)
{
    (void)flags;
    t->function = fn;
    t->expires = 0;
    t->active = false;
}

static inline int mod_timer(struct timer_list *t, unsigned long expires)
{
    int was = t->active ? 1 : 0;
    t->expires = expires;
    t->active = true;
    return was;
}

static inline int timer_delete_sync(struct timer_list *t)
{
    ++timer_delete_calls;
    if (on_cancel_hook)
        on_cancel_hook(hook_owner);
    int was = t->active ? 1 : 0;
    t->active = false;
    return was;
}

static inline int del_timer_sync(struct timer_list *t)
{
    ++del_timer_calls;
    if (on_cancel_hook)
        on_cancel_hook(hook_owner);
    int was = t->active ? 1 : 0;
    t->active = false;
    return was;
}

static inline void hrtimer_setup(struct hrtimer *t,
                                 enum hrtimer_restart (*fn)(struct hrtimer *),
                                 int clock_id, int mode)
{
    assert(clock_id == CLOCK_MONOTONIC && mode == HRTIMER_MODE_REL);
    t->function = fn;
    t->active = false;
    t->setup_used = true;
    t->init_used = false;
}

static inline void hrtimer_init(struct hrtimer *t, int clock_id, int mode)
{
    assert(clock_id == CLOCK_MONOTONIC && mode == HRTIMER_MODE_REL);
    t->function = NULL;
    t->active = false;
    t->init_used = true;
    t->setup_used = false;
}

static inline void hrtimer_start(struct hrtimer *t, ktime_t tim, int mode)
{
    assert(mode == HRTIMER_MODE_REL);
    t->last_delay = tim;
    t->active = true;
}

static inline int hrtimer_cancel(struct hrtimer *t)
{
    ++hrtimer_cancel_calls;
    if (on_cancel_hook)
        on_cancel_hook(hook_owner);
    int was = t->active ? 1 : 0;
    t->active = false;
    return was;
}

void *nv_rs_nano_payload_alloc(size_t bytes);
void nv_rs_nano_payload_free(void *payload);
int nv_rs_nano_create(nv_rs_nano_callback callback, void *payload, struct nv_rs_nano_timer **out);
int nv_rs_nano_create_jiffy(nv_rs_nano_callback callback, void *payload, struct nv_rs_nano_timer **out);
int nv_rs_nano_start(struct nv_rs_nano_timer *owner, u64 ns);
int nv_rs_nano_cancel(struct nv_rs_nano_timer *owner, u32 *was_active);
int nv_rs_nano_destroy(struct nv_rs_nano_timer *owner);
"""

MAIN = r"""
static int cb_count = 0;
static void *cb_last_payload = NULL;
static int reentrant_start_rc = 0;

static void test_cb(void *payload)
{
    ++cb_count;
    cb_last_payload = payload;
}

static void reentrant_start_during_cancel(struct nv_rs_nano_timer *owner)
{
    reentrant_start_rc = nv_rs_nano_start(owner, 1000ULL);
}

static void test_payload_and_arg_guards(void)
{
    struct nv_rs_nano_timer *sentinel = (struct nv_rs_nano_timer *)(uintptr_t)0xdeadbeefULL;
    struct nv_rs_nano_timer *out = sentinel;
    int payload_tag = 42;
    u32 active = 99;

    /* Payload alloc rejects zero bytes and atomic context. */
    assert(nv_rs_nano_payload_alloc(0) == NULL);
    process_ctx = false;
    assert(nv_rs_nano_payload_alloc(16) == NULL);
    process_ctx = true;
    void *p = nv_rs_nano_payload_alloc(32);
    assert(p != NULL);
    for (size_t i = 0; i < 32; ++i)
        assert(((uint8_t *)p)[i] == 0);
    nv_rs_nano_payload_free(p);
    nv_rs_nano_payload_free(NULL);
    assert(allocations == 0);

    /* Create validation and error paths. */
    assert(nv_rs_nano_create(test_cb, &payload_tag, NULL) == -EINVAL);
    out = sentinel;
    assert(nv_rs_nano_create(NULL, &payload_tag, &out) == -EINVAL && out == NULL);
    out = sentinel;
    assert(nv_rs_nano_create(test_cb, NULL, &out) == -EINVAL && out == NULL);

    process_ctx = false;
    out = sentinel;
    assert(nv_rs_nano_create(test_cb, &payload_tag, &out) == -EWOULDBLOCK && out == NULL);
    process_ctx = true;

    fail_kzalloc = true;
    out = sentinel;
    assert(nv_rs_nano_create(test_cb, &payload_tag, &out) == -ENOMEM && out == NULL);
    fail_kzalloc = false;

    assert(nv_rs_nano_start(NULL, 100) == -EINVAL);
    assert(nv_rs_nano_cancel(NULL, &active) == -EINVAL);
    assert(nv_rs_nano_destroy(NULL) == -EINVAL);
    assert(allocations == 0);
}

static void test_hrtimer_lifecycle_and_ktime_clamp(void)
{
    struct nv_rs_nano_timer *t = NULL;
    int payload = 123;
    u32 was_active = 99;

    assert(nv_rs_nano_create(test_cb, &payload, &t) == 0 && t != NULL);
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 15, 0)
    assert(t->timer.setup_used && !t->timer.init_used);
#else
    assert(t->timer.init_used && !t->timer.setup_used);
#endif
    assert(nv_rs_nano_cancel(t, NULL) == -EINVAL);

    /* Normal start and KTIME_MAX clamp for values with bit 63 set. */
    assert(nv_rs_nano_start(t, 500000ULL) == 0);
    assert(t->timer.active && t->timer.last_delay == 500000LL);

    assert(nv_rs_nano_start(t, UINT64_MAX) == 0);
    assert(t->timer.last_delay == KTIME_MAX && t->timer.last_delay > 0);

    assert(nv_rs_nano_start(t, (1ULL << 63)) == 0);
    assert(t->timer.last_delay == KTIME_MAX && t->timer.last_delay > 0);

    /* Firing invokes callback with exact payload and returns HRTIMER_NORESTART. */
    cb_count = 0;
    cb_last_payload = NULL;
    assert(t->timer.function(&t->timer) == HRTIMER_NORESTART);
    assert(cb_count == 1 && cb_last_payload == &payload);

    /* Atomic cancel/destroy refuse without mutating state. */
    process_ctx = false;
    assert(nv_rs_nano_cancel(t, &was_active) == -EWOULDBLOCK);
    assert(nv_rs_nano_destroy(t) == -EWOULDBLOCK);
    process_ctx = true;

    /* Active cancel blocks concurrent start with -EBUSY, then re-enables start. */
    reentrant_start_rc = 0;
    hook_owner = t;
    on_cancel_hook = reentrant_start_during_cancel;
    hrtimer_cancel_calls = 0;
    assert(nv_rs_nano_cancel(t, &was_active) == 0);
    assert(was_active == 1 && hrtimer_cancel_calls == 1 && reentrant_start_rc == -EBUSY);
    on_cancel_hook = NULL;

    /* Second cancel reports inactive. */
    assert(nv_rs_nano_cancel(t, &was_active) == 0 && was_active == 0);

    /* Start works again after cancel completes. */
    assert(nv_rs_nano_start(t, 2500ULL) == 0 && t->timer.active);

    /* Destroy blocks concurrent start with -EBUSY and frees cleanly. */
    reentrant_start_rc = 0;
    hook_owner = t;
    on_cancel_hook = reentrant_start_during_cancel;
    assert(nv_rs_nano_destroy(t) == 0);
    assert(reentrant_start_rc == -EBUSY);
    on_cancel_hook = NULL;
    assert(allocations == 0);
}

static void test_jiffy_lifecycle_and_u32_truncation(void)
{
    struct nv_rs_nano_timer *t = NULL;
    int payload = 456;
    u32 was_active = 99;

    assert(nv_rs_nano_create_jiffy(test_cb, &payload, &t) == 0 && t != NULL);
    assert(t->jiffy);

    /* Verify quotient ns/1000 is truncated to u32 before usecs_to_jiffies(). */
    u64 big_ns = ((1ULL << 32) + 5000ULL) * 1000ULL + 999ULL;
    jiffies = 4000;
    assert(nv_rs_nano_start(t, big_ns) == 0);
    assert(t->jiffy_timer.active);
    assert(last_usecs_arg == 5000U);
    assert(t->jiffy_timer.expires == 4000UL + (5000UL / 1000UL + 1UL));

    /* Firing jiffy callback delivers payload. */
    cb_count = 0;
    cb_last_payload = NULL;
    t->jiffy_timer.function(&t->jiffy_timer);
    assert(cb_count == 1 && cb_last_payload == &payload);

    /* Cancel dispatches to timer_delete_sync (>= 6.2) or del_timer_sync (< 6.2). */
    del_timer_calls = 0;
    timer_delete_calls = 0;
    reentrant_start_rc = 0;
    hook_owner = t;
    on_cancel_hook = reentrant_start_during_cancel;
    assert(nv_rs_nano_cancel(t, &was_active) == 0);
    assert(was_active == 1 && reentrant_start_rc == -EBUSY);
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 2, 0)
    assert(timer_delete_calls == 1 && del_timer_calls == 0);
#else
    assert(del_timer_calls == 1 && timer_delete_calls == 0);
#endif
    on_cancel_hook = NULL;

    assert(nv_rs_nano_destroy(t) == 0);
    assert(allocations == 0);
}

int main(void)
{
    test_payload_and_arg_guards();
    test_hrtimer_lifecycle_and_ktime_clamp();
    test_jiffy_lifecycle_and_u32_truncation();
    return 0;
}
"""


class NanoTimerAdapterTests(unittest.TestCase):
    def test_nano_timer_across_kernel_compat_apis(self) -> None:
        source_path = ROOT / "kernel-open/nvidia/nano_timer_adapter.c"
        source = source_path.read_text(encoding="utf-8")
        source = source[source.index("struct nv_rs_nano_timer {"):]
        cc = cc_cmd()
        # Exercise both legacy (< 6.2: del_timer_sync + hrtimer_init) and
        # modern (>= 6.15: timer_delete_sync + hrtimer_setup) kernel compat paths.
        versions = (
            ("linux_6_1", (6 << 16) + (1 << 8)),
            ("linux_6_15", (6 << 16) + (15 << 8)),
        )
        with tempfile.TemporaryDirectory() as d:
            p = Path(d)
            (p / "fixture.c").write_text(PRELUDE + source + MAIN, encoding="utf-8")
            for label, ver in versions:
                with self.subTest(kernel_api=label):
                    exe = p / f"fixture_{label}"
                    subprocess.run(
                        [
                            *cc,
"-UNDEBUG",
                            "-std=c11",
                            "-O2",
                            "-UNDEBUG",
                            "-Wall",
                            "-Wextra",
                            "-Werror",
                            f"-DLINUX_VERSION_CODE={ver}",
                            str(p / "fixture.c"),
                            "-o",
                            str(exe),
                        ],
                        check=True,
                        timeout=60,
                    )
                    subprocess.run([str(exe)], check=True, timeout=60)


if __name__ == "__main__":
    unittest.main()
