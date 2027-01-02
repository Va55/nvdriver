#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <pthread.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <string.h>
#include "linux/types.h"
#include <string.h>

/* PCIe override fixture: real kernel fixtures disable the override via a
 * per-BDF map entry; the adapter's direct unit tests pass a null PCI token and
 * use the global Gen3 request and upstream baseline 1. */
u32 nv_rs_pci_upstream_max_gen(void *pci) { (void)pci; return 3; }
int nv_rs_pci_upstream_get_target_gen(void *pci)
{
    return pci ? 0 : 1;
}
int nv_rs_pci_upstream_set_target_gen(void *pci, u32 gen)
{
    (void)pci;
    if (gen < 1 || gen > 5)
        return -EINVAL;
    return 0;
}
static uint8_t fixture_pci_bus, fixture_pci_dev, fixture_pci_func;
static bool fixture_pci_bdf_fail;
static u32 fixture_force_pcie_gen;
static uint8_t fixture_force_pcie_gen_map[256];
static size_t fixture_force_pcie_gen_map_len;
void fixture_pci_bdf_set(uint8_t bus, uint8_t dev, uint8_t func)
{ fixture_pci_bus = bus; fixture_pci_dev = dev; fixture_pci_func = func; }
void fixture_pci_bdf_fail_set(bool fail) { fixture_pci_bdf_fail = fail; }
void fixture_force_pcie_gen_set(u32 gen) { fixture_force_pcie_gen = gen; }
void fixture_force_pcie_gen_map_set(const uint8_t *ptr, size_t len)
{
    if (!ptr || len == 0) {
        fixture_force_pcie_gen_map_len = 0;
        return;
    }
    if (len > sizeof(fixture_force_pcie_gen_map))
        len = sizeof(fixture_force_pcie_gen_map);
    memcpy(fixture_force_pcie_gen_map, ptr, len);
    fixture_force_pcie_gen_map_len = len;
}
int nv_rs_pci_upstream_restore_target_gen(void *pci, u32 gen, u64 expected_bdf_key,
                                          u32 expected_vid_did, u64 expected_dsn)
{
    (void)pci; (void)gen;
    if (!expected_bdf_key || !expected_vid_did || expected_vid_did == ~0U ||
        expected_dsn == ~0ULL)
        return -22;
    return 0;
}
bool nv_rs_pci_bdf(void *pci, uint16_t *domain, uint8_t *bus, uint8_t *dev, uint8_t *func)
{
    (void)pci;
    if (fixture_pci_bdf_fail)
        return false;
    *domain = 0; *bus = fixture_pci_bus; *dev = fixture_pci_dev; *func = fixture_pci_func; return true;
}
u32 nv_rs_force_pcie_gen(void) { return fixture_force_pcie_gen; }
size_t nv_rs_force_pcie_gen_map_copy(uint8_t *out, size_t cap)
{
    size_t n = fixture_force_pcie_gen_map_len;
    if (!out || cap == 0 || n == 0)
        return 0;
    if (n > cap)
        n = cap;
    memcpy(out, fixture_force_pcie_gen_map, n);
    return n;
}
bool nv_rs_bringup_bar1(void) { return false; }
bool nv_rs_runtime_engines(void) { return false; }
bool nv_rs_nvlink_enabled(void) { return false; }
bool nv_rs_disable_ecc(void) { return false; }
void nv_rs_hardware_inventory_log(void *pci, u32 off, u32 value)
{ (void)pci; (void)off; (void)value; }
void nv_rs_hardware_inventory_firmware(void *pci, int error, u32 records, u32 bytes)
{ (void)pci; (void)error; (void)records; (void)bytes; }
void nv_rs_clock_system_time(u32 *seconds, u32 *microseconds)
{ *seconds = 7; *microseconds = 8; }
int nv_rs_software_manager_lock(void) { return 0; }
void nv_rs_software_manager_unlock(void) {}
static const uint8_t *fixture_firmware_data;
static size_t fixture_firmware_size;
void fixture_firmware_set(const uint8_t *data, size_t size)
{ fixture_firmware_data = data; fixture_firmware_size = size; }
/* Files by name come before the one blob that stands for every name. */
#define NV_RS_TEST_FILES 3u
static struct { const char *name; const uint8_t *data; size_t size; } fixture_firmware_files[NV_RS_TEST_FILES];
static u32 fixture_firmware_open;
void fixture_firmware_file_set(u32 slot, const char *name, const uint8_t *data, size_t size)
{
    if (slot >= NV_RS_TEST_FILES)
        abort();
    fixture_firmware_files[slot].name = name;
    fixture_firmware_files[slot].data = data;
    fixture_firmware_files[slot].size = size;
}
/* Requests that were not released yet. */
u32 fixture_firmware_held(void) { return fixture_firmware_open; }
int nv_rs_firmware_request(void *pci, const uint8_t *name, const uint8_t **data, size_t *size, void **handle)
{
    const uint8_t *found = fixture_firmware_data;
    size_t bytes = fixture_firmware_size;

    (void)pci;
    for (u32 i = 0; i < NV_RS_TEST_FILES; ++i) {
        if (fixture_firmware_files[i].name && !strcmp(fixture_firmware_files[i].name, (const char *)name)) {
            found = fixture_firmware_files[i].data;
            bytes = fixture_firmware_files[i].size;
        }
    }
    if (!found)
        return -2;
    ++fixture_firmware_open;
    *data = found;
    *size = bytes;
    *handle = (void *)found;
    return 0;
}
void nv_rs_firmware_release(void *handle) { (void)handle; --fixture_firmware_open; }
int nv_rs_registry_close(void *context) { (void)context; return 0; }
bool nv_rs_hardware_inventory(void) { return false; }
bool nv_rs_experimental_kepler(void) { return false; }
void fixture_gpu_owner_destroy(void *owner) { (void)owner; }
void fixture_gpu_owner_retry(void *owner) { (void)owner; }
int fixture_gpu_owner_lock(void *owner) { (void)owner; return 0; }
void fixture_gpu_owner_unlock(void *owner) { (void)owner; }

struct nv_rs_irq_ops {
    int (*mask)(void *context);
    int (*unmask)(void *context);
    unsigned int (*top)(void *context, unsigned int vector);
    void (*thread)(void *context, unsigned int vector);
};
struct nv_rs_extent;

static pthread_mutex_t registry_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t disp_irq_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t fifo_irq_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t live_fan_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t vbios_pool_lock = PTHREAD_MUTEX_INITIALIZER;

unsigned long nv_rs_pci_disp_irq_lock(void *pci)
{
    (void)pci;
    if (pthread_mutex_lock(&disp_irq_lock))
        abort();
    return 0;
}

void nv_rs_pci_disp_irq_unlock(void *pci, unsigned long flags)
{
    (void)pci;
    if (flags || pthread_mutex_unlock(&disp_irq_lock))
        abort();
}

unsigned long nv_rs_pci_fifo_irq_lock(void *pci)
{
    (void)pci;
    if (pthread_mutex_lock(&fifo_irq_lock))
        abort();
    return 0;
}

void nv_rs_pci_fifo_irq_unlock(void *pci, unsigned long flags)
{
    (void)pci;
    if (flags || pthread_mutex_unlock(&fifo_irq_lock))
        abort();
}

static unsigned int fixture_irq_mode = 2; /* MSI */
void fixture_set_irq_mode(unsigned int mode) { fixture_irq_mode = mode; }

unsigned int nv_rs_irq_mode(const void *irq)
{
    (void)irq;
    return fixture_irq_mode;
}

void nv_rs_vbios_pool_lock(void)
{
    if (pthread_mutex_lock(&vbios_pool_lock))
        abort();
}

void nv_rs_vbios_pool_unlock(void)
{
    if (pthread_mutex_unlock(&vbios_pool_lock))
        abort();
}

void nv_rs_live_fan_lock_acquire(void)
{
    if (pthread_mutex_lock(&live_fan_lock))
        abort();
}

void nv_rs_live_fan_lock_release(void)
{
    if (pthread_mutex_unlock(&live_fan_lock))
        abort();
}

static pthread_mutex_t live_irq_state_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t irq_top_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t deferred_irq_table_lock = PTHREAD_MUTEX_INITIALIZER;

size_t nv_rs_deferred_irq_lock(void)
{
    if (pthread_mutex_lock(&deferred_irq_table_lock))
        abort();
    return 0;
}

void nv_rs_deferred_irq_unlock(size_t flags)
{
    (void)flags;
    if (pthread_mutex_unlock(&deferred_irq_table_lock))
        abort();
}

void nv_rs_live_irq_state_lock_acquire(u32 slot)
{
    (void)slot;
    if (pthread_mutex_lock(&live_irq_state_lock))
        abort();
}

void nv_rs_live_irq_state_lock_release(u32 slot)
{
    (void)slot;
    if (pthread_mutex_unlock(&live_irq_state_lock))
        abort();
}

size_t nv_rs_irq_top_lock(void *irq)
{
    if (!irq)
        return 0;
    if (pthread_mutex_lock(&irq_top_lock))
        abort();
    return 0;
}

void nv_rs_irq_top_unlock(void *irq, size_t flags)
{
    (void)flags;
    if (!irq)
        return;
    if (pthread_mutex_unlock(&irq_top_lock))
        abort();
}

size_t nv_rs_gpu_registry_lock(void)
{
    if (pthread_mutex_lock(&registry_lock))
        abort();
    return 0;
}

void nv_rs_gpu_registry_unlock(size_t flags)
{
    if (flags || pthread_mutex_unlock(&registry_lock))
        abort();
}

static pthread_mutex_t gp102_events_lock = PTHREAD_MUTEX_INITIALIZER;
size_t nv_rs_gp102_events_lock(void)
{
    if (pthread_mutex_lock(&gp102_events_lock))
        abort();
    return 0;
}

void nv_rs_gp102_events_unlock(size_t flags)
{
    if (flags || pthread_mutex_unlock(&gp102_events_lock))
        abort();
}

static u32 fixture_gp102_events_mask;
void fixture_gp102_events_set(u32 mask) { fixture_gp102_events_mask = mask; }
u32 nv_rs_gp102_events(void) { return fixture_gp102_events_mask; }

static pthread_mutex_t gp100_events_lock = PTHREAD_MUTEX_INITIALIZER;
/* Test-only probe of the actual host lock path: counts acquisitions that had to wait
 * because another thread held `EventsLock` (a failed `trylock`). */
static size_t gp100_events_lock_waits;
size_t nv_rs_gp100_events_lock(void)
{
    int rc = pthread_mutex_trylock(&gp100_events_lock);
    if (rc == 0)
        return 0;
    if (rc != EBUSY)
        abort();
    __atomic_fetch_add(&gp100_events_lock_waits, 1, __ATOMIC_SEQ_CST);
    if (pthread_mutex_lock(&gp100_events_lock))
        abort();
    return 0;
}

void nv_rs_gp100_events_unlock(size_t flags)
{
    if (flags || pthread_mutex_unlock(&gp100_events_lock))
        abort();
}

size_t fixture_gp100_events_lock_waits(void)
{
    return __atomic_load_n(&gp100_events_lock_waits, __ATOMIC_SEQ_CST);
}

/* The waits of the code under test do not sleep; the clock counts them as if they had. */
static u64 fixture_waited_ns;
void fixture_clock_advance(u64 ns) { fixture_waited_ns += ns; }
static u64 fixture_host_ns(void)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now))
        abort();
    return (u64)now.tv_sec * 1000000000 + (u64)now.tv_nsec;
}
/* For a test that measures its waits: while host time is stopped, a pause of the host does not count. */
static u64 fixture_host_stopped_at;
void fixture_clock_stop_host_time(bool stop) { fixture_host_stopped_at = stop ? fixture_host_ns() : 0; }
/* A DMA revocation due at a time of this clock (TestDmaRevoked::from in ga10x_gsp.rs): it takes effect when the clock
 * is read at or past that time. A host thread that revokes after some host time cannot stand in for it, as the waits
 * above make this clock run far ahead of the host's: a 20 ms host sleep came to seconds of a polling wait. */
void fixture_suspend_dma_revoke(bool revoked); /* tests/dma-mock/ffi.c */
static u64 fixture_dma_revoke_at;
void fixture_clock_revoke_dma_at(u64 at) { fixture_dma_revoke_at = at; }
u64 nv_rs_clock_monotonic_ns(void)
{
    u64 now = (fixture_host_stopped_at ? fixture_host_stopped_at : fixture_host_ns()) + fixture_waited_ns;
    if (fixture_dma_revoke_at && now >= fixture_dma_revoke_at) {
        fixture_dma_revoke_at = 0;
        fixture_suspend_dma_revoke(true);
    }
    return now;
}
/* Host stand-in for clock_adapter.c: one 4 ms tick (HZ=250), the same order as a kernel jiffy. */
u64 nv_rs_clock_tick_resolution_ns(void) { return 4000000; }

int nv_rs_uvm_alloc_pt_page(uint64_t *phys, void **cpu)
{
    void *p = NULL;
    if (!phys || !cpu)
        return -EINVAL;
    if (posix_memalign(&p, 4096, 4096) != 0 || !p) {
        *cpu = NULL;
        *phys = 0;
        return -ENOMEM;
    }
    memset(p, 0, 4096);
    *cpu = p;
    *phys = (uintptr_t)p;
    return 0;
}
int nv_rs_uvm_alloc_pt_page_for_dev(void *dev, uint64_t *dma, void **cpu, bool *coherent)
{
    if (dev)
        abort();
    *coherent = false;
    return nv_rs_uvm_alloc_pt_page(dma, cpu);
}
/* The pages freed since nv_rs_test_uvm_mmap_reset(), as far as they fit. */
static void *test_uvm_freed_pages[64];
static u32 test_uvm_freed_count;

void nv_rs_uvm_free_pt_page(void *cpu)
{
    if (test_uvm_freed_count < 64)
        test_uvm_freed_pages[test_uvm_freed_count] = cpu;
    test_uvm_freed_count++;
    free(cpu);
}

