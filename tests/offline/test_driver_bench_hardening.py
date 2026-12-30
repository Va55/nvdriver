# SPDX-License-Identifier: MIT
import argparse
import contextlib
from contextlib import contextmanager, redirect_stderr, redirect_stdout
import io
import json
import mmap
import multiprocessing
import os
import shutil
from pathlib import Path
import sys
import tarfile
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))

import benchmark_results_table as results_table
import cuda_driver_bench as cuda
import driver_bench as bench
import driver_bench_llm as llm
import driver_bench_share as share


def sample(value=20):
    return {"value": value, "bytes": None}


INSMOD_NVIDIA_RS = "insmod /lib/modules/7.0.0/updates/dkms/nvidia_rs.ko.zst\n"


def fake_modprobe(directory, show_depends):
    """Put a modprobe on PATH that answers only `--show-depends nvidia_rs`.

    It prints show_depends, or fails when that is None, and refuses any other
    command line, so a test also catches a real load through this helper.
    """
    directory.mkdir()
    reply = directory / "show-depends.txt"
    answer = f'cat "{reply}"' if show_depends is not None else "exit 1"
    if show_depends is not None:
        reply.write_text(show_depends)
    script = directory / "modprobe"
    script.write_text('#!/bin/sh\n[ "$*" = "--show-depends nvidia_rs" ] || exit 2\n' + answer + "\n")
    script.chmod(0o755)
    return patch.dict(os.environ, PATH=f"{directory}{os.pathsep}{os.environ.get('PATH', '')}")


