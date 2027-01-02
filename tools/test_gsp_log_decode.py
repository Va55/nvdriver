#!/usr/bin/env python3
"""Host tests for tools/gsp_log_decode.py's LibOS2 record split."""
import contextlib
import io
import os
import struct
import sys
import tempfile
import unittest
import unittest.mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gsp_log_decode as g  # noqa: E402

SITE = 0x600_0000  # a metadata VA (LibOS2 writes it bare)


def ring(cap, qwords):
    """A ring of `cap` slots holding `qwords` from absolute index 0, `put` after the last."""
    slots = [0] * cap
    for i, v in enumerate(qwords):
        slots[i % cap] = v
    return struct.pack(f"<Q{cap}Q", len(qwords), *slots)


class LibOS2Split(unittest.TestCase):
    def test_first_record_of_a_loss_free_ring(self):
        self.assertEqual(g.records(ring(16, [SITE, 1_000])), [(1_000, 0, SITE, [])])
        self.assertEqual(len(g.records(ring(16, [7, SITE, 1_000, SITE + 8, 2_000]))), 2)

    def test_argument_pair_between_real_timestamps_is_ambiguous(self):
        recs = g.records(ring(16, [SITE, 100, SITE + 8, 150, SITE + 16, 200]))
        self.assertEqual([(ts, task) for ts, task, _, _ in recs], [(100, 0xFF), (150, 0xFF), (200, 0xFF)])

    def test_two_records_or_one_with_two_arguments(self):
        recs = g.records(ring(16, [SITE, 100, SITE + 8, 200]))
        self.assertEqual([(ts, task) for ts, task, _, _ in recs], [(100, 0xFF), (200, 0xFF)])

    def test_a_shorter_split_makes_the_chosen_one_uncertain(self):
        recs = g.records(ring(16, [SITE, 100, SITE + 8, 7, SITE + 16, 200]), lost=1)
        self.assertEqual(recs, [(200, 0xFF, SITE + 16, [SITE + 8, 7])])

    def test_the_vote_keeps_the_task_of_a_packed_record(self):
        recs = [(1, 3, SITE, []), (2, 3, SITE, []), (3, 0xFF, SITE, [])]
        self.assertEqual([task for _, task, _, _ in g._vote(recs)], [3, 3, 0])

    def test_a_repeated_argument_count_settles_an_ambiguous_record(self):
        recs = g.records(ring(32, [q for ts in range(100, 600, 100) for q in (SITE, ts)] + [SITE + 8, 600]))
        self.assertEqual([task for _, task, _, _ in recs], [0] * 5 + [0xFF])

    def test_poison_makes_the_first_record_uncertain_when_nothing_is_counted_lost(self):
        # a live ring cut off by a reboot: `lost` is 0 and [SITE, 5] are the arguments of a poisoned record
        poison = g.LOG_LOST_POISON
        self.assertEqual(g.records(ring(16, [SITE, 5, poison, poison, poison, poison])), [(5, 0xFF, SITE, [])])
        self.assertEqual(g.records(ring(16, [SITE, 5])), [(5, 0, SITE, [])])

    def test_lost_qwords_leave_the_start_unknown(self):
        self.assertEqual(g.records(ring(16, [SITE, 1_000]), lost=4), [])

    def test_hour_long_gap_between_records(self):
        hour = 3_600_000_000_000
        recs = g.records(ring(16, [SITE, 1_000, SITE + 8, 1_000 + 2 * hour]))
        self.assertEqual([r[0] for r in recs], [1_000, 1_000 + 2 * hour])

    def test_arguments_that_look_like_a_pair_do_not_end_the_previous_record(self):
        older = [SITE, 1_000, SITE, 2_000]
        recs = g.records(ring(16, older + [SITE + 8, 7, SITE + 16, 3_000]))
        self.assertEqual([(r[0], r[3]) for r in recs], [(1_000, []), (2_000, []), (3_000, [SITE + 8, 7])])

    def test_first_record_with_a_lost_argument_is_dropped(self):
        self.assertEqual([r[0] for r in g.records(ring(16, [g.LOG_LOST_POISON, SITE, 1_000, SITE, 2_000]))], [2_000])


