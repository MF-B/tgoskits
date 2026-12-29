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
from workload import TEMPLATE_VERSION, parse_size, profile, specs, topology
from verify import audit, check, events

HERE = Path(__file__).resolve().parent
NS = 1_000_000_000
now = time.monotonic_ns
SHM_DIR = Path('/dev/shm')
SHM_FILE_PREFIX = 'fastrtps_'
SHM_SEM_PREFIX = 'sem.' + SHM_FILE_PREFIX
PROC_DIR = Path('/proc')
STARRY_RELEASE = '10.0.0'


def is_fastrtps_name(name):
    return name.startswith(SHM_FILE_PREFIX) or name.startswith(SHM_SEM_PREFIX)


def fastrtps_state(directory=SHM_DIR):
    """Snapshot Fast DDS shared-memory objects with their unstable identities.

    An unreadable directory is reported as ok=False instead of an empty set: a
    failed baseline must never make every pre-existing object look newly created.
    """
    directory = Path(directory)
    try:
        names = os.listdir(directory)
    except OSError as exc:
        return dict(ok=False, error=f'{type(exc).__name__}: {exc}', objects={})
    objects = {}
    for name in sorted(names):
        if not is_fastrtps_name(name):
            continue
        try:
            status = os.lstat(directory / name)
        except FileNotFoundError:
            continue  # Removed between listdir and lstat.
        except OSError as exc:
            return dict(ok=False, error=f'{type(exc).__name__}: {exc}', objects={})
        objects[name] = dict(dev=status.st_dev, ino=status.st_ino,
                             mtime_ns=status.st_mtime_ns)
    return dict(ok=True, error=None, objects=objects)


def state_record(state):
    """Compact JSON-ready view of a fastrtps_state() snapshot."""
    objects = state.get('objects', {})
    return dict(ok=bool(state.get('ok')), error=state.get('error'),
                count=len(objects), names=sorted(objects),
                objects={name: dict(dev=item['dev'], ino=item['ino'],
                                    mtime_ns=item['mtime_ns'])
                         for name, item in sorted(objects.items())})


def _shm_reference_name(target, directory=SHM_DIR):
    """Name of the Fast DDS object in a maps path or fd target, if any."""
    directory = os.path.abspath(os.fspath(directory))
    prefix = directory.rstrip(os.sep) + os.sep
    path = target.strip()
    if path.endswith(' (deleted)'):
        path = path[:-len(' (deleted)')]
    if not path.startswith(prefix):
        return None
    name = path[len(prefix):]
    return name if name and os.sep not in name and is_fastrtps_name(name) else None


def fastrtps_mapping_stats(text, directory=SHM_DIR):
    """Return (distinct names, mapping count) referenced by /proc maps text."""
    names, count = set(), 0
    for line in text.splitlines():
        fields = line.split(maxsplit=5)
        if len(fields) != 6:
            continue
        name = _shm_reference_name(fields[5], directory)
        if name:
            names.add(name)
            count += 1
    return names, count


def fastrtps_mapping_names(text, directory=SHM_DIR):
    """Distinct Fast DDS object names mapped in /proc/<pid>/maps text."""
    return fastrtps_mapping_stats(text, directory)[0]


