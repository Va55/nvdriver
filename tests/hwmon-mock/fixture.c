/* Host-fixture behavioral tests for kernel-open/nvidia/hwmon_adapter.c.
 * Exercises the freshness semantics of the corrected implementation
 * without a GPU or a loaded module: successful equal temperatures, first
 * and repeated acquisition errors, partial samples without temperature,
 * recovery, passive-mirror expiry, cold retry throttling, a concurrent
 * mirror publication racing a failed poll, and preservation of static
 * limit attributes.
 *
 * Build (host):  cc -std=gnu11 -Wall -Wextra -Werror -DNV_RS_GPL_HWMON -Itests/hwmon-mock tests/hwmon-mock/fixture.c -o hwmon-fixture
 * Run:           ./hwmon-fixture
 * The gate builds and runs it in tools/test_pci_bridge.sh.
 */
#include <stdio.h>

#include "linux/linux_mock.h"
#define NV_RS_PCI_HOST_FIXTURE
#include "../../kernel-open/nvidia/hwmon_adapter.c"

static struct hwmon_device_mock mock_hwmon;
static struct device mock_dev;
#if IS_ENABLED(CONFIG_HWMON)
struct nv_rs_pci {
    struct device *dev;
    bool removed;
};

struct device *nv_rs_pci_device(struct nv_rs_pci *pci)
{
    return pci ? pci->dev : NULL;
}

bool nv_rs_pci_is_removed(struct nv_rs_pci *pci)
{
    return !pci || pci->removed || pci_dev_is_disconnected(to_pci_dev(pci->dev));
}

static struct nv_rs_hwmon_sample mock_sample;
static int mock_poll_rc;
static int mock_poll_calls;
static int mock_poll_publishes;        /* fresh mirror temperature inside the poll */
static int mock_poll_publishes_limits; /* limits-only mirror inside the poll */
static int mock_poll_publishes_power;  /* power-only mirror inside the poll */
static int mock_fail_with_data;        /* failed poll still fills the sample */
static void (*mock_on_unregister)(void);
static void (*mock_on_poll)(void);
static int mock_register_err;
static const struct hwmon_chip_info *mock_registered_chip;

static int mock_rmapi_lock_calls;
static int mock_rmapi_lock_depth;

void nv_rs_rmapi_node_lock(void) { mock_rmapi_lock_calls++; mock_rmapi_lock_depth++; }
void nv_rs_rmapi_node_unlock(void) { assert(mock_rmapi_lock_depth > 0); mock_rmapi_lock_depth--; }

/* the built-in provider's RUSD session: a test changes it to model a relink */
static u32 mock_session;
u32 nv_rs_ga10x_hwmon_session(u32 gpu_id) { (void)gpu_id; return mock_session; }

int nv_rs_ga10x_hwmon_poll(u32 gpu_id, struct nv_rs_hwmon_sample *out)
{
    mock_poll_calls++;
    if (mock_on_poll)
        mock_on_poll();
    /* No artificial clock advance: publications made from inside the
     * poll happen in the same jiffy as the poll start, exercising the
     * per-channel publication-sequence ordering. */
    if (mock_poll_publishes) {
        struct nv_rs_hwmon_sample m;
        memset(&m, 0, sizeof(m));
        m.temp_mc = 42000;
        m.valid_mask = NV_RS_HWMON_VALID_TEMP;
        nv_rs_hwmon_update_sample(gpu_id, &m);
    }
    if (mock_poll_publishes_limits) {
        struct nv_rs_hwmon_sample m;
        memset(&m, 0, sizeof(m));
        m.power_cap_uw = 250000000u;
        m.valid_mask = NV_RS_HWMON_VALID_POWER_CAP;
        nv_rs_hwmon_update_sample(gpu_id, &m);
    }
    if (mock_poll_publishes_power) {
        struct nv_rs_hwmon_sample m;
        memset(&m, 0, sizeof(m));
        m.power_uw = 28000000u;
        m.valid_mask = NV_RS_HWMON_VALID_POWER;
        nv_rs_hwmon_update_sample(gpu_id, &m);
    }
    /* A failed acquisition carries no trustworthy sample data; the
     * fail-with-data flag models a broken provider that does. */
    if (mock_poll_rc == 0 || mock_fail_with_data)
        *out = mock_sample;
    return mock_poll_rc;
}

struct device *hwmon_device_register_with_info(struct device *dev, const char *name,
        const void *drvdata, const struct hwmon_chip_info *chip,
        const struct attribute_group *const *groups)
{
    (void)name; (void)groups;
    if (mock_register_err) {
        int err = mock_register_err;
        mock_register_err = 0;
        return ERR_PTR(err);
    }
    mock_registered_chip = chip;
    mock_hwmon.registered = 1;
    dev_set_drvdata(dev, (void *)drvdata);
    return (struct device *)&mock_hwmon;
}

void hwmon_device_unregister(struct device *hwmon)
{
    (void)hwmon;
    if (mock_on_unregister)
        mock_on_unregister();
    mock_hwmon.registered = 0;
}

static int read_temp_dev(struct device *dev, int channel, long *value)
{
    return nv_rs_hwmon_read(dev, hwmon_temp, hwmon_temp_input, channel, value);
}

static long read_temp_value(struct device *dev, int channel)
{
    long val = 0;
    int rc = read_temp_dev(dev, channel, &val);
    return rc ? rc : val;
}

static long read_temp(void)
{
    return read_temp_value(&mock_dev, 0);
}

static long read_power_channel(struct device *dev, u32 attr, int channel)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(dev, hwmon_power, attr, channel, &val);
    return rc ? rc : val;
}

static long read_board_power(struct device *dev, u32 attr)
{
    return read_power_channel(dev, attr, 0);
}

static long read_power(void)
{
    return read_board_power(&mock_dev, hwmon_power_average);
}

static long read_temp_limit(struct device *dev, u32 attr)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(dev, hwmon_temp, attr, 0, &val);
    return rc ? rc : val;
}

static long read_temp_max(void)
{
    return read_temp_limit(&mock_dev, hwmon_temp_max);
}

static long read_temp_crit(void)
{
    return read_temp_limit(&mock_dev, hwmon_temp_crit);
}

static long read_power_cap(void)
{
    return read_board_power(&mock_dev, hwmon_power_cap);
}

static int read_volt(struct device *dev, long *mv)
{
    return nv_rs_hwmon_read(dev, hwmon_in, hwmon_in_input, 0, mv);
}

static void sample_temp(int mc)
{
    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.temp_mc = mc;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP;
}

static void sample_power_only(void)
{
    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.power_uw = 28000000u;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_POWER;
}

static void reset_slot(void)
{
    memset(&mock_dev, 0, sizeof(mock_dev));
    mock_jiffies = 1000;
    mock_poll_rc = 0;
    mock_poll_calls = 0;
    mock_poll_publishes = 0;
    mock_poll_publishes_limits = 0;
    mock_poll_publishes_power = 0;
    mock_fail_with_data = 0;
    mock_on_unregister = NULL;
    mock_on_poll = NULL;
    mock_register_err = 0;
    mock_registered_chip = NULL;
    mock_before_spin_lock = NULL;
    mock_on_smp_rmb = NULL;
    mock_smp_rmb_skip = 0;
    mock_on_jiffies = NULL;
    mock_spin_lock_inits = 0;
    mock_rmapi_lock_calls = 0;
    mock_rmapi_lock_depth = 0;
    mock_set_hwmon_poll_ms(500);
    sample_temp(40000);
}

static int failures;

#define CHECK(cond, what)                                                     \
    do {                                                                      \
        if (cond) {                                                           \
            printf("PASS %s\n", what);                                        \
        } else {                                                              \
            printf("FAIL %s\n", what);                                        \
            failures++;                                                       \
        }                                                                     \
    } while (0)

static void test_successful_equal_temperatures(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 1) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "first successful acquisition");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "equal consecutive temperature stays valid");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_first_read_error_and_recovery(void)
{
    reset_slot();
    mock_poll_rc = -5;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 2) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "first failed poll reports -ENODATA immediately");
    mock_poll_rc = 0;
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "recovery after a failed poll");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_repeated_read_errors(void)
{
    reset_slot();
    mock_poll_rc = -5;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 3) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "first error");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "repeated error");
    mock_jiffies += 1000;
    CHECK(read_power() == -ENODATA, "other live channels invalidated too");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_partial_sample_without_temperature(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 4) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline temperature");
    mock_jiffies += 1000;
    sample_power_only();
    CHECK(read_power() == 28000000, "power from partial sample");
    CHECK(read_temp() == -ENODATA, "missing temperature invalidates the channel");
    mock_jiffies += 1000;
    sample_temp(41000);
    CHECK(read_temp() == 41000, "temperature recovers");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_invalidated_voltage_is_gone_at_once(void)
{
    struct nv_rs_hwmon_sample m;
    long volt = 0;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 6) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.volt_mv = 825;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_VOLT;
    nv_rs_hwmon_update_sample(6, &m);
    CHECK(read_volt(&mock_dev, &volt) == 0 && volt == 825, "published voltage");
    nv_rs_hwmon_invalidate_volt(6);
    CHECK(read_volt(&mock_dev, &volt) == -ENODATA, "invalidated voltage is gone without waiting");
    CHECK(read_temp() == 40000, "other channels stay");
    m.volt_mv = 718;
    nv_rs_hwmon_update_sample(6, &m);
    CHECK(read_volt(&mock_dev, &volt) == 0 && volt == 718, "a voltage published later shows");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_invalidated_memory_clock_is_gone_at_once(void)
{
    struct nv_rs_hwmon_sample m = {
        .mem_mhz = 5505,
        .volt_mv = 825,
        .valid_mask = NV_RS_HWMON_VALID_MEM_CLK | NV_RS_HWMON_VALID_VOLT,
    };
    char buf[32];
    long volt = 0;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 6) == 0, "register");
    nv_rs_hwmon_update_sample(6, &m);
    CHECK(mem_clock_mhz_show(&mock_dev, &dev_attr_mem_clock_mhz, buf) > 0 &&
          strcmp(buf, "5505\n") == 0, "published memory clock");
    nv_rs_hwmon_invalidate_mem_clk(6);
    CHECK(mem_clock_mhz_show(&mock_dev, &dev_attr_mem_clock_mhz, buf) == -ENODATA,
          "invalidated memory clock is gone without waiting");
    CHECK(read_volt(&mock_dev, &volt) == 0 && volt == 825, "the voltage stays");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_invalidated_temp_is_gone_at_once(void)
{
    struct nv_rs_hwmon_sample m = {
        .temp_mc = 65000,
        .volt_mv = 825,
        .valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_VOLT,
    };
    struct nv_rs_hwmon_sample zero_c = {
        .temp_mc = 0,
        .valid_mask = NV_RS_HWMON_VALID_TEMP,
    };
    struct nv_rs_hwmon_sample subzero_c = {
        .temp_mc = -12000,
        .valid_mask = NV_RS_HWMON_VALID_TEMP,
    };
    struct nv_rs_hwmon_sample volt_only = {
        .volt_mv = 900,
        .valid_mask = NV_RS_HWMON_VALID_VOLT,
    };
    long volt = 0;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 6) == 0, "register");
    nv_rs_hwmon_update_sample(6, &zero_c);
    CHECK(read_temp() == 0, "0 C publishes valid 0 mC");
    nv_rs_hwmon_update_sample(6, &subzero_c);
    CHECK(read_temp() == -12000, "-12 C publishes valid -12000 mC");
    nv_rs_hwmon_update_sample(6, &m);
    CHECK(read_temp() == 65000, "published temperature");
    nv_rs_hwmon_invalidate_temp(6);
    CHECK(read_temp() == -ENODATA, "invalidated temperature is gone without waiting");
    CHECK(read_volt(&mock_dev, &volt) == 0 && volt == 825, "unrelated voltage stays");
    nv_rs_hwmon_update_sample(6, &volt_only);
    CHECK(read_temp() == -ENODATA, "later non-temp update keeps invalidated temp -ENODATA");
    CHECK(read_volt(&mock_dev, &volt) == 0 && volt == 900, "later non-temp update refreshes voltage");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void invalidate_volt_during_poll(void)
{
    nv_rs_hwmon_invalidate_volt(7);
}

static void test_poll_does_not_restore_an_invalidated_voltage(void)
{
    long volt = 0;

    reset_slot();
    mock_sample.volt_mv = 825;
    mock_sample.valid_mask |= NV_RS_HWMON_VALID_VOLT;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 7) == 0, "register");
    mock_on_poll = invalidate_volt_during_poll;
    mock_jiffies += 1000;
    CHECK(read_volt(&mock_dev, &volt) == -ENODATA, "a poll in flight does not bring the voltage back");
    mock_on_poll = NULL;
    mock_jiffies += 1000;
    CHECK(read_volt(&mock_dev, &volt) == 0 && volt == 825, "the next poll does");
    mock_jiffies += 1000;
    sample_temp(41000);
    CHECK(read_volt(&mock_dev, &volt) == -ENODATA, "a poll without a voltage clears it");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_passive_mirror_expiry(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 5) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(5, &m);
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "mirror reading within the maximum age");
    mock_jiffies += 6000;
    CHECK(read_temp() == -ENODATA, "mirror reading expires past the maximum age");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_cold_retry_throttling(void)
{
    reset_slot();
    mock_poll_rc = -5;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 6) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "cold first failure");
    CHECK(mock_poll_calls == 1, "one attempt so far");
    CHECK(read_temp() == -ENODATA, "immediate retry is throttled");
    CHECK(mock_poll_calls == 1, "no new attempt inside the rate-limit window");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "retry after the window");
    CHECK(mock_poll_calls == 2, "attempt count advanced exactly once");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_concurrent_mirror_beats_failed_poll(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 7) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_publishes = 1;
    mock_poll_rc = -5;
    CHECK(read_temp() == 42000, "fresher mirror sample survives the failed poll");
    mock_poll_publishes = 0;
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_static_limits_survive_failures(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 8) == 0, "register");
    nv_rs_hwmon_set_limits(8, 250000, 90, 100);
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline temperature");
    mock_poll_rc = -5;
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "live temperature invalidated");
    CHECK(read_temp_max() == 90000, "static temp_max preserved");
    CHECK(read_temp_crit() == 100000, "static temp_crit preserved");
    CHECK(read_power_cap() == 250000000, "static power_cap preserved");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_limits_only_mirror_does_not_suppress_invalidation(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 9) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_publishes_limits = 1;
    mock_poll_rc = -5;
    CHECK(read_temp() == -ENODATA, "limits-only publication cannot suppress invalidation");
    CHECK(read_power_cap() == 250000000, "the limits publication itself landed");
    mock_poll_publishes_limits = 0;
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_temp1_label_selection(void)
{
    struct pci_dev mock_pci;
    const char *label = NULL;
    int rc;

    memset(&mock_pci, 0, sizeof(mock_pci));
    CHECK(strcmp(nv_rs_hwmon_label_for(PCI_VENDOR_ID_NVIDIA, 0x15f8),
                 "PH400 live TSENSE") == 0,
          "PH400 (Tesla P100 PCIe 16GB) gets its live-TSENSE label");
    CHECK(strcmp(nv_rs_hwmon_label_for(PCI_VENDOR_ID_NVIDIA, 0x25b2),
                 "nvdriver live TSENSE") == 0,
          "other NVIDIA boards get the generic label");
    CHECK(strcmp(nv_rs_hwmon_label_for(0x1234, 0x15f8),
                 "nvdriver live TSENSE") == 0,
          "a non-NVIDIA vendor never gets the PH400 label");
    CHECK(nv_rs_hwmon_label(&mock_dev) != NULL &&
          strcmp(nv_rs_hwmon_label(&mock_dev), "nvdriver live TSENSE") == 0,
          "a non-PCI device gets the generic label");
    mock_pci.vendor = PCI_VENDOR_ID_NVIDIA;
    mock_pci.device = 0x15f8;
    mock_pci.dev.is_pci = 1;
    mock_pci.dev.pci = &mock_pci;
    CHECK(strcmp(nv_rs_hwmon_label(&mock_pci.dev), "PH400 live TSENSE") == 0,
          "a PCI PH400 device resolves the PH400 label");
    mock_pci.device = 0x25b2;
    CHECK(strcmp(nv_rs_hwmon_label(&mock_pci.dev), "nvdriver live TSENSE") == 0,
          "a PCI non-PH400 device resolves the generic label");
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 30) == 0, "register");
    rc = nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_label, 0, &label);
    CHECK(rc == 0 && label && strcmp(label, "nvdriver live TSENSE") == 0,
          "read_string serves the registered slot label");
    rc = nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_input, 0, &label);
    CHECK(rc == -EOPNOTSUPP, "read_string refuses non-label attributes");
    rc = nv_rs_hwmon_read_string(&mock_dev, hwmon_power, hwmon_power_cap, 0, &label);
    CHECK(rc == -EOPNOTSUPP, "read_string refuses non-temperature types");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_temperature_age_is_independent_of_other_telemetry(void)
{
    struct nv_rs_hwmon_sample m;
    long volt = 0;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 10) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.volt_mv = 825;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_VOLT;
    nv_rs_hwmon_update_sample(10, &m);
    mock_jiffies += 1000;
    memset(&m, 0, sizeof(m));
    m.power_cap_uw = 250000000u;
    m.valid_mask = NV_RS_HWMON_VALID_POWER_CAP;
    nv_rs_hwmon_update_sample(10, &m);
    CHECK(read_temp() == 40000, "limits-only publication leaves temperature readable");
    CHECK(read_volt(&mock_dev, &volt) == 0 && volt == 825,
          "limits-only publication leaves the voltage readable");
    mock_jiffies += 1600;
    CHECK(read_temp() == -ENODATA, "temperature expired by its own age, bit still set");
    CHECK(read_volt(&mock_dev, &volt) == -ENODATA,
          "a voltage that later samples leave out expires too");
    CHECK(read_power_cap() == 250000000, "limits publication unaffected");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_unsupported_polling_keeps_bounded_mirror_and_recovers(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 11) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(11, &m);
    mock_poll_rc = -ENODEV;
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "recent mirror sample retained on ENODEV");
    CHECK(mock_poll_calls == 1, "one unsupported attempt");
    mock_jiffies += 500;
    CHECK(read_temp() == 40000, "mirror sample retained within its age bound");
    CHECK(mock_poll_calls == 2, "unsupported provider is retried, not latched");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "mirror expiry still applies without fresh publications");
    mock_poll_rc = 0;
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "recovery once the provider appears");
    CHECK(mock_poll_calls == 4, "active poll resumed");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_mark_polled_never_claims_temperature_freshness(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 12) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(12, &m);
    mock_jiffies += 300;
    nv_rs_hwmon_mark_polled(12);
    mock_jiffies += 2000;
    CHECK(read_temp() == -ENODATA, "mark_polled does not refresh temperature age");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_failed_poll_ignores_untrusted_sample_bits(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 13) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_rc = -5;
    mock_fail_with_data = 1;
    CHECK(read_temp() == -ENODATA, "untrusted bits on failure cannot keep temperature alive");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_mirror_is_incremental(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 14) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(14, &m);
    mock_jiffies += 500;
    memset(&m, 0, sizeof(m));
    m.power_uw = 28000000u;
    m.valid_mask = NV_RS_HWMON_VALID_POWER;
    nv_rs_hwmon_update_sample(14, &m);
    CHECK(read_temp() == 40000, "unrelated mirror update keeps temperature valid");
    CHECK(read_power() == 28000000, "the incremental power update landed");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_non_temp_mirror_does_not_block_poll_temperature(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 15) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_publishes_power = 1;
    CHECK(read_temp() == 40000, "power-only mirror cannot suppress the polled temperature");
    mock_poll_publishes_power = 0;
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_poll_stale_temp_does_not_overwrite_newer_mirror_temp(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 16) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_publishes = 1;   /* same-jiffy mirror temp 42000 during the poll */
    sample_temp(41000);        /* the poll result itself carries 41000 */
    CHECK(read_temp() == 42000, "same-jiffy mirror temperature wins over the poll result");
    mock_poll_publishes = 0;
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_static_limits_arrive_via_successful_polls(void)
{
    reset_slot();
    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.temp_mc = 40000;
    mock_sample.temp_max_mc = 90000;
    mock_sample.temp_crit_mc = 100000;
    mock_sample.power_cap_uw = 250000000u;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP |
                             NV_RS_HWMON_VALID_TEMP_MAX |
                             NV_RS_HWMON_VALID_TEMP_CRIT |
                             NV_RS_HWMON_VALID_POWER_CAP;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 17) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "live temperature from the poll");
    CHECK(read_temp_max() == 90000, "temp_max published by the poll provider");
    CHECK(read_temp_crit() == 100000, "temp_crit published by the poll provider");
    CHECK(read_power_cap() == 250000000, "power_cap published by the poll provider");
    mock_poll_rc = -5;
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "failed poll invalidates live data");
    CHECK(read_temp_max() == 90000, "static limits survive the failed poll");
    CHECK(read_power_cap() == 250000000, "power_cap survives the failed poll");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void sample_live_limits(void)
{
    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.temp_mc = 40000;
    mock_sample.power_cap_uw = 500000000u;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_POWER_CAP |
                             NV_RS_HWMON_VALID_LIMITS_LIVE;
}

