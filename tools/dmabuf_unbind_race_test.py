#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""GPU-removal race of nvidia_rs's dma-buf export, driven by tools/dmabuf_unbind_race_run.sh.

Three processes run while the driver is unbound from the GPU (the remove path, nv_rs_rmapi_node_gpu_remove):
  reader    exports 256 MiB, registers it with io_uring and keeps 32 x 4 MiB NVMe reads in flight
            (the importer whose mappings the revoke must wait for)
  holder    exports 2 MiB and attaches an unsignaled sw_sync fence to it (DMA_BUF_IOCTL_IMPORT_SYNC_FILE), signaled
            HOLD seconds (default 5) after the unbind starts: the revoke waits for it, outside nv_rs_rmapi_lock
            (needs CONFIG_SW_SYNC and debugfs)
  rmcall    loops cuMemAlloc/cuMemFree of 2 MiB (RM calls taking nv_rs_rmapi_lock) and logs, per 100 ms, the calls
            that completed, failed, and the slowest one
  exporter  loops export + close of its own 2 MiB allocation (an export attempted during removal)
Each writes "<time.time()> <event> ..." lines to <dir>/<role>.log, touches <dir>/ready.<role> once running (the
reader once a batch of reads has succeeded), and
stops when <dir>/stop exists or its calls have failed for 3 s.

  python dmabuf_unbind_race_test.py <role> <dir> <file> <libcuda>