/* How often `cpu` was freed. Aborts when the log overflowed. */
u32 nv_rs_test_uvm_frees_of(const void *cpu)
{
    u32 found = 0;

    if (test_uvm_freed_count > 64)
        abort();
    for (u32 i = 0; i < test_uvm_freed_count; ++i)
        found += test_uvm_freed_pages[i] == cpu;
    return found;
}
bool nv_rs_uvm_pt_location_vid(void) { return true; }
int nv_rs_uvm_alloc_pt_block_for_dev(void *dev, u32 bytes, uint64_t *dma, void **cpu, bool *coherent)
{
    void *ptr = NULL;
    if (dev || bytes < 4096 || bytes > (256 * 1024) || (bytes & (bytes - 1)) != 0)
        abort();
    *coherent = false;
    if (posix_memalign(&ptr, 4096, bytes) != 0 || !ptr)
        return -ENOMEM;
    memset(ptr, 0, bytes);
    *cpu = ptr;
    *dma = (uintptr_t)ptr;
    return 0;
}
/* While set, this thread's page-table writes store nothing and say so. */
static _Thread_local bool test_uvm_refuse_pt_stores;
void nv_rs_test_uvm_refuse_pt_stores(bool refuse) { test_uvm_refuse_pt_stores = refuse; }
bool nv_rs_uvm_write64_block_for_dev(void *dev, void *cpu, u64 dma, bool coherent,
                                     u32 table_bytes, u32 offset, u64 val)
{
    if (dev || !cpu || dma != (uintptr_t)cpu || coherent ||
        table_bytes < sizeof(val) || offset > table_bytes - sizeof(val) ||
        (offset & (sizeof(val) - 1)) != 0)
        abort();
    if (test_uvm_refuse_pt_stores)
        return false;
    *(u64 *)((unsigned char *)cpu + offset) = val;
    return true;
}
void nv_rs_uvm_sync_pt_for_cpu(void *dev, u64 dma, bool coherent, u32 offset, u32 bytes)
{
    (void)dma;
    (void)coherent;
    if (dev || offset > 4096 || bytes > 4096 - offset)
        abort();
}
bool nv_rs_uvm_write64_for_dev(void *dev, void *cpu, u64 dma, bool coherent, u32 offset, u64 val)
{
    return nv_rs_uvm_write64_block_for_dev(dev, cpu, dma, coherent, 4096, offset, val);
}
static bool nv_rs_uvm_store64_batch_block_for_dev(void *dev, void *cpu, u64 dma, bool coherent,
                                                  u32 table_bytes, u32 first_offset,
                                                  const u64 *vals, u32 count)
{
    size_t bytes;
    u64 *dst;
    u32 i;
    if (dev || !cpu || dma != (uintptr_t)cpu || coherent ||
        count == 0 || count > table_bytes / sizeof(u64))
        abort();
    bytes = (size_t)count * sizeof(u64);
    if (first_offset > table_bytes - bytes || (first_offset & (sizeof(u64) - 1)) != 0)
        abort();
    if (test_uvm_refuse_pt_stores)
        return false;
    dst = (u64 *)((unsigned char *)cpu + first_offset);
    for (i = 0; i < count; i++)
        dst[i] = vals ? vals[i] : 0;
    return true;
}
bool nv_rs_uvm_write64_batch_block_for_dev(void *dev, void *cpu, u64 dma, bool coherent,
                                           u32 table_bytes, u32 first_offset,
                                           const u64 *vals, u32 count)
{
    if (!vals)
        abort();
    return nv_rs_uvm_store64_batch_block_for_dev(dev, cpu, dma, coherent, table_bytes,
                                                 first_offset, vals, count);
}
bool nv_rs_uvm_zero64_batch_block_for_dev(void *dev, void *cpu, u64 dma, bool coherent,
                                          u32 table_bytes, u32 first_offset, u32 count)
{
    return nv_rs_uvm_store64_batch_block_for_dev(dev, cpu, dma, coherent, table_bytes,
                                                 first_offset, NULL, count);
}
bool nv_rs_uvm_write64_batch_for_dev(void *dev, void *cpu, u64 dma, bool coherent,
                                     u32 first_offset, const u64 *vals, u32 count)
{
    return nv_rs_uvm_write64_batch_block_for_dev(dev, cpu, dma, coherent, 4096,
                                                 first_offset, vals, count);
}
bool nv_rs_uvm_zero64_batch_for_dev(void *dev, void *cpu, u64 dma, bool coherent,
                                    u32 first_offset, u32 count)
{
    return nv_rs_uvm_zero64_batch_block_for_dev(dev, cpu, dma, coherent, 4096,
                                                first_offset, count);
}
void nv_rs_uvm_free_pt_page_for_dev(void *dev, void *cpu, uint64_t dma, bool coherent)
{
    (void)dev;
    (void)dma;
    (void)coherent;
    nv_rs_uvm_free_pt_page(cpu);
}
void nv_rs_uvm_free_pt_block_for_dev(void *dev, u32 bytes, void *cpu, uint64_t dma, bool coherent)
{
    (void)bytes;
    nv_rs_uvm_free_pt_page_for_dev(dev, cpu, dma, coherent);
}
/* While set, every allocation of the RM tables fails, as kvzalloc does without memory. */
static bool rmapi_alloc_fails;
void nv_rs_test_rmapi_alloc_fails(bool fails) { rmapi_alloc_fails = fails; }
void *nv_rs_rmapi_kvzalloc(size_t bytes) { return rmapi_alloc_fails ? NULL : calloc(1, bytes); }
void nv_rs_rmapi_kvfree(void *ptr) { free(ptr); }

void nv_rs_acpi_invalidate_gpu(u32) {}
void nv_rs_uvm_vid_area_ending(u32) {}
bool nv_rs_gsp_sleep_selftest(void) { return false; }
void *nv_rs_uvm_dev_get(u32) { return NULL; }
void nv_rs_uvm_write32(void *cpu, u32 offset, u32 value)
{
    if (cpu) {
        u32 *p = (u32 *)((uint8_t *)cpu + offset);
        *p = value;
    }
}
/* Errors reported through nv_rs_ga10x_error, counted for the release tests. */
static unsigned long ga10x_errors;
static u64 ga10x_error_code;
void nv_rs_ga10x_error(void *pci, const uint8_t *what, u64 a, u64 b, u64 c, u64 d)
{
    (void)pci;
    (void)what;
    (void)b;
    (void)c;
    (void)d;
    ga10x_errors++;
    ga10x_error_code = a;
}
unsigned long fixture_ga10x_errors(void);
unsigned long fixture_ga10x_errors(void)
{
    return ga10x_errors;
}
u64 fixture_ga10x_error_code(void);
u64 fixture_ga10x_error_code(void)
{
    return ga10x_error_code;
}
bool nv_rs_ga10x_gsp_enabled(void) { return true; }
/* While set, GA10x events are on and the hard interrupt's register accesses go to this model of a test. */
typedef int (*fixture_irq_regs_fn)(void *pci, u64 offset, u32 *value, bool write);
static fixture_irq_regs_fn irq_regs;
void fixture_irq_regs(fixture_irq_regs_fn model) { irq_regs = model; }
bool nv_rs_ga10x_events_enabled(void) { return irq_regs != NULL; }
bool nv_rs_uvm_kchan_enabled(void) { return false; }
static const char *ga10x_nvlink = "off";
const char *nv_rs_ga10x_nvlink(void) { return ga10x_nvlink; }
void fixture_set_ga10x_nvlink(const char *value);
void fixture_set_ga10x_nvlink(const char *value) { ga10x_nvlink = value; }
static pthread_mutex_t uvm_kchan_lock[8] = {
    PTHREAD_MUTEX_INITIALIZER, PTHREAD_MUTEX_INITIALIZER, PTHREAD_MUTEX_INITIALIZER, PTHREAD_MUTEX_INITIALIZER,
    PTHREAD_MUTEX_INITIALIZER, PTHREAD_MUTEX_INITIALIZER, PTHREAD_MUTEX_INITIALIZER, PTHREAD_MUTEX_INITIALIZER,
};
bool nv_rs_uvm_kchan_lock(u32 port)
{
    if (port >= 8)
        return false;
    if (pthread_mutex_lock(&uvm_kchan_lock[port]))
        abort();
    return true;
}
void nv_rs_uvm_kchan_unlock(u32 port)
{
    if (port < 8 && pthread_mutex_unlock(&uvm_kchan_lock[port]))
        abort();
}
static u32 gsp_bar2_window;
void fixture_gsp_bar2_window(u32 mode) { gsp_bar2_window = mode; }
u32 nv_rs_gsp_bar2_window_param(void) { return gsp_bar2_window; }
u32 nv_rs_uvm_r620_faults_param(void) { return 0; }
static pthread_mutex_t uvm_r620_fault_lock = PTHREAD_MUTEX_INITIALIZER;
void nv_rs_uvm_r620_fault_lock(void)
{
    if (pthread_mutex_lock(&uvm_r620_fault_lock))
        abort();
}
void nv_rs_uvm_r620_fault_unlock(void)
{
    if (pthread_mutex_unlock(&uvm_r620_fault_lock))
        abort();
}
void nv_rs_ga10x_note(void *, const uint8_t *, u64, u64, u64, u64) {}
bool nv_rs_ga10x_route_trace(void) { return false; }
/* Copies a recorded line out and forgets it. */
static u32 take_line(const uint8_t *line, u32 *line_len, uint8_t *out, u32 len)
{
    u32 n = *line_len < len ? *line_len : len;
    for (u32 i = 0; i < n; i++)
        out[i] = line[i];
    *line_len = 0;
    return n;
}
/* The ga10x_adapter.c dev_err text without the device prefix. */
static char last_text_line[512];
static u32 last_text_len;
void nv_rs_ga10x_text(void *, const uint8_t *what, u32 a, u32 b, u32 c, const uint8_t *text, u32 len)
{
    int n = snprintf(last_text_line, sizeof(last_text_line), "ga10x: %s %u %u %u: %.*s",
                     what ? (const char *)what : "", a, b, c, (int)(len < 256 ? len : 256),
                     text ? (const char *)text : "");
    last_text_len = n < 0 ? 0 : (u32)n < sizeof(last_text_line) ? (u32)n : (u32)sizeof(last_text_line) - 1;
}
u32 nv_rs_test_last_text_line(uint8_t *out, u32 len)
{
    return take_line((const uint8_t *)last_text_line, &last_text_len, out, len);
}
static uint8_t last_xid_line[384];
static u32 last_xid_len;
void nv_rs_ga10x_xid(const uint8_t *line, u32 len)
{
    last_xid_len = len < sizeof(last_xid_line) ? len : (u32)sizeof(last_xid_line);
    for (u32 i = 0; i < last_xid_len; i++)
        last_xid_line[i] = line[i];
}
u32 nv_rs_test_last_xid_line(uint8_t *out, u32 len)
{
    return take_line(last_xid_line, &last_xid_len, out, len);
}
/* An error-notifier write answers what the test set. */
static u32 kernel_write_status;
void nv_rs_test_kernel_write_status(u32 status) { kernel_write_status = status; }
/* While the log is on, the writes into the memory of client allocations: `token << 32 | offset` and the bytes. */
static bool kernel_write_log_on;
static u32 kernel_write_count;
static u64 kernel_write_at[16];
static uint8_t kernel_write_bytes[16][16];
void fixture_kernel_write_log(bool on)
{
    kernel_write_log_on = on;
    kernel_write_count = 0;
    memset(kernel_write_bytes, 0, sizeof(kernel_write_bytes));
}
u32 fixture_kernel_write_take(u32 i, u64 *at, uint8_t *bytes)
{
    if (i < kernel_write_count) {
        *at = kernel_write_at[i];
        memcpy(bytes, kernel_write_bytes[i], 16);
    }
    return kernel_write_count;
}
/* Semaphore memory of the deferred event pass: one value for every read on this thread, writes accepted. */
static _Thread_local bool fake_sem_on;
static _Thread_local u64 fake_sem_value;
void nv_rs_test_fake_sem_memory(bool on, u64 value)
{
    fake_sem_on = on;
    fake_sem_value = value;
}

/* Shared 256-byte semaphore backing for kernel-unit tests exercising both KernelOs and AllocLockedSemMem. */
static _Thread_local bool shared_sem_on;
static _Thread_local u64 shared_sem_token;
static _Thread_local uint8_t shared_sem_mem[256];
static _Thread_local u32 shared_sem_read_busy;
static _Thread_local u32 shared_sem_cmpxchg_busy;
static _Thread_local bool shared_sem_adv_armed;
static _Thread_local u64 shared_sem_adv_off;
static _Thread_local u64 shared_sem_adv_val;

static inline bool shared_sem_matches(u64 token)
{
    return shared_sem_on && token == shared_sem_token;
}
static inline bool shared_sem_range_ok(u64 offset, size_t length)
{
    return offset <= sizeof(shared_sem_mem) &&
           length <= sizeof(shared_sem_mem) - (size_t)offset;
}
static u32 shared_sem_read_bytes(u64 offset, void *out, size_t length)
{
    if (shared_sem_read_busy > 0) {
        shared_sem_read_busy--;
        return 0x03; /* NV_ERR_BUSY_RETRY */
    }
    if (!shared_sem_range_ok(offset, length))
        return 0x1f;
    memcpy(out, shared_sem_mem + (size_t)offset, length);
    return 0;
}

void nv_rs_test_shared_sem_backing(bool on, u64 token)
{
    shared_sem_on = on;
    shared_sem_token = token;
    memset(shared_sem_mem, 0, sizeof(shared_sem_mem));
    shared_sem_read_busy = 0;
    shared_sem_cmpxchg_busy = 0;
    shared_sem_adv_armed = false;
}
void nv_rs_test_shared_sem_write_u64(u64 offset, u64 val)
{
    if (shared_sem_range_ok(offset, sizeof(val)))
        memcpy(shared_sem_mem + (size_t)offset, &val, sizeof(val));
}
u64 nv_rs_test_shared_sem_read_u64(u64 offset)
{
    u64 val = 0;
    if (shared_sem_range_ok(offset, sizeof(val)))
        memcpy(&val, shared_sem_mem + (size_t)offset, sizeof(val));
    return val;
}
void nv_rs_test_shared_sem_busy(u32 read_busy, u32 cmpxchg_busy)
{
    shared_sem_read_busy = read_busy;
    shared_sem_cmpxchg_busy = cmpxchg_busy;
}
void nv_rs_test_shared_sem_advance_on_cmpxchg(u64 offset, u64 new_val)
{
    shared_sem_adv_armed = true;
    shared_sem_adv_off = offset;
    shared_sem_adv_val = new_val;
}

