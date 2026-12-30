"""Pieces of a kernel C file for the harnesses of this directory: cut out of the source as they are, then compiled and
run on the host with a scripted model of what they call."""

import re
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path

_VM_TESTS = str(Path(__file__).resolve().parents[2] / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd


@contextmanager
def compiled_c_harness(name: str, source: str, extra_cflags: tuple[str, ...] = ()):
    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp) / f"{name}.c"
        exe = Path(tmp) / name
        src.write_text(source, encoding="utf-8")
        subprocess.run(
            [*cc_cmd(), "-UNDEBUG", "-Wall", "-Wextra", "-Werror", *extra_cflags, str(src), "-o", str(exe)],
            check=True,
            timeout=60,
        )
        yield exe


def run_c_harness(name: str, source: str, extra_cflags: tuple[str, ...] = ()) -> None:
    with compiled_c_harness(name, source, extra_cflags) as exe:
        subprocess.run([str(exe)], check=True, timeout=60)


class CSource:
    """A C file whose definitions a harness takes by name; one that is missing fails the test with the file's path."""

    def __init__(self, path: Path) -> None:
        self.path = path
        self.text = path.read_text(encoding="utf-8")

    def _find(self, pattern: str, what: str) -> re.Match[str]:
        match = re.search(pattern, self.text, flags=re.MULTILINE)
        if match is None:
            raise AssertionError(f"{what} not found in {self.path}")
        return match

    def function(self, signature: str) -> str:
        """The first definition whose line starts with `signature`, up to its closing brace at column 0."""
        start = self._find(rf"^{re.escape(signature)}", repr(signature)).start()
        return self.text[start:self.text.index("\n}\n", start) + 3]

    def struct(self, name: str) -> str:
        start = self._find(rf"^struct {name} \{{", f"struct {name}").start()
        return self.text[start:self.text.index("\n};\n", start) + 4]

    def define(self, name: str) -> str:
        return self._find(rf"^#define {name} .*$", f"#define {name}").group(0) + "\n"
