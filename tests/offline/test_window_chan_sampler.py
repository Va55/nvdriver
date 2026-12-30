#!/usr/bin/env python3
"""Offline unit tests for tools/vm/window_chan_sampler.c."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "vm" / "window_chan_sampler.c"
sys.path.insert(0, str(ROOT / "tests" / "vm"))
from cc_helper import cc_cmd  # noqa: E402

CC_CMD = cc_cmd()

MOCK_C = r"""
#define _GNU_SOURCE
#include <errno.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

static int env_int(const char *name) {
    const char *v = getenv(name);
    return (v && *v) ? atoi(v) : 0;
}

static uint32_t *g_bar = NULL;
static int g_bar_fd = -1;
static int g_mmaps = 0;
static int g_munmaps = 0;
static int g_opens = 0;
static int g_closes = 0;
static int g_tick = 0;
static char g_opened_path[128] = "";

extern int __real_open(const char *path, int flags, ...);
extern int __real_open64(const char *path, int flags, ...);
static int mock_open_common(int (*real_fn)(const char *, int, ...), const char *path, int flags, mode_t mode, int has_mode) {
    if (path && strncmp(path, "/sys/bus/pci/devices/", 21) == 0) {
        g_opens++;
        snprintf(g_opened_path, sizeof(g_opened_path), "%s", path);
        g_bar_fd = 900;
        return g_bar_fd;
    }
    if (has_mode) {
        return real_fn(path, flags, mode);
    }
    return real_fn(path, flags);
}

int __wrap_open(const char *path, int flags, ...) {
    mode_t mode = 0;
    int has_mode = (flags & 0100) != 0;
    if (has_mode) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    return mock_open_common(__real_open, path, flags, mode, has_mode);
}

int __wrap_open64(const char *path, int flags, ...) {
    mode_t mode = 0;
    int has_mode = (flags & 0100) != 0;
    if (has_mode) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    return mock_open_common(__real_open64, path, flags, mode, has_mode);
}

extern int __real_close(int fd);
int __wrap_close(int fd) {
    if (g_bar_fd >= 0 && fd == g_bar_fd) {
        g_closes++;
        return 0;
    }
    return __real_close(fd);
}

extern int __real_fflush(FILE *stream);
int __wrap_fflush(FILE *stream) {
    static int flushes = 0;
    if (stream == stdout && ++flushes == env_int("FAIL_FFLUSH_AT")) {
        errno = EPIPE;
        return EOF;
    }
    return __real_fflush(stream);
}

static void *mock_mmap_common(size_t len) {
    if (env_int("FAIL_MMAP")) {
        errno = ENODEV;
        return MAP_FAILED;
    }
    g_bar = calloc(1, len);
    if (!g_bar) {
        errno = ENOMEM;
        return MAP_FAILED;
    }
    /* Seed distinct initial PUT/GET for window 0 and window 2. */
    g_bar[(0x690000UL + 0 * 0x1000) / 4] = 0x00000010u;
    g_bar[(0x690000UL + 0 * 0x1000 + 4) / 4] = 0x00000008u;
    g_bar[(0x690000UL + 2 * 0x1000) / 4] = 0x00000020u;
    g_bar[(0x690000UL + 2 * 0x1000 + 4) / 4] = 0x00000020u;
    g_mmaps++;
    return g_bar;
}

extern void *__real_mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off);
void *__wrap_mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off) {
    (void)addr; (void)prot; (void)flags; (void)fd; (void)off;
    return mock_mmap_common(len);
}

void *__wrap_mmap64(void *addr, size_t len, int prot, int flags, int fd, int64_t off) {
    (void)addr; (void)prot; (void)flags; (void)fd; (void)off;
    return mock_mmap_common(len);
}

extern int __real_munmap(void *addr, size_t len);
int __wrap_munmap(void *addr, size_t len) {
    (void)len;
    if (addr == g_bar) {
        g_munmaps++;
        free(g_bar);
        g_bar = NULL;
        return 0;
    }
    return __real_munmap(addr, len);
}

int __wrap_clock_gettime(clockid_t clk, struct timespec *ts) {
    (void)clk;
    /* Advance simulated time cleanly: after first loop pass, mutate window 0 GET -> 0x10,
     * then jump past 1 second so the sampler exits cleanly. */
    g_tick++;
    if (g_tick == 1) {
        ts->tv_sec = 100;
        ts->tv_nsec = 0;
    } else if (g_tick <= 6) {
        ts->tv_sec = 100;
        ts->tv_nsec = (long)(g_tick * 1000);
    } else if (g_tick == 7) {
        if (g_bar) g_bar[(0x690000UL + 0 * 0x1000 + 4) / 4] = 0x00000010u;
        ts->tv_sec = 100;
        ts->tv_nsec = 50000;
    } else if (g_tick == 8) {
        ts->tv_sec = 100;
        ts->tv_nsec = 60000;
    } else {
        ts->tv_sec = 102;
        ts->tv_nsec = 0;
    }
    return 0;
}

