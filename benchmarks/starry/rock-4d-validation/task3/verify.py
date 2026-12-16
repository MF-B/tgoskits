"""Check archived ROS 2 discovery measurements without ROS or board access."""

from collections import namedtuple
from decimal import Decimal
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parent
# Adjacent entries change just one of network, interface binding and initial peer.
MATRIX = {
    "A": "host auto", "B": "host bound", "C": "host peers",
    "D": "macvlan peers", "E": "macvlan bound", "F": "macvlan auto",
    "G": "macvlan autopeer", "H": "host autopeer",
}
COLD = {"cold1": 3, "cold2": 158}
CASES = {**MATRIX, **dict.fromkeys([*COLD, "recovery"], MATRIX["C"])}
STAMP = r"([0-9]+\.[0-9]{3})"
ID = r"([0-9a-f]{10}-[1-9][0-9]*)"
MS = r"([0-9]+(?:\.[0-9]{1,2})?)"
SERVICE = "/rock4d/net_probe"
Call = namedtuple("Call", "sent finished rtt")


def check(condition, message):
    if not condition:
        raise ValueError(message)


def match(pattern, line):
    result = re.fullmatch(pattern, line)
    check(result, f"unexpected or incomplete record: {line}")
    return result.groups()


def lines(root, name):
    return (root / name).read_text(encoding="utf-8").splitlines()


def grouped(root, name):
    groups = {}
    for line in lines(root, name):
        case, record = line.split(" ", 1)
        groups.setdefault(case, []).append(record)
    check(list(groups) == list(CASES), f"{name}: missing or unexpected trials")
    return groups


def timestamps(records):
    previous = Decimal(0)
    result = []
    for line in records:
        stamp, message = match(STAMP + r" (.+)", line)
        now = Decimal(stamp)
        check(now > 0 and now >= previous, f"time went backwards: {line}")
        previous = now
        result.append((now, message))
    return result


def identity(records, role, legacy):
    check(len(records) >= 3, f"missing {role} startup")
    pattern = rf"PID ([1-9][0-9]*) role {role} domain 49 RMW rmw_fastrtps_cpp"
    suffix = "" if legacy else r"( instance [0-9a-f]{16})"
    pid, *instance = match(pattern + suffix, records[0][1])
    address = ("'eth0', ['169.254.63.130']" if role == "server"
               else "'r4dds', ['169.254.63.129']")
    check(address in records[1][1], f"{role} interface")
    return pid, f"PID {pid}" + "".join(instance)


def server_log(case, records, legacy):
    if case in COLD:
        check(len(records) >= 4 and
              records[:3] == ["U-Boot SPL board init", "reading starryos.bin",
                              "Starting kernel ..."], "missing cold boot")
        match(r"\[ *\d+\.\d+ .+\] Enter user space: .+", records[3])
        records = records[4:]
    log = timestamps(records)
    pid, process = identity(log, "server", legacy)
    check(log[2][1] == f"SERVER_READY {SERVICE} PID {pid}", "server readiness")
    requests = {}
    prev = log[2][0]
    for stamp, entry in log[3:]:
        suffix = "" if legacy else r" reply ROCK4D/\1 " + process
        nonce, = match("REQUEST " + ID + suffix, entry)
        check(stamp > prev and nonce not in requests, f"repeated request or time: {nonce}")
        requests[nonce] = stamp
        prev = stamp
    return pid, requests


def client_log(case, records, legacy):
    wire = timestamps(records)
    check(len(wire) >= 7, "incomplete client log")
    trial = f"TRIAL {case} {CASES[case]} 169.254.63.129 169.254.63.130"
    check(wire[0][1] == trial, f"expected {trial}")
    match(r"RESULT 0 TX_RX \[[1-9]\d*, [1-9]\d*\]", wire[-1][1])
    log = timestamps([line for _, line in wire[1:-1]])
    pid, process = identity(log, "client", legacy)
    init, = match(rf"CLIENT_READY {SERVICE} PID {pid} init_ms ([1-9]\d*)", log[2][1])
    wait, = match("DISCOVERED_MS " + MS, log[3][1])
    elapsed = (log[3][0] - log[2][0]) * 1000
    check(0 < Decimal(wait) <= 12000 and abs(Decimal(wait) - elapsed) <= 1,
          f"discovery time {wait} ms inconsistent with readiness or 12 s limit")
    totals = match(r"SUMMARY (\d+) (\d+)", log[-1][1])
    observed = [(wall, mono, msg) for (wall, _), (mono, msg) in zip(wire[1:-1], log)]
    offsets = [wall - mono for wall, mono, _ in observed]
    check(max(offsets) - min(offsets) <= Decimal("0.100"), "host/client clocks diverged")
    return process, init, wait, tuple(map(int, totals)), log[3][0], observed[4:-1]


