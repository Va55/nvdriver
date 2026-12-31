/* SPDX-License-Identifier: MIT */
/* kms-scanout - minimal libdrm atomic modeset + page-flip harness.
 *
 * Stage 1 of the nvidia_rs scanout test: proves that the DRM device really
 * scans out pixels through the KMS path. The helper is deliberately kept
 * read-only in --list mode so it can be run against the live stock driver.
 *
 * Exit codes:
 *   0  modeset and all requested flips completed
 *   2  no usable connector or mode
 *   3  atomic commit rejected
 *   4  page-flip event timed out
 *   5  setup error (card, dumb buffer, framebuffer, plane lookup, bad options)
 *   6  the test pattern could not be taken off the CRTC again
 *   7  interrupted by a signal after the pattern reached the CRTC
 *
 * A connector is classified physical only when it has a non-empty EDID, and
 * virtual when its DRM type is VIRTUAL. Anything else is unknown: the driver's
 * headless fallback is typed as DP, so type alone cannot separate it from a
 * real output. "TEARDOWN accepted" means the kernel accepted the disable
 * request, not that the driver proved the head was handed off.
 */
#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#include <xf86drm.h>
#include <xf86drmMode.h>

#define DEFAULT_FRAMES 120
#define DEFAULT_HOLD_MS 3000
#define FLIP_TIMEOUT_MS 500

static const char *progname = "kms-scanout";

struct options {
    const char *card;
    const char *connector;
    int frames;
    int hold_ms;
    int list;
    int status;
};

static void usage(FILE *out)
{
    fprintf(out,
            "Usage: %s --card /dev/dri/card0 [options]\n"
            "\n"
            "  --card PATH        DRM device (default /dev/dri/card0)\n"
            "  --connector NAME   connector to drive, e.g. HDMI-A-1\n"
            "  --frames N         page flips to perform (default %d)\n"
            "  --hold-ms N        keep the last frame on screen (default %d)\n"
            "  --list             print connectors and modes, do not touch state\n"
            "  --status           print current CRTC state, do not touch state\n"
            "  -h, --help         this text\n",
            progname, DEFAULT_FRAMES, DEFAULT_HOLD_MS);
}

static int fail(int code, const char *fmt, ...)
{
    va_list ap;

    fputs("RESULT fail reason=", stdout);
    va_start(ap, fmt);
    vfprintf(stdout, fmt, ap);
    va_end(ap);
    fputc('\n', stdout);
    fflush(stdout);
    return code;
}

static const char *connector_type_name(const drmModeConnector *conn)
{
    const char *type = drmModeGetConnectorTypeName(conn->connector_type);

    return type ? type : "Unknown";
}

enum connector_class {
    CONNECTOR_CLASS_UNKNOWN = 0,
    CONNECTOR_CLASS_PHYSICAL,
    CONNECTOR_CLASS_VIRTUAL,
};

static uint32_t prop_value(int fd, uint32_t obj, uint32_t obj_type,
                           const char *name, int *found);

/* EDID is the only userspace evidence that separates a real output from the
 * driver's headless fallback, which is typed as DP. Return 1 for a non-empty
 * EDID blob, 0 for no EDID, and -1 when the blob exists but cannot be read. */
static int connector_has_edid(int fd, uint32_t connector_id)
{
    drmModePropertyBlobPtr blob;
    uint32_t blob_id;
    int found = 0;
    int has_edid = 0;

    blob_id = prop_value(fd, connector_id, DRM_MODE_OBJECT_CONNECTOR,
                         "EDID", &found);
    if (!found || blob_id == 0)
        return 0;
    blob = drmModeGetPropertyBlob(fd, blob_id);
    if (!blob)
        return -1;
    if (blob->length > 0)
        has_edid = 1;
    drmModeFreePropertyBlob(blob);
    return has_edid;
}

/* Flipping to a fabricated connector exercises the KMS path but never reaches
 * a display engine, so it must not be reported as scanout evidence. A
 * connector without EDID and without the VIRTUAL type is not provably
 * physical either: report it as unknown instead of guessing. */
