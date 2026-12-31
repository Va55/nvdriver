#!/usr/bin/env python3
"""Offline unit tests for tools/kms-scanout.c against a self-contained libdrm mock."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "kms-scanout.c"

MOCK_XF86DRM_H = r"""
#ifndef MOCK_XF86DRM_H
#define MOCK_XF86DRM_H
#include <stdint.h>

#define DRM_CLIENT_CAP_UNIVERSAL_PLANES 2
#define DRM_CLIENT_CAP_ATOMIC 3

#define DRM_IOCTL_MODE_CREATE_DUMB  0xC02064B2u
#define DRM_IOCTL_MODE_MAP_DUMB     0xC01064B3u
#define DRM_IOCTL_MODE_DESTROY_DUMB 0xC00464B4u

struct drm_mode_create_dumb {
    uint32_t height;
    uint32_t width;
    uint32_t bpp;
    uint32_t flags;
    uint32_t handle;
    uint32_t pitch;
    uint64_t size;
};

struct drm_mode_map_dumb {
    uint32_t handle;
    uint32_t pad;
    uint64_t offset;
};

struct drm_mode_destroy_dumb {
    uint32_t handle;
};

typedef struct _drmEventContext {
    int version;
    void (*vblank_handler)(int fd, unsigned int sequence, unsigned int tv_sec,
                           unsigned int tv_usec, void *user_data);
    void (*page_flip_handler)(int fd, unsigned int sequence, unsigned int tv_sec,
                              unsigned int tv_usec, void *user_data);
} drmEventContext;

int drmSetClientCap(int fd, uint64_t capability, uint64_t value);
int drmHandleEvent(int fd, drmEventContext *evctx);
#endif
"""

MOCK_XF86DRMMODE_H = r"""
#ifndef MOCK_XF86DRMMODE_H
#define MOCK_XF86DRMMODE_H
#include <stdint.h>

#define DRM_MODE_OBJECT_CRTC      0xccccccccu
#define DRM_MODE_OBJECT_CONNECTOR 0xc0c0c0c0u
#define DRM_MODE_OBJECT_PLANE     0xeeeeeeeeu

#define DRM_MODE_CONNECTOR_DisplayPort 10
#define DRM_MODE_CONNECTOR_VIRTUAL     15

#define DRM_MODE_TYPE_BUILTIN   (1u << 0)
#define DRM_MODE_TYPE_PREFERRED (1u << 3)
#define DRM_MODE_TYPE_DRIVER    (1u << 6)

#define DRM_PLANE_TYPE_PRIMARY 1

#define DRM_MODE_PAGE_FLIP_EVENT    0x01u
#define DRM_MODE_ATOMIC_NONBLOCK    0x0200u
#define DRM_MODE_ATOMIC_ALLOW_MODESET 0x0400u

typedef enum {
    DRM_MODE_CONNECTED = 1,
    DRM_MODE_DISCONNECTED = 2,
    DRM_MODE_UNKNOWNCONNECTION = 3
} drmModeConnection;

typedef struct _drmModeModeInfo {
    uint32_t clock;
    uint16_t hdisplay, hsync_start, hsync_end, htotal, hskew;
    uint16_t vdisplay, vsync_start, vsync_end, vtotal, vscan;
    uint32_t vrefresh;
    uint32_t flags;
    uint32_t type;
    char name[32];
} drmModeModeInfo;

typedef struct _drmModeRes {
    int count_fbs;
    uint32_t *fbs;
    int count_crtcs;
    uint32_t *crtcs;
    int count_connectors;
    uint32_t *connectors;
    int count_encoders;
    uint32_t *encoders;
} drmModeRes;

typedef struct _drmModeConnector {
    uint32_t connector_id;
    uint32_t encoder_id;
    uint32_t connector_type;
    uint32_t connector_type_id;
    drmModeConnection connection;
    int count_modes;
    drmModeModeInfo *modes;
    int count_encoders;
    uint32_t *encoders;
} drmModeConnector;

typedef struct _drmModeEncoder {
    uint32_t encoder_id;
    uint32_t encoder_type;
    uint32_t crtc_id;
    uint32_t possible_crtcs;
} drmModeEncoder;

