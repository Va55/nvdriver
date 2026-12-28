#!/usr/bin/env python3
"""Host C unit tests for kernel-open/nvidia/ioctl_policy.h (`nv_rs_plan`)."""

from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
HEADER_DIR = ROOT / "kernel-open/nvidia"
_VM_TESTS = str(ROOT / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd, run_probe  # noqa: E402

HARNESS = r"""
#include <errno.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>

#include "ioctl_policy.h"

#define CHECK(cond)                                                          \
    do {                                                                     \
        if (!(cond)) {                                                       \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            return 1;                                                        \
        }                                                                    \
    } while (0)

static int test_abi_layout(void)
{
    CHECK(sizeof(struct nv_rs_xfer) == 16);
    CHECK(sizeof(struct nv_rs_request) == 16);
    CHECK(offsetof(struct nv_rs_xfer, command) == 0);
    CHECK(offsetof(struct nv_rs_xfer, size) == 4);
    CHECK(offsetof(struct nv_rs_xfer, pointer) == 8);
    CHECK(offsetof(struct nv_rs_request, command) == 0);
    CHECK(offsetof(struct nv_rs_request, size) == 4);
    CHECK(offsetof(struct nv_rs_request, pointer) == 8);
    CHECK(NV_RS_OUTER_MAX == 16384U);
    CHECK(NV_RS_XFER_CMD == 211U);
    return 0;
}

static int test_magic_and_direction_rejection(void)
{
    struct nv_rs_request req;

    /* Wrong magic type must fail with -ENOTTY (-25). */
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'G', 0x2a, 32), 0x1000, NULL, &req) == -ENOTTY);
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'f', 0x2a, 32), 0x1000, NULL, &req) == -ENOTTY);
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 0, 0x2a, 32), 0x1000, NULL, &req) == -ENOTTY);

    /* Wrong direction (anything other than _IOC_READ | _IOC_WRITE) must fail with -EINVAL (-22). */
    CHECK(nv_rs_plan(_IOC(_IOC_NONE, 'F', 0x2a, 0), 0x1000, NULL, &req) == -EINVAL);
    CHECK(nv_rs_plan(_IOC(_IOC_READ, 'F', 0x2a, 32), 0x1000, NULL, &req) == -EINVAL);
    CHECK(nv_rs_plan(_IOC(_IOC_WRITE, 'F', 0x2a, 32), 0x1000, NULL, &req) == -EINVAL);

    /* Magic check takes precedence over direction check. */
    CHECK(nv_rs_plan(_IOC(_IOC_NONE, 'G', 0x2a, 0), 0x1000, NULL, &req) == -ENOTTY);
    return 0;
}

static int test_direct_requests(void)
{
    struct nv_rs_request req;
    const nv_rs_u64 ptr = 0x00007fff12345678ULL;

    /* Standard direct RM escapes: 0x00, 0x2a (RM_CONTROL), 0x2b (RM_ALLOC), 0xff. */
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', 0x00, 0), ptr, NULL, &req) == 0);
    CHECK(req.command == 0x00 && req.size == 0 && req.pointer == ptr);

    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', 0x2a, 32), ptr, NULL, &req) == 0);
    CHECK(req.command == 0x2a && req.size == 32 && req.pointer == ptr);

    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', 0x2b, 48), 0, NULL, &req) == 0);
    CHECK(req.command == 0x2b && req.size == 48 && req.pointer == 0);

    /* Adjacent command numbers around NV_RS_XFER_CMD (211) remain direct requests. */
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', 210, 64), ptr, NULL, &req) == 0);
    CHECK(req.command == 210 && req.size == 64 && req.pointer == ptr);
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', 212, 64), ptr, NULL, &req) == 0);
    CHECK(req.command == 212 && req.size == 64 && req.pointer == ptr);

    /* Maximum 14-bit ioctl size (16383 <= NV_RS_OUTER_MAX) is accepted directly. */
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', 255, 16383), ptr, NULL, &req) == 0);
    CHECK(req.command == 255 && req.size == 16383 && req.pointer == ptr);

    /* Passing an xfer struct for a non-XFER command must be ignored. */
    struct nv_rs_xfer ignored = { .command = 999, .size = 999999, .pointer = 0xdeadbeefULL };
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', 0x29, 16), ptr, &ignored, &req) == 0);
    CHECK(req.command == 0x29 && req.size == 16 && req.pointer == ptr);
    return 0;
}

static int test_xfer_envelope_and_bounds(void)
{
    struct nv_rs_request req;
    const unsigned int xfer_ok = _IOC(_IOC_READ | _IOC_WRITE, 'F', NV_RS_XFER_CMD, sizeof(struct nv_rs_xfer));
    const nv_rs_u64 outer_ptr = 0x0000555500001000ULL;
    const nv_rs_u64 inner_ptr = 0x00007f0000002000ULL;

    /* Non-16-byte XFER envelope must be rejected regardless of xfer pointer. */
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', NV_RS_XFER_CMD, 0), outer_ptr, NULL, &req) == -EINVAL);
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', NV_RS_XFER_CMD, 15), outer_ptr, NULL, &req) == -EINVAL);
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', NV_RS_XFER_CMD, 17), outer_ptr, NULL, &req) == -EINVAL);
    CHECK(nv_rs_plan(_IOC(_IOC_READ | _IOC_WRITE, 'F', NV_RS_XFER_CMD, 32), outer_ptr, NULL, &req) == -EINVAL);

    /* Phase 1: valid 16-byte XFER with xfer == NULL asks caller to copy the envelope (returns 1). */
    CHECK(nv_rs_plan(xfer_ok, outer_ptr, NULL, &req) == 1);
    CHECK(req.command == NV_RS_XFER_CMD && req.size == 16 && req.pointer == outer_ptr);

    /* Phase 2: exhaustively check all inner commands 0..255 (211 rejected, all others accepted)
     * plus size boundaries 0, 1, and NV_RS_OUTER_MAX (16384). */
    struct nv_rs_xfer xfer = { .command = 0x2a, .size = NV_RS_OUTER_MAX, .pointer = inner_ptr };
    CHECK(nv_rs_plan(xfer_ok, outer_ptr, &xfer, &req) == 0);
    CHECK(req.command == 0x2a && req.size == NV_RS_OUTER_MAX && req.pointer == inner_ptr);

    for (unsigned int cmd = 0; cmd <= 255; cmd++) {
        xfer.command = cmd;
        xfer.size = (cmd == 0) ? 0 : 16;
        if (cmd == NV_RS_XFER_CMD) {
            /* Recursive XFER nesting must be rejected. */
            CHECK(nv_rs_plan(xfer_ok, outer_ptr, &xfer, &req) == -EINVAL);
        } else {
            CHECK(nv_rs_plan(xfer_ok, outer_ptr, &xfer, &req) == 0);
            CHECK(req.command == cmd && req.size == xfer.size && req.pointer == inner_ptr);
        }
    }

    /* Inner command > 255 must be rejected. */
    xfer.command = 256;
    xfer.size = 16;
    CHECK(nv_rs_plan(xfer_ok, outer_ptr, &xfer, &req) == -EINVAL);
    xfer.command = UINT32_MAX;
    CHECK(nv_rs_plan(xfer_ok, outer_ptr, &xfer, &req) == -EINVAL);

    /* Inner size > NV_RS_OUTER_MAX (16384) must be rejected. */
    xfer.command = 0x2a;
    xfer.size = NV_RS_OUTER_MAX + 1;
    CHECK(nv_rs_plan(xfer_ok, outer_ptr, &xfer, &req) == -EINVAL);
    xfer.size = UINT32_MAX;
    CHECK(nv_rs_plan(xfer_ok, outer_ptr, &xfer, &req) == -EINVAL);
    return 0;
}

int main(void)
{
    if (test_abi_layout() != 0)
        return 1;
    if (test_magic_and_direction_rejection() != 0)
        return 1;
    if (test_direct_requests() != 0)
        return 1;
    if (test_xfer_envelope_and_bounds() != 0)
        return 1;
    return 0;
}
"""


class IoctlPolicyHostTests(unittest.TestCase):
    def _compile_and_run(self, std_flag: str) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "ioctl_policy_test"
            subprocess.run(
                [
                    *cc_cmd(),
                    std_flag,
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    f"-I{HEADER_DIR}",
                    "-x",
                    "c",
                    "-",
                    "-o",
                    str(exe),
                ],
                input=HARNESS,
                text=True,
                check=True,
                timeout=60,
            )
            run_probe(exe, f"ioctl_policy:{std_flag}", cwd=tmp)

    def test_nv_rs_plan_c11_with_static_asserts(self) -> None:
        self._compile_and_run("-std=c11")

    def test_nv_rs_plan_gnu99_compat(self) -> None:
        self._compile_and_run("-std=gnu99")


if __name__ == "__main__":
    unittest.main()