def proc_shm_references(pid, directory=SHM_DIR, proc_dir=PROC_DIR):
    """Objects one process maps or has open, read from /proc/<pid>.

    Entries ending in " (deleted)" are included: an unlinked segment stays
    visible in maps while it is still mapped. `maps_ok`/`fds_ok` report which
    sources were readable and `gone` means the PID disappeared mid-scan.
    """
    root = Path(proc_dir) / str(pid)
    result = dict(names=set(), maps_ok=False, fds_ok=False,
                  mmap_regions=None, shm_mappings=None, gone=False, error=None)
    errors = []
    try:
        text = (root / 'maps').read_text(errors='replace')
        names, count = fastrtps_mapping_stats(text, directory)
        result['names'].update(names)
        result['mmap_regions'] = len(text.splitlines())
        result['shm_mappings'] = count
        result['maps_ok'] = True
    except OSError as exc:
        if not root.is_dir():
            result['gone'] = True
            return result
        errors.append(f'maps: {type(exc).__name__}: {exc}')
    try:
        for fd in os.listdir(root / 'fd'):
            try:
                target = os.readlink(root / 'fd' / fd)
            except OSError:
                continue  # FD closed between listdir and readlink.
            name = _shm_reference_name(target, directory)
            if name:
                result['names'].add(name)
        result['fds_ok'] = True
    except OSError as exc:
        if not root.is_dir():
            result['gone'] = True
            return result
        errors.append(f'fd: {type(exc).__name__}: {exc}')
    if errors:
        result['error'] = '; '.join(errors)
    return result


def _is_zombie(proc_root):
    try:
        stat = (proc_root / 'stat').read_bytes().rpartition(b')')[2].split()
    except OSError:
        return False
    return bool(stat) and stat[0] in (b'Z', b'X')


def proc_references(directory=SHM_DIR, proc_dir=PROC_DIR):
    """Scan every visible process for Fast DDS SHM references.

    `ok` is true only when all live processes could be inspected through both
    maps and open FDs. Otherwise an unknown foreign user may exist and cleanup
    must skip every object. PIDs that disappear during the scan are ignored.
    """
    root = Path(proc_dir)
    try:
        entries = sorted(int(name) for name in os.listdir(root) if name.isdigit())
    except OSError as exc:
        return dict(ok=False, by_pid={}, unreadable=[],
                    error=f'{type(exc).__name__}: {exc}')
    if not entries:
        return dict(ok=False, by_pid={}, unreadable=[],
                    error='no numeric PID entries in proc directory')
    by_pid, unreadable, errors = {}, [], []
    for pid in entries:
        refs = proc_shm_references(pid, directory, proc_dir)
        if refs['gone']:
            continue
        if not (refs['maps_ok'] and refs['fds_ok']):
            if _is_zombie(root / str(pid)):
                continue
            unreadable.append(pid)
            if refs['error']:
                errors.append(f"{pid}: {refs['error']}")
            continue
        if refs['names']:
            by_pid[pid] = sorted(refs['names'])
    return dict(ok=not unreadable, by_pid=by_pid, unreadable=unreadable,
                error='; '.join(errors) if errors else None)


_FUTEX_SYSCALLS = {'x86_64': {'202'}, 'amd64': {'202'}, 'aarch64': {'98'},
                   'arm64': {'98'}, 'riscv64': {'98'}, 'i386': {'240'},
                   'i686': {'240'}, 'armv7l': {'240'}, 'armv8l': {'240'}}


def proc_futex_waiters(pid, proc_dir=PROC_DIR):
    """Count threads of `pid` sleeping in a futex, or None when unobservable.

    Reads /proc/<pid>/task/<tid>/wchan (symbol contains "futex") and the
    current syscall number. StarryOS may not expose these files; then the
    observation is None rather than zero.
    """
    tasks = Path(proc_dir) / str(pid) / 'task'
    try:
        tids = [name for name in os.listdir(tasks) if name.isdigit()]
    except OSError:
        return None
    try:
        syscalls = _FUTEX_SYSCALLS.get(os.uname().machine.lower(), set())
    except AttributeError:  # os.uname is unavailable outside POSIX.
        syscalls = set()
    readable = waiters = 0
    for tid in tids:
        task = tasks / tid
        observed = waiting = False
        try:
            wchan = (task / 'wchan').read_text(errors='replace').strip()
            observed = True
            waiting = 'futex' in wchan.lower()
        except OSError:
            pass
        try:
            fields = (task / 'syscall').read_text(errors='replace').split()
            observed = True
            if fields and fields[0] in syscalls:
                waiting = True
        except OSError:
            pass
        if observed:
            readable += 1
            waiters += int(waiting)
    return waiters if readable else None