class ModuleCycleTest(unittest.TestCase):
    def cycle(self, *, loaded, running, installed="ABC", command=None, health=None,
              ids=None, params=None, refcnt="0", reps=1, show_depends=INSMOD_NVIDIA_RS, bound=False,
              installed_id=b"id", enforce="N", lockdown="[none] integrity confidentiality",
              secure_boot=None, missing_tool=None, drm_state="live", check_only=False):
        """Run one module cycle against fake module state and return trials, problem."""
        args = argparse.Namespace(module_cycle=True, yes=True, repetitions=reps, deadline=bench.time.monotonic() + 40, timeout=40)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "module"
            (root / "nvidia_rs" / "holders").mkdir(parents=True)
            if drm_state is not None:
                (root / "drm").mkdir()
                (root / "drm/initstate").write_text(drm_state + "\n")
            for path, state in ((root / "module/parameters/sig_enforce", enforce),
                                (root.parent / "kernel/security/lockdown", lockdown)):
                if state is not None:
                    path.parent.mkdir(parents=True)
                    path.write_text(state + "\n")
            if secure_boot is not None:
                efi = root.parent / "firmware/efi/efivars"
                efi.mkdir(parents=True)
                (efi / "SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c").write_bytes(secure_boot)
            pci = root / "nvidia_rs/drivers/pci:nvidia_rs"
            if bound is not None:
                pci.mkdir(parents=True)
                if bound:
                    (pci / "0000:01:00.0").symlink_to(root / "device")
            if refcnt is not None:
                (root / "nvidia_rs" / "refcnt").write_text(refcnt + "\n")
            with (patch.object(bench, "MODULE_ROOT", root), patch.object(bench.os, "geteuid", return_value=0),
                  patch.object(bench.shutil, "which", side_effect=lambda name: name != missing_tool),
                  patch.object(bench, "loaded_module", side_effect=loaded),
                  patch.object(bench, "running_build", side_effect=running),
                  patch.object(bench, "installed_build", return_value=installed),
                  patch.object(bench, "installed_build_id", return_value=installed_id),
                  fake_modprobe(root / "bin", show_depends),
                  patch.object(bench, "running_build_id", side_effect=ids or (lambda m: b"id")),
                  patch.object(bench, "live_parameters", side_effect=params or (lambda m: ["pci_target=0000:01:00.0"])),
                  patch.object(bench, "health_problem", return_value=None),
                  patch.object(bench, "check_health", side_effect=health, return_value=None),
                  patch.object(bench, "command_sample", side_effect=command or (lambda *a: sample())) as run,
                  redirect_stderr(io.StringIO()) as stderr):
                if check_only:
                    with redirect_stdout(io.StringIO()) as stdout:
                        rc = bench.main(["check-module", "nvidia_rs"])
                    return rc, stdout.getvalue(), run, stderr.getvalue()
                trials, problem = bench.module_cycle(args, "nvidia_rs")
        return trials, problem, run, stderr.getvalue()

    def test_modprobe_success_without_a_loaded_module_is_a_terminal_reload_error(self):
        trials, problem, run, stderr = self.cycle(loaded=["nvidia_rs", None, None], running=["ABC"])
        self.assertEqual(run.call_count, 2)
        self.assertEqual(problem["code"], "module_not_loaded")
        self.assertEqual(problem["operation"], "module_load_us")
        self.assertEqual(problem["driver_state"], "unconfirmed")
        self.assertEqual(trials[0]["module_load_us"], {"error": {k: problem[k] for k in ("source", "code", "operation")}})
        self.assertNotIn("value", trials[0]["module_load_us"])
        self.assertIn("`modprobe nvidia_rs pci_target=0000:01:00.0`", stderr)
        self.assertIn("`modprobe nvidia_rs pci_target=0000:01:00.0`", bench.describe(problem))

    def test_unload_requires_the_installed_build_to_match_the_running_one(self):
        for running, installed in ((["ABC"], "DEF"), ([None], "DEF"), (["ABC"], None)):
            with self.subTest(running=running, installed=installed):
                trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"], running=running, installed=installed)
                run.assert_not_called()
                self.assertEqual((trials, problem["code"]), ([], "module_identity_unverified"))

    def test_reloaded_build_must_match_the_unloaded_build(self):
        trials, problem, run, _ = self.cycle(loaded=["nvidia_rs", "nvidia_rs", "nvidia_rs"],
                                             running=["ABC", "DEF"])
        self.assertEqual(problem["code"], "module_build_changed")
        self.assertEqual(problem["driver_state"], "loaded")
        self.assertIn("error", trials[0]["module_load_us"])

    def test_same_srcversion_rebuild_is_refused_before_unload(self):
        for installed_id in (None, b"other"):
            with self.subTest(installed_id=installed_id):
                trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC"] * 2,
                                                     installed_id=installed_id)
                run.assert_not_called()
                self.assertEqual((trials, problem["code"]), ([], "module_identity_unverified"))

    def test_signature_policy_must_be_known_and_permissive_before_unload(self):
        for state in (dict(enforce="Y"), dict(enforce=None), dict(lockdown=None),
                      dict(lockdown="none [integrity] confidentiality"),
                      dict(secure_boot=bytes(4) + b"\x01"), dict(secure_boot=b"")):
            with self.subTest(**state):
                trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 3, running=["ABC"] * 2, **state)
                run.assert_not_called()
                self.assertEqual((trials, problem["code"]), ([], "module_signature_policy"))

    def test_missing_build_id_tool_is_named_before_unload(self):
        for tool in ("objcopy", "zstd"):
            with self.subTest(tool=tool):
                trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 3, running=["ABC"] * 2,
                                                     missing_tool=tool, secure_boot=bytes(5))
                run.assert_not_called()
                self.assertEqual((trials, problem["code"], problem["operation"]), ([], "tool_missing", tool))

    def test_build_note_comes_from_the_planned_image(self):
        image = Path("/lib/modules/nvidia_rs.ko.zst")
        plan = f"insmod /lib/modules/drm.ko\ninsmod {image}\n"
        with (patch.object(bench, "command_output", return_value=plan),
              patch.object(bench, "read_optional", return_value="live") as read):
            self.assertEqual(bench.module_loader("nvidia_rs"), image)
            read.assert_called_once_with(bench.MODULE_ROOT / "drm/initstate")

        def extract(argv, timeout, *, stdout=None):
            if stdout is not None:
                self.assertEqual(argv, ["zstd", "-dc", "--", image])
                stdout.write(b"module")
            else:
                self.assertEqual(argv[:-2], ["objcopy", "-O", "binary", "--only-section=.note.gnu.build-id"])
                self.assertEqual(argv[-2].read_bytes(), b"module")
                argv[-1].write_bytes(b"raw\x00note")
            return 0

        with patch.object(bench, "bounded", side_effect=extract):
            self.assertEqual(bench.installed_build_id(image), b"raw\x00note")
        with patch.object(bench, "bounded", return_value=1):
            self.assertIsNone(bench.installed_build_id(image))
            self.assertIsNone(bench.installed_build_id(image.with_suffix("")))

    def test_same_srcversion_rebuild_is_caught_by_the_build_id(self):
        trials, problem, _, _ = self.cycle(loaded=["nvidia_rs"] * 3, running=["ABC", "ABC"],
                                          ids=[b"old", b"new"], installed_id=b"old")
        self.assertEqual((problem["code"], problem["driver_state"]), ("module_build_changed", "loaded"))
        self.assertIn("error", trials[0]["module_load_us"])

    def test_cycle_refuses_a_module_without_a_build_id_note(self):
        trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"], running=["ABC"], ids=[None])
        run.assert_not_called()
        self.assertEqual((trials, problem["code"]), ([], "module_identity_unverified"))

    def test_build_id_note_is_read_from_sysfs(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(bench, "MODULE_ROOT", Path(tmp)):
            notes = Path(tmp) / "m" / "notes"
            notes.mkdir(parents=True)
            self.assertIsNone(bench.running_build_id("m"))
            (notes / ".note.gnu.build-id").write_bytes(b"\x04\0\0\0abcd")
            self.assertEqual(bench.running_build_id("m"), b"\x04\0\0\0abcd")

    def test_configured_module_options_refuse_before_unload(self):
        for option in ("NVreg_RegistryDwordsPerDevice=override", "pci_target=*", "foo="):
            with self.subTest(option=option):
                plan = INSMOD_NVIDIA_RS.rstrip() + " " + option + "\n"
                trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC"] * 2,
                                                     show_depends=plan)
                run.assert_not_called()
                self.assertEqual((trials, problem["code"]), ([], "module_params_unverified"))

    def test_reload_passes_the_live_parameters_and_verifies_them_afterwards(self):
        _, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC", "ABC"])
        self.assertIsNone(problem)
        self.assertEqual(run.call_args_list[1].args[0],
                         ["modprobe", "--first-time", "nvidia_rs", "pci_target=0000:01:00.0"])
        _, problem, _, _ = self.cycle(loaded=["nvidia_rs"] * 3, running=["ABC", "ABC"],
                                      params=[["a=1"], ["a=2"]])
        self.assertEqual((problem["code"], problem["driver_state"]), ("module_params_changed", "loaded"))

    def test_failed_reload_is_not_retried_with_a_bare_modprobe(self):
        # A bare modprobe applies only modprobe.d and could bind GPUs outside
        # the recorded pci_target. The module is left for the operator.
        def command(argv, name, timeout):
            if argv[:2] == ["modprobe", "--first-time"]:
                return {"error": bench.error(1, name, "exit")}
            return sample()

        trials, problem, run, stderr = self.cycle(loaded=["nvidia_rs", None, None], running=["ABC"],
                                                  command=command)
        self.assertEqual([c.args[0] for c in run.call_args_list],
                         [["rmmod", "nvidia_rs"],
                          ["modprobe", "--first-time", "nvidia_rs", "pci_target=0000:01:00.0"]])
        self.assertEqual((problem["code"], problem["driver_state"]), (1, "unconfirmed"))
        self.assertIn("error", trials[0]["module_load_us"])
        self.assertIn("`modprobe nvidia_rs pci_target=0000:01:00.0`", stderr)

    def test_explicit_empty_parameters_override_nonempty_defaults(self):
        # Omitting these would restore "*" for pci_target and "580" for ga10x_gsp_rm.
        with tempfile.TemporaryDirectory() as tmp, patch.object(bench, "MODULE_ROOT", Path(tmp)):
            params = Path(tmp) / "nvidia_rs" / "parameters"
            params.mkdir(parents=True)
            names = ["ga10x_gsp_rm", "gpc_clk_offset_map", "pci_target", "sriov_bdfs", "vram_limit_mb_map"]
            for name in names:
                (params / name).write_text("\n")
            selectors = bench.live_parameters("nvidia_rs")
            self.assertEqual(selectors, [f"{name}=" for name in names])
            (params / "pci_target").write_text(" * \n")
            self.assertIsNone(bench.live_parameters("nvidia_rs"))
        _, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC", "ABC"],
                                        params=lambda m: selectors)
        self.assertIsNone(problem)
        self.assertEqual(run.call_args_list[1].args[0], ["modprobe", "--first-time", "nvidia_rs", *selectors])
        self.assertIn("`modprobe nvidia_rs pci_target=`", bench.recovery_advice("nvidia_rs", ["pci_target="]))

    def test_recovery_command_is_quoted_for_a_shell(self):
        advice = bench.recovery_advice("nvidia_rs", ["pci_target=*"])
        self.assertIn("`modprobe nvidia_rs 'pci_target=*'`", advice)

    def module_run(self, failure=None, pci_bdf=None):
        driver = {"module": "nvidia_rs", "nvrm_version": "580", "module_version": None, "kernel": "7",
                  "device_name": None, "cuda_driver_api": None}
        load = {"error": {k: failure[k] for k in ("source", "code", "operation")}} if failure else sample()
        trials = [{"module_unload_us": sample(), "module_load_us": load}]
        args = argparse.Namespace(pci_bdf=pci_bdf, device=0, expect_module="nvidia_rs", repetitions=1,
                                  timeout=30, module_cycle=True, yes=True, skip=[], only=[])
        with (patch.object(bench, "driver_identity", return_value=driver),
              patch.object(bench, "check_health", return_value=None),
              patch.object(bench, "pci_ids", return_value={}),
              patch.object(bench, "module_cycle", return_value=(trials, failure)),
              patch.object(bench, "execute_worker", return_value=[]),
              redirect_stdout(io.StringIO())):
            report = bench.run(args)
        bench.validate(report)
        return report

    def test_shared_missing_tools_keep_only_known_executable_names(self):
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(io.StringIO()):
            root = Path(tmp)
            for name in ("objcopy", "zstd", "/private/missing"):
                capture = self.module_run(bench.error("tool_missing", name))
                (root / "a.json").write_text(json.dumps(capture))
                self.assertEqual(bench.main(["report", str(root / "a.json"), "--out-dir", str(root)]), 0)
                run = json.loads((root / "result.json").read_text())["runs"][0]
                self.assertEqual(run["worker_errors"][0]["operation"], name if "/" not in name else "details removed")

    def test_ctrl_c_before_unload_survives_an_early_refusal(self):
        def interrupt():
            bench.signal.getsignal(bench.signal.SIGINT)(bench.signal.SIGINT, None)

        _, problem, run, _ = self.cycle(loaded=["nvidia_rs"], running=["ABC"], refcnt="1", health=interrupt)
        run.assert_not_called()
        self.assertEqual(problem["code"], "module_in_use")
        self.assertTrue(bench.was_interrupted(problem))

    def test_ctrl_c_during_a_failed_reload_still_reports_the_interrupt(self):
        def command(argv, name, timeout):
            if argv[0] == "modprobe":
                bench.signal.getsignal(bench.signal.SIGINT)(bench.signal.SIGINT, None)
                return {"error": bench.error(1, name, "exit")}
            return sample()

        _, problem, _, stderr = self.cycle(loaded=["nvidia_rs", None, None], running=["ABC"], command=command)
        # The reload error and recovery state stay, with the interrupt beside them.
        self.assertEqual((problem["code"], problem["driver_state"], problem.get("interrupted")),
                         (1, "unconfirmed", True))
        self.assertIn("`modprobe nvidia_rs pci_target=0000:01:00.0`", stderr)
        report = self.module_run(problem)
        self.assertEqual((report["interrupted"], report["stop"]["code"]), (True, 1))
        self.assertFalse(self.module_run({**problem, "interrupted": False})["interrupted"])

    def test_module_capture_records_the_supplied_pci_address(self):
        first, second = (self.module_run(pci_bdf=bdf) for bdf in ("0000:01:00.0", "0000:02:00.0"))
        self.assertEqual(first["driver"]["pci_bdf"], "0000:01:00.0")
        self.assertTrue(bench.pci_addresses_differ(first, second))
        self.assertNotIn("pci_bdf", self.module_run()["driver"])

    def test_cycle_requires_an_empty_pci_driver_and_readable_zero_refcount(self):
        for case in (dict(bound=True), dict(bound=None), dict(refcnt=None), dict(refcnt="")):
            with self.subTest(case=case):
                trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC"] * 2, **case)
                run.assert_not_called()
                self.assertEqual(trials, [])
                self.assertEqual(problem["code"], "module_in_use" if case.get("bound") else "health_check_failed")

    def test_cycle_refuses_a_module_in_use_before_rmmod(self):
        trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"], running=["ABC"], refcnt="1")
        run.assert_not_called()
        self.assertEqual((trials, problem["code"], problem["refcnt"]), ([], "module_in_use", "1"))
        self.assertIn("unbind the GPU first", bench.describe(problem))
        _, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC", "ABC"], refcnt="0")
        self.assertIsNone(problem)
        self.assertEqual(run.call_count, 2)

    def test_cycle_refuses_before_rmmod_when_modprobe_is_blocked(self):
        # `modprobe --show-depends` output from kmod 34 for each configuration.
        # A bring-up block lets insmod load the module but makes the reload and
        # the printed recovery modprobe fail, also when it names a pattern
        # (`install nvidia* /bin/false`, matched with fnmatch).
        for show_depends in ("install /bin/false \n", "install /bin/false pci_target=*\n",
                             "install /bin/true\n", "install exit 1\n"):
            with self.subTest(show_depends=show_depends):
                trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"], running=["ABC"],
                                                     show_depends=show_depends)
                run.assert_not_called()
                self.assertEqual((trials, problem["code"]), ([], "module_load_blocked"))
                self.assertIn("install nvidia_rs /bin/false", bench.describe(problem))
        # A custom install hook is not timed, and the operator is not told to
        # remove it. A dry run that fails or omits the module refuses the same way.
        for show_depends in ("install /usr/local/sbin/load-nvidia-rs \n",
                             "install /sbin/modprobe --ignore-install nvidia_rs && /usr/bin/logger x\n",
                             None, "", "insmod /lib/modules/7.0.0/kernel/drivers/video/nvidia.ko\n",
                             "insmod nvidia_rs.ko\n", INSMOD_NVIDIA_RS * 2,
                             # A soft dependency's install command runs during the reload too.
                             "install /bin/sleep 60 \n" + INSMOD_NVIDIA_RS):
            with self.subTest(show_depends=show_depends):
                trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"], running=["ABC"],
                                                     show_depends=show_depends)
                run.assert_not_called()
                self.assertEqual((trials, problem["code"]), ([], "module_loader_unverified"))
                self.assertIn("does not time a custom install command", bench.describe(problem))
                self.assertNotIn("Remove", bench.describe(problem))
        # An unrelated install rule or a blacklist entry leaves an insmod of the
        # module, and kmod lets a same-module softdep take precedence over its
        # install command (`softdep nvidia_rs pre: loop` + `install nvidia_rs
        # /bin/false` prints the soft dependency and the insmod).
        for show_depends in (INSMOD_NVIDIA_RS, "builtin loop\n" + INSMOD_NVIDIA_RS,
                             "insmod /lib/modules/7.0.0/kernel/drivers/char/drm.ko \n"
                             "insmod /lib/modules/7.0.0/updates/nvidia-rs.ko\n"):
            with self.subTest(show_depends=show_depends):
                _, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC", "ABC"],
                                                show_depends=show_depends)
                self.assertIsNone(problem)
                self.assertEqual(run.call_count, 2)

    def test_cycle_cannot_introduce_a_driver_through_a_soft_dependency(self):
        dependency = "insmod /lib/modules/drm.ko.xz\n"
        for state in (None, "coming", "going"):
            for plan in (dependency + INSMOD_NVIDIA_RS, INSMOD_NVIDIA_RS + dependency):
                with self.subTest(state=state, plan=plan):
                    trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC"] * 2,
                                                         show_depends=plan, drm_state=state)
                    run.assert_not_called()
                    self.assertEqual((trials, problem["code"]), ([], "module_loader_unverified"))

    def test_cycle_reports_loader_refusals_before_the_use_count(self):
        trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"], running=["ABC"], refcnt="1",
                                             show_depends="install /bin/false\n")
        run.assert_not_called()
        self.assertEqual((trials, problem["code"]), ([], "module_load_blocked"))
        _, problem, run, _ = self.cycle(loaded=["nvidia_rs"], running=["ABC"], refcnt="1")
        run.assert_not_called()
        self.assertEqual(problem["code"], "module_in_use")

    def test_check_module_never_unloads_even_if_already_unbound(self):
        for bound in (False, True):
            with self.subTest(bound=bound):
                rc, _, run, _ = self.cycle(loaded=["nvidia_rs"], running=["ABC"], bound=bound, check_only=True)
                run.assert_not_called()
                self.assertEqual(rc, 0)
        rc, _, run, stderr = self.cycle(loaded=["nvidia_rs"], running=["ABC"], bound=True,
                                        check_only=True, show_depends="install /bin/false\n")
        run.assert_not_called()
        self.assertEqual(rc, 1)
        self.assertIn("module_load_blocked", stderr)

    def test_cycle_runs_once_whatever_the_repetitions(self):
        # The reload binds the GPU again, so a second unload would be refused.
        trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC", "ABC"],
                                             refcnt="0", reps=5)
        self.assertIsNone(problem)
        self.assertEqual([c.args[0][0] for c in run.call_args_list], ["rmmod", "modprobe"])
        self.assertEqual(len(trials), 1)
        self.assertEqual(bench.samples_requested("module_unload_us", 5), 1)

    def test_module_cycle_run_is_module_only_without_cuda_identification(self):
        driver = {"module": "nvidia_rs", "nvrm_version": "580", "module_version": None, "kernel": "7",
                  "device_name": None, "cuda_driver_api": None}
        trials = [{"module_unload_us": sample(), "module_load_us": sample()}]
        args = argparse.Namespace(pci_bdf=None, device=0, expect_module="nvidia_rs", repetitions=5,
                                  timeout=30, module_cycle=True, yes=True, skip=[], only=[])
        with (patch.object(bench, "driver_identity", return_value=driver),
              patch.object(bench, "preflight", return_value=None) as preflight,
              patch.object(bench, "check_health", return_value=None),
              patch.object(bench, "module_cycle", return_value=(trials, None)) as cycle,
              patch.object(bench, "execute_worker", return_value=[]) as worker,
              redirect_stdout(io.StringIO())):
            report = bench.run(args)
        # The GPU is unbound: no device node check, no CUDA worker, no identify.
        preflight.assert_not_called()
        worker.assert_not_called()
        cycle.assert_called_once()
        self.assertEqual(report["tests"]["module"]["status"], "OK")
        for case in ("cold", "context"):
            self.assertEqual(report["tests"][case]["reason"], bench.MODULE_CYCLE_ONLY)
        self.assertEqual(report["metrics"]["module_unload_us"]["requested"], 1)
        bench.validate(report)

    def test_module_preflight_checks_the_expected_module(self):
        args = argparse.Namespace(expect_module="nvidia_rs")
        with patch.object(bench, "check_health", return_value=None):
            self.assertEqual(bench.module_preflight(args, {"module": "nvidia"})["code"], "module_mismatch")
            self.assertEqual(bench.module_preflight(args, {"module": None})["code"], "module_unidentified")
            self.assertIsNone(bench.module_preflight(args, {"module": "nvidia_rs"}))

    def test_validate_accepts_per_repetition_module_metrics_from_older_captures(self):
        driver = {"module": "nvidia_rs", "nvrm_version": "580", "module_version": None, "kernel": "7",
                  "device_name": "GPU", "cuda_driver_api": 12090, "persistence_mode": "unknown"}
        skipped = [{"error": bench.error("opt_in_required", "--module-cycle"), "count": 3}]
        metrics = {name: bench.metric(name, skipped, 3) for name in bench.MODULE_METRICS}
        bench.validate(bench.make_report(argparse.Namespace(repetitions=3, timeout=30), driver, metrics, [], None))

    def test_cycle_refuses_when_parameters_cannot_be_established(self):
        trials, problem, run, _ = self.cycle(loaded=["nvidia_rs"], running=["ABC"], params=[None])
        run.assert_not_called()
        self.assertEqual((trials, problem["code"]), ([], "module_params_unverified"))

    def test_live_parameters_come_from_sysfs_and_unsafe_values_refuse(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(bench, "MODULE_ROOT", Path(tmp)):
            self.assertIsNone(bench.live_parameters("m"))
            params = Path(tmp) / "m" / "parameters"
            params.mkdir(parents=True)
            self.assertEqual(bench.live_parameters("m"), [])
            (params / "pci_target").write_text("0000:01:00.0\n")
            (params / "enable").write_text("Y\n")
            (params / "unset").write_text("(null)\n")
            (params / "blank").write_text("\n")
            self.assertEqual(bench.live_parameters("m"), ["blank=", "enable=Y", "pci_target=0000:01:00.0"])
            (params / "pci_target").write_text("*\n")
            self.assertEqual(bench.live_parameters("m"), ["blank=", "enable=Y", "pci_target=*"])
            (params / "sriov_reveal_armed").write_text("N\n")
            self.assertEqual(bench.live_parameters("m"), ["blank=", "enable=Y", "pci_target=*"])
            (params / "name").write_text("has space\n")
            self.assertIsNone(bench.live_parameters("m"))
            (params / "name").write_text("\n")
            (params / "bin").write_bytes(b"\xff\xfe")
            self.assertIsNone(bench.live_parameters("m"))

    def test_unload_timeout_withholds_recovery_command(self):
        def command(argv, name, timeout):
            return {"error": bench.error("timeout", name)} if argv[0] == "rmmod" else sample()

        for loaded, state in ((["nvidia_rs", None], "unconfirmed"),
                              (["nvidia_rs", "nvidia_rs"], "loaded")):
            with self.subTest(state=state):
                trials, problem, run, stderr = self.cycle(loaded=loaded, running=["ABC"], command=command)
                self.assertEqual(run.call_count, 1)
                self.assertEqual((problem["code"], problem["driver_state"], problem["module"]),
                                 ("timeout", state, "nvidia_rs"))
                self.assertNotIn("modprobe nvidia_rs", stderr)
                self.assertIn("Wait for the module operation", stderr)
                self.assertIn("error", trials[0]["module_unload_us"])

    def test_matching_build_after_reload_is_accepted(self):
        trials, problem, _, _ = self.cycle(loaded=["nvidia_rs"] * 2, running=["ABC", "ABC"])
        self.assertIsNone(problem)
        self.assertEqual(trials[0]["module_load_us"], sample())

    def test_reload_timeout_withholds_recovery_command(self):
        def command(argv, name, timeout):
            return {"error": bench.error("timeout", name)} if argv[0] == "modprobe" else sample()

        _, problem, run, stderr = self.cycle(loaded=["nvidia_rs", None, None], running=["ABC"], command=command)
        self.assertEqual((problem["code"], problem["driver_state"], problem["module"]),
                         ("timeout", "unconfirmed", "nvidia_rs"))
        self.assertEqual(problem["original_srcversion"], "ABC")
        self.assertEqual(problem["original_build_id_note"], b"id".hex())
        report = self.module_run(problem)
        self.assertEqual(report["stop"]["original_build_id_note"], b"id".hex())
        shared = share.scrub(report, set(), set(), set(), [])
        self.assertFalse({"original_srcversion", "original_build_id_note", "parameters"} & shared["stop"].keys())
        self.assertEqual(run.call_count, 2)
        for text in (stderr, bench.describe(problem)):
            self.assertNotIn("modprobe nvidia_rs", text)
            self.assertIn("Wait for the module operation", text)
            self.assertIn("PCI bindings", text)

    def test_recovery_advice_reloads_with_the_parameters_seen_before_the_cycle(self):
        def command(argv, name, timeout):
            return {"error": bench.error(1, name, "exit")} if argv[0] == "modprobe" else sample()

        _, problem, _, stderr = self.cycle(loaded=["nvidia_rs", None, None], running=["ABC"], command=command,
                                           params=lambda m: ["enable=Y", "pci_target=0000:01:00.0"])
        reload = "`modprobe nvidia_rs enable=Y pci_target=0000:01:00.0`"
        self.assertEqual(problem["parameters"], ["enable=Y", "pci_target=0000:01:00.0"])
        for text in (stderr, bench.describe(problem)):
            with self.subTest(text=text[:40]):
                # A bare modprobe would drop the GPU restriction, so it is only
                # named as the thing that may not restore it.
                self.assertIn(reload, text)
                self.assertNotIn("Run `modprobe nvidia_rs` as root", text)
                self.assertIn("/sys/module/nvidia_rs/parameters", text)
                self.assertIn("bare `modprobe nvidia_rs` or a reboot", text)
        # A capture written before parameters were recorded gets no bare command.
        older = {key: value for key, value in problem.items() if key != "parameters"}
        self.assertNotIn("`modprobe", bench.describe(older))
        self.assertIn("intended parameters", bench.describe(older))
        # A module with no parameters set can be reloaded plainly.
        self.assertIn("`modprobe nvidia_rs` (it had no parameters set",
                      bench.describe({**problem, "parameters": []}))

    def test_health_blocked_reload_gets_the_same_handoff(self):
        health = bench.error("kernel_health", "kernel taint check")
        calls = iter([None, health])
        args = argparse.Namespace(module_cycle=True, yes=True, repetitions=1, deadline=bench.time.monotonic() + 40, timeout=40)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "nvidia" / "holders").mkdir(parents=True)
            (root / "nvidia/drivers/pci:nvidia").mkdir(parents=True)
            (root / "nvidia/refcnt").write_text("0\n")
            with (patch.object(bench, "MODULE_ROOT", root), patch.object(bench.os, "geteuid", return_value=0),
                  patch.object(bench.shutil, "which", return_value=True),
                  patch.object(bench, "permissive_module_policy", return_value=True),
                  patch.object(bench, "loaded_module", side_effect=["nvidia", None]),
                  patch.object(bench, "running_build", return_value="A"),
                  patch.object(bench, "installed_build", return_value="A"),
                  patch.object(bench, "running_build_id", return_value=b"id"),
                  patch.object(bench, "live_parameters", return_value=[]),
                  patch.object(bench, "module_loader", return_value=Path("/lib/modules/nvidia.ko")),
                  patch.object(bench, "installed_build_id", return_value=b"id"),
                  patch.object(bench, "health_problem", return_value=None),
                  patch.object(bench, "check_health", side_effect=lambda: next(calls)),
                  patch.object(bench, "command_sample", return_value=sample()),
                  redirect_stderr(io.StringIO())):
                _, problem = bench.module_cycle(args, "nvidia")
        self.assertEqual((problem["code"], problem["driver_state"]), ("module_unloaded", "unconfirmed"))
        self.assertIn("modprobe nvidia", bench.describe(problem))

    def test_run_carries_the_terminal_module_error_into_comparison(self):
        driver = {"module": "nvidia_rs", "nvrm_version": "580", "module_version": None, "kernel": "7",
                  "device_name": "GPU", "cuda_driver_api": 12090, "persistence_mode": "unknown"}
        failure = {**bench.error("module_not_loaded", "module_load_us"),
                   "driver_state": "unconfirmed", "module": "nvidia_rs"}
        trials = [{"module_unload_us": sample(), "module_load_us": {"error": bench.error("module_not_loaded", "module_load_us")}}]
        args = argparse.Namespace(pci_bdf=None, device=0, expect_module="nvidia_rs", repetitions=1,
                                  timeout=30, module_cycle=True, yes=True, skip=[],
                                  only=["module"])
        with (patch.object(bench, "driver_identity", return_value=driver),
              patch.object(bench, "preflight", return_value=None),
              patch.object(bench, "check_health", return_value=None),
              patch.object(bench, "module_cycle", return_value=(trials, failure)),
              patch.object(bench, "execute_worker", return_value=[{"identity": driver}]),
              redirect_stdout(io.StringIO())):
            report = bench.run(args)
        self.assertIn({"case": "module", **failure}, report["worker_errors"])
        bench.validate(report)
        other = json.loads(json.dumps(report))
        other["metrics"]["module_unload_us"]["trials"][0]["value"] = 40
        other["metrics"]["module_unload_us"] = bench.metric("module_unload_us",
                                                            other["metrics"]["module_unload_us"]["trials"], 1)
        rows = bench.metric_comparison(other, report, 5)
        self.assertEqual(rows["module_unload_us"][1], "partial")


