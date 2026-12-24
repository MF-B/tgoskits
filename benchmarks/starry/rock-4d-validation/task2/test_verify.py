"""Exercise the actual comparison and the per-round stop requirements."""
from pathlib import Path
import unittest

from verify import daemon, tcp


ROOT = Path(__file__).resolve().parent


class EvidenceTests(unittest.TestCase):
    def test_four_distinct_rounds(self):
        text = (ROOT / "preview-daemon.txt").read_text(encoding="utf-8")
        daemon(text)
        for old, replacement in [
            ("round 2", "round 3"),
            ("ros2 node list\n/rock4d_check", "ros2 node list\n/wrong"),
            ("stop_rc=0", "stop_rc=124"),
            ("The daemon has been stopped\n", ""),
            ("The daemon is not running\nround 3", "round 3"),
            ("CMD_DONE0", "CMD_DONE1"),
            ("R4_DAEMON_FOUR_ROUNDS_PASSED", "TIMEOUT"),
        ]:
            with self.subTest(old=old), self.assertRaises(ValueError):
                daemon(text.replace(old, replacement, 1))

    def test_poll_status_and_contents(self):
        text = (ROOT / "review.txt").read_text(encoding="utf-8")
        tcp(text)
        prefix, trial = text.split("[trial fin2]")
        for old, replacement in [
            ("revents=0x1 ", "revents=0x9 "),
            ("SO_ERROR=0", "SO_ERROR=104"),
            ("four bytes remain readable", "only three bytes"),
            ("resets its unaccepted probe", "returns EOF"),
            ("dispatches both response fragments", "first fragment only"),
            ("CMD_DONE0", "CMD_DONE124"),
        ]:
            with self.subTest(old=old), self.assertRaises(ValueError):
                tcp(prefix + "[trial fin2]" + trial.replace(old, replacement, 1))


if __name__ == "__main__":
    unittest.main()
