/* SPDX-License-Identifier: MIT */
/*
 * Shared host-C SRCU enter/exit mock and balance tracker for DRM FB/plane tests.
 * Include after defining struct nv_rs_drm_device and struct nv_rs_kms_device.
 */
#ifndef _NV_RS_DRM_KMS_SRCU_TEST_H_
#define _NV_RS_DRM_KMS_SRCU_TEST_H_

static int kms_enter_calls = 0;
static int kms_exit_calls = 0;
static int kms_depth = 0;

static inline void reset_kms_counters(void)
{
	assert(kms_depth == 0);
	kms_enter_calls = 0;
	kms_exit_calls = 0;
}

static inline struct nv_rs_kms_device *nv_rs_kms_enter(
	struct nv_rs_drm_device *nv_dev, int *idx)
{
	assert(kms_depth == 0);
	kms_depth++;
	kms_enter_calls++;
	*idx = kms_enter_calls;
	return nv_dev->kms_dev;
}

static inline void nv_rs_kms_exit(int idx)
{
	assert(kms_depth == 1 && idx == kms_enter_calls);
	kms_depth--;
	kms_exit_calls++;
}

#endif /* _NV_RS_DRM_KMS_SRCU_TEST_H_ */
