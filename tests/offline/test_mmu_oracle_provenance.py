"""Verify manifest coverage with synthetic oracle inputs."""

import hashlib
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import check_mmu_oracle as oracle  # noqa: E402


class ProvenanceTests(unittest.TestCase):
    def test_requires_each_oracle_input_exactly_once(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            manifest = root / "provenance.json"
            records = []
            for arch in ("maxwell", "pascal", "volta", "turing", "hopper"):
                for suffix in ("mmu.c", "dev_mmu.h"):
                    name = f"{arch}_{suffix}"
                    data = name.encode()
                    (root / name).write_bytes(data)
                    records.append({"copy": name, "sha256": hashlib.sha256(data).hexdigest()})

            manifest.write_text(json.dumps(records))
            oracle.verify_provenance(root)

            manifest.write_text(json.dumps(records[:-1]))
            with self.assertRaisesRegex(SystemExit, r"missing provenance entries: hopper_dev_mmu\.h"):
                oracle.verify_provenance(root)

            manifest.write_text(json.dumps(records[:-1] + [records[0]]))
            with self.assertRaisesRegex(SystemExit, r"duplicate provenance entry for maxwell_mmu\.c"):
                oracle.verify_provenance(root)
