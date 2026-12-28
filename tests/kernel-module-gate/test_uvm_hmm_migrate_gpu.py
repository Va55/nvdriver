"""HMM H4f-2: the pageable UVM_MIGRATE to a GPU, run as C against a scripted model of its callees.

nv_rs_uvm_hmm_migrate, nv_rs_uvm_hmm_migrate_gpu_page, nv_rs_uvm_hmm_migrate_stop, nv_rs_uvm_hmm_migrate_gpu_range and
nv_rs_uvm_hmm_migrate_api are cut out of kernel-open/nvidia/uvm_node.c with the structs and constants they use, and
driven through the ioctl's parameter buffer; so are nv_rs_uvm_mm_notifier_ensure and nv_rs_uvm_refuse_pageable, whose
registration and refusal state stays on one handle across the calls of a scenario. The model decides what the copy, the
PTE map, the destination check and the locks answer; each scenario checks the status the ioctl writes, whether the
asynchronous semaphore is released, and which pages moved, were mapped or were made resident on the CPU (stock
divergence SD-172).
"""

import os
import unittest
from pathlib import Path

from c_fixture import CSource, run_c_harness

ROOT = Path(os.environ.get("NV_RS_TEST_ROOT", Path(__file__).resolve().parents[2])).resolve()
UVM_NODE = ROOT / "kernel-open/nvidia/uvm_node.c"


DEFINES = (
    "NV_RS_HMM_BLOCK_SIZE", "NV_RS_HMM_BLOCK_PAGES", "NV_RS_HMM_NOT_MAPPED", "NV_RS_HMM_MAPPED", "NV_RS_HMM_WRITTEN",
    "NV_RS_HMM_NO_PTE", "NV_RS_HMM_TARGET_LIVE", "NV_RS_HMM_TARGET_NOT_PAGEABLE", "NV_RS_HMM_TARGET_GONE",
    "NV_RS_HMM_TARGET_WITHDRAWN", "NV_RS_UVM_MIGRATE_PARAMS_SIZE", "NV_RS_UVM_MIGRATE_STATUS",
    "NV_RS_UVM_HMM_MIGRATE_GONE", "NV_RS_UVM_HMM_MIGRATE_TRIES",
)

FUNCTIONS = (
    "static u32 nv_rs_uvm_errno_status(",
    "static void nv_rs_uvm_refuse_pageable(",
    "static int nv_rs_uvm_mm_notifier_ensure(",
    "static void nv_rs_uvm_hmm_migrate(struct nv_rs_uvm_deferred *d",
    "static int nv_rs_uvm_hmm_migrate_gpu_page(",
    "static int nv_rs_uvm_hmm_migrate_stop(",
    "static int nv_rs_uvm_hmm_migrate_gpu_range(",
    "static int nv_rs_uvm_hmm_migrate_api(",
)

PRELUDE = r"""
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define PAGE_SHIFT 12
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define DECLARE_BITMAP(n, bits) unsigned long n[((bits) + 63) / 64]
#define NV_RS_HMM_MIGRATE_NONE 0
#define NV_RS_HMM_MIGRATE_COPY 1
#define NV_RS_HMM_MIGRATE_SAME 2

struct list_head { struct list_head *next, *prev; };
struct mm_struct { int id; };
struct mutex { int locked; };
struct nv_rs_hmm_notifier;
struct nv_rs_hmm_devmem { int id; };
struct nv_rs_hmm_migration { int id; };
/* the fields of the VA-space file these functions read */
struct nv_rs_uvm_handle {
    void *state;
    bool mm_alive;
    struct mutex mm_notifier_mutex;
    bool mm_notifier;
    bool pageable_refused;
};

static bool test_bit(u64 nr, const unsigned long *addr) { return addr[nr / 64] & (1UL << (nr % 64)); }
static void set_bit(u64 nr, unsigned long *addr) { addr[nr / 64] |= 1UL << (nr % 64); }
"""

