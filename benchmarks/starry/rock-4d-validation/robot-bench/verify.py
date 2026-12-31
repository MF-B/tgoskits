"""Audit a robot-bench result directory using only Python's standard library."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import random
import signal
import sys

from telemetry import delta
from workload import profile, progress_counters, topology

NS = 1_000_000_000


def check(condition, message):
    if not condition:
        raise ValueError(message)


def events(lines):
    for line in lines:
        if line.startswith(b'RB '):
            yield json.loads(line[3:])
        elif b'XMLPARSER' in line or b'XMLProfileManager' in line or b'[ERROR]' in line:
            raise ValueError(line.decode(errors='replace').strip()[:240])


class Activity:
    """Check observed counter changes between ticks inside each interval."""

    def __init__(self, path, intervals, limit):
        self.path = path
        self.intervals = iter(intervals)
        self.limit = limit
        self.advance()

    def advance(self):
        self.current = next(self.intervals, None)
        self.last = None
        self.progress = {}

    def finish(self):
        start, end, required = self.current
        check(self.last is not None and all(key in self.progress and end - self.progress[key] <= self.limit
                                           for key in required),
              f'{self.path.name}: missing progress between {start} and {end}')
        self.advance()

    def tick(self, t, counts):
        while self.current and t > self.current[1]:
            self.finish()
        if not self.current or t < self.current[0]:
            return
        start, _, required = self.current
        for i, counter in required:
            check(t - self.progress.get((i, counter), start) <= self.limit,
                  f'{self.path.name}: stalled node {i}')
            if self.last and counts[i][counter] > self.last[i][counter]:
                self.progress[i, counter] = t
        self.last = counts


def worker_log(directory, rec, group, cfg, intervals=()):
    path = directory / f"w{rec['slot']}-g{rec['generation']}.log"
    ready = first_progress = last = end = None
    counts = [[0, 0]] * len(group)
    limit = cfg['stall_timeout'] * NS
    activity = Activity(path, intervals, limit)
    with path.open('rb') as stream:
        for ev in events(stream):
            t = ev['ns']
            check(end is None and t > 0 and t <= rec['reaped_ns'], f'{path.name}: event time')
            if ev['event'] == 'ready':
                check(ready is None and t <= rec['start_ns'], f'{path.name}: discovery')
                ready = t
            elif ev['event'] == 'tick':
                check(ready and t >= ready, f'{path.name}: tick before ready')
                check((last is None and t - rec['start_ns'] <= limit) or
                      (last is not None and 0 < t - last <= limit), f'{path.name}: heartbeat gap')
                check(len(ev['counts']) == len(group), 'missing node heartbeat')
                for pair, prev in zip(ev['counts'], counts):
                    check(len(pair) == 2 and all(type(a) is int and a >= b for a, b in zip(pair, prev)),
                          'invalid heartbeat counter')
                activity.tick(t, ev['counts'])
                last, counts = t, ev['counts']
                if first_progress is None and all(map(any, counts)):
                    first_progress = t
            else:
                check(ev['event'] == 'end' and last and t >= max(last, rec['signal_ns']),
                      f'{path.name}: invalid end event')
                end = ev
    while activity.current:
        activity.finish()
    if 'spawn_ns' in rec:
        check(ready == rec['ready_ns'] and first_progress == rec['first_progress_ns'],
              f'{path.name}: inconsistent discovery or first progress')
    check(ready and last and last >= rec['start_ns'] and rec['signal_ns'] - last <= limit,
          f'{path.name}: incomplete activity')
    check(rec['signal_ns'] <= rec['reaped_ns'] and all(sum(pair) > 0 for pair in counts),
          f'{path.name}: no progress or incorrect exit time')
    if rec['signal'] == signal.SIGKILL:
        check(rec['exit'] == -signal.SIGKILL and end is None, 'expected SIGKILL')
        return {}
    check(rec['signal'] in (signal.SIGINT, signal.SIGTERM) and rec['exit'] == 0 and end,
          f'{path.name}: failed shutdown')
    check([n['name'] for n in end['nodes']] == group, 'worker identity')
    for item, (sent, received) in zip(end['nodes'], counts):
        check(item['sent'] >= sent and sum(x['received'] for x in item['inputs'].values()) >= received,
              'final counters less than heartbeat')
        if item['sent']:
            check(rec['start_ns'] <= item['first_ns'] <= item['last_ns'] < rec['end_ns'],
                  'publication outside window')
    return {n['name']: n for n in end['nodes']}


def links(nodes, results, cfg):
    edges, violations = [], []
    recovery = cfg['mode'] == 'recovery'
    for name, node in nodes.items():
        item = results[name]
        check((item['sent'] > 0) == bool(node['size']), f'{name}: missing publication')
        check(list(item['inputs']) == node['inputs'], f'{name}: missing subscription')
        for src, stats in item['inputs'].items():
            sent, received = results[src]['sent'], stats['received']
            check(received > 0 and not stats['bad'] and not stats['reordered'],
                  f'{src}->{name}: empty, damaged or non-monotonic frames')
            check(0 <= stats['p95_us'] <= stats['p99_us'] <= stats['max_us'] and
                  0 <= stats['sum_ns'] <= received * stats['max_us'] * 1000 and
                  0 < stats['first_ns'] <= stats['last_ns'], 'invalid timing statistics')
            row = dict(source=src, reader=name, bytes=nodes[src]['size'], received=received,
                       gaps=stats['gaps'], mean_us=round(stats['sum_ns'] / received / 1000, 3),
                       p95_us=stats['p95_us'], p99_us=stats['p99_us'], max_us=stats['max_us'])
            # Replaced publishers and subscribers have different lifetimes. Their
            # final counters cannot be divided to infer loss across an outage.
            if not recovery:
                missed = sent - received
                check(0 <= stats['gaps'] <= missed, f'{src}->{name}: conflicting sequence counts')
                loss = 100 * missed / sent
                if loss > cfg['max_loss_pct']:
                    violations.append(f'{src}->{name} lost {missed}/{sent}')
                row.update(sent=sent, lost=missed, loss_pct=round(loss, 6),
                           target_hz=nodes[src]['rate'] or None,
                           sent_hz=round(sent / cfg['duration'], 3),
                           received_hz=round(received / cfg['duration'], 3),
                           mib_s=round(received * row['bytes'] / cfg['duration'] / 1048576, 4))
            edges.append(row)
    return edges, violations


def resources(path, windows, workers_by_window):
    before = ready = after = previous = None
    rss, fds, threads, cpu, shm, sockets = [], [], [], [], [], []
    observations = 0
    expected = 'before'
    with path.open() as stream:
        for line in stream:
            row = json.loads(line)
            t, phase = row['monotonic_ns'], row['phase']
            check(previous is None or t > previous, 'resource clock order')
            previous = t
            check(phase == expected or (phase == 'running' and expected == 'measured'),
                  f'unexpected {phase} resource sample, expected {expected}')
            check(not row['missing_pids'], 'a monitored process disappeared')
            check(row['pids'] == [p['pid'] for p in row['processes']], 'inconsistent process sample')
            if phase == 'before':
                check(not row['pids'], 'unexpected baseline')
                before = row
                expected = 'ready'
            elif phase == 'after':
                check(not row['pids'] and all(t >= r['reaped_ns'] for r in workers_by_window[-1]),
                      'unexpected final process sample')
                after = row
                expected = None
            elif phase == 'outage':
                workers = workers_by_window[observations - 1]
                survivors = sorted(r['pid'] for r in workers if r['reaped_ns'] > t)
                replacement = next(r for r in workers_by_window[observations]
                                   if r['generation'] == observations)
                check(len(survivors) == len(workers) - 1 and row['pids'] == survivors and
                      t <= replacement.get('spawn_ns', replacement['start_ns']),
                      'incorrect survivor process set')
                expected = 'ready'
            else:
                workers = workers_by_window[observations]
                check(row['pids'] == sorted(r['pid'] for r in workers) and
                      all(t <= r['signal_ns'] for r in workers), 'incorrect process set')
                if phase == 'ready':
                    check(t <= windows[observations]['start_ns'] and
                          all(r.get('ready_ns', 0) <= t for r in workers), 'invalid discovery baseline')
                    ready = row
                    expected = 'measured'
                if phase == 'measured':
                    check(t >= windows[observations]['end_ns'], 'short measurement')
                    usage = delta(ready, row)['cpu_percent']
                    if usage is not None:
                        cpu.append(usage)
                    observations += 1
                    expected = 'after' if observations == len(windows) else 'outage'
                for samples, key in [(rss, 'rss_kib'), (fds, 'fds'), (threads, 'threads'),
                                     (shm, 'shm_count'), (sockets, 'sockets')]:
                    if row[key] is not None:
                        samples.append(row[key])
    check(expected is None, 'incomplete resource samples')
    change = delta(before, after)
    shm_created = max(shm) - before['shm_count'] if shm and before['shm_count'] is not None else None
    return dict(peak_rss_kib=max(rss, default=None), peak_fds=max(fds, default=None),
                peak_sockets=max(sockets, default=None), peak_new_shm_entries=shm_created,
                peak_threads=max(threads, default=None), cpu_percent=round(sum(cpu) / len(cpu), 2) if cpu else None,
                mem_available_delta_kib=change['mem_available_kib'], shm_delta=change['shm_count'],
                lo_rx_bytes=change['lo_rx_bytes'], lo_tx_bytes=change['lo_tx_bytes'])


def audit_round(directory, cfg, nodes, groups, number=1, version=2):
    run = json.loads((directory / 'processes.json').read_text())
    workers, windows = run['workers'], run['windows']
    faults = cfg['cycles'] if cfg['mode'] == 'recovery' else 0
    n = len(groups)
    check(len(windows) == 1 + faults and len(workers) == n + faults, 'wrong run length')
    live = dict(enumerate(workers[:n]))
    for i, rec in live.items():
        check(rec['slot'] == i and rec['generation'] == 0, 'invalid initial worker set')
    for rec in workers:
        check(0 <= rec['slot'] < n and rec['pid'] > 0, 'invalid process identity')
        check('exit' in rec and 'reaped_ns' in rec and 'cleanup_kill_ns' not in rec,
              f"pid {rec['pid']}: missing normal reap or forced cleanup")
        if version == 2:
            check(0 < rec['spawn_ns'] <= rec['ready_ns'] <= rec.get('first_progress_ns', 0) <= rec['reaped_ns'],
                  f"pid {rec['pid']}: invalid discovery or missing progress")
    required = progress_counters(nodes, groups)
    windows_by_worker = {(r['slot'], r['generation']): [] for r in workers}
    workers_by_window = []
    rng = random.Random(cfg['seed'])
    restarts = []
    for i, window in enumerate(windows):
        start, end = window['start_ns'], window['end_ns']
        check(end - start == round(cfg['duration'] * NS), 'incorrect requested window')
        if i:
            target = cfg['target']
            slot = rng.randrange(n) if target == 'random' else next(j for j, g in enumerate(groups) if target in g)
            old, new = live[slot], workers[n + i - 1]
            sig = {'kill': signal.SIGKILL, 'int': signal.SIGINT, 'term': signal.SIGTERM}[cfg['signal']]
            check(old['signal'] == sig and old['reaped_ns'] < start and new['pid'] != old['pid'] and
                  new['slot'] == slot and new['generation'] == i, 'fault injection or replacement')
            restart = dict(nodes=groups[slot], old_pid=old['pid'], new_pid=new['pid'],
                           restart_ms=round((start - old['signal_ns']) / 1e6, 3))
            if version == 2:
                restart.update(ready_ms=round((new['ready_ns'] - old['signal_ns']) / 1e6, 3),
                               progress_ms=round((new['first_progress_ns'] - old['signal_ns']) / 1e6, 3))
                outage = progress_counters(nodes, groups, groups[slot])
                for j, survivor in live.items():
                    if j != slot:
                        key = j, survivor['generation']
                        windows_by_worker[key].append((old['reaped_ns'] + 1, new['spawn_ns'], outage[j]))
            restarts.append(restart)
            live[slot] = new
        active = list(live.values())
        check(len({r['pid'] for r in active}) == n, 'duplicate live pid')
        workers_by_window.append(active)
        for rec in active:
            if rec['generation'] == i:
                check(rec['start_ns'] == start, 'incorrect worker release time')
            check(rec['start_ns'] <= start < end <= rec['signal_ns'], 'worker did not cover window')
            if cfg['mode'] in ('recovery', 'soak'):
                covered = windows_by_worker[(rec['slot'], rec['generation'])]
                covered.append((start, end, required[rec['slot']]))
    stop = signal.SIGTERM if number % 2 == 0 else signal.SIGINT
    check(all(r['signal'] == stop and r['exit'] == 0 for r in live.values()), 'unclean final shutdown')
    if version == 2:
        ordered = sorted(live.values(), key=lambda r: r['signal_ns'])
        check(all(a['reaped_ns'] <= b['signal_ns'] for a, b in zip(ordered, ordered[1:])),
              'overlapping worker shutdown')
    usage = resources(directory / 'resources.jsonl', windows, workers_by_window)
    summaries = {}
    for rec in workers:
        covered = windows_by_worker[(rec['slot'], rec['generation'])]
        summaries.update(worker_log(directory, rec, groups[rec['slot']], cfg, covered))
    edges, violations = links(nodes, summaries, cfg)
    if cfg['mode'] == 'ipc':
        traffic = usage['lo_rx_bytes']
        if traffic is not None:
            payload = max(edge['received'] * edge['bytes'] for edge in edges)
            if cfg['transport'] == 'udp' and traffic < payload:
                violations.append('loopback bytes below delivered payload, UDP not confirmed')
            # System-wide counters may include unrelated packets. Reject enough
            # traffic to carry the payload, not a stray control packet.
            if cfg['transport'] == 'shm' and traffic >= payload:
                violations.append('loopback traffic could carry the payload, isolate other workloads')
        if cfg['transport'] == 'shm' and usage['peak_new_shm_entries'] is not None:
            if usage['peak_new_shm_entries'] <= 0:
                violations.append('no new shared-memory objects observed')
    return dict(edges=edges, workers=n, reaped=len(workers), recovery=restarts,
                resources=usage, violations=violations)


def audit(root):
    meta = json.loads((root / 'manifest.json').read_text())
    cfg = meta['config']
    nodes, groups = topology(cfg)
    check(meta['version'] in (1, 2) and meta['nodes'] == nodes and meta['groups'] == groups,
          'unsupported manifest or topology mismatch')
    check(meta['localhost_only'] == '0' and meta['rmw'] == 'rmw_fastrtps_cpp' and
          meta['publication'] == 'SYNCHRONOUS', 'middleware configuration mismatch')
    xml = (root / 'transport.xml').read_bytes()
    check(sha256(xml).hexdigest() == meta['profile_sha256'] and xml.decode() == profile(cfg, len(groups)),
          'transport configuration changed')
    count = cfg['cycles'] if cfg['mode'] == 'restart' else 1
    rows = [audit_round(root / f'round-{i:04d}', cfg, nodes, groups, i, meta['version'])
            for i in range(1, count + 1)]
    status = 'FAIL' if any(r['violations'] for r in rows) else 'PASS'
    return dict(status=status, mode=cfg['mode'], transport=cfg['transport'], rounds=rows)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    path = parser.parse_args().directory
    try:
        if not (path / 'summary.json').is_file():
            sys.exit(f'INCOMPLETE {path}: missing summary.json')
        actual = audit(path)
        check(actual == json.loads((path / 'summary.json').read_text()), 'summary mismatch')
        check(actual['status'] == 'PASS', 'benchmark reported a failed measurement')
        print('VERIFIED', actual['mode'], actual['transport'], 'rounds', len(actual['rounds']))
    except (ValueError, OSError, IndexError, KeyError, TypeError, StopIteration) as error:
        sys.exit(f'FAIL {error}')
