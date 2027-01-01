import contextlib
import io
import json
import os
from pathlib import Path
import signal
import tempfile
import unittest
from unittest.mock import patch
from xml.etree import ElementTree

from bench import Round, options
from verify import audit_round, events, links, worker_log
from workload import parse_size, profile, specs, topology


def config(*arguments):
    return options(['--mode', *arguments])[0]


class WorkloadTests(unittest.TestCase):
    def test_sizes_and_readers(self):
        for value, expected in [('512', 512), ('1KiB', 1024), ('64K', 65536), ('256k', 262144),
                                ('900KiB', 921600), ('1M', 1048576), ('4MiB', 4194304)]:
            self.assertEqual(parse_size(value), expected)
        for rate in [1, 10, 30, 100]:
            for count in [1, 2, 3]:
                cfg = config('ipc', '--size', '4M', '--rate', str(rate), '--subscribers', str(count))
                nodes, groups = topology(cfg)
                self.assertEqual(len(groups), count + 1)
                self.assertEqual(specs(nodes, groups[0]), [f'source:4194304:{rate}.0:{count}'])
                self.assertIn('source=4194304', specs(nodes, groups[-1])[0])

    def test_invalid_options(self):
        for args in ['ipc --rate nan', 'ipc --size 63', 'ipc --size 5M', 'ipc --duration 0',
                     'ipc --cycles 2', 'ipc --subscribers 4', 'concurrent --processes 21',
                     'soak --rate 50', 'recovery --layout composed', 'recovery --processes 1',
                     'restart --cycles 0', 'recovery --target unknown']:
            with self.subTest(args=args), self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                config(*args.split())

    def test_matching_topologies(self):
        for n in [1, 5, 10, 20]:
            cfg = config('concurrent', '--processes', str(n), '--workload', 'mixed')
            nodes, groups = topology(cfg)
            composed, single = topology(dict(cfg, layout='composed'))
            self.assertEqual(nodes, composed)
            self.assertEqual(len(groups), n)
            self.assertEqual(len(single), 1)
            self.assertEqual(sorted(sum(groups, [])), sorted(nodes))
            self.assertEqual(len(nodes), max(n, 10))
            self.assertEqual([(x['size'], x['rate']) for x in nodes.values() if x['rate']],
                             [(921600, 10), (512, 200), (2764800, 30)])
            self.assertEqual(nodes['feedback']['inputs'], ['chassis'])

    def test_forced_transports(self):
        for transport, kind in [('udp', 'UDPv4'), ('shm', 'SHM')]:
            xml = ElementTree.fromstring(profile(config('ipc', '--transport', transport), 20))
            self.assertEqual([x.text for x in xml.findall('.//{*}type')], [kind])
            self.assertEqual(xml.find('.//{*}useBuiltinTransports').text, 'false')
            addresses = [x.text for x in xml.findall('.//{*}address')]
            self.assertEqual(addresses, ['127.0.0.1'] * (2 if transport == 'udp' else 0))


class SupervisorTests(unittest.TestCase):
    def test_group_shutdown(self):
        # Use real signals and waitpid, with a minimal worker speaking the
        # launcher's ready protocol so this check does not require ROS.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            worker = root / 'robot-worker'
            worker.write_text("""#!/usr/bin/env python3
import json, signal, sys, time
def finish(*_):
    # A last tick can arrive between the final poll and process exit.
    print('RB', json.dumps(dict(event='tick', ns=time.monotonic_ns(), counts=[[1, 0]])), flush=True)
    sys.exit(0)
signal.signal(signal.SIGINT, finish)
signal.signal(signal.SIGTERM, finish)
print('RB', json.dumps(dict(event='ready', ns=time.monotonic_ns())), flush=True)
sys.stdin.readline()
signal.pause()
""")
            worker.chmod(0o755)
            cfg = config('restart', '--processes', '2', '--duration', '1', '--stagger-ms', '0')
            with patch('bench.HERE', root), contextlib.redirect_stdout(io.StringIO()):
                Round(root, cfg, 1, os.environ.copy(), '/test').run(1)
            run = json.loads((root / 'round-0001/processes.json').read_text())
            first, second = run['workers']
            self.assertLessEqual(first['reaped_ns'], second['signal_ns'])
            self.assertEqual([first['exit'], second['exit']], [0, 0])
            for child in run['workers']:
                self.assertIn('first_progress_ns', child)
                self.assertLessEqual(child['first_progress_ns'], child['reaped_ns'])

            # A failed launch must still account for children reaped by cleanup.
            worker.write_text("#!/usr/bin/env python3\nimport sys\nsys.exit(17)\n")
            with patch('bench.HERE', root), contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaisesRegex(RuntimeError, 'exited early'):
                    Round(root, cfg, 2, os.environ.copy(), '/test').run(2)
            failed = json.loads((root / 'round-0002/processes.json').read_text())
            self.assertIn(17, [w.get('exit') for w in failed['workers']])
            for child in failed['workers']:
                self.assertIn('reaped_ns', child)
                self.assertFalse(Path(f"/proc/{child['pid']}").exists())


