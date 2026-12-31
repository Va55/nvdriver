"""Verify modeset DMA session-to-pdev pairing, verdict isolation, and PCI remove propagation."""
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
C_PREFIX = """#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint32_t u32; typedef uint64_t u64;
struct pci_dev { int id, refs; };
#define NV_RS_KMS_MAX_GPUS 16U
#define NV_RS_MODESET_QUIESCED_GPUS NV_RS_KMS_MAX_GPUS
#define NV_RS_MODESET_QUIESCED_VERDICTS (NV_RS_MODESET_QUIESCED_GPUS * 4U)
#define DEFINE_MUTEX(n) int n
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define EXPORT_SYMBOL(s)
static struct pci_dev *pci_dev_get(struct pci_dev *p) { if (p) p->refs++; return p; }
static void pci_dev_put(struct pci_dev *p) { if (p) { assert(p->refs > 0); p->refs--; } }
"""
C_MAIN = """int main(void) {
    struct pci_dev d1 = {1, 1}, d2 = {2, 1}, *p; u64 sid = 0, active = 0, out[16];
    nv_rs_modeset_dma_note_gpu_probe(&d1, 0x100U, 100ULL);
    assert(nv_rs_modeset_dma_gpu_current_session(0x100U) == 100ULL);
    assert(nv_rs_dma_gpu_session_current_or_quiesced(0x100U, 100ULL) && !nv_rs_dma_gpu_session_current_or_quiesced(0x100U, 99ULL));
    p = nv_rs_dma_gpu_get_active_pdev(0x100U, &sid, true);
    assert(p == &d1 && sid == 100ULL && d1.refs == 3 && nv_rs_modeset_dma_note_gpu_quiescence(0x100U, 100ULL, false));
    assert(!nv_rs_dma_gpu_session_current_or_quiesced(0x100U, 100ULL));
    pci_dev_put(p); assert(d1.refs == 1);
    nv_rs_modeset_dma_note_gpu_probe(&d2, 0x100U, 200ULL);
    assert(nv_rs_modeset_dma_note_gpu_quiescence(0x100U, 200ULL, true) && d2.refs == 1);
    assert(!nv_rs_modeset_dma_gpu_session_stop_confirmed(0x100U, 100ULL) &&
           nv_rs_modeset_dma_gpu_session_stop_confirmed(0x100U, 200ULL) &&
           !nv_rs_modeset_dma_gpu_stop_confirmed(0x100U));
    assert(nv_rs_dma_gpu_take_quiesced(0x100U, out, 16, NULL, &active) == 1 && active == 0ULL && out[0] == 200ULL && !nv_rs_dma_gpu_session_quiesced(0x100U, 100ULL));
    assert(nv_rs_modeset_dma_note_gpu_quiescence(0x100U, 0ULL, true) && nv_rs_dma_gpu_session_quiesced(0x100U, 100ULL));
    nv_rs_modeset_dma_note_gpu_probe(&d2, 0x100U, 300ULL);
    assert(!nv_rs_dma_gpu_session_quiesced(0x100U, 300ULL));
    nv_rs_modeset_dma_note_gpu_remove(0x100U, 300ULL); assert(d2.refs == 1);
    assert(nv_rs_modeset_dma_note_gpu_quiescence(0x200U, 400ULL, true) && nv_rs_dma_gpu_take_quiesced(0x200U, out, 16, NULL, NULL) == 1 && out[0] == 400ULL);
    assert(nv_rs_modeset_dma_note_gpu_quiescence(0x200U, 500ULL, true) && nv_rs_modeset_dma_gpu_stop_confirmed(0x200U));
    assert(nv_rs_dma_gpu_take_quiesced(0x200U, out, 16, NULL, NULL) == 1 && out[0] == 500ULL && !nv_rs_modeset_dma_gpu_stop_confirmed(0x200U));
    /* Redundant MAY_WRITE slots do not starve QUIESCED verdicts on unrelated GPUs, while a table
     * full of unconsumed QUIESCED verdicts still fails closed without evicting them. */
    assert(nv_rs_modeset_dma_note_gpu_quiescence(0x200U, 600ULL, false));
    for (unsigned int i = 0; i < NV_RS_MODESET_QUIESCED_VERDICTS - 2; i++)
        assert(nv_rs_modeset_dma_note_gpu_quiescence(0x300U + (i / 4U), 1000ULL + i, true));
    /* Reclaims redundant MAY_WRITE slot 0x200U/600 (0x200U has no QUIESCED/FLR verdict), while
     * 0x200U/600 still fails closed as not quiesced; next QUIESCED fails closed (table full). */
    assert(nv_rs_modeset_dma_note_gpu_quiescence(0x998U, 9998ULL, true));
    assert(!nv_rs_dma_gpu_session_quiesced(0x200U, 600ULL));
    assert(!nv_rs_modeset_dma_note_gpu_quiescence(0x999U, 9999ULL, true));
    /* Full session verdict table: dedicated per-GPU FLR slot records session-0 coverage, upgrades
     * 0x200U/600, and keeps session-bounded FLR coverage for unstored session 650 (< 700) across probe
     * without authorizing replacement session 700. */
    assert(nv_rs_modeset_dma_note_gpu_quiescence(0x200U, 0ULL, true));
    assert(nv_rs_dma_gpu_session_quiesced(0x200U, 0ULL) && nv_rs_dma_gpu_session_quiesced(0x200U, 600ULL) && nv_rs_dma_gpu_session_quiesced(0x200U, 650ULL));
    nv_rs_modeset_dma_note_gpu_probe(&d2, 0x200U, 700ULL);
    assert(!nv_rs_dma_gpu_session_quiesced(0x200U, 0ULL) && nv_rs_dma_gpu_session_quiesced(0x200U, 600ULL) && nv_rs_dma_gpu_session_quiesced(0x200U, 650ULL) && !nv_rs_dma_gpu_session_quiesced(0x200U, 700ULL));
    nv_rs_modeset_dma_note_gpu_remove(0x200U, 700ULL);
    assert(nv_rs_dma_gpu_session_quiesced(0x300U, 1000ULL));
    return 0;
}"""


