"""Exercise kernel-open/nvidia/sleep_buffer.c with host mock memory/DMA/locking primitives."""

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
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64;
typedef uintptr_t dma_addr_t;
typedef unsigned int gfp_t;

#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define PAGE_ALIGN(x) (((u64)(x) + PAGE_SIZE - 1) & ~((u64)PAGE_SIZE - 1))

static inline unsigned int get_order(unsigned long size)
{
    unsigned int order = 0;
    unsigned long pages = (size + PAGE_SIZE - 1) >> PAGE_SHIFT;
    while ((1UL << order) < pages)
        ++order;
    return order;
}

#define GFP_KERNEL         0x01U
#define __GFP_NOWARN       0x02U
#define __GFP_NORETRY      0x04U
#define __GFP_COMP         0x08U
#define __GFP_RETRY_MAYFAIL 0x10U
#define __GFP_ZERO         0x20U

enum dma_data_direction { DMA_BIDIRECTIONAL };
#define DMA_MAPPING_ERROR ((dma_addr_t)UINTPTR_MAX)

#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head {
    struct list_head *next, *prev;
};

#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)

static inline void list_add(struct list_head *entry, struct list_head *head)
{
    entry->next = head->next;
    entry->prev = head;
    head->next->prev = entry;
    head->next = entry;
}

static inline void list_del(struct list_head *entry)
{
    entry->next->prev = entry->prev;
    entry->prev->next = entry->next;
    entry->next = NULL;
    entry->prev = NULL;
}

static inline void list_move_tail(struct list_head *entry, struct list_head *head)
{
    list_del(entry);
    entry->next = head;
    entry->prev = head->prev;
    head->prev->next = entry;
    head->prev = entry;
}

#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, __typeof__(*(pos)), member)
#define list_entry_is_head(pos, head, member) (&(pos)->member == (head))
#define list_for_each_entry_safe(pos, n, head, member)                  \
    for (pos = list_first_entry(head, __typeof__(*pos), member),        \
         n = list_next_entry(pos, member);                              \
         !list_entry_is_head(pos, head, member);                        \
         pos = n, n = list_next_entry(n, member))

typedef pthread_mutex_t spinlock_t;
#define DEFINE_SPINLOCK(name) spinlock_t name = PTHREAD_MUTEX_INITIALIZER
static inline void spin_lock(spinlock_t *l) { assert(pthread_mutex_lock(l) == 0); }
static inline void spin_unlock(spinlock_t *l) { assert(pthread_mutex_unlock(l) == 0); }

static inline void cond_resched(void) {}

struct device { int id; };
struct nv_rs_pci {
    struct device dev;
    bool null_dev;
    bool removed;
    bool refuse_get;
};

struct page {
    unsigned int order;
    uint8_t *data;
};

struct nv_rs_retained {
    void (*free_cb)(struct nv_rs_retained *);
    struct nv_rs_retained *next;
};

static pthread_mutex_t mock_lock = PTHREAD_MUTEX_INITIALIZER;
static int leases;
static int allocations;
static int page_allocs;
static int mappings;
#define MAX_SYNC_LOG 512
struct sync_call {
    dma_addr_t addr;
    size_t size;
};
static int sync_cpu_calls;
static int sync_dev_calls;
static struct sync_call sync_cpu_log[MAX_SYNC_LOG];
static struct sync_call sync_dev_log[MAX_SYNC_LOG];
static int calls;
static int fail_at;
static unsigned int max_alloc_order = 32;
static unsigned int max_dma_order = 32;
static struct nv_rs_retained *retained_head;
static int retained_count;
static void *free_order[16];
static int free_order_count;
static bool record_free_order;

static bool should_fail_locked(void)
{
    ++calls;
    return fail_at > 0 && calls == fail_at;
}

