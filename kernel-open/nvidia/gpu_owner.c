// SPDX-License-Identifier: MIT
/* OS allocation/workqueue adapters for Rust's final-reference cleanup protocol. */
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/slab.h>
#include <linux/workqueue.h>
#include <linux/atomic.h>
#include <linux/completion.h>
#include <linux/kthread.h>
#include <linux/sched/task.h>
#include <linux/wait.h>
#include <linux/delay.h>
#include <linux/jiffies.h>
#include <linux/mutex.h>
#include <linux/interrupt.h>
#include <linux/preempt.h>
#include <linux/spinlock.h>
#include <linux/pci.h>
#include <linux/fs.h>
#include <linux/miscdevice.h>
#include <linux/version.h>
#include <linux/firmware.h>
#include <linux/jiffies.h>
#include <linux/sched/debug.h>
#include <linux/sched/task.h>
#include "pci_adapter.h"
#include "gpu_owner.h"
#define NV_RS_CLOCK_QUEUE_CAP 64

struct nv_rs_clock_req {
    u32 args[5];
    struct completion *done;
    u32 *status_out;
};

struct nv_rs_gpu_owner {
    struct nv_rs_pci *pci;
    void *gpu;
    struct delayed_work retry;
    struct mutex operation;
    atomic_t operation_waiters;
    struct nv_rs_gpu_key key;
    struct miscdevice open_device;
    bool open_registered;
    bool registered,owns_pci;
    struct mutex runtime_lock;
    struct mutex diagnostic_open_lock;
    struct completion runtime_ready;
    struct completion runtime_stop;
    struct completion runtime_stopped;
    struct completion runtime_gr_reset_done;
    struct completion runtime_hshub_done;
    struct mutex runtime_clock_lock;
    wait_queue_head_t runtime_clock_space_wq;
    bool runtime_clock_available;
    bool runtime_clock_blocked;
    bool runtime_clock_in_flight;
    unsigned long runtime_clock_tick;
    struct nv_rs_clock_req runtime_clock_cur;
    struct nv_rs_clock_req runtime_clock_queue[NV_RS_CLOCK_QUEUE_CAP];
    u32 runtime_clock_head;
    u32 runtime_clock_tail;
    u32 runtime_clock_queued;
    wait_queue_head_t runtime_wq;
    atomic_t runtime_starting;
    struct task_struct *runtime_task;
    bool gp107;
    bool runtime_started;
    bool runtime_parked;
    bool runtime_stop_req;
    bool runtime_stopping;
    bool runtime_draining;
    bool runtime_lost;
    bool runtime_abandon;
    bool reboot_retained;
    bool aer_recovering;
    bool runtime_gr_reset_req;
    int runtime_gr_reset_rc;
    bool runtime_hshub_req;
    u32 runtime_hshub_cfg[4];
    int runtime_hshub_rc;
    bool runtime_fast_tick;
    int runtime_error;
};
static DEFINE_SPINLOCK(registry_lock);
static DEFINE_MUTEX(rm_api);

static bool hardware_inventory;
module_param(hardware_inventory, bool, 0400);
MODULE_PARM_DESC(hardware_inventory, "Log a read-only register inventory at first open");
bool nv_rs_hardware_inventory(void) { return hardware_inventory; }
static unsigned int bringup;
module_param(bringup, uint, 0400);
MODULE_PARM_DESC(bringup, "Faithful first-open stage bring-up bound (stage::pre_init -> stage::init -> stage::load): 0 software-only gate (no register writes), 1 MC engine enable, 2 adds timer init, 3 pre-stage engine reset first, 4 adds BAR2 setup, 5 adds NVDEC HS Falcon run + reset, 6 adds PFIFO host load + unload, 7 adds Graphics InitLocked/StateLoad/StateUnload with BAR2 bound, 8 adds OBJACR Load/Unload on SEC2/PMU, 9 adds LS PMU/SEC2/FECS/GPCCS + golden GR context + reverse-order unload");
u32 nv_rs_bringup_level(void) { return bringup; }
static bool bringup_bar1;
module_param(bringup_bar1, bool, 0400);
MODULE_PARM_DESC(bringup_bar1, "With bringup >= 4: during first-open stage::load while BAR2 is bound, run BAR1 KernelBus PostLoad setup, proof mapping, and unbind (notes 4231xxxx). Off: levels 1 to 9 make no BAR1 access");
bool nv_rs_bringup_bar1(void) { return bringup_bar1; }
#ifdef NV_RS_PCI_TEST_EDU
static bool runtime_engines = false;
#else
static bool runtime_engines = true;
#endif
module_param(runtime_engines, bool, 0400);
MODULE_PARM_DESC(runtime_engines, "Run faithful first-open stages through Level 9 + BAR1 and keep engines live across RM API / UVM sessions (default: 1); tears down on remove");
bool nv_rs_runtime_engines(void) { return runtime_engines; }

static bool gp107_pmu_runtime_clock_control = true;
module_param(gp107_pmu_runtime_clock_control, bool, 0400);
MODULE_PARM_DESC(gp107_pmu_runtime_clock_control, "Enable signed-PMU runtime clock control (CUDA boost) on Pascal GP102/GP104/GP106/GP107; 0 keeps boot clocks and starts the runtime without clock control");
bool nv_rs_gp107_pmu_runtime_clock_control(void) { return gp107_pmu_runtime_clock_control; }
static bool gp102_runtime_clock_p40;
module_param(gp102_runtime_clock_p40, bool, 0400);
MODULE_PARM_DESC(gp102_runtime_clock_p40,
                 "Allow the GP102 runtime clock path (signed-PMU boost / MCLK) on the Tesla P40 "
                 "(10de:1b38). Off by default: the traced clock tables come from a GTX 1080 Ti, so "
                 "enable this only in a maintenance window");
bool nv_rs_gp102_runtime_clock_p40(void) { return gp102_runtime_clock_p40; }
static unsigned int gp102_events = 3;
module_param(gp102_events, uint, 0444);
MODULE_PARM_DESC(gp102_events, "Global GP102 runtime interrupts on each card's MSI vector: bit 0 non-stall RM events, bit 1 PGRAPH stall service (default: 3; 0 = disabled; applies to all GP102 cards)");
unsigned int nv_rs_gp102_events(void) { return gp102_events; }
static bool live_pci_irq = true;
module_param(live_pci_irq, bool, 0444);
MODULE_PARM_DESC(live_pci_irq, "Storm-guarded PCI IRQ arming in LiveEngine (default on; pass 0 to disable)");
bool nv_rs_live_pci_irq(void) { return live_pci_irq; }
static unsigned int v100_hbm_ndiv = 0;
static atomic_t v100_hbm_ndiv_gen = ATOMIC_INIT(0);
static int v100_hbm_ndiv_set(const char *val, const struct kernel_param *kp)
{
    int ret = param_set_uint(val, kp);
    if (ret == 0) {
        smp_wmb();
        atomic_inc(&v100_hbm_ndiv_gen);
    }
    return ret;
}
static const struct kernel_param_ops v100_hbm_ndiv_ops = {
    .set = v100_hbm_ndiv_set,
    .get = param_get_uint,
};
module_param_cb(v100_hbm_ndiv, &v100_hbm_ndiv_ops, &v100_hbm_ndiv, 0644);
MODULE_PARM_DESC(v100_hbm_ndiv, "Live GV100/V100 HBM2 PLL NDIV target (runtime-writable via sysfs; default 0=stock 877.5MHz safe across all silicon bins; opt-in 82=1107MHz V100S +26%, 80=1080MHz +23%, 78=1053MHz +20%, 67=905MHz)");
u32 nv_rs_v100_hbm_ndiv(void) { return READ_ONCE(v100_hbm_ndiv); }
u32 nv_rs_v100_hbm_ndiv_gen(void)
{
    u32 gen = (u32)atomic_read(&v100_hbm_ndiv_gen);
    smp_rmb();
    return gen;
}
static unsigned int gp10x_mclk_p0 = 0;
static atomic_t gp10x_mclk_p0_gen = ATOMIC_INIT(0);
static int gp10x_mclk_p0_set(const char *val, const struct kernel_param *kp)
{
    int ret = param_set_uint(val, kp);
    if (ret == 0) {
        smp_wmb();
        atomic_inc(&gp10x_mclk_p0_gen);
    }
    return ret;
}
static const struct kernel_param_ops gp10x_mclk_p0_ops = {
    .set = gp10x_mclk_p0_set,
    .get = param_get_uint,
};
module_param_cb(gp10x_mclk_p0, &gp10x_mclk_p0_ops, &gp10x_mclk_p0, 0644);
MODULE_PARM_DESC(gp10x_mclk_p0, "GP102 GDDR5X P8(405MHz)<->P0(5508MHz) MCLK switch (0=off/restore, 1=state dump (arms and restores the 0x132128 clock counter) + no-op/FB_STOP SEQ probe, 2=FBIO init+SEQ1 at 405MHz, 3=enable P0 5508MHz during CUDA boost; overridable per-BDF via gp10x_mclk_p0_map)");
/* W60a: read-only scan of framebuffer memory for a vendor command element, so a stock run's element can be
 * read back after a driver swap (FB survives an unload). Value = how many MiB to scan at the element stride;
 * 0 disables it. Read-only by construction: it only issues reads. */
static unsigned int scan_element;
module_param(scan_element, uint, 0600);
MODULE_PARM_DESC(scan_element, "Read-only scan of the first N MiB of framebuffer for a PMU command element (0=off)");
u32 nv_rs_scan_element(void) { return READ_ONCE(scan_element); }
/* W79: use the plain build_seq_rpc+execute_on path for the P40 memory-clock script instead of the
 * run-script element shape. Upstream PR #1580 (P102-100) and #476 (1080 Ti) both submit SEQ that way. */
static bool p40_plain_rpc;
module_param(p40_plain_rpc, bool, 0644);
MODULE_PARM_DESC(p40_plain_rpc, "Submit the P40 MCLK script with the plain SEQ RPC instead of the run-script element");
bool nv_rs_p40_plain_rpc(void) { return READ_ONCE(p40_plain_rpc); }

/* W96: shim test — write non-zero w0 into the firmware's DMEM command table (0x206c, 16 x 20-byte
 * entries) before the SEQ submit, to test whether w0 = "registered" is the halting gate (A160). */
static bool mclk_dmem_shim;
module_param(mclk_dmem_shim, bool, 0644);
MODULE_PARM_DESC(mclk_dmem_shim, "Write w0=1 into all 16 DMEM command-table entries before the P40 SEQ submit");
bool nv_rs_mclk_dmem_shim(void) { return READ_ONCE(mclk_dmem_shim); }

/* W105: build the heap-block header the PMU function file-0x5ee5 validates before byte-1 dispatch:
 * D[P+8] == P + 0xc with P = the element's u32 at bytes 4-7 (we submit 0x720, so D[0x728] = 0x72c;
 * also seed the stock-shape P = 0x34 node for completeness). Plain DATA-window writes with
 * read-back - W96 failed with WRITE_AUTOINCR (bit 24), this variant mirrors the proven read path. */
static bool mclk_heap_node;
module_param(mclk_heap_node, bool, 0644);
MODULE_PARM_DESC(mclk_heap_node, "Write D[0x728]=0x72c and D[0x3c]=0x40 (heap headers) before the P40 SEQ submit");
bool nv_rs_mclk_heap_node(void) { return READ_ONCE(mclk_heap_node); }

/* W106: submit with a chosen heap-handle P (element bytes 4-7). W104+W105 dumps show the
 * check D[P+8] == P+0xc is already satisfied by firmware-built nodes at P = 0x2e9c / 0x2eb0
 * beside the DMEM byte-1 handler table; live writes do not land while the falcon runs (W105
 * read-backs 0/0), so we match the node instead of building one. 0 = keep 0x720. */
static uint mclk_heap_handle;
module_param(mclk_heap_handle, uint, 0644);
MODULE_PARM_DESC(mclk_heap_handle, "Heap handle (u32) stored in run-script header bytes 4-7; 0 = default 0x720");
u32 nv_rs_mclk_heap_handle(void) { return READ_ONCE(mclk_heap_handle); }

/* W107: while the PMU falcon is still in reset (before CPUCTL release in pmu_ls_start),
 * write the stock-shape heap node D[0x3c] = 0x40 through the DMEM window; the file-0x5ee5
 * validator then accepts P = 0x34 (mclk_heap_handle=0x34). */