typedef struct _drmModeCrtc {
    uint32_t crtc_id;
    uint32_t buffer_id;
    int mode_valid;
    drmModeModeInfo mode;
} drmModeCrtc;

typedef struct _drmModePlane {
    uint32_t plane_id;
    uint32_t possible_crtcs;
} drmModePlane;

typedef struct _drmModePlaneRes {
    uint32_t count_planes;
    uint32_t *planes;
} drmModePlaneRes;

typedef struct _drmModeObjectProperties {
    uint32_t count_props;
    uint32_t *props;
    uint64_t *prop_values;
} drmModeObjectProperties;

typedef struct _drmModePropertyRes {
    uint32_t prop_id;
    char name[32];
} drmModePropertyRes;

typedef struct _drmModePropertyBlobRes {
    uint32_t id;
    uint32_t length;
    void *data;
} drmModePropertyBlobRes, *drmModePropertyBlobPtr;

typedef struct _drmModeAtomicReq drmModeAtomicReq;

const char *drmModeGetConnectorTypeName(uint32_t connector_type);
drmModeRes *drmModeGetResources(int fd);
void drmModeFreeResources(drmModeRes *ptr);
drmModeConnector *drmModeGetConnector(int fd, uint32_t connector_id);
void drmModeFreeConnector(drmModeConnector *ptr);
drmModeEncoder *drmModeGetEncoder(int fd, uint32_t encoder_id);
void drmModeFreeEncoder(drmModeEncoder *ptr);
drmModeCrtc *drmModeGetCrtc(int fd, uint32_t crtc_id);
void drmModeFreeCrtc(drmModeCrtc *ptr);
drmModePlaneRes *drmModeGetPlaneResources(int fd);
void drmModeFreePlaneResources(drmModePlaneRes *ptr);
drmModePlane *drmModeGetPlane(int fd, uint32_t plane_id);
void drmModeFreePlane(drmModePlane *ptr);
drmModeObjectProperties *drmModeObjectGetProperties(int fd, uint32_t obj_id, uint32_t obj_type);
void drmModeFreeObjectProperties(drmModeObjectProperties *ptr);
drmModePropertyRes *drmModeGetProperty(int fd, uint32_t prop_id);
void drmModeFreeProperty(drmModePropertyRes *ptr);
drmModePropertyBlobPtr drmModeGetPropertyBlob(int fd, uint32_t blob_id);
void drmModeFreePropertyBlob(drmModePropertyBlobPtr ptr);
int drmModeCreatePropertyBlob(int fd, const void *data, size_t size, uint32_t *id);
int drmModeDestroyPropertyBlob(int fd, uint32_t id);
int drmModeAddFB(int fd, uint32_t width, uint32_t height, uint8_t depth,
                 uint8_t bpp, uint32_t pitch, uint32_t bo_handle, uint32_t *buf_id);
int drmModeRmFB(int fd, uint32_t buffer_id);
drmModeAtomicReq *drmModeAtomicAlloc(void);
void drmModeAtomicFree(drmModeAtomicReq *req);
int drmModeAtomicAddProperty(drmModeAtomicReq *req, uint32_t obj_id,
                             uint32_t prop_id, uint64_t value);
int drmModeAtomicCommit(int fd, drmModeAtomicReq *req, uint32_t flags, void *user_data);
#endif
"""

MOCK_DRM_C = r"""
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <xf86drm.h>
#include <xf86drmMode.h>

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

static int g_blob0_lookups = 0;
static int g_dumb_creates = 0;
static int g_dumb_destroys = 0;
static int g_fb_adds = 0;
static int g_fb_rms = 0;
static int g_mmaps = 0;
static int g_munmaps = 0;
static int g_blob_creates = 0;
static int g_blob_destroys = 0;
static int g_atomic_commits = 0;
static int g_map_dumb_calls = 0;
/* kms-scanout waits for each flip before submitting the next one. */
static int g_flip_fd = -1;
static void *g_flip_data;
static int g_flip_requests;
static int g_flip_events;

extern int __real_open(const char *path, int flags, ...);
int __wrap_open(const char *path, int flags, ...) {
    if (path && strstr(path, "/dev/dri/")) {
        return dup(0);
    }
    mode_t mode = 0;
    if (flags & 0100 /* O_CREAT */) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
        return __real_open(path, flags, mode);
    }
    return __real_open(path, flags);
}