MODEL = r"""
static int failures;
static const char *scenario = "";
#define CHECK(cond, what) do { if (!(cond)) { fprintf(stderr, "FAIL %s: %s\n", scenario, what); failures++; } } while (0)

/* the model's answers, set per scenario */
static int m_copy_err, m_rm_busy_tries, m_fatal, m_notifier_err;
static struct nv_rs_uvm_handle m_handle;
static u32 m_map_res, m_gone_at_stop, m_withdrawn_at_stop, m_refused_at_stop, m_live_gen;
/* what happened */
static int m_rm_tries, m_copies, m_commits, m_maps, m_resident, m_released, m_kept, m_sleeps, m_stop_checks;
static int m_registers, m_core_refusals;
/* the notifier's registration while other callers want it: it lasts, and one that only tries comes meanwhile */
static bool m_slow_register;
/* a whole CPU invalidation of the block runs during each copy */
static bool m_invalidated;
/* the invalidations under way ended since the last page was isolated */
static bool m_settled;
static pthread_mutex_t m_notifier_mutex = PTHREAD_MUTEX_INITIALIZER;
/* the locks this thread holds: what another thread holds must not fail a check here */
static __thread int m_rm_held, m_uvm_held, m_mmap_held;

static struct mutex nv_rs_uvm_lock, nv_rs_uvm_hmm_block_mutex;
static bool nv_rs_uvm_hmm_migration = true;
static struct nv_rs_hmm_devmem m_devmem;
static struct nv_rs_hmm_migration m_mig;
static struct mm_struct m_mm;
static int m_task;
#define current (&m_task)

static int fatal_signal_pending(const int *task) { (void)task; return m_fatal; }
static bool nv_rs_gate_closing(void) { return false; }
static void msleep(unsigned int ms) { (void)ms; m_sleeps++; }
static void cond_resched(void) {}
static void mutex_locked(struct mutex *m) { m->locked = 1; if (m == &nv_rs_uvm_lock) m_uvm_held++; }
/* the notifier's mutex is a real one: the only one two threads take here */
static void mutex_lock(struct mutex *m)
{
    if (m == &m_handle.mm_notifier_mutex) {
        CHECK(!m_mmap_held && !m_uvm_held && !m_rm_held, "the notifier's mutex was taken under a lock");
        pthread_mutex_lock(&m_notifier_mutex);
    }
    mutex_locked(m);
}
static int mutex_trylock(struct mutex *m)
{
    if (m == &m_handle.mm_notifier_mutex && pthread_mutex_trylock(&m_notifier_mutex))
        return 0;
    mutex_locked(m);
    return 1;
}
static void mutex_unlock(struct mutex *m)
{
    m->locked = 0;
    if (m == &nv_rs_uvm_lock)
        m_uvm_held--;
    if (m == &m_handle.mm_notifier_mutex)
        pthread_mutex_unlock(&m_notifier_mutex);
}
static void mmap_read_lock(struct mm_struct *mm) { (void)mm; m_mmap_held++; }
static void mmap_read_unlock(struct mm_struct *mm) { (void)mm; m_mmap_held--; }
static void nv_rs_hmm_lock(void) {}
static void nv_rs_hmm_unlock(void) {}
static int nv_rs_rmapi_node_trylock(void)
{
    if (m_rm_tries++ < m_rm_busy_tries)
        return 0;
    m_rm_held++;
    return 1;
}
static void nv_rs_rmapi_node_unlock(void) { m_rm_held--; }

static struct mm_struct *nv_rs_uvm_mm_retain(struct nv_rs_uvm_handle *va) { (void)va; return &m_mm; }
static void nv_rs_uvm_mm_release(struct nv_rs_uvm_handle *va) { (void)va; }
static int nv_rs_uvm_mm_notifier_ensure(struct nv_rs_uvm_handle *va, struct mm_struct *mm, bool try);
/* __mmu_notifier_register as nv_rs_uvm_mm_notifier_ensure calls it */
static int nv_rs_hmm_register_mm(struct mm_struct *mm)
{
    CHECK(mm == &m_mm, "the notifier was registered on another mm");
    CHECK(!m_mmap_held && !m_uvm_held && !m_rm_held, "the notifier was registered under a lock");
    CHECK(m_handle.mm_notifier_mutex.locked, "the notifier was registered without its mutex");
    m_registers++;
    if (m_slow_register) {
        CHECK(nv_rs_uvm_mm_notifier_ensure(&m_handle, mm, true) == -EBUSY && m_registers == 1,
              "the fault worker did not leave the page to a later pass during a registration");
        usleep(50000);
    }
    return m_notifier_err;
}
static int nv_rs_hmm_register_mm_try(struct mm_struct *mm)
{
    (void)mm;
    CHECK(0, "the ioctl only tried to register the notifier");
    return -EBUSY;
}
static void nv_rs_uvm_file_refuse_pageable(void *file)
{
    CHECK(file == m_handle.state && m_uvm_held, "the refusal was not made on the VA space under nv_rs_uvm_lock");
    m_core_refusals++;
}
static bool nv_rs_hmm_vma_range_valid(struct mm_struct *mm, u64 start, u64 length)
{
    (void)mm; (void)start; (void)length;
    return true;
}
static int nv_rs_hmm_vma_eligible_range(struct mm_struct *mm, u64 start, u64 length)
{
    (void)mm; (void)start; (void)length;
    return 0;
}
static int nv_rs_hmm_vma_check(struct mm_struct *mm, u64 addr, u64 *vm_start, u64 *vm_end, bool *writable,
                               bool *io_pfnmap)
{
    (void)mm; (void)addr;
    *vm_start = 0x10000000;
    *vm_end = 0x20000000;
    *writable = true;
    *io_pfnmap = false;
    return 0;
}
static bool nv_rs_hmm_must_use_sysmem(struct mm_struct *mm, u64 addr) { (void)mm; (void)addr; return false; }
static int nv_rs_hmm_make_resident_cpu(struct mm_struct *mm, u64 start, u64 length)
{
    (void)mm; (void)start; (void)length;
    m_resident++;
    return 0;
}
static u32 nv_rs_uvm_file_semaphore_release(void *file, u64 addr, u32 payload, u64 serial)
{
    (void)file; (void)addr; (void)payload; (void)serial;
    m_released++;
    return 0;
}

/* a device page is pre-allocated for every page */
static void nv_rs_uvm_hmm_prealloc(struct nv_rs_uvm_deferred *d)
{
    d->devmem = &m_devmem;
    d->mig = &m_mig;
    d->vid = 0x200000;
    d->vid_held = true;
}
static void nv_rs_hmm_migration_free(struct nv_rs_hmm_migration *m) { (void)m; }
static void nv_rs_hmm_devmem_free_page(struct nv_rs_hmm_devmem *devmem, u64 offset) { (void)devmem; (void)offset; }
static struct nv_rs_hmm_block m_block;
static void nv_rs_hmm_notifier_settle(struct nv_rs_hmm_notifier *notifier)
{
    (void)notifier;
    CHECK(!m_rm_held && !m_uvm_held, "waits for an invalidation under a lock");
    m_settled = true;
}
static struct nv_rs_hmm_block *nv_rs_uvm_hmm_block(struct nv_rs_uvm_handle *va, struct mm_struct *mm, u32 gpu_id,
                                                   u64 va_space, u64 addr, u64 vm_start, u64 vm_end)
{
    (void)va; (void)mm; (void)gpu_id; (void)va_space; (void)addr; (void)vm_start; (void)vm_end;
    return &m_block;
}
static bool nv_rs_uvm_devmem_current(u32 gpu_id, const struct nv_rs_hmm_devmem *devmem)
{
    (void)gpu_id;
    return devmem == &m_devmem;
}
static int nv_rs_hmm_migrate_setup(struct nv_rs_hmm_migration *m, const struct nv_rs_hmm_devmem *devmem,
                                   struct mm_struct *mm, u64 addr, const void *block)
{
    (void)m; (void)devmem; (void)mm; (void)addr; (void)block;
    CHECK(m_settled, "a page is isolated while an earlier invalidation is under way");
    m_settled = false;
    return NV_RS_HMM_MIGRATE_COPY;
}
static u64 nv_rs_hmm_migrate_same_offset(const struct nv_rs_hmm_migration *m, const struct nv_rs_hmm_devmem *devmem)
{
    (void)m; (void)devmem;
    return 0;
}
static void nv_rs_hmm_migrate_dst(struct nv_rs_hmm_migration *m, struct nv_rs_hmm_devmem *devmem, u64 offset)
{
    (void)m; (void)devmem; (void)offset;
}
static u64 nv_rs_hmm_migrate_src_dma(const struct nv_rs_hmm_migration *m, u32 gpu_id, void **dev_out)
{
    (void)m; (void)gpu_id;
    *dev_out = &m_mig;
    return 0x9000;
}
static bool nv_rs_hmm_migrate_reserve_keep(struct nv_rs_hmm_migration *m) { (void)m; return true; }
static void nv_rs_hmm_migrate_keep(struct nv_rs_hmm_migration *m, u32 gpu_id, void *dev, u64 dma)
{
    (void)m; (void)gpu_id; (void)dev; (void)dma;
    m_kept++;
}
static bool nv_rs_hmm_migrate_commit(struct nv_rs_hmm_migration *m) { (void)m; m_commits++; return true; }
static void nv_rs_hmm_migrate_drop_dst(struct nv_rs_hmm_migration *m) { (void)m; }
static void nv_rs_hmm_migrate_finalize(struct nv_rs_hmm_migration *m) { (void)m; }
static void nv_rs_hmm_dma_unmap(void *dev, u64 dma) { (void)dev; (void)dma; }
static u64 nv_rs_hmm_devmem_hmm_pfn(const struct nv_rs_hmm_devmem *devmem, u64 offset)
{
    (void)devmem;
    return offset | 1;
}
static int nv_rs_uvm_hmm_copy(u32 gpu_id, u64 dst, bool dst_video, u64 src, bool src_video, u64 size)
{
    (void)gpu_id; (void)dst; (void)src; (void)size;
    m_copies++;
    CHECK(m_rm_held == 1 && m_uvm_held == 1, "the copy ran without the RM API node lock and nv_rs_uvm_lock");
    CHECK(dst_video && !src_video, "the copy does not go from system memory to video memory");
    if (m_invalidated)
        m_block.invalidations++;
    return m_copy_err;
}
static bool nv_rs_uvm_hmm_retire_others(const struct nv_rs_hmm_block *block, u64 addr)
{
    (void)block; (void)addr;
    return true;
}
static bool nv_rs_uvm_hmm_tlb_invalidate(u32 gpu_id) { (void)gpu_id; return true; }
static void nv_rs_uvm_hmm_stale_drop(struct nv_rs_hmm_block *block, u64 i) { (void)block; (void)i; }
static bool nv_rs_uvm_hmm_retire(struct nv_rs_hmm_block *block, u64 first, u64 last)
{
    (void)block; (void)first; (void)last;
    return true;
}
static void nv_rs_uvm_hmm_link(struct nv_rs_hmm_block *block, u64 page, struct nv_rs_hmm_devmem *devmem, u64 vid)
{
    (void)block; (void)page; (void)devmem; (void)vid;
}
static void nv_rs_uvm_hmm_page_replaced(struct nv_rs_hmm_block *block, u64 i, u64 dma, u64 pfn)
{
    (void)block; (void)i; (void)dma; (void)pfn;
}
static void nv_rs_uvm_hmm_prepare(u32 gpu_id, u64 va_space, u64 address) { (void)gpu_id; (void)va_space; (void)address; }
static void nv_rs_uvm_hmm_migrated_prepare(void *file, u32 gpu_id, u64 va_space, u64 tree_gen, u64 address)
{
    (void)file; (void)gpu_id; (void)va_space; (void)tree_gen; (void)address;
}
static u32 nv_rs_uvm_hmm_resolved(u32 gpu_id, u64 va_space, u64 address, bool write, u64 dma, bool video, bool writable,
                                  bool requeue, struct nv_rs_hmm_pte_slot *slot)
{
    (void)gpu_id; (void)va_space; (void)address; (void)write; (void)dma; (void)video; (void)writable; (void)requeue;
    (void)slot;
    CHECK(0, "a UVM_MIGRATE page was answered as a fault");
    return NV_RS_HMM_NOT_MAPPED;
}
static u32 nv_rs_uvm_hmm_migrated_map(void *file, u32 gpu_id, u64 va_space, u64 tree_gen, u64 address, u64 vid,
                                      bool writable, struct nv_rs_hmm_pte_slot *slot)
{
    (void)file; (void)gpu_id; (void)va_space; (void)tree_gen; (void)address; (void)vid; (void)slot;
    m_maps++;
    CHECK(writable, "a writable VMA was mapped read-only");
    return m_map_res;
}
/* the destination: live for the tree generation the ioctl named, gone for another one, and gone or withdrawn from
 * the Nth check between pages on when a scenario says so */
static u32 nv_rs_uvm_hmm_migrated_check(void *file, u32 gpu_id, u64 va_space, u64 tree_gen, u64 address)
{
    (void)file; (void)gpu_id; (void)va_space; (void)address;
    CHECK(m_uvm_held == 1, "the destination was checked without nv_rs_uvm_lock");
    if (tree_gen != m_live_gen)
        return NV_RS_HMM_TARGET_GONE;
    if (m_rm_held == 0) {
        m_stop_checks++;
        if (m_gone_at_stop && (u32)m_stop_checks >= m_gone_at_stop)
            return NV_RS_HMM_TARGET_GONE;
        if (m_withdrawn_at_stop && (u32)m_stop_checks >= m_withdrawn_at_stop)
            return NV_RS_HMM_TARGET_WITHDRAWN;
        /* another call's registration failed for good */
        if (m_refused_at_stop && (u32)m_stop_checks >= m_refused_at_stop)
            m_handle.pageable_refused = true;
    }
    return NV_RS_HMM_TARGET_LIVE;
}
"""

