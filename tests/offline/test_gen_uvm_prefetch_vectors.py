from pathlib import Path
import runpy
import unittest


class PrefetchVectorExtractionTests(unittest.TestCase):
    def test_function_distinguishes_prototype_from_empty_definition(self):
        source = Path(__file__).resolve().parents[2] / "tools/gen_uvm_prefetch_vectors.py"
        function = runpy.run_path(str(source))["function"]
        prototype = "static void example(void);\n"
        definition = "static void example(void)\n{\n}\n"
        self.assertEqual(function(prototype + definition, "example", "synthetic"), definition + "\n")
        for text, count in ((prototype, 0), (definition * 2, 2)):
            with self.subTest(count=count):
                with self.assertRaisesRegex(SystemExit, f"{count} definitions of example"):
                    function(text, "example", "synthetic")
