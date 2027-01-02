import pathlib
import re
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(pathlib.Path(__file__).resolve().parents[1] / "vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402


class TestRmAllocTraceSize(unittest.TestCase):
    def test_alloc_size(self):
        root = pathlib.Path(__file__).resolve().parents[2]
        source = root / "kernel-open/nvidia/rmapi_node.c"

        text = source.read_text()

        helpers = re.search(
            r"^static bool nv_rs_rmapi_rm_op_status\(.*?^\}\n\n"
            r"static u64 nv_rs_rmapi_alloc_size\(.*?^\}",
            text,
            re.M | re.S,
        )
        emission = re.search(r"^copy_top:(.*?)^    /\* As nvidia_ioctl:", text, re.M | re.S)
        self.assertIsNotNone(helpers)
        self.assertIsNotNone(emission)

        harness = r"""
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

""" + helpers.group(0) + r"""

#define nv_rs_trace_rm_op(...) ((void)0)

static void nv_rs_trace_rm_alloc(u32 client, u32 object, u32 class_id, u32 status, u64 size)
{
    printf("%u %u %u %u %llu\n", client, object, class_id, status,
           (unsigned long long)size);
}

static void reply(long result, u32 size, u32 class_id, u32 status, u8 *params, size_t length)
{
    struct { u32 command, size; } request = {0x2b, size};
    u32 words[12] = {class_id == 0x41 ? 0 : 11, 22, 33, class_id};
    u8 *top = (u8 *)words;
    words[size == 48 ? 10 : 7] = status;

    puts("reply");
""" + emission.group(1) + r"""
}

int main(void)
{
    _Alignas(8) u8 storage[129] = {0};
    u8 *p = storage + 1;
    u64 value = 4294967297ULL;
    memcpy(p + 64, &value, sizeof(value));

    reply(0, 48, 0x40, 0, p, 128);
    reply(0, 32, 0x3e, 7, p, 72);
    reply(0, 48, 0x40, 0, p, 71);
    reply(0, 48, 0x40, 0, NULL, 0);
    reply(0, 48, 0xc56f, 0, p, 128);
    reply(0, 48, 0x41, 0, NULL, 0);
    reply(0, 32, 0x41, 7, NULL, 0);
    reply(-22, 48, 0x40, 0, p, 128);
    return 0;
}
"""

        expected = [
            "reply", "11 33 64 0 4294967297",
            "reply", "11 33 62 7 4294967297",
            "reply", "11 33 64 0 0",
            "reply", "11 33 64 0 0",
            "reply", "11 33 50543 0 0",
            "reply", "33 33 65 0 0",
            "reply", "0 33 65 7 0",
            "reply",
        ]

        with tempfile.TemporaryDirectory() as tmp:
            tmpdir = pathlib.Path(tmp)
            c_file = tmpdir / "test.c"
            executable = tmpdir / "test"

            c_file.write_text(harness)

            subprocess.run(
                [
                    *cc_cmd(),
                    "-Wall",
                    "-Werror",
                    "-std=c11",
                    str(c_file),
                    "-o",
                    str(executable),
                ],
                check=True,
            )

            result = subprocess.run(
                [str(executable)],
                capture_output=True,
                text=True,
                check=True,
            )

        self.assertEqual(result.stdout.splitlines(), expected)


if __name__ == "__main__":
    unittest.main()
