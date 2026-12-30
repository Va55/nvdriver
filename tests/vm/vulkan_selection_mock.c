/* Host fixture for test_vulkan_selection.py. Stop at vkCreateDevice and
 * report the physical handle the real smoke program passed to it. */
#include <stdarg.h>
#define main smoke_main
#include "../../tools/vm/vulkan_smoke.c"
#undef main

struct VkPhysicalDevice_T {
    const char *name;
    uint32_t vendor, api_version;
    bool drm_extension;
    int primary_minor, render_minor, pci_bus;
};

static const struct VkPhysicalDevice_T fixtures[] = {
    /* A negative minor or bus number means that identifier is unavailable. */
    {"unknown",      0x10de, VK_API_VERSION_1_4, false, -1,  -1,   -1},
    {"no-nodes",     0x10de, VK_API_VERSION_1_4, true,  -1,  -1,   -1},
    {"other-render", 0x10de, VK_API_VERSION_1_4, true,  -1,  129,  -1},
    {"render",       0x10de, VK_API_VERSION_1_4, true,  -1,  128,  -1},
    {"render-1.0",   0x10de, 1u << 22,           true,  -1,  128,  -1},
    {"render-1.3",   0x10de, VK_API_VERSION_1_3, true,  -1,  128,  -1},
    {"primary",      0x10de, VK_API_VERSION_1_4, true,   0,  -1,   -1},
    {"pci",          0x10de, VK_API_VERSION_1_4, false, -1,  -1, 0x5a},
    {"pci-no-nodes", 0x10de, VK_API_VERSION_1_4, true,  -1,  -1, 0x5a},
    {"other-pci",    0x10de, VK_API_VERSION_1_4, false, -1,  -1, 0x5b},
    {"conflict",     0x10de, VK_API_VERSION_1_4, true,  -1,  129, 0x5a},
    {"non-nvidia",   0x1002, VK_API_VERSION_1_4, true,  -1,  128,  -1},
};
static struct VkPhysicalDevice_T *devices;
static uint32_t device_count;
static int target_minor;

int __wrap_open(const char *path, int flags, ...) {
    (void)flags;
    return strcmp(path, "/fixture/drm") == 0 ? 42 : -1;
}

int __wrap_fstat(int fd, struct stat *st) {
    if (fd != 42) abort();
    *st = (struct stat){.st_rdev = makedev(226, target_minor)};
    return 0;
}

int __real_stat(const char *, struct stat *);
int __wrap_stat(const char *path, struct stat *st) {
    if (strncmp(path, "/sys/", 5)) abort();
    return __real_stat(path + 1, st); /* Relative to the Python fixture directory. */
}

int __wrap_ioctl(int fd, unsigned long request, ...) {
    if (fd != 42) abort();
    va_list ap;
    va_start(ap, request);
    if (request == DRM_IOCTL_VERSION_UAPI)
        strcpy(va_arg(ap, struct drm_version_uapi *)->name, "nvidia-drm");
    if (request == DRM_IOCTL_NVIDIA_GET_DEV_INFO)
        va_arg(ap, struct drm_nvidia_get_dev_info_params *)->gpu_id = 1;
    va_end(ap);
    return 0;
}

int __wrap_close(int fd) {
    if (fd != 42) abort();
    return 0;
}

static VkResult version(uint32_t *out) {
    if (getenv("FAIL_VERSION")) return -1;
    *out = VK_API_VERSION_1_3;
    return VK_SUCCESS;
}

static int g_inst_creates = 0;
static int g_inst_destroys = 0;
static int g_dlopens = 0;
static int g_dlcloses = 0;

static VkResult create_instance(const VkInstanceCreateInfo *info, const void *alloc, VkInstance *inst) {
    (void)alloc;
    if (info->pApplicationInfo->apiVersion != VK_API_VERSION_1_3) abort();
    if (getenv("FAIL_CREATE_INSTANCE")) return -1;
    g_inst_creates++;
    *inst = (VkInstance)1;
    return VK_SUCCESS;
}