static int connector_class(int fd, const drmModeConnector *conn)
{
    int has_edid;

    if (conn->connector_type == DRM_MODE_CONNECTOR_VIRTUAL)
        return CONNECTOR_CLASS_VIRTUAL;
    has_edid = connector_has_edid(fd, conn->connector_id);
    if (has_edid < 0)
        return CONNECTOR_CLASS_UNKNOWN;
    return has_edid ? CONNECTOR_CLASS_PHYSICAL : CONNECTOR_CLASS_UNKNOWN;
}

static const char *connector_class_name(int cls)
{
    switch (cls) {
    case CONNECTOR_CLASS_PHYSICAL: return "physical";
    case CONNECTOR_CLASS_VIRTUAL: return "virtual";
    default: return "unknown";
    }
}

static const char *connector_name(char *buf, size_t len,
                                  const drmModeConnector *conn)
{
    snprintf(buf, len, "%s-%u", connector_type_name(conn),
             conn->connector_type_id);
    return buf;
}

static const char *connection_name(drmModeConnection c)
{
    switch (c) {
    case DRM_MODE_CONNECTED: return "connected";
    case DRM_MODE_DISCONNECTED: return "disconnected";
    case DRM_MODE_UNKNOWNCONNECTION: return "unknown";
    }
    return "unknown";
}

static const char *mode_name(drmModeModeInfo *m)
{
    if (m->type & DRM_MODE_TYPE_PREFERRED)
        return "preferred";
    if (m->type & DRM_MODE_TYPE_BUILTIN)
        return "builtin";
    if (m->type & DRM_MODE_TYPE_DRIVER)
        return "driver";
    return "";
}

static uint32_t prop_id(int fd, uint32_t obj, uint32_t obj_type,
                        const char *name)
{
    drmModeObjectProperties *props;
    uint32_t id = 0;

    props = drmModeObjectGetProperties(fd, obj, obj_type);
    if (!props)
        return 0;
    for (uint32_t i = 0; i < props->count_props && !id; i++) {
        drmModePropertyRes *prop = drmModeGetProperty(fd, props->props[i]);

        if (!prop)
            continue;
        if (strcmp(prop->name, name) == 0)
            id = prop->prop_id;
        drmModeFreeProperty(prop);
    }
    drmModeFreeObjectProperties(props);
    return id;
}

static uint32_t prop_value(int fd, uint32_t obj, uint32_t obj_type,
                           const char *name, int *found)
{
    drmModeObjectProperties *props;

    *found = 0;
    props = drmModeObjectGetProperties(fd, obj, obj_type);
    if (!props)
        return 0;
    for (uint32_t i = 0; i < props->count_props; i++) {
        drmModePropertyRes *prop = drmModeGetProperty(fd, props->props[i]);

        if (!prop)
            continue;
        if (strcmp(prop->name, name) == 0) {
            uint64_t value = props->prop_values[i];

            *found = 1;
            drmModeFreeProperty(prop);
            drmModeFreeObjectProperties(props);
            return (uint32_t)value;
        }
        drmModeFreeProperty(prop);
    }
    drmModeFreeObjectProperties(props);
    return 0;
}

static uint32_t pick_primary_plane(int fd, int crtc_index)
{
    drmModePlaneRes *res;
    uint32_t chosen = 0;

    if (crtc_index < 0 || crtc_index >= 32)
        return 0;
    res = drmModeGetPlaneResources(fd);
    if (!res)
        return 0;
    for (uint32_t i = 0; i < res->count_planes && !chosen; i++) {
        drmModePlane *plane = drmModeGetPlane(fd, res->planes[i]);
        int found = 0;
        uint32_t type;

        if (!plane)
            continue;
        if (!(plane->possible_crtcs & (1u << crtc_index))) {
            drmModeFreePlane(plane);
            continue;
        }
        type = prop_value(fd, plane->plane_id, DRM_MODE_OBJECT_PLANE,
                          "type", &found);
        if (found && type == DRM_PLANE_TYPE_PRIMARY)
            chosen = plane->plane_id;
        drmModeFreePlane(plane);
    }
    drmModeFreePlaneResources(res);
    return chosen;
}

