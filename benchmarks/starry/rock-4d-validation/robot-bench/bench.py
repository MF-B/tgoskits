"""Local supervisor. No ROS daemon, physical devices or privileges required."""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import random
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from telemetry import snapshot
from workload import parse_size, profile, specs, topology
from verify import audit, check, events

HERE = Path(__file__).resolve().parent
NS = 1_000_000_000
now = time.monotonic_ns
SHM_DIR = Path('/dev/shm')
SHM_FILE_PREFIX = 'fastrtps_'


def shm_port_names(directory=SHM_DIR):
    """Names of Fast DDS shared-memory files in `directory`."""
    try:
        names = os.listdir(directory)
    except OSError:
        return set()
    return {name for name in names
            if name.startswith(SHM_FILE_PREFIX) or name.startswith('sem.' + SHM_FILE_PREFIX)}


def cleanup_fastrtps_ports(before, directory=SHM_DIR):
    """Remove Fast DDS shared-memory files created during this round.

    Fast DDS can leave `fastrtps_port<N>` and `fastrtps_<guid>` segments behind
    when StarryOS skips participant teardown (20-participant fast exit). Only
    files that were absent from `before` are removed; pre-existing files are kept.
    """
    removed = []
    for name in sorted(shm_port_names(directory) - set(before)):
        try:
            (Path(directory) / name).unlink()
            removed.append(name)
        except FileNotFoundError:
            pass
        except OSError:
            pass
    return removed


