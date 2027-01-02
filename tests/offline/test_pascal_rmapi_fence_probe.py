#!/usr/bin/env python3
"""Offline unit tests for tools/pascal_rmapi_fence_probe.c."""

from __future__ import annotations

import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

REPO = pathlib.Path(__file__).resolve().parents[2]
TOOL_SRC = REPO / "tools" / "pascal_rmapi_fence_probe.c"

STUB_C = r"""
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define ESC(n,s) _IOC(_IOC_READ|_IOC_WRITE,'F',(n),(s))

struct alloc { uint32_t root,parent,object,klass; uint64_t params,rights; uint32_t size,flags,status,pad; };
struct ctrl { uint32_t client,object,cmd,flags; uint64_t params; uint32_t size,status; };
struct freereq { uint32_t root,parent,object,status; };
struct mapreq { uint32_t client,device,memory,pad; uint64_t offset,length,address; uint32_t status,flags; int32_t fd; uint32_t pad2; };
struct card { uint8_t valid,pad[3]; uint32_t domain; uint8_t bus,slot,function,pad2; uint16_t vendor,device; uint32_t gpu_id; uint16_t irq,pad3; uint64_t reg,reg_size,fb,fb_size; uint32_t minor; uint8_t name[10],pad4[2]; };
struct version { uint32_t cmd,reply; char text[64]; };

enum {
    FD_CTL = 900,
    FD_GPU = 901,
    FD_MAP = 902,
    FD_USERD = 903,
};

static uint8_t g_cpu_page[4096];
static uint8_t g_userd_page[4096];

static int g_open_ctl = 0;
static int g_open_gpu = 0;
static int g_open_map = 0;
static int g_open_userd = 0;
static int g_close_ctl = 0;
static int g_close_gpu = 0;
static int g_close_map = 0;
static int g_close_userd = 0;
static int g_mmap_calls = 0;
static int g_munmap_calls = 0;
static int g_munmap_cpu_calls = 0;
static int g_munmap_userd_calls = 0;
static int g_free_root_calls = 0;
static int g_free_root_handles_ok = 0;
static int g_unexpected_nvidia_opens = 0;
static int g_fence_page_ok = 0;
static int g_atexit_registered = 0;

static const char *scenario(void) {
    const char *s = getenv("SCENARIO");
    return s ? s : "ok";
}

static uint32_t rd32(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static void wr32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xffu);
    p[1] = (uint8_t)((v >> 8) & 0xffu);
    p[2] = (uint8_t)((v >> 16) & 0xffu);
    p[3] = (uint8_t)((v >> 24) & 0xffu);
}

static void report_state(void) {
    const char *path = getenv("STATE_FILE");
    if (!path) return;
    FILE *f = fopen(path, "w");
    if (!f) return;
    fprintf(
        f,
        "{\"open_ctl\":%d,\"open_gpu\":%d,\"open_map\":%d,\"open_userd\":%d,"
        "\"close_ctl\":%d,\"close_gpu\":%d,\"close_map\":%d,\"close_userd\":%d,"
        "\"mmap_calls\":%d,\"munmap_calls\":%d,"
        "\"munmap_cpu_calls\":%d,\"munmap_userd_calls\":%d,"
        "\"free_root_calls\":%d,\"free_root_handles_ok\":%d,"
        "\"unexpected_nvidia_opens\":%d,\"fence_page_ok\":%d}\n",
        g_open_ctl, g_open_gpu, g_open_map, g_open_userd,
        g_close_ctl, g_close_gpu, g_close_map, g_close_userd,
        g_mmap_calls, g_munmap_calls,
        g_munmap_cpu_calls, g_munmap_userd_calls,
        g_free_root_calls, g_free_root_handles_ok,
        g_unexpected_nvidia_opens, g_fence_page_ok
    );
    fclose(f);
}

static void ensure_atexit(void) {
    if (!g_atexit_registered) {
        g_atexit_registered = 1;
        atexit(report_state);
    }
}

int __real_open(const char *path, int flags, ...);
int __real_close(int fd);
int __real_ioctl(int fd, unsigned long req, ...);
void *__real_mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off);
int __real_munmap(void *addr, size_t len);

int __wrap_open(const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    if (path && strcmp(path, "/dev/nvidia-rs-rmapi-ctl") == 0) {
        ensure_atexit();
        if (g_open_ctl == 0) {
            g_open_ctl++;
            return FD_CTL;
        }
        g_open_map++;
        return FD_MAP;
    }
    if (path && strcmp(path, "/dev/nvidia-rs-rmapi-gpu2") == 0) {
        ensure_atexit();
        if (g_open_gpu == 0) {
            g_open_gpu++;
            return FD_GPU;
        }
        g_open_userd++;
        return FD_USERD;
    }
    if (path && strncmp(path, "/dev/nvidia", 11) == 0) {
        ensure_atexit();
        g_unexpected_nvidia_opens++;
        errno = ENOENT;
        return -1;
    }
    return __real_open(path, flags, mode);
}

int __wrap_close(int fd) {
    if (fd == FD_CTL) { g_close_ctl++; return 0; }
    if (fd == FD_GPU) { g_close_gpu++; return 0; }
    if (fd == FD_MAP) { g_close_map++; return 0; }
    if (fd == FD_USERD) { g_close_userd++; return 0; }
    return __real_close(fd);
}

void *__wrap_mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off) {
    if (fd == FD_MAP) {
        g_mmap_calls++;
        memset(g_cpu_page, 0xaa, sizeof(g_cpu_page));
        return g_cpu_page;
    }
    if (fd == FD_USERD) {
        g_mmap_calls++;
        memset(g_userd_page, 0, sizeof(g_userd_page));
        /* Displacement 0x400: gp_get at +0x88, gp_put at +0x8c */
        wr32(g_userd_page + 0x400 + 0x88, 7u);
        wr32(g_userd_page + 0x400 + 0x8c, 11u);
        return g_userd_page;
    }
    return __real_mmap(addr, len, prot, flags, fd, off);
}

int __wrap_munmap(void *addr, size_t len) {
    if (addr == g_cpu_page) {
        g_munmap_calls++;
        g_munmap_cpu_calls++;
        if (rd32(g_cpu_page) == 0x200100u &&
            rd32(g_cpu_page + 4) == 0x2200u &&
            rd32(g_cpu_page + 0x100) == 0x20018000u &&
            rd32(g_cpu_page + 0x114) == 0x17u &&
            rd32(g_cpu_page + 0x11c) == 0x0cu) {
            g_fence_page_ok = 1;
        }
        return 0;
    }
    if (addr == g_userd_page) {
        g_munmap_calls++;
        g_munmap_userd_calls++;
        return 0;
    }
    return __real_munmap(addr, len);
}

int __wrap_ioctl(int fd, unsigned long req, ...) {
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);

    if (fd != FD_CTL) {
        return __real_ioctl(fd, req, arg);
    }

    if (req == ESC(0xd2, sizeof(struct version))) {
        struct version *v = (struct version *)arg;
        if (strcmp(v->text, "580.178.04") == 0) v->reply = 1;
        return 0;
    }
    if (req == ESC(0xc8, 32 * sizeof(struct card))) {
        struct card *cards = (struct card *)arg;
        cards[0].valid = 1;
        cards[0].domain = 0x0000;
        cards[0].bus = 0x05;
        cards[0].slot = 0x00;
        cards[0].function = 0;
        cards[0].vendor = 0x10de;
        cards[0].device = 0x15f8;
        cards[0].gpu_id = 0x12345678u;
        cards[0].minor = 2;
        return 0;
    }
    if (req == ESC(0x2b, sizeof(struct alloc))) {
        struct alloc *a = (struct alloc *)arg;
        a->status = 0;
        if (a->root == 0 && a->klass == 0) {
            a->object = strcmp(scenario(), "root_zero_handle") == 0 ? 0u : 0xc1d00001u;
            a->klass = strcmp(scenario(), "root_wrong_klass") == 0 ? 0x42u : 0x41u;
        }
        return 0;
    }
    if (req == ESC(0x2a, sizeof(struct ctrl))) {
        struct ctrl *c = (struct ctrl *)arg;
        c->status = 0;
        if (c->cmd == 0x20800142u) {
            *(uint32_t *)(uintptr_t)c->params = 0x12345678u;
        } else if (c->cmd == 0x20801701u) {
            uint32_t *arch = (uint32_t *)(uintptr_t)c->params;
            arch[0] = 0x130u;
            arch[1] = 0u;
        } else if (c->cmd == 0x906f0101u) {
            uint32_t *ce = (uint32_t *)(uintptr_t)c->params;
            ce[2] = 0xc0b5u;
            ce[3] = 9u;
        }
        return 0;
    }
    if (req == ESC(0x4e, sizeof(struct mapreq))) {
        struct mapreq *m = (struct mapreq *)arg;
        m->status = 0;
        if (m->fd == FD_MAP) {
            m->address = 0x20000000ull;
        } else if (m->fd == FD_USERD) {
            m->address = strcmp(scenario(), "bad_userd_alignment") == 0
                ? 0x10000100ull
                : 0x10000400ull;
        }
        return 0;
    }
    if (req == ESC(0x29, sizeof(struct freereq))) {
        struct freereq *f = (struct freereq *)arg;
        g_free_root_calls++;
        if (f->root == 0xc1d00001u && f->parent == 0u && f->object == 0xc1d00001u) {
            g_free_root_handles_ok = 1;
        }
        f->status = strcmp(scenario(), "free_root_fails") == 0 ? 0x56u : 0u;
        return 0;
    }
    errno = EINVAL;
    return -1;
}
"""