static bool mclk_heap_seed;
module_param(mclk_heap_seed, bool, 0644);
MODULE_PARM_DESC(mclk_heap_seed, "Write the D[0x3c]=0x40 heap node into PMU DMEM before releasing the falcon");
bool nv_rs_mclk_heap_seed(void) { return READ_ONCE(mclk_heap_seed); }

/* W109: plain path with the FULL stock shape (p40_plain_rpc=1 AND this) - submit the
 * byte0=0x01 request through command_header/execute_on (fire-and-forget publish, surface
 * reply polling), instead of the W79 LEGACY downgrade. */
static bool p40_stock_plain;
module_param(p40_stock_plain, bool, 0644);
MODULE_PARM_DESC(p40_stock_plain, "Plain execute_on submit with the captured stock request shape (W109)");
bool nv_rs_p40_stock_plain(void) { return READ_ONCE(p40_stock_plain); }

/* W112: the probe writes 1 to release the P0 hold; the driver also times out (70 s backstop). */
static bool mclk_release;
module_param(mclk_release, bool, 0644);
MODULE_PARM_DESC(mclk_release, "Release the W112 P0 hold (written by the probe; auto-expires)");
bool nv_rs_mclk_release(void) { return READ_ONCE(mclk_release); }

static bool mclk_w112;
module_param(mclk_w112, bool, 0644);
MODULE_PARM_DESC(mclk_w112, "W112 flow: INIT, UP, hold P0 for in-window measurement, DOWN, verify");
bool nv_rs_mclk_w112(void) { return READ_ONCE(mclk_w112); }

static bool mclk_dance;
module_param(mclk_dance, bool, 0644);
MODULE_PARM_DESC(mclk_dance, "Replay the captured stock companion commands around the SEQ trio (W115)");
bool nv_rs_mclk_dance(void) { return READ_ONCE(mclk_dance); }

/* W145 keep-P0: after the UP dance return without the hold/DOWN; the P40-correct DOWN runs on
 * the next tick after mclk_down=1 is written (or at stop). */
static bool mclk_keep;
module_param(mclk_keep, bool, 0644);
MODULE_PARM_DESC(mclk_keep, "W145 keep-P0: return after the UP dance without the hold/DOWN");
bool nv_rs_mclk_keep(void) { return READ_ONCE(mclk_keep); }

static bool mclk_down;
module_param(mclk_down, bool, 0644);
MODULE_PARM_DESC(mclk_down, "W145 keep-P0: run the P40 DOWN on the next tick and clear");
bool nv_rs_mclk_down(void) { return READ_ONCE(mclk_down); }
void nv_rs_mclk_down_clear(void) { WRITE_ONCE(mclk_down, false); }

static bool p40_surface_dump;
module_param(p40_surface_dump, bool, 0644);
MODULE_PARM_DESC(p40_surface_dump, "Dump PMU surface table ranges and exit (W120)");
bool nv_rs_p40_surface_dump(void) { return READ_ONCE(p40_surface_dump); }


u32 nv_rs_gp10x_mclk_p0(void) { return READ_ONCE(gp10x_mclk_p0); }
u32 nv_rs_gp10x_mclk_p0_gen(void)
{
    u32 gen = (u32)atomic_read(&gp10x_mclk_p0_gen);
    smp_rmb();
    return gen;
}
static char gp10x_mclk_p0_map[256] = "";
static int gp10x_mclk_p0_map_set(const char *val, const struct kernel_param *kp)
{
    int ret = param_set_copystring(val, kp);
    if (ret == 0) {
        smp_wmb();
        atomic_inc(&gp10x_mclk_p0_gen);
    }
    return ret;
}
static const struct kernel_param_ops gp10x_mclk_p0_map_ops = {
    .set = gp10x_mclk_p0_map_set,
    .get = param_get_string,
};
static struct kparam_string gp10x_mclk_p0_map_kps = {
    .maxlen = sizeof(gp10x_mclk_p0_map),
    .string = gp10x_mclk_p0_map,
};
module_param_cb(gp10x_mclk_p0_map, &gp10x_mclk_p0_map_ops, &gp10x_mclk_p0_map_kps, 0644);
MODULE_PARM_DESC(gp10x_mclk_p0_map, "Optional per-PCI-BDF GP102 MCLK switch overrides, e.g. '0000:01:00.0=3,02:00.0=0' (absent entry uses gp10x_mclk_p0)");
size_t nv_rs_gp10x_mclk_p0_map_copy(u8 *out, size_t cap)
{
    size_t n, i;
    if (!out || cap == 0)
        return 0;
    kernel_param_lock(THIS_MODULE);
    n = strnlen(gp10x_mclk_p0_map, sizeof(gp10x_mclk_p0_map));
    if (n > cap)
        n = cap;
    for (i = 0; i < n; i++)
        out[i] = (u8)gp10x_mclk_p0_map[i];
    kernel_param_unlock(THIS_MODULE);
    return n;
}
static unsigned int gp10x_fan_pmu = 0;
module_param(gp10x_fan_pmu, uint, 0644);
MODULE_PARM_DESC(gp10x_fan_pmu, "GP102 PMU fan curve control via unit 0x12 (0=off, 1=upload and load, 2=dry-run: build and log payloads in hex without sending to unit 0x12; overridable per-BDF via gp10x_fan_pmu_map)");
u32 nv_rs_gp10x_fan_pmu(void) { return READ_ONCE(gp10x_fan_pmu); }
static char gp10x_fan_pmu_map[256] = "";
module_param_string(gp10x_fan_pmu_map, gp10x_fan_pmu_map, sizeof(gp10x_fan_pmu_map), 0644);
MODULE_PARM_DESC(gp10x_fan_pmu_map, "Optional per-PCI-BDF GP102 PMU fan curve overrides, e.g. '0000:01:00.0=1,02:00.0=2' (absent entry uses gp10x_fan_pmu)");
size_t nv_rs_gp10x_fan_pmu_map_copy(u8 *out, size_t cap)
{
    size_t n, i;
    if (!out || cap == 0)
        return 0;
    kernel_param_lock(THIS_MODULE);
    n = strnlen(gp10x_fan_pmu_map, sizeof(gp10x_fan_pmu_map));
    if (n > cap)
        n = cap;
    for (i = 0; i < n; i++)
        out[i] = (u8)gp10x_fan_pmu_map[i];
    kernel_param_unlock(THIS_MODULE);
    return n;
}
static unsigned int gp10x_thermal_trip_c = 0;
module_param(gp10x_thermal_trip_c, uint, 0644);
MODULE_PARM_DESC(gp10x_thermal_trip_c, "Global override for GP102 thermal safety-net soft MCLK P0->P8 trip threshold in C (0=default 90C; e.g. 60 for idle testing; applies to all GP102 cards)");
u32 nv_rs_gp10x_thermal_trip_c(void) { return READ_ONCE(gp10x_thermal_trip_c); }
static unsigned int gp10x_boost3 = 0;
module_param(gp10x_boost3, uint, 0444);
MODULE_PARM_DESC(gp10x_boost3, "GP102 (10de:1b06) GPU Boost 3.0 PMU VFE + INA3221 power/thermal-bounded core boost (0=off/rated 1582MHz, 1=enabled; overridable per-BDF via gp10x_boost3_map)");
u32 nv_rs_gp10x_boost3(void) { return READ_ONCE(gp10x_boost3); }
static unsigned int gp10x_p40_static_sm_mhz = 0;
module_param(gp10x_p40_static_sm_mhz, uint, 0444);
MODULE_PARM_DESC(gp10x_p40_static_sm_mhz, "Tesla P40 (10de:1b38) opt-in static SM boost in MHz (0=off/rated BaseOnly 1303MHz; 1531=select the VBIOS turbo_boost_clock row, GPC2 3062MHz; other nonzero values refuse the runtime clock)");
u32 nv_rs_gp10x_p40_static_sm_mhz(void) { return READ_ONCE(gp10x_p40_static_sm_mhz); }
static char gp10x_boost3_map[256] = "";
module_param_string(gp10x_boost3_map, gp10x_boost3_map, sizeof(gp10x_boost3_map), 0444);
MODULE_PARM_DESC(gp10x_boost3_map, "Optional per-PCI-BDF GP102 Boost 3.0 overrides, e.g. '0000:01:00.0=1,02:00.0=0' (absent entry uses gp10x_boost3)");
size_t nv_rs_gp10x_boost3_map_copy(u8 *out, size_t cap)
{
    size_t n, i;
    if (!out || cap == 0)
        return 0;
    kernel_param_lock(THIS_MODULE);
    n = strnlen(gp10x_boost3_map, sizeof(gp10x_boost3_map));
    if (n > cap)
        n = cap;
    for (i = 0; i < n; i++)
        out[i] = (u8)gp10x_boost3_map[i];
    kernel_param_unlock(THIS_MODULE);
    return n;
}
static unsigned int gp10x_boost3_inject_fault = 0;
module_param(gp10x_boost3_inject_fault, uint, 0644);
MODULE_PARM_DESC(gp10x_boost3_inject_fault, "Test-only GP102 Boost 3.0 fault injection (0=off, 1=one-shot PMGR 0xffff, 2=persistent PMGR 0xffff, 3=implausible power, 4=one-shot transition 0x56, 5=one-shot PMGR 0xffff + step-down 0x56; use gp10x_boost3_inject_fault_map to target one BDF)");
u32 nv_rs_gp10x_boost3_inject_fault(void) { return READ_ONCE(gp10x_boost3_inject_fault); }
bool nv_rs_gp10x_boost3_consume_inject_fault(u32 expected)
{
    return cmpxchg(&gp10x_boost3_inject_fault, expected, 0u) == expected;
}
static char gp10x_boost3_inject_fault_map[256] = "";
static atomic_t gp10x_boost3_inject_fault_map_gen = ATOMIC_INIT(0);
static int gp10x_boost3_inject_fault_map_set(const char *val, const struct kernel_param *kp)
{
    int ret = param_set_copystring(val, kp);
    if (ret == 0) {
        smp_wmb();
        atomic_inc(&gp10x_boost3_inject_fault_map_gen);
    }
    return ret;
}
static const struct kernel_param_ops gp10x_boost3_inject_fault_map_ops = {
    .set = gp10x_boost3_inject_fault_map_set,
    .get = param_get_string,
};
static struct kparam_string gp10x_boost3_inject_fault_map_kps = {
    .maxlen = sizeof(gp10x_boost3_inject_fault_map),
    .string = gp10x_boost3_inject_fault_map,
};
module_param_cb(gp10x_boost3_inject_fault_map, &gp10x_boost3_inject_fault_map_ops,
                &gp10x_boost3_inject_fault_map_kps, 0644);
