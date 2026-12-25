import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest

import matrix


class MatrixTests(unittest.TestCase):
    def test_parameter_coverage(self):
        ids = {case['id'] for case in matrix.CASES}
        self.assertEqual(len(matrix.CASES), 14)
        for size in matrix.SIZES:
            self.assertIn(f'ipc-{size}-10hz-1sub-udp-reliable', ids)
        for rate in matrix.RATES:
            self.assertIn(f'ipc-1M-{rate}hz-1sub-udp-reliable', ids)
        for count in matrix.SUBSCRIBERS:
            self.assertIn(f'ipc-1M-10hz-{count}sub-udp-reliable', ids)
        for transport in ('udp', 'shm'):
            self.assertIn(f'ipc-1M-10hz-1sub-{transport}-reliable', ids)
            self.assertIn(f'mixed-{transport}', ids)
        for qos in ('reliable', 'best_effort'):
            self.assertIn(f'ipc-1M-10hz-1sub-udp-{qos}', ids)

    def test_single_variable_sweeps(self):
        for sweep in ('size', 'rate', 'subscribers', 'transport', 'qos', 'mixed'):
            cases = matrix.selected_cases([sweep])
            self.assertTrue(cases)
            self.assertTrue(all(sweep in case['sweeps'] for case in cases))
        # The baseline is shared by five sweeps instead of being repeated.
        baseline = next(c for c in matrix.CASES if c['id'] == 'ipc-1M-10hz-1sub-udp-reliable')
        self.assertEqual(set(baseline['sweeps']),
                         {'size', 'rate', 'subscribers', 'transport', 'qos'})
        for case in matrix.selected_cases(['qos']):
            self.assertIn('--qos', case['arguments'])

    def test_all_cases_require_zero_loss(self):
        for case in matrix.CASES:
            options = dict(runner=Path('robot-bench'), output=Path('out'),
                           duration=3, ready_timeout=23)
            command = matrix.command_for(case, options)
            limit = float(command[command.index('--max-loss-pct') + 1])
            self.assertEqual(limit, 0.0)

    def test_mixed_uses_depth_32(self):
        for case in matrix.selected_cases(['mixed']):
            self.assertEqual(case['arguments'][case['arguments'].index('--depth') + 1], '32')

    def test_dry_run_lists_new_output_per_case(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / 'not-created'
            stream = io.StringIO()
            with contextlib.redirect_stdout(stream):
                code = matrix.main(['--runner', __file__, '--output', str(out),
                                    '--sweep', 'transport', '--duration', '4', '--dry-run'])
            self.assertEqual(code, 0)
            self.assertFalse(out.exists())
            lines = stream.getvalue().splitlines()
            self.assertEqual(len(lines), 2)
            self.assertIn('--transport udp', lines[0])
            self.assertIn('--transport shm', lines[1])
            self.assertTrue(lines[0].endswith('/ipc-1M-10hz-1sub-udp-reliable'))
            self.assertIn('--duration 4', lines[1])

    def test_list_does_not_run(self):
        stream = io.StringIO()
        with contextlib.redirect_stdout(stream):
            self.assertEqual(matrix.main(['--sweep', 'mixed', '--list']), 0)
        self.assertEqual(stream.getvalue().splitlines(), ['mixed-udp', 'mixed-shm'])

    def test_existing_output_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(FileExistsError):
                matrix.main(['--runner', __file__, '--output', tmp, '--sweep', 'mixed'])


if __name__ == '__main__':
    unittest.main()
