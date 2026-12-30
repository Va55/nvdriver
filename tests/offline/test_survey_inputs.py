import importlib.util
from pathlib import Path
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/_survey_inputs.py"
SPEC = importlib.util.spec_from_file_location("_survey_inputs", SCRIPT)
survey = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(survey)


class SurveyInputsTest(unittest.TestCase):
    def test_repeated_reads_keep_physical_lines_and_independent_cursors(self):
        events = survey.parse_transcript(
            b"# synthetic\nR 20 a\n\nW 20 ff\nR 24 0\nR 20 a\nR 20 b\n"
        )
        self.assertEqual(events, [
            (2, "R", 0x20, 0xA), (4, "W", 0x20, 0xFF),
            (5, "R", 0x24, 0), (6, "R", 0x20, 0xA), (7, "R", 0x20, 0xB),
        ])
        used = {}
        for offset, expected in (
            (0x20, (0xA, "transcript:2", "window-match")),
            (0x24, (0, "transcript:5", "window-match")),
            (0x20, (0xA, "transcript:6", "window-match")),
            (0x20, (0xB, "transcript:7", "window-match")),
            (0x20, (0xB, "transcript:7", "last-window-value")),
            (0x28, None),
        ):
            with self.subTest(offset=offset, expected=expected):
                history = [(n, v) for n, kind, reg, v in events if kind == "R" and reg == offset]
                self.assertEqual(survey.transcript_register_value(history, offset, 1, (2, 7), used), expected)
        self.assertEqual(used, {0x20: 3, 0x24: 1})

    def test_empty_window_uses_prior_read_without_consuming_it(self):
        used = {}
        actual = survey.transcript_register_value([(2, 0), (8, 1)], 0x20, 1, (3, 7), used)
        self.assertEqual(actual, (0, "transcript-fallback:2", "last-before-pass-or-window"))
        self.assertEqual(used, {})
