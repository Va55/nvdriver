// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* Guest-only GP100 profile of the EDU test, see gp100_profile.c. */
#ifndef NV_RS_VM_GP100_PROFILE_H
#define NV_RS_VM_GP100_PROFILE_H
#include <linux/pci.h>
/* Module parameter gp100: this load runs the GP100 profile and nothing else. */
extern bool vm_gp100;
void vm_gp100_profile(struct pci_dev *pdev);
/* edu_adapter_test.c: opens and closes a device node, returns 0 or the open's error. */
int open_fixture_node(const char *name);
/* edu_adapter_test.c: the runtime PM references on the device. */
struct nv_rs_pci;
int vm_pci_power_usage(struct nv_rs_pci *pci);
#endif
