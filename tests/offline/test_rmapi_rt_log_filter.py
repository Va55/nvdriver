"""The rt failure log samples noisy NOT_SUPPORTED pairs separately (#2354) and skips known wrong-size callers."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"

HARNESS = r"""
#include <stdint.h>
#include <stdio.h>
typedef uint32_t u32;
#define HZ 1000
#define DEFINE_RATELIMIT_STATE(name, interval, burst) \
    struct { int ticks, limit, last_window; } name = { interval, burst, 0 }
#define __ratelimit(state) \
    ((state)->ticks == 60 * HZ && (state)->limit == 1 && \
     sample_window > (state)->last_window && ((state)->last_window = sample_window))
#define pr_info(...) (logged = 2)
#define pr_info_ratelimited(...) (logged = 1)

static int logs_sized(u32 command, u32 id, u32 st, u32 size, int sample_window)
{
    struct { u32 command; } request = { command };
    u32 words[16] = { [6] = size }; /* paramsSize is the u32 at byte 24 */
    unsigned char *top = (unsigned char *)words;
    int logged = 0;

    %s
    return logged;
}

static int logs(u32 command, u32 id, u32 st, int sample_window)
{
    return logs_sized(command, id, st, 0, sample_window);
}

int main(void)
{
    static const struct { u32 command, id, st; int logged; } cases[] = {
        { 0x2b, 0xc639, 0x56, 2 }, { 0x2b, 0xc640, 0x56, 2 },
        { 0x2a, 0x2080a61d, 0x56, 2 }, { 0x2a, 0x2080852f, 0x56, 2 },
        { 0x2a, 0x20802096, 0x56, 2 }, { 0x2a, 0x20801344, 0x56, 2 },
        { 0x2a, 0x20809038, 0x56, 2 }, { 0x2a, 0x20810110, 0x56, 2 },
        { 0x2a, 0x20810111, 0x56, 2 }, { 0x2a, 0xc0e10105, 0x56, 2 },
        { 0x2a, 0x90e70113, 0x55, 2 },
        { 0x2a, 0x2080012f, 0x56, 0 },
        /* other statuses and other ids are still reported */
        { 0x2b, 0xc639, 0x1f, 1 }, { 0x2b, 0xc640, 0x40, 1 },
        { 0x2a, 0x2080a61d, 0x40, 1 }, { 0x2a, 0x2080852f, 0x1f, 1 },
        { 0x2a, 0x2080a618, 0x56, 1 }, { 0x2b, 0xc637, 0x56, 1 },
        { 0x2a, 0x20802096, 0x40, 1 }, { 0x2a, 0x20810110, 0x1f, 1 },
        { 0x2a, 0x90e70113, 0x56, 1 }, { 0x2a, 0x90e70113, 0x1f, 1 },
        { 0x2b, 0x2080852f, 0x56, 1 },
    };
    int failed = 0;

    for (int sample_allowed = 0; sample_allowed <= 1; sample_allowed++)
        for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
            int expected = cases[i].logged == 2 && !sample_allowed ? 0 : cases[i].logged;
            int sample_window = sample_allowed ? i + 1 : 0;
            if (logs(cases[i].command, cases[i].id, cases[i].st, sample_window) != expected) {
                printf("command %%#x id %%#x status %%#x: expected logged=%%d\n",
                       cases[i].command, cases[i].id, cases[i].st, expected);
                failed = 1;
            }
        }
    int next_window = sizeof(cases) / sizeof(cases[0]) + 1;
    if (logs(0x2b, 0xc639, 0x56, next_window) != 2 ||
        logs(0x2a, 0x2080a61d, 0x56, next_window) != 0 ||
        logs(0x2a, 0x2080a61d, 0x56, next_window + 1) != 2) {
        puts("sample budget must persist across calls and reset in the next window");
        failed = 1;
    }
    /* The one-byte 0x20809037 refusal is skipped even when a sample slot is free; nothing near it is. */
    static const struct { u32 id, st, size; int logged; } sized[] = {
        { 0x20809037, 0x1f, 1, 0 }, { 0x20809037, 0x1f, 0, 1 }, { 0x20809037, 0x1f, 2, 1 },
        { 0x20809037, 0x1f, 6024, 1 }, { 0x20809037, 0x56, 1, 1 }, { 0x20809036, 0x1f, 1, 1 },
    };
    int sized_failed = 0;

    for (unsigned i = 0; i < sizeof(sized) / sizeof(sized[0]); i++)
        if (logs_sized(0x2a, sized[i].id, sized[i].st, sized[i].size, next_window + 2 + i) != sized[i].logged)
            sized_failed = 1;
    if (sized_failed) {
        puts("only the one-byte 0x20809037 refusal may be skipped");
        failed = 1;
    }
    return failed;
}
"""


@unittest.skipUnless(shutil.which("cc"), "needs a C compiler")
class RtLogFilterTests(unittest.TestCase):
    def test_noisy_unsupported_polls_use_separate_rate_limit(self):
        source = SOURCE.read_text()
        start = source.index("/* paramsSize (NVOS54 offset 24)")
        end = source.index("\n        } else if (request.command == 0x4e", start)
        body = source[start:end]
        with tempfile.TemporaryDirectory() as tmp:
            unit, binary = Path(tmp) / "filter.c", Path(tmp) / "filter"
            unit.write_text(HARNESS % body)
            subprocess.run(["cc", "-o", str(binary), str(unit)], check=True, timeout=60)
            result = subprocess.run([str(binary)], check=False, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stdout)


if __name__ == "__main__":
    unittest.main()
