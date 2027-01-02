"""Exercise the EDU guest's page batch timing with a deterministic clock."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

VM = Path(__file__).resolve().parents[1] / "vm"
sys.path.insert(0, str(VM))
from cc_helper import cc_cmd, run_probe  # noqa: E402


class BatchClockTests(unittest.TestCase):
    def test_elapsed_time_for_eight_mappings(self):
        source = (VM / "rmapi_user_test.c").read_text()
        sample = source[source.index("static int batch_sample("):source.index("static int page_batch_benchmark(")]
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "batch_clock"
            subprocess.run([*cc_cmd(), "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input=FIXTURE.replace("BATCH_SAMPLE", sample), text=True, check=True)
            run_probe(probe, "edu_batch_clock", cwd=tmp)


FIXTURE = r"""
#include <assert.h>
#include <stdint.h>
#include <sys/mman.h>

static uint64_t ticks[16];
static unsigned reads, unmaps;
static uint8_t data[4096] = {1};
#define batch_mode(mode) 0
#define pattern(page) 1
#define mmap(...) data
#define munmap(...) (unmaps++, 0)
static uint64_t batch_ns(void) {
    assert(reads < 16);
    return ticks[reads++];
}

BATCH_SAMPLE

int main(void) {
    uint64_t total;
    for (unsigned i = 0; i < 16; ++i)
        ticks[i] = 100 + i;
    ticks[1] = ticks[0];
    assert(batch_sample(0, 1, 0, &total) == 0);
    assert(total == 7 && reads == 16 && unmaps == 8);

    reads = unmaps = 0;
    data[0] = 0;
    assert(batch_sample(0, 1, 0, &total) == -1 && unmaps == 1);
    data[0] = 1;
    reads = 0;
    ticks[1] = ticks[0] - 1;
    assert(batch_sample(0, 1, 0, &total) == -1);
    reads = 0;
    for (unsigned i = 0; i < 16; ++i)
        ticks[i] = 100;
    assert(batch_sample(0, 1, 0, &total) == -1);
}
"""


if __name__ == "__main__":
    unittest.main()