@unittest.skipUnless(shutil.which("cc"), "needs a C compiler")
class PascalRmapiFenceProbeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="pascal_rmapi_fence_test_")
        tmp = pathlib.Path(cls._tmpdir.name)
        stub_c = tmp / "stub.c"
        stub_c.write_text(STUB_C, encoding="utf-8")
        cls.binary = tmp / "pascal_rmapi_fence_probe"
        cmd = [
            "cc",
            "-std=c11",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wshadow",
            "-Werror",
            "-Wl,--wrap=open",
            "-Wl,--wrap=close",
            "-Wl,--wrap=ioctl",
            "-Wl,--wrap=mmap",
            "-Wl,--wrap=munmap",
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

    def _run_probe(
        self, args: list[str], scenario: str = "ok"
    ) -> tuple[subprocess.CompletedProcess[str], dict | None]:
        state_path = pathlib.Path(self._tmpdir.name) / f"state_{scenario}_{len(args)}.json"
        if state_path.exists():
            state_path.unlink()
        env = os.environ.copy()
        env["SCENARIO"] = scenario
        env["STATE_FILE"] = str(state_path)
        proc = subprocess.run(
            [str(self.binary), *args],
            capture_output=True,
            text=True,
            env=env,
            timeout=15,
            check=False,
        )
        state = json.loads(state_path.read_text(encoding="utf-8")) if state_path.exists() else None
        return proc, state

    def test_self_test_succeeds_without_device_io(self) -> None:
        proc, state = self._run_probe(["--self-test"])
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        self.assertIsNone(state)

    def test_invalid_cli_arguments_rejected_with_exit_2(self) -> None:
        bad_invocations = [
            [],
            ["--prepare-only"],
            ["--prepare-only", "0000:05:00.0"],
            ["--prepare-only", "0000:100000005:00.0", "3"],
            ["--prepare-only", "0000:+5:00.0", "3"],
            ["--prepare-only", "0000: 5:00.0", "3"],
            ["--prepare-only", "0000:05:00.-0", "3"],
            ["--prepare-only", "0000:5:00.0", "3"],
            ["--prepare-only", "0000:05:20.0", "3"],
            ["--prepare-only", "0000:05:00.8", "3"],
            ["--prepare-only", "0000:05:00.0", ""],
            ["--prepare-only", "0000:05:00.0", "-0"],
            ["--prepare-only", "0000:05:00.0", "+0"],
            ["--prepare-only", "0000:05:00.0", " 0"],
            ["--prepare-only", "0000:05:00.0", "32"],
            ["--prepare-only", "0000:05:00.0", "99999999999999999999999"],
            ["--prepare-only", "0000:05:00.0", "0x20"],
            ["--prepare-only", "0000:05:00.0", "abc"],
        ]
        for args in bad_invocations:
            with self.subTest(args=args):
                proc, state = self._run_probe(args)
                self.assertEqual(proc.returncode, 2)
                self.assertIn("usage:", proc.stderr)
                self.assertIsNone(state)

    def test_prepare_only_happy_path_writes_fence_page_and_cleans_up(self) -> None:
        proc, state = self._run_probe(["--prepare-only", "0000:05:00.0", "3"], scenario="ok")
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        payload = json.loads(proc.stdout.strip())
        self.assertEqual(payload["phase"], "prepared_no_gpu_mapping_or_schedule")
        self.assertEqual(payload["gpu_id"], 0x12345678)
        self.assertEqual(payload["rm_engine"], 9)
        self.assertEqual(payload["gp_get"], 7)
        self.assertEqual(payload["gp_put"], 11)
        self.assertIsNotNone(state)
        self.assertEqual(state["open_ctl"], 1)
        self.assertEqual(state["open_gpu"], 1)
        self.assertEqual(state["open_map"], 1)
        self.assertEqual(state["open_userd"], 1)
        self.assertEqual(state["close_ctl"], 1)
        self.assertEqual(state["close_gpu"], 1)
        self.assertEqual(state["close_map"], 1)
        self.assertEqual(state["close_userd"], 1)
        self.assertEqual(state["mmap_calls"], 2)
        self.assertEqual(state["munmap_calls"], 2)
        self.assertEqual(state["munmap_cpu_calls"], 1)
        self.assertEqual(state["munmap_userd_calls"], 1)
        self.assertEqual(state["free_root_calls"], 1)
        self.assertEqual(state["free_root_handles_ok"], 1)
        self.assertEqual(state["unexpected_nvidia_opens"], 0)
        self.assertEqual(state["fence_page_ok"], 1)

    def test_error_paths_free_root_and_unmap_cleanly(self) -> None:
        proc, state = self._run_probe(["--prepare-only", "0000:05:00.0", "0"], scenario="root_zero_handle")
        self.assertEqual(proc.returncode, 1)
        self.assertEqual(state["free_root_calls"], 0)
        self.assertEqual(state["unexpected_nvidia_opens"], 0)
        self.assertEqual(state["close_ctl"], 1)
        self.assertEqual(state["close_gpu"], 1)
        self.assertEqual(state["close_map"], 0)
        self.assertEqual(state["close_userd"], 0)

        proc, state = self._run_probe(["--prepare-only", "0000:05:00.0", "0"], scenario="root_wrong_klass")
        self.assertEqual(proc.returncode, 1)
        self.assertEqual(state["free_root_calls"], 1)
        self.assertEqual(state["free_root_handles_ok"], 1)
        self.assertEqual(state["unexpected_nvidia_opens"], 0)
        self.assertEqual(state["close_ctl"], 1)
        self.assertEqual(state["close_gpu"], 1)
        self.assertEqual(state["close_map"], 0)
        self.assertEqual(state["close_userd"], 0)

        proc, state = self._run_probe(["--prepare-only", "0000:05:00.0", "0"], scenario="bad_userd_alignment")
        self.assertEqual(proc.returncode, 1)
        self.assertEqual(state["mmap_calls"], 2)
        self.assertEqual(state["munmap_calls"], 2)
        self.assertEqual(state["munmap_cpu_calls"], 1)
        self.assertEqual(state["munmap_userd_calls"], 1)
        self.assertEqual(state["free_root_calls"], 1)
        self.assertEqual(state["free_root_handles_ok"], 1)
        self.assertEqual(state["unexpected_nvidia_opens"], 0)
        self.assertEqual(state["close_ctl"], 1)
        self.assertEqual(state["close_gpu"], 1)
        self.assertEqual(state["close_map"], 1)
        self.assertEqual(state["close_userd"], 1)

        proc, state = self._run_probe(["--prepare-only", "0000:05:00.0", "0"], scenario="free_root_fails")
        self.assertEqual(proc.returncode, 1)
        self.assertEqual(state["free_root_calls"], 1)
        self.assertEqual(state["free_root_handles_ok"], 1)
        self.assertEqual(state["unexpected_nvidia_opens"], 0)
        self.assertEqual(state["close_ctl"], 1)
        self.assertEqual(state["close_gpu"], 1)
        self.assertEqual(state["close_map"], 1)
        self.assertEqual(state["close_userd"], 1)


if __name__ == "__main__":
    unittest.main()
