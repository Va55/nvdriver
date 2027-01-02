// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* Selected Linux registry base ownership. Behavioral reference: exact580
 * unix/src/registry.c RmReadRegistryDword/regFindRegistryEntry and osapi.c
 * rm_parse_option_string. This does not implement the required NBSI fallback. */
#include "registry_adapter.h"
#ifdef NV_RS_REGISTRY_FIXTURE
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <ctype.h>
#include <errno.h>
#define NV_ALLOC(n) calloc(1,(n))
#define NV_FREE(p) free(p)
#define NV_STRDUP(s) strdup(s)
static const char *registry_dwords;
#else
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/ctype.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/kernel.h>
#define NV_ALLOC(n) kzalloc((n),GFP_KERNEL)
#define NV_FREE(p) kfree(p)
#define NV_STRDUP(s) kstrdup((s),GFP_KERNEL)
static char *registry_dwords;
static char *registry_dwords_per_device;
static unsigned int enable_msi = 1;
module_param_named(registry_dwords,registry_dwords,charp,0400);
MODULE_PARM_DESC(registry_dwords,"Global registry DWORD configuration key=value;key=value");
module_param_named(NVreg_RegistryDwords,registry_dwords,charp,0400);
module_param_named(NVreg_RegistryDwordsPerDevice,registry_dwords_per_device,charp,0400);
MODULE_PARM_DESC(NVreg_RegistryDwordsPerDevice,
                 "Per-PCI-function registry DWORD configuration (pci=DDDD:BB:DD.F;key=value;...) for cold interrupt selection and GSP-RM");
module_param_named(NVreg_EnableMSI,enable_msi,uint,0400);
MODULE_PARM_DESC(NVreg_EnableMSI,"Default cold interrupt policy (1 enables MSI/MSI-X selection)");

u32 nv_rs_registry_msi_options(const char **global, const char **per_device)
{
    if (global) *global = registry_dwords;
    if (per_device) *per_device = registry_dwords_per_device;
    return enable_msi;
}
#endif
extern bool nv_rs_clock_store_process_context(void);
struct nv_rs_registry_entry {
    struct nv_rs_registry_entry *next;
    char *key;
    u32 type;
    size_t bytes;
    unsigned char *data;
};
struct nv_rs_registry {
    struct nv_rs_registry_entry *global;
    struct nv_rs_registry_entry *local;
};
static struct nv_rs_registry_entry *find(struct nv_rs_registry_entry *head,
                                        const char *key,u32 type)
{
    for (;head;head=head->next)
        if (head->type==type && strcasecmp(head->key,key)==0) return head;
    return NULL;
}
int nv_rs_registry_write(struct nv_rs_registry *context,bool local,
                         const char *key,u32 type,const void *data,size_t bytes)
{
    struct nv_rs_registry_entry **head,*entry;
    unsigned char *copy=NULL;
    if (!context || !key || (bytes&&!data) || (type!=1&&type!=2&&type!=3) ||
        (type==1&&bytes!=4) || (type==3&&bytes>0xffffffffULL)) return -EINVAL;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    if (bytes) {
        copy=NV_ALLOC(bytes);
        if (!copy) return -ENOMEM;
        memcpy(copy,data,bytes);
    }
    head=local?&context->local:&context->global;
    entry=find(*head,key,type);
    if (entry) {
        NV_FREE(entry->data);
        entry->data=copy;entry->bytes=bytes;
        return 0;
    }
    entry=NV_ALLOC(sizeof(*entry));
    if (!entry) {NV_FREE(copy);return -ENOMEM;}
    entry->key=NV_STRDUP(key);
    if (!entry->key) {NV_FREE(copy);NV_FREE(entry);return -ENOMEM;}
    entry->type=type;entry->bytes=bytes;entry->data=copy;
    entry->next=*head;*head=entry;
    return 0;
}
int nv_rs_registry_read(struct nv_rs_registry *context,const char *key,
                        u32 *nv_status,u32 *value)
{
    struct nv_rs_registry_entry *entry;
    if (!context || !nv_status) return -EINVAL;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    if (!key || !value) {*nv_status=0x1f;return 0;}
    entry=find(context->local,key,1);
    if (!entry) entry=find(context->global,key,1);
    if (!entry) {
        entry=find(context->local,key,2);
        if (!entry) entry=find(context->global,key,2);
        if (!entry || entry->bytes<4) {*nv_status=0xffff;return 0;}
    }
    memcpy(value,entry->data,4);*nv_status=0;
    return 0;
}
/* Matching580 RmReadRegistryString: clearing output/length is observable even
 * for missing/short values. Type3 is STRING, with local before global lookup. */