/* Dates the sample's values: measured at measured_ms, served by the
 * source until measured_ms + ttl_ms (CLOCK_MONOTONIC; the mock's runs
 * with the jiffies, one per ms). */
static void sample_source_dated(unsigned long measured_ms, unsigned long ttl_ms)
{
    mock_sample.valid_mask |= NV_RS_HWMON_VALID_SOURCE_AGE;
    mock_sample.source_time_ms = (u32)measured_ms;
    mock_sample.source_deadline_ms = (u32)(measured_ms + ttl_ms);
}

/* The provider's poll takes 1 s before the adapter copies its sample. */
static void delay_poll_handoff(void)
{
    mock_jiffies += 1000;
}

/* A provider that dates its values (RUSD): served until the earlier of 2 s
 * after their measurement and the source's deadline, not after the copy,
 * so an old measurement copied late does not live longer. */
static void test_source_dated_values_expire_from_their_measurement(void)
{
    reset_slot();
    mock_jiffies = 10000;
    sample_live_limits();
    sample_source_dated(8500, 3000);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 40) == 0, "register");
    CHECK(read_temp() == 40000, "a value measured 1.5 s before the poll is served");
    mock_set_hwmon_poll_ms(0); /* passive: no further poll renews it */
    mock_jiffies += 499;
    CHECK(read_temp() == 40000, "served up to 2 s after its measurement");
    CHECK(read_power_cap() == 500000000, "live limit dated the same way");
    mock_jiffies += 1;
    CHECK(read_temp() == -ENODATA, "expires 2 s after its measurement, 0.5 s after the copy");
    CHECK(read_power_cap() == -ENODATA, "live limit expires with it");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* the source's deadline before the adapter's bound */
    reset_slot();
    mock_jiffies = 10000;
    sample_live_limits();
    sample_source_dated(9800, 1200);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 41) == 0, "register");
    CHECK(read_temp() == 40000, "served");
    mock_set_hwmon_poll_ms(0);
    mock_jiffies += 999;
    CHECK(read_temp() == 40000, "served before the source's deadline");
    CHECK(read_power_cap() == 500000000, "live limit served before the source's deadline");
    mock_jiffies += 1;
    CHECK(read_temp() == -ENODATA, "expires at the source's deadline (1.2 s after its measurement)");
    CHECK(read_power_cap() == -ENODATA, "live limit expires at the source's deadline");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

/* A relink of the GPU's RUSD buffer (or a GSP-RM teardown) starts another
 * session: a dated value read in an earlier one is not served, however
 * fresh, by a passive or rate-limited read either. */
static void test_source_dated_values_of_an_earlier_session_are_dropped(void)
{
    reset_slot();
    mock_jiffies = 10000;
    mock_session = 1;
    sample_live_limits();
    sample_source_dated(9900, 3000);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 43) == 0, "register");
    CHECK(read_temp() == 40000, "served in the session it was read in");
    CHECK(read_power_cap() == 500000000, "live limit served in its session");
    mock_set_hwmon_poll_ms(0); /* passive: nothing is read again */
    mock_session = 2;
    CHECK(read_temp() == -ENODATA, "a new session drops the value before its deadline");
    CHECK(read_power_cap() == -ENODATA, "and the live limits");
    mock_session = 1;
    CHECK(read_temp() == -ENODATA, "a dropped value stays dropped");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
    mock_session = 0;
}

/* The adapter copies the sample 1 s after the provider took it: the
 * values still expire from their measurement and the source's deadline,
 * not from the provider's poll or the copy. */
/* A live limit already past its deadline at the copy replaces nothing: a
 * static cap published before stays; a current measurement still replaces it. */
static void test_an_expired_live_limit_keeps_the_static_cap(void)
{
    reset_slot();
    mock_jiffies = 10000;
    sample_live_limits();
    sample_source_dated(9500, 1200);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 46) == 0, "register");
    nv_rs_hwmon_set_limits(46, 250000, 0, 0);
    mock_on_poll = delay_poll_handoff;
    CHECK(read_power_cap() == 250000000, "an expired live cap does not replace the static cap");
    mock_on_poll = NULL;
    sample_live_limits();
    sample_source_dated(mock_jiffies, 3000);
    mock_jiffies += 1000;
    CHECK(read_power_cap() == 500000000, "a current live cap replaces the static cap");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_source_dated_values_expire_despite_a_delayed_handoff(void)
{
    reset_slot();
    mock_jiffies = 10000;
    sample_live_limits();
    sample_source_dated(9500, 3000);
    mock_on_poll = delay_poll_handoff;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 42) == 0, "register");
    CHECK(read_temp() == 40000, "served after a delayed handoff");
    CHECK(mock_jiffies == 11000, "the handoff took 1 s");
    mock_on_poll = NULL;
    mock_set_hwmon_poll_ms(0);
    mock_jiffies += 499;
    CHECK(read_temp() == 40000, "served up to 2 s after its measurement");
    mock_jiffies += 1;
    CHECK(read_temp() == -ENODATA,
          "expires 2 s after its measurement, not 2 s after the poll began");
    CHECK(read_power_cap() == -ENODATA, "live limit expires with it");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* the source's deadline falls inside the adapter's bound */
    reset_slot();
    mock_jiffies = 10000;
    sample_live_limits();
    sample_source_dated(9500, 1800);
    mock_on_poll = delay_poll_handoff;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 43) == 0, "register");
    CHECK(read_temp() == 40000, "served after a delayed handoff");
    mock_on_poll = NULL;
    mock_set_hwmon_poll_ms(0);
    mock_jiffies += 299;
    CHECK(read_temp() == 40000, "served before the source's deadline");
    mock_jiffies += 1;
    CHECK(read_temp() == -ENODATA, "expires at the source's deadline whatever the handoff delay");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* a deadline already past at the copy is never served */
    reset_slot();
    mock_jiffies = 10000;
    sample_live_limits();
    sample_source_dated(9500, 1200);
    mock_on_poll = delay_poll_handoff;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 44) == 0, "register");
    CHECK(read_temp() == -ENODATA, "a sample past its deadline at the copy is not served");
    CHECK(read_power_cap() == -ENODATA, "nor its live limits");
    mock_on_poll = NULL;
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static struct nv_rs_hwmon_slot *slot_of(struct device *dev)
{
    return (struct nv_rs_hwmon_slot *)dev_get_drvdata(dev);
}

static void test_live_limits_expire_and_are_dropped_without_a_provider(void)
{
    reset_slot();
    sample_live_limits();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 18) == 0, "register");
    CHECK(read_power_cap() == 500000000, "live power_cap from the poll");
    /* passive: no further poll, so the live cap ages out */
    mock_set_hwmon_poll_ms(0);
    mock_jiffies += 2001;
    CHECK(read_power_cap() == -ENODATA, "live power_cap expires with the live age bound");
    mock_set_hwmon_poll_ms(500);
    mock_jiffies += 1000;
    CHECK(read_power_cap() == 500000000, "live power_cap served again after a poll");
    mock_poll_rc = -ENODEV;
    mock_jiffies += 1000;
    CHECK(read_power_cap() == -ENODATA, "provider gone: live power_cap dropped");
    mock_poll_rc = 0;
    mock_jiffies += 1000;
    CHECK(read_power_cap() == 500000000, "provider back: live power_cap served");
    mock_poll_rc = -5;
    mock_jiffies += 1000;
    CHECK(read_power_cap() == -ENODATA, "failed poll: live power_cap dropped");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* static limits are kept across -ENODEV */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 19) == 0, "register static");
    nv_rs_hwmon_set_limits(19, 250000, 90, 100);
    mock_poll_rc = -ENODEV;
    mock_jiffies += 5000;
    CHECK(read_power_cap() == 250000000, "static power_cap survives -ENODEV and age");
    CHECK(read_temp_max() == 90000, "static temp_max survives -ENODEV and age");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

/* A limit published statically (an accepted 0x2080_e61e cap through
 * nv_rs_hwmon_set_limits) on a live-limits provider's slot is not one the
 * provider measured: it has no live age bound and stays when the provider
 * goes away; the limits the provider measured keep both. */
static void test_static_limits_on_a_live_limits_slot_keep_no_age_bound(void)
{
    reset_slot();
    sample_live_limits();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 20) == 0, "register");
    CHECK(read_power_cap() == 500000000, "live power_cap from the poll");
    nv_rs_hwmon_set_limits(20, 250000, 90, 0);
    mock_set_hwmon_poll_ms(0);
    mock_jiffies += 2001;
    CHECK(read_power_cap() == 250000000, "static power_cap on a live-limits slot does not expire");
    CHECK(read_temp_max() == 90000, "static temp_max on a live-limits slot does not expire");
    mock_set_hwmon_poll_ms(500);
    mock_jiffies += 1000;
    CHECK(read_power_cap() == 500000000, "the provider's next measurement replaces the static cap");
    mock_poll_rc = -ENODEV;
    mock_jiffies += 1000;
    CHECK(read_power_cap() == -ENODATA, "provider gone: the cap it measured is dropped");
    CHECK(read_temp_max() == 90000, "provider gone: the static temp_max stays");
    mock_poll_rc = 0;
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_live_limits_provider_is_observed_between_reads(void)
{
    struct nv_rs_hwmon_slot *slot;
    int calls;

    reset_slot();
    sample_live_limits();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 20) == 0, "register");
    slot = slot_of(&mock_dev);
    CHECK(read_temp() == 40000, "first read polls");
    CHECK(slot->observe_work.pending && slot->observe_work.delay == msecs_to_jiffies(500),
          "live-limits provider arms the observer at the poll interval");
    calls = mock_poll_calls;
    mock_jiffies += 500;
    mock_run_delayed_work(&slot->observe_work);
    CHECK(mock_poll_calls == calls + 1, "observer polls without a reader");
    CHECK(slot->observe_work.pending, "observer re-arms while the provider is live");
    mock_poll_rc = -ENODEV;
    mock_jiffies += 500;
    mock_run_delayed_work(&slot->observe_work);
    CHECK(!slot->observe_work.pending && !slot->observing, "observer stops without a provider");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* a poll interval above the RUSD age bound does not slow the observer */
    reset_slot();
    sample_live_limits();
    mock_set_hwmon_poll_ms(5000);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 23) == 0, "register slow");
    slot = slot_of(&mock_dev);
    CHECK(read_temp() == 40000, "first read polls (slow interval)");
    CHECK(slot->observe_work.pending &&
              slot->observe_work.delay == msecs_to_jiffies(NV_RS_HWMON_OBSERVE_MAX_MS),
          "observer period is capped below the age bound");
    calls = mock_poll_calls;
    mock_jiffies += NV_RS_HWMON_OBSERVE_MAX_MS;
    mock_run_delayed_work(&slot->observe_work);
    CHECK(mock_poll_calls == calls + 1, "observer polls at its own period, not hwmon_poll_ms");
    CHECK(read_temp() == 40000, "slow-interval reader is served from the observer's poll");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* a static provider is never observed */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 21) == 0, "register static");
    CHECK(read_temp() == 40000, "static provider read");
    CHECK(!slot_of(&mock_dev)->observe_work.pending, "static provider not observed");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* unregister cancels a pending observer */
    reset_slot();
    sample_live_limits();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 22) == 0, "register again");
    slot = slot_of(&mock_dev);
    CHECK(read_temp() == 40000, "read arms");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    CHECK(!slot->observe_work.pending, "unregister cancels the observer");
}

/* A read that finds the live limits expired stops serving them but keeps
 * the provider live: its observer keeps polling, even when it runs before
 * its period while the read path's refresh is rate-limited, and the next
 * observer poll serves the limits again. Only a failed poll or a missing
 * provider ends the provider state. */
static void test_expired_live_limits_keep_the_provider_observed(void)
{
    struct nv_rs_hwmon_slot *slot;
    int calls;

    reset_slot();
    mock_set_hwmon_poll_ms(5000);
    mock_jiffies = 10000;
    sample_live_limits();
    sample_source_dated(8400, 3000);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 45) == 0, "register");
    slot = slot_of(&mock_dev);
    CHECK(read_power_cap() == 500000000, "a cap measured 1.6 s before the poll is served");
    CHECK(slot->observe_work.pending, "observer armed");
    calls = mock_poll_calls;
    mock_jiffies += 400;
    CHECK(read_power_cap() == -ENODATA, "the cap expires 2 s after its measurement");
    CHECK(mock_poll_calls == calls, "the read's refresh is rate-limited");
    CHECK(slot->limits_live, "expiry keeps the provider live");
    CHECK(read_power_cap() == -ENODATA, "the expired cap stays invalid");
    /* the observer runs early: rate-limited, it still re-arms */
    mock_run_delayed_work(&slot->observe_work);
    CHECK(mock_poll_calls == calls, "an early observer run does not poll");
    CHECK(slot->observe_work.pending && slot->observing, "the observer re-arms after the expiry");
    /* its next period polls a fresh measurement */
    sample_source_dated(10450, 3000);
    mock_jiffies += 100;
    mock_run_delayed_work(&slot->observe_work);
    CHECK(mock_poll_calls == calls + 1, "the observer polls at its period");
    CHECK(read_power_cap() == 500000000, "the next observer poll serves the cap again");
    /* a failed poll still ends the provider state */
    mock_poll_rc = -5;
    mock_jiffies += 500;
    mock_run_delayed_work(&slot->observe_work);
    CHECK(!slot->limits_live && !slot->observing, "a failed poll ends the provider state");
    CHECK(read_power_cap() == -ENODATA, "no cap after the failed poll");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

/* Drive the default observer period even when the queue is empty, counting
 * callbacks separately from provider calls (the final idle tick only stops). */
static int mock_observer_tick(struct nv_rs_hwmon_slot *slot)
{
    mock_jiffies += 500;
    if (!slot->observe_work.pending)
        return 0;
    mock_run_delayed_work(&slot->observe_work);
    return 1;
}

static int mock_observer_wakeups(struct nv_rs_hwmon_slot *slot, int ticks)
{
    int wakeups = 0;

    while (ticks-- > 0)
        wakeups += mock_observer_tick(slot);
    return wakeups;
}

