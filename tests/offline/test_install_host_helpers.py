#!/usr/bin/env python3
"""Test install host policy without sudo, mount operations or GPU access."""
from pathlib import Path
import subprocess
import sys
import tempfile
import os
import unittest

ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / "tools/install_host_helpers.sh"


class InstallHostPolicyTest(unittest.TestCase):
    def run_policy(self, code, *args):
        # Mock privileged actions in-process. No real sudo/mount/unmount calls.
        setup = '''
set -eu
source "$1"
shift
sudo() { printf 'sudo %s\\n' "$*"; }
systemctl() { return 0; }
mountpoint() { test -e "$2"; }
# Keep the fixture portable. The production helper still uses Linux GNU stat;
# Python supplies the same followed-symlink filesystem identity for the mock.
stat() {
    test "$#" -eq 4 && test "$1" = -Lc && test "$2" = '%d:%i' && test "$3" = -- || return 2
    "${TEST_PYTHON:?}" -c 'import os,sys; s=os.stat(sys.argv[1]); print(f"{s.st_dev}:{s.st_ino}")' "$4"
}
'''
        result = subprocess.run(
            ["bash", "-c", setup + code, "test", str(HELPER), *map(str, args)],
            check=True, text=True, capture_output=True,
            env={**os.environ, "TEST_PYTHON": sys.executable},
        )
        return result.stdout.splitlines()

    def test_char_alias_default_only_changes_for_coexistence(self):
        self.assertEqual(
            self.run_policy("nvdriver_default_char_aliases 0 0; nvdriver_default_char_aliases 1 1; "
                            "nvdriver_default_char_aliases 0 1; nvdriver_default_char_aliases 1 0"),
            ["0", "1", "1", "1"],
        )

    def test_coexistence_preserves_permissions_without_stock_aliases(self):
        full = self.run_policy("nvdriver_udev_rules 1")
        coexist = self.run_policy("nvdriver_udev_rules 0")
        full_rules = [line.split(", SYMLINK", 1)[0] for line in full if line.startswith("KERNEL")]
        coexist_rules = [line for line in coexist if line.startswith("KERNEL")]
        self.assertEqual(len(full_rules), 4)
        self.assertEqual(coexist_rules, full_rules)
        self.assertEqual(sum("SYMLINK+=" in line for line in full), 4)
        self.assertFalse(any("SYMLINK+=" in line for line in coexist))

        # Stage 2 DRM device rules are independent of stock char aliases.
        drm_full = [line for line in full if line.startswith('SUBSYSTEM=="drm"')]
        drm_coexist = [line for line in coexist if line.startswith('SUBSYSTEM=="drm"')]
        self.assertEqual(drm_full, drm_coexist)
        self.assertEqual(len(drm_full), 3)
        self.assertIn('MODE="0660"', drm_full[0])
        self.assertIn('MODE="0666"', drm_full[1])
        self.assertIn('TAG+="uaccess"', drm_full[2])

    def test_stock_persistenced_is_not_stopped_in_coexistence(self):
        self.assertEqual(self.run_policy(
            'nvdriver_stop_persistenced 0; echo "$PERSISTENCED_WAS_ACTIVE"'), ["0"])
        self.assertEqual(self.run_policy(
            'nvdriver_stop_persistenced 1; echo "$PERSISTENCED_WAS_ACTIVE"'),
            ["sudo systemctl stop nvidia-persistenced", "1"])

    def test_cdi_refresh_paused_only_in_replacement_and_restored_once(self):
        with tempfile.TemporaryDirectory() as tmp:
            lock = Path(tmp) / "cdi.lock"
            owner = Path(tmp) / "cdi.owner"
            env_setup = (
                f'export NVDRIVER_CDI_PAUSE_LOCK="{lock}" NVDRIVER_CDI_PAUSE_OWNER="{owner}"; '
                'sudo() { '
                '  if [ "$1" = systemctl ]; then printf "sudo %s\\n" "$*"; return 0; fi; '
                '  command "$@"; '
                '}; '
                'systemctl() { '
                '  if [ "$1" = show ]; then echo loaded; return 0; fi; '
                '  if [ "$1" = is-active ]; then echo active; return 0; fi; '
                '  return 0; '
                '}; '
            )
            # Coexistence leaves nvidia-cdi-refresh.path alone.
            self.assertEqual(self.run_policy(
                env_setup +
                'nvdriver_stop_cdi_refresh 0; echo "$CDI_REFRESH_PATH_WAS_ACTIVE"; nvdriver_restore_cdi_refresh'),
                ["0"])
            # Replacement stops active path + loaded service and restores path idempotently.
            self.assertEqual(self.run_policy(
                env_setup +
                'nvdriver_stop_cdi_refresh 1; echo "$CDI_REFRESH_PATH_WAS_ACTIVE"; '
                'nvdriver_restore_cdi_refresh; nvdriver_restore_cdi_refresh; echo "$CDI_REFRESH_PATH_WAS_ACTIVE"'),
                [
                    "sudo systemctl stop nvidia-cdi-refresh.path",
                    "sudo systemctl stop nvidia-cdi-refresh.service",
                    "1",
                    "sudo systemctl start nvidia-cdi-refresh.path",
                    "0",
                ])
            self.assertFalse(owner.exists())
            # Missing units are neither stopped nor started on restore.
            self.assertEqual(self.run_policy(
                env_setup +
                'systemctl() { if [ "$1" = show ]; then echo not-found; return 0; fi; return 3; }; '
                'nvdriver_stop_cdi_refresh 1; echo "$CDI_REFRESH_PATH_WAS_ACTIVE"; nvdriver_restore_cdi_refresh'),
                ["0"])
            # Activating oneshot service (is-active returns 3/"activating") is still stopped.
            self.assertEqual(self.run_policy(
                env_setup +
                'systemctl() { '
                '  if [ "$1" = show ]; then '
                '    if [ "$5" = nvidia-cdi-refresh.service ]; then echo loaded; else echo not-found; fi; return 0; '
                '  fi; '
                '  if [ "$1" = is-active ]; then echo activating; return 3; fi; '
                '  return 0; '
                '}; '
                'nvdriver_stop_cdi_refresh 1; echo "$CDI_REFRESH_PATH_WAS_ACTIVE"'),
                ["sudo systemctl stop nvidia-cdi-refresh.service", "0"])
            # Failure to stop path or service aborts teardown instead of silently succeeding.
            self.assertEqual(self.run_policy(
                env_setup +
                'sudo() { if [ "$1" = systemctl ] && [ "$2" = stop ] && [ "$3" = nvidia-cdi-refresh.path ]; then return 1; fi; '
                '  if [ "$1" = systemctl ]; then printf "sudo %s\\n" "$*"; return 0; fi; command "$@"; }; '
                'if nvdriver_stop_cdi_refresh 1 2>/dev/null; then echo ok; else echo fail; fi'),
                ["fail"])
            self.assertEqual(self.run_policy(
                env_setup +
                'sudo() { if [ "$1" = systemctl ] && [ "$2" = stop ] && [ "$3" = nvidia-cdi-refresh.service ]; then return 1; fi; '
                '  if [ "$1" = systemctl ]; then printf "sudo %s\\n" "$*"; return 0; fi; command "$@"; }; '
                'if nvdriver_stop_cdi_refresh 1 2>/dev/null; then echo ok; else echo fail; fi; '
                'echo "$CDI_REFRESH_PATH_WAS_ACTIVE"; nvdriver_restore_cdi_refresh'),
                [
                    "sudo systemctl stop nvidia-cdi-refresh.path",
                    "fail",
                    "1",
                    "sudo systemctl start nvidia-cdi-refresh.path",
                ])
            # Failed start retains CDI_REFRESH_PATH_WAS_ACTIVE=1 so an exit trap retries it.
            self.assertEqual(self.run_policy(
                env_setup +
                'attempts=0; '
                'sudo() { '
                '  if [ "$1" = systemctl ] && [ "$2" = start ]; then '
                '    attempts=$((attempts + 1)); printf "start-%s\\n" "$attempts"; '
                '    [ "$attempts" -ge 2 ]; return; '
                '  fi; '
                '  if [ "$1" = systemctl ]; then printf "sudo %s\\n" "$*"; return 0; fi; '
                '  command "$@"; '
                '}; '
                'nvdriver_stop_cdi_refresh 1; '
                'nvdriver_restore_cdi_refresh 2>/dev/null; echo "after1=$CDI_REFRESH_PATH_WAS_ACTIVE restored=$CDI_REFRESH_PATH_RESTORED"; '
                'nvdriver_restore_cdi_refresh; echo "after2=$CDI_REFRESH_PATH_WAS_ACTIVE restored=$CDI_REFRESH_PATH_RESTORED"'),
                [
                    "sudo systemctl stop nvidia-cdi-refresh.path",
                    "sudo systemctl stop nvidia-cdi-refresh.service",
                    "start-1",
                    "after1=1 restored=0",
                    "start-2",
                    "after2=0 restored=1",
                ])
            # Overlapping installer B claims pause ownership while path is already stopped;
            # installer A must not restart path prematurely, and installer B restores it at the end.
            self.assertEqual(self.run_policy(
                env_setup +
                'nvdriver_stop_cdi_refresh 1; token_a="$CDI_REFRESH_PAUSE_TOKEN"; '
                'systemctl() { if [ "$1" = show ]; then echo loaded; return 0; fi; echo inactive; return 3; }; '
                'nvdriver_stop_cdi_refresh 1; token_b="$CDI_REFRESH_PAUSE_TOKEN"; '
                'CDI_REFRESH_PAUSE_TOKEN="$token_a"; CDI_REFRESH_PATH_WAS_ACTIVE=1; '
                'nvdriver_restore_cdi_refresh 1; echo "a_restored=$CDI_REFRESH_PATH_RESTORED"; '
                'CDI_REFRESH_PAUSE_TOKEN="$token_b"; CDI_REFRESH_PATH_WAS_ACTIVE=1; '
                'nvdriver_restore_cdi_refresh 1; echo "b_restored=$CDI_REFRESH_PATH_RESTORED"'),
                [
                    "sudo systemctl stop nvidia-cdi-refresh.path",
                    "sudo systemctl stop nvidia-cdi-refresh.service",
                    "sudo systemctl stop nvidia-cdi-refresh.service",
                    "a_restored=0",
                    "sudo systemctl start nvidia-cdi-refresh.path",
                    "sudo systemctl start nvidia-cdi-refresh.service",
                    "b_restored=1",
                ])
            self.assertFalse(owner.exists())
            self.assertFalse(lock.exists())
            # Signal / EXIT cleanup while CDI_PAUSE_LOCK_HELD=1 releases lock and restores paused path
            # without self-deadlocking, and also releases lock when path was never paused.
            self.assertEqual(self.run_policy(
                env_setup +
                'rc=0; ( '
                '  trap "nvdriver_restore_cdi_refresh" EXIT; '
                '  sudo() { '
                '    if [ "$1" = systemctl ] && [ "$2" = stop ] && [ "$3" = nvidia-cdi-refresh.service ]; then exit 143; fi; '
                '    if [ "$1" = systemctl ]; then printf "sudo %s\\n" "$*"; return 0; fi; '
                '    command "$@"; '
                '  }; '
                '  nvdriver_stop_cdi_refresh 1 '
                ') || rc=$?; echo "rc=$rc"'),
                [
                    "sudo systemctl stop nvidia-cdi-refresh.path",
                    "sudo systemctl start nvidia-cdi-refresh.path",
                    "rc=143",
                ])
            self.assertFalse(owner.exists())
            self.assertFalse(lock.exists())
            self.assertEqual(self.run_policy(
                env_setup +
                'trap "nvdriver_restore_cdi_refresh" EXIT; '
                'nvdriver_cdi_pause_lock_acquire; '
                'exit 0'),
                [])
            self.assertFalse(lock.exists())

    def test_verify_stock_absent_rejects_reload_and_unblacklisted_pin(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Clean takeover: /sys/module/nvidia absent.
            self.assertEqual(self.run_policy(
                'if nvdriver_verify_stock_absent 1 0 1 0 "$1"; then echo ok; else echo fail; fi', root), ["ok"])
            # Real /sys/module/nvidia present:
            (root / "nvidia").mkdir()
            # 1) Coexistence mode (UNLOAD_STOCK=0) accepts stock nvidia.
            self.assertEqual(self.run_policy(
                'if nvdriver_verify_stock_absent 0 0 1 0 "$1"; then echo ok; else echo fail; fi', root), ["ok"])
            # 2) Stock reloaded during install (was not pinned at unload) -> abort even under AUTOLOAD=1.
            self.assertEqual(self.run_policy(
                'if nvdriver_verify_stock_absent 1 1 1 0 "$1" 2>/dev/null; then echo ok; else echo fail; fi', root), ["fail"])
            self.assertEqual(self.run_policy(
                'if nvdriver_verify_stock_absent 1 0 1 0 "$1" 2>/dev/null; then echo ok; else echo fail; fi', root), ["fail"])
            # 3) Stock was pinned and AUTOLOAD=0 (trial mode) -> abort (neither live nor boot takeover).
            self.assertEqual(self.run_policy(
                'if nvdriver_verify_stock_absent 1 0 1 1 "$1" 2>/dev/null; then echo ok; else echo fail; fi', root), ["fail"])
            # 4) Stock was pinned and AUTOLOAD=1 or CONFIGURE_MODPROBE=0 -> allowed for reboot takeover.
            self.assertEqual(self.run_policy(
                'if nvdriver_verify_stock_absent 1 1 1 1 "$1"; then echo ok; else echo fail; fi', root), ["ok"])
            self.assertEqual(self.run_policy(
                'if nvdriver_verify_stock_absent 1 0 0 1 "$1"; then echo ok; else echo fail; fi', root), ["ok"])
            # 5) Symlink /sys/module/nvidia (not real stock dir) -> accepted.
            (root / "nvidia").rmdir()
            (root / "nvidia").symlink_to(root / "nvidia_rs")
            self.assertEqual(self.run_policy(
                'if nvdriver_verify_stock_absent 1 0 1 0 "$1"; then echo ok; else echo fail; fi', root), ["ok"])

    def test_installer_pauses_cdi_refresh_across_depmod_and_verifies_stock_absent(self):
        source = (ROOT / "install.sh").read_text()
        self.assertLess(source.index('nvdriver_stop_cdi_refresh "$UNLOAD_STOCK"'), source.index('sudo depmod -a "$KREL"'))
        self.assertLess(source.index('release_policy_lock keep_cdi'), source.index('sudo modprobe nvidia_rs'))
        self.assertLess(source.index('nvdriver_verify_stock_absent '), source.index('echo "nvdriver installed and verified."'))
        self.assertLess(source.index('echo "nvdriver installed and verified."'), source.rindex('nvdriver_restore_cdi_refresh'))

    def test_coexistence_only_detaches_owned_nodes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Symlinks simulate stat identity of mounted char-device sources.
            # mountpoint is mocked; these are not real mounts.
            for name, device in {
                "nvidia-rs-rmapi-ctl": "/dev/null", "nvidiactl": "/dev/null",
                "nvidia-rs-rmapi-gpu0": "/dev/null", "nvidia0": "/dev/zero",
                "nvidia-rs-rmapi-gpu1": "/dev/zero", "nvidia1": "/dev/zero",
                "nvidia-uvm": "/dev/zero", "nvidia-modeset": "/dev/null",
            }.items():
                (root / name).symlink_to(device)
            (root / "nvidia2").touch()
            lines = self.run_policy('nvdriver_detach_install_nodes "$1" 0 0', root)
            self.assertEqual(lines, [f"sudo umount {root / 'nvidia1'}",
                                     f"sudo umount {root / 'nvidiactl'}"])
            # Full replacement keeps the existing detach behavior.
            lines = self.run_policy('nvdriver_detach_install_nodes "$1" 1 1', root)
            self.assertEqual(set(lines), {f"sudo umount {root / name}" for name in
                ("nvidia0", "nvidia1", "nvidia2", "nvidiactl", "nvidia-uvm", "nvidia-modeset")})

    def test_permission_only_policy_requires_reload_success(self):
        with tempfile.TemporaryDirectory() as t:
            rules=Path(t)/'rules'
            code='sudo() { if [ "$1" = udevadm ]; then return 1; fi; command "$@"; }; '
            code+='if nvdriver_configure_udev 0 "$1"; then echo accepted; else echo refused; fi'
            for existed in (False,True):
                if existed: rules.write_bytes(b'prior policy\n')
                self.assertEqual(self.run_policy(code,rules),['refused'])
                self.assertEqual(rules.exists(),existed)
                if existed:self.assertEqual(rules.read_bytes(),b'prior policy\n')
            good='sudo() { if [ "$1" = udevadm ]; then return 0; fi; command "$@"; }; '
            good+='if nvdriver_configure_udev 0 "$1"; then echo accepted; else echo refused; fi'
            self.assertEqual(self.run_policy(good,rules),['accepted'])
            self.assertNotIn('SYMLINK+=',rules.read_text())

    def test_admin_symlink_policy_never_replaced(self):
        with tempfile.TemporaryDirectory() as t:
            rules=Path(t)/'rules';rules.symlink_to('/dev/null')
            code='sudo() { if [ "$1" = udevadm ]; then return 0; fi; command "$@"; }; '
            code+='for aliases in 0 1; do if nvdriver_configure_udev "$aliases" "$1"; then echo accepted; else echo refused; fi; done'
            self.assertEqual(self.run_policy(code,rules),['refused','refused'])
            self.assertTrue(rules.is_symlink());self.assertEqual(os.readlink(rules),'/dev/null')

    def test_publication_preserves_intervening_masks(self):
        for existed, stage in ((True, "move"), (True, "link"), (False, "link")):
            with self.subTest(existed=existed, stage=stage), tempfile.TemporaryDirectory() as t:
                rules = Path(t) / "rules"
                if existed:
                    rules.write_text("prior policy")
                code = """stage="$2"
rules="$1"
sudo() {
    if [ "$1" = udevadm ]; then return 0; fi
    if { [ "$stage" = move ] && [ "$1" = mv ] && [[ "$*" == *"/publication-prior" ]]; } ||
       { [ "$stage" = link ] && [ "$1" = ln ] && [[ "$*" == *"/next "* ]]; }; then
        command ln -sfn /dev/null "$rules"
    fi
    command "$@"
}
if nvdriver_configure_udev 0 "$1" retain; then echo accepted; else echo refused; fi
"""
                self.assertEqual(self.run_policy(code, rules, stage), ["refused"])
                self.assertTrue(rules.is_symlink())
                self.assertEqual(os.readlink(rules), "/dev/null")
                backup = next(Path(t).glob(".nvdriver-policy.*"))
                if existed:
                    self.assertEqual((backup / "prior").read_text(), "prior policy")
                    if stage == "move":
                        self.assertEqual(os.readlink(backup / "publication-prior"), "/dev/null")

    def test_signal_after_displacement_restores_original(self):
        with tempfile.TemporaryDirectory() as t:
            rules = Path(t) / "rules"
            rules.write_text("prior policy")
            code = """(
trap 'nvdriver_finish_udev rollback || true; exit 0' TERM
sudo() {
    if [ "$1" = udevadm ]; then return 0; fi
    command "$@" || return $?
    if [ "$1" = mv ] && [[ "$*" == *"/publication-prior" ]]; then kill -TERM "$BASHPID"; fi
}
nvdriver_configure_udev 0 "$1" retain
exit 1
)"""
            self.run_policy(code, rules)
            self.assertEqual(rules.read_text(), "prior policy")

    def test_legacy_alias_publication_rolls_back_on_signal(self):
        # Exercise the actual late installer stanza, with only its rules
        # path redirected to a fixture. No installation or real sudo.
        source = (ROOT / "install.sh").read_text()
        start = source.index('if [ "$CONFIGURE_UDEV" = "1" ] && [ "$PUBLISH_CHAR_ALIASES" != "0" ]; then')
        end = source.index("\nfi", start) + len("\nfi")
        stanza = source[start:end].replace("/etc/udev/rules.d/70-nvdriver.rules", '"$1"')
        for operation, existed in (("mv", True), ("ln", True), ("ln", False)):
            for signal, status in (("TERM", 143), ("INT", 130)):
                with self.subTest(operation=operation, existed=existed, signal=signal), tempfile.TemporaryDirectory() as t:
                    rules = Path(t) / "rules"
                    if existed:
                        rules.write_text("prior policy")
                    code = """
set +e
(
set -e
CONFIGURE_UDEV=1
PUBLISH_CHAR_ALIASES=1
fixture_rules="$1"
release_policy_lock() { touch "$fixture_rules.lock-released"; }
sudo() {
    if [ "$1" = udevadm ]; then return 0; fi
    command "$@" || return $?
    if { [ "$1" = mv ] && [[ "$*" == *"/publication-prior" ]] && [ "$2" = -T ]; } ||
       { [ "$1" = ln ] && [[ "$*" == *"/next "* ]]; }; then
        if [ "$1" = "$interrupt_operation" ]; then kill -"$interrupt_signal" "$BASHPID"; fi
    fi
}
""" + "\ninterrupt_operation=" + operation + "\ninterrupt_signal=" + signal + "\n" + stanza + """
)
rc=$?
test "$rc" = """ + str(status)
                    self.run_policy(code, rules)
                    self.assertTrue(Path(str(rules) + ".lock-released").exists())
                    self.assertEqual(rules.exists(), existed)
                    if existed:
                        self.assertEqual(rules.read_text(), "prior policy")

    def test_early_policy_rollback_after_unload_failure(self):
        with tempfile.TemporaryDirectory() as t:
            rules=Path(t)/'rules';rules.write_text('prior aliases\n')
            code='sudo() { if [ "$1" = udevadm ]; then return 0; fi; command "$@"; }; '
            code+='nvdriver_configure_udev 0 "$1" retain; test -n "$NVDRIVER_UDEV_BACKUP"; nvdriver_finish_udev rollback; cat "$1"'
            self.assertEqual(self.run_policy(code,rules),['prior aliases'])
            self.assertEqual(list(Path(t).iterdir()),[rules])

    def test_signal_immediately_after_publication_restores_prior(self):
        for existed in (False, True):
            with self.subTest(existed=existed), tempfile.TemporaryDirectory() as t:
                rules = Path(t) / "rules"
                if existed:
                    rules.write_text("prior policy\n")
                # Simulate the interrupt in the parent immediately after the
                # no-clobber link. All privileged operations are fixture-only.
                code = """(
trap 'nvdriver_finish_udev rollback; exit 0' TERM
sudo() {
    if [ "$1" = udevadm ]; then return 0; fi
    command "$@" || return $?
    if [ "$1" = ln ] && [[ "$*" == *"/next "* ]]; then kill -TERM "$BASHPID"; fi
}
nvdriver_configure_udev 0 "$1" retain
exit 1
)"""
                self.run_policy(code, rules)
                self.assertEqual(rules.exists(), existed)
                if existed:
                    self.assertEqual(rules.read_text(), "prior policy\n")

    def test_policy_rollback_preserves_external_replacement(self):
        with tempfile.TemporaryDirectory() as t:
            rules=Path(t)/'rules';rules.write_text('prior aliases\n')
            code='sudo() { if [ "$1" = udevadm ]; then return 0; fi; command "$@"; }; '
            code+='nvdriver_configure_udev 0 "$1" retain; printf "external policy\\n" > "$1"; if nvdriver_finish_udev rollback; then echo accepted; else echo refused; fi; cat "$1"'
            self.assertEqual(self.run_policy(code,rules),['refused','external policy'])
            self.assertEqual(next(p for p in Path(t).iterdir() if p.name.startswith('.nvdriver-policy.')).joinpath('prior').read_text(),'prior aliases\n')

    def test_rollback_preserves_replacement_at_displacement(self):
        for had_prior in (False, True):
            for recreate in (False, True):
                with self.subTest(had_prior=had_prior, recreate=recreate), tempfile.TemporaryDirectory() as t:
                    rules = Path(t) / "rules"
                    if had_prior:
                        rules.write_text("prior policy\n")
                    code = """sudo() {
    if [ "$1" = udevadm ]; then return 0; fi
    if [ "$1" = mv ] && [[ "${!#}" == */displaced ]]; then
        printf 'external replacement\n' > "$NVDRIVER_UDEV_RULES.new"
        command mv -T -- "$NVDRIVER_UDEV_RULES.new" "$NVDRIVER_UDEV_RULES"
        command "$@" || return $?
        if [ "$recreate" = 1 ]; then printf 'later writer\n' > "$NVDRIVER_UDEV_RULES"; fi
        return 0
    fi
    command "$@"
}
recreate="$2"
nvdriver_configure_udev 0 "$1" retain
if nvdriver_finish_udev rollback; then echo accepted; else echo refused; fi
"""
                    self.assertEqual(self.run_policy(code, rules, int(recreate)), ["refused"])
                    backup = next(Path(t).glob(".nvdriver-policy.*"))
                    self.assertEqual((backup / "displaced").read_text(), "external replacement\n")
                    self.assertEqual(rules.read_text(), "later writer\n" if recreate else "external replacement\n")
                    if had_prior:
                        self.assertEqual((backup / "prior").read_text(), "prior policy\n")

    def test_effective_pci_target_matches_final_parameter(self):
        code = 'nvdriver_parse_modprobe_args "$1"; printf "<%s>\\n" "$(nvdriver_effective_pci_target "${nvdriver_modprobe_args[@]}")"'
        for args, target in [
            ('pci_target=0000:01:00.0 pci_target=0000:02:00.0', '0000:02:00.0'),
            ('pci_target=*\npci_target="0000:02:00.0"', '0000:02:00.0'),
            ('pci_target=0000:01:00.0 pci-target=*', '*'),
            ('runtime_engines=1', '*'),
            ('pci_target=', ''),
            ('pci_target="0000:01:00.0,0000:02:00.0"', '0000:01:00.0,0000:02:00.0'),
        ]:
            with self.subTest(args=args):
                self.assertEqual(self.run_policy(code, args), [f"<{target}>"])

    def test_policy_directory_lock_serializes_cooperating_writers(self):
        with tempfile.TemporaryDirectory() as t:
            code='nvdriver_lock_udev "$1"; if (exec {fd}<"$1"; flock -n "$fd"); then echo unlocked; else echo busy; fi'
            self.assertEqual(self.run_policy(code,t),['busy'])

    def test_modprobe_arguments_across_newlines_are_literal(self):
        code='nvdriver_parse_modprobe_args "$1"; printf "<%s>\\n" "'+chr(36)+'{nvdriver_modprobe_args[@]}"'
        self.assertEqual(self.run_policy(code,'runtime_engines=1\npci_target=0000:01:00.0\tdebug=*'),['<runtime_engines=1>','<pci_target=0000:01:00.0>','<debug=*>'])

    def test_target_binding_is_exact(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "drivers/nvidia_rs").mkdir(parents=True)
            (root / "drivers/nvidia").mkdir()
            for bdf, driver in (("0000:01:00.0", "nvidia_rs"), ("0000:02:00.0", "nvidia")):
                d = root / "devices" / bdf
                d.mkdir(parents=True)
                (d / "driver").symlink_to(root / "drivers" / driver)
            code = 'for bdf in 0000:01:00.0 0000:02:00.0 0000:03:00.0; do if nvdriver_verify_target "$1" "$bdf"; then echo bound; else echo not-bound; fi; done'
            self.assertEqual(self.run_policy(code, root), ["bound", "not-bound", "not-bound"])

    def test_ambiguous_live_persistence_fails_before_teardown(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "nvidia_rs").mkdir()
            self.assertEqual(self.run_policy('if nvdriver_guard_live_persistence 0 "$1"; then echo accepted; else echo refused; fi', root), ['refused'])
            self.assertEqual(self.run_policy('if nvdriver_guard_live_persistence 1 "$1"; then echo accepted; else echo refused; fi', root), ['accepted'])
            self.assertEqual(self.run_policy('systemctl() { return 1; }; if nvdriver_guard_live_persistence 0 "$1"; then echo accepted; else echo refused; fi', root), ['accepted'])
            (root / "nvidia_rs").rmdir()
            self.assertEqual(self.run_policy('if nvdriver_guard_live_persistence 0 "$1"; then echo accepted; else echo refused; fi', root), ['accepted'])

    def test_installer_checks_before_teardown_and_after_load(self):
        source = (ROOT / 'install.sh').read_text()
        self.assertLess(source.index('nvdriver_guard_live_persistence '), source.index('nvdriver_configure_udev 0 '))
        self.assertLess(source.index('nvdriver_configure_udev 0 '), source.index('echo "== unload =="'))
        early = source.index('nvdriver_configure_udev 0 ')
        self.assertLess(source.index('trap release_policy_lock EXIT', early), source.index('nvdriver_finish_udev commit', early))
        self.assertIn('nvdriver_effective_pci_target "'+chr(36)+'{nvdriver_modprobe_args[@]}"', source)
        self.assertIn('sudo modprobe nvidia_rs "'+chr(36)+'{nvdriver_modprobe_args[@]}"', source)
        self.assertLess(source.index('nvdriver_verify_target /sys/bus/pci'), source.index('echo "nvdriver installed and verified."'))

    def test_no_action_for_missing_or_non_mounts(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(self.run_policy(
                'nvdriver_detach_install_nodes "$1" 0 0', tmp), [])


if __name__ == "__main__":
    unittest.main()
