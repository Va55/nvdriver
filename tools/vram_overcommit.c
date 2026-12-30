/*
 * Fills video memory in chunks until the driver refuses or a limit is reached, and checks the contents afterwards.
 * tools/vram_overcommit.py runs it in the scenarios that matter for eviction.
 *
 *   cc -O2 -Wall -Wextra tools/vram_overcommit.c -o vram_overcommit -lcuda -lvulkan -lEGL -lOpenGL
 *   vram_overcommit cuda|vk|gl [-c CHUNK_MIB] [-l LIMIT_MIB] [-s SEED] [-u UUID_HEX] [-w]
 *
 * -l: test data in MiB (at least 2), excluding one extra scratch chunk. Defaults to 1.5 times the
 *     card's memory. This does not account for available system RAM: spilling can exhaust it.
 * -u: require this device UUID (32 lowercase hex digits) before allocating buffers. Otherwise the
 *     backend chooses its default NVIDIA GPU. The filled event reports the selected UUID.
 * -w: wait for a line on stdin after the fill, and for another one after the check, before the memory goes.
 * Prints one JSON line after the fill and one after the check.
 * Exit status: 0 good (being refused memory is a result, not an error), 1 wrong contents, 2 any other failure.
 */
#define EGL_EGLEXT_PROTOTYPES
#define GL_GLEXT_PROTOTYPES
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GL/gl.h>
#include <GL/glext.h>
#include <cuda.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <vulkan/vulkan.h>

#define MIB (1024ull * 1024)
#define MAX_CHUNKS 4000 /* below NVIDIA's maxMemoryAllocationCount of 4096 */
#define MIN_CHUNK (2 * MIB)
/* Chunk i holds the random reference from byte SHIFT * i on. SHIFT is odd and MAX_CHUNKS below 4096, so no two 4 KiB
 * pages of any chunks are equal. */
#define SHIFT 17ull
/* A local copy slower than this many times the best upload goes over PCIe: the chunk is not in video memory. */
#define SLOW_FACTOR 2

#define DIE(...) do { fprintf(stderr, __VA_ARGS__); fputc('\n', stderr); exit(2); } while (0)
#define CU(call) do { CUresult r_ = (call); if (r_) DIE("%s: CUDA %d", #call, r_); } while (0)
#define VK(call) do { VkResult r_ = (call); if (r_) DIE("%s: VkResult %d", #call, r_); } while (0)

struct chunk { uint64_t bytes; CUdeviceptr ptr; VkBuffer buf; VkDeviceMemory mem; GLuint gl; };
enum dir { UPLOAD, DOWNLOAD, LOCAL };

static struct chunk chunks[MAX_CHUNKS], scratch;
static uint8_t *staging; /* pinned, one chunk */
static const char *target_uuid;
static char gpu_uuid[33];

static void check_uuid(const unsigned char *uuid)
{
    for (int i = 0; i < 16; ++i)
        snprintf(gpu_uuid + 2 * i, 3, "%02x", uuid[i]);
    if (!strcmp(gpu_uuid, "00000000000000000000000000000000"))
        DIE("GPU UUID unavailable");
    if (target_uuid && strcmp(gpu_uuid, target_uuid))
        DIE("GPU mismatch: expected %s, got %s", target_uuid, gpu_uuid);
}

struct backend {
    uint64_t (*init)(uint64_t chunk);           /* returns the size of video memory as the API reports it */
    int (*alloc)(struct chunk *c);              /* 0, or the API's "out of memory" */
    void (*copy)(struct chunk *c, enum dir d);  /* staging -> c, c -> staging, c -> scratch; returns when done */
};

static uint64_t cu_init(uint64_t chunk)
{
    CUcontext ctx;
    CUdevice dev;
    size_t total;
    CU(cuInit(0));
    CU(cuDeviceGet(&dev, 0));
    CUuuid uuid;
    CU(cuDeviceGetUuid(&uuid, dev));
    check_uuid((const unsigned char *)uuid.bytes);
    CU(cuDeviceTotalMem(&total, dev));
#if CUDA_VERSION >= 13000
    CU(cuCtxCreate(&ctx, NULL, CU_CTX_SCHED_BLOCKING_SYNC, dev));
#else
    CU(cuCtxCreate(&ctx, CU_CTX_SCHED_BLOCKING_SYNC, dev));
#endif
    CU(cuMemAllocHost((void **)&staging, chunk));
    return total;
}