static void need_fake_sem(const char *name)
{
    if (!fake_sem_on) {
        fprintf(stderr, "unexpected kernel call: %s\n", name);
        abort();
    }
}
u32 nv_rs_rmapi_os_kernel_read_u32_status(u32 gpu, u64 token, u64 offset, u32 *value)
{
    (void)gpu;
    if (shared_sem_matches(token))
        return shared_sem_read_bytes(offset, value, sizeof(*value));
    (void)token;
    (void)offset;
    need_fake_sem("nv_rs_rmapi_os_kernel_read_u32_status");
    *value = (u32)fake_sem_value;
    return 0;
}
u32 nv_rs_rmapi_os_kernel_read_u64_status(u32 gpu, u64 token, u64 offset, u64 *value)
{
    (void)gpu;
    if (shared_sem_matches(token))
        return shared_sem_read_bytes(offset, value, sizeof(*value));
    (void)token;
    (void)offset;
    need_fake_sem("nv_rs_rmapi_os_kernel_read_u64_status");
    *value = fake_sem_value;
    return 0;
}
u32 nv_rs_rmapi_os_kernel_write(u32, u64 token, u64 offset, const uint8_t *bytes, size_t length)
{
    if (shared_sem_matches(token)) {
        if (!shared_sem_range_ok(offset, length))
            return 0x1f;
        memcpy(shared_sem_mem + (size_t)offset, bytes, length);
        return 0;
    }
    if (kernel_write_log_on) {
        if (kernel_write_count == 16 || length > 16) {
            fputs("kernel write log: too many or too long writes\n", stderr);
            abort();
        }
        kernel_write_at[kernel_write_count] = token << 32 | offset;
        memcpy(kernel_write_bytes[kernel_write_count++], bytes, length);
    }
    return kernel_write_status;
}
static _Thread_local u32 test_pci_gpu_id = UINT32_MAX;
void nv_rs_test_pci_gpu_id_set(u32 gpu_id) { test_pci_gpu_id = gpu_id; }
u32 nv_rs_pci_gpu_id(void *) { return test_pci_gpu_id; }
int nv_rs_rmapi_revoke_runtime_userd(u32, bool) { return 0; }
int nv_rs_rmapi_quiesce_runtime_bar1(u32) { return 0; }
int nv_rs_rmapi_quiesce_runtime_bar1_seq(u32, u64 *out_seq) { if (out_seq) *out_seq = 0; return 0; }
void nv_rs_rmapi_runtime_userd_ready_seq(u32, u64) {}
void nv_rs_rmapi_dyn_bar1_cancel_quiesce_seq(u32, u64) {}
static _Thread_local u32 fixture_static_revoke_gpu = UINT32_MAX;
void nv_rs_rmapi_revoke_native_dmabufs(u32 gpu_id, bool revoke_static)
{
    if (revoke_static)
        fixture_static_revoke_gpu = gpu_id;
}
u32 fixture_take_static_revoke_gpu(void)
{
    u32 gpu_id = fixture_static_revoke_gpu;
    fixture_static_revoke_gpu = UINT32_MAX;
    return gpu_id;
}
u64 nv_rs_rmapi_commit_runtime_bar1(u32) { return 0; }
void nv_rs_rmapi_dyn_bar1_cancel_quiesce(u32) {}
void nv_rs_rmapi_schedule_revoke_lost(u32) {}
void nv_rs_rmapi_restore_runtime_bar1_seq(u32, u64) {}
void nv_rs_rmapi_rollback_runtime_bar1_seq(u32, u64) {}
void nv_rs_gsp_falcon_stop_error(void *, u32) {}
void nv_rs_nvlink_hshub_log(u32, u32, u32, u32, u32, u32) {}
bool nv_rs_os_capable_admin(void) { return false; }
bool nv_rs_os_capable_nice(void) { return false; }
void nv_rs_os_sleep_us(u32 us) { fixture_clock_advance((u64)us * 1000); }
u32 nv_rs_os_tgid(void) { return (u32)getpid(); }
u64 nv_rs_current_thread_token(void)
{
    static _Thread_local unsigned char token;
    return (u64)(uintptr_t)&token;
}
static int fixture_gp102_ee_rc;
static u32 fixture_gp102_ee_posts;
static u32 fixture_gp102_ee_last_mask;
static u32 fixture_gp102_ee_later;
static void (*fixture_gp102_ee_hook)(void);
void fixture_gp102_engine_events_set(int rc)
{
    fixture_gp102_ee_rc = rc;
    fixture_gp102_ee_posts = 0;
    fixture_gp102_ee_last_mask = 0;
    fixture_gp102_ee_later = 0;
    fixture_gp102_ee_hook = NULL;
}
void fixture_gp102_engine_events_hook(void (*hook)(void))
{
    fixture_gp102_ee_hook = hook;
}
void fixture_gp102_engine_events_counts(u32 *posts, u32 *last_mask, u32 *later)
{
    *posts = fixture_gp102_ee_posts;
    *last_mask = fixture_gp102_ee_last_mask;
    *later = fixture_gp102_ee_later;
}
int nv_rs_rmapi_engine_events(u32 gpu, u32 mask)
{
    (void)gpu;
    fixture_gp102_ee_posts++;
    fixture_gp102_ee_last_mask = mask;
    if (fixture_gp102_ee_hook) {
        void (*hook)(void) = fixture_gp102_ee_hook;
        fixture_gp102_ee_hook = NULL;
        hook();
    }
    return fixture_gp102_ee_rc;
}
void nv_rs_rmapi_engine_events_later(void) { fixture_gp102_ee_later++; }
u32 nv_rs_test_engine_events_later_calls(void) { return fixture_gp102_ee_later; }
bool nv_rs_rmapi_lock_is_contended(void) { return false; }
void nv_rs_rusd_schedule(u32 ms) { (void)ms; }
u64 nv_rs_rmapi_reclaimable_pool_pages(void) { return 0x1230; }
void nv_rs_channel_sample_schedule(void) {}
bool nv_rs_pci_is_suspended(void *) { return false; }
static _Thread_local struct {
    int rc;
    u32 status;
    uint8_t fill;
    const uint8_t *image;
    size_t image_len;
    u32 calls;
    u32 last_offset;
    u32 last_bytes;
    void *last_pci;
    u32 fail_once; /* the next read at this offset fails; 0: none */
    u32 fail_call; /* the read with this number fails, the first is 1; 0: none */
} test_rom_acpi = {
    .status = 0x56, /* NV_ERR_NOT_SUPPORTED */
};

void nv_rs_test_rom_acpi_set(int rc, u32 status, uint8_t fill)
{
    test_rom_acpi.rc = rc;
    test_rom_acpi.status = status;
    test_rom_acpi.fill = fill;
    test_rom_acpi.image = NULL;
    test_rom_acpi.image_len = 0;
    test_rom_acpi.calls = 0;
    test_rom_acpi.last_offset = 0;
    test_rom_acpi.last_bytes = 0;
    test_rom_acpi.last_pci = NULL;
    test_rom_acpi.fail_once = 0;
    test_rom_acpi.fail_call = 0;
}

void nv_rs_test_rom_acpi_fail_once(u32 offset)
{
    test_rom_acpi.fail_once = offset;
}

void nv_rs_test_rom_acpi_fail_call(u32 call)
{
    test_rom_acpi.fail_call = call;
}

void nv_rs_test_rom_acpi_set_image(const uint8_t *image, size_t image_len)
{
    nv_rs_test_rom_acpi_set(0, 0, 0);
    test_rom_acpi.image = image;
    test_rom_acpi.image_len = image_len;
}

void nv_rs_test_rom_acpi_reset(void)
{
    nv_rs_test_rom_acpi_set(0, 0x56, 0);
}

/* Campaign shim: one full-page `_ROM` image, or none (unsupported status). */
void nv_rs_test_rom_acpi_image_set(const uint8_t *img)
{
    if (img)
        nv_rs_test_rom_acpi_set_image(img, 4096);
    else
        nv_rs_test_rom_acpi_reset();
}

void nv_rs_test_rom_acpi_stats(u32 *calls, u32 *last_offset, u32 *last_bytes, void **last_pci)
{
    if (calls)
        *calls = test_rom_acpi.calls;
    if (last_offset)
        *last_offset = test_rom_acpi.last_offset;
    if (last_bytes)
        *last_bytes = test_rom_acpi.last_bytes;
    if (last_pci)
        *last_pci = test_rom_acpi.last_pci;
}

int nv_rs_rom_acpi_read(void *pci, u32 offset, u32 bytes, void *destination, u32 *nv_status)
{
    test_rom_acpi.calls++;
    test_rom_acpi.last_pci = pci;
    test_rom_acpi.last_offset = offset;
    test_rom_acpi.last_bytes = bytes;
    if (!nv_status)
        return -EINVAL;
    *nv_status = test_rom_acpi.status;
    if (test_rom_acpi.rc != 0)
        return test_rom_acpi.rc;
    if (offset && offset == test_rom_acpi.fail_once) {
        test_rom_acpi.fail_once = 0;
        *nv_status = 0xffff; /* NV_ERR_GENERIC */
        return 0;
    }
    if (test_rom_acpi.calls == test_rom_acpi.fail_call) {
        *nv_status = 0xffff; /* NV_ERR_GENERIC */
        return 0;
    }
    if (test_rom_acpi.status == 0 && destination) {
        unsigned char *out = (unsigned char *)destination;
        if (test_rom_acpi.image) {
            if ((size_t)offset > test_rom_acpi.image_len ||
                (size_t)bytes > test_rom_acpi.image_len - (size_t)offset) {
                *nv_status = 0xffff; /* NV_ERR_GENERIC */
                return 0;
            }
            for (u32 i = 0; i < bytes; i++)
                out[i] = test_rom_acpi.image[(size_t)offset + i];
        } else {
            for (u32 i = 0; i < bytes; i++)
                out[i] = (unsigned char)(test_rom_acpi.fill + (i & 0xff));
        }
    }
    return 0;
}
static int32_t stored_max_mc, stored_crit_mc;

void fixture_hwmon_stored_limits(int32_t *max_mc, int32_t *crit_mc)
{
    *max_mc = stored_max_mc;
    *crit_mc = stored_crit_mc;
}

void nv_rs_hwmon_set_limits(u32 gpu_id, u32 power_cap_mw, u32 temp_max_c, u32 temp_crit_c)
{
    (void)gpu_id; (void)power_cap_mw;
    if (temp_max_c)
        stored_max_mc = temp_max_c * 1000;
    if (temp_crit_c)
        stored_crit_mc = temp_crit_c * 1000;
}

u64 nv_rs_hwmon_worker_begin(u32 gpu_id, u32 channel)
{
    (void)gpu_id; (void)channel;
    return 0;
}

void nv_rs_hwmon_publish_gv100_thermal_limits(void *pci, int32_t max_mc, int32_t crit_mc, bool thermal1_sets_max)
{
    (void)pci; (void)max_mc; (void)crit_mc; (void)thermal1_sets_max;
}

struct nv_rs_hwmon_sample_head {
    u32 valid_mask;
    int32_t temp_mc;
    int32_t temp_max_mc;
    int32_t temp_crit_mc;
    u64 power_uw;
    u64 power_cap_uw;
    u32 volt_mv;
    u32 gpc_mhz;
};
_Static_assert(offsetof(struct nv_rs_hwmon_sample_head, valid_mask) == 0, "valid_mask offset");
_Static_assert(offsetof(struct nv_rs_hwmon_sample_head, temp_mc) == 4, "temp_mc offset");
_Static_assert(offsetof(struct nv_rs_hwmon_sample_head, gpc_mhz) == 36, "gpc_mhz offset");
static u32 fixture_hwmon_sample_calls;
static u32 fixture_hwmon_sample_gpu_id;
static u32 fixture_hwmon_sample_valid_mask;
static int32_t fixture_hwmon_sample_temp_mc;
static int32_t fixture_hwmon_sample_max_mc;
static int32_t fixture_hwmon_sample_crit_mc;
static u32 fixture_hwmon_sample_gpc_mhz;
void fixture_hwmon_update_sample_reset(void)
{
    fixture_hwmon_sample_calls = 0;
    fixture_hwmon_sample_gpu_id = 0;
    fixture_hwmon_sample_valid_mask = 0;
    fixture_hwmon_sample_temp_mc = 0;
    fixture_hwmon_sample_max_mc = 0;
    fixture_hwmon_sample_crit_mc = 0;
    fixture_hwmon_sample_gpc_mhz = 0;
}
u32 fixture_hwmon_update_sample_calls(void) { return fixture_hwmon_sample_calls; }
void fixture_hwmon_update_sample_last(u32 *gpu_id, u32 *valid_mask, int32_t *temp_mc, u32 *gpc_mhz)
{
    if (gpu_id) *gpu_id = fixture_hwmon_sample_gpu_id;
    if (valid_mask) *valid_mask = fixture_hwmon_sample_valid_mask;
    if (temp_mc) *temp_mc = fixture_hwmon_sample_temp_mc;
    if (gpc_mhz) *gpc_mhz = fixture_hwmon_sample_gpc_mhz;
}
u32 fixture_hwmon_sample_limits(int32_t *max_mc, int32_t *crit_mc)
{
    *max_mc = fixture_hwmon_sample_max_mc;
    *crit_mc = fixture_hwmon_sample_crit_mc;
    return fixture_hwmon_sample_valid_mask;
}
void nv_rs_hwmon_update_sample(u32 gpu_id, const struct nv_rs_hwmon_sample_head *sample)
{
    fixture_hwmon_sample_calls++;
    fixture_hwmon_sample_gpu_id = gpu_id;
    if (sample) {
        fixture_hwmon_sample_valid_mask = sample->valid_mask;
        fixture_hwmon_sample_temp_mc = sample->temp_mc;
        fixture_hwmon_sample_max_mc = sample->temp_max_mc;
        fixture_hwmon_sample_crit_mc = sample->temp_crit_mc;
        if (sample->valid_mask & (1u << 1)) /* VALID_TEMP_MAX */
            stored_max_mc = sample->temp_max_mc;
        if (sample->valid_mask & (1u << 2)) /* VALID_TEMP_CRIT */
            stored_crit_mc = sample->temp_crit_mc;
        fixture_hwmon_sample_gpc_mhz = sample->gpc_mhz;
    }
}
static u32 last_power_cap_mw;
void nv_rs_rmapi_set_power_cap_mw(u32 gpu_id, u32 power_cap_mw)
{
    (void)gpu_id;
    last_power_cap_mw = power_cap_mw;
}
u32 nv_rs_test_last_power_cap_mw(void) { return last_power_cap_mw; }
void nv_rs_rmapi_set_gcx_support(u32 gpu_id, bool gc6, bool gcoff)
{
    (void)gpu_id; (void)gc6; (void)gcoff;
}

struct nv_rs_fast_nonstall_entry {
    u32 gpu_id;
    u32 slot_mask;
    u64 owner;
};

struct nv_rs_fast_nonstall_gpu {
    u32 gpu_id;
    u32 fallback_mask;
};

struct nv_rs_fast_nonstall_unposted {
    u32 gpu_id;
    u32 mask;
};

#define NV_RS_TEST_FAST_NONSTALL_MAX 64u
#define NV_RS_TEST_FAST_NONSTALL_MAX_GPUS 32u
#define NV_RS_TEST_POST_LOG_MAX 128u

static pthread_mutex_t fast_nonstall_lock = PTHREAD_MUTEX_INITIALIZER;
static struct nv_rs_fast_nonstall_entry fast_nonstall_entries[NV_RS_TEST_FAST_NONSTALL_MAX];
static struct nv_rs_fast_nonstall_gpu fast_nonstall_gpus[NV_RS_TEST_FAST_NONSTALL_MAX_GPUS];
static u32 fast_nonstall_count;
static u32 fast_nonstall_gpu_count;
static bool fast_nonstall_has_async;
static bool fast_nonstall_overflow;
static bool fast_nonstall_ready;
static struct nv_rs_fast_nonstall_unposted fast_nonstall_unposted[NV_RS_TEST_FAST_NONSTALL_MAX_GPUS];
static u32 fast_nonstall_unposted_count;
static u32 fast_nonstall_unposted_all;
static u64 fast_nonstall_posts[NV_RS_TEST_POST_LOG_MAX];
static u32 fast_nonstall_post_count;

static void fast_nonstall_mark_unposted_locked(u32 gpu_id, u32 mask)
{
    if (!mask)
        return;
    for (u32 i = 0; i < fast_nonstall_unposted_count; i++) {
        if (fast_nonstall_unposted[i].gpu_id == gpu_id) {
            fast_nonstall_unposted[i].mask |= mask;
            return;
        }
    }
    if (fast_nonstall_unposted_count < NV_RS_TEST_FAST_NONSTALL_MAX_GPUS) {
        fast_nonstall_unposted[fast_nonstall_unposted_count].gpu_id = gpu_id;
        fast_nonstall_unposted[fast_nonstall_unposted_count].mask = mask;
        fast_nonstall_unposted_count++;
    } else {
        fast_nonstall_unposted_all |= mask;
    }
}

void nv_rs_rmapi_file_post(u64 owner)
{
    if (fast_nonstall_post_count < NV_RS_TEST_POST_LOG_MAX)
        fast_nonstall_posts[fast_nonstall_post_count++] = owner;
}

bool nv_rs_rmapi_file_post_data(u64 owner, u32 h_object, u32 notify_index, u32 info32, uint16_t info16)
{
    (void)owner;
    (void)h_object;
    (void)notify_index;
    (void)info32;
    (void)info16;
    return true;
}