The io_uring side (dma-buf registered buffers, Linux 7.4) is IoUring from fastsafetensors' io_uring dma-buf layer,
fastsafetensors/io_uring_dmabuf.py on https://github.com/mcgrof/fastsafetensors/tree/2026-10-28-iouring-dma-buf:
point NV_RS_FASTSAFETENSORS at a checkout of it. The export is the nvidia_rs ioctl of tools/nv_rs_dmabuf.h, below.
"""
import ctypes
import errno
import fcntl
import os
import stat
import struct
import sys
import time

if os.environ.get("NV_RS_FASTSAFETENSORS"):
    sys.path.insert(0, os.environ["NV_RS_FASTSAFETENSORS"])
from fastsafetensors.io_uring_dmabuf import IoUring  # noqa: E402

MiB = 1 << 20

# tools/nv_rs_dmabuf.h: NV_RS_UVM_EXPORT_DMABUF on the process's own UVM fd,
# { u64 va; u64 size; u32 flags; s32 fd; u32 status; s32 rm_fd; }
NV_RS_UVM_EXPORT_DMABUF = 0x4E520001
EXPORT_PARAMS = struct.Struct("=QQIiIi")


def _char_fds(names):
    out = []
    for name in os.listdir("/proc/self/fd"):
        try:
            if os.path.basename(os.readlink(f"/proc/self/fd/{name}")) in names and stat.S_ISCHR(os.fstat(int(name)).st_mode):
                out.append(int(name))
        except OSError:
            continue
    return out


def _nv_rs_export_dmabuf(ptr, size, flags=0):
    """nv_rs_export_dmabuf() of tools/nv_rs_dmabuf.h: tries each UVM fd with each RM fd of this process (libcuda
    opens nvidiactl several times; only the one owning the memory's client is accepted). Returns the dma-buf fd."""
    last = "no nvidia_rs UVM fd in this process"
    last_status = None
    for ufd in _char_fds(("nvidia-uvm", "nvidia-rs-uvm")):
        for rfd in _char_fds(("nvidiactl", "nvidia-rs-rmapi-ctl")):
            buf = bytearray(EXPORT_PARAMS.pack(ptr, size, flags, -1, 0, rfd))
            try:
                fcntl.ioctl(ufd, NV_RS_UVM_EXPORT_DMABUF, buf, True)
            except OSError as e:
                if e.errno == errno.EINTR:
                    raise
                last = f"ioctl: {e}"  # not nvidia_rs, or not the VA-space fd: next UVM fd
                break
            _, _, _, fd, status, _ = EXPORT_PARAMS.unpack(bytes(buf))
            if status == 0 and fd >= 0:
                return fd
            last_status = f"NV_STATUS {status:#x}"
    raise RuntimeError(f"nvidia_rs dma-buf export failed: {last_status or last}")
CHUNK = 4 * MiB


class Cuda:
    """The few driver API calls the test needs, through ctypes."""

    def __init__(self, lib):
        self.cu = ctypes.CDLL(lib)
        self.ck("cuInit", 0)
        dev = ctypes.c_int()
        self.ck("cuDeviceGet", ctypes.byref(dev), 0)
        self.ctx = ctypes.c_void_p()
        self.ck("cuCtxCreate_v2", ctypes.byref(self.ctx), 0, dev)

    def ck(self, name, *args):
        rc = getattr(self.cu, name)(*args)
        if rc != 0:
            raise RuntimeError(f"{name} -> CUresult {rc}")

    def alloc(self, size):
        d = ctypes.c_uint64()
        self.ck("cuMemAlloc_v2", ctypes.byref(d), ctypes.c_size_t(size))
        return d.value

    def free(self, d):
        self.ck("cuMemFree_v2", ctypes.c_uint64(d))


class Log:
    def __init__(self, d, role):
        self.d, self.role = d, role
        self.f = open(os.path.join(d, role + ".log"), "a", buffering=1)  # noqa: SIM115

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def close(self):
        self.f.close()

    def __call__(self, *a):
        self.f.write(f"{time.time():.6f} " + " ".join(str(x) for x in a) + "\n")

    def ready(self):
        with open(os.path.join(self.d, "ready." + self.role), "w"):
            pass
        self("ready")

    def stop(self):
        return os.path.exists(os.path.join(self.d, "stop"))


def until_failing(log, step):
    """Runs step() until the stop file appears or it has failed for 3 s; step returns True on success."""
    first_fail = None
    while not log.stop():
        if step():
            first_fail = None
        elif first_fail is None:
            first_fail = time.monotonic()
        elif time.monotonic() - first_fail > 3:
            log("giving up: failing for 3 s")
            return
    log("stop file seen")


def reader(log, path, lib):
    cuda = Cuda(lib)
    size = 256 * MiB
    d = cuda.alloc(size)
    # Export after the holder so the fenced dma-buf is ahead of this one on the driver's list:
    # the revoke must not leave this one readable while it waits on the holder's fence.
    if os.environ.get("HOLD", "5") != "0":
        deadline = time.monotonic() + 60
        while not os.path.exists(os.path.join(log.d, "ready.holder")) and time.monotonic() < deadline:
            time.sleep(0.01)
    dmabuf = _nv_rs_export_dmabuf(d, size)
    fd = os.open(path, os.O_RDONLY | os.O_DIRECT)
    ring = IoUring(entries=64, buffer_slots=2)
    slot = ring.register_dmabuf(dmabuf, fd)
    log("exported", dmabuf, "registered slot", slot)
    off = [0]
    win = [time.monotonic(), 0]
    ready = [False]

    def step():
        now = time.monotonic()
        if now - win[0] >= 0.1:
            if win[1]:
                log("window", f"ok {win[1]} batches")
            win[0], win[1] = now, 0
        toks = []
        for _ in range(32):
            toks.append(ring.read_fixed(fd, off[0] % size, slot, off[0] % size, CHUNK))
            off[0] += CHUNK
        ring.submit()
        res = []
        for t in toks:
            try:
                res.append(ring.wait(t))
            except OSError as e:
                res.append(-e.errno)
        bad = [r for r in res if r != CHUNK]
        if bad:
            log("batch", len(res) - len(bad), "ok", len(bad), "failed: results", sorted(set(bad)))
        else:
            win[1] += 1
            # ready once a batch has reached the VRAM (registration alone does not map it)
            if not ready[0]:
                ready[0] = True
                log.ready()
        return not bad

    until_failing(log, step)


SW_SYNC = "/sys/kernel/debug/sync/sw_sync"
SW_SYNC_IOC_CREATE_FENCE = 0xC0285700  # _IOWR('W', 0, struct sw_sync_create_fence_data), 40 bytes
SW_SYNC_IOC_INC = 0x40045701  # _IOW('W', 1, __u32)
DMA_BUF_IOCTL_IMPORT_SYNC_FILE = 0x40086203  # _IOW('b', 3, struct dma_buf_import_sync_file)
DMA_BUF_SYNC_WRITE = 2


def holder(log, path, lib):
    cuda = Cuda(lib)
    d = cuda.alloc(2 * MiB)
    dmabuf = _nv_rs_export_dmabuf(d, 2 * MiB)
    timeline = os.open(SW_SYNC, os.O_RDWR)
    arg = bytearray(struct.pack("I32si", 1, b"nv_rs_unbind_race", -1))
    fcntl.ioctl(timeline, SW_SYNC_IOC_CREATE_FENCE, arg)
    fence = struct.unpack("I32si", arg)[2]
    fcntl.ioctl(dmabuf, DMA_BUF_IOCTL_IMPORT_SYNC_FILE, struct.pack("Ii", DMA_BUF_SYNC_WRITE, fence))
    os.close(fence)
    hold = float(os.environ.get("HOLD", "5"))
    log("exported", dmabuf, "with an unsignaled write fence; signaling it", hold, "s after the unbind starts")
    log.ready()
    start = os.path.join(log.d, "unbind_start")
    while not os.path.exists(start) and not log.stop():
        time.sleep(0.01)
    time.sleep(0.2)
    with open(start) as handle:
        begin = float(handle.read())
    while time.time() < begin + hold and not log.stop():
        time.sleep(0.01)
    fcntl.ioctl(timeline, SW_SYNC_IOC_INC, struct.pack("I", 1))
    log("fence signaled")
    while not log.stop():
        time.sleep(0.1)


def rmcall(log, path, lib):
    cuda = Cuda(lib)
    log.ready()
    win = [time.monotonic(), 0, 0, 0.0, ""]  # start, completed, failed, slowest, last error

    def flush():
        if win[1] or win[2]:
            log("window", f"ok {win[1]}", f"failed {win[2]}", f"slowest {win[3] * 1000:.1f} ms", win[4])
        win[:] = [time.monotonic(), 0, 0, 0.0, ""]

    def step():
        t0 = time.monotonic()
        try:
            cuda.free(cuda.alloc(2 * MiB))
            ok = True
        except RuntimeError as e:
            ok = False
            win[4] = str(e)
        dt = time.monotonic() - t0
        win[1 if ok else 2] += 1
        win[3] = max(win[3], dt)
        if time.monotonic() - win[0] >= 0.1 or dt >= 0.1:
            flush()
        return ok

    until_failing(log, step)
    flush()


def exporter(log, path, lib):
    cuda = Cuda(lib)
    d = cuda.alloc(2 * MiB)
    log.ready()
    n = [0, None]

    def step():
        try:
            fd = _nv_rs_export_dmabuf(d, 2 * MiB)
        except (RuntimeError, OSError) as e:
            if n[1] != str(e):
                log("export failed after", n[0], "successes:", e)
                n[1] = str(e)
            return False
        os.close(fd)
        n[0] += 1
        if n[1] is not None:
            log("export SUCCEEDED again after a failure")
            n[1] = None
        if n[0] % 1000 == 0:
            log("exports ok", n[0])
        return True

    until_failing(log, step)
    log("last count", n[0])


ROLES = {"reader": reader, "holder": holder, "rmcall": rmcall, "exporter": exporter}

if __name__ == "__main__":
    role, d, path, lib = sys.argv[1:5]
    with Log(d, role) as log:
        try:
            ROLES[role](log, path, lib)
            log("exit")
        except Exception as e:  # noqa: BLE001
            log("EXCEPTION", type(e).__name__, e)
            sys.exit(1)