class Capture(unittest.TestCase):
    """The driver copies into a wrapped mirror between the chunks of one read."""

    def capture(self, change, put=None, qwords=None):
        cap, qwords = 64, qwords or [v for ts in range(1, 41) for v in (SITE, ts)]

        def stream(qwords, put=None):
            body = ring(cap, qwords)
            body = body if put is None else struct.pack("<Q", put) + body[8:]
            return b"LOGRM\0\0\0" + struct.pack("<QQ", len(body), 0) + body

        with tempfile.NamedTemporaryFile() as f:
            f.write(stream(qwords))
            f.flush()
            real, reads = g._read_all, []

            def read_all(stream_file, data):
                if change and reads:  # between the two reads
                    with open(f.name, "r+b") as w:
                        w.write(stream(change(qwords), put))
                real(stream_file, data)
                reads.append(data)

            with unittest.mock.patch.object(g, "_read_all", read_all):
                data = g.capture(f.name)
            return data == stream(qwords), [r[0] for _, body, lost in g.rings(data) for r in g.records(body, lost)]

    def test_a_capture_that_does_not_change_is_kept(self):
        self.assertEqual(self.capture(None), (True, list(range(10, 41))))

    def test_slots_refilled_during_the_read_are_lost(self):
        same, got = self.capture(lambda q: q + [SITE, 41, SITE, 42])
        self.assertFalse(same)
        # qwords 16..20 are gone (84 written, 64 slots); 20 and 21 lack a predecessor
        self.assertEqual(got, list(range(12, 41)))
        with unittest.mock.patch.object(g, "LIVE_RING_BYTES", (65 * 8,)):  # 22 more: one record in flight
            self.assertEqual(self.capture(lambda q: q + [SITE, 41, SITE, 42])[1], list(range(23, 41)))

    def test_a_pipe_is_read_once(self):
        r, w = os.pipe()
        body = ring(4, [SITE, 10])
        os.write(w, b"LOGRM\0\0\0" + struct.pack("<QQ", len(body), 0) + body)
        os.close(w)
        try:
            self.assertEqual(g.capture(f"/dev/fd/{r}")[24:], body)
        finally:
            os.close(r)

    def test_nothing_is_kept_when_gsp_rm_booted_again(self):
        # the driver sets `put` to 0 and may leave the slot of the newest record as it was
        self.assertEqual(self.capture(lambda q: q, put=0), (False, []))
        for n in (0, 5, 40, 45):  # `put` below the old one, the same, and past it
            self.assertEqual(self.capture(lambda q: [v for ts in range(n) for v in (SITE, 900 + ts)]), (False, []))


    def test_a_boot_between_two_chunks_of_the_first_read_is_found(self):
        # `put` and the newest timestamp are the new boot's in both reads; the oldest chunk holds the old boot's slots
        new = [v for ts in range(1, 21) for v in (700 + ts, SITE, ts)]
        mixed = [666] + new[1:]
        same, got = self.capture(lambda _: new, qwords=mixed)
        self.assertEqual((same, got), (False, list(range(2, 21))))

    def test_slots_that_a_boot_left_equal_make_no_record(self):
        m2, m5 = 3 << 56 | 2 << 48 | 0x1000, 3 << 56 | 5 << 48 | 0x2000
        for old, new in (([SITE, 5, 7, 10], [SITE, 5, 8, 20]), ([m2, 10, 7, m5, 30], [m2, 10, 8, m5, 40])):
            self.assertEqual(self.capture(lambda _: new, qwords=old), (False, []))

    def test_what_is_left_of_a_marked_packed_record_makes_no_other_record(self):
        m2, m4 = 3 << 56 | 2 << 48 | 0x1000, 3 << 56 | 4 << 48 | 0x2000
        old, new = [m2, 5, m2, 10, m4, 30], [m2, 5, m2, 10, m4 + 8, 40]  # `m2, 10` are the arguments of `m4`
        self.assertEqual(self.capture(lambda _: new, qwords=old), (False, [5]))
        # only the second read has the metadata that says where the record begins
        m5 = 3 << 56 | 5 << 48 | 0x2000
        self.assertEqual(self.capture(lambda _: [m2, 5, 7, m2, 10, m5, 30], qwords=[m2, 5, 7, m2, 10, 0, 30]), (False, [5]))