static bool nv_rs_pci_get(struct nv_rs_pci *p)
{
    pthread_mutex_lock(&mock_lock);
    bool ok = p && !p->refuse_get && !should_fail_locked();
    if (ok)
        ++leases;
    pthread_mutex_unlock(&mock_lock);
    return ok;
}

static void nv_rs_pci_put(struct nv_rs_pci *p)
{
    if (!p)
        return;
    pthread_mutex_lock(&mock_lock);
    assert(leases > 0);
    --leases;
    pthread_mutex_unlock(&mock_lock);
}

static struct device *nv_rs_pci_device(struct nv_rs_pci *p)
{
    if (!p || p->null_dev)
        return NULL;
    return &p->dev;
}

static bool nv_rs_pci_is_removed(struct nv_rs_pci *p)
{
    return !p || p->removed;
}

static void *kzalloc(size_t size, gfp_t gfp)
{
    (void)gfp;
    pthread_mutex_lock(&mock_lock);
    if (should_fail_locked()) {
        pthread_mutex_unlock(&mock_lock);
        return NULL;
    }
    void *p = calloc(1, size);
    assert(p);
    ++allocations;
    pthread_mutex_unlock(&mock_lock);
    return p;
}

static void *kvcalloc(size_t n, size_t size, gfp_t gfp)
{
    (void)gfp;
    pthread_mutex_lock(&mock_lock);
    if (should_fail_locked()) {
        pthread_mutex_unlock(&mock_lock);
        return NULL;
    }
    if (n && size > SIZE_MAX / n) {
        pthread_mutex_unlock(&mock_lock);
        return NULL;
    }
    void *p = calloc(n, size);
    assert(p);
    ++allocations;
    pthread_mutex_unlock(&mock_lock);
    return p;
}

static void kfree(void *p)
{
    if (!p)
        return;
    pthread_mutex_lock(&mock_lock);
    if (record_free_order && free_order_count < 16)
        free_order[free_order_count++] = p;
    assert(allocations > 0);
    --allocations;
    pthread_mutex_unlock(&mock_lock);
    free(p);
}

static void kvfree(void *p)
{
    if (!p)
        return;
    pthread_mutex_lock(&mock_lock);
    assert(allocations > 0);
    --allocations;
    pthread_mutex_unlock(&mock_lock);
    free(p);
}

static struct page *alloc_pages(gfp_t gfp, unsigned int order)
{
    if (order) {
        assert((gfp & (__GFP_NORETRY | __GFP_COMP)) == (__GFP_NORETRY | __GFP_COMP));
    } else {
        assert((gfp & __GFP_RETRY_MAYFAIL) == __GFP_RETRY_MAYFAIL);
    }
    pthread_mutex_lock(&mock_lock);
    if (order > max_alloc_order || should_fail_locked()) {
        pthread_mutex_unlock(&mock_lock);
        return NULL;
    }
    struct page *pg = malloc(sizeof(*pg));
    assert(pg);
    pg->order = order;
    pg->data = malloc(PAGE_SIZE << order);
    assert(pg->data);
    memset(pg->data, gfp & __GFP_ZERO ? 0 : 0xa5, PAGE_SIZE << order);
    ++page_allocs;
    pthread_mutex_unlock(&mock_lock);
    return pg;
}

static void __free_pages(struct page *pg, unsigned int order)
{
    assert(pg && pg->order == order);
    pthread_mutex_lock(&mock_lock);
    assert(page_allocs > 0);
    --page_allocs;
    pthread_mutex_unlock(&mock_lock);
    free(pg->data);
    free(pg);
}

static void *page_address(const struct page *pg)
{
    assert(pg && pg->data);
    return pg->data;
}

static dma_addr_t dma_map_page(struct device *dev, struct page *pg,
                               size_t offset, size_t size,
                               enum dma_data_direction dir)
{
    assert(dev != NULL && pg != NULL && offset == 0);
    assert(size == (PAGE_SIZE << pg->order) && dir == DMA_BIDIRECTIONAL);
    pthread_mutex_lock(&mock_lock);
    if (pg->order > max_dma_order || should_fail_locked()) {
        pthread_mutex_unlock(&mock_lock);
        return DMA_MAPPING_ERROR;
    }
    ++mappings;
    pthread_mutex_unlock(&mock_lock);
    return (dma_addr_t)(uintptr_t)pg->data;
}