MODULE_PARM_DESC(gp10x_boost3_inject_fault_map, "Optional per-PCI-BDF GP102 Boost 3.0 fault injection overrides, e.g. '0000:01:00.0=5,02:00.0=0' (one-shot modes fire once per write per matched BDF)");
size_t nv_rs_gp10x_boost3_inject_fault_map_copy(u8 *out, size_t cap, u32 *gen_out)
{
    size_t n, i;
    u32 gen;
    if (!out || cap == 0) {
        if (gen_out)
            *gen_out = 0;
        return 0;
    }
    kernel_param_lock(THIS_MODULE);
    gen = (u32)atomic_read(&gp10x_boost3_inject_fault_map_gen);
    smp_rmb();
    n = strnlen(gp10x_boost3_inject_fault_map, sizeof(gp10x_boost3_inject_fault_map));
    if (n > cap)
        n = cap;
    for (i = 0; i < n; i++)
        out[i] = (u8)gp10x_boost3_inject_fault_map[i];
    kernel_param_unlock(THIS_MODULE);
    if (gen_out)
        *gen_out = gen;
    return n;
}
static char v100_hbm_ndiv_map[256] = "";
static atomic_t v100_hbm_ndiv_map_gen = ATOMIC_INIT(0);
static int v100_hbm_ndiv_map_set(const char *val, const struct kernel_param *kp)
{
    int ret = param_set_copystring(val, kp);
    if (ret == 0) {
        smp_wmb();
        atomic_inc(&v100_hbm_ndiv_map_gen);
    }
    return ret;
}
static const struct kernel_param_ops v100_hbm_ndiv_map_ops = {
    .set = v100_hbm_ndiv_map_set,
    .get = param_get_string,
};
static struct kparam_string v100_hbm_ndiv_map_kps = {
    .maxlen = sizeof(v100_hbm_ndiv_map),
    .string = v100_hbm_ndiv_map,
};
module_param_cb(v100_hbm_ndiv_map, &v100_hbm_ndiv_map_ops, &v100_hbm_ndiv_map_kps, 0644);
MODULE_PARM_DESC(v100_hbm_ndiv_map, "Optional per-PCI-BDF GV100 HBM2 NDIV overrides, e.g. '0000:81:00.0=67,82:00.0=82' (runtime-writable via sysfs)");
u32 nv_rs_v100_hbm_ndiv_map_gen(void)
{
    u32 gen = (u32)atomic_read(&v100_hbm_ndiv_map_gen);
    smp_rmb();
    return gen;
}
size_t nv_rs_v100_hbm_ndiv_map_copy(u8 *out, size_t cap)
{
    size_t n;
    if (!out || !cap)
        return 0;
    kernel_param_lock(THIS_MODULE);
    n = strnlen(v100_hbm_ndiv_map, sizeof(v100_hbm_ndiv_map));
    if (n > cap)
        n = cap;
    memcpy(out, v100_hbm_ndiv_map, n);
    kernel_param_unlock(THIS_MODULE);
    return n;
}
void nv_rs_hbm_clock_log(u32 from_khz, u32 to_khz, u32 from_ndiv, u32 to_ndiv, u32 lock_us)
{
    pr_info("nvidia_rs: GV100 HBM2 clock unlocked: %u.%u MHz -> %u.%u MHz (NDIV %u -> %u, locked in %u us)\n",
            from_khz / 1000, (from_khz % 1000) / 100,
            to_khz / 1000, (to_khz % 1000) / 100,
            from_ndiv, to_ndiv, lock_us);
}
static unsigned int p100_hbm_ndiv = 0;
module_param(p100_hbm_ndiv, uint, 0644);
MODULE_PARM_DESC(p100_hbm_ndiv, "Opt-in GP100 (Tesla P100 / CMP 100-100) HBM2 PLL NDIV target (default 0=stock 715.5MHz; range 45..66 at 13.5MHz/step; restored on teardown, #1 #170)");
u32 nv_rs_p100_hbm_ndiv(void) { return READ_ONCE(p100_hbm_ndiv); }
static char p100_hbm_ndiv_map[256] = "";
module_param_string(p100_hbm_ndiv_map, p100_hbm_ndiv_map, sizeof(p100_hbm_ndiv_map), 0644);
MODULE_PARM_DESC(p100_hbm_ndiv_map, "Optional per-PCI-BDF GP100 HBM2 NDIV overrides, e.g. '0000:01:00.0=58,02:00.0=0' (runtime-writable via sysfs, #1 #170)");
size_t nv_rs_p100_hbm_ndiv_map_copy(u8 *out, size_t cap)
{
    size_t n;
    size_t i;
    if (!out || !cap)
        return 0;
    kernel_param_lock(THIS_MODULE);
    n = strnlen(p100_hbm_ndiv_map, sizeof(p100_hbm_ndiv_map));
    if (n > cap)
        n = cap;
    for (i = 0; i < n; i++) {
        WRITE_ONCE(out[i], (u8)p100_hbm_ndiv_map[i]);
        barrier();
    }
    kernel_param_unlock(THIS_MODULE);
    return n;
}
static unsigned int ga100_hbm_ndiv = 0;
module_param(ga100_hbm_ndiv, uint, 0644);
MODULE_PARM_DESC(ga100_hbm_ndiv, "Opt-in GA100 (A100 / CMP 170HX) HBM2e PLL NDIV target (default 0=leave the device clock unchanged; requires unlocked PLM WRITE_L0; range 30..80 at 27MHz/step; restored on teardown, #170)");
u32 nv_rs_ga100_hbm_ndiv(void) { return READ_ONCE(ga100_hbm_ndiv); }
static char ga100_hbm_ndiv_map[256] = "";
module_param_string(ga100_hbm_ndiv_map, ga100_hbm_ndiv_map, sizeof(ga100_hbm_ndiv_map), 0644);
MODULE_PARM_DESC(ga100_hbm_ndiv_map, "Optional per-PCI-BDF GA100 HBM2e NDIV overrides, e.g. '0000:01:00.0=70,02:00.0=0' (runtime-writable via sysfs, #170)");
size_t nv_rs_ga100_hbm_ndiv_map_copy(u8 *out, size_t cap)
{
    size_t n;
    size_t i;
    if (!out || !cap)
        return 0;
    kernel_param_lock(THIS_MODULE);
    n = strnlen(ga100_hbm_ndiv_map, sizeof(ga100_hbm_ndiv_map));
    if (n > cap)
        n = cap;
    for (i = 0; i < n; i++) {
        WRITE_ONCE(out[i], (u8)ga100_hbm_ndiv_map[i]);
        barrier();
    }
    kernel_param_unlock(THIS_MODULE);
    return n;
}
void nv_rs_hbm_clock_arch_log(u32 arch_id, u32 from_khz, u32 to_khz, u32 from_ndiv, u32 to_ndiv, u32 lock_us)
{
    const char *name = (arch_id == 1) ? "GP100 HBM2" : (arch_id == 3) ? "GA100 HBM2e" : "GV100 HBM2";
    pr_info("nvidia_rs: %s clock tuned: %u.%u MHz -> %u.%u MHz (NDIV %u -> %u, locked in %u us)\n",
            name,
            from_khz / 1000, (from_khz % 1000) / 100,
            to_khz / 1000, (to_khz % 1000) / 100,
            from_ndiv, to_ndiv, lock_us);
}
void nv_rs_hbm_clock_backoff_log(u32 from_khz, u32 to_khz, u32 from_ndiv, u32 to_ndiv,
                                 u32 lock_us, u32 reason_mask)
{
    char reasons[96];
    int pos = 0;

    reasons[0] = '\0';
    if (reason_mask & (1u << 1))
        pos += scnprintf(reasons + pos, sizeof(reasons) - pos, "%sFBPA DRAM ECC DBE",
                         pos ? ", " : "");
    if (reason_mask & (1u << 0))
        pos += scnprintf(reasons + pos, sizeof(reasons) - pos, "%sFBPA DRAM ECC SBE",
                         pos ? ", " : "");
    if (reason_mask & (1u << 2))
        pos += scnprintf(reasons + pos, sizeof(reasons) - pos, "%sCE scrub timeout",
                         pos ? ", " : "");
    if (reason_mask & (1u << 3))
        pos += scnprintf(reasons + pos, sizeof(reasons) - pos, "%sECC poison Xid",
                         pos ? ", " : "");
    if (pos == 0)
        scnprintf(reasons, sizeof(reasons), "unknown (0x%x)", reason_mask);

    pr_warn("nvidia_rs: GV100 HBM2 adaptive backoff: %u.%u MHz -> %u.%u MHz (NDIV %u -> %u, locked in %u us, reason: %s)\n",
            from_khz / 1000, (from_khz % 1000) / 100,
            to_khz / 1000, (to_khz % 1000) / 100,
            from_ndiv, to_ndiv, lock_us, reasons);
}
/*
 * Every GV100 HBM2 session outcome other than a verified unlock, which the two functions above
 * report. outcome is HbmOutcome and fault_kind is HbmSurveyFaultKind from hbm_clock.rs; the
 * fault triple is only meaningful for a failed survey. current_khz is 0 when the live clock is
 * unknown.
 */
void nv_rs_hbm_clock_outcome_log(u32 outcome, u32 requested_ndiv, u32 current_khz,
                                 u32 fault_kind, u32 fault_fbpa, u32 fault_value)
{
    char fault[80];
    u32 mhz = current_khz / 1000, mhz_tenth = (current_khz % 1000) / 100;

    switch (fault_kind) {
    case 1:
        scnprintf(fault, sizeof(fault), "PMC_BOOT_0 read 0x%08x, not GV100", fault_value);
        break;
    case 2:
        scnprintf(fault, sizeof(fault), "FBPA %u PLL config unreadable (0x%08x)",
                  fault_fbpa, fault_value);
        break;
    case 3:
        scnprintf(fault, sizeof(fault), "FBPA %u PLL coefficient unreadable (0x%08x)",
                  fault_fbpa, fault_value);
        break;
    case 4:
        scnprintf(fault, sizeof(fault), "FBPA %u PLL not locked (config 0x%08x)",
                  fault_fbpa, fault_value);
        break;
    case 5:
        scnprintf(fault, sizeof(fault), "FBPA %u PLL coefficient 0x%08x differs from the first enabled FBPA",
                  fault_fbpa, fault_value);
        break;
    case 6:
        scnprintf(fault, sizeof(fault), "FBPA count 0x2243c unusable (0x%08x)", fault_value);
        break;
    case 7:
        scnprintf(fault, sizeof(fault), "FBIO floorsweep fuse 0x21c14 unusable (0x%08x)",
                  fault_value);
        break;
    default:
        scnprintf(fault, sizeof(fault), "unknown fault %u", fault_kind);
        break;
    }

    switch (outcome) {
    case 0:
        pr_info("nvidia_rs: GV100 HBM2 clock: left at %u.%u MHz (v100_hbm_ndiv=0)\n",
                mhz, mhz_tenth);
        break;
    case 1:
        pr_warn("nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=%u not applied, PLL is not at a stock coefficient; left at %u.%u MHz\n",
                requested_ndiv, mhz, mhz_tenth);
        break;
    case 2:
        pr_info("nvidia_rs: GV100 HBM2 clock: already at %u.%u MHz, v100_hbm_ndiv=%u needs no change\n",
                mhz, mhz_tenth, requested_ndiv);
        break;
    case 4:
        if (requested_ndiv)
            pr_warn("nvidia_rs: GV100 HBM2 clock: survey failed (%s); target coefficient not written, v100_hbm_ndiv=%u ignored until the next bring-up\n",
                    fault, requested_ndiv);
        else
            pr_info("nvidia_rs: GV100 HBM2 clock: survey failed (%s); target coefficient not written, v100_hbm_ndiv writes are ignored until the next bring-up\n",
                    fault);
        break;
    case 5:
        pr_warn("nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=%u did not lock or read back; rolled back to %u.%u MHz, further changes ignored until the next bring-up\n",
                requested_ndiv, mhz, mhz_tenth);
        break;
    case 6:
        pr_err("nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=%u failed and the rollback could not be verified; live HBM2 clock unknown, further changes ignored until the next bring-up\n",
               requested_ndiv);
        break;
    case 7:
        pr_warn("nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=%u ignored, an earlier survey or lock failure disabled HBM2 clock changes until the next bring-up\n",
                requested_ndiv);
        break;
    case 8:
        pr_err("nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=%u did not lock or read back and was rolled back, but the survey after the rollback failed (%s); live HBM2 clock unknown, further changes ignored until the next bring-up\n",
               requested_ndiv, fault);
        break;
    case 9:
        pr_warn("nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=%u not applied (%s); left at %u.%u MHz\n",
                requested_ndiv, fault, mhz, mhz_tenth);
        break;
    default:
        pr_warn("nvidia_rs: GV100 HBM2 clock: unexpected outcome %u (v100_hbm_ndiv=%u)\n",
                outcome, requested_ndiv);
        break;
    }
}
static unsigned int v100_p0_gpc_ndiv = 190;
module_param(v100_p0_gpc_ndiv, uint, 0644);
MODULE_PARM_DESC(v100_p0_gpc_ndiv, "Live GV100/V100 dynamic P0 NAFLL GPC NDIV target (runtime-writable via sysfs; default 190=1425MHz w/ PMU VOLT V/F scaling, auto-caps to 172=1290MHz if VOLT HS scaling unavailable; 204=1530MHz; 0=boot 555MHz)");
u32 nv_rs_v100_p0_gpc_ndiv(void) { return READ_ONCE(v100_p0_gpc_ndiv); }
static char v100_p0_gpc_ndiv_map[256] = "";
module_param_string(v100_p0_gpc_ndiv_map, v100_p0_gpc_ndiv_map, sizeof(v100_p0_gpc_ndiv_map), 0644);
MODULE_PARM_DESC(v100_p0_gpc_ndiv_map, "Optional per-PCI-BDF GV100 P0 GPC NDIV overrides, e.g. '0000:81:00.0=172,82:00.0=190' (runtime-writable via sysfs)");
size_t nv_rs_v100_p0_gpc_ndiv_map_copy(u8 *out, size_t cap)
{
    size_t n;
    if (!out || !cap)
        return 0;
    kernel_param_lock(THIS_MODULE);
    n = strnlen(v100_p0_gpc_ndiv_map, sizeof(v100_p0_gpc_ndiv_map));
    if (n > cap)
        n = cap;
    memcpy(out, v100_p0_gpc_ndiv_map, n);
    kernel_param_unlock(THIS_MODULE);
    return n;
}
static unsigned int v100_p0_volt_uv = 0;
module_param(v100_p0_volt_uv, uint, 0444);
MODULE_PARM_DESC(v100_p0_volt_uv, "Live GV100/V100 PMU VOLT LOGIC rail target voltage in uV (0=auto V/F curve, clamped to [800000, 1050000] uV)");
u32 nv_rs_v100_p0_volt_uv(void) {
    if (v100_p0_volt_uv == 0)
        return 0;
    if (v100_p0_volt_uv < 800000u)
        return 800000u;
    if (v100_p0_volt_uv > 1050000u)
        return 1050000u;
    return v100_p0_volt_uv;
}
/* #136: live board power + `nvidia-smi -pl` on GV100 boards whose PMU PMGR groups are
 * otherwise never populated (seen on SXM2-to-PCIe adapter boards). Builds the nine
 * PERF/PMGR board-object groups from the card's own VBIOS, sends them to the PMU, then
 * reads power through the PWR_DEVICE status copy-out. Opt-in: the field mappings are
 * observed on one card, not yet REA-confirmed. */