int nv_rs_registry_read_string(struct nv_rs_registry *context,const char *key,
                               u32 *nv_status,void *buffer,u32 *bytes)
{
    struct nv_rs_registry_entry *entry;u32 available;
    if(!context||!nv_status)return -EINVAL;
    if(!nv_rs_clock_store_process_context())return -EWOULDBLOCK;
    if(!key||!buffer||!bytes){*nv_status=0x1f;return 0;}
    available=*bytes;*bytes=0;
    if(available)*(unsigned char*)buffer=0;
    entry=find(context->local,key,3);if(!entry)entry=find(context->global,key,3);
    if(!entry){*nv_status=0xffff;return 0;}
    if(available<entry->bytes){*nv_status=0x3a;return 0;}
    if(entry->bytes)memcpy(buffer,entry->data,entry->bytes);
    *bytes=(u32)entry->bytes;*nv_status=0;return 0;
}
int nv_rs_registry_close(struct nv_rs_registry *context)
{
    struct nv_rs_registry_entry *entry,*next;
    unsigned list;
    if (!context) return 0;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    for (list=0;list<2;list++) {
        entry=list?context->local:context->global;
        while (entry) {next=entry->next;NV_FREE(entry->data);NV_FREE(entry->key);NV_FREE(entry);entry=next;}
    }
    NV_FREE(context);return 0;
}
/* Linux simple_strtoul base0 with the final NvU32 truncation. Keeping the
 * low32 bits at each step is equivalent even when unsigned-long arithmetic
 * wraps, and avoids substituting libc saturation or signed parsing in tests. */
static u32 parse_option_number(const char *text)
{
    unsigned base=10,digit;
    u32 value=0;
    if (text[0]=='0') {
        base=8;
        if ((text[1]=='x'||text[1]=='X') && isxdigit((unsigned char)text[2])) {
            base=16;text+=2;
        }
    }
    for (;*text;text++) {
        if (*text>='0'&&*text<='9') digit=(unsigned)(*text-'0');
        else if (*text>='a'&&*text<='f') digit=(unsigned)(*text-'a'+10);
        else if (*text>='A'&&*text<='F') digit=(unsigned)(*text-'A'+10);
        else break;
        if (digit>=base) break;
        value=value*base+digit;
    }
    return value;
}
static int load_options(struct nv_rs_registry *context,const char *options)
{
    char *copy,*p,*q,*token,*equal,*value;
    u32 number;
    int error=0;
    if (!options) return 0;
    copy=NV_STRDUP(options);
    if (!copy) return -ENOMEM;
    for (p=copy,q=copy;*p;p++) if (!isspace((unsigned char)*p)) *q++=*p;
    *q=0;p=copy;
    while (p) {
        token=p;q=strchr(p,';');if (q) {*q=0;p=q+1;} else p=NULL;
        equal=strchr(token,'=');if (!equal) continue;
        *equal=0;value=equal+1;
        if (!*token || !*value || strchr(value,'=')) continue;
        /* Original os_strtoul(...,NULL,0) accepts numeric prefixes and truncates
         * to NvU32; do not silently substitute strict kstrtou32 semantics. */
        number=parse_option_number(value);
        error=nv_rs_registry_write(context,false,token,1,&number,4);
        if (error) break;
    }
    NV_FREE(copy);return error;
}
int nv_rs_registry_open(struct nv_rs_registry **out)
{
    struct nv_rs_registry *context;
    int error;
    if (!out) return -EINVAL;
    *out=NULL;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    context=NV_ALLOC(sizeof(*context));if (!context) return -ENOMEM;
    error=load_options(context,registry_dwords);
    if (error) {nv_rs_registry_close(context);return error;}
    *out=context;return 0;
}