static bool dma_mapping_error(struct device *dev, dma_addr_t addr)
{
    (void)dev;
    return addr == DMA_MAPPING_ERROR;
}

static void dma_unmap_page(struct device *dev, dma_addr_t addr,
                           size_t size, enum dma_data_direction dir)
{
    assert(dev != NULL && addr != DMA_MAPPING_ERROR && size >= PAGE_SIZE && dir == DMA_BIDIRECTIONAL);
    pthread_mutex_lock(&mock_lock);
    assert(mappings > 0);
    --mappings;
    pthread_mutex_unlock(&mock_lock);
}

static void dma_sync_single_for_cpu(struct device *dev, dma_addr_t addr,
                                    size_t size, enum dma_data_direction dir)
{
    assert(dev != NULL && addr != DMA_MAPPING_ERROR && size >= PAGE_SIZE && dir == DMA_BIDIRECTIONAL);
    pthread_mutex_lock(&mock_lock);
    assert(sync_cpu_calls < MAX_SYNC_LOG);
    sync_cpu_log[sync_cpu_calls].addr = addr;
    sync_cpu_log[sync_cpu_calls].size = size;
    ++sync_cpu_calls;
    pthread_mutex_unlock(&mock_lock);
}

static void dma_sync_single_for_device(struct device *dev, dma_addr_t addr,
                                       size_t size, enum dma_data_direction dir)
{
    assert(dev != NULL && addr != DMA_MAPPING_ERROR && size >= PAGE_SIZE && dir == DMA_BIDIRECTIONAL);
    pthread_mutex_lock(&mock_lock);
    assert(sync_dev_calls < MAX_SYNC_LOG);
    sync_dev_log[sync_dev_calls].addr = addr;
    sync_dev_log[sync_dev_calls].size = size;
    ++sync_dev_calls;
    pthread_mutex_unlock(&mock_lock);
}

static void nv_rs_retain(struct nv_rs_retained *r, struct device *dev,
                         void (*free_cb)(struct nv_rs_retained *))
{
    assert(r != NULL && dev != NULL && free_cb != NULL);
    pthread_mutex_lock(&mock_lock);
    r->free_cb = free_cb;
    r->next = retained_head;
    retained_head = r;
    ++retained_count;
    pthread_mutex_unlock(&mock_lock);
}

static void drain_retained(void)
{
    for (;;) {
        pthread_mutex_lock(&mock_lock);
        struct nv_rs_retained *r = retained_head;
        if (r) {
            retained_head = r->next;
            --retained_count;
        }
        pthread_mutex_unlock(&mock_lock);
        if (!r)
            break;
        r->free_cb(r);
    }
}
"""

MAIN = r"""
static void assert_clean(void)
{
    assert(leases == 0);
    assert(allocations == 0);
    assert(page_allocs == 0);
    assert(mappings == 0);
    assert(retained_count == 0);
}