static int find_crtc_index(const drmModeRes *res, uint32_t crtc_id)
{
    for (int i = 0; i < res->count_crtcs; i++)
        if (res->crtcs[i] == crtc_id)
            return i;
    return -1;
}

static void paint(uint32_t *map, uint32_t pitch, uint32_t w, uint32_t h,
                  int frame)
{
    static const uint32_t bars[8] = {
        0xffffff, 0xffff00, 0x00ffff, 0x00ff00,
        0xff00ff, 0xff0000, 0x0000ff, 0x000000,
    };
    uint32_t bar_w = w / 8 ? w / 8 : 1;
    uint32_t block_w = w / 12 ? w / 12 : 1;
    uint32_t block_x = ((uint32_t)frame * 17u) % (w - block_w + 1);
    uint32_t block_y = h - (h / 8 ? h / 8 : 1);

    for (uint32_t y = 0; y < h; y++) {
        uint32_t *row = (uint32_t *)((char *)map + (size_t)y * pitch);

        for (uint32_t x = 0; x < w; x++)
            row[x] = bars[(x / bar_w) % 8];
    }
    for (uint32_t y = block_y; y < h; y++) {
        uint32_t *row = (uint32_t *)((char *)map + (size_t)y * pitch);

        for (uint32_t x = block_x; x < block_x + block_w; x++)
            row[x] = 0xffffffff;
    }
}

struct dumb_fb {
    uint32_t handle;
    uint32_t fb_id;
    uint32_t pitch;
    uint64_t size;
    uint32_t *map;
};

static void destroy_dumb(int fd, struct dumb_fb *fb)
{
    int saved_errno = errno;

    if (fb->map && fb->size) {
        munmap(fb->map, fb->size);
        fb->map = NULL;
    }
    if (fb->fb_id) {
        drmModeRmFB(fd, fb->fb_id);
        fb->fb_id = 0;
    }
    if (fb->handle) {
        struct drm_mode_destroy_dumb dreq;

        memset(&dreq, 0, sizeof(dreq));
        dreq.handle = fb->handle;
        (void)ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &dreq);
        fb->handle = 0;
    }
    fb->pitch = 0;
    fb->size = 0;
    errno = saved_errno;
}

static int create_dumb(int fd, uint32_t w, uint32_t h, struct dumb_fb *out)
{
    struct drm_mode_create_dumb creq;
    struct drm_mode_map_dumb mreq;

    memset(out, 0, sizeof(*out));
    memset(&creq, 0, sizeof(creq));
    creq.width = w;
    creq.height = h;
    creq.bpp = 32;
    if (ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &creq) < 0)
        return -1;

    out->handle = creq.handle;
    out->pitch = creq.pitch;
    out->size = creq.size;

    if (drmModeAddFB(fd, w, h, 24, 32, creq.pitch, creq.handle, &out->fb_id)) {
        destroy_dumb(fd, out);
        return -1;
    }

    memset(&mreq, 0, sizeof(mreq));
    mreq.handle = creq.handle;
    if (ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mreq) < 0) {
        destroy_dumb(fd, out);
        return -1;
    }

    out->map = mmap(NULL, creq.size, PROT_READ | PROT_WRITE, MAP_SHARED,
                    fd, mreq.offset);
    if (out->map == MAP_FAILED) {
        out->map = NULL;
        destroy_dumb(fd, out);
        return -1;
    }
    memset(out->map, 0, creq.size);
    return 0;
}

static volatile sig_atomic_t flip_done;

/* SIGINT/SIGTERM/SIGHUP must not kill the process while the test pattern owns
 * the CRTC: the teardown below only runs on the way out through `out:`. The
 * handler therefore only raises a flag that the flip and hold loops poll. */
static volatile sig_atomic_t stop_requested;

static void stop_handler(int sig)
{
    (void)sig;
    stop_requested = 1;
}

static void flip_handler(int fd, unsigned int seq, unsigned int sec,
                         unsigned int usec, void *data)
{
    (void)fd;
    (void)seq;
    (void)sec;
    (void)usec;
    (void)data;
    flip_done = 1;
}

