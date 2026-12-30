#!/usr/bin/env python3
"""Offline unit tests for tools/vram_overcommit.c."""

from __future__ import annotations

import json
import os
import pathlib
import subprocess
import tempfile
import unittest

REPO = pathlib.Path(__file__).resolve().parents[2]
TOOL_SRC = REPO / "tools" / "vram_overcommit.c"

MOCK_CUDA_H = r"""
#ifndef MOCK_CUDA_H
#define MOCK_CUDA_H
#include <stddef.h>
#include <stdint.h>
#define CUDA_VERSION 12000
#define CU_CTX_SCHED_BLOCKING_SYNC 4u
#define CUDA_ERROR_OUT_OF_MEMORY 2
typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef uint64_t CUdeviceptr;
typedef struct { char bytes[16]; } CUuuid;
CUresult cuInit(unsigned int);
CUresult cuDeviceGet(CUdevice *, int);
CUresult cuDeviceGetUuid(CUuuid *, CUdevice);
CUresult cuDeviceTotalMem(size_t *, CUdevice);
CUresult cuCtxCreate(CUcontext *, unsigned int, CUdevice);
CUresult cuMemAllocHost(void **, size_t);
CUresult cuMemAlloc(CUdeviceptr *, size_t);
CUresult cuMemcpyHtoD(CUdeviceptr, const void *, size_t);
CUresult cuMemcpyDtoH(void *, CUdeviceptr, size_t);
CUresult cuMemcpyDtoD(CUdeviceptr, CUdeviceptr, size_t);
CUresult cuCtxSynchronize(void);
#endif
"""

