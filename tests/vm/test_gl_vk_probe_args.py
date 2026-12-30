#!/usr/bin/env python3
"""Argument handling of tools/ioctl_capture/desktop_gl_vk_probe.c, via --dry-run (opens no device)."""
import os
import subprocess
import tempfile

if __package__:
    from .cc_helper import cc_cmd
else:
    from cc_helper import cc_cmd

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def must(cond, msg):
    if not cond:
        raise AssertionError(msg)


def main():
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "probe")
        cc = cc_cmd()
        subprocess.run([*cc, "-O0", "-Wall", "-Wextra", "-Werror", "-o", exe,
                        os.path.join(ROOT, "tools/ioctl_capture/desktop_gl_vk_probe.c"), "-ldl"], check=True, timeout=60)

        def run(*args):
            cp = subprocess.run([exe, "--dry-run", *args], capture_output=True, text=True, check=False, timeout=10)
            return cp.returncode, cp.stdout

        # Each exit status and the complete plan must come from the same run.
        default = "gles=1 vk=0 egl_device=0 node=/dev/dri/renderD128"
        for args, plan in (
            ((), default),
            (("/dev/dri/renderD129",), "gles=1 vk=0 egl_device=0 node=/dev/dri/renderD129"),
            (("--only-gles",), default),
            (("--egl-device",), "gles=1 vk=0 egl_device=1 node=-"),
            (("--only-vk",), "gles=0 vk=1 egl_device=0 node=-"),
            (("--with-vk",), "gles=1 vk=1 egl_device=0 node=/dev/dri/renderD128"),
            (("--egl-device", "--with-vk"), "gles=1 vk=1 egl_device=1 node=-"),
        ):
            result = run(*args)
            must(result == (0, f"plan: {plan}\n"), f"{args}: {result}")

        # a render node cannot be honored by Vulkan or the EGL device path
        for bad in (("/dev/dri/renderD129", "--only-vk"), ("/dev/dri/renderD129", "--with-vk"),
                    ("/dev/dri/renderD129", "--egl-device"), ("--bogus",), ("a", "b"),
                    ("--with-vk", "--only-gles"), ("--only-gles", "--only-vk"), ("--only-vk", "--egl-device"),
                    ("--expect-renderer", "NVIDIA", "--expect-renderer", "llvmpipe"),
                    ("--expect-renderer=NVIDIA", "--expect-renderer=llvmpipe")):
            result = run(*bad)
            must(result == (2, ""), f"{bad}: {result}")
    print("gl_vk_probe args: ok")


if __name__ == "__main__":
    main()
