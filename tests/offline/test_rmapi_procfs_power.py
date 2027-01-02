"""Golden check of /proc/driver/nvidia/gpus/<bdf>/power (rmapi_node.c nv_rs_proc_gpu_power_show).

The show function and its helpers are compiled as written against a mock seq_file, a mock FADT and the
node table. The output must start with stock 580.178.04 nv_procfs_read_power's text, byte for byte, built
here from its format strings (kernel-open/nvidia/nv-procfs.c) and the values rm_get_power_info gives for
the same state, and nvdriver's own lines must follow it after a blank line.
"""

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/rmapi_node.c"

FUNCTIONS = (
    "nv_rs_idle_print",
    "nv_rs_idle_pstate_mode_str",
    "nv_rs_platform_supports_s0ix",
    "nv_rs_supported_str",
    "nv_rs_proc_gpu_power_show",
    "nv_rs_rmapi_live_gpu_node_locked",
    "nv_rs_rmapi_set_gcx_support",
    "nv_rs_rmapi_set_laptop_tgp_status",
    "nv_rs_rmapi_set_rtd3_enabled",
)

FIXTURE = r"""
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;
typedef struct { int counter; } atomic_t;
typedef struct { s64 counter; } atomic64_t;
#define atomic_read(a) ((a)->counter)
#define atomic_set(a, v) ((a)->counter = (v))
#define atomic64_read(a) ((a)->counter)
#define atomic64_set(a, v) ((a)->counter = (v))
#define spin_lock_irqsave(lock, flags) ((void)(lock), (flags) = 0)
#define spin_unlock_irqrestore(lock, flags) ((void)(lock), (void)(flags))

#define CONFIG_ACPI 1
#define ACPI_FADT_LOW_POWER_S0 (1u << 21) /* include/acpi/actbl.h */
static struct { u32 flags; } acpi_gbl_FADT;

#define NV_RS_RMAPI_MAX_GPUS 4
%(defines)s
struct nv_rs_rmapi_gpu_node {
    bool live;
    u32 gpu_id;
    atomic_t gcx_support;
    atomic_t rtd3_enabled;
    atomic_t idle_pstate_mode;
    atomic64_t idle_pstate_transitions;
    atomic64_t idle_pstate_total_secs;
    atomic64_t power_cap_mw;
    u8 laptop_tgp_state;
    u32 laptop_tgp_applied_mw;
    u32 laptop_tgp_last_status;
    u32 laptop_tgp_gen;
    u32 laptop_tgp_target_mw;
    u32 laptop_tgp_failclosed_epoch;
    bool laptop_tgp_rollback_owned;
};
static struct nv_rs_rmapi_gpu_node nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS];
static int nv_rs_rmapi_gpu_dev_lock;
static bool idle_pstate;
static bool nv_rs_idle_pstate(void) { return idle_pstate; }
static bool nvpcf_present;
static bool nv_rs_acpi_nvpcf_present(void) { return nvpcf_present; }
struct nv_rs_laptop_tgp_snapshot {
    u32 gen;
    u32 target_mw;
    u32 failclosed_epoch;
    u32 budget_gen;
    u8 allow_override;
    u8 _pad[3];
};
static struct nv_rs_laptop_tgp_snapshot laptop_tgp_snap;
static void nv_rs_laptop_tgp_snapshot(struct nv_rs_laptop_tgp_snapshot *out)
{
    *out = laptop_tgp_snap;
}

struct seq_file { void *private; char buf[4096]; size_t len; };
static void seq_puts(struct seq_file *m, const char *s)
{
    size_t n = strlen(s);
    memcpy(m->buf + m->len, s, n);
    m->len += n;
}
__attribute__((format(printf, 2, 3)))
static void seq_printf(struct seq_file *m, const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    m->len += (size_t)vsnprintf(m->buf + m->len, sizeof(m->buf) - m->len, fmt, ap);
    va_end(ap);
}

#define READ_ONCE(x) (x)
#define ARRAY_SIZE(x) (sizeof(x) / sizeof((x)[0]))
#define BIT(n) (1u << (n))
struct nv_rs_idle_status { bool asleep, used; u32 blockers; u64 sleeps; }; /* idle_power.h */
#define NV_RS_IDLE_BLOCK_UNSUPPORTED (1u << 4)
static bool idle_armed;
static struct nv_rs_idle_status idle_now;
static bool nv_rs_idle_status(u32 gpu_id, struct nv_rs_idle_status *out)
{
    if (!idle_armed || gpu_id != 0x100)
        return false;
    *out = idle_now;
    return true;
}
"""

