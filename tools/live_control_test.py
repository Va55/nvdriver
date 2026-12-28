#!/usr/bin/env python3
"""Test only the isolated Rust control node; never opens a GPU device."""
import ctypes,os,re,stat,struct,errno,json,hashlib,pathlib
_LIBC=ctypes.CDLL(None,use_errno=True)
_LIBC.ioctl.argtypes=[ctypes.c_int,ctypes.c_ulong,ctypes.c_void_p]
_LIBC.ioctl.restype=ctypes.c_int
R=pathlib.Path(__file__).resolve().parent.parent
def req(n,size):return 0xc0004600|(size<<16)|n
def call(fd,n,buf):
 arr=(ctypes.c_char*len(buf)).from_buffer(buf) if len(buf) else None
 ptr=ctypes.addressof(arr) if arr is not None else 0
 ctypes.set_errno(0)
 if _LIBC.ioctl(fd,req(n,len(buf)),ptr)<0:
  err=ctypes.get_errno()
  raise OSError(err,os.strerror(err))
 return buf

def check(checks, name, value):
    passed = bool(value)
    checks.append({'check': name, 'passed': passed})
    if not passed:
        raise RuntimeError(f"live control check failed: {name}")


def root(checks, fd):
    b = bytearray(48)
    call(fd, 0x2b, b)
    check(checks, 'root allocation NV_OK', struct.unpack_from('<I', b, 40)[0] == 0)
    return struct.unpack_from('<I', b, 8)[0]

def expect_errno(checks, name, fn, value):
    try:
        fn()
    except OSError as e:
        check(checks, name, e.errno == value)
    else:
        check(checks, name, False)


def _read_optional_text(path, default):
    try:
        return path.read_text(encoding='utf-8').strip()
    except OSError:
        return default


def _firmware_suffixes():
    # Compressed forms the kernel's firmware loader reads, as in nv_rs_firmware_installed
    # (kernel-open/nvidia/ga10x_adapter.c). Returns (supported, unknown): without a readable
    # kernel config, whether .zst/.xz load is unknown rather than assumed either way.
    release = os.uname().release
    config = ''
    try:
        import gzip
        with gzip.open('/proc/config.gz', 'rt') as handle:
            config = handle.read()
    except OSError:
        config = _read_optional_text(pathlib.Path(f'/boot/config-{release}'), '')
    if not config:
        return [''], ['.zst', '.xz']
    major, minor = (int(x) for x in release.split('.')[:2])
    suffixes = ['']
    if 'CONFIG_FW_LOADER_COMPRESS_ZSTD=y' in config:
        suffixes.append('.zst')
    if 'CONFIG_FW_LOADER_COMPRESS_XZ=y' in config or (
            'CONFIG_FW_LOADER_COMPRESS=y' in config and (major, minor) < (5, 19)):
        suffixes.append('.xz')
    return suffixes, []


# Userspace init's root and working directory: request_firmware() opens firmware with init's fs, not the caller's.
_INIT_ROOT = '/proc/1/root'
_INIT_CWD = '/proc/1/cwd'
_SYS_OPENAT2 = 437  # the same number on every architecture
_RESOLVE_IN_ROOT = 0x10


class _OpenHow(ctypes.Structure):
    _fields_ = [('flags', ctypes.c_uint64), ('mode', ctypes.c_uint64), ('resolve', ctypes.c_uint64)]


def _kernel_opens_firmware_with_init_cwd(release):
    """7.3 and later open firmware with filp_open() under scoped_with_init_fs(): a relative firmware_class.path
    resolves from init's working directory. Before, file_open_root() resolved every path from init's root."""
    m = re.match(r'(\d+)\.(\d+)', release)
    return bool(m) and (int(m.group(1)), int(m.group(2))) >= (7, 3)


def _init_cwd_in_root():
    """Init's working directory as a path inside init's root, or None when this process cannot tell: readlink of
    /proc/1/cwd names it from this process's root, which is only init's root when the two are the same."""
    try:
        here, there = os.stat('/'), os.stat(_INIT_ROOT + '/')
        if (here.st_dev, here.st_ino) != (there.st_dev, there.st_ino):
            return None
        return os.readlink(_INIT_CWD)
    except OSError:
        return None


