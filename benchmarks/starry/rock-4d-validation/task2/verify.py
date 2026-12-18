"""Audit historical receipts, a TCP comparison, or one four-round daemon run."""
import argparse
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parent
IDLE = "The daemon is not running"
READY = "READY /rock4d_check"
STARTED = "The daemon has been started"
RUNNING = "The daemon is running"
NODE = "/rock4d_check"
STOPPED = "The daemon has been stopped"
COMPLETE = "R4_DAEMON_FOUR_ROUNDS_PASSED"


def check(condition, name):
    if not condition:
        raise ValueError(name)


def historical():
    text = (ROOT / "receipts.txt").read_text(encoding="utf-8")
    sections = text.strip().split("\n\n")
    records = dict(section.split("\n", 1) for section in sections)
    check(len(sections) == 4 and set(records) == {
        "before-probes", "final-probes", "final-daemon", "final-repeat"
    }, "missing or duplicate historical section")
    check("errno=92" in records["before-probes"], "missing historical SO_LINGER failure")
    probes = records["final-probes"].splitlines()
    check(all(line.startswith("PASS: ") for line in probes), "historical TCP failure")
    check("PASS: accepted socket inherits zero linger" in probes, "inheritance")
    check("PASS: closing a listener resets its unaccepted probe" in probes, "queue")
    pair = [STARTED, RUNNING, NODE, STOPPED, IDLE] * 2
    for tag in ("final-daemon", "final-repeat"):
        log = records[tag].splitlines()
        if tag == "final-repeat" and log[:1] == ["success-12"]:
            log = log[1:]
        check(log == [IDLE, READY] + pair + ["R4_DAEMON_TWO_ROUNDS_PASSED", READY], tag)
    print("Historical receipts only: two separate two-round runs, no per-stop exit codes.")


def daemon(text):
    # A serial kernel message may interrupt an application line mid-word.
    text = re.sub(r"\x1b\[37m\[ *\d+\.\d+ [^\n]*\n", "", text)
    text = re.sub(r"\x1b\[[0-9;]*[mn]", "", text)
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    check(lines.count(COMPLETE) == 1, "expected one four-round completion marker")
    done = [line for line in lines if line.startswith("CMD_DONE")]
    if done or "CMD_'DONE'" in text:
        check(done == ["CMD_DONE0"] and lines.index("CMD_DONE0") > lines.index(COMPLETE),
              "serial command did not complete successfully")
    check(not re.search(r"(?i)\b(?:fail|failed|failure|traceback|timeout|error)\b", text),
          "failure reported in daemon log")
    check(lines.count(IDLE) == 5 and lines.count(READY) == 1, "initial or final status")
    check([line for line in lines if line.startswith("round ")] ==
          [f"round {n}" for n in range(1, 5)], "missing, duplicate or reordered round")
    start = lines.index(IDLE)
    check(lines[start + 1:start + 2] == [READY] and start + 2 < len(lines) and
          re.fullmatch(r"node pid=[1-9]\d*", lines[start + 2]), "missing test node startup")
    position = start + 3
    for number in range(1, 5):
        expected = [
            f"round {number}", "ros2 daemon start", STARTED, RUNNING,
            "ros2 node list", NODE, "ros2 daemon stop", STOPPED, "stop_rc=0", IDLE,
        ]
        for wanted in expected:
            got = lines[position] if position < len(lines) else "<end of log>"
            check(got == wanted, f"round {number}: expected {wanted!r}, got {got!r}")
            position += 1
    check(lines[position:position + 1] == [COMPLETE], "missing final marker after round 4")
    outside = lines[:start] + lines[position + 1:]
    markers = ("ros2 ", "The daemon ", "round ", "R4_DAEMON_", "READY ",
               "node pid=", "stop_rc=", NODE)
    check(not any(line.startswith(markers) for line in outside), "extra daemon events")
    print("Daemon log only: four consecutive rounds, /rock4d_check listed, "
          "stop_rc=0 and daemon inactive in every round.")


def tcp(text):
    parts = text.strip().split("\n\n")
    headers = ("[linux fin2]", "[before fin2]", "[trial fin2]")
    check(len(parts) == 4, "TCP comparison needs three sections")
    scenarios = ("four unread bytes before local FIN",
                 "both peers exchanged FIN",
                 "FIN leaves POLLIN without POLLERR",
                 "SO_ERROR is zero after graceful FIN",
                 "four bytes remain readable before EOF",
                 "SHUT_WR dispatches both response fragments before abortive close",
                 "probe reaches the accept queue before listener close",
                 "closing a listener resets its unaccepted probe")
    for i, block in enumerate(parts[1:]):
        lines = block.splitlines()
        check(lines.pop(0) == headers[i], "wrong TCP section")
        observed = [s for s in lines if s.startswith("FIN revents=")]
        check(len(observed) == 1, "expected one FIN result")
        result = re.fullmatch(r"FIN revents=0x([0-9a-f]+) SO_ERROR=(\d+)", observed[0])
        check(result is not None, "missing event flags")
        mask, error = int(result[1], 16), int(result[2])
        check(mask & 1, "missing POLLIN")
        if i == 1:
            check(mask & 8 and error == 104, "missing old POLLERR or ECONNRESET")
            check(lines[-2:] == ["TEST FAILED: 2 checks", "CMD_DONE1"], "old TCP result")
            check("PASS: four bytes remain readable before EOF" in lines, "unread bytes")
        else:
            check(not mask & 8 and error == 0, "false reset on graceful close")
            check(not any("FAIL" in s for s in lines), "TCP test failure")
            for label in scenarios:
                check(lines.count("PASS: " + label) == 1, label)
            if i == 0:
                check(lines[-1] == "TEST PASSED", "Linux exit")
                baseline = [s for s in lines if s.startswith("PASS: ")]
            else:
                check(lines[-2:] == ["TEST PASSED", "CMD_DONE0"], "trial exit")
                check([s for s in lines if s.startswith("PASS: ")] == baseline, "assertion mismatch")
    print("TCP comparison: regression reproduced, all trial assertions match Linux")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--tcp", type=Path, metavar="LOG", help="check a three-way TCP comparison")
    modes.add_argument("--daemon", type=Path, metavar="LOG",
                        help="check one complete invocation, without using historical receipts")
    args = parser.parse_args()
    if args.tcp is not None:
        tcp(args.tcp.read_text(encoding="utf-8-sig"))
    elif args.daemon is None:
        historical()
    else:
        daemon(args.daemon.read_text(encoding="utf-8-sig"))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as exc:
        sys.exit(f"FAIL: {exc}")