static int cu_alloc(struct chunk *c)
{
    CUresult r = cuMemAlloc(&c->ptr, c->bytes);
    if (r && r != CUDA_ERROR_OUT_OF_MEMORY)
        DIE("cuMemAlloc: CUDA %d", r);
    return r;
}

static void cu_copy(struct chunk *c, enum dir d)
{
    if (d == UPLOAD)
        CU(cuMemcpyHtoD(c->ptr, staging, c->bytes));
    else if (d == DOWNLOAD)
        CU(cuMemcpyDtoH(staging, c->ptr, c->bytes));
    else
        CU(cuMemcpyDtoD(scratch.ptr, c->ptr, c->bytes));
    CU(cuCtxSynchronize());
}

static VkDevice vk;
static VkQueue queue;
static VkCommandBuffer cmd;
static VkFence fence;
static VkBuffer staging_buf;
static VkPhysicalDeviceMemoryProperties mem_props;

static uint32_t vk_type(uint32_t allowed, VkMemoryPropertyFlags want, VkMemoryPropertyFlags avoid)
{
    uint32_t count = mem_props.memoryTypeCount < 32 ? mem_props.memoryTypeCount : 32;
    for (uint32_t i = 0; i < count; i++) {
        VkMemoryPropertyFlags f = mem_props.memoryTypes[i].propertyFlags;
        if ((allowed >> i & 1) && (f & want) == want && !(f & avoid))
            return i;
    }
    DIE("no Vulkan memory type with flags %#x", want);
}

/* r if it means "out of memory", 0 for success; ends the program for any other error. */
static int vk_refused(VkResult r, const char *what)
{
    if (r && r != VK_ERROR_OUT_OF_DEVICE_MEMORY && r != VK_ERROR_OUT_OF_HOST_MEMORY)
        DIE("%s: VkResult %d", what, r);
    return r;
}

static int vk_buffer(uint64_t bytes, VkMemoryPropertyFlags want, VkMemoryPropertyFlags avoid, VkBuffer *buf,
                     VkDeviceMemory *mem)
{
    VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = bytes,
                             .usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT};
    VkMemoryRequirements req;
    int r = vk_refused(vkCreateBuffer(vk, &bi, NULL, buf), "vkCreateBuffer");
    if (r)
        return r;
    vkGetBufferMemoryRequirements(vk, *buf, &req);
    VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = req.size,
                               .memoryTypeIndex = vk_type(req.memoryTypeBits, want, avoid)};
    r = vk_refused(vkAllocateMemory(vk, &ai, NULL, mem), "vkAllocateMemory");
    if (!r) {
        r = vk_refused(vkBindBufferMemory(vk, *buf, *mem, 0), "vkBindBufferMemory");
        if (r)
            vkFreeMemory(vk, *mem, NULL);
    }
    if (r)
        vkDestroyBuffer(vk, *buf, NULL);
    return r;
}

static uint64_t vk_init(uint64_t chunk)
{
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_1};
    VkInstanceCreateInfo ii = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
    VkInstance inst;
    VkPhysicalDevice all[16], phys = NULL;
    uint32_t n = 16;
    VK(vkCreateInstance(&ii, NULL, &inst));
    VkResult r = vkEnumeratePhysicalDevices(inst, &n, all);
    if (r && r != VK_INCOMPLETE)
        DIE("vkEnumeratePhysicalDevices: VkResult %d", r);
    for (uint32_t i = 0; i < n && !phys; i++) {
        VkPhysicalDeviceProperties p;
        vkGetPhysicalDeviceProperties(all[i], &p);
        if (p.vendorID == 0x10de)
            phys = all[i];
    }
    if (!phys)
        DIE("no NVIDIA Vulkan device");
    VkPhysicalDeviceIDProperties id = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES};
    VkPhysicalDeviceProperties2 props = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &id};
    vkGetPhysicalDeviceProperties2(phys, &props);
    check_uuid(id.deviceUUID);
    vkGetPhysicalDeviceMemoryProperties(phys, &mem_props);

    /* queue family 0 of the NVIDIA driver does graphics, compute and transfer */
    float prio = 1;
    VkDeviceQueueCreateInfo qi = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueCount = 1,
                                  .pQueuePriorities = &prio};
    VkDeviceCreateInfo di = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1,
                             .pQueueCreateInfos = &qi};
    VK(vkCreateDevice(phys, &di, NULL, &vk));
    vkGetDeviceQueue(vk, 0, 0, &queue);
    VkCommandPoolCreateInfo pi = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                                  .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT};
    VkCommandPool pool;
    VK(vkCreateCommandPool(vk, &pi, NULL, &pool));
    VkCommandBufferAllocateInfo ci = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = pool,
                                      .commandBufferCount = 1};
    VK(vkAllocateCommandBuffers(vk, &ci, &cmd));
    VkFenceCreateInfo fi = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VK(vkCreateFence(vk, &fi, NULL, &fence));

    VkDeviceMemory mem;
    int full = vk_buffer(chunk, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT |
                                    VK_MEMORY_PROPERTY_HOST_CACHED_BIT, 0, &staging_buf, &mem);
    if (full)
        DIE("no host memory for the staging buffer: VkResult %d", full);
    VK(vkMapMemory(vk, mem, 0, VK_WHOLE_SIZE, 0, (void **)&staging));

    uint32_t t = vk_type(~0u, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT);
    return mem_props.memoryHeaps[mem_props.memoryTypes[t].heapIndex].size;
}