class VerificationTests(unittest.TestCase):
    def test_reader_loss_including_tail(self):
        cfg = config('ipc', '--duration', '2', '--subscribers', '2')
        nodes, _ = topology(cfg)
        stats = dict(received=20, bad=0, reordered=0, gaps=0, p95_us=2, p99_us=3, max_us=4,
                     sum_ns=30000, first_ns=1, last_ns=2)
        results = {'source': dict(sent=20, inputs={}),
                   'reader_0': dict(sent=0, inputs={'source': stats}),
                   'reader_1': dict(sent=0, inputs={'source': dict(stats, received=18, gaps=1)})}
        rows, violations = links(nodes, results, cfg)
        self.assertEqual(len(violations), 1)
        self.assertEqual(rows[1]['loss_pct'], 10)
        self.assertEqual(rows[1]['mib_s'], 9)
        self.assertEqual(rows[0]['mean_us'], 1.5)
        self.assertFalse(links(nodes, results, dict(cfg, max_loss_pct=10))[1])
        for key, bad in [('bad', 1), ('reordered', 1), ('received', 0), ('received', 22)]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                results['reader_0']['inputs']['source'] = dict(stats, **{key: bad})
                links(nodes, results, cfg)

    def test_bad_profile_diagnostics(self):
        with self.assertRaises(ValueError):
            list(events([b'[XMLPARSER Error] unrecognized transport']))

    def test_early_exit_and_incomplete_log(self):
        cfg = config('ipc')
        rec = dict(slot=0, generation=0, start_ns=100, end_ns=200, signal_ns=250, reaped_ns=301,
                   signal=2, exit=0)
        rows = [dict(event='ready', ns=50), dict(event='tick', ns=150, counts=[[1, 0]]),
                dict(event='end', ns=300, nodes=[dict(name='source', sent=1, first_ns=120,
                                                     last_ns=120, inputs={})])]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def run(records, **details):
                (root / 'w0-g0.log').write_text(''.join('RB ' + json.dumps(x) + '\n' for x in records))
                return worker_log(root, dict(rec, **details), ['source'], cfg)
            self.assertEqual(run(rows)['source']['sent'], 1)
            with self.assertRaises(ValueError):
                run(rows, exit=-11)
            with self.assertRaises(ValueError):
                run(rows[:-1])
            with self.assertRaises(ValueError):
                run([*rows[:-1], dict(rows[-1], ns=249)])

    def test_recovery_lifecycle(self):
        cfg = config('recovery', '--target', 'feedback', '--duration', '1')
        groups = [['source', 'monitor'], ['feedback']]
        nodes = {'source': dict(size=64, rate=10, inputs=[]),
                 'monitor': dict(size=0, rate=0, inputs=['source']),
                 'feedback': dict(size=0, rate=0, inputs=['source'])}
        unit = 100_000_000
        windows = [dict(start_ns=a * unit, end_ns=b * unit) for a, b in [(10, 20), (30, 40)]]

        def record(slot, generation, pid, start, sig, stop, reaped):
            return dict(slot=slot, generation=generation, pid=pid, start_ns=start * unit,
                        spawn_ns=(25 if generation else 2) * unit,
                        end_ns=(1 << 63) - 1, signal=sig, signal_ns=stop * unit,
                        reaped_ns=reaped * unit, exit=-sig if sig == signal.SIGKILL else 0)

        source = record(0, 0, 1, 10, signal.SIGINT, 42, 44)
        victim = record(1, 0, 2, 10, signal.SIGKILL, 21, 22)
        replacement = record(1, 1, 3, 30, signal.SIGINT, 45, 47)
        source.update(ready_ns=3 * unit, first_progress_ns=19 * unit)
        victim.update(ready_ns=4 * unit, first_progress_ns=19 * unit)
        replacement.update(ready_ns=26 * unit, first_progress_ns=38 * unit)

        def log(rec, ready, samples, final, stalled=False):
            rows = [dict(event='ready', ns=ready * unit)]
            for t, count in samples:
                received = 4 if stalled and t == 24 else count
                counts = [[0, count]] if rec['slot'] else [[count, 0], [0, received]]
                rows.append(dict(event='tick', ns=t * unit, counts=counts))
            if final:
                rows.append(dict(event='end', ns=rec['signal_ns'] + unit, nodes=final))
            path = root / f"w{rec['slot']}-g{rec['generation']}.log"
            path.write_text(''.join('RB ' + json.dumps(row) + '\n' for row in rows))

        def sample(t, phase, pids):
            row = dict.fromkeys(('mem_available_kib', 'lo_rx_bytes', 'lo_tx_bytes', 'shm_count',
                                 'rss_kib', 'threads', 'fds', 'sockets', 'cpu_ticks'))
            return dict(row, monotonic_ns=t * unit, phase=phase, pids=pids, missing_pids=[],
                        ticks_per_second=100, processes=[dict(pid=p, start_ticks=p, utime_ticks=0,
                                                              stime_ticks=0) for p in pids])

        source_ticks = [(10, 0), (19, 2), (20, 3), (23, 4), (24, 5), (30, 5), (38, 7), (40, 8)]
        published = dict(name='source', sent=8, first_ns=11 * unit, last_ns=39 * unit, inputs={})
        stats = dict(received=3, bad=0, reordered=0, gaps=0, p95_us=1, p99_us=1, max_us=1,
                     sum_ns=2000, first_ns=31 * unit, last_ns=39 * unit)
        samples = [sample(1, 'before', []), sample(7, 'ready', [1, 2]),
                   sample(20, 'measured', [1, 2]), sample(24, 'outage', [1]),
                   sample(28, 'ready', [1, 3]), sample(40, 'measured', [1, 3]),
                   sample(48, 'after', [])]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            log(victim, 4, [(10, 0), (19, 2), (20, 3)], None)
            log(replacement, 26, [(30, 0), (38, 2), (40, 3)],
                [dict(name='feedback', sent=0, inputs={'source': stats})])
            monitor = dict(name='monitor', sent=0, inputs={'source': dict(stats, received=8, first_ns=11 * unit)})

            def audit(ticks=source_ticks, rows=samples, final=source, stalled=False):
                log(source, 3, ticks, [published, monitor], stalled)
                (root / 'processes.json').write_text(json.dumps(
                    dict(workers=[final, victim, replacement], windows=windows)))
                (root / 'resources.jsonl').write_text(''.join(json.dumps(r) + '\n' for r in rows))
                return audit_round(root, cfg, nodes, groups)

            result = audit()
            self.assertEqual(result['reaped'], 3)
            self.assertEqual(result['recovery'], [dict(nodes=['feedback'], old_pid=2, new_pid=3,
                                                       ready_ms=500, restart_ms=900, progress_ms=1700)])
            for damage in [dict(rows=[*samples[:3], sample(24, 'outage', [2]), *samples[4:]]),
                           dict(rows=[*samples[:4], *samples[5:]]),
                           dict(final=dict(source, signal=signal.SIGTERM)),
                           dict(final=dict(source, reaped_ns=46 * unit)),
                           dict(stalled=True),
                           dict(ticks=[(t, 4 if t == 24 else n) for t, n in source_ticks]),
                           dict(ticks=[(t, min(n, 4)) for t, n in source_ticks])]:
                with self.subTest(damage=damage), self.assertRaises(ValueError):
                    audit(**damage)


if __name__ == '__main__':
    unittest.main()
