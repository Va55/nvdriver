import contextlib
import io
import json
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


class SoftwareControlReplayTests(unittest.TestCase):
    def test_partial_hex_byte_cannot_replace_generated_outputs(self):
        source = Path(__file__).resolve().parents[2] / "tools/generate_software_control_replay.py"
        main = runpy.run_path(str(source))["main"]
        row = dict(label="first", request="0x1", input_top="aa", input_payload=None, response="01")
        records = [row, dict(row, label="second", response="02"), row]
        with tempfile.TemporaryDirectory() as tmp, patch.dict(main.__globals__, R=Path(tmp)):
            evidence_path = Path(tmp) / "reports/software-controls-replay-original-rea.json"
            replay_path = evidence_path.with_name("software-controls-replay-original.json")
            fixture_path = Path(tmp) / "src/nvidia/tests/fixtures/software_controls.rs"
            evidence_path.parent.mkdir()
            payload = json.dumps({"records": records})
            evidence = {"evidence_id": "synthetic", "normalized_result": {
                "frames": [{"data": payload[:20]}, {"data": payload[20:]}],
            }}
            evidence_path.write_text(json.dumps(evidence), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                main([])
                main(["--check"])
            replay = replay_path.read_text(encoding="utf-8")
            fixture = fixture_path.read_text(encoding="utf-8")
            self.assertEqual(json.loads(replay)["records"], records)
            self.assertEqual([line.split(",")[0] for line in fixture.splitlines()[2:-1]],
                             ['    ("first"', '    ("second"', '    ("first"'])

            evidence["normalized_result"]["frames"] = [{"data": json.dumps({
                "records": [row, dict(row, response="abc")],
            })}]
            evidence_path.write_text(json.dumps(evidence), encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, "invalid replay hex buffer"):
                main([])
            self.assertEqual(replay_path.read_text(encoding="utf-8"), replay)
            self.assertEqual(fixture_path.read_text(encoding="utf-8"), fixture)
