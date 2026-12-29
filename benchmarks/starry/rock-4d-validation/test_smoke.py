"""Exercise the board smoke shell against fake assets without an NPU."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import tomllib
import unittest


HERE = Path(__file__).resolve().parent
TOML = (HERE.parents[2] / "test-suit" / "starryos" / "board-rock-4d"
        / "regression-smoke" / "board-rock-4d.toml")


class SmokePolicyTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = Path(self.temp.name) / "assets"
        root.mkdir()
        bench = root / "bench"
        bench.write_text(
            "#!/bin/sh\n"
            "if [ \"$6\" = ref ]; then : > A.ref; fi\n"
            "echo 'END 0 0 1'\n", encoding="utf-8")
        opp = root / "opp"
        opp.write_text(
            "#!/bin/sh\n"
            "if [ \"$1\" = start ]; then\n"
            "  echo 'OPP t=1.000000000 op=start before=800000000,800000 ret=800000000 after=800000000,800000'\n"
            "elif [ \"${FAKE_OPP_STUCK:-0}\" = 1 ]; then\n"
            "  echo 'OPP t=2.000000000 op=get before=800000000,800000 ret=0 after=800000000,800000'\n"
            "else\n"
            "  echo 'OPP t=2.000000000 op=get before=700000000,775000 ret=0 after=700000000,775000'\n"
            "fi\n", encoding="utf-8")
        (root / "mobile.rknn").write_bytes(b"fake model")
        for path in (bench, opp):
            path.chmod(path.stat().st_mode | 0o111)
        data = tomllib.loads(TOML.read_text(encoding="utf-8"))
        self.shell = data["shell_check_steps"][0]["shell_cmd"]
        self.shell = re.sub(r"(?m)^smoke_seconds=\d+$", "smoke_seconds=1", self.shell)
        self.env = dict(os.environ)
        self.env["ROCK4D_VALIDATION_ROOT"] = str(root)

    def run_smoke(self, **extra):
        env = dict(self.env)
        env.update(extra)
        return subprocess.run(["/bin/sh", "-c", self.shell], env=env,
                              capture_output=True, text=True, timeout=30)

    def test_honest_idle_readbacks_pass(self):
        result = self.run_smoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("STARRY_ROCK4D_REGRESSION_SMOKE_OK seconds=1 "
                      "fixed_count=1 dynamic_count=1", result.stdout)
        self.assertIn("idle_before:1,idle_after:1,ok:1", result.stdout)

    def test_stuck_high_readbacks_with_zero_exit_are_rejected(self):
        result = self.run_smoke(FAKE_OPP_STUCK="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("STARRY_ROCK4D_REGRESSION_SMOKE_FAILED", result.stdout)
        self.assertNotIn("STARRY_ROCK4D_REGRESSION_SMOKE_OK", result.stdout)
        self.assertIn("idle_before:0,idle_after:0,ok:0", result.stdout)


if __name__ == "__main__":
    unittest.main()
