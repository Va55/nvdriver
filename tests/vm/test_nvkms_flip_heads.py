"""FLIP looks at every entry of the client's pFlipHead array, in the layout of the client's release."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
    from .test_drm_wayland_syncobj import extract_function
else:
    from cc_helper import cc_cmd, run_probe
    from test_drm_wayland_syncobj import extract_function

DRIVER = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
MOCK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __user
#define NV_RS_KMS_MAX_HEADS 4U
#define GFP_KERNEL 0
static int allocated, fail_alloc;
#define kvzalloc(n, flags) (fail_alloc ? NULL : (++allocated, calloc(1, n)))
#define kvfree(ptr) do { --allocated; free(ptr); } while (0)
static unsigned long readable;
static unsigned long copy_from_user(void *dst, const void *src, unsigned long n) {
    if (n > readable) return n - readable;
    memcpy(dst, src, n);
    return 0;
}
"""
CASES = r"""
#define ENTRY 5064U
static uint64_t array[3 * ENTRY / 8];
static void entry(u32 i, u32 first, u32 second) {
    u32 words[2] = { first, second };
    memcpy((char *)array + i * ENTRY, words, sizeof(words));
}
static int heads(u32 count, bool has_sd, u32 *mask) {
    int rc = nv_rs_modeset_read_flip_heads((u64)(uintptr_t)array, count, ENTRY, has_sd, mask);
    assert(!allocated);
    return rc;
}
int main(void) {
    u32 mask;

    /* An entry that names no head the driver could have leaves the mask empty. */
    readable = sizeof(array);
    /* 580 and 615: sd, head */
    entry(0, 0, 2); entry(1, 0, 0); entry(2, 0, 3);
    assert(!heads(3, true, &mask) && mask == 0xdU);
    entry(2, 1, 3); /* a second subdevice */
    assert(!heads(3, true, &mask) && !mask);
    assert(!heads(2, true, &mask) && mask == 0x5U);

    /* since 620: head, padding, which is not looked at */
    entry(0, 1, 7); entry(1, 0, 7); entry(2, 3, 7);
    assert(!heads(3, false, &mask) && mask == 0xbU);
    entry(2, 1, 0); /* a head named twice */
    assert(!heads(3, false, &mask) && !mask);
    entry(2, NV_RS_KMS_MAX_HEADS, 0);
    assert(!heads(3, false, &mask) && !mask);
    entry(2, UINT32_MAX, 0);
    assert(!heads(3, false, &mask) && !mask);
    readable = 3 * ENTRY - 1;
    assert(heads(3, false, &mask) == -EFAULT && !mask);
    fail_alloc = 1;
    assert(heads(1, false, &mask) == -ENOMEM && !mask);
}
"""


class FlipHeadTests(unittest.TestCase):
    def test_every_entry_is_checked(self):
        function = extract_function(DRIVER.read_text(), "static int nv_rs_modeset_read_flip_heads(")
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe"
            subprocess.run([*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input="\n".join((MOCK, function, CASES)), text=True, check=True)
            run_probe(probe, "nvkms_flip_heads", cwd=directory)


if __name__ == "__main__":
    unittest.main()
