"""For tests that send signals to a process of their own.

stop_signals.py COMMAND [ARGUMENT...] becomes the command after by_default(), for a test that has threads: no Python code
may run between fork and exec there."""
import signal
import sys
from pathlib import Path


def by_default():
    """As preexec_fn: the process does not inherit that one of these is ignored, as from nohup or a background job."""
    for stop in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(stop, signal.SIG_DFL)


if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
    from gpu_binding import become
    by_default()
    become(sys.argv[1:])
