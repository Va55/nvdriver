"""Offline status and consumer contract tests using synthetic sysfs."""

import errno
import io
import json
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import nvdriver_status as status

SOURCE = Path(status.__file__)
CONSUMER_FIXTURE = Path(__file__).with_name("fixtures") / "nvdriver_status_v1.json"
MAX_FIXTURE_BYTES = 64 * 1024
MAX_JSON_INTEGER = (1 << 53) - 1
TEMPERATURE_FILE = "temp3_input"
TARGET_BDF = "0000:04:00.0"
PEER_BDF = "0001:04:00.0"


def _load_consumer_fixture(path):
    with path.open("rb") as source:
        raw = source.read(MAX_FIXTURE_BYTES + 1)
    if len(raw) > MAX_FIXTURE_BYTES:
        raise ValueError("consumer fixture is too large")
    fixture = json.loads(raw)
    version = fixture.get("schema_version") if isinstance(fixture, dict) else None
    if type(version) is not int or version != 1:
        raise ValueError("unsupported consumer fixture version")
    cases = fixture.get("cases")
    if not isinstance(cases, list) or not 1 <= len(cases) <= 32:
        raise ValueError("invalid consumer fixture case count")
    return cases


def _stage_pci(root, bdf, binding):
    device = root / "devices" / bdf
    device.mkdir(parents=True)
    pci = root / "bus/pci/devices"
    pci.mkdir(parents=True, exist_ok=True)
    (pci / bdf).symlink_to(device)
    (device / "vendor").write_text("0x10de\n")
    (device / "device").write_text("0x1db4\n")
    if binding is not None:
        driver = root / "bus/pci/drivers" / binding
        driver.mkdir(parents=True, exist_ok=True)
        (device / "driver").symlink_to(driver)
        (driver / bdf).symlink_to(device)
    if binding == "nvidia_rs":
        for name, text in {"selected_profile": "r580", "configured_major_supported": 1,
                           "standard_nodes_registered": 0, "owns_nvidia_procfs": 0}.items():
            (driver / name).write_text(f"{text}\n")
        group = device / "nvdriver"
        group.mkdir()
        for name, text in {"chip_id": "0x140", "diagnostic_only": 0, "rtd3_armed": 1,
                           "system_resume_failed": 0, "resume_count": 0, "aer_recovering": 0}.items():
            (group / name).write_text(f"{text}\n")
        (device / "power").mkdir()
        (device / "power/runtime_status").write_text("active\n")
    return device


def _stage_hwmon(root, bdf, index, name, text):
    device = root / "devices" / bdf
    hwmon = device / "hwmon" / f"hwmon{index}"
    hwmon.mkdir(parents=True)
    (hwmon / "device").symlink_to(device)
    (hwmon / "name").write_text(f"{name}\n")
    if text is not None:
        (hwmon / TEMPERATURE_FILE).write_text(text)
    hwmon_class = root / "class/hwmon"
    hwmon_class.mkdir(parents=True, exist_ok=True)
    (hwmon_class / hwmon.name).symlink_to(hwmon)
    return hwmon