static int wait_flip(int fd)
{
    struct pollfd pfd = {.fd = fd, .events = POLLIN};
    drmEventContext ctx;

    flip_done = 0;
    if (poll(&pfd, 1, FLIP_TIMEOUT_MS) <= 0)
        return -1;
    memset(&ctx, 0, sizeof(ctx));
    ctx.version = 2;
    ctx.page_flip_handler = flip_handler;
    if (drmHandleEvent(fd, &ctx) < 0)
        return -1;
    return flip_done ? 0 : -1;
}

static int str_to_int(const char *s, int *out)
{
    char *end = NULL;
    long v = strtol(s, &end, 10);

    if (!s[0] || !end || *end || v < 0 || v > 1000000)
        return -1;
    *out = (int)v;
    return 0;
}

int main(int argc, char **argv)
{
    struct options opt = {
        .card = "/dev/dri/card0",
        .frames = DEFAULT_FRAMES,
        .hold_ms = DEFAULT_HOLD_MS,
    };
    drmModeRes *res = NULL;
    drmModeConnector *conn = NULL;
    drmModeEncoder *enc = NULL;
    drmModeModeInfo mode;
    struct dumb_fb fbs[2] = {{0}, {0}};
    uint32_t crtc_id, plane_id, conn_id;
    uint32_t conn_crtc_prop, crtc_mode_prop, crtc_active_prop;
    uint32_t plane_crtc_prop, plane_fb_prop, plane_src_x, plane_src_y;
    uint32_t plane_src_w, plane_src_h, plane_crtc_x, plane_crtc_y;
    uint32_t plane_crtc_w, plane_crtc_h;
    uint32_t blob_id = 0, w, h;
    int fd = -1, crtc_index, rc = 0, ok = 0;
    int did_modeset = 0;
    int conn_class;
    int frame;
    char name[64];
    struct timespec t0, t1;
    struct sigaction sa;

    progname = argv[0];
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--card") && i + 1 < argc) {
            opt.card = argv[++i];
        } else if (!strcmp(argv[i], "--connector") && i + 1 < argc) {
            opt.connector = argv[++i];
        } else if (!strcmp(argv[i], "--frames") && i + 1 < argc) {
            if (str_to_int(argv[++i], &opt.frames) || opt.frames <= 0)
                return fail(5, "bad-frames");
        } else if (!strcmp(argv[i], "--hold-ms") && i + 1 < argc) {
            if (str_to_int(argv[++i], &opt.hold_ms))
                return fail(5, "bad-hold-ms");
        } else if (!strcmp(argv[i], "--list")) {
            opt.list = 1;
        } else if (!strcmp(argv[i], "--status")) {
            opt.status = 1;
        } else if (!strcmp(argv[i], "-h") || !strcmp(argv[i], "--help")) {
            usage(stdout);
            return 0;
        } else {
            usage(stderr);
            return 5;
        }
    }

    /* Installed before the modeset without SA_RESTART so blocking syscalls
     * return EINTR and unwind through the teardown instead of dropping the
     * pattern on the CRTC. */
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = stop_handler;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGHUP, &sa, NULL);

    fd = open(opt.card, O_RDWR | O_CLOEXEC);
    if (fd < 0)
        return fail(5, "open-card:%s", strerror(errno));
    if (drmSetClientCap(fd, DRM_CLIENT_CAP_ATOMIC, 1) != 0) {
        if (!opt.list && !opt.status) {
            rc = fail(5, "atomic-cap:%s", strerror(errno));
            goto out;
        }
    }
    if (drmSetClientCap(fd, DRM_CLIENT_CAP_UNIVERSAL_PLANES, 1) != 0) {
        if (!opt.list && !opt.status) {
            rc = fail(5, "universal-planes-cap:%s", strerror(errno));
            goto out;
        }
    }

    res = drmModeGetResources(fd);
    if (!res) {
        rc = fail(5, "get-resources:%s", strerror(errno));
        goto out;
    }

    if (opt.list) {
        for (int i = 0; i < res->count_connectors; i++) {
            drmModeConnector *c = drmModeGetConnector(fd, res->connectors[i]);

            if (!c)
                continue;
            connector_name(name, sizeof(name), c);
            printf("CONNECTOR %s %s modes=%d type=%s class=%s\n", name,
                   connection_name(c->connection), c->count_modes,
                   connector_type_name(c), connector_class_name(
                       connector_class(fd, c)));
            for (int m = 0; m < c->count_modes; m++)
                printf("MODE %ux%u@%u connector=%s %s\n", c->modes[m].hdisplay,
                       c->modes[m].vdisplay, c->modes[m].vrefresh, name,
                       mode_name(&c->modes[m]));
            drmModeFreeConnector(c);
        }
        goto out;
    }

    if (opt.status) {
        int active = 0;

        for (int i = 0; i < res->count_crtcs; i++) {
            drmModeCrtc *crtc = drmModeGetCrtc(fd, res->crtcs[i]);
            int on;

            if (!crtc)
                continue;
            on = crtc->mode_valid && crtc->buffer_id != 0;
            if (on) {
                /* DPMS off can retain both the mode and the primary framebuffer. */
                int found;
                uint32_t is_active = prop_value(fd, crtc->crtc_id, DRM_MODE_OBJECT_CRTC,
                                                "ACTIVE", &found);

                if (found && !is_active)
                    on = 0;
            }
            if (on)
                active++;
            printf("CRTC %u active=%d fb=%u mode=%ux%u@%u\n", crtc->crtc_id,
                   on ? 1 : 0, crtc->buffer_id,
                   crtc->mode_valid ? crtc->mode.hdisplay : 0,
                   crtc->mode_valid ? crtc->mode.vdisplay : 0,
                   crtc->mode_valid ? crtc->mode.vrefresh : 0);
            drmModeFreeCrtc(crtc);
        }
        printf("RESULT status active_crtcs=%d\n", active);
        rc = active > 0 ? 0 : 4;
        goto out;
    }

    for (int i = 0; i < res->count_connectors && !conn; i++) {
        drmModeConnector *c = drmModeGetConnector(fd, res->connectors[i]);

        if (!c)
            continue;
        connector_name(name, sizeof(name), c);
        if (opt.connector) {
            if (!strcmp(name, opt.connector))
                conn = c;
            else
                drmModeFreeConnector(c);
        } else if (c->connection == DRM_MODE_CONNECTED && c->count_modes > 0) {
            conn = c;
        } else {
            drmModeFreeConnector(c);
        }
    }
    if (!conn) {
        rc = fail(2, "connector-not-found");
        goto out;
    }

    conn_id = conn->connector_id;
    connector_name(name, sizeof(name), conn);
    if (conn->count_modes < 1) {
        rc = fail(2, "connector-has-no-modes");
        goto out;
    }

    mode = conn->modes[0];
    for (int m = 0; m < conn->count_modes; m++) {
        if (conn->modes[m].type & DRM_MODE_TYPE_PREFERRED) {
            mode = conn->modes[m];
            break;
        }
    }
    w = mode.hdisplay;
    h = mode.vdisplay;
    conn_class = connector_class(fd, conn);
    printf("CONNECTOR %s %s modes=%d type=%s class=%s\n", name,
           connection_name(conn->connection), conn->count_modes,
           connector_type_name(conn), connector_class_name(conn_class));
    printf("MODE %ux%u@%u connector=%s %s\n", mode.hdisplay, mode.vdisplay,
           mode.vrefresh, name, mode_name(&mode));

    if (conn->encoder_id)
        enc = drmModeGetEncoder(fd, conn->encoder_id);
    if (!enc) {
        for (int i = 0; i < conn->count_encoders && !enc; i++)
            enc = drmModeGetEncoder(fd, conn->encoders[i]);
    }
    if (!enc) {
        rc = fail(2, "no-encoder");
        goto out;
    }

    crtc_id = enc->crtc_id;
    if (!crtc_id) {
        for (int i = 0; i < res->count_crtcs && i < 32; i++) {
            if (enc->possible_crtcs & (1u << i)) {
                crtc_id = res->crtcs[i];
                break;
            }
        }
    }
    crtc_index = find_crtc_index(res, crtc_id);
    if (!crtc_id || crtc_index < 0) {
        rc = fail(2, "no-crtc");
        goto out;
    }

    plane_id = pick_primary_plane(fd, crtc_index);
    if (!plane_id) {
        rc = fail(5, "no-primary-plane");
        goto out;
    }

    conn_crtc_prop = prop_id(fd, conn_id, DRM_MODE_OBJECT_CONNECTOR, "CRTC_ID");
    crtc_mode_prop = prop_id(fd, crtc_id, DRM_MODE_OBJECT_CRTC, "MODE_ID");
    crtc_active_prop = prop_id(fd, crtc_id, DRM_MODE_OBJECT_CRTC, "ACTIVE");
    plane_crtc_prop = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "CRTC_ID");
    plane_fb_prop = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "FB_ID");
    plane_src_x = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "SRC_X");
    plane_src_y = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "SRC_Y");
    plane_src_w = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "SRC_W");
    plane_src_h = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "SRC_H");
    plane_crtc_x = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "CRTC_X");
    plane_crtc_y = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "CRTC_Y");
    plane_crtc_w = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "CRTC_W");
    plane_crtc_h = prop_id(fd, plane_id, DRM_MODE_OBJECT_PLANE, "CRTC_H");

    if (!conn_crtc_prop || !crtc_mode_prop || !crtc_active_prop ||
        !plane_crtc_prop || !plane_fb_prop || !plane_src_x || !plane_src_y ||
        !plane_src_w || !plane_src_h || !plane_crtc_x || !plane_crtc_y ||
        !plane_crtc_w || !plane_crtc_h) {
        rc = fail(5, "missing-atomic-property");
        goto out;
    }

    if (create_dumb(fd, w, h, &fbs[0]) || create_dumb(fd, w, h, &fbs[1])) {
        rc = fail(5, "dumb-buffer:%s", strerror(errno));
        goto out;
    }

    for (frame = 0; frame < 2; frame++)
        paint(fbs[frame].map, fbs[frame].pitch, w, h, frame);

    if (drmModeCreatePropertyBlob(fd, &mode, sizeof(mode), &blob_id)) {
        rc = fail(5, "mode-blob:%s", strerror(errno));
        goto out;
    }

    {
        drmModeAtomicReq *req = drmModeAtomicAlloc();

        if (!req ||
            drmModeAtomicAddProperty(req, conn_id, conn_crtc_prop, crtc_id) < 0 ||
            drmModeAtomicAddProperty(req, crtc_id, crtc_mode_prop, blob_id) < 0 ||
            drmModeAtomicAddProperty(req, crtc_id, crtc_active_prop, 1) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_crtc_prop, crtc_id) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_fb_prop, fbs[0].fb_id) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_src_x, 0) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_src_y, 0) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_src_w, (uint64_t)w << 16) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_src_h, (uint64_t)h << 16) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_crtc_x, 0) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_crtc_y, 0) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_crtc_w, w) < 0 ||
            drmModeAtomicAddProperty(req, plane_id, plane_crtc_h, h) < 0) {
            drmModeAtomicFree(req);
            rc = fail(5, "atomic-request-build");
            goto out;
        }
        if (drmModeAtomicCommit(fd, req, DRM_MODE_ATOMIC_ALLOW_MODESET, NULL)) {
            drmModeAtomicFree(req);
            rc = fail(3, "modeset:%s", strerror(errno));
            goto out;
        }
        drmModeAtomicFree(req);
        did_modeset = 1;
    }

    clock_gettime(CLOCK_MONOTONIC, &t0);
    for (frame = 1; frame <= opt.frames; frame++) {
        drmModeAtomicReq *req = drmModeAtomicAlloc();
        struct dumb_fb *next = &fbs[frame & 1];

        paint(next->map, next->pitch, w, h, frame);
        if (stop_requested) {
            drmModeAtomicFree(req);
            rc = fail(7, "interrupted after %d flips", ok);
            goto out;
        }
        if (!req ||
            drmModeAtomicAddProperty(req, plane_id, plane_fb_prop,
                                     next->fb_id) < 0) {
            drmModeAtomicFree(req);
            rc = fail(5, "flip-request-build");
            goto out;
        }
        if (drmModeAtomicCommit(fd, req,
                                DRM_MODE_ATOMIC_NONBLOCK |
                                DRM_MODE_PAGE_FLIP_EVENT, NULL)) {
            drmModeAtomicFree(req);
            rc = fail(3, "flip-commit:%s", strerror(errno));
            goto out;
        }
        drmModeAtomicFree(req);
        if (wait_flip(fd)) {
            if (stop_requested)
                rc = fail(7, "interrupted after %d flips", ok);
            else
                rc = fail(4, "flip-timeout-frame=%d", frame);
            goto out;
        }
        ok++;
    }
    clock_gettime(CLOCK_MONOTONIC, &t1);

    /* Sleep in slices so a signal during the hold still reaches the teardown;
     * a plain usleep would keep the pattern on the CRTC for the whole hold. */
    if (opt.hold_ms > 0) {
        int held = 0;

        while (!stop_requested && held < opt.hold_ms) {
            usleep(50000);
            held += 50;
        }
    }

    {
        double secs = (double)(t1.tv_sec - t0.tv_sec) +
                      (double)(t1.tv_nsec - t0.tv_nsec) / 1e9;

        if (stop_requested) {
            rc = fail(7, "interrupted after %d flips", ok);
        } else {
            printf("RESULT pass flips=%d/%d fps=%.1f connector=%s %ux%u@%u class=%s\n",
                   ok, opt.frames, secs > 0.0 ? (double)ok / secs : 0.0, name,
                   mode.hdisplay, mode.vdisplay, mode.vrefresh,
                   connector_class_name(conn_class));
        }
    }