def calls(case, process, previous, events, requests, legacy):
    # Board and client monotonic clocks have different origins. Each server
    # receipt must fit in its client RPC interval with the same clock offset.
    offsets = []
    paired = {}
    step = 1 if legacy else 2
    check(events and len(events) % step == 0, "missing client call or result")
    for i in range(0, len(events), step):
        wall, end, msg = events[i + step - 1]
        if legacy:
            nonce, rtt = match(f"RESPONSE_OK {ID} ms {MS} {process}", msg)
            sent = None
            start = end - Decimal(rtt) / 1000
        else:
            sent, start, line = events[i]
            nonce, = match(f"SEND {ID} {process}", line)
            if case == "recovery" and msg == f"CALL_TIMEOUT {nonce}":
                check(end - start >= Decimal("2.999"), f"early timeout: {nonce}")
                rtt = None
            else:
                rtt, = match(f"RESPONSE_OK {nonce} ms {MS} {process} reply ROCK4D/{nonce}", msg)
                check(abs((end - start) * 1000 - Decimal(rtt)) <= 1,
                      f"inconsistent RTT: {nonce}")
        if rtt is not None:
            check(0 < Decimal(rtt) <= 3000, f"invalid RTT: {nonce}")
        check(previous <= start < end, f"overlapping calls: {nonce}")
        check(nonce.endswith(f"-{len(paired) + 1}"), f"call sequence: {nonce}")
        check(nonce in requests, f"no server request: {nonce}")
        offsets.append((requests[nonce] - end, requests[nonce] - start))
        paired[nonce] = Call(sent, wall, rtt)
        previous = end
    check(list(paired) == list(requests), "orphan or out-of-order server request")
    check(max(lo for lo, _ in offsets) <= min(hi for _, hi in offsets) + Decimal("0.002"),
          "incompatible server and client timestamps")
    return paired


def recovery(records, paired):
    check(len(records) == 8, "missing link or process observations")
    times = []
    identities = set()
    for i, stage in enumerate(("before", "down", "up", "recovered")):
        stamp, state, flags = match(
            STAMP + rf" {stage} r4dds +(\w+) +[0-9a-f:]+ <([A-Z_,]+)>", records[2*i])
        times.append(Decimal(stamp))
        active = "UP" in flags.split(",")
        check((state == "DOWN" and not active) if stage == "down" else
              (state in {"UP", "UNKNOWN"} and active), f"link state: {stage}")
        identities.add(match(r"r4ddsclient +([1-9]\d*) +running +\S+ +"
                             r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+Z) +root",
                             records[2 * i + 1]))
    check(len(identities) == 1, "container PID or creation time changed")
    before, down, up, recovered = times
    check(0 < before < down < up < recovered, "link timestamps")
    # A call issued while down can reach its deadline after the link returns.
    # Never treat it as a successful recovery or as a new post-up attempt.
    pre, missed, post = [], [], []
    for call in paired.values():
        if call.rtt is None:
            check(down < call.sent < up, "timeout outside the outage")
            missed.append(call.finished)
        elif call.finished < down:
            pre.append(call.finished)
        else:
            check(call.sent >= up and call.finished > up, "reply during outage")
            post.append(call.finished)
    check(len(pre) >= 3 and pre[2] <= before, "missing initial replies")
    check(missed and missed[0] < up, "no observed outage timeout")
    check(len(post) >= 28 and post[0] <= recovered, "missing recovery replies")
    return (f"RECOVERED {len(pre)} {len(post)} next_response_s {post[0]-up} "
            f"down_s {down} up_s {up} offline_s {up-down} timeouts {len(missed)} "
            f"pending_at_up {sum(t >= up for t in missed)}")


def audit(root):
    servers = grouped(root, "server.txt")
    clients = grouped(root, "client.txt")
    seen = set()
    summary = []
    matrix = ["case,container,profile,request_id,rtt_ms"]
    for case, mode in CASES.items():
        try:
            # The original cold boot captures predate SEND and instance logging.
            legacy = case in COLD and not any(" instance " in row for row in clients[case])
            pid, requests = server_log(case, servers[case], legacy)
            process, init, wait, totals, start, events = client_log(case, clients[case], legacy)
            paired = calls(case, process, start, events, requests, legacy)
            check(seen.isdisjoint(paired), "request ID reused across trials")
            seen.update(paired)
            successes = sum(call.rtt is not None for call in paired.values())
            check(totals == (successes, len(paired)), "inconsistent client SUMMARY")
            if case != "recovery":
                check(successes == len(paired) == COLD.get(case, 3), "wrong call count")
            summary.append(f"{case} {mode} init_ms {init} ready_wait_ms {wait} "
                           f"success {successes} calls {len(paired)} board_pid {pid}")
            if case in MATRIX:
                matrix.extend(f"{case},{mode.replace(' ', ',')},{key},{call.rtt}"
                              for key, call in paired.items())
            if case == "H":
                summary.append("MATRIX_MATCHED")
            if case == "recovery":
                summary.append(recovery(lines(root, "link.txt"), paired))
        except ValueError as exc:
            raise ValueError(f"{case}: {exc}") from exc
    return matrix, summary


def discovery():
    matrix, summary = audit(ROOT)
    for name, expected in (("calls.csv", matrix), ("verify.txt", summary)):
        actual = lines(ROOT, name)
        check(len(actual) == len(expected), f"{name}: row count")
        for i, (given, computed) in enumerate(zip(actual, expected), 1):
            check(given == computed, f"{name}:{i}: expected {computed}")
    print(f"{len(matrix)-1} matched RPCs")
    print(*summary, sep="\n")


if __name__ == "__main__":
    try:
        discovery()
    except (OSError, ValueError) as exc:
        sys.exit(f"FAIL: {exc}")