static int vk_alloc(struct chunk *c)
{
    return vk_buffer(c->bytes, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT, &c->buf,
                     &c->mem);
}

static void vk_copy(struct chunk *c, enum dir d)
{
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    VkBufferCopy region = {.size = c->bytes};
    VkMemoryBarrier host = {.sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER, .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
                            .dstAccessMask = VK_ACCESS_HOST_READ_BIT | VK_ACCESS_TRANSFER_READ_BIT |
                                             VK_ACCESS_TRANSFER_WRITE_BIT};
    VK(vkBeginCommandBuffer(cmd, &bi));
    vkCmdCopyBuffer(cmd, d == UPLOAD ? staging_buf : c->buf,
                    d == UPLOAD ? c->buf : d == DOWNLOAD ? staging_buf : scratch.buf, 1, &region);
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &host, 0, NULL, 0, NULL);
    VK(vkEndCommandBuffer(cmd));
    VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cmd};
    VK(vkQueueSubmit(queue, 1, &si, fence));
    VK(vkWaitForFences(vk, 1, &fence, VK_TRUE, UINT64_MAX));
    VK(vkResetFences(vk, 1, &fence));
}

static GLuint staging_gl;

static void gl_check(const char *what)
{
    GLenum e = glGetError();
    if (e)
        DIE("%s: OpenGL error %#x", what, e);
}

/* GL_NVX_gpu_memory_info, sizes in KiB */
static GLint gl_info(GLenum what)
{
    GLint v = 0;
    glGetIntegerv(what, &v);
    gl_check("GL_NVX_gpu_memory_info");
    return v;
}

static uint64_t gl_init(uint64_t chunk)
{
    EGLDeviceEXT devs[16];
    EGLDisplay dpy = EGL_NO_DISPLAY;
    EGLint n = 0;
    PFNEGLQUERYDEVICESEXTPROC query = (PFNEGLQUERYDEVICESEXTPROC)eglGetProcAddress("eglQueryDevicesEXT");
    PFNEGLQUERYDEVICESTRINGEXTPROC string =
        (PFNEGLQUERYDEVICESTRINGEXTPROC)eglGetProcAddress("eglQueryDeviceStringEXT");
    if (!query || !string || !query(16, devs, &n))
        DIE("EGL cannot list devices");
    for (EGLint i = 0; i < n && dpy == EGL_NO_DISPLAY; i++) {
        const char *ext = string(devs[i], EGL_EXTENSIONS);
        if (ext && strstr(ext, "EGL_NV_device_cuda")) /* only NVIDIA's EGL has it */
            dpy = eglGetPlatformDisplay(EGL_PLATFORM_DEVICE_EXT, devs[i], NULL);
    }
    if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, NULL, NULL) || !eglBindAPI(EGL_OPENGL_API))
        DIE("no NVIDIA EGL device: %#x", eglGetError());
    static const EGLint attrs[] = {EGL_CONTEXT_MAJOR_VERSION, 4, EGL_CONTEXT_MINOR_VERSION, 5, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, EGL_NO_CONFIG_KHR, EGL_NO_CONTEXT, attrs);
    if (ctx == EGL_NO_CONTEXT || !eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx))
        DIE("no OpenGL 4.5 context: %#x", eglGetError());
    PFNGLGETUNSIGNEDBYTEI_VEXTPROC get_uuid =
        (PFNGLGETUNSIGNEDBYTEI_VEXTPROC)eglGetProcAddress("glGetUnsignedBytei_vEXT");
    GLint count = 0;
    GLubyte uuid[16] = {0};
    glGetIntegerv(GL_NUM_DEVICE_UUIDS_EXT, &count);
    gl_check("GL_NUM_DEVICE_UUIDS_EXT");
    if (!get_uuid || count != 1)
        DIE("cannot identify a single OpenGL GPU");
    get_uuid(GL_DEVICE_UUID_EXT, 0, uuid);
    gl_check("GL_DEVICE_UUID_EXT");
    check_uuid(uuid);

    const GLbitfield map = GL_MAP_READ_BIT | GL_MAP_WRITE_BIT | GL_MAP_PERSISTENT_BIT | GL_MAP_COHERENT_BIT;
    glCreateBuffers(1, &staging_gl);
    glNamedBufferStorage(staging_gl, (GLsizeiptr)chunk, NULL, map | GL_CLIENT_STORAGE_BIT);
    staging = glMapNamedBufferRange(staging_gl, 0, (GLsizeiptr)chunk, map);
    gl_check("staging buffer");
    if (!staging)
        DIE("the staging buffer cannot be mapped");
    return (uint64_t)gl_info(GL_GPU_MEMORY_INFO_TOTAL_AVAILABLE_MEMORY_NVX) * 1024;
}