MOCK_VULKAN_H = r"""
#ifndef MOCK_VULKAN_H
#define MOCK_VULKAN_H
#include <stdint.h>
typedef int32_t VkResult;
typedef uint32_t VkFlags;
typedef uint32_t VkMemoryPropertyFlags;
typedef uint64_t VkDeviceSize;
typedef void *VkInstance;
typedef void *VkPhysicalDevice;
typedef void *VkDevice;
typedef void *VkQueue;
typedef void *VkCommandPool;
typedef void *VkCommandBuffer;
typedef void *VkFence;
typedef void *VkBuffer;
typedef void *VkDeviceMemory;
#define VK_TRUE 1u
#define VK_INCOMPLETE 5
#define VK_ERROR_OUT_OF_HOST_MEMORY (-1)
#define VK_ERROR_OUT_OF_DEVICE_MEMORY (-2)
#define VK_WHOLE_SIZE (~0ull)
#define VK_API_VERSION_1_1 1u
#define VK_STRUCTURE_TYPE_APPLICATION_INFO 0u
#define VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO 1u
#define VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO 2u
#define VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO 3u
#define VK_STRUCTURE_TYPE_SUBMIT_INFO 4u
#define VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO 5u
#define VK_STRUCTURE_TYPE_FENCE_CREATE_INFO 8u
#define VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO 12u
#define VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO 39u
#define VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO 40u
#define VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO 42u
#define VK_STRUCTURE_TYPE_MEMORY_BARRIER 46u
#define VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2 100u
#define VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES 101u
#define VK_BUFFER_USAGE_TRANSFER_SRC_BIT 1u
#define VK_BUFFER_USAGE_TRANSFER_DST_BIT 2u
#define VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT 1u
#define VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT 2u
#define VK_MEMORY_PROPERTY_HOST_COHERENT_BIT 4u
#define VK_MEMORY_PROPERTY_HOST_CACHED_BIT 8u
#define VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT 2u
#define VK_ACCESS_TRANSFER_READ_BIT 0x800u
#define VK_ACCESS_TRANSFER_WRITE_BIT 0x1000u
#define VK_ACCESS_HOST_READ_BIT 0x2000u
#define VK_PIPELINE_STAGE_TRANSFER_BIT 0x1000u
#define VK_PIPELINE_STAGE_HOST_BIT 0x4000u
typedef struct { uint32_t sType; uint32_t apiVersion; } VkApplicationInfo;
typedef struct { uint32_t sType; const VkApplicationInfo *pApplicationInfo; } VkInstanceCreateInfo;
typedef struct { uint32_t vendorID; } VkPhysicalDeviceProperties;
typedef struct { uint32_t sType; unsigned char deviceUUID[16]; } VkPhysicalDeviceIDProperties;
typedef struct { uint32_t sType; void *pNext; } VkPhysicalDeviceProperties2;
typedef struct { VkMemoryPropertyFlags propertyFlags; uint32_t heapIndex; } VkMemoryType;
typedef struct { VkDeviceSize size; } VkMemoryHeap;
typedef struct { uint32_t memoryTypeCount; VkMemoryType memoryTypes[32]; uint32_t memoryHeapCount; VkMemoryHeap memoryHeaps[16]; } VkPhysicalDeviceMemoryProperties;
typedef struct { uint32_t sType; uint32_t queueCount; const float *pQueuePriorities; } VkDeviceQueueCreateInfo;
typedef struct { uint32_t sType; uint32_t queueCreateInfoCount; const VkDeviceQueueCreateInfo *pQueueCreateInfos; } VkDeviceCreateInfo;
typedef struct { uint32_t sType; VkFlags flags; } VkCommandPoolCreateInfo;
typedef struct { uint32_t sType; VkCommandPool commandPool; uint32_t commandBufferCount; } VkCommandBufferAllocateInfo;
typedef struct { uint32_t sType; } VkFenceCreateInfo;
typedef struct { uint32_t sType; VkDeviceSize size; VkFlags usage; } VkBufferCreateInfo;
typedef struct { VkDeviceSize size; uint32_t memoryTypeBits; } VkMemoryRequirements;
typedef struct { uint32_t sType; VkDeviceSize allocationSize; uint32_t memoryTypeIndex; } VkMemoryAllocateInfo;
typedef struct { uint32_t sType; } VkCommandBufferBeginInfo;
typedef struct { VkDeviceSize size; } VkBufferCopy;
typedef struct { uint32_t sType; VkFlags srcAccessMask; VkFlags dstAccessMask; } VkMemoryBarrier;
typedef struct { uint32_t sType; uint32_t commandBufferCount; const VkCommandBuffer *pCommandBuffers; } VkSubmitInfo;
VkResult vkCreateInstance(const VkInstanceCreateInfo *, const void *, VkInstance *);
VkResult vkEnumeratePhysicalDevices(VkInstance, uint32_t *, VkPhysicalDevice *);
void vkGetPhysicalDeviceProperties(VkPhysicalDevice, VkPhysicalDeviceProperties *);
void vkGetPhysicalDeviceProperties2(VkPhysicalDevice, VkPhysicalDeviceProperties2 *);
void vkGetPhysicalDeviceMemoryProperties(VkPhysicalDevice, VkPhysicalDeviceMemoryProperties *);
VkResult vkCreateDevice(VkPhysicalDevice, const VkDeviceCreateInfo *, const void *, VkDevice *);
void vkGetDeviceQueue(VkDevice, uint32_t, uint32_t, VkQueue *);
VkResult vkCreateCommandPool(VkDevice, const VkCommandPoolCreateInfo *, const void *, VkCommandPool *);
VkResult vkAllocateCommandBuffers(VkDevice, const VkCommandBufferAllocateInfo *, VkCommandBuffer *);
VkResult vkCreateFence(VkDevice, const VkFenceCreateInfo *, const void *, VkFence *);
VkResult vkCreateBuffer(VkDevice, const VkBufferCreateInfo *, const void *, VkBuffer *);
void vkDestroyBuffer(VkDevice, VkBuffer, const void *);
void vkGetBufferMemoryRequirements(VkDevice, VkBuffer, VkMemoryRequirements *);
VkResult vkAllocateMemory(VkDevice, const VkMemoryAllocateInfo *, const void *, VkDeviceMemory *);
void vkFreeMemory(VkDevice, VkDeviceMemory, const void *);
VkResult vkBindBufferMemory(VkDevice, VkBuffer, VkDeviceMemory, VkDeviceSize);
VkResult vkMapMemory(VkDevice, VkDeviceMemory, VkDeviceSize, VkDeviceSize, VkFlags, void **);
VkResult vkBeginCommandBuffer(VkCommandBuffer, const VkCommandBufferBeginInfo *);
void vkCmdCopyBuffer(VkCommandBuffer, VkBuffer, VkBuffer, uint32_t, const VkBufferCopy *);
void vkCmdPipelineBarrier(VkCommandBuffer, VkFlags, VkFlags, VkFlags, uint32_t, const VkMemoryBarrier *, uint32_t, const void *, uint32_t, const void *);
VkResult vkEndCommandBuffer(VkCommandBuffer);
VkResult vkQueueSubmit(VkQueue, uint32_t, const VkSubmitInfo *, VkFence);
VkResult vkWaitForFences(VkDevice, uint32_t, const VkFence *, uint32_t, uint64_t);
VkResult vkResetFences(VkDevice, uint32_t, const VkFence *);
#endif
"""

