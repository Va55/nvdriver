import importlib.util
import struct
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "extract_gsp_bindata", ROOT / "tools/extract_gsp_bindata.py"
)
extract = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(extract)

BOOTER_LABELS = (
    "SIG_PROD", "PATCH_LOC", "PATCH_SIG", "PATCH_META", "NUM_SIGS", "HEADER_PROD", "IMAGE_PROD",
)


class ExtractGspBindataTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.source = Path(directory.name) / "synthetic.c"

    def write_labels(self, labels):
        self.source.write_text("".join(
            f'// FUNCTION: getArchive("BINDATA_LABEL_{label}")\n'
            "// COMPRESSION: NO\n// DATA SIZE (bytes): 1\n// COMPRESSED SIZE (bytes): N/A\n"
            f"static BINDATA_CONST NvU8 data{index}[] = {{0x{value:02x}}};\n"
            for index, (label, value) in enumerate(labels)
        ), encoding="utf-8")

    def test_labels_reject_duplicate_in_either_order(self):
        for values in ((1, 2), (2, 1)):
            with self.subTest(values=values):
                self.write_labels([("IMAGE_PROD", value) for value in values])
                with self.assertRaisesRegex(ValueError, "synthetic.c: duplicate bindata label BINDATA_LABEL_IMAGE_PROD"):
                    extract.labels(self.source)

    def test_labels_reject_input_without_entries(self):
        self.source.write_text("// No archive entries\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "synthetic.c: no bindata labels found"):
            extract.labels(self.source)

    def test_booter_identifies_missing_required_labels(self):
        for missing in BOOTER_LABELS:
            with self.subTest(missing=missing):
                self.write_labels([(label, i) for i, label in enumerate(BOOTER_LABELS) if label != missing])
                with self.assertRaisesRegex(ValueError, f"synthetic.c: missing booter labels: BINDATA_LABEL_{missing}"):
                    extract.booter(self.source)

    def test_booter_preserves_layout_with_labels_out_of_order(self):
        self.write_labels(list(reversed(list(zip(BOOTER_LABELS, range(1, 8))))))
        data = extract.booter(self.source)
        self.assertEqual(struct.unpack_from("<6I", data), (0x10DE, 1, 256, 24, 66, 1))
        self.assertEqual(struct.unpack_from("<9I", data, 24), (60, 1, 61, 62, 63, 1, 64, 65, 1))
        self.assertEqual(data[60:], bytes(range(1, 8)))


if __name__ == "__main__":
    unittest.main()
