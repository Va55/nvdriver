// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* Host render of kernel-open/nvidia/procfs_params.h; tests/offline/test_procfs_params.py compares the output
 * against the goldens next to this file. */
#define NV_RS_PROCFS_PARAMS_FIXTURE
#include "../../kernel-open/nvidia/procfs_params.h"

#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv)
{
    /* nvdriver's module defaults: NVreg_DeviceFile{UID=0,GID=0,Mode=0666}, NVreg_EnableMSI=1, unpriv_profiling=1, nvlink=1, enable_resizable_bar=1. */
    struct nv_rs_proc_params_live live = {
        .device_file_uid = 0,
        .device_file_gid = 0,
        .device_file_mode = 0666,
        .enable_msi = 1,
        .unpriv_profiling = true,
        .nvlink = true,
        .enable_resizable_bar = true,
        .profile_major = 580,
    };
    const char *mode = argc > 1 ? argv[1] : "";

    if (strcmp(mode, "default") == 0) {
        nv_rs_proc_params_render(stdout, &live);
    } else if (strcmp(mode, "stock-options") == 0 || strcmp(mode, "stock-options-615") == 0 ||
               strcmp(mode, "stock-options-620") == 0 || strcmp(mode, "stock-options-621") == 0) {
        /* The nvdriver options set to what stock's defaults mean, under the profile the mode names. */
        live.unpriv_profiling = false;
        live.enable_resizable_bar = false;
        if (strcmp(mode, "stock-options") != 0)
            live.profile_major = (u32)strtoul(mode + strlen("stock-options-"), NULL, 10);
        nv_rs_proc_params_render(stdout, &live);
    } else if (strcmp(mode, "options") == 0) {
        live.enable_msi = 0;
        live.unpriv_profiling = false;
        live.nvlink = false;
        live.enable_resizable_bar = false;
        live.enable_pcie_relaxed_ordering = 1;
        live.grdma_pci_topo_check_override = 1;
        live.registry_dwords = "RMForceP2PType=2;RmLogonRC=0";
        live.registry_dwords_per_device = "pci=0000:01:00.0;EnableMSI=0";
        nv_rs_proc_params_render(stdout, &live);
    } else if (strcmp(mode, "device-file-options") == 0) {
        live.device_file_uid = 1000;
        live.device_file_gid = 44;
        live.device_file_mode = 07660;
        nv_rs_proc_params_render(stdout, &live);
    } else if (strcmp(mode, "device-file-zero") == 0) {
        live.device_file_uid = 0;
        live.device_file_gid = 0;
        live.device_file_mode = 0;
        nv_rs_proc_params_render(stdout, &live);
    } else if (strcmp(mode, "devnode-mode") == 0 && argc == 5) {
        u32 cfg = (u32)strtoul(argv[2], NULL, 0);
        u32 uid = (u32)strtoul(argv[3], NULL, 0);
        u32 gid = (u32)strtoul(argv[4], NULL, 0);
        printf("%#o\n", nv_rs_devnode_initial_mode(cfg, uid, gid));
    } else if (strcmp(mode, "warnings-readme") == 0) {
        fputs(nv_rs_proc_warnings_readme, stdout);
    } else if (strcmp(mode, "patches-readme") == 0) {
        fputs(nv_rs_proc_patches_readme, stdout);
    } else {
        fprintf(stderr, "usage: %s default|stock-options[-615|-620|-621]|options|device-file-options|device-file-zero|devnode-mode <mode> <uid> <gid>|warnings-readme|patches-readme\n", argv[0]);
        return 2;
    }
    return 0;
}
