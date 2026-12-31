"""Offline fixture tests for the native Arch archive builder; never load a module."""
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
ABI = "7.3.6-arch1-2"
TAG = "v0.4.0"
ASSET = f"nvdriver-{TAG}-arch-linux-x86_64.tar.zst"
SUBPROCESS_TIMEOUT = 60


@unittest.skipUnless(shutil.which("zstd") and shutil.which("tar"), "needs zstd and tar")
class ArchArchiveTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        script = "packaging/arch/build-release.sh"
        (self.root / script).parent.mkdir(parents=True)
        shutil.copy2(ROOT / script, self.root / script)
        self.script = self.root / script
        shutil.copy2(ROOT / "dkms.conf", self.root / "dkms.conf")
        self.modules = re.findall(
            r'^BUILT_MODULE_NAME\[\d+\]="([^"]+)"$', (self.root / "dkms.conf").read_text(), re.M
        )
        shutil.copytree(ROOT / "licenses", self.root / "licenses")
        for name in ("LICENSE", "NOTICE.txt"):
            (self.root / name).write_text(name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.output = self.root / "output"
        self.log = self.root / "make.log"
        self.env = os.environ.copy()
        self.env.update(
            PATH=f"{self.bin}{os.pathsep}{self.env['PATH']}",
            FIXTURE_ABI=ABI,
            FIXTURE_MODULES=" ".join(self.modules),
            FIXTURE_LOG=str(self.log),
        )
        self.tool("uname", 'echo x86_64')
        self.tool(
            "pacman",
            'case "$1:$2" in\n'
            '  -Q:linux-headers) echo "linux-headers 7.3.6.arch1-2";;\n'
            '  -Q:linux) echo "linux ${WRONG_KERNEL:-7.3.6.arch1-2}";;\n'
            '  -Qlq:linux-headers) echo "/usr/lib/modules/$FIXTURE_ABI/build/";;\n'
            '  *) exit 1;;\n'
            'esac',
        )
        self.tool(
            "make",
            'case "${*: -1}" in\n'
            '  kernelrelease) echo "$FIXTURE_ABI";;\n'
            '  clean) echo clean >> "$FIXTURE_LOG";;\n'
            '  modules) echo modules >> "$FIXTURE_LOG"; mkdir -p kernel-open;\n'
            '    for m in $FIXTURE_MODULES nvidia nvidia_uvm; do printf "%s" "$m" > "kernel-open/$m.ko"; done;;\n'
            '  *) exit 1;;\n'
            'esac',
        )
        self.tool(
            "modinfo",
            '[[ "$1:$2" == "-F:vermagic" ]] || exit 1\n'
            '[[ "$3" != "${BAD_MODULE:-}" ]] || { echo wrong; exit 0; }\n'
            'echo "$FIXTURE_ABI SMP"',
        )

    def tool(self, name, body):
        path = self.bin / name
        path.write_text("#!/usr/bin/env bash\nset -euo pipefail\n" + body + "\n")
        path.chmod(0o755)

    def run_builder(self, *, output=None, cwd=None, **env):
        return subprocess.run(
            ["bash", str(self.script), TAG, str(self.output if output is None else output)],
            cwd=cwd,
            env={**self.env, **env},
            text=True,
            capture_output=True,
            check=False,
            timeout=SUBPROCESS_TIMEOUT,
        )

    def test_native_archive_and_checksum(self):
        result = self.run_builder()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), ["clean", "modules"])
        checksum_name = ASSET + ".sha256"
        self.assertRegex(
            (self.output / checksum_name).read_text(encoding="utf-8"),
            rf"\A[0-9a-f]{{64}}  {re.escape(ASSET)}\n\Z",
        )
        checksum = subprocess.run(
            ["sha256sum", "-c", checksum_name],
            cwd=self.output,
            capture_output=True,
            check=False,
            timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertEqual(checksum.returncode, 0, checksum.stderr)
        listing = subprocess.check_output(
            ["tar", "--zstd", "-tf", str(self.output / ASSET)],
            text=True,
            timeout=SUBPROCESS_TIMEOUT,
        ).splitlines()
        prefix = f"usr/lib/modules/{ABI}/extramodules/"
        self.assertCountEqual(
            [line for line in listing if line.endswith((".ko", ".ko.zst"))],
            [prefix + mod + ".ko.zst" for mod in self.modules],
        )
        metadata = subprocess.check_output(
            ["tar", "--zstd", "-xOf", str(self.output / ASSET), "kernel-release.txt"],
            text=True,
            timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertEqual(metadata, f"linux_package_version=7.3.6.arch1-2\nkernel_release={ABI}\n")
        modules_root = "usr/lib/modules/"
        kernel_trees = {
            entry.removeprefix(modules_root).split("/", 1)[0]
            for entry in listing
            if entry.startswith(modules_root) and entry != modules_root
        }
        self.assertEqual(kernel_trees, {ABI})
        self.assertIn("LICENSE", listing)
        self.assertIn("NOTICE.txt", listing)
        for license_file in sorted((ROOT / "licenses").glob("*.txt")):
            self.assertIn(f"licenses/{license_file.name}", listing)
        self.assertEqual(sorted(p.name for p in self.output.iterdir()), [ASSET, ASSET + ".sha256"])
        for module in self.modules:
            member = prefix + module + ".ko.zst"
            with self.subTest(member=member):
                compressed = subprocess.check_output(
                    ["tar", "--zstd", "-xOf", str(self.output / ASSET), member],
                    timeout=SUBPROCESS_TIMEOUT,
                )
                self.assertTrue(compressed, f"empty compressed module: {member}")
                payload = subprocess.check_output(
                    ["zstd", "-dc"], input=compressed, timeout=SUBPROCESS_TIMEOUT,
                )
                self.assertTrue(payload, f"empty decompressed module: {member}")

    def test_mismatched_packages_fail_before_build(self):
        result = self.run_builder(WRONG_KERNEL="7.3.6.arch1-3")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.log.exists())

    def test_mismatched_vermagic_leaves_no_archive(self):
        result = self.run_builder(BAD_MODULE=f"kernel-open/{self.modules[0]}.ko")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Wrong kernel ABI", result.stderr)
        self.assertEqual(list(self.output.iterdir()), [])

    def test_unexpected_stock_name_fails_closed(self):
        with (self.root / "dkms.conf").open("a") as file:
            file.write('\nBUILT_MODULE_NAME[9]="nvidia"\n')
        result = self.run_builder()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Unexpected native-module inventory", result.stderr)
        self.assertFalse(self.log.exists())

    def test_relative_output_directory_uses_caller_cwd(self):
        caller_dir = self.root / "caller"
        caller_dir.mkdir()
        result = self.run_builder(output="artifacts", cwd=caller_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            sorted(p.name for p in (caller_dir / "artifacts").iterdir()),
            [ASSET, ASSET + ".sha256"],
        )
        self.assertFalse((self.root / "artifacts").exists())

    def test_existing_archive_or_checksum_is_preserved(self):
        for filename in (ASSET, ASSET + ".sha256"):
            with self.subTest(filename=filename), tempfile.TemporaryDirectory(dir=self.root) as tmp:
                output = Path(tmp)
                existing = output / filename
                existing.write_bytes(b"existing")
                result = self.run_builder(output=output)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(existing.read_bytes(), b"existing")
                self.assertEqual(list(output.iterdir()), [existing])
                self.assertFalse(self.log.exists())


if __name__ == "__main__":
    unittest.main()
