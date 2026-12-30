"""Runs the real kms_init_rm_display_session() against a mock RM (issue #2301)."""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def extract(source: str, start: str, end: str) -> str:
    match = re.search(rf"(?ms)^{re.escape(start)}[^;]*?\{{.*?^{re.escape(end)}$", source)
    if match is None:
        raise AssertionError(f"not found: {start}")
    return match.group(0)


HEAD = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t ktime_t;
#define __iomem
#define PAGE_SIZE 4096U
#define NV_RS_KMS_MAX_HEADS 4U
#define ktime_get() ((ktime_t)0)
#define ktime_sub(a, b) ((a) - (b))
#define ktime_to_ms(t) ((long long)(t))
static char log_buf[16384];
static size_t log_len;
#define pr_info(...) (log_len += (size_t)snprintf(log_buf + log_len, sizeof(log_buf) - log_len, __VA_ARGS__))
#define pr_warn pr_info
#define kms_fail(rc, ...) ((void)(rc), pr_info(__VA_ARGS__))
struct nv_rs_modeset_dma_buf { void *cpu_va; u64 dma_addr; u64 size; };
struct nv_rs_kms_device {
    u32 gpu_id, h_client, num_heads, boot_display_mask, core_put;
    struct {
        u32 core_channel_class, window_channel_class, cursor_channel_class;
        u32 display_present, disp_class, sf_user_class, max_heads;
    } caps;
    u8 *disp_bar0;
    struct nv_rs_modeset_dma_buf notify_pb, core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    bool notify_ready, core_ch_ready, hw_channels_ready, rm_disp_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    struct {
        struct nv_rs_modeset_dma_buf crc_notifier_buf;
        u32 crc_notifier_ctxdma;
        bool crc_notifier_ready;
    } heads[NV_RS_KMS_MAX_HEADS];
};
"""

MOCKS = r"""
static u32 register_st, ctxdma_st, fail_mem; /* fail_mem: only this memory handle fails (0: all) */
static u32 dma_fail; /* the DMA allocation that fails (1: the first, 0: none) */
static u32 channel_st; /* RM status of the channel allocations */
static bool idle_ok = true;
static bool dma_fail_once; /* the DMA allocations after the failed one succeed */
static u32 disp_class, sf_class, cursor_class; /* caps of the next run */
static u32 fail_class, class_st; /* RM status of the allocations of one class */
static u32 fail_ctx, bind_st; /* RM status of binding one ctxdma */
static u32 dma_frees;
static u32 registers, ctxdmas, channels, pushes, kicks, last_mem;
static u8 pages[32][4096];
static u32 page_n;
static u32 readl(const u8 *p) { u32 v; memcpy(&v, p, sizeof(v)); return v; }
static u32 kms_find_device_instance(u32 g) { (void)g; return 0; }
static void kms_restore_disp_instmem(struct nv_rs_kms_device *d) { (void)d; }
static u32 kms_rm_alloc_root(u32 *c) { *c = 0xc1d00000U; return 0; }
static int kms_resolve_rm_device_instance(u32 c, u32 g, u32 *i, u32 *s) { (void)c; (void)g; *i = *s = 0; return 0; }
static bool kms_rm_free_confirmed(u32 c, u32 p, u32 h) { (void)c; (void)p; (void)h; return true; }
static u32 kms_rm_alloc(u32 c, u32 p, u32 h, u32 cls, void *a) { (void)c; (void)p; (void)h; (void)a; return cls == fail_class ? class_st : 0; }
static u32 kms_rm_alloc_sized(u32 c, u32 p, u32 h, u32 cls, void *a, u32 n)
{
    (void)c; (void)p; (void)h; (void)cls; (void)a; (void)n;
    channels++;
    return channel_st;
}
static void kms_register_hotplug_event(u32 c) { (void)c; }
static u32 kms_rm_control(u32 c, u32 o, u32 cmd, void *p, u32 n)
{
    (void)c; (void)o; (void)n;
    assert(cmd == NV0073_CMD_SYSTEM_GET_NUM_HEADS);
    ((struct nv0073_get_num_heads_params *)p)->num_heads = 4U;
    return 0;
}
static u32 kms_get_boot_displays(u32 c) { (void)c; return 0; }
static int nv_rs_modeset_dma_alloc(u32 g, size_t n, struct nv_rs_modeset_dma_buf *b)
{
    (void)g;
    assert(page_n < 32U);
    if (page_n + 1U == dma_fail) {
        if (dma_fail_once)
            dma_fail = 0;
        return -12;
    }
    b->cpu_va = pages[page_n];
    b->dma_addr = 0x100000ULL + 0x1000ULL * page_n++;
    b->size = n;
    return 0;
}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) { memset(b, 0, sizeof(*b)); dma_frees++; }
static u32 nv_rs_modeset_gsp_register_mem(u32 g, u32 c, u32 d, u32 mem, u32 cls, u64 addr, u64 size, u32 kind, u32 flags)
{
    (void)g; (void)c; (void)d;
    assert(cls == 0x003eU && addr != 0 && size != 0 && kind == 0 && flags == 0);
    registers++;
    last_mem = mem;
    return !fail_mem || fail_mem == mem ? register_st : 0;
}
static u32 nv_rs_modeset_gsp_alloc_ctxdma(u32 g, u32 c, u32 d, u32 sd, u32 ctx, u32 mem, u32 flags, u64 off, u64 limit)
{
    (void)g; (void)c; (void)d; (void)sd; (void)ctx;
    assert(mem == last_mem && flags == 0 && off == 0 && (limit & 0xfffU) == 0xfffU);
    ctxdmas++;
    return !fail_mem || fail_mem == mem ? ctxdma_st : 0;
}
static u32 nv_rs_modeset_gsp_bind_ctxdma(u32 g, u32 c, u32 ch, u32 ctx) { (void)g; (void)c; (void)ch; return ctx == fail_ctx ? bind_st : 0; }
static bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *d) { return d->caps.core_channel_class >= 0xc97dU; }
static bool nvdisp_pb_make_room(void *c, void *pb, u32 *put, u32 n) { (void)c; (void)pb; (void)put; (void)n; return true; }
static void nvdisp_pb_push1(void *pb, u32 *put, u32 m, u32 v) { (void)pb; (void)put; (void)m; (void)v; pushes++; }
static void nvdisp_pb_kickoff(void *c, u32 put) { (void)c; (void)put; kicks++; }
static bool nvdisp_pb_wait_idle(void *c, u32 put) { (void)c; (void)put; return idle_ok; }
static void ca_capture_boot_route(struct nv_rs_kms_device *d, u32 n) { (void)d; assert(n == 4U); }
"""

MAIN = r"""
static u8 bar0[0x70000];
static struct nv_rs_kms_device dev;
static void run(u32 core, u32 win, u32 present)
{
    memset(&dev, 0, sizeof(dev));
    memset(log_buf, 0, sizeof(log_buf));
    log_len = 0;
    registers = ctxdmas = channels = pushes = kicks = page_n = dma_frees = 0;
    dev.gpu_id = 0x4200U;
    dev.disp_bar0 = bar0;
    dev.caps.core_channel_class = core;
    dev.caps.window_channel_class = win;
    dev.caps.display_present = present;
    dev.caps.disp_class = disp_class;
    dev.caps.sf_user_class = sf_class;
    dev.caps.cursor_channel_class = cursor_class;
    kms_init_rm_display_session(&dev);
    assert(log_len < sizeof(log_buf));
}
static bool logged(const char *s) { return strstr(log_buf, s) != NULL; }
/* Head 1 lost its CRC notifier; everything else came up and the buffer was given back once if it existed. */
static void check_head1_without_crc(u32 frees)
{
    u32 h;

    assert(dev.hw_channels_ready && dma_frees == frees && !dev.heads[1].crc_notifier_buf.cpu_va);
    for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
        assert(dev.win_ready[h] && dev.cursor_ready[h]);
        assert(dev.heads[h].crc_notifier_ready == (h != 1U) && !dev.heads[h].crc_notifier_ctxdma == (h == 1U));
    }
}
static void check_no_channel(void)
{
    u32 h;

    assert(!dev.core_ch_ready && !dev.hw_channels_ready && !channels && !pushes && !kicks);
    for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
        assert(!dev.win_ready[h] && !dev.cursor_ready[h]);
    /* kms_query_connectors() needs the RM session to find the displays it then does not offer (SD-62). */
    assert(dev.rm_disp_ready && dev.num_heads == 4U);
}

