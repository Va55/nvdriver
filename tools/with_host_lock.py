#!/usr/bin/env python3
"""Run a command under the lock of this host: with_host_lock.py COMMAND [ARGUMENT...]

For a shell script that has to hold the lock of dual_gpu_parity.py and gpu_binding.py for its whole run. This process
becomes the command. The lock goes back when the command and each child that keeps its open files are over; sudo
closes them, so a command under sudo needs a shell around it. A busy lock is a refusal, nothing is run then.
"""
import os
import sys

from dual_gpu_parity import LOCK_BUSY, has_lock, host_lock

if __name__ == "__main__":
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    lock = host_lock()  # keeps the pipe open until the exec, which passes it on
    if not has_lock(lock):
        raise SystemExit(LOCK_BUSY)
    os.execvp(sys.argv[1], sys.argv[1:])