extern int __real_ioctl(int fd, unsigned long req, ...);
int __wrap_ioctl(int fd, unsigned long req, ...) {
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);

    if (req == DRM_IOCTL_MODE_CREATE_DUMB) {
        struct drm_mode_create_dumb *c = (struct drm_mode_create_dumb *)arg;
        c->handle = (uint32_t)(100 + (++g_dumb_creates));
        c->pitch = c->width * 4u;
        c->size = (uint64_t)c->pitch * c->height;
        return 0;
    }
    if (req == DRM_IOCTL_MODE_MAP_DUMB) {
        g_map_dumb_calls++;
        if (env_int("FAIL_MAP_DUMB_AT") == g_map_dumb_calls) {
            errno = ENOMEM;
            return -1;
        }
        struct drm_mode_map_dumb *m = (struct drm_mode_map_dumb *)arg;
        m->offset = 0x10000ULL * (uint64_t)g_map_dumb_calls;
        return 0;
    }
    if (req == DRM_IOCTL_MODE_DESTROY_DUMB) {
        g_dumb_destroys++;
        return 0;
    }
    return __real_ioctl(fd, req, arg);
}

extern void *__real_mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off);
void *__wrap_mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off) {
    (void)addr; (void)prot; (void)flags; (void)fd; (void)off;
    void *p = calloc(1, len ? len : 1);
    if (!p) {
        errno = ENOMEM;
        return MAP_FAILED;
    }
    g_mmaps++;
    return p;
}

extern int __real_munmap(void *addr, size_t len);
int __wrap_munmap(void *addr, size_t len) {
    (void)len;
    g_munmaps++;
    free(addr);
    return 0;
}

extern int __real_poll(struct pollfd *fds, nfds_t nfds, int timeout);
int __wrap_poll(struct pollfd *fds, nfds_t nfds, int timeout) {
    if (env_int("BLOCK_POLL")) {
        fprintf(stderr, "POLL_BLOCKING\n");
        fflush(stderr);
        return __real_poll(NULL, 0, timeout);
    }
    int ready = 0;
    for (nfds_t i = 0; i < nfds; i++) {
        fds[i].revents = 0;
        if (g_flip_fd >= 0 && fds[i].fd == g_flip_fd && (fds[i].events & POLLIN)) {
            fds[i].revents = POLLIN;
            ready++;
        }
    }
    return ready;
}

int drmSetClientCap(int fd, uint64_t cap, uint64_t val) {
    (void)fd; (void)val;
    if (cap == DRM_CLIENT_CAP_ATOMIC && env_int("FAIL_ATOMIC_CAP")) {
        errno = EOPNOTSUPP;
        return -EOPNOTSUPP;
    }
    return 0;
}

int drmHandleEvent(int fd, drmEventContext *evctx) {
    if (g_flip_fd < 0 || fd != g_flip_fd) {
        errno = EAGAIN;
        return -1;
    }
    g_flip_fd = -1;
    g_flip_events++;
    if (evctx && evctx->page_flip_handler) {
        evctx->page_flip_handler(fd, g_flip_events, 0, 0, g_flip_data);
    }
    return 0;
}

const char *drmModeGetConnectorTypeName(uint32_t t) {
    if (t == DRM_MODE_CONNECTOR_DisplayPort) return "DP";
    if (t == DRM_MODE_CONNECTOR_VIRTUAL) return "Virtual";
    return "Unknown";
}

drmModeRes *drmModeGetResources(int fd) {
    (void)fd;
    drmModeRes *r = calloc(1, sizeof(*r));
    r->count_crtcs = 1;
    r->crtcs = calloc(1, sizeof(uint32_t));
    r->crtcs[0] = 10;
    r->count_connectors = 3;
    r->connectors = calloc(3, sizeof(uint32_t));
    r->connectors[0] = 20; /* DP-1 with EDID */
    r->connectors[1] = 21; /* DP-2 with EDID=0 (headless fallback) */
    r->connectors[2] = 22; /* Virtual-1 */
    return r;
}
void drmModeFreeResources(drmModeRes *p) {
    if (!p) return;
    free(p->crtcs);
    free(p->connectors);
    free(p);
}

