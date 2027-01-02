"""Deterministic host C tests for runtime HSHUB serialization, snapshots, and queued ordering."""
from __future__ import annotations

import subprocess
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/kernel-module-gate"))
from c_fixture import compiled_c_harness

if __package__:
    from ._modeset_source import extract_function
else:
    from _modeset_source import extract_function

HARNESS = """#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <time.h>
typedef uint32_t u32; typedef uint64_t u64; typedef struct { int v; } atomic_t;
typedef struct { bool held; } spinlock_t; typedef struct { int d; } wait_queue_head_t;
struct mutex { bool held; int w; }; struct completion { unsigned done; int w; };
struct work_struct { int unused; };
struct delayed_work { int d; }; struct miscdevice { int d; }; struct nv_rs_gpu_key { int d; };
struct nv_rs_pci { int id; }; struct task_struct { int id; };
/*STRUCT*/
#define READ_ONCE(x) __atomic_load_n(&(x), __ATOMIC_RELAXED)
#define WRITE_ONCE(x, v) __atomic_store_n(&(x), (v), __ATOMIC_RELAXED)
#define smp_store_release(p, v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)
#define smp_load_acquire(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define NV_RS_WAIT_TIMEOUT(mod, exp, ...) (exp)
#define wait_event_idle_timeout(wq, cond, ms) do { (void)(wq); (void)(cond); (void)(ms); } while (0)
#define NSEC_PER_MSEC 1000000UL
#define TASK_IDLE 0x402
#define ns_to_ktime(ns) (ns)
#define __wait_event_hrtimeout(wq, cond, ns, state) do { \
    assert((ns) == NSEC_PER_MSEC && (state) == TASK_IDLE); \
    wait_event_idle_timeout(wq, cond, (ns) / NSEC_PER_MSEC); \
} while (0)
static int atomic_read(atomic_t *p) { return __atomic_load_n(&p->v, 0); }
static int atomic_read_acquire(atomic_t *p) { return __atomic_load_n(&p->v, 2); }
static void atomic_set_release(atomic_t *p, int v) { __atomic_store_n(&p->v, v, 3); }
static unsigned long msecs_to_jiffies(unsigned long m) { return m; }
static int atomic_cmpxchg(atomic_t *p, int o, int n) { __atomic_compare_exchange_n(&p->v, &o, n, 0, 5, 5); return o; }
static struct mutex runtime_owner_lock; static struct nv_rs_gpu_owner *nv_rs_runtime_owners[2];
static _Thread_local struct task_struct *current;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER; static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static int mode, waits, mu_w, comp_w; static void (*hook)(void);
static void L(void) { pthread_mutex_lock(&mu); }
static void U(void) { pthread_cond_broadcast(&cv); pthread_mutex_unlock(&mu); }
static void swait(void) { struct timespec t; clock_gettime(0, &t); t.tv_sec += 2; assert(!pthread_cond_timedwait(&cv, &mu, &t)); }
static void mutex_lock(struct mutex *m) { L(); while (m->held) { m->w++; mu_w++; pthread_cond_broadcast(&cv); swait(); m->w--; mu_w--; } m->held = 1; pthread_mutex_unlock(&mu); }
static bool mutex_trylock(struct mutex *m) { L(); bool ok = !m->held; if (ok) m->held = 1; pthread_mutex_unlock(&mu); return ok; }
static void mutex_unlock(struct mutex *m) { L(); assert(m->held); m->held = 0; U(); }
static void spin_lock(spinlock_t *s) { L(); while (s->held) swait(); s->held = 1; pthread_mutex_unlock(&mu); }
static void spin_unlock(spinlock_t *s) { L(); assert(s->held); s->held = 0; U(); }
static void reinit_completion(struct completion *c) { L(); c->done = 0; pthread_mutex_unlock(&mu); }
static void complete(struct completion *c) { L(); c->done++; U(); }
static void wake_up(wait_queue_head_t *wq) { (void)wq; L(); U(); }
static unsigned long wait_for_completion_timeout(struct completion *c, unsigned long ms) {
    (void)ms; L(); int idx = ++waits;
    if (mode == 1 || (mode == 2 && idx == 1) || mode == 3) {
        void (*h)(void) = idx == 1 ? hook : NULL; if (idx != 1 || mode != 2) hook = NULL;
        pthread_mutex_unlock(&mu); if (h) h(); return 0;
    }
    if (mode == 2 && idx == 2 && hook) { void (*h)(void) = hook; hook = NULL; pthread_mutex_unlock(&mu); h(); L(); }
    while (!c->done) { c->w++; comp_w++; pthread_cond_broadcast(&cv); swait(); c->w--; comp_w--; }
    c->done--; pthread_mutex_unlock(&mu); return 1;
}
static int nv_rs_pci_call_while_operational(struct nv_rs_pci *p, void (*cb)(void *), void *x) { (void)p; if (cb) cb(x); return 0; }
static bool nv_rs_pci_is_aer_recovering(struct nv_rs_pci *p) { (void)p; return false; }
struct device;
static struct device *nv_rs_pci_device(struct nv_rs_pci *p) { (void)p; return NULL; }
static void nv_rs_hwmon_worker_ready(struct device *dev) { (void)dev; }
static void nv_rs_rm_api_unlock(void) {} static void nv_rs_rm_api_lock(void) {}
static void nv_rs_pci_power_put_autosuspend(struct nv_rs_pci *p) { (void)p; }
static void nv_rs_pci_power_get_noresume(struct nv_rs_pci *p) { (void)p; }
void nv_rs_runtime_gr_reset_complete(struct nv_rs_pci *pci, int rc);
void nv_rs_runtime_hshub_complete(struct nv_rs_pci *pci, int rc);
/*FUNCS*/
struct req { u32 c[4]; int rc; bool done; };
static struct nv_rs_pci g_pci = { 1 }; static struct task_struct g_worker = { 1 }; static struct nv_rs_gpu_owner g_owner;
static int H(u32 a, u32 b, u32 c, u32 d) { return nv_rs_runtime_request_hshub_update(&g_pci, a, b, c, d); }
static int PW(void) { return nv_rs_runtime_park_wait(&g_pci); }
static void HC(int rc) { nv_rs_runtime_hshub_complete(&g_pci, rc); }
static void GA(u32 *o) { nv_rs_runtime_hshub_get_args(&g_pci, o); }
static void chk_w(const struct req *r) { L(); assert(!r->done && comp_w == 1 && !g_owner.runtime_hshub_done.done); pthread_mutex_unlock(&mu); }
static void *thr(void *a) { struct req *r = a; r->rc = H(r->c[0], r->c[1], r->c[2], r->c[3]); L(); r->done = 1; U(); return NULL; }
static void h_hook(void) {
    struct task_struct *p = current; current = &g_worker;
    if (mode == 2 && waits >= 2) { HC(0); } else { assert(PW() == 3); }
    current = p;
}
int main(int argc, char **argv) {
    int chk = 0; assert(++chk && argc == 2); if (!chk) return 1;
    g_owner = (struct nv_rs_gpu_owner){ .pci = &g_pci, .runtime_task = &g_worker, .runtime_parked = true };
    nv_rs_runtime_owners[0] = &g_owner; current = &g_worker; u32 got[4] = { 0 };
    if (!strcmp(argv[1], "timeout")) {
        g_owner.runtime_idle_poll = true;
        mode = 1; waits = 0; assert(H(0x11, 0x22, 0x33, 0x66) == -ETIMEDOUT && waits == 1 && PW() == 3);
        GA(got); assert(got[0] == 0x11 && got[1] == 0x22 && got[2] == 0x33 && got[3] == 0x66); HC(0); assert(PW() == 2);
        mode = 0; struct req c = { { 0x71, 0x72, 0x73, 0x76 }, 0, 0 }; pthread_t tc; assert(!pthread_create(&tc, NULL, thr, &c));
        L(); while (comp_w < 1 && !c.done) swait(); pthread_mutex_unlock(&mu);
        assert(!c.done && PW() == 3); GA(got); assert(got[0] == 0x71 && got[3] == 0x76); HC(0); assert(!pthread_join(tc, NULL) && c.rc == 0);
        mode = 1; waits = 0; assert(H(0x81, 0x82, 0x83, 0x86) == -ETIMEDOUT && H(0x91, 0x92, 0x93, 0x96) == -ETIMEDOUT && PW() == 3);
        GA(got); assert(got[0] == 0x91 && got[3] == 0x96); HC(0); assert(PW() == 2);
        mode = 2; waits = 0; hook = h_hook; assert(H(0x44, 0x55, 0x66, 0x77) == 0 && waits == 2);
        mode = 3; waits = 0; hook = h_hook; assert(H(0x301, 0x302, 0x303, 0x306) == -EINPROGRESS && waits == 2);
        mode = 0; waits = 0; struct req b = { { 0x401, 0x402, 0x403, 0x406 }, 0, 0 }; pthread_t tb; assert(!pthread_create(&tb, NULL, thr, &b));
        L(); while (comp_w < 1 && !b.done) swait(); pthread_mutex_unlock(&mu);
        GA(got); assert(!b.done && got[0] == 0x301 && got[3] == 0x306); HC(-5); chk_w(&b);
        assert(PW() == 3); GA(got); assert(got[0] == 0x401 && got[1] == 0x402 && got[2] == 0x403 && got[3] == 0x406);
        HC(0); assert(!pthread_join(tb, NULL) && b.rc == 0);
        mode = 3; waits = 0; hook = h_hook; assert(H(0x501, 0x502, 0x503, 0x506) == -EINPROGRESS && waits == 2);
        waits = 0; assert(H(0x601, 0x602, 0x603, 0x606) == -EINPROGRESS && waits == 2);
        GA(got); assert(got[0] == 0x501 && got[3] == 0x506); HC(-5);
        assert(PW() == 3); GA(got); assert(got[0] == 0x601 && got[1] == 0x602 && got[2] == 0x603 && got[3] == 0x606); HC(0); assert(PW() == 2);
    } else {
        struct req a = { { 0x101, 0x102, 0x103, 0x106 }, 0, 0 }, b = { { 0x201, 0x202, 0x203, 0x206 }, 0, 0 };
        pthread_t ta, tb; assert(!pthread_create(&ta, NULL, thr, &a));
        L(); while (comp_w < 1) swait(); pthread_mutex_unlock(&mu); assert(PW() == 3 && !pthread_create(&tb, NULL, thr, &b));
        L(); while (mu_w < 1 && comp_w < 2 && !b.done) swait(); pthread_mutex_unlock(&mu);
        u32 ga[4] = { 0 }, gb[4] = { 0 }; GA(ga); assert(ga[0] == 0x101 && ga[1] == 0x102 && ga[2] == 0x103 && ga[3] == 0x106);
        HC(-5); assert(!pthread_join(ta, NULL) && a.rc == -5);
        L(); while (comp_w < 1 && !b.done) swait(); pthread_mutex_unlock(&mu); HC(0); chk_w(&b); assert(PW() == 3);
        GA(gb); assert(gb[0] == 0x201 && gb[1] == 0x202 && gb[2] == 0x203 && gb[3] == 0x206); HC(0); assert(!pthread_join(tb, NULL) && b.rc == 0);
        struct req a2 = { { 0x701, 0x702, 0x703, 0x706 }, 0, 0 }, b2 = { { 0x801, 0x802, 0x803, 0x806 }, 0, 0 };
        assert(!pthread_create(&ta, NULL, thr, &a2)); L(); while (comp_w < 1) swait(); pthread_mutex_unlock(&mu);
        assert(PW() == 3 && !pthread_create(&tb, NULL, thr, &b2)); L(); while (mu_w < 1 && !b2.done) swait(); pthread_mutex_unlock(&mu);
        WRITE_ONCE(g_owner.runtime_parked, false); HC(0); assert(!pthread_join(ta, NULL) && !pthread_join(tb, NULL) && a2.rc == 0 && b2.rc == -ENODEV);
        mode = 3; waits = 0; hook = h_hook; g_owner = (struct nv_rs_gpu_owner){ .pci = &g_pci, .runtime_task = &g_worker, .runtime_parked = true };
        assert(H(1, 2, 3, 4) == -EINPROGRESS); mode = 0; struct req b3 = { { 5, 6, 7, 8 }, 0, 0 }; assert(!pthread_create(&tb, NULL, thr, &b3));
        L(); while (comp_w < 1 && !b3.done) swait(); pthread_mutex_unlock(&mu);
        WRITE_ONCE(g_owner.runtime_stop_req, true); HC(0); chk_w(&b3); assert(PW() == 0 && !pthread_join(tb, NULL) && b3.rc == -ENODEV);
    }
    return 0;
}"""