def _sum_optional(values):
    values = list(values)
    # No worker rows means nothing was observed, not "observed zero".
    return None if not values or any(value is None for value in values) else sum(values)


def observation_totals(rows):
    """Aggregate per-PID probe rows for one resource sample."""
    values = list(rows.values())
    return dict(shm_maps=_sum_optional(row['refs']['shm_mappings'] for row in values),
                mmap_regions=_sum_optional(row['refs']['mmap_regions'] for row in values),
                futex_waiters=_sum_optional(row['futex'] for row in values))


def shutdown_summary(observations):
    """Summarize mmap/futex observations taken while workers are stopping."""
    def peak(key):
        values = [row[key] for row in observations if row.get(key) is not None]
        return max(values) if values else None
    return dict(observations=list(observations),
                peak_shm_mappings=peak('shm_maps'),
                peak_mmap_regions=peak('mmap_regions'),
                peak_futex_waiters=peak('futex_waiters'))


def warmup_enabled(mode, qos, release=None):
    """Whether a run should send pre-window seq=0 warmup frames.

    auto keeps the historical Linux best_effort warmup; `on` explicitly asks
    for it on real Linux; `off` is a cold start. StarryOS (release 10.0.0) is
    always gated off, even for `on`, and reliable never needs a warmup.
    """
    release = os.uname().release if release is None else release
    if qos != 'best_effort' or mode == 'off' or release == STARRY_RELEASE:
        return False
    return mode in ('auto', 'on')


def starry_fast_exit_enabled(requested, release=None):
    """Fast exit is opt-in and only takes effect on StarryOS."""
    release = os.uname().release if release is None else release
    return bool(requested) and release == STARRY_RELEASE


def _observed_record(observed):
    return {'objects': {
        name: dict(pids=sorted(item.get('pids', ())),
                   identities=[list(x) for x in sorted(item.get('identities', ()))])
        for name, item in sorted(observed.items())}}


def plan_shm_cleanup(pre, post, observed, live, round_pids=()):
    """Ownership-checked cleanup plan for Fast DDS SHM objects.

    A newly appearing name is removable only when:
      * pre and post snapshots both succeeded;
      * it was absent from the pre snapshot and did not reuse a pre name/inode;
      * a worker of this round was observed mapping/opening that exact inode;
      * a complete /proc scan shows no live process still using it.
    Every other new object is kept with a reason; any global uncertainty skips
    all removals. Returns (record, {name: (dev, ino)} of removable objects).
    """
    round_pids = set(round_pids)
    live_by_pid = live.get('by_pid', {})
    record = dict(pre=state_record(pre), post=state_record(post),
                  new=[], reused=[], owned=[], removed=[], kept={}, skipped=None,
                  live_users={}, observed=_observed_record(observed),
                  live_scan=dict(ok=bool(live.get('ok')),
                                 unreadable=sorted(live.get('unreadable', ())),
                                 error=live.get('error'),
                                 processes=len(live_by_pid),
                                 references=sum(len(names) for names in live_by_pid.values())))
    if not pre.get('ok'):
        record['skipped'] = 'pre-snapshot-failed'
        return record, {}
    if not post.get('ok'):
        record['skipped'] = 'post-snapshot-failed'
        return record, {}
    pre_objects, post_objects = pre.get('objects', {}), post.get('objects', {})
    pre_identities = {(item['dev'], item['ino']) for item in pre_objects.values()}
    new = sorted(set(post_objects) - set(pre_objects))
    record['new'] = new
    reused = {}
    for name in sorted(set(post_objects) & set(pre_objects)):
        old, current = pre_objects[name], post_objects[name]
        if (old['dev'], old['ino']) != (current['dev'], current['ino']):
            reused[name] = 'name-reused'
    for name in new:
        current = post_objects[name]
        if (current['dev'], current['ino']) in pre_identities:
            reused[name] = 'inode-reused'
    record['reused'] = [dict(name=name, reason=reason) for name, reason in sorted(reused.items())]
    if not live.get('ok'):
        record['skipped'] = 'live-scan-incomplete'
        record['kept'] = {name: 'live-scan-incomplete' for name in new}
        return record, {}
    by_pid = live_by_pid
    users = {name: sorted(pid for pid, names in by_pid.items() if name in names)
             for name in new}
    record['live_users'] = {name: pids for name, pids in users.items() if pids}
    removable = {}
    for name in new:
        if name in reused:
            record['kept'][name] = reused[name]
            continue
        item = observed.get(name, {})
        pids = set(item.get('pids', ()))
        identities = {tuple(x) for x in item.get('identities', ())}
        current = post_objects[name]
        identity = (current['dev'], current['ino'])
        if users.get(name):
            record['kept'][name] = 'still-in-use'
        elif not pids:
            record['kept'][name] = 'not-observed'
        elif not pids <= round_pids:
            record['kept'][name] = 'observer-not-in-round'
        elif len(identities) != 1 or identity not in identities:
            record['kept'][name] = 'identity-unconfirmed'
        else:
            removable[name] = identity
    record['owned'] = sorted(removable)
    return record, removable


