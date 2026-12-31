"""Exercise the stock-format QUERY_DPY_STATIC_DATA reply without a KMS device."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
else:
    from cc_helper import cc_cmd, run_probe

ROOT = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset"
MOCK = r'''
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint32_t u32;
typedef uint8_t u8;
#define __user
#define READ_ONCE(x) (x)
#define copy_from_user(d, s, n) (memcpy(d, s, n), 0)
#define copy_to_user copy_from_user
#define mutex_lock(l) ((void)0)
#define mutex_unlock(l) ((void)0)
#define nv_rs_nvkms_validate_query_dpy_static_data(...) 0
#undef static_assert
#define static_assert(expr) _Static_assert((expr), #expr)
'''
FIXTURE = r'''
struct nv_rs_kms_device_slot { u32 num_disps, num_conns; struct nv_rs_kms_connector_info conns[2]; };
struct nv_rs_modeset_file { struct nv_rs_kms_device_slot device; u32 abi; };
struct nv_rs_kms_ioctl_params { uintptr_t address; u32 size; };
#define nv_rs_modeset_find_device_locked(f, h) ((h) == 1 ? &(f)->device : NULL)
'''
CASES = r'''
struct reply { u32 connector, type; char dp_address[64]; u8 internal, mst; u32 heads; };
int main(void) {
    struct nv_rs_modeset_file file = { .device = { .num_disps = 1, .num_conns = 2 } };
    struct { u32 device, disp, dpy; struct reply reply; u32 hdr; } args = { .device = 1, .disp = 1, .dpy = 4 };
    struct nv_rs_kms_ioctl_params params = { (uintptr_t)&args, 92 };
    struct nv_rs_kms_connector_info *ci = &file.device.conns[1];
    ci->dpy_id = 4; ci->possible_heads = 0x5; ci->internal = 1;
    ci->display_type = 2; /* NV0073 display type DFP */
    assert(sizeof(args) == 96 && sizeof(*ci) == 44);
    assert(nv_rs_modeset_query_dpy_static_data(&file, &params) == 0);
    assert(args.reply.connector == 2 && args.reply.heads == 0x5);
    assert(args.reply.type == 2 && args.reply.internal && !args.reply.mst);
    ci->internal = 0; ci->is_dp_mst = 1; ci->possible_heads = 2;
    assert(nv_rs_modeset_query_dpy_static_data(&file, &params) == 0);
    assert(!args.reply.internal && args.reply.mst && args.reply.heads == 2);
    args.dpy = 8;
    assert(nv_rs_modeset_query_dpy_static_data(&file, &params) == -EINVAL);
    /* an ID of several displays: the first of them, as in stock's nvGetDpyEvoFromDispEvo */
    args.dpy = 0xc;
    assert(nv_rs_modeset_query_dpy_static_data(&file, &params) == 0 && args.reply.connector == 2);
    file.device.conns[0].dpy_id = 8; file.device.conns[0].possible_heads = 1;
    assert(nv_rs_modeset_query_dpy_static_data(&file, &params) == 0);
    assert(args.reply.connector == 1 && args.reply.heads == 1);

    /* 615 appended isHDRCapable to the reply; 620 also finds the display without its dispHandle. */
    args.dpy = 4;
    for (file.abi = NV_RS_KMS_CLIENT_580; file.abi <= NV_RS_KMS_CLIENT_620; file.abi++) {
        const bool since_615 = file.abi != NV_RS_KMS_CLIENT_580;
        args.disp = 1; args.reply.connector = 0; args.hdr = 0xaaaaaaaa;
        params.size = since_615 ? 96 : 92;
        assert(nv_rs_modeset_query_dpy_static_data(&file, &params) == 0);
        assert(args.reply.connector == 2 && args.hdr == (since_615 ? 0 : 0xaaaaaaaa));
        args.disp = 0;
        assert(nv_rs_modeset_query_dpy_static_data(&file, &params) == (file.abi == NV_RS_KMS_CLIENT_620 ? 0 : -EINVAL));
        args.disp = 1; params.size = since_615 ? 92 : 96;
        assert(nv_rs_modeset_query_dpy_static_data(&file, &params) == -EINVAL);
    }
}
'''


class StaticRoutingTests(unittest.TestCase):
    def test_return_cached_display_routing(self):
        abi = (ROOT / 'nv_rs_kms_abi.h').read_text()
        start = abi.index('struct nv_rs_kms_connector_info {')
        connector = abi[start:abi.index('};', start) + 2]
        code = (ROOT / 'nvidia_rs_modeset.c').read_text()
        releases = '\n'.join(line for line in code.splitlines() if line.startswith('#define NV_RS_KMS_CLIENT_'))
        handlers = []
        for signature in ('static bool nv_rs_kms_client_since_615(', 'static u32 nv_rs_kms_client_disp(',
                          'static int nv_rs_modeset_dpy_index_locked(',
                          'static long nv_rs_modeset_query_dpy_static_data('):
            start = code.index(signature)
            handlers.append(code[start:code.index('\n}', start) + 2])
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / 'probe'
            subprocess.run([*cc_cmd(), '-std=c11', '-Wall', '-Werror', '-x', 'c', '-', '-o', str(probe)],
                           input='\n'.join((MOCK, connector, releases, FIXTURE, *handlers, CASES)), text=True, check=True)
            run_probe(probe, 'return_cached_display_routing', cwd=tmp)


if __name__ == "__main__":
    unittest.main()
