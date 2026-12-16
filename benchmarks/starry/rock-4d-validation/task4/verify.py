"""Audit the published observations offline. This script never talks to a board."""
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parent


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def check(condition, name):
    if not condition:
        raise ValueError(name)


def abi():
    records = dict(s.split("\n", 1) for s in read("receipts.txt").strip().split("\n\n"))
    check("file owner can unlink its own sticky entry" in records["final-probes"], "sticky")
    for tag, delta in (("final-shm", 0), ("final-udp", 1908388)):
        log = records[tag]
        check("1777 /dev/shm" in log and "image-rc=0" in log, tag)
        for role in ("listener", "talker"):
            check(f"role={role} uid=65534" in log, tag)
        check(re.findall(r"RX verified frame=(\d+) bytes=230400", log) == list("12345678"), tag)
        counters = [list(map(int, line.split()[1:])) for line in log.splitlines()
                    if line.strip().startswith("lo:")]
        check(len(counters) == 2 and all(counters[1][k] - counters[0][k] == delta
                                          for k in (0, 8)), f"{tag} loopback")
    print("PASS task 4: checked archived results")


if __name__ == "__main__":
    abi()