static void test_observer_quiesces_and_resumes_after_limit_reads(void)
{
    struct nv_rs_hwmon_slot *slot;
    int active = 0, idle, settled, calls;

    reset_slot();
    sample_live_limits();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 47) == 0, "register idle observer slot");
    slot = slot_of(&mock_dev);
    CHECK(mock_observer_wakeups(slot, 12) == 0 && mock_poll_calls == 0,
          "registration without readers queues no work");
    CHECK(read_power_cap() == 500000000, "a limits-only read starts the live observer");
    for (int i = 0; i < 12; i++) {
        active += mock_observer_tick(slot);
        if (i % 2 == 1)
            assert(read_power_cap() == 500000000);
    }
    CHECK(active == 12 && mock_poll_calls == active + 1,
          "limits-only reads keep every active observer tick polling");

    calls = mock_poll_calls;
    idle = mock_observer_wakeups(slot, 12);
    CHECK(idle == 10 && mock_poll_calls == calls + 9,
          "at five seconds the final observer callback stops without polling");
    settled = mock_observer_wakeups(slot, 12);
    CHECK(settled == 0 && !slot->observe_work.pending && !slot->observing,
          "six seconds with no reader after quiescing have zero wakeups");
    printf("observer wakeups over 6 s windows: active=%d idle_transition=%d idle_settled=%d\n",
           active, idle, settled);

    mock_set_hwmon_poll_ms(60000);
    calls = mock_poll_calls;
    CHECK(read_power_cap() == -ENODATA && read_temp() == -ENODATA,
          "rapid returning reads cannot serve expired data during throttling");
    CHECK(mock_poll_calls == calls && slot->observe_work.pending && slot->observing,
          "a throttled read re-arms the known live provider");
    mock_sample.temp_mc = 47000;
    sample_source_dated(mock_jiffies - 2500, 1000);
    CHECK(mock_observer_tick(slot) == 1, "returning reader restarts periodic work");
    CHECK(read_temp() == -ENODATA && read_power_cap() == -ENODATA,
          "resumed observer cannot republish an expired source sample");
    sample_source_dated(mock_jiffies, 3000);
    CHECK(mock_observer_tick(slot) == 1 && read_temp() == 47000 && read_power_cap() == 500000000,
          "next fresh acquisition restores telemetry and limits");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_observer_poll_disable_and_device_rebind(void)
{
    struct nv_rs_hwmon_slot *slot;
    int calls;

    reset_slot();
    sample_live_limits();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 48) == 0, "register passive slot");
    slot = slot_of(&mock_dev);
    nv_rs_hwmon_update_sample(48, &mock_sample);
    CHECK(read_temp() == 40000 && read_power_cap() == 500000000,
          "passive mirror and static limits are readable with polling disabled");
    CHECK(mock_observer_wakeups(slot, 12) == 0 && mock_poll_calls == 0,
          "passive mode never arms the observer");
    CHECK(read_temp() == -ENODATA && read_power_cap() == 500000000,
          "the passive reading expires while the static cap stays valid");

    mock_set_hwmon_poll_ms(500);
    CHECK(read_temp() == 40000 && slot->observe_work.pending, "a read arms polling again");
    mock_set_hwmon_poll_ms(0);
    calls = mock_poll_calls;
    CHECK(mock_observer_wakeups(slot, 12) == 1 && mock_poll_calls == calls && !slot->observing,
          "disabling polling retires already queued work without a provider call");

    mock_set_hwmon_poll_ms(500);
    CHECK(read_temp() == 40000 && slot->observe_work.pending, "the next enabled read restarts work");
    mock_poll_rc = -ENODEV;
    CHECK(mock_observer_wakeups(slot, 12) == 1 && !slot->observing && !slot->limits_live,
          "a missing provider stops observation");
    CHECK(read_power_cap() == -ENODATA, "the lost provider's cap is unavailable");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 48) == 0 && slot_of(&mock_dev) == slot,
          "rebind the same GPU into the drained observer slot");
    CHECK(read_temp() == -ENODATA && mock_observer_wakeups(slot, 12) == 0,
          "rebind inherits neither a stale sample nor queued work");
    mock_poll_rc = 0;
    mock_sample.temp_mc = 49000;
    CHECK(read_temp() == 49000 && slot->observe_work.pending,
          "a read after provider recovery restarts work with the new sample");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_long_poll_interval_honors_request_and_exposes_expiry(void)
{
    reset_slot();
    mock_set_hwmon_poll_ms(60000);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 18) == 0, "register");
    mock_jiffies += 61000;
    CHECK(read_temp() == 40000, "baseline acquisition after the cold-start window");
    CHECK(mock_poll_calls == 1, "one poll");
    mock_jiffies += 3000;
    CHECK(read_temp() == -ENODATA, "expired cache reports -ENODATA inside a long window");
    CHECK(mock_poll_calls == 1, "requested minimum interval is honored, not clamped");
    mock_jiffies += 58000;
    CHECK(read_temp() == 40000, "next eligible poll refreshes");
    CHECK(mock_poll_calls == 2, "poll advanced after the configured window");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_intermediate_poll_interval_returns_enodata_then_recovers(void)
{
    reset_slot();
    mock_set_hwmon_poll_ms(1000);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 19) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "acquisition");
    mock_jiffies += 500;
    CHECK(read_temp() == 40000, "fresh inside the interval and the age bound");
    CHECK(mock_poll_calls == 1, "no poll inside the requested window");
    mock_jiffies += 2000;
    CHECK(read_temp() == 40000, "expiry triggers a poll at the next eligible read");
    CHECK(mock_poll_calls == 2, "poll advanced exactly once");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_default_interval_never_starves_a_healthy_provider(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 19) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "first acquisition");
    CHECK(mock_poll_calls == 1, "one poll so far");
    mock_jiffies += 400;
    CHECK(read_temp() == 40000, "reading inside the poll window stays valid");
    CHECK(mock_poll_calls == 1, "no poll inside the rate-limit window");
    mock_jiffies += 200;
    CHECK(read_temp() == 40000, "next window re-polls and stays fresh");
    CHECK(mock_poll_calls == 2, "poll advanced exactly once");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_cold_start_acquires_immediately(void)
{
    reset_slot();
    mock_jiffies = 100; /* before the poll interval elapses since boot */
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 20) == 0, "register");
    CHECK(read_temp() == 40000, "first read acquires immediately, no sentinel throttle");
    CHECK(mock_poll_calls == 1, "exactly one poll");
    CHECK(read_temp() == 40000, "fresh reading served");
    CHECK(mock_poll_calls == 1, "no second poll inside the window");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_stale_and_dormant_channels_never_serve_beyond_the_bound(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 20) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(20, &m);
    mock_jiffies += 100;
    CHECK(read_temp() == 40000, "fresh reading");
    mock_jiffies += 4000;
    CHECK(read_temp() == -ENODATA, "observed expiry invalidates the channel");
    mock_jiffies += 9223372036854775808UL; /* a huge dormant offset */
    CHECK(read_temp() == -ENODATA, "cleared channel cannot revive after a dormant period");
    nv_rs_hwmon_update_sample(20, &m);
    CHECK(read_temp() == 40000, "a new publication restores the channel");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static long drain_read_rc;
static u32 drain_seen_gpu_id;

static void drain_probe_callback(void)
{
    const struct nv_rs_hwmon_slot *slot = dev_get_drvdata(&mock_dev);
    struct nv_rs_hwmon_sample m;

    drain_seen_gpu_id = slot ? READ_ONCE(slot->gpu_id) : 0;
    /* Concurrent sysfs read during hwmon_device_unregister() must skip polling. */
    drain_read_rc = read_temp();
    /* Concurrent mirror publication must also ignore removing slots. */
    memset(&m, 0, sizeof(m));
    m.temp_mc = 45000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(21, &m);
    /* Dispatch queued work after removing is published, before cancel_sync. */
    mock_observer_tick(slot_of(&mock_dev));
}

static void test_unregister_drain_skips_poll_and_keeps_gpu_id(void)
{
    const struct nv_rs_hwmon_slot *slot;

    reset_slot();
    sample_live_limits();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 21) == 0, "register drain slot");
    slot = dev_get_drvdata(&mock_dev);
    CHECK(read_temp() == 40000 && slot->observe_work.pending, "observer queued before teardown");
    drain_read_rc = 0;
    drain_seen_gpu_id = 0;
    mock_on_unregister = drain_probe_callback;
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_on_unregister = NULL;

    CHECK(drain_seen_gpu_id == 21, "gpu_id stays non-zero until hwmon_device_unregister finishes");
    CHECK(mock_poll_calls == 1 && !slot->observing && !slot->observe_work.pending,
          "the read and dispatched observer during unregister neither poll nor re-arm");
    CHECK(drain_read_rc == -ENODATA, "removing slot read returns -ENODATA without stale data");
    CHECK(slot->gpu_id == 0 && !slot->in_use, "slot released cleanly after unregister drain");
}

static void mark_removing_during_poll(void)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(&mock_dev);

    if (slot)
        WRITE_ONCE(slot->removing, true);
}

static void test_removal_during_failing_poll_returns_enodata(void)
{
    struct nv_rs_hwmon_slot *slot;

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 22) == 0, "register mid-poll slot");
    slot = dev_get_drvdata(&mock_dev);
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "initial cached reading valid");

    mock_jiffies += 600;
    mock_poll_rc = -5;
    mock_on_poll = mark_removing_during_poll;
    CHECK(read_temp() == -ENODATA, "failing poll during removal returns -ENODATA");
    mock_on_poll = NULL;
    CHECK((atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_TEMP) == 0,
          "failing poll during removal invalidates valid_mask");
    WRITE_ONCE(slot->removing, false);
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

struct mock_custom_ctx {
    u32 expected_magic;
    int rc;
    int calls;
    u32 gpc_mhz;
    int publish_mirror_gpc;
    int mark_removing;
    struct nv_rs_hwmon_slot *slot;
};

static int mock_custom_poll_fn(void *cookie, struct nv_rs_hwmon_sample *out)
{
    struct mock_custom_ctx *ctx = (struct mock_custom_ctx *)cookie;

    assert(ctx && ctx->expected_magic == 0x564f4c54U);
    assert(mock_rmapi_lock_depth == 0);
    ctx->calls++;
    if (ctx->mark_removing && ctx->slot)
        WRITE_ONCE(ctx->slot->removing, true);
    if (ctx->publish_mirror_gpc) {
        struct nv_rs_hwmon_sample m;
        memset(&m, 0, sizeof(m));
        m.gpc_mhz = 905;
        m.valid_mask = NV_RS_HWMON_VALID_GPC_CLK;
        nv_rs_hwmon_update_sample(23, &m);
    }
    if (ctx->rc != 0)
        return ctx->rc;
    memset(out, 0, sizeof(*out));
    out->gpc_mhz = ctx->gpc_mhz;
    out->temp_max_mc = 95000;
    out->temp_crit_mc = 105000;
    out->power_cap_uw = 15000000ULL;
    out->valid_mask = NV_RS_HWMON_VALID_GPC_CLK |
                      NV_RS_HWMON_VALID_TEMP_MAX |
                      NV_RS_HWMON_VALID_TEMP_CRIT |
                      NV_RS_HWMON_VALID_POWER_CAP;
    return 0;
}

static long read_gpc_clock_mhz(struct device *dev)
{
    char buf[64];
    ssize_t rc = gpc_clock_mhz_show(dev, &dev_attr_gpc_clock_mhz, buf);
    long v = 0;
    int i = 0;

    if (rc < 0)
        return (long)rc;
    while (buf[i] >= '0' && buf[i] <= '9') {
        v = v * 10 + (buf[i] - '0');
        i++;
    }
    return v;
}

static void test_custom_poll_callback_live_gpc_clock(void)
{
    struct mock_custom_ctx ctx;
    struct nv_rs_hwmon_slot *slot;
    struct nv_rs_hwmon_sample m;

    reset_slot();
    memset(&ctx, 0, sizeof(ctx));
    ctx.expected_magic = 0x564f4c54U;
    ctx.rc = 0;
    ctx.gpc_mhz = 675;

    CHECK(nv_rs_hwmon_register_dev_poll(&mock_dev, 23, mock_custom_poll_fn, &ctx) == 0,
          "register_dev_poll with custom callback");
    slot = dev_get_drvdata(&mock_dev);
    ctx.slot = slot;
    CHECK(slot && slot->poll_fn == mock_custom_poll_fn && slot->poll_cookie == &ctx,
          "slot stores poll_fn and poll_cookie before sysfs reads");

    mock_jiffies += 1000;
    CHECK(read_gpc_clock_mhz(&mock_dev) == 675, "custom poll_fn serves live gpc_clock_mhz");
    CHECK(mock_rmapi_lock_calls == 0 && mock_poll_calls == 0,
          "custom poll_fn bypasses rmapi_node_lock and ga10x poll");
    CHECK(read_temp_max() == 95000, "custom poll_fn populates temp_max");
    CHECK(read_temp_crit() == 105000, "custom poll_fn populates temp_crit");
    CHECK(read_power_cap() == 15000000, "custom poll_fn populates power_cap");
    CHECK(read_temp() == -ENODATA, "unpopulated live temp channel stays -ENODATA");
    CHECK(ctx.calls == 1, "one custom poll inside rate-limit window");

    /* Rate-limit skips second poll within 500 ms, then updates on next window. */
    mock_jiffies += 200;
    ctx.gpc_mhz = 1377;
    CHECK(read_gpc_clock_mhz(&mock_dev) == 675 && ctx.calls == 1, "cached inside rate-limit window");
    mock_jiffies += 400;
    CHECK(read_gpc_clock_mhz(&mock_dev) == 1377 && ctx.calls == 2, "refreshes after rate-limit window");

    /* -ENODATA invalidates gpc_clock_mhz while preserving static limits. */
    mock_jiffies += 600;
    ctx.rc = -ENODATA;
    CHECK(read_gpc_clock_mhz(&mock_dev) == -ENODATA, "-ENODATA invalidates live gpc_clock_mhz");
    CHECK(read_temp_max() == 95000 && read_power_cap() == 15000000,
          "static limits preserved across -ENODATA");

    /* -ENODEV preserves recent mirror publication within its age bound. */
    memset(&m, 0, sizeof(m));
    m.gpc_mhz = 828;
    m.valid_mask = NV_RS_HWMON_VALID_GPC_CLK;
    nv_rs_hwmon_update_sample(23, &m);
    mock_jiffies += 600;
    ctx.rc = -ENODEV;
    CHECK(read_gpc_clock_mhz(&mock_dev) == 828, "-ENODEV retains recent mirror sample");

    /* Concurrent same-jiffy mirror publication beats failing custom poll. */
    mock_jiffies += 600;
    ctx.rc = -5;
    ctx.publish_mirror_gpc = 1;
    CHECK(read_gpc_clock_mhz(&mock_dev) == 905, "same-jiffy mirror beats failing custom poll");
    ctx.publish_mirror_gpc = 0;

    /* Removal during failing custom poll invalidates live mask and returns -ENODATA. */
    mock_jiffies += 600;
    ctx.rc = -5;
    ctx.mark_removing = 1;
    CHECK(read_gpc_clock_mhz(&mock_dev) == -ENODATA, "removal during failing custom poll returns -ENODATA");
    CHECK((atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_GPC_CLK) == 0,
          "removal during failing custom poll invalidates valid_mask");
    ctx.mark_removing = 0;
    WRITE_ONCE(slot->removing, false);

    nv_rs_hwmon_unregister_dev(&mock_dev);
    CHECK(slot->poll_fn == NULL && slot->poll_cookie == NULL && !slot->in_use,
          "unregister drains poll_lock and clears poll_fn/poll_cookie before freeing slot");
}

static long read_temp_ch(int channel)
{
    return read_temp_value(&mock_dev, channel);
}

static void test_hotspot_and_vram_temp_channels(void)
{
    const char *label = NULL;
    long v = 0;
    struct nv_rs_hwmon_sample m;

    CHECK(sizeof(struct nv_rs_hwmon_sample) == 128, "nv_rs_hwmon_sample is 128 bytes");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_input, 1) == 0444,
          "temp2_input is visible");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_label, 1) == 0444,
          "temp2_label is visible");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_max, 1) == 0,
          "temp2_max stays hidden");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_input, 2) == 0444,
          "temp3_input is visible");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_label, 2) == 0444,
          "temp3_label is visible");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_input, 3) == 0,
          "temp4_input stays hidden");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_power, hwmon_power_average, 1) == 0,
          "power2 stays hidden");

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 31) == 0, "register hotspot/mem slot");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_label, 1, &label) == 0 &&
          strcmp(label, "hotspot") == 0,
          "temp2_label is hotspot");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_label, 2, &label) == 0 &&
          strcmp(label, "mem") == 0,
          "temp3_label is mem");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_label, 3, &label) == -EOPNOTSUPP,
          "temp4_label refused");

    /* Single poll serves edge, hotspot, and VRAM junction together. */
    mock_sample.temp_mc = 64500;
    mock_sample.temp_hotspot_mc = 79250;
    mock_sample.temp_mem_mc = 86000;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP |
                             NV_RS_HWMON_VALID_TEMP_HOTSPOT |
                             NV_RS_HWMON_VALID_TEMP_MEM;
    mock_poll_rc = 0;
    CHECK(read_temp_ch(0) == 64500, "temp1_input serves edge temp");
    CHECK(read_temp_ch(1) == 79250, "temp2_input serves hotspot temp");
    CHECK(read_temp_ch(2) == 86000, "temp3_input serves mem junction temp");
    CHECK(mock_poll_calls == 1, "all three temp channels served from one poll");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_temp, hwmon_temp_max, 1, &v) == -EOPNOTSUPP,
          "temp2_max read returns -EOPNOTSUPP");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_temp, hwmon_temp_input, 3, &v) == -EINVAL,
          "temp4_input read returns -EINVAL");

    /* Partial poll without VRAM channel invalidates temp3 while keeping edge/hotspot. */
    mock_jiffies += 600;
    mock_sample.temp_mc = 66000;
    mock_sample.temp_hotspot_mc = 81000;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_TEMP_HOTSPOT;
    CHECK(read_temp_ch(0) == 66000, "edge updates on partial poll");
    CHECK(read_temp_ch(1) == 81000, "hotspot updates on partial poll");
    CHECK(read_temp_ch(2) == -ENODATA, "absent mem sensor returns -ENODATA");

    /* Passive mirror mode (hwmon_poll_ms=0): temp2 and temp3 expire independently. */
    mock_set_hwmon_poll_ms(0);
    memset(&m, 0, sizeof(m));
    m.temp_hotspot_mc = 77000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP_HOTSPOT;
    nv_rs_hwmon_update_sample(31, &m);
    mock_jiffies += 1500;
    memset(&m, 0, sizeof(m));
    m.temp_mem_mc = 84000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP_MEM;
    nv_rs_hwmon_update_sample(31, &m);
    mock_jiffies += 1000; /* hotspot age=2500ms (expired), mem age=1000ms (fresh) */
    CHECK(read_temp_ch(1) == -ENODATA, "expired mirror hotspot returns -ENODATA");
    CHECK(read_temp_ch(2) == 84000, "fresher mirror mem remains valid");

    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static struct pci_dev init_pci_dev(struct pci_bus *bus, unsigned int devfn, u16 device)
{
    return (struct pci_dev){ .bus = bus, .devfn = devfn, .dev.is_pci = 1,
                             .vendor = PCI_VENDOR_ID_NVIDIA, .device = device };
}

static long read_hbm(struct pci_dev *pdev)
{
    return read_temp_value(&pdev->dev, 2);
}

static void start_hwmon_worker(struct device *dev)
{
    nv_rs_hwmon_worker_session_open(dev);
    nv_rs_hwmon_worker_ready(dev);
}

static void publish_worker_sample(u32 gpu_id, enum nv_rs_hwmon_worker_channel channel,
                                  u64 acquired, bool valid, s64 value)
{
    u64 id = nv_rs_hwmon_worker_begin(gpu_id, channel);

    nv_rs_hwmon_worker_update(gpu_id, channel, id, acquired, valid, value);
}

static void check_fan_channels(struct device *dev, long pwm, long rpm)
{
    long value;
    int rc = nv_rs_hwmon_read(dev, hwmon_pwm, hwmon_pwm_input, 0, &value);

    CHECK(pwm < 0 ? rc == pwm : rc == 0 && value == pwm, "pwm1 value or errno");
    rc = nv_rs_hwmon_read(dev, hwmon_fan, hwmon_fan_input, 0, &value);
    CHECK(rpm < 0 ? rc == rpm : rc == 0 && value == rpm, "fan1_input value or errno");
}

