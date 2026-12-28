#!/usr/bin/env python3
"""Offline check that dkms.conf PACKAGE_VERSION matches nvidia_rs MODULE_VERSION."""

import os
import pathlib
import re
import shlex
import shutil
import subprocess
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
SEMVER_RE = re.compile(
    r"\A(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
    r"(?:-(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?\Z"
)


def _posix_line_words(line: str) -> list[str]:
    """Tokenize a single shell line into words, treating unquoted # as comment only at word start."""
    words: list[str] = []
    buf: list[str] = []
    in_word = False
    quote: str | None = None
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if quote == "'":
            if ch == "'":
                quote = None
            else:
                buf.append(ch)
            i += 1
            continue
        if quote == '"':
            if ch == "\\" and i + 1 < n and line[i + 1] in ('"', "\\", "$", "`"):
                buf.append(line[i + 1])
                i += 2
            elif ch == '"':
                quote = None
                i += 1
            else:
                buf.append(ch)
                i += 1
            continue
        if ch == "#" and not in_word:
            break
        if ch in (" ", "\t"):
            if in_word:
                words.append("".join(buf))
                buf.clear()
                in_word = False
            i += 1
            continue
        if ch in (";", "&", "|", "(", ")"):
            if in_word:
                words.append("".join(buf))
                buf.clear()
                in_word = False
            if ch in ("&", "|") and i + 1 < n and line[i + 1] == ch:
                words.append(ch + ch)
                i += 2
            else:
                words.append(ch)
                i += 1
            continue
        if ch == "\\" and i + 1 < n:
            buf.append(line[i + 1])
            in_word = True
            i += 2
            continue
        if ch in ("'", '"'):
            quote = ch
            in_word = True
            i += 1
            continue
        buf.append(ch)
        in_word = True
        i += 1
    if quote is not None:
        raise AssertionError(f"unterminated quote in dkms.conf line: {line!r}")
    if in_word:
        words.append("".join(buf))
    return words


def _parse_dkms_version(text: str) -> str:
    matches: list[str] = []
    for raw_line in text.splitlines():
        for token in _posix_line_words(raw_line):
            if token.startswith("PACKAGE_VERSION="):
                matches.append(token.split("=", 1)[1])
            elif "PACKAGE_VERSION=" in token:
                raise AssertionError(
                    f"unparsed PACKAGE_VERSION assignment in dkms.conf token: {token!r}"
                )
    if len(matches) != 1:
        raise AssertionError(f"expected 1 PACKAGE_VERSION in dkms.conf, found {matches!r}")
    return matches[0]


def _read_dkms_version() -> str:
    return _parse_dkms_version((REPO_ROOT / "dkms.conf").read_text(encoding="utf-8"))


_INCLUDE_LINE_RE = re.compile(r"^[ \t]*#[ \t]*include\b[^\n]*", re.MULTILINE)
_PREPROC_MODVER_RE = re.compile(r'\b__NV_RS_MODVER__\s*\(\s*((?:"(?:\\.|[^"\\])*"\s*)+)\)\s*;')
_C_STR_LIT_RE = re.compile(r'"((?:\\.|[^"\\])*)"')


def _parse_module_version(text: str) -> str:
    cc_env = os.environ.get("CC", "").strip()
    cc_cmd = shlex.split(cc_env) if cc_env else []
    if not cc_cmd:
        default_cc = shutil.which("cc")
        if not default_cc:
            raise unittest.SkipTest("requires cc")
        cc_cmd = [default_cc]
    # Strip #include lines so host preprocessing does not require kernel headers while preserving
    # real C comment removal, string literals, macro definitions, and #if conditionals.
    no_includes = _INCLUDE_LINE_RE.sub("", text)
    proc = subprocess.run(
        [*cc_cmd, "-E", "-P", "-DMODULE_VERSION(v)=__NV_RS_MODVER__(v)", "-x", "c", "-"],
        input=no_includes,
        check=True,
        capture_output=True,
        text=True,
        timeout=60,
    )
    preprocessed = proc.stdout
    matches: list[str] = []
    for m in _PREPROC_MODVER_RE.finditer(preprocessed):
        parts = _C_STR_LIT_RE.findall(m.group(1))
        matches.append("".join(parts))
    if len(matches) != len(re.findall(r"\b__NV_RS_MODVER__\s*\(", preprocessed)):
        raise AssertionError("unparsed MODULE_VERSION declaration in diagnostic.c")
    if len(matches) != 1:
        raise AssertionError(
            f"expected 1 MODULE_VERSION in kernel-open/nvidia/diagnostic.c, found {matches!r}"
        )
    return matches[0]


