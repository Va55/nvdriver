"""Golden check of /proc/driver/nvidia/gpus/<bdf>/memory (rmapi_node.c nv_rs_proc_gpu_memory_show).

Programs read this file to size themselves, so its lines are an interface: names, order, unit and the words
"unknown" and "# unavailable" stay. The show function is compiled as written against mocks.
"""

import re
import subprocess
import sys
import unittest
from pathlib import Path

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"
HEADER = SOURCE.with_suffix(".h")
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "kernel-module-gate"))
from c_fixture import CSource, compiled_c_harness

FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define BUILD_BUG_ON(x) _Static_assert(!(x), #x)
#define spin_lock_irqsave(lock, flags) ((void)(lock), assert(!spinning), spinning++, (flags) = 0)
#define spin_unlock_irqrestore(lock, flags) ((void)(lock), (void)(flags), assert(spinning == 1), spinning--)
#define mutex_unlock(lock) ((void)(lock), locked--)
#define current 0
#define task_tgid_nr(task) 77
struct seq_file { void *private; };
struct proc_dir_entry { bool exists; };
struct nv_rs_gpu_owner {
    int error;
    struct nv_rs_client_vram_snapshot *snapshot;
};
struct nv_rs_rmapi_gpu_node {
    bool live, gsp_rm_gpu;
    u32 gpu_id;
    struct nv_rs_gpu_owner *owner;
    struct proc_dir_entry *proc_dir;
    char bdf[32];
};
typedef int (*show_fn)(struct seq_file *, void *);
static show_fn memory_show;
static int locked, lock_calls, spinning, snapshot_calls, report_calls;
static int nv_rs_rmapi_lock, nv_rs_rmapi_gpu_dev_lock;
static void nv_rs_rmapi_lock_acquire(void) { assert(!spinning); locked++; lock_calls++; }
static void nv_rs_rmapi_node_unlock(void) { mutex_unlock(&nv_rs_rmapi_lock); }
#define seq_puts(m, text) ((void)(m), fputs(text, stdout))
#define seq_printf(m, ...) ((void)(m), printf(__VA_ARGS__))
%(struct)s
%(snapshot)s
static struct nv_rs_memory_report given;
static bool nv_rs_rmapi_memory_report(u32 gpu_id, u32 pid, struct nv_rs_memory_report *out)
{
    report_calls++;
    assert(locked == 1 && !spinning && gpu_id == 0x100 && pid == 77);
    *out = given;
    return given.total != 0;
}
static int nv_rs_gpu_owner_read_client_vram(const struct nv_rs_gpu_owner *owner,
                                           struct nv_rs_client_vram_snapshot *out)
{
    snapshot_calls++;
    assert(!locked && spinning == 1);
    if (owner->error)
        return owner->error;
    *out = *owner->snapshot;
    return 0;
}
%(emit)s
%(show)s
%(client_show)s
static struct proc_dir_entry directory;
static struct proc_dir_entry *proc_mkdir(const char *name, struct proc_dir_entry *parent)
{
    assert(parent == &directory && strcmp(name, "0000:01:00.0") == 0);
    return &directory;
}
static void proc_create_single_data(const char *name, int mode, struct proc_dir_entry *parent,
                                    show_fn show, void *data)
{
    assert(parent == &directory && mode == 0444 && data);
    if (strcmp(name, "memory") == 0)
        memory_show = show;
}
#define nv_rs_proc_gpu_info_show NULL
#define nv_rs_proc_gpu_power_show NULL
#define nv_rs_proc_gpu_registry_show NULL
static void register_gpu(struct nv_rs_rmapi_gpu_node *node, struct proc_dir_entry *nv_rs_proc_gpus)
{
    struct { unsigned int domain, bus, slot, function; } gpu = {0, 1, 0, 0};
%(register)s
}
int main(int argc, char **argv)
{
    bool pre_gsp = strcmp(argv[1], "pre-gsp") == 0;
    const char *phase = argv[2];
    struct nv_rs_client_vram_snapshot snapshot = {
        .revision = 2, .effective_total = 32ull << 30, .heap_total = 30ull << 30,
        .heap_free = 30ull << 30, .largest_free = 30ull << 30,
    };
    struct nv_rs_gpu_owner owner = { .snapshot = &snapshot };
    struct nv_rs_rmapi_gpu_node node = {
        .live = strcmp(phase, "gone") != 0,
        .gsp_rm_gpu = !pre_gsp,
        .gpu_id = 0x100,
        .owner = strcmp(phase, "no-owner") == 0 ? NULL : &owner,
    };
    struct seq_file m = { &node };
    bool owns_nvidia_procfs = strcmp(phase, "unowned") != 0;

    assert(argc == 3);
    register_gpu(&node, owns_nvidia_procfs ? &directory : NULL);
    if (!owns_nvidia_procfs) {
        assert(!node.proc_dir && !memory_show);
        return 0;
    }
    assert(memory_show == (pre_gsp ? nv_rs_proc_gpu_client_vram_show : nv_rs_proc_gpu_memory_show));
    if (!pre_gsp && strcmp(phase, "refused") != 0)
        given = (struct nv_rs_memory_report){ 8ull << 30, 3ull << 30, 1ull << 30,
            strcmp(phase, "off") != 0 ? 1ull << 30 : 0, { 5ull << 20, 1ull << 20, [11] = 7ull << 20 },
            strcmp(phase, "busy") != 0 };
    if (strcmp(phase, "allocated") == 0) {
        snapshot.heap_free -= 64ull << 20;
        snapshot.largest_free -= 128ull << 20;
    }
    if (strcmp(phase, "absent") == 0)
        owner.error = -ENODATA;
    if (strcmp(phase, "churn") == 0) {
        assert(memory_show(&m, NULL) == 0);
        owner.error = -ENODATA;
        assert(memory_show(&m, NULL) == 0);
        owner.error = 0;
        snapshot.revision += 4;
    }
    assert(memory_show(&m, NULL) == 0 && !locked && !spinning);
    assert(lock_calls == !pre_gsp && report_calls == (!pre_gsp && node.live));
    assert(snapshot_calls == ((pre_gsp && node.live && node.owner)
        ? (strcmp(phase, "churn") == 0 ? 3 : 1) : 0));
    return 0;
}
"""

REPORT = """\
Total:              8388608 kB
Free:               3145728 kB
LargestFree:        1048576 kB
Movable:         {movable:>10} kB
MoveMaxRequest:     1048576 kB
"""
REASONS = """\
StaysRequested:        1024 kB
StaysPageKind:            0 kB
StaysCpuMapped:           0 kB
StaysOtherUser:           0 kB
StaysUnmapped:            0 kB
StaysMapping:             0 kB
StaysDriver:              0 kB
StaysSpaceShared:         0 kB
StaysTooLarge:            0 kB
StaysLibrary:             0 kB
StaysInUse:            7168 kB
"""
PRE_GSP_IDLE = """\
Total:             31457280 kB
Free:              31457280 kB
LargestFree:       31457280 kB
Movable:            unknown
MoveMaxRequest:           0 kB
"""


class GpuMemoryReport(unittest.TestCase):
    def test_lines(self):
        source = CSource(SOURCE)
        text = FIXTURE % {
            "struct": source.struct("nv_rs_memory_report"),
            "snapshot": CSource(HEADER).struct("nv_rs_client_vram_snapshot"),
            "emit": source.function("static int nv_rs_proc_gpu_memory_emit("),
            "show": source.function("static int nv_rs_proc_gpu_memory_show("),
            "client_show": source.function("static int nv_rs_proc_gpu_client_vram_show("),
            "register": re.search(r"^    if \(nv_rs_proc_gpus\) \{.*?(?=^    /\* Stock creates capabilities)",
                                  source.text, re.DOTALL | re.MULTILINE).group(0),
        }
        with compiled_c_harness("gpu_memory", text, ("-Wno-format",)) as exe:
            def run(case, gpu="gsp"):
                return subprocess.run(
                    [exe, gpu, case], check=True, capture_output=True, text=True, timeout=60
                ).stdout

            full = REPORT.format(movable=5120)
            self.assertEqual(run("full"), full + REASONS)
            self.assertEqual(run("off"), full[:full.index("MoveMax")] + "MoveMaxRequest:           0 kB\n")
            self.assertEqual(run("busy"), full.replace("         5120 kB\nMove", "      unknown\nMove", 1))
            self.assertEqual(run("gone"), "# unavailable\n")
            self.assertEqual(run("refused"), "# unavailable\n")
            self.assertEqual(run("unowned"), "")
            self.assertEqual(run("unowned", "pre-gsp"), "")
            for case in ("gone", "no-owner", "absent"):
                self.assertEqual(run(case, "pre-gsp"), "# unavailable\n")
            self.assertEqual(run("idle", "pre-gsp"), PRE_GSP_IDLE)
            self.assertEqual(run("churn", "pre-gsp"), PRE_GSP_IDLE + "# unavailable\n" + PRE_GSP_IDLE)
            allocated = (PRE_GSP_IDLE
                         .replace("Free:              31457280", "Free:              31391744")
                         .replace("LargestFree:       31457280", "LargestFree:       31326208"))
            self.assertEqual(run("allocated", "pre-gsp"), allocated)


if __name__ == "__main__":
    unittest.main()
