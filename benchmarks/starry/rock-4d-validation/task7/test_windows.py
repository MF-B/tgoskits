"""Measured-frame window regressions for task7 host verification."""
import contextlib
import io
from pathlib import Path
import tempfile
import unittest

from verify import inspect, report_pair_windows


def write_soak(root, tag, first, last, target=60):
    rows = []
    for k, start, end in ((-2, first - 3_000_000_000, first - 2_000_000_000),
                          (-1, first - 2_000_000_000, first - 1_000_000_000),
                          (0, first, last)):
        rows.append(f"R {k} {start} {start + 1} {start + 2} {end} 3588000 1 1 1")
    memory = [first - 1_000_000_000]
    tick = first
    while tick < last:
        memory.append(tick)
        tick += 10_000_000_000
    memory.append(last + 1_000_000_000)
    end = [0] * 29
    for index in (4, 10, 16, 17, 28):
        end[index] = 1
    end[11] = 1
    lines = [f"META {tag} 99 A 1 {target} soak", "STATS begin " + " ".join(["0"] * 29),
             *rows, *[f"MEM {stamp} 1024 8192" for stamp in memory],
             "STATS end " + " ".join(map(str, end)), "END 0 0 1"]
    (root / f"{tag}.log").write_text("\n".join(lines) + "\n", encoding="utf-8")


class MeasuredWindows(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def inspect(self, tag, first, last):
        with contextlib.redirect_stdout(io.StringIO()):
            return inspect(self.root, tag, "A", 1, 60, "soak")

    def test_memory_padding_cannot_extend_measured_window(self):
        first = 10_000_000_000
        write_soak(self.root, "short", first, first + 59_999_000_000)
        with self.assertRaisesRegex(ValueError, "short soak"):
            self.inspect("short", first, first + 59_999_000_000)
        write_soak(self.root, "exact", first, first + 60_000_000_000)
        _, _, _, window = self.inspect("exact", first, first + 60_000_000_000)
        self.assertEqual(window[1] - window[0], 60_000_000_000)

    def test_pair_intersection_uses_measured_frame_windows(self):
        first, second = 10_000_000_000, 10_001_000_000
        with contextlib.redirect_stdout(io.StringIO()) as output:
            with self.assertRaisesRegex(ValueError, "short shared soak"):
                report_pair_windows("soak", (first, first + 60_000_000_000),
                                    (second, second + 60_000_000_000), 60)
        self.assertIn("window_a_ns", output.getvalue())
        self.assertIn("common_duration_ns=59999000000", output.getvalue())
        with contextlib.redirect_stdout(io.StringIO()):
            common = report_pair_windows("soak", (first, first + 61_000_000_000),
                                         (second, second + 61_000_000_000), 60)
        self.assertEqual(common, 60_999_000_000)

    def test_soak_request_margin_is_accepted_but_measured_window_is_the_gate(self):
        first = 10_000_000_000
        write_soak(self.root, "margin", first, first + 60_000_000_000, target=65)
        _, _, _, window = self.inspect("margin", first, first + 60_000_000_000)
        self.assertEqual(window[1] - window[0], 60_000_000_000)
        write_soak(self.root, "underrequest", first, first + 60_000_000_000, target=59)
        with self.assertRaisesRegex(ValueError, "short soak request"):
            self.inspect("underrequest", first, first + 60_000_000_000)


if __name__ == "__main__":
    unittest.main()
