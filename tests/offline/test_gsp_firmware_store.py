#!/usr/bin/env python3
"""Exercise the production lookup, installer and initramfs drop-in."""
import errno
import contextlib
import hashlib
import importlib.util
import json
import multiprocessing
import os
from pathlib import Path
import select
import shutil
import subprocess
import sys
import tempfile
import traceback
from types import SimpleNamespace
import unittest
from unittest import mock

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[2]
INSTALLER = ROOT / "tools/install_gsp_firmware.py"
SPEC = importlib.util.spec_from_file_location("install_gsp_firmware", INSTALLER)
installer = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(installer)
STORE_LOCK = Path("usr/lib/firmware/nvdriver/.install.lock")
INCOMPLETE_MARKER = ".install-incomplete"
REAL_FSTAT = os.fstat
REAL_EUID = os.geteuid()
SUBPROCESS_TIMEOUT = 60


def install_and_report(source, destination, report, directory_fd):
    os.close(directory_fd)
    try:
        report.send((installer.install_archives([source], destination), None))
    except Exception:
        report.send((None, traceback.format_exc()))
    finally:
        report.close()


def synchronized_install(source, destination, role, events, results):
    chmod, replace, flock = installer.os.fchmod, installer.os.replace, installer.fcntl.flock
    staged, published = False, False

    def wait(name):
        if not events[name].wait(10):
            raise AssertionError(f"timed out waiting for {name}")

    def pause_stage(fd, mode):
        nonlocal staged
        chmod(fd, mode)
        if not staged:
            staged = True
            events["stage_reached"].set()
            wait("release_stage")

    def pause_publication(source_path, destination_path):
        nonlocal published
        replace(source_path, destination_path)
        if not published:
            published = True
            events["publication_reached"].set()
            wait("release_publication")

    def observe_lock(fd, operation):
        for signal in ("stage_blocked", "publication_blocked"):
            if signal == "publication_blocked":
                wait("probe_publication")
            try:
                flock(fd, operation | installer.fcntl.LOCK_NB)
            except BlockingIOError:
                events[signal].set()
            else:
                flock(fd, installer.fcntl.LOCK_UN)
                raise AssertionError(f"destination lock was not held during {signal}")
        flock(fd, operation)

    try:
        if role == "first":
            with mock.patch.object(installer.os, "fchmod", side_effect=pause_stage), \
                    mock.patch.object(installer.os, "replace", side_effect=pause_publication):
                versions = installer.install_archives([source], destination)
        else:
            with mock.patch.object(installer.fcntl, "flock", side_effect=observe_lock):
                versions = installer.install_archives([source], destination)
        results.put((role, versions, None))
    except Exception:
        results.put((role, None, traceback.format_exc()))


class FirmwareStoreTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.build = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.build.cleanup)
        cls.loader = Path(cls.build.name) / "request"
        subprocess.run([
            os.environ.get("CC", "cc"), "-std=c11", "-O2", "-Wall", "-Wextra", "-Werror",
            str(ROOT / "tests/firmware-store/request.c"), "-o", str(cls.loader),
        ], check=True, timeout=SUBPROCESS_TIMEOUT)

    def setUp(self):
        old_umask = os.umask(0o022)
        self.addCleanup(os.umask, old_umask)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.dest = self.root / "package"
        self.firmware = self.dest / "usr/lib/firmware"

    def archive(self, version):
        source = self.root / ("archive-" + version)
        records = []
        for relative, kind, data in (
            ("files/firmware/gsp_ga10x.bin", "standalone", b"GSP-GA:" + version.encode()),
            ("files/firmware/gsp_tu10x.bin", "standalone", b"GSP-TU:" + version.encode()),
            ("licenses/LICENSE", "license", b"Fixture redistribution notice"),
        ):
            path = source / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            records.append(dict(
                path=relative, type=kind, source_path=relative.split("/", 1)[1],
                size=len(data), sha256=hashlib.sha256(data).hexdigest(),
            ))
        manifest = dict(schema=1, status="ready", version=version, architecture="x86_64",
                        files=records, redistribution_notices=["LICENSE"])
        (source / "manifest.json").write_text(json.dumps(manifest))
        return source

    def write(self, relative, data):
        path = self.firmware / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return path

    def installed_files(self, destination=None):
        destination = self.dest if destination is None else destination
        return {path.relative_to(destination): path.read_bytes()
                for path in destination.rglob("*")
                if path.is_file() and path.relative_to(destination) != STORE_LOCK}

    def request(self, name, error=0, private_error=0):
        output = subprocess.check_output(
            [self.loader, self.firmware, name, str(error), str(private_error)],
            text=True, timeout=SUBPROCESS_TIMEOUT)
        return tuple(map(int, output.split()))

    def test_stock_precedes_private_store_for_both_families_and_abis(self):
        for version in ("580.178.04", "580.196.07", "620.70.06", "620.73.04", "620.85.02"):
            for image in sorted(installer.GSP_IMAGES):
                with self.subTest(version=version, image=image):
                    self.write(f"nvdriver/{version}/{image}", b"private")
                    self.write(f"nvidia/{version}/{image}", b"stock")
                    self.assertEqual(self.request(f"nvidia/{version}/{image}"), (0, 0, 1, 5, 115))

    def test_stock_helper_precedes_private_store_when_stock_file_is_missing(self):
        for version in ("580.178.04", "580.196.07", "620.70.06", "620.73.04", "620.85.02"):
            for image in sorted(installer.GSP_IMAGES):
                with self.subTest(version=version, image=image):
                    private = self.write(f"nvdriver/{version}/{image}", b"untrusted")
                    private.chmod(0o666)
                    self.write(f"helper/nvidia/{version}/{image}", b"helper")
                    self.assertFalse((self.firmware / f"nvidia/{version}/{image}").exists())
                    self.assertEqual(self.request(f"nvidia/{version}/{image}"), (0, 0, 1, 6, 104))

    def test_missing_private_image_uses_same_release_stock(self):
        self.write("nvidia/580.196.07/gsp_ga10x.bin", b"stock")
        self.assertEqual(self.request("nvidia/580.196.07/gsp_ga10x.bin"), (0, 0, 1, 5, 115))

    def test_explicit_580_196_does_not_select_private_580_178(self):
        self.write("nvdriver/580.178.04/gsp_ga10x.bin", b"baseline")
        self.write("nvidia/580.196.07/gsp_ga10x.bin", b"selected")
        self.assertEqual(self.request("nvidia/580.196.07/gsp_ga10x.bin"), (0, 0, 1, 8, 115))

    def test_stock_errors_are_not_hidden_by_private_fallback(self):
        self.write("nvdriver/580.178.04/gsp_ga10x.bin", b"private")
        for error in (errno.EIO, errno.EACCES, errno.ENOMEM):
            with self.subTest(error=error):
                self.assertEqual(self.request("nvidia/580.178.04/gsp_ga10x.bin", -error),
                                 (-error, 0, 1, 0, -1))

    def test_private_errors_propagate_after_the_stock_request(self):
        for error in (errno.EIO, errno.EACCES, errno.ENOMEM):
            with self.subTest(error=error):
                self.assertEqual(self.request("nvidia/580.178.04/gsp_ga10x.bin",
                                              private_error=-error),
                                 (-error, 1, 1, 0, -1))

    def test_missing_both_images_preserves_error_and_empty_output(self):
        self.assertEqual(self.request("nvidia/620.70.06/gsp_tu10x.bin"),
                          (-errno.ENOENT, 1, 1, 0, -1))

    def test_overlong_private_path_is_rejected_without_truncation(self):
        name = "nvidia/" + "5" * 240 + "/gsp_ga10x.bin"
        self.assertEqual(self.request(name), (-errno.ENAMETOOLONG, 0, 1, 0, -1))

    def test_overlong_private_path_does_not_block_a_stock_image(self):
        name = "nvidia/" + "5" * 240 + "/gsp_ga10x.bin"
        self.write(name, b"stock")
        self.assertEqual(self.request(name), (0, 0, 1, 5, 115))

    def test_companion_and_other_names_keep_existing_lookup(self):
        for name in ("nvidia/ad102/gsp/booter_load-580.bin", "nvidia-rs/gv100.bin",
                     "nvidia/580.178.04/other.bin"):
            with self.subTest(name=name):
                self.write(name, b"original")
                if name.startswith("nvidia/"):
                    self.write(name.replace("nvidia/", "nvdriver/", 1), b"private")
                self.assertEqual(self.request(name), (0, 0, 1, 8, 111))

    def test_releases_survive_source_removal_and_stock_upgrade(self):
        archives = [self.archive(version) for version in ("580.178.04", "620.70.06")]
        self.assertEqual(installer.install_archives(archives, self.dest), ["580.178.04", "620.70.06"])
        for archive in archives:
            version = json.loads((archive / "manifest.json").read_text())["version"]
            for image in installer.GSP_IMAGES:
                staged = self.firmware / "nvdriver" / version / image
                self.assertFalse(staged.is_symlink())
                self.assertEqual(staged.read_bytes(), (archive / "files/firmware" / image).read_bytes())
                self.assertEqual(staged.stat().st_mode & 0o777, 0o644)
            self.assertTrue((self.dest / "usr/share/licenses/nvdriver-firmware" /
                             version / "LICENSE").is_file())
            self.assertTrue((self.dest / "usr/share/nvdriver/firmware" /
                             version / "manifest.json").is_file())
            shutil.rmtree(archive)
        self.write("nvidia/580.178.04/gsp_ga10x.bin", b"old stock")
        shutil.rmtree(self.firmware / "nvidia")
        self.write("nvidia/620.73.04/gsp_ga10x.bin", b"new stock")
        self.assertEqual(self.request("nvidia/580.178.04/gsp_ga10x.bin")[:3], (0, 1, 1))
        self.assertEqual(self.request("nvidia/620.70.06/gsp_tu10x.bin")[:3], (0, 1, 1))

    def test_corrupt_later_archive_does_not_replace_any_installed_file(self):
        old = self.write("nvdriver/580.178.04/gsp_ga10x.bin", b"installed")
        first, second = self.archive("580.178.04"), self.archive("620.70.06")
        (second / "files/firmware/gsp_tu10x.bin").write_bytes(b"corrupt")
        with self.assertRaisesRegex(ValueError, "verification failed"):
            installer.install_archives([first, second], self.dest)
        self.assertEqual(old.read_bytes(), b"installed")
        self.assertFalse((self.firmware / "nvdriver/620.70.06").exists())

    def assert_changed_source_rejected(self, relative, kind="same-size", archive_index=0):
        archives = [self.archive(version) for version in ("580.178.04", "620.70.06")]
        old = self.write("nvdriver/580.178.04/gsp_ga10x.bin", b"installed")
        plan_archive = installer.plan_archive

        def changed_plan(source):
            plan = plan_archive(source)
            if source == archives[-1]:
                target = archives[archive_index] / relative
                if kind == "symlink":
                    private = self.root / "private"
                    private.write_bytes(b"private contents")
                    private.chmod(0o600)
                    target.unlink()
                    target.symlink_to(private)
                elif kind == "size":
                    target.write_bytes(b"changed")
                else:
                    target.write_bytes(b"x" * target.stat().st_size)
            return plan

        with mock.patch.object(installer, "plan_archive", side_effect=changed_plan):
            with self.assertRaisesRegex(ValueError, "verification failed|not root-controlled"):
                installer.install_archives(archives, self.dest)
        installed = self.installed_files()
        self.assertEqual(installed, {old.relative_to(self.dest): b"installed"})

    def test_same_size_image_change_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("files/firmware/gsp_ga10x.bin")

    def test_resized_image_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("files/firmware/gsp_ga10x.bin", kind="size")

    def test_symlink_swap_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("files/firmware/gsp_ga10x.bin", kind="symlink")

    def test_later_image_change_does_not_publish_earlier_files(self):
        self.assert_changed_source_rejected("files/firmware/gsp_tu10x.bin")

    def test_later_archive_change_does_not_publish_earlier_files(self):
        self.assert_changed_source_rejected("files/firmware/gsp_ga10x.bin", archive_index=1)

    def test_license_change_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("licenses/LICENSE")

    def test_manifest_change_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("manifest.json")

    @contextlib.contextmanager
    def root_owned_tree(self, owner_path=None, writable_path=None):
        lstat = Path.lstat
        fstat = os.fstat

        def metadata(path):
            info = lstat(path)
            return SimpleNamespace(
                st_uid=1000 if path == owner_path else 0,
                st_mode=info.st_mode | (0o020 if path == writable_path else 0),
            )

        def descriptor_metadata(fd):
            info = fstat(fd)
            # Translate only this caller's fixture ownership in simulated root mode.
            # Foreign owners and all real descriptor type/permission bits survive.
            if os.geteuid() == 0 and info.st_uid == REAL_EUID:
                fields = list(info)
                fields[4] = 0
                return os.stat_result(fields)
            return info

        with mock.patch.object(Path, "lstat", new=metadata), \
                mock.patch.object(os, "fstat", new=descriptor_metadata):
            yield

    def test_privileged_install_accepts_root_owned_inputs_under_sticky_parent(self):
        source = self.archive("580.178.04")
        with mock.patch.object(installer.os, "geteuid", return_value=0), self.root_owned_tree():
            self.assertEqual(installer.install_archives([source], self.dest), ["580.178.04"])

    def test_privileged_install_rejects_untrusted_input_owner(self):
        source = self.archive("580.178.04")
        manifest = source / "manifest.json"
        for path in (self.root, source, manifest, source / "files/firmware/gsp_ga10x.bin"):
            with self.subTest(path=path):
                with mock.patch.object(installer.os, "geteuid", return_value=0), \
                        self.root_owned_tree(owner_path=path), \
                        mock.patch.object(Path, "read_bytes", autospec=True,
                                          side_effect=Path.read_bytes) as read:
                    with self.assertRaisesRegex(ValueError, "not root-controlled"):
                        installer.install_archives([source], self.dest)
                    if path in (self.root, source, manifest):
                        read.assert_not_called()
                self.assertFalse(self.dest.exists())

    def test_privileged_install_rejects_writable_inputs(self):
        source = self.archive("580.178.04")
        for path in (self.root, source, source / "manifest.json",
                     source / "files/firmware/gsp_ga10x.bin"):
            with self.subTest(path=path):
                with mock.patch.object(installer.os, "geteuid", return_value=0), \
                        self.root_owned_tree(writable_path=path):
                    with self.assertRaisesRegex(ValueError, "not root-controlled"):
                        installer.install_archives([source], self.dest)
                self.assertFalse(self.dest.exists())

    def test_privileged_install_rejects_manifest_symlink(self):
        source = self.archive("580.178.04")
        manifest = source / "manifest.json"
        manifest.rename(source / "original-manifest.json")
        manifest.symlink_to("original-manifest.json")
        with mock.patch.object(installer.os, "geteuid", return_value=0), self.root_owned_tree():
            with self.assertRaisesRegex(ValueError, "not root-controlled"):
                installer.install_archives([source], self.dest)
        self.assertFalse(self.dest.exists())

    def test_privileged_install_rejects_source_symlink(self):
        source = self.archive("580.178.04")
        link = self.root / "linked-source"
        link.symlink_to(source, target_is_directory=True)
        with mock.patch.object(installer.os, "geteuid", return_value=0), self.root_owned_tree():
            with self.assertRaisesRegex(ValueError, "not root-controlled"):
                installer.install_archives([link], self.dest)
        self.assertFalse(self.dest.exists())

    def test_unprivileged_package_staging_accepts_user_owned_source(self):
        source = self.archive("580.178.04")

        def descriptor_metadata(fd):
            info = REAL_FSTAT(fd)
            if info.st_uid == REAL_EUID:
                fields = list(info)
                fields[4] = 1000
                return os.stat_result(fields)
            return info

        with mock.patch.object(installer.os, "geteuid", return_value=1000), \
                mock.patch.object(installer.os, "fstat", new=descriptor_metadata):
            self.assertEqual(installer.install_archives([source], self.dest), ["580.178.04"])

    def test_privileged_install_rejects_untrusted_destination_directories(self):
        source = self.archive("580.178.04")
        cases = (
            (".", "owner"),
            ("usr/lib/firmware", "writable"),
            ("usr/lib/firmware/nvdriver", "symlink"),
            ("usr/share/licenses", "symlink"),
            ("usr/share/nvdriver", "writable"),
        )
        for index, (relative, kind) in enumerate(cases):
            with self.subTest(relative=relative, kind=kind):
                destination = self.root / f"destination-{index}"
                destination.mkdir()
                old = destination / "installed"
                old.write_bytes(b"unchanged")
                entry = destination / relative
                outside = self.root / f"outside-{index}"
                if kind == "symlink":
                    outside.mkdir()
                    entry.parent.mkdir(parents=True, exist_ok=True)
                    entry.symlink_to(outside, target_is_directory=True)
                else:
                    entry.mkdir(parents=True, exist_ok=True)
                with mock.patch.object(installer.os, "geteuid", return_value=0), \
                        self.root_owned_tree(
                            owner_path=entry if kind == "owner" else None,
                            writable_path=entry if kind == "writable" else None):
                    with self.assertRaisesRegex(ValueError, "not root-controlled"):
                        installer.install_archives([source], destination)
                files = self.installed_files(destination)
                self.assertEqual(files, {Path("installed"): b"unchanged"})
                if kind == "symlink":
                    self.assertEqual(list(outside.iterdir()), [])

    def test_privileged_install_rejects_writable_sticky_output_directories(self):
        source = self.archive("580.178.04")
        license_path = source / "licenses/nested/LICENSE"
        license_path.parent.mkdir()
        (source / "licenses/LICENSE").rename(license_path)
        manifest_path = source / "manifest.json"
        manifest = json.loads(manifest_path.read_text())
        for record in manifest["files"]:
            if record["type"] == "license":
                record["path"] = "licenses/nested/LICENSE"
        manifest_path.write_text(json.dumps(manifest))
        directories = (
            "usr/lib/firmware/nvdriver",
            "usr/lib/firmware/nvdriver/580.178.04",
            "usr/share/licenses/nvdriver-firmware/580.178.04/nested",
            "usr/share/nvdriver/firmware/580.178.04",
        )
        for index, relative in enumerate(directories):
            for mode in (0o1777, 0o1775):
                with self.subTest(relative=relative, mode=oct(mode)):
                    destination = self.root / f"sticky-destination-{index}-{mode:o}"
                    entry = destination / relative
                    entry.mkdir(parents=True)
                    entry.chmod(mode)
                    (destination / "installed").write_bytes(b"unchanged")
                    with mock.patch.object(installer.os, "geteuid", return_value=0), \
                            self.root_owned_tree(), \
                            mock.patch.object(installer.os, "replace") as publish:
                        with self.assertRaisesRegex(ValueError, "not root-controlled"):
                            installer.install_archives([source], destination)
                        publish.assert_not_called()
                    self.assertEqual(self.installed_files(destination),
                                     {Path("installed"): b"unchanged"})
                    self.assertEqual(entry.stat().st_mode & 0o7777, mode)
                    lock = destination / STORE_LOCK
                    if index == 0:
                        self.assertFalse(lock.exists())
                    else:
                        fd = os.open(lock, os.O_RDWR | os.O_NOFOLLOW)
                        try:
                            installer.fcntl.flock(
                                fd, installer.fcntl.LOCK_EX | installer.fcntl.LOCK_NB)
                        finally:
                            os.close(fd)

    def test_privileged_destination_creation_checks_after_parent_traversal(self):
        source = self.archive("580.178.04")
        unsafe = self.root / "unsafe"
        unsafe.mkdir(mode=0o755)
        unsafe.chmod(0o777)
        missing = self.root / "missing"
        destination = missing / ".." / "unsafe"
        with mock.patch.object(installer.os, "geteuid", return_value=0), self.root_owned_tree():
            with self.assertRaisesRegex(ValueError, "not root-controlled"):
                installer.install_archives([source], destination)
        self.assertTrue(missing.is_dir())
        self.assertEqual(missing.stat().st_mode & 0o022, 0)
        self.assertEqual(list(unsafe.iterdir()), [])

    def test_failed_staging_releases_store_lock(self):
        self.assert_changed_source_rejected("files/firmware/gsp_ga10x.bin")
        fd = os.open(self.dest / STORE_LOCK, os.O_RDWR | os.O_NOFOLLOW)
        try:
            installer.fcntl.flock(fd, installer.fcntl.LOCK_EX | installer.fcntl.LOCK_NB)
        finally:
            os.close(fd)

    def test_public_directory_lock_does_not_block_installation(self):
        source = self.archive("580.178.04")
        store = (self.dest / STORE_LOCK).parent
        store.mkdir(parents=True, mode=0o755)
        store.chmod(0o755)
        directory_fd = os.open(store, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        context = multiprocessing.get_context("fork")
        receive, report = context.Pipe(duplex=False)
        process = context.Process(target=install_and_report,
                                  args=(source, self.dest, report, directory_fd))
        try:
            installer.fcntl.flock(directory_fd, installer.fcntl.LOCK_EX | installer.fcntl.LOCK_NB)
            process.start()
            report.close()
            self.assertTrue(receive.poll(10), "installer waited for the public directory lock")
            versions, error = receive.recv()
            self.assertIsNone(error, error)
            self.assertEqual(versions, ["580.178.04"])
            process.join(10)
            self.assertEqual(process.exitcode, 0)
        finally:
            if process.pid is not None:
                if process.is_alive():
                    process.terminate()
                process.join(10)
            os.close(directory_fd)
            receive.close()
            report.close()

    def test_private_lock_keeps_mode_and_inode_across_reinstall(self):
        source = self.archive("580.178.04")
        installer.install_archives([source], self.dest)
        lock = self.dest / STORE_LOCK
        first = lock.stat()
        self.assertEqual(first.st_mode & 0o777, 0o600)
        self.assertEqual(first.st_uid, REAL_EUID)
        lock.write_bytes(b"persistent coordination file")
        installer.install_archives([source], self.dest)
        second = lock.stat()
        self.assertEqual((second.st_dev, second.st_ino), (first.st_dev, first.st_ino))
        self.assertEqual(second.st_mode & 0o777, 0o600)
        self.assertEqual(lock.read_bytes(), b"persistent coordination file")

    def test_unsafe_existing_lock_rejected_before_locking(self):
        source = self.archive("580.178.04")
        cases = (0o644, 0o660, 0o601, "fifo", "symlink")
        for index, kind in enumerate(cases):
            with self.subTest(kind=kind):
                destination = self.root / f"unsafe-lock-{index}"
                lock = destination / STORE_LOCK
                lock.parent.mkdir(parents=True)
                if kind == "fifo":
                    os.mkfifo(lock, 0o600)
                elif kind == "symlink":
                    target = self.root / "lock-target"
                    target.write_bytes(b"unchanged")
                    target.chmod(0o600)
                    lock.symlink_to(target)
                else:
                    lock.write_bytes(b"unchanged")
                    lock.chmod(kind)
                    previous = lock.stat()
                with mock.patch.object(installer.fcntl, "flock") as acquire:
                    with self.assertRaises((ValueError, OSError)):
                        installer.install_archives([source], destination)
                    acquire.assert_not_called()
                if isinstance(kind, int):
                    self.assertEqual(lock.read_bytes(), b"unchanged")
                    self.assertEqual(lock.stat().st_mode & 0o777, kind)
                    self.assertEqual(lock.stat().st_ino, previous.st_ino)
                elif kind == "symlink":
                    self.assertTrue(lock.is_symlink())
                    self.assertEqual(target.read_bytes(), b"unchanged")
                else:
                    self.assertTrue(lock.is_fifo())
                self.assertEqual(self.installed_files(destination), {})

    def test_foreign_lock_owner_rejected_using_real_fstat(self):
        source = self.archive("580.178.04")
        lock = self.dest / STORE_LOCK
        lock.parent.mkdir(parents=True)
        lock.write_bytes(b"unchanged")
        lock.chmod(0o600)
        self.assertEqual(lock.stat().st_uid, REAL_EUID)
        other_uid = 0 if REAL_EUID != 0 else 1
        with self.root_owned_tree(), \
                mock.patch.object(installer.os, "geteuid", return_value=other_uid), \
                mock.patch.object(installer.os, "fstat", wraps=REAL_FSTAT) as descriptor, \
                mock.patch.object(installer.fcntl, "flock") as acquire:
            with self.assertRaisesRegex(ValueError, "unsafe firmware store lock"):
                installer.install_archives([source], self.dest)
            descriptor.assert_called_once()
            acquire.assert_not_called()
        self.assertEqual(lock.read_bytes(), b"unchanged")
        self.assertEqual(self.installed_files(), {})

    def test_concurrent_installs_serialize_staging_and_publication(self):
        version = "580.178.04"
        first = self.archive(version)
        second = self.root / "second-archive"
        shutil.copytree(first, second)
        manifest_path = second / "manifest.json"
        manifest = json.loads(manifest_path.read_text())
        for record in manifest["files"]:
            path = second / record["path"]
            data = path.read_bytes() + b":second"
            path.write_bytes(data)
            record.update(size=len(data), sha256=hashlib.sha256(data).hexdigest())
        manifest_path.write_text(json.dumps(manifest))

        context = multiprocessing.get_context("fork")
        events = {name: context.Event() for name in (
            "stage_reached", "release_stage", "publication_reached", "release_publication",
            "stage_blocked", "probe_publication", "publication_blocked",
        )}
        results = context.Queue()
        processes = []
        try:
            first_process = context.Process(
                target=synchronized_install,
                args=(first, self.dest, "first", events, results),
            )
            first_process.start()
            processes.append(first_process)
            self.assertTrue(events["stage_reached"].wait(10), "first installer did not stage")
            second_process = context.Process(
                target=synchronized_install,
                args=(second, self.dest, "second", events, results),
            )
            second_process.start()
            processes.append(second_process)
            self.assertTrue(events["stage_blocked"].wait(10), "staging was not locked")
            events["release_stage"].set()
            self.assertTrue(events["publication_reached"].wait(10), "publication did not start")
            events["probe_publication"].set()
            self.assertTrue(events["publication_blocked"].wait(10), "publication was not locked")
            events["release_publication"].set()
            for process in processes:
                process.join(10)
                self.assertEqual(process.exitcode, 0, "installer process did not finish")
            outcomes = {role: (versions, error) for role, versions, error in (
                results.get(timeout=10), results.get(timeout=10),
            )}
            for role in ("first", "second"):
                versions, error = outcomes[role]
                self.assertIsNone(error, error)
                self.assertEqual(versions, [version])
        finally:
            events["release_stage"].set()
            events["probe_publication"].set()
            events["release_publication"].set()
            for process in processes:
                process.join(10)
                if process.is_alive():
                    process.terminate()
                    process.join(10)
            results.close()
            results.join_thread()

        expected = {
            Path("usr/lib/firmware/nvdriver") / version / image:
                (second / "files/firmware" / image).read_bytes()
            for image in installer.GSP_IMAGES
        }
        expected[Path("usr/share/licenses/nvdriver-firmware") / version / "LICENSE"] = \
            (second / "licenses/LICENSE").read_bytes()
        expected[Path("usr/share/nvdriver/firmware") / version / "manifest.json"] = \
            manifest_path.read_bytes()
        actual = self.installed_files()
        self.assertEqual(actual, expected)

    def test_partial_gsp_archive_rejected_before_installation(self):
        for image in sorted(installer.GSP_IMAGES):
            with self.subTest(image=image):
                source = self.archive("580.178.04")
                path = source / "manifest.json"
                manifest = json.loads(path.read_text())
                manifest["files"] = [record for record in manifest["files"]
                                     if Path(record["path"]).name != image]
                path.write_text(json.dumps(manifest))
                with self.assertRaisesRegex(ValueError, "incomplete GSP archive"):
                    installer.install_archives([source], self.dest)
                self.assertFalse(self.dest.exists())

    def test_partial_reinstall_preserves_installed_release(self):
        source = self.archive("580.178.04")
        installer.install_archives([source], self.dest)
        before = self.installed_files()
        path = source / "manifest.json"
        manifest = json.loads(path.read_text())
        manifest["files"] = [record for record in manifest["files"]
                             if Path(record["path"]).name != "gsp_tu10x.bin"]
        path.write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "incomplete GSP archive"):
            installer.install_archives([source], self.dest)
        after = self.installed_files()
        self.assertEqual(after, before)

    def test_missing_image_rejected_before_installation(self):
        source = self.archive("580.178.04")
        (source / "files/firmware/gsp_ga10x.bin").unlink()
        with self.assertRaisesRegex(ValueError, "missing archive"):
            installer.install_archives([source], self.dest)
        self.assertFalse(self.dest.exists())

    def test_directory_target_rejected_before_any_release_is_published(self):
        version_archives = [
            (version, self.archive(version))
            for version in ("580.178.04", "620.70.06")
        ]
        originals = [archive for _, archive in version_archives]
        updates = []
        for version, original in version_archives:
            updated = self.root / ("updated-" + version)
            shutil.copytree(original, updated)
            manifest_path = updated / "manifest.json"
            manifest = json.loads(manifest_path.read_text())
            for record in manifest["files"]:
                path = updated / record["path"]
                data = path.read_bytes() + b":updated"
                path.write_bytes(data)
                record.update(size=len(data), sha256=hashlib.sha256(data).hexdigest())
            manifest_path.write_text(json.dumps(manifest))
            updates.append(updated)

        targets = (
            "usr/lib/firmware/nvdriver/620.70.06/gsp_ga10x.bin",
            "usr/share/licenses/nvdriver-firmware/620.70.06/LICENSE",
            "usr/share/nvdriver/firmware/620.70.06/manifest.json",
        )
        for index, relative in enumerate(targets):
            with self.subTest(target=relative):
                destination = self.root / f"directory-target-{index}"
                installer.install_archives(originals, destination)
                target = destination / relative
                target.unlink()
                target.mkdir()
                (target / "keep").write_bytes(b"existing directory contents")
                before = self.installed_files(destination)
                before_paths = set(destination.rglob("*"))
                with mock.patch.object(installer.os, "replace", wraps=installer.os.replace) as publish:
                    with self.assertRaises((OSError, ValueError)) as raised:
                        installer.install_archives(updates, destination)
                    self.assertEqual(self.installed_files(destination), before)
                    publish.assert_not_called()
                self.assertIsInstance(raised.exception, ValueError)
                self.assertIn("firmware destination is a directory", str(raised.exception))
                self.assertEqual(set(destination.rglob("*")), before_paths)
                self.assertTrue(target.is_dir())

    def test_non_directory_targets_keep_atomic_replacement_semantics(self):
        source = self.archive("580.178.04")
        for kind in ("symlink", "fifo"):
            with self.subTest(kind=kind):
                destination = self.root / ("replace-target-" + kind)
                installer.install_archives([source], destination)
                manifest = destination / "usr/share/nvdriver/firmware/580.178.04/manifest.json"
                manifest.unlink()
                if kind == "symlink":
                    external = self.root / "untouched-directory"
                    external.mkdir()
                    (external / "keep").write_bytes(b"unchanged")
                    manifest.symlink_to(external, target_is_directory=True)
                else:
                    os.mkfifo(manifest, 0o600)
                self.assertEqual(installer.install_archives([source], destination), ["580.178.04"])
                self.assertFalse(manifest.is_symlink())
                self.assertEqual(manifest.read_bytes(), (source / "manifest.json").read_bytes())
                if kind == "symlink":
                    self.assertEqual((external / "keep").read_bytes(), b"unchanged")

    def test_invalid_manifest_and_license_rejected(self):
        for field, value in (("status", "redistribution-unconfirmed"), ("version", "../580"),
                             ("redistribution_notices", []),
                             ("redistribution_notices", ["absent-license"])):
            with self.subTest(field=field, value=value):
                source = self.archive("580.178.04")
                manifest = json.loads((source / "manifest.json").read_text())
                manifest[field] = value
                (source / "manifest.json").write_text(json.dumps(manifest))
                with self.assertRaises(ValueError):
                    installer.install_archives([source], self.dest)
                self.assertFalse(self.dest.exists())

    def test_cli_rejects_non_object_manifest_and_inventory_entries(self):
        source = self.archive("580.178.04")
        manifest_path = source / "manifest.json"
        manifest = json.loads(manifest_path.read_text())
        for value, diagnostic in (
            ([], "firmware manifest must be a JSON object"),
            ({**manifest, "files": [None]}, "firmware inventory entry 1 must be a JSON object"),
        ):
            with self.subTest(diagnostic=diagnostic):
                manifest_path.write_text(json.dumps(value))
                result = subprocess.run(
                    [sys.executable, INSTALLER, "--destdir", self.dest, source],
                    capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
                )
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(diagnostic, result.stderr)
                self.assertNotIn("Traceback", result.stderr)
                self.assertFalse(self.dest.exists())

    def test_duplicate_release_rejected_before_installation(self):
        source = self.archive("580.178.04")
        with self.assertRaisesRegex(ValueError, "duplicate firmware release"):
            installer.install_archives([source, source], self.dest)
        self.assertFalse(self.dest.exists())

    def test_archive_path_cannot_escape_source(self):
        source = self.archive("580.178.04")
        manifest = json.loads((source / "manifest.json").read_text())
        manifest["files"][0]["path"] = "files/../../gsp_ga10x.bin"
        (source / "manifest.json").write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "invalid archive path"):
            installer.install_archives([source], self.dest)
        self.assertFalse(self.dest.exists())

    def test_cli_reinstall_preserves_other_releases(self):
        first, second = self.archive("580.178.04"), self.archive("620.73.04")
        for sources in ([first, second], [first]):
            result = subprocess.run(
                [sys.executable, INSTALLER, "--destdir", self.dest, *sources],
                capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.request("nvidia/620.73.04/gsp_ga10x.bin")[:3], (0, 1, 1))

    def initramfs_dropin(self):
        source = (ROOT / "packaging/arch/51-nvdriver-firmware.conf").read_text()
        for path in ("/usr/lib/firmware/nvdriver", "/usr/lib/udev/rules.d",
                     "/usr/local/lib/udev/rules.d", "/etc/udev/rules.d", "/etc/nvdriver"):
            source = source.replace(path, str(self.dest / path.lstrip("/")))
        dropin = self.root / "50-nvdriver.conf"
        dropin.write_text(source)
        return dropin

    def initramfs_result(self, files_declaration="FILES=(/unrelated)"):
        return subprocess.run(
            ["bash", "-c", files_declaration + '; source "$1"; status=$?; '
             'printf "%s\\n" "${FILES[@]}"; exit "$status"',
             "bash", str(self.initramfs_dropin())],
            env=dict(os.environ, KERNELVERSION="none"), capture_output=True, text=True,
            check=False, timeout=10,
        )

    def initramfs_files(self):
        result = self.initramfs_result()
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()

    def test_initramfs_preserves_entries_without_private_store(self):
        self.assertEqual(self.initramfs_files(), ["/unrelated"])

    def test_initramfs_preserves_exported_indexed_files(self):
        image = str(self.write("nvdriver/580.178.04/gsp_ga10x.bin", b"image"))
        (self.dest / STORE_LOCK).touch(mode=0o600)
        for declaration, expected in (
            ('declare -ax FILES=(/unrelated "/another file")', ["/unrelated", "/another file"]),
            ('FILES="/unrelated /another"', ["/unrelated", "/another"]),
        ):
            with self.subTest(declaration=declaration):
                result = self.initramfs_result(declaration)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines(), expected + [image])

    def test_initramfs_accepts_trusted_empty_store_after_first_install_stops(self):
        source = self.archive("580.178.04")
        lock = self.dest / STORE_LOCK
        open_file = installer.os.open

        def interrupted_open(path, flags, *args, **kwargs):
            if Path(path) == lock:
                raise OSError("interrupted before lock creation")
            return open_file(path, flags, *args, **kwargs)

        with mock.patch.object(installer.os, "open", side_effect=interrupted_open):
            with self.assertRaisesRegex(OSError, "interrupted before lock creation"):
                installer.install_archives([source], self.dest)
        self.assertTrue(lock.parent.is_dir())
        self.assertEqual(list(lock.parent.iterdir()), [])
        self.assertEqual(self.initramfs_files(), ["/unrelated"])
        self.assertEqual(list(lock.parent.iterdir()), [])

        if REAL_EUID != 0:
            lock.parent.chmod(0o111)
            result = self.initramfs_result()
            self.assertNotEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), ["/unrelated"])
        lock.parent.chmod(0o1777)
        result = self.initramfs_result()
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines(), ["/unrelated"])

    def test_initramfs_missing_lock_rejects_hidden_contents_and_dangling_lock(self):
        for index, entry in enumerate((".hidden", "unexpected", "dangling-lock")):
            with self.subTest(entry=entry):
                self.dest = self.root / f"missing-lock-{index}"
                lock = self.dest / STORE_LOCK
                lock.parent.mkdir(parents=True)
                if entry == "dangling-lock":
                    lock.symlink_to(lock.parent / "absent-lock")
                else:
                    (lock.parent / entry).write_bytes(b"not an empty store")
                result = self.initramfs_result()
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines(), ["/unrelated"])

    def test_initramfs_includes_installed_and_compressed_images(self):
        expected = {"/unrelated"}
        for relative in ("580.178.04/gsp_ga10x.bin", "580.196.07/gsp_tu10x.bin.xz",
                         "620.73.04/gsp_ga10x.bin.zst"):
            expected.add(str(self.write("nvdriver/" + relative, b"image")))
        self.write("nvdriver/manifest.json", b"metadata")
        self.write("nvdriver/580.178.04/unrelated.bin", b"not GSP")
        self.write("nvdriver/not-a-release/gsp_ga10x.bin", b"not a release")
        self.write("nvdriver/580.178.04/nested/gsp_ga10x.bin", b"not a direct image")
        lock = self.dest / STORE_LOCK
        lock.touch(mode=0o600)
        self.assertEqual(set(self.initramfs_files()), expected)

    def test_initramfs_rejects_unsafe_paths_without_adding_files(self):
        source = self.archive("580.178.04")
        cases = (
            ("usr/lib/firmware/nvdriver", 0o1777),
            ("usr/lib/firmware/nvdriver", 0o1775),
            ("usr/lib/firmware/nvdriver/580.178.04", 0o1777),
            ("usr/lib/firmware", 0o777),
            ("usr/lib/firmware/nvdriver/580.178.04/gsp_ga10x.bin", 0o666),
            ("usr/lib/firmware/nvdriver/580.178.04", "symlink"),
            ("usr/lib/firmware/nvdriver/580.178.04/gsp_ga10x.bin", "symlink"),
            (str(STORE_LOCK), 0o644),
            (str(STORE_LOCK), "symlink"),
            (str(STORE_LOCK), "missing"),
        )
        for index, (relative, kind) in enumerate(cases):
            with self.subTest(path=relative, kind=kind):
                self.dest = self.root / f"unsafe-initramfs-{index}"
                installer.install_archives([source], self.dest)
                path = self.dest / relative
                if kind == "symlink":
                    target = path.with_name(path.name + ".original")
                    path.rename(target)
                    path.symlink_to(target)
                elif kind == "missing":
                    path.unlink()
                else:
                    path.chmod(kind)
                result = self.initramfs_result()
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines(), ["/unrelated"])
                if isinstance(kind, int):
                    self.assertEqual(path.stat().st_mode & 0o7777, kind)

    @unittest.skipUnless(REAL_EUID == 0, "real foreign-owner fixture requires chown")
    def test_initramfs_rejects_real_foreign_file_owner(self):
        source = self.archive("580.178.04")
        installer.install_archives([source], self.dest)
        path = self.firmware / "nvdriver/580.178.04/gsp_ga10x.bin"
        os.chown(path, 1, -1)
        try:
            result = self.initramfs_result()
            self.assertNotEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), ["/unrelated"])
        finally:
            os.chown(path, REAL_EUID, -1)

    def test_initramfs_holds_shared_lock_through_copy_and_repeated_source(self):
        source = self.archive("580.178.04")
        installer.install_archives([source], self.dest)
        copied = self.root / "copied"
        copied.mkdir()
        script = '''FILES=(/unrelated)
source "$1" || exit
printf 'ready %s\\n' "${#FILES[@]}"
read -r signal || exit
first_fd=$_nvdriver_firmware_lock_fd
source "$1" || exit
[[ $_nvdriver_firmware_lock_fd == "$first_fd" ]] || exit 2
(source "$1" && [[ ${#FILES[@]} == 3 ]]) || exit
for file in "${FILES[@]:1}"; do
    cp -- "$file" "$2/${file##*/}" || exit
done
printf 'copied\\n'
read -r signal
'''
        process = subprocess.Popen(["bash", "-c", script, "bash",
                                    str(self.initramfs_dropin()), str(copied)],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, text=True)
        lock_fd = os.open(self.dest / STORE_LOCK, os.O_RDONLY | os.O_NOFOLLOW)
        try:
            for expected in ("ready 3\n", "copied\n"):
                ready, _, _ = select.select([process.stdout], [], [], 10)
                self.assertTrue(ready, "initramfs reader did not reach " + expected.strip())
                self.assertEqual(process.stdout.readline(), expected)
                with self.assertRaises(BlockingIOError):
                    installer.fcntl.flock(lock_fd,
                                          installer.fcntl.LOCK_EX | installer.fcntl.LOCK_NB)
                process.stdin.write("continue\n")
                process.stdin.flush()
            _, errors = process.communicate(timeout=10)
            self.assertEqual(process.returncode, 0, errors)
            installer.fcntl.flock(lock_fd, installer.fcntl.LOCK_EX | installer.fcntl.LOCK_NB)
            for image in installer.GSP_IMAGES:
                self.assertEqual((copied / image).read_bytes(),
                                 (source / "files/firmware" / image).read_bytes())
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=10)
            os.close(lock_fd)

    def test_interrupted_publication_blocks_initramfs_until_affected_release_reinstalled(self):
        first = self.archive("580.178.04")
        other = self.archive("620.70.06")
        for fail_at in (1, 2, 4):
            with self.subTest(fail_at=fail_at):
                installer.install_archives([first], self.dest)
                marker = self.firmware / "nvdriver/580.178.04" / INCOMPLETE_MARKER
                other_marker = self.firmware / "nvdriver/620.70.06" / INCOMPLETE_MARKER
                self.assertFalse(marker.exists())
                replace = installer.os.replace
                replacements = 0

                def interrupt(
                    source,
                    destination,
                    _marker=marker,
                    _other_marker=other_marker,
                    _fail_at=fail_at,
                    _replace=replace,
                ):
                    nonlocal replacements
                    replacements += 1
                    self.assertTrue(_marker.is_file())
                    self.assertTrue(_other_marker.is_file())
                    if replacements == _fail_at:
                        raise OSError("publication interrupted")
                    _replace(source, destination)

                with mock.patch.object(installer.os, "replace", side_effect=interrupt):
                    with self.assertRaisesRegex(OSError, "publication interrupted"):
                        installer.install_archives([first, other], self.dest)
                self.assertEqual(replacements, fail_at)
                self.assertTrue(marker.is_file())
                self.assertTrue(other_marker.is_file())
                self.assertEqual(marker.stat().st_mode & 0o777, 0o600)
                result = self.initramfs_result()
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines(), ["/unrelated"])
                self.assertIn("reinstall incomplete release 580.178.04", result.stderr)
                installer.install_archives([other], self.dest)
                self.assertTrue(marker.is_file(), "an unrelated release cleared the marker")
                self.assertFalse(other_marker.exists())
                self.assertNotEqual(self.initramfs_result().returncode, 0)
                installer.install_archives([first], self.dest)
                self.assertFalse(marker.exists())
                self.assertEqual(len(self.initramfs_files()), 5)

    def test_runtime_reads_complete_image_after_interrupted_set_publication(self):
        version = "580.178.04"
        source = self.archive(version)
        installer.install_archives([source], self.dest)
        release = self.firmware / "nvdriver" / version
        previous = {name: (release / name).read_bytes() for name in installer.GSP_IMAGES}
        manifest_path = source / "manifest.json"
        manifest = json.loads(manifest_path.read_text())
        updated = {}
        for record in manifest["files"]:
            path = source / record["path"]
            data = b"new complete contents:" + path.read_bytes()
            path.write_bytes(data)
            record.update(size=len(data), sha256=hashlib.sha256(data).hexdigest())
            if path.name in installer.GSP_IMAGES:
                updated[path.name] = data
        manifest_path.write_text(json.dumps(manifest))
        installed_manifest = (self.dest / "usr/share/nvdriver/firmware" /
                              version / "manifest.json")
        previous_manifest = installed_manifest.read_bytes()
        replace = installer.os.replace
        published = []

        def interrupt_after_image(temporary, destination):
            replace(temporary, destination)
            published.append(destination.name)
            self.assertIn(destination.name, installer.GSP_IMAGES)
            data = updated[destination.name]
            self.assertEqual(destination.read_bytes(), data)
            self.assertTrue((release / INCOMPLETE_MARKER).is_file())
            self.assertEqual(self.request(f"nvidia/{version}/{destination.name}"),
                             (0, 1, 1, len(data), data[0]))
            raise OSError("interrupted after a complete image was published")

        with mock.patch.object(installer.os, "replace", side_effect=interrupt_after_image):
            with self.assertRaisesRegex(OSError, "after a complete image"):
                installer.install_archives([source], self.dest)
        self.assertEqual(len(published), 1)
        for name in installer.GSP_IMAGES:
            data = updated[name] if name in published else previous[name]
            self.assertEqual((release / name).read_bytes(), data)
            self.assertEqual(self.request(f"nvidia/{version}/{name}"),
                             (0, 1, 1, len(data), data[0]))
        self.assertEqual(installed_manifest.read_bytes(), previous_manifest)
        self.assertNotEqual(self.initramfs_result().returncode, 0)

    def test_marker_preparation_failure_removes_only_new_markers(self):
        versions = ("580.178.04", "620.70.06")
        sources = [self.archive(version) for version in versions]
        for failure in ("open", "unsafe", "fstat"):
            for earlier_marker in (False, True):
                with self.subTest(failure=failure, earlier_marker=earlier_marker):
                    self.dest = self.root / f"prepare-marker-{failure}-{earlier_marker}"
                    self.firmware = self.dest / "usr/lib/firmware"
                    installer.install_archives(sources, self.dest)
                    first = self.firmware / "nvdriver" / versions[0] / INCOMPLETE_MARKER
                    later = self.firmware / "nvdriver" / versions[1] / INCOMPLETE_MARKER
                    if earlier_marker:
                        first.write_bytes(b"previous interrupted installation")
                        first.chmod(0o600)
                        first_inode = first.stat().st_ino
                    if failure == "unsafe":
                        later.write_bytes(b"existing unsafe marker")
                        later.chmod(0o644)
                    before = self.installed_files()
                    before_paths = set(self.dest.rglob("*"))
                    open_file, fstat = installer.os.open, installer.os.fstat

                    def failing_open(path, flags, *args, _later=later, _open_file=open_file, **kwargs):
                        if Path(path) == _later:
                            raise PermissionError("marker creation denied")
                        return _open_file(path, flags, *args, **kwargs)

                    def failing_fstat(fd, _later=later, _fstat=fstat):
                        if os.readlink(f"/proc/self/fd/{fd}") == str(_later):
                            raise OSError("marker validation failed")
                        return _fstat(fd)

                    with contextlib.ExitStack() as contexts:
                        if failure == "open":
                            contexts.enter_context(mock.patch.object(
                                installer.os, "open", side_effect=failing_open))
                        elif failure == "fstat":
                            contexts.enter_context(mock.patch.object(
                                installer.os, "fstat", side_effect=failing_fstat))
                        publish = contexts.enter_context(mock.patch.object(installer.os, "replace"))
                        with self.assertRaises((OSError, ValueError)):
                            installer.install_archives(sources, self.dest)
                        publish.assert_not_called()
                    self.assertEqual(first.exists(), earlier_marker)
                    self.assertEqual(self.installed_files(), before)
                    self.assertEqual(set(self.dest.rglob("*")), before_paths)
                    if earlier_marker:
                        self.assertEqual(first.stat().st_ino, first_inode)
                    elif failure != "unsafe":
                        self.assertEqual(len(self.initramfs_files()), 5)

    def test_unsafe_publication_marker_rejected_before_replacement(self):
        source = self.archive("580.178.04")
        for index, kind in enumerate(("symlink", "fifo", 0o644)):
            with self.subTest(kind=kind):
                destination = self.root / f"unsafe-marker-{index}"
                marker = (destination / "usr/lib/firmware/nvdriver/580.178.04" /
                          INCOMPLETE_MARKER)
                marker.parent.mkdir(parents=True)
                if kind == "symlink":
                    target = self.root / "marker-target"
                    target.write_bytes(b"unchanged")
                    marker.symlink_to(target)
                elif kind == "fifo":
                    os.mkfifo(marker, 0o600)
                else:
                    marker.touch(mode=kind)
                    marker.chmod(kind)
                with mock.patch.object(installer.os, "replace") as publish:
                    with self.assertRaises((OSError, ValueError)):
                        installer.install_archives([source], destination)
                    publish.assert_not_called()
                if kind == "symlink":
                    self.assertEqual(target.read_bytes(), b"unchanged")


class RootFirmwareStoreTests(FirmwareStoreTests):
    """Repeat the full suite with the root-only validation paths enabled."""

    def setUp(self):
        super().setUp()
        contexts = contextlib.ExitStack()
        self.addCleanup(contexts.close)
        contexts.enter_context(self.root_owned_tree())
        contexts.enter_context(mock.patch.object(installer.os, "geteuid", return_value=0))


if __name__ == "__main__":
    unittest.main(verbosity=2)
