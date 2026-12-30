"""tools/check_module_pair.py: a consumer pairs with a provider when the provider exports each `nv_rs_*` symbol the
consumer imports, with the CRC the consumer recorded when both record one."""
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / "tools/check_module_pair.py"


def versions(*records):
    """A __versions section in the fixed layout: an unsigned long CRC, then the name padded to 64 bytes."""
    body = ['.section __versions,"a"']
    for name, crc in records:
        body += [f".quad {crc:#x}", f'.ascii "{name}"', f".zero {56 - len(name)}"]
    return "\n".join(body) + "\n"


def consumer(*imports, crcs=None):
    """References the imports from data (an undefined symbol each), so the native assembler of any architecture takes
    it."""
    refs = "\n".join(f".quad {name}" for name in imports)
    return f".text\n.globl entry\nentry:\nret\n.data\n{refs}\n" + (versions(*crcs) if crcs else "")


def provider(*exports, absolute=False):
    """EXPORTS: (name, crc or None). The CRC is a word in the CRC table section, or an absolute symbol."""
    lines = [".text"]
    for name, crc in exports:
        lines += [f".globl {name}", f"{name}:", "ret",
                  f'.section "___ksymtab+{name}","a"', f"__ksymtab_{name}:", ".long 0", ".long 0", ".long 0"]
        if crc is not None and absolute:
            lines += [f".globl __crc_{name}", f".set __crc_{name}, {crc:#x}"]
        elif crc is not None:
            lines += [f'.section "___kcrctab+{name}","a"', ".long 0x5a5a5a5a", f"__crc_{name}:", f".long {crc:#x}"]
        lines.append(".text")
    return "\n".join(lines) + "\n"


class ProviderMetadataTests(unittest.TestCase):
    def test_truncated_crc_word_is_not_a_valid_crc(self):
        sections = "  [ 3] crc PROGBITS 00000000 000004 000008"
        symbols = (
            "  1: 00000000 0 NOTYPE LOCAL DEFAULT 3 __ksymtab_nv_rs_example\n"
            "  2: 00000004 0 NOTYPE LOCAL DEFAULT 3 __crc_nv_rs_example\n"
        )
        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.dict(sys.modules),
            mock.patch.object(sys, "path", [str(ROOT / "tools"), *sys.path]),
        ):
            import check_module_pair

            path = Path(tmp) / "provider.o"
            path.write_bytes(bytes(8) + b"\x34\x12")
            with mock.patch.object(check_module_pair, "run", side_effect=[sections, symbols]):
                with self.assertRaisesRegex(ValueError, "truncated CRC"):
                    check_module_pair.provider_exports(path)