MAIN = r"""
static void show(struct nv_rs_rmapi_gpu_node *node)
{
    struct seq_file m = { .private = node };
    nv_rs_proc_gpu_power_show(&m, NULL);
    fwrite(m.buf, 1, m.len, stdout);
    fputs("\x1e", stdout);
}

int main(void)
{
    struct nv_rs_rmapi_gpu_node *node = &nv_rs_rmapi_gpu_nodes[1];

    node->live = true;
    node->gpu_id = 0x100;
    nv_rs_rmapi_gpu_nodes[2].gpu_id = 0x200;
    /* 0: a GPU without a GSP-RM static config, no S0 idle in the FADT */
    show(node);
    /* 1: GC6 and GC-OFF, S0 idle, a power cap and a running idle governor */
    acpi_gbl_FADT.flags = ACPI_FADT_LOW_POWER_S0 | 1u;
    nv_rs_rmapi_set_gcx_support(0x100, true, true);
    idle_pstate = true;
    atomic_set(&node->idle_pstate_mode, 1);
    atomic64_set(&node->idle_pstate_transitions, 7);
    atomic64_set(&node->idle_pstate_total_secs, 42);
    atomic64_set(&node->power_cap_mw, 35250);
    show(node);
    /* 2: GC-OFF only; FADT flags without LOW_POWER_S0 */
    acpi_gbl_FADT.flags = ~ACPI_FADT_LOW_POWER_S0;
    nv_rs_rmapi_set_gcx_support(0x100, false, true);
    show(node);
    /* 3: a GPU that is not live is not updated */
    nv_rs_rmapi_set_gcx_support(0x200, true, true);
    show(&nv_rs_rmapi_gpu_nodes[2]);
    /* 4: GC6 only */
    nv_rs_rmapi_set_gcx_support(0x100, true, false);
    show(node);
    /* 5: Dynamic Boost present and opt-in laptop TGP armed at default */
    nvpcf_present = true;
    laptop_tgp_snap.allow_override = 1;
    laptop_tgp_snap.target_mw = 0;
    show(node);
    /* 6: Dynamic Boost present and opt-in laptop TGP armed with explicit target (pre-sync UNSET) */
    laptop_tgp_snap.gen = 1;
    laptop_tgp_snap.target_mw = 140000;
    show(node);
    /* 7: Applied (clamped 125000 mW, target 140000 mW) */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_APPLIED, 125000, 0, 1, 140000, 0, true);
    show(node);
    /* 8: ACPI fail-closed epoch advances while Applied -> immediately reports Restore Pending */
    laptop_tgp_snap.failclosed_epoch = 1;
    show(node);
    /* 9: Ambiguous apply (applied_mw=0, rollback_owned=true) also reports Restore Pending on epoch bump even if allow_override=0 */
    laptop_tgp_snap.allow_override = 0;
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_NOT_APPLIED, 0, 0x65, 1, 140000, 0, true);
    show(node);
    /* 10: Stale generation after async sysfs target update reports Pending for new target */
    laptop_tgp_snap.allow_override = 1;
    laptop_tgp_snap.failclosed_epoch = 0;
    laptop_tgp_snap.gen = 2;
    laptop_tgp_snap.target_mw = 150000;
    show(node);
    /* 11: Not Applied after NV_ERR_INVALID_STATE (0x40) on gen 2 (no prior active limit) */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_NOT_APPLIED, 0, 0x40, 2, 150000, 0, false);
    show(node);
    /* 12: Not Applied on replacement target while previous 125000 mW limit stays active */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_NOT_APPLIED, 125000, 0x40, 2, 150000, 0, true);
    show(node);
    /* 13: Not Supported (status 0x56) */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_UNSUPPORTED, 0, 0x56, 2, 150000, 0, false);
    show(node);
    /* 14: Yielded to external writer */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_YIELDED, 0, 0, 2, 150000, 0, false);
    show(node);
    /* 15: Inactive on battery */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_DC_INACTIVE, 0, 0, 2, 150000, 0, false);
    show(node);
    /* 16: Unconfirmed restore recovery reports Restore Pending even when override is disabled */
    laptop_tgp_snap.allow_override = 0;
    laptop_tgp_snap.target_mw = 0;
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_RESTORE_PENDING, 0, 0x65, 2, 0, 0, true);
    show(node);
    /* 17: opt-in RTD3 enabled on live GPU */
    nv_rs_rmapi_set_rtd3_enabled(0x100, true);
    show(node);
    /* 18-20: idle sleep armed: what blocks it, and asleep */
    idle_armed = true;
    idle_now = (struct nv_rs_idle_status){ .blockers = (1u << 0) | (1u << 5) };
    show(node);
    idle_now = (struct nv_rs_idle_status){ .used = true, .blockers = 1u << 7 };
    show(node);
    idle_now = (struct nv_rs_idle_status){ .asleep = true, .sleeps = 3 };
    show(node);
    return 0;
}
"""