static void test_guards(void)
{
    struct nv_rs_pci pci = { .dev = { .id = 1 } };
    void *sentinel = (void *)(uintptr_t)0xdeadbeefULL;
    void *out = sentinel;
    u64 dma = 0x1234;

    assert(nv_rs_sleep_buffer_alloc(&pci, PAGE_SIZE, NULL) == -EINVAL);

    out = sentinel;
    assert(nv_rs_sleep_buffer_alloc(NULL, PAGE_SIZE, &out) == -EINVAL && out == NULL);

    out = sentinel;
    assert(nv_rs_sleep_buffer_alloc(&pci, 0, &out) == -EINVAL && out == NULL);

    out = sentinel;
    assert(nv_rs_sleep_buffer_alloc(&pci, UINT64_MAX, &out) == -EINVAL && out == NULL);

    pci.refuse_get = true;
    out = sentinel;
    assert(nv_rs_sleep_buffer_alloc(&pci, PAGE_SIZE, &out) == -ENODEV && out == NULL);
    pci.refuse_get = false;

    pci.null_dev = true;
    out = sentinel;
    assert(nv_rs_sleep_buffer_alloc(&pci, PAGE_SIZE, &out) == -ENODEV && out == NULL);
    pci.null_dev = false;

    pci.removed = true;
    out = sentinel;
    assert(nv_rs_sleep_buffer_alloc(&pci, PAGE_SIZE, &out) == -ENODEV && out == NULL);
    pci.removed = false;

    nv_rs_sleep_buffer_free(NULL);
    nv_rs_sleep_buffer_abandon(NULL, 7);
    assert(nv_rs_sleep_buffer_chunk(NULL, 0, &dma) == 0 && dma == 0x1234);
    assert(nv_rs_sleep_buffer_at(NULL, 0) == NULL);
    nv_rs_sleep_buffer_sync(NULL, true);
    nv_rs_sleep_buffer_sync(NULL, false);
    nv_rs_sleep_buffer_fill(NULL, 0x42);
    assert(nv_rs_sleep_buffer_mismatches(NULL, 0x42) == 0);

    assert(nv_rs_sleep_buffer_alloc(&pci, PAGE_SIZE, &out) == 0 && out != NULL);
    assert(nv_rs_sleep_buffer_chunk(out, 0, NULL) == 0);
    assert(nv_rs_sleep_buffer_chunk(out, 1, &dma) == 0);
    nv_rs_sleep_buffer_free(out);
    assert_clean();
}