static VkResult list_size(uint32_t total, uint32_t *count, void *out, const char *grow, const char *unstable) {
    if (!out) {
        *count = total;
        if (total && getenv(grow)) {
            (*count)--;
            unsetenv(grow);
        }
        return VK_SUCCESS;
    }
    if (*count < total) return VK_INCOMPLETE;
    *count = total;
    return getenv(unstable) ? VK_INCOMPLETE : VK_SUCCESS;
}

static VkResult mock_devices(VkInstance inst, uint32_t *count, VkPhysicalDevice *out) {
    (void)inst;
    VkResult r = list_size(device_count, count, out, "GROW_DEVICES", "UNSTABLE_DEVICES");
    if (out) for (uint32_t i = 0; i < *count; i++) out[i] = &devices[i];
    return r;
}

struct VkExtensionProperties;
struct mock_extension { char name[256]; uint32_t version; };
struct mock_pci { uint32_t type; void *next; uint32_t domain, bus, device, function; };

static VkResult enumerate_extensions(VkPhysicalDevice pd, const char *layer, uint32_t *count,
                                     struct VkExtensionProperties *out) {
    if (layer) abort();
    if (pd->api_version < VK_API_VERSION_1_4) puts("INELIGIBLE_IDENTITY_QUERY");
    const char *names[3] = {"VK_KHR_swapchain"};
    uint32_t total = 1;
    if (pd->drm_extension) names[total++] = "VK_EXT_physical_device_drm";
    if (pd->pci_bus >= 0) names[total++] = "VK_EXT_pci_bus_info";
    VkResult r = list_size(total, count, out, "GROW_EXTENSIONS", "UNSTABLE_EXTENSIONS");
    for (uint32_t i = 0; out && i < *count; i++) {
        struct mock_extension ext = {.version = 2};
        strcpy(ext.name, names[i]);
        memcpy((char *)out + i * sizeof(ext), &ext, sizeof(ext));
    }
    return r;
}

static void properties(VkPhysicalDevice pd, VkPhysicalDeviceProperties *out) {
    *out = (VkPhysicalDeviceProperties){.apiVersion = pd->api_version, .vendorID = pd->vendor};
    strcpy(out->deviceName, pd->name);
}

static void properties2(VkPhysicalDevice pd, VkPhysicalDeviceProperties2 *out) {
    if (pd->api_version < VK_API_VERSION_1_4) puts("INELIGIBLE_IDENTITY_QUERY");
    properties(pd, &out->properties);
    struct chain { uint32_t type; void *next; };
    for (struct chain *p = out->pNext; p; p = p->next) {
        if (p->type == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT) {
            VkPhysicalDeviceDrmPropertiesEXT *drm = (void *)p;
            if (!pd->drm_extension) puts("UNSUPPORTED_QUERY");
            drm->hasPrimary = pd->primary_minor >= 0;
            drm->hasRender = pd->render_minor >= 0;
            drm->primaryMajor = drm->renderMajor = 226;
            drm->primaryMinor = pd->primary_minor;
            drm->renderMinor = pd->render_minor;
        } else if (p->type == 1000212000) {
            struct mock_pci *pci = (void *)p;
            if (pd->pci_bus < 0) puts("UNSUPPORTED_QUERY");
            pci->domain = 0x123;
            pci->bus = pd->pci_bus;
            pci->device = 0x1b;
            pci->function = 3;
        } else {
            abort();
        }
    }
}

static void queue_families(VkPhysicalDevice pd, uint32_t *count, VkQueueFamilyProperties *out) {
    (void)pd;
    const char *layout = getenv("QUEUE_FAMILIES");
    if (!layout) layout = "C";
    uint32_t total = strlen(layout);
    if (!out || *count > total) *count = total;
    for (uint32_t i = 0; out && i < *count; i++) {
        VkQueueFamilyProperties family = {.queueCount = 1};
        switch (layout[i]) {
        case 'T': family.queueFlags = VK_QUEUE_TRANSFER_BIT; break;
        case 'G': family.queueFlags = VK_QUEUE_GRAPHICS_BIT; break;
        case 'C': family.queueFlags = VK_QUEUE_COMPUTE_BIT; break;
        case 'B':
        case '0':
            family.queueFlags = VK_QUEUE_COMPUTE_BIT | VK_QUEUE_GRAPHICS_BIT;
            if (layout[i] == '0') family.queueCount = 0;
            break;
        default: abort();
        }
        out[i] = family;
    }
}