static bool v100_pmu_power = false;
module_param(v100_pmu_power, bool, 0444);
MODULE_PARM_DESC(v100_pmu_power, "GV100: build the PMU PERF/PMGR groups from the VBIOS for live board power and power capping (#136; default: 0)");
bool nv_rs_v100_pmu_power(void) { return v100_pmu_power; }
void nv_rs_pmu_power_log(u32 gpu_id, u32 stage, u32 a, u32 b, u32 c)
{
    pr_info("nvidia_rs: GV100 PMU power gpu=0x%08x stage=%u a=0x%x b=0x%x c=0x%x\n",
            gpu_id, stage, a, b, c);
}
static unsigned int force_pcie_gen = 0;
module_param(force_pcie_gen, uint, 0644);
MODULE_PARM_DESC(force_pcie_gen, "Opt-in PCIe link-speed override (0=untouched default, 2=Gen2 5GT/s, 3=Gen3 8GT/s, 4=Gen4 16GT/s for CMP/P10x/legacy hosts, #168)");
u32 nv_rs_force_pcie_gen(void) { return READ_ONCE(force_pcie_gen); }
static char force_pcie_gen_map[256] = "";
module_param_string(force_pcie_gen_map, force_pcie_gen_map, sizeof(force_pcie_gen_map), 0644);
MODULE_PARM_DESC(force_pcie_gen_map, "Optional per-PCI-BDF PCIe link-speed overrides, e.g. '0000:01:00.0=2,02:00.0=3' (0 disables on that BDF, #168)");
size_t nv_rs_force_pcie_gen_map_copy(u8 *out, size_t cap)
{
    size_t n, i;
    if (!out || cap == 0)
        return 0;
    kernel_param_lock(THIS_MODULE);
    n = strnlen(force_pcie_gen_map, sizeof(force_pcie_gen_map));
    if (n > cap)
        n = cap;
    for (i = 0; i < n; i++)
        out[i] = (u8)force_pcie_gen_map[i];
    kernel_param_unlock(THIS_MODULE);
    return n;
}
u32 nv_rs_pci_upstream_max_gen(struct nv_rs_pci *pci)
{
    struct device *device = pci ? nv_rs_pci_device(pci) : NULL;
    struct pci_dev *pdev, *bridge;
    u32 lnkcap = 0;
    if (!device)
        return 0;
    pdev = to_pci_dev(device);
    bridge = pci_upstream_bridge(pdev);
    if (!bridge || !pci_is_pcie(bridge))
        return 0;
    if (pcie_capability_read_dword(bridge, PCI_EXP_LNKCAP, &lnkcap) != 0)
        return 0;
    return lnkcap & PCI_EXP_LNKCAP_SLS;
}
u32 nv_rs_pci_upstream_get_target_gen(struct nv_rs_pci *pci)
{
    struct device *device = pci ? nv_rs_pci_device(pci) : NULL;
    struct pci_dev *pdev, *bridge;
    u16 lnkctl2 = 0;
    if (!device)
        return 0;
    pdev = to_pci_dev(device);
    bridge = pci_upstream_bridge(pdev);
    if (!bridge || !pci_is_pcie(bridge))
        return 0;
    if (pcie_capability_read_word(bridge, PCI_EXP_LNKCTL2, &lnkctl2) != 0)
        return 0;
    return lnkctl2 & PCI_EXP_LNKCTL2_TLS;
}
int nv_rs_pci_upstream_set_target_gen(struct nv_rs_pci *pci, u32 target_gen)
{
    struct device *device = pci ? nv_rs_pci_device(pci) : NULL;
    struct pci_dev *pdev, *bridge;
    u32 lnkcap = 0, max_gen;
    u16 lnkctl2 = 0;
    if (!device || target_gen < 1 || target_gen > 5)
        return -EINVAL;
    pdev = to_pci_dev(device);
    bridge = pci_upstream_bridge(pdev);
    if (!bridge || !pci_is_pcie(bridge))
        return 0;
    if (pcie_capability_read_dword(bridge, PCI_EXP_LNKCAP, &lnkcap) != 0)
        return 0;
    max_gen = lnkcap & PCI_EXP_LNKCAP_SLS;
    if (max_gen == 0 || target_gen > max_gen)
        return -EINVAL;
    if (pcie_capability_read_word(bridge, PCI_EXP_LNKCTL2, &lnkctl2) != 0)
        return 0;
    lnkctl2 = (u16)((lnkctl2 & ~PCI_EXP_LNKCTL2_TLS) | (target_gen & PCI_EXP_LNKCTL2_TLS));
    return pcie_capability_write_word(bridge, PCI_EXP_LNKCTL2, lnkctl2);
}
static bool idle_pstate = false;
module_param(idle_pstate, bool, 0644);
MODULE_PARM_DESC(idle_pstate, "Opt-in built-in headless idle P-state power governor (default 0; 1 steps GPC to low-power idle after idle_pstate_delay_s, #169)");
bool nv_rs_idle_pstate(void) { return READ_ONCE(idle_pstate); }
static unsigned int idle_pstate_delay_s = 5;
module_param(idle_pstate_delay_s, uint, 0644);
MODULE_PARM_DESC(idle_pstate_delay_s, "Consecutive idle seconds before idle_pstate steps down clocks (default 5, #169)");
u32 nv_rs_idle_pstate_delay_s(void) { return READ_ONCE(idle_pstate_delay_s); }
static unsigned int idle_pstate_gpc_khz = 0;
module_param(idle_pstate_gpc_khz, uint, 0644);
MODULE_PARM_DESC(idle_pstate_gpc_khz, "Explicit idle GPC clock floor in kHz for idle_pstate=1 (0=safe 555 MHz arch default, #169)");
u32 nv_rs_idle_pstate_gpc_khz(void) { return READ_ONCE(idle_pstate_gpc_khz); }
static unsigned int vram_limit_mb = 0;
module_param(vram_limit_mb, uint, 0444);
MODULE_PARM_DESC(vram_limit_mb, "Opt-in downward VRAM ceiling in MiB (0=full detected hardware VRAM; clamps unlocked CMP/bad-upper-HBM boards safely, #174)");
u32 nv_rs_vram_limit_mb(void) { return vram_limit_mb; }
static char vram_limit_mb_map[256] = "";
module_param_string(vram_limit_mb_map, vram_limit_mb_map, sizeof(vram_limit_mb_map), 0444);
MODULE_PARM_DESC(vram_limit_mb_map, "Optional per-PCI-BDF downward VRAM ceiling in MiB, e.g. '0000:41:00.0=40960,42:00.0=0' (0=full detected hardware VRAM, #174)");
size_t nv_rs_vram_limit_mb_map_copy(u8 *out, size_t cap)
{
    size_t n, i;
    if (!out || !cap)
        return 0;
    n = strnlen(vram_limit_mb_map, sizeof(vram_limit_mb_map));
    if (n > cap)
        n = cap;
    for (i = 0; i < n; i++)
        out[i] = (u8)vram_limit_mb_map[i];
    return n;
}
static unsigned int gddr5x_timing_profile = 0;
module_param(gddr5x_timing_profile, uint, 0644);
MODULE_PARM_DESC(gddr5x_timing_profile, "Opt-in Pascal GP102/GP104 GDDR5X runtime memory-timing profile (0=stock default, 1=mild t0=20/t1=5, 2=aggressive t0=16/t1=4; restored on teardown, #171)");
u32 nv_rs_gddr5x_timing_profile(void) { return READ_ONCE(gddr5x_timing_profile); }
static char gddr5x_timing_map[256] = "";
module_param_string(gddr5x_timing_map, gddr5x_timing_map, sizeof(gddr5x_timing_map), 0644);
MODULE_PARM_DESC(gddr5x_timing_map, "Optional per-PCI-BDF Pascal GDDR5X timing profile overrides, e.g. '0000:01:00.0=1,02:00.0=0' (runtime-writable via sysfs, #171)");
size_t nv_rs_gddr5x_timing_map_copy(u8 *out, size_t cap)
{
    size_t n;
    size_t i;
    if (!out || !cap)
        return 0;
    kernel_param_lock(THIS_MODULE);
    n = strnlen(gddr5x_timing_map, sizeof(gddr5x_timing_map));
    if (n > cap)
        n = cap;
    for (i = 0; i < n; i++) {
        WRITE_ONCE(out[i], (u8)gddr5x_timing_map[i]);
        barrier();
    }
    kernel_param_unlock(THIS_MODULE);
    return n;
}
void nv_rs_gddr5x_timing_log(u32 profile, u32 from_t0, u32 to_t0, u32 from_t1, u32 to_t1)
{
    pr_info("nvidia_rs: Pascal GDDR5X timings applied (profile=%u): t0 %u -> %u, t1 %u -> %u\n",
            profile, from_t0, to_t0, from_t1, to_t1);
}
void nv_rs_p0_boost_log(u32 gpc_from_khz, u32 gpc_to_khz, u32 xbar_to_khz)
{
    pr_info("nvidia_rs: GV100 P0 boost active: GPC %u.%u -> %u.%u MHz, XBAR %u.%u MHz\n",
            gpc_from_khz / 1000, (gpc_from_khz % 1000) / 100,
            gpc_to_khz / 1000, (gpc_to_khz % 1000) / 100,
            xbar_to_khz / 1000, (xbar_to_khz % 1000) / 100);
}
void nv_rs_p0_gpc_clamp_log(u32 gpu_id, u32 req_ndiv, u32 req_khz, u32 applied_ndiv, u32 applied_khz)
{
    pr_info("nvidia_rs: GV100 P0 GPC NDIV request capped gpu=0x%08x: requested %u (%u.%u MHz), applied %u (%u.%u MHz); boot-voltage cap active (LOGIC rail raise not confirmed)\n",
            gpu_id,
            req_ndiv, req_khz / 1000, (req_khz % 1000) / 100,
            applied_ndiv, applied_khz / 1000, (applied_khz % 1000) / 100);
}
void nv_rs_volt_scale_log(u32 gpu_id, u32 load_st, u32 get_st, u32 set_st,
                          u32 boot_uv, u32 target_uv, u32 pwm_before, u32 pwm_after)
{
    pr_info("nvidia_rs: GV100 PMU VOLT gpu=0x%08x load=0x%x get=0x%x set=0x%x uv=%u->%u vid0_pwm1=0x%08x->0x%08x\n",
            gpu_id, load_st, get_st, set_st, boot_uv, target_uv, pwm_before, pwm_after);
}
void nv_rs_pmgr_power_log(u32 gpu_id, u32 load_st, u32 poll_st, u32 ch0_mw, u32 ch7_mw)
{
    pr_info("nvidia_rs: GV100 PMU PMGR gpu=0x%08x load=0x%x poll=0x%x ch0=%u mW ch7=%u mW\n",
            gpu_id, load_st, poll_st, ch0_mw, ch7_mw);
}
static bool nvlink = true;
module_param(nvlink, bool, 0444);
MODULE_PARM_DESC(nvlink, "Automatically bring up GV100 NVLink 2.0 (MINION + AN0 discovery + ACTIVE + HSHUB) on all NVLink GPUs (default: 1)");
bool nv_rs_nvlink_enabled(void) { return nvlink; }
static bool unlock_ada_tensor;
module_param(unlock_ada_tensor, bool, 0444);
MODULE_PARM_DESC(unlock_ada_tensor, "Opt-in Turing/Ampere/Ada pre-GSP SM speed-select FP32-accumulate Tensor Core unlock (alias: unlock_tensor_fp32_acc; default: 0)");
module_param_named(unlock_tensor_fp32_acc, unlock_ada_tensor, bool, 0444);
MODULE_PARM_DESC(unlock_tensor_fp32_acc, "Opt-in Turing/Ampere/Ada pre-GSP SM speed-select FP32-accumulate Tensor Core unlock (SS0=0x88888888, SS1=0x8; default: 0)");
bool nv_rs_unlock_ada_tensor(void) { return unlock_ada_tensor; }
void nv_rs_ada_tensor_unlock_log(u32 gpu_id, u8 status, u32 plm, u32 ss0, u32 ss1)
{
    pr_info("nvidia_rs: Tensor FP32-acc speed-select gpu=0x%08x status=%u plm=0x%08x ss0=0x%08x ss1=0x%08x\n",
            gpu_id, status, plm, ss0, ss1);
}
static bool dyn_bar1_p2p = true;
module_param(dyn_bar1_p2p, bool, 0444);
MODULE_PARM_DESC(dyn_bar1_p2p, "Enable Dynamic BAR1 P2P (RMDynBar1P2PEnable=1 + RMDisableFeatureDisablement=1) in GSP-RM registry (default: 1)");
bool nv_rs_dyn_bar1_p2p(void) { return dyn_bar1_p2p; }
static bool disable_ecc;
module_param(disable_ecc, bool, 0444);
MODULE_PARM_DESC(disable_ecc, "Zero-reboot dynamic ECC disable toggle for RMAPI/UVM/GSP-RM without flashing InfoROM (default: 0)");
bool nv_rs_disable_ecc(void) { return disable_ecc; }
static bool unpriv_profiling = true;
module_param(unpriv_profiling, bool, 0444);
MODULE_PARM_DESC(unpriv_profiling, "Allow non-root userspace CUPTI/ncu/nsys hardware performance counters (RMRestrictProfilingToAdminUsers=0; default: 1)");
bool nv_rs_unpriv_profiling(void) { return unpriv_profiling; }
void nv_rs_nvlink_boot_log(u32 gpu_id, bool booted, u32 status, u32 dlcmd_mask, u32 safe_mask,
                           u32 cmd0_pll, u32 cmd0_phy)
{
    pr_info("nvidia_rs: GV100 NVLink MINION gpu=0x%08x booted=%u status=0x%08x dlcmd_mask=0x%02x safe_mask=0x%02x pll0=0x%08x phy0=0x%08x\n",
            gpu_id, booted ? 1u : 0u, status, dlcmd_mask, safe_mask, cmd0_pll, cmd0_phy);
}
void nv_rs_nvlink_link_log(u32 gpu_a, u32 link_a, u32 gpu_b, u32 link_b, u32 state_a, u32 state_b)
{
    pr_info("nvidia_rs: GV100 NVLink ACTIVE gpu=0x%08x:L%u <-> gpu=0x%08x:L%u (state=%u/%u)\n",
            gpu_a, link_a, gpu_b, link_b, state_a, state_b);
}
void nv_rs_nvlink_hshub_log(u32 gpu_id, u32 peer_id, u32 link_mask, u32 cfg0, u32 cfg1, u32 cfg2)
{
    pr_info("nvidia_rs: GV100 NVLink HSHUB gpu=0x%08x peer=%u mask=0x%02x cfg0=0x%08x cfg1=0x%08x cfg2=0x%08x\n",
            gpu_id, peer_id, link_mask, cfg0, cfg1, cfg2);
}
#define NV_RS_MAX_RUNTIME_OWNERS 32
static DEFINE_MUTEX(runtime_owner_lock);
static struct nv_rs_gpu_owner *nv_rs_runtime_owners[NV_RS_MAX_RUNTIME_OWNERS];
static struct task_struct *nv_rs_runtime_tasks[NV_RS_MAX_RUNTIME_OWNERS];

