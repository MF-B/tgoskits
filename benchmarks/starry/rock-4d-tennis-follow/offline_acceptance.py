from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parent / "aim"
STEPS = (
    ("controller", "check.py"),
    ("approach", "approach.py"),
    ("turns", "turns.py"),
)

def main():
    for name, script in STEPS:
        result = subprocess.run(
            [sys.executable, "-B", script],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        print(f"== {name} ==")
        if result.stdout:
            print(result.stdout, end="" if result.stdout.endswith("\n") else "\n")
        if result.stderr:
            print(result.stderr, file=sys.stderr, end="" if result.stderr.endswith("\n") else "\n")
        if result.returncode:
            print(f"TASK5_OFFLINE_FAILED step={name} rc={result.returncode}", file=sys.stderr)
            return result.returncode
    print("TASK5_OFFLINE_PASSED steps=3 usb=0 wheels=0")
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
