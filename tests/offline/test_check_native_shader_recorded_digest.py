import importlib.util
from pathlib import Path
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/check_native_shader.py"
SPEC = importlib.util.spec_from_file_location("check_native_shader", SCRIPT)
shader = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(shader)


class RecordedDigestTest(unittest.TestCase):
    def test_only_complete_path_components_match(self):
        relative = "fixture/inputs/shader.cu"
        near_matches = {
            "/archive/notfixture/inputs/shader.cu": "1" * 64,
            "/archive/fixture/shader.cu": "2" * 64,
            "/archive/fixture/inputs/shader.c": "3" * 64,
            "/archive/fixture/inputs/shader.cu.bak": "4" * 64,
        }
        digest = "a" * 64
        self.assertEqual(shader.recorded_digest({
            "artifacts": {**near_matches, f"/archive/{relative}": digest},
        }, relative), digest)
        with self.assertRaisesRegex(SystemExit, "expected one archived artifact entry"):
            shader.recorded_digest({"artifacts": near_matches}, relative)

    def test_two_matching_archive_paths_are_ambiguous_even_with_equal_digests(self):
        relative = "fixture/inputs/shader.cu"
        artifacts = {f"/{host}/{relative}": "a" * 64 for host in ("archive-a", "archive-b")}
        with self.assertRaisesRegex(SystemExit, "expected one archived artifact entry"):
            shader.recorded_digest({"artifacts": artifacts}, relative)
