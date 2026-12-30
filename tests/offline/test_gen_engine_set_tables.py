"""Synthetic dossier coverage for the engine table generator."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[2] / "tools/gen_engine_set_tables.py"
SPEC = importlib.util.spec_from_file_location("gen_engine_set_tables", SCRIPT)
TOOL = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(TOOL)


class EngineSetTablesTest(unittest.TestCase):
    def setUp(self):
        self.child = {"name": None, "class_id": 1, "gpu_offset": 8, "slots": 1,
                      "early": False, "gv100_instances": 1}
        self.order = [{"index": 0, "class_id": "0x1", "flags": 8},
                      {"index": 1, "class_id": "0x99", "flags": 15},
                      {"index": 2, "class_id": "0x1", "flags": 1}]

    def render(self, children, order):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "dossier.json"
            source.write_text(json.dumps({"children": children, "order_list": order}))
            with patch.multiple(TOOL, SOURCE=source, CORRECTIONS={}, formatted=lambda text: text):
                return TOOL.render()

    def test_order_preserves_repeated_class_ids_and_unmatched_rows(self):
        text = self.render([self.child], self.order)
        self.assertIn("pub static ORDER: [Order; 3]", text)
        order = text.split("pub static ORDER:", 1)[1]
        self.assertRegex(order, r"(?s)0x000001,\s+flags: 8,.*0x000099,\s+flags: 15,.*0x000001,\s+flags: 1,")

    def test_duplicate_child_class_is_rejected(self):
        duplicate = dict(self.child, gpu_offset=16)
        with self.assertRaisesRegex(SystemExit, "duplicate child class_id 0x000001"):
            self.render([self.child, duplicate], self.order)

    def test_duplicate_or_missing_order_row_is_rejected(self):
        unindexed = {"class_id": "0x99", "flags": 15}
        for row, index in ((self.order[0], 0), (self.order[2], 2), (unindexed, None)):
            with self.subTest(index=index):
                with self.assertRaisesRegex(SystemExit, f"order_list row 1: expected index 1, got {index}"):
                    self.render([self.child], [self.order[0], row])
