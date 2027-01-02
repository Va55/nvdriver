/* Host fixtures for the actual PCI adapter source; no physical device access. */
#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#include <stddef.h>
#include <string.h>
#include <limits.h>
#include <errno.h>
#include <assert.h>
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
typedef uint64_t resource_size_t;
#define __iomem
#define GFP_KERNEL 0
#define IORESOURCE_MEM 0x200
#define IORESOURCE_MEM_64 0x00100000UL
#define IORESOURCE_UNSET 0x20000000UL
#define IORESOURCE_BUSY 0x80000000UL
#define PCI_COMMAND 0x04
#define PCI_COMMAND_MEMORY 0x02
#define PCI_PM_CTRL 4
#define PCI_PM_CTRL_STATE_MASK 0x0003
#define PCI_PM_CTRL_NO_SOFT_RESET 0x0008
#define PCI_COMMAND_MASTER 0x04
#define PCI_EXP_DEVCTL 0x08
#define PCI_EXP_DEVCTL_RELAX_EN 0x0010
#define PCI_EXP_DEVSTA 0x0a
#define PCI_EXP_DEVSTA_TRPND 0x20
#define PCI_DEV_FLAGS_NO_RELAXED_ORDERING (1u << 11)
#define U16_MAX UINT16_MAX
#define U64_MAX UINT64_MAX
#define PCI_BASE_CLASS_DISPLAY 3
#define PCIBIOS_SUCCESSFUL 0
#define PCI_DEVFN(slot,function) (((slot)<<3)|(function))
#define DMA_BIT_MASK(bits) ((bits)==64?UINT64_MAX:((1ULL<<(bits))-1))
#define READ_ONCE(v) (v)
#define WRITE_ONCE(v,n) ((v)=(n))
#define smp_store_release(p, v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)
#define smp_load_acquire(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define container_of(ptr,type,field) ((type*)((char*)(ptr)-offsetof(type,field)))
#ifndef KERNEL_VERSION
#define KERNEL_VERSION(a,b,c) (((a) << 16) + ((b) << 8) + (c))
#endif
#ifndef LINUX_VERSION_CODE
#define LINUX_VERSION_CODE KERNEL_VERSION(6, 18, 0)
#endif
#ifndef IS_ENABLED
#define NV_RS_ARG_PLACEHOLDER_1 0,
#define NV_RS_TAKE_SECOND(a, b, ...) b
#define NV_RS_IS_ENABLED_2(x) NV_RS_TAKE_SECOND(x 1, 0)
#define NV_RS_IS_ENABLED_1(x) NV_RS_IS_ENABLED_2(NV_RS_ARG_PLACEHOLDER_##x)
#define IS_ENABLED(option) NV_RS_IS_ENABLED_1(option)
#endif
static unsigned int fixture_pci_module_refs;
static bool fixture_pci_module_going;
#define THIS_MODULE NULL
#define __module_get(m) ((void)(m), ++fixture_pci_module_refs)
#define try_module_get(m) (!fixture_pci_module_going && (__module_get(m), true))
#define module_put(m) do { (void)(m); assert(fixture_pci_module_refs); --fixture_pci_module_refs; } while (0)
struct mutex {int placeholder;};
#define DEFINE_MUTEX(name) struct mutex name = {0}
static void mutex_init(struct mutex*m){(void)m;}
static void mutex_lock(struct mutex*m){(void)m;}
#define jiffies 0UL
#define time_after_eq(a, b) ((long)((a) - (b)) >= 0)
static inline void usleep_range(unsigned long lo, unsigned long hi) {(void)lo;(void)hi;}
static inline bool mutex_trylock(struct mutex*m){(void)m;return true;}
static void mutex_unlock(struct mutex*m){(void)m;}
#define mutex_destroy(m) ((void)(m))
static u64 mock_now_ns;
static inline u64 ktime_get_ns(void){return mock_now_ns;}
typedef struct { bool held; } raw_spinlock_t;
typedef raw_spinlock_t spinlock_t;
#define raw_spin_lock_init(lock) ((lock)->held = false)
#define spin_lock_init raw_spin_lock_init
#define raw_spin_lock_irqsave(lock, flags) do { \
    assert(!(lock)->held); (lock)->held = true; (flags) = 1; \
} while (0)
#define spin_lock_irqsave raw_spin_lock_irqsave
#define raw_spin_unlock_irqrestore(lock, flags) do { \
    assert((lock)->held && (flags) == 1); (lock)->held = false; \
} while (0)
#define spin_unlock_irqrestore raw_spin_unlock_irqrestore
struct kref {unsigned int count;};
static void kref_init(struct kref*k){k->count=1;}
static inline void kref_get(struct kref*k){assert(k->count);k->count++;}
struct nv_rs_pci;
static inline u32 nv_rs_pci_gpu_id(struct nv_rs_pci *p) { (void)p; return 0; }
static inline bool nv_rs_gpu_pm_retry_dma_leases(u32 gpu_id) { (void)gpu_id; return true; }
static bool kref_get_unless_zero(struct kref*k){if(!k->count)return false;k->count++;return true;}
static void kref_put(struct kref*k,void(*release)(struct kref*)){assert(k->count);if(!--k->count)release(k);}
struct device {u64 mask,stream;bool locked;const void *dma_ops,*dma_range_map;bool iommu;};
static inline const void *get_dma_ops(struct device *d) { return d->dma_ops; }
static inline bool device_iommu_mapped(struct device *d) { return d->iommu; }
static inline const void *iommu_get_domain_for_dev(struct device *d) { return d->iommu ? d : NULL; }
/* This PCI-only fixture does not create an hwmon device. */
static inline void nv_rs_hwmon_worker_stop(struct device *dev)
{ (void)dev; }
static inline void device_lock(struct device *d)
{ assert(!d->locked); d->locked = true; }
static inline bool device_trylock(struct device *d)
{ if (d->locked) return false; d->locked = true; return true; }
static inline void device_unlock(struct device *d)
{ assert(d->locked); d->locked = false; }
struct pci_driver {const char *name;};
#ifdef NV_RS_PCI_TEST_REBAR
struct resource {struct resource *child,*parent; resource_size_t start,end; unsigned long flags;};
static inline resource_size_t resource_size(const struct resource *r){return r->end-r->start+1;}
struct pci_host_bridge {bool preserve_config;};
#endif
#if defined(NV_RS_PCI_TEST_RELAXED_ORDERING) || defined(NV_RS_PCI_TEST_SRIOV)
struct pci_dev;
struct pci_bus {struct pci_dev *self;};
typedef struct pci_bus *mock_pci_bus_t;
#else
typedef unsigned int mock_pci_bus_t;
#endif
struct pci_dev {struct pci_driver *driver;unsigned int vendor,class,domain;
#ifdef NV_RS_PCI_TEST_RELAXED_ORDERING
struct pci_bus *bus;
unsigned int bus_nr;
u32 dev_flags;
u16 device_control;
int devctl_read_error, devctl_write_error;
unsigned int devctl_read_fail_at, devctl_reads;
bool devctl_ignore_set;
unsigned int devctl_sets, devctl_clears;
#elif defined(NV_RS_PCI_TEST_SRIOV)
struct pci_bus *bus;
unsigned int bus_nr;
bool is_physfn;
#else
unsigned int bus;
#endif
unsigned int slot,function;struct device dev;int references,enables,region,mappings;bool disconnected,master;resource_size_t start,length;unsigned long flags;
bool pcie, pending_timeout, state_saved, save_corrupts_command;
u32 saved_config_space[16];
unsigned int saves;
int command_read_error, device_status_read_error;
bool ignore_set_master;
unsigned int master_clears;
bool no_flr, d3, dead_after_reset;
unsigned char pm_cap;
u16 pmcsr;
/* What the GPU's registers hold once a reset has completed. */
u32 boot0_after_reset, gsp_after_reset[5], scratch30_after_reset, scratch30_at_reset;
bool scratch30_survives;
int power_error, reset_error;
unsigned int resets;
u16 device_status;
#ifdef NV_RS_PCI_TEST_REBAR
#ifdef NV_RS_PCI_TEST_SRIOV
struct resource resource[13]; /* 6 PF BARs, the ROM, 6 VF BARs */
#else
struct resource resource[6];
#endif
#endif
};
static int fail_at,allocations,warnings;
#ifdef NV_RS_PCI_TEST_RELAXED_ORDERING
static unsigned int kzalloc_calls,kzalloc_fail_at;
#endif
static struct pci_dev *current,*lookup_device;
static unsigned int lookup_calls,lookup_gets,lookup_puts,mmio_reads,mmio_writes;
#ifndef NV_RS_PCI_MOCK_MMIO_DWORDS
#define NV_RS_PCI_MOCK_MMIO_DWORDS 2048
#endif
static u32 mmio[NV_RS_PCI_MOCK_MMIO_DWORDS],config_space[1024];
static unsigned int config_reads;
static int config_read_error;
#define WARN_ON_ONCE(v) ((v)?(++warnings,true):false)
/* Kernel log lines: counted, not printed. */
static int dev_infos,dev_warns;
#define dev_info(d,...) ((void)(d),++dev_infos)
#define dev_warn(d,...) ((void)(d),++dev_warns)
#ifdef NV_RS_PCI_TEST_REBAR
/* Only the ReBAR paths log errors. */
static int dev_errs;
#define dev_err(d,...) ((void)(d),++dev_errs)
static int dev_debugs;
#define dev_dbg(d,...) ((void)(d),++dev_debugs)
#endif
static void *kzalloc(size_t n,int flags){(void)flags;if(fail_at==1)return NULL;
#ifdef NV_RS_PCI_TEST_RELAXED_ORDERING
kzalloc_calls++;if(kzalloc_fail_at&&kzalloc_calls==kzalloc_fail_at)return NULL;
#endif
void*p=calloc(1,n);if(p)allocations++;return p;}
static void kfree(void*p){if(p){allocations--;free(p);}}
typedef u64 dma_addr_t;
static unsigned int fixture_pci_claim_refs;
enum { BUS_NOTIFY_UNBOUND_DRIVER, BUS_NOTIFY_DEL_DEVICE };
static inline void dma_free_coherent(struct device *dev, size_t len, void *cpu, dma_addr_t address)
{ (void)dev; (void)len; (void)address; kfree(cpu); }
static struct pci_dev*pci_dev_get(struct pci_dev*p){p->references++;return p;}
static void pci_dev_put(struct pci_dev*p){assert(p->references>1);p->references--;if(p==lookup_device)lookup_puts++;}
static struct pci_dev*pci_get_domain_bus_and_slot(int domain,unsigned int bus,unsigned int devfn){
 assert(domain>=0&&bus<=255&&devfn<=255);lookup_calls++;
#if defined(NV_RS_PCI_TEST_RELAXED_ORDERING) || defined(NV_RS_PCI_TEST_SRIOV)
 if(!lookup_device || lookup_device->domain!=(unsigned int)domain || lookup_device->bus_nr!=bus || PCI_DEVFN(lookup_device->slot,lookup_device->function)!=devfn)return NULL;
#else
 if(!lookup_device || lookup_device->domain!=(unsigned int)domain || lookup_device->bus!=bus || PCI_DEVFN(lookup_device->slot,lookup_device->function)!=devfn)return NULL;
#endif
 lookup_gets++;return pci_dev_get(lookup_device);
}
static int pci_read_config_dword(struct pci_dev*p,unsigned int offset,u32*value){
 assert(p==lookup_device&&offset<=0xffc&&!(offset&3));config_reads++;
 *value=config_read_error?UINT32_MAX:config_space[offset/4];return config_read_error;
}
#ifdef NV_RS_PCI_TEST_REBAR
static unsigned long pci_resource_flags(struct pci_dev*p,int bar){return bar==0?p->flags:p->resource[bar].flags;}
static resource_size_t pci_resource_start(struct pci_dev*p,int bar){return bar==0?p->start:p->resource[bar].start;}
/* As in Linux: a resource whose end is 0 has no length. */
static resource_size_t pci_resource_len(struct pci_dev*p,int bar){return bar==0?p->length:(p->resource[bar].end?resource_size(&p->resource[bar]):0);}
static unsigned long rebar_possible_sizes;
static struct pci_host_bridge rebar_host_bridge;
static struct pci_dev *rebar_vga_default;
static bool rebar_video_primary;
static u16 rebar_pci_cmd;
static bool rebar_cmd_read_fail;
static unsigned int rebar_cmd_write_fail_at; /* 1-based PCI_COMMAND write that fails; 0 = none */
static unsigned int rebar_cmd_writes,rebar_releases,rebar_release_mask,rebar_resize_calls,rebar_assign_calls;
static int rebar_resize_history[8];
static int rebar_enospc_above_size;
static int rebar_resize_error_size;
static bool rebar_assign_leaves_bar1_unset;
static bool rebar_assign_leaves_bar3_unset;
static bool rebar_assign_fail_once;
static bool rebar_assign_zeroes_bar1_flags,rebar_assign_zeroes_bar3_flags;
static int pf_assign_count;
#ifdef NV_RS_PCI_TEST_SRIOV
#define CONFIG_PCI_IOV 1
#define PCI_IOV_RESOURCES 7
#define PCI_SRIOV_NUM_BARS 6
#define PCI_EXT_CAP_ID_SRIOV 0x10
#define IORESOURCE_PREFETCH 0x2000
#define BIT_ULL(n) (1ULL << (n))
#define pr_info(...) ((void)0)
#define pr_warn(...) ((void)0)
/* The PF branch has a local that only its log line reads, so this dev_warn takes its arguments. */
#undef dev_warn
#define dev_warn(d, ...) ((void)(d), mock_log(__VA_ARGS__), ++dev_warns)
static void mock_log(const char *format, ...) { (void)format; }
static const char *pci_name(const struct pci_dev *p) { (void)p; return "mock"; }
static struct resource mock_bridge_window;
static int mock_total_vfs, mock_num_vfs, mock_reveal_target;
static int pci_find_ext_capability(struct pci_dev *p, int cap)
{ return p->is_physfn && cap == PCI_EXT_CAP_ID_SRIOV ? 0xbcc : 0; }
static int pci_sriov_get_totalvfs(struct pci_dev *p) { (void)p; return mock_total_vfs; }
static int pci_num_vf(struct pci_dev *p) { (void)p; return mock_num_vfs; }
static int nv_rs_sriov_is_verified_reveal_target(const struct pci_dev *p)
{ (void)p; return mock_reveal_target; }
/* PF BARs always fit again; no VF BAR fits. */
static int pci_assign_resource(struct pci_dev *p, int bar)
{
    assert(p == current);
    pf_assign_count++;
    if (bar >= PCI_IOV_RESOURCES)
        return -ENOSPC;
    p->resource[bar].flags &= ~IORESOURCE_UNSET;
    p->resource[bar].parent = &mock_bridge_window;
    return 0;
}
#else
static int pf_assign_history[2], pf_fail_bar;
static int pci_assign_resource(struct pci_dev *p, int bar)
{
    assert(p == current && pf_assign_count < 2);
    pf_assign_history[pf_assign_count++] = bar;
    return bar == pf_fail_bar ? -ENOSPC : 0;
}
#endif
int nv_rs_pci_bar_index(struct pci_dev *pdev, unsigned int bar);
static int fls(unsigned long x){int r=0;while(x){x>>=1;r++;}return r;}
static void clear_bit(int nr,unsigned long *addr){*addr &= ~(1UL<<nr);}
static unsigned long pci_rebar_get_possible_sizes(struct pci_dev *p,int bar){(void)p;(void)bar;return rebar_possible_sizes;}
static int pci_rebar_bytes_to_size(u64 bytes)
{
    u64 remaining;
    int size = 0;

    if (!bytes)
        return -1;
    remaining = (bytes - 1) >> 20;
    while (remaining) {
        remaining >>= 1;
        size++;
    }
    return size;
}
static struct pci_host_bridge *pci_find_host_bridge(mock_pci_bus_t bus){(void)bus;return &rebar_host_bridge;}
static struct pci_dev *vga_default_device(void){return rebar_vga_default;}
#ifdef NV_RS_HAVE_VIDEO_IS_PRIMARY_DEVICE
static inline bool video_is_primary_device(struct device *dev){(void)dev;return rebar_video_primary;}
#endif
static int pci_read_config_word(struct pci_dev *p,int where,u16 *val){(void)p;assert(where==PCI_COMMAND);if(rebar_cmd_read_fail)return -EIO;*val=rebar_pci_cmd;return 0;}
static int pci_write_config_word(struct pci_dev *p,int where,u16 val){(void)p;assert(where==PCI_COMMAND);rebar_cmd_writes++;if(rebar_cmd_writes==rebar_cmd_write_fail_at)return -EIO;rebar_pci_cmd=val;return 0;}
static void pci_release_resource(struct pci_dev *p,int bar){rebar_releases++;rebar_release_mask|=(1u<<bar);p->resource[bar].flags|=IORESOURCE_UNSET;p->resource[bar].parent=NULL;}
static int pci_resize_resource(struct pci_dev *p,int bar,int size){
 if(rebar_resize_calls<8)rebar_resize_history[rebar_resize_calls]=size;
 rebar_resize_calls++;
 /* Linux requires memory decoding disabled and the BAR released for resize. */
 if(rebar_pci_cmd&PCI_COMMAND_MEMORY)return -EBUSY;
 if(!(p->resource[bar].flags&IORESOURCE_UNSET))return -EBUSY;
 if(size<0 || size >= (int)(sizeof(rebar_possible_sizes)*8) ||
    !(rebar_possible_sizes&(1UL<<size)))return -EINVAL;
 if(rebar_resize_error_size>=0&&size==rebar_resize_error_size)return -EIO;
 if(rebar_enospc_above_size>=0&&size>rebar_enospc_above_size)return -ENOSPC;
 p->resource[bar].end=p->resource[bar].start+((1ULL<<20)<<size)-1;
 return 0;
}
static void pci_assign_unassigned_bus_resources(mock_pci_bus_t bus){
 (void)bus;rebar_assign_calls++;
 bool fail_this = !rebar_assign_fail_once || rebar_assign_calls == 1;
 /* Index-aware, so the 64-bit BAR0 layout (BAR1 = resource 2, BAR3 = resource 4) is covered too. */
 int bar1=nv_rs_pci_bar_index(current,1),bar3=nv_rs_pci_bar_index(current,2);
 if(fail_this && rebar_assign_zeroes_bar1_flags){
  /* Linux 6.18+ resets a BAR it fails to assign: start, size and flags all become 0. */
  current->resource[bar1]=(struct resource){0};
  current->resource[bar3].flags &= ~IORESOURCE_UNSET;
  return;
 }
 if(fail_this && rebar_assign_zeroes_bar3_flags){
  current->resource[bar3]=(struct resource){0};
  current->resource[bar1].flags &= ~IORESOURCE_UNSET;
  return;
 }
 if(!(fail_this && rebar_assign_leaves_bar1_unset))
  current->resource[bar1].flags &= ~IORESOURCE_UNSET;
 if(!(fail_this && rebar_assign_leaves_bar3_unset))
  current->resource[bar3].flags &= ~IORESOURCE_UNSET;
}
#else
static unsigned long pci_resource_flags(struct pci_dev*p,int bar){(void)bar;return p->flags;}
static resource_size_t pci_resource_start(struct pci_dev*p,int bar){(void)bar;return p->start;}
static resource_size_t pci_resource_len(struct pci_dev*p,int bar){(void)bar;return p->length;}
#endif
static int pci_enable_device_mem(struct pci_dev*p){if(fail_at==2)return -EIO;p->enables++;return 0;}
static bool pci_is_enabled(struct pci_dev*p){return p->enables>0;}
static void pci_disable_device(struct pci_dev*p){assert(p->enables);p->enables--;}
static int pci_request_region(struct pci_dev*p,int bar,const char*name){(void)bar;(void)name;if(fail_at==3||p->region)return -EBUSY;p->region=1;return 0;}
static void pci_release_region(struct pci_dev*p,int bar){(void)bar;assert(p->region);p->region=0;}
static int last_iomap_bar=-1;
static void*pci_iomap(struct pci_dev*p,int bar,int length){(void)length;last_iomap_bar=bar;if(fail_at==4)return NULL;p->mappings++;return mmio;}
/* A partial mapping of one BAR; the mock has a single window. */
static void*pci_iomap_range(struct pci_dev*p,int bar,unsigned long offset,unsigned long length){(void)offset;return pci_iomap(p,bar,(int)length);}
static void pci_iounmap(struct pci_dev*p,void*mem){assert(mem==mmio&&p->mappings);p->mappings--;}
static int dma_set_mask_and_coherent(struct device*d,u64 mask){if(fail_at==5)return -EIO;d->mask=mask;d->stream=mask;return 0;}
/* `mask` is the coherent mask, `stream` the streaming one. */
static int dma_set_mask(struct device*d,u64 mask){if(fail_at==6)return -EIO;d->stream=mask;return 0;}
#define U32_MAX UINT32_MAX
/* The device's max DMA segment size (the mock maps no scatterlists). */
static void dma_set_max_seg_size(struct device*d,unsigned int size){(void)d;(void)size;}
static u64 dma_get_mask(struct device*d){return d->stream;}
static bool pci_dev_is_disconnected(struct pci_dev*p){return p->disconnected;}
static void pci_set_master(struct pci_dev*p){if(!p->ignore_set_master)p->master=true;}
static void pci_clear_master(struct pci_dev*p){p->master=false;p->master_clears++;}
static int pci_save_state(struct pci_dev *p)
{
    p->saved_config_space[PCI_COMMAND / 4] =
        p->save_corrupts_command ? UINT32_MAX : (p->master ? PCI_COMMAND_MASTER : 0);
    p->state_saved = true;
    p->saves++;
    return 0;
}
static bool pci_is_pcie(struct pci_dev *p)
{
    return p->pcie;
}
#ifndef NV_RS_PCI_TEST_REBAR
static int pci_read_config_word(struct pci_dev *p, int where, u16 *value)
{
    if (p->pm_cap && where == p->pm_cap + PCI_PM_CTRL) {
        *value = p->pmcsr;
        return 0;
    }
    assert(where == PCI_COMMAND);
    *value = p->master ? PCI_COMMAND_MASTER : 0;
    return p->command_read_error;
}
#endif
#define PCI_D0 0
#define SZ_2M 0x200000
static unsigned long slept_ms;
static inline void msleep(unsigned int ms) { slept_ms += ms; }
#ifndef NV_RS_PCI_TEST_EDU
/* Four small offsets stand in for the real registers. The rule itself is tested in Rust (gpu/ga10x_gsp.rs). */
#define NV_RS_MOCK_GSP_REG 0x20
bool nv_rs_gsp_after_reset_regs(u32 boot0, u32 boot42, u32 (*regs)[5])
{
    (void)boot42;
    for (u32 i = 0; i < 5; ++i) (*regs)[i] = NV_RS_MOCK_GSP_REG + 4 * i;
    return boot0 >> 24 == 0x16;
}
int nv_rs_gsp_after_reset(u32 boot0, u32 boot42, const u32 (*values)[5])
{
    (void)boot0; (void)boot42;
    return !(*values)[0] || !(*values)[1] ? -EAGAIN : (*values)[3] || (*values)[4] ? -EIO : 0;
}
#endif
static int pci_set_power_state(struct pci_dev *p, int state)
{
    assert(state == PCI_D0);
    if (p->power_error) return p->power_error;
    p->d3 = false;
    return 0;
}
/* A reset clears the function's registers; it needs a saved state to come back from. */
static int pcie_reset_flr(struct pci_dev *p, bool probe)
{
    if (p->no_flr) return -ENOTTY;
    if (probe) return 0;
    assert(!p->driver && !p->d3 && !p->master && p->state_saved);
    p->resets++;
    p->command_read_error = p->dead_after_reset ? -EIO : 0;
    mmio[0] = p->boot0_after_reset;
    memcpy(&mmio[NV_RS_MOCK_GSP_REG / 4], p->gsp_after_reset, sizeof p->gsp_after_reset);
    p->scratch30_at_reset = mmio[0x1478 / 4];
    if (!p->scratch30_survives)
        mmio[0x1478 / 4] = p->scratch30_after_reset;
    return p->reset_error;
}
static bool pci_device_is_present(struct pci_dev *p) { return !p->disconnected && !p->command_read_error; }
static void pci_restore_state(struct pci_dev *p)
{
    assert(p->state_saved);
    p->master = p->saved_config_space[PCI_COMMAND / 4] & PCI_COMMAND_MASTER;
    p->state_saved = false;
}
static int pci_wait_for_pending_transaction(struct pci_dev *p)
{
    return !p->pending_timeout;
}
static void udelay(unsigned long us) { (void)us; }
static int pcie_capability_read_word(struct pci_dev *p, int where, u16 *value)
{
#ifdef NV_RS_PCI_TEST_RELAXED_ORDERING
    if (where == PCI_EXP_DEVCTL) {
        p->devctl_reads++;
        *value = p->device_control;
        if (p->devctl_read_fail_at && p->devctl_reads == p->devctl_read_fail_at)
            return -EIO;
        return p->devctl_read_error;
    }
#endif
    assert(where == PCI_EXP_DEVSTA);
    *value = p->device_status;
    return p->device_status_read_error;
}
#ifdef NV_RS_PCI_TEST_RELAXED_ORDERING
static int pcie_capability_set_word(struct pci_dev *p, int where, u16 set)
{
    assert(where == PCI_EXP_DEVCTL);
    p->devctl_sets++;
    if (p->devctl_write_error)
        return p->devctl_write_error;
    if (!p->devctl_ignore_set)
        p->device_control |= set;
    return 0;
}
static int pcie_capability_clear_word(struct pci_dev *p, int where, u16 clear)
{
    assert(where == PCI_EXP_DEVCTL);
    p->devctl_clears++;
    if (p->devctl_write_error)
        return p->devctl_write_error;
    p->device_control &= (u16)~clear;
    return 0;
}
#endif
#ifdef NV_RS_PCI_MOCK_FALCON
static u32 nv_rs_fixture_mmio_read(const u32 *address);
#endif
static u32 readl(const void *address)
{
    mmio_reads++;
    assert(address >= (void *)mmio && (const char *)address < (const char *)mmio + sizeof mmio);
#ifdef NV_RS_PCI_MOCK_FALCON
    return nv_rs_fixture_mmio_read(address);
#else
    return *(const u32 *)address;
#endif
}
static u8 readb(const void *address)
{
    mmio_reads++;
    assert(address >= (void *)mmio && (const char *)address < (const char *)mmio + sizeof mmio);
    return *(const u8 *)address;
}
static void writeb(u8 value, void *address)
{
    mmio_writes++;
    assert(address >= (void *)mmio && (char *)address < (char *)mmio + sizeof mmio);
    *(u8 *)address = value;
}
static inline void memcpy_toio(void *dst, const void *src, size_t len) { memcpy(dst, src, len); }
static void writel(u32 value,void*address){mmio_writes++;assert(address>=(void*)mmio&&(char*)address<(char*)mmio+sizeof mmio);*(u32*)address=value;}
static inline void writel_relaxed(u32 value, void *address) { writel(value, address); }
static inline void iounmap(void *addr) { (void)addr; }
static inline void wmb(void) {}
