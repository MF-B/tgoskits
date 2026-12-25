import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from xml.etree import ElementTree

from bench import cleanup_fastrtps_ports, options, shm_port_names
from verify import events, links, worker_log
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

    def test_spool_dir_option(self):
        self.assertEqual(config('ipc', '--spool-dir', '/tmp')['spool_dir'], Path('/tmp'))

    def test_mixed_default_depth_is_32(self):
        self.assertEqual(config('concurrent', '--workload', 'mixed')['depth'], 32)
        self.assertEqual(config('concurrent', '--workload', 'light')['depth'], 8)
        self.assertEqual(config('concurrent', '--workload', 'mixed', '--depth', '8')['depth'], 8)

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
                             [(921600, 10), (512, 200), (2764800, 30.05)])
            self.assertEqual(nodes['feedback']['inputs'], ['chassis'])

    def test_forced_transports(self):
        for transport, kind in [('udp', 'UDPv4'), ('shm', 'SHM')]:
            xml = ElementTree.fromstring(profile(config('ipc', '--transport', transport), 20))
            self.assertEqual([x.text for x in xml.findall('.//{*}type')], [kind])
            self.assertEqual(xml.find('.//{*}useBuiltinTransports').text, 'false')
            addresses = [x.text for x in xml.findall('.//{*}address')]
            self.assertEqual(addresses, ['127.0.0.1'] * (2 if transport == 'udp' else 0))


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


class ShmCleanupTests(unittest.TestCase):
    def test_only_new_fastrtps_ports_are_removed(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            (directory / 'fastrtps_port12345').write_bytes(b'new')
            (directory / 'fastrtps_port99999').write_bytes(b'old')
            (directory / 'unrelated').write_text('keep')
            before = {'fastrtps_port99999', 'unrelated'}
            self.assertEqual(shm_port_names(directory), {'fastrtps_port12345', 'fastrtps_port99999'})
            self.assertEqual(cleanup_fastrtps_ports(before, directory), ['fastrtps_port12345'])
            self.assertFalse((directory / 'fastrtps_port12345').exists())
            self.assertTrue((directory / 'fastrtps_port99999').exists())
            self.assertTrue((directory / 'unrelated').exists())

    def test_new_fastrtps_segments_and_semaphores_are_removed(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            for name in ('fastrtps_abc123', 'fastrtps_abc123_el',
                         'sem.fastrtps_port27900_mutex', 'fastrtps_old'):
                (directory / name).write_bytes(b'x')
            before = {'fastrtps_old'}
            self.assertEqual(shm_port_names(directory), {
                'fastrtps_abc123', 'fastrtps_abc123_el',
                'sem.fastrtps_port27900_mutex', 'fastrtps_old'})
            self.assertEqual(cleanup_fastrtps_ports(before, directory), [
                'fastrtps_abc123', 'fastrtps_abc123_el',
                'sem.fastrtps_port27900_mutex'])
            self.assertTrue((directory / 'fastrtps_old').exists())
            self.assertFalse((directory / 'fastrtps_abc123').exists())


if __name__ == '__main__':
    unittest.main()