static void test_gv100_worker_startup(void)
{
    struct pci_bus bus = { .number = 1 };
    struct pci_dev quadro = init_pci_dev(&bus, 0, 0x1dba);
    struct device *dev = &quadro.dev;
    u32 gpu_id = nv_rs_pci_dev_id32(&quadro);
    u64 acquired;

    dev->pci = &quadro;
    reset_slot();
    mock_set_hwmon_poll_ms(100);
    mock_jiffies = 10;
    CHECK(nv_rs_hwmon_register(&quadro) == 0, "register PCIe GV100 startup sensors");

    nv_rs_hwmon_worker_session_open(dev);
    acquired = ktime_get_ns();
    publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_DIE, acquired, true, 45031);
    publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_HOTSPOT, acquired, true, 57031);
    publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_HBM, acquired, true, 64);
    publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_POWER, acquired, true, 42000);
    for (u32 rail = 0; rail < ARRAY_SIZE(nv_rs_hwmon_pcie_rails); rail++)
        publish_worker_sample(gpu_id, nv_rs_hwmon_pcie_rails[rail].worker, acquired, true, 12000 + rail);
    CHECK(!nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM) &&
          read_temp_value(dev, 0) == -ENODATA && read_temp_value(dev, 1) == -ENODATA &&
          read_hbm(&quadro) == -ENODATA &&
          read_board_power(dev, hwmon_power_input) == -ENODATA &&
          read_power_channel(dev, hwmon_power_input, 1) == -ENODATA &&
          read_power_channel(dev, hwmon_power_input, 2) == -ENODATA,
          "startup samples stay hidden until readiness");

    mock_jiffies += 50;
    nv_rs_hwmon_worker_ready(dev);
    CHECK(read_temp_value(dev, 0) == 45031 && read_temp_value(dev, 1) == 57031 &&
          read_hbm(&quadro) == 64000 && read_board_power(dev, hwmon_power_input) == 42000000 &&
          read_power_channel(dev, hwmon_power_input, 1) == 12000000 &&
          read_power_channel(dev, hwmon_power_input, 2) == 12001000,
          "readiness exposes all six startup samples without a worker tick");
    mock_jiffies += 1949;
    CHECK(read_hbm(&quadro) == 64000 && read_temp_value(dev, 0) == 45031 &&
          read_board_power(dev, hwmon_power_input) == 42000000,
          "worker samples are fresh at 1999 ms with hwmon_poll_ms=100");
    mock_jiffies++;
    CHECK(read_hbm(&quadro) == -ENODATA && read_temp_value(dev, 0) == -ENODATA &&
          read_board_power(dev, hwmon_power_input) == -ENODATA,
          "worker samples expire 2000 ms after acquisition, independent of readiness or polling");

    nv_rs_hwmon_update_fan(gpu_id, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 85, 1600);
    check_fan_channels(dev, 85, 1600);
    acquired = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_HBM);
    nv_rs_hwmon_worker_stop(dev);
    check_fan_channels(dev, -ENODATA, -ENODATA);
    nv_rs_hwmon_worker_ready(dev);
    nv_rs_hwmon_update_fan(gpu_id, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 85, 1600);
    nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_HBM, acquired, ktime_get_ns(), true, 65);
    check_fan_channels(dev, -ENODATA, -ENODATA);
    CHECK(nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_HBM) == 0 && read_hbm(&quadro) == -ENODATA,
          "late readiness and completions cannot republish retired worker samples");
    nv_rs_hwmon_unregister(&quadro);
    mock_set_hwmon_poll_ms(500);
}

static struct pci_dev *hbm_racing_binding;
static u64 hbm_drain_acquisition;

static void restart_hbm_during_completion(void)
{
    nv_rs_hwmon_worker_stop(&hbm_racing_binding->dev);
    start_hwmon_worker(&hbm_racing_binding->dev);
}

static void test_hbm_drain_callback(void)
{
    u32 gpu_id = nv_rs_pci_dev_id32(hbm_racing_binding);

    nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_HBM, hbm_drain_acquisition, ktime_get_ns(), true, 91);
    CHECK(!nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_HBM) && read_hbm(hbm_racing_binding) == -ENODATA,
          "readers and completions see no HBM data while removal drains callbacks");
}

static void test_gv100_worker_hbm(void)
{
    const struct nv_rs_hwmon_sample mirror = {
        .valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_TEMP_MEM,
        .temp_mc = 49000,
        .temp_mem_mc = 99000,
    };
    struct pci_bus bus = { .number = 1 };
    struct pci_dev quadro = init_pci_dev(&bus, 0, 0x1dba);
    struct pci_dev replacement = quadro;
    struct pci_dev tesla = init_pci_dev(&bus, 8, 0x1db4);
    struct pci_dev sxm = init_pci_dev(&bus, 16, 0x1db5);
    u32 a = nv_rs_pci_dev_id32(&quadro), b = nv_rs_pci_dev_id32(&tesla);
    u32 c = nv_rs_pci_dev_id32(&sxm);
    const unsigned int intervals[] = { 0, 500 };
    size_t i;

    quadro.dev.pci = &quadro;
    replacement.dev.pci = &replacement;
    tesla.dev.pci = &tesla;
    sxm.dev.pci = &sxm;
    for (i = 0; i < sizeof(intervals) / sizeof(intervals[0]); i++) {
        u64 sample_a, sample_b, delayed, acquired;

        reset_slot();
        mock_set_hwmon_poll_ms(intervals[i]);
        mock_jiffies = 0;
        CHECK(nv_rs_hwmon_register(&quadro) == 0 && nv_rs_hwmon_register(&tesla) == 0 &&
              nv_rs_hwmon_register(&sxm) == 0, "register two PCIe GV100s and an SXM2 card");
        CHECK(read_hbm(&quadro) == -ENODATA && read_hbm(&tesla) == -ENODATA,
              "cold PCIe GV100 memory channels have no sample");
        CHECK(!nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM), "the cold binding cannot issue an acquisition ID");
        start_hwmon_worker(&quadro.dev);
        start_hwmon_worker(&tesla.dev);
        start_hwmon_worker(&sxm.dev);
        sample_a = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        CHECK(sample_a && !nv_rs_hwmon_worker_begin(c, NV_RS_HWMON_WORKER_HBM), "SXM2 cannot start an HBM worker acquisition");
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, ktime_get_ns(), true, 0);
        CHECK(read_hbm(&quadro) == 0, "a valid zero at acquisition time zero is published");
        delayed = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, delayed, ktime_get_ns(), false, 99);
        CHECK(read_hbm(&quadro) == -ENODATA, "a distinct failure at that exact time clears the sample");
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, ktime_get_ns(), true, 0);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, delayed, ktime_get_ns(), true, 0);
        CHECK(read_hbm(&quadro) == -ENODATA, "replaying the previous success cannot undo the failure");
        sample_a = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, ktime_get_ns(), true, 62);
        CHECK(read_hbm(&quadro) == 62000, "a fresh acquisition can recover at the same timestamp");

        sample_a = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        acquired = ktime_get_ns();
        mock_jiffies += 500;
        sample_b = nv_rs_hwmon_worker_begin(b, NV_RS_HWMON_WORKER_HBM);
        CHECK(sample_b && sample_b != sample_a, "the peer starts an independent worker acquisition");
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, acquired, true, 64);
        nv_rs_hwmon_worker_update(b, NV_RS_HWMON_WORKER_HBM, sample_a, ktime_get_ns(), true, 90);
        CHECK(read_hbm(&tesla) == -ENODATA, "a peer's acquisition ID cannot finish a pending read");
        nv_rs_hwmon_worker_update(b, NV_RS_HWMON_WORKER_HBM, sample_b, ktime_get_ns(), true, 52);
        publish_worker_sample(b, NV_RS_HWMON_WORKER_DIE, ktime_get_ns(), true, 52031);
        nv_rs_hwmon_update_sample(a, &mirror);
        CHECK(read_hbm(&quadro) == 64000 && read_hbm(&tesla) == 52000,
              "worker values convert to millidegrees and take precedence over mirror data");
        mock_jiffies += 1499;
        CHECK(read_hbm(&quadro) == 64000, "delayed publication is fresh just before expiry");
        mock_jiffies++;
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, ktime_get_ns(), true, 64);
        CHECK(read_hbm(&quadro) == -ENODATA, "recopy cannot extend the exact expiry boundary");
        mock_jiffies++;
        CHECK(read_hbm(&quadro) == -ENODATA && read_hbm(&tesla) == 52000,
              "expired sample stays missing while the peer is fresh");
        acquired = ktime_get_ns();
        delayed = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        sample_a = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, acquired, false, 99);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, delayed, acquired, true, 0);
        CHECK(read_hbm(&quadro) == -ENODATA && read_hbm(&tesla) == 52000,
              "a superseded acquisition at the same timestamp cannot complete after a failure");
        sample_a = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, acquired, true, 63);
        delayed = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_worker_stop(&quadro.dev);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, delayed, acquired, true, 64);
        CHECK(!nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM) && read_hbm(&quadro) == -ENODATA && read_hbm(&tesla) == 52000,
              "retirement clears at the same jiffy and fences late samples");
        CHECK(read_temp_value(&tesla.dev, 0) == 52031, "retiring Quadro preserves Tesla's fractional die reading");
        start_hwmon_worker(&quadro.dev);
        sample_a = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, delayed, acquired, true, 90);
        CHECK(sample_a && sample_a != delayed && read_hbm(&quadro) == -ENODATA,
              "worker restart at the same binding needs a new reading");
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, acquired, true, 61);
        CHECK(read_hbm(&quadro) == 61000, "new worker can publish");
        delayed = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        hbm_racing_binding = &quadro;
        mock_before_spin_lock = restart_hbm_during_completion;
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, delayed, acquired, true, 64);
        CHECK(read_hbm(&quadro) == -ENODATA && read_hbm(&tesla) == 52000,
              "a stop/start between the completion's slot lookup and lock drops the old result");
        sample_a = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, acquired, true, 61);
        delayed = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        hbm_drain_acquisition = delayed;
        mock_on_unregister = test_hbm_drain_callback;
        nv_rs_hwmon_unregister(&quadro);
        mock_on_unregister = NULL;
        CHECK(read_hbm(&tesla) == 52000, "removing Quadro preserves the Tesla reading");
        CHECK(nv_rs_hwmon_register(&replacement) == 0, "register the same PCI address again");
        start_hwmon_worker(&replacement.dev);
        sample_a = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, delayed, acquired, true, 91);
        CHECK(sample_a && sample_a != delayed && read_hbm(&replacement) == -ENODATA,
              "reused GPU slot rejects a completion from the removed binding");
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, acquired, true, 60);
        start_hwmon_worker(&quadro.dev);
        nv_rs_hwmon_worker_stop(&quadro.dev);
        CHECK(read_hbm(&replacement) == 60000 && read_hbm(&tesla) == 52000 &&
              mock_poll_calls == 0 && mock_rmapi_lock_calls == 0,
              "old binding cannot restart or retire its replacement; memory reads are cache-only");
        mock_poll_rc = -ENODEV;
        nv_rs_hwmon_update_sample(a, &mirror);
        CHECK(read_temp_value(&replacement.dev, 0) == -ENODATA &&
              read_hbm(&replacement) == 60000,
              "worker HBM is valid while the independent die cache is cold");
        nv_rs_hwmon_update_sample(c, &mirror);
        CHECK(read_hbm(&sxm) == 99000, "SXM2 retains its legacy memory channel");
        CHECK(!nv_rs_hwmon_worker_begin(c, NV_RS_HWMON_WORKER_DIE) &&
              read_temp_value(&sxm.dev, 0) == 49000, "SXM2 retains its legacy whole-degree die temperature");
        delayed = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_unregister(&replacement);
        CHECK(nv_rs_hwmon_register(&replacement) == 0, "rebind the same device object");
        start_hwmon_worker(&replacement.dev);
        sample_a = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_HBM);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, delayed, acquired, false, 0);
        nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_HBM, sample_a, acquired, true, 59);
        CHECK(read_hbm(&replacement) == 59000 && read_hbm(&tesla) == 52000,
              "late failure cannot consume the new acquisition on the same device object");
        nv_rs_hwmon_unregister(&replacement);
        nv_rs_hwmon_unregister(&tesla);
        nv_rs_hwmon_unregister(&sxm);
    }
}

static void test_gv100_worker_voltage_lifecycle(void)
{
    struct pci_bus bus = { .number = 1 };
    struct pci_dev quadro = init_pci_dev(&bus, 0, 0x1dba);
    struct pci_dev peer = init_pci_dev(&bus, 8, 0x1db4);
    const u32 a = nv_rs_pci_dev_id32(&quadro), b = nv_rs_pci_dev_id32(&peer);
    struct nv_rs_hwmon_sample voltage = { .valid_mask = NV_RS_HWMON_VALID_VOLT, .volt_mv = 750 };
    const struct nv_rs_hwmon_sample diagnostic = {
        .valid_mask = NV_RS_HWMON_VALID_VOLT | NV_RS_HWMON_VALID_GPC_CLK,
        .volt_mv = 825,
        .gpc_mhz = 1230,
    };
    const struct nv_rs_hwmon_sample pending = { .valid_mask = NV_RS_HWMON_VALID_TEMP, .temp_mc = 44000 };
    const struct nv_rs_hwmon_slot *slot;
    u64 stopped_seq;
    long mv = 0;

    reset_slot();
    mock_poll_rc = -ENODEV;
    quadro.dev.pci = &quadro;
    peer.dev.pci = &peer;
    CHECK(nv_rs_hwmon_register(&quadro) == 0 && nv_rs_hwmon_register(&peer) == 0, "register both GPUs");
    slot = dev_get_drvdata(&quadro.dev);
    nv_rs_hwmon_update_sample(a, &diagnostic);
    CHECK(read_gpc_clock_mhz(&quadro.dev) == 1230, "diagnostic sample keeps its graphics clock");
    CHECK(!(atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_VOLT) &&
          slot->pub_seq[NV_RS_HWMON_LIVE_VOLT] == 0, "diagnostic voltage is never published");
    start_hwmon_worker(&quadro.dev);
    CHECK(read_volt(&quadro.dev, &mv) == -ENODATA, "readiness cannot expose diagnostic voltage");

    nv_rs_hwmon_worker_session_open(&quadro.dev);
    nv_rs_hwmon_update_sample(a, &voltage);
    CHECK(read_volt(&quadro.dev, &mv) == -ENODATA, "staged voltage waits for worker readiness");
    nv_rs_hwmon_worker_ready(&quadro.dev);
    CHECK(read_volt(&quadro.dev, &mv) == 0 && mv == 750, "readiness exposes this session's voltage");
    start_hwmon_worker(&quadro.dev);
    CHECK(read_volt(&quadro.dev, &mv) == -ENODATA, "session open clears voltage even without a prior stop");
    nv_rs_hwmon_update_sample(a, &voltage);
    start_hwmon_worker(&peer.dev);
    nv_rs_hwmon_update_sample(b, &voltage);
    nv_rs_hwmon_update_sample(a, &pending);
    CHECK(read_volt(&quadro.dev, &mv) == 0 && mv == 750, "pending VID retains fresh voltage");

    nv_rs_hwmon_invalidate_volt(a);
    CHECK(read_volt(&quadro.dev, &mv) == -ENODATA, "halt removes the last confirmation immediately");
    nv_rs_hwmon_update_sample(a, &pending);
    CHECK(read_volt(&quadro.dev, &mv) == -ENODATA, "pending VID cannot revive a revoked confirmation");
    CHECK(read_volt(&peer.dev, &mv) == 0 && mv == 750, "a peer retains its own confirmation");
    voltage.volt_mv = 718;
    nv_rs_hwmon_update_sample(a, &voltage);
    nv_rs_hwmon_update_sample(a, &pending);
    CHECK(read_volt(&quadro.dev, &mv) == 0 && mv == 718, "settled VID recovers and can age during a later pending read");

    nv_rs_hwmon_worker_stop(&quadro.dev);
    CHECK(read_volt(&quadro.dev, &mv) == -ENODATA, "worker stop revokes voltage immediately");
    stopped_seq = slot->mirror_seq;
    nv_rs_hwmon_update_sample(a, &voltage);
    CHECK(slot->mirror_seq == stopped_seq && !(atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_VOLT),
          "a retiring voltage-only tick publishes nothing");
    CHECK(read_volt(&quadro.dev, &mv) == -ENODATA, "a retiring tick stays hidden");
    start_hwmon_worker(&quadro.dev);
    CHECK(read_volt(&quadro.dev, &mv) == -ENODATA, "a restarted worker starts without voltage from the old session");
    CHECK(read_volt(&peer.dev, &mv) == 0 && mv == 750, "stop and restart leave peer voltage valid");
    nv_rs_hwmon_unregister(&quadro);
    nv_rs_hwmon_unregister(&peer);
}

static void test_gv100_worker_die(void)
{
    const struct nv_rs_hwmon_sample legacy = {
        .valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_GPC_CLK,
        .temp_mc = 49000,
        .gpc_mhz = 1230,
    };
    struct pci_bus bus = { .number = 1 };
    struct pci_dev quadro = init_pci_dev(&bus, 0, 0x1dba);
    u32 gpu_id = nv_rs_pci_dev_id32(&quadro);
    const unsigned int intervals[] = { 0, 500 };
    size_t i;

    quadro.dev.pci = &quadro;
    for (i = 0; i < sizeof(intervals) / sizeof(intervals[0]); i++) {
        u64 die, hbm, delayed, acquired;
        long value;

        reset_slot();
        mock_set_hwmon_poll_ms(intervals[i]);
        mock_jiffies = 0;
        CHECK(nv_rs_hwmon_register(&quadro) == 0, "register PCIe GV100 die cache");
        nv_rs_hwmon_update_sample(gpu_id, &legacy);
        CHECK(!nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_DIE) &&
              read_temp_value(&quadro.dev, 0) == -ENODATA,
              "cold die cache returns ENODATA despite a legacy mirror");

        start_hwmon_worker(&quadro.dev);
        die = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_DIE);
        hbm = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_HBM);
        CHECK(die && hbm, "running worker admits both acquisitions");
        CHECK(!nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_COUNT), "invalid channel refused");
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_COUNT, die, ktime_get_ns(), true, 1);
        acquired = ktime_get_ns();
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_DIE, hbm, acquired, true, 61000);
        CHECK(read_temp_value(&quadro.dev, 0) == -ENODATA,
              "sibling acquisitions cannot publish die temperature");
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_HBM, hbm, acquired, true, 64);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_DIE, die, acquired, true, 0);
        CHECK(read_temp_value(&quadro.dev, 0) == 0, "die serves a measured zero at time zero");

        die = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_DIE);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_DIE, die, acquired, true, -32);
        CHECK(read_temp_dev(&quadro.dev, 0, &value) == 0 && value == -32, "die preserves signed millidegrees");
        delayed = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_DIE);
        die = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_DIE);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_DIE, die, acquired, false, 0);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_DIE, delayed, acquired, true, 47031);
        CHECK(read_temp_value(&quadro.dev, 0) == -ENODATA &&
              read_hbm(&quadro) == 64000, "die failure rejects a delayed success and preserves HBM");
        die = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_DIE);
        mock_jiffies += 500;
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_DIE, die, acquired, true, 38468);
        nv_rs_hwmon_update_sample(gpu_id, &legacy);
        mock_jiffies += 1499;
        CHECK(read_temp_value(&quadro.dev, 0) == 38468, "delayed die sample retains its fractional value before expiry");
        mock_jiffies++;
        CHECK(read_temp_value(&quadro.dev, 0) == -ENODATA,
              "die sample expires from acquisition time");

        delayed = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_DIE);
        nv_rs_hwmon_worker_stop(&quadro.dev);
        start_hwmon_worker(&quadro.dev);
        die = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_DIE);
        acquired = ktime_get_ns();
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_DIE, delayed, acquired, true, 47031);
        CHECK(read_temp_value(&quadro.dev, 0) == -ENODATA,
              "restarted die cache rejects the prior worker's result");
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_DIE, die, acquired, true, 48062);
        CHECK(read_temp_value(&quadro.dev, 0) == 48062, "restarted die cache serves the first current sample");
        mock_poll_rc = -ENODEV;
        CHECK(read_gpc_clock_mhz(&quadro.dev) == 1230, "GV100 serves a fresh mirrored graphics clock");
        mock_jiffies += 2000;
        CHECK(read_gpc_clock_mhz(&quadro.dev) == -ENODATA, "GV100 expires a mirrored graphics clock");
        CHECK(mock_poll_calls == 0 && mock_rmapi_lock_calls == 0,
              "GV100 worker and mirror reads skip the built-in poll and RM node lock");
        publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_DIE, ktime_get_ns(), true, 48062);
        quadro.disconnected = true;
        CHECK(read_temp_value(&quadro.dev, 0) == -ENODATA &&
              !nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_DIE),
              "disconnection rejects worker reads and new acquisitions");
        quadro.disconnected = false;
        nv_rs_hwmon_unregister(&quadro);
    }
}