static int gl_alloc(struct chunk *c)
{
    glCreateBuffers(1, &c->gl);
    glNamedBufferStorage(c->gl, (GLsizeiptr)c->bytes, NULL, 0);
    /* the library may place a buffer only when it is used */
    glClearNamedBufferData(c->gl, GL_R32UI, GL_RED_INTEGER, GL_UNSIGNED_INT, NULL);
    glFinish();
    GLenum e = glGetError();
    if (e && e != GL_OUT_OF_MEMORY)
        DIE("glNamedBufferStorage: OpenGL error %#x", e);
    if (e)
        glDeleteBuffers(1, &c->gl);
    return (int)e;
}

static void gl_copy(struct chunk *c, enum dir d)
{
    glCopyNamedBufferSubData(d == UPLOAD ? staging_gl : c->gl,
                             d == UPLOAD ? c->gl : d == DOWNLOAD ? staging_gl : scratch.gl, 0, 0, (GLsizeiptr)c->bytes);
    glFinish();
    gl_check("glCopyNamedBufferSubData");
}

static double timed_copy(const struct backend *b, struct chunk *c, enum dir d)
{
    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    b->copy(c, d);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    double dt = (double)(t1.tv_sec - t0.tv_sec) + (double)(t1.tv_nsec - t0.tv_nsec) / 1e9;
    return dt > 0.0 ? dt : 0.0;
}

static double rate_gbs(uint64_t bytes, double seconds)
{
    return seconds > 0.0 ? (double)bytes / seconds / 1e9 : 0.0;
}

static uint64_t parse_u64(const char *s, int base, const char *what)
{
    char *end;
    errno = 0;
    unsigned long long v = strtoull(s, &end, base);
    if (*s < '0' || *s > '9' || *end || errno != 0)
        DIE("bad %s: %s", what, s);
    return v;
}

static uint64_t arg_mib(const char *s)
{
    uint64_t v = parse_u64(s, 10, "size");
    if (v > 1ull << 30 || v * MIB < MIN_CHUNK)
        DIE("bad size: %s", s);
    return v * MIB;
}

static uint64_t arg_u64(const char *s)
{
    return parse_u64(s, 0, "seed");
}

