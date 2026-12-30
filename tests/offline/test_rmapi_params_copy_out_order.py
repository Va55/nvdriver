"""Run the RM_CONTROL copy-out tail of nv_rs_rmapi_ioctl against faulting user copies.

serverControlApiCopyOut (620.85.02 control.c:314-326) marks the main copy SKIP_COPYOUT from the
control's own status before embeddedParamCopyOut (control.c:331) can fold an embedded copy fault
into that status, so a control that succeeded still has its parameters copied out
(rmapiParamsRelease, control.c:339; param_copy.c:173).
"""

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


def copy_out_tail() -> str:
    text = SOURCE.read_text()
    ioctl = text.index("static long nv_rs_rmapi_ioctl(")
    # From the end of the runtime_engines log block (the last statement before the user copies)
    # to the label that copies the request block back.
    begin = text.index("    for (index = 0; index < write_count; index++) {", ioctl)
    begin = text.rindex("\n    }\n", ioctl, begin) + len("\n    }\n")
    end = text.index("copy_top:", begin)
    return text[begin:end]


class ParamsCopyOutOrder(unittest.TestCase):
    def test_nested_fault_keeps_main_copy_of_successful_control(self):
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "copy_out"
            subprocess.run(
                [*cc_cmd(), "-UNDEBUG", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                check=True, text=True, input=FIXTURE.replace("TAIL", copy_out_tail()), timeout=60,
            )
            run_probe(exe, "rmapi_params_copy_out_order")


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define RM_CONTROL 0x2au
#define OK 0u
#define INVALID_ADDRESS 0x1eu
#define NOT_SUPPORTED 0x56u
#define NESTED_USER 0x1000u
#define PARAMS_USER 0x2000u
#define COPYOUT_ON_ERROR_CMD 0x00731341u
struct nv_rs_rmapi_write { u64 address; const u8 *data; size_t length; u8 inline_data[64]; bool use_inline; };
struct nv_rs_request { u32 command; u32 size; };
static u8 user_params[16];
static int nested_copies, params_copies;
static bool nested_faults;
static void *u64_to_user_ptr(u64 address) { return (void *)(uintptr_t)address; }
static u32 status(const u8 *top) { u32 v; memcpy(&v, top + 28, 4); return v; }
static unsigned long copy_to_user(void *to, const void *from, size_t n)
{
    if ((uintptr_t)to == NESTED_USER) {
        ++nested_copies;
        return nested_faults ? n : 0;
    }
    assert((uintptr_t)to == PARAMS_USER && n <= sizeof(user_params));
    ++params_copies;
    memcpy(user_params, from, n);
    return 0;
}
/* Node::copy_fault(output = true): an OK status becomes INVALID_ADDRESS; an error stays. */
static int nv_rs_rmapi_copy_fault(u32 escape, u8 *top, size_t top_length, bool output)
{
    u32 v = INVALID_ADDRESS;
    assert(escape == RM_CONTROL && top_length >= 32 && output);
    if (status(top) == OK)
        memcpy(top + 28, &v, 4);
    return 0;
}
/* Node::nested_copy_out and Node::params_copy_out for RM_CONTROL. */
static bool nv_rs_rmapi_nested_copy_out(const u8 *top, size_t top_length)
{
    return top_length >= 32 && status(top) == OK;
}
static bool nv_rs_rmapi_params_copy_out(u32 escape, const u8 *top, size_t top_length,
                                        const u8 *params, size_t params_length, bool had_nonzero_tail)
{
    u32 cmd;
    assert(had_nonzero_tail);
    assert(params && params_length == sizeof(user_params));
    memcpy(&cmd, top + 8, 4);
    return escape != RM_CONTROL || top_length < 32 || status(top) == OK || cmd == COPYOUT_ON_ERROR_CMD;
}

static void run(u32 cmd, u32 st, bool fault, bool *copied, u32 *final_status, bool *reply)
{
    struct nv_rs_request request = { RM_CONTROL, 32 };
    struct nv_rs_rmapi_write writes[3];
    u8 top_buf[32] = { 0 }, *top = top_buf;
    u8 params[16];
    u8 nested_buf[8] = { 0 }, *nested = nested_buf;
    u64 address = PARAMS_USER, nested_out = NESTED_USER;
    size_t length = sizeof(params), nested_len = sizeof(nested_buf);
    u32 write_count = 0, index;
    u64 original_tail = 0;
    bool reply_copied = true, params_out;

    (void)writes;
    memcpy(top + 8, &cmd, 4);
    memcpy(top + 28, &st, 4);
    memset(params, 0x5a, sizeof(params));
    memcpy(&original_tail, params + 8, sizeof(original_tail));
    memset(user_params, 0xa5, sizeof(user_params));
    nested_copies = params_copies = 0;
    nested_faults = fault;
TAIL
    (void)params_out;
    *copied = params_copies == 1 && user_params[0] == 0x5a;
    *final_status = status(top);
    *reply = reply_copied;
}

int main(void)
{
    bool copied, reply;
    u32 st;

    /* A successful control whose nested output copy faults: the reply carries INVALID_ADDRESS,
     * and the parameters still go out, as stock decided SKIP_COPYOUT from the control's OK. */
    run(0x0080170du, OK, true, &copied, &st, &reply);
    assert(nested_copies == 1 && copied && st == INVALID_ADDRESS && !reply);

    /* Without the fault, both copies go out and the status stays OK. */
    run(0x0080170du, OK, false, &copied, &st, &reply);
    assert(nested_copies == 1 && copied && st == OK && reply);

    /* A failed control leaves the caller's parameters alone, and its nested buffer too. */
    run(0x0080170du, NOT_SUPPORTED, false, &copied, &st, &reply);
    assert(nested_copies == 0 && params_copies == 0 && st == NOT_SUPPORTED && reply);

    /* Unless its method copies out on error. */
    run(COPYOUT_ON_ERROR_CMD, NOT_SUPPORTED, false, &copied, &st, &reply);
    assert(copied && st == NOT_SUPPORTED);
    return 0;
}
"""


if __name__ == "__main__":
    unittest.main()
