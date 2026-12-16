"""Extract probe output from serial captures and host-timestamped client logs."""

import argparse
from pathlib import Path
import re

from verify import CASES, COLD, audit, check, lines


def server(source, case):
    if case in COLD:
        raw = (source / f"{case}.boot").read_bytes()
        for line in re.sub(rb"\x1b\[[0-9;]*m", b"", raw).splitlines():
            if re.search(rb"U-Boot SPL board init|reading starryos.bin|Starting kernel|Enter user space", line):
                yield line.decode()
    raw = (source / f"{case}.board").read_bytes()
    # The serial console can interleave kernel lines even inside an RPC ID.
    raw = re.sub(rb"\x1b\[37m\[ *\d+\.\d+ [^\n]*\n", b"", raw)
    profile, marker, after = raw.partition(b"</profiles>")
    probe, end, tail = after.partition(b"Inter-|")
    check(marker and end and b"CMD_DONE0" in tail, f"{case}: incomplete serial capture")
    mode = CASES[case].split()[1]
    check((b"<interfaceWhiteList>" in profile) == (mode in {"bound", "peers"}),
          f"{case}: incorrect interface selection")
    check((b"<initialPeersList>" in profile) == (mode in {"peers", "autopeer"}),
          f"{case}: incorrect peer selection")
    yield from probe.decode().strip().splitlines()


def client(source, case):
    nic = (source / f"{case}.nic").read_bytes()
    expected = b"macvlan mode bridge" if CASES[case].startswith("macvlan") else b"tun type tap"
    check(expected in nic and b"169.254.63.129/16" in nic, f"{case}: wrong network mode")
    wire = lines(source, f"{case}.wire")
    for direction in ("BOARD_TO_LINUX", "LINUX_TO_BOARD"):
        check(any(f" {direction} " in line for line in wire), f"{case}: no {direction}")
    selected = [line for line in wire if line.split()[1] not in
                ("BOARD_TO_LINUX", "LINUX_TO_BOARD", "SRC_REMAP")]
    output = [line.split(" ", 1)[1] for line in selected[1:-1]]
    check(output == lines(source, f"{case}.client"), f"{case}: wire/client mismatch")
    return selected


def archive(source, cold, output):
    output.mkdir()
    for name, extract in (("server.txt", server), ("client.txt", client)):
        with (output / name).open("x", encoding="utf-8") as file:
            for case in CASES:
                for line in extract(cold if case in COLD else source, case):
                    print(case, line, file=file)
    with (output / "link.txt").open("x", encoding="utf-8") as file:
        for line in lines(source, "recovery.event"):
            if re.match(r"^(?:\d+\.\d+ \w+ r4dds |r4ddsclient )", line):
                print(line.rstrip(), file=file)
    matrix, summary = audit(output)
    for name, rows in (("calls.csv", matrix), ("verify.txt", summary)):
        (output / name).write_text("\n".join(rows) + "\n", encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="matrix and recovery log directory")
    parser.add_argument("cold", type=Path, help="cold boot log directory")
    parser.add_argument("output", type=Path, help="new archive directory")
    args = parser.parse_args()
    archive(args.source, args.cold, args.output)