int main(int argc, char **argv)
{
    static const struct backend cuda = {cu_init, cu_alloc, cu_copy}, vulkan = {vk_init, vk_alloc, vk_copy},
                                opengl = {gl_init, gl_alloc, gl_copy};
    uint64_t chunk = 64 * MIB, limit = 0, seed = 1, held = 0;
    bool wait = false;
    int o, n = 0, refused = 0;

    const char *api = argc > 1 ? argv[1] : "";
    const struct backend *b = !strcmp(api, "cuda") ? &cuda : !strcmp(api, "vk") ? &vulkan : &opengl;
    if (b == &opengl && strcmp(api, "gl"))
        DIE("usage: %s cuda|vk|gl [-c CHUNK_MIB] [-l LIMIT_MIB] [-s SEED] [-u UUID_HEX] [-w]", argv[0]);
    optind = 2;
    while ((o = getopt(argc, argv, "c:l:s:u:w")) != -1)
        switch (o) {
        case 'c': chunk = arg_mib(optarg); break;
        case 'l': limit = arg_mib(optarg); break;
        case 's': seed = arg_u64(optarg); break;
        case 'u': target_uuid = optarg; break;
        case 'w': wait = true; break;
        default: return 2;
        }
    if (chunk & (chunk - 1))
        DIE("the chunk must be a power of two of at least 2 MiB");

    uint64_t *ref = malloc(chunk + SHIFT * MAX_CHUNKS + 8);
    if (!ref)
        DIE("no memory for the reference");
    for (uint64_t i = 0, x = seed * 0x9e3779b97f4a7c15ull | 1; i <= (chunk + SHIFT * MAX_CHUNKS) / 8; i++) {
        x ^= x << 13, x ^= x >> 7, x ^= x << 17;
        ref[i] = x;
    }

    uint64_t total = b->init(chunk);
    if (!limit)
        limit = total / 2 * 3;
    scratch.bytes = chunk;
    int st = b->alloc(&scratch);
    if (st)
        DIE("no video memory for the first chunk: %d", st);

    /* the largest chunks first, then smaller ones into what is left */
    double up = 0, up_max = 0, local_min = 1e9, local_max = 0;
    int slow = 0;
    for (uint64_t size = chunk; size >= MIN_CHUNK && n < MAX_CHUNKS;) {
        struct chunk *c = &chunks[n];
        if (held + size > limit) {
            size /= 2;
            continue;
        }
        c->bytes = size;
        if ((st = b->alloc(c))) {
            refused = st;
            size /= 2;
            continue;
        }
        memcpy(staging, (uint8_t *)ref + SHIFT * (unsigned)n, size);
        double t = timed_copy(b, c, UPLOAD), gbs = rate_gbs(size, t);
        up += t;
        up_max = gbs > up_max ? gbs : up_max;
        held += size;
        n++;
    }
    /* after the whole fill: a later chunk may have pushed out an earlier one */
    for (int i = 0; i < n; i++) {
        if (chunks[i].bytes != chunk)
            continue; /* the submission would dominate a small copy */
        double gbs = rate_gbs(chunk, timed_copy(b, &chunks[i], LOCAL));
        if (gbs > 0.0) {
            local_min = gbs < local_min ? gbs : local_min;
            local_max = gbs > local_max ? gbs : local_max;
            slow += (up_max > 0.0 && gbs < SLOW_FACTOR * up_max);
        }
    }
    printf("{\"event\": \"filled\", \"api\": \"%s\", \"uuid_hex\": \"%s\", "
           "\"reported_mib\": %llu, \"scratch_mib\": %llu, \"held_mib\": %llu, "
           "\"chunks\": %d, \"refused\": %d, \"upload_gbs\": %.1f, \"local_min_gbs\": %.1f, \"local_max_gbs\": %.1f, "
           "\"slow_chunks\": %d",
           api, gpu_uuid, (unsigned long long)(total / MIB), (unsigned long long)(chunk / MIB), (unsigned long long)(held / MIB),
           n, refused, n ? rate_gbs(held, up) : 0.0, local_max > 0.0 ? local_min : 0.0, local_max, slow);
    if (b == &opengl) /* what the OpenGL library itself moved to system memory */
        printf(", \"evictions\": %d, \"evicted_mib\": %d", gl_info(GL_GPU_MEMORY_INFO_EVICTION_COUNT_NVX),
               gl_info(GL_GPU_MEMORY_INFO_EVICTED_MEMORY_NVX) / 1024);
    puts("}");
    fflush(stdout);
    if (wait && getchar() == EOF)
        DIE("stdin closed before the check");

    double down = 0;
    int bad = 0;
    for (int i = 0; i < n; i++) {
        memset(staging, 0, chunks[i].bytes);
        down += timed_copy(b, &chunks[i], DOWNLOAD);
        if (memcmp(staging, (uint8_t *)ref + SHIFT * (unsigned)i, chunks[i].bytes)) {
            fprintf(stderr, "chunk %d has wrong contents\n", i);
            bad++;
        }
    }
    printf("{\"event\": \"checked\", \"bad_chunks\": %d, \"download_gbs\": %.1f}\n", bad,
           n ? rate_gbs(held, down) : 0.0);
    fflush(stdout);
    if (wait && getchar() == EOF)
        DIE("stdin closed after the check");
    free(ref);
    return bad != 0; /* the driver frees everything with the process */
}