void nv_rs_rmapi_nonstall_fast_sync(const struct nv_rs_fast_nonstall_entry *entries,
                                    u32 count,
                                    const struct nv_rs_fast_nonstall_gpu *gpus,
                                    u32 gpu_count,
                                    bool has_async,
                                    bool overflow)
{
    u32 n_ent = count > NV_RS_TEST_FAST_NONSTALL_MAX ? NV_RS_TEST_FAST_NONSTALL_MAX : count;
    u32 n_gpu = gpu_count > NV_RS_TEST_FAST_NONSTALL_MAX_GPUS
                    ? NV_RS_TEST_FAST_NONSTALL_MAX_GPUS
                    : gpu_count;

    if (pthread_mutex_lock(&fast_nonstall_lock))
        abort();
    fast_nonstall_has_async = has_async;
    if (overflow || count > NV_RS_TEST_FAST_NONSTALL_MAX ||
        gpu_count > NV_RS_TEST_FAST_NONSTALL_MAX_GPUS) {
        fast_nonstall_overflow = true;
        fast_nonstall_count = 0;
        fast_nonstall_gpu_count = 0;
    } else {
        fast_nonstall_overflow = false;
        for (u32 i = 0; i < n_ent; i++)
            fast_nonstall_entries[i] = entries[i];
        for (u32 i = 0; i < n_gpu; i++)
            fast_nonstall_gpus[i] = gpus[i];
        fast_nonstall_count = n_ent;
        fast_nonstall_gpu_count = n_gpu;
    }
    fast_nonstall_ready = true;
    if (pthread_mutex_unlock(&fast_nonstall_lock))
        abort();
}

void nv_rs_rmapi_nonstall_fast_invalidate(bool off)
{
    if (pthread_mutex_lock(&fast_nonstall_lock))
        abort();
    fast_nonstall_has_async = true;
    if (off)
        fast_nonstall_ready = false;
    if (pthread_mutex_unlock(&fast_nonstall_lock))
        abort();
}

u32 nv_rs_rmapi_fast_post_nonstall(u32 gpu_id, u32 mask)
{
    u32 remaining = 0;

    if (!mask)
        return 0;
    if (pthread_mutex_lock(&fast_nonstall_lock))
        abort();
    if (!fast_nonstall_ready || fast_nonstall_overflow) {
        fast_nonstall_mark_unposted_locked(gpu_id, mask);
        if (pthread_mutex_unlock(&fast_nonstall_lock))
            abort();
        return mask;
    }
    for (u32 i = 0; i < fast_nonstall_count; i++) {
        if (fast_nonstall_entries[i].gpu_id == gpu_id &&
            (fast_nonstall_entries[i].slot_mask & mask) != 0) {
            nv_rs_rmapi_file_post(fast_nonstall_entries[i].owner);
        }
    }
    if (fast_nonstall_has_async) {
        remaining = mask;
    } else {
        for (u32 i = 0; i < fast_nonstall_gpu_count; i++) {
            if (fast_nonstall_gpus[i].gpu_id == gpu_id) {
                remaining = mask & fast_nonstall_gpus[i].fallback_mask;
                break;
            }
        }
    }
    if (pthread_mutex_unlock(&fast_nonstall_lock))
        abort();
    return remaining;
}

u32 nv_rs_rmapi_nonstall_fast_take_unposted(u32 gpu_id, u32 mask)
{
    u32 unposted = 0;

    if (!mask)
        return 0;
    if (pthread_mutex_lock(&fast_nonstall_lock))
        abort();
    if (fast_nonstall_unposted_all != 0) {
        unposted |= fast_nonstall_unposted_all & mask;
        fast_nonstall_unposted_all &= ~mask;
    }
    for (u32 i = 0; i < fast_nonstall_unposted_count; i++) {
        if (fast_nonstall_unposted[i].gpu_id == gpu_id) {
            unposted |= fast_nonstall_unposted[i].mask & mask;
            fast_nonstall_unposted[i].mask &= ~mask;
            if (fast_nonstall_unposted[i].mask == 0) {
                fast_nonstall_unposted[i] =
                    fast_nonstall_unposted[--fast_nonstall_unposted_count];
            }
            break;
        }
    }
    if (pthread_mutex_unlock(&fast_nonstall_lock))
        abort();
    return unposted;
}

void nv_rs_test_fast_nonstall_reset(void)
{
    if (pthread_mutex_lock(&fast_nonstall_lock))
        abort();
    fast_nonstall_count = 0;
    fast_nonstall_gpu_count = 0;
    fast_nonstall_has_async = false;
    fast_nonstall_overflow = false;
    fast_nonstall_ready = false;
    fast_nonstall_unposted_count = 0;
    fast_nonstall_unposted_all = 0;
    fast_nonstall_post_count = 0;
    if (pthread_mutex_unlock(&fast_nonstall_lock))
        abort();
}

void nv_rs_test_fast_nonstall_clear_posts(void)
{
    if (pthread_mutex_lock(&fast_nonstall_lock))
        abort();
    fast_nonstall_post_count = 0;
    if (pthread_mutex_unlock(&fast_nonstall_lock))
        abort();
}

bool nv_rs_test_fast_nonstall_is_ready(void)
{
    bool ready;
    if (pthread_mutex_lock(&fast_nonstall_lock))
        abort();
    ready = fast_nonstall_ready;
    if (pthread_mutex_unlock(&fast_nonstall_lock))
        abort();
    return ready;
}

u32 nv_rs_test_fast_nonstall_posted_count(u64 owner)
{
    u32 count = 0;
    if (pthread_mutex_lock(&fast_nonstall_lock))
        abort();
    for (u32 i = 0; i < fast_nonstall_post_count; i++) {
        if (fast_nonstall_posts[i] == owner)
            count++;
    }
    if (pthread_mutex_unlock(&fast_nonstall_lock))
        abort();
    return count;
}

u32 nv_rs_test_fast_nonstall_total_posts(void)
{
    u32 total;
    if (pthread_mutex_lock(&fast_nonstall_lock))
        abort();
    total = fast_nonstall_post_count;
    if (pthread_mutex_unlock(&fast_nonstall_lock))
        abort();
    return total;
}
bool nv_rs_rmapi_gp104_ce_config(u32, u32 *) { return false; }
u64 nv_rs_rmapi_os_ctl_fd_owner(int) { return 0; }
u64 nv_rs_rmapi_os_file_owner(void *filp) { (void)filp; return 0; }
u32 nv_rs_rmapi_os_ns_pid(u32 pid) { return pid; }
static _Thread_local bool test_outside_init_pid_ns;
bool nv_rs_rmapi_os_in_init_pid_ns(void) { return !test_outside_init_pid_ns; }
void nv_rs_test_set_outside_init_pid_ns(bool outside) { test_outside_init_pid_ns = outside; }
/* A process reference is its number plus a tag; the live ones are counted, so a test sees each taken
 * reference dropped. The caller's namespace sees a process by its own number. */
#define NV_RS_TEST_PID_TAG 0x7e5700000000ull
static _Thread_local long test_pid_refs;
u64 nv_rs_rmapi_os_get_pid(u32 pid)
{
    if (pid == 0)
        return 0;
    test_pid_refs++;
    return NV_RS_TEST_PID_TAG | pid;
}
void nv_rs_rmapi_os_put_pid(u64 handle)
{
    if (handle == 0)
        return;
    if ((handle & ~0xffffffffull) != NV_RS_TEST_PID_TAG || --test_pid_refs < 0)
        abort();
}
u32 nv_rs_rmapi_os_pid_ns_nr(u64 handle) { return (u32)handle; }
long nv_rs_test_pid_refs(void) { return test_pid_refs; }
bool nv_rs_rmapi_userd_block_available(u32, u32, u64) { return false; }
void nv_rs_uvm_fault_poll_r620(bool on) { (void)on; }
static _Thread_local bool fail_next_uvm_procfs_add;
static _Thread_local bool skip_uvm_procfs_add;
static _Thread_local u32 uvm_procfs_add_calls;
static _Thread_local u32 uvm_procfs_remove_calls;
static _Thread_local u32 uvm_procfs_last_gpu_id;
static _Thread_local u64 uvm_procfs_added_retained[32];

void nv_rs_test_fail_next_uvm_procfs_add(void)
{
    fail_next_uvm_procfs_add = true;
}

/* A foreign tree owns the path: add_gpu publishes nothing and returns nonzero. */
void nv_rs_test_skip_uvm_procfs_add(bool skip)
{
    skip_uvm_procfs_add = skip;
}

void nv_rs_test_uvm_procfs_calls(u32 *add, u32 *remove)
{
    *add = uvm_procfs_add_calls;
    *remove = uvm_procfs_remove_calls;
}

/* The gpu_id the last add_gpu was asked to resolve the device of. */
u32 nv_rs_test_uvm_procfs_last_gpu_id(void)
{
    return uvm_procfs_last_gpu_id;
}

/* The retained_count the last add_gpu of `slot` was given. */
u64 nv_rs_test_uvm_procfs_added_retained(u32 slot)
{
    return slot < 32 ? uvm_procfs_added_retained[slot] : 0;
}

int nv_rs_uvm_procfs_add_gpu(u32 slot, u32, u32 gpu_id, const uint8_t *, u64 retained, const void *)
{
    uvm_procfs_add_calls++;
    uvm_procfs_last_gpu_id = gpu_id;
    if (slot < 32)
        uvm_procfs_added_retained[slot] = retained;
    if (fail_next_uvm_procfs_add) {
        fail_next_uvm_procfs_add = false;
        return -ENOMEM;
    }
    return skip_uvm_procfs_add ? 1 : 0;
}

void nv_rs_uvm_procfs_set_retained(u32, u64) {}
void nv_rs_uvm_procfs_remove_gpu(u32)
{
    uvm_procfs_remove_calls++;
}
void nv_rs_uvm_fault_poll_r620_abandon(void) { }
void nv_rs_uvm_hmm_tree_gone(u32 gpu_id, u64 va_space) { (void)gpu_id; (void)va_space; }
void nv_rs_uvm_hmm_tree_held(u32 gpu_id, u64 va_space) { (void)gpu_id; (void)va_space; }
static _Thread_local bool fail_uvm_hmm_range_taken;
static _Thread_local u32 uvm_hmm_ranges_taken;
/* While set, no retirement of the pageable pages under a new range is confirmed. */
void nv_rs_test_fail_uvm_hmm_range_taken(bool fail) { fail_uvm_hmm_range_taken = fail; }
u32 nv_rs_test_uvm_hmm_ranges_taken(void) { return uvm_hmm_ranges_taken; }
bool nv_rs_uvm_hmm_range_taken(u32 gpu_id, u64 va_space, u64 start, u64 end)
{
    (void)gpu_id;
    (void)va_space;
    (void)start;
    (void)end;
    uvm_hmm_ranges_taken++;
    return !fail_uvm_hmm_range_taken;
}
void nv_rs_uvm_hmm_tree_lost(u32 gpu_id, u64 va_space) { (void)gpu_id; (void)va_space; }
void nv_rs_uvm_hmm_gpu_quiesced(u32 gpu_id) { (void)gpu_id; }
void nv_rs_uvm_gpu_unpublished(u32 gpu_id) { (void)gpu_id; }
static u32 uvm_drains_scheduled;
void nv_rs_uvm_schedule_deferred_drain(void) { uvm_drains_scheduled++; }
u32 nv_rs_test_uvm_drains_scheduled(void) { return uvm_drains_scheduled; }

