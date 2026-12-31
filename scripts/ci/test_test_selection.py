import importlib.util
import os
from pathlib import Path
import unittest
from unittest.mock import patch
import tempfile
import subprocess

spec = importlib.util.spec_from_file_location(
    'selection', Path(__file__).with_name('run-test-selection.py'))
selection = importlib.util.module_from_spec(spec)
spec.loader.exec_module(selection)


class InventoryTests(unittest.TestCase):
    def test_stale_filter_is_visible_and_unselected_tests_are_reported(self):
        report = selection.inventory('a::one: test\nb::two: test\n2 tests, 0 benchmarks\n',
                                     ['a::', 'removed::'])
        self.assertEqual(report['empty_filters'], ['removed::'])
        self.assertEqual(report['unselected'], ['b::two'])
        self.assertEqual(report['selected_count'], 1)

    def test_empty_listing_or_duplicate_filters_cannot_pass(self):
        for listing, filters in [('', ['a']), ('a: test\n', []),
                                 ('a: test\n', ['a', 'a']), ('a: test\na: test\n', ['a'])]:
            with self.assertRaises(ValueError):
                selection.inventory(listing, filters)

    def test_overlapping_filters_do_not_inflate_coverage(self):
        report = selection.inventory('a::one: test\na::two: test\n', ['a::', 'a::one'])
        self.assertEqual(report['selected_count'], 2)

    def test_overlapping_groups_execute_each_exact_name_only_once(self):
        with tempfile.TemporaryDirectory() as directory:
            argv = ['runner', '--filter', 'a::one', '--filter', 'a::', '--report',
                    str(Path(directory) / 'inventory.json'), '--', 'binary']
            with patch('sys.argv', argv), patch.object(selection.subprocess, 'run') as run:
                run.return_value.stdout = 'a::one: test\na::two: test\nb::one: test\n'
                selection.main()
                self.assertEqual([invocation.args[0] for invocation in run.call_args_list], [
                    ['binary', '--list'], ['binary', '--exact', 'a::one'],
                    ['binary', '--exact', 'a::two']])

    def test_zero_match_aborts_before_execution_and_keeps_inventory(self):
        with tempfile.TemporaryDirectory() as directory:
            report = Path(directory) / 'inventory.json'
            argv = ['runner', '--filter', 'removed::', '--report', str(report), '--', 'fake-binary']
            with patch('sys.argv', argv), patch.object(selection.subprocess, 'run') as run:
                run.return_value.stdout = 'present::one: test\n'
                with self.assertRaisesRegex(ValueError, 'zero tests'):
                    selection.main()
                self.assertEqual(run.call_count, 1)
                self.assertTrue(report.is_file())

    def test_nested_or_similarly_named_modules_cannot_satisfy_a_missing_filter(self):
        listing = ('check::daemon::tests::one: test\n'
                   'daemon::tests_extra::one: test\ndaemon::tests::one_more: test\n')
        report = selection.inventory(listing, ['daemon::tests::one', 'daemon::tests'])
        self.assertEqual(report['empty_filters'], ['daemon::tests::one'])
        self.assertEqual(report['filters']['daemon::tests'], ['daemon::tests::one_more'])
        self.assertEqual(selection.inventory('check::daemon::tests::one: test\n',
                                             ['daemon::tests'])['selected_count'], 0)

    def test_execution_failure_is_not_retried_or_hidden(self):
        with tempfile.TemporaryDirectory() as directory:
            argv = ['runner', '--filter', 'a::', '--filter', 'b::', '--report',
                    str(Path(directory) / 'inventory.json'), '--', 'cargo', 'test', '--bin', 'lkit']
            listed = subprocess.CompletedProcess([], 0, stdout='a::one: test\nb::two: test\n')
            with patch('sys.argv', argv), patch.object(selection.subprocess, 'run') as run:
                run.side_effect = [listed, subprocess.CalledProcessError(101, ['cargo'])]
                with self.assertRaises(subprocess.CalledProcessError):
                    selection.main()
                self.assertEqual(run.call_count, 2)
                self.assertEqual(run.call_args_list[0].args[0][-2:], ['--', '--list'])