def cleanup_owned_fastrtps(directory=SHM_DIR, *, pre, post, observed, live=None,
                           round_pids=(), proc_dir=PROC_DIR):
    """Remove only Fast DDS SHM objects confirmed to belong to this round.

    Rechecks dev/inode immediately before unlink so a name replaced after the
    post snapshot is not deleted. When ownership or live-user state is
    uncertain, nothing is removed; the reason is recorded in the returned dict.
    """
    directory = Path(directory)
    if live is None:
        live = proc_references(directory, proc_dir)
    record, removable = plan_shm_cleanup(pre, post, observed, live, round_pids)
    for name, identity in sorted(removable.items()):
        path = directory / name
        try:
            status = os.lstat(path)
        except FileNotFoundError:
            record['kept'][name] = 'vanished-before-unlink'
            continue
        except OSError as exc:
            record['kept'][name] = f'stat-failed:{type(exc).__name__}'
            continue
        if (status.st_dev, status.st_ino) != identity:
            record['kept'][name] = 'identity-changed-before-unlink'
            continue
        try:
            path.unlink()
        except FileNotFoundError:
            record['kept'][name] = 'vanished-before-unlink'
        except OSError as exc:
            record['kept'][name] = f'unlink-failed:{type(exc).__name__}'
        else:
            record['removed'].append(name)
    return record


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
    parser.add_argument('--warmup', '--warmup-mode', dest='warmup',
                        choices=['auto', 'on', 'off'], default='auto',
                        help='pre-window seq=0 warmup for best_effort: auto = Linux only (StarryOS skips), '
                             'on = explicit Linux warmup (StarryOS still skips), off = cold start')
    parser.add_argument('--starry-fast-exit', action='store_true',
                        help='StarryOS only: skip executor/Fast DDS teardown after the final end event; '
                             'needed for the 20-worker stress case, no effect on Linux')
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
    if cfg['warmup'] == 'on' and cfg['qos'] != 'best_effort':
        parser.error('--warmup on requires --qos best_effort')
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
        self.number = number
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
        self.shm_before = None
        self.shm_after = None
        self.shm_observed = {}
        self.shm_probes = 0
        self.maps_readable_probes = 0
        self.fds_readable_probes = 0
        self.snapshot_ok_probes = 0
        self.peak_shm_maps = None
        self.peak_mmap_regions = None
        self.peak_futex_waiters = None
        self.shutdown_observations = []

    def spawn(self, slot, generation):
        args = [str(HERE / 'robot-worker'), self.namespace, str(generation), self.cfg['qos'],
                str(self.cfg['depth']), self.cfg['executor'], *specs(self.nodes, self.groups[slot])]
        child = Worker(self.directory, args, self.env, slot, generation)
        self.active[slot] = child
        self.records.append(child.record)

    def probe(self, children):
        """Record SHM ownership evidence and mmap/futex observations for children."""
        state = fastrtps_state()
        self.snapshot_ok_probes += int(state['ok'])
        rows = {}
        for child in children:
            pid = child.proc.pid
            refs = proc_shm_references(pid)
            rows[pid] = dict(refs=refs, futex=proc_futex_waiters(pid))
            self.shm_probes += 1
            self.maps_readable_probes += int(refs['maps_ok'])
            self.fds_readable_probes += int(refs['fds_ok'])
            for name in refs['names']:
                item = self.shm_observed.setdefault(name, {'pids': set(), 'identities': set()})
                item['pids'].add(pid)
                obj = state['objects'].get(name) if state['ok'] else None
                if obj:
                    item['identities'].add((obj['dev'], obj['ino']))
        return rows

    def sample(self, phase):
        row = snapshot([c.proc.pid for c in self.active.values()])
        rows = self.probe(list(self.active.values()))
        row.update(observation_totals(rows))
        for key, attr in [('shm_maps', 'peak_shm_maps'), ('mmap_regions', 'peak_mmap_regions'),
                          ('futex_waiters', 'peak_futex_waiters')]:
            value = row[key]
            if value is not None:
                current = getattr(self, attr)
                setattr(self, attr, value if current is None else max(current, value))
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

    def shutdown(self):
        """Signal all workers, observe teardown, then reap them."""
        limit = now() + self.cfg['stop_timeout'] * NS
        for child in self.active.values():
            child.stop(signal.SIGTERM if self.number % 2 == 0 else signal.SIGINT)
        observations = []
        next_probe = 0
        while any(child.proc.poll() is None for child in self.active.values()):
            if now() >= next_probe:
                alive = [child for child in self.active.values() if child.proc.poll() is None]
                rows = self.probe(alive)
                row = dict(ns=now(), alive=sorted(child.proc.pid for child in alive))
                row.update(observation_totals(rows))
                observations.append(row)
                next_probe = now() + 100_000_000
            if now() >= limit:
                break
            time.sleep(.02)
        for child in self.active.values():
            child.reap(limit)
        return observations

    def cleanup_shm(self):
        live = proc_references(SHM_DIR)
        record = cleanup_owned_fastrtps(SHM_DIR, pre=self.shm_before, post=self.shm_after,
                                        observed=self.shm_observed, live=live,
                                        round_pids=[item['pid'] for item in self.records])
        record['observation'] = dict(
            probes=self.shm_probes,
            maps_readable_probes=self.maps_readable_probes,
            fds_readable_probes=self.fds_readable_probes,
            snapshot_ok_probes=self.snapshot_ok_probes,
            peak_shm_mappings=self.peak_shm_maps,
            peak_mmap_regions=self.peak_mmap_regions,
            peak_futex_waiters=self.peak_futex_waiters)
        self.cleanup_record = dict(shm_removed=record['removed'], shm=record)
        removed = record['removed']
        if removed:
            print('CLEANED_SHM ' + ' '.join(removed), flush=True)
        pre_ok, post_ok = record['pre']['ok'], record['post']['ok']
        print(f"SHM_STATE pre={'ok' if pre_ok else 'failed'} "
              f"post={'ok' if post_ok else 'failed'} new={len(record['new'])} "
              f"removed={len(removed)} skipped={record['skipped'] or '-'}", flush=True)
        unresolved = [name for name in record['new'] if name not in removed]
        if unresolved:
            print('SHM_UNRESOLVED ' + ' '.join(
                f"{name}:{record['kept'].get(name, '?')}" for name in unresolved), flush=True)

    def run(self, number):
        self.shm_before = fastrtps_state()
        self.cleanup_record = dict(shm=dict(pre=state_record(self.shm_before), post=None))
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
                self.shutdown_observations = self.shutdown()
                self.active.clear()
                self.shm_after = fastrtps_state()
                self.cleanup_record['shm']['post'] = state_record(self.shm_after)
                self.cleanup_shm()
                self.sample('after')
                leaked = [r['pid'] for r in self.records if Path(f"/proc/{r['pid']}").is_dir()]
                check(not leaked, f'worker pid still present after wait: {leaked}')
            finally:
                self.cleanup()
                save(self.directory / 'processes.json',
                     dict(workers=self.records, windows=self.windows,
                          cleanup=self.cleanup_record,
                          shutdown=shutdown_summary(self.shutdown_observations)))