class GpuOwnerHshubRaceTests(unittest.TestCase):
    def _run_mode(self, mode: str) -> None:
        owner = (ROOT / "kernel-open/nvidia/gpu_owner.c").read_text(encoding="utf-8")
        i = owner.index("enum nv_rs_worker_state {")
        fn_s = owner.index("static struct nv_rs_gpu_owner *find_runtime_owner(")
        s_end = owner.index("\n", owner.index("NV_RS_RUNTIME_IDLE_POLL_NS", i))
        fn_e = owner.index("\n}\n", owner.index("int nv_rs_runtime_request_gr_reset(", fn_s)) + 3
        aer = extract_function(owner, "bool nv_rs_gpu_owner_aer_recovering(")
        allowed = extract_function(owner, "static bool nv_rs_runtime_hwmon_allowed(")
        funcs = "\n".join([aer, allowed, owner[fn_s:fn_e]])
        c_src = HARNESS.replace("/*STRUCT*/", owner[i:s_end]).replace("/*FUNCS*/", funcs)
        flags = ("-D_POSIX_C_SOURCE=200809L", "-DNV_RS_MAX_RUNTIME_OWNERS=2", "-O2", "-std=c11", "-pthread")
        with compiled_c_harness("hshub_race", c_src, flags) as exe:
            subprocess.run([str(exe), mode], check=True, timeout=5)

    def test_timeouts_and_ordering_preserve_claimed_and_latest_words(self) -> None: self._run_mode("timeout")
    def test_concurrent_hshub_callers_serialized_without_clobber(self) -> None: self._run_mode("concurrent")
