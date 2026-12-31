"""For tests that send signals to a process of their own."""
import signal


def by_default():
    """As preexec_fn: the process does not inherit that one of these is ignored, as from nohup or a background job."""
    for stop in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(stop, signal.SIG_DFL)