@unittest.skipUnless(shutil.which("as") and shutil.which("readelf"), "requires GNU as and readelf")
class ModulePairTests(unittest.TestCase):
    def check(self, consumer_src, provider_src, *more_providers, compression=None):
        with tempfile.TemporaryDirectory() as tmp:
            objects = []
            sources = [("consumer", consumer_src), ("provider", provider_src)]
            sources += [(f"provider{i}", src) for i, src in enumerate(more_providers, 2)]
            for name, src in sources:
                (Path(tmp) / f"{name}.s").write_text(src)
                obj = Path(tmp) / f"{name}.o"
                subprocess.run(["as", "-o", str(obj), f"{tmp}/{name}.s"], check=True)
                if compression and name in compression:
                    suffix = compression[name]
                    tool = {"gz": "gzip", "xz": "xz", "zst": "zstd"}[suffix]
                    if not shutil.which(tool):
                        self.skipTest(f"requires {tool}")
                    packed = obj.with_suffix(f".ko.{suffix}")
                    packed.write_bytes(subprocess.check_output([tool, "-c", str(obj)], timeout=30))
                    obj = packed
                objects.append(str(obj))
            return subprocess.run([sys.executable, "-I", str(TOOL), *objects],
                                  capture_output=True, text=True, timeout=30)

    def test_matching_crcs_pair(self):
        result = self.check(consumer("nv_rs_modeset_op", "printk", crcs=[("nv_rs_modeset_op", 0x1234abcd)]),
                            provider(("nv_rs_modeset_op", 0x1234abcd)))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_compressed_consumer_and_providers_check_the_same_crcs(self):
        drm = consumer("nv_rs_modeset_op", "nv_rs_kms_get_ops_v2",
                       crcs=[("nv_rs_modeset_op", 0x1234abcd), ("nv_rs_kms_get_ops_v2", 0x0badf00d)])
        core = provider(("nv_rs_modeset_op", 0x1234abcd))
        modeset = provider(("nv_rs_kms_get_ops_v2", 0x0badf00d))
        stale = provider(("nv_rs_kms_get_ops_v2", 0x12345678))
        for compression in (
            {"consumer": "gz"},
            {"provider2": "gz"},
            {"provider": "xz", "provider2": "xz"},
            {"consumer": "zst", "provider": "zst", "provider2": "zst"},
        ):
            with self.subTest(compression=compression):
                matched = self.check(drm, core, modeset, compression=compression)
                self.assertEqual(matched.returncode, 0, matched.stderr)
                mismatch = self.check(drm, core, stale, compression=compression)
                self.assertEqual(mismatch.returncode, 1, mismatch.stderr)
                self.assertIn("nv_rs_kms_get_ops_v2: imported with CRC 0x0badf00d, exported with 0x12345678",
                              mismatch.stderr)

    @unittest.skipUnless(shutil.which("gzip"), "requires gzip")
    def test_corrupt_compressed_module_is_a_read_error_on_either_side(self):
        with tempfile.TemporaryDirectory() as tmp:
            good = Path(tmp) / "plain.ko"
            bad = Path(tmp) / "broken.ko.gz"
            subprocess.run(["as", "-o", str(good)], input=consumer("nv_rs_op"), text=True, check=True)
            bad.write_bytes(b"bad gzip data")
            for paths in ((bad, good), (good, bad)):
                with self.subTest(paths=paths):
                    result = subprocess.run([sys.executable, "-I", str(TOOL), *map(str, paths)],
                                            capture_output=True, text=True, timeout=30)
                    self.assertEqual(result.returncode, 2, result.stderr)
                    self.assertIn("cannot read the modules", result.stderr)

    def test_a_missing_export_is_refused(self):
        result = self.check(consumer("nv_rs_modeset_op", "nv_rs_modeset_interface"),
                            provider(("nv_rs_modeset_op", None)))
        self.assertEqual(result.returncode, 1)
        self.assertIn("nv_rs_modeset_interface: imported, but not exported", result.stderr)
        self.assertNotIn("nv_rs_modeset_op", result.stderr)

    def test_a_defined_symbol_without_an_export_entry_is_not_an_export(self):
        result = self.check(consumer("nv_rs_modeset_op"),
                            ".text\n.globl nv_rs_modeset_op\nnv_rs_modeset_op:\nret\n")
        self.assertEqual(result.returncode, 1)
        self.assertIn("nv_rs_modeset_op: imported, but not exported", result.stderr)

    def test_a_different_crc_is_refused(self):
        for absolute in (False, True):
            with self.subTest(absolute=absolute):
                result = self.check(consumer("nv_rs_modeset_op", crcs=[("nv_rs_modeset_op", 0x1234abcd)]),
                                    provider(("nv_rs_modeset_op", 0x0badf00d), absolute=absolute))
                self.assertEqual(result.returncode, 1)
                self.assertIn("nv_rs_modeset_op: imported with CRC 0x1234abcd, exported with 0x0badf00d",
                              result.stderr)

    def test_an_absolute_crc_that_matches_pairs(self):
        result = self.check(consumer("nv_rs_modeset_op", crcs=[("nv_rs_modeset_op", 0x1234abcd)]),
                            provider(("nv_rs_modeset_op", 0x1234abcd), absolute=True))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_crc_recorded_on_one_side_only_is_not_compared(self):
        # The kernel loads such a module (tainted), so the pair is not refused for it.
        for consumer_src, provider_src in (
            (consumer("nv_rs_modeset_op"), provider(("nv_rs_modeset_op", 0x1234abcd))),
            (consumer("nv_rs_modeset_op", crcs=[("nv_rs_modeset_op", 0x1234abcd)]),
             provider(("nv_rs_modeset_op", None))),
        ):
            with self.subTest(consumer=consumer_src):
                result = self.check(consumer_src, provider_src)
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_imports_from_two_providers_pair_against_both(self):
        # the Stage 2 nvidia_rs_drm.ko imports from nvidia_rs.ko and from nvidia_rs_modeset.ko
        drm = consumer("nv_rs_modeset_op", "nv_rs_kms_get_ops_v2",
                       crcs=[("nv_rs_modeset_op", 0x1234abcd), ("nv_rs_kms_get_ops_v2", 0x0badf00d)])
        core = provider(("nv_rs_modeset_op", 0x1234abcd))
        modeset = provider(("nv_rs_kms_get_ops_v2", 0x0badf00d))
        self.assertEqual(self.check(drm, core, modeset).returncode, 0)
        alone = self.check(drm, core)
        self.assertEqual(alone.returncode, 1)
        self.assertIn("nv_rs_kms_get_ops_v2: imported, but not exported", alone.stderr)
        # a CRC is compared with the provider that exports the symbol
        stale = self.check(drm, core, provider(("nv_rs_kms_get_ops_v2", 0x1234abcd)))
        self.assertEqual(stale.returncode, 1)
        self.assertIn("nv_rs_kms_get_ops_v2: imported with CRC 0x0badf00d, exported with 0x1234abcd", stale.stderr)
        # a symbol two providers export takes the first one's CRC: a later export does not replace it
        other = provider(("nv_rs_modeset_op", 0x0badf00d))
        self.assertEqual(self.check(drm, core, modeset, other).returncode, 0)
        first = self.check(drm, other, core, modeset)
        self.assertEqual(first.returncode, 1)
        self.assertIn("nv_rs_modeset_op: imported with CRC 0x1234abcd, exported with 0x0badf00d", first.stderr)

    def test_uses_bridge_modversions_directly_without_modeset_conformance(self):
        with (
            mock.patch.dict(sys.modules),
            mock.patch.object(sys, "path", [str(ROOT / "tools"), *sys.path]),
        ):
            sys.modules.pop("check_module_pair", None)
            sys.modules.pop("check_modeset_symbol_conformance", None)
            import bridge_modversions
            import check_module_pair

            self.assertNotIn("check_modeset_symbol_conformance", sys.modules)
            self.assertIs(check_module_pair.parse_elf_symbols, bridge_modversions.parse_elf_symbols)
            self.assertIs(check_module_pair.read_elf_modversions, bridge_modversions.read_elf_modversions)
            self.assertIs(check_module_pair.run, bridge_modversions.run)

    def test_extended_and_compact_consumer_versions_pair(self):
        long_sym = "nv_rs_" + "x" * 60
        ext_consumer = (
            f".text\n.globl entry\nentry:\nret\n.data\n.quad {long_sym}\n"
            '.section __version_ext_crcs,"a"\n.long 0xabcdef01\n'
            f'.section __version_ext_names,"a"\n.asciz "{long_sym}"\n'
        )
        ok_ext = self.check(ext_consumer, provider((long_sym, 0xabcdef01)))
        self.assertEqual(ok_ext.returncode, 0, ok_ext.stderr)
        mismatch = self.check(ext_consumer, provider((long_sym, 0x12345678)))
        self.assertEqual(mismatch.returncode, 1)
        self.assertIn(f"{long_sym}: imported with CRC 0xabcdef01, exported with 0x12345678", mismatch.stderr)

        name = b"nv_rs_modeset_op\0"
        compact_rec = len(name) + 8
        compact_consumer = (
            ".text\n.globl entry\nentry:\nret\n.data\n.quad nv_rs_modeset_op\n"
            '.section __versions,"a"\n'
            f".long {compact_rec}\n.long 0x1234abcd\n"
            '.asciz "nv_rs_modeset_op"\n'
        )
        ok_compact = self.check(compact_consumer, provider(("nv_rs_modeset_op", 0x1234abcd)))
        self.assertEqual(ok_compact.returncode, 0, ok_compact.stderr)
        bad_compact = self.check(compact_consumer, provider(("nv_rs_modeset_op", 0x0badf00d)))
        self.assertEqual(bad_compact.returncode, 1)
        self.assertIn("nv_rs_modeset_op: imported with CRC 0x1234abcd, exported with 0x0badf00d", bad_compact.stderr)

    def test_a_module_that_cannot_be_read_is_reported(self):
        with tempfile.TemporaryDirectory() as tmp:
            empty = Path(tmp) / "empty.ko"
            empty.touch()
            result = subprocess.run([sys.executable, "-I", str(TOOL), str(empty), str(empty)],
                                    capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("cannot read the modules", result.stderr)

    def test_timeout_returns_read_error_status_2(self):
        with (
            mock.patch.dict(sys.modules),
            mock.patch.object(sys, "path", [str(ROOT / "tools"), *sys.path]),
        ):
            sys.modules.pop("check_module_pair", None)
            import check_module_pair

            with (
                mock.patch.object(sys, "argv", ["check_module_pair.py", "a.ko", "b.ko"]),
                mock.patch.object(
                    check_module_pair,
                    "pair_problems",
                    side_effect=subprocess.TimeoutExpired(["readelf"], 60),
                ),
            ):
                self.assertEqual(check_module_pair.main(), 2)


if __name__ == "__main__":
    unittest.main()
