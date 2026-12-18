"""Audit the published observations offline. This script never talks to a board."""
import argparse
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parent


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def check(condition, name):
    if not condition:
        raise ValueError(name)


def frames(tag, n):
    data = read(tag + ".txt")
    records = [list(map(int, l.split()[1:])) for l in data.splitlines() if l.startswith("R ")]
    rows = [r for r in records if r[0] >= 0]
    check([r[0] for r in rows] == list(range(n)), f"frame order {tag}")
    check(all(r[6] == 1 and r[1] <= r[2] < r[3] <= r[4] for r in rows), tag)
    check("END fail=0 mismatch=0" in data and "retry=0" in data, tag)
    return rows


def dvfs():
    frames("base", 30)
    check(read("base-state.txt").count("ret=0 after=800000000,800000") == 3,
          "fixed OPP readbacks")
    frames("mixa", 40)
    frames("mixb", 800)
    trace = read("transitions.txt")
    invalid = "op=invalid before=700000000,775000 ret=-22 after=700000000,775000"
    check(trace.count(invalid) == 2, "invalid OPP")
    order = ["write rail uv=800000 selector=48", "readback hz=700000000 uv=800000",
             "write clock hz=800000000", "readback hz=800000000 uv=800000",
             "write clock hz=700000000", "readback hz=700000000 uv=800000",
             "write rail uv=775000 selector=44", "readback hz=700000000 uv=775000"]
    sections = trace.split("RUN ")[1:]
    expected = [f"{group} {task}" for group in ("initial", "repeat")
                for task in ("loop1", "loop2", "loop3", "recovery")]
    check([s.splitlines()[0] for s in sections] == expected, "OPP run order")
    for run in sections:
        title = run.splitlines()[0]
        check(re.findall(r"rknpu opp (.*)", run) == order, title)
        check(re.findall(r"op=get .*ret=0 after=([\d,]+)", run) ==
              ["700000000,775000", "800000000,800000", "700000000,775000"], title)
        frames(title.replace(" ", "/"), 30)
    print("Historical serial-device logs: 8 transitions, 240/240 equal frames, 2 rejected invalid settings, 840 regression frames")


LOW = "700000000,775000"
HIGH = "800000000,800000"


def workload(root, tag, size):
    lines = (root / f"{tag}.log").read_text(encoding="utf-8").splitlines()
    rows = [tuple(map(int, line.split()[1:])) for line in lines if line.startswith("R ")]
    check(len(rows) > 2 and all(len(r) == 9 for r in rows), f"invalid records {tag}")
    check([r[0] for r in rows] == list(range(-2, len(rows) - 2)), f"frame order {tag}")
    check(all(r[1] <= r[2] < r[3] <= r[4] and r[5] == size and r[6] == 1 and r[7] > 0
              for r in rows), f"reference mismatch {tag}")
    check(all(a[4] <= b[1] for a, b in zip(rows, rows[1:])), f"time order {tag}")
    check(lines[-1] == f"END 0 0 {len(rows) - 2}", f"incomplete {tag}")
    return lines, rows[2:]


def point(root, name, expected, invalid=False):
    data = (root / f"{name}.opp").read_text(encoding="utf-8").strip()
    operation, rc = ("invalid", -22) if invalid else ("get", 0)
    pattern = r"OPP t=(\d+)\.(\d{9})" + f" op={operation} before={expected} ret={rc} after={expected}"
    match = re.fullmatch(pattern, data)
    check(match, f"invalid {name} readback {data}")
    sec, ns = map(int, match.groups())
    print(name, data)
    return sec * 10**9 + ns


def compare(root):
    """Check separate fixed, dynamic and post-rejection measurements."""
    check((root / "complete").is_file(), "incomplete run or failed policy checks")
    last = -1
    for phase in ("fixed", "dynamic"):
        starts, stops = [], []
        for model, size in (("a", 3588000), ("b", 2002)):
            tag = phase + model
            lines, rows = workload(root, tag, size)
            n = len(rows)
            starts.append(rows[0][1])
            stops.append(rows[-1][4])
            duration = stops[-1] - starts[-1]
            samples = [int(line.split()[1]) for line in lines if line.startswith("MEM ")]
            check(duration > 0 and samples and samples[-1] - starts[-1] >= 60 * 10**9,
                  f"short run {tag}")
            p95 = sorted(r[4] - r[1] for r in rows)[(95 * n - 1) // 100]
            print(f"{tag} matched={n}/{n} fps={n * 1e9 / duration:.3f} p95_ms={p95 / 1e6:.3f}")

        idle = LOW if phase == "dynamic" else HIGH
        before = point(root, f"{phase}-before", idle)
        check(last < before <= min(starts), f"invalid initial sample {phase}")
        for i in range(1, 4):
            stamp = point(root, f"{phase}-{i}", HIGH)
            check(max(starts) <= stamp <= min(stops), f"outside load {phase}-{i}")
            check(stamp > before, f"reused or reordered sample {phase}-{i}")
            before = stamp
        last = point(root, f"{phase}-after", idle)
        check(last >= max(stops), f"premature final sample {phase}")

    invalid = point(root, "invalid", LOW, invalid=True)
    guard = (root / "guard.log").read_text(encoding="utf-8").splitlines()
    check(guard == [f"guard volt ret=-95 readback={LOW}",
                    f"guard uid=65534 freq ret=-1 readback={LOW}"], "guard checks")
    _, rows = workload(root, "recovery", 3588000)
    check(len(rows) == 30 and last < invalid <= rows[0][1], "post-rejection recovery")
    check(point(root, "recovery-after", LOW) >= rows[-1][4], "idle after recovery")
    print("PASS fixed and dynamic readbacks, rejected settings and 30 matching recovery frames")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trial", type=Path, nargs="?")
    args = parser.parse_args()
    if args.trial:
        compare(args.trial)
    else:
        dvfs()