static void test_fallback_and_fault_injection(void)
{
    struct nv_rs_pci pci = { .dev = { .id = 2 } };
    void *out = NULL;
    u64 req = (2ULL << 20) + 3 * PAGE_SIZE + 7;
    u64 aligned = PAGE_ALIGN(req);

    /* Force order fallback on both alloc_pages and dma_map_page. */
    max_alloc_order = 2;
    max_dma_order = 1;
    assert(nv_rs_sleep_buffer_alloc(&pci, req, &out) == 0 && out != NULL);

    u64 sum = 0;
    size_t idx = 0;
    for (;;) {
        u64 dma = 0;
        u64 sz = nv_rs_sleep_buffer_chunk(out, idx, &dma);
        if (!sz)
            break;
        assert(dma != 0 && sz <= (PAGE_SIZE << 1));
        sum += sz;
        ++idx;
    }
    assert(sum == aligned && idx >= 2);

    /* What a save does not fill holds nothing of the host: a hibernation image takes all of it. */
    for (u64 o = 0; o < aligned; o += sizeof(u64))
        assert(*(u64 *)nv_rs_sleep_buffer_at(out, o) == 0);

    /* Verify binary search in nv_rs_sleep_buffer_at across all chunks. */
    u64 chunk_start = 0;
    for (size_t k = 0; k < idx; ++k) {
        u64 dma = 0;
        u64 sz = nv_rs_sleep_buffer_chunk(out, k, &dma);
        unsigned char *base = (unsigned char *)(uintptr_t)dma;
        assert(base != NULL);
        assert(nv_rs_sleep_buffer_at(out, chunk_start) == base);
        for (u64 o = 0; o < sz; o += PAGE_SIZE)
            assert(nv_rs_sleep_buffer_at(out, chunk_start + o) == base + o);
        assert(nv_rs_sleep_buffer_at(out, chunk_start + sz - 1) == base + sz - 1);
        chunk_start += sz;
    }
    assert(chunk_start == aligned);
    assert(nv_rs_sleep_buffer_at(out, aligned - 1) != NULL);
    assert(nv_rs_sleep_buffer_at(out, aligned) == NULL);
    assert(nv_rs_sleep_buffer_at(out, UINT64_MAX) == NULL);

    /* Verify fill, mismatch detection, and sync accounting. */
    nv_rs_sleep_buffer_fill(out, 0x12345678ULL);
    assert(nv_rs_sleep_buffer_mismatches(out, 0x12345678ULL) == 0);
    assert(nv_rs_sleep_buffer_mismatches(out, 0x87654321ULL) > 0);
    u64 *first_word = nv_rs_sleep_buffer_at(out, 0);
    u64 *last_word = nv_rs_sleep_buffer_at(out, aligned - sizeof(u64));
    assert(first_word && last_word && first_word != last_word);
    *first_word ^= 1ULL;
    *last_word ^= 1ULL;
    assert(nv_rs_sleep_buffer_mismatches(out, 0x12345678ULL) == 2);

    sync_cpu_calls = 0;
    sync_dev_calls = 0;
    nv_rs_sleep_buffer_sync(out, false);
    assert(sync_dev_calls == (int)idx && sync_cpu_calls == 0);
    nv_rs_sleep_buffer_sync(out, true);
    assert(sync_dev_calls == (int)idx && sync_cpu_calls == (int)idx);
    for (size_t k = 0; k < idx; ++k) {
        u64 dma = 0;
        u64 sz = nv_rs_sleep_buffer_chunk(out, k, &dma);
        assert(sync_dev_log[k].addr == (dma_addr_t)dma && sync_dev_log[k].size == (size_t)sz);
        assert(sync_cpu_log[k].addr == (dma_addr_t)dma && sync_cpu_log[k].size == (size_t)sz);
    }

    nv_rs_sleep_buffer_free(out);
    assert_clean();

    /* Exhaustive fault injection across a multi-chunk allocation. */
    max_alloc_order = 1;
    max_dma_order = 1;
    calls = 0;
    fail_at = 0;
    u64 small_req = 3 * PAGE_SIZE;
    assert(nv_rs_sleep_buffer_alloc(&pci, small_req, &out) == 0);
    int total_calls = calls;
    assert(total_calls > 0);
    nv_rs_sleep_buffer_free(out);
    assert_clean();

    for (int f = 1; f <= total_calls; ++f) {
        calls = 0;
        fail_at = f;
        out = (void *)(uintptr_t)1;
        int rc = nv_rs_sleep_buffer_alloc(&pci, small_req, &out);
        /* Higher-order failures can legally fall back to order 0 and still succeed. */
        if (rc == 0) {
            assert(out != NULL);
            nv_rs_sleep_buffer_free(out);
        } else {
            assert(out == NULL);
        }
        assert_clean();
    }

    /* Order-0 allocation and DMA failures must return -ENOMEM with zero leaks. */
    max_alloc_order = 0;
    max_dma_order = 0;
    calls = 0;
    fail_at = 0;
    assert(nv_rs_sleep_buffer_alloc(&pci, 2 * PAGE_SIZE, &out) == 0);
    int order0_calls = calls;
    assert(order0_calls > 0);
    nv_rs_sleep_buffer_free(out);
    assert_clean();

    for (int f = 1; f <= order0_calls; ++f) {
        calls = 0;
        fail_at = f;
        out = (void *)(uintptr_t)1;
        assert(nv_rs_sleep_buffer_alloc(&pci, 2 * PAGE_SIZE, &out) < 0);
        assert(out == NULL);
        assert_clean();
    }

    fail_at = 0;
    max_alloc_order = 32;
    max_dma_order = 32;
}

