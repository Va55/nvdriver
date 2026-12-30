"""An unavailable or failing formatter must preserve the previous generated artifacts."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def policies():
    return json.dumps({"control_20808159": {
        "packed_policy_table": [], "selector_map_partially_automated": [],
    }})


def resources():
    row = dict(internal_class="0x1", allocation_parameter_size=0, required=False,
               multi_instance=False, any_parent=False, flags="0x0", free_priority=0,
               required_rights_length=0, parent_internal_classes=[], class_info={"symbol": "s"})
    return json.dumps({"resources": [dict(row, external_class=hex(i)) for i in range(279)],
                       "input_sha256": "0" * 64, "scope": "test"})


def traces():
    wrap = "00" * 8 + "59818020" + "00" * 20
    record = dict(request="0x462a", before=wrap, after=wrap, params_before="", params_after="")
    before = bytearray(48)
    before[16] = 1  # non-null allocation parameters
    nested = dict(record, request="0x462b", before=before.hex(), after=before.hex())
    plain = dict(nested, before="00" * 48, after="00" * 48)
    return "".join(json.dumps(row) + "\n" for row in [record] * 8 + [nested] * 203 + [plain] * 18)


def load_generator(name):
    script = ROOT / "tools" / f"{name}.py"
    spec = importlib.util.spec_from_file_location(name, script)
    gen = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(gen)
    return gen


class FormatFailure(unittest.TestCase):
    def test_explicit_generator_paths_do_not_require_a_home_directory(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.dict(os.environ, {"CARGO_HOME": tmp, "NV_RS_ANALYSIS_ROOT": tmp}, clear=True),
            mock.patch.object(shutil, "which", return_value=None),
            mock.patch.object(Path, "home", side_effect=RuntimeError("Could not determine home directory.")) as home,
        ):
            formatter = Path(tmp) / "bin/rustfmt"
            formatter.parent.mkdir()
            formatter.touch()
            explicit = Path(tmp) / "input"
            explicit.touch()
            for script, report in (
                ("gen_engine_set_tables", None),
                ("generate_abi", None),
                ("generate_pf_board_ids", None),
                ("generate_private_policy", "REPORT_REL"),
                ("generate_resources", "REPORT_REL"),
                ("generate_trace_fixtures", "CAPTURE_REL"),
            ):
                with self.subTest(script=script):
                    before = [p for p in sys.path if p != str(ROOT / "tools")]
                    with mock.patch.object(sys, "path", before.copy()):
                        gen = load_generator(script)
                        self.assertEqual(sys.path, before)
                    self.assertEqual(gen.find_rustfmt(), str(formatter))
                    if report:
                        source = Path(tmp) / getattr(gen, report)
                        source.parent.mkdir(parents=True, exist_ok=True)
                        source.touch()
                        self.assertEqual(gen.find_input(), source)
                        self.assertEqual(gen.find_input(explicit), explicit)
            home.assert_not_called()

    def test_relative_formatter_resolves_from_the_invocation_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repository"
            script = root / "tools/generate_abi.py"
            target = root / "src/common/abi/src/lib.rs"
            script.parent.mkdir(parents=True)
            target.parent.mkdir(parents=True)
            shutil.copyfile(ROOT / "tools/generate_abi.py", script)
            shutil.copyfile(ROOT / "rustfmt.toml", root / "rustfmt.toml")
            formatter = Path(tmp) / "format"
            formatter.write_text("#!/bin/sh\ncat\n")
            formatter.chmod(0o755)
            result = subprocess.run([sys.executable, str(script)], cwd=tmp, capture_output=True,
                                    env={**os.environ, "RUSTFMT": "./format"}, check=False, timeout=60)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("pub struct PciInfo", target.read_text())

    def test_existing_source_and_provenance_survive_formatter_failure(self):
        for name, target, report, data in (
            ("abi", "src/common/abi/src/lib.rs", None, None),
            ("private_policy", "src/nvidia/src/controls/policy_data.rs", None, policies),
            ("resources", "src/nvidia/src/resources.rs", "reports/resource-metadata-provenance.json", resources),
            ("trace_fixtures", "src/nvidia/tests/recorded_trace.rs", "reports/trace-fixture-provenance.json", traces),
        ):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                gen = load_generator(f"generate_{name}")
                outputs = [root / target] + ([root / report] if report else [])
                for output in outputs:
                    output.parent.mkdir(parents=True, exist_ok=True)
                    output.write_bytes(b"previous contents\n")
                formatter = root / "rustfmt"
                formatter.write_text("#!/bin/sh\nexit 9\n")
                formatter.chmod(0o755)
                gen.ROOT = root
                with mock.patch.dict("os.environ", {"RUSTFMT": str(formatter)}):
                    with self.assertRaises(subprocess.CalledProcessError):
                        if data is None:
                            gen.TARGET = outputs[0]
                            gen.main()
                        else:
                            fixture = root / "input"
                            fixture.write_text(data())
                            gen.main(["--input", str(fixture)])
                self.assertEqual([p.read_bytes() for p in outputs], [b"previous contents\n"] * len(outputs))