def _read_module_version() -> str:
    return _parse_module_version(
        (REPO_ROOT / "kernel-open/nvidia/diagnostic.c").read_text(encoding="utf-8")
    )


class ModuleVersionSyncTests(unittest.TestCase):
    def test_semver_pattern_accepts_valid_and_rejects_invalid(self) -> None:
        for valid in ("0.4.0", "1.2.3-rc.1", "1.2.3-0a.1+build.42"):
            with self.subTest(valid=valid):
                self.assertRegex(valid, SEMVER_RE)
        for invalid in (
            "01.4.0",
            "0.4.0-..",
            "0.4.0-01",
            "0.4.0-",
            "0.4.0+",
            "0.4",
            "1\u0661.2.3",
            "0.4.0\n",
        ):
            with self.subTest(invalid=invalid):
                self.assertNotRegex(invalid, SEMVER_RE)

    def test_parse_dkms_version_handles_comments_and_rejects_duplicates(self) -> None:
        self.assertEqual(
            _parse_dkms_version('PACKAGE_VERSION="0.4.0" # release\n'),
            "0.4.0",
        )
        self.assertEqual(
            _parse_dkms_version("# PACKAGE_VERSION=\"0.3.2\"\nPACKAGE_VERSION='0.4.0'\n"),
            "0.4.0",
        )
        self.assertEqual(
            _parse_dkms_version("PACKAGE_VERSION=0.4.0#bad\n"),
            "0.4.0#bad",
        )
        self.assertNotRegex(_parse_dkms_version("PACKAGE_VERSION=0.4.0#bad\n"), SEMVER_RE)
        with self.assertRaises(AssertionError):
            _parse_dkms_version('PACKAGE_VERSION="0.4.0"\nPACKAGE_VERSION="0.4.1" # release\n')
        with self.assertRaises(AssertionError):
            _parse_dkms_version('PACKAGE_VERSION="0.4.0"; PACKAGE_VERSION=0.4.1\n')
        with self.assertRaises(AssertionError):
            _parse_dkms_version('PACKAGE_VERSION="0.4.0"\ntrue &&PACKAGE_VERSION="0.4.1"\n')
        with self.assertRaises(AssertionError):
            _parse_dkms_version('PACKAGE_VERSION="0.4.0"\nfalse ||PACKAGE_VERSION=0.4.1\n')

    def test_parse_module_version_handles_whitespace_and_rejects_duplicates(self) -> None:
        self.assertEqual(_parse_module_version('MODULE_VERSION("0.4.0");\n'), "0.4.0")
        self.assertEqual(
            _parse_module_version('/* MODULE_VERSION("0.3.2"); */\nMODULE_VERSION ("0.4.0");\n'),
            "0.4.0",
        )
        with self.assertRaises(AssertionError):
            _parse_module_version('MODULE_VERSION("0.4.0");\nMODULE_VERSION ("0.4.1");\n')
        with self.assertRaises(AssertionError):
            _parse_module_version('#define UNUSED MODULE_VERSION("0.4.0");\n')
        with self.assertRaises(AssertionError):
            _parse_module_version('#if 0\nMODULE_VERSION("0.4.0");\n#endif\n')
        with self.assertRaises(AssertionError):
            _parse_module_version(
                'const char *a = "/*";\nMODULE_VERSION("0.4.1");\n'
                'const char *b = "*/";\nMODULE_VERSION("0.4.0");\n'
            )

    def test_dkms_and_module_version_match(self) -> None:
        dkms_version = _read_dkms_version()
        module_version = _read_module_version()
        self.assertRegex(dkms_version, SEMVER_RE)
        self.assertEqual(
            module_version,
            dkms_version,
            "kernel-open/nvidia/diagnostic.c MODULE_VERSION must match dkms.conf PACKAGE_VERSION",
        )


if __name__ == "__main__":
    unittest.main()