def _open_in_init_root(root_fd, path, flags):
    """`path` opened with `flags` inside init's root, as the kernel resolves it there: absolute paths and absolute
    symlinks from that root, never from this process's (openat2 RESOLVE_IN_ROOT, final symlink followed). The fd, or
    the negative errno."""
    how = _OpenHow(flags=flags | os.O_CLOEXEC, mode=0, resolve=_RESOLVE_IN_ROOT)
    ctypes.set_errno(0)
    fd = _LIBC.syscall(ctypes.c_long(_SYS_OPENAT2), ctypes.c_int(root_fd), ctypes.c_char_p(os.fsencode(path)),
                       ctypes.byref(how), ctypes.c_size_t(ctypes.sizeof(how)))
    return fd if fd >= 0 else -ctypes.get_errno()


def _is_file_in_init_root(root_fd, path):
    """Whether `path` is an installed image as the adapter decides it: opened for reading (non-blocking) inside init's
    root ([`_open_in_init_root`]) and a regular file. True or False, or None when the lookup cannot be reproduced (no
    openat2, or an open refused to this process that the adapter's may not be)."""
    fd = _open_in_init_root(root_fd, path, os.O_RDONLY | os.O_NONBLOCK)
    if fd < 0:
        return False if -fd in (errno.ENOENT, errno.ENOTDIR, errno.ELOOP) else None
    try:
        return stat.S_ISREG(os.fstat(fd).st_mode)
    finally:
        os.close(fd)


_SYSFS_MAGIC = 0x62656572
_FIRMWARE_CLASS_PATH = '/sys/module/firmware_class/parameters/path'


def _sysfs_text(fd):
    """The text of an open file when it is on sysfs (fstatfs f_type, as the adapter's SYSFS_MAGIC check), else None."""
    buf = ctypes.create_string_buffer(256)
    if _LIBC.fstatfs(fd, buf) != 0:
        # the file system could not be told (fstatfs refused): unknown, not "not sysfs"
        raise OSError(ctypes.get_errno(), 'fstatfs')
    if ctypes.c_long.from_buffer(buf).value != _SYSFS_MAGIC:
        return None
    return os.read(fd, 4096).decode('utf-8', 'replace').strip()


