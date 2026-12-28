#!/usr/bin/env python3
"""Offline unit tests for tools/nv_conn_probe.c against real Linux DRM UAPI headers."""

from __future__ import annotations

import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools" / "nv_conn_probe.c"
if str(ROOT / "tests" / "vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests" / "vm"))
from cc_helper import cc_cmd  # noqa: E402

MOCK_C = r"""
#define _GNU_SOURCE
#include <drm.h>
#include <drm_mode.h>
#include <errno.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID 0x11
struct drm_nvidia_get_connector_id_for_dpy_id_params {
    __u32 dpyId;
    __u32 connectorId;
};
#define DRM_IOCTL_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID, \
             struct drm_nvidia_get_connector_id_for_dpy_id_params)

static unsigned long env_ul(const char *name, unsigned long defv) {
    const char *v = getenv(name);
    return (v && *v) ? strtoul(v, NULL, 0) : defv;
}

static int g_card_fd = -1;

extern int __real_open(const char *path, int flags, ...);
int __wrap_open(const char *path, int flags, ...) {
    if (path && strncmp(path, "/dev/dri/", 9) == 0) {
        g_card_fd = dup(0);
        return g_card_fd;
    }
    mode_t mode = 0;
    if (flags & 0100) {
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

    if (fd == g_card_fd) {
        if (req == DRM_IOCTL_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID) {
            int force_err = (int)env_ul("MOCK_ERRNO", 0);
            if (force_err) {
                errno = force_err;
                return -1;
            }
            uint32_t mask = (uint32_t)env_ul("MOCK_MASK", 0);
            struct drm_nvidia_get_connector_id_for_dpy_id_params *p = arg;
            if ((p->dpyId & mask) == 0) {
                errno = ENOENT;
                return -1;
            }
            unsigned bit = (unsigned)__builtin_ctz(p->dpyId);
            p->connectorId = 100u + bit;
            return 0;
        }
        if (req == DRM_IOCTL_MODE_GETCONNECTOR) {
            if (env_ul("FAIL_GETCONNECTOR", 0)) {
                errno = EINVAL;
                return -1;
            }
            struct drm_mode_get_connector *c = arg;
            unsigned bit = c->connector_id - 100u;
            c->connector_type = (bit == 0) ? DRM_MODE_CONNECTOR_DisplayPort
                              : (bit == 3) ? DRM_MODE_CONNECTOR_HDMIA
                              : 999u;
            c->connector_type_id = bit + 1u;
            c->connection = (bit == 0) ? 1u : 2u;
            return 0;
        }
    }
    return __real_ioctl(fd, req, arg);
}
"""


def _resolve_compiler() -> list[str] | None:
    argv = cc_cmd()
    if not argv:
        return None
    exe = argv[0]
    if shutil.which(exe) or (os.path.isfile(exe) and os.access(exe, os.X_OK)):
        return argv
    return None


def _resolve_drm_cflags(compiler: list[str]) -> list[str] | None:
    candidates: list[list[str]] = []
    if shutil.which("pkg-config"):
        pc = subprocess.run(
            ["pkg-config", "--cflags", "libdrm"],
            capture_output=True,
            text=True,
            check=False,
            timeout=15,
        )
        if pc.returncode == 0:
            candidates.append(shlex.split(pc.stdout))
    candidates.append([])
    candidates.append(["-I/usr/include/drm"])
    probe_src = "#include <drm.h>\n#include <drm_mode.h>\n"
    for flags in candidates:
        res = subprocess.run(
            [*compiler, *flags, "-E", "-x", "c", "-"],
            input=probe_src,
            capture_output=True,
            text=True,
            check=False,
            timeout=15,
        )
        if res.returncode == 0:
            return flags
    return None


_CC = _resolve_compiler()
_DRM_CFLAGS = _resolve_drm_cflags(_CC) if _CC is not None else None


def _build_probe(tmpdir: Path) -> Path:
    assert _CC is not None and _DRM_CFLAGS is not None
    mock_c = tmpdir / "mock.c"
    exe = tmpdir / "nv_conn_probe"
    mock_c.write_text(MOCK_C, encoding="utf-8")
    subprocess.run(
        [
            *_CC,
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wshadow",
            "-Werror",
            *_DRM_CFLAGS,
            "-Wl,--wrap=open",
            "-Wl,--wrap=ioctl",
            str(SOURCE),
            str(mock_c),
            "-o",
            str(exe),
        ],
        check=True,
        timeout=60,
    )
    return exe


@unittest.skipUnless(_CC is not None and _DRM_CFLAGS is not None,
                     "needs a C compiler and DRM UAPI headers (drm.h, drm_mode.h)")
class NvConnProbeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory(prefix="nvdriver-conn-probe-")
        cls.addClassCleanup(cls._tmpdir.cleanup)
        cls.exe = _build_probe(Path(cls._tmpdir.name))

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

    def test_enumerates_mask_bits_and_connector_details(self) -> None:
        # bits 0 (DP-1 connected), 3 (HDMI-A-4 disconnected), 31 (unknown type-999-32)
        res = self._run("--card", "/dev/dri/card1", extra_env={"MOCK_MASK": "0x80000009"})
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("PROBE card=/dev/dri/card1", res.stdout)
        self.assertIn("BIT  0 dpyId=0x00000001 connectorId=100 name=DP-1 status=connected", res.stdout)
        self.assertIn("BIT  3 dpyId=0x00000008 connectorId=103 name=HDMI-A-4 status=disconnected", res.stdout)
        self.assertIn("BIT 31 dpyId=0x80000000 connectorId=131 name=type-999-32 status=disconnected", res.stdout)
        self.assertIn("CONNECTOR_ID_MASK=0x80000009", res.stdout)
        self.assertIn("CONNECTOR_ID_BITS=0,3,31", res.stdout)
        self.assertIn("CONNECTOR_ID_COUNT=3", res.stdout)

    def test_all_32_bits_format_cleanly(self) -> None:
        res = self._run(extra_env={"MOCK_MASK": "0xffffffff", "FAIL_GETCONNECTOR": "1"})
        self.assertEqual(res.returncode, 0, res.stderr)
        want_bits = ",".join(str(b) for b in range(32))
        self.assertIn("CONNECTOR_ID_MASK=0xffffffff", res.stdout)
        self.assertIn(f"CONNECTOR_ID_BITS={want_bits}", res.stdout)
        self.assertIn("CONNECTOR_ID_COUNT=32", res.stdout)
        self.assertIn("name=? status=?", res.stdout)

    def test_error_exit_codes_for_enotty_eopnotsupp_and_empty_mask(self) -> None:
        import errno as _errno

        for err, want_rc in ((_errno.ENOTTY, 3), (_errno.EOPNOTSUPP, 4), (_errno.ENOENT, 5)):
            with self.subTest(err=err, want_rc=want_rc):
                res = self._run(extra_env={"MOCK_ERRNO": str(err)})
                self.assertEqual(res.returncode, want_rc, res.stderr)

    def test_missing_or_empty_card_arg_exits_2(self) -> None:
        for argv in (("--card",), ("--card", "")):
            with self.subTest(argv=argv):
                res = self._run(*argv)
                self.assertEqual(res.returncode, 2)
                self.assertIn("missing or empty value for --card", res.stderr)


if __name__ == "__main__":
    unittest.main()