def options(argv):
    parser = argparse.ArgumentParser(prog='robot-bench', description=__doc__,
        formatter_class=argparse.ArgumentDefaultsHelpFormatter, epilog='Offline check: robot-bench verify RESULT_DIR')
    parser.add_argument('--mode', choices=['ipc', 'concurrent', 'restart', 'recovery', 'soak'], required=True)
    parser.add_argument('--transport', choices=['udp', 'shm'], default='udp', help='only this Fast DDS transport')
    parser.add_argument('--qos', choices=['best_effort', 'reliable'], default='reliable', help='volatile, keep last')
    parser.add_argument('--depth', type=int,
                        help='history depth per endpoint (default 8; mixed defaults to 32)')
    parser.add_argument('--duration', type=float, help='seconds per window (ipc/concurrent 5, restart/recovery 2, soak 60)')
    parser.add_argument('--cycles', type=int, help='restart rounds or recovery injections, default 1')
    parser.add_argument('--executor', choices=['single', 'multi'], default='single', help='one or two spinner threads')
    parser.add_argument('--domain', type=int, default=82, help='isolated ROS domain ID, 0..100')
    parser.add_argument('--output', type=Path, help='new result directory, must not exist')
    parser.add_argument('--spool-dir', type=Path,
                        help='run in a temporary directory here (e.g. /tmp) and copy results to --output afterwards')
    parser.add_argument('--max-loss-pct', type=float, help='reject loss above this percentage, default 0 except recovery')
    parser.add_argument('--ready-timeout', type=float, default=45, help='discovery deadline in seconds')
    parser.add_argument('--stagger-ms', type=int, default=150, help='delay between worker launches, use 0 for simultaneous startup')
    parser.add_argument('--stall-timeout', type=float, default=8, help='executor heartbeat deadline in seconds')
    parser.add_argument('--stop-timeout', type=float, default=12, help='graceful shutdown deadline in seconds')
    parser.add_argument('--interval', type=float, default=2, help='resource sampling period in seconds')
    ipc = parser.add_argument_group('IPC only (one writer plus independent readers)')
    ipc.add_argument('--size', type=parse_size, help='payload bytes including header, e.g. 512, 900K, 1M (default 1M)')
    ipc.add_argument('--rate', type=float, help='target publications/s (default 10)')
    ipc.add_argument('--subscribers', type=int, help='1..3 readers (default 1)')
    graph = parser.add_argument_group('robot workload')
    graph.add_argument('--workload', choices=['light', 'mixed'], help='light lifecycle tests or full sensor traffic')
    graph.add_argument('--processes', type=int, help='1..20 groups (default 10), one worker per group unless composed')
    graph.add_argument('--layout', choices=['processes', 'composed'], help='processes or all nodes in one executor')
    graph.add_argument('--target', help='recovery node, e.g. feedback, lidar or random (default random)')
    graph.add_argument('--seed', type=int, help='recovery random seed (default 42)')
    graph.add_argument('--signal', choices=['int', 'term', 'kill'], help='signal for recovery victim (default kill)')
    args = parser.parse_args(argv)
    is_ipc = args.mode == 'ipc'
    if is_ipc and any(x is not None for x in (args.workload, args.processes, args.layout)):
        parser.error('--workload/--processes/--layout apply to the robot graph only')
    if not is_ipc and any(x is not None for x in (args.size, args.rate, args.subscribers)):
        parser.error('--size/--rate/--subscribers require --mode ipc')
    if args.mode != 'recovery' and any(x is not None for x in (args.target, args.signal, args.seed)):
        parser.error('--target/--signal/--seed require --mode recovery')
    if args.cycles is not None and args.mode not in ('restart', 'recovery'):
        parser.error('--cycles requires restart or recovery')
    if args.mode == 'recovery' and args.max_loss_pct is not None:
        parser.error('use ipc to measure loss without an intentional process outage')
    out = args.output
    del args.output
    cfg = vars(args)
    for key, default in dict(size=1 << 20, rate=10, subscribers=1, processes=10, layout='processes',
                             workload='light', target='random', seed=42, signal='kill', cycles=1,
                             duration={'restart': 2, 'recovery': 2, 'soak': 60}.get(args.mode, 5),
                             max_loss_pct=0).items():
        if cfg[key] is None:
            cfg[key] = default
    if cfg['depth'] is None:
        cfg['depth'] = 32 if (not is_ipc and cfg['workload'] == 'mixed') else 8
    for key, low, high in [('depth', 1, 64), ('subscribers', 1, 3), ('processes', 1, 20),
                           ('cycles', 1, 10000), ('rate', 1, 1000), ('duration', 1, 86400),
                           ('domain', 0, 100), ('max_loss_pct', 0, 100), ('interval', .25, 300),
                           ('stagger_ms', 0, 5000),
                           ('ready_timeout', 1, 600), ('stall_timeout', 1, 600), ('stop_timeout', 1, 600)]:
        if not low <= cfg[key] <= high:
            parser.error(f'--{key.replace("_", "-")} must be in [{low}, {high}]')
    if args.mode == 'recovery':
        nodes, groups = topology(cfg)
        if len(groups) < 2 or args.target not in (*nodes, 'random'):
            parser.error('recovery requires at least two separate workers and a valid --target')
    return cfg, out


def save(path, obj):
    path.write_text(json.dumps(obj, indent=2, allow_nan=False) + '\n')