bool nv_rs_is_runtime_kthread(void)
{
    int i;
    for (i = 0; i < NV_RS_MAX_RUNTIME_OWNERS; i++) {
        if (READ_ONCE(nv_rs_runtime_tasks[i]) == current)
            return true;
    }
    return false;
}

u32 nv_rs_pci_gpu_id(struct nv_rs_pci *pci)
{
    struct device *device = pci ? nv_rs_pci_device(pci) : NULL;
    struct pci_dev *pdev;
    if (!device)
        return U32_MAX;
    pdev = to_pci_dev(device);
    return (((u32)pci_domain_nr(pdev->bus) & 0xffffu) << 16) |
           ((u32)pdev->bus->number << 8) |
           (u32)PCI_SLOT(pdev->devfn);
}

bool nv_rs_pci_bdf(struct nv_rs_pci *pci, u16 *domain, u8 *bus, u8 *dev, u8 *func)
{
    struct device *device = pci ? nv_rs_pci_device(pci) : NULL;
    struct pci_dev *pdev;
    if (!device || !domain || !bus || !dev || !func)
        return false;
    pdev = to_pci_dev(device);
    *domain = (u16)pci_domain_nr(pdev->bus);
    *bus = pdev->bus->number;
    *dev = (u8)PCI_SLOT(pdev->devfn);
    *func = (u8)PCI_FUNC(pdev->devfn);
    return true;
}

u64 nv_rs_pci_dsn(struct nv_rs_pci *pci)
{
    struct device *device = pci ? nv_rs_pci_device(pci) : NULL;
    if (!device)
        return 0;
    return pci_get_dsn(to_pci_dev(device));
}

static int runtime_kthread_fn(void *data)
{
    struct nv_rs_gpu_owner *owner = data;
    int err = nv_rs_gpu_first_open(&owner->key);
    int i;
    if (!owner->runtime_parked) {
        owner->runtime_error = err ? err : -EIO;
        complete(&owner->runtime_ready);
    }
    mutex_lock(&runtime_owner_lock);
    for (i = 0; i < NV_RS_MAX_RUNTIME_OWNERS; i++) {
        if (nv_rs_runtime_owners[i] == owner) {
            nv_rs_runtime_owners[i] = NULL;
            WRITE_ONCE(nv_rs_runtime_tasks[i], NULL);
            break;
        }
    }
    mutex_unlock(&runtime_owner_lock);
    complete(&owner->runtime_stopped);
    return 0;
}

static struct nv_rs_gpu_owner *find_runtime_owner(struct nv_rs_pci *pci)
{
    struct nv_rs_gpu_owner *owner = NULL;
    int i;
    mutex_lock(&runtime_owner_lock);
    for (i = 0; i < NV_RS_MAX_RUNTIME_OWNERS; i++) {
        if (nv_rs_runtime_owners[i] && nv_rs_runtime_owners[i]->pci == pci) {
            owner = nv_rs_runtime_owners[i];
            break;
        }
    }
    mutex_unlock(&runtime_owner_lock);
    return owner;
}

bool nv_rs_runtime_is_current(struct nv_rs_pci *pci)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    return owner && READ_ONCE(owner->runtime_task) == current;
}


int nv_rs_runtime_park_wait(struct nv_rs_pci *pci)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    bool stopping;
    /* Only the dedicated nvidia_rs_rtN kthread may park here. A direct VFS
     * open (/dev/nvidia-rs-<bdf>) holds misc_mtx and nv_rs_rm_api_lock and
     * must never sleep waiting on runtime_stop_req (#57). */
    if (!owner || READ_ONCE(owner->runtime_task) != current)
        return 0;
    if (!owner->runtime_parked) {
        owner->runtime_parked = true;
        owner->runtime_error = 0;
        /* Release the global RM API lock while parked so additional GPUs can initialize
         * and run concurrently; re-acquire before teardown so ApiGuard stays balanced. */
        nv_rs_rm_api_unlock();
        complete(&owner->runtime_ready);
    }
    /* Park in TASK_IDLE (TASK_UNINTERRUPTIBLE | TASK_NOLOAD) so idle nvidia_rs_rtN
     * workers do not inflate system load average by +1 per GPU or appear as D-state
     * tasks while retaining identical wake_up() and signal-ignoring semantics. */
    wait_event_idle_timeout(owner->runtime_wq,
                            READ_ONCE(owner->runtime_stop_req) ||
                                READ_ONCE(owner->runtime_gr_reset_req) ||
                                READ_ONCE(owner->runtime_hshub_req) ||
                                READ_ONCE(owner->runtime_clock_queued) > 0,
                            msecs_to_jiffies(READ_ONCE(owner->runtime_fast_tick) ? 200 : 1000));
    if (READ_ONCE(owner->runtime_gr_reset_req) && !READ_ONCE(owner->runtime_stop_req)) {
        WRITE_ONCE(owner->runtime_gr_reset_req, false);
        return 1;
    }
    if (READ_ONCE(owner->runtime_hshub_req) && !READ_ONCE(owner->runtime_stop_req)) {
        WRITE_ONCE(owner->runtime_hshub_req, false);
        return 3;
    }
    mutex_lock(&owner->runtime_clock_lock);
    stopping = READ_ONCE(owner->runtime_stop_req);
    if (!stopping && owner->runtime_clock_queued > 0 && !owner->runtime_clock_in_flight) {
        owner->runtime_clock_cur = owner->runtime_clock_queue[owner->runtime_clock_head];
        owner->runtime_clock_head = (owner->runtime_clock_head + 1) % NV_RS_CLOCK_QUEUE_CAP;
        WRITE_ONCE(owner->runtime_clock_queued, owner->runtime_clock_queued - 1);
        owner->runtime_clock_in_flight = true;
        wake_up(&owner->runtime_clock_space_wq);
        mutex_unlock(&owner->runtime_clock_lock);
        return 4;
    }
    mutex_unlock(&owner->runtime_clock_lock);
    /* Observe a later stop in the next iteration, where it can cancel
     * any request submitted before stop_runtime closed admission. */
    if (!stopping)
        return 2;
    nv_rs_rm_api_lock();
    return READ_ONCE(owner->runtime_abandon) ? 5 : 0;
}

void nv_rs_runtime_park(struct nv_rs_pci *pci)
{
    int ev;
    while ((ev = nv_rs_runtime_park_wait(pci)) != 0) {
        if (ev == 1)
            nv_rs_runtime_gr_reset_complete(pci, -ENOSYS);
        else if (ev == 3)
            nv_rs_runtime_hshub_complete(pci, -ENOSYS);
        else if (ev == 4)
            nv_rs_runtime_complete_clock_request(pci, 0x56);
    }
}

/* Caller holds owner->runtime_clock_lock. */
static void cancel_queued_clock_requests_locked(struct nv_rs_gpu_owner *owner)
{
    while (owner->runtime_clock_queued > 0) {
        struct nv_rs_clock_req req = owner->runtime_clock_queue[owner->runtime_clock_head];
        owner->runtime_clock_head = (owner->runtime_clock_head + 1) % NV_RS_CLOCK_QUEUE_CAP;
        WRITE_ONCE(owner->runtime_clock_queued, owner->runtime_clock_queued - 1);
        if (req.status_out)
            *req.status_out = 0x56; /* NV_ERR_NOT_SUPPORTED */
        if (req.done)
            complete(req.done);
    }
    owner->runtime_clock_head = 0;
    owner->runtime_clock_tail = 0;
    wake_up_all(&owner->runtime_clock_space_wq);
}

void nv_rs_runtime_set_clock_available(struct nv_rs_pci *pci, bool available)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);

    if (!owner)
        return;
    mutex_lock(&owner->runtime_clock_lock);
    WRITE_ONCE(owner->runtime_clock_available, available && !READ_ONCE(owner->runtime_stop_req));
    if (owner->runtime_clock_available)
        owner->runtime_clock_tick = jiffies + msecs_to_jiffies(1000);
    else
        cancel_queued_clock_requests_locked(owner);
    mutex_unlock(&owner->runtime_clock_lock);
}

void nv_rs_runtime_set_clock_blocked(struct nv_rs_pci *pci, bool blocked)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);

    if (!owner)
        return;
    mutex_lock(&owner->runtime_clock_lock);
    owner->runtime_clock_blocked = blocked;
    mutex_unlock(&owner->runtime_clock_lock);
}

void nv_rs_runtime_set_fast_tick(struct nv_rs_pci *pci, bool fast)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    if (owner)
        WRITE_ONCE(owner->runtime_fast_tick, fast);
}

bool nv_rs_runtime_clock_tick_due(struct nv_rs_pci *pci)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    bool due = false;

    if (!owner)
        return false;
    mutex_lock(&owner->runtime_clock_lock);
    if (owner->runtime_clock_available && !READ_ONCE(owner->runtime_stop_req) &&
        time_after_eq(jiffies, owner->runtime_clock_tick)) {
        owner->runtime_clock_tick = jiffies + msecs_to_jiffies(READ_ONCE(owner->runtime_fast_tick) ? 200 : 1000);
        due = true;
    }
    mutex_unlock(&owner->runtime_clock_lock);
    return due;
}