class LlmTrustTest(unittest.TestCase):
    def test_local_runtime_needs_an_explicit_choice(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {}, clear=True):
            checkout = Path(tmp) / "target/llama.cpp/build/bin"
            checkout.mkdir(parents=True)
            for name in ("llama-bench", "llama-completion"):
                (checkout / name).touch(mode=0o755)
            cwd = os.getcwd()
            os.chdir(tmp)
            try:
                self.assertIsNone(llm.local_runtime({"llama_bin": None}))
            finally:
                os.chdir(cwd)
            for name in ("LLAMA_BENCH", "LLAMA_COMPLETION"):
                with self.subTest(name=name), patch.dict(os.environ, {name: str(checkout / name.lower().replace("_", "-"))}):
                    self.assertIsNone(llm.local_runtime({"llama_bin": None}))
            runtime = llm.local_runtime({"llama_bin": str(checkout)})
            self.assertEqual((runtime.bench, runtime.completion, runtime.origin),
                             (checkout / "llama-bench", checkout / "llama-completion", "local"))
            (checkout / "llama-completion").unlink()
            with self.assertRaisesRegex(llm.Skip, "--llama-bin"):
                llm.local_runtime({"llama_bin": str(checkout)})

    def test_cache_must_be_private_to_this_user(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "cache"
            llm.private_dir(cache)
            self.assertEqual(cache.stat().st_mode & 0o777, 0o700)
            for mode in (0o770, 0o707, 0o777, 0o775):
                cache.chmod(mode)
                with self.subTest(mode=oct(mode)), patch.object(llm.sys, "stderr", new=io.StringIO()) as err:
                    llm.private_dir(cache)
                    self.assertEqual(cache.stat().st_mode & 0o777, mode & ~0o022)
                    self.assertEqual(err.getvalue().count("Tightened"), 1)
            cache.chmod(0o775)
            with patch.object(Path, "chmod", side_effect=PermissionError("no")), \
                    self.assertRaisesRegex(llm.Skip, "could not be tightened"):
                llm.private_dir(cache)
            cache.chmod(0o755)
            llm.private_dir(cache)
            with patch.object(llm.os, "geteuid", return_value=os.geteuid() + 1):
                with self.assertRaisesRegex(llm.Skip, "owned by this user"):
                    llm.private_dir(cache)
            link = Path(tmp) / "link"
            link.symlink_to(cache)
            with self.assertRaisesRegex(llm.Skip, "real directory"):
                llm.private_dir(link)

    def test_replaceable_ancestor_stops_cache_setup_before_creating_anything(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shared = root / "shared"
            shared.mkdir()
            shared.chmod(0o777)
            link = root / "alias"
            link.symlink_to(shared)
            for parent in (shared, link):
                with self.subTest(parent=parent), self.assertRaisesRegex(llm.Skip, "parent"):
                    llm.private_dir(parent / "new" / "cache")
                self.assertFalse((shared / "new").exists())
            shared.chmod(0o1777)
            with self.assertRaises(llm.Skip):
                llm.private_dir(shared)
            self.assertEqual(shared.stat().st_mode & 0o1777, 0o1777)
            llm.private_dir(shared / "new" / "cache")
            self.assertEqual((shared / "new").stat().st_mode & 0o777, 0o700)
            for path in (link / "new" / "cache", shared / "new" / ".."):
                with self.subTest(path=path), self.assertRaisesRegex(llm.Skip, "parent"):
                    llm.private_dir(path)

    def test_extracted_tree_is_reused_only_when_private(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp)
            archive = cache / "tool.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                data = b"fresh"
                member = tarfile.TarInfo("bin/llama-bench")
                member.size, member.mode = len(data), 0o755
                tar.addfile(member, io.BytesIO(data))
            data = archive.read_bytes()
            info = {"sha256": llm.hashlib.sha256(data).hexdigest(), "size": len(data)}
            dest = cache / f"tool.tar.gz-{info['sha256']}"
            (dest / "bin").mkdir(parents=True)
            program = dest / "bin" / "llama-bench"
            program.write_text("planted")
            program.chmod(0o755)
            (dest / "bin").chmod(0o755)
            dest.chmod(0o755)
            with patch.object(llm, "fetch", return_value=(archive, info)):
                self.assertEqual(llm.cached_archive("cuda", cache, True, Mock(), cache)[0], dest)
                self.assertEqual(program.read_text(), "planted")  # private: reused as it is
                # Once group-writable, its contents are not trusted again by chmod alone.
                program.chmod(0o775)
                with patch.object(llm.sys, "stderr", new=io.StringIO()) as err:
                    llm.cached_archive("cuda", cache, True, Mock(), cache)
                self.assertEqual(program.read_text(), "fresh")
                self.assertEqual(program.stat().st_mode & 0o022, 0)
                self.assertIn("rebuilt from the verified", err.getvalue())
                (dest / "escape").symlink_to("/etc")
                with self.assertRaisesRegex(RuntimeError, "not private"):
                    llm.cached_archive("cuda", cache, True, Mock(), cache)
                (dest / "escape").unlink()
                # A tree owned by someone else is refused even in a private cache.
                with patch.object(llm, "cache_lock", lambda *a: contextlib.nullcontext()), \
                        patch.object(llm.os, "geteuid", return_value=os.geteuid() + 1):
                    with self.assertRaisesRegex(RuntimeError, "not private"):
                        llm.cached_archive("cuda", cache, True, Mock(), cache)
                # A symlinked cache entry is refused, whatever its target looks like.
                target = cache / "elsewhere"
                shutil.copytree(dest, target)
                shutil.rmtree(dest)
                dest.symlink_to(target)
                with self.assertRaisesRegex(RuntimeError, "not private"):
                    llm.cached_archive("cuda", cache, True, Mock(), cache)
                self.assertTrue(dest.is_symlink())

    def test_cached_source_build_is_reused_only_when_private(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp)
            dest = cache / f"llama-{llm.TAG}-sm70-{llm.MANIFEST['source'].sha256[:12]}"
            for name in ("llama-bench", "llama-completion"):
                (dest / "bin").mkdir(parents=True, exist_ok=True)
                (dest / "bin" / name).touch(mode=0o755)
            (dest / "source.json").write_text("{}")
            # Set the modes explicitly: under umask 002 the tree would be group
            # writable and rebuilt instead of reused.
            for path, mode in ((dest, 0o755), (dest / "bin", 0o755), (dest / "source.json", 0o644),
                               (dest / "bin" / "llama-bench", 0o755),
                               (dest / "bin" / "llama-completion", 0o755)):
                path.chmod(mode)
            options = {"cache_dir": cache, "staging_dir": cache, "offline": True}
            self.assertEqual(llm.build_cuda({"compute_capability": (7, 0)}, options, Mock(), Mock()).origin,
                             "cuda-source")
            # A build that was group/other writable is rebuilt, not just chmod'ed.
            (dest / "bin" / "llama-bench").chmod(0o757)
            with patch.object(llm.shutil, "which", return_value=None), \
                    patch.object(llm.sys, "stderr", new=io.StringIO()) as err, \
                    self.assertRaisesRegex(llm.Skip, "nvcc is unavailable"):
                llm.build_cuda({"compute_capability": (7, 0)}, options, Mock(), Mock())
            self.assertFalse(dest.exists())
            self.assertIn("rebuilt from the verified", err.getvalue())

    def test_source_build_foreign_owner_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp)
            dest = cache / f"llama-{llm.TAG}-sm70-{llm.MANIFEST['source'].sha256[:12]}"
            for name in ("llama-bench", "llama-completion"):
                (dest / "bin").mkdir(parents=True, exist_ok=True)
                (dest / "bin" / name).touch(mode=0o755)
            options = {"cache_dir": cache, "staging_dir": cache, "offline": True}
            with patch.object(llm, "cache_lock", lambda *a: contextlib.nullcontext()), \
                    patch.object(llm.os, "geteuid", return_value=os.geteuid() + 1), \
                    self.assertRaisesRegex(RuntimeError, "not private"):
                llm.build_cuda({"compute_capability": (7, 0)}, options, Mock(), Mock())

    def test_foreign_owned_entry_is_refused_not_tightened(self):
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp) / "tree"
            (tree / "bin").mkdir(parents=True)
            program = tree / "bin" / "llama-bench"
            program.touch()
            program.chmod(0o775)
            real = os.lstat

            def foreign(path, *args, **kwargs):
                info = real(path, *args, **kwargs)
                if str(path).endswith("llama-bench"):
                    values = list(info)
                    values[4] = os.geteuid() + 1
                    return os.stat_result(values)
                return info

            with patch.object(Path, "lstat", lambda self, **kw: foreign(self)):
                self.assertEqual(llm.tree_state(tree), "foreign")
            self.assertEqual(program.stat().st_mode & 0o777, 0o775)

    def test_cached_fifo_is_refused_without_blocking_on_open(self):
        with tempfile.TemporaryDirectory() as tmp:
            fifo = Path(tmp) / "m.gguf"
            os.mkfifo(fifo, 0o600)
            outcome = []

            def read():
                try:
                    llm.read_owned(fifo)
                except llm.Skip as exc:
                    outcome.append(exc)

            reader = threading.Thread(target=read, daemon=True)
            reader.start()
            reader.join(2)
            if reader.is_alive():
                # Release the blocked open so the test run can finish.
                os.close(os.open(fifo, os.O_WRONLY | os.O_NONBLOCK))
                reader.join(2)
                self.fail("opening a cached FIFO blocked before its type was checked")
            self.assertRegex(str(outcome[0]), "not a regular file owned by this user")

    def test_lock_file_is_never_a_followed_symlink_or_foreign_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "cache"
            victim = Path(tmp) / "victim"
            victim.write_text("keep")
            victim.chmod(0o644)
            llm.private_dir(cache)
            (cache / "x.lock").symlink_to(victim)
            with self.assertRaisesRegex(llm.Skip, "lock file"), llm.cache_lock(cache, "x"):
                self.fail("lock must not be taken through a symlink")
            self.assertEqual((victim.read_text(), victim.stat().st_mode & 0o777), ("keep", 0o644))
            (cache / "x.lock").unlink()
            (cache / "x.lock").touch()
            with patch.object(llm, "private_dir"), patch.object(llm.os, "geteuid", return_value=os.geteuid() + 1), \
                    self.assertRaisesRegex(llm.Skip, "lock file"), llm.cache_lock(cache, "x"):
                self.fail("a foreign lock file must be refused")
            with llm.cache_lock(cache, "x"):
                pass

    @staticmethod
    def tool_archive(path, text):
        with tarfile.open(path, "w:gz") as tar:
            data = text.encode()
            member = tarfile.TarInfo("bin/llama-bench")
            member.size, member.mode = len(data), 0o755
            tar.addfile(member, io.BytesIO(data))
        return path.read_bytes()

    def test_archive_is_extracted_from_the_bytes_that_were_verified(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            good = self.tool_archive(root / "good.tar.gz", "verified")
            bad = self.tool_archive(root / "bad.tar.gz", "planted")
            pin = llm.Artifact("tool.tar.gz", "https://example.invalid/tool", len(good),
                               llm.hashlib.sha256(good).hexdigest())
            real_extract = llm.extract
            for swap in ("before_extract", "after_hash", "symlink"):
                cache, stage = root / swap / "cache", root / swap / "stage"
                llm.private_dir(cache)
                stage.mkdir(mode=0o700)
                final = cache / pin.name
                report = Mock()
                if swap == "symlink":
                    # A verified-looking file outside the cache stays changeable
                    # by whoever owns it, so the entry is refused, not followed.
                    (root / swap / "elsewhere").write_bytes(good)
                    final.symlink_to(root / swap / "elsewhere")
                else:
                    final.write_bytes(good)
                if swap == "after_hash":
                    report.side_effect = lambda *a, _final=final: _final.write_bytes(bad)

                def swapping(path, directory, _swap=swap, _final=final):
                    if _swap == "before_extract":
                        _final.write_bytes(bad)
                    return real_extract(path, directory)

                with self.subTest(swap=swap), patch.dict(llm.MANIFEST, {"cuda": pin}), \
                        patch.object(llm, "extract", side_effect=swapping):
                    if swap == "before_extract":
                        dest, _ = llm.cached_archive("cuda", cache, True, report, stage)
                        self.assertEqual((dest / "bin" / "llama-bench").read_text(), "verified")
                    elif swap == "after_hash":
                        with self.assertRaisesRegex(RuntimeError, "changed after it was verified"):
                            llm.cached_archive("cuda", cache, True, report, stage)
                        self.assertFalse((cache / f"{pin.name}-{pin.sha256}").exists())
                    else:
                        with self.assertRaisesRegex(llm.Skip, "not a regular file owned by this user"):
                            llm.cached_archive("cuda", cache, True, report, stage)
                        report.assert_not_called()
                        self.assertTrue(final.is_symlink())

    def test_part_file_is_never_a_followed_symlink_or_foreign_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            victim = Path(tmp) / "victim"
            victim.write_text("keep")
            part = Path(tmp) / "m.gguf.part"
            part.symlink_to(victim)
            pin = llm.Artifact("m.gguf", "https://example.invalid/m", None, None)
            with patch.object(llm, "urlopen") as opened:
                with self.assertRaises(OSError):
                    llm.resume_download(pin, part)
                opened.assert_not_called()
            self.assertEqual(victim.read_text(), "keep")
            part.unlink()
            part.write_text("old")
            with patch.object(llm.os, "geteuid", return_value=os.geteuid() + 1), \
                    patch.object(llm, "urlopen") as opened:
                with self.assertRaisesRegex(PermissionError, "owned by this user"):
                    llm.resume_download(pin, part)
                opened.assert_not_called()
            self.assertEqual(part.read_text(), "old")

    def test_valid_part_file_still_resumes_and_restarts(self):
        class Response:
            def __init__(self, status, body, headers):
                self.status, self.headers, self._body = status, headers, io.BytesIO(body)

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def read(self, size):
                return self._body.read(size)

        pin = llm.Artifact("m.gguf", "https://example.invalid/m", 10, None)
        with tempfile.TemporaryDirectory() as tmp:
            part = Path(tmp) / "m.gguf.part"
            part.write_bytes(b"abcd")
            resumed = Response(206, b"efghij", {"Content-Range": "bytes 4-9/10"})
            with patch.object(llm, "urlopen", return_value=resumed), \
                    patch.object(llm.sys, "stderr", new=io.StringIO()):
                llm.resume_download(pin, part)
            self.assertEqual(part.read_bytes(), b"abcdefghij")
            part.write_bytes(b"zzzz")
            restarted = Response(200, b"0123456789", {})
            with patch.object(llm, "urlopen", return_value=restarted), \
                    patch.object(llm.sys, "stderr", new=io.StringIO()):
                llm.resume_download(pin, part)
            self.assertEqual((part.read_bytes(), part.stat().st_mode & 0o777), (b"0123456789", 0o600))

    def test_new_cache_and_trees_are_owner_only_whatever_the_umask(self):
        old = os.umask(0o002)
        try:
            with tempfile.TemporaryDirectory() as tmp:
                cache = Path(tmp) / "a" / "cache"
                llm.private_dir(cache)
                self.assertEqual(cache.stat().st_mode & 0o777, 0o700)
                tree = cache / "tree"
                (tree / "sub").mkdir(parents=True)
                (tree / "sub" / "tool").touch(mode=0o775)
                (tree / "sub" / "data").write_text("x")
                llm.secure_tree(tree)
                for directory in (tree, tree / "sub"):
                    self.assertEqual(directory.stat().st_mode & 0o777, 0o700)
                self.assertEqual((tree / "sub" / "tool").stat().st_mode & 0o777, 0o755)
                self.assertEqual((tree / "sub" / "data").stat().st_mode & 0o022, 0)
                with llm.cache_lock(cache, "x"):
                    self.assertEqual((cache / "x.lock").stat().st_mode & 0o777, 0o600)
        finally:
            os.umask(old)

    def test_untrusted_cache_skips_before_a_worker_starts(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp)
            args = bench.parse_args(["run", "--only", "llm", "--cache-dir", str(cache)])
            with patch.object(bench, "bounded") as worker, \
                    patch.object(llm.os, "geteuid", return_value=os.geteuid() + 1):
                events = bench.execute_worker(args, "llm_cuda", 1)
            worker.assert_not_called()
            self.assertEqual(events[0]["error"]["code"], "llm_skipped")
            self.assertIn("others cannot write", events[0]["error"]["operation"])

    def release_run(self, **options):
        gpu = {"free_bytes": 8 * 1024 * llm.MIB, "compute_capability": [6, 1], "ordinal": 0}
        runtime = llm.Runtime(Path("llama-bench"), Path("llama-completion"), (), llm.TAG, "release")
        built = llm.Runtime(Path("b"), Path("c"), (), llm.TAG, "cuda-source")
        measure = Mock(side_effect=[llm.NoCudaKernel(), None])
        build = Mock(return_value=built)
        opts = {"cache_dir": "/unused", "offline": False, "llm_model": None, "llama_bin": None,
                "repetitions": 1, **options}
        with (patch.object(llm, "local_runtime", return_value=None),
              patch.object(llm, "release_runtime", return_value=runtime),
              patch.object(llm, "fetch", return_value=(Path("model.gguf"), {"sha256": "ab"})),
              patch.object(llm, "measure", measure), patch.object(llm, "build_cuda", build)):
            try:
                llm.run_llm("cuda", gpu, opts, Mock(), Mock())
            except llm.Skip as exc:
                return build, measure, str(exc)
        return build, measure, None

    def test_source_build_needs_its_own_opt_in(self):
        build, measure, skipped = self.release_run()
        build.assert_not_called()
        self.assertEqual(measure.call_count, 1)
        self.assertIn("--allow-source-build", skipped)
        build, measure, skipped = self.release_run(allow_source_build=True)
        build.assert_called_once()
        self.assertEqual((measure.call_count, skipped), (2, None))

    def test_source_build_flag_is_recorded_and_listed(self):
        args = bench.parse_args(["run", "--llm", "--allow-source-build"])
        self.assertTrue(args.allow_source_build)
        self.assertFalse(bench.parse_args(["run", "--llm"]).allow_source_build)
        report = bench.make_report(args, {}, {}, [], None)
        self.assertIs(report["settings"]["allow_source_build"], True)
        entry = next(row for row in bench.test_catalogue() if row["name"] == "llm")
        self.assertEqual([item["flag"] for item in entry["extra_opt_ins"]], ["--allow-source-build", "--llama-bin DIR"])
        self.assertTrue(all(item["ask_user"] for item in entry["extra_opt_ins"]))
        self.assertTrue(all(row["extra_opt_ins"] == [] for row in bench.test_catalogue() if row["name"] != "llm"))

    def test_llm_never_shares_an_invocation_with_module_cycling(self):
        with patch.object(bench.os, "geteuid", return_value=0):
            for extra in (["--llm"], ["--only", "llm"]):
                with self.subTest(extra=extra), redirect_stderr(io.StringIO()) as stderr, self.assertRaises(SystemExit):
                    bench.parse_args(["run", "--module-cycle", "--yes", *extra])
                self.assertIn("separate invocations", stderr.getvalue())
            args = bench.parse_args(["run", "--module-cycle", "--yes"])
        self.assertEqual(bench.selection_reason(argparse.Namespace(**{**vars(args), "llm": True}), "llm_cuda"),
                         bench.LLM_WITH_MODULE_CYCLE)


class CaptureHandlingTest(unittest.TestCase):
    def report(self, **extra):
        driver = {"module": "nvidia", "nvrm_version": "580.1", "module_version": None, "kernel": "7.0",
                  "device_name": "GPU", "cuda_driver_api": 12090}
        report = bench.make_report(argparse.Namespace(repetitions=1, timeout=30), driver, {}, [], None)
        report.update(extra)
        return report

    def test_llm_metadata_is_validated_when_present(self):
        bench.validate(self.report())
        report = self.report()
        del report["llm"]
        bench.validate(report)  # Older captures omit the field.
        artifact = {"sha256": "a" * 64, "size": 1, "verified": True}
        bench.validate(self.report(llm={"cuda": {"model": artifact, "artifacts": {"cuda": artifact},
                                                 "runtime": {"tag": "b1"}, "output_sha256": "b" * 64,
                                                 "error": bench.error("llm_failed", "x", "llm")}}))
        for bad in (None, [], "x", {"rocm": {}}, {"cuda": None}, {"cuda": {"model": []}},
                    {"cuda": {"runtime": None}}, {"cuda": {"artifacts": {"cuda": {}}}},
                    {"cuda": {"artifacts": {"cuda": {"sha256": 5}}}}, {"cuda": {"model": {"sha256": 5}}},
                    {"cuda": {"output_sha256": 5}}, {"cuda": {"error": "boom"}}):
            with self.subTest(llm=bad), self.assertRaises(ValueError):
                bench.validate(self.report(llm=bad))

    def test_compare_reports_a_validation_error_for_null_llm(self):
        good, bad = self.report(), self.report(llm=None)
        with self.assertRaises(ValueError):
            bench.compare(good, bad)

    def test_interrupt_replays_completed_llm_events_into_the_capture(self):
        events = [{"llm": {"artifact": ["cuda", {"name": "a", "sha256": "a" * 64}]}},
                  {"llm": {"sample": ["pp512_tps", 1]}},
                  {"llm": {"reset_samples": True}},
                  {"llm": {"runtime": {"tag": "b1", "origin": "cuda-source"}}},
                  {"llm": {"sample": ["pp512_tps", 200]}}]
        driver = {"module": "nvidia", "nvrm_version": "580", "module_version": None, "kernel": "7",
                  "device_name": "GPU", "cuda_driver_api": 12090, "persistence_mode": "unknown"}
        args = bench.parse_args(["run", "--only", "llm", "--reps", "1"])
        real = bench.llm_results
        calls = []

        def results(case, items, metadata):
            calls.append(metadata)
            if len(calls) == 1:
                real(case, [next(iter(items))], metadata)
                raise KeyboardInterrupt
            return real(case, items, metadata)

        def worker(_, case, reps):
            return [{"identity": driver}] if case == "identity" else events

        with (patch.object(bench, "driver_identity", return_value=driver),
              patch.object(bench, "preflight", return_value=None),
              patch.object(bench, "check_health", return_value=None),
              patch.object(bench, "execute_worker", side_effect=worker),
              patch.object(bench, "llm_results", side_effect=results),
              redirect_stdout(io.StringIO())):
            report = bench.run(args)
        self.assertTrue(report["interrupted"])
        self.assertEqual(report["metrics"]["llm_cuda_pp512_tps"]["stats"]["median"], 200)
        self.assertEqual(report["llm"]["cuda"]["runtime"]["origin"], "cuda-source")
        self.assertEqual(report["llm"]["cuda"]["artifacts"]["cuda"]["name"], "a")
        self.assertEqual(report["metrics"]["llm_cuda_pp512_tps"]["trials"], [{"value": 200, "bytes": None}])
        self.assertIsNot(calls[0], calls[1])
        bench.validate(report)

    def test_interrupt_replay_keeps_the_backend_error(self):
        failure = bench.error(7, "llm_cuda", "exit")
        events = [{"llm": {"sample": ["pp512_tps", 200]}}, {"error": failure}]
        driver = {"module": "nvidia", "nvrm_version": "580", "module_version": None, "kernel": "7",
                  "device_name": "GPU", "cuda_driver_api": 12090, "persistence_mode": "unknown"}
        args = bench.parse_args(["run", "--only", "llm", "--reps", "1"])
        real = bench.llm_results
        calls = []

        def results(case, items, metadata):
            calls.append(metadata)
            if len(calls) == 1:
                real(case, items, metadata)
                raise KeyboardInterrupt
            return real(case, items, metadata)

        def worker(_, case, reps):
            return [{"identity": driver}] if case == "identity" else events

        with (patch.object(bench, "driver_identity", return_value=driver),
              patch.object(bench, "preflight", return_value=None),
              patch.object(bench, "check_health", return_value=None),
              patch.object(bench, "execute_worker", side_effect=worker),
              patch.object(bench, "llm_results", side_effect=results),
              redirect_stdout(io.StringIO())):
            report = bench.run(args)
        self.assertTrue(report["interrupted"])
        self.assertEqual(report["llm"]["cuda"]["error"], failure)
        self.assertEqual(report["metrics"]["llm_cuda_pp512_tps"]["stats"]["median"], 200)
        bench.validate(report)

    def test_interrupt_during_worker_cleanup_keeps_events_and_failure(self):
        args = bench.parse_args(["run", "--reps", "1"])
        sample_event = {"llm": {"sample": ["pp512_tps", 200]}}
        temporary_directory = bench.tempfile.TemporaryDirectory

        @contextmanager
        def directory(**kwargs):
            with temporary_directory(**kwargs) as path:
                yield path
            if kwargs.get("prefix") == ".worker-":
                raise KeyboardInterrupt

        def bounded(argv, timeout, **kwargs):
            Path(argv[-2]).write_text(json.dumps(sample_event) + "\n")
            return 3

        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(bench.tempfile, "TemporaryDirectory", side_effect=directory), \
                patch.object(bench, "bounded", side_effect=bounded), \
                patch.object(args, "cache_dir", tmp):
            events = bench.execute_worker(args, "llm_cuda", 1)
        self.assertEqual(events, [sample_event, {"error": bench.error(3, "llm_cuda", "exit")},
                                  {"error": bench.error("interrupted", "llm_cuda")}])

    def test_interrupt_after_a_cache_refusal_keeps_the_marker(self):
        args = bench.parse_args(["run", "--reps", "1"])
        temporary_directory = bench.tempfile.TemporaryDirectory

        @contextmanager
        def directory(**kwargs):
            with temporary_directory(**kwargs) as path:
                yield path
            raise KeyboardInterrupt

        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(bench.tempfile, "TemporaryDirectory", side_effect=directory), \
                patch.object(bench.llm, "private_dir", side_effect=bench.llm.Skip("cache not private")), \
                patch.object(args, "cache_dir", tmp):
            events = bench.execute_worker(args, "llm_cuda", 1)
        self.assertEqual(events, [{"error": bench.error("llm_skipped", "cache not private", "llm")},
                                  {"error": bench.error("interrupted", "llm_cuda")}])

    def test_version_fields_keep_real_versions_and_drop_addresses(self):
        for value in ("6.8.0-155-generic", "580.196.07", "24.04", "6.12.4+deb13-amd64", "6.1.0-13-amd64"):
            self.assertEqual(share.version(value), value)
        self.assertEqual(share.version("6.8.0-192.168.1.10"), "6.8.0")
        self.assertEqual(share.version("6.8.0-dead.beef.cafe"), "6.8.0")
        # Four-part releases stay. An address joined by "_" is still removed.
        self.assertEqual(share.version("6.6.87.2-microsoft-standard-WSL2"), "6.6.87.2-microsoft-standard-WSL2")
        self.assertEqual(share.version("6.8.0-192.168.1.10_private"), "6.8.0_private")
        self.assertEqual(share.version("6.6.87.2-192.168.1.10"), "6.6.87.2")
        self.assertIsNone(share.version("192.168.1.10"))
        self.assertNotIn("192.168", share.version("6.8.0-x_192.168.1.10_y") or "")
        self.assertIsNone(share.version("host-6.8"))
        self.assertIsNone(share.version(None))
        driver = {"module": "nvidia", "cuda_driver_api": None, "kernel": "6.8.0-10.0.0.7",
                  "nvrm_version": "580.1.2.3.4", "module_version": "580.1-aa:bb:cc:dd:ee:ff",
                  "distro_version": "24.04", "device_name": "GPU", "distro": "Ubuntu"}
        cleaned = share.identity(driver, [])
        self.assertEqual((cleaned["kernel"], cleaned["distro_version"]), ("6.8.0", "24.04"))
        self.assertEqual(cleaned["distro"], "Ubuntu")
        self.assertIsNone(share.identity(driver, ["Ubuntu"])["distro"])
        self.assertIsNone(share.identity(driver, ["24.04"])["distro_version"])
        wsl = share.identity({**driver, "kernel": "6.6.87.2-microsoft-standard-WSL2"}, [])
        self.assertEqual(wsl["kernel"], "6.6.87.2-microsoft-standard-WSL2")
        for key in ("nvrm_version", "module_version"):
            self.assertNotRegex(cleaned[key] or "", r"\d+\.\d+\.\d+\.\d+|[0-9a-f]{2}:[0-9a-f]{2}")

    def test_kernel_release_keeps_distro_flavours_and_redacts_local_suffixes(self):
        for value in ("6.8.0-155-generic", "7.0.14-32-pve", "6.6.87.2-microsoft-standard-WSL2",
                      "6.12.4+deb13-amd64", "6.11.5-300.fc41.x86_64", "5.14.0-427.13.1.el9_4.x86_64",
                      "6.12.9-arch1-1", "6.4.0-150600.23.25-default", "6.6.51+rpt-rpi-2712",
                      "6.13.0-rc3-00123-gabcdef123", "6.1.0-27-cloud-amd64", "6.12.0"):
            self.assertEqual(share.kernel_release(value), value)
        for value, expected in (("6.12.0-labhost", "6.12.0-redacted"),
                                ("6.12.0-lab-host-gpu", "6.12.0-redacted"),
                                ("6.8.0-155-generic-labhost", "6.8.0-155-generic-redacted"),
                                ("6.12.0labhost", "6.12.0-redacted"),
                                ("6.8.0-192.168.1.10_labhost", "6.8.0-redacted")):
            self.assertEqual(share.kernel_release(value), expected)
        self.assertIsNone(share.kernel_release("host-6.8"))
        # A machine name in the release is removed from both shared files even
        # when the capture has no separate hostname field.
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(io.StringIO()) as out:
            root = Path(tmp)
            capture = self.report()
            capture["driver"]["kernel"] = "6.12.0-labhost01"
            capture["driver"]["distro"] = "Ubuntu labhost-private"
            capture["driver"]["distro_version"] = "24.04-labhost02"
            (root / "a.json").write_text(json.dumps(capture))
            self.assertEqual(bench.main(["report", str(root / "a.json"), "--field-report",
                                         "--out-dir", str(root / "share")]), 0)
            shared = {path.name: path.read_text() for path in (root / "share").iterdir()}
        self.assertEqual(json.loads(shared["result.json"])["runs"][0]["driver"]["kernel"], "6.12.0-redacted")
        for name, text in shared.items():
            self.assertNotIn("labhost", text, name)
        self.assertIn("kernel release suffixes", out.getvalue())

    def test_suggested_result_path_differs_for_distinct_bundles(self):
        run = {"driver": {"device_name": "RTX 500", "compute_capability": [8, 9]}, "tool": {"date": "20261215"}}
        first = share.result_path(run, {"runs": [1]})
        self.assertRegex(first.name, r"^rtx-500-20261215-[0-9a-f]{8}\.json$")
        self.assertEqual(first, share.result_path(run, {"runs": [1]}))
        self.assertNotEqual(first, share.result_path(run, {"runs": [2]}))


class ModelPathTest(unittest.TestCase):
    def test_commas_get_aliases_and_ordinary_paths_pass_through(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            staging = root / "stage"
            staging.mkdir()
            plain = root / "model.gguf"
            plain.touch()
            self.assertEqual(llm.comma_free(plain, staging), plain)
            folder = root / "a,b"
            folder.mkdir()
            shards = [folder / f"big,v1-{index:05d}-of-00002.gguf" for index in (1, 2)]
            for shard in shards:
                shard.write_bytes(b"x")
            alias = llm.comma_free(shards[0], staging)
            self.assertNotIn(",", str(alias))
            self.assertEqual(alias.parent.parent, staging)
            self.assertEqual(alias.name, "big_v1-00001-of-00002.gguf")
            self.assertEqual([path.name for path in llm.model_shards(alias)],
                             ["big_v1-00001-of-00002.gguf", "big_v1-00002-of-00002.gguf"])
            for path in llm.model_shards(alias):
                self.assertTrue(path.is_symlink() and path.resolve() in [s.resolve() for s in shards])
            with self.assertRaisesRegex(llm.Skip, "comma"):
                llm.comma_free(shards[0], None)
            commas = root / "st,age"
            commas.mkdir()
            with self.assertRaisesRegex(llm.Skip, "comma"):
                llm.comma_free(shards[0], commas)

    def test_measure_passes_a_comma_free_model_to_both_llama_programs(self):
        rows = [{"n_prompt": 512, "n_gen": 0, "samples_ts": [200]}, {"n_prompt": 0, "n_gen": 128, "samples_ts": [20]}]
        log = "llama_model_load: offloaded 29/29 layers to GPU\nCUDA0 model buffer size = 1062.00 MiB"
        runtime = llm.Runtime(Path("llama-bench"), Path("llama-completion"), (), llm.TAG, "local")
        seen = []

        def command(argv, *, env, gpu):
            if "--version" in argv:
                return "version: b13304", ""
            seen.append(argv[argv.index("-m") + 1])
            return (json.dumps(rows) if argv[0] == runtime.bench else "answer", log)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "a,b").mkdir()
            model = root / "a,b" / "m.gguf"
            model.write_bytes(b"x")
            (root / "stage").mkdir()
            llm.measure(runtime, "cuda", {"ordinal": 0, "free_bytes": 1 << 40}, model, 0,
                        {"repetitions": 1, "staging_dir": str(root / "stage")}, command, lambda event: None)
        self.assertEqual(len(seen), 2)
        self.assertTrue(all("," not in path and path.endswith("m.gguf") for path in seen))


class CudaWorkerTest(unittest.TestCase):
    def test_failed_unregister_stops_the_workload_and_keeps_the_mapping(self):
        events = []

        class FakeCuda:
            pci_bdf = None

            def init(self):
                pass

            def entry(self, name):
                pass

            def __call__(self, name, *args):
                events.append(name)
                if name == "cuMemHostUnregister":
                    raise cuda.CudaError(name, 1)

            @contextmanager
            def context(self):
                try:
                    yield
                finally:
                    events.append("context closed")

        output = io.StringIO()
        before = len(cuda.ABANDONED_MAPPINGS)
        with patch.object(cuda, "Cuda", return_value=FakeCuda()):
            bench.worker("register", 0, "", 3, output)
        rows = [json.loads(line) for line in output.getvalue().splitlines()]
        self.assertEqual(events, ["cuMemHostRegister_v2", "cuMemHostUnregister", "context closed"])
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["trial"]["host_register_us"]["error"]["operation"], "cuMemHostUnregister")
        self.assertEqual(len(cuda.ABANDONED_MAPPINGS), before + 1)
        self.assertFalse(cuda.ABANDONED_MAPPINGS[-1].closed)
        cuda.ABANDONED_MAPPINGS.pop().close()

    def test_confirmed_unregister_releases_the_mapping_after_the_context(self):
        events = []
        mappings = []

        class Tracked(mmap.mmap):
            def __init__(self, *args, **kwargs):
                mappings.append(self)

        class FakeCuda:
            pci_bdf = None

            def init(self):
                pass

            def __call__(self, name, *args):
                events.append(name)

            @contextmanager
            def context(self):
                yield
                events.append(("context closed", mappings[0].closed))

        output = io.StringIO()
        before = len(cuda.ABANDONED_MAPPINGS)
        with patch.object(cuda, "Cuda", return_value=FakeCuda()), patch.object(cuda.mmap, "mmap", Tracked):
            bench.worker("register", 0, "", 2, output)
        self.assertEqual(sum("value" in json.loads(line)["trial"]["host_register_us"]
                             for line in output.getvalue().splitlines()), 2)
        # Still mapped while the context exits, closed once the worker returns.
        self.assertEqual(events[-1], ("context closed", False))
        self.assertEqual((len(mappings), mappings[0].closed), (1, True))
        self.assertEqual(len(cuda.ABANDONED_MAPPINGS), before)

    def test_stop_send_failure_keeps_the_allocator_error(self):
        failure = {"source": "cuda", "code": 2, "operation": "cuMemAlloc_v2"}
        local, remote = multiprocessing.Pipe()
        remote.send(failure)
        remote.close()
        with local:
            self.assertEqual(cuda.stop_load(local), failure)  # send("stop") hits a closed pipe
        local, remote = multiprocessing.Pipe()
        remote.close()
        with local:
            self.assertEqual(cuda.stop_load(local)["code"], "EOFError")

    def test_contention_reports_the_child_error_and_reaps_it(self):
        failure = {"source": "cuda", "code": 2, "operation": "cuMemAlloc_v2"}
        local, remote = multiprocessing.Pipe()
        remote.send(None)
        remote.send(failure)
        remote.close()
        process = Mock()
        process.is_alive.return_value = True
        context = Mock()
        context.Pipe.return_value = (local, Mock())
        context.Process.return_value = process

        class FakeCuda:
            ordinal, pci_bdf, libcuda = 0, None, None

            def alloc(self, size):
                return 1

            def __call__(self, *args):
                pass

            @contextmanager
            def context(self):
                yield

        with patch.object(cuda.multiprocessing, "get_context", return_value=context):
            with self.assertRaises(cuda.CudaError) as caught:
                cuda.contention(FakeCuda(), 2, Mock(), True)
        self.assertEqual((caught.exception.operation, caught.exception.status), ("cuMemAlloc_v2", 2))
        process.join.assert_called_with()
        process.kill.assert_called_once_with()

    def test_contention_reaps_the_child_when_startup_fails(self):
        local, remote = multiprocessing.Pipe()
        remote.close()
        process = Mock()
        process.is_alive.return_value = False
        context = Mock()
        context.Pipe.return_value = (local, Mock())
        context.Process.return_value = process

        class FakeCuda:
            ordinal, pci_bdf, libcuda = 0, None, None

            def alloc(self, size):
                return 1

            def __call__(self, *args):
                pass

            @contextmanager
            def context(self):
                yield

        with patch.object(cuda.multiprocessing, "get_context", return_value=context):
            with self.assertRaises(cuda.ProbeError):
                cuda.contention(FakeCuda(), 1, Mock(), True)
        process.join.assert_called_once_with(10)
        process.kill.assert_not_called()