static bool thermal_limits_are(struct pci_dev *pdev, long max, long crit)
{
    long actual_max = read_temp_limit(&pdev->dev, hwmon_temp_max);
    long actual_crit = read_temp_limit(&pdev->dev, hwmon_temp_crit);

    return actual_max == max && actual_crit == crit;
}

static void test_gv100_worker_thermal_limits(void)
{
    struct pci_bus bus = { .number = 1 };
    struct pci_dev quadro = init_pci_dev(&bus, 0, 0x1dba);
    struct pci_dev replacement = quadro;
    struct pci_dev tesla = init_pci_dev(&bus, 8, 0x1db4);
    struct pci_dev sxm = init_pci_dev(&bus, 16, 0x1db5);
    struct pci_dev *const boards[] = { &quadro, &tesla, &sxm, &replacement };
    struct nv_rs_pci q = { .dev = &quadro.dev };
    struct nv_rs_pci t = { .dev = &tesla.dev };
    struct nv_rs_pci other = { .dev = &sxm.dev };
    struct nv_rs_pci new_q = { .dev = &replacement.dev };
    struct nv_rs_pci removed_q = { .dev = &replacement.dev, .removed = true };
    u32 gpu_id = nv_rs_pci_dev_id32(&quadro);
    u32 peer = nv_rs_pci_dev_id32(&tesla);
    const unsigned int intervals[] = { 0, 500 };

    for (size_t i = 0; i < sizeof(boards) / sizeof(boards[0]); i++) {
        boards[i]->dev.pci = boards[i];
    }
    for (size_t i = 0; i < sizeof(intervals) / sizeof(intervals[0]); i++) {
        reset_slot();
        mock_set_hwmon_poll_ms(intervals[i]);
        CHECK(nv_rs_hwmon_register(&quadro) == 0, "register the Quadro thermal policy");
        CHECK(nv_rs_hwmon_register(&tesla) == 0, "register the Tesla thermal policy");
        CHECK(nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_temp, hwmon_temp_max, 0) == 0444 &&
              nv_rs_hwmon_is_visible(slot_of(&tesla.dev), hwmon_temp, hwmon_temp_crit, 0) == 0444,
              "both cold board policies keep their read-only thermal limit attributes visible");
        nv_rs_hwmon_set_limits(gpu_id, 250000, 92, 99);
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88000, 90000, true);
        CHECK(thermal_limits_are(&quadro, -ENODATA, -ENODATA) &&
              thermal_limits_are(&tesla, -ENODATA, -ENODATA),
              "cold reads and a failed early publication never serve fallback limits");
        const char *label = NULL;
        CHECK(nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_temp, hwmon_temp_max_alarm, 0) == 0444 &&
              !nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_temp, hwmon_temp_max_alarm, 1) &&
              !nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_temp, hwmon_temp_max_alarm, 2) &&
              !nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_temp, hwmon_temp_crit_alarm, 0) &&
              !nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_temp, hwmon_temp_crit, 2) &&
              read_temp_limit(&quadro.dev, hwmon_temp_max_alarm) == -ENODATA &&
              read_temp_value(&quadro.dev, 1) == -ENODATA &&
              nv_rs_hwmon_read_string(&quadro.dev, hwmon_temp, hwmon_temp_label, 1, &label) == 0 &&
              strcmp(label, "hotspot") == 0,
              "cold GV100 exposes the hotspot and the matching alarm read-only");
        start_hwmon_worker(&quadro.dev);
        start_hwmon_worker(&tesla.dev);
        CHECK(thermal_limits_are(&quadro, -ENODATA, -ENODATA),
              "a ready worker with no policy still reports no limits");
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88000, 90000, true);
        nv_rs_hwmon_publish_gv100_thermal_limits(&t, 87000, 90000, true);
        CHECK(thermal_limits_are(&quadro, 88000, 90000) && thermal_limits_are(&tesla, 87000, 90000),
              "the two workers serve their complete board policies");
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88031, 90062, true);
        u64 hotspot_id = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_HOTSPOT);
        u64 alarm_id = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM);
        u64 peer_alarm = nv_rs_hwmon_worker_begin(peer, NV_RS_HWMON_WORKER_MAX_ALARM);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_HOTSPOT, alarm_id, ktime_get_ns(), true, 61000);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM, peer_alarm, ktime_get_ns(), true, true);
        CHECK(read_temp_value(&quadro.dev, 1) == -ENODATA &&
              read_temp_limit(&quadro.dev, hwmon_temp_max_alarm) == -ENODATA,
              "alarm and peer acquisitions cannot publish another worker channel");
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_HOTSPOT, hotspot_id, ktime_get_ns(), true, -32);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM, alarm_id, ktime_get_ns(), true, false);
        nv_rs_hwmon_worker_update(peer, NV_RS_HWMON_WORKER_MAX_ALARM, peer_alarm, ktime_get_ns(), true, true);
        long hotspot;
        CHECK(read_temp_dev(&quadro.dev, 1, &hotspot) == 0 && hotspot == -32 &&
              read_temp_limit(&quadro.dev, hwmon_temp_max_alarm) == 0 &&
              read_temp_limit(&tesla.dev, hwmon_temp_max_alarm) == 1,
              "the signed hotspot and both comparator levels are independent samples");
        mock_jiffies += 2 * HZ;
        CHECK(read_temp_value(&quadro.dev, 1) == -ENODATA &&
              read_temp_limit(&tesla.dev, hwmon_temp_max_alarm) == -ENODATA &&
              thermal_limits_are(&quadro, 88031, 90062),
              "hotspot and alarm expire after two seconds while thresholds remain available");
        publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_HOTSPOT, ktime_get_ns(), true, 61000);
        publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM, ktime_get_ns(), true, false);
        publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_HOTSPOT, ktime_get_ns(), false, 0);
        CHECK(read_temp_value(&quadro.dev, 1) == -ENODATA &&
              read_temp_limit(&quadro.dev, hwmon_temp_max_alarm) == 0,
              "a missing hotspot clears the previous temperature independently");
        publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_DIE, ktime_get_ns(), true, 40312);
        publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_HBM, ktime_get_ns(), true, 55);
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88031, 0, true);
        CHECK(thermal_limits_are(&quadro, -ENODATA, -ENODATA) &&
              thermal_limits_are(&tesla, 87000, 90000) &&
              !nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM) &&
              read_temp_limit(&quadro.dev, hwmon_temp_max_alarm) == -ENODATA,
              "withdrawal of one member clears both limits only on that board");
        CHECK(read_hbm(&quadro) == 55000, "thermal policy withdrawal preserves HBM");
        CHECK(read_temp_value(&quadro.dev, 0) == 40312,
              "thermal policy withdrawal preserves die temperature");
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88031, 90062, true);
        alarm_id = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM);
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88031, 90062, false);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM, alarm_id, ktime_get_ns(), true, true);
        CHECK(!nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM) &&
              read_temp_limit(&quadro.dev, hwmon_temp_max_alarm) == -ENODATA,
              "a different winning comparator withdraws even an in-flight alarm");
        mock_jiffies += 60 * HZ;
        CHECK(thermal_limits_are(&quadro, 88031, 90062),
              "fractional limits last for the runtime rather than the sensor TTL");
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88031, 90062, true);
        publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_HOTSPOT, ktime_get_ns(), true, 61000);
        publish_worker_sample(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM, ktime_get_ns(), true, false);
        quadro.disconnected = true;
        CHECK(thermal_limits_are(&quadro, -ENODATA, -ENODATA) &&
              thermal_limits_are(&tesla, 87000, 90000) &&
              read_temp_value(&quadro.dev, 1) == -ENODATA &&
              read_temp_limit(&quadro.dev, hwmon_temp_max_alarm) == -ENODATA,
              "reported PCI loss closes worker thermal readings before retirement");
        nv_rs_hwmon_worker_stop(&quadro.dev);
        quadro.disconnected = false;
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88000, 90000, true);
        CHECK(thermal_limits_are(&quadro, -ENODATA, -ENODATA),
              "a publication after loss and before restart cannot restore old limits");
        start_hwmon_worker(&quadro.dev);
        CHECK(thermal_limits_are(&quadro, -ENODATA, -ENODATA),
              "same-BDF restart begins without a previous policy");
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88000, 90000, true);
        hotspot_id = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_HOTSPOT);
        alarm_id = nv_rs_hwmon_worker_begin(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM);
        nv_rs_hwmon_unregister(&quadro);
        CHECK(nv_rs_hwmon_register(&replacement) == 0, "replace the Quadro binding at the same BDF");
        start_hwmon_worker(&replacement.dev);
        nv_rs_hwmon_publish_gv100_thermal_limits(&q, 88000, 90000, true);
        CHECK(thermal_limits_are(&replacement, -ENODATA, -ENODATA),
              "the old device pointer cannot publish into its replacement binding");
        nv_rs_hwmon_publish_gv100_thermal_limits(&removed_q, 88000, 90000, true);
        CHECK(thermal_limits_are(&replacement, -ENODATA, -ENODATA),
              "a retired PCI lease cannot publish even with the same device pointer");
        nv_rs_hwmon_publish_gv100_thermal_limits(&new_q, 88000, 90000, true);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_HOTSPOT, hotspot_id, ktime_get_ns(), true, 61000);
        nv_rs_hwmon_worker_update(gpu_id, NV_RS_HWMON_WORKER_MAX_ALARM, alarm_id, ktime_get_ns(), true, true);
        CHECK(read_temp_value(&replacement.dev, 1) == -ENODATA &&
              read_temp_limit(&replacement.dev, hwmon_temp_max_alarm) == -ENODATA,
              "replacement refuses old hotspot and alarm completions");
        CHECK(thermal_limits_are(&replacement, 88000, 90000) && thermal_limits_are(&tesla, 87000, 90000),
              "the replacement can publish and read its own policy");
        CHECK(mock_poll_calls == 0 && mock_rmapi_lock_calls == 0,
              "worker limit reads perform no polling or RM lock acquisition at either interval");
        long cap;
        CHECK(nv_rs_hwmon_read(&replacement.dev, hwmon_power, hwmon_power_cap, 0, &cap) == -ENODATA,
              "a limit pair alone does not publish a power cap");
        CHECK(nv_rs_hwmon_register(&sxm) == 0, "register an unrelated legacy provider");
        nv_rs_hwmon_set_limits(nv_rs_pci_dev_id32(&sxm), 0, 95, 100);
        nv_rs_hwmon_publish_gv100_thermal_limits(&other, 88000, 90000, true);
        CHECK(thermal_limits_are(&sxm, 95000, 100000), "SXM2 retains its own legacy limits");
        CHECK(!nv_rs_hwmon_is_visible(slot_of(&sxm.dev), hwmon_temp, hwmon_temp_max_alarm, 0),
              "unqualified boards have no max alarm attribute");
        nv_rs_hwmon_unregister(&sxm);
        nv_rs_hwmon_unregister(&replacement);
        nv_rs_hwmon_unregister(&tesla);
    }
}

static void test_gv100_worker_power(void)
{
    const struct nv_rs_hwmon_sample legacy = {
        .valid_mask = NV_RS_HWMON_VALID_POWER | NV_RS_HWMON_VALID_TEMP,
        .power_uw = 88535000,
        .temp_mc = 49000,
    };
    struct pci_bus bus = { .number = 1 };
    struct pci_dev quadro = init_pci_dev(&bus, 0, 0x1dba);
    struct pci_dev tesla = init_pci_dev(&bus, 8, 0x1db4);
    struct pci_dev sxm = init_pci_dev(&bus, 16, 0x1db5);
    struct pci_dev custom = init_pci_dev(&bus, 24, 0x1db4);
    struct pci_dev *const devices[] = { &quadro, &tesla, &sxm, &custom };
    struct mock_custom_ctx ctx = { .expected_magic = 0x564f4c54U };
    u32 a = nv_rs_pci_dev_id32(&quadro), b = nv_rs_pci_dev_id32(&tesla);
    u32 c = nv_rs_pci_dev_id32(&sxm), d = nv_rs_pci_dev_id32(&custom);
    u64 aq, peer, acquired, delayed;
    u32 config = 0;
    bool energy_registered = false;

    reset_slot();
    mock_set_hwmon_poll_ms(500);
    mock_jiffies = 0;
    for (size_t i = 0; i < ARRAY_SIZE(devices); i++) {
        devices[i]->dev.pci = devices[i];
    }
    CHECK(nv_rs_hwmon_register(&quadro) == 0 && nv_rs_hwmon_register(&tesla) == 0 &&
          nv_rs_hwmon_register(&sxm) == 0 &&
          nv_rs_hwmon_register_dev_poll(&custom.dev, d, mock_custom_poll_fn, &ctx) == 0,
          "register qualified PCIe GV100s and legacy providers");
    for (size_t i = 0; mock_registered_chip->info[i]; i++) {
        if (mock_registered_chip->info[i]->type == hwmon_power)
            config = mock_registered_chip->info[i]->config[0];
        else if (mock_registered_chip->info[i]->type == hwmon_energy)
            energy_registered = true;
    }
    CHECK(!energy_registered, "PCIe GV100 energy is unavailable through hwmon");
    CHECK(config == (HWMON_P_INPUT | HWMON_P_AVERAGE | HWMON_P_CAP),
          "power channel table includes input, average and cap");
    CHECK(nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_power, hwmon_power_input, 0) == 0444 &&
          nv_rs_hwmon_is_visible(slot_of(&tesla.dev), hwmon_power, hwmon_power_input, 0) == 0444 &&
          nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_power, hwmon_power_average, 0) == 0444 &&
          nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_power, hwmon_power_cap, 0) == 0444,
          "migrated power attributes are read-only from registration");
    CHECK(nv_rs_hwmon_is_visible(slot_of(&sxm.dev), hwmon_power, hwmon_power_input, 0) == 0 &&
          nv_rs_hwmon_is_visible(slot_of(&custom.dev), hwmon_power, hwmon_power_input, 0) == 0 &&
          nv_rs_hwmon_is_visible(slot_of(&custom.dev), hwmon_power, hwmon_power_average, 0) == 0444,
          "unqualified providers expose the legacy attribute only");
    CHECK(nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_POWER) == 0 &&
          read_board_power(&quadro.dev, hwmon_power_input) == -ENODATA &&
          read_board_power(&quadro.dev, hwmon_power_average) == -ENODATA,
          "cold registration has no input or average");
    start_hwmon_worker(&quadro.dev);
    start_hwmon_worker(&tesla.dev);
    start_hwmon_worker(&sxm.dev);
    start_hwmon_worker(&custom.dev);
    CHECK(nv_rs_hwmon_worker_begin(c, NV_RS_HWMON_WORKER_POWER) == 0 && nv_rs_hwmon_worker_begin(d, NV_RS_HWMON_WORKER_POWER) == 0,
          "an unqualified provider cannot reserve an input acquisition");
    aq = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_POWER);
    acquired = ktime_get_ns();
    mock_jiffies += 500;
    peer = nv_rs_hwmon_worker_begin(b, NV_RS_HWMON_WORKER_POWER);
    nv_rs_hwmon_worker_update(b, NV_RS_HWMON_WORKER_POWER, aq, acquired, true, 88535);
    CHECK(read_board_power(&tesla.dev, hwmon_power_input) == -ENODATA,
          "a peer token cannot complete a power acquisition");
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_POWER, aq, acquired, true, 88535);
    nv_rs_hwmon_worker_update(b, NV_RS_HWMON_WORKER_POWER, peer, ktime_get_ns(), true, 41629);
    nv_rs_hwmon_update_sample(a, &legacy);
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == 88535000 &&
          read_board_power(&tesla.dev, hwmon_power_input) == 41629000 &&
          read_board_power(&quadro.dev, hwmon_power_average) == -ENODATA,
          "distinct input values convert mW to uW while the unqualified average stays missing");
    mock_jiffies += 1499;
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == 88535000,
          "input still fresh just before the acquisition-age boundary");
    mock_jiffies++;
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_POWER, aq, ktime_get_ns(), true, 88535);
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == -ENODATA &&
          read_board_power(&tesla.dev, hwmon_power_input) == 41629000,
          "input expires from acquisition and replay cannot extend it or affect the peer");
    aq = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_POWER);
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_POWER, aq, ktime_get_ns(), true, 0);
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == 0,
          "a valid zero is distinct from an absent reading");
    aq = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_POWER);
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_POWER, aq, ktime_get_ns(), false, 99999);
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == -ENODATA &&
          read_board_power(&quadro.dev, hwmon_power_average) == -ENODATA,
          "an unsuccessful acquisition invalidates only the input");
    aq = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_POWER);
    nv_rs_hwmon_worker_stop(&quadro.dev);
    start_hwmon_worker(&quadro.dev);
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_POWER, aq, ktime_get_ns(), true, 88535);
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == -ENODATA &&
          read_board_power(&tesla.dev, hwmon_power_input) == 41629000 &&
          mock_poll_calls == 0 && mock_rmapi_lock_calls == 0 && ctx.calls == 0,
          "input and average reads are cache-only across expiry and retirement");

    mock_set_hwmon_poll_ms(0);
    nv_rs_hwmon_update_sample(c, &legacy);
    nv_rs_hwmon_update_sample(d, &legacy);
    nv_rs_hwmon_set_limits(a, 240000, 0, 0);
    CHECK(read_board_power(&sxm.dev, hwmon_power_average) == 88535000 &&
          read_board_power(&custom.dev, hwmon_power_average) == 88535000,
          "SXM2 and custom providers still read legacy board power");
    CHECK(!nv_rs_hwmon_worker_begin(d, NV_RS_HWMON_WORKER_DIE) &&
          read_temp_value(&custom.dev, 0) == 49000, "a custom provider keeps its die temperature on the qualified PCI ID");
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == -ENODATA &&
          read_board_power(&quadro.dev, hwmon_power_cap) == 240000000,
          "configured cap has its own validity and unit");
    nv_rs_hwmon_unregister(&quadro);
    CHECK(nv_rs_hwmon_register(&quadro) == 0, "rebind Quadro at the original address");
    start_hwmon_worker(&quadro.dev);
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_POWER, aq, ktime_get_ns(), true, 88535);
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == -ENODATA &&
          read_board_power(&quadro.dev, hwmon_power_cap) == -ENODATA,
          "a reused registration starts cold and rejects earlier acquisitions");
    aq = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_POWER);
    publish_worker_sample(a, NV_RS_HWMON_WORKER_HBM, ktime_get_ns(), true, 48);
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_POWER, aq, ktime_get_ns(), true, 41629);
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == 41629000 &&
          read_board_power(&quadro.dev, hwmon_power_cap) == -ENODATA &&
          read_hbm(&quadro) == 48000,
          "one-shot input and HBM acquisitions are independent of each other and a missing cap");
    nv_rs_hwmon_set_limits(a, 240000, 0, 0);
    delayed = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_POWER);
    aq = nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_POWER);
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_POWER, aq, ktime_get_ns(), false, 0);
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_POWER, delayed, ktime_get_ns(), true, 88535);
    CHECK(read_board_power(&quadro.dev, hwmon_power_input) == -ENODATA &&
          read_board_power(&quadro.dev, hwmon_power_cap) == 240000000 &&
          read_hbm(&quadro) == 48000 &&
          read_board_power(&tesla.dev, hwmon_power_input) == 41629000,
          "a same-session power halt fences pending power and preserves other channels and the peer");
    for (size_t i = 0; i < ARRAY_SIZE(devices); i++)
        nv_rs_hwmon_unregister(devices[i]);
    mock_set_hwmon_poll_ms(500);
}

