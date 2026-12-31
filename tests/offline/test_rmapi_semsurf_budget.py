from pathlib import Path
import re
import subprocess
import tempfile
import unittest

try:
    from ._compiler import cc_cmd
except ImportError:
    from _compiler import cc_cmd


ROOT = Path(__file__).resolve().parents[2]

FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef unsigned refcount_t;
typedef int wait_queue_head_t;
typedef int spinlock_t;
typedef unsigned kuid_t;
static kuid_t test_uid;
struct list_head { struct list_head *next, *prev; };
struct nv_rs_rmapi_event_node {
    struct list_head list;
    u32 h_object;
    u32 notify_index;
    u32 info32;
    u16 info16;
};
struct nv_rs_rmapi_file {
    struct list_head semsurf_events;
    refcount_t semsurf_event_refs;
    unsigned int semsurf_event_count;
    unsigned long events;
    wait_queue_head_t wait;
    spinlock_t event_lock;
    struct list_head event_queue;
    u32 event_queue_len;
};

#define GFP_KERNEL 0
#define ERESTARTSYS EINTR
#define BUILD_BUG_ON(cond) _Static_assert(!(cond), #cond)
#define kmalloc(n, flags) malloc(n)
#define kfree free
#define kfree_rcu(ptr, member) free(ptr)
#define lockdep_assert_held(lock) assert(lock)
#define refcount_read(ref) (*(ref))
#define refcount_inc(ref) (++*(ref))
#define refcount_dec_and_test(ref) (--*(ref) == 0)
#define wake_up_interruptible(wait) ((void)(wait))
#define spin_lock_irqsave(lock, flags) do { (void)(lock); (flags) = 0; } while (0)
#define spin_unlock_irqrestore(lock, flags) do { (void)(lock); (void)(flags); } while (0)
#define smp_store_release(p, v) (*(p) = (v))
#define current_uid() test_uid
#define uid_eq(a, b) ((a) == (b))
#define LIST_HEAD(name) struct list_head name = { &name, &name }
#define INIT_LIST_HEAD(head) do { (head)->next = (head); (head)->prev = (head); } while (0)
#define list_for_each_entry(pos, head, member) \
    for (struct list_head *node = (head)->next; \
         node != (head) && ((pos) = (void *)((char *)node - __builtin_offsetof(__typeof__(*(pos)), member))); \
         node = node->next)
#define list_for_each_entry_safe(pos, n, head, member) \
    for (struct list_head *_node = (head)->next, *_next = _node->next; \
         (void)(n), _node != (head) && ((pos) = (void *)((char *)_node - __builtin_offsetof(__typeof__(*(pos)), member))); \
         _node = _next, _next = _node->next)
#define list_empty(head) ((head)->next == (head))
#define list_first_entry(head, type, member) \
    ((type *)((char *)(head)->next - __builtin_offsetof(type, member)))
#define list_first_entry_or_null(head, type, member) \
    (list_empty(head) ? NULL : list_first_entry(head, type, member))
#define u64_to_user_ptr(address) ((void *)(uintptr_t)(address))