class Worker:
    def __init__(self, directory, command, env, slot, generation):
        self.slot = slot
        self.path = directory / f'w{slot}-g{generation}.log'
        self.ready = self.tick = None
        self.waiting = 'starting'
        self.pending = b''
        with self.path.open('xb') as log:
            self.reader = self.path.open('rb', buffering=0)
            cpus = os.environ.get('ROBOT_BENCH_WORKER_CPUS')
            preexec = (lambda: os.sched_setaffinity(0, {int(x) for x in cpus.split(',')})) if cpus else None
            self.proc = subprocess.Popen(command, env=env, stdin=subprocess.PIPE,
                                         stdout=log, stderr=subprocess.STDOUT,
                                         preexec_fn=preexec)
        self.record = dict(slot=slot, generation=generation, pid=self.proc.pid)

    def update(self):
        # A partial final line is retried on the next iteration. No assumption
        # about the order in which stdout and stderr become readable.
        chunk = self.reader.read(65536)
        if chunk:
            lines = (self.pending + chunk).split(b'\n')
            self.pending = lines.pop()
            for line in lines:
                if line.startswith(b'WAIT '):
                    self.waiting = line[5:].decode(errors='replace').strip()
            for row in events(lines):
                if row['event'] == 'ready':
                    self.ready = row['ns']
                elif row['event'] == 'tick':
                    self.tick = row
        if self.proc.poll() is not None:
            raise RuntimeError(f'{self.path.name} exited early ({self.proc.returncode})')

    def release(self, start, end):
        self.record.update(start_ns=start, end_ns=end)
        self.proc.stdin.write(f'{start} {end}\n'.encode())
        self.proc.stdin.close()

    def stop(self, sig):
        check(self.proc.poll() is None, f'unexpected exit: {self.path.name}')
        self.record.update(signal=int(sig), signal_ns=now())
        self.proc.send_signal(sig)

    def reap(self, limit):
        rc = self.proc.wait(timeout=max(.05, (limit - now()) / NS))
        self.reader.close()
        self.record.update(exit=rc, reaped_ns=now())
        expected = -signal.SIGKILL if self.record['signal'] == signal.SIGKILL else 0
        check(rc == expected, f'{self.path.name} exit {rc}, expected {expected}')