static void destroy_instance(VkInstance inst, const void *alloc) {
    (void)alloc;
    if (inst != (VkInstance)1) abort();
    g_inst_destroys++;
}

static VkResult create_device(VkPhysicalDevice pd, const VkDeviceCreateInfo *info, const void *alloc, VkDevice *out) {
    if (info->queueCreateInfoCount != 1 || info->pQueueCreateInfos->queueCount != 1) abort();
    printf("QUEUE_FAMILY %u\n", info->pQueueCreateInfos->queueFamilyIndex);
    (void)alloc;
    (void)out;
    printf("CREATE_DEVICE %s\n", pd->name);
    exit(0);
}

void *__wrap_dlopen(const char *name, int flags) {
    (void)flags;
    if (strcmp(name, "libvulkan.so.1")) abort();
    g_dlopens++;
    return (void *)1;
}

int __wrap_dlclose(void *handle) {
    if (handle != (void *)1) abort();
    if (g_inst_destroys != g_inst_creates) abort();
    g_dlcloses++;
    return 0;
}

void *__wrap_dlsym(void *handle, const char *name) {
    (void)handle;
    if (!strcmp(name, "vkEnumerateInstanceVersion")) return version;
    if (!strcmp(name, "vkCreateInstance")) return create_instance;
    if (!strcmp(name, "vkDestroyInstance")) return destroy_instance;
    if (!strcmp(name, "vkEnumeratePhysicalDevices")) return mock_devices;
    if (!strcmp(name, "vkEnumerateDeviceExtensionProperties")) return enumerate_extensions;
    if (!strcmp(name, "vkGetPhysicalDeviceProperties")) return properties;
    if (!strcmp(name, "vkGetPhysicalDeviceProperties2")) return getenv("NO_PROPERTIES2") ? NULL : properties2;
    if (!strcmp(name, "vkGetPhysicalDeviceQueueFamilyProperties")) return queue_families;
    if (!strcmp(name, "vkCreateDevice")) return create_device;
    return abort; /* No other Vulkan entry point should run before device creation. */
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--check-find-mem-type") == 0) {
        VkPhysicalDeviceMemoryProperties mp;
        memset(&mp, 0, sizeof(mp));
        mp.memoryTypeCount = 64u;
        /* memoryHeapCount sits immediately after memoryTypes[31]; without the 32-entry
         * cap, memoryTypes[32].propertyFlags reads memoryHeapCount and spuriously matches. */
        mp.memoryHeapCount = 0xFFFFFFFFu;
        if (find_mem_type(&mp, 0xFFFFFFFFu, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) != UINT32_MAX) {
            fprintf(stderr, "find_mem_type read past 32 entries\n");
            return 1;
        }
        mp.memoryTypes[31].propertyFlags = VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT;
        if (find_mem_type(&mp, 1u << 31, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) != 31u) {
            fprintf(stderr, "find_mem_type failed on valid index 31\n");
            return 1;
        }
        return 0;
    }
    if (argc < 2) abort();
    target_minor = atoi(argv[1]);
    device_count = argc - 2;
    struct VkPhysicalDevice_T storage[argc];
    devices = storage;
    for (int i = 2; i < argc; i++) {
        size_t j = 0;
        while (j < sizeof(fixtures) / sizeof(*fixtures) && strcmp(argv[i], fixtures[j].name)) j++;
        if (j == sizeof(fixtures) / sizeof(*fixtures)) abort();
        devices[i - 2] = fixtures[j];
    }
    char *args[] = {argv[0], "/fixture/drm", NULL};
    int rc = smoke_main(2, args);
    fprintf(stderr, "MOCK_CLEANUP inst=%d/%d dl=%d/%d\n",
            g_inst_creates, g_inst_destroys, g_dlopens, g_dlcloses);
    return rc;
}