static void test_gv100_worker_pcie_inputs(void)
{
    struct pci_bus bus = { .number = 1 };
    struct pci_dev quadro = init_pci_dev(&bus, 0, 0x1dba);
    struct pci_dev tesla = init_pci_dev(&bus, 8, 0x1db4);
    struct pci_dev sxm = init_pci_dev(&bus, 16, 0x1db5);
    struct pci_dev *const devices[] = { &quadro, &tesla, &sxm };
    u32 a = nv_rs_pci_dev_id32(&quadro), b = nv_rs_pci_dev_id32(&tesla);
    enum nv_rs_hwmon_worker_channel slot = NV_RS_HWMON_WORKER_PCIE_SLOT;
    enum nv_rs_hwmon_worker_channel ext = NV_RS_HWMON_WORKER_PCIE_EXT;
    const struct hwmon_channel_info *power = NULL;
    const char *label;
    u64 slot_token, ext_token, peer_token;

    reset_slot();
    mock_set_hwmon_poll_ms(500);
    mock_jiffies = 0;
    for (size_t i = 0; i < ARRAY_SIZE(devices); i++) {
        devices[i]->dev.pci = devices[i];
        CHECK(nv_rs_hwmon_register(devices[i]) == 0, "register PCIe input fixture GPU");
        start_hwmon_worker(&devices[i]->dev);
    }
    for (size_t i = 0; mock_registered_chip->info[i]; i++)
        if (mock_registered_chip->info[i]->type == hwmon_power)
            power = mock_registered_chip->info[i];
    CHECK(power && power->config[1] == (HWMON_P_INPUT | HWMON_P_LABEL) &&
          power->config[2] == power->config[1] && power->config[3] == 0,
          "only two labelled input attributes follow board power");
    CHECK(nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_power, hwmon_power_input, 1) == 0444 &&
          nv_rs_hwmon_is_visible(slot_of(&tesla.dev), hwmon_power, hwmon_power_label, 2) == 0444 &&
          nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_power, hwmon_power_average, 1) == 0 &&
          nv_rs_hwmon_is_visible(slot_of(&sxm.dev), hwmon_power, hwmon_power_input, 1) == 0 &&
          nv_rs_hwmon_worker_begin(nv_rs_pci_dev_id32(&sxm), slot) == 0 &&
          nv_rs_hwmon_worker_begin(a, NV_RS_HWMON_WORKER_COUNT) == 0,
          "rail admission is PCIe-worker-only and excludes invalid indices");
    CHECK(nv_rs_hwmon_read_string(&quadro.dev, hwmon_power, hwmon_power_label, 1, &label) == 0 &&
          strcmp(label, "pcie_slot_12v") == 0 &&
          nv_rs_hwmon_read_string(&tesla.dev, hwmon_power, hwmon_power_label, 2, &label) == 0 &&
          strcmp(label, "external_12v") == 0, "fixed slot and external labels");
    CHECK(read_power_channel(&quadro.dev, hwmon_power_input, 1) == -ENODATA &&
          read_power_channel(&quadro.dev, hwmon_power_input, 2) == -ENODATA,
          "cold rail inputs have no sample");

    slot_token = nv_rs_hwmon_worker_begin(a, slot);
    nv_rs_hwmon_worker_update(a, NV_RS_HWMON_WORKER_COUNT, slot_token, ktime_get_ns(), true, 1);
    ext_token = nv_rs_hwmon_worker_begin(a, ext);
    peer_token = nv_rs_hwmon_worker_begin(b, ext);
    nv_rs_hwmon_worker_update(a, ext, slot_token, ktime_get_ns(), true, 11111);
    nv_rs_hwmon_worker_update(a, ext, peer_token, ktime_get_ns(), true, 22222);
    CHECK(read_power_channel(&quadro.dev, hwmon_power_input, 2) == -ENODATA,
          "wrong-rail and peer tokens cannot complete an input");
    nv_rs_hwmon_worker_update(a, slot, slot_token, ktime_get_ns(), true, 12411);
    nv_rs_hwmon_worker_update(a, ext, ext_token, ktime_get_ns(), true, 29218);
    nv_rs_hwmon_worker_update(b, ext, peer_token, ktime_get_ns(), true, 69491);
    publish_worker_sample(a, NV_RS_HWMON_WORKER_POWER, ktime_get_ns(), true, 41629);
    CHECK(read_power_channel(&quadro.dev, hwmon_power_input, 1) == 12411000 &&
          read_power_channel(&quadro.dev, hwmon_power_input, 2) == 29218000 &&
          read_power_channel(&tesla.dev, hwmon_power_input, 2) == 69491000 &&
          read_board_power(&quadro.dev, hwmon_power_input) == 41629000,
          "rails convert mW to uW independently of the board total and peer");

    ext_token = nv_rs_hwmon_worker_begin(a, ext);
    nv_rs_hwmon_worker_update(a, ext, ext_token, ktime_get_ns(), false, 29218);
    slot_token = nv_rs_hwmon_worker_begin(a, slot);
    nv_rs_hwmon_worker_update(a, slot, slot_token, ktime_get_ns(), true, 0);
    CHECK(read_power_channel(&quadro.dev, hwmon_power_input, 1) == 0 &&
          read_power_channel(&quadro.dev, hwmon_power_input, 2) == -ENODATA &&
          read_power_channel(&tesla.dev, hwmon_power_input, 2) == 69491000,
          "a partial sample distinguishes valid zero from an unavailable rail");
    mock_jiffies += 2000;
    CHECK(read_power_channel(&quadro.dev, hwmon_power_input, 1) == -ENODATA,
          "rail expires at the acquisition age boundary");

    slot_token = nv_rs_hwmon_worker_begin(a, slot);
    nv_rs_hwmon_unregister(&quadro);
    CHECK(nv_rs_hwmon_register(&quadro) == 0, "rediscover the same Quadro");
    start_hwmon_worker(&quadro.dev);
    nv_rs_hwmon_worker_update(a, slot, slot_token, ktime_get_ns(), true, 12411);
    mock_set_hwmon_poll_ms(0);
    mock_set_hwmon_12vhpwr_pins(1);
    CHECK(nv_rs_hwmon_read_string(&quadro.dev, hwmon_power, hwmon_power_label, 1, &label) == 0 &&
          strcmp(label, "pcie_slot_12v") == 0 &&
          read_power_channel(&quadro.dev, hwmon_power_input, 1) == -ENODATA &&
          nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_curr, hwmon_curr_input, 0) == 0444 &&
          nv_rs_hwmon_is_visible(slot_of(&quadro.dev), hwmon_in, hwmon_in_input, 1) == 0444 &&
          mock_poll_calls == 0 && mock_rmapi_lock_calls == 0,
          "rediscovery fences old acquisitions and cache-only reads preserve opt-in pin channels");
    for (size_t i = 0; i < ARRAY_SIZE(devices); i++)
        nv_rs_hwmon_unregister(devices[i]);
    mock_set_hwmon_12vhpwr_pins(0);
    mock_set_hwmon_poll_ms(500);
}

static void test_12vhpwr_pin_and_pmgr_rail_channels(void)
{
    const char *label = NULL;
    long v = 0;
    struct nv_rs_hwmon_sample m;
    struct kernel_param kp = { .arg = &hwmon_12vhpwr_pins };

    /* 1. Default mode 0 hides curr1..6 and in1..6 while keeping in0 visible. */
    mock_set_hwmon_12vhpwr_pins(0);
    CHECK(nv_rs_hwmon_12vhpwr_pins() == 0, "default hwmon_12vhpwr_pins is 0");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_input, 0) == 0444,
          "in0_input remains visible when hwmon_12vhpwr_pins=0");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_input, 1) == 0,
          "in1_input hidden when hwmon_12vhpwr_pins=0");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_input, 0) == 0,
          "curr1_input hidden when hwmon_12vhpwr_pins=0");

    /* 2. Parameter setter validates 0..=2 and rejects out-of-range values. */
    CHECK(nv_rs_hwmon_12vhpwr_pins_set("3", &kp) == -EINVAL,
          "hwmon_12vhpwr_pins rejects value > 2");
    CHECK(nv_rs_hwmon_12vhpwr_pins_set("1", &kp) == 0 && nv_rs_hwmon_12vhpwr_pins() == 1,
          "hwmon_12vhpwr_pins accepts 1");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_input, 0) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_label, 5) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_crit, 5) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_input, 6) == 0,
          "curr1..6 visible and curr7 hidden when hwmon_12vhpwr_pins=1");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_input, 1) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_label, 6) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_input, 7) == 0,
          "in1..6 visible and in7 hidden when hwmon_12vhpwr_pins=1");

    /* 3. 12V-2x6 per-pin telemetry: labels, crit=9500 mA, readings, and guard alert. */
    reset_slot();
    mock_pin_guard_warns = 0;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 32) == 0, "register 12vhpwr slot");
    CHECK(nv_rs_hwmon_bound_pin_source(32) == NV_RS_HWMON_PIN_SRC_NONE,
          "unbound slot reports PIN_SRC_NONE");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_curr, hwmon_curr_label, 0, &label) == 0 &&
          strcmp(label, "pwr_ch1") == 0,
          "generic label before first sample");

    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_PIN_TELEMETRY;
    mock_sample.temp_mc = 55000;
    mock_sample.pin_valid_mask = 0x3f;
    mock_sample.pin_source = NV_RS_HWMON_PIN_SRC_12VHPWR;
    mock_sample.pin_guard_flags = NV_RS_HWMON_PIN_GUARD_OVERCURRENT | NV_RS_HWMON_PIN_GUARD_IMBALANCE;
    mock_sample.curr_pin_ma[0] = 9650;
    mock_sample.in_pin_mv[0] = 12040;
    mock_sample.curr_pin_ma[5] = 5800;
    mock_sample.in_pin_mv[5] = 12110;
    mock_jiffies += 1000;

    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 9650,
          "curr1_input reports pin1 mA");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_in, hwmon_in_input, 1, &v) == 0 && v == 12040,
          "in1_input reports pin1 mV");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 5, &v) == 0 && v == 5800,
          "curr6_input reports pin6 mA");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_in, hwmon_in_input, 6, &v) == 0 && v == 12110,
          "in6_input reports pin6 mV");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_crit, 0, &v) == 0 &&
          v == NV_RS_HWMON_12VHPWR_CRIT_MA,
          "curr1_crit reports 9500 mA for 12VHPWR source");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_curr, hwmon_curr_label, 0, &label) == 0 &&
          strcmp(label, "12vhpwr_pin1") == 0,
          "curr1_label switches to 12vhpwr_pin1");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_in, hwmon_in_label, 6, &label) == 0 &&
          strcmp(label, "12vhpwr_pin6") == 0,
          "in6_label switches to 12vhpwr_pin6");
    CHECK(mock_pin_guard_warns == 1, "12VHPWR guard alert logged on overcurrent/imbalance");

    /* 3b. Source immutability: once bound to 12VHPWR connector pins, PMGR rail mirrors
     *     cannot flip the same registered slot's labels or readings to PMGR rails. */
    memset(&m, 0, sizeof(m));
    m.valid_mask = NV_RS_HWMON_VALID_PIN_TELEMETRY;
    m.pin_valid_mask = 0x03;
    m.pin_source = NV_RS_HWMON_PIN_SRC_PMGR_RAIL;
    m.curr_pin_ma[0] = 3210;
    m.in_pin_mv[0] = 12288;
    m.curr_pin_ma[1] = 49096;
    m.in_pin_mv[1] = 750;
    nv_rs_hwmon_update_sample(32, &m);
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_curr, hwmon_curr_label, 0, &label) == 0 &&
          strcmp(label, "12vhpwr_pin1") == 0,
          "12VHPWR-bound slot rejects PMGR rail source flip");
    CHECK(nv_rs_hwmon_bound_pin_source(32) == NV_RS_HWMON_PIN_SRC_12VHPWR,
          "bound pin source stays 12VHPWR");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 9650,
          "12VHPWR-bound slot keeps connector pin reading intact");

    /* 4. PMGR multi-rail source on a separate GPU registration: pwr_railN labels, absent -ENODATA, crit -ENODATA. */
    nv_rs_hwmon_unregister_dev(&mock_dev);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 32) == 0, "re-register slot for PMGR rails");
    CHECK(nv_rs_hwmon_bound_pin_source(32) == NV_RS_HWMON_PIN_SRC_NONE,
          "re-registered slot resets bound pin source");
    mock_set_hwmon_poll_ms(0); /* passive mirror only */
    CHECK(nv_rs_hwmon_poll_ms() == 0, "hwmon_poll_ms accessor reflects passive mode");
    nv_rs_hwmon_update_sample(32, &m);
    CHECK(nv_rs_hwmon_bound_pin_source(32) == NV_RS_HWMON_PIN_SRC_PMGR_RAIL,
          "PMGR mirror binds pin source to PMGR_RAIL");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 3210,
          "PMGR rail1 current served");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_in, hwmon_in_input, 2, &v) == 0 && v == 750,
          "PMGR rail2 voltage served");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 2, &v) == -ENODATA,
          "unpopulated rail3 returns -ENODATA");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_crit, 0, &v) == -ENODATA,
          "curr1_crit returns -ENODATA for heterogeneous PMGR rails");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_curr, hwmon_curr_label, 1, &label) == 0 &&
          strcmp(label, "pwr_rail2") == 0,
          "PMGR rail2 label is pwr_rail2");

    /* 4b. Incremental PMGR subset mirror: updating rail3 preserves still-fresh rail1/rail2
     *     while expiring each rail against its own acquisition timestamp. */
    {
        struct nv_rs_hwmon_sample sub;
        memset(&sub, 0, sizeof(sub));
        sub.valid_mask = NV_RS_HWMON_VALID_PIN_TELEMETRY;
        sub.pin_valid_mask = 0x04;
        sub.pin_source = NV_RS_HWMON_PIN_SRC_PMGR_RAIL;
        sub.curr_pin_ma[2] = 7777;
        sub.in_pin_mv[2] = 12050;
        mock_jiffies += 1000;
        nv_rs_hwmon_update_sample(32, &sub);
        CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 3210,
              "partial PMGR mirror preserves still-fresh rail1");
        CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 2, &v) == 0 && v == 7777,
              "partial PMGR mirror adds rail3");
        mock_jiffies += 1200; /* rail1/rail2 age=2200ms (expired), rail3 age=1200ms (fresh) */
        CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
              "rail1 expires on its own timestamp while rail3 stays fresh");
        CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 2, &v) == 0 && v == 7777,
              "rail3 stays fresh after earlier rails expire");
    }

    /* 5. TTL expiry invalidates pin channels cleanly. */
    mock_jiffies += 2500;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "expired pin telemetry returns -ENODATA");

    /* 6. Independent 2 s pin TTL persists at 1500 ms even with hwmon_poll_ms=100 (-ENODEV),
     *    expires after 2000 ms, and still invalidates immediately on acquisition error (-EIO). */
    mock_set_hwmon_poll_ms(100);
    mock_poll_rc = -ENODEV;
    nv_rs_hwmon_update_sample(32, &m);
    mock_jiffies += 1500;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 3210,
          "pin telemetry uses independent 2s TTL at 1500ms under hwmon_poll_ms=100");
    mock_jiffies += 501;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "pin telemetry expires past 2000ms under hwmon_poll_ms=100");
    nv_rs_hwmon_update_sample(32, &m);
    mock_poll_rc = -5;
    mock_jiffies += 200;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "acquisition error invalidates pin telemetry immediately");
    mock_poll_rc = 0;

    /* 7. Acquisition-time deadline: a poll returning pin_acq_age_ms=1500 under hwmon_poll_ms=2000
     *    leaves only 500 ms of served lifetime (expires past 2000 ms total age, not 3500 ms),
     *    and pin_acq_age_ms>=2000 is rejected immediately on publication. */
    mock_set_hwmon_poll_ms(2000);
    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.valid_mask = NV_RS_HWMON_VALID_PIN_TELEMETRY;
    mock_sample.pin_valid_mask = 0x01;
    mock_sample.pin_source = NV_RS_HWMON_PIN_SRC_PMGR_RAIL;
    mock_sample.curr_pin_ma[0] = 4321;
    mock_sample.in_pin_mv[0] = 12100;
    mock_sample.pin_acq_age_ms = 1500;
    mock_jiffies += 2500;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 4321,
          "aged pin sample (1500ms) served while total age < 2000ms");
    mock_jiffies += 400; /* total age = 1900 ms < 2000 ms; throttled poll skipped */
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 4321,
          "aged pin sample remains valid at 1900ms total age");
    mock_jiffies += 200; /* total age = 2100 ms >= 2000 ms; throttled poll skipped */
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "aged pin sample expires past 2000ms acquisition deadline");
    mock_sample.pin_acq_age_ms = 2000;
    mock_jiffies += 2500;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "pin sample already >= 2000ms old is rejected on publication");

    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
    mock_set_hwmon_12vhpwr_pins(0);
}

