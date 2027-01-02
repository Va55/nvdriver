#!/usr/bin/env python3
"""Take the lock LOCK of this host as root, for a tool that is not root: take_host_lock.py LOCK

host_lock() of dual_gpu_parity.py starts it through sudo with a socket as stdin. The open lock file goes back through
that socket, so the tool has the lock itself: it stays until the tool and each child that keeps the file are over.
"""
import errno
from pathlib import Path
import socket
import sys

import gpu_binding


def main():
    gpu_binding.HOST_LOCK = Path(sys.argv[1])
    try:
        lock = gpu_binding.lock_host()
        with socket.socket(fileno=0) as tool:
            if socket.send_fds(tool, [gpu_binding.LOCK_MARKER], [lock]) != len(gpu_binding.LOCK_MARKER):
                raise OSError(errno.EIO, "it could not be passed on")
    except OSError as error:
        raise SystemExit(f"cannot take {gpu_binding.HOST_LOCK}: {error}") from error


if __name__ == "__main__":
    main()