int main(void)
{
    /* The reported GP104: no GSP-RM session, so register_mem returns NOT_SUPPORTED. */
    register_st = 0x56U;
    run(0x987dU, 0x927cU, 1U);
    check_no_channel();
    assert(!dev.notify_ready && registers == 2U && !ctxdmas);
    assert(logged("display notifier ctxdma setup failed rc=0x56\n"));
    assert(logged("(register_mem/alloc_ctxdma) failed rc=0x56\n"));
    assert(logged("notify=0 core=0 win=0000 failed=notifier ctxdma rc=0x56 err=0\n"));

    /* The ctxdma step fails: its own status is reported. */
    register_st = 0;
    ctxdma_st = 0x1fU;
    run(0xc57dU, 0xc57eU, 1U);
    check_no_channel();
    assert(!dev.notify_ready && registers == 2U && ctxdmas == 2U);
    assert(logged("notify=0 core=0 win=0000 failed=notifier ctxdma rc=0x1f err=0\n"));

    /* Only the core push buffer fails. */
    fail_mem = NV_KMS_H_CORE_PB_MEM;
    run(0xc57dU, 0xc57eU, 1U);
    check_no_channel();
    assert(dev.notify_ready && logged("notify=1 core=0 win=0000 failed=core push buffer ctxdma rc=0x1f err=0\n"));

    /* A DMA allocation is no RM call: the last line names the step and its errno. */
    fail_mem = ctxdma_st = 0;
    dma_fail = 2U;
    run(0xc57dU, 0xc57eU, 1U);
    check_no_channel();
    assert(logged("core push buffer DMA alloc failed err=-12\n"));
    assert(logged("notify=1 core=0 win=0000 failed=core push buffer DMA alloc rc=0x0 err=-12\n"));
    dma_fail = 1U;
    run(0xc57dU, 0xc57eU, 1U);
    check_no_channel();
    assert(logged("display notifier DMA alloc failed err=-12\n"));
    assert(logged("failed=notifier DMA alloc rc=0x0 err=-12\n"));
    dma_fail = 3U; /* the first window; the core channel is up */
    run(0xc57dU, 0xc57eU, 1U);
    assert(dev.hw_channels_ready && !dev.win_ready[0]);
    assert(logged("notify=1 core=1 win=0000 failed=window push buffer DMA alloc rc=0x0 err=-12\n"));
    dma_fail = 0;

    /* The core channel is refused, or takes its first methods and never gets idle (no status exists). */
    channel_st = 0x1fU;
    run(0xc57dU, 0xc57eU, 1U);
    assert(!dev.core_ch_ready && logged("failed=core channel alloc rc=0x1f err=0\n"));
    channel_st = 0;
    idle_ok = false;
    run(0xc57dU, 0xc57eU, 1U);
    assert(dev.core_ch_ready && !dev.hw_channels_ready);
    assert(logged("notify=1 core=0 win=0000 failed=core channel init rc=0x0 err=0\n"));
    idle_ok = true;

    /* A GPU with a GSP-RM session gets all channels: notifier, core, and window and CRC notifier per head. */
    run(0xc57dU, 0xc57eU, 1U);
    assert(dev.core_ch_ready && dev.hw_channels_ready && dev.rm_disp_ready);
    assert(channels == 5U && registers == 10U && ctxdmas == 10U && kicks == 1U);
    assert(dev.heads[3].crc_notifier_ready && logged("notify=1 core=1 win=1111 failed=none rc=0x0 err=0\n"));

    /* An optional step that fails is named too, and the setup goes on: the CRC notifier of head 1 ... */
    disp_class = 0xc570U;
    sf_class = 0xc574U;
    cursor_class = 0xc57aU;
    dma_fail = 6U; /* notifier, core, window 0, CRC 0, window 1, CRC 1 */
    dma_fail_once = true;
    run(0xc57dU, 0xc57eU, 1U);
    check_head1_without_crc(0U);
    assert(logged("head 1: CRC notifier DMA alloc failed rc=0x0 err=-12;"));
    assert(logged("win=1111 failed=CRC notifier DMA alloc rc=0x0 err=-12\n"));
    fail_mem = NV_KMS_H_CRC_MEM_BASE + 1U;
    register_st = 0x1fU;
    run(0xc57dU, 0xc57eU, 1U);
    check_head1_without_crc(1U);
    assert(logged("win=1111 failed=CRC notifier ctxdma rc=0x1f err=0\n"));
    register_st = 0;
    ctxdma_st = 0x57U;
    run(0xc57dU, 0xc57eU, 1U);
    check_head1_without_crc(1U);
    assert(logged("win=1111 failed=CRC notifier ctxdma rc=0x57 err=0\n"));
    fail_mem = ctxdma_st = 0;
    fail_ctx = NV_KMS_H_CRC_CTX_BASE + 1U;
    bind_st = 0x1fU;
    run(0xc57dU, 0xc57eU, 1U);
    check_head1_without_crc(1U);
    assert(logged("win=1111 failed=CRC notifier bind rc=0x1f err=0\n"));
    fail_ctx = bind_st = 0;

    /* ... and the cursor channels. */
    fail_class = cursor_class;
    class_st = 0x1fU;
    run(0xc57dU, 0xc57eU, 1U);
    assert(dev.hw_channels_ready && dev.win_ready[3] && dev.heads[3].crc_notifier_ready && !dev.cursor_ready[0]);
    assert(logged("head 3: cursor channel alloc failed rc=0x1f\n"));
    assert(logged("win=1111 failed=cursor channel alloc rc=0x1f err=0\n"));

    /* A refused class object is named, not the core channel that is refused after it. */
    channel_st = 0x57U;
    fail_class = disp_class;
    run(0xc57dU, 0xc57eU, 1U);
    assert(channels == 1U && logged("core channel alloc failed rc=0x57\n"));
    assert(logged("failed=NvDisplay class alloc rc=0x1f err=0\n"));
    fail_class = sf_class;
    run(0xc57dU, 0xc57eU, 1U);
    assert(channels == 1U && logged("failed=SF user class alloc rc=0x1f err=0\n"));
    channel_st = fail_class = class_st = disp_class = sf_class = cursor_class = 0;

    /* A GPU without displays needs no channel; that is no failure. */
    register_st = 0x56U;
    run(0U, 0U, 0U);
    check_no_channel();
    assert(!registers && logged("notify=0 core=0 win=0000 failed=none rc=0x0 err=0\n"));
    return 0;
}
"""


class ModesetDisplaySessionTests(unittest.TestCase):
    def test_channel_setup_failure_is_reported(self) -> None:
        source = MODESET_C.read_text(encoding="utf-8")
        defines = re.findall(
            r"(?m)^#define (?:NV_KMS_H_|NVDISP_|NV_UDISP_|NV0073_CMD_SYSTEM_GET_NUM)\w+[ \t]+[^\n\\]*$",
            source,
        )
        parts = [
            HEAD,
            "\n".join(line.split("/*")[0] for line in defines),
            *(
                extract(source, f"struct {name} ", "};")
                for name in (
                    "nv0073_get_num_heads_params",
                    "nvdisp_dma_ch_alloc_params",
                    "nvdisp_pio_ch_alloc_params",
                )
            ),
            MOCKS,
            extract(source, "static void kms_push_notifier_addr_c9(", "}"),
            extract(source, "static u32 kms_register_sysmem_ctxdma(", "}"),
            extract(source, "static void kms_init_rm_display_session(", "}"),
            MAIN,
        ]
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "display_session"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-UNDEBUG", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join(parts),
                text=True,
                check=True,
            )
            run_probe(exe, "display_session", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
