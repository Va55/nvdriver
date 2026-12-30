import contextlib
import io
import json
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


class EngineCallTreeTests(unittest.TestCase):
    def test_shared_callee_is_counted_once_and_expanded_at_shortest_depth(self):
        source = Path(__file__).resolve().parents[2] / "tools/gpu_engine_call_tree.py"
        main = runpy.run_path(str(source))["main"]
        bodies = [
            "_nv000003rm(); _nv000003rm(); _nv000002rm();",
            "_nv000003rm();",
            "_nv000004rm();",
            "",
        ]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "reports"
            reports.mkdir()
            exports = []
            for index, body in enumerate(bodies, 1):
                path = root / f"{index}.txt"
                path.write_text(body)
                exports.append(json.dumps(dict(name=f"_nv{index:06}rm", ELF_size=index,
                                               decompiler_output=path.name)))
            (root / "original-symbol-export-map.jsonl").write_text("\n".join(exports))
            (reports / "gpu-stage-engine-worklist.json").write_text(json.dumps({"engines": [{
                "class_label": "synthetic", "engine_ordinal0": 0, "load_position0": 0,
                "bodies": {"Load": {"body": "_nv000001rm"}, "PostLoad": {"body": "_nv000004rm"}},
            }]}))
            (reports / "gv100-engine-hal-bindings.json").write_text('{"classes":[]}')
            with patch.dict(main.__globals__, ROOT=root), contextlib.redirect_stdout(io.StringIO()):
                main(["--export-dir", tmp, "--depth", "2"])
            result = json.loads((reports / "gv100-engine-call-trees.json").read_text())["classes"]["synthetic"]
        self.assertEqual(result["stages"]["Load"]["functions"], 4)
        self.assertEqual(result["stages"]["Load"]["bytes"], 10)
        self.assertEqual((result["unique_functions"], result["unique_bytes"]), (4, 10))
