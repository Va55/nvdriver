import hashlib
import io
from pathlib import Path
import sys
import tarfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import check_gv100_vf_capture as capture


PIN = "SS_PINNED p_ss=1 va=2 off=0x10600 sz=0x10 dir=0"
LOAD = "unit=0x13 func=0x02 flags=0x00 sz=0x14 cls=0x01 cmd=0x00 rm=0x0 flcn=0x00 pre=0100000000000000"
STATUS = "unit=0x0d func=0x00 flags=0x00 sz=0x14 cls=0x05 cmd=0x01 rm=0x0 flcn=0x00 pre=0501000000000000"
UNLOAD = LOAD.replace("cls=0x01", "cls=0x00").replace("pre=01", "pre=00")
SYNC = "SS_SYNC seq=30 off=0xb8c50 sz=0x50110 dir=1"


def session(*requests, sync=False):
    lines = [PIN]
    for seq, rpc in enumerate(requests, start=1):
        lines.append(f"RPC seq={seq} {rpc}")
        if sync and rpc == STATUS:
            lines.append(SYNC)
    return "\n".join(lines) + "\n"


class CaptureTests(unittest.TestCase):
    def test_first_session_status_and_optional_sync(self):
        absent = session(LOAD, STATUS, UNLOAD)
        synced = session(LOAD, STATUS, UNLOAD, sync=True)
        delayed = synced.replace(SYNC, f"SS_SYNC seq=29 off=0x10600 sz=0x10 dir=1\n{SYNC}")
        cases = (
            ("absent", absent, False),
            ("adjacent", synced, True),
            ("delayed", delayed, False),
            ("offset", synced.replace("off=0xb8c50", "off=0xb8c54"), False),
            ("size", synced.replace("sz=0x50110", "sz=0x5010c"), False),
            ("direction", synced.replace("dir=1", "dir=0"), False),
        )
        for case, first, sync in cases:
            with self.subTest(case=case):
                # A later generation is present and must not contribute.
                full = first + synced
                self.assertEqual(
                    capture.first_session_readback(full, first),
                    ({"load": 1, "status": 2, "unload": 3}, sync),
                )

    def test_later_session_cannot_complete_a_truncated_first_session(self):
        later = session(LOAD, STATUS, UNLOAD, sync=True)
        for requests in ((LOAD,), (LOAD, STATUS)):
            with self.subTest(request_count=len(requests)):
                first = session(*requests)
                with self.assertRaisesRegex(ValueError, "in that order"):
                    capture.first_session_readback(first + later, first)

    def test_independent_rpc_completion_can_reorder(self):
        trace = session(LOAD, STATUS, UNLOAD).splitlines()
        other = LOAD.replace("unit=0x13", "unit=0x18")
        trace[1:1] = [f"RPC seq=5 {other}", f"RPC seq=4 {other}"]
        trace = "\n".join(trace)
        self.assertEqual(capture.first_session_readback(trace, trace)[0]["status"], 2)
        duplicate = trace.replace("seq=5", "seq=4")
        with self.assertRaisesRegex(ValueError, "duplicate"):
            capture.first_session_readback(duplicate, duplicate)
        gap = trace.replace("seq=5", "seq=6")
        with self.assertRaisesRegex(ValueError, "sequence has a gap"):
            capture.first_session_readback(gap, gap)
        misordered = trace.replace("seq=1", "seq=2").replace(f"seq=2 {STATUS}", f"seq=1 {STATUS}")
        with self.assertRaisesRegex(ValueError, "in that order"):
            capture.first_session_readback(misordered, misordered)

    def test_rejects_incomplete_or_ambiguous_readback(self):
        first = session(LOAD, STATUS, UNLOAD)
        cases = (
            (first, session(LOAD, STATUS, UNLOAD, sync=True), "prefix"),
            (first + first, first + first, "one surface pin"),
            (first.replace(PIN + "\n", ""), first.replace(PIN + "\n", ""), "one surface pin"),
        )
        for full, trace, error in cases:
            with self.subTest(error=error), self.assertRaisesRegex(ValueError, error):
                capture.first_session_readback(full, trace)

        bad_sessions = (
            ((LOAD, UNLOAD, STATUS), "in that order"),
            ((LOAD, UNLOAD), "in that order"),
            ((LOAD, STATUS, STATUS, UNLOAD), "in that order"),
            ((LOAD, STATUS.replace("rm=0x0", "rm=0x65"), UNLOAD), "invalid or unsuccessful"),
            ((LOAD, STATUS.replace("flcn=0x00", "flcn=0x04"), UNLOAD), "invalid or unsuccessful"),
        )
        for requests, error in bad_sessions:
            with self.subTest(requests=requests):
                trace = session(*requests)
                with self.assertRaisesRegex(ValueError, error):
                    capture.first_session_readback(trace, trace)

    def test_archive_digest_and_post_init_probe_record(self):
        first = session(LOAD, STATUS, UNLOAD)
        opened = "OPENED /dev/nvidia0 (rm_init_adapter complete)\n"
        saved = f"PROC_SAVED src=/proc/nv_pmu_obs_ss dst=/tmp/cap/{capture.SNAPSHOT} bytes=2\n"
        for probe in (opened + saved, saved + opened):
            raw = io.BytesIO()
            members = {
                "pmu_obs.log": first, "pmu_obs_gen1.log": first,
                "nvidia_version.txt": "580.178.04", "rm_probe.log": probe,
                capture.SNAPSHOT: "VF",
            }
            with tarfile.open(fileobj=raw, mode="w:gz") as archive:
                for name, value in members.items():
                    data = value.encode()
                    member = tarfile.TarInfo("./" + name)
                    member.size = len(data)
                    archive.addfile(member, io.BytesIO(data))
            data = raw.getvalue()
            digest = hashlib.sha256(data).hexdigest()
            with self.assertRaisesRegex(ValueError, "SHA-256"):
                capture.read_capture(data, "0" * 64)
            if probe.startswith(opened):
                self.assertEqual(capture.read_capture(data, digest)[0], b"VF")
            else:
                with self.assertRaisesRegex(ValueError, "after adapter open"):
                    capture.read_capture(data, digest)


if __name__ == "__main__":
    unittest.main()
