#!/usr/bin/env python3
"""Run reproducible single-variable Robot Bench sweeps.

Every case gets a new output directory.  The supervisor's own exit status is
recorded and retained even when it is non-zero: saturated points are evidence,
not reasons to discard a result directory.  The matrix exits non-zero if any
case failed unless --allow-failures is given.
"""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent
DEFAULT_RUNNER = HERE / 'robot-bench'
SIZES = ('1K', '64K', '256K', '1M', '4M')
RATES = ('1', '10', '30', '100')
SUBSCRIBERS = ('1', '2', '3')


def _ipc(size, rate, subscribers, transport, qos):
    return ['--mode', 'ipc', '--size', size, '--rate', rate,
            '--subscribers', subscribers, '--depth', '8',
            '--transport', transport, '--qos', qos]


def _mixed(transport):
    return ['--mode', 'concurrent', '--workload', 'mixed', '--processes', '5',
            '--depth', '32', '--transport', transport, '--qos', 'reliable']


def _ipc_id(size, rate, subscribers, transport, qos):
    return f'ipc-{size}-{rate}hz-{subscribers}sub-{transport}-{qos}'


def _build():
    definitions = []
    definitions += [(_ipc_id(size, '10', '1', 'udp', 'reliable'),
                     _ipc(size, '10', '1', 'udp', 'reliable'), 'size') for size in SIZES]
    definitions += [(_ipc_id('1M', rate, '1', 'udp', 'reliable'),
                     _ipc('1M', rate, '1', 'udp', 'reliable'), 'rate') for rate in RATES]
    definitions += [(_ipc_id('1M', '10', count, 'udp', 'reliable'),
                     _ipc('1M', '10', count, 'udp', 'reliable'), 'subscribers')
                    for count in SUBSCRIBERS]
    definitions += [(_ipc_id('1M', '10', '1', transport, 'reliable'),
                     _ipc('1M', '10', '1', transport, 'reliable'), 'transport')
                    for transport in ('udp', 'shm')]
    definitions += [(_ipc_id('1M', '10', '1', 'udp', qos),
                     _ipc('1M', '10', '1', 'udp', qos), 'qos')
                    for qos in ('reliable', 'best_effort')]
    definitions += [(f'mixed-{transport}', _mixed(transport), 'mixed')
                    for transport in ('udp', 'shm')]
    cases, by_arguments = [], {}
    for name, arguments, sweep in definitions:
        key = tuple(arguments)
        if key in by_arguments:
            by_arguments[key]['sweeps'].append(sweep)
            continue
        item = {'id': name, 'arguments': arguments, 'sweeps': [sweep]}
        by_arguments[key] = item
        cases.append(item)
    return cases


CASES = _build()


def selected_cases(sweeps):
    wanted = set(sweeps)
    return [case for case in CASES if wanted.intersection(case['sweeps'])]


def command_for(case, options):
    # Worker-side pre-window warmup absorbs the first-write race for
    # best_effort, so every case must meet strict zero-loss acceptance.
    loss_limit = 0.0
    return [str(options['runner']), *case['arguments'], '--duration', str(options['duration']),
            '--ready-timeout', str(options['ready_timeout']),
            '--max-loss-pct', f'{loss_limit:.6f}',
            '--output', str(Path(options['output']) / case['id'])]


def run_case(case, options):
    command = command_for(case, options)
    output = Path(options['output']) / case['id']
    record = {'id': case['id'], 'sweeps': case['sweeps'], 'command': command,
              'output': str(output), 'started_ns': time.time_ns()}
    console = output.parent / f'{case["id"]}.log'
    timed_out = False
    with console.open('xb') as log:
        child = subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT,
                                 start_new_session=True)
        try:
            code = child.wait(timeout=options['timeout'])
        except subprocess.TimeoutExpired:
            timed_out = True
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            code = child.wait()
    record.update(exit_code=code, timed_out=timed_out,
                  elapsed_s=round((time.time_ns() - record['started_ns']) / 1e9, 3),
                  console=str(console))
    summary = output / 'summary.json'
    if summary.is_file():
        try:
            record['status'] = json.loads(summary.read_text()).get('status')
        except (OSError, ValueError):
            record['status'] = 'unreadable'
    else:
        record['status'] = None
    return record


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
        epilog='Sweeps: size, rate, subscribers, transport, qos, mixed (default: all).')
    parser.add_argument('--output', type=Path, help='new directory for matrix records and runs')
    parser.add_argument('--runner', type=Path, default=DEFAULT_RUNNER,
                        help='robot-bench executable (default: next to this script)')
    parser.add_argument('--sweep', action='append', choices=['size', 'rate', 'subscribers',
                        'transport', 'qos', 'mixed'],
                        help='run only this sweep; repeat to select several')
    parser.add_argument('--duration', type=float, default=3)
    parser.add_argument('--ready-timeout', type=float, default=23)
    parser.add_argument('--timeout', type=float, default=180,
                        help='wall-clock limit for one case')
    parser.add_argument('--allow-failures', action='store_true',
                        help='return 0 even when a case exits non-zero or times out')
    parser.add_argument('--dry-run', action='store_true', help='print commands without running')
    parser.add_argument('--list', action='store_true', help='list case ids')
    args = parser.parse_args(argv)
    cases = selected_cases(args.sweep or sorted({s for c in CASES for s in c['sweeps']}))
    if args.list:
        for case in cases:
            print(case['id'])
        return 0
    if args.dry_run:
        options = dict(runner=args.runner,
                       output=args.output if args.output is not None else Path('<output>'),
                       duration=args.duration, ready_timeout=args.ready_timeout,
                       timeout=args.timeout)
        for case in cases:
            print(' '.join(command_for(case, options)))
        return 0
    options = dict(runner=args.runner, output=args.output, duration=args.duration,
                   ready_timeout=args.ready_timeout, timeout=args.timeout)
    if args.output is None:
        parser.error('--output is required unless --dry-run or --list is used')
    if args.duration <= 0 or args.ready_timeout <= 0 or args.timeout <= 0:
        parser.error('duration, ready-timeout and timeout must be positive')
    if not args.runner.is_file():
        parser.error(f'runner does not exist: {args.runner}')
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    result = {'version': 1, 'runner': str(args.runner), 'cases': [], 'failures': []}
    jsonl = output / 'matrix.jsonl'
    try:
        with jsonl.open('x') as stream:
            for index, case in enumerate(cases, 1):
                print(f'CASE {index}/{len(cases)} {case["id"]}', flush=True)
                record = run_case(case, options)
                result['cases'].append(record)
                if record['exit_code'] != 0 or record['timed_out'] or record['status'] != 'PASS':
                    result['failures'].append(case['id'])
                stream.write(json.dumps(record, separators=(',', ':')) + '\n')
                stream.flush()
                print(f'RESULT {case["id"]} exit={record["exit_code"]} '
                      f'status={record["status"]} timed_out={record["timed_out"]} '
                      f'log={record["console"]}', flush=True)
                if record['exit_code'] != 0 or record['timed_out'] or record['status'] != 'PASS':
                    print(f'FAILED {case["id"]} log={record["console"]}', flush=True)
    except KeyboardInterrupt:
        result['interrupted'] = True
        result['failures'].append('INTERRUPTED')
    result['complete'] = 'interrupted' not in result
    (output / 'matrix.json').write_text(json.dumps(result, indent=2) + '\n')
    print(f'MATRIX cases={len(result["cases"])} failures={len(result["failures"])} '
          f'output={output}')
    return 0 if args.allow_failures or not result['failures'] else 1


if __name__ == '__main__':
    sys.exit(main())
