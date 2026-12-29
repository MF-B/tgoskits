"""Audit the published observations offline. This script never talks to a board."""
import argparse
import hashlib
from pathlib import Path, PurePosixPath
import re
import sys

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT.parent))
from common_checks import require, shared_window_ns, window_ns


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def check(condition, name):
    return require(condition, name)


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


def check_model(root):
    model = root / "mobile.rknn"
    check(not model.is_symlink() and model.is_file() and model.stat().st_size > 0,
          "expected a regular mobile.rknn")
    entries = (root / "inputs.sha256").read_text(encoding="utf-8").splitlines()
    hashes = {}
    for line in entries:
        digest, name = line.split(maxsplit=1)
        check(name not in hashes, f"duplicate input digest: {name}")
        hashes[name] = digest
    for name in ("mobile.rknn", "A.ref", "B.ref"):
        check(name in hashes, f"missing input digest: {name}")
    for name, digest in hashes.items():
        relative = PurePosixPath(name)
        if relative.is_absolute():
            # Firmware/demo inputs live outside the board trial on the host.
            continue
        check(".." not in relative.parts, f"input path escapes trial: {name}")
        target = root.joinpath(*relative.parts)
        check(not target.is_symlink() and target.is_file(), f"missing input file: {name}")
        check(hashlib.sha256(target.read_bytes()).hexdigest() == digest, f"input checksum: {name}")


def workload(root, tag, size):
    lines = (root / f"{tag}.log").read_text(encoding="utf-8").splitlines()
    rows = [tuple(map(int, line.split()[1:])) for line in lines if line.startswith("R ")]
    check(len(rows) > 2 and all(len(r) == 9 for r in rows), f"invalid records {tag}")
    check([r[0] for r in rows] == list(range(-2, len(rows) - 2)), f"frame order {tag}")
    check(all(r[1] <= r[2] < r[3] <= r[4] and r[5] == size and r[6] == 1 and r[7] > 0
              for r in rows), f"reference mismatch {tag}")
    check(all(a[4] <= b[1] for a, b in zip(rows, rows[1:])), f"time order {tag}")
    check(lines[-1] == f"END 0 0 {len(rows) - 2}", f"incomplete {tag}")
    # The initial readback must precede warmup. Only frames 0..N count as load.
    return lines, rows[0][1], rows[2:]


def point(root, name, expected):
    data = (root / f"{name}.opp").read_text(encoding="utf-8").strip()
    operation, rc = {"invalid": ("invalid", -22), "start": ("start", 800000000)}.get(
        name, ("get", 0))
    pattern = r"OPP t=(\d+)\.(\d{9})" + f" op={operation} before={expected} ret={rc} after={expected}"
    match = re.fullmatch(pattern, data)
    check(match, f"invalid {name} readback {data}")
    sec, ns = map(int, match.groups())
    print(name, data)
    return sec * 10**9 + ns


def compare(root):
    """Check separate fixed, dynamic and post-rejection measurements."""
    check((root / "complete").read_text().strip() == "completed fixed and dynamic workloads",
          "incomplete run or failed policy checks")
    check_model(root)
    last = -1
    for phase in ("fixed", "dynamic"):
        if phase == "dynamic":
            activation = point(root, "start", HIGH)
            check(last < activation, "governor enabled before fixed phase ended")
            last = activation
        warmups, starts, stops = [], [], []
        for model, size in (("a", 3588000), ("b", 2002)):
            tag = phase + model
            lines, warmup, rows = workload(root, tag, size)
            n = len(rows)
            warmups.append(warmup)
            starts.append(rows[0][1])
            stops.append(rows[-1][4])
            duration = window_ns(starts[-1], stops[-1], 60 * 10**9, f"short run {tag}")
            samples = [int(line.split()[1]) for line in lines if line.startswith("MEM ")]
            check(samples and samples[-1] >= stops[-1], f"missing final memory sample {tag}")
            p95 = sorted(r[4] - r[1] for r in rows)[(95 * n - 1) // 100]
            print(f"{tag} window_ns=[{starts[-1]},{stops[-1]}] matched={n}/{n} "
                  f"fps={n * 1e9 / duration:.3f} p95_ms={p95 / 1e6:.3f}")

        shared = shared_window_ns(starts, stops)
        check(shared >= 60 * 10**9, f"short shared window {phase}")
        print(f"{phase} common_window_ns=[{max(starts)},{min(stops)}] "
              f"common_duration_ns={shared} min_required_ns={60 * 10**9}")
        idle = LOW if phase == "dynamic" else HIGH
        before = point(root, f"{phase}-before", idle)
        check(last < before <= min(warmups), f"invalid initial sample {phase}")
        for i in range(1, 4):
            stamp = point(root, f"{phase}-{i}", HIGH)
            check(max(starts) <= stamp <= min(stops), f"outside load {phase}-{i}")
            check(stamp > before, f"reused or reordered sample {phase}-{i}")
            before = stamp
        last = point(root, f"{phase}-after", idle)
        check(last >= max(stops), f"premature final sample {phase}")

    invalid = point(root, "invalid", LOW)
    guard = (root / "guard.log").read_text(encoding="utf-8").splitlines()
    check(guard == [f"guard volt ret=-95 readback={LOW}",
                    f"guard uid=65534 freq ret=-1 readback={LOW}"], "guard checks")
    _, warmup, rows = workload(root, "recovery", 3588000)
    check(len(rows) == 30 and last < invalid <= warmup, "post-rejection recovery")
    final = point(root, "recovery-after", LOW)
    check(final >= rows[-1][4], "idle after recovery")
    print("PASS fixed and dynamic readbacks, rejected settings and 30 matching recovery frames")
    return final


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trial", type=Path, nargs="?")
    args = parser.parse_args()
    if args.trial:
        compare(args.trial)
    else:
        dvfs()