class CaptureAcrossTeardown(unittest.TestCase):
    """GSP-RM is torn down between the two reads: rings disappear, or a mirror of another size takes their place."""

    @staticmethod
    def stream(*named):
        return b"".join(name.ljust(8, b"\0") + struct.pack("<QQ", len(body), 0) + body for name, body in named)

    def capture(self, first, second):
        with tempfile.NamedTemporaryFile() as f:
            reads = iter((first, second))

            def read_all(_, data):
                got = next(reads)
                if isinstance(got, OSError):
                    raise got
                data += got

            err = io.StringIO()
            with unittest.mock.patch.object(g, "_read_all", read_all), contextlib.redirect_stderr(err):
                return g.capture(f.name), err.getvalue()

    def test_a_ring_is_compared_with_the_ring_of_its_name(self):
        init, rm = ring(8, [SITE, 1, SITE, 2]), ring(64, [SITE, 10, SITE, 20, SITE, 30])
        first = self.stream((b"LOGINIT", init), (b"LOGRM", rm))
        for second in (self.stream((b"LOGRM", rm)), self.stream((b"LOGINIT", ring(32, [SITE, 1, SITE, 2])), (b"LOGRM", rm))):
            got, err = self.capture(first, second)
            self.assertEqual(got, first)
            self.assertIn("LOGINIT: gone or replaced", err)
        # what did change in a ring that is still there is found at its new offset
        got, _ = self.capture(first, self.stream((b"LOGRM", ring(64, [SITE, 11, SITE, 20, SITE, 30]))))
        body = {name: b for name, b, _ in g.rings(got)}
        self.assertEqual(body["LOGINIT"], init)
        self.assertEqual([r[0] for r in g.records(body["LOGRM"])], [30])  # 20 lacks its predecessor

    def test_partial_verification_checks_complete_init_without_firmware(self):
        rm = (b"LOGRM", ring(8, [SITE, 20]))
        first, second = (self.stream((b"LOGINIT", ring(8, [arg, SITE, 10])), rm) for arg in (7, 8))
        stream = unittest.mock.MagicMock()
        stream.__enter__.return_value = stream
        stream.read.side_effect = [first, b"", second[:-len(self.stream(rm))], OSError(19, "gone")]
        out = io.StringIO()
        with unittest.mock.patch.object(g, "open", return_value=stream, create=True), \
                unittest.mock.patch.object(sys, "argv", ["gsp_log_decode.py", "gsp_logs"]), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            g.main()
        self.assertIn("== LOGINIT: 0 records, 1 qwords lost", out.getvalue())
        self.assertIn("== LOGRM: 1 records", out.getvalue())

    def test_marked_slots_are_counted_as_lost(self):
        old = [g.LOG_LOST_POISON, SITE, 1, SITE, 2]
        first, second = (self.stream((b"LOGRM", ring(8, q))) for q in (old, old + [SITE, 3, SITE, 4, 5]))
        ((_, _, lost),) = g.rings(self.capture(first, second)[0])
        self.assertEqual(lost, 1)  # the slot the driver marked is not counted twice

    def test_the_first_read_is_kept_when_the_file_cannot_be_rewound(self):
        first = self.stream((b"LOGRM", ring(64, [SITE, 10, SITE, 20])))
        with tempfile.NamedTemporaryFile() as f:
            f.write(first)
            f.flush()
            raw = open(f.name, "rb", buffering=0)
            gone = unittest.mock.MagicMock(wraps=raw)
            gone.__enter__.return_value = gone
            gone.seek.side_effect = OSError(5, "Input/output error")
            err = io.StringIO()
            with raw, unittest.mock.patch.object(g, "open", lambda *a, **k: gone, create=True), contextlib.redirect_stderr(err):
                self.assertEqual(g.capture(f.name), first)
            self.assertIn("LOGRM: gone or replaced", err.getvalue())

    def test_the_first_read_is_kept_when_there_is_no_second(self):
        first = self.stream((b"LOGRM", ring(64, [SITE, 10, SITE, 20])))
        for second in (OSError(19, "No such device"), b"", first[:40]):
            got, err = self.capture(first, second)
            self.assertEqual(got, first)
            self.assertIn("LOGRM: gone or replaced", err)

    def test_rings_read_before_a_teardown_are_kept(self):
        whole = self.stream((b"LOGINIT", ring(8, [SITE, 1])))
        cut = self.stream((b"LOGRM", ring(8, [SITE, 2])))[:40]
        gone = unittest.mock.MagicMock()
        gone.__enter__.return_value = gone
        # the read fails inside the second ring, and between the two
        for chunks, said in ([whole, cut], "incomplete capture: LOGRM"), ([whole], "read stopped after"):
            with self.subTest(said=said):
                gone.read.side_effect = [*chunks, *[OSError(19, "No such device")] * 2]
                out, err = io.StringIO(), io.StringIO()
                with unittest.mock.patch.object(g, "open", lambda *a, **k: gone, create=True), \
                        unittest.mock.patch.object(sys, "argv", ["gsp_log_decode.py", "gsp_logs", "--fw", ""]), \
                        contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                    self.assertEqual(g.main(), 1)  # incomplete, and said so
                self.assertIn("== LOGINIT: 1 records", out.getvalue())
                self.assertIn(said, err.getvalue())
        gone.read.side_effect = OSError(19, "No such device")  # nothing at all was read
        with unittest.mock.patch.object(g, "open", lambda *a, **k: gone, create=True), self.assertRaises(OSError):
            g.capture("gsp_logs")