#define UNEXPECTED_KERNEL_CALL(result, name, ...) \
    result name(__VA_ARGS__) \
    { \
        fputs("unexpected kernel call: " #name "\n", stderr); \
        abort(); \
    }

static _Thread_local struct {
    bool active;
    u32 tgid;
    u64 start_time;
    u32 uid;
    int nice;
    bool has_desktop_cap;
} test_current_task;

void *nv_rs_rmapi_current_tgid(bool retain)
{
    static int sentinel;

    (void)retain;
    if (test_current_task.active)
        return (void *)(uintptr_t)(NV_RS_TEST_PID_TAG | test_current_task.tgid);
    return &sentinel;
}

void nv_rs_test_set_current_task(
    bool active, u32 tgid, u64 start_time, u32 uid, int nice, bool has_desktop_cap)
{
    test_current_task.active = active;
    test_current_task.tgid = tgid;
    test_current_task.start_time = start_time;
    test_current_task.uid = uid;
    test_current_task.nice = nice;
    test_current_task.has_desktop_cap = has_desktop_cap;
}

#define CURRENT_TASK_STUB(result, name, field) \
    result name(void) \
    { \
        if (test_current_task.active) \
            return test_current_task.field; \
        fputs("unexpected kernel call: " #name "\n", stderr); \
        abort(); \
    }

/* This fixture grants no acquisitions, including for power samples and halt invalidations. */
UNEXPECTED_KERNEL_CALL(void, nv_rs_hwmon_worker_update, u32, u32, u64, u64, bool, int64_t)
UNEXPECTED_KERNEL_CALL(void, nv_rs_uvm_dev_put, void *)
UNEXPECTED_KERNEL_CALL(void, nv_rs_nvlink_link_log, u32, u32, u32, u32, u32, u32)
CURRENT_TASK_STUB(u32, nv_rs_current_tgid, tgid)
UNEXPECTED_KERNEL_CALL(void, nv_rs_ga10x_bug_check, void *, u32, const uint8_t *, u32)
CURRENT_TASK_STUB(u64, nv_rs_current_start_time, start_time)
CURRENT_TASK_STUB(u32, nv_rs_current_uid, uid)
/* no task set up: a client gets no OS security token (NO_EUID) */
u32 nv_rs_current_euid(void) { return test_current_task.active ? test_current_task.uid : (u32)-1; }
CURRENT_TASK_STUB(int, nv_rs_current_nice, nice)
CURRENT_TASK_STUB(bool, nv_rs_current_has_desktop_cap, has_desktop_cap)
void nv_rs_current_comm(uint8_t *out, size_t len) { if (len) out[0] = 0; }
UNEXPECTED_KERNEL_CALL(void, nv_rs_gsp_radix3_abandon_pci, void *)
struct test_gsp_free_log {
    void *handles[8];
    u32 count;
};

static bool test_gsp_free_armed = false;
static struct test_gsp_free_log test_gsp_radix3_frees;
static struct test_gsp_free_log test_gsp_queue_frees;

static void test_gsp_free_record(
    const char *name,
    struct test_gsp_free_log *log,
    void *handle)
{
    if (!test_gsp_free_armed) {
        fprintf(stderr, "unexpected kernel call: %s\n", name);
        abort();
    }
    if (log->count < 8)
        log->handles[log->count] = handle;
    log->count++;
}

static u32 test_gsp_free_hits(const struct test_gsp_free_log *log, void *handle)
{
    u32 hits = 0;
    u32 n = log->count < 8 ? log->count : 8;
    for (u32 i = 0; i < n; i++) {
        if (log->handles[i] == handle)
            hits++;
    }
    return hits;
}

void nv_rs_test_gsp_free_arm(bool armed)
{
    test_gsp_free_armed = armed;
    test_gsp_radix3_frees.count = 0;
    test_gsp_queue_frees.count = 0;
}

u32 nv_rs_test_gsp_radix3_free_hits(void *handle)
{
    return test_gsp_free_hits(&test_gsp_radix3_frees, handle);
}

u32 nv_rs_test_gsp_radix3_free_total(void) { return test_gsp_radix3_frees.count; }

u32 nv_rs_test_gsp_queue_free_hits(void *handle)
{
    return test_gsp_free_hits(&test_gsp_queue_frees, handle);
}

u32 nv_rs_test_gsp_queue_free_total(void) { return test_gsp_queue_frees.count; }

void nv_rs_gsp_radix3_free(void *handle)
{
    test_gsp_free_record("nv_rs_gsp_radix3_free", &test_gsp_radix3_frees, handle);
}
UNEXPECTED_KERNEL_CALL(u64, nv_rs_gsp_radix3_page, const void *, size_t)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_pause_user_mappings, u32, bool)
/* A sleep buffer is its size only: chunks of 2 MiB at made-up bus addresses. */
int nv_rs_sleep_buffer_alloc(void *pci, u64 bytes, void **out)
{
    u64 *size = malloc(sizeof(*size));

    (void)pci;
    if (!size)
        return -ENOMEM;
    *size = bytes;
    *out = size;
    return 0;
}
void nv_rs_sleep_buffer_free(void *handle) { free(handle); }
UNEXPECTED_KERNEL_CALL(void, nv_rs_sleep_buffer_abandon, void *, u32)
void nv_rs_sleep_buffer_free_abandoned(u32 gpu_id) { (void)gpu_id; }
void nv_rs_sleep_buffer_retain_abandoned(u32 gpu_id) { (void)gpu_id; }
u64 nv_rs_sleep_buffer_chunk(const void *handle, size_t index, u64 *dma)
{
    *dma = 0x100000000 + ((u64)index << 21);
    return index < *(const u64 *)handle >> 21 ? 1u << 21 : 0;
}
void nv_rs_sleep_buffer_sync(void *handle, bool for_cpu) { (void)handle; (void)for_cpu; }
UNEXPECTED_KERNEL_CALL(void *, nv_rs_sleep_buffer_at, const void *, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_sleep_buffer_fill, void *, u64)
UNEXPECTED_KERNEL_CALL(u64, nv_rs_sleep_buffer_mismatches, const void *, u64)
UNEXPECTED_KERNEL_CALL(int, nv_rs_gsp_radix3_alloc, void *, const uint8_t *, size_t, u64 *, void **)
UNEXPECTED_KERNEL_CALL(int, nv_rs_gsp_queue_alloc, void *, u32, u32, u64 *, uint8_t **, size_t *, u32 *, void **)
UNEXPECTED_KERNEL_CALL(void, nv_rs_gsp_queue_sync_write, void *)
UNEXPECTED_KERNEL_CALL(void, nv_rs_gsp_queue_sync_write_range, void *, size_t, size_t)
UNEXPECTED_KERNEL_CALL(void, nv_rs_gsp_queue_sync_page, void *, size_t)
UNEXPECTED_KERNEL_CALL(void, nv_rs_gsp_queue_sync_read, void *)
UNEXPECTED_KERNEL_CALL(void, nv_rs_gsp_queue_sync_read_range, void *, size_t, size_t)
void nv_rs_gsp_queue_free(void *handle)
{
    test_gsp_free_record("nv_rs_gsp_queue_free", &test_gsp_queue_frees, handle);
}
UNEXPECTED_KERNEL_CALL(void, nv_rs_gsp_queue_abandon_pci, void *)
UNEXPECTED_KERNEL_CALL(int, nv_rs_gsp_pci_info, void *, void *)
UNEXPECTED_KERNEL_CALL(int, nv_rs_gsp_read_vbios, void *, uint8_t *, size_t, size_t *)
void nv_rs_gsp_log(void *, u32, u32, u32) {}
static bool test_gr_reset_armed = false;
static int test_gr_reset_rc = 0;
static u32 test_gr_reset_calls = 0;
static bool test_gr_reset_in_flight = false;
void nv_rs_test_gr_reset_arm(bool armed, int rc)
{
    test_gr_reset_armed = armed;
    test_gr_reset_rc = rc;
    test_gr_reset_calls = 0;
}
void nv_rs_test_gr_reset_set_in_flight(bool in_flight)
{
    test_gr_reset_in_flight = in_flight;
}
u32 nv_rs_test_gr_reset_calls(void) { return test_gr_reset_calls; }
int nv_rs_runtime_request_gr_reset(void *pci)
{
    (void)pci;
    if (!test_gr_reset_armed) {
        fprintf(stderr, "unexpected kernel call: nv_rs_runtime_request_gr_reset\n");
        abort();
    }
    test_gr_reset_calls++;
    return test_gr_reset_rc;
}
UNEXPECTED_KERNEL_CALL(int, nv_rs_ga10x_bar0_write_sysmem_ptes, void *, u64, const u64 *, u64, u32)
UNEXPECTED_KERNEL_CALL(int, nv_rs_ga10x_bar0_write_vram_ptes, void *, u64, u64, u64, u64, u32)
/* Armed: a port without PCIe link registers. Every word reads 0, which the callers take as "not known".
 * A test that runs the end of a GPU start arms it too: that start asks for the port, the BAR and the DMA bits. */
static bool test_link_caps_armed = false;
void nv_rs_test_link_caps_arm(bool armed) { test_link_caps_armed = armed; }
void nv_rs_ga10x_link_caps(void *pci, u32 *gpu, u32 *root, u32 *gpu_ctrl_status, u32 *root_ctrl_status, u32 *irq)
{
    (void)pci;
    if (!test_link_caps_armed) {
        fputs("unexpected kernel call: nv_rs_ga10x_link_caps\n", stderr);
        abort();
    }
    if (gpu)
        *gpu = 0;
    if (root)
        *root = 0;
    if (gpu_ctrl_status)
        *gpu_ctrl_status = 0;
    if (root_ctrl_status)
        *root_ctrl_status = 0;
    if (irq)
        *irq = 0;
}
static bool fixture_gp102_irq_on;
static bool fixture_gp102_irq_masks_before_prepare;
static int fixture_gp102_irq_prepare_rc;
static int fixture_gp102_irq_arm_rc;
static int fixture_gp102_irq_close_rc;
static u32 fixture_gp102_irq_prepares;
static u32 fixture_gp102_irq_arms;
static u32 fixture_gp102_irq_closes;
static u32 fixture_gp102_irq_closes_lost;
static u32 fixture_gp102_irq_unmasks;
static u32 fixture_gp102_irq_masks;
static u32 fixture_gp102_irq_allowed;
static u32 fixture_gp102_irq_max_vectors;
static const struct nv_rs_irq_ops *fixture_gp102_irq_ops;
static void *fixture_gp102_irq_ctx;
static int fixture_gp102_irq_sentinel;

void fixture_gp102_irq_mock(bool enable, int prepare_rc, int arm_rc, int close_rc)
{
    fixture_gp102_irq_on = enable;
    fixture_gp102_irq_masks_before_prepare = false;
    fixture_gp102_irq_prepare_rc = prepare_rc;
    fixture_gp102_irq_arm_rc = arm_rc;
    fixture_gp102_irq_close_rc = close_rc;
    fixture_gp102_irq_prepares = 0;
    fixture_gp102_irq_arms = 0;
    fixture_gp102_irq_closes = 0;
    fixture_gp102_irq_closes_lost = 0;
    fixture_gp102_irq_unmasks = 0;
    fixture_gp102_irq_masks = 0;
    fixture_gp102_irq_allowed = 0;
    fixture_gp102_irq_max_vectors = 0;
    fixture_gp102_irq_ops = NULL;
    fixture_gp102_irq_ctx = NULL;
}
/* Production `nv_rs_irq_prepare_internal` calls `ops->mask(context)` before allocating vectors;
 * the mock does so only when a test enables this flag, so existing callback counts stay. */
void fixture_gp102_irq_prepare_masks(bool enable)
{
    fixture_gp102_irq_masks_before_prepare = enable;
}
void fixture_gp102_irq_close_rc_set(int close_rc)
{
    fixture_gp102_irq_close_rc = close_rc;
}
void fixture_gp102_irq_counts(u32 *prepares, u32 *arms, u32 *closes)
{
    *prepares = fixture_gp102_irq_prepares;
    *arms = fixture_gp102_irq_arms;
    *closes = fixture_gp102_irq_closes;
}
void fixture_gp102_irq_callback_counts(u32 *unmasks, u32 *masks)
{
    *unmasks = fixture_gp102_irq_unmasks;
    *masks = fixture_gp102_irq_masks;
}
void fixture_gp102_irq_prepare_params(u32 *allowed, u32 *max_vectors)
{
    *allowed = fixture_gp102_irq_allowed;
    *max_vectors = fixture_gp102_irq_max_vectors;
}
u32 fixture_gp102_irq_close_lost_count(void) { return fixture_gp102_irq_closes_lost; }
void *fixture_gp102_irq_last_ctx(void) { return fixture_gp102_irq_ctx; }

int nv_rs_irq_prepare(void *pci, u32 allowed, u32 max_vectors, const struct nv_rs_irq_ops *ops,
                      void *ctx, void **out)
{
    (void)pci;
    if (!fixture_gp102_irq_on) {
        fputs("unexpected kernel call: nv_rs_irq_prepare\n", stderr);
        abort();
    }
    if (!ops || !ops->mask || !ops->unmask || !ops->top || !ops->thread || !ctx || !out)
        return -EINVAL;
    fixture_gp102_irq_prepares++;
    fixture_gp102_irq_allowed = allowed;
    fixture_gp102_irq_max_vectors = max_vectors;
    fixture_gp102_irq_ops = ops;
    fixture_gp102_irq_ctx = ctx;
    if (fixture_gp102_irq_masks_before_prepare)
        (void)ops->mask(ctx);
    if (fixture_gp102_irq_prepare_rc == 0)
        *out = &fixture_gp102_irq_sentinel;
    return fixture_gp102_irq_prepare_rc;
}
/* The interrupt as a test with a model (`irq_regs`) binds and arms it; the test is the interrupt. */
struct fixture_irq_ops { int (*mask)(void *); int (*unmask)(void *); u32 (*top)(void *, u32); void (*thread)(void *, u32); };
static const struct fixture_irq_ops *irq_ops;
static void *irq_ctx;
u32 fixture_irq_top(void) { return irq_ops->top(irq_ctx, 0); }
void fixture_irq_thread(void) { irq_ops->thread(irq_ctx, 0); }
struct nv_rs_test_irq_slot {
    bool allocated;
    bool armed;
    bool mask_required;
    bool all_bank_fail_closed;
    bool closing;
    struct nv_rs_irq_ops ops;
    void *context;
    void *pci;
};
bool nv_rs_pci_is_aer_mmio_blocked(void *pci);
#define NV_RS_TEST_IRQ_SLOTS 40u
static struct nv_rs_test_irq_slot test_irq_slots[NV_RS_TEST_IRQ_SLOTS];

static struct nv_rs_test_irq_slot *as_test_irq(void *ptr)
{
    for (unsigned i = 0; i < NV_RS_TEST_IRQ_SLOTS; i++) {
        if (&test_irq_slots[i] == ptr && test_irq_slots[i].allocated)
            return &test_irq_slots[i];
    }
    abort();
}

void *nv_rs_test_irq_alloc(void)
{
    for (unsigned i = 0; i < NV_RS_TEST_IRQ_SLOTS; i++) {
        if (!test_irq_slots[i].allocated) {
            test_irq_slots[i] = (struct nv_rs_test_irq_slot){ .allocated = true };
            return &test_irq_slots[i];
        }
    }
    abort();
}

void nv_rs_test_irq_free_raw(void *ptr)
{
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    *s = (struct nv_rs_test_irq_slot){ 0 };
}

bool nv_rs_test_irq_is_armed(void *ptr)
{
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    return s->armed;
}

bool nv_rs_test_irq_mask_required(void *ptr)
{
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    return s->mask_required;
}

static int test_irq_bind_fail_once;

void fixture_irq_bind_fail_once(int rc)
{
    test_irq_bind_fail_once = rc;
}

static size_t gp100_events_lock_free_at_bind;
static size_t gp100_events_lock_held_at_bind;
void fixture_gp100_events_lock_bind_reset(void)
{
    __atomic_store_n(&gp100_events_lock_free_at_bind, 0, __ATOMIC_SEQ_CST);
    __atomic_store_n(&gp100_events_lock_held_at_bind, 0, __ATOMIC_SEQ_CST);
}
void fixture_gp100_events_lock_bind_counts(size_t *free_count, size_t *held_count)
{
    *free_count = __atomic_load_n(&gp100_events_lock_free_at_bind, __ATOMIC_SEQ_CST);
    *held_count = __atomic_load_n(&gp100_events_lock_held_at_bind, __ATOMIC_SEQ_CST);
}

static int fixture_irq_bind_busy_no_mask;
void fixture_set_irq_bind_busy_no_mask(int enable) { fixture_irq_bind_busy_no_mask = enable; }

int nv_rs_irq_bind(void *ptr, const struct nv_rs_irq_ops *ops, void *context)
{
    if (pthread_mutex_trylock(&gp100_events_lock) == 0) {
        pthread_mutex_unlock(&gp100_events_lock);
        __atomic_fetch_add(&gp100_events_lock_free_at_bind, 1, __ATOMIC_SEQ_CST);
    } else {
        __atomic_fetch_add(&gp100_events_lock_held_at_bind, 1, __ATOMIC_SEQ_CST);
    }
    if (irq_regs) {
        (void)ptr;
        if (fixture_irq_bind_busy_no_mask) {
            fixture_irq_bind_busy_no_mask = 0;
            return -EBUSY;
        }
        int err = (ops && ops->mask) ? ops->mask(context) : 0;
        if (err && (err != -ESTALE || !ops->mask(context)))
            return err;
        irq_ops = (const void *)ops;
        irq_ctx = context;
        return err;
    }
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    if (!ops || !context || !ops->mask || !ops->unmask || !ops->top || !ops->thread)
        return -EINVAL;
    if (test_irq_bind_fail_once) {
        int err = test_irq_bind_fail_once;
        test_irq_bind_fail_once = 0;
        return err;
    }
    if (s->closing)
        return -ENODEV;
    if (s->context)
        return -EBUSY;
    int err = ops->mask(context);
    if (!err) {
        s->ops = *ops;
        s->context = context;
        if (!s->all_bank_fail_closed)
            s->mask_required = false;
    }
    return err;
}

/*
 * Host-fixture IRQ state-machine mirror (AGENTS.md §4 exception: this standalone
 * kernel-unit C fixture compiles without Linux kernel headers and defines its own
 * `nv_rs_pci_*` host stubs that collide with `tests/irq-mock/irq_mock.h`, so it
 * cannot directly `#include "irq_adapter.c"`). Transitions here are kept aligned
 * with production `kernel-open/nvidia/irq_adapter.c` (unified fail-closed disarm +
 * `mask_required = true` on `nv_rs_irq_arm_with` rollback mask failures, `-ESTALE`
 * first-mask disarm -> `-EIO`, rollback unmask failures, `top_lock` serialization
 * on matching temporary unmask callbacks, and `all_bank_fail_closed`).
 */
static bool test_irq_ctl_armed = false;
static int test_irq_quiesce_rc = 0;
static int test_irq_arm_rc = 0;
static u32 test_irq_quiesce_calls = 0;
static u32 test_irq_arm_calls = 0;
static bool test_irq_all_bank_fail_closed = false;
void nv_rs_test_irq_ctl_arm(bool armed, int quiesce_rc, int arm_rc)
{
    test_irq_ctl_armed = armed;
    test_irq_quiesce_rc = quiesce_rc;
    test_irq_arm_rc = arm_rc;
    test_irq_quiesce_calls = 0;
    test_irq_arm_calls = 0;
    test_irq_all_bank_fail_closed = false;
}
u32 nv_rs_test_irq_quiesce_calls(void) { return test_irq_quiesce_calls; }
u32 nv_rs_test_irq_arm_calls(void) { return test_irq_arm_calls; }

int nv_rs_irq_arm_with(void *ptr, int (*bound)(void *), int (*unmask)(void *))
{
    if (test_irq_ctl_armed) {
        (void)ptr;
        (void)bound;
        (void)unmask;
        test_irq_arm_calls++;
        return test_irq_arm_rc;
    }
    if (irq_regs) {
        if (unmask && bound == irq_ops->unmask) {
            size_t flags = nv_rs_irq_top_lock(ptr);
            int err = unmask(irq_ctx);
            nv_rs_irq_top_unlock(ptr, flags);
            return err;
        }
        return irq_ops->unmask(irq_ctx);
    }
    if (fixture_gp102_irq_on && ptr == &fixture_gp102_irq_sentinel) {
        fixture_gp102_irq_arms++;
        if (fixture_gp102_irq_arm_rc != 0)
            return fixture_gp102_irq_arm_rc;
        if (fixture_gp102_irq_ops && fixture_gp102_irq_ops->unmask) {
            fixture_gp102_irq_unmasks++;
            if (unmask && bound == fixture_gp102_irq_ops->unmask) {
                size_t flags = nv_rs_irq_top_lock(ptr);
                int err = unmask(fixture_gp102_irq_ctx);
                nv_rs_irq_top_unlock(ptr, flags);
                return err;
            }
            return fixture_gp102_irq_ops->unmask(fixture_gp102_irq_ctx);
        }
        return 0;
    }
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    if (s->closing)
        return -ENODEV;
    if (s->armed)
        return -EBUSY;
    if (!s->context)
        return -EOPNOTSUPP;
    if (s->all_bank_fail_closed)
        return -EIO;
    s->armed = true;
    int err;
    if (unmask && bound == s->ops.unmask) {
        size_t flags = nv_rs_irq_top_lock(ptr);
        err = unmask(s->context);
        nv_rs_irq_top_unlock(ptr, flags);
    } else {
        err = s->ops.unmask(s->context);
    }
    if (!err) {
        s->mask_required = false;
        return 0;
    }
    int merr = s->ops.mask(s->context);
    if (merr) {
        s->armed = false;
        s->mask_required = true;
        return merr;
    }
    s->armed = false;
    merr = s->ops.mask(s->context);
    if (merr) {
        s->mask_required = true;
        return merr;
    }
    if (s->all_bank_fail_closed)
        s->mask_required = true;
    else
        s->mask_required = false;
    return err;
}

int nv_rs_irq_quiesce(void *ptr)
{
    if (test_irq_ctl_armed) {
        (void)ptr;
        test_irq_quiesce_calls++;
        return test_irq_quiesce_rc;
    }
    if (irq_regs) {
        (void)ptr;
        int err = irq_ops->mask(irq_ctx);
        if (err)
            return err == -ESTALE ? -EIO : err;
        return irq_ops->mask(irq_ctx);
    }
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    if (s->closing)
        return -ENODEV;
    if (s->pci && nv_rs_pci_is_aer_mmio_blocked(s->pci)) {
        s->armed = false;
        s->mask_required = true;
        return -EAGAIN;
    }
    bool was_armed = s->armed;
    bool need_mask = was_armed || s->mask_required;
    if (need_mask) {
        if (!s->context || !s->ops.mask) {
            s->armed = false;
            s->mask_required = true;
            return -EIO;
        }
        int err = s->ops.mask(s->context);
        if (err) {
            if (err == -ESTALE) {
                s->armed = false;
                s->mask_required = true;
                return -EIO;
            }
            if (!was_armed)
                s->armed = false;
            s->mask_required = true;
            return err;
        }
    }
    s->armed = false;
    if (need_mask) {
        int err = s->ops.mask(s->context);
        if (err) {
            if (!was_armed) {
                s->mask_required = true;
                return err;
            }
            s->armed = true;
            if (s->ops.unmask(s->context) != 0) {
                if (s->ops.mask(s->context) == 0) {
                    s->armed = false;
                    if (s->ops.mask(s->context) == 0) {
                        if (s->all_bank_fail_closed) {
                            s->mask_required = true;
                            return -EIO;
                        }
                        s->mask_required = false;
                        return 0;
                    }
                    s->armed = true;
                    if (s->ops.unmask(s->context) != 0) {
                        s->armed = false;
                        s->mask_required = true;
                    }
                } else {
                    s->armed = false;
                    s->mask_required = true;
                }
            }
            return err;
        }
    }
    if (s->all_bank_fail_closed) {
        s->mask_required = true;
        return -EIO;
    }
    s->mask_required = false;
    return 0;
}
int nv_rs_irq_arm(void *ptr) { return nv_rs_irq_arm_with(ptr, NULL, NULL); }
int nv_rs_irq_fail_closed(void *ptr)
{
    if (test_irq_ctl_armed) {
        (void)ptr;
        test_irq_all_bank_fail_closed = true;
        return -EIO;
    }
    if (irq_regs) {
        (void)ptr;
        return -EIO;
    }
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    if (s->closing)
        return -ENODEV;
    s->armed = false;
    s->mask_required = true;
    s->all_bank_fail_closed = true;
    return -EIO;
}

void nv_rs_irq_clear_all_bank_fail_closed(void *ptr)
{
    if (test_irq_ctl_armed) {
        (void)ptr;
        test_irq_all_bank_fail_closed = false;
        return;
    }
    if (irq_regs) {
        (void)ptr;
        return;
    }
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    s->all_bank_fail_closed = false;
}

bool nv_rs_irq_is_all_bank_fail_closed(void *ptr)
{
    if (test_irq_ctl_armed) {
        (void)ptr;
        return test_irq_all_bank_fail_closed;
    }
    if (irq_regs) {
        (void)ptr;
        return false;
    }
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    return s->all_bank_fail_closed;
}

int nv_rs_irq_close_notify(void *ptr, void (*retire)(void *))
{
    if (fixture_gp102_irq_on && ptr == &fixture_gp102_irq_sentinel) {
        fixture_gp102_irq_closes++;
        if (fixture_gp102_irq_ops && fixture_gp102_irq_ops->mask) {
            fixture_gp102_irq_masks++;
            (void)fixture_gp102_irq_ops->mask(fixture_gp102_irq_ctx);
        }
        if (fixture_gp102_irq_close_rc == 0 && retire)
            retire(ptr);
        return fixture_gp102_irq_close_rc;
    }
    int err = nv_rs_irq_quiesce(ptr);
    if (err)
        return err;
    if (irq_regs) {
        irq_ops = NULL;
        irq_ctx = NULL;
        if (retire)
            retire(ptr);
        return 0;
    }
    struct nv_rs_test_irq_slot *s = as_test_irq(ptr);
    s->closing = true;
    if (retire)
        retire(ptr);
    *s = (struct nv_rs_test_irq_slot){ 0 };
    return 0;
}

int nv_rs_irq_close(void *ptr)
{
    return nv_rs_irq_close_notify(ptr, NULL);
}

int nv_rs_irq_close_lost(void *irq)
{
    if (!fixture_gp102_irq_on) {
        fputs("unexpected kernel call: nv_rs_irq_close_lost\n", stderr);
        abort();
    }
    if (irq != &fixture_gp102_irq_sentinel)
        return -EINVAL;
    fixture_gp102_irq_closes_lost++;
    return fixture_gp102_irq_close_rc;
}
UNEXPECTED_KERNEL_CALL(u64, nv_rs_os_cpu_clock, u32)
UNEXPECTED_KERNEL_CALL(int, nv_rs_pci_bar1_wc_map, void *, u64, u64, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_put_tgid, void *)
/* A failing BAR1 window read (`fixture_bar1_read_fails`): `nv_rs_pci_bar1_wc_read64` returns the code while set. */
static int bar1_read_rc;
void fixture_bar1_read_fails(int rc)
{
    bar1_read_rc = rc;
}
UNEXPECTED_KERNEL_CALL(void, nv_rs_pci_bar1_wc_unmap, void *)
UNEXPECTED_KERNEL_CALL(int, nv_rs_pci_bar1_wc_write_sysmem_ptes, void *, u64, const u64 *, u64, u32)
// GSP registers of the 615 status queue fixture (`fixture_gsp_regs(true)`): written values read back, unwritten
// ones read as zero. Off, no register is read and the 580 GSP queue fixture only rings the command doorbell.
#define NV_RS_TEST_GSP_REGS 256u
static bool gsp_regs_on;
/* A PCI handle of the DMA fixture that reaches these registers too; access through any other one aborts. */
static void *gsp_regs_pci;
/* One failing register read (`fixture_gsp_read_fails_nth` / `_once`): after `skip` reads of `offset`, the next read returns `rc`. */
static u64 gsp_read_fail_offset;
static unsigned gsp_read_fail_skip;
static int gsp_read_fail_rc;
void fixture_gsp_read_fails_nth(u64 offset, unsigned skip, int rc)
{
    gsp_read_fail_offset = offset;
    gsp_read_fail_skip = skip;
    gsp_read_fail_rc = rc;
}
void fixture_gsp_read_fails_once(u64 offset, int rc)
{
    fixture_gsp_read_fails_nth(offset, 0, rc);
}
/* The GPU's DMA is revoked right after the next read of this register (`fixture_gsp_read_loses_gpu`). */
static u64 gsp_read_loss_offset;
void fixture_gsp_read_loses_gpu(u64 offset) { gsp_read_loss_offset = offset; }
static bool tlb_inv_stuck;
static bool pmc_en_set_ignored;
void fixture_pmc_en_set_ignored(bool ignored);
void fixture_pmc_en_set_ignored(bool ignored)
{
    pmc_en_set_ignored = ignored;
}
static unsigned gsp_reg_count;
static u64 gsp_reg_offsets[NV_RS_TEST_GSP_REGS];
static u32 gsp_reg_values[NV_RS_TEST_GSP_REGS];
/* Every BAR0 read ('r') and write ('w') of the register fixture and every word written through the BAR1 window ('W',
 * at its window offset), in order, since the fixture was last switched on, and the token of each
 * nv_rs_rmapi_os_free_pages ('f'). Past the end only the count goes on. */
#define NV_RS_TEST_ACCESS_LOG 512u
struct fixture_access {
    u32 kind;
    u64 offset;
    u32 value;
};
static unsigned access_count;
static struct fixture_access access_log[NV_RS_TEST_ACCESS_LOG];
static void log_access(u32 kind, u64 offset, u32 value)
{
    if (access_count < NV_RS_TEST_ACCESS_LOG)
        access_log[access_count] = (struct fixture_access){ kind, offset, value };
    access_count++;
}
unsigned fixture_access_count(void);
unsigned fixture_access_count(void)
{
    return access_count;
}
void fixture_access_reset(void);
void fixture_access_reset(void)
{
    access_count = 0;
}
/* The `i`th access of the log; false past its end. */
bool fixture_access(unsigned i, u32 *kind, u64 *offset, u32 *value);
bool fixture_access(unsigned i, u32 *kind, u64 *offset, u32 *value)
{
    if (i >= access_count || i >= NV_RS_TEST_ACCESS_LOG)
        return false;
    *kind = access_log[i].kind;
    *offset = access_log[i].offset;
    *value = access_log[i].value;
    return true;
}
/*
 * The register fixture's BAR1 window holds what is written to it while `fixture_bar1_store(true)` (zeroed when switched
 * on; off again with the register window). Off, it stores nothing and reads 0. Each call is one entry of the log, as it
 * is one sequence of bus transactions ending in a fence: 'R' a 64-bit read (offset, low word read), 'B' a block read (offset, word count), 'Q' one 64-bit store (offset, low word), 'Z' zeroed
 * 64-bit entries (offset, count), 'F' a 32-bit fill (offset, word count), 'P' video memory PTEs (offset, count); a
 * write of words logs each word ('W', offset, word).
 */
#define NV_RS_TEST_BAR1_STORE (1u << 20)
static bool bar1_store_on;
static uint8_t bar1_store[NV_RS_TEST_BAR1_STORE];
void fixture_bar1_store(bool on);
void fixture_bar1_store(bool on)
{
    bar1_store_on = on;
    if (on)
        memset(bar1_store, 0, sizeof bar1_store);
}
static void bar1_check(const char *name, void *pci, u64 rel_off, u64 bytes)
{
    if (pci || !gsp_regs_on || (bar1_store_on && (rel_off > NV_RS_TEST_BAR1_STORE || bytes > NV_RS_TEST_BAR1_STORE - rel_off))) {
        fprintf(stderr, "unexpected kernel call: %s\n", name);
        abort();
    }
}
static void bar1_put(u64 rel_off, const void *src, u64 bytes)
{
    if (bar1_store_on)
        memcpy(bar1_store + rel_off, src, bytes);
}
static void bar1_get(u64 rel_off, void *dst, u64 bytes)
{
    if (bar1_store_on)
        memcpy(dst, bar1_store + rel_off, bytes);
    else
        memset(dst, 0, bytes);
}
void fixture_gsp_regs(bool on)
{
    gsp_regs_on = on;
    tlb_inv_stuck = false;
    pmc_en_set_ignored = false;
    test_irq_bind_fail_once = 0;
    gsp_reg_count = 0;
    access_count = 0;
    if (!on)
        bar1_store_on = false;
    gsp_regs_pci = NULL;
}
int nv_rs_pci_bar1_wc_read64(void *pci, u64 rel_off, u64 *value)
{
    if (bar1_read_rc)
        return bar1_read_rc;
    bar1_check("nv_rs_pci_bar1_wc_read64", pci, rel_off, 8);
    bar1_get(rel_off, value, 8);
    log_access('R', rel_off, (u32)*value);
    return 0;
}
int nv_rs_pci_bar1_wc_write_words(void *pci, u64 rel_off, const u32 *words, u32 count)
{
    bar1_check("nv_rs_pci_bar1_wc_write_words", pci, rel_off, 4ull * count);
    bar1_put(rel_off, words, 4ull * count);
    for (u32 i = 0; i < count; i++)
        log_access('W', rel_off + 4u * i, words[i]);
    return 0;
}
/* Off the store, a window whose word at offset `o` of the kernel-side area reads `0x5 << 60 | o / 8`: a test of the
 * block read sees the offset, the count and the order of the words it gets. */
int nv_rs_pci_bar1_wc_read_block(void *pci, u64 rel_off, u64 *vals, u32 count)
{
    if (!bar1_store_on) {
        (void)pci;
        for (u32 i = 0; i < count; i++)
            vals[i] = 0x5000000000000000ULL | (rel_off / 8 + i);
        return 0;
    }
    bar1_check("nv_rs_pci_bar1_wc_read_block", pci, rel_off, 8ull * count);
    bar1_get(rel_off, vals, 8ull * count);
    log_access('B', rel_off, count);
    return 0;
}
int nv_rs_pci_bar1_wc_write64(void *pci, u64 rel_off, u64 value)
{
    bar1_check("nv_rs_pci_bar1_wc_write64", pci, rel_off, 8);
    bar1_put(rel_off, &value, 8);
    log_access('Q', rel_off, (u32)value);
    return 0;
}
int nv_rs_pci_bar1_wc_write64_batch(void *pci, u64 rel_off, const u64 *vals, u32 count)
{
    bar1_check("nv_rs_pci_bar1_wc_write64_batch", pci, rel_off, 8ull * count);
    for (u32 i = 0; i < count; i++) {
        bar1_put(rel_off + 8ull * i, &vals[i], 8);
        log_access('Q', rel_off + 8ull * i, (u32)vals[i]);
    }
    return 0;
}
int nv_rs_pci_bar1_wc_zero64_batch(void *pci, u64 rel_off, u32 count)
{
    static const u64 zero;
    bar1_check("nv_rs_pci_bar1_wc_zero64_batch", pci, rel_off, 8ull * count);
    for (u32 i = 0; i < count; i++)
        bar1_put(rel_off + 8ull * i, &zero, 8);
    log_access('Z', rel_off, count);
    return 0;
}
int nv_rs_pci_bar1_wc_fill32(void *pci, u64 rel_off, u32 value, u32 count)
{
    bar1_check("nv_rs_pci_bar1_wc_fill32", pci, rel_off, 4ull * count);
    for (u32 i = 0; i < count; i++)
        bar1_put(rel_off + 4ull * i, &value, 4);
    log_access('F', rel_off, count);
    return 0;
}
/* Zeroes by BAR1 offset, not by the offset in the mapped window: logged only ('C', offset, bytes). From the call after
 * `fixture_bar1_zero_fails_after(n)` on, n calls work and later ones cannot map the window. */
static u32 bar1_zeroes_left = UINT32_MAX;
void fixture_bar1_zero_fails_after(u32 calls) { bar1_zeroes_left = calls; }
int nv_rs_pci_bar1_zero(void *pci, u64 offset, u64 bytes)
{
    if (pci || !gsp_regs_on) {
        fputs("unexpected kernel call: nv_rs_pci_bar1_zero\n", stderr);
        abort();
    }
    if (bar1_zeroes_left == 0)
        return -ENOMEM;
    if (bar1_zeroes_left != UINT32_MAX)
        bar1_zeroes_left--;
    log_access('C', offset, (u32)bytes);
    return 0;
}
int nv_rs_pci_bar1_wc_write_vram_ptes(void *pci, u64 rel_off, u64 phys_start, u64 step_bytes, u64 flags, u32 count)
{
    bar1_check("nv_rs_pci_bar1_wc_write_vram_ptes", pci, rel_off, 8ull * count);
    for (u32 i = 0; i < count; i++) {
        u64 pte = ((phys_start + (u64)i * step_bytes) >> 4) | flags;
        bar1_put(rel_off + 8ull * i, &pte, 8);
    }
    log_access('P', rel_off, count);
    return 0;
}
/* The BAR2 mapping: 'm' with the offset it starts at, 'u' when it goes. */
int nv_rs_pci_bar2_wc_map(void *pci, u64 start, u64 bytes) { (void)pci; log_access('m', start, (u32)bytes); return 0; }
void nv_rs_pci_bar2_wc_unmap(void *pci) { (void)pci; log_access('u', 0, 0); }
/* The uncached BAR2 mapping the probe reads through. Its reads and writes (nv_rs_pci_bar2_read32/write32) are the Rust mock's in rmapi_engine.rs, which asks for the mapping. */
static bool bar2_mapped; /* the test GPU's pci is NULL */
static void *bar2_mapped_pci;
int nv_rs_pci_bar2_map(void *pci, u64 bytes) { (void)bytes; bar2_mapped = true; bar2_mapped_pci = pci; return 0; }
void nv_rs_pci_bar2_unmap(void *pci) { if (bar2_mapped_pci == pci) bar2_mapped = false; }
bool fixture_pci_bar2_mapped(void *pci) { return bar2_mapped && bar2_mapped_pci == pci; }
void fixture_gsp_regs_of(void *pci) { gsp_regs_pci = pci; }
static bool gsp_regs_refuse(void *pci) { return pci && pci != gsp_regs_pci; }
struct nv_rs_pci;
bool nv_rs_pci_is_removed(struct nv_rs_pci *pci);
/* A test's mark for a GPU, which is no adapter: it is never removed. */
static void *gsp_regs_mark;
void fixture_gsp_regs_of_mark(void *mark) { gsp_regs_pci = gsp_regs_mark = mark; }
/* As nv_rs_pci_irq_access of the adapter, which reaches no register of a removed GPU. */
static bool gsp_regs_removed(void *pci) { return pci && pci != gsp_regs_mark && nv_rs_pci_is_removed(pci); }
void fixture_tlb_invalidate_stuck(bool stuck)
{
    tlb_inv_stuck = stuck;
    if (!stuck && gsp_regs_on) {
        for (unsigned i = 0; i < gsp_reg_count; i++) {
            if (gsp_reg_offsets[i] == 0x00b830b0u || gsp_reg_offsets[i] == 0x00100cbcu)
                gsp_reg_values[i] &= ~(1u << 31);
        }
    }
}
/* Whether the register at `offset` was read or written since the window was last switched on. */
bool fixture_gsp_reg_touched(u64 offset);
bool fixture_gsp_reg_touched(u64 offset)
{
    for (unsigned i = 0; i < gsp_reg_count; i++)
        if (gsp_reg_offsets[i] == offset)
            return true;
    return false;
}
static u32 *gsp_reg(u64 offset)
{
    for (unsigned i = 0; i < gsp_reg_count; i++)
        if (gsp_reg_offsets[i] == offset)
            return &gsp_reg_values[i];
    if (gsp_reg_count == NV_RS_TEST_GSP_REGS)
        abort();
    gsp_reg_offsets[gsp_reg_count] = offset;
    gsp_reg_values[gsp_reg_count] = 0;
    return &gsp_reg_values[gsp_reg_count++];
}
int nv_rs_ga10x_bar0_fill32(void *pci, u64 offset, u32 value, u32 count)
{
    (void)offset;
    (void)value;
    (void)count;
    if (pci || !gsp_regs_on) {
        fputs("unexpected kernel call: nv_rs_ga10x_bar0_fill32\n", stderr);
        abort();
    }
    return 0;
}
int nv_rs_pci_read32_irq(void *pci, u64 offset, u32 *value)
{
    if (irq_regs)
        return irq_regs(pci, offset, value, false);
    if (gsp_regs_refuse(pci) || !gsp_regs_on) {
        fputs("unexpected kernel call: nv_rs_pci_read32_irq\n", stderr);
        abort();
    }
    if (gsp_regs_removed(pci))
        return -ENODEV;
    if (gsp_read_fail_rc && offset == gsp_read_fail_offset) {
        if (gsp_read_fail_skip) {
            gsp_read_fail_skip--;
        } else {
            int rc = gsp_read_fail_rc;
            gsp_read_fail_rc = 0;
            return rc;
        }
    }
    *value = *gsp_reg(offset);
    log_access('r', offset, *value);
    if (gsp_read_loss_offset && offset == gsp_read_loss_offset) {
        gsp_read_loss_offset = 0;
        fixture_suspend_dma_revoke(true);
    }
    return 0;
}
/* The VF invalidate lock (pci_adapter.c): the unit tests run one thread on a fake adapter. */
void nv_rs_pci_mmu_invalidate_lock(void *pci)
{
    (void)pci;
}
void nv_rs_pci_mmu_invalidate_unlock(void *pci)
{
    (void)pci;
}
int nv_rs_pci_check_bar0_write32(void *pci, u64 offset)
{
    (void)pci;
    if (offset & 3)
        return -EINVAL;
    if (offset > 0x0fffffffu)
        return -ERANGE;
    return 0;
}
int nv_rs_pci_write32_irq_after(void *pci, u64 offset, u32 value,
                                void (*before_write)(void *), void *ctx)
{
    if (irq_regs) {
        /* fixture_irq_regs models register writes without a separate authorization step;
         * callers with a before_write callback must use gsp_regs_on so callback ordering
         * (after authorization, before write) matches production. */
        if (before_write)
            abort();
        return irq_regs(pci, offset, &value, true);
    }
    if (gsp_regs_refuse(pci))
        abort();
    if (gsp_regs_removed(pci))
        return -ENODEV;
    if (gsp_regs_on) {
        if (before_write)
            before_write(ctx);
        log_access('w', offset, value);
        /* The fixture's FB flush, L2 dirty flush, L2 system-memory invalidate and TLB invalidate finish at once. */
        if (offset == 0x00070000u || offset == 0x00070010u || offset == 0x00b80f00u)
            value = 0;
        else if ((offset == 0x00b830b0u || offset == 0x00100cbcu) && !tlb_inv_stuck)
            value &= ~(1u << 31);
        else if (offset == 0x00000160u && !pmc_en_set_ignored)
            *gsp_reg(0x00000140u) |= value;
        else if (offset == 0x00000164u && !pmc_en_set_ignored)
            *gsp_reg(0x00000144u) |= value;
        else if (offset == 0x00000180u)
            *gsp_reg(0x00000140u) &= ~value;
        else if (offset == 0x00000184u)
            *gsp_reg(0x00000144u) &= ~value;
        *gsp_reg(offset) = value;
        return 0;
    }
    if (offset != 0x110c00 || value)
        abort();
    if (before_write)
        before_write(ctx);
    return 0;
}
int nv_rs_pci_write32_irq(void *pci, u64 offset, u32 value)
{
    return nv_rs_pci_write32_irq_after(pci, offset, value, NULL, NULL);
}
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_abandon_pages, u64)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_acquire_cap, u32, int, u64 *)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_engine_events_now, void)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_add_context, int, u32, u64, u64, u32, u64)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_alloc_pages, u64, u64, bool, u32, u64 *)
static _Thread_local u64 fixture_gtt_page;
void fixture_set_gtt_page(u64 page) { fixture_gtt_page = page; }
u32 nv_rs_rmapi_os_alloc_gtt(u32, u64 count, u64 *token)
{
    if (!fixture_gtt_page || !count) {
        fputs("unexpected kernel call: nv_rs_rmapi_os_alloc_gtt\n", stderr);
        abort();
    }
    *token = fixture_gtt_page;
    return 0;
}
static _Thread_local bool gtt_evict;
void fixture_gtt_evict(bool on);
void fixture_gtt_evict(bool on) { gtt_evict = on; }
bool nv_rs_rmapi_gtt_evict_enabled(void) { return gtt_evict; }
static _Thread_local bool evict_mapped;
void fixture_evict_mapped(bool on);
void fixture_evict_mapped(bool on) { evict_mapped = on; }
bool nv_rs_rmapi_evict_mapped_enabled(void) { return evict_mapped; }
void nv_rs_rmapi_hold_out(u32 tgid);
static _Thread_local u32 held_out;
void nv_rs_rmapi_hold_out(u32 tgid) { held_out = tgid; }
u32 fixture_held_out(void);
u32 fixture_held_out(void) { return held_out; }
static _Thread_local bool lock_park;
void fixture_lock_park(bool on);
void fixture_lock_park(bool on) { lock_park = on; }
bool nv_rs_rmapi_lock_park_enabled(void) { return lock_park; }
bool nv_rs_uvm_trylock(void) { return true; }
void nv_rs_uvm_unlock(void) {}
void nv_rs_uvm_lock_both(void) {}
void nv_rs_uvm_unlock_both(void) {}
bool nv_rs_rmapi_gtt_coherent(u32, u64 token)
{
    return fixture_gtt_page && token == fixture_gtt_page;
}
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_alloc_rusd, u32, u64, u64 *, u64 *)
/* Pages given back through nv_rs_rmapi_os_free_pages, counted for the release tests. */
static unsigned long freed_page_calls;
void nv_rs_rmapi_os_free_pages(u64 pages)
{
    log_access('f', pages, 0);
    freed_page_calls++;
}
unsigned long fixture_freed_pages(void);
unsigned long fixture_freed_pages(void)
{
    return freed_page_calls;
}
UNEXPECTED_KERNEL_CALL(u64, nv_rs_rmapi_os_kernel_address, u64)
static u32 shared_sem_cmpxchg_bytes(const char *name, u64 token, u64 offset,
                                    const void *expected, const void *desired,
                                    void *prev, size_t width)
{
    if (!shared_sem_matches(token)) {
        fprintf(stderr, "unexpected kernel call: %s\n", name);
        abort();
    }
    if (shared_sem_cmpxchg_busy > 0) {
        shared_sem_cmpxchg_busy--;
        return 0x03;
    }
    if (!shared_sem_range_ok(offset, width))
        return 0x1f;
    memcpy(prev, shared_sem_mem + (size_t)offset, width);
    if (memcmp(prev, expected, width) == 0) {
        memcpy(shared_sem_mem + (size_t)offset, desired, width);
        if (shared_sem_adv_armed) {
            shared_sem_adv_armed = false;
            nv_rs_test_shared_sem_write_u64(shared_sem_adv_off, shared_sem_adv_val);
        }
    }
    return 0;
}
u32 nv_rs_rmapi_os_kernel_cmpxchg_u32(u32 gpu, u64 token, u64 offset, u32 expected, u32 desired, u32 *prev)
{
    (void)gpu;
    return shared_sem_cmpxchg_bytes("nv_rs_rmapi_os_kernel_cmpxchg_u32", token, offset,
                                    &expected, &desired, prev, sizeof(u32));
}
u32 nv_rs_rmapi_os_kernel_cmpxchg_u64(u32 gpu, u64 token, u64 offset, u64 expected, u64 desired, u64 *prev)
{
    (void)gpu;
    return shared_sem_cmpxchg_bytes("nv_rs_rmapi_os_kernel_cmpxchg_u64", token, offset,
                                    &expected, &desired, prev, sizeof(u64));
}
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_kernel_map, u64, u64)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_kernel_map_register, u32, u64, u64, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_kernel_map_va, u64, u64, u64, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_kernel_map_video, u32, u64, u64, u64 *)
u32 nv_rs_rmapi_os_kernel_read(u32 gpu, u64 token, u64 offset, uint8_t *out, size_t len)
{
    (void)gpu;
    if (!shared_sem_matches(token)) {
        fputs("unexpected kernel call: nv_rs_rmapi_os_kernel_read\n", stderr);
        abort();
    }
    return shared_sem_read_bytes(offset, out, len);
}
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_kernel_read_u64, u64, u64, u64 *)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_kernel_unmap, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_kernel_unmap_io, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_kernel_unmap_video, u64)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_kernel_video_phys, u32, u64, u64, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_lock_user_pages, u64, u64, bool, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_map_doorbell, u32, u64, u64, int, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_map_pascal_userd, u32, u64, u64, int, u64, u32, u64 *, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_map_register, u32, u64, u64, bool, int, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_map_video, u32, u64, u64, int, u64 *, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_map_video_dyn, u32, const struct nv_rs_extent *, size_t, bool, u64, int, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_map_video_scatter, u32, u64, const struct nv_rs_extent *, size_t, int, u64 *, u64 *)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_revoke_bar1_cookie, u32, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_dyn_bar1_ready, u32, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_bar1_static_ready, u32, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_bar1_static_clear, u32)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_note_kernel_status, u32, u32, u32)
UNEXPECTED_KERNEL_CALL(bool, nv_rs_rmapi_dyn_bar1_is_live, u32)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_drop_revoked_dmabuf_pins, u32)
UNEXPECTED_KERNEL_CALL(int, nv_rs_rmapi_os_acquire_kms_pages, u64, u64, void **, u32 *, u32 *, u64 *)
static _Thread_local bool test_page_dma_batch;
void nv_rs_test_page_dma_batch(bool on) { test_page_dma_batch = on; }
u32 nv_rs_rmapi_os_page_dma_batch(u32, u64 token, u64 start, u64 count, u64 *out)
{
    if (!test_page_dma_batch) {
        fputs("unexpected kernel call: nv_rs_rmapi_os_page_dma_batch\n", stderr);
        abort();
    }
    for (u64 i = 0; i < count; i++)
        out[i] = token + (start + i) * 0x1000;
    return 0;
}
/* The same contiguous addresses as the batch above, in one answer. */
u32 nv_rs_rmapi_os_dma_single_seg(u32 gpu, u64 token, u64 start, u64 count, u64 *base)
{
    (void)count;
    return nv_rs_rmapi_os_page_dma_batch(gpu, token, start, 1, base);
}
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_page_dma_peek_batch, u32, u64, u64, u64, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_page_structs, u64, void **, u32 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_match_offset, u64, u64, u64 *)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_mem_check_atomic, u32, u64, u64, u64)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_mem_pin_atomic, u32, u64, u64, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_mem_unpin_atomic, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_release_cap, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_release_retained, u64)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_retain_pages, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_unlock_user_pages, u64)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_os_unmap_pascal_userd, u64)
UNEXPECTED_KERNEL_CALL(u32, nv_rs_rmapi_os_user_map, u64, u64, u32, u64 *)
UNEXPECTED_KERNEL_CALL(void, nv_rs_rmapi_retire_pci_dma, void *)
UNEXPECTED_KERNEL_CALL(int, nv_rs_runtime_request_hshub_update, void *, u32, u32, u32, u32)
bool nv_rs_runtime_gr_reset_in_flight(void *pci) { (void)pci; return test_gr_reset_in_flight; }
/* managed mmap: identity DMA; chunk allocation with an injectable failure after half of one chunk */
static _Thread_local u64 test_uvm_dma_translations;
static _Thread_local bool test_fail_next_cpu_dma;
u64 nv_rs_test_uvm_dma_translations(void) { return test_uvm_dma_translations; }
void nv_rs_test_fail_next_cpu_dma(void) { test_fail_next_cpu_dma = true; }
/* A host pointer has more bits than an older GPU can address. */
/* This thread's DMA address of a page: its host pointer, cut to `mask`, with the bits of `set` on. */
static _Thread_local u64 test_uvm_cpu_dma_mask = ~0ULL;
static _Thread_local u64 test_uvm_cpu_dma_set;
void nv_rs_test_uvm_cpu_dma_bits(u64 mask, u64 set)
{
    test_uvm_cpu_dma_mask = mask;
    test_uvm_cpu_dma_set = set;
}
u64 nv_rs_uvm_cpu_to_dma(u32 gpu_id, void *cpu)
{
    (void)gpu_id;
    test_uvm_dma_translations++;
    if (test_fail_next_cpu_dma) {
        test_fail_next_cpu_dma = false;
        return 0;
    }
    return ((uintptr_t)cpu & test_uvm_cpu_dma_mask) | test_uvm_cpu_dma_set;
}
static _Thread_local u32 test_uvm_cached_dma_prefix_cap;
void nv_rs_test_uvm_cached_dma_prefix_cap(u32 cap) { test_uvm_cached_dma_prefix_cap = cap; }
int nv_rs_uvm_cached_dma_prefix(u32 gpu_id, void *const *cpu_pages, u64 first_dma, u32 count)
{
    if (!cpu_pages || !count || count > 32 || !first_dma)
        return -1;
    u32 limit = (test_uvm_cached_dma_prefix_cap && test_uvm_cached_dma_prefix_cap < count)
                    ? test_uvm_cached_dma_prefix_cap
                    : count;
    for (u32 i = 0; i < limit; i++) {
        if (!cpu_pages[i])
            return -1;
        u64 off = (u64)i * 4096ULL;
        if (first_dma > (~(u64)0) - off)
            return -1;
        if (nv_rs_uvm_cpu_to_dma(gpu_id, cpu_pages[i]) != first_dma + off)
            return -1;
    }
    return (int)limit;
}
static u32 test_uvm_inserted_pages;
static int test_uvm_insert_page_rc;
static u64 test_uvm_eager_budget = 16ULL * 1024 * 1024;
u32 test_uvm_insert_calls;
u32 test_uvm_insert_fail_call; /* 1-based, 0 never */