def worker_environment(cfg, root, base=None):
    """Environment for workers: isolated DDS settings plus explicit bench switches."""
    root = Path(root)
    xml = root / 'transport.xml'
    source = os.environ if base is None else base
    env = {k: v for k, v in source.items()
           if not k.startswith(('FASTRTPS_', 'FASTDDS_', 'RMW_FASTRTPS_', 'ROS_DISCOVERY_SERVER'))}
    # Humble's localhost override adds UDP and SHM even to an explicit XML
    # profile. Enforce locality in the profile itself to keep both runs separate.
    env.pop('SKIP_DEFAULT_XML', None)
    env.update(ROS_DOMAIN_ID=str(cfg['domain']), ROS_LOCALHOST_ONLY='0',
               RMW_IMPLEMENTATION='rmw_fastrtps_cpp', RMW_FASTRTPS_PUBLICATION_MODE='SYNCHRONOUS',
               FASTRTPS_DEFAULT_PROFILES_FILE=str(xml), FASTDDS_DEFAULT_PROFILES_FILE=str(xml),
               ROS_LOG_DIR=str(root / 'ros'), RCUTILS_COLORIZED_OUTPUT='0',
               ROBOT_BENCH_WARMUP=cfg['warmup'],
               ROBOT_BENCH_STARRY_FAST_EXIT='1' if cfg['starry_fast_exit'] else '0')
    return env