static void test_abandon_isolation_order_and_retain(void)
{
    struct nv_rs_pci pci1 = { .dev = { .id = 10 } };
    struct nv_rs_pci pci2 = { .dev = { .id = 20 } };
    void *a1 = NULL, *a2 = NULL, *b1 = NULL, *b2 = NULL;

    assert(nv_rs_sleep_buffer_alloc(&pci1, PAGE_SIZE, &a1) == 0);
    assert(nv_rs_sleep_buffer_alloc(&pci1, PAGE_SIZE, &a2) == 0);
    assert(nv_rs_sleep_buffer_alloc(&pci2, PAGE_SIZE, &b1) == 0);
    assert(nv_rs_sleep_buffer_alloc(&pci2, PAGE_SIZE, &b2) == 0);
    assert(leases == 4);

    nv_rs_sleep_buffer_abandon(a1, 100);
    nv_rs_sleep_buffer_abandon(b1, 200);
    nv_rs_sleep_buffer_abandon(a2, 100);
    nv_rs_sleep_buffer_abandon(b2, 200);

    /* Freeing GPU 100 frees only a2 then a1 (preserving list_add traversal order). */
    free_order_count = 0;
    record_free_order = true;
    nv_rs_sleep_buffer_free_abandoned(100);
    record_free_order = false;
    assert(free_order_count == 2);
    assert(free_order[0] == a2 && free_order[1] == a1);
    assert(leases == 2 && mappings == 2);

    /* Retaining GPU 200 drops PCI leases immediately while keeping DMA mapped until drained. */
    nv_rs_sleep_buffer_retain_abandoned(200);
    assert(leases == 0 && retained_count == 2 && mappings == 2);

    drain_retained();
    assert_clean();
}

struct stress_arg {
    struct nv_rs_pci pci;
    u32 gpu_id;
};

static void *stress_worker(void *raw)
{
    struct stress_arg *arg = raw;
    for (int i = 0; i < 150; ++i) {
        void *b1 = NULL, *b2 = NULL;
        assert(nv_rs_sleep_buffer_alloc(&arg->pci, 2 * PAGE_SIZE, &b1) == 0);
        assert(nv_rs_sleep_buffer_alloc(&arg->pci, PAGE_SIZE, &b2) == 0);
        nv_rs_sleep_buffer_abandon(b1, arg->gpu_id);
        nv_rs_sleep_buffer_abandon(b2, arg->gpu_id);
        if (i % 3 == 0)
            nv_rs_sleep_buffer_retain_abandoned(arg->gpu_id);
        else
            nv_rs_sleep_buffer_free_abandoned(arg->gpu_id);
    }
    return NULL;
}

static void test_concurrent_abandoned_list(void)
{
    pthread_t threads[4];
    struct stress_arg args[4];
    for (int i = 0; i < 4; ++i) {
        memset(&args[i], 0, sizeof(args[i]));
        args[i].pci.dev.id = 100 + i;
        args[i].gpu_id = (u32)(1000 + i);
        assert(pthread_create(&threads[i], NULL, stress_worker, &args[i]) == 0);
    }
    for (int i = 0; i < 4; ++i)
        assert(pthread_join(threads[i], NULL) == 0);
    drain_retained();
    assert_clean();
}

int main(void)
{
    test_guards();
    test_fallback_and_fault_injection();
    test_abandon_isolation_order_and_retain();
    test_concurrent_abandoned_list();
    return 0;
}
"""


class SleepBufferAdapterTests(unittest.TestCase):
    def test_sleep_buffer_semantics_faults_and_concurrency(self) -> None:
        source_path = ROOT / "kernel-open/nvidia/sleep_buffer.c"
        source = source_path.read_text(encoding="utf-8")
        source = source[source.index("#define NV_RS_SLEEP_MAX_ORDER"):]
        cc = cc_cmd()
        with tempfile.TemporaryDirectory() as d:
            p = Path(d)
            (p / "fixture.c").write_text(PRELUDE + source + MAIN, encoding="utf-8")
            for shift in (12, 14, 16):
                with self.subTest(host_page_shift=shift):
                    exe = p / f"fixture_{shift}"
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
                            "-pthread",
                            f"-DPAGE_SHIFT={shift}",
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
