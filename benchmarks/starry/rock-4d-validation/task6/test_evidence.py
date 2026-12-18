"""Replay the archived ROCK 4D runs, including their expected failures."""
import unittest

import verify


class Evidence(unittest.TestCase):
    def capture(self, name, status):
        filename = name + ".txt"
        records = verify.read("evidence/attempts.txt").strip().split("\n\n")
        self.record, = [r for r in records if r.splitlines()[0].endswith(" capture=" + filename)]
        self.assertIn(f"kernel={name[0].upper()} ", self.record)
        self.assertIn(f" exit={status} capture=", self.record)
        return verify.read("evidence/" + filename).splitlines()

    def prefix(self, name, phase, rounds, tail, status=1):
        """Require rejection of the whole capture before checking the completed rounds."""
        lines = self.capture(name, status)
        with self.assertRaises(ValueError):
            verify.audit_capture(lines)
        rows = iter(verify.capture_events(lines))
        if phase:
            self.assertEqual(next(rows), "PHASE " + phase)
        timings = []
        verify.check_rounds(rows, ("base",) + rounds, phase, timings)
        self.assertEqual(list(rows), tail)
        return lines, timings

    def test_completed_phases(self):
        for name, phase, scene in (("a-plug", "plug", "plug"), ("b-live", "live", "recover")):
            with self.subTest(name=name):
                actual, colors = verify.audit_capture(self.capture(name, 0))
                self.assertEqual(actual, phase)
                self.assertEqual(verify.compare(colors[scene], colors[scene + "_ref"]),
                                 "no initial red excess")

    def test_reopens_then_old_node_visible(self):
        self.prefix("a-reopen", None, verify.PHASES["reopen"],
                    ["RUN plug bus=1 old=4", "REMOVE plug old=4 stale=1"])
        self.assertIn("uart TASK6_FAIL old camera still visible", self.record)

    def test_stream_disconnect_timeout(self):
        self.prefix("a-live", "live", (), ["RUN live bus=1 old=10"])
        self.assertIn("after ABSENT camera 1e45:8022", self.record)
        self.assertIn("uart TASK6_FAIL capture or disconnect timeout", self.record)

    def test_missing_reopen_control_frame(self):
        live = self.capture("b-live", 0)
        damaged = [line for line in live if not line.startswith("RGB recover_ref 12 ")]
        self.assertEqual(len(damaged), len(live) - 1)
        with self.assertRaises(ValueError):
            verify.audit_capture(damaged)

    def test_repeated_open_is_not_a_replug_record(self):
        first = self.capture("b-open1", 0)
        second = self.capture("b-open2", 0)
        self.assertNotEqual(first, second)
        with self.assertRaises(ValueError):
            verify.audit_capture(first + second)

    def test_followup_opens_are_independent(self):
        for name, pid, first in (("b-open1", 429, 287), ("b-open2", 445, 285)):
            with self.subTest(name=name):
                lines, _ = self.prefix(name, None, (), [], status=0)
                self.assertEqual(lines[-1], "SMOKE_OK")
                self.assertIn(f"ROUND base 1 9 {pid} 12 -1 -1 {first} -1 -1", lines)


if __name__ == "__main__":
    unittest.main()
