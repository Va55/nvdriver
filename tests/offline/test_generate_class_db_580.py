import json
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


class ClassDb580Tests(unittest.TestCase):
    def test_shared_class_id_keeps_distinct_engine_rows_in_input_order(self):
        source = Path(__file__).resolve().parents[2] / "tools/generate_class_db_580.py"
        render = runpy.run_path(str(source))["render"]
        namespace = render.__globals__
        data = {
            "sha256": namespace["SHA256"],
            "generic": [0x1234],
            "no_eng": [],
            "eng": [[0x1234, 0x793CEB01], [0x1234, 0x793CEB00], [0x85B6, 0xF3D72200]],
        }
        tables = {name: (0, len(data[name])) for name in namespace["TABLES"]}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "synthetic.json"
            path.write_text(json.dumps(data))
            with patch.dict(namespace, ROOT=root, DATA=path, TABLES=tables):
                result = render()
                self.assertEqual(render(), result)
        self.assertEqual(
            [line.strip() for line in result.splitlines() if line.startswith("    (0x1234,")],
            [
                "(0x1234, Gpu), // generic",
                "(0x1234, Ce(0xa)), // 0x793ceb01",
                "(0x1234, Ce(0x9)), // 0x793ceb00",
            ],
        )