drmModeConnector *drmModeGetConnector(int fd, uint32_t id) {
    (void)fd;
    drmModeConnector *c = calloc(1, sizeof(*c));
    c->connector_id = id;
    c->encoder_id = 30;
    c->connection = DRM_MODE_CONNECTED;
    c->count_modes = 1;
    c->modes = calloc(1, sizeof(drmModeModeInfo));
    c->modes[0].hdisplay = 64;
    c->modes[0].vdisplay = 64;
    c->modes[0].vrefresh = 60;
    c->modes[0].type = DRM_MODE_TYPE_PREFERRED;
    c->count_encoders = 1;
    c->encoders = calloc(1, sizeof(uint32_t));
    c->encoders[0] = 30;
    if (id == 20) {
        c->connector_type = DRM_MODE_CONNECTOR_DisplayPort;
        c->connector_type_id = 1;
    } else if (id == 21) {
        c->connector_type = DRM_MODE_CONNECTOR_DisplayPort;
        c->connector_type_id = 2;
    } else {
        c->connector_type = DRM_MODE_CONNECTOR_VIRTUAL;
        c->connector_type_id = 1;
    }
    return c;
}
void drmModeFreeConnector(drmModeConnector *p) {
    if (!p) return;
    free(p->modes);
    free(p->encoders);
    free(p);
}

drmModeEncoder *drmModeGetEncoder(int fd, uint32_t id) {
    (void)fd;
    drmModeEncoder *e = calloc(1, sizeof(*e));
    e->encoder_id = id;
    e->crtc_id = 10;
    e->possible_crtcs = 1u;
    return e;
}
void drmModeFreeEncoder(drmModeEncoder *p) { free(p); }

drmModeCrtc *drmModeGetCrtc(int fd, uint32_t id) {
    (void)fd;
    drmModeCrtc *c = calloc(1, sizeof(*c));
    c->crtc_id = id;
    c->mode_valid = 1;
    c->buffer_id = 500;
    c->mode.hdisplay = 64;
    c->mode.vdisplay = 64;
    c->mode.vrefresh = 60;
    return c;
}
void drmModeFreeCrtc(drmModeCrtc *p) { free(p); }

drmModePlaneRes *drmModeGetPlaneResources(int fd) {
    (void)fd;
    drmModePlaneRes *r = calloc(1, sizeof(*r));
    r->count_planes = 1;
    r->planes = calloc(1, sizeof(uint32_t));
    r->planes[0] = 40;
    return r;
}
void drmModeFreePlaneResources(drmModePlaneRes *p) {
    if (!p) return;
    free(p->planes);
    free(p);
}

drmModePlane *drmModeGetPlane(int fd, uint32_t id) {
    (void)fd;
    drmModePlane *p = calloc(1, sizeof(*p));
    p->plane_id = id;
    p->possible_crtcs = 1u;
    return p;
}
void drmModeFreePlane(drmModePlane *p) { free(p); }

static const char *g_prop_names[] = {
    "", "CRTC_ID", "MODE_ID", "ACTIVE", "FB_ID",
    "SRC_X", "SRC_Y", "SRC_W", "SRC_H",
    "CRTC_X", "CRTC_Y", "CRTC_W", "CRTC_H",
    "type", "EDID"
};

drmModeObjectProperties *drmModeObjectGetProperties(int fd, uint32_t obj_id, uint32_t obj_type) {
    (void)fd;
    drmModeObjectProperties *p = calloc(1, sizeof(*p));
    if (obj_type == DRM_MODE_OBJECT_CONNECTOR) {
        p->count_props = 2;
        p->props = calloc(2, sizeof(uint32_t));
        p->prop_values = calloc(2, sizeof(uint64_t));
        p->props[0] = 1;  p->prop_values[0] = 0; /* CRTC_ID */
        p->props[1] = 14; p->prop_values[1] = (obj_id == 20) ? 77 : 0; /* EDID blob_id */
    } else if (obj_type == DRM_MODE_OBJECT_CRTC) {
        p->count_props = env_int("FAIL_ATOMIC_CAP") ? 0 : 2;
        p->props = calloc(2, sizeof(uint32_t));
        p->prop_values = calloc(2, sizeof(uint64_t));
        p->props[0] = 2; p->prop_values[0] = 42; /* MODE_ID */
        p->props[1] = 3; p->prop_values[1] = env_int("CRTC_ACTIVE"); /* ACTIVE */
    } else {
        p->count_props = 11;
        p->props = calloc(11, sizeof(uint32_t));
        p->prop_values = calloc(11, sizeof(uint64_t));
        uint32_t ids[11] = {1, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13};
        for (int i = 0; i < 11; i++) {
            p->props[i] = ids[i];
            p->prop_values[i] = (ids[i] == 13) ? DRM_PLANE_TYPE_PRIMARY : 0;
        }
    }
    return p;
}
void drmModeFreeObjectProperties(drmModeObjectProperties *p) {
    if (!p) return;
    free(p->props);
    free(p->prop_values);
    free(p);
}