class ThermalStatusTests(unittest.TestCase):
    def test_hotspot_and_alarm_are_independent_and_binding_scoped(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for bdf, index, hotspot, alarm in ((TARGET_BDF, 8, -32, 0), (PEER_BDF, 1, 57031, 1)):
                _stage_pci(root, bdf, "nvidia_rs")
                hwmon = _stage_hwmon(root, bdf, index, "nvdriver", None)
                (hwmon / status.HOTSPOT_INPUT).write_text(f"{hotspot}\n")
                (hwmon / status.MAX_ALARM).write_text(f"{alarm}\n")
            samples = _run_status(root, "--thermal", TARGET_BDF)["samples"]
            self.assertEqual({k: v["value"] for k, v in samples.items()}, {"hotspot": -32, "max_alarm": 0})
            self.assertEqual(status.observe_thermal(PEER_BDF, root)["max_alarm"]["value"], 1)
            (root / "class/hwmon/hwmon8" / status.MAX_ALARM).write_text("2\n")
            samples = status.observe_thermal(TARGET_BDF, root)
            self.assertEqual(samples["hotspot"]["value"], -32)
            self.assertEqual(samples["max_alarm"]["state"], "malformed")
            (root / "class/hwmon/hwmon8" / status.MAX_ALARM).unlink()
            self.assertEqual(status.observe_thermal(TARGET_BDF, root)["max_alarm"]["state"], "unsupported")

            read_line = status._sysfs_line

            def rebind(path, *, dir_fd=None):
                if path == status.MAX_ALARM:
                    (root / "class/hwmon/hwmon8").unlink()
                    (root / "class/hwmon/hwmon8").symlink_to(root / "class/hwmon/hwmon1")
                return read_line(path, dir_fd=dir_fd)

            with patch.object(status, "_sysfs_line", side_effect=rebind):
                samples = status.observe_thermal(TARGET_BDF, root)
            self.assertEqual({v["state"] for v in samples.values()}, {"removed"})
            self.assertEqual({v["value"] for v in samples.values()}, {None})


def _stage_consumer_tree(root, bdf, inputs):
    """Create the requested GPU and a same-model decoy in another PCI domain."""
    if inputs.get("module_loaded", True):
        (root / "module/nvidia_rs").mkdir(parents=True)
    for address, binding, index, text in (
        (bdf, inputs.get("binding", "nvidia_rs"), inputs.get("hwmon_index", 7), inputs.get("text")),
        (PEER_BDF, inputs.get("peer_binding", "nvidia_rs"), 1, "77000\n"),
    ):
        device = _stage_pci(root, address, binding)
        if binding is None:
            continue
        name = "nvdriver" if binding == "nvidia_rs" else "nvidia"
        _stage_hwmon(root, address, index, name, text)
        if address == bdf and binding == "nvidia_rs":
            before, _ = inputs.get("resume_counts", (0, 0))
            (device / "nvdriver/resume_count").write_text(f"{before}\n")
            if not inputs.get("abi_supported", True):
                (device / "nvdriver/chip_id").write_text("0x170\n")
    if inputs.get("foreign_hwmon"):
        _stage_hwmon(root, bdf, 2, "foreign", "91000\n")


def _replace_binding_group(group):
    old = group.rename(group.with_name("retired"))
    group.mkdir()
    for fact in old.iterdir():
        (group / fact.name).write_bytes(fact.read_bytes())


def _run_status(root, *args, expected_status=0):
    out = io.StringIO()
    with redirect_stdout(out):
        result = status.main(args, sysfs=root)
    if result != expected_status:
        raise AssertionError(f"status exited with {result}, expected {expected_status}")
    payload = json.loads(out.getvalue())
    if payload["schema_version"] != 1:
        raise AssertionError("unexpected status schema")
    return payload


def _block_hwmon_open(node, error):
    real_open = status.os.open

    def blocked_open(path, flags, **kwargs):
        if Path(path).resolve() == node:
            raise OSError(error, "scripted hwmon open failure")
        return real_open(path, flags, **kwargs)

    return patch.object(status.os, "open", side_effect=blocked_open)


class NvdriverStatusConsumerFixtureTests(unittest.TestCase):
    def test_fixture_replays_synthetic_reader_outcomes(self):
        expected_states = {"cold", "denied", "unsupported", "stale", "malformed", "missing_driver",
                           "unavailable", "removed", "timed_out", "valid"}
        cases = _load_consumer_fixture(CONSUMER_FIXTURE)
        self.assertEqual({case["sample"]["state"] for case in cases}, expected_states)
        self.assertEqual(len({case["id"] for case in cases}), len(cases))
        for case in cases:
            with self.subTest(case=case["id"]), tempfile.TemporaryDirectory() as root:
                sample, inputs = case["sample"], case["input"]
                self.assertRegex(sample["bdf"], r"\A[0-9a-f]{4}:[0-9a-f]{2}:[01][0-9a-f]\.[0-7]\Z")
                self.assertEqual(sample["source"], f"hwmon/{TEMPERATURE_FILE}")
                self.assertEqual(sample["unit"], "mC")
                self.assertEqual(sample["evidence_tier"], "synthetic")
                if "errno" in sample:
                    self.assertIn(sample["errno"], status.ERRNO_NAMES)
                observed = sample["observed_at_ns"]
                self.assertIs(type(observed), int)
                self.assertLessEqual(0, observed)
                self.assertLessEqual(observed, MAX_JSON_INTEGER)
                if "acquired_at_ns" in sample:
                    acquired = sample["acquired_at_ns"]
                    self.assertIs(type(acquired), int)
                    self.assertLessEqual(0, acquired)
                    self.assertLessEqual(acquired, observed)
                    self.assertEqual(sample["state"], "valid")
                    self.assertEqual(acquired, inputs["acquired_at_ns"])
                if sample["state"] == "valid":
                    self.assertIs(type(sample["value"]), int)

                sysfs = Path(root).resolve()
                self.assertEqual(sample["bdf"], TARGET_BDF)
                _stage_consumer_tree(sysfs, TARGET_BDF, inputs)
                before, after = inputs.get("resume_counts", (0, 0))
                read_line = status._sysfs_line

                def scripted_read(path, *, inputs=inputs, read_line=read_line, before=before, after=after,
                                  sysfs=sysfs, **kwargs):
                    if path == TEMPERATURE_FILE and "errno" in inputs:
                        raise OSError(getattr(errno, inputs["errno"]), "scripted sysfs read failure")
                    value = read_line(path, **kwargs)
                    if path == TEMPERATURE_FILE and before != after:
                        (sysfs / "devices" / TARGET_BDF / "nvdriver/resume_count").write_text(f"{after}\n")
                    return value

                with patch.object(status, "_sysfs_line", side_effect=scripted_read), \
                     patch.object(status.time, "monotonic_ns", return_value=status.OBSERVATION_ORIGIN_NS + observed):
                    actual = _run_status(sysfs, "--hbm2", TARGET_BDF)["sample"]

                expected = dict(sample)
                # cold and stale need session memory (first sample, previous acquisition time)
                # that a headless read does not have. The reader reports the raw ENODATA gap
                # as unavailable, so check that real outcome rather than the consumer label.
                if expected["state"] in {"cold", "stale"}:
                    self.assertEqual(inputs.get("errno"), "ENODATA")
                    self.assertEqual((actual["state"], actual.get("errno")), ("unavailable", "ENODATA"))
                    expected["state"] = "unavailable"
                # The kernel exposes ENODATA and omits the producer time.
                expected.pop("acquired_at_ns", None)
                self.assertEqual(actual, expected)

    def test_text_and_plot_can_use_the_same_records(self):
        samples = {case["id"]: case["sample"] for case in _load_consumer_fixture(CONSUMER_FIXTURE)}
        # A text view can show the reason. A plot can use null as a gap.
        labels = {key: f'{sample["value"]} {sample["unit"]}' if sample["state"] == "valid" else sample["state"]
                  for key, sample in samples.items()}
        self.assertEqual(labels["measured_zero"], "0 mC")
        self.assertEqual(labels["bare_enodata"], "unavailable")
        self.assertEqual(labels["stale_known_age"], "stale")
        journey = ["cold", "live_mixed_ownership", "measured_zero", "stale_known_age",
                   "unavailable_after_resume", "new_session"]
        self.assertEqual([(samples[key]["observed_at_ns"], samples[key]["value"]) for key in journey], [
            (100000000, None), (1000000000, 48000), (1200000000, 0),
            (3100000000, None), (3300000000, None), (3500000000, 49000),
        ])
        self.assertNotIn("acquired_at_ns", samples["live_mixed_ownership"])
        self.assertNotIn("acquired_at_ns", samples["stale_known_age"])

    def test_fixture_envelope_rejects_unknown_version_and_oversized_input(self):
        with tempfile.TemporaryDirectory() as root:
            fixture = Path(root) / "fixture.json"
            for version in (None, True, 2):
                with self.subTest(version=version):
                    fixture.write_text(json.dumps({"schema_version": version, "cases": [{}]}))
                    with self.assertRaisesRegex(ValueError, "fixture version"):
                        _load_consumer_fixture(fixture)
            fixture.write_text(json.dumps({"schema_version": 1, "cases": [{}] * 33}))
            with self.assertRaisesRegex(ValueError, "case count"):
                _load_consumer_fixture(fixture)
            fixture.write_bytes(b" " * (MAX_FIXTURE_BYTES + 1))
            with self.assertRaisesRegex(ValueError, "too large"):
                _load_consumer_fixture(fixture)


class NvdriverStatusJourneyTests(unittest.TestCase):
    def test_unreadable_unrelated_hwmon_does_not_hide_gpu_telemetry(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _stage_consumer_tree(root, TARGET_BDF, {"text": "48000\n"})
            foreign_bdf = "0000:05:00.0"
            _stage_pci(root, foreign_bdf, "foreign")
            foreign = _stage_hwmon(root, foreign_bdf, 0, "foreign", "93000\n")

            for error in (errno.EACCES, errno.ENODEV, errno.EIO):
                with self.subTest(error=error):
                    with _block_hwmon_open(foreign, error):
                        discovery = _run_status(root, "--discover")
                        sample = _run_status(root, "--hbm2", TARGET_BDF)["sample"]
                    self.assertNotIn("errors", discovery)
                    self.assertEqual([gpu["hwmon"] for gpu in discovery["devices"]], ["hwmon7", "hwmon1"])
                    self.assertEqual((sample["state"], sample["value"]), ("valid", 48000))

    def test_unreadable_target_hwmon_reports_denied(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _stage_consumer_tree(root, TARGET_BDF, {"text": "48000\n"})
            target = root / "devices" / TARGET_BDF / "hwmon/hwmon7"
            with _block_hwmon_open(target, errno.EACCES):
                sample = _run_status(root, "--hbm2", TARGET_BDF)["sample"]
            self.assertEqual((sample["state"], sample["value"], sample["errno"]), ("denied", None, "EACCES"))

    def test_headless_cold_live_unavailable_new_session(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _stage_consumer_tree(root, TARGET_BDF, {"foreign_hwmon": True})
            stock_bdf = "0000:05:00.0"
            _stage_pci(root, stock_bdf, "nvidia")
            _stage_hwmon(root, stock_bdf, 0, "nvidia", "93000\n")
            stock_proc = root / "proc/driver/nvidia/gpus" / TARGET_BDF
            stock_proc.mkdir(parents=True)
            (stock_proc / "information").write_text("Model: Stock proc decoy\n")

            real_open = status.os.open
            sensor_reads = []

            def checked_open(path, flags, **kwargs):
                name = Path(path)
                if name.is_absolute():
                    self.assertTrue(name.is_relative_to(root))
                    self.assertNotIn("proc", name.parts)
                if name.name == TEMPERATURE_FILE:
                    sensor_reads.append(status.os.fstat(kwargs["dir_fd"]).st_ino)
                return real_open(path, flags, **kwargs)

            # The fixture's ENODATA models an empty or retired H1 cache.
            real_read = status._sysfs_line

            def unavailable(path, **kwargs):
                if path == TEMPERATURE_FILE:
                    raise OSError(errno.ENODATA, "scripted H1 cache gap")
                return real_read(path, **kwargs)

            with patch.object(status.os, "open", side_effect=checked_open), \
                 patch.object(status.subprocess, "run", side_effect=AssertionError("unexpected subprocess")):
                discovery = _run_status(root, "--discover")
                self.assertEqual(sensor_reads, [])
                self.assertEqual(discovery["driver"], {
                    "selected_profile": "r580", "configured_major_supported": True,
                    "standard_nodes_registered": False, "owns_nvidia_procfs": False,
                })
                self.assertEqual([gpu["bdf"] for gpu in discovery["devices"]], [TARGET_BDF, PEER_BDF])
                self.assertEqual(discovery["devices"][0], {
                    "bdf": TARGET_BDF, "chip_id": "0x140", "diagnostic_only": False,
                    "rtd3_armed": True, "system_resume_failed": False, "resume_count": 0,
                    "aer_recovering": False, "runtime_status": "active", "hwmon": "hwmon7",
                })
                self.assertEqual(_run_status(root, "--hbm2", stock_bdf)["sample"]["state"], "missing_driver")
                self.assertEqual(sensor_reads, [])

                def observe(bdf=TARGET_BDF):
                    return _run_status(root, "--hbm2", bdf)["sample"]

                old = root / "devices" / TARGET_BDF / "hwmon/hwmon7"
                with patch.object(status, "_sysfs_line", side_effect=unavailable):
                    cold = observe()
                (old / TEMPERATURE_FILE).write_text("48000\n")
                live = observe()
                with patch.object(status, "_sysfs_line", side_effect=unavailable):
                    retired = observe()
                self.assertEqual(observe(PEER_BDF)["value"], 77000)

                (root / "class/hwmon/hwmon7").unlink()
                _stage_hwmon(root, stock_bdf, 7, "nvdriver", "94000\n")
                current = _stage_hwmon(root, TARGET_BDF, 12, "nvdriver", "49000\n")
                resume_count = root / "devices" / TARGET_BDF / "nvdriver/resume_count"
                resume_count.write_text("1\n")
                self.assertEqual(_run_status(root, "--discover")["devices"][0]["hwmon"], "hwmon12")
                new_session = observe()

            self.assertEqual([(row["state"], row["value"], row.get("errno"))
                              for row in (cold, live, retired, new_session)], [
                ("unavailable", None, "ENODATA"), ("valid", 48000, None),
                ("unavailable", None, "ENODATA"), ("valid", 49000, None),
            ])
            for row in (cold, live, retired, new_session):
                self.assertNotIn("acquired_at_ns", row)
            peer = root / "class/hwmon/hwmon1"
            self.assertEqual(sensor_reads, [path.stat().st_ino for path in (old, peer, current)])

    def test_ineligible_devices_never_read_temperature(self):
        for attribute, new_value, expected in (
            ("device", "0x1db1\n", "unsupported"),
            ("nvdriver/diagnostic_only", "1\n", "unsupported"),
            ("nvdriver/system_resume_failed", "1\n", "unavailable"),
            ("nvdriver/aer_recovering", "1\n", "unavailable"),
            ("power/runtime_status", "suspended\n", "unavailable"),
            ("nvdriver/chip_id", None, "unavailable"),
            ("nvdriver/resume_count", "4294967296\n", "malformed"),
        ):
            with self.subTest(attribute=attribute), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                _stage_consumer_tree(root, TARGET_BDF, {"text": "48000\n"})
                path = root / "devices" / TARGET_BDF / attribute
                if new_value is None:
                    path.unlink()
                else:
                    path.write_text(new_value)
                read_line = status._sysfs_line

                def no_sensor(path, *, read_line=read_line, **kwargs):
                    self.assertNotEqual(path, TEMPERATURE_FILE)
                    return read_line(path, **kwargs)

                with patch.object(status, "_sysfs_line", side_effect=no_sensor):
                    self.assertEqual(_run_status(root, "--hbm2", TARGET_BDF)["sample"]["state"], expected)

    def test_ambiguous_hwmon_is_a_gap(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _stage_consumer_tree(root, TARGET_BDF, {"text": "48000\n"})
            _stage_hwmon(root, TARGET_BDF, 9, "nvdriver", "49000\n")
            result = _run_status(root, "--discover")
            self.assertIsNone(result["devices"][0]["hwmon"])
            self.assertEqual(_run_status(root, "--hbm2", TARGET_BDF)["sample"]["state"], "unavailable")

    def test_hwmon_index_reuse_during_read_cannot_redirect_the_open(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _stage_consumer_tree(root, TARGET_BDF, {"text": "48000\n"})
            node = root / "class/hwmon/hwmon7"
            original = node.resolve()
            peer = (root / "class/hwmon/hwmon1").resolve()
            read_line = status._sysfs_line

            def reuse_index(path, **kwargs):
                if path == TEMPERATURE_FILE:
                    node.unlink()
                    node.symlink_to(peer)
                    self.assertTrue(status.os.path.samestat(
                        status.os.fstat(kwargs["dir_fd"]), original.stat()))
                return read_line(path, **kwargs)

            with patch.object(status, "_sysfs_line", side_effect=reuse_index):
                sample = _run_status(root, "--hbm2", TARGET_BDF)["sample"]
            self.assertEqual((sample["state"], sample["value"]), ("removed", None))

    def test_replaced_binding_group_invalidates_same_bdf_sample(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _stage_consumer_tree(root, TARGET_BDF, {"text": "48000\n"})
            group = root / "devices" / TARGET_BDF / "nvdriver"
            read_line = status._sysfs_line

            def rebind(path, **kwargs):
                value = read_line(path, **kwargs)
                if path == TEMPERATURE_FILE:
                    _replace_binding_group(group)
                return value

            with patch.object(status, "_sysfs_line", side_effect=rebind):
                sample = _run_status(root, "--hbm2", TARGET_BDF)["sample"]
            self.assertEqual((sample["state"], sample["value"]), ("removed", None))

    def test_same_bdf_replacement_overrides_sample_gaps(self):
        read_line = status._sysfs_line

        def check_gap(root, attribute, trigger, expected, replace):
            _stage_consumer_tree(root, TARGET_BDF, {"text": "48000\n"})
            group = root / "devices" / TARGET_BDF / "nvdriver"
            if attribute:
                (group / attribute).write_text("0x170\n" if attribute == "chip_id" else "1\n")

            def read(path, **kwargs):
                value = read_line(path, **kwargs)
                if Path(path).name == trigger:
                    if replace:
                        _replace_binding_group(group)
                    if expected == "denied":
                        raise PermissionError(errno.EACCES, "synthetic guard denial")
                return value

            with patch.object(status, "_sysfs_line", side_effect=read):
                sample = _run_status(root, "--hbm2", TARGET_BDF)["sample"]
            self.assertEqual((sample["state"], sample["value"]), ("removed" if replace else expected, None))

        for attribute, trigger, expected in (
            ("diagnostic_only", "runtime_status", "unsupported"),
            ("aer_recovering", "runtime_status", "unavailable"),
            ("chip_id", "chip_id", "unsupported"),
            (None, "runtime_status", "denied"),
        ):
            for replace in (False, True):
                with self.subTest(attribute=attribute, replace=replace), tempfile.TemporaryDirectory() as tmp:
                    check_gap(Path(tmp), attribute, trigger, expected, replace)

    def test_discovery_discards_changes_to_same_bdf_binding_group(self):
        read_line = status._sysfs_line

        def check_change(root, change):
            group = _stage_pci(root, TARGET_BDF, "nvidia_rs") / "nvdriver"
            (group / "diagnostic_only").write_text("1\n")
            saved = group.with_name("saved")
            if change == "appear":
                group.rename(saved)
            resume_reads = []

            def change_binding(path, **kwargs):
                value = read_line(path, **kwargs)
                name = Path(path).name
                if name == "diagnostic_only":
                    if change == "replace":
                        _replace_binding_group(group)
                        (group / "diagnostic_only").write_text("0\n")
                        (group / "resume_count").write_text("9\n")
                    elif change == "remove":
                        group.rename(saved)
                elif name == "runtime_status" and change == "appear":
                    saved.rename(group)
                elif name == "resume_count":
                    resume_reads.append(value)
                return value

            with patch.object(status, "_sysfs_line", side_effect=change_binding):
                discovery = _run_status(root, "--discover")
            self.assertEqual(discovery["devices"], [])
            self.assertEqual(resume_reads, [] if change == "appear" else ["0"])

        for change in ("replace", "remove", "appear"):
            with self.subTest(change=change), tempfile.TemporaryDirectory() as tmp:
                check_change(Path(tmp), change)

    def test_discovery_reports_unloaded_and_old_driver(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertEqual(_run_status(root, "--discover"),
                             {"schema_version": 1, "driver": None, "devices": []})
            device = _stage_pci(root, TARGET_BDF, "nvidia_rs")
            group = device / "nvdriver"
            group.rename(group.with_name("no-binding-facts"))
            driver = (device / "driver").resolve()
            (driver / "selected_profile").unlink()
            discovery = _run_status(root, "--discover")
            self.assertIsNone(discovery["driver"]["selected_profile"])
            for name in status.BINDING_FACTS:
                self.assertIsNone(discovery["devices"][0][name])
            self.assertIsNone(discovery["devices"][0]["hwmon"])

    def test_driver_enumeration_denied_reports_incomplete_discovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _stage_consumer_tree(root, TARGET_BDF, {"text": "48000\n"})
            for code in (errno.EACCES, errno.EPERM):
                with self.subTest(code=code), redirect_stderr(io.StringIO()) as stderr:
                    error = PermissionError(code, "synthetic enumeration denial", str(root))
                    with patch.object(Path, "iterdir", side_effect=error), \
                         patch.object(status, "_sysfs_line", side_effect=AssertionError("attribute read")), \
                         patch.object(status.subprocess, "run", side_effect=AssertionError("helper invoked")):
                        api = status.discover(root)
                        cli = _run_status(root, "--discover", expected_status=1)
                    expected = {"driver": None, "devices": [],
                                "errors": [{"scope": "driver", "state": "denied",
                                            "errno": errno.errorcode[code]}]}
                    self.assertEqual(api, expected)
                    self.assertEqual(cli, {"schema_version": 1, **expected})
                    self.assertEqual(stderr.getvalue(), "")

    def test_one_denied_binding_keeps_the_readable_peer(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _stage_consumer_tree(root, TARGET_BDF, {"text": "48000\n"})
            full = _run_status(root, "--discover")
            blocked = root / status.PCI_DEVICES / TARGET_BDF
            stat = Path.stat
            for denied_check in (1, 2):
                with self.subTest(denied_check=denied_check):
                    checks = 0

                    def check(path, *args, denied_check=denied_check, **kwargs):
                        nonlocal checks
                        if path == blocked:
                            checks += 1
                            if checks == denied_check:
                                raise PermissionError(errno.EACCES, "synthetic binding denial", str(path))
                        return stat(path, *args, **kwargs)

                    with patch.object(Path, "stat", check), \
                         patch.object(status.subprocess, "run", side_effect=AssertionError("helper invoked")):
                        partial = _run_status(root, "--discover", expected_status=1)
                    self.assertEqual(checks, denied_check)
                    self.assertEqual(partial, {
                        **full, "devices": [row for row in full["devices"] if row["bdf"] == PEER_BDF],
                        "errors": [{"scope": "binding", "bdf": TARGET_BDF, "state": "denied", "errno": "EACCES"}],
                    })


class NvdriverStatusTests(unittest.TestCase):
    def test_loaded_differs_from_configured_and_kmod_order_is_preserved(self):
        with tempfile.TemporaryDirectory() as root:
            module = Path(root) / "module"
            params = module / "parameters"
            params.mkdir(parents=True)
            (params / "driver_version").write_text("615.71.09\n")
            (params / "gsp_abi").write_text("(null)\n")
            (params / "ga10x_gsp_rm").write_text("615.71.09\n")
            config = """
options unrelated ga10x_gsp_rm=123456 # not nvdriver
options nvidia-rs ga10x-gsp ga10x-gsp-rm=580.178.04 driver-version="580.178.04" # older file
options nvidia_rs rm_api=620 ga10x_gsp_rm=620.85.02 driver_version=620.85.02 private_key=never-print
"""
            out = io.StringIO()
            with patch.dict(status.os.environ, {"MODPROBE_OPTIONS": "-C /private/path"}), \
                 patch.object(status.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, config)) as run:
                status.show_status(module, run, out)
            self.assertEqual(run.call_args.args[0], ["modprobe", "-c"])
            self.assertNotIn("MODPROBE_OPTIONS", run.call_args.kwargs["env"])
            self.assertEqual(out.getvalue().splitlines(), [
                "nvidia_rs: loaded",
                "  loaded driver_version=615.71.09",
                "  loaded gsp_abi=(module default)",
                "  loaded ga10x_gsp=(unavailable)",
                "  loaded ga10x_gsp_rm=615.71.09",
                "Version options reported by kmod (not resolved): ga10x_gsp, ga10x_gsp_rm=580.178.04, "
                "driver_version=580.178.04, ga10x_gsp_rm=620.85.02, driver_version=620.85.02",
            ])

    def test_missing_module_and_no_key_values(self):
        with tempfile.TemporaryDirectory() as root:
            out = io.StringIO()

            def runner(*args, **kwargs):
                return subprocess.CompletedProcess([], 0, "")

            status.show_status(Path(root) / "missing-module", runner, out)
            self.assertEqual(out.getvalue(), "nvidia_rs: not loaded\nVersion options reported by kmod (not resolved): (none reported)\n")

    def test_mid_line_hash_and_empty_driver_version_are_preserved(self):
        config = (
            'options nvidia_rs foo=a#b driver_version="" ga10x_gsp_rm=620.85.02\n'
        )
        self.assertEqual(
            list(status.module_options(config)),
            [("driver_version", ""), ("ga10x_gsp_rm", "620.85.02")],
        )
        with tempfile.TemporaryDirectory() as root:
            out = io.StringIO()
            with patch.object(status.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, config)) as run:
                status.show_status(Path(root) / "missing-module", run, out)
            self.assertIn(
                "Version options reported by kmod (not resolved): driver_version=, ga10x_gsp_rm=620.85.02",
                out.getvalue(),
            )

    def test_malformed_nvdriver_lines_fail_without_disclosing_values(self):
        for line in ("options nvidia_rs driver_version", "options nvidia_rs ga10x_gsp_rm='private/path"):
            with self.subTest(line=line):
                with self.assertRaisesRegex(ValueError, r"line 1$") as error:
                    list(status.module_options(line))
                self.assertNotIn("private", str(error.exception))
        self.assertEqual(list(status.module_options("options another_module other='ignored")), [])

    def test_unavailable_kmod_is_not_reported_as_empty_configuration(self):
        with tempfile.TemporaryDirectory() as root:
            out = io.StringIO()
            with patch.object(status.subprocess, "run", side_effect=FileNotFoundError) as run:
                with self.assertRaises(FileNotFoundError):
                    status.show_status(Path(root) / "missing", run, out)
            self.assertNotIn("(none reported)", out.getvalue())

    def test_cli_usage_is_hardware_independent(self):
        result = subprocess.run([sys.executable, str(SOURCE), "--help"], check=True, text=True,
                                capture_output=True, timeout=5)
        self.assertIn("without loading a module", result.stdout)
        help_text = " ".join(result.stdout.split())
        self.assertIn("PCIe GV100 hwmon energy1_input is unavailable.", help_text)
        self.assertIn("nvdriver RM/NVML reports an estimate in mJ for the current worker lifetime", help_text)

    def test_cli_requires_a_full_bdf_and_one_mode(self):
        for args in (("--hbm2", "04:00.0"), ("--hbm2", "../test"),
                     ("--discover", "--hbm2", TARGET_BDF)):
            with self.subTest(args=args):
                result = subprocess.run([sys.executable, str(SOURCE), *args], text=True, check=False,
                                        capture_output=True, timeout=5)
                self.assertEqual(result.returncode, 2)
                self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