class ModesetDmaSessionAndRemoveVerdictTests(unittest.TestCase):
    def test_session_verdict_isolation_and_flr_upgrade(self):
        src = (ROOT / "kernel-open/nvidia/modeset_iface_exports.c").read_text()
        decls = src[src.index("enum nv_rs_dma_gpu_state {"):src.index("static DEFINE_MUTEX(nv_rs_dma_gpu_lock);") + 40]
        funcs = src[src.index("static struct nv_rs_dma_gpu_active_session *\nnv_rs_dma_find_active_locked"):
                    src.index("EXPORT_SYMBOL(nv_rs_modeset_dma_gpu_stop_confirmed);")]
        with tempfile.TemporaryDirectory() as tmp:
            c, exe = Path(tmp) / "t.c", Path(tmp) / "t"
            c.write_text(C_PREFIX + decls + "\n" + funcs + C_MAIN)
            subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", str(c), "-o", str(exe)], check=True)
            subprocess.run([str(exe)], check=True)

    def test_reclaim_batches_unknown_session_and_live_flr_guard(self):
        src = (ROOT / "kernel-open/nvidia/modeset_iface_exports.c").read_text()
        decls = src[src.index("enum nv_rs_dma_gpu_state {"):src.index("static DEFINE_MUTEX(nv_rs_dma_gpu_lock);") + 40]
        funcs = src[src.index("static struct nv_rs_dma_gpu_active_session *\nnv_rs_dma_find_active_locked"):
                    src.index("EXPORT_SYMBOL(nv_rs_modeset_dma_gpu_stop_confirmed);")]
        sp_start = src.index("void nv_rs_modeset_sysmem_park(struct nv_rs_modeset_sysmem_park *p, u32 gpu_id, u32 h_client)\n{")
        sys_park = src[sp_start:src.index("void nv_rs_modeset_dma_park(", sp_start)]
        reclaim = src[src.index("#define NV_RS_DMA_QUIESCED_BATCH"):src.index("/* One free covers the whole client")]
        rel_start = src.index("void nv_rs_modeset_dma_release_client(u32 gpu_id, u64 session_id, u32 h_client)\n{")
        rel_client = src[rel_start:src.index("void nv_rs_modeset_dma_drain(void)", rel_start)]
        harness = C_PREFIX + """#include <stddef.h>
#include <stdlib.h>
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(n) struct list_head n = { &(n), &(n) }
static inline void list_add_tail(struct list_head *n, struct list_head *h) { n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n; }
static inline void list_del(struct list_head *e) { e->next->prev = e->prev; e->prev->next = e->next; }
#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define list_first_entry(h, t, m) container_of((h)->next, t, m)
#define list_next_entry(p, m) container_of((p)->m.next, typeof(*(p)), m)
#define list_for_each_entry_safe(p, n, h, m) for (p = list_first_entry(h, typeof(*p), m), n = list_next_entry(p, m); &p->m != (h); p = n, n = list_next_entry(n, m))
struct nv_rs_modeset_dma_buf { u64 tag; };
struct nv_rs_retained_dma { struct list_head link; struct nv_rs_modeset_dma_buf buf; u32 gpu_id, h_client; u64 session_id; };
struct nv_rs_modeset_sysmem_park { struct list_head link; u32 gpu_id, h_client; u64 session_id; };
static LIST_HEAD(nv_rs_retained_dma_list); static LIST_HEAD(nv_rs_retained_sysmem_list); static int nv_rs_retained_dma_lock;
static int freed_dma, freed_sys;
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) { (void)b; freed_dma++; }
static void nv_rs_sysmem_park_release(struct nv_rs_modeset_sysmem_park *p, bool r) { (void)r; freed_sys++; free(p); }
#define kfree free
#define pr_info(...) ((void)0)
#define pr_warn(...) ((void)0)
""" + decls + "\n" + funcs + "\n" + sys_park + "\n" + reclaim + """
    /* Re-attach un-reclaimed current-session entries (as a refused RM FREE would) before returning. */
    list_for_each_entry_safe(r, tmp, &todo, link) {
        list_del(&r->link); list_add_tail(&r->link, &nv_rs_retained_dma_list);
    }
    list_for_each_entry_safe(p, ptmp, &todo_sys, link) {
        list_del(&p->link); list_add_tail(&p->link, &nv_rs_retained_sysmem_list);
    }
    return released;
}
""" + rel_client + """
int main(void) {
    struct pci_dev d = {1, 1};
    nv_rs_modeset_dma_note_gpu_probe(&d, 0x10U, 500ULL);
    /* Unknown-session scanout backing keeps session_id == 0 rather than adopting active session 500. */
    struct nv_rs_modeset_sysmem_park *unk = calloc(1, sizeof(*unk));
    nv_rs_modeset_sysmem_park(unk, 0x10U, 0xc1U);
    assert(unk->session_id == 0ULL);
    /* Multi-batch (>16) quiesced verdicts + live session 500 protected from FLR wildcard. */
    struct nv_rs_retained_dma *live = calloc(1, sizeof(*live));
    live->gpu_id = 0x10U; live->session_id = 500ULL; live->h_client = 0xc5U;
    list_add_tail(&live->link, &nv_rs_retained_dma_list);
    for (unsigned int i = 0; i < 18; i++) {
        struct nv_rs_retained_dma *r = calloc(1, sizeof(*r));
        r->gpu_id = 0x10U; r->session_id = 10ULL + i; r->h_client = 1U + i;
        list_add_tail(&r->link, &nv_rs_retained_dma_list);
        assert(nv_rs_modeset_dma_note_gpu_quiescence(0x10U, 10ULL + i, true));
    }
    assert(nv_rs_modeset_dma_reclaim(0x10U) == 18 && freed_dma == 18 && freed_sys == 0);
    /* FLR (session 0) releases unknown-session backing but not still-live session 500. */
    assert(nv_rs_modeset_dma_note_gpu_quiescence(0x10U, 0ULL, true));
    assert(nv_rs_dma_gpu_session_quiesced(0x10U, 0ULL) && !nv_rs_dma_gpu_session_quiesced(0x10U, 500ULL));
    assert(nv_rs_modeset_dma_reclaim(0x10U) == 1 && freed_sys == 1 && freed_dma == 18);
    /* Cross-session release_client(session 100) must NOT free live session 500's parked entry. */
    nv_rs_modeset_dma_release_client(0x10U, 100ULL, 0xc5U);
    assert(freed_dma == 18);
    list_del(&live->link); free(live);
    nv_rs_modeset_dma_note_gpu_remove(0x10U, 500ULL);
    /* current_session == 0 + parked session_id == 0 must NOT bypass quiescence in release_client. */
    struct nv_rs_modeset_sysmem_park *unk2 = calloc(1, sizeof(*unk2));
    nv_rs_modeset_sysmem_park(unk2, 0x10U, 0xc9U);
    nv_rs_modeset_dma_release_client(0x10U, 0ULL, 0xc9U);
    assert(freed_sys == 1);
    list_del(&unk2->link); free(unk2);
    return 0;
}"""
        with tempfile.TemporaryDirectory() as tmp:
            c, exe = Path(tmp) / "rc.c", Path(tmp) / "rc"
            c.write_text(harness)
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Wextra", "-Werror", str(c), "-o", str(exe)], check=True)
            subprocess.run([str(exe)], check=True)

    def test_pci_remove_propagates_rmapi_stop_outcome_to_quiescence_verdict(self):
        pci_src = (ROOT / "kernel-open/nvidia/pci_driver.c").read_text()
        owner_src = (ROOT / "kernel-open/nvidia/gpu_owner.c").read_text()
        self.assertIn("if (had_runtime && !retired && stop_err == 0)", owner_src)
        self.assertIn("nv_rs_gpu_owner_runtime_stop_detail(owner, out_runtime_stopped);", (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text())
        self.assertIn("rmapi_stop_err = nv_rs_rmapi_node_gpu_remove(pdev, &rmapi_runtime_stopped);", pci_src)
        self.assertIn("nv_rs_modeset_dma_note_gpu_probe(pdev, nv_rs_pdev_gpu_id(pdev),", pci_src)
        start = pci_src.index("u64 session_id = nv_rs_gpu_owner_session_id(owner);")
        end = pci_src.index("nv_rs_modeset_clear_disp_instmem(gpu_id);", start)
        block = pci_src[start:end]
        harness = f"""#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
typedef uint32_t u32; typedef uint64_t u64;
struct pci_dev {{ int dev; }}; struct nv_rs_gpu_owner {{ int x; }};
static int mock_stop, mock_clean; static bool last_q; static u64 last_sid;
static u64 nv_rs_gpu_owner_session_id(struct nv_rs_gpu_owner *o) {{ (void)o; return 77ULL; }}
static int nv_rs_gpu_owner_runtime_stop_detail(struct nv_rs_gpu_owner *o, bool *s) {{ (void)o; *s = true; return mock_stop; }}
static u32 nv_rs_pdev_gpu_id(struct pci_dev *p) {{ (void)p; return 0x100U; }}
static int nv_rs_gpu_pm_suspend_cleanup(u32 g, bool b) {{ (void)g; (void)b; return mock_clean; }}
static void nv_rs_rmapi_node_release_power_slot(u32 g) {{ (void)g; }}
#define dev_warn(d, ...) ((void)(d))
static bool nv_rs_modeset_dma_note_gpu_quiescence(u32 g, u64 s, bool q) {{ (void)g; last_sid = s; last_q = q; return true; }}
static void run(int rmapi_stop_err, bool rmapi_runtime_stopped) {{
    struct pci_dev d = {{0}}, *pdev = &d; struct nv_rs_gpu_owner o = {{0}}, *owner = &o;
    {block}
}}
int main(void) {{
    mock_stop = 0; mock_clean = 0; run(-110, false); assert(last_sid == 77ULL && !last_q);
    run(0, true); assert(last_sid == 77ULL && last_q);
    return 0;
}}"""
        with tempfile.TemporaryDirectory() as tmp:
            c, exe = Path(tmp) / "r.c", Path(tmp) / "r"
            c.write_text(harness)
            subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", str(c), "-o", str(exe)], check=True)
            subprocess.run([str(exe)], check=True)