MOCK_EGL_H = r"""
#ifndef MOCK_EGL_H
#define MOCK_EGL_H
#include <stdint.h>
typedef int32_t EGLint;
typedef unsigned int EGLBoolean;
typedef unsigned int EGLenum;
typedef void *EGLDisplay;
typedef void *EGLContext;
typedef void *EGLSurface;
typedef void *EGLConfig;
typedef void *EGLDeviceEXT;
typedef intptr_t EGLAttrib;
#define EGL_NO_DISPLAY ((EGLDisplay)0)
#define EGL_NO_CONTEXT ((EGLContext)0)
#define EGL_NO_SURFACE ((EGLSurface)0)
#define EGL_NO_CONFIG_KHR ((EGLConfig)0)
#define EGL_NONE 0x3038
#define EGL_EXTENSIONS 0x3055
#define EGL_OPENGL_API 0x30A2
#define EGL_PLATFORM_DEVICE_EXT 0x313F
#define EGL_CONTEXT_MAJOR_VERSION 0x3098
#define EGL_CONTEXT_MINOR_VERSION 0x30FB
typedef EGLBoolean (*PFNEGLQUERYDEVICESEXTPROC)(EGLint, EGLDeviceEXT *, EGLint *);
typedef const char *(*PFNEGLQUERYDEVICESTRINGEXTPROC)(EGLDeviceEXT, EGLint);
void *eglGetProcAddress(const char *);
EGLDisplay eglGetPlatformDisplay(EGLenum, void *, const EGLAttrib *);
EGLBoolean eglInitialize(EGLDisplay, EGLint *, EGLint *);
EGLBoolean eglBindAPI(EGLenum);
EGLint eglGetError(void);
EGLContext eglCreateContext(EGLDisplay, EGLConfig, EGLContext, const EGLint *);
EGLBoolean eglMakeCurrent(EGLDisplay, EGLSurface, EGLSurface, EGLContext);
#endif
"""

MOCK_GL_H = r"""
#ifndef MOCK_GL_H
#define MOCK_GL_H
#include <stddef.h>
#include <stdint.h>
typedef unsigned int GLenum;
typedef unsigned int GLuint;
typedef int GLint;
typedef unsigned char GLubyte;
typedef unsigned int GLbitfield;
typedef ptrdiff_t GLsizeiptr;
typedef ptrdiff_t GLintptr;
#define GL_OUT_OF_MEMORY 0x0505u
#define GL_UNSIGNED_INT 0x1405u
#define GL_R32UI 0x8236u
#define GL_RED_INTEGER 0x8D94u
#define GL_MAP_READ_BIT 1u
#define GL_MAP_WRITE_BIT 2u
#define GL_MAP_PERSISTENT_BIT 0x40u
#define GL_MAP_COHERENT_BIT 0x80u
#define GL_CLIENT_STORAGE_BIT 0x200u
#define GL_NUM_DEVICE_UUIDS_EXT 0x9596u
#define GL_DEVICE_UUID_EXT 0x9597u
#define GL_GPU_MEMORY_INFO_TOTAL_AVAILABLE_MEMORY_NVX 0x9048u
#define GL_GPU_MEMORY_INFO_EVICTION_COUNT_NVX 0x904Au
#define GL_GPU_MEMORY_INFO_EVICTED_MEMORY_NVX 0x904Bu
typedef void (*PFNGLGETUNSIGNEDBYTEI_VEXTPROC)(GLenum, GLuint, GLubyte *);
GLenum glGetError(void);
void glGetIntegerv(GLenum, GLint *);
void glCreateBuffers(GLint, GLuint *);
void glDeleteBuffers(GLint, const GLuint *);
void glNamedBufferStorage(GLuint, GLsizeiptr, const void *, GLbitfield);
void *glMapNamedBufferRange(GLuint, GLintptr, GLsizeiptr, GLbitfield);
void glClearNamedBufferData(GLuint, GLenum, GLenum, GLenum, const void *);
void glCopyNamedBufferSubData(GLuint, GLuint, GLintptr, GLintptr, GLsizeiptr);
void glFinish(void);
#endif
"""

