"""For tests that only pretend to be root by a fake os.geteuid(): the files of this user belong to that one, too."""
import os

_fstat = os.fstat


def fstat(handle):
    found = _fstat(handle)
    owner = os.geteuid() if found.st_uid == os.getuid() else found.st_uid
    return os.stat_result((*found[:4], owner, *found[5:]))


def install():
    """For a whole process."""
    os.fstat, os.geteuid = fstat, lambda: 0
