// SPDX-License-Identifier: LicenseRef-MITNC-1.1
#include <linux/jiffies.h>
#include <linux/time64.h>
#include <linux/ktime.h>
#include "nv_rs_nongpl.h"
#include "clock_adapter.h"
u64 nv_rs_clock_monotonic_ns(void)
{
    /* stock divergence SD-5220: coarse CLOCK_MONOTONIC via EXPORT_SYMBOL ktime_get_coarse_ts64(). */
    return nv_rs_ktime_coarse_ns();
}
u64 nv_rs_clock_tick_resolution_ns(void)
{
    return (u64)jiffies_to_usecs(1) * NSEC_PER_USEC;
}
void nv_rs_clock_system_time(u32 *seconds, u32 *microseconds)
{
    struct timespec64 now;
    ktime_get_real_ts64(&now);
    if (seconds)
        *seconds = (u32)now.tv_sec;
    if (microseconds)
        *microseconds = now.tv_nsec / NSEC_PER_USEC;
}
