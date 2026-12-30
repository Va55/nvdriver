from pathlib import Path
import runpy
import tempfile
import unittest


class AspmReportJsonTests(unittest.TestCase):
    def test_check_compares_types_and_contents_but_ignores_key_order(self):
        script = Path(__file__).resolve().parents[2] / "tools/gpu_generate_aspm_oracle.py"
        require_equal = runpy.run_path(str(script))["_require_json_equal"]
        expected = {"count": 1, "rows": [0]}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "report.json"
            path.write_text('{"rows":[0],"count":1}\n')
            require_equal(path, expected, "report")
            for text in ('{"count":true,"rows":[0]}', '{"count":1.0,"rows":[0]}',
                         '{"count":1,"rows":[false]}', '{"count":1}'):
                with self.subTest(text=text):
                    path.write_text(text)
                    with self.assertRaisesRegex(SystemExit, "Stale report"):
                        require_equal(path, expected, "report")