TESTS = r"""
static void reset(const char *name)
{
    scenario = name;
    m_copy_err = m_rm_busy_tries = m_fatal = m_notifier_err = 0;
    m_registers = m_core_refusals = 0;
    m_map_res = NV_RS_HMM_MAPPED;
    m_gone_at_stop = m_withdrawn_at_stop = m_refused_at_stop = 0;
    m_slow_register = m_invalidated = m_settled = false;
    m_live_gen = 7;
    m_rm_tries = m_copies = m_commits = m_maps = m_resident = m_released = m_kept = m_sleeps = m_stop_checks = 0;
    m_rm_held = m_uvm_held = m_mmap_held = 0;
    memset(&m_block, 0, sizeof(m_block));
    memset(&m_handle, 0, sizeof(m_handle));
    m_handle.state = &m_block;
    m_handle.mm_alive = true;
}

/* UVM_MIGRATE of `pages` pages at 0x10000000 to GPU 1, asynchronous with a semaphore; returns the status it wrote */
static u32 migrate(u32 pages, u64 tree_gen)
{
    u8 buf[NV_RS_UVM_MIGRATE_PARAMS_SIZE];
    u64 base = 0x10000000, length = (u64)pages << PAGE_SHIFT, sema = 0x7000;
    u32 flags = 1, payload = 5, st;

    memset(buf, 0, sizeof(buf));
    memcpy(buf, &base, sizeof(base));
    memcpy(buf + 8, &length, sizeof(length));
    memcpy(buf + 32, &flags, sizeof(flags));
    memcpy(buf + 40, &sema, sizeof(sema));
    memcpy(buf + 48, &payload, sizeof(payload));
    CHECK(nv_rs_uvm_hmm_migrate_api(&m_handle, buf, sizeof(buf), true, true, 1, 0xa000, tree_gen, 3) == 0,
          "the ioctl itself failed");
    memcpy(&st, buf + NV_RS_UVM_MIGRATE_STATUS, sizeof(st));
    CHECK(!m_rm_held && !m_uvm_held && !m_mmap_held, "a lock is still held after the call");
    return st;
}

static pthread_barrier_t m_start;
static void *register_notifier(void *err)
{
    pthread_barrier_wait(&m_start);
    *(int *)err = nv_rs_uvm_mm_notifier_ensure(&m_handle, &m_mm, false);
    return NULL;
}

/* two calls on one VA space without a notifier at once, whose registration answers `answer`: both get `expected` */
static void register_at_once(int answer, int expected)
{
    pthread_t threads[2];
    int errs[2] = { 1, 1 };

    m_notifier_err = answer;
    m_slow_register = true;
    pthread_barrier_init(&m_start, NULL, 2);
    for (int i = 0; i < 2; i++)
        CHECK(!pthread_create(&threads[i], NULL, register_notifier, &errs[i]), "no thread");
    for (int i = 0; i < 2; i++)
        pthread_join(threads[i], NULL);
    pthread_barrier_destroy(&m_start);
    CHECK(errs[0] == expected && errs[1] == expected, "a call did not get the registration's outcome");
    CHECK(m_registers == 1, "the notifier was not registered once");
}

int main(void)
{
    reset("every page moves and is mapped, then the semaphore is released");
    CHECK(migrate(3, 7) == 0x00u, "the status is not NV_OK");
    CHECK(m_copies == 3 && m_commits == 3 && m_maps == 3, "not every page was copied, moved and mapped");
    CHECK(m_released == 1 && !m_resident, "the semaphore was not released once, or a page went to the CPU");
    CHECK(m_stop_checks == 4, "not one check per page and one before the release");

    reset("a PTE that could not be written fails the call with NV_ERR_NO_MEMORY");
    m_map_res = NV_RS_HMM_NO_PTE;
    CHECK(migrate(3, 7) == 0x51u, "the status is not NV_ERR_NO_MEMORY");
    CHECK(m_commits == 1 && m_maps == 1, "the call went on after the page without a PTE");
    CHECK(!m_released, "the semaphore was released");

    reset("a PTE whose TLB invalidate is unconfirmed fails the call with NV_ERR_RC_ERROR");
    m_map_res = NV_RS_HMM_WRITTEN;
    CHECK(migrate(2, 7) == 0x60u && m_maps == 1 && !m_released, "the call did not fail at the first page");

    reset("a failed copy fails the call with NV_ERR_RC_ERROR, the page in system memory");
    m_copy_err = -EIO;
    CHECK(migrate(2, 7) == 0x60u, "the status is not NV_ERR_RC_ERROR");
    CHECK(m_copies == 1 && !m_commits && !m_maps && !m_released, "a page moved or the semaphore was released");

    reset("a copy that timed out fails the call with NV_ERR_TIMEOUT and keeps both pages");
    m_copy_err = -ETIMEDOUT;
    CHECK(migrate(2, 7) == 0x65u, "the status is not NV_ERR_TIMEOUT");
    CHECK(m_kept == 1 && !m_commits && !m_released, "the pages were not kept, or a page moved");

    reset("a page a CPU invalidation retired during its copy is not mapped: its video page may be free afterwards");
    m_invalidated = true;
    CHECK(migrate(2, 7) == 0x00u, "the status is not NV_OK");
    CHECK(m_commits == 2 && !m_maps && !test_bit(0, m_block.mapped), "the page was mapped, or did not move");

    reset("a tree of another generation stops the span before its first page with NV_OK");
    CHECK(migrate(3, 6) == 0x00u, "the status is not NV_OK");
    CHECK(!m_copies && !m_resident && m_released == 1, "a page moved or went to the CPU, or no semaphore release");

    reset("a destination gone between pages stops the span with NV_OK, the pages before it moved");
    m_gone_at_stop = 3;
    CHECK(migrate(4, 7) == 0x00u, "the status is not NV_OK");
    CHECK(m_commits == 2 && !m_resident && m_released == 1, "the span did not stop after two pages");

    reset("a fault service a broken channel withdrew fails the span with NV_ERR_RC_ERROR");
    m_withdrawn_at_stop = 2;
    CHECK(migrate(4, 7) == 0x60u, "the status is not NV_ERR_RC_ERROR");
    CHECK(m_commits == 1 && !m_resident && !m_released, "the span went on, or the semaphore was released");

    reset("a destination whose fault service was withdrawn before the call fails it at the first check");
    m_withdrawn_at_stop = 1;
    CHECK(migrate(3, 7) == 0x60u, "the status is not NV_ERR_RC_ERROR");
    CHECK(!m_copies && !m_resident && !m_released, "a page moved, or the semaphore was released");

    reset("a fault service withdrawn after the last page's check fails the call before the release");
    m_withdrawn_at_stop = 4;
    CHECK(migrate(3, 7) == 0x60u, "the status is not NV_ERR_RC_ERROR");
    CHECK(m_commits == 3 && m_maps == 3 && !m_released, "the pages did not move, or the semaphore was released");

    reset("a last page left on the CPU, then the service withdrawn, fails the call before the release");
    m_rm_busy_tries = 1000;
    m_withdrawn_at_stop = NV_RS_UVM_HMM_MIGRATE_TRIES + 1;
    CHECK(migrate(1, 7) == 0x60u, "the status is not NV_ERR_RC_ERROR");
    CHECK(m_resident == 1 && !m_copies && !m_released, "the page did not go to the CPU, or the release ran");

    reset("a failed notifier registration fails the call with NV_ERR_NO_MEMORY, nothing released");
    m_notifier_err = -ENOMEM;
    CHECK(migrate(2, 7) == 0x51u, "the status is not NV_ERR_NO_MEMORY");
    CHECK(!m_copies && !m_resident && !m_released && !m_stop_checks, "the call went on without a notifier");
    CHECK(m_handle.pageable_refused && !m_handle.mm_notifier && m_core_refusals == 1,
          "the failed registration did not refuse pageable access");

    reset("a notifier registration a signal interrupted fails the call with NV_ERR_BUSY_RETRY");
    m_notifier_err = -EINTR;
    CHECK(migrate(2, 7) == 0x03u && !m_copies && !m_released, "the interrupted call went on or was released");
    CHECK(!m_handle.pageable_refused && !m_handle.mm_notifier && !m_core_refusals,
          "the interrupted registration refused pageable access or was taken as done");
    m_notifier_err = 0;
    CHECK(migrate(2, 7) == 0x00u, "the retry on the same VA space failed");
    CHECK(m_registers == 2 && m_handle.mm_notifier && m_commits == 2 && m_released == 1,
          "the retry did not register again, move the pages and release the semaphore");

    reset("two calls at once register the notifier once");
    register_at_once(0, 0);
    CHECK(m_handle.mm_notifier && !m_handle.pageable_refused && !m_core_refusals, "the VA space has no notifier");

    reset("two calls at once refuse pageable access once when the registration fails");
    register_at_once(-ENOMEM, -ENOMEM);
    CHECK(!m_handle.mm_notifier && m_handle.pageable_refused && m_core_refusals == 1, "not one refusal");
    CHECK(migrate(2, 7) == 0x51u && m_registers == 1 && !m_copies && !m_released,
          "a later call registered again, went on or was released");

    reset("a VA space that refused pageable access during the call fails it before the release");
    m_refused_at_stop = 3;
    CHECK(migrate(2, 7) == 0x51u, "the status is not NV_ERR_NO_MEMORY");
    CHECK(m_commits == 2 && !m_released, "the pages did not move, or the semaphore was released");

    reset("a page whose RM API lock stays busy is made resident on the CPU at its last try");
    m_rm_busy_tries = 1000;
    CHECK(migrate(1, 7) == 0x00u, "the status is not NV_OK");
    CHECK(m_rm_tries == NV_RS_UVM_HMM_MIGRATE_TRIES && m_sleeps == NV_RS_UVM_HMM_MIGRATE_TRIES - 1,
          "the page was not tried NV_RS_UVM_HMM_MIGRATE_TRIES times");
    CHECK(m_resident == 1 && !m_copies && m_released == 1, "the page did not go to the CPU");

    reset("a page whose RM API lock is busy for a while moves once it is free");
    m_rm_busy_tries = 3;
    CHECK(migrate(1, 7) == 0x00u && m_commits == 1 && !m_resident && m_sleeps == 3, "the page did not move");

    reset("a fatal signal ends the call with NV_ERR_BUSY_RETRY");
    m_fatal = 1;
    CHECK(migrate(2, 7) == 0x03u && !m_copies && !m_released, "the call went on after a fatal signal");

    if (failures)
        return 1;
    printf("uvm hmm migrate gpu: all scenarios passed\n");
    return 0;
}
"""


class UvmHmmMigrateGpu(unittest.TestCase):
    def test_pageable_migrate_to_a_gpu(self) -> None:
        text = CSource(UVM_NODE)
        source = "".join((
            PRELUDE,
            *(text.define(name) for name in DEFINES),
            text.struct("nv_rs_hmm_pte_slot"),
            text.struct("nv_rs_hmm_block"),
            text.struct("nv_rs_uvm_deferred"),
            MODEL,
            *(text.function(signature) for signature in FUNCTIONS),
            TESTS,
        ))
        run_c_harness("uvm_hmm_migrate_gpu", source, ("-Wno-unused-function", "-pthread"))


if __name__ == "__main__":
    unittest.main()