out:
    /* Never leave our test pattern owning the CRTC: Stage 1 exits before KWin
     * starts, and a stale active CRTC would fake scanout evidence. */
    if (did_modeset) {
        drmModeAtomicReq *req = drmModeAtomicAlloc();
        int built = -1;

        if (req) {
            /* Tear the picture down in the state order the kernel validates:
             * detach the plane, then clear the active flag and the mode, then
             * drop the connector's CRTC. Clearing only FB_ID and ACTIVE is
             * rejected with EINVAL, because an active CRTC must name a mode. */
            built = drmModeAtomicAddProperty(req, plane_id, plane_crtc_prop, 0);
            if (built >= 0)
                built = drmModeAtomicAddProperty(req, plane_id, plane_fb_prop, 0);
            if (built >= 0)
                built = drmModeAtomicAddProperty(req, crtc_id, crtc_active_prop, 0);
            if (built >= 0)
                built = drmModeAtomicAddProperty(req, crtc_id, crtc_mode_prop, 0);
            if (built >= 0)
                built = drmModeAtomicAddProperty(req, conn_id, conn_crtc_prop, 0);
        }
        if (!req || built < 0) {
            /* Leaving the test pattern on the CRTC is a failed run, not a
             * cosmetic detail: a later KWin start would inherit a scanout this
             * helper owns, and the reported pass would hide it. */
            fputs("disable commit failed: no atomic request to clear the CRTC\n",
                  stderr);
            printf("TEARDOWN failed connector=%s\n", name);
            if (rc == 0)
                rc = 6;
        } else if (drmModeAtomicCommit(fd, req, DRM_MODE_ATOMIC_ALLOW_MODESET, NULL)) {
            int err = errno;

            fprintf(stderr, "disable commit failed: %s\n", strerror(err));
            printf("TEARDOWN failed connector=%s\n", name);
            if (rc == 0)
                rc = 6;
        } else {
            /* The ioctl succeeded, which means the kernel accepted the request.
             * It is not proof that the driver handed the head off: the void
             * atomic_disable callback can exhaust its retries and only emit a
             * rate-limited warning, which may be suppressed. Say "accepted". */
            printf("TEARDOWN accepted connector=%s\n", name);
        }
        drmModeAtomicFree(req);
    }
    if (blob_id)
        drmModeDestroyPropertyBlob(fd, blob_id);
    if (fd >= 0) {
        destroy_dumb(fd, &fbs[0]);
        destroy_dumb(fd, &fbs[1]);
    }
    if (enc)
        drmModeFreeEncoder(enc);
    if (conn)
        drmModeFreeConnector(conn);
    if (res)
        drmModeFreeResources(res);
    if (fd >= 0)
        close(fd);
    return rc;
}