void nv_rs_test_uvm_mmap_reset(int insert_rc, u64 budget_bytes)
{
    test_uvm_inserted_pages = 0;
    test_uvm_insert_page_rc = insert_rc;
    test_uvm_eager_budget = budget_bytes;
    test_uvm_freed_count = 0;
}

u32 nv_rs_test_uvm_inserted_pages(void)
{
    return test_uvm_inserted_pages;
}

int nv_rs_uvm_alloc_insert_pages(void *vma, u64 addr, void **cpu_out, u32 count)
{
    bool fail = ++test_uvm_insert_calls == test_uvm_insert_fail_call;
    u32 i, n = fail ? count / 2 : count;

    if (!vma || (addr & 0xfffULL) || !count || count > 64)
        abort();
    for (i = 0; i < n; i++) {
        if (cpu_out[i] || !(cpu_out[i] = aligned_alloc(4096, 4096)))
            abort();
        memset(cpu_out[i], 0, 4096);
    }
    if (fail)
        return -ENOMEM;
    test_uvm_inserted_pages += count;
    return 0;
}

int nv_rs_uvm_insert_page(void *vma, u64 va, void *cpu)
{
    if (!vma || !cpu || (va & 0xfffULL))
        return -22;
    test_uvm_inserted_pages++;
    return test_uvm_insert_page_rc;
}

