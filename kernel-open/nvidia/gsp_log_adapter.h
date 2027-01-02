/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_GSP_LOG_ADAPTER_H
#define NV_RS_GSP_LOG_ADAPTER_H

#include <linux/types.h>

struct pci_dev;

/* debugfs nvidia_rs/<bdf>/gsp_logs: GSP-RM's LibOS log rings, decoded by tools/gsp_log_decode.py.
 * Unregister must not run under nv_rs_rmapi_node_lock: removal waits for readers, which take it. */
void nv_rs_gsp_log_register(struct pci_dev *pdev, u32 gpu_id);
void nv_rs_gsp_log_unregister(struct pci_dev *pdev);

#endif
