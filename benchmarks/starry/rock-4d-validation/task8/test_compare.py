"""Synthetic records exercise the offline checker without accessing an NPU."""
from contextlib import redirect_stdout
import hashlib
from io import StringIO
from pathlib import Path
import tempfile
import unittest

import check_board
import verify


class ReadbackTest(unittest.TestCase):
    def setUp(self):
        home = tempfile.TemporaryDirectory()
        self.addCleanup(home.cleanup)
        self.root = Path(home.name)
        for name, data in (("mobile.rknn", b"model"), ("A.ref", b"reference-a"),
                           ("B.ref", b"reference-b")):
            self.save(name, data.decode())
        self.save("inputs.sha256", "".join(
            f"{hashlib.sha256(data).hexdigest()}  {name}\n"
            for name, data in (("mobile.rknn", b"model"), ("A.ref", b"reference-a"),
                               ("B.ref", b"reference-b"))))
        for phase, idle, start in (("fixed", verify.HIGH, 10), ("dynamic", verify.LOW, 90)):
            self.trace(phase + "a", start, 3588000, 61)
            self.trace(phase + "b", start + 1, 2002, 61)
            self.point(phase + "-before", start - 3, idle)
            for i in range(1, 4):
                self.point(f"{phase}-{i}", start + i * 10, verify.HIGH)
            self.point(phase + "-after", start + 63, idle)
        self.point("start", 75, verify.HIGH, "start", 800000000)
        self.point("invalid", 154, verify.LOW, "invalid", -22)
        self.save("guard.log", "guard volt ret=-95 readback=700000000,775000\n"
                  "guard uid=65534 freq ret=-1 readback=700000000,775000\n")
        self.trace("recovery", 160, 3588000, 30)
        self.point("recovery-after", 191, verify.LOW)
        self.save("complete", "completed fixed and dynamic workloads\n")

    def save(self, name, data):
        (self.root / name).write_text(data, encoding="utf-8")

    def point(self, tag, sec, value, op="get", ret=0):
        self.save(tag + ".opp", f"OPP t={sec}.000000000 op={op} before={value} "
                  f"ret={ret} after={value}\n")

    def trace(self, tag, start, size, n, *, offset_ns=0):
        records = []
        for k in range(-2, n):
            t = (start + k) * 10**9 + offset_ns
            records.append(f"R {k} {t} {t + 1} {t + 2} {t + 10**9} {size} 1 1 1")
        records.extend([f"MEM {(start + n) * 10**9 + offset_ns} 1024 8192", f"END 0 0 {n}"])
        self.save(tag + ".log", "\n".join(records) + "\n")

    def check(self):
        with redirect_stdout(StringIO()):
            verify.compare(self.root)

    def test_valid_capture(self):
        self.check()

    def test_measured_window_floor_is_inclusive_at_sixty_seconds(self):
        self.trace("fixeda", 10, 3588000, 60)
        self.trace("fixedb", 10, 2002, 60)
        self.check()
        path = self.root / "fixeda.log"
        lines = path.read_text(encoding="utf-8").splitlines()
        index = max(i for i, line in enumerate(lines) if line.startswith("R "))
        fields = list(map(int, lines[index].split()[1:]))
        fields[4] -= 1_000_000
        lines[index] = "R " + " ".join(map(str, fields))
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "short run fixeda"):
            self.check()

    def test_start_skew_does_not_lower_the_shared_minimum(self):
        for seconds in (60, 61):
            self.trace("fixeda", 10, 3588000, seconds)
            self.trace("fixedb", 10, 2002, seconds, offset_ns=1_000_000)
            if seconds == 60:
                with self.assertRaisesRegex(ValueError, "short shared window fixed"):
                    self.check()
            else:
                self.check()

    def test_late_memory_sample_cannot_extend_measurement(self):
        self.trace("fixeda", 10, 3588000, 59)
        path = self.root / "fixeda.log"
        self.save(path.name, path.read_text().replace("MEM 69000000000", "MEM 71000000000"))
        with self.assertRaisesRegex(ValueError, "short run"):
            self.check()

    def test_archive_cannot_depend_on_external_model(self):
        model = self.root / "mobile.rknn"
        model.rename(self.root / "external")
        model.symlink_to("external")
        with self.assertRaisesRegex(ValueError, "mobile.rknn"):
            self.check()

    def test_common_window_excludes_partial_frames_and_uses_selected_mask(self):
        def frame(start, end, elapsed):
            return (0, start, start, end, end, 2002, 1, 1, elapsed)

        left = [frame(0, 4000, 4), frame(4000, 8000, 3), frame(8000, 12000, 4)]
        right = [frame(3000, 9000, 2)]
        self.assertEqual(check_board.load_window(left, right, 1), (3000, 9000, [5, 0]))
        self.assertEqual(check_board.load_window(left, right, 2), (3000, 9000, [3, 2]))
        with self.assertRaisesRegex(ValueError, "per-core"):
            check_board.load_window(left, [frame(3000, 9000, 5)], 1)

    def test_cycle_requires_in_run_sample_and_all_successful_submits(self):
        self.trace("single1", 210, 3588000, 60)
        self.point("idle1", 205, verify.LOW)
        self.point("active1", 215, verify.HIGH)
        self.point("final1", 272, verify.LOW)
        body = (self.root / "single1.log").read_text()
        stats = [0] * 29
        for index in (4, 10, 16, 17, 28):
            stats[index] = 60
        stats[11] = 1
        prefix = "META single1 77 A 1 60 run\nSTATS begin" + " 0" * 29 + "\n"
        with redirect_stdout(StringIO()):
            for faults in (0, 1):
                stats[22] = faults
                self.save("single1.log", prefix + "STATS end " + " ".join(map(str, stats)) + "\n" + body)
                if faults:
                    with self.assertRaisesRegex(ValueError, "errors"):
                        check_board.cycle(self.root, 1, 200 * 10**9)
                else:
                    check_board.cycle(self.root, 1, 200 * 10**9)
                    self.point("active1", 208, verify.HIGH)
                    with self.assertRaisesRegex(ValueError, "timing"):
                        check_board.cycle(self.root, 1, 200 * 10**9)
                    self.point("active1", 215, verify.HIGH)
                    self.point("idle1", 209, verify.LOW)
                    with self.assertRaisesRegex(ValueError, "timing"):
                        check_board.cycle(self.root, 1, 200 * 10**9)

    def test_rejects_missing_voltage_headroom_and_inconsistent_load(self):
        saved = check_board.transitions([verify.ROOT / "board-a" / "transitions.txt"])
        self.save("console", "\n".join(saved[:55]))
        with self.assertRaisesRegex(ValueError, "incomplete transition"):
            check_board.transitions([self.root / "console"], with_placement=True)
        for old, new in (("hz=700000000 uv=800000", "hz=700000000 uv=775000"),
                         ("core_busy_ns=[0, 0]", "core_busy_ns=[0, 1]")):
            self.save("console", "\n".join(saved).replace(old, new, 1))
            with self.assertRaises(ValueError):
                check_board.transitions([self.root / "console"])

    def test_transition_order_uses_kernel_timestamps_not_uart_arrival(self):
        saved = check_board.transitions([verify.ROOT / "board-a" / "transitions.txt"])
        reordered = list(saved)
        reordered[1], reordered[2] = reordered[2], reordered[1]
        self.save("console", "\n".join(reordered))
        self.assertEqual(check_board.transitions([self.root / "console"]), saved)
        # Swapping the hardware operations at fixed timestamps is unsafe.
        for i, j in ((1, 2), (2, 1)):
            reordered[i] = saved[i].split("]", 1)[0] + "]" + saved[j].split("]", 1)[1]
        self.save("console", "\n".join(reordered))
        with self.assertRaisesRegex(ValueError, "unsafe or incomplete transition"):
            check_board.transitions([self.root / "console"])

    def test_corruption_is_rejected(self):
        cases = [
            ("mobile.rknn", "model", "other"),
            ("start.opp", "75.", "73."),  # not after fixed-after
            ("start.opp", "75.", "88."),  # after dynamic-before
            ("start.opp", "ret=800000000", "ret=0"),
            ("fixed-before.opp", "7.", "9."),  # warmup has already started
            ("invalid.opp", "154.", "159."),  # recovery warmup
            ("fixedb.log", "R 0 11000000000 ", "R 0 11000000001 "),  # overlap just short
            ("dynamic-2.opp", "110.", "100."),  # duplicate
            ("fixed-1.opp", "20.", "10."),  # outside model B
            ("dynamic-after.opp", "153.", "150."),  # before model B finished
            ("dynamic-3.opp", "800000000,800000", "700000000,775000"),
            ("fixedb.log", "END 0 0 61", "END 1 0 61"),
            ("invalid.opp", "ret=-22", "ret=0"),
            ("guard.log", "freq ret=-1", "freq ret=0"),
            ("recovery.log", "3588000 1 1 1", "3588000 0 1 1"),
            ("recovery-after.opp", "191.", "155."),
        ]
        for name, old, new in cases:
            with self.subTest(name=name):
                saved = (self.root / name).read_text(encoding="utf-8")
                self.assertIn(old, saved)
                self.save(name, saved.replace(old, new))
                try:
                    with self.assertRaises(ValueError):
                        self.check()
                finally:
                    self.save(name, saved)


if __name__ == "__main__":
    unittest.main()
