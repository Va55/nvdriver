import os
import re
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "contrib/rhel-5.14-boot/nodes.sh"
SUBPROCESS_TIMEOUT = 30


def extract_initstate_block(script_text: str) -> str:
    m = re.search(r"(for m in nvidia nvidia_uvm; do\n.*?\ndone)", script_text, re.DOTALL)
    if m is None:
        raise AssertionError("initstate update block not found in nodes.sh")
    return m.group(1)


class TestContribRhelNodesScript(unittest.TestCase):
    def test_bash_syntax_is_valid(self):
        proc = subprocess.run(
            ["bash", "-n", str(SCRIPT)],
            capture_output=True,
            text=True,
            check=False,
            timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_takeover_unloads_uvm_and_peermem_before_nvidia(self):
        text = SCRIPT.read_text()
        self.assertIn(
            "for m in nvidia_drm nvidia_modeset nvidia_uvm nvidia_peermem nvidia; do",
            text,
        )

    def test_gpu_node_enumeration_uses_version_sort_for_10_plus_gpus(self):
        text = SCRIPT.read_text()
        self.assertIn("sort -V", text)
        # Verify the exact bash pipeline orders gpu0..gpu12 numerically.
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            for idx in range(13):
                (d / f"nvidia-rs-rmapi-gpu{idx}").write_text("")
            out = subprocess.check_output(
                [
                    "bash",
                    "-c",
                    (
                        f'while IFS= read -r n; do [ -e "$n" ] || continue; basename "$n"; done '
                        f'< <(printf "%s\\n" "{d}"/nvidia-rs-rmapi-gpu* | sort -V)'
                    ),
                ],
                text=True,
                timeout=SUBPROCESS_TIMEOUT,
            ).splitlines()
            self.assertEqual(out, [f"nvidia-rs-rmapi-gpu{idx}" for idx in range(13)])

    def test_atomic_initstate_update_and_modprobe_mask_guard(self):
        text = SCRIPT.read_text()
        self.assertIn('mv -f "$tmp" "$stage/$m/initstate"', text)
        self.assertIn(
            "if [ -e /usr/bin/nvidia-modprobe ] && [ -e /etc/nvdriver/nvidia-modprobe.mask ]; then",
            text,
        )
        # Verify target counting is guarded against pathname expansion.
        self.assertIn("want=0\nset -f\nfor bdf in $targets; do want=$((want+1)); done\nset +f", text)

        block = extract_initstate_block(text)
        real_mv = shutil.which("mv") or "/bin/mv"

        # 1. Successful update: existing initstate stays untouched until atomic rename,
        #    final file has content "live\n" and mode 0444, and no temp files remain.
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            stage = root / "stage"
            shim_bin = root / "bin"
            shim_bin.mkdir()
            mv_log = root / "mv_seen.txt"
            mv_shim = shim_bin / "mv"
            mv_shim.write_text(
                f"#!/bin/bash\n"
                f'dst="${{@: -1}}"\n'
                f'if [ -f "$dst" ]; then\n'
                f'  printf "%s=%s\\n" "$dst" "$(cat "$dst")" >> "{mv_log}"\n'
                f'fi\n'
                f'exec "{real_mv}" "$@"\n'
            )
            mv_shim.chmod(0o755)

            old_inos = {}
            old_fds = []
            try:
                for m in ("nvidia", "nvidia_uvm"):
                    mdir = stage / m
                    mdir.mkdir(parents=True)
                    dst = mdir / "initstate"
                    dst.write_text("old-live\n")
                    dst.chmod(0o444)
                    old_inos[m] = dst.stat().st_ino
                    old_fds.append((m, dst.open("r")))

                env = dict(os.environ)
                env["PATH"] = f"{shim_bin}:{env.get('PATH', '/usr/bin:/bin')}"
                proc = subprocess.run(
                    ["bash", "-u", "-c", f'stage="{stage}"\n{block}'],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                    timeout=SUBPROCESS_TIMEOUT,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)

                # Before mv ran, the previous file was still intact ("old-live"), never truncated.
                seen = mv_log.read_text().splitlines()
                for m in ("nvidia", "nvidia_uvm"):
                    self.assertIn(f"{stage / m / 'initstate'}=old-live", seen)

                # Open FDs still see old content (proving rename replacement, not in-place write).
                for _m, fh in old_fds:
                    self.assertEqual(fh.read(), "old-live\n")
            finally:
                for _, fh in old_fds:
                    fh.close()

            for m in ("nvidia", "nvidia_uvm"):
                dst = stage / m / "initstate"
                st = dst.stat()
                self.assertEqual(dst.read_text(), "live\n")
                self.assertEqual(stat.S_IMODE(st.st_mode), 0o444)
                self.assertNotEqual(st.st_ino, old_inos[m])
                leftovers = [p.name for p in (stage / m).iterdir() if p.name != "initstate"]
                self.assertEqual(leftovers, [])

        # 2. Failed chmod or failed mv removes temp files and leaves existing initstate intact.
        for fail_cmd in ("chmod", "mv"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                stage = root / "stage"
                shim_bin = root / "bin"
                shim_bin.mkdir()
                shim = shim_bin / fail_cmd
                shim.write_text("#!/bin/bash\nexit 1\n")
                shim.chmod(0o755)

                for m in ("nvidia", "nvidia_uvm"):
                    mdir = stage / m
                    mdir.mkdir(parents=True)
                    dst = mdir / "initstate"
                    dst.write_text("old-live\n")
                    dst.chmod(0o444)

                env = dict(os.environ)
                env["PATH"] = f"{shim_bin}:{env.get('PATH', '/usr/bin:/bin')}"
                proc = subprocess.run(
                    ["bash", "-u", "-c", f'stage="{stage}"\n{block}'],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                    timeout=SUBPROCESS_TIMEOUT,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                for m in ("nvidia", "nvidia_uvm"):
                    dst = stage / m / "initstate"
                    self.assertEqual(dst.read_text(), "old-live\n")
                    leftovers = [p.name for p in (stage / m).iterdir() if p.name != "initstate"]
                    self.assertEqual(leftovers, [], f"{fail_cmd} failure left temp files: {leftovers}")


if __name__ == "__main__":
    unittest.main()
