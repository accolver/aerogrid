import contextlib
import io
import json
import subprocess
import unittest
from unittest.mock import patch

import x11_wal


class Diagnostic(unittest.TestCase):
    def test_pending_retry_states(self):
        for state in ['Scheduled(SimInstant(7))', 'TimeoutScheduled(SimInstant(101))',
                      'Dispatched', 'FinalDispatched', 'Exhausted']:
            row = f'x11_plan: Some(19) pending_hide=Some((19, true)) retry=Some({state})'
            self.assertEqual(list(x11_wal.evidence(row)), [row])

    def test_escaped_late_rename_in_churn_panic(self):
        row = ('x11_wal_us: plan=19 seq=27 in_first32=true queue=Some(80) '
               'locked=Some(95) rename=Some(126) renamed=Some((60500, true)) '
               'returned=Some((60510, "ok")) wait=Some(11) '
               'verdict=Some((51000, "deadline")) hide_dispatch=None')
        error = 'x11_last_wal_error: plan=19 seq=27 failure=Deadline'
        traces = json.dumps([f'x11_window: private\n{row}\n{error}', '::warning::private'])
        panic = f'journal=WalPayload {{ os_boot_id: "private", wal_seq: 27 }}, traces={traces}'
        self.assertEqual(list(x11_wal.evidence(panic)), ['wal_seq: 27', row, error])
        self.assertFalse(list(x11_wal.evidence(row.replace('deadline', 'private'))))

    def test_stop_on_failure_or_incomplete_suite(self):
        ok = ('test result: ok. 49 passed; 0 failed; 0 ignored; 0 measured; '
              '0 filtered out; finished in 4.71s\n')
        success = subprocess.CompletedProcess([], 0, ok)
        for suite, flags in [('x11-default', []), ('x11-all-features', ['--all-features'])]:
            with patch('subprocess.run', return_value=success) as run, \
                    contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(x11_wal.main(suite), 0)
                cmd = ['cargo', 'test', '--locked', '--workspace', *flags,
                       '--test', 'l5_linux_x11_e2e']
                self.assertEqual([call.args[0] for call in run.call_args_list], [cmd] * 5)
        for code, text in [(101, ok), (0, ok * 2), (0, ok.replace('49', '48')), (0, '')]:
            failed = subprocess.CompletedProcess([], code, text + 'private')
            with patch('subprocess.run', side_effect=[success, failed]) as run, \
                    contextlib.redirect_stdout(io.StringIO()) as log:
                self.assertEqual(x11_wal.main('x11-all-features'), code or 1)
                self.assertEqual(run.call_count, 2)
                self.assertNotIn('private', log.getvalue())
