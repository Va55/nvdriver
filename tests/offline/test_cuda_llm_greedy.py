"""Check greedy choices from the LLM engine's host-side readback."""
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
HARNESS = r'''
#include "cuda_llm_greedy.h"
#include <limits>
#include <initializer_list>

int main() {
    const float tied[] = {-4.0f, 3.0f, 3.0f, -1.0f};
    const int first = 1, later_tie = 2, stale = 0;
    bool ok = true;
    if (checked_greedy_token(tied, 4, ok) != first || !ok) return 1;
    if (checked_greedy_token(tied, 4, ok, &first) != first || !ok) return 2;
    if (checked_greedy_token(tied, 4, ok, &later_tie) != first || ok) return 3;
    ok = true;
    if (checked_greedy_token(tied, 4, ok, &stale) != first || ok) return 4;
    if (checked_greedy_token(tied, 4, ok, &first) != first || ok) return 5;
    for (float value : {std::numeric_limits<float>::quiet_NaN(),
                        std::numeric_limits<float>::infinity(), -std::numeric_limits<float>::infinity()}) {
        float invalid[] = {-2.0f, 1.0f, value};
        ok = true;
        int fallback = checked_greedy_token(invalid, 3, ok);
        if (ok || fallback < 0 || fallback >= 3) return 6;
    }
}
'''


class LlmGreedyTests(unittest.TestCase):
    def test_device_choice_and_finite_logits(self):
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "greedy"
            subprocess.run(["c++", "-std=c++11", "-Wall", "-Wextra", "-Werror", "-I", str(ROOT / "tools"),
                            "-x", "c++", "-", "-o", str(probe)],
                           input=HARNESS, text=True, check=True, timeout=60)
            subprocess.run([str(probe)], check=True, timeout=60)