void nv_rs_uvm_cond_resched(void) {}

u64 nv_rs_uvm_eager_budget_bytes(void)
{
    return test_uvm_eager_budget;
}

static u32 test_os_pages_uc_calls;
static u32 test_os_pages_wc_calls;
static u32 test_os_pages_wb_calls;
static bool test_os_pages_uc_ok = true;
static bool test_os_pages_wc_ok = true;
static bool test_os_pages_wb_ok = true;

void nv_rs_test_os_pages_reset(bool uc_ok, bool wc_ok, bool wb_ok)
{
    test_os_pages_uc_calls = 0;
    test_os_pages_wc_calls = 0;
    test_os_pages_wb_calls = 0;
    test_os_pages_uc_ok = uc_ok;
    test_os_pages_wc_ok = wc_ok;
    test_os_pages_wb_ok = wb_ok;
}

void nv_rs_test_os_pages_counts(u32 *uc, u32 *wc, u32 *wb)
{
    if (uc)
        *uc = test_os_pages_uc_calls;
    if (wc)
        *wc = test_os_pages_wc_calls;
    if (wb)
        *wb = test_os_pages_wb_calls;
}

bool nv_rs_rmapi_os_pages_uc(void *pages, u64 count)
{
    (void)pages;
    (void)count;
    test_os_pages_uc_calls++;
    return test_os_pages_uc_ok;
}