drmModePropertyRes *drmModeGetProperty(int fd, uint32_t prop_id) {
    (void)fd;
    drmModePropertyRes *r = calloc(1, sizeof(*r));
    r->prop_id = prop_id;
    if (prop_id < sizeof(g_prop_names) / sizeof(g_prop_names[0])) {
        snprintf(r->name, sizeof(r->name), "%s", g_prop_names[prop_id]);
    }
    return r;
}
void drmModeFreeProperty(drmModePropertyRes *p) { free(p); }

drmModePropertyBlobPtr drmModeGetPropertyBlob(int fd, uint32_t blob_id) {
    (void)fd;
    if (blob_id == 0) {
        g_blob0_lookups++;
        return NULL;
    }
    drmModePropertyBlobPtr b = calloc(1, sizeof(*b));
    b->id = blob_id;
    b->length = 128;
    b->data = calloc(1, 128);
    return b;
}
void drmModeFreePropertyBlob(drmModePropertyBlobPtr p) {
    if (!p) return;
    free(p->data);
    free(p);
}

int drmModeCreatePropertyBlob(int fd, const void *data, size_t size, uint32_t *id) {
    (void)fd; (void)data; (void)size;
    g_blob_creates++;
    *id = 900;
    return 0;
}
int drmModeDestroyPropertyBlob(int fd, uint32_t id) {
    (void)fd; (void)id;
    g_blob_destroys++;
    return 0;
}

int drmModeAddFB(int fd, uint32_t w, uint32_t h, uint8_t d, uint8_t b,
                 uint32_t pitch, uint32_t handle, uint32_t *buf_id) {
    (void)fd; (void)w; (void)h; (void)d; (void)b; (void)pitch; (void)handle;
    *buf_id = (uint32_t)(600 + (++g_fb_adds));
    return 0;
}
int drmModeRmFB(int fd, uint32_t buf_id) {
    (void)fd; (void)buf_id;
    g_fb_rms++;
    return 0;
}