class CombinedTableTest(unittest.TestCase):
    def pair(self, stock_persistence, candidate_persistence, candidate_version="580.1"):
        def run(module, persistence, startup, warm, version="580.1"):
            driver = {"module": module, "nvrm_version": version, "module_version": None, "kernel": "7.0",
                      "device_name": "Test GPU", "cuda_driver_api": 12090, "persistence_mode": persistence,
                      "nvidia_persistenced": False, "gpu_state": "unknown", "compute_capability": [8, 9]}
            args = argparse.Namespace(repetitions=3, timeout=30)
            rows = {"init_us": startup, "warm_context_create_us": warm}
            metrics = {name: bench.metric(name, [{"value": value, "bytes": None}] * 3, 3)
                       for name, value in rows.items()}
            return bench.make_report(args, driver, metrics, [], None)

        runs = [run("nvidia", stock_persistence, 100, 50),
                run("nvidia_rs", candidate_persistence, 10, 51, candidate_version)]
        return [(Path("ada/test.json"), runs, 5, None)]

    def test_combined_lists_unpaired_comparisons_without_losing_valid_pairs(self):
        bundles = self.pair("enabled", "enabled")
        _, runs, effect, context = bundles[0]
        bundles.extend([
            (Path("ada/same driver.json"), [runs[0], runs[0]], effect, context),
            (Path("ada/single.json"), runs[:1], effect, context),
        ])
        text = results_table.render_combined(bundles)
        self.assertIn('href="ada/test.json"', text)
        self.assertEqual(text.count('<th colspan="3">'), 1)
        self.assertIn('<a href="ada/same%20driver.json">ada/same driver.json</a>', text)
        self.assertNotIn("single.json", text)
        self.assertIn("ada/same%20driver.json", results_table.render_combined(bundles[1:]))

    def test_result_links_encode_reserved_characters(self):
        _, *data = self.pair("enabled", "enabled")[0]
        bundles = [(Path("ada/capture #1(2).json"), *data)]
        for table in (results_table.render(Path("."), bundles), results_table.render_combined(bundles)):
            self.assertIn("ada/capture%20%231%282%29.json", table)

    def test_startup_rows_carry_the_persistence_note_only_when_runs_differ(self):
        text = results_table.render_combined(self.pair("enabled", "disabled"))
        init = next(line for line in text.splitlines() if "<th>init_us</th>" in line)
        warm = next(line for line in text.splitlines() if "<th>warm_context_create_us</th>" in line)
        self.assertRegex(init, r"0\.100× better <sup>\[1\]</sup>")
        self.assertNotIn("[1]", warm)
        self.assertIn("1. Test GPU: Persistence or initialization may differ (stock: persistence enabled, "
                      "nvidia-persistenced not running, initial GPU state initialized. nvidia_rs: persistence "
                      "disabled", text)
        same = results_table.render_combined(self.pair("enabled", "enabled"))
        self.assertNotIn("Persistence or initialization may differ", same)

    def test_different_driver_versions_qualify_the_comparison(self):
        mixed = self.pair("enabled", "enabled", "580.2")
        summary = results_table.render(Path("."), mixed)
        candidate = next(line for line in summary.splitlines() if "[B](" in line)
        self.assertTrue(candidate.endswith("[B](ada/test.json) † |"))
        self.assertIn("† A and B report different NVIDIA driver versions", summary)
        combined = results_table.render_combined(mixed)
        self.assertIn("(ada)</a> <sup>[1]</sup></th>", combined)
        self.assertIn("1. Test GPU: stock and nvidia_rs report different NVIDIA driver versions", combined)
        for text in (results_table.render(Path("."), self.pair("enabled", "enabled")),
                     results_table.render_combined(self.pair("enabled", "enabled"))):
            self.assertNotIn("different NVIDIA driver versions", text)


if __name__ == "__main__":
    unittest.main()