class Round:
    def __init__(self, root, cfg, number, env, namespace):
        self.cfg = cfg
        self.directory = root / f'round-{number:04d}'
        self.directory.mkdir()
        self.namespace = namespace
        self.env = env
        self.nodes, self.groups = topology(cfg)
        self.active = {}
        self.records = []
        self.windows = []
        self.next_sample = 0
        self.next_report = 0
        self.cleanup_record = {}

    def spawn(self, slot, generation):
        args = [str(HERE / 'robot-worker'), self.namespace, str(generation), self.cfg['qos'],
                str(self.cfg['depth']), self.cfg['executor'], *specs(self.nodes, self.groups[slot])]
        child = Worker(self.directory, args, self.env, slot, generation)
        self.active[slot] = child
        self.records.append(child.record)

    def sample(self, phase):
        row = snapshot([c.proc.pid for c in self.active.values()])
        row['phase'] = phase
        self.samples.write(json.dumps(row, separators=(',', ':')) + '\n')
        self.samples.flush()
        self.next_sample = row['monotonic_ns'] + int(self.cfg['interval'] * NS)

    def pump(self):
        for child in self.active.values():
            child.update()
            if 'start_ns' in child.record:
                heartbeat = child.tick['ns'] if child.tick else child.record['start_ns']
                check(now() - heartbeat < self.cfg['stall_timeout'] * NS,
                      f'executor stopped reporting: {child.path.name}')

    def wait(self, predicate, seconds, message):
        limit = now() + seconds * NS
        while True:
            self.pump()
            if predicate():
                return
            if now() >= limit:
                missing = [f'{c.path.name} {c.waiting}' for c in self.active.values() if not c.ready]
                raise TimeoutError(' '.join([message, *missing]))
            time.sleep(.04)

    def window(self, index):
        self.wait(lambda: all(c.ready for c in self.active.values()), self.cfg['ready_timeout'],
                  'ROS discovery timed out, inspect worker logs and DDS profile')
        self.sample('ready')
        start = now() + 150_000_000
        end = start + round(self.cfg['duration'] * NS)
        recovery = self.cfg['mode'] == 'recovery'
        for c in self.active.values():
            if 'start_ns' not in c.record:
                c.release(start, (1 << 63) - 1 if recovery else end)
        baseline = {slot: c.tick['counts'] if c.tick else [[0, 0]] * len(self.groups[slot])
                    for slot, c in self.active.items()}
        self.windows.append(dict(start_ns=start, end_ns=end))
        print(f'WINDOW {index} ready={len(self.active)} duration={self.cfg["duration"]}s', flush=True)
        self.next_report = start + 15 * NS
        last = {(i, j): (sum(pair), start) for i, counts in baseline.items() for j, pair in enumerate(counts)}
        while now() < end:
            self.pump()
            for i, c in self.active.items():
                if not c.tick:
                    continue
                for j, pair in enumerate(c.tick['counts']):
                    count, since = last[i, j]
                    if sum(pair) > count:
                        last[i, j] = (sum(pair), c.tick['ns'])
                    else:
                        check(now() - since <= self.cfg['stall_timeout'] * NS,
                              f'message flow stalled: {self.groups[i][j]}')
            if now() >= self.next_sample:
                self.sample('running')
            if now() >= self.next_report:
                print(f'ALIVE window={index} elapsed_s={(now()-start)/NS:.1f}', flush=True)
                self.next_report += 15 * NS
            time.sleep(.05)
        self.sample('measured')
        if recovery:
            # Verify actual messages on every stage before cutting another worker.
            def moving():
                return all(c.tick and c.tick['ns'] >= end and all(
                    sum(row) > sum(old) for row, old in zip(c.tick['counts'], baseline[i]))
                    for i, c in self.active.items())
            self.wait(moving, self.cfg['stall_timeout'], 'pipeline failed to recover')
        else:
            self.wait(lambda: now() >= end + 500_000_000,
                      self.cfg['stop_timeout'], 'drain deadline')

    def inject(self, index, rng):
        target = self.cfg['target']
        slot = (rng.randrange(len(self.groups)) if target == 'random' else
                next(i for i, group in enumerate(self.groups) if target in group))
        victim = self.active[slot]
        sig = {'int': signal.SIGINT, 'term': signal.SIGTERM, 'kill': signal.SIGKILL}[self.cfg['signal']]
        print(f'INJECT {index} slot={slot} pid={victim.proc.pid} signal={sig.name}', flush=True)
        victim.stop(sig)
        victim.reap(now() + self.cfg['stop_timeout'] * NS)
        del self.active[slot]
        # At least one periodic source is outside every possible victim group.
        # Check fresh publications as well as executor activity during the outage.
        def surviving_sent():
            return sum(c.tick['counts'][j][0] for i, c in self.active.items()
                       for j, name in enumerate(self.groups[i]) if self.nodes[name]['rate'])
        sent = surviving_sent()
        self.wait(lambda: all(c.tick and c.tick['ns'] > victim.record['reaped_ns']
                              for c in self.active.values()) and surviving_sent() > sent,
                  self.cfg['stall_timeout'], 'survivors stopped reporting or publishing')
        self.sample('outage')
        self.spawn(slot, index)

    def cleanup(self):
        for c in self.active.values():
            if c.proc.poll() is None:
                c.proc.kill()
        for c in self.active.values():
            c.proc.wait(timeout=5)
            c.reader.close()
            c.proc.stdin.close()

    def run(self, number):
        self.shm_before = shm_port_names()
        with (self.directory / 'resources.jsonl').open('x') as self.samples:
            self.sample('before')
            try:
                for slot in range(len(self.groups)):
                    if slot and self.cfg['stagger_ms']:
                        time.sleep(self.cfg['stagger_ms'] / 1000)
                        self.pump()
                    self.spawn(slot, 0)
                self.window(0)
                if self.cfg['mode'] == 'recovery':
                    rng = random.Random(self.cfg['seed'])
                    for i in range(1, self.cfg['cycles'] + 1):
                        self.inject(i, rng)
                        self.window(i)
                limit = now() + self.cfg['stop_timeout'] * NS
                for c in self.active.values():
                    c.stop(signal.SIGTERM if number % 2 == 0 else signal.SIGINT)
                for c in self.active.values():
                    c.reap(limit)
                self.active.clear()
                removed = cleanup_fastrtps_ports(self.shm_before)
                if removed:
                    self.cleanup_record['shm_removed'] = removed
                    print('CLEANED_SHM ' + ' '.join(removed), flush=True)
                self.sample('after')
                leaked = [r['pid'] for r in self.records if Path(f"/proc/{r['pid']}").is_dir()]
                check(not leaked, f'worker pid still present after wait: {leaked}')
            finally:
                self.cleanup()
                save(self.directory / 'processes.json', dict(workers=self.records, windows=self.windows,
                                                              cleanup=self.cleanup_record))


