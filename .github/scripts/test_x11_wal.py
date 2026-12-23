import contextlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import x11_wal


class Diagnostic(unittest.TestCase):
    def test_only_the_named_daemon_fixture_can_be_ignored(self):
        daemon = ('     Running unittests src/main.rs (target/debug/build/aero-daemon/abc123/out/aerogrid_daemon-abc123)\n'
                  'running 6 tests\n'
                  'test runtime_lock_test::blocked_reload_daemon ... ignored, v0.5.0 L5 #191: '
                  'started by the disposable blocked-reload compositor fixture\n'
                  'test result: ok. 5 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.03s\n')
        ok = 'test result: ok. 49 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.91s'
        x11 = '     Running tests/l5_linux_x11_e2e.rs (target/debug/deps/l5_linux_x11_e2e-abc)\nrunning 49 tests\n' + ok
        self.assertEqual(x11_wal.x11_summary(daemon + x11, True), ok)
        launcher = daemon.splitlines(keepends=True)[2]
        for invalid in (daemon.replace(launcher, '') + launcher,
                        daemon.replace('blocked_reload_daemon', 'other') + launcher,
                        daemon.replace('5 passed; 0 failed; 1 ignored', '6 passed; 0 failed; 0 ignored'),
                        daemon.replace(launcher, launcher + 'test other ... ignored\n')):
            self.assertIsNone(x11_wal.x11_summary(invalid + x11, True))
        for invalid in (daemon.replace('aerogrid_daemon-', 'other-'), daemon.replace('6 tests', '5 tests'),
                        daemon.replace('blocked_reload_daemon', 'other'), daemon.replace('1 ignored', '2 ignored'),
                        daemon.replace('0 filtered', '1 filtered'), daemon + daemon):
            self.assertIsNone(x11_wal.x11_summary(invalid + x11, True))
        self.assertIsNone(x11_wal.x11_summary(daemon + x11.replace('0 ignored', '1 ignored'), True))

    def test_fixture_metadata_is_allowlisted_and_uses_process_cgroup(self):
        self.assertEqual(x11_wal.mount_summary('overlay rw,lowerdir=/private,dirsync\n'),
                         'overlay flags=dirsync,rw')
        self.assertEqual(x11_wal.mount_summary('secret rw'), 'unavailable')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            member = root / 'membership'
            member.write_text('0::/worker\n')
            (root / 'cpu.max').write_text('max 100000\n')
            (root / 'worker').mkdir()
            quota = root / 'worker/cpu.max'
            quota.write_text('200000 100000\n')
            self.assertEqual(x11_wal.cpu_quota(member, root), '200000 100000')
            for invalid in ('200000 10', 'private 10\n', '1 2\n3 4\n'):
                quota.write_text(invalid)
                self.assertEqual(x11_wal.cpu_quota(member, root), 'unavailable')
            for invalid in ('0::/../\n', '0::/\n0::/worker\n', '0::/worker', '1:cpu:/\n'):
                member.write_text(invalid)
                self.assertEqual(x11_wal.cpu_quota(member, root), 'unavailable')

    def test_workspace_requires_complete_named_x11_target(self):
        header = ('\x1b[1m\x1b[92m     Running\x1b[0m tests/l5_linux_x11_e2e.rs '
                  '(target/debug/deps/l5_linux_x11_e2e-abc123)\n')
        count = '\nrunning 49 tests\n'
        ok = ('test result: ok. 49 passed; 0 failed; 0 ignored; 0 measured; '
              '0 filtered out; finished in 1.23s\n')
        x11 = header + count + ok
        other = x11.replace('l5_linux_x11_e2e', 'unrelated')
        success = subprocess.CompletedProcess([], 0, other + x11 + other)
        with patch('subprocess.run', return_value=success) as run, \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(x11_wal.main('x11-workspace'), 0)
            cmd = ['cargo', 'test', '--locked', '--workspace', '--all-targets']
            self.assertEqual([call.args[0] for call in run.call_args_list], [cmd] * 3)
            self.assertEqual(run.call_args.kwargs['env']['AEROGRID_L5_X11_SCHED'], '0')
        with patch('subprocess.run', return_value=success) as run, \
                patch('x11_wal.host_context') as context, contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(x11_wal.main('x11-workspace-sched'), 0)
            context.assert_called_once_with()
            self.assertEqual([call.args[0] for call in run.call_args_list], [cmd] * 3)
            self.assertEqual(run.call_args.kwargs['env']['AEROGRID_L5_X11_SCHED'], '1')
        deadline = 'x11_last_wal_error: plan=10 seq=12 failure=Deadline'
        unrelated = other + deadline.replace('seq=12', 'seq=99') + '\n'
        failed = subprocess.CompletedProcess([], 101, unrelated + header + count + deadline)
        with patch('subprocess.run', return_value=failed) as run, \
                contextlib.redirect_stdout(io.StringIO()) as log:
            self.assertEqual(x11_wal.main('x11-workspace'), 101)
            self.assertEqual(run.call_count, 1)
            self.assertIn(deadline, log.getvalue())
            self.assertNotIn('seq=99', log.getvalue())
        for code, text in [(101, x11 + other), (0, other), (0, x11 * 2),
                           (0, header + count + other), (0, x11 + ok),
                           (0, header + ok), (0, header + ok + count),
                           (0, x11.replace('49 passed', '48 passed')),
                           (0, x11 + other.replace(ok, '')), (0, x11.replace('0 ignored', '1 ignored'))]:
            failed = subprocess.CompletedProcess([], code, text + 'private')
            with self.subTest(text=text), patch('subprocess.run', side_effect=[success, failed]) as run, \
                    contextlib.redirect_stdout(io.StringIO()) as log:
                self.assertEqual(x11_wal.main('x11-workspace'), code or 1)
                self.assertEqual(run.call_count, 2)
                self.assertNotIn('private', log.getvalue())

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
        for flag in ('true', 'false'):
            retry = row.replace(' queue=', f' reused={flag} queue=')
            self.assertEqual(list(x11_wal.evidence(json.dumps([retry]))), [retry])
        self.assertFalse(list(x11_wal.evidence(row.replace(' queue=', ' reused=private queue='))))
        self.assertFalse(list(x11_wal.evidence(row.replace('deadline', 'private'))))
        sampled = (row + ' sched=complete pre_ns=2300 post_ns=1800 bracket_ns=60000000 '
                   'cpu_ns=0 rq_ns=53000000 slices=2 voluntary=1 involuntary=0')
        unavailable = row + (' sched=complete pre_ns=10 post_ns=20 bracket_ns=40 '
                             'schedstat=unavailable switches=unavailable')
        for sample in (sampled, unavailable, row + ' sched=incomplete'):
            self.assertEqual(list(x11_wal.evidence(json.dumps([sample]))), [sample])
        for bad in (sampled + ' private', sampled[:-1], sampled.replace('cpu_ns=0', 'cpu_ns=-1'),
                    row + ' sched=complete', sampled.replace('voluntary=1', 'voluntary=private')):
            self.assertFalse(list(x11_wal.evidence(bad)))
        self.assertEqual(list(x11_wal.evidence((sampled + '\n') * 100)), [sampled] * 96)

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