static struct device mock_dev_other;
static u32 preempt_target_gpu;
static u32 preempt_reassigned_gpu;
static int preempt_seed_temp_mc;
static int preempt_seed_mem_mhz;
static u8 preempt_seed_pin_src;
static bool preempt_rehome_target;
static u32 preempt_seed_fan_mask;
static u32 preempt_seed_fan_pwm;
static u32 preempt_seed_fan_rpm;

static void preempt_reassign_slot(void)
{
    struct nv_rs_hwmon_sample seed;
    u32 seed_gpu;

    nv_rs_hwmon_unregister_dev(&mock_dev);
    if (preempt_rehome_target) {
        assert(nv_rs_hwmon_register_dev(&mock_dev_other, preempt_reassigned_gpu) == 0);
        assert(nv_rs_hwmon_register_dev(&mock_dev, preempt_target_gpu) == 0);
        seed_gpu = preempt_target_gpu;
    } else {
        assert(nv_rs_hwmon_register_dev(&mock_dev, preempt_reassigned_gpu) == 0);
        seed_gpu = preempt_reassigned_gpu;
    }
    memset(&seed, 0, sizeof(seed));
    if (preempt_seed_temp_mc > 0) {
        seed.temp_mc = preempt_seed_temp_mc;
        seed.valid_mask |= NV_RS_HWMON_VALID_TEMP;
    }
    if (!preempt_rehome_target && preempt_seed_mem_mhz > 0) {
        seed.mem_mhz = preempt_seed_mem_mhz;
        seed.valid_mask |= NV_RS_HWMON_VALID_MEM_CLK;
    }
    if (!preempt_rehome_target && preempt_seed_pin_src != NV_RS_HWMON_PIN_SRC_NONE) {
        seed.pin_source = preempt_seed_pin_src;
        seed.pin_valid_mask = 0x1;
        seed.curr_pin_ma[0] = 1500;
        seed.in_pin_mv[0] = 12100;
        seed.valid_mask |= NV_RS_HWMON_VALID_PIN_TELEMETRY;
    }
    if (seed.valid_mask)
        nv_rs_hwmon_update_sample(seed_gpu, &seed);
    if (preempt_seed_fan_mask)
        nv_rs_hwmon_update_fan(seed_gpu, preempt_seed_fan_mask,
                               preempt_seed_fan_pwm, preempt_seed_fan_rpm);
}

static void preempt_mark_removing(void)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(&mock_dev);
    WRITE_ONCE(slot->removing, true);
}

static void test_reregister_does_not_reinit_sample_lock(void)
{
    struct nv_rs_hwmon_sample s;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_slots[0].sample_lock.initialized == 1 &&
          nv_rs_hwmon_slots[NV_RS_HWMON_MAX_GPUS - 1].sample_lock.initialized == 1,
          "all slots carry statically initialized sample_lock");
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 41) == 0, "register initial slot");
    CHECK(mock_spin_lock_inits == 0, "register uses statically initialized sample_lock");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* Failed hwmon_device_register_with_info() rolls back slot ownership cleanly. */
    mock_register_err = -ENOMEM;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 42) == -ENOMEM,
          "register_dev propagates hwmon_device_register_with_info failure");
    memset(&s, 0, sizeof(s));
    s.temp_mc = 66000;
    s.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(42, &s);
    CHECK(!READ_ONCE(nv_rs_hwmon_slots[0].in_use) &&
          READ_ONCE(nv_rs_hwmon_slots[0].reg_seq) == 0 &&
          atomic_read(&nv_rs_hwmon_slots[0].valid_mask) == 0 &&
          nv_rs_hwmon_slots[0].mirror_seq == 0,
          "rolled-back slot is unowned and ignores direct update_sample");

    /* Reusing the rolled-back slot succeeds without lock re-init and with clean telemetry. */
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 42) == 0, "re-register rolled-back slot");
    CHECK(mock_spin_lock_inits == 0, "re-register never calls spin_lock_init on sample_lock");
    CHECK(read_temp() == -ENODATA, "reused rolled-back slot starts with cleared telemetry");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_preempted_direct_publishers_recheck_slot_under_lock(void)
{
    struct nv_rs_hwmon_sample s;
    struct nv_rs_hwmon_slot *slot;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    memset(&mock_dev_other, 0, sizeof(mock_dev_other));

    /* 1. update_sample preempted across unregister + reuse for another GPU. */
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 51) == 0, "register gpu 51");
    preempt_rehome_target = false;
    preempt_reassigned_gpu = 52;
    preempt_seed_temp_mc = 44000;
    preempt_seed_mem_mhz = 5505;
    preempt_seed_pin_src = NV_RS_HWMON_PIN_SRC_NONE;
    memset(&s, 0, sizeof(s));
    s.temp_mc = 99000;
    s.valid_mask = NV_RS_HWMON_VALID_TEMP;
    mock_before_spin_lock = preempt_reassign_slot;
    nv_rs_hwmon_update_sample(51, &s);
    CHECK(read_temp() == 44000, "preempted update_sample does not overwrite reassigned GPU");

    /* 2a. Same-ID, same-slot ABA re-registration before spin_lock_irqsave. */
    preempt_reassigned_gpu = 52;
    preempt_seed_temp_mc = 46000;
    preempt_seed_mem_mhz = 5505;
    preempt_seed_pin_src = NV_RS_HWMON_PIN_SRC_NONE;
    s.temp_mc = 98000;
    mock_before_spin_lock = preempt_reassign_slot;
    nv_rs_hwmon_update_sample(52, &s);
    CHECK(read_temp() == 46000,
          "same-ID same-slot ABA before lock drops stale publisher and keeps newer reading");

    /* 2b. Same-ID, same-slot ABA during unlocked lookup (between reg_seq read and gpu_id check):
     * reg_seq was captured first, so matching the new registration's gpu_id still fails
     * the under-lock reg_seq check and drops the stale sample. */
    preempt_reassigned_gpu = 52;
    preempt_seed_temp_mc = 47000;
    preempt_seed_mem_mhz = 5505;
    preempt_seed_pin_src = NV_RS_HWMON_PIN_SRC_NONE;
    s.temp_mc = 96000;
    /* Skip pass-0 entry smp_rmb(); fire inside slot 0's nv_rs_hwmon_slot_serves()
     * right after reading old reg_seq and before checking in_use/removing/gpu_id. */
    mock_smp_rmb_skip = 1;
    mock_on_smp_rmb = preempt_reassign_slot;
    nv_rs_hwmon_update_sample(52, &s);
    CHECK(mock_on_smp_rmb == NULL, "unlocked-lookup ABA preemption hook fired");
    CHECK(read_temp() == 47000,
          "same-ID same-slot ABA during unlocked lookup drops stale publisher and keeps newer reading");

    /* 2c. Same-ID, same-slot ABA during sample preparation (at now = jiffies, before
     * nv_rs_hwmon_lock_slot_at() is even entered): max_reg_seq was captured at function
     * entry, so re-registering GPU 52 during sample prep still rejects the stale sample. */
    preempt_reassigned_gpu = 52;
    preempt_seed_temp_mc = 48000;
    preempt_seed_mem_mhz = 5505;
    preempt_seed_pin_src = NV_RS_HWMON_PIN_SRC_NONE;
    s.temp_mc = 94000;
    mock_on_jiffies = preempt_reassign_slot;
    nv_rs_hwmon_update_sample(52, &s);
    CHECK(mock_on_jiffies == NULL, "sample-prep ABA preemption hook fired at jiffies read");
    CHECK(read_temp() == 48000,
          "same-ID same-slot ABA during sample prep drops stale publisher and keeps newer reading");

    /* 3. invalidate_mem_clk preempted across unregister + reuse for another GPU. */
    preempt_reassigned_gpu = 53;
    preempt_seed_temp_mc = 0;
    preempt_seed_mem_mhz = 5505;
    preempt_seed_pin_src = NV_RS_HWMON_PIN_SRC_NONE;
    mock_before_spin_lock = preempt_reassign_slot;
    nv_rs_hwmon_invalidate_mem_clk(52);
    slot = dev_get_drvdata(&mock_dev);
    CHECK((atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_MEM_CLK) != 0 &&
          atomic_read(&slot->mem_mhz) == 5505,
          "preempted invalidate_mem_clk does not clear reassigned GPU clock");

    /* 4. mark_polled preempted across unregister + reuse for another GPU. */
    preempt_reassigned_gpu = 54;
    preempt_seed_temp_mc = 0;
    preempt_seed_mem_mhz = 0;
    preempt_seed_pin_src = NV_RS_HWMON_PIN_SRC_NONE;
    mock_before_spin_lock = preempt_reassign_slot;
    nv_rs_hwmon_mark_polled(53);
    slot = dev_get_drvdata(&mock_dev);
    CHECK(READ_ONCE(slot->gpu_id) == 54 && !READ_ONCE(slot->attempted),
          "preempted mark_polled does not stamp reassigned GPU 54");
    mock_jiffies += 25;
    nv_rs_hwmon_mark_polled(54);
    CHECK(READ_ONCE(slot->attempted) && READ_ONCE(slot->last_poll_jiffies) == mock_jiffies,
          "uncontended mark_polled stamps active GPU 54 and updates last_poll_jiffies");

    /* 5. bound_pin_source preempted across unregister + reuse for another GPU. */
    preempt_reassigned_gpu = 55;
    preempt_seed_temp_mc = 0;
    preempt_seed_mem_mhz = 0;
    preempt_seed_pin_src = NV_RS_HWMON_PIN_SRC_PMGR_RAIL;
    mock_before_spin_lock = preempt_reassign_slot;
    CHECK(nv_rs_hwmon_bound_pin_source(54) == NV_RS_HWMON_PIN_SRC_NONE,
          "preempted bound_pin_source does not read reassigned GPU pin source");
    CHECK(nv_rs_hwmon_bound_pin_source(55) == NV_RS_HWMON_PIN_SRC_PMGR_RAIL,
          "undisturbed bound_pin_source returns active GPU pin source");

    /* 6. Slot marked removing while preempted before sample_lock. */
    mock_before_spin_lock = preempt_mark_removing;
    nv_rs_hwmon_update_sample(55, &s);
    CHECK(nv_rs_hwmon_bound_pin_source(55) == NV_RS_HWMON_PIN_SRC_NONE,
          "bound_pin_source ignores slot marked removing");
    slot = dev_get_drvdata(&mock_dev);
    WRITE_ONCE(slot->removing, false);
    CHECK(read_temp() == -ENODATA,
          "preempted update_sample during removal stores nothing");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* 7. Same-ID re-registration into another slot while preempted before lock:
     * earlier registration ended, so stale sample is dropped and neither slot is overwritten. */
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 60) == 0, "register gpu 60 in slot 0");
    preempt_rehome_target = true;
    preempt_target_gpu = 60;
    preempt_reassigned_gpu = 61;
    preempt_seed_temp_mc = 55000;
    memset(&s, 0, sizeof(s));
    s.temp_mc = 97000;
    s.valid_mask = NV_RS_HWMON_VALID_TEMP;
    mock_before_spin_lock = preempt_reassign_slot;
    nv_rs_hwmon_update_sample(60, &s);
    CHECK(read_temp_value(&mock_dev_other, 0) == -ENODATA,
          "replacement gpu 61 in slot 0 stays untouched");
    CHECK(read_temp() == 55000,
          "cross-slot re-registration drops stale publisher and preserves new registration reading");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    nv_rs_hwmon_unregister_dev(&mock_dev_other);

    /* 8. Cross-slot ABA during the unlocked scan itself: GPU 60 starts in slot 0.
     * Preemption fires at slot 0's smp_rmb() inside nv_rs_hwmon_slot_serves()
     * (after reading slot 0's old reg_seq and before reading gpu_id), unregisters
     * GPU 60, assigns slot 0 to GPU 61, and re-registers GPU 60 in slot 1 with
     * fresh 56 C telemetry. Resumed lookup rejects slot 0 (gpu_id == 61) and also
     * rejects slot 1 (new reg_seq > entry max_reg_seq), preserving 56 C. */
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 60) == 0, "register gpu 60 in slot 0 (unlocked cross-slot ABA)");
    preempt_rehome_target = true;
    preempt_target_gpu = 60;
    preempt_reassigned_gpu = 61;
    preempt_seed_temp_mc = 56000;
    memset(&s, 0, sizeof(s));
    s.temp_mc = 95000;
    s.valid_mask = NV_RS_HWMON_VALID_TEMP;
    /* Skip entry smp_rmb(); fire inside slot 0's nv_rs_hwmon_slot_serves(). */
    mock_smp_rmb_skip = 1;
    mock_on_smp_rmb = preempt_reassign_slot;
    nv_rs_hwmon_update_sample(60, &s);
    CHECK(mock_on_smp_rmb == NULL, "unlocked-scan cross-slot ABA hook fired deterministically");
    CHECK(read_temp_value(&mock_dev_other, 0) == -ENODATA,
          "unlocked-scan cross-slot ABA leaves replacement gpu 61 in slot 0 untouched");
    CHECK(read_temp() == 56000,
          "unlocked-scan cross-slot ABA drops stale publisher and keeps slot 1 fresh reading");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    nv_rs_hwmon_unregister_dev(&mock_dev_other);
    mock_set_hwmon_poll_ms(500);
}

static void test_fan_pwm_and_rpm_channels(void)
{
    long val = -1;
    u32 pwm_cfg = 0;
    u32 fan_cfg = 0;
    size_t i;

    reset_slot();
    preempt_seed_fan_mask = 0;
    preempt_seed_fan_pwm = 0;
    preempt_seed_fan_rpm = 0;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 65) == 0, "register fan test slot");
    CHECK(mock_registered_chip != NULL && mock_registered_chip->info != NULL,
          "hwmon chip info registered");
    for (i = 0; mock_registered_chip && mock_registered_chip->info[i] != NULL; i++) {
        if (mock_registered_chip->info[i]->type == hwmon_pwm)
            pwm_cfg = mock_registered_chip->info[i]->config[0];
        else if (mock_registered_chip->info[i]->type == hwmon_fan)
            fan_cfg = mock_registered_chip->info[i]->config[0];
    }
    CHECK(pwm_cfg == HWMON_PWM_INPUT && (pwm_cfg & BIT(hwmon_pwm_input)) != 0 &&
          hwmon_pwm_input == 0,
          "registered pwm channel table exposes HWMON_PWM_INPUT at bit 0");
    CHECK(fan_cfg == HWMON_F_INPUT && (fan_cfg & BIT(hwmon_fan_input)) != 0 &&
          hwmon_fan_input == 1,
          "registered fan channel table exposes HWMON_F_INPUT at bit 1");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_pwm, hwmon_pwm_input, 0) == 0444,
          "pwm1 visible");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_fan, hwmon_fan_input, 0) == 0444,
          "fan1_input visible");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == -ENODATA,
          "pwm1 starts -ENODATA");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == -ENODATA,
          "fan1_input starts -ENODATA");

    /* Fan samples use the 2000 ms mirror TTL even when hwmon_poll_ms is short (100 ms ->
     * 1200 ms active-poll TTL): both inputs stay fresh at MIRROR_MAX_AGE_MS - 1 and expire
     * at MIRROR_MAX_AGE_MS. */
    mock_set_hwmon_poll_ms(100);
    nv_rs_hwmon_update_fan(65, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 76, 1320);
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == 0 && val == 76,
          "pwm1 serves live value");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == 0 && val == 1320,
          "fan1_input serves live RPM");

    mock_jiffies += msecs_to_jiffies(NV_RS_HWMON_MIRROR_MAX_AGE_MS - 1);
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == 0 && val == 76,
          "pwm1 stays valid at MIRROR_MAX_AGE_MS - 1 under short hwmon_poll_ms=100");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == 0 && val == 1320,
          "fan1_input stays valid at MIRROR_MAX_AGE_MS - 1 under short hwmon_poll_ms=100");

    mock_jiffies += msecs_to_jiffies(1);
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == -ENODATA,
          "stale pwm1 returns -ENODATA at MIRROR_MAX_AGE_MS");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == -ENODATA,
          "stale fan1_input returns -ENODATA at MIRROR_MAX_AGE_MS");

    /* Clamping and partial clear */
    nv_rs_hwmon_update_fan(65, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 76, 1320);
    nv_rs_hwmon_update_fan(65, NV_RS_HWMON_FAN_VALID_PWM, 300, 0);
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == 0 && val == 255,
          "pwm1 clamps to 255");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == -ENODATA,
          "omitted RPM bit clears fan1_input");

    /* Symmetric partial clear: RPM only clears pwm1 while keeping fan1_input readable */
    nv_rs_hwmon_update_fan(65, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 76, 1320);
    nv_rs_hwmon_update_fan(65, NV_RS_HWMON_FAN_VALID_RPM, 0, 1480);
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == -ENODATA,
          "omitted PWM bit clears pwm1");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == 0 && val == 1480,
          "fan1_input stays readable on RPM-only update");

    /* Passive card clear */
    nv_rs_hwmon_update_fan(65, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 53, 1100);
    nv_rs_hwmon_update_fan(65, 0, 0, 0);
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == -ENODATA,
          "cleared pwm1 returns -ENODATA");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == -ENODATA,
          "cleared fan1_input returns -ENODATA");

    /* Preempted fan update across unregister + same-ID re-registration must not overwrite
     * either the replacement GPU or the freshly seeded rehomed GPU 65. */
    nv_rs_hwmon_update_fan(65, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 80, 1400);
    preempt_rehome_target = true;
    preempt_target_gpu = 65;
    preempt_reassigned_gpu = 66;
    preempt_seed_temp_mc = 0;
    preempt_seed_mem_mhz = 0;
    preempt_seed_pin_src = NV_RS_HWMON_PIN_SRC_NONE;
    preempt_seed_fan_mask = NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM;
    preempt_seed_fan_pwm = 88;
    preempt_seed_fan_rpm = 1450;
    mock_before_spin_lock = preempt_reassign_slot;
    nv_rs_hwmon_update_fan(65, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 200, 3000);
    CHECK(nv_rs_hwmon_read(&mock_dev_other, hwmon_pwm, hwmon_pwm_input, 0, &val) == -ENODATA,
          "preempted update_fan leaves replacement gpu 66 pwm1 untouched");
    CHECK(nv_rs_hwmon_read(&mock_dev_other, hwmon_fan, hwmon_fan_input, 0, &val) == -ENODATA,
          "preempted update_fan leaves replacement gpu 66 fan1_input untouched");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == 0 && val == 88,
          "preempted update_fan drops stale write and preserves rehomed gpu 65 pwm1");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == 0 && val == 1450,
          "preempted update_fan drops stale write and preserves rehomed gpu 65 fan1_input");

    /* Preempted stale clear (fan_mask=0) during unlocked scan: seed live PWM and RPM on the
     * replacement registration of gpu 65 inside the hook AFTER re-registration, then assert
     * both seeded readings survive immediately after the stale clear returns. */
    nv_rs_hwmon_unregister_dev(&mock_dev_other);
    preempt_rehome_target = true;
    preempt_target_gpu = 65;
    preempt_reassigned_gpu = 67;
    preempt_seed_fan_mask = NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM;
    preempt_seed_fan_pwm = 92;
    preempt_seed_fan_rpm = 1550;
    mock_smp_rmb_skip = 1;
    mock_on_smp_rmb = preempt_reassign_slot;
    nv_rs_hwmon_update_fan(65, 0, 0, 0);
    CHECK(mock_on_smp_rmb == NULL, "update_fan ABA hook fired deterministically");
    CHECK(nv_rs_hwmon_read(&mock_dev_other, hwmon_pwm, hwmon_pwm_input, 0, &val) == -ENODATA,
          "preempted clear update_fan leaves replacement gpu 67 pwm1 untouched");
    CHECK(nv_rs_hwmon_read(&mock_dev_other, hwmon_fan, hwmon_fan_input, 0, &val) == -ENODATA,
          "preempted clear update_fan leaves replacement gpu 67 fan1_input untouched");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == 0 && val == 92,
          "preempted clear update_fan preserves post-reregistration rehomed gpu 65 pwm1");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == 0 && val == 1550,
          "preempted clear update_fan preserves post-reregistration rehomed gpu 65 fan1_input");

    nv_rs_hwmon_update_fan(65, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 95, 1600);
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_pwm, hwmon_pwm_input, 0, &val) == 0 && val == 95,
          "fresh update_fan still serves rehomed gpu 65 pwm1");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_fan, hwmon_fan_input, 0, &val) == 0 && val == 1600,
          "fresh update_fan still serves rehomed gpu 65 fan1_input");

    preempt_seed_fan_mask = 0;
    preempt_seed_fan_pwm = 0;
    preempt_seed_fan_rpm = 0;
    mock_set_hwmon_poll_ms(500);
    nv_rs_hwmon_unregister_dev(&mock_dev);
    nv_rs_hwmon_unregister_dev(&mock_dev_other);
}