class LibOS3Walk(unittest.TestCase):
    def test_slots_refilled_after_put_was_read_end_the_walk(self):
        meta = 3 << 56 | 2 << 48 | 0x1000  # task 3, 2 qwords (no arguments)
        qwords = [v for ts in (10, 20, 30, 40) for v in (meta, ts)]
        data = bytearray(ring(8, qwords))
        struct.pack_into("<QQ", data, 8, meta, 50)  # a newer record lands in the oldest slots mid-capture
        self.assertEqual([r[0] for r in g.records(bytes(data))], [20, 30, 40])


class RefilledBelowPoison(unittest.TestCase):
    def test_a_refilled_record_below_a_poison_gap_ends_the_walk(self):
        poison = g.LOG_LOST_POISON
        for meta, want in ((SITE, [40]), (3 << 56 | 2 << 48 | 0x1000, [30, 40])):
            with self.subTest(meta=hex(meta)):
                # the record at qwords 2-3 was refilled with one newer than those above the gap
                recs = g.records(ring(16, [meta, 10, meta, 99, poison, poison, meta, 30, meta, 40]), lost=2)
                self.assertEqual([r[0] for r in recs], want)


class StreamLayout(unittest.TestCase):
    def test_truncated_ring_is_rejected(self):
        payload = ring(8, [v for ts in (10, 20, 30, 40, 50) for v in (SITE, ts)])
        hdr = b"LOGRM\0\0\0" + struct.pack("<QQ", len(payload), 0)
        truncated = hdr + payload[: 8 + 6 * 8]  # put plus six of eight slots
        with self.assertRaises(g.TruncatedRing):
            list(g.rings(truncated))
        recs = g.records(ring(16, [SITE, 10, SITE, 20]))
        self.assertEqual([r[0] for r in recs], [10, 20])


class LibOS2CaptureRaces(unittest.TestCase):
    def test_refilled_oldest_slots_are_an_overwritten_boundary(self):
        qwords = [v for ts in (10, 20, 30, 40) for v in (SITE, ts)]
        data = bytearray(ring(8, qwords))
        struct.pack_into("<QQ", data, 8, SITE, 50)
        # LibOS2 needs the previous pair; the refilled SITE/50 is newer than timestamp 20, so that record
        # is dropped with the overwritten edge. 30 and 40 still decode.
        self.assertEqual([r[0] for r in g.records(bytes(data))], [30, 40])

    def test_packed_record_with_a_poisoned_timestamp_is_skipped_whole(self):
        # the metadata of the middle record survives; its timestamp and the next record's metadata are lost
        meta = 3 << 56 | 2 << 48 | 0x1000
        poison = g.LOG_LOST_POISON
        recs = g.records(ring(16, [meta, 10, meta, poison, poison, 30]), lost=2)
        self.assertEqual([r[0] for r in recs], [10])

    def test_poison_gap_is_not_read_as_zero_arguments(self):
        poison = g.LOG_LOST_POISON
        recs = g.records(ring(16, [SITE, 5, SITE, 10, poison, poison, SITE, 30]), lost=2)
        self.assertEqual([(r[0], r[3]) for r in recs], [(10, [])])
        self.assertFalse(any(r[0] == 30 for r in recs))

    def test_legitimate_zero_arguments_survive(self):
        recs = g.records(ring(16, [SITE, 10, 0, 0, SITE, 30]))
        self.assertEqual([(r[0], r[3]) for r in recs], [(10, []), (30, [0, 0])])


