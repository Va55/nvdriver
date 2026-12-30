"""The rm_op trace decodes the status of every RM request it reports, heap requests included."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[1] / "vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd, run_probe  # noqa: E402


SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"

FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
typedef uint8_t u8;
typedef uint32_t u32;
HELPER
int main(void)
{
    _Alignas(8) u32 top[0xbc / 4];
    u32 id, st;

    for (u32 i = 0; i < 0xbc / 4; i++)
        top[i] = 0x1000 + i * 4;
    assert(nv_rs_rmapi_rm_op_status(0x4a, (u8 *)top, 0xb8, &id, &st));
    assert(id == 0x1008 && st == 0x1014);
    assert(!nv_rs_rmapi_rm_op_status(0x4a, (u8 *)top, 0xb7, &id, &st));
    top[0x14 / 4] = 0;
    assert(nv_rs_rmapi_rm_op_status(0x4a, (u8 *)top, 0xbc, &id, &st));
    assert(id == 0x1008 && st == 0);
    assert(nv_rs_rmapi_rm_op_status(0x2a, (u8 *)top, 0x20, &id, &st));
    assert(id == 0x1008 && st == 0x101c);
    assert(nv_rs_rmapi_rm_op_status(0x2b, (u8 *)top, 0x30, &id, &st));
    assert(id == 0x100c && st == 0x1028);
    assert(nv_rs_rmapi_rm_op_status(0x2b, (u8 *)top, 0x20, &id, &st));
    assert(id == 0x100c && st == 0x101c);
    assert(!nv_rs_rmapi_rm_op_status(0x29, (u8 *)top, 0xb8, &id, &st));
    return 0;
}
"""


class RmOpStatus(unittest.TestCase):
    def test_decodes_each_request(self):
        text = SOURCE.read_text()
        begin = text.index("static bool nv_rs_rmapi_rm_op_status(")
        end = text.index("\n}\n", begin) + 3
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "rm_op_status"
            subprocess.run(
                [*cc_cmd(), "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                check=True, text=True, input=FIXTURE.replace("HELPER", text[begin:end]), timeout=60,
            )
            run_probe(exe, "rmapi_rm_op_status")


if __name__ == "__main__":
    unittest.main()