def _firmware_class_path(root_fd):
    """firmware_class.path as nv_rs_firmware_installed reads it: in init's root, else (not there) through this
    process's /sys, in both cases only from a file on sysfs. '' when the adapter takes it as unset; None when this
    process cannot tell what the adapter read."""
    fd = _open_in_init_root(root_fd, _FIRMWARE_CLASS_PATH, os.O_RDONLY | os.O_NONBLOCK)
    if fd == -errno.ENOENT or fd == -errno.ENOTDIR:
        try:
            fd = os.open(_FIRMWARE_CLASS_PATH, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
        except FileNotFoundError:
            return ''
        except OSError:
            return None
    elif fd < 0:
        return None
    try:
        text = _sysfs_text(fd)
    except OSError:
        return None
    finally:
        os.close(fd)
    return '' if text is None else text


def _gsp_firmware_installed(version):
    # Same directories and order as nv_rs_firmware_installed: firmware_class.path when set, then
    # /lib/firmware/updates/<release>, /lib/firmware/updates, /lib/firmware/<release>, /lib/firmware, looked up as
    # the firmware loader opens them: inside init's root (absolute symlinks included), and a relative
    # firmware_class.path from init's working directory on 7.3 and later.
    # True or False when known; None when only images of unknown loader support are present, or when this process
    # cannot reproduce the loader's lookup (then its own view does not decide).
    release = os.uname().release
    if not _in_initial_pid_namespace():
        # /proc/1 is then this namespace's init, not the one whose fs the adapter's loader uses
        return None
    try:
        root_fd = os.open(_INIT_ROOT, os.O_PATH | os.O_DIRECTORY | os.O_CLOEXEC)
    except OSError:
        return None
    try:
        return _gsp_firmware_installed_in(root_fd, release, version)
    finally:
        os.close(root_fd)


# PROC_PID_INIT_INO (include/linux/proc_ns.h): the inode of the initial PID namespace, the same on every kernel
_PROC_PID_INIT_INO = 0xEFFFFFFC


def _in_initial_pid_namespace():
    """Whether /proc/1 is the init whose fs the firmware loader uses: the procfs mounted here shows that init only when
    its PID 1 is in the initial PID namespace, and this process is there too. False when unknown."""
    try:
        return all(os.stat(f'/proc/{pid}/ns/pid').st_ino == _PROC_PID_INIT_INO for pid in ('1', 'self'))
    except OSError:
        return False


def _gsp_firmware_installed_in(root_fd, release, version):
    custom = _firmware_class_path(root_fd)
    dirs = [f'/lib/firmware/updates/{release}', '/lib/firmware/updates', f'/lib/firmware/{release}', '/lib/firmware']
    # a custom directory this process cannot establish (the parameter's source not reproducible, or a relative one
    # whose base, init's working directory, is unknown) leaves only that one directory unknown: the standard ones are
    # still searched, and an image found there decides
    custom_unknown = custom is None
    custom = (custom or '').rstrip('\n/')
    if custom:
        if custom.startswith('/') or not _kernel_opens_firmware_with_init_cwd(release):
            dirs.insert(0, custom)
        else:
            cwd = _init_cwd_in_root()
            if cwd is None:
                custom_unknown = True
            else:
                dirs.insert(0, f"{cwd.rstrip('/')}/{custom}")
    names = [f'{ns}/{version}/gsp_{chip}.bin' for ns in ('nvidia', 'nvdriver') for chip in ('ga10x', 'tu10x')]
    supported, unknown = _firmware_suffixes()

    def present(suffixes):
        seen_unknown = False
        for d in dirs:
            for name in names:
                for suffix in suffixes:
                    found = _is_file_in_init_root(root_fd, f'{d}/{name}{suffix}')
                    if found:
                        return True
                    seen_unknown = seen_unknown or found is None
        return None if seen_unknown else False

    found = present(supported)
    if found is not False:
        return found
    if custom_unknown:
        return None
    return None if present(unknown) is not False else False


def expected_default_versions():
    """Versions the driver may answer; more than one only when firmware loader support is unknown."""
    p = pathlib.Path('/sys/module/nvidia_rs/parameters')
    dv = _read_optional_text(p / 'driver_version', '580.178.04')
    if not dv or dv == 'auto':
        # Mirror nv_rs_core::rmapi::client::default_auto_driver_version: with ga10x_gsp
        # enabled (the default) GA10x GSP-RM always boots an R580 image, so auto is 580.
        ga10x_gsp = _read_optional_text(p / 'ga10x_gsp', 'Y').lower() in ('y', '1', 'true')
        abi = _read_optional_text(p / 'gsp_abi', '620')
        fallback = b'580.178.04' if ga10x_gsp or abi == '580' else b'620.73.04'
        if not ga10x_gsp:
            return (fallback,)
        # Mirror auto_default_version_for_abi in kernel/rmapi_node.rs: with ga10x_gsp enabled and
        # no 580.178.04 GSP-RM image installed, a host carrying 580.196.07 images answers 580.196.07.
        has_178 = _gsp_firmware_installed('580.178.04')
        if has_178 is True:
            return (fallback,)
        has_196 = _gsp_firmware_installed('580.196.07')
        if has_196 is False:
            return (fallback,)
        if has_178 is False and has_196 is True:
            return (b'580.196.07',)
        return (b'580.196.07', fallback)
    return (dv.encode(),)


def is_strict_mode():
    p = pathlib.Path('/sys/module/nvidia_rs/parameters/strict_version_check')
    return _read_optional_text(p, '').lower() in ('y', '1', 'true')


def main():
    checks = []
    exp_vers = expected_default_versions()
    fd = None
    other = None
    try:
        fd = os.open('/dev/nvidia-rsctl', os.O_RDWR)
        other = os.open('/dev/nvidia-rsctl', os.O_RDWR)
        b = bytearray(72)
        struct.pack_into('<I', b, 0, ord('2'))
        call(fd, 210, b)
        exp_ver = bytes(b[8:]).split(b'\0')[0]
        if len(exp_vers) == 1:
            check(checks, 'version query', exp_ver in exp_vers)
        else:
            # which default the driver must answer could not be established (firmware lookup not reproducible here):
            # the answer is one of the candidates, but the exact version is not certified
            names = '/'.join(v.decode() for v in exp_vers)
            check(checks, f'version query (exact version indeterminate: {names})', exp_ver in exp_vers)
            checks[-1]['indeterminate'] = True
        bad = bytearray(72)
        bad[8:12] = b'bad\0'
        expect_errno(checks, 'mismatched version EINVAL', lambda: call(fd, 210, bad), errno.EINVAL)
        check(checks, 'mismatch still copies correct version', bytes(bad[8:]).split(b'\0')[0] == exp_ver)
        if not is_strict_mode():
            n1 = bytearray(72)
            n1[8:19] = b'580.178.04\0'
            call(fd, 210, n1)
            check(checks, 'permissive negotiate fd', bytes(n1[8:]).split(b'\0')[0] == b'580.178.04')
            n2 = bytearray(72)
            n2[8:19] = b'570.124.06\0'
            call(other, 210, n2)
            check(checks, 'permissive negotiate other', bytes(n2[8:]).split(b'\0')[0] == b'570.124.06')
            q1 = bytearray(72)
            struct.pack_into('<I', q1, 0, ord('2'))
            call(fd, 210, q1)
            check(checks, 'per-file version query fd', bytes(q1[8:]).split(b'\0')[0] == b'580.178.04')
            q2 = bytearray(72)
            struct.pack_into('<I', q2, 0, ord('2'))
            call(other, 210, q2)
            check(checks, 'per-file version query other', bytes(q2[8:]).split(b'\0')[0] == b'570.124.06')
        h = root(checks, fd)
        g = root(checks, other)
        check(checks, 'per-file roots distinct', h != g)
        c = bytearray(struct.pack('<IIIIQII', h, h, 0xd02, 0, 0, 0, 0))
        call(other, 0x2a, c)
        check(checks, 'foreign client rejected', struct.unpack_from('<I', c, 28)[0] == 0x23)
        e = bytearray(struct.pack('<IIII', h, 0, 1234, 0))
        call(fd, 206, e)
        check(checks, 'event allocation', struct.unpack_from('<I', e, 12)[0] == 0)
        dup = bytearray(struct.pack('<IIII', h, 0, 1234, 0))
        call(fd, 206, dup)
        check(checks, 'duplicate event status', struct.unpack_from('<I', dup, 12)[0] == 0x1a)
        d = bytearray(48)
        struct.pack_into('<IIII', d, 0, h, h, 100, 0x80)
        call(fd, 0x2b, d)
        check(checks, 'unimplemented GPU allocation returns NOT_SUPPORTED', struct.unpack_from('<I', d, 40)[0] == 0x56)
        invalid = bytearray(struct.pack('<IIIIQII', h, h, 0xde000001, 0, 1, 1, 0))
        call(fd, 0x2a, invalid)
        check(checks, 'nested copy fault NV_INVALID_ADDRESS', struct.unpack_from('<I', invalid, 28)[0] == 0x1e)
        expect_errno(checks, 'malformed control wrapper EINVAL', lambda: call(fd, 0x2a, bytearray(31)), errno.EINVAL)
        expect_errno(checks, 'unknown request ENOTTY', lambda: call(fd, 0, bytearray()), errno.ENOTTY)
        f = bytearray(struct.pack('<IIII', h, 0xdeadbeef, h, 0))
        call(fd, 0x29, f)
        check(checks, 'root free ignores unused parent', struct.unpack_from('<I', f, 12)[0] == 0)
        free_event = bytearray(struct.pack('<IIII', h, 0, 1234, 0))
        call(fd, 207, free_event)
        check(checks, 'root free purges client events', struct.unpack_from('<I', free_event, 12)[0] == 0x28)
        for _ in range(100):
            handle = root(checks, fd)
            f = bytearray(struct.pack('<IIII', handle, 0, handle, 0))
            call(fd, 0x29, f)
            if struct.unpack_from('<I', f, 12)[0] != 0:
                raise RuntimeError('repeated client lifecycle free failed')
        check(checks, '100 repeated client lifecycles', True)
    finally:
        if other is not None:
            os.close(other)
        if fd is not None:
            os.close(fd)

    mod_path = R / 'kernel-open/nvidia_rs.ko'
    try:
        mod_sha = hashlib.sha256(mod_path.read_bytes()).hexdigest()
    except OSError:
        mod_sha = None
    report = {
        'scope': 'Live execution of isolated Rust control module, not GPU/CUDA behavior. No proprietary kernel implementation used by these ioctls.',
        'passed': bool(checks) and all(c['passed'] for c in checks),
        # checks that passed without certifying their exact expectation
        'indeterminate': [c['check'] for c in checks if c.get('indeterminate')],
        'checks': checks,
        'module_sha256': mod_sha,
        'loaded_module_version': _read_optional_text(pathlib.Path('/sys/module/nvidia_rs/version'), 'unknown'),
        'original_nvidia_version': _read_optional_text(pathlib.Path('/sys/module/nvidia/version'), 'unloaded'),
    }
    print(json.dumps(report, indent=2))
    return 0 if report['passed'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
