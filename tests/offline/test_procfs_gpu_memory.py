"""Golden check of /proc/driver/nvidia/gpus/<bdf>/memory (rmapi_node.c nv_rs_proc_gpu_memory_show).

Programs read this file to size themselves, so its lines are an interface: names, order, unit and the words
"unknown" and "# unavailable" stay. The show function is compiled as written against mocks.
"""

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"

FIXTURE = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define BUILD_BUG_ON(x) _Static_assert(!(x), #x)
#define spin_lock_irqsave(lock, flags) ((void)(lock), (flags) = 0)
#define spin_unlock_irqrestore(lock, flags) ((void)(lock), (void)(flags))
#define mutex_unlock(lock) ((void)(lock), locked--)
#define current 0
#define task_tgid_nr(task) 77
struct seq_file { void *private; };
struct nv_rs_rmapi_gpu_node { bool live; u32 gpu_id; };
static int locked, nv_rs_rmapi_lock, nv_rs_rmapi_gpu_dev_lock;
static void nv_rs_rmapi_lock_acquire(void) { locked++; }
#define seq_puts(m, text) ((void)(m), fputs(text, stdout))
#define seq_printf(m, ...) ((void)(m), printf(__VA_ARGS__))
%(struct)s
static struct nv_rs_memory_report given;
static bool nv_rs_rmapi_memory_report(u32 gpu_id, u32 pid, struct nv_rs_memory_report *out)
{
    assert(locked == 1 && gpu_id == 0x100 && pid == 77);
    *out = given;
    return given.total != 0;
}
%(show)s
int main(int argc, char **argv)
{
    struct nv_rs_rmapi_gpu_node node = { strcmp(argv[1], "gone") != 0, 0x100 };
    struct seq_file m = { &node };
    (void)argc;
    if (strcmp(argv[1], "refused") != 0)
        given = (struct nv_rs_memory_report){ 8ull << 30, 3ull << 30, 1ull << 30,
            strcmp(argv[1], "off") != 0 ? 1ull << 30 : 0, { 5ull << 20, 1ull << 20, [11] = 7ull << 20 },
            strcmp(argv[1], "busy") != 0 };
    assert(nv_rs_proc_gpu_memory_show(&m, NULL) == 0 && locked == 0);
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


class GpuMemoryReport(unittest.TestCase):
    def test_lines(self):
        source = SOURCE.read_text(encoding="utf-8")
        cut = lambda pattern: re.search(pattern, source, re.S | re.M).group(0)
        text = FIXTURE % {
            "struct": cut(r"^struct nv_rs_memory_report \{.*?^\};"),
            "show": cut(r"^static int nv_rs_proc_gpu_memory_show\(.*?^\}"),
        }
        with tempfile.TemporaryDirectory() as tmp:
            c, exe = Path(tmp, "t.c"), Path(tmp, "t")
            c.write_text(text, encoding="utf-8")
            subprocess.run(
                [os.environ.get("CC", "cc"), "-Wall", "-Werror", "-Wno-format", c, "-o", exe],
                check=True,
                timeout=60,
            )
            run = lambda case: subprocess.run(
                [exe, case], check=True, capture_output=True, text=True, timeout=60
            ).stdout
            full = REPORT.format(movable=5120)
            self.assertEqual(run("full"), full + REASONS)
            self.assertEqual(run("off"), full[:full.index("MoveMax")] + "MoveMaxRequest:           0 kB\n")
            self.assertEqual(run("busy"), full.replace("         5120 kB\nMove", "      unknown\nMove", 1))
            self.assertEqual(run("gone"), "# unavailable\n")
            self.assertEqual(run("refused"), "# unavailable\n")


if __name__ == "__main__":
    unittest.main()