STUB_C = r"""
#include <EGL/egl.h>
#include <GL/gl.h>
#include <cuda.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <vulkan/vulkan.h>

static const unsigned char g_uuid[16] = {
    0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0x4d, 0xef,
    0x81, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
};

int __real_clock_gettime(clockid_t clk, struct timespec *tp);

int __wrap_clock_gettime(clockid_t clk, struct timespec *tp) {
    static int g_calls = 0;
    const char *mode = getenv("CLOCK_MODE");
    if (mode && strcmp(mode, "zero") == 0) {
        tp->tv_sec = 100;
        tp->tv_nsec = 0;
        return 0;
    }
    if (mode && strcmp(mode, "mixed") == 0) {
        /* Copy pairs: upload0=0ns, upload1=10ms, local0=0ns, local1=1ms, dl0=0ns, dl1=10ms. */
        static const long dur_ns[] = { 0L, 10000000L, 0L, 1000000L, 0L, 10000000L };
        int call = g_calls++;
        int pair = call / 2;
        int end = call % 2;
        long delta = (pair < 6) ? dur_ns[pair] : 1000000L;
        tp->tv_sec = 100 + pair;
        tp->tv_nsec = end ? delta : 0L;
        return 0;
    }
    return __real_clock_gettime(clk, tp);
}

CUresult cuInit(unsigned int flags) { (void)flags; return 0; }
CUresult cuDeviceGet(CUdevice *d, int ord) { *d = ord; return 0; }
CUresult cuDeviceGetUuid(CUuuid *u, CUdevice d) { (void)d; memcpy(u->bytes, g_uuid, 16); return 0; }
CUresult cuDeviceTotalMem(size_t *b, CUdevice d) { (void)d; *b = 16ull * 1024ull * 1024ull; return 0; }
CUresult cuCtxCreate(CUcontext *c, unsigned int f, CUdevice d) { (void)f; (void)d; *c = (CUcontext)0x1; return 0; }
CUresult cuMemAllocHost(void **p, size_t n) { *p = calloc(1, n); return *p ? 0 : CUDA_ERROR_OUT_OF_MEMORY; }
CUresult cuMemAlloc(CUdeviceptr *p, size_t n) {
    void *m = calloc(1, n);
    if (!m) return CUDA_ERROR_OUT_OF_MEMORY;
    *p = (CUdeviceptr)(uintptr_t)m;
    return 0;
}
CUresult cuMemcpyHtoD(CUdeviceptr dst, const void *src, size_t n) {
    memcpy((void *)(uintptr_t)dst, src, n);
    return 0;
}
CUresult cuMemcpyDtoH(void *dst, CUdeviceptr src, size_t n) {
    static int g_downloads = 0;
    memcpy(dst, (const void *)(uintptr_t)src, n);
    g_downloads++;
    const char *corrupt = getenv("CORRUPT_CHUNK");
    if (corrupt && atoi(corrupt) == g_downloads) {
        ((unsigned char *)dst)[0] ^= 0xffu;
    }
    return 0;
}
CUresult cuMemcpyDtoD(CUdeviceptr dst, CUdeviceptr src, size_t n) {
    memcpy((void *)(uintptr_t)dst, (const void *)(uintptr_t)src, n);
    return 0;
}
CUresult cuCtxSynchronize(void) { return 0; }

/* Minimal unused Vulkan/EGL/GL link stubs */
VkResult vkCreateInstance(const VkInstanceCreateInfo *a, const void *b, VkInstance *c) { (void)a; (void)b; *c = NULL; return -1; }
VkResult vkEnumeratePhysicalDevices(VkInstance a, uint32_t *b, VkPhysicalDevice *c) { (void)a; (void)b; (void)c; return -1; }
void vkGetPhysicalDeviceProperties(VkPhysicalDevice a, VkPhysicalDeviceProperties *b) { (void)a; memset(b, 0, sizeof(*b)); }
void vkGetPhysicalDeviceProperties2(VkPhysicalDevice a, VkPhysicalDeviceProperties2 *b) { (void)a; (void)b; }
void vkGetPhysicalDeviceMemoryProperties(VkPhysicalDevice a, VkPhysicalDeviceMemoryProperties *b) { (void)a; memset(b, 0, sizeof(*b)); }
VkResult vkCreateDevice(VkPhysicalDevice a, const VkDeviceCreateInfo *b, const void *c, VkDevice *d) { (void)a; (void)b; (void)c; *d = NULL; return -1; }
void vkGetDeviceQueue(VkDevice a, uint32_t b, uint32_t c, VkQueue *d) { (void)a; (void)b; (void)c; *d = NULL; }
VkResult vkCreateCommandPool(VkDevice a, const VkCommandPoolCreateInfo *b, const void *c, VkCommandPool *d) { (void)a; (void)b; (void)c; *d = NULL; return -1; }
VkResult vkAllocateCommandBuffers(VkDevice a, const VkCommandBufferAllocateInfo *b, VkCommandBuffer *c) { (void)a; (void)b; *c = NULL; return -1; }
VkResult vkCreateFence(VkDevice a, const VkFenceCreateInfo *b, const void *c, VkFence *d) { (void)a; (void)b; (void)c; *d = NULL; return -1; }
VkResult vkCreateBuffer(VkDevice a, const VkBufferCreateInfo *b, const void *c, VkBuffer *d) { (void)a; (void)b; (void)c; *d = NULL; return -1; }
void vkDestroyBuffer(VkDevice a, VkBuffer b, const void *c) { (void)a; (void)b; (void)c; }
void vkGetBufferMemoryRequirements(VkDevice a, VkBuffer b, VkMemoryRequirements *c) { (void)a; (void)b; memset(c, 0, sizeof(*c)); }
VkResult vkAllocateMemory(VkDevice a, const VkMemoryAllocateInfo *b, const void *c, VkDeviceMemory *d) { (void)a; (void)b; (void)c; *d = NULL; return -1; }
void vkFreeMemory(VkDevice a, VkDeviceMemory b, const void *c) { (void)a; (void)b; (void)c; }
VkResult vkBindBufferMemory(VkDevice a, VkBuffer b, VkDeviceMemory c, VkDeviceSize d) { (void)a; (void)b; (void)c; (void)d; return -1; }
VkResult vkMapMemory(VkDevice a, VkDeviceMemory b, VkDeviceSize c, VkDeviceSize d, VkFlags e, void **f) { (void)a; (void)b; (void)c; (void)d; (void)e; *f = NULL; return -1; }
VkResult vkBeginCommandBuffer(VkCommandBuffer a, const VkCommandBufferBeginInfo *b) { (void)a; (void)b; return -1; }
void vkCmdCopyBuffer(VkCommandBuffer a, VkBuffer b, VkBuffer c, uint32_t d, const VkBufferCopy *e) { (void)a; (void)b; (void)c; (void)d; (void)e; }
void vkCmdPipelineBarrier(VkCommandBuffer a, VkFlags b, VkFlags c, VkFlags d, uint32_t e, const VkMemoryBarrier *f, uint32_t g, const void *h, uint32_t i, const void *j) { (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)g; (void)h; (void)i; (void)j; }
VkResult vkEndCommandBuffer(VkCommandBuffer a) { (void)a; return -1; }
VkResult vkQueueSubmit(VkQueue a, uint32_t b, const VkSubmitInfo *c, VkFence d) { (void)a; (void)b; (void)c; (void)d; return -1; }
VkResult vkWaitForFences(VkDevice a, uint32_t b, const VkFence *c, uint32_t d, uint64_t e) { (void)a; (void)b; (void)c; (void)d; (void)e; return -1; }
VkResult vkResetFences(VkDevice a, uint32_t b, const VkFence *c) { (void)a; (void)b; (void)c; return -1; }
void *eglGetProcAddress(const char *a) { (void)a; return NULL; }
EGLDisplay eglGetPlatformDisplay(EGLenum a, void *b, const EGLAttrib *c) { (void)a; (void)b; (void)c; return EGL_NO_DISPLAY; }
EGLBoolean eglInitialize(EGLDisplay a, EGLint *b, EGLint *c) { (void)a; (void)b; (void)c; return 0; }
EGLBoolean eglBindAPI(EGLenum a) { (void)a; return 0; }
EGLint eglGetError(void) { return 0; }
EGLContext eglCreateContext(EGLDisplay a, EGLConfig b, EGLContext c, const EGLint *d) { (void)a; (void)b; (void)c; (void)d; return EGL_NO_CONTEXT; }
EGLBoolean eglMakeCurrent(EGLDisplay a, EGLSurface b, EGLSurface c, EGLContext d) { (void)a; (void)b; (void)c; (void)d; return 0; }
GLenum glGetError(void) { return 0; }
void glGetIntegerv(GLenum a, GLint *b) { (void)a; *b = 0; }
void glCreateBuffers(GLint a, GLuint *b) { (void)a; *b = 0; }
void glDeleteBuffers(GLint a, const GLuint *b) { (void)a; (void)b; }
void glNamedBufferStorage(GLuint a, GLsizeiptr b, const void *c, GLbitfield d) { (void)a; (void)b; (void)c; (void)d; }
void *glMapNamedBufferRange(GLuint a, GLintptr b, GLsizeiptr c, GLbitfield d) { (void)a; (void)b; (void)c; (void)d; return NULL; }
void glClearNamedBufferData(GLuint a, GLenum b, GLenum c, GLenum d, const void *e) { (void)a; (void)b; (void)c; (void)d; (void)e; }
void glCopyNamedBufferSubData(GLuint a, GLuint b, GLintptr c, GLintptr d, GLsizeiptr e) { (void)a; (void)b; (void)c; (void)d; (void)e; }
void glFinish(void) {}
"""