struct _drmModeAtomicReq { int count; };
drmModeAtomicReq *drmModeAtomicAlloc(void) { return calloc(1, sizeof(struct _drmModeAtomicReq)); }
void drmModeAtomicFree(drmModeAtomicReq *req) { free(req); }
int drmModeAtomicAddProperty(drmModeAtomicReq *req, uint32_t o, uint32_t p, uint64_t v) {
    (void)o; (void)p; (void)v;
    req->count++;
    return req->count;
}
int drmModeAtomicCommit(int fd, drmModeAtomicReq *req, uint32_t flags, void *data) {
    (void)req;
    g_atomic_commits++;
    if (env_int("FAIL_TEARDOWN_COMMIT") && (flags & DRM_MODE_ATOMIC_ALLOW_MODESET) && g_atomic_commits > 1) {
        errno = EIO;
        return -EIO;
    }
    if (flags & DRM_MODE_PAGE_FLIP_EVENT) {
        g_flip_requests++;
        if (g_flip_requests != env_int("DROP_FLIP_EVENT_AT")) {
            g_flip_fd = fd;
            g_flip_data = data;
        }
    }
    return 0;
}

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr,
            "MOCK_DRM blob0=%d dumb_c=%d dumb_d=%d fb_add=%d fb_rm=%d mmap=%d munmap=%d blob_c=%d blob_d=%d commits=%d"
            " flip_requests=%d flip_events=%d\n",
            g_blob0_lookups, g_dumb_creates, g_dumb_destroys,
            g_fb_adds, g_fb_rms, g_mmaps, g_munmaps,
            g_blob_creates, g_blob_destroys, g_atomic_commits, g_flip_requests, g_flip_events);
}
"""


def _build_kms_scanout(tmpdir: Path) -> Path:
    inc = tmpdir / "inc"
    inc.mkdir()
    (inc / "xf86drm.h").write_text(MOCK_XF86DRM_H, encoding="utf-8")
    (inc / "xf86drmMode.h").write_text(MOCK_XF86DRMMODE_H, encoding="utf-8")
    mock_c = tmpdir / "mock_drm.c"
    mock_c.write_text(MOCK_DRM_C, encoding="utf-8")
    exe = tmpdir / "kms-scanout"
    cc = os.environ.get("CC", "cc")
    subprocess.run(
        [
            cc,
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wshadow",
            "-Werror",
            "-I",
            str(inc),
            "-Wl,--wrap=open",
            "-Wl,--wrap=ioctl",
            "-Wl,--wrap=mmap",
            "-Wl,--wrap=munmap",
            "-Wl,--wrap=poll",
            str(SOURCE),
            str(mock_c),
            "-o",
            str(exe),
        ],
        check=True,
        timeout=60,
    )
    return exe


@unittest.skipUnless(shutil.which("cc"), "needs a C compiler")
class KmsScanoutTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-kms-scanout-")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        cls.exe = _build_kms_scanout(Path(cls._tmpdir.name))

    def _run(self, *args: str, extra_env=None):
        env = dict(os.environ)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(self.exe), *args],
            capture_output=True,
            text=True,
            env=env,
            check=False,
            timeout=30,
        )

    def _counters(self, stderr: str) -> dict[str, int]:
        for line in stderr.splitlines():
            if line.startswith("MOCK_DRM "):
                return {k: int(v) for k, v in (item.split("=", 1) for item in line.split()[1:])}
        self.fail(f"missing MOCK_DRM counters in stderr: {stderr!r}")

    def test_list_classifies_edid_zero_without_blob0_lookup_and_ignores_atomic_cap(self) -> None:
        res = self._run("--card", "/dev/dri/card0", "--list", extra_env={"FAIL_ATOMIC_CAP": "1"})
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("CONNECTOR DP-1 connected modes=1 type=DP class=physical", res.stdout)
        self.assertIn("CONNECTOR DP-2 connected modes=1 type=DP class=unknown", res.stdout)
        self.assertIn("CONNECTOR Virtual-1 connected modes=1 type=Virtual class=virtual", res.stdout)
        c = self._counters(res.stderr)
        self.assertEqual(c["blob0"], 0)

    def test_status_checks_active_even_when_mode_and_framebuffer_are_retained(self) -> None:
        for active, legacy, expected in ((0, 0, 0), (1, 0, 1), (0, 1, 1)):
            with self.subTest(active=active, legacy=legacy):
                res = self._run("--status", extra_env={
                    "CRTC_ACTIVE": str(active), "FAIL_ATOMIC_CAP": str(legacy),
                })
                self.assertEqual(res.returncode, 0 if expected else 4, res.stderr)
                self.assertIn(f"CRTC 10 active={expected} fb=500 mode=64x64@60", res.stdout)
                self.assertIn(f"RESULT status active_crtcs={expected}", res.stdout)

    def test_modeset_fails_fast_when_atomic_cap_rejected(self) -> None:
        res = self._run("--card", "/dev/dri/card0", "--frames", "2", "--hold-ms", "0",
                        extra_env={"FAIL_ATOMIC_CAP": "1"})
        self.assertEqual(res.returncode, 5)
        self.assertIn("RESULT fail reason=atomic-cap:", res.stdout)

    def test_modeset_flips_and_teardown_destroys_all_dumb_buffers(self) -> None:
        res = self._run("--card", "/dev/dri/card0", "--frames", "3", "--hold-ms", "0")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("RESULT pass flips=3/3", res.stdout)
        self.assertIn("TEARDOWN accepted connector=DP-1", res.stdout)
        c = self._counters(res.stderr)
        self.assertEqual(c["flip_requests"], 3)
        self.assertEqual(c["flip_events"], 3)
        self.assertEqual(c["dumb_c"], 2)
        self.assertEqual(c["dumb_d"], 2)
        self.assertEqual(c["fb_add"], 2)
        self.assertEqual(c["fb_rm"], 2)
        self.assertEqual(c["mmap"], 2)
        self.assertEqual(c["munmap"], 2)
        self.assertEqual(c["blob_c"], 1)
        self.assertEqual(c["blob_d"], 1)

    def test_missing_flip_event_times_out_and_tears_down(self) -> None:
        # Neither the initial modeset nor a previously consumed flip can satisfy the wait.
        for frame in (1, 2):
            with self.subTest(frame=frame):
                res = self._run("--card", "/dev/dri/card0", "--frames", "3", "--hold-ms", "0",
                                extra_env={"DROP_FLIP_EVENT_AT": str(frame)})
                self.assertEqual(res.returncode, 4, res.stderr)
                self.assertIn(f"RESULT fail reason=flip-timeout-frame={frame}", res.stdout)
                self.assertIn("TEARDOWN accepted connector=DP-1", res.stdout)
                c = self._counters(res.stderr)
                self.assertEqual(c["flip_requests"], frame)
                self.assertEqual(c["flip_events"], frame - 1)
                self.assertEqual(c["commits"], frame + 2)  # modeset, flips and teardown
                self.assertEqual(c["dumb_d"], 2)
                self.assertEqual(c["fb_rm"], 2)
                self.assertEqual(c["munmap"], 2)
                self.assertEqual(c["blob_d"], 1)

    def test_partial_create_dumb_failure_cleans_up_both_buffers(self) -> None:
        res = self._run("--card", "/dev/dri/card0", "--frames", "2", "--hold-ms", "0",
                        extra_env={"FAIL_MAP_DUMB_AT": "2"})
        self.assertEqual(res.returncode, 5)
        self.assertIn("RESULT fail reason=dumb-buffer:", res.stdout)
        c = self._counters(res.stderr)
        self.assertEqual(c["dumb_c"], 2)
        self.assertEqual(c["dumb_d"], 2)
        self.assertEqual(c["fb_add"], 2)
        self.assertEqual(c["fb_rm"], 2)
        self.assertEqual(c["mmap"], 1)
        self.assertEqual(c["munmap"], 1)

    def test_teardown_commit_failure_exits_6_and_still_frees_buffers(self) -> None:
        res = self._run("--card", "/dev/dri/card0", "--frames", "2", "--hold-ms", "0",
                        extra_env={"FAIL_TEARDOWN_COMMIT": "1"})
        self.assertEqual(res.returncode, 6)
        self.assertIn("TEARDOWN failed connector=DP-1", res.stdout)
        c = self._counters(res.stderr)
        self.assertEqual(c["dumb_d"], 2)
        self.assertEqual(c["fb_rm"], 2)
        self.assertEqual(c["munmap"], 2)
        self.assertEqual(c["blob_d"], 1)

    def test_sigterm_during_poll_exits_7_and_tears_down_cleanly(self) -> None:
        env = dict(os.environ)
        env["BLOCK_POLL"] = "1"
        with subprocess.Popen(
            [str(self.exe), "--card", "/dev/dri/card0", "--frames", "3", "--hold-ms", "0"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        ) as proc:
            assert proc.stderr is not None
            ready = proc.stderr.readline()
            self.assertEqual(ready.strip(), "POLL_BLOCKING")
            time.sleep(0.05)
            t0 = time.monotonic()
            proc.send_signal(signal.SIGTERM)
            stdout, stderr_rest = proc.communicate(timeout=5)
            elapsed = time.monotonic() - t0
            rc = proc.returncode
        self.assertLess(elapsed, 1.5, f"SIGTERM did not interrupt poll promptly ({elapsed:.2f}s)")
        self.assertEqual(rc, 7, stdout + stderr_rest)
        self.assertIn("RESULT fail reason=interrupted after 0 flips", stdout)
        self.assertIn("TEARDOWN accepted connector=DP-1", stdout)
        c = self._counters(stderr_rest)
        self.assertEqual(c["dumb_d"], 2)
        self.assertEqual(c["fb_rm"], 2)
        self.assertEqual(c["munmap"], 2)
        self.assertEqual(c["blob_d"], 1)


if __name__ == "__main__":
    unittest.main()
