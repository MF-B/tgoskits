"""Command-line-level regressions for boot/stage binding without hardware."""
from pathlib import Path
import re
import sys
import tempfile
import unittest


HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parent))
import check_board
import make_run_record
from common_checks import kernel_timestamp_ns


BOOT = "BOOT_MARKER"
STAGES = [("compare", "PR65_COMPARE_RC="), ("cycle", "PR65_CYCLE_RC="),
          ("placement", "PR65_PLACEMENT_RC=")]


def capture(records):
    return "\n".join([BOOT, *records[:25], "PR65_COMPARE_RC=0", *records[25:55],
                      "PR65_CYCLE_RC=0", *records[55:75], "PR65_PLACEMENT_RC=0"]) + "\n"


def shift_time(line, extra_ns):
    match = re.match(r"\[\s*(\d+)\.(\d+)(\s.*)$", line)
    assert match
    ns = int(match.group(1)) * 10**9 + int(match.group(2).ljust(9, "0")[:9]) + extra_ns
    return f"[{ns // 10**9}.{ns % 10**9:09d}{match.group(3)}"


class BoundTransitionTest(unittest.TestCase):
    def setUp(self):
        text = (HERE / "board-a" / "transitions.txt").read_text(encoding="utf-8").splitlines()
        self.records = [line for line in text if "rknpu load " in line or "rknpu opp " in line]
        self.assertEqual(len(self.records), 75)
        self.console = capture(self.records)
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "console.txt"
            path.write_text(self.console, encoding="utf-8")
            self.record = make_run_record.make_record([path], BOOT, STAGES)
        self.manifest = {"run": self.record}

    def test_bound_capture_reports_counts_and_passes(self):
        self.assertEqual([stage["transition_count"] for stage in self.record["stages"]],
                         [5, 6, 4])
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "console.txt"
            path.write_text(self.console, encoding="utf-8")
            events = check_board.transitions([path], with_placement=True, manifest=self.manifest)
        self.assertEqual(len(events), 75)

    def test_split_file_swap_is_caught_by_global_kernel_timestamp_order(self):
        chosen = None
        for index in range(1, 74):
            if index // 5 == (index + 1) // 5:
                before = kernel_timestamp_ns(self.records[index])
                after = kernel_timestamp_ns(self.records[index + 1])
                if before < after:
                    chosen = (index, before, after)
        self.assertIsNotNone(chosen)
        index, _, _ = chosen
        changed = list(self.records)
        changed[index] = re.sub(r"^\[\s*\d+\.\d+", lambda _: f"[{chosen[2] // 10**9}."
                               f"{chosen[2] % 10**9:09d}", changed[index], count=1)
        changed[index + 1] = re.sub(r"^\[\s*\d+\.\d+", lambda _: f"[{chosen[1] // 10**9}."
                                    f"{chosen[1] % 10**9:09d}", changed[index + 1], count=1)
        text = capture(changed)
        # Split exactly between the two swapped records.  Each file alone is
        # monotonic; only checking them as one ordered console catches it.
        split = text.index("\n", text.index(changed[index])) + 1
        with tempfile.TemporaryDirectory() as temp:
            first = Path(temp) / "first.txt"
            second = Path(temp) / "second.txt"
            first.write_text(text[:split], encoding="utf-8")
            second.write_text(text[split:], encoding="utf-8")
            with self.assertRaises(ValueError):
                check_board.transitions([first, second], with_placement=True,
                                        manifest=self.manifest)

    def test_other_boot_events_with_large_timestamps_fail_stage_window(self):
        changed = list(self.records)
        for index in range(55, 75):
            changed[index] = shift_time(changed[index], 10 * 60 * 10**9)
        text = capture(changed)
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "mixed.txt"
            path.write_text(text, encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "outside stage time range placement"):
                check_board.transitions([path], with_placement=True, manifest=self.manifest)

    def test_missing_done_marker_or_wrong_exit_code_fails_record_or_acceptance(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "bad.txt"
            path.write_text(self.console.replace("PR65_PLACEMENT_RC=0", "PR65_PLACEMENT_RC=1"),
                            encoding="utf-8")
            record = make_run_record.make_record([path], BOOT, STAGES)
            self.assertEqual(record["stages"][2]["exit_code"], 1)
            path.write_text(self.console.replace("PR65_PLACEMENT_RC=0", "PR65_DONE"), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "marker must occur exactly once"):
                make_run_record.make_record([path], BOOT, STAGES)


if __name__ == "__main__":
    unittest.main()