def build_manifest(cfg, run_id, nodes, groups, xml, worker, env, release=None):
    """Build manifest.json, including workload template and runtime switches."""
    xml, worker = Path(xml), Path(worker)
    release = os.uname().release if release is None else release
    return dict(
        version=1, template_version=TEMPLATE_VERSION, run_id=run_id,
        config=cfg, groups=groups, nodes=nodes, host=list(os.uname()),
        kernel_release=release,
        worker_sha256=sha256(worker.read_bytes()).hexdigest(),
        localhost_only=env['ROS_LOCALHOST_ONLY'],
        publication=env['RMW_FASTRTPS_PUBLICATION_MODE'],
        profile_sha256=sha256(xml.read_bytes()).hexdigest(),
        rmw=env['RMW_IMPLEMENTATION'],
        warmup_mode=cfg['warmup'],
        warmup_enabled=warmup_enabled(cfg['warmup'], cfg['qos'], release),
        starry_fast_exit=bool(cfg['starry_fast_exit']),
        starry_fast_exit_enabled=starry_fast_exit_enabled(cfg['starry_fast_exit'], release))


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
    env = worker_environment(cfg, root)
    save(root / 'manifest.json', build_manifest(cfg, run_id, nodes, groups, xml, worker, env))
    warm = warmup_enabled(cfg['warmup'], cfg['qos'])
    fast_exit = starry_fast_exit_enabled(cfg['starry_fast_exit'])
    print(f"CONFIG mode={cfg['mode']} transport={cfg['transport']} qos={cfg['qos']} "
          f"processes={len(groups)} nodes={len(nodes)} warmup={cfg['warmup']} "
          f"warmup_enabled={int(warm)} starry_fast_exit_enabled={int(fast_exit)}", flush=True)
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