bool nv_rs_runtime_get_clock_request(struct nv_rs_pci *pci, u32 *args)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    bool ready;

    if (!owner || READ_ONCE(owner->runtime_task) != current || !args)
        return false;
    mutex_lock(&owner->runtime_clock_lock);
    ready = owner->runtime_clock_in_flight;
    if (ready)
        memcpy(args, owner->runtime_clock_cur.args, sizeof(owner->runtime_clock_cur.args));
    mutex_unlock(&owner->runtime_clock_lock);
    return ready;
}

void nv_rs_runtime_complete_clock_request(struct nv_rs_pci *pci, u32 status)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);

    if (!owner)
        return;
    mutex_lock(&owner->runtime_clock_lock);
    if (owner->runtime_clock_in_flight) {
        if (owner->runtime_clock_cur.status_out)
            *owner->runtime_clock_cur.status_out = status;
        if (owner->runtime_clock_cur.done)
            complete(owner->runtime_clock_cur.done);
        owner->runtime_clock_cur.done = NULL;
        owner->runtime_clock_cur.status_out = NULL;
        owner->runtime_clock_in_flight = false;
    }
    mutex_unlock(&owner->runtime_clock_lock);
}

/* The live RM path retains the PCI owner.
 * Non-destroy PERF_BOOST requests enqueue in FIFO order and return immediately
 * so CUDA context startup does not block on the PMU clock transition.
 * Destroy/teardown requests wait synchronously so all prior queued requests
 * for the closing Subdevice and its owner-table removal finish before the
 * handle can be recycled or runtime teardown proceeds. */
u32 nv_rs_runtime_request_clock(struct nv_rs_pci *pci, u32 client, u32 handle,
                                u32 flags, u32 duration, bool destroy)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    DECLARE_COMPLETION_ONSTACK(done);
    u32 status = 0x56; /* NV_ERR_NOT_SUPPORTED */
    struct nv_rs_clock_req req;

    if (!owner)
        return 0x56; /* NV_ERR_NOT_SUPPORTED */

    req.args[0] = client;
    req.args[1] = handle;
    req.args[2] = flags;
    req.args[3] = duration;
    req.args[4] = destroy ? 1u : 0u;

    if (!destroy) {
        req.done = NULL;
        req.status_out = NULL;
        mutex_lock(&owner->runtime_clock_lock);
        if (!READ_ONCE(owner->runtime_parked) || !owner->runtime_clock_available ||
            READ_ONCE(owner->runtime_stop_req)) {
            mutex_unlock(&owner->runtime_clock_lock);
            return 0x56; /* NV_ERR_NOT_SUPPORTED */
        }
        if (owner->runtime_clock_blocked) {
            mutex_unlock(&owner->runtime_clock_lock);
            return 0x40; /* NV_ERR_INVALID_STATE */
        }
        if (owner->runtime_clock_queued >= NV_RS_CLOCK_QUEUE_CAP) {
            mutex_unlock(&owner->runtime_clock_lock);
            return 0x56; /* NV_ERR_NOT_SUPPORTED */
        }
        owner->runtime_clock_queue[owner->runtime_clock_tail] = req;
        owner->runtime_clock_tail = (owner->runtime_clock_tail + 1) % NV_RS_CLOCK_QUEUE_CAP;
        WRITE_ONCE(owner->runtime_clock_queued, owner->runtime_clock_queued + 1);
        mutex_unlock(&owner->runtime_clock_lock);
        wake_up(&owner->runtime_wq);
        return 0; /* NV_OK */
    }

    req.done = &done;
    req.status_out = &status;
    mutex_lock(&owner->runtime_clock_lock);
    for (;;) {
        if (!READ_ONCE(owner->runtime_parked) || !owner->runtime_clock_available ||
            READ_ONCE(owner->runtime_stop_req)) {
            mutex_unlock(&owner->runtime_clock_lock);
            return 0x56; /* NV_ERR_NOT_SUPPORTED */
        }
        if (owner->runtime_clock_queued < NV_RS_CLOCK_QUEUE_CAP)
            break;
        mutex_unlock(&owner->runtime_clock_lock);
        wait_event(owner->runtime_clock_space_wq,
                   READ_ONCE(owner->runtime_clock_queued) < NV_RS_CLOCK_QUEUE_CAP ||
                       READ_ONCE(owner->runtime_stop_req) ||
                       !READ_ONCE(owner->runtime_clock_available) ||
                       !READ_ONCE(owner->runtime_parked));
        mutex_lock(&owner->runtime_clock_lock);
    }
    owner->runtime_clock_queue[owner->runtime_clock_tail] = req;
    owner->runtime_clock_tail = (owner->runtime_clock_tail + 1) % NV_RS_CLOCK_QUEUE_CAP;
    WRITE_ONCE(owner->runtime_clock_queued, owner->runtime_clock_queued + 1);
    mutex_unlock(&owner->runtime_clock_lock);
    wake_up(&owner->runtime_wq);

    wait_for_completion(&done);
    return status;
}

void nv_rs_runtime_hshub_get_args(struct nv_rs_pci *pci, u32 *out_cfg4)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    if (!owner || !out_cfg4)
        return;
    out_cfg4[0] = owner->runtime_hshub_cfg[0];
    out_cfg4[1] = owner->runtime_hshub_cfg[1];
    out_cfg4[2] = owner->runtime_hshub_cfg[2];
    out_cfg4[3] = owner->runtime_hshub_cfg[3];
}

void nv_rs_runtime_hshub_complete(struct nv_rs_pci *pci, int rc)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    if (!owner)
        return;
    owner->runtime_hshub_rc = rc;
    complete(&owner->runtime_hshub_done);
}

int nv_rs_runtime_request_hshub_update(struct nv_rs_pci *pci, u32 cfg0, u32 cfg1, u32 cfg2, u32 cfg6)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    unsigned long left;
    if (!owner || !owner->runtime_parked || READ_ONCE(owner->runtime_stop_req))
        return -ENODEV;
    reinit_completion(&owner->runtime_hshub_done);
    owner->runtime_hshub_cfg[0] = cfg0;
    owner->runtime_hshub_cfg[1] = cfg1;
    owner->runtime_hshub_cfg[2] = cfg2;
    owner->runtime_hshub_cfg[3] = cfg6;
    owner->runtime_hshub_rc = -EIO;
    WRITE_ONCE(owner->runtime_hshub_req, true);
    wake_up(&owner->runtime_wq);
    left = wait_for_completion_timeout(&owner->runtime_hshub_done, msecs_to_jiffies(5000));
    if (left == 0)
        return -ETIMEDOUT;
    return owner->runtime_hshub_rc;
}

void nv_rs_runtime_gr_reset_complete(struct nv_rs_pci *pci, int rc)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    if (!owner)
        return;
    owner->runtime_gr_reset_rc = rc;
    complete(&owner->runtime_gr_reset_done);
}

int nv_rs_runtime_request_gr_reset(struct nv_rs_pci *pci)
{
    struct nv_rs_gpu_owner *owner = find_runtime_owner(pci);
    unsigned long left;
    if (!owner || !owner->runtime_parked || READ_ONCE(owner->runtime_stop_req))
        return -ENODEV;
    reinit_completion(&owner->runtime_gr_reset_done);
    owner->runtime_gr_reset_rc = -EIO;
    WRITE_ONCE(owner->runtime_gr_reset_req, true);
    wake_up(&owner->runtime_wq);
    left = wait_for_completion_timeout(&owner->runtime_gr_reset_done, msecs_to_jiffies(5000));
    if (left == 0)
        return -ETIMEDOUT;
    return owner->runtime_gr_reset_rc;
}

/* Must be called with owner->runtime_lock held. If a previously timed-out
 * bounded stop left a retired worker pending join, finish kthread_stop()
 * and clear runtime_task / runtime_stopping so startup can proceed. */
static bool nv_rs_gpu_owner_runtime_reclaim_locked(struct nv_rs_gpu_owner *owner)
{
    struct task_struct *task = READ_ONCE(owner->runtime_task);

    if (!task && !smp_load_acquire(&owner->runtime_stopping))
        return true;
    if (!try_wait_for_completion(&owner->runtime_stopped))
        return false;
    if (task) {
        kthread_stop(task);
        put_task_struct(task);
        WRITE_ONCE(owner->runtime_task, NULL);
    }
    owner->runtime_parked = false;
    smp_store_release(&owner->runtime_stopping, false);
    return true;
}

int nv_rs_gpu_owner_runtime_start(struct nv_rs_gpu_owner *owner)
{
    struct nv_rs_pci *pci;
    struct task_struct *task;
    int err, slot = -1, i;
    if (!owner || !runtime_engines)
        return 0;
    if (owner->gp107 && smp_load_acquire(&owner->aer_recovering))
        return -EBUSY;
    /* Acquire a runtime-PM power reference BEFORE taking runtime_lock so any
     * concurrent runtime suspend finishes first and no new runtime suspend can
     * start while startup waits on runtime_ready (breaks the AB-BA deadlock
     * between Linux PM runtime and runtime_lock). Inside a PM resume callback
     * (pm_resuming > 0), nv_rs_pci_power_get takes a non-blocking reference. */
    pci = nv_rs_gpu_owner_pci_get(owner);
    if (!pci)
        return -ENODEV;
    err = nv_rs_pci_power_get(pci);
    if (err) {
        nv_rs_pci_put(pci);
        return err;
    }
    mutex_lock(&owner->runtime_lock);
    if (!READ_ONCE(owner->runtime_started) && !nv_rs_gpu_owner_runtime_reclaim_locked(owner)) {
        mutex_unlock(&owner->runtime_lock);
        nv_rs_pci_power_put(pci);
        nv_rs_pci_put(pci);
        return -EBUSY;
    }
    if (smp_load_acquire(&owner->runtime_draining) ||
        (owner->gp107 && (smp_load_acquire(&owner->aer_recovering) ||
                         READ_ONCE(owner->runtime_stopping) ||
                         nv_rs_gp107_runtime_quarantined(pci)))) {
        mutex_unlock(&owner->runtime_lock);
        nv_rs_pci_power_put(pci);
        nv_rs_pci_put(pci);
        return -EBUSY;
    }
    if (READ_ONCE(owner->runtime_started)) {
        err = owner->runtime_error;
        mutex_unlock(&owner->runtime_lock);
        nv_rs_pci_power_put(pci);
        nv_rs_pci_put(pci);
        return err;
    }
    atomic_inc(&owner->runtime_starting);
    smp_mb__after_atomic();
    init_completion(&owner->runtime_ready);
    init_completion(&owner->runtime_stop);
    init_completion(&owner->runtime_stopped);
    init_completion(&owner->runtime_gr_reset_done);
    init_completion(&owner->runtime_hshub_done);
    init_waitqueue_head(&owner->runtime_wq);
    owner->runtime_parked = false;
    owner->runtime_stop_req = false;
    WRITE_ONCE(owner->runtime_stopping, false);
    owner->runtime_gr_reset_req = false;
    owner->runtime_gr_reset_rc = 0;
    owner->runtime_hshub_req = false;
    owner->runtime_hshub_rc = 0;
    owner->runtime_error = 0;
    WRITE_ONCE(owner->runtime_fast_tick, false);
    mutex_lock(&owner->runtime_clock_lock);
    WRITE_ONCE(owner->runtime_clock_available, false);
    owner->runtime_clock_blocked = false;
    owner->runtime_clock_in_flight = false;
    owner->runtime_clock_cur.done = NULL;
    owner->runtime_clock_cur.status_out = NULL;
    owner->runtime_clock_head = 0;
    owner->runtime_clock_tail = 0;
    WRITE_ONCE(owner->runtime_clock_queued, 0);
    mutex_unlock(&owner->runtime_clock_lock);
    mutex_lock(&runtime_owner_lock);
    for (i = 0; i < NV_RS_MAX_RUNTIME_OWNERS; i++) {
        if (nv_rs_runtime_owners[i] == owner) {
            slot = i;
            break;
        }
        if (slot < 0 && !nv_rs_runtime_owners[i])
            slot = i;
    }
    if (slot < 0) {
        mutex_unlock(&runtime_owner_lock);
        atomic_dec(&owner->runtime_starting);
        mutex_unlock(&owner->runtime_lock);
        nv_rs_pci_power_put(pci);
        nv_rs_pci_put(pci);
        return -ENOSPC;
    }
    nv_rs_runtime_owners[slot] = owner;
    mutex_unlock(&runtime_owner_lock);
    task = kthread_create(runtime_kthread_fn, owner, "nvidia_rs_rt%d", slot);
    if (IS_ERR(task)) {
        mutex_lock(&runtime_owner_lock);
        if (nv_rs_runtime_owners[slot] == owner)
            nv_rs_runtime_owners[slot] = NULL;
        mutex_unlock(&runtime_owner_lock);
        err = PTR_ERR(task);
        atomic_dec(&owner->runtime_starting);
        mutex_unlock(&owner->runtime_lock);
        nv_rs_pci_power_put(pci);
        nv_rs_pci_put(pci);
        return err;
    }
    get_task_struct(task);
    mutex_lock(&runtime_owner_lock);
    WRITE_ONCE(nv_rs_runtime_tasks[slot], task);
    mutex_unlock(&runtime_owner_lock);
    WRITE_ONCE(owner->runtime_task, task);
    wake_up_process(task);
    wait_for_completion(&owner->runtime_ready);
    err = owner->runtime_error;
    if (err) {
        wait_for_completion(&owner->runtime_stopped);
        kthread_stop(task);
        put_task_struct(task);
        WRITE_ONCE(owner->runtime_task, NULL);
    } else {
        smp_store_release(&owner->runtime_started, true);
    }
    atomic_dec(&owner->runtime_starting);
    mutex_unlock(&owner->runtime_lock);
    nv_rs_pci_power_put(pci);
    nv_rs_pci_put(pci);
    return err;
}