bool nv_rs_rmapi_os_pages_wc(void *pages, u64 count)
{
    (void)pages;
    (void)count;
    test_os_pages_wc_calls++;
    return test_os_pages_wc_ok;
}

bool nv_rs_rmapi_os_pages_wb(void *pages, u64 count)
{
    (void)pages;
    (void)count;
    test_os_pages_wb_calls++;
    return test_os_pages_wb_ok;
}
bool nv_rs_acpi_nvpcf_present(void) { return false; }

int nv_rs_acpi_eval_nvpcf_dsm(u32 subfunc,
                              const uint8_t *in_buf,
                              uint16_t in_len,
                              uint8_t *out_buf,
                              uint16_t *inout_len)
{
    (void)subfunc;
    (void)in_buf;
    (void)in_len;
    (void)out_buf;
    (void)inout_len;
    return -95;
}
u32 nv_rs_pci_relaxed_ordering_mode(void)
{
    return 0;
}

bool nv_rs_pci_relaxed_ordering_active(void *pci)
{
    (void)pci;
    return false;
}

void nv_rs_hmm_lock(void) {}
void nv_rs_hmm_unlock(void) {}

/* Services of the Maxwell/Pascal start. */
static bool fixture_ri_inforom;
void fixture_ri_inforom_set(bool value) { fixture_ri_inforom = value; }
bool nv_rs_ri_inforom(void) { return fixture_ri_inforom; }
bool nv_rs_pascal_cold_post_unverified(void) { return false; }
static bool fixture_gp100_cold_post;
void fixture_gp100_cold_post_set(bool value) { fixture_gp100_cold_post = value; }
bool nv_rs_gp100_cold_post(void) { return fixture_gp100_cold_post; }
u32 nv_rs_gp100_cold_fb(void) { return 0; }
static u32 fixture_gp100_events_mask;
void fixture_gp100_events_set(u32 mask) { fixture_gp100_events_mask = mask; }
u32 nv_rs_gp100_events(void) { return fixture_gp100_events_mask; }
static bool fixture_gp100_signed_gr;
void fixture_gp100_signed_gr_set(bool on) { fixture_gp100_signed_gr = on; }
bool nv_rs_gp100_signed_gr(void) { return fixture_gp100_signed_gr; }
static u32 fixture_gv100_cg;
void fixture_gv100_cg_set(u32 value) { fixture_gv100_cg = value; }
u32 nv_rs_gv100_cg(void) { return fixture_gv100_cg; }
bool nv_rs_uvm_pma_window_enabled(void) { return false; }
int nv_rs_open_trace_enabled(void) { return 0; }
u32 nv_rs_vram_limit_mb(void) { return 0; }
size_t nv_rs_vram_limit_mb_map_copy(uint8_t *, size_t) { return 0; }
u32 nv_rs_p100_hbm_ndiv(void) { return 0; }
u32 nv_rs_p4_gpc_ndiv(void) { return 0; }
bool nv_rs_idle_pstate(void) { return true; }
u32 nv_rs_idle_pstate_delay_s(void) { return 5; }
void nv_rs_p4_clock_log(void *, const uint8_t *, u32, u32, bool) {}
size_t nv_rs_p100_hbm_ndiv_map_copy(uint8_t *, size_t) { return 0; }
u32 nv_rs_gddr5x_timing_profile(void) { return 0; }
u32 nv_rs_gm107_elcg(void) { return 0; }
u32 nv_rs_gm107_cg(void) { return 0; }
u32 nv_rs_gm107_gddr5_profile(void) { return 0; }
u32 nv_rs_gp104_mclk_p0(void) { return 0; }
size_t nv_rs_gddr5x_timing_map_copy(uint8_t *, size_t) { return 0; }
void nv_rs_gddr5x_timing_log(u32, u32, u32, u32, u32) {}
void nv_rs_hbm_clock_arch_log(u32, u32, u32, u32, u32, u32) {}
bool nv_rs_unlock_ada_tpc(void) { return false; }
u32 nv_rs_ada_tpc_drop_ms(void) { return 335; }
void nv_rs_ada_tpc_unlock_log(u32, uint8_t, u32, u32, u32, u32) {}
static char fixture_legacy_fw_log[512];
/* The log lines since the last call, one after the other, cut at the end. */
const char *fixture_legacy_fw_log_take(void)
{
    static char taken[sizeof(fixture_legacy_fw_log)];

    memcpy(taken, fixture_legacy_fw_log, sizeof(taken));
    fixture_legacy_fw_log[0] = 0;
    return taken;
}
void nv_rs_legacy_fw_log(void *, const uint8_t *what, int err)
{
    size_t used = strlen(fixture_legacy_fw_log);

    snprintf(fixture_legacy_fw_log + used, sizeof(fixture_legacy_fw_log) - used, "%s: %d\n",
             (const char *)what, err);
}
void nv_rs_legacy_no_compute_log(void *, u32, int, u32) {}
/* Only a start that activates its engines gets to these, and no kernel-unit test does. */
void *nv_rs_pci_pdev(void *) { if (!test_link_caps_armed) abort(); return 0; }
int nv_rs_pci_bar0_info(void *, u64 *, u64 *, u64 *) { if (!test_link_caps_armed) abort(); return -1; }
u32 nv_rs_rmapi_gpu_dma_bits(u32) { if (!test_link_caps_armed) abort(); return 47; }
void nv_rs_rmapi_runtime_userd_ready(u32, bool) { abort(); }
int nv_rs_runtime_park_wait(void *) { abort(); }
void nv_rs_runtime_gr_reset_complete(void *, int) { abort(); }
void nv_rs_runtime_hshub_complete(void *, int) { abort(); }
u32 nv_rs_os_context(void) { return 0; }
void nv_rs_os_busy_ms(u32 ms) { (void)ms; }
/* Defaults match production `registry_adapter.c`: `NVreg_EnableMSI=1`, no registry strings. */
static u32 fixture_registry_msi_enable = 1;
static const char *fixture_registry_msi_global;
static const char *fixture_registry_msi_per_device;
void fixture_registry_msi_options(u32 enable, const char *global, const char *per_device)
{
    fixture_registry_msi_enable = enable;
    fixture_registry_msi_global = global;
    fixture_registry_msi_per_device = per_device;
}
u32 nv_rs_registry_msi_options(const char **global, const char **per_device)
{
    if (global)
        *global = fixture_registry_msi_global;
    if (per_device)
        *per_device = fixture_registry_msi_per_device;
    return fixture_registry_msi_enable;
}
/* Cold-PCI registration fixture: aborts by default unless a test enables
 * `fixture_cold_irq_set(true, err)` to exercise `ColdRegistration` ->
 * `PublishedColdIrq` -> `LiveEngine` arm/refresh/teardown end to end. */
static bool fixture_cold_irq_enabled;
static int fixture_cold_irq_error;
void fixture_cold_irq_set(bool enabled, int register_error)
{
    fixture_cold_irq_enabled = enabled;
    fixture_cold_irq_error = register_error;
}
int nv_rs_irq_cold_capabilities(void *pci, bool query_msix, u32 *msix_vectors,
    bool *msi_capable, bool *legacy_irq_present)
{
    (void)pci;
    (void)query_msix;
    if (!fixture_cold_irq_enabled)
        abort();
    if (!msix_vectors || !msi_capable || !legacy_irq_present)
        return -EINVAL;
    *msix_vectors = 0;
    *msi_capable = true;
    *legacy_irq_present = true;
    return 0;
}
int nv_rs_irq_register_cold_pci(void *pci, u32 msi_config, u32 admitted_msix_vectors,
    bool msi_capable, bool legacy_irq_present, void **out)
{
    (void)msi_config;
    (void)admitted_msix_vectors;
    (void)msi_capable;
    (void)legacy_irq_present;
    if (!fixture_cold_irq_enabled)
        abort();
    if (!out)
        return -EINVAL;
    if (fixture_cold_irq_error) {
        *out = NULL;
        return fixture_cold_irq_error;
    }
    *out = nv_rs_test_irq_alloc();
    if (*out)
        as_test_irq(*out)->pci = pci;
    return 0;
}
void nv_rs_irq_msix_boot_timeout(void *pci, uint8_t progress)
{
    (void)pci;
    (void)progress;
}