__attribute__((destructor))
static void dump_counters(void) {
    fprintf(stderr, "MOCK_SAMPLER opens=%d closes=%d mmaps=%d munmaps=%d\n",
            g_opens, g_closes, g_mmaps, g_munmaps);
    if (g_opened_path[0]) {
        fprintf(stderr, "MOCK_PATH %s\n", g_opened_path);
    }
}
"""


def _build_sampler(tmpdir: Path) -> Path:
    mock_c = tmpdir / "mock.c"
    exe = tmpdir / "window_chan_sampler"
    mock_c.write_text(MOCK_C, encoding="utf-8")
    subprocess.run(
        [
            *CC_CMD,
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wshadow",
            "-Werror",
            "-Wl,--wrap=open",
            "-Wl,--wrap=open64",
            "-Wl,--wrap=close",
            "-Wl,--wrap=fflush",
            "-Wl,--wrap=mmap",
            "-Wl,--wrap=mmap64",
            "-Wl,--wrap=munmap",
            "-Wl,--wrap=clock_gettime",
            str(SOURCE),
            str(mock_c),
            "-o",
            str(exe),
        ],
        check=True,
        timeout=60,
    )
    return exe


@unittest.skipUnless(bool(CC_CMD) and shutil.which(CC_CMD[0]) is not None, "needs a C compiler")
class WindowChanSamplerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-win-sampler-")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        cls.exe = _build_sampler(Path(cls._tmpdir.name))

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
            if line.startswith("MOCK_SAMPLER "):
                return {k: int(v) for k, v in (item.split("=", 1) for item in line.split()[1:])}
        self.fail(f"missing MOCK_SAMPLER in stderr: {stderr!r}")

    def test_samples_window_changes_and_unmaps_bar(self) -> None:
        res = self._run("0000:B3:00.0", "1")
        self.assertEqual(res.returncode, 0, res.stderr)
        lines = res.stdout.splitlines()
        self.assertIn("100000003000 0 00000010 00000008", lines)
        self.assertIn("100000005000 2 00000020 00000020", lines)
        self.assertIn("100000060000 0 00000010 00000010", lines)
        self.assertIn("MOCK_PATH /sys/bus/pci/devices/0000:b3:00.0/resource0", res.stderr.splitlines())
        c = self._counters(res.stderr)
        self.assertEqual(c["opens"], 1)
        self.assertEqual(c["closes"], 1)
        self.assertEqual(c["mmaps"], 1)
        self.assertEqual(c["munmaps"], 1)

    def test_wide_domain_opens_resource(self) -> None:
        res = self._run("10000:01:00.0", "1")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("MOCK_PATH /sys/bus/pci/devices/10000:01:00.0/resource0", res.stderr.splitlines())

    def test_rejects_bad_bdf_duration_and_argc_without_opening_sysfs(self) -> None:
        bad_cases = (
            ("0000:01:00.0",),
            ("0000:01:00.0", "1", "extra"),
            ("../etc", "1"),
            ("0000:01:00.0/foo", "1"),
            ("", "1"),
            (":.", "1"),
            ("0000::01.0", "1"),
            ("000:01:00.0", "1"),
            ("100000000:01:00.0", "1"),
            ("10000:01:20.0", "1"),
            ("0000:01:00.8", "1"),
            ("0000:01:20.0", "1"),
            ("0000:01:00.0a", "1"),
            ("0" * 120 + ":0.0", "1"),
            ("0000:01:00.0", "0"),
            ("0000:01:00.0", "-3"),
            ("0000:01:00.0", "86401"),
            ("0000:01:00.0", "99999999999999999999999"),
            ("0000:01:00.0", "10s"),
        )
        for argv in bad_cases:
            with self.subTest(argv=argv):
                res = self._run(*argv)
                self.assertEqual(res.returncode, 2)
                c = self._counters(res.stderr)
                self.assertEqual(c["opens"], 0)
                self.assertEqual(c["closes"], 0)

    def test_mmap_failure_exits_1_cleanly_and_closes_fd(self) -> None:
        res = self._run("0000:01:00.0", "1", extra_env={"FAIL_MMAP": "1"})
        self.assertEqual(res.returncode, 1)
        c = self._counters(res.stderr)
        self.assertEqual(c["opens"], 1)
        self.assertEqual(c["closes"], 1)
        self.assertEqual(c["mmaps"], 0)
        self.assertEqual(c["munmaps"], 0)

    def test_fflush_failure_exits_1_unmaps_and_closes_fd(self) -> None:
        # Five sample lines (4 initial windows + 1 window-0 update) each flush before the final exit flush (6).
        for fail_at, expected_lines in ((1, 1), (6, 5)):
            with self.subTest(fail_at=fail_at):
                res = self._run("0000:01:00.0", "1", extra_env={"FAIL_FFLUSH_AT": str(fail_at)})
                self.assertEqual(res.returncode, 1)
                self.assertEqual(len(res.stdout.splitlines()), expected_lines)
                c = self._counters(res.stderr)
                self.assertEqual(c["opens"], 1)
                self.assertEqual(c["closes"], 1)
                self.assertEqual(c["mmaps"], 1)
                self.assertEqual(c["munmaps"], 1)


if __name__ == "__main__":
    unittest.main()