def _strict_json_loads(line: str) -> dict:
    def _reject_constant(token: str) -> None:
        raise ValueError(f"non-finite JSON constant: {token}")

    return json.loads(line, parse_constant=_reject_constant)


class VramOvercommitHelperTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="vram_overcommit_c_test_")
        tmp = pathlib.Path(cls._tmpdir.name)
        inc = tmp / "inc"
        (inc / "EGL").mkdir(parents=True)
        (inc / "GL").mkdir(parents=True)
        (inc / "vulkan").mkdir(parents=True)
        (inc / "cuda.h").write_text(MOCK_CUDA_H, encoding="utf-8")
        (inc / "vulkan" / "vulkan.h").write_text(MOCK_VULKAN_H, encoding="utf-8")
        (inc / "EGL" / "egl.h").write_text(MOCK_EGL_H, encoding="utf-8")
        (inc / "EGL" / "eglext.h").write_text("/* mock */\n", encoding="utf-8")
        (inc / "GL" / "gl.h").write_text(MOCK_GL_H, encoding="utf-8")
        (inc / "GL" / "glext.h").write_text("/* mock */\n", encoding="utf-8")
        stub_c = tmp / "stub.c"
        stub_c.write_text(STUB_C, encoding="utf-8")
        cls.binary = tmp / "vram_overcommit"
        cmd = [
            "cc",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wshadow",
            "-Werror",
            f"-I{inc}",
            "-Wl,--wrap=clock_gettime",
            str(TOOL_SRC),
            str(stub_c),
            "-o",
            str(cls.binary),
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30, check=False)
        if proc.returncode != 0:
            raise AssertionError(
                f"compile failed ({proc.returncode}):\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
            )

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmpdir.cleanup()

    def _run_helper(self, args: list[str], extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(self.binary), *args],
            capture_output=True,
            text=True,
            env=env,
            timeout=15,
            check=False,
        )

    def test_zero_duration_clock_emits_finite_json_and_zero_slow_chunks(self) -> None:
        proc = self._run_helper(
            ["cuda", "-c", "2", "-l", "4", "-s", "42", "-u", "123456789abc4def8123456789abcdef"],
            extra_env={"CLOCK_MODE": "zero"},
        )
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        lines = [line for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(len(lines), 2)
        filled = _strict_json_loads(lines[0])
        checked = _strict_json_loads(lines[1])
        self.assertEqual(filled["event"], "filled")
        self.assertEqual(filled["held_mib"], 4)
        self.assertEqual(filled["chunks"], 2)
        self.assertEqual(filled["upload_gbs"], 0.0)
        self.assertEqual(filled["local_min_gbs"], 0.0)
        self.assertEqual(filled["local_max_gbs"], 0.0)
        self.assertEqual(filled["slow_chunks"], 0)
        self.assertEqual(checked["event"], "checked")
        self.assertEqual(checked["bad_chunks"], 0)
        self.assertEqual(checked["download_gbs"], 0.0)

    def test_mixed_zero_and_positive_durations_emit_finite_rates(self) -> None:
        proc = self._run_helper(
            ["cuda", "-c", "2", "-l", "4", "-s", "0x2a"],
            extra_env={"CLOCK_MODE": "mixed"},
        )
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        lines = [line for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(len(lines), 2)
        filled = _strict_json_loads(lines[0])
        checked = _strict_json_loads(lines[1])
        self.assertGreater(filled["upload_gbs"], 0.0)
        self.assertGreater(filled["local_max_gbs"], 0.0)
        self.assertEqual(filled["local_min_gbs"], filled["local_max_gbs"])
        self.assertEqual(filled["slow_chunks"], 0)
        self.assertEqual(checked["bad_chunks"], 0)
        self.assertGreater(checked["download_gbs"], 0.0)

    def test_invalid_seed_and_size_arguments_exit_2(self) -> None:
        for bad_seed in ("", "-1", "+1", "abc", "12abc", "18446744073709551616", "99999999999999999999999"):
            with self.subTest(seed=bad_seed):
                proc = self._run_helper(["cuda", "-s", bad_seed])
                self.assertEqual(proc.returncode, 2)
                self.assertIn("bad seed:", proc.stderr)

        for ok_seed in ("0", "0x10", "18446744073709551615"):
            with self.subTest(ok_seed=ok_seed):
                proc = self._run_helper(["cuda", "-c", "2", "-l", "2", "-s", ok_seed], extra_env={"CLOCK_MODE": "zero"})
                self.assertEqual(proc.returncode, 0, msg=proc.stderr)

        for flag in ("-c", "-l"):
            for bad_size in ("", "0", "1", "-2", "2abc", "1073741825", "99999999999999999999999"):
                with self.subTest(flag=flag, size=bad_size):
                    proc = self._run_helper(["cuda", flag, bad_size])
                    self.assertEqual(proc.returncode, 2)
                    self.assertIn("bad size:", proc.stderr)

        proc = self._run_helper(["cuda", "-c", "3"])
        self.assertEqual(proc.returncode, 2)

    def test_corrupted_chunk_exits_1_with_bad_chunks_count(self) -> None:
        proc = self._run_helper(
            ["cuda", "-c", "2", "-l", "4"],
            extra_env={"CLOCK_MODE": "zero", "CORRUPT_CHUNK": "1"},
        )
        self.assertEqual(proc.returncode, 1)
        lines = [line for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(len(lines), 2)
        checked = _strict_json_loads(lines[1])
        self.assertEqual(checked["bad_chunks"], 1)

    def test_uuid_mismatch_exits_2(self) -> None:
        proc = self._run_helper(["cuda", "-c", "2", "-l", "2", "-u", "ffffffffffffffffffffffffffffffff"])
        self.assertEqual(proc.returncode, 2)
        self.assertIn("GPU mismatch:", proc.stderr)


if __name__ == "__main__":
    unittest.main()
