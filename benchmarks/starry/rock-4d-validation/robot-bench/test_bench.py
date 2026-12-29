import contextlib
import io
import json
import os
from pathlib import Path
import signal
import tempfile
import unittest
from xml.etree import ElementTree

import bench as bench_module
from bench import (build_manifest, cleanup_owned_fastrtps, fastrtps_mapping_names,
                   fastrtps_mapping_stats, fastrtps_state, observation_totals, options,
                   plan_shm_cleanup, proc_futex_waiters, proc_references,
                   proc_shm_references, shutdown_summary, starry_fast_exit_enabled,
                   state_record, warmup_enabled, worker_environment)
from verify import events, links, worker_log
from workload import TEMPLATE_VERSION, parse_size, profile, specs, topology


def config(*arguments):
    return options(['--mode', *arguments])[0]


def identity_of(path):
    status = os.lstat(path)
    return (status.st_dev, status.st_ino)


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
                     'restart --cycles 0', 'recovery --target unknown',
                     'ipc --warmup on --qos reliable', 'ipc --warmup sometimes']:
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


class WarmupAndExitOptionTests(unittest.TestCase):
    def test_defaults_and_explicit_switches(self):
        default = config('ipc')
        self.assertEqual(default['warmup'], 'auto')
        self.assertFalse(default['starry_fast_exit'])
        self.assertEqual(config('ipc', '--warmup', 'off')['warmup'], 'off')
        self.assertEqual(config('ipc', '--warmup-mode', 'off')['warmup'], 'off')
        self.assertEqual(config('ipc', '--warmup', 'on', '--qos', 'best_effort')['warmup'], 'on')
        self.assertEqual(config('ipc', '--warmup', 'auto', '--qos', 'best_effort')['warmup'], 'auto')
        self.assertTrue(config('concurrent', '--starry-fast-exit')['starry_fast_exit'])

    def test_warmup_policy(self):
        self.assertTrue(warmup_enabled('auto', 'best_effort', '6.8.0'))
        self.assertFalse(warmup_enabled('auto', 'best_effort', '10.0.0'))
        self.assertTrue(warmup_enabled('on', 'best_effort', '6.8.0'))
        self.assertFalse(warmup_enabled('on', 'best_effort', '10.0.0'))
        self.assertFalse(warmup_enabled('off', 'best_effort', '6.8.0'))
        self.assertFalse(warmup_enabled('auto', 'reliable', '6.8.0'))
        self.assertFalse(warmup_enabled('on', 'reliable', '6.8.0'))
        self.assertFalse(warmup_enabled('off', 'reliable', '6.8.0'))

    def test_fast_exit_is_opt_in_and_starry_only(self):
        self.assertFalse(starry_fast_exit_enabled(False, '6.8.0'))
        self.assertFalse(starry_fast_exit_enabled(False, '10.0.0'))
        self.assertFalse(starry_fast_exit_enabled(True, '6.8.0'))
        self.assertTrue(starry_fast_exit_enabled(True, '10.0.0'))

    def test_worker_environment_wires_explicit_switches(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            base = {'PATH': '/bin', 'FASTRTPS_DEFAULT_PROFILES_FILE': '/bad',
                    'FASTDDS_DEFAULT_PROFILES_FILE': '/bad', 'SKIP_DEFAULT_XML': '1',
                    'ROBOT_BENCH_WORKER_CPUS': '0,1', 'ROBOT_BENCH_WARMUP': 'on',
                    'ROBOT_BENCH_STARRY_FAST_EXIT': '1', 'ROS_DISCOVERY_SERVER': 'elsewhere'}
            cfg = config('ipc', '--qos', 'best_effort')
            env = worker_environment(cfg, root, base)
            self.assertEqual(env['ROBOT_BENCH_WARMUP'], 'auto')
            self.assertEqual(env['ROBOT_BENCH_STARRY_FAST_EXIT'], '0')
            self.assertEqual(env['ROBOT_BENCH_WORKER_CPUS'], '0,1')
            self.assertEqual(env['ROS_DOMAIN_ID'], '82')
            self.assertEqual(env['FASTRTPS_DEFAULT_PROFILES_FILE'], str(root / 'transport.xml'))
            self.assertNotIn('ROS_DISCOVERY_SERVER', env)
            self.assertNotIn('SKIP_DEFAULT_XML', env)
            forced = config('ipc', '--qos', 'best_effort', '--warmup', 'off', '--starry-fast-exit')
            env = worker_environment(forced, root, base)
            self.assertEqual(env['ROBOT_BENCH_WARMUP'], 'off')
            self.assertEqual(env['ROBOT_BENCH_STARRY_FAST_EXIT'], '1')

    def test_manifest_records_template_and_runtime_switches(self):
        cfg = config('ipc', '--qos', 'best_effort')
        nodes, groups = topology(cfg)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xml = root / 'transport.xml'
            xml.write_text(profile(cfg, len(groups)))
            worker = root / 'robot-worker'
            worker.write_bytes(b'worker')
            env = worker_environment(cfg, root, {})
            linux = build_manifest(cfg, 'rb_test', nodes, groups, xml, worker, env, release='6.8.0')
            self.assertEqual(linux['version'], 1)
            self.assertEqual(linux['template_version'], TEMPLATE_VERSION)
            self.assertEqual(linux['warmup_mode'], 'auto')
            self.assertTrue(linux['warmup_enabled'])
            self.assertFalse(linux['starry_fast_exit'])
            self.assertFalse(linux['starry_fast_exit_enabled'])
            starry = build_manifest(cfg, 'rb_test', nodes, groups, xml, worker, env, release='10.0.0')
            self.assertFalse(starry['warmup_enabled'])
            forced = config('ipc', '--qos', 'best_effort', '--warmup', 'on', '--starry-fast-exit')
            forced_env = worker_environment(forced, root, {})
            starry = build_manifest(forced, 'rb_test2', nodes, groups, xml, worker, forced_env,
                                    release='10.0.0')
            self.assertEqual(starry['warmup_mode'], 'on')
            self.assertFalse(starry['warmup_enabled'])
            self.assertTrue(starry['starry_fast_exit'])
            self.assertTrue(starry['starry_fast_exit_enabled'])
            linux = build_manifest(forced, 'rb_test3', nodes, groups, xml, worker, forced_env,
                                   release='6.8.0')
            self.assertTrue(linux['warmup_enabled'])
            self.assertFalse(linux['starry_fast_exit_enabled'])

    def test_smoke_only_split20_uses_starry_fast_exit(self):
        source = Path(__file__).with_name('smoke.sh').read_text()
        cases = [line for line in source.splitlines() if 'run_case ' in line and '--mode' in line]
        fast = [line for line in cases if '--starry-fast-exit' in line]
        self.assertEqual(len(fast), 1)
        self.assertIn('split20', fast[0])
        self.assertIn('--processes 20', fast[0])


class WorkerSourceContractTests(unittest.TestCase):
    def test_warmup_is_pre_window_and_not_counted(self):
        source = Path(__file__).with_name('worker.cpp').read_text()
        send = source[source.index('    void send('):source.index('    void receive(')]
        self.assertNotIn('warm', send)
        warm_call = source.index('stage->warm()')
        ready = source.index(r'\"event\":\"ready\"')
        window_start = source.index('window.start = begin')
        self.assertLess(warm_call, ready)
        self.assertLess(ready, window_start)
        warm = source[source.index('    void warm()'):source.index('    void finish(')]
        for counter in ('sent', 'first_tx_', 'last_tx_'):
            self.assertNotIn(counter, warm)

    def test_worker_fast_exit_is_explicit_env_gated(self):
        source = Path(__file__).with_name('worker.cpp').read_text()
        self.assertIn('bool starry_fast_exit()', source)
        self.assertIn('ROBOT_BENCH_STARRY_FAST_EXIT', source)
        self.assertIn('if (starry_fast_exit()) ::_exit(0);', source)
        self.assertNotIn('if (!linux_kernel())', source)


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

    def test_normal_exit_accepts_warmup_fields(self):
        cfg = config('ipc', '--qos', 'best_effort')
        base = dict(slot=0, generation=0, start_ns=1000, end_ns=2000, signal_ns=2500,
                    reaped_ns=2600, exit=0)
        rows = [dict(event='ready', ns=500),
                dict(event='tick', ns=1200, counts=[[1, 0]]),
                dict(event='end', ns=2550, warmup=True,
                     nodes=[dict(name='source', sent=1, warm_sent=1, warm_ns=450,
                                 first_ns=1100, last_ns=1100, inputs={}, warm_received={})])]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'w0-g0.log').write_text(
                ''.join('RB ' + json.dumps(x) + '\n' for x in rows))
            for sig in (signal.SIGINT, signal.SIGTERM):
                with self.subTest(signal=sig):
                    node = worker_log(root, dict(base, signal=sig), ['source'], cfg)['source']
                    self.assertEqual(node['sent'], 1)
                    self.assertEqual(node['warm_sent'], 1)
                    self.assertEqual(node['warm_ns'], 450)
            with self.assertRaises(ValueError):
                worker_log(root, dict(base, signal=signal.SIGTERM, exit=1), ['source'], cfg)


class ShmOwnershipTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.directory = Path(self.tmp.name)

    def state(self):
        return fastrtps_state(self.directory)

    def test_snapshot_failure_is_not_an_empty_baseline(self):
        state = fastrtps_state(self.directory / 'missing')
        self.assertFalse(state['ok'])
        self.assertIn('FileNotFoundError', state['error'])
        self.assertEqual(state['objects'], {})
        sparse = state_record(state)
        self.assertFalse(sparse['ok'])
        self.assertIn('FileNotFoundError', sparse['error'])

    def test_only_confirmed_owned_new_objects_are_removed(self):
        (self.directory / 'fastrtps_old').write_bytes(b'old')
        pre = self.state()
        owned = self.directory / 'fastrtps_owned'
        owned.write_bytes(b'x')
        segment = self.directory / 'fastrtps_abc123_el'
        segment.write_bytes(b'x')
        semaphore = self.directory / 'sem.fastrtps_port27900_mutex'
        semaphore.write_bytes(b'x')
        unobserved = self.directory / 'fastrtps_unobserved'
        unobserved.write_bytes(b'x')
        foreign = self.directory / 'fastrtps_foreign'
        foreign.write_bytes(b'x')
        post = self.state()
        observed = {
            'fastrtps_owned': {'pids': {101}, 'identities': {identity_of(owned)}},
            'fastrtps_abc123_el': {'pids': {101, 102}, 'identities': {identity_of(segment)}},
            'sem.fastrtps_port27900_mutex': {'pids': {102}, 'identities': {identity_of(semaphore)}},
            'fastrtps_foreign': {'pids': {101}, 'identities': {identity_of(foreign)}},
        }
        live = {'ok': True, 'by_pid': {999: ['fastrtps_foreign']}, 'unreadable': [], 'error': None}
        record = cleanup_owned_fastrtps(self.directory, pre=pre, post=post, observed=observed,
                                        live=live, round_pids={101, 102})
        expected = ['fastrtps_abc123_el', 'fastrtps_owned', 'sem.fastrtps_port27900_mutex']
        self.assertEqual(record['owned'], expected)
        self.assertEqual(record['removed'], expected)
        self.assertFalse(record['skipped'])
        for name in ('fastrtps_old', 'fastrtps_unobserved', 'fastrtps_foreign'):
            self.assertTrue((self.directory / name).exists(), name)
        for name in expected:
            self.assertFalse((self.directory / name).exists(), name)
        self.assertEqual(record['kept']['fastrtps_unobserved'], 'not-observed')
        self.assertEqual(record['kept']['fastrtps_foreign'], 'still-in-use')
        self.assertEqual(record['live_users'], {'fastrtps_foreign': [999]})
        self.assertEqual(record['live_scan']['processes'], 1)
        self.assertEqual(record['live_scan']['references'], 1)
        self.assertEqual(record['pre']['names'], ['fastrtps_old'])
        self.assertEqual(record['post']['count'], 6)
        self.assertIn('ino', record['pre']['objects']['fastrtps_old'])
        self.assertIn('fastrtps_owned', record['post']['objects'])
        self.assertEqual(record['new'], sorted(set(post['objects']) - {'fastrtps_old'}))

    def test_snapshot_failure_skips_all_cleanup(self):
        new = self.directory / 'fastrtps_new'
        new.write_bytes(b'x')
        post = self.state()
        observed = {'fastrtps_new': {'pids': {101}, 'identities': {identity_of(new)}}}
        live = {'ok': True, 'by_pid': {}, 'unreadable': [], 'error': None}
        record = cleanup_owned_fastrtps(
            self.directory, pre=dict(ok=False, error='PermissionError: denied', objects={}),
            post=post, observed=observed, live=live, round_pids={101})
        self.assertEqual(record['skipped'], 'pre-snapshot-failed')
        self.assertEqual(record['removed'], [])
        self.assertTrue(new.exists())
        record = cleanup_owned_fastrtps(
            self.directory, pre=dict(ok=True, error=None, objects={}),
            post=dict(ok=False, error='PermissionError: denied', objects={}),
            observed=observed, live=live, round_pids={101})
        self.assertEqual(record['skipped'], 'post-snapshot-failed')
        self.assertEqual(record['removed'], [])
        self.assertTrue(new.exists())

    def test_incomplete_live_scan_skips_all_cleanup(self):
        pre = self.state()
        new = self.directory / 'fastrtps_new'
        new.write_bytes(b'x')
        post = self.state()
        observed = {'fastrtps_new': {'pids': {101}, 'identities': {identity_of(new)}}}
        live = {'ok': False, 'by_pid': {101: ['fastrtps_new']}, 'unreadable': [77],
                'error': '77: PermissionError: denied'}
        record = cleanup_owned_fastrtps(self.directory, pre=pre, post=post,
                                        observed=observed, live=live, round_pids={101})
        self.assertEqual(record['skipped'], 'live-scan-incomplete')
        self.assertEqual(record['removed'], [])
        self.assertEqual(record['kept']['fastrtps_new'], 'live-scan-incomplete')
        self.assertFalse(record['live_scan']['ok'])
        self.assertEqual(record['live_scan']['unreadable'], [77])
        self.assertTrue(new.exists())

    def test_reused_name_or_inode_is_never_cleaned(self):
        pre = dict(ok=True, error=None,
                   objects={'fastrtps_x': dict(dev=1, ino=10, mtime_ns=1)})
        post = dict(ok=True, error=None,
                    objects={'fastrtps_x': dict(dev=1, ino=11, mtime_ns=2)})
        observed = {'fastrtps_x': {'pids': {101}, 'identities': {(1, 11)}}}
        live = dict(ok=True, by_pid={}, unreadable=[], error=None)
        record, removable = plan_shm_cleanup(pre, post, observed, live, {101})
        self.assertEqual(record['reused'], [dict(name='fastrtps_x', reason='name-reused')])
        self.assertEqual(removable, {})
        pre = dict(ok=True, error=None,
                   objects={'fastrtps_old': dict(dev=1, ino=10, mtime_ns=1)})
        post = dict(ok=True, error=None,
                    objects={'fastrtps_new': dict(dev=1, ino=10, mtime_ns=2)})
        observed = {'fastrtps_new': {'pids': {101}, 'identities': {(1, 10)}}}
        record, removable = plan_shm_cleanup(pre, post, observed, live, {101})
        self.assertEqual(record['reused'], [dict(name='fastrtps_new', reason='inode-reused')])
        self.assertEqual(record['kept']['fastrtps_new'], 'inode-reused')
        self.assertEqual(removable, {})
        self.assertEqual(record['new'], ['fastrtps_new'])

    def test_identity_mismatch_and_foreign_observer_are_kept(self):
        pre = self.state()
        new = self.directory / 'fastrtps_new'
        new.write_bytes(b'x')
        post = self.state()
        identity = identity_of(new)
        live = dict(ok=True, by_pid={}, unreadable=[], error=None)
        cases = [
            ({'fastrtps_new': {'pids': {101}, 'identities': {(identity[0], identity[1] + 1)}}},
             'identity-unconfirmed'),
            ({'fastrtps_new': {'pids': {101}, 'identities': {identity,
                                                              (identity[0], identity[1] + 1)}}},
             'identity-unconfirmed'),
            ({'fastrtps_new': {'pids': {777}, 'identities': {identity}}},
             'observer-not-in-round'),
            ({'fastrtps_new': {'pids': set(), 'identities': set()}}, 'not-observed'),
        ]
        for observed, reason in cases:
            with self.subTest(reason=reason):
                record, removable = plan_shm_cleanup(pre, post, observed, live, {101})
                self.assertEqual(removable, {})
                self.assertEqual(record['kept']['fastrtps_new'], reason)
        foreign_live = dict(ok=True, by_pid={999: ['fastrtps_new']}, unreadable=[],
                            error=None)
        record, removable = plan_shm_cleanup(pre, post, {}, foreign_live, {101})
        self.assertEqual(removable, {})
        self.assertEqual(record['kept']['fastrtps_new'], 'still-in-use')
        self.assertEqual(record['live_users'], {'fastrtps_new': [999]})
        record = cleanup_owned_fastrtps(self.directory, pre=pre, post=post, observed={},
                                        live=live, round_pids={101})
        self.assertEqual(record['removed'], [])
        self.assertTrue(new.exists())

    def test_cleanup_rechecks_identity_immediately_before_unlink(self):
        pre = self.state()
        owned = self.directory / 'fastrtps_owned'
        owned.write_bytes(b'a')
        post = self.state()
        observed = {'fastrtps_owned': {'pids': {101}, 'identities': {identity_of(owned)}}}
        live = dict(ok=True, by_pid={}, unreadable=[], error=None)
        # Keep the old inode allocated so the replacement necessarily gets a
        # different inode, mimicking a name reuse between snapshot and unlink.
        fd = os.open(owned, os.O_RDONLY)
        try:
            owned.unlink()
            owned.write_bytes(b'b')
            self.assertNotEqual(identity_of(owned), (post['objects']['fastrtps_owned']['dev'],
                                                     post['objects']['fastrtps_owned']['ino']))
            record = cleanup_owned_fastrtps(self.directory, pre=pre, post=post,
                                            observed=observed, live=live, round_pids={101})
        finally:
            os.close(fd)
        self.assertEqual(record['owned'], ['fastrtps_owned'])
        self.assertEqual(record['removed'], [])
        self.assertEqual(record['kept']['fastrtps_owned'], 'identity-changed-before-unlink')
        self.assertTrue(owned.exists())


class ProcObservationTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.shm = self.root / 'shm'
        self.shm.mkdir()
        self.proc = self.root / 'proc'
        self.proc.mkdir()

    def test_maps_and_fd_reference_parsing(self):
        text = '\n'.join([
            '00400000-00401000 r-xp 00000000 00:00 0 /usr/bin/worker',
            f'7f0000000000-7f0000001000 rw-s 00000000 00:01 123 {self.shm}/fastrtps_port27900',
            f'7f0000001000-7f0000002000 rw-s 00000000 00:01 124 {self.shm}/fastrtps_abc_el (deleted)',
            f'7f0000002000-7f0000003000 rw-s 00000000 00:01 125 {self.shm}/sem.fastrtps_port27900_mutex (deleted)',
            '7f0000003000-7f0000004000 rw-s 00000000 00:01 126 /tmp/other',
        ]) + '\n'
        names, count = fastrtps_mapping_stats(text, self.shm)
        self.assertEqual(names, {'fastrtps_port27900', 'fastrtps_abc_el',
                                 'sem.fastrtps_port27900_mutex'})
        self.assertEqual(count, 3)
        self.assertEqual(fastrtps_mapping_names(text, self.shm), names)
        process = self.proc / '123'
        (process / 'fd').mkdir(parents=True)
        (process / 'maps').write_text(text)
        os.symlink(f'{self.shm}/fastrtps_from_fd (deleted)', process / 'fd' / '7')
        refs = proc_shm_references(123, self.shm, self.proc)
        self.assertTrue(refs['maps_ok'])
        self.assertTrue(refs['fds_ok'])
        self.assertFalse(refs['gone'])
        self.assertEqual(refs['mmap_regions'], 5)
        self.assertEqual(refs['shm_mappings'], 3)
        self.assertEqual(refs['names'], names | {'fastrtps_from_fd'})
        missing = proc_shm_references(999, self.shm, self.proc)
        self.assertTrue(missing['gone'])

    def test_proc_references_requires_complete_scan(self):
        readable = self.proc / '123'
        (readable / 'fd').mkdir(parents=True)
        (readable / 'maps').write_text(
            f'7f00-7f10 rw-s 00000000 00:01 7 {self.shm}/fastrtps_port27900\n')
        blocked = self.proc / '124'
        (blocked / 'fd').mkdir(parents=True)
        (blocked / 'maps').mkdir()  # read_text raises IsADirectoryError
        zombie = self.proc / '125'
        zombie.mkdir()
        (zombie / 'stat').write_text('125 (defunct) Z 1 1 1 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1\n')
        scan = proc_references(self.shm, self.proc)
        self.assertFalse(scan['ok'])
        self.assertEqual(scan['unreadable'], [124])
        self.assertEqual(scan['by_pid'], {123: ['fastrtps_port27900']})
        self.assertIn('124', scan['error'])
        (blocked / 'maps').rmdir()
        (blocked / 'maps').write_text('')
        scan = proc_references(self.shm, self.proc)
        self.assertTrue(scan['ok'])
        self.assertEqual(scan['unreadable'], [])
        self.assertEqual(scan['by_pid'], {123: ['fastrtps_port27900']})
        self.assertFalse(proc_references(self.shm, self.root / 'no-proc')['ok'])
        empty = self.root / 'empty-proc'
        empty.mkdir()
        scan = proc_references(self.shm, empty)
        self.assertFalse(scan['ok'])
        self.assertIn('no numeric PID', scan['error'])

    def test_futex_waiters_from_wchan_and_syscall(self):
        tasks = self.proc / '321' / 'task'
        for tid in ('321', '322', '323'):
            (tasks / tid).mkdir(parents=True)
        (tasks / '321' / 'wchan').write_text('futex_wait_queue_me\n')
        (tasks / '321' / 'syscall').write_text('202 0x0 0x1 0x2 0x3 0x4 0x5\n')
        (tasks / '322' / 'wchan').write_text('0\n')
        (tasks / '322' / 'syscall').write_text('202 0x0 0x1 0x2 0x3 0x4 0x5\n')
        (tasks / '323' / 'wchan').write_text('do_epoll_wait\n')
        (tasks / '323' / 'syscall').write_text('232 0x0 0x1 0x2 0x3 0x4 0x5\n')
        if os.uname().machine.lower() in bench_module._FUTEX_SYSCALLS:
            futex_nr = next(iter(bench_module._FUTEX_SYSCALLS[os.uname().machine.lower()]))
            (tasks / '322' / 'syscall').write_text(f'{futex_nr} 0x0 0x1 0x2 0x3 0x4 0x5\n')
        self.assertEqual(proc_futex_waiters(321, self.proc), 2)
        self.assertIsNone(proc_futex_waiters(999, self.proc))

    def test_observation_aggregation_and_shutdown_peaks(self):
        rows = {1: {'refs': {'shm_mappings': 2, 'mmap_regions': 10}, 'futex': 1},
                2: {'refs': {'shm_mappings': 1, 'mmap_regions': 8}, 'futex': 0}}
        self.assertEqual(observation_totals(rows),
                         {'shm_maps': 3, 'mmap_regions': 18, 'futex_waiters': 1})
        rows[2]['refs']['mmap_regions'] = None
        rows[2]['futex'] = None
        totals = observation_totals(rows)
        self.assertEqual(totals['shm_maps'], 3)
        self.assertIsNone(totals['mmap_regions'])
        self.assertIsNone(totals['futex_waiters'])
        self.assertEqual(observation_totals({}),
                         {'shm_maps': None, 'mmap_regions': None, 'futex_waiters': None})
        observations = [
            dict(ns=1, alive=[1], shm_maps=2, mmap_regions=10, futex_waiters=1),
            dict(ns=2, alive=[1], shm_maps=1, mmap_regions=12, futex_waiters=3),
            dict(ns=3, alive=[], shm_maps=0, mmap_regions=0, futex_waiters=0),
        ]
        summary = shutdown_summary(observations)
        self.assertEqual(summary['peak_shm_mappings'], 2)
        self.assertEqual(summary['peak_mmap_regions'], 12)
        self.assertEqual(summary['peak_futex_waiters'], 3)
        self.assertEqual(summary['observations'], observations)
        empty = shutdown_summary([])
        self.assertIsNone(empty['peak_shm_mappings'])
        self.assertIsNone(empty['peak_mmap_regions'])
        self.assertIsNone(empty['peak_futex_waiters'])


if __name__ == '__main__':
    unittest.main()