bool nv_rs_gpu_owner_runtime_active(struct nv_rs_gpu_owner *owner)
{
    if (!owner)
        return false;
    /* Lockless read so PM runtime suspend callbacks never block on runtime_lock
     * while startup holds it waiting for the worker's power reference. */
    return smp_load_acquire(&owner->runtime_started) ||
           atomic_read(&owner->runtime_starting) > 0 ||
           smp_load_acquire(&owner->runtime_stopping);
}

bool nv_rs_gpu_owner_gp107_runtime_retired(struct nv_rs_gpu_owner *owner)
{
    return !owner || !owner->gp107 ||
        (!READ_ONCE(owner->runtime_stopping) && !READ_ONCE(owner->runtime_task) &&
         !nv_rs_gp107_runtime_quarantined(owner->pci));
}

static void request_runtime_stop(struct nv_rs_gpu_owner *owner)
{
    smp_store_release(&owner->runtime_stopping, true);
    smp_store_release(&owner->runtime_started, false);
    mutex_lock(&owner->runtime_clock_lock);
    WRITE_ONCE(owner->runtime_clock_available, false);
    owner->runtime_clock_blocked = false;
    WRITE_ONCE(owner->runtime_fast_tick, false);
    WRITE_ONCE(owner->runtime_stop_req, true);
    /* Any request already taken by the worker still completes there. */
    cancel_queued_clock_requests_locked(owner);
    mutex_unlock(&owner->runtime_clock_lock);
    wake_up(&owner->runtime_wq);
    complete(&owner->runtime_stop);
}

/* runtime_lock owns the task reference until kthread_stop() joins it. */
static int stop_runtime_locked(struct nv_rs_gpu_owner *owner, unsigned long deadline,
                               bool wait_forever, bool interruptible)
{
    struct task_struct *task = READ_ONCE(owner->runtime_task);
    long stopped;
    unsigned long remaining;

    if (!task)
        return 0;
    request_runtime_stop(owner);
    if (wait_forever) {
        while (!wait_for_completion_timeout(&owner->runtime_stopped,
                                            msecs_to_jiffies(10000)))
            sched_show_task(task);
    } else {
        unsigned long now = jiffies;

        remaining = time_before(now, deadline) ? deadline - now : 0;
        if (interruptible)
            stopped = wait_for_completion_interruptible_timeout(&owner->runtime_stopped,
                                                                 remaining);
        else
            stopped = wait_for_completion_timeout(&owner->runtime_stopped, remaining);
        if (stopped < 0)
            return stopped;
        if (!stopped) {
            sched_show_task(task);
            return -ETIMEDOUT;
        }
    }
    kthread_stop(task);
    put_task_struct(task);
    WRITE_ONCE(owner->runtime_task, NULL);
    owner->runtime_parked = false;
    smp_store_release(&owner->runtime_stopping, false);
    return 0;
}

static bool runtime_lock_until(struct nv_rs_gpu_owner *owner, unsigned long deadline)
{
    while (!mutex_trylock(&owner->runtime_lock)) {
        if (time_after_eq(jiffies, deadline))
            return false;
        msleep(10);
    }
    return true;
}

static bool nv_rs_gpu_owner_runtime_stop_impl(struct nv_rs_gpu_owner *owner,
                                              unsigned int timeout_ms, bool wait_forever)
{
    int status;
    unsigned long deadline = 0;

    if (!owner)
        return true;
    if (wait_forever) {
        mutex_lock(&owner->runtime_lock);
    } else {
        deadline = jiffies + msecs_to_jiffies(timeout_ms);
        if (!runtime_lock_until(owner, deadline)) {
            dev_warn(nv_rs_pci_device(owner->pci),
                     "nvidia_rs: bounded runtime stop timed out after %ums waiting for runtime_lock\n",
                     timeout_ms);
            return false;
        }
    }
    status = stop_runtime_locked(owner, deadline, wait_forever, false);
    mutex_unlock(&owner->runtime_lock);
    return status == 0;
}

void nv_rs_gpu_owner_runtime_stop(struct nv_rs_gpu_owner *owner)
{
    (void)nv_rs_gpu_owner_runtime_stop_impl(owner, 0, true);
}

bool nv_rs_gpu_owner_runtime_stop_bounded(struct nv_rs_gpu_owner *owner, unsigned int timeout_ms)
{
    return nv_rs_gpu_owner_runtime_stop_impl(owner, timeout_ms, false);
}

bool nv_rs_gpu_owner_runtime_lost(struct nv_rs_gpu_owner *owner)
{
    return owner && READ_ONCE(owner->runtime_lost);
}

bool nv_rs_gpu_owner_stop_lost_runtime(struct nv_rs_gpu_owner *owner)
{
    bool dma_quiesced;

    if (!owner || !owner->gp107)
        return true;
    mutex_lock(&owner->runtime_lock);
    smp_store_release(&owner->runtime_draining, true);
    WRITE_ONCE(owner->runtime_lost, true);
    WRITE_ONCE(owner->runtime_abandon, true);
    stop_runtime_locked(owner, jiffies + msecs_to_jiffies(10000), false, false);
    /* Suspend only needs the worker gone and the DMA fence verified.
     * Quarantined firmware remains pinned and resume still refuses reuse. */
    dma_quiesced = nv_rs_gpu_owner_quiesce_retained_dma(owner);
    mutex_unlock(&owner->runtime_lock);
    return dma_quiesced;
}

bool nv_rs_gpu_owner_stop_frozen_runtime(struct nv_rs_gpu_owner *owner, bool permanent)
{
    unsigned long deadline = jiffies + msecs_to_jiffies(10000);
    bool stopped;

    if (!runtime_lock_until(owner, deadline))
        return false;
    if (permanent) {
        smp_store_release(&owner->runtime_draining, true);
        WRITE_ONCE(owner->runtime_lost, true);
    }
    WRITE_ONCE(owner->runtime_abandon, true);
    stop_runtime_locked(owner, deadline, false, false);
    stopped = !READ_ONCE(owner->runtime_task) && !READ_ONCE(owner->runtime_stopping);
    mutex_unlock(&owner->runtime_lock);
    return stopped;
}

bool nv_rs_gpu_owner_runtime_stop_for_remove(struct nv_rs_gpu_owner *owner)
{
    nv_rs_gpu_owner_runtime_stop(owner);
    return nv_rs_gpu_owner_gp107_runtime_retired(owner);
}

bool nv_rs_gpu_owner_is_gp107(struct nv_rs_gpu_owner *owner)
{
    return owner && owner->gp107;
}

int nv_rs_gpu_owner_prepare_remove(struct nv_rs_gpu_owner *owner)
{
    int status;

    if (!nv_rs_gpu_owner_is_gp107(owner))
        return -EOPNOTSUPP;
    if (!mutex_trylock(&owner->diagnostic_open_lock))
        return -EBUSY;
    if (!mutex_trylock(&owner->runtime_lock)) {
        mutex_unlock(&owner->diagnostic_open_lock);
        return -EBUSY;
    }
    /* Start and diagnostic open stay closed until a new driver bind.
     * Firmware and DMA ownership stay in place if the caller is interrupted
     * or the worker misses the deadline. A later preflight can retry. */
    smp_store_release(&owner->runtime_draining, true);
    status = stop_runtime_locked(owner, jiffies + msecs_to_jiffies(10000), false, true);
    if (!status && !nv_rs_gpu_owner_gp107_runtime_retired(owner))
        status = -EIO;
    mutex_unlock(&owner->runtime_lock);
    mutex_unlock(&owner->diagnostic_open_lock);
    return status;
}

void nv_rs_gpu_owner_begin_remove(struct nv_rs_gpu_owner *owner)
{
    if (owner->gp107) {
        smp_store_release(&owner->runtime_draining, true);
        if (owner->open_registered) {
            misc_deregister(&owner->open_device);
            owner->open_registered = false;
        }
    }
}

bool nv_rs_gpu_owner_quiesce_retained_dma(struct nv_rs_gpu_owner *owner)
{
    return owner && !READ_ONCE(owner->runtime_stopping) &&
           !READ_ONCE(owner->runtime_task) &&
           nv_rs_pci_quiesce_dma(owner->pci) == 0;
}

void nv_rs_gpu_owner_set_aer_recovering(struct nv_rs_gpu_owner *owner, bool recovering)
{
    if (!owner)
        return;
    if (!recovering)
        WRITE_ONCE(owner->runtime_abandon, false);
    smp_store_release(&owner->aer_recovering, recovering);
}
void nv_rs_bringup_note(struct nv_rs_pci *pci, u32 code, u32 value)
{
    if (!pci)
        return;
    dev_info(nv_rs_pci_device(pci), "bringup note %08x %08x\n", code, value);
}
void nv_rs_fan_dry_run_log(struct nv_rs_pci *pci, u32 pci_id, u32 pwm_cfg0, u32 therm_ref,
                           u8 class_id, u32 surface_offset, const u8 *data, size_t len)
{
    struct device *dev = pci ? nv_rs_pci_device(pci) : NULL;
    size_t nonzero_len = len;
    size_t off;

    if (!dev || !data)
        return;

    while (nonzero_len > 0 && data[nonzero_len - 1] == 0)
        nonzero_len--;

    dev_info(dev,
             "gp10x_fan dry-run (unit 0x12 skipped): pci=0x%08x pwm_cfg0=0x%08x therm_ref=0x%08x class=0x%02x surface=0x%06x bytes=0x%zx nonzero=0x%zx\n",
             pci_id, pwm_cfg0, therm_ref, class_id, surface_offset, len, nonzero_len);

    for (off = 0; off < nonzero_len; off += 16) {
        size_t chunk = (len - off < 16) ? (len - off) : 16;
        dev_info(dev, "gp10x_fan 0x%02x +%04zx: %*ph\n",
                 class_id, off, (int)chunk, data + off);
    }
    if (off < len) {
        dev_info(dev, "gp10x_fan 0x%02x +%04zx..+%04zx: all zero\n",
                 class_id, off, len);
    }
}
void nv_rs_hardware_inventory_log(struct nv_rs_pci *pci, u32 offset, u32 value)
{
    if (!pci)
        return;
    dev_info(nv_rs_pci_device(pci), "inventory %06x %08x\n", offset, value);
}
void nv_rs_hardware_inventory_firmware(struct nv_rs_pci *pci, int error, u32 records, u32 bytes)
{
    if (!pci)
        return;
    if (error)
        dev_info(nv_rs_pci_device(pci), "inventory firmware container unavailable: %d\n", error);
    else
        dev_info(nv_rs_pci_device(pci), "inventory firmware container: %u records, %u bytes\n",
                 records, bytes);
}
/* Process context. The loader owns the buffer until the matching release. */
int nv_rs_firmware_request(struct nv_rs_pci *pci, const char *name, const u8 **data,
                           size_t *size, void **handle)
{
    const struct firmware *firmware;
    int error;
    if (!pci || !name || !data || !size || !handle)
        return -EINVAL;
    might_sleep();
    error = request_firmware(&firmware, name, nv_rs_pci_device(pci));
    if (error)
        return error;
    *data = firmware->data;
    *size = firmware->size;
    *handle = (void *)firmware;
    return 0;
}
void nv_rs_firmware_release(void *handle)
{
    release_firmware(handle);
}
void nv_rs_rm_api_lock(void) { mutex_lock(&rm_api); }
void nv_rs_rm_api_unlock(void) { mutex_unlock(&rm_api); }
unsigned long nv_rs_gpu_registry_lock(void)
{ unsigned long flags;spin_lock_irqsave(&registry_lock,flags);return flags; }
void nv_rs_gpu_registry_unlock(unsigned long flags)
{ spin_unlock_irqrestore(&registry_lock,flags); }
static struct workqueue_struct *cleanup_queue;
static atomic_t pending_owners = ATOMIC_INIT(0);
static atomic_t cleanup_retries = ATOMIC_INIT(0);
static DECLARE_WAIT_QUEUE_HEAD(owner_wait);
bool nv_rs_gpu_module_get(void) { return try_module_get(THIS_MODULE); }
void nv_rs_gpu_module_put(void) { module_put(THIS_MODULE); }
unsigned int nv_rs_gpu_owner_pending(void) { return atomic_read(&pending_owners); }
unsigned int nv_rs_gpu_owner_retries(void) { return atomic_read(&cleanup_retries); }
unsigned int nv_rs_gpu_owner_waiters(struct nv_rs_gpu_owner *owner) { return owner ? atomic_read(&owner->operation_waiters) : 0; }
static void wait_operation(struct nv_rs_gpu_owner *owner)
{
    atomic_inc(&owner->operation_waiters);
    mutex_lock(&owner->operation);
    atomic_dec(&owner->operation_waiters);
}
static int lock_operation(void *opaque)
{
    struct nv_rs_gpu_owner *owner=opaque;
    if (in_interrupt() || irqs_disabled() || in_atomic()) return -EWOULDBLOCK;
    wait_operation(owner);
    return 0;
}
static void unlock_operation(void *opaque)
{
    struct nv_rs_gpu_owner *owner=opaque;
    mutex_unlock(&owner->operation);
}
static void owner_cleanup_finished(void)
{
    if (atomic_dec_and_test(&pending_owners))
        wake_up_all(&owner_wait);
}

