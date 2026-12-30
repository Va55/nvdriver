"""Exercise push-vector generation without reading or executing stock code."""

import importlib.util
from pathlib import Path
import unittest
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[2] / "tools/gen_uvm_push_vectors.py"
SPEC = importlib.util.spec_from_file_location("gen_uvm_push_vectors", SCRIPT)
vectors = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(vectors)


class UvmPushVectorsTest(unittest.TestCase):
    def test_generate_includes_both_architectures_and_their_hal_provenance(self):
        tree = Path("unused")
        raw = {"synthetic": b"source"}
        ada_files, turing_files = {"ada.h": ""}, {"turing.h": ""}
        ada_units, turing_units = {"ada.c": ""}, {"turing.c": ""}
        with (
            mock.patch.object(vectors, "load_verified_sources", return_value=(raw, [("digest", "synthetic")])),
            mock.patch.object(vectors, "extract", side_effect=[
                (ada_files, ada_units, ({"copy": "ada_copy", "fill": "shared_fill"}, {"wait": "host_wait"})),
                (turing_files, turing_units, ({"copy": "turing_copy", "fill": "shared_fill"}, {})),
            ]) as extract,
            mock.patch.object(vectors, "run_oracle", side_effect=["ADA_VECTOR\n", "TURING_VECTOR\n\n"]) as oracle,
        ):
            result = vectors.generate(tree)

        self.assertEqual(extract.call_args_list, [
            mock.call(raw, vectors.CE_CLASS), mock.call(raw, vectors.TURING_CE_CLASS),
        ])
        self.assertEqual(oracle.call_args_list, [
            mock.call(raw, ada_files, ada_units, []),
            mock.call(raw, turing_files, turing_units, ["-DUVM_ORACLE_TURING_CE"]),
        ])
        header, body = result.split("\n\n", 1)
        self.assertEqual(body, "ADA_VECTOR\n\nTURING_VECTOR\n")
        self.assertIn("//   digest  synthetic\n", header)
        self.assertIn("//   ce_hal->copy = ada_copy\n", header)
        self.assertIn("//   ce_hal->copy = turing_copy", header)
        self.assertIn("//   host_hal->wait = host_wait\n", header)
        self.assertEqual(header.count("ce_hal->fill = shared_fill"), 1)

    def test_hal_resolution_preserves_overrides_and_rejects_missing_ops(self):
        rows = {
            "base": (None, {"copy": "base_copy", "fill": "base_fill"}),
            "child": ("base", {"copy": "child_copy"}),
        }
        self.assertEqual(vectors.resolve(rows, "child", ("copy", "fill"), "ce_table"),
                         {"copy": "child_copy", "fill": "base_fill"})
        with self.assertRaisesRegex(SystemExit, r"ce_table child: no \['wait'\]"):
            vectors.resolve(rows, "child", ("copy", "wait"), "ce_table")