static bool nv_rs_rmapi_lock;
static int nv_rs_rmapi_lock_acquire_interruptible(void) { assert(!nv_rs_rmapi_lock); nv_rs_rmapi_lock = true; return 0; }
static void nv_rs_rmapi_node_unlock(void) { assert(nv_rs_rmapi_lock); nv_rs_rmapi_lock = false; }
static void list_add_tail(struct list_head *node, struct list_head *head)
{
    node->next = head;
    node->prev = head->prev;
    node->prev->next = head->prev = node;
}
static void list_add(struct list_head *node, struct list_head *head)
{
    list_add_tail(node, head->next);
}
static void list_del(struct list_head *node)
{
    node->prev->next = node->next;
    node->next->prev = node->prev;
}
static int copy_to_user(void *dst, const void *src, size_t size) { memcpy(dst, src, size); return 0; }
static bool test_and_clear_bit(unsigned bit, unsigned long *flags)
{
    bool set = *flags & (1ul << bit);
    *flags &= ~(1ul << bit);
    return set;
}
"""

CHECK = r"""
int main(void)
{
    struct nv_rs_rmapi_file files[6] = {0};
    const u32 error = 0x40;
    u64 unused = 0;
    assert(nv_rs_rmapi_lock_acquire_interruptible() == 0);
    for (unsigned i = 0; i < 6; ++i) {
        INIT_LIST_HEAD(&files[i].semsurf_events);
        INIT_LIST_HEAD(&files[i].event_queue);
        files[i].semsurf_event_refs = 1;
    }

    /* NULL / zero-serial guard checks */
    assert(nv_rs_rmapi_semsurf_event_reserve(0) == 0);
    nv_rs_rmapi_semsurf_event_release(0);
    nv_rs_rmapi_semsurf_event_post(0, 1, 1, error);
    nv_rs_rmapi_semsurf_event_purge(0, 1);
    nv_rs_rmapi_semsurf_event_purge((uintptr_t)&files[0], 0);

    for (unsigned i = 0; i < 4; ++i) {
        test_uid = i + 1;
        for (unsigned j = 0; j < 128; ++j) {
            u64 owner = (uintptr_t)&files[i == 0 && j < 64 ? 5 : i];
            u64 reservation = nv_rs_rmapi_semsurf_event_reserve(owner);
            assert(reservation);
            if (i == 3 && j == 127)
                unused = reservation;
            else
                nv_rs_rmapi_semsurf_event_post(reservation, j + 1, j + 100, error);
        }
        assert(!nv_rs_rmapi_semsurf_event_reserve((uintptr_t)&files[i]));
        assert(!nv_rs_rmapi_semsurf_event_reserve((uintptr_t)&files[4]));
    }
    test_uid = 5;
    assert(!nv_rs_rmapi_semsurf_event_reserve((uintptr_t)&files[4]));
    nv_rs_rmapi_semsurf_event_release(unused);
    unused = nv_rs_rmapi_semsurf_event_reserve((uintptr_t)&files[4]);
    assert(unused);
    nv_rs_rmapi_semsurf_event_post(unused, 1, 1000, error);
    nv_rs_rmapi_node_unlock();
    const unsigned expected_counts[] = {64, 128, 128, 127, 1, 64};
    for (unsigned i = 0; i < 6; ++i) {
        unsigned expected = expected_counts[i];
        for (unsigned j = 0; j < expected; ++j) {
            struct nv_rs_unix_event record = {0};
            struct { u64 ptr; u32 more, status; } request = { .ptr = (uintptr_t)&record };
            assert(nv_rs_rmapi_get_event_data(&files[i], (u8 *)&request, sizeof(request)) == 0);
            assert(request.status == 0 && request.more == (j + 1 < expected));
            assert(record.h_object == j + 1 + (i == 0 ? 64 : 0) && record.info32 == error);
        }
        assert(files[i].semsurf_event_refs == 1);
    }
    assert(nv_rs_semsurf_events_outstanding == 0);
    assert(list_empty(&nv_rs_semsurf_event_credits));

    /* Purging a freed OS-event registration retires its queued errors without touching
     * queued errors for a different registration (even on the same numeric descriptor). */
    assert(nv_rs_rmapi_lock_acquire_interruptible() == 0);
    u64 stale = nv_rs_rmapi_semsurf_event_reserve((uintptr_t)&files[0]);
    u64 other = nv_rs_rmapi_semsurf_event_reserve((uintptr_t)&files[0]);
    assert(stale && other);
    nv_rs_rmapi_semsurf_event_post(stale, 17, 1, error);
    nv_rs_rmapi_semsurf_event_post(other, 18, 2, error);
    nv_rs_rmapi_semsurf_event_purge((uintptr_t)&files[0], 1);
    u64 reused = nv_rs_rmapi_semsurf_event_reserve((uintptr_t)&files[0]);
    assert(reused);
    nv_rs_rmapi_semsurf_event_post(reused, 17, 3, error + 1);
    nv_rs_rmapi_node_unlock();

    struct nv_rs_unix_event record = {0};
    struct { u64 ptr; u32 more, status; } request = { .ptr = (uintptr_t)&record };
    assert(nv_rs_rmapi_get_event_data(&files[0], (u8 *)&request, sizeof(request)) == 0);
    assert(request.status == 0 && request.more == 1);
    assert(record.h_object == 18 && record.info32 == error);
    assert(nv_rs_rmapi_get_event_data(&files[0], (u8 *)&request, sizeof(request)) == 0);
    assert(request.status == 0 && request.more == 0);
    assert(record.h_object == 17 && record.info32 == error + 1);
    assert(files[0].semsurf_event_refs == 1);
    assert(nv_rs_semsurf_events_outstanding == 0);
    assert(list_empty(&nv_rs_semsurf_event_credits));
    return 0;
}
"""


class RmapiSemsurfBudgetTests(unittest.TestCase):
    def test_semsurf_event_budget_fifo_and_purge(self) -> None:
        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        structures = source[
            source.index("struct nv_rs_unix_event {"):source.index("struct nv_rs_rmapi_file {")
        ]
        signatures = (
            "nv_rs_rmapi_context_put",
            "nv_rs_semsurf_event_free",
            "nv_rs_rmapi_get_event_data",
            "nv_rs_rmapi_semsurf_event_reserve",
            "nv_rs_rmapi_semsurf_event_release",
            "nv_rs_rmapi_semsurf_event_post",
            "nv_rs_rmapi_semsurf_event_purge",
        )
        functions = []
        for name in signatures:
            m = re.search(rf"(?m)^(?:static )?(?:void|int|u64) {name}\([^\n]*\)\n\{{[\s\S]*?\n\}}", source)
            self.assertIsNotNone(m, f"missing function {name}")
            functions.append(m[0])
        statuses = [
            re.search(rf"(?m)^#define {macro} .*", source)[0]
            for macro in ("NV_RS_STATUS_INVALID_ADDRESS", "NV_RS_STATUS_OBJECT_NOT_FOUND")
        ]
        with tempfile.TemporaryDirectory() as work:
            fixture = Path(work) / "events.c"
            binary = Path(work) / "events"
            fixture.write_text("\n".join([FIXTURE, structures, *statuses, *functions, CHECK]))
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Wextra", "-Werror", fixture, "-o", binary],
                check=True,
            )
            subprocess.run([binary], check=True, timeout=5)


if __name__ == "__main__":
    unittest.main()
