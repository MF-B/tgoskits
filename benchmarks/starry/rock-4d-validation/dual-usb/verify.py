"""Audit the published observations offline. This script never talks to a board."""
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parent


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def check(condition, name):
    if not condition:
        raise ValueError(name)


def dual_usb():
    log = read("receipts.txt")
    for dev in ("1e45:8022 High", "1a40:0101 High", "303a:1001 Full"):
        check(dev in log, dev)
    repeat, reopen = log.split("[usb3-reopen /")
    for section, commands, opens in ((repeat, 6, 1), (reopen, 10, 10)):
        check(section.count("CDC data=1 tx=01 rx=81") == opens, "CDC endpoint selection")
        check(section.count("GET_STATUS TX aa 55 21 00 21") == commands, "TX")
        check(section.count("xor=OK state=0 rpm0=0 rpm1=0 distActive=0 result=0") == commands, "RX")
        check(section.count("PASS ESP32 stationary GET_STATUS") == opens, "stationary")
    rows = re.findall(r"^(\w+) PASS camera (\d+) Twist \d+ sample_ms \d+ stationary (\d+) ", log, re.M)
    check(len(rows) == len({name for name, _, _ in rows}) == 6, "six runs")
    check(all((frames, queries) == ("72", "5") for _, frames, queries in rows), "concurrent")
    print("PASS 6 sequential reads, 10 reopens, 432 frames and 30 status checks")


if __name__ == "__main__":
    dual_usb()