def stock(gc6, gcoff, s0ix_platform, dynamic_boost=False, rtd3=False, fine=False, asleep=False):
    """nv_procfs_read_power of 580.178.04, with rm_get_power_info's values for this driver: RTD3 only when opted in
    ("Enabled (coarse-grained)", else "Not supported"), GC-OFF only in an idle sleep (else "Active"), s0ix_pm_enabled clear
    ("Disabled"), and Notebook Dynamic Boost reflecting ACPI \\_SB.NPCF presence."""
    supported = lambda b: "Supported" if b else "Not Supported"
    rtd3_str = "Enabled (fine-grained)" if fine else "Enabled (coarse-grained)" if rtd3 else "Not supported"
    return (
        "Runtime D3 status:          %s\n" % rtd3_str
        + "Video Memory:               %s\n\n" % ("Off" if asleep else "Active")
        + "GPU Hardware Support:\n"
        + " Video Memory Self Refresh: %s\n" % supported(gc6)
        + " Video Memory Off:          %s\n\n" % supported(gcoff)
        + "S0ix Power Management:\n"
        + " Platform Support:          %s\n" % supported(s0ix_platform)
        + " Status:                    %s\n\n" % "Disabled"
        + "Notebook Dynamic Boost:     %s\n" % supported(dynamic_boost)
    )


def idle(sleeps, blocked_by):
    return "\nIdle Sleeps:                %d\nIdle Sleep Blocked By:      %s\n" % (sleeps, blocked_by)


def extras(governor, transitions, seconds, cap, laptop_tgp="Disabled"):
    return (
        "\nIdle P-State Governor:      %s\n" % governor
        + "Idle P-State Transitions:   %d\n" % transitions
        + "Idle P-State Total Seconds: %d\n" % seconds
        + "Power Limit Override:       %s\n" % cap
        + "Laptop TGP Override:        %s\n" % laptop_tgp
    )


def function(source, name):
    match = re.search(rf"(?m)^[^\n;{{}}]*\b{name}\([^;\n]*\)\n\{{[\s\S]*?\n\}}", source)
    if match is None:
        raise AssertionError(f"{name} not found in {SOURCE.name}")
    return match.group()


class ProcfsPowerTest(unittest.TestCase):
    def test_power_matches_stock_then_nvdriver_lines(self):
        source = SOURCE.read_text()
        defines = "\n".join(
            re.findall(r"(?m)^#define (?:NV_RS_RMAPI_GCX_|NV_RS_LAPTOP_TGP_STATUS_)\w+ .*$", source)
        )
        self.assertEqual(defines.count("#define"), 12)
        program = "\n".join(
            [FIXTURE % {"defines": defines}] + [function(source, name) for name in FUNCTIONS] + [MAIN]
        )
        out = ROOT / "target/procfs-power"
        out.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=out) as work:
            src = Path(work) / "procfs-power.c"
            binary = Path(work) / "procfs-power"
            src.write_text(program)
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=gnu11", "-Wall", "-Wextra", "-Werror", src, "-o", binary],
                check=True,
            )
            shown = subprocess.run([binary], check=True, timeout=5, capture_output=True, text=True).stdout
        cases = shown.split("\x1e")[:-1]
        default = extras("disabled", 0, 0, "Default")
        running = extras("low-power", 7, 42, "35.250 W (35250 mW)")
        self.assertEqual(
            cases,
            [
                stock(False, False, False) + default,
                stock(True, True, True) + running,
                stock(False, True, False) + running,
                stock(False, False, False) + extras("active", 0, 0, "Default"),
                stock(True, False, False) + running,
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Armed (Default)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Armed (140000 mW target)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Applied (125000 mW, target 140000 mW)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Pending (150000 mW target)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Not Applied (status 0x40, target 150000 mW)"),
                stock(True, False, False, dynamic_boost=True)
                + extras(
                    "low-power",
                    7,
                    42,
                    "35.250 W (35250 mW)",
                    "Not Applied (status 0x40, target 150000 mW, active 125000 mW)",
                ),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Not Supported (status 0x56)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Yielded (External Limit, target 150000 mW)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Inactive (On Battery / Fail-Closed)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending (status 0x65)"),
                stock(True, False, False, dynamic_boost=True, rtd3=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending (status 0x65)"),
                stock(True, False, False, dynamic_boost=True, fine=True)
                + idle(0, "[CUDA program] [video memory in use]")
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending (status 0x65)"),
                stock(True, False, False, dynamic_boost=True, fine=True)
                + idle(0, "[runtime PM held] [recent use]")
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending (status 0x65)"),
                stock(True, False, False, dynamic_boost=True, fine=True, asleep=True)
                + idle(3, "nothing")
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending (status 0x65)"),
            ],
        )


if __name__ == "__main__":
    unittest.main()
