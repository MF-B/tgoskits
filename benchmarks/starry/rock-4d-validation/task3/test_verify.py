"""Exercise the offline verifier as a CLI, mutating only temporary copies."""

from decimal import Decimal
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent


class EvidenceTest(unittest.TestCase):
    def setUp(self):
        sandbox = tempfile.TemporaryDirectory()
        self.addCleanup(sandbox.cleanup)
        self.root = Path(sandbox.name)
        for path in ROOT.iterdir():
            if path.suffix in {".txt", ".csv"} or path.name == "verify.py":
                shutil.copyfile(path, self.root / path.name)

    def verify(self):
        return subprocess.run(
            [sys.executable, "-B", "verify.py"], cwd=self.root, text=True,
            capture_output=True, timeout=10,
        )

    def reject(self, name, pattern, replacement):
        path = self.root / name
        original = path.read_text(encoding="utf-8")
        changed = re.sub(pattern, replacement, original, count=1, flags=re.MULTILINE)
        self.assertNotEqual(original, changed, pattern)
        path.write_text(changed, encoding="utf-8")
        try:
            result = self.verify()
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertNotIn("Traceback", result.stderr)
            self.assertNotIn("matched RPCs", result.stdout)
            self.assertTrue(result.stderr)
        finally:
            path.write_text(original, encoding="utf-8")

    def test_recorded_measurements(self):
        result = self.verify()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("24 matched RPCs", result.stdout)

    def test_reject_unsubstantiated_claims(self):
        for case, field, bad in [
            ("H", "ready_wait_ms", "12001"),
            ("cold1", "success", "0"),
            ("cold2", "calls", "1"),
            ("recovery", "success", "0"),
        ]:
            with self.subTest(case=case):
                self.reject("verify.txt", rf"^({case} .* {field} )\S+", rf"\g<1>{bad}")
        self.reject("verify.txt", r"next_response_s \S+", "next_response_s 0.000")
        self.reject("calls.csv", r"^(A,[^,\n]+,[^,\n]+,)[^,]+,", r"\g<1>0000000000-1,")

    def test_reject_unpaired_calls(self):
        self.reject("client.txt", r"reply ROCK4D/\S+", "reply ROCK4D/wrong")
        self.reject("server.txt", r"REQUEST (\S+) reply ROCK4D/\1",
                    "REQUEST 0000000000-1 reply ROCK4D/0000000000-1")
        self.reject("server.txt", r"^(A .+ REQUEST .+\n)", r"\1\1")
        # Keep timestamps in order, but put this receipt outside its RPC window.
        self.reject("server.txt", r"^A ([0-9.]+) REQUEST (\S+-2) ",
                    lambda m: f"A {Decimal(m[1]) - Decimal('0.100')} REQUEST {m[2]} ")

    def test_reject_missing_discovery_and_cold_boot_data(self):
        self.reject("client.txt", r"^G .* DISCOVERED_MS .+\n", "")
        self.reject("client.txt", r"DISCOVERED_MS \S+", "DISCOVERED_MS 13000")
        self.reject("server.txt", r"^cold1 .*Enter user space.*\n", "")
        self.reject("client.txt", r"^cold2 .* RESPONSE_OK .+\n", "")

    def test_reject_incomplete_or_inconsistent_recovery(self):
        self.reject("link.txt", r"^.+ down r4dds .+\n", "")
        self.reject("link.txt", r"^[0-9.]+ up r4dds ", "1.000 up r4dds ")
        # A plausible but different up time must invalidate the published delay.
        self.reject("link.txt", r"^([0-9.]+) up r4dds ",
                    lambda m: f"{Decimal(m[1]) + Decimal('0.010')} up r4dds ")
        self.reject("link.txt", r"^(r4ddsclient +)\d+", r"\g<1>999999")
        self.reject("link.txt", r"^(r4ddsclient .+ +)\d{4}-", r"\g<1>2001-")
        self.reject("server.txt", r"^(recovery .* REQUEST \S+-7 .* PID )\d+", r"\g<1>99999")
        self.reject("client.txt", r"^(recovery .* RESPONSE_OK \S+-7 .* instance )\S+",
                    r"\g<1>0000000000000000")
        self.reject("client.txt", r"^recovery .* CALL_TIMEOUT .+\n", "")


if __name__ == "__main__":
    unittest.main()