def main(argv):
    cfg, output = options(argv)
    spool_dir = cfg.pop('spool_dir', None)
    run_id = 'rb_' + secrets.token_hex(6)
    final_root = (output or Path.cwd() / run_id).resolve()
    if spool_dir:
        if not spool_dir.is_dir():
            raise ValueError(f'spool directory does not exist: {spool_dir}')
        if final_root.exists():
            raise FileExistsError(f'{final_root} already exists')
        root = Path(tempfile.mkdtemp(prefix='rb_', dir=spool_dir)).resolve()
    else:
        root = final_root
        root.mkdir(parents=True, exist_ok=False)
    print('RESULTS', final_root, flush=True)
    worker = HERE / 'robot-worker'
    check(os.access(worker, os.X_OK), 'install robot-worker next to robot-bench')
    nodes, groups = topology(cfg)
    xml = root / 'transport.xml'
    xml.write_text(profile(cfg, len(groups)))
    env = {k: v for k, v in os.environ.items() if not k.startswith(('FASTRTPS_', 'FASTDDS_', 'RMW_FASTRTPS_', 'ROS_DISCOVERY_SERVER'))}
    # Humble's localhost override adds UDP and SHM even to an explicit XML
    # profile. Enforce locality in the profile itself to keep both runs separate.
    env.pop('SKIP_DEFAULT_XML', None)
    env.update(ROS_DOMAIN_ID=str(cfg['domain']), ROS_LOCALHOST_ONLY='0',
               RMW_IMPLEMENTATION='rmw_fastrtps_cpp', RMW_FASTRTPS_PUBLICATION_MODE='SYNCHRONOUS',
               FASTRTPS_DEFAULT_PROFILES_FILE=str(xml), FASTDDS_DEFAULT_PROFILES_FILE=str(xml),
               ROS_LOG_DIR=str(root / 'ros'), RCUTILS_COLORIZED_OUTPUT='0')
    save(root / 'manifest.json', dict(version=1, run_id=run_id, config=cfg, groups=groups, nodes=nodes,
         host=list(os.uname()), worker_sha256=sha256(worker.read_bytes()).hexdigest(),
         localhost_only=env['ROS_LOCALHOST_ONLY'], publication=env['RMW_FASTRTPS_PUBLICATION_MODE'],
         profile_sha256=sha256(xml.read_bytes()).hexdigest(), rmw=env['RMW_IMPLEMENTATION']))
    print(f"CONFIG mode={cfg['mode']} transport={cfg['transport']} qos={cfg['qos']} "
          f"processes={len(groups)} nodes={len(nodes)}", flush=True)
    count = cfg['cycles'] if cfg['mode'] == 'restart' else 1
    for number in range(1, count + 1):
        print(f'ROUND {number}/{count}', flush=True)
        Round(root, cfg, number, env, f'/{run_id}/r{number}').run(number)
    result = audit(root)
    save(root / 'summary.json', result)
    for row in result['rounds'][-1]['edges']:
        print('LINK', json.dumps(row, separators=(',', ':')))
    for i, row in enumerate(result['rounds'], 1):
        for violation in row['violations']:
            print(f'round {i}: {violation}', file=sys.stderr)
    if spool_dir:
        # Measured logs live on tmpfs so SD-card writeback cannot pause the
        # workers mid-window. Persist the complete result directory only after
        # all workers have exited and the audit has finished.
        final_root.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(root, final_root)
        shutil.rmtree(root)
    print(f"{result['status']} rounds={count} results={final_root}", flush=True)
    return 0 if result['status'] == 'PASS' else 1


def interrupt(_sig, _frame):
    raise KeyboardInterrupt


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, interrupt)
    try:
        sys.exit(main(sys.argv[1:]))
    except KeyboardInterrupt:
        sys.exit('INTERRUPTED')
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
        sys.exit(f'FAIL {exc}')