class FixtureTests(unittest.TestCase):
    def setUp(self):
        modules = [name.replace('-', '_') if name != 'self' else 'self_cmd'
                   for name in sorted(selection.SHARDS)]
        self.listing = ''.join(f'{name}::one: test\n' for name in modules)
        self.listing += 'console_screen::render: test\nrestore::from_console: test\n'
        self.listing += ''.join(f'{name}: test\n' for name in sorted(selection.ROOT_FIXTURES))

    def test_console_includes_screens_without_capturing_other_modules(self):
        report = selection.fixture_inventory(self.listing, ['console'])
        self.assertEqual(report['matrix'], [{'domain': 'console'}])
        self.assertEqual(report['filters']['console'], ['console::one', 'console_screen::render'])
        self.assertIn('restore::from_console', report['unselected'])
        self.assertEqual(report['selected_count'], 2 + len(report['filters']['root']))

    def test_root_and_ordinary_jobs_partition_the_planned_inventory(self):
        all_root = selection.ROOT_FIXTURES
        self.assertEqual(len(all_root), 23)
        terminals = {name for name in all_root if name.startswith(('console_screen::', 'network::'))}
        install = {name for name in all_root if name.startswith('install::')}
        for request, expected in [
            ([], all_root), (['daemon'], all_root),
            (['restore'], {name for name in all_root if name.startswith('restore::')}),
            (['self'], {name for name in all_root if name.startswith('self_cmd::')}),
            (['install'], install), (['repair'], set()),
            (['console'], terminals), (['network'], terminals),
            (['console', 'install'], terminals | install),
        ]:
            with self.subTest(request=request):
                plan = selection.fixture_inventory(self.listing, request)
                executed = []
                for runner in plan['matrix']:
                    report = selection.fixture_inventory(
                        self.listing, runner['domain'].split('+'), 'ordinary')
                    for names in report['filters'].values():
                        executed.extend(names)
                self.assertTrue(selection.ROOT_FIXTURES.isdisjoint(executed))
                self.assertCountEqual(plan['filters'].get('root', []), expected)
                if expected:
                    root = selection.fixture_inventory(self.listing, request, 'root')
                    self.assertEqual(root['filters']['root'], plan['filters']['root'])
                    executed.extend(root['filters']['root'])
                else:
                    with self.assertRaisesRegex(ValueError, 'no root fixtures'):
                        selection.fixture_inventory(self.listing, request, 'root')
                self.assertCountEqual(executed, [name for group in plan['filters'].values()
                                                 for name in group])
                self.assertEqual(len(set(executed)), plan['selected_count'])

    def test_restore_confirmation_and_password_reset_require_the_root_terminal_job(self):
        report = selection.fixture_inventory(self.listing, ['console'])
        self.assertIn('console_screen::auth_reset_password_rejects_invalid_input_and_retries',
                      report['filters']['root'])
        self.assertIn('console_screen::console_restore_rejects_stale_confirmations_then_retries',
                      report['filters']['root'])

    def test_stale_root_case_fails_even_when_unselected(self):
        name = 'console_screen::daemon_backup_survives_console_exit_and_other_terminal_observes_one_result'
        with self.assertRaisesRegex(ValueError, 'missing root fixtures'):
            selection.fixture_inventory(self.listing.replace(name, 'console_screen::renamed'), ['repair'])

    def test_root_job_requires_both_opt_in_and_root(self):
        argv = ['runner', '--fixture-root', '[]', '--report', 'unused', '--', 'binary']
        for env, uid, reason in [({}, 0, 'LKIT_E2E=1'), ({'LKIT_E2E': '1'}, 1000, 'UID 0')]:
            with patch.dict(os.environ, env, clear=True), patch('sys.argv', argv), \
                 patch.object(selection.os, 'geteuid', return_value=uid), \
                 patch.object(selection.subprocess, 'run') as run:
                with self.assertRaisesRegex(ValueError, reason):
                    selection.main()
                run.assert_not_called()

    @patch.dict(os.environ, LKIT_E2E='1')
    @patch.object(selection.os, 'geteuid', return_value=0)
    def test_root_runner_executes_exact_reconcile_cases(self, _uid):
        with tempfile.TemporaryDirectory() as directory:
            argv = ['runner', '--fixture-root', '["install"]', '--report',
                    str(Path(directory) / 'inventory.json'), '--', 'binary']
            with patch('sys.argv', argv), patch.object(selection.subprocess, 'run') as run:
                run.side_effect = [subprocess.CompletedProcess([], 0, stdout=listing)
                                   for listing in (self.listing, '', '')]
                selection.main()
                self.assertEqual(run.call_count, 3)
                self.assertEqual(run.call_args_list[1].args[0], ['binary', '--list', '--ignored'])
                run.assert_called_with(['binary', '--exact',
                    'install::corrupted_config_blocks_repository_commands_but_not_plain_reconcile',
                    'install::explicit_repository_bypasses_preset_config_without_modifying_it',
                    'install::reconcile_accepts_a_modified_service_unit'], check=True)

    def test_ignored_root_case_cannot_pass_as_executed(self):
        argv = ['runner', '--fixture-root', '[]', '--list-only', '--report', 'unused', '--', 'binary']
        ignored = 'network::console_blocks_on_pending_network_takeover: test\n'
        with patch('sys.argv', argv), patch.object(selection.subprocess, 'run') as run:
            run.side_effect = [subprocess.CompletedProcess([], 0, stdout=listing)
                               for listing in (self.listing, ignored)]
            with self.assertRaisesRegex(ValueError, 'ignored root fixtures'):
                selection.main()

    def test_default_release_matrix_covers_every_test_once(self):
        report = selection.fixture_inventory(self.listing, [])
        scheduled = [name for runner in report['matrix'] for name in runner['domain'].split('+')]
        self.assertCountEqual(scheduled, selection.SHARDS)
        self.assertEqual(report['unselected'], [])
        self.assertEqual(report['total'], sum(map(len, report['filters'].values())))
        self.assertEqual(report['filters']['self'], ['self_cmd::one'])

    def test_fixture_execution_requires_explicit_opt_in(self):
        argv = ['runner', '--fixture-domain', 'repair', '--report', 'unused', '--', 'binary']
        with patch.dict(os.environ, clear=True), patch('sys.argv', argv), \
             patch.object(selection.subprocess, 'run') as run:
            with self.assertRaisesRegex(ValueError, 'LKIT_E2E=1'):
                selection.main()
            run.assert_not_called()

    @patch.dict(os.environ, LKIT_E2E='1')
    def test_an_ordinary_failure_does_not_skip_other_fixture_groups(self):
        with tempfile.TemporaryDirectory() as directory:
            argv = ['runner', '--fixture-domain', 'restore+fault-matrix', '--report',
                    str(Path(directory) / 'inventory.json'), '--', 'binary']
            for status, calls in [(101, 3), (-9, 2)]:
                with self.subTest(status=status), patch('sys.argv', argv), \
                     patch.object(selection.subprocess, 'run') as run:
                    run.side_effect = [subprocess.CompletedProcess([], 0, stdout=self.listing),
                                       subprocess.CalledProcessError(status, ['binary']),
                                       subprocess.CompletedProcess([], 0)]
                    with self.assertRaises(subprocess.CalledProcessError) as error:
                        selection.main()
                    self.assertEqual(error.exception.returncode, status)
                    self.assertEqual(run.call_count, calls)

    @patch.dict(os.environ, LKIT_E2E='1')
    def test_selected_fixture_failure_propagates(self):
        with tempfile.TemporaryDirectory() as directory:
            argv = ['runner', '--fixture-domain', 'repair', '--report',
                    str(Path(directory) / 'inventory.json'), '--', 'binary']
            listed = subprocess.CompletedProcess([], 0, stdout=self.listing)
            with patch('sys.argv', argv), patch.object(selection.subprocess, 'run') as run:
                run.side_effect = [listed, subprocess.CalledProcessError(101, ['binary'])]
                with self.assertRaises(subprocess.CalledProcessError) as error:
                    selection.main()
                self.assertEqual(error.exception.returncode, 101)
                run.assert_called_with(['binary', '--exact', 'repair::one'], check=True)

    @patch.dict(os.environ, LKIT_E2E='1')
    def test_short_domains_share_a_runner_but_use_independent_processes(self):
        report = selection.fixture_inventory(self.listing, ['frontend', 'update', 'switch'])
        self.assertEqual(report['matrix'], [{'domain': 'switch'}, {'domain': 'update+frontend'}])
        with tempfile.TemporaryDirectory() as directory:
            argv = ['runner', '--fixture-domain', 'update+frontend', '--report',
                    str(Path(directory) / 'inventory.json'), '--', 'binary']
            with patch('sys.argv', argv), patch.object(selection.subprocess, 'run') as run:
                run.return_value.stdout = self.listing
                selection.main()
                self.assertCountEqual([invocation.args[0] for invocation in run.call_args_list[1:]], [
                    ['binary', '--exact', 'frontend::one'], ['binary', '--exact', 'update::one']])

    def test_subset_still_rejects_unknown_missing_and_duplicate_tests(self):
        for listing in [self.listing + 'future::one: test\n', self.listing + 'self_cmd::one: test\n',
                        self.listing.replace('switch::one: test\n', '')]:
            with self.assertRaises(ValueError):
                selection.fixture_inventory(listing, ['console'])
        for request in [['future'], ['console', 'console'], 'console']:
            with self.assertRaises(ValueError):
                selection.fixture_inventory(self.listing, request)


if __name__ == '__main__':
    unittest.main()
