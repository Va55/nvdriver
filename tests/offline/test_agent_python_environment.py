import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class AgentPythonEnvironmentTests(unittest.TestCase):
    def test_setup_isolated_and_recoverable(self):
        setup = json.loads((ROOT / ".agents/environment.json").read_text())["install"]
        self.assertNotIn("PIP_BREAK_SYSTEM_PACKAGES", setup)
        self.assertIn('SCARF_ANALYTICS=false npm install -g --prefix "$HOME/.local" gitnexus@1.6.3', setup)
        start = setup.index('PIP_CONFIG_FILE=/dev/null python3 -I -m venv --upgrade "$PWD/target/agent-venv";')
        end = setup.index('; need_gitnexus=0;', start)
        fragment = setup[start:end]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bindir = root / "bin"
            bindir.mkdir()
            fake = bindir / "python3"
            fake.write_text(
                '#!/bin/sh\n'
                'test "$PIP_CONFIG_FILE" = /dev/null || exit 89\n'
                'test "$1 $2 $3 $4" = "-I -m venv --upgrade" || exit 90\n'
                'test ! -f fail-venv || exit 94\n'
                'mkdir -p "$5/bin"\n'
                'cat > "$5/bin/python" <<\'EOF\'\n'
                '#!/bin/sh\n'
                'test "$PIP_CONFIG_FILE" = /dev/null || exit 88\n'
                'test "$1 $2 $3 $4 $5" = "-I -m pip --isolated install" || exit 91\n'
                'test "$6 $7 $8" = "--disable-pip-version-check -r requirements-ci.txt" || exit 92\n'
                'test ! -f fail-pip || exit 93\n'
                'printf "installed\\n" >> installs\n'
                'EOF\n'
                'chmod +x "$5/bin/python"\n'
            )
            fake.chmod(0o755)
            env = dict(os.environ, PATH=f"{bindir}:{os.environ['PATH']}", PIP_CONFIG_FILE=str(root / "hostile-pip.conf"))

            def run():
                return subprocess.run(
                    ["bash", "-c", f'set -e; {fragment}; command -v python'],
                    cwd=root, env=env, text=True, capture_output=True, check=False,
                )

            (root / "fail-venv").touch()
            self.assertEqual(run().returncode, 94)
            self.assertFalse((root / "installs").exists())
            (root / "fail-venv").unlink()
            (root / "fail-pip").touch()
            self.assertEqual(run().returncode, 93)
            self.assertFalse((root / "installs").exists())
            (root / "fail-pip").unlink()
            for count in (1, 2):
                result = run()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(Path(result.stdout.strip()).resolve(),
                                 (root / "target/agent-venv/bin/python").resolve())
                self.assertEqual(len((root / "installs").read_text().splitlines()), count)

    def test_node_prerequisite_before_gitnexus_install(self):
        setup = json.loads((ROOT / ".agents/environment.json").read_text())["install"]
        start = setup.index("need_gitnexus=0;")
        end = setup.index('; if [ ! -d "/lib/modules/', start)
        fragment = setup[start:end]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bindir = root / "bin"
            bindir.mkdir()
            node = bindir / "node"
            node.write_text(
                '#!/bin/sh\n'
                '[ "$1" = -e ] || exit 99\n'
                """[ "$2" = 'if (Number(process.versions.node.split(".")[0]) < 20) process.exit(1)' ] || exit 99\n"""
                '[ "${NODE_VERSION%%.*}" -ge 20 ]\n'
            )
            node.chmod(0o755)
            npm = bindir / "npm"
            npm.write_text(
                '#!/bin/sh\n'
                '[ "$SCARF_ANALYTICS" = false ] || exit 99\n'
                'printf "installed\\n" >> installs\n'
                'mkdir -p "$HOME/.local/bin"\n'
                'printf "#!/bin/sh\\necho 1.6.3\\n" > "$HOME/.local/bin/gitnexus"\n'
                'chmod +x "$HOME/.local/bin/gitnexus"\n'
            )
            npm.chmod(0o755)
            env = dict(os.environ, HOME=str(root), PATH=f"{root}/.local/bin:{bindir}:/usr/bin:/bin")

            def run(version):
                return subprocess.run(
                    ["bash", "-c", f"set -e; {fragment}"], cwd=root,
                    env=dict(env, NODE_VERSION=version), text=True, capture_output=True, check=False,
                )

            rejected = run("19.99.0")
            self.assertEqual(rejected.returncode, 1, rejected.stderr)
            self.assertIn("Node.js 20 or newer is required for GitNexus", rejected.stderr)
            self.assertFalse((root / "installs").exists())
            self.assertEqual(run("20.0.0").returncode, 0)
            self.assertEqual(run("20.0.0").returncode, 0)
            self.assertEqual((root / "installs").read_text().splitlines(), ["installed"])
            self.assertFalse((root / ".gemini").exists())


if __name__ == "__main__":
    unittest.main()