static void destroy_owner(void *opaque)
{
    struct nv_rs_gpu_owner *owner = opaque;
    kfree(owner->gpu);
    kfree(owner->open_device.name);
    /* Probe failures do not consume the caller's PCI lease. The DMA context
     * has its own retained PCI reference through any delayed cleanup. */
    if (owner->owns_pci) nv_rs_pci_put(owner->pci);
    if (!owner->reboot_retained)
        owner_cleanup_finished();
    kfree(owner);
}
static void schedule_retry(void *opaque)
{
    struct nv_rs_gpu_owner *owner = opaque;
    atomic_inc(&cleanup_retries);
    pr_warn_ratelimited("nvidia_rs: retaining removed GPU for cleanup retry\n");
    queue_delayed_work(cleanup_queue, &owner->retry, msecs_to_jiffies(100));
}
static void retry_worker(struct work_struct *work)
{
    struct nv_rs_gpu_owner *owner = container_of(to_delayed_work(work), struct nv_rs_gpu_owner, retry);
    /* This call may destroy owner and work; no access after handoff. */
    nv_rs_gpu_retry_cleanup(owner->gpu);
}
int nv_rs_gpu_owner_queue_init(void)
{
    cleanup_queue = alloc_ordered_workqueue("nvidia_rs_cleanup", WQ_MEM_RECLAIM);
    return cleanup_queue ? 0 : -ENOMEM;
}
void nv_rs_gpu_owner_queue_destroy(void)
{
    /* External GPU leases pin this module, but the driver's base reference
     * must not: idle bound devices still need to reach PCI remove at unload.
     * PCI unregister has stopped new owners before this call. Retained base
     * cleanup can still have a delayed timer during MODULE_STATE_GOING, so
     * wait for owners before destroying the queue; destroy_workqueue alone
     * cannot drain delayed work whose timer has not yet queued the work.
     * The final destroy also joins a worker finishing after the zero wakeup. */
    if (cleanup_queue) {
        wait_event(owner_wait, atomic_read(&pending_owners) == 0);
        destroy_workqueue(cleanup_queue);
        cleanup_queue = NULL;
    }
}
int nv_rs_gpu_owner_create(struct nv_rs_pci *pci, const struct nv_rs_probe_info *info,
        struct nv_rs_gpu_owner **result)
{
    struct nv_rs_gpu_owner *owner;
    struct device *device;
    struct pci_dev *pdev;
    int error;
    if (!result || !pci || !info || !cleanup_queue) return -EINVAL;
    *result = NULL;
    if (nv_rs_gpu_state_align() > ARCH_KMALLOC_MINALIGN || nv_rs_gpu_state_size() > 65536) return -EINVAL;
    owner = kzalloc(sizeof(*owner), GFP_KERNEL);
    if (!owner) return -ENOMEM;
    owner->pci = pci;
    /* These chips share signed-runtime retirement; PMU clocks remain GP107-only. */
    switch ((info->boot0 >> 20) & 0x1ff) {
    case 0x132:
    case 0x134:
    case 0x136:
    case 0x137:
        owner->gp107 = true;
        break;
    }
    mutex_init(&owner->operation);
    mutex_init(&owner->runtime_lock);
    mutex_init(&owner->diagnostic_open_lock);
    mutex_init(&owner->runtime_clock_lock);
    init_waitqueue_head(&owner->runtime_clock_space_wq);
    atomic_set(&owner->operation_waiters,0);
    INIT_DELAYED_WORK(&owner->retry, retry_worker);
    owner->gpu = kzalloc(nv_rs_gpu_state_size(), GFP_KERNEL);
    if (!owner->gpu) { kfree(owner); return -ENOMEM; }
    error = nv_rs_gpu_prepare_owned(pci, info, owner->gpu, owner, destroy_owner, schedule_retry, lock_operation, unlock_operation);
    if (error) { kfree(owner->gpu); kfree(owner); return error; }
    atomic_inc(&pending_owners);
    device=nv_rs_pci_device(pci);
    if (!device) error=-ENODEV;
    else {
        pdev=to_pci_dev(device);
        error=nv_rs_gpu_set_probe_identity(owner->gpu,(u32)pci_domain_nr(pdev->bus),
                pdev->bus->number,PCI_SLOT(pdev->devfn),PCI_FUNC(pdev->devfn),pdev->is_virtfn?1:0);
    }
    if (!error) error=nv_rs_gpu_registry_publish(owner->gpu,pci,&owner->key);
    if (error) {
        /* No registry publication on failure. Retain partial cleanup as usual,
         * while leaving the incoming PCI reference owned by the caller. */
        nv_rs_gpu_release_driver(owner->gpu);
        return error;
    }
    owner->registered=true;owner->owns_pci=true;
    *result = owner;
    return 0;
}
void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *owner) { return owner ? owner->gpu : NULL; }
struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *owner)
{
    if (!owner || !owner->pci)
        return NULL;
    return nv_rs_pci_get(owner->pci) ? owner->pci : NULL;
}

static int open_gpu(struct inode *inode, struct file *file)
{
    struct miscdevice *device = file->private_data;
    struct nv_rs_gpu_owner *owner;
    int status;

    if (!device)
        return -ENODEV;
    owner = container_of(device, struct nv_rs_gpu_owner, open_device);
    if (smp_load_acquire(&owner->runtime_draining))
        return -EBUSY;
    if (nv_rs_gp107_runtime_quarantined(owner->pci))
        return -EIO;

    /* If the background runtime worker already owns a live, ready session,
     * reuse it instead of re-entering first-open under misc_mtx (#57).
     * While bring-up, teardown, or AER recovery is in flight, return -EBUSY
     * instead of reporting false success or racing into first-open. Once a
     * stop and any AER recovery complete cleanly, allow first-open again. */
    if (smp_load_acquire(&owner->runtime_stopping) ||
        smp_load_acquire(&owner->aer_recovering))
        return -EBUSY;
    if (smp_load_acquire(&owner->runtime_started)) {
        if (smp_load_acquire(&owner->runtime_draining) ||
            smp_load_acquire(&owner->runtime_stopping) ||
            smp_load_acquire(&owner->aer_recovering))
            return -EBUSY;
        return 0;
    }
    if (READ_ONCE(owner->runtime_task) != NULL ||
        smp_load_acquire(&owner->runtime_stopping) ||
        smp_load_acquire(&owner->aer_recovering))
        return -EBUSY;

    /* misc_open holds its registration lock through this callback.
     * Remove joins the callback before retiring and freeing the owner. */
    if (!owner->gp107)
        return nv_rs_gpu_first_open(&owner->key);
    if (!mutex_trylock(&owner->diagnostic_open_lock))
        return -EBUSY;
    if (smp_load_acquire(&owner->runtime_draining))
        status = -EBUSY;
    else
        status = nv_rs_gpu_first_open(&owner->key);
    mutex_unlock(&owner->diagnostic_open_lock);
    return status;
}

static const struct file_operations gpu_open_operations = {
    .owner = THIS_MODULE,
    .open = open_gpu,
    /* Match stock 580.178.04 nvidia_fops: omit .llseek (NULL -> -ESPIPE on all kernels). */
};

int nv_rs_gpu_owner_register_open(struct nv_rs_gpu_owner *owner)
{
    struct device *device;
    int error;

    if (!owner || !owner->pci)
        return -EINVAL;
    device = nv_rs_pci_device(owner->pci);
    if (!device)
        return -ENODEV;
    if (!owner->registered || owner->open_device.name)
        return -EINVAL;
    owner->open_device.name = kasprintf(GFP_KERNEL, "nvidia-rs-%s", dev_name(device));
    if (!owner->open_device.name)
        return -ENOMEM;
    owner->open_device.parent = device;
    owner->open_device.minor = MISC_DYNAMIC_MINOR;
    owner->open_device.mode = 0600;
    owner->open_device.fops = &gpu_open_operations;
    error = misc_register(&owner->open_device);
    if (!error) {
        owner->open_registered = true;
    } else {
        kfree(owner->open_device.name);
        owner->open_device.name = NULL;
    }
    return error;
}

void nv_rs_gpu_owner_remove(struct nv_rs_gpu_owner *owner)
{
    bool quarantined;

    if (!owner)
        return;
    if (owner->open_registered) {
        misc_deregister(&owner->open_device);
        owner->open_registered = false;
    }
    quarantined = owner->gp107 && !nv_rs_gpu_owner_runtime_stop_for_remove(owner);
    nv_rs_gpu_mark_removed(owner->gpu);
    if (owner->registered) {
        int error=nv_rs_gpu_registry_retire(owner->gpu,&owner->key);
        if (error) {
            /* A live slot may still reference this storage. Preserve its
             * driver base rather than releasing an inconsistent registration. */
            pr_err("nvidia_rs: retaining GPU after registry retirement error %d\n",error);
            return;
        }
        owner->registered=false;
    }
    /* Registry entries have been unpublished. Abort new Rust operations and
     * drain an existing sequence before PCI removal; no registry lock needed
     * by a running sequence may be held here. Hardware quiescence is a separate
     * prerequisite, not a consequence of this process-context mutex. */
    wait_operation(owner);
    if (!quarantined) {
        int hbm_rc = nv_rs_gpu_retry_gp100_hbm_restore(owner->gpu);
        if (hbm_rc)
            pr_err("nvidia_rs: GP100 HBM baseline restore failed (%d) during removal; retaining stock baseline\n",
                   hbm_rc);
    }
    nv_rs_pci_mark_removed(owner->pci);
    unlock_operation(owner);
    if (quarantined) {
        /* The quarantined firmware retains the GPU lease and pins the
         * module when it is still live. During module exit the joined
         * worker still leaves the backing pinned for reboot. */
        owner->reboot_retained = true;
        owner_cleanup_finished();
        dev_err(nv_rs_pci_device(owner->pci),
                "nvidia_rs: GP107 retirement failed, reboot required before reuse or unload\n");
    }
    nv_rs_gpu_release_driver(owner->gpu);
}

static bool gp102_cold_post;
module_param(gp102_cold_post, bool, 0400);
MODULE_PARM_DESC(gp102_cold_post, "Global opt-in: POST any un-POSTed GTX 1080 Ti (GP102, 10de:1b06) from its own VBIOS DEVINIT on the PMU before the runtime starts (no-op on already-POSTed cards; one attempt per PCI device per module load; default: 0)");
bool nv_rs_gp102_cold_post(void) { return gp102_cold_post; }
