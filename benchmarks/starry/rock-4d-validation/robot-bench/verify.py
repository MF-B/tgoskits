"""Audit a robot-bench result directory using only Python's standard library."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import random
import signal
import sys

from telemetry import delta
from workload import TEMPLATE_VERSION, profile, topology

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


def worker_log(directory, rec, group, cfg):
    path = directory / f"w{rec['slot']}-g{rec['generation']}.log"
    ready = last = end = None
    counts = [[0, 0]] * len(group)
    limit = cfg['stall_timeout'] * NS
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
                    check(len(pair) == 2 and all(a >= b for a, b in zip(pair, prev)), 'counter decreased')
                last, counts = t, ev['counts']
            else:
                check(ev['event'] == 'end' and last and t >= last, 'invalid end event')
                end = ev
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


def resources(path, windows, groups, records):
    before = ready = measured = after = previous = None
    rss, fds, threads, cpu, shm, sockets = [], [], [], [], [], []
    observations = outages = 0
    with path.open() as stream:
        for line in stream:
            row = json.loads(line)
            t, phase = row['monotonic_ns'], row['phase']
            check(previous is None or t > previous, 'resource clock order')
            previous = t
            check(not row['missing_pids'], 'a monitored process disappeared')
            if phase == 'before':
                check(before is None and not row['pids'], 'unexpected baseline')
                before = row
            elif phase == 'after':
                check(measured and not row['pids'], 'unexpected residual process')
                after = row
            elif phase == 'outage':
                check(len(row['pids']) == len(groups) - 1 and measured, 'survivor count')
                outages += 1
            else:
                check(phase in ('ready', 'running', 'measured') and before and after is None,
                      'invalid resource phase')
                pids = sorted(r['pid'] for r in records if t <= r['reaped_ns'] and
                              r['start_ns'] <= windows[observations]['start_ns'])
                check(row['pids'] == pids and len(pids) == len(groups), 'incorrect process set')
                if phase == 'ready':
                    check(t <= windows[observations]['start_ns'], 'late baseline')
                    ready = row
                if phase == 'measured':
                    check(ready and t >= windows[observations]['end_ns'], 'short measurement')
                    measured = row
                    usage = delta(ready, measured)['cpu_percent']
                    if usage is not None:
                        cpu.append(usage)
                    observations += 1
                for samples, key in [(rss, 'rss_kib'), (fds, 'fds'), (threads, 'threads'),
                                     (shm, 'shm_count'), (sockets, 'sockets')]:
                    if row[key] is not None:
                        samples.append(row[key])
    check(before and after and observations == len(windows) and outages == len(windows) - 1,
          'incomplete resource samples')
    change = delta(before, after)
    shm_created = max(shm) - before['shm_count'] if shm and before['shm_count'] is not None else None
    return dict(peak_rss_kib=max(rss, default=None), peak_fds=max(fds, default=None),
                peak_sockets=max(sockets, default=None), peak_new_shm_entries=shm_created,
                peak_threads=max(threads, default=None), cpu_percent=round(sum(cpu) / len(cpu), 2) if cpu else None,
                mem_available_delta_kib=change['mem_available_kib'], shm_delta=change['shm_count'],
                lo_rx_bytes=change['lo_rx_bytes'], lo_tx_bytes=change['lo_tx_bytes'])


def audit_round(directory, cfg, nodes, groups):
    run = json.loads((directory / 'processes.json').read_text())
    workers, windows = run['workers'], run['windows']
    faults = cfg['cycles'] if cfg['mode'] == 'recovery' else 0
    n = len(groups)
    check(len(windows) == 1 + faults and len(workers) == n + faults, 'wrong run length')
    live = dict(enumerate(workers[:n]))
    for i, rec in live.items():
        check(rec['slot'] == i and rec['generation'] == 0, 'invalid initial worker set')
    summaries = {}
    for rec in workers:
        check(0 <= rec['slot'] < n and rec['pid'] > 0, 'invalid process identity')
        summaries.update(worker_log(directory, rec, groups[rec['slot']], cfg))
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
            restarts.append(dict(nodes=groups[slot], old_pid=old['pid'], new_pid=new['pid'],
                                 restart_ms=round((start - old['signal_ns']) / 1e6, 3)))
            live[slot] = new
        for rec in live.values():
            check(rec['start_ns'] <= start < end <= rec['signal_ns'], 'worker did not cover window')
    check(all(r['exit'] == 0 for r in live.values()), 'unclean final shutdown')
    usage = resources(directory / 'resources.jsonl', windows, groups, workers)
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
    check(meta['version'] == 1 and meta['nodes'] == nodes and meta['groups'] == groups, 'topology mismatch')
    template_version = meta.get('template_version')
    if template_version is not None:
        check(template_version == TEMPLATE_VERSION,
              f'workload template version {template_version} != {TEMPLATE_VERSION}')
    check(meta['localhost_only'] == '0' and meta['rmw'] == 'rmw_fastrtps_cpp' and
          meta['publication'] == 'SYNCHRONOUS', 'middleware configuration mismatch')
    xml = (root / 'transport.xml').read_bytes()
    check(sha256(xml).hexdigest() == meta['profile_sha256'],
          'transport profile hash mismatch')
    if xml.decode() != profile(cfg, len(groups)):
        if template_version is None:
            raise ValueError('legacy workload template record; cannot revalidate with current template')
        raise ValueError('transport configuration changed')
    count = cfg['cycles'] if cfg['mode'] == 'restart' else 1
    rows = [audit_round(root / f'round-{i:04d}', cfg, nodes, groups) for i in range(1, count + 1)]
    status = 'FAIL' if any(r['violations'] for r in rows) else 'PASS'
    return dict(status=status, mode=cfg['mode'], transport=cfg['transport'], rounds=rows)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    path = parser.parse_args().directory
    try:
        actual = audit(path)
        check(actual == json.loads((path / 'summary.json').read_text()), 'summary mismatch')
        check(actual['status'] == 'PASS', 'benchmark reported a failed measurement')
        print('VERIFIED', actual['mode'], actual['transport'], 'rounds', len(actual['rounds']))
    except (ValueError, OSError, IndexError, KeyError, TypeError, StopIteration) as error:
        sys.exit(f'FAIL {error}')