class LibOS3Poison(unittest.TestCase):
    def packed(self, nargs, site=0x1000):
        return 3 << 56 | nargs << 48 | site

    def test_poison_inside_packed_arguments_is_rejected(self):
        poison = g.LOG_LOST_POISON
        meta = self.packed(4)
        recs = g.records(ring(16, [poison, 7, meta, 30]), lost=1)
        self.assertEqual(recs, [])

    def test_packed_records_below_a_poison_gap_still_decode(self):
        poison = g.LOG_LOST_POISON
        older = self.packed(2)
        newer = self.packed(4)
        recs = g.records(ring(16, [older, 10, poison, 7, newer, 30]), lost=2)
        self.assertEqual([r[0] for r in recs], [10])
        self.assertEqual(recs[0][3], [])

    def test_a_rejected_record_s_arguments_are_no_records(self):
        older = self.packed(2)
        qwords = [older, 10, older, 20, g.LOG_LOST_POISON, self.packed(5), 30]
        self.assertEqual([r[0] for r in g.records(ring(16, qwords), lost=1)], [10])

    def test_poisoned_tail_does_not_hide_packed_records(self):
        poison = g.LOG_LOST_POISON
        meta = self.packed(2)
        recs = g.records(ring(16, [meta, 10, meta, 20, poison, poison]), lost=2)
        self.assertEqual([r[0] for r in recs], [10, 20])

    def test_a_timestamp_is_not_metadata(self):
        # bits 48 to 55 of the timestamp below the gap are a valid record length
        meta, poison = self.packed(2), g.LOG_LOST_POISON
        for ts in (2 << 48, (2 << 48) + 1, 0x1902_1234_5678_9ABC):
            recs = g.records(ring(16, [meta, ts, poison, poison, meta, ts + 1]), lost=2)
            self.assertEqual([r[0] for r in recs], [ts, ts + 1])

    def test_possible_arguments_below_a_gap_are_uncertain(self):
        # `m2, 20` are the arguments of a record whose metadata and timestamp are lost
        m2, poison = self.packed(2), g.LOG_LOST_POISON
        old = [v for ts in range(1, 13) for v in (m2, ts)]
        recs = g.records(ring(64, [*old, m2, 20, poison, poison, m2, 40]), lost=2)
        self.assertEqual([r[0] for r in recs], [*range(1, 13), 20, 40])
        # up to 20 arguments: 20 and the nine records before it, not older ones nor the one above the gap
        self.assertEqual([r[0] for r in recs if r[1] == 0xFF], [*range(4, 13), 20])

    def test_packed_zero_arguments_survive(self):
        meta = self.packed(4)
        recs = g.records(ring(16, [0, 0, meta, 30]))
        self.assertEqual([(r[0], r[3]) for r in recs], [(30, [0, 0])])

    def test_older_gap_does_not_unmark_packed_fragments(self):
        # the walk crosses an older gap and probes [7, 8] last, which would read as LibOS2; the fragments at
        # 10 and 20 are the arguments of a record that lost its metadata, so they stay uncertain
        meta, poison = self.packed(2), g.LOG_LOST_POISON
        qwords = [7, 8, poison, poison, meta, 10, meta, 20, poison, poison, meta, 40]
        recs = g.records(ring(32, qwords), lost=4)
        self.assertEqual([(r[0], r[1]) for r in recs], [(10, 0xFF), (20, 0xFF), (40, 3)])


if __name__ == "__main__":
    unittest.main()