static void test_incremental_mirror_poll_preserves_other_channels_and_fails_closed_on_eio(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 66) == 0, "incremental poll register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 31000;
    m.power_uw = 28000000u;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_POWER;
    nv_rs_hwmon_update_sample(66, &m);

    /* Provider publishes temp incrementally via nv_rs_hwmon_update_sample and returns -ENODEV:
     * hwmon_adapter.c must serve the refreshed temp, preserve mirrored power, and rate-limit
     * immediate repeat reads via last_poll_jiffies/attempted. */
    mock_poll_publishes = 1;
    mock_poll_rc = -ENODEV;
    mock_jiffies += 500;
    CHECK(read_temp() == 42000, "incremental poll refreshes temp_mc");
    CHECK(mock_poll_calls == 1, "incremental poll ran once");
    CHECK(read_power() == 28000000, "incremental poll preserves mirrored power_uw");
    CHECK(mock_poll_calls == 1, "immediate power read is rate-limited after -ENODEV");
    CHECK(read_temp() == 42000, "immediate repeat temp read stays fresh");
    CHECK(mock_poll_calls == 1, "immediate repeat temp read is rate-limited");

    /* Continued incremental temp-only polls keep temp_mc fresh past the 2000 ms mirror TTL
     * without extending power_uw's independent age bound. */
    for (int step = 0; step < 3; step++) {
        mock_jiffies += 600;
        CHECK(read_temp() == 42000, "continued incremental poll refreshes temp_mc");
    }
    CHECK(mock_poll_calls == 4, "each interval triggered one incremental poll");
    CHECK(read_power() == -ENODATA, "untouched power_uw expires independently despite temp refreshes");

    /* Re-mirror fresh power_uw, then verify -EIO fails closed and invalidates both live channels. */
    memset(&m, 0, sizeof(m));
    m.power_uw = 28000000u;
    m.valid_mask = NV_RS_HWMON_VALID_POWER;
    nv_rs_hwmon_update_sample(66, &m);
    CHECK(read_power() == 28000000, "re-mirrored power_uw is readable before -EIO");

    mock_poll_publishes = 0;
    mock_poll_rc = -5;
    mock_jiffies += 500;
    CHECK(read_temp() == -ENODATA, "eio after incremental poll invalidates temp_mc");
    CHECK(mock_poll_calls == 5, "eio poll attempted after interval");
    CHECK(read_power() == -ENODATA, "eio after incremental poll invalidates power_uw");

    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_gv100_fan_slots(unsigned int poll_ms)
{
    struct pci_bus bus = { .number = 1 };
    struct pci_dev quadro = init_pci_dev(&bus, 0, 0x1dba);
    struct pci_dev tesla = init_pci_dev(&bus, 8, 0x1db4);
    u32 quadro_id = nv_rs_pci_dev_id32(&quadro);
    u32 tesla_id = nv_rs_pci_dev_id32(&tesla);

    reset_slot();
    mock_set_hwmon_poll_ms(poll_ms);
    quadro.dev.pci = &quadro;
    tesla.dev.pci = &tesla;
    CHECK(nv_rs_hwmon_register(&quadro) == 0, "register Quadro slot");
    CHECK(nv_rs_hwmon_register(&tesla) == 0, "register Tesla slot");
    nv_rs_hwmon_worker_session_open(&quadro.dev);
    nv_rs_hwmon_update_fan(quadro_id, NV_RS_HWMON_FAN_VALID_PWM, 64, 0);
    check_fan_channels(&quadro.dev, -ENODATA, -ENODATA);
    nv_rs_hwmon_worker_ready(&quadro.dev);
    start_hwmon_worker(&tesla.dev);
    publish_worker_sample(tesla_id, NV_RS_HWMON_WORKER_DIE, ktime_get_ns(), true, 37000);
    CHECK(read_temp_value(&tesla.dev, 0) == 37000, "Tesla publishes non-fan telemetry");
    check_fan_channels(&quadro.dev, -ENODATA, -ENODATA);

    nv_rs_hwmon_update_fan(quadro_id, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 64, 1320);
    check_fan_channels(&quadro.dev, 64, 1320);
    check_fan_channels(&tesla.dev, -ENODATA, -ENODATA);

    /* An independent producer can deliver valid duty with no tach reading.
     * The invalid RPM payload is deliberately nonzero. */
    nv_rs_hwmon_update_fan(quadro_id, NV_RS_HWMON_FAN_VALID_PWM, 191, 1840);
    check_fan_channels(&quadro.dev, 191, -ENODATA);
    check_fan_channels(&tesla.dev, -ENODATA, -ENODATA);

    nv_rs_hwmon_update_fan(quadro_id, NV_RS_HWMON_FAN_VALID_RPM, 64, 1840);
    check_fan_channels(&quadro.dev, -ENODATA, 1840);
    check_fan_channels(&tesla.dev, -ENODATA, -ENODATA);

    nv_rs_hwmon_update_fan(quadro_id, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 191, 0);
    check_fan_channels(&quadro.dev, 191, 0);
    check_fan_channels(&tesla.dev, -ENODATA, -ENODATA);

    nv_rs_hwmon_update_fan(quadro_id, 0, 0, 0);
    check_fan_channels(&quadro.dev, -ENODATA, -ENODATA);
    check_fan_channels(&tesla.dev, -ENODATA, -ENODATA);
    CHECK(mock_poll_calls == 0 && mock_rmapi_lock_calls == 0, "fan reads do not poll either board");
    nv_rs_hwmon_unregister_dev(&tesla.dev);
    nv_rs_hwmon_unregister_dev(&quadro.dev);
}

static const u32 legacy_gpu_id = 101;

static void open_slot(void)
{
    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, legacy_gpu_id) == 0, "register replay slot");
}

static void check_extra(ssize_t (*show)(struct device *, struct device_attribute *, char *),
                        const char *want, const char *label)
{
    char buf[4096]; /* The host sysfs_emit stub uses this buffer size. */
    ssize_t rc = show(&mock_dev, NULL, buf);

    CHECK(want ? rc == (ssize_t)strlen(want) && strcmp(buf, want) == 0 : rc == -ENODATA,
          label);
}

static void replay_maxwell(void)
{
    open_slot();
    /* #2995, K2200 integration build. Re-inject its client duty at
     * the publisher boundary. The report supplies no tach sample. */
    nv_rs_hwmon_update_fan(legacy_gpu_id, NV_RS_HWMON_FAN_VALID_PWM, 76, 0);
    check_fan_channels(&mock_dev, 76, -ENODATA);
    nv_rs_hwmon_set_limits(legacy_gpu_id, 0, 96, 101);
    CHECK(read_temp_max() == 96000 && read_temp_crit() == 101000, "K2200 historical limits");

    /* Synthetic samples with an actual zero payload and valid bits. These
     * demonstrate the read contract, without establishing physical fan stop. */
    nv_rs_hwmon_update_fan(legacy_gpu_id, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 0, 0);
    check_fan_channels(&mock_dev, 0, 0);
    nv_rs_hwmon_unregister_dev(&mock_dev);

    open_slot();
    /* #2995 comment 8167142740, M10. Its enabled controller reports
     * 20–35% duty, but there is no fan publisher in this passive replay. */
    nv_rs_hwmon_set_limits(legacy_gpu_id, 0, 91, 96);
    CHECK(read_temp_max() == 91000 && read_temp_crit() == 96000, "M10 historical limits");
    check_fan_channels(&mock_dev, -ENODATA, -ENODATA);
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void replay_gp104(void)
{
    /* Client values from docs/FIELD-REPORT-gtx-1080-gp104.md.
     * Temperature phases and utilization observations were reported
     * separately. The mask replays presence, without identifying the source. */
    struct nv_rs_hwmon_sample values = {
        .valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_VOLT |
                      NV_RS_HWMON_VALID_GPC_CLK | NV_RS_HWMON_VALID_MEM_CLK |
                      NV_RS_HWMON_VALID_GPU_UTIL | NV_RS_HWMON_VALID_MEM_UTIL,
        .volt_mv = 943,
        .gpc_mhz = 1733,
        .mem_mhz = 4513,
        .gpu_util_pct = 0,
        .mem_util_pct = 0,
    };
    const s32 temperatures[] = {42000, 61000, 66000};
    long voltage;

    open_slot();
    check_extra(mem_util_pct_show, NULL, "GP104 cold utilization unavailable");
    for (size_t i = 0; i < sizeof(temperatures) / sizeof(temperatures[0]); i++) {
        values.temp_mc = temperatures[i];
        nv_rs_hwmon_update_sample(legacy_gpu_id, &values);
        CHECK(read_temp() == temperatures[i], "GP104 historical die temperature");
    }
    CHECK(read_volt(&mock_dev, &voltage) == 0 && voltage == 943, "GP104 reported voltage");
    check_extra(gpc_clock_mhz_show, "1733\n", "GP104 reported GPC clock");
    check_extra(mem_clock_mhz_show, "4513\n", "GP104 reported memory clock");
    check_extra(gpu_util_pct_show, "0\n", "GP104 reported idle GPU zero");
    check_extra(mem_util_pct_show, "0\n", "GP104 reported FB zero, unknown origin");
    values.gpu_util_pct = 48;
    nv_rs_hwmon_update_sample(legacy_gpu_id, &values);
    check_extra(gpu_util_pct_show, "48\n", "GP104 reported post-workload GPU utilization");
    check_extra(mem_util_pct_show, "0\n", "GP104 reported FB zero beside nonzero GPU utilization");
    CHECK(read_power() == -ENODATA, "GP104 unavailable power draw");
    CHECK(read_power_cap() == -ENODATA, "GP104 unavailable power cap");
    CHECK(read_temp_max() == -ENODATA, "GP104 unavailable slowdown limit");
    CHECK(read_temp_crit() == -ENODATA, "GP104 unavailable shutdown limit");
    check_extra(pstate_show, NULL, "GP104 unavailable pstate");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_invalidated_temp_limits_clear_only_temp_thresholds(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 68) == 0, "register temp limit invalidation slot");
    nv_rs_hwmon_set_limits(68, 95000, 93, 96);
    CHECK(read_power_cap() == 95000000, "power_cap set before temp limit invalidation");
    CHECK(read_temp_max() == 93000 && read_temp_crit() == 96000,
          "temp limits set before invalidation");
    nv_rs_hwmon_invalidate_temp_limits(68);
    CHECK(read_power_cap() == 95000000, "power_cap preserved across temp limit invalidation");
    CHECK(read_temp_max() == -ENODATA && read_temp_crit() == -ENODATA,
          "temp_max and temp_crit cleared by invalidation");
    nv_rs_hwmon_set_limits(68, 0, 91, 0);
    CHECK(read_temp_max() == 91000 && read_temp_crit() == -ENODATA,
          "partial temp limit republish keeps cleared sibling invalid");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

#else /* !IS_ENABLED(CONFIG_HWMON) */

static int failures;

#define CHECK(cond, what)                                                     \
    do {                                                                      \
        if (cond) {                                                           \
            printf("PASS %s\n", what);                                        \
        } else {                                                              \
            printf("FAIL %s\n", what);                                        \
            failures++;                                                       \
        }                                                                     \
    } while (0)

static void test_disabled_hwmon_stubs(void)
{
    struct nv_rs_hwmon_sample m;

    memset(&m, 0, sizeof(m));
    memset(&mock_hwmon, 0, sizeof(mock_hwmon));
    CHECK(nv_rs_hwmon_12vhpwr_pins() == 0, "disabled hwmon reports hwmon_12vhpwr_pins=0");
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 77) == 0, "disabled register_dev succeeds as no-op");
    CHECK(nv_rs_hwmon_register_dev_poll(&mock_dev, 77, NULL, NULL) == 0,
          "disabled register_dev_poll succeeds as no-op");
    nv_rs_hwmon_update(77, 50, 10000, 900000, 1200, 1600, 50, 20);
    nv_rs_hwmon_worker_session_open(&mock_dev);
    nv_rs_hwmon_worker_ready(&mock_dev);
    for (u32 channel = 0; channel < NV_RS_HWMON_WORKER_COUNT; channel++) {
        CHECK(nv_rs_hwmon_worker_begin(77, channel) == 0, "disabled hwmon returns no acquisition ID");
        nv_rs_hwmon_worker_update(77, channel, 1, 1, true, 64);
    }
    nv_rs_hwmon_publish_gv100_thermal_limits(NULL, 88000, 90000, true);
    nv_rs_hwmon_worker_stop(&mock_dev);
    nv_rs_hwmon_update_fan(77, NV_RS_HWMON_FAN_VALID_PWM | NV_RS_HWMON_FAN_VALID_RPM, 64, 1200);
    nv_rs_hwmon_update_sample(77, &m);
    nv_rs_hwmon_mark_polled(77);
    nv_rs_hwmon_invalidate_volt(77);
    nv_rs_hwmon_invalidate_temp(77);
    nv_rs_hwmon_set_limits(77, 15000, 85, 95);
    nv_rs_hwmon_invalidate_temp_limits(77);
    nv_rs_hwmon_unregister_dev(&mock_dev);
    CHECK(nv_rs_hwmon_register(NULL) == 0, "disabled pci register succeeds as no-op");
    nv_rs_hwmon_unregister(NULL);
    CHECK(nv_rs_hwmon_poll_ms() == 0 && !mock_hwmon.registered,
          "compiled-out hwmon has no observer or registered readers");
}

#endif /* IS_ENABLED(CONFIG_HWMON) */

int main(void)
{
    failures = 0;
#if IS_ENABLED(CONFIG_HWMON)
    test_gv100_fan_slots(0);
    test_gv100_fan_slots(500);
    replay_maxwell();
    replay_gp104();
    test_successful_equal_temperatures();
    test_first_read_error_and_recovery();
    test_repeated_read_errors();
    test_partial_sample_without_temperature();
    test_invalidated_voltage_is_gone_at_once();
    test_invalidated_memory_clock_is_gone_at_once();
    test_invalidated_temp_is_gone_at_once();
    test_poll_does_not_restore_an_invalidated_voltage();
    test_passive_mirror_expiry();
    test_cold_retry_throttling();
    test_concurrent_mirror_beats_failed_poll();
    test_static_limits_survive_failures();
    test_limits_only_mirror_does_not_suppress_invalidation();
    test_temperature_age_is_independent_of_other_telemetry();
    test_unsupported_polling_keeps_bounded_mirror_and_recovers();
    test_mark_polled_never_claims_temperature_freshness();
    test_failed_poll_ignores_untrusted_sample_bits();
    test_mirror_is_incremental();
    test_non_temp_mirror_does_not_block_poll_temperature();
    test_poll_stale_temp_does_not_overwrite_newer_mirror_temp();
    test_static_limits_arrive_via_successful_polls();
    test_long_poll_interval_honors_request_and_exposes_expiry();
    test_intermediate_poll_interval_returns_enodata_then_recovers();
    test_default_interval_never_starves_a_healthy_provider();
    test_cold_start_acquires_immediately();
    test_stale_and_dormant_channels_never_serve_beyond_the_bound();
    test_live_limits_expire_and_are_dropped_without_a_provider();
    test_static_limits_on_a_live_limits_slot_keep_no_age_bound();
    test_live_limits_provider_is_observed_between_reads();
    test_source_dated_values_expire_from_their_measurement();
    test_source_dated_values_of_an_earlier_session_are_dropped();
    test_source_dated_values_expire_despite_a_delayed_handoff();
    test_an_expired_live_limit_keeps_the_static_cap();
    test_expired_live_limits_keep_the_provider_observed();
    test_observer_quiesces_and_resumes_after_limit_reads();
    test_observer_poll_disable_and_device_rebind();
    test_unregister_drain_skips_poll_and_keeps_gpu_id();
    test_removal_during_failing_poll_returns_enodata();
    test_custom_poll_callback_live_gpc_clock();
    test_temp1_label_selection();
    test_hotspot_and_vram_temp_channels();
    test_gv100_worker_startup();
    test_gv100_worker_hbm();
    test_gv100_worker_voltage_lifecycle();
    test_gv100_worker_thermal_limits();
    test_gv100_worker_die();
    test_gv100_worker_power();
    test_gv100_worker_pcie_inputs();
    test_12vhpwr_pin_and_pmgr_rail_channels();
    test_reregister_does_not_reinit_sample_lock();
    test_preempted_direct_publishers_recheck_slot_under_lock();
    test_fan_pwm_and_rpm_channels();
    test_incremental_mirror_poll_preserves_other_channels_and_fails_closed_on_eio();
    test_invalidated_temp_limits_clear_only_temp_thresholds();
#else
    test_disabled_hwmon_stubs();
#endif
    printf("%s\n", failures ? "FAILED" : "ALL PASSED");
    return failures ? 1 : 0;
}
