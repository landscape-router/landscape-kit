"""Selection and baseline contracts, without a network or a working Git repository."""
import itertools
import json
import os
from pathlib import Path
import re
import subprocess
import unittest
from unittest.mock import call, patch

import plan


class SelectionTests(unittest.TestCase):
    def test_compatibility_matrix_tracks_only_affected_scenarios(self):
        bootstrap = set(range(34, 46))
        lifecycle = set(range(46, 52))
        for files, expected in [
            (['lkit-cli/src/commands/auth.rs'], {50}),
            (['lkit-cli/src/commands/update.rs'], {16, 17, 18, 19, 21, 22, 23, 24, 25, 27, 28, 39, 41, 51}),
            (['lkit-cli/src/workflows/install/init_config.rs'], {15, 16, 21, 26, 30, 42, 44, 46, 47}),
            (['README.md', 'lkit-cli/src/workflows/restore/confirmation_tests.rs'], set()),
            (['lkit-cli/src/workflows/reinit.rs'], {15, 16, 21, 26, 30, 42, 47}),
            (['lkit-cli/src/daemon.rs'], {30}),
            (['lkit-cli/src/deployment/runtime.rs'], {30}),
            (['lkit-cli/src/daemon_operations/reinit.rs'], {15, 21, 26, 30, 42, 47}),
            (['lkit-cli/src/deployment/transaction/recovery.rs'], {18, 19, 20, 22, 23, 28, 30, 34, 35, 36, 40, 42, 44, 45, 46, 47, 48, 49}),
            (['lkit-cli/src/network/takeover.rs'], {15, 18, 20, 21, 24, 26, 27, 28, 30, 31, 46, 47} | bootstrap),
            (['lkit-cli/src/commands/self.rs', 'lkit-cli/src/commands/restore.rs'],
             {14, 18, 20, 24, 26, 27, 28, 29, 31, 48, 49} | bootstrap),
            (['lkit-cli/src/workflows/switch.rs'], {16, 17, 18, 19, 21, 22, 23, 24, 25, 27, 28, 39, 41, 48, 49, 51}),
            (['lkit-cli/src/backup/rollback.rs'], {14, 17, 18, 19, 20, 23, 24, 27, 28, 29, 30, 31, 41, 42, 44, 45, 47, 48, 49, 51}),
            (['lkit-cli/src/daemon_operations/bootstrap.rs'], {27, 31} | bootstrap),
            (['lkit-cli/src/workflows/repair_service.rs'], {14, 20, 26, 29, 43}),
            (['lkit-cli/src/workflows/uninstall/native.rs'], {44}),
            (['lkit-cli/src/workflows/restore/mod.rs'], {18, 20, 24, 28, 31, 45, 48, 49}),
            (['lkit-cli/src/workflows/input.rs'], plan.COMPATIBILITY),
            (['lkit-cli/src/service/health.rs'], {36, 40}),
            (['lkit-cli/src/service/networkd.rs'], {26, 30, 31}),
            (['lkit-cli/src/release/mod.rs'], {17, 22, 23, 27, 29, 41, 44, 48, 49, 51}),
            (['scripts/qemu/network/compat_19.py', 'scripts/qemu/network/compat-22.sh'], {19, 22, 23}),
            (['scripts/qemu/network/compat_14.py'], {14, 20, 26, 29, 37}),
            (['scripts/qemu/network/compat_15.py'], {15, 21, 27, 30, 34, 35, 36, 37, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 51}),
            (['scripts/qemu/network/compat_16.py'], {16, 25, 27, 28, 30, 35, 37, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 51}),
            (['scripts/qemu/network/compat_17.py'], {17, 44}),
            (['scripts/qemu/network/compat_18.py'], {18, 20, 23, 24, 27, 28, 30, 37, 39, 41, 42, 43, 44, 45} | lifecycle),
            (['scripts/qemu/network/compat-25.sh'], {25, 27, 28, 30, 35, 37, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 51}),
            (['scripts/qemu/network/compat-31.sh'], {31, 37, 39, 48, 49}),
            (['scripts/qemu/network/initial_timeout.py'], {34, 35, 36, 40, 43, 44, 46}),
            (['scripts/qemu/network/redeploy_guest.py'], {43, 44}),
            (['scripts/qemu/network/socket_guest.py'], {22, 34, 35, 36, 40, 42, 43, 44, 45, 46, 47, 48}),
            (['scripts/qemu/network/compat-27.sh'], {27, 39, 41, 42, 46, 47, 48, 49, 51}),
            (['scripts/qemu/network/compat_30.py'], {30, 42, 43, 44, 46, 47, 48}),
            (['scripts/qemu/network/compat_36.py'], {36, 40}),
            (['scripts/qemu/network/custom.sh'], {34, 35, 36, 40, 42, 43, 44, 45}),
            (['scripts/qemu/network/wan_only.py'], {38}),
            (['scripts/qemu/network/custom_guest.py'], {18, 20, 22, 23, 24, 27, 28, 29, 30, 31} | bootstrap | lifecycle),
            (['scripts/qemu/network/compat.sh'], plan.COMPATIBILITY),
            (['scripts/qemu/network/setup.sh'], plan.COMPATIBILITY),
            (['scripts/qemu/network/install.sh'], plan.COMPATIBILITY),
            (['scripts/qemu/network/build-rootfs.sh'], plan.COMPATIBILITY),
            (['.github/actions/prepare-vm/action.yml'], plan.COMPATIBILITY),
            (['Cargo.lock'], plan.COMPATIBILITY),
        ]:
            with self.subTest(files=files):
                output = plan.select(files).outputs(pull_request=True)
                self.assertCountEqual(output['compatibility'], [f'compat-{i}' for i in expected])
                self.assertEqual('compatibility' in output['suites'], bool(expected))

    def test_weekly_and_manual_compatibility_cover_the_same_scripts(self):
        root = Path(__file__).resolve().parents[2]
        scripts = {p.stem for p in (root / 'scripts/qemu/network').glob('compat-*.sh')}
        workflow = (root / '.github/workflows/test-qemu-compatibility.yml').read_text()
        weekly = plan.event_plan('schedule', {'schedule': '17 20 * * 3'})[0].outputs()
        daily = plan.event_plan('schedule', {'schedule': '17 20 * * 0-2,4-6'})[0].outputs()
        self.assertEqual(set(weekly['compatibility']), scripts)
        matrix = re.search(r'\[\s*"compat-\d+"[^\]]*\]', workflow)
        self.assertIsNotNone(matrix)
        self.assertCountEqual(json.loads(matrix[0]), scripts)
        options = re.search(r'options:\s*(\[[^\]]*\]|(?:-\s*\S+\s*)+)', workflow)
        self.assertIsNotNone(options)
        self.assertRegex(options[1], r'\ball\b')
        self.assertCountEqual(re.findall(r'\b\d+\b', options[1]),
                              [name.removeprefix('compat-') for name in scripts])
        takeover = (root / '.github/workflows/test-qemu-network-takeover.yml').read_text()
        choices = re.search(r'options: \[standard, all, ([^\]]+)\]', takeover)
        self.assertIsNotNone(choices)
        self.assertCountEqual(re.findall(r'\d+', choices[1]), [s.removeprefix('compat-') for s in scripts])
        self.assertEqual(weekly['compatibility'][0], 'compat-50')
        for label, start in [('after-restore', 40), ('lifecycle', 46)]:
            self.assertIn(label, options[1])
            self.assertIn(label, choices[1])
            group = re.search(rf"== '{label}' && '(\[.*?\])'", workflow)
            self.assertIsNotNone(group)
            self.assertCountEqual(json.loads(group[1]), [f'compat-{i}' for i in range(start, start + 6)])
        for number in range(34, 52):
            name = f'compat-{number}'
            selected = plan.select([f'scripts/qemu/network/{name}.sh']).outputs()
            self.assertEqual(selected['suites'], ['compatibility'])
            consumers = {35: ['compat-40'], 36: ['compat-40'], 39: ['compat-48', 'compat-49'], 45: ['compat-48']}
            self.assertEqual(selected['compatibility'], [name, *consumers.get(number, [])])
        self.assertEqual(daily['compatibility'], [])
        self.assertEqual(set(weekly['suites']) - {'compatibility'}, set(daily['suites']))
        for output in (daily, weekly):
            self.assertEqual(output['network_mode'], 'full')
            self.assertEqual(set(output['host_groups']), plan.HOST_GUESTS)
            self.assertTrue(output['needs_network_base'])

    def test_flare_crash_imports_select_rescue(self):
        for name in ('initial_timeout.py', 'compat_15.py', 'host_probe.py', 'flare_crash.py'):
            with self.subTest(name=name):
                result = plan.select(['scripts/qemu/network/' + name]).outputs()
                self.assertIn('rescue', result['suites'])
        self.assertNotIn('rescue', plan.select(['scripts/qemu/network/initial-timeout.sh']).outputs()['suites'])

    def test_qemu_workflow_selection(self):
        restore = plan.select(['scripts/qemu/network/restore-journey.sh']).outputs()
        self.assertEqual(restore['suites'], ['compatibility', 'network'])
        self.assertEqual(restore['compatibility'], ['compat-37', 'compat-45'])
        for workflow, suites in [
            ('test-qemu-compatibility', {'compatibility'}),
            ('test-qemu-custom', {'custom'}),
            ('test-qemu-network-restore', {'network'}),
            ('test-qemu-network-takeover', {'network', 'compatibility'}),
            ('run-qemu-network', {'network', 'custom', 'compatibility'}),
        ]:
            with self.subTest(workflow=workflow):
                selected = plan.select([f'.github/workflows/{workflow}.yml'])
                branch = selected.outputs()
                pr = selected.outputs(pull_request=True)
                self.assertEqual(branch['suites'], sorted(suites))
                self.assertEqual(selected.compatibility,
                                 plan.COMPATIBILITY if 'compatibility' in suites else set())
                self.assertEqual(branch['network_mode'], 'full' if 'network' in suites else '')
                self.assertEqual(pr, dict(branch, network_mode='recovery' if 'network' in suites else ''))

    def test_custom_inputs_survive_full_regression_in_either_order(self):
        for path in [
            '.github/workflows/run-qemu-network.yml',
            '.github/workflows/test-qemu-custom.yml',
            'scripts/qemu/network/custom.sh',
            'scripts/qemu/network/custom_guest.py',
            'scripts/qemu/network/compat_15.py',
            'scripts/qemu/network/offline-source.json',
        ]:
            with self.subTest(path=path):
                self.assertIn('custom', plan.select([path]).suites)
            for fallback in ('Cargo.lock', 'Cargo.toml', 'lkit-cli/Cargo.toml', 'unknown'):
                for paths in itertools.permutations([path, fallback]):
                    with self.subTest(paths=paths):
                        self.assertEqual(plan.select(paths), plan.Plan.full(include_custom=True))

    def test_update_pty_uses_english_prompts(self):
        for path, expected in [
            ('locales/en/update.en.toml', ['compat-51']),
            ('locales/en/interactive.en.toml', ['compat-51']),
            ('src/keys/update.rs', ['compat-51']),
            ('src/keys/interactive.rs', ['compat-51']),
            ('src/i18n.rs', ['compat-51']),
            ('locales/zh/update.zh.toml', []),
            ('locales/zh/interactive.zh.toml', []),
            ('locales/en/console.en.toml', []),
        ]:
            with self.subTest(path=path):
                output = plan.select(['lkit-cli/' + path]).outputs()
                self.assertEqual(output['compatibility'], expected)
                self.assertEqual(output['packages'], ['lkit-cli'])
                self.assertEqual(output['shards'], ['console'])
                suites = ['compatibility', 'fixture', 'rust'] if expected else ['fixture', 'rust']
                self.assertEqual(output['suites'], suites)

    def test_flare_matrix_runs_each_linux_scenario_once(self):
        directory = Path(__file__).resolve().parents[1] / 'flare'
        expected = [file.stem.removeprefix('e2e-') for file in directory.glob('e2e-*.sh')]
        quick = plan.flare_matrix('quick')
        self.assertIn('containerlab', quick)
        self.assertLess(len(quick), len(expected))
        self.assertCountEqual([name for group in quick for name in group.split('+')], expected)
        self.assertCountEqual(plan.flare_matrix('full'), expected)
        for scenario in expected:
            self.assertEqual(plan.flare_matrix('full', scenario), [scenario])
        with self.assertRaises(ValueError):
            plan.flare_matrix('quick', 'unknown')
        with self.assertRaises(ValueError):
            plan.flare_matrix('unknown')

    def test_only_affected_crates_and_scenarios_run(self):
        for path, suites, shards, packages in [
            ('docs/service/socks/README.md', set(), set(), set()),
            ('docs/testing/README.md', set(), set(), set()),
            ('.gitignore', set(), set(), set()),
            ('.github/ISSUE_TEMPLATE/bug-report.en.yml', set(), set(), set()),
            ('scripts/ci/test_plan.py', set(), set(), set()),
            ('crates/lkit-hostnet/src/ifupdown/edit.rs', {'rust', 'hostnet'}, set(), {'lkit-hostnet'}),
            ('crates/lkit-hostnet/tests/ifupdown_real.rs', {'rust', 'hostnet'}, set(), {'lkit-hostnet'}),
            ('crates/lkit-publish/src/lib.rs', {'rust', 'publish', 'lifecycle'}, set(), {'lkit-publish'}),
            ('crates/lkit-test-fixture/src/bin/lkit-fixture-release.rs',
             {'rust', 'lifecycle'}, set(), {'lkit-test-fixture'}),
            ('crates/lkit-test-fixture/src/lib.rs', {'rust', 'fixture', 'lifecycle'},
             plan.SHARDS, {'lkit-test-fixture', 'lkit-cli'}),
            ('lkit-cli/src/mirror/apt/parse.rs', {'rust'}, set(), {'lkit-cli'}),
            ('landscape-flare/src/tui/render.rs', {'rust'}, set(), {'landscape-flare'}),
            ('landscape-flare/src/client/session.rs', {'rust', 'flare', 'rescue', 'alpine'},
             set(), {'landscape-flare'}),
            ('lkit-cli/src/software/base.rs', {'rust', 'alpine', 'software'}, set(), {'lkit-cli'}),
            ('lkit-cli/src/workflows/uninstall/native.rs', {'rust', 'fixture', 'lifecycle', 'network'},
             {'console', 'uninstall', 'switch'}, {'lkit-cli'}),
            ('lkit-cli/src/commands/reconcile.rs', {'rust', 'fixture', 'lifecycle'},
             {'daemon', 'install'}, {'lkit-cli'}),
            ('lkit-cli/src/commands/service.rs', {'rust', 'fixture'},
             {'console', 'daemon', 'repair-service'}, {'lkit-cli'}),
            ('lkit-cli/src/console/preflight.rs', {'rust', 'fixture'}, {'console'}, {'lkit-cli'}),
            ('lkit-cli/src/keys/console.rs', {'rust', 'fixture'}, {'console'}, {'lkit-cli'}),
            ('lkit-cli/src/console/tests/wizard.rs', {'rust'}, set(), {'lkit-cli'}),
            ('lkit-cli/src/console/tests/snapshots/screen.snap', {'rust'}, set(), {'lkit-cli'}),
            ('lkit-cli/src/daemon_operations/tests.rs', {'rust'}, set(), {'lkit-cli'}),
            ('lkit-cli/tests/install_fixture_e2e/self_cmd.rs', {'fixture'}, {'self'}, set()),
            ('lkit-cli/tests/install_fixture_e2e/support/repo.rs', {'fixture'}, plan.SHARDS, set()),
            ('scripts/test-qemu-network-takeover.sh', {'network', 'rescue'}, set(), set()),
            ('scripts/lib/qemu-boot.sh', {'alpine', 'sysvinit'}, set(), set()),
            ('scripts/ci/install-runner-tools.sh', {'musl', 'alpine', 'sysvinit', 'network', 'rescue'},
             set(), set()),
        ]:
            with self.subTest(path=path):
                selected = plan.select([path])
                self.assertEqual((selected.suites, selected.shards, selected.packages),
                                 (suites, shards, packages))

    def test_whole_host_guests_are_selected_independently(self):
        uninstall = 'lkit-cli/src/workflows/uninstall/native.rs'
        migrate = 'lkit-cli/src/commands/migrate.rs'
        ubuntu = 'scripts/qemu/network/build-ubuntu-rootfs.sh'
        for paths, groups in [
            ([uninstall], ['redeploy']),
            ([migrate], ['migrate']),
            ([ubuntu], ['ubuntu-2404', 'ubuntu-2604']),
            ([migrate, uninstall], ['migrate', 'redeploy']),
            (['scripts/qemu/network/wan_only.py'], ['wan-only']),
            (['scripts/qemu/network/initial-timeout.sh'], ['initial-timeout']),
            (['scripts/qemu/network/compat_16.py'], ['redeploy']),
        ]:
            with self.subTest(paths=paths):
                selected = plan.select(paths).outputs()
                self.assertEqual(selected['network_mode'], 'host')
                self.assertEqual(selected['host_groups'], groups)
        mixed = plan.select([migrate, 'lkit-cli/src/service/resolv.rs']).outputs()
        self.assertEqual(mixed['network_mode'], 'takeover')
        self.assertEqual(set(mixed['host_groups']), plan.TAKEOVER_GUESTS | {'migrate'})
        for pr in (True, False):
            full = plan.Plan.full().outputs(pull_request=pr)
            self.assertEqual(set(full['host_groups']), plan.HOST_GUESTS)
            self.assertTrue(full['needs_network_base'])

    def test_ubuntu_guests_skip_debian_base_only_without_other_consumers(self):
        ubuntu = 'scripts/qemu/network/ubuntu-networkd.sh'
        for name in ('build-ubuntu-rootfs.sh', 'ubuntu-networkd.sh', 'ubuntu-networkd-guest.sh'):
            with self.subTest(name=name):
                output = plan.select(['scripts/qemu/network/' + name]).outputs()
                self.assertEqual(output['suites'], ['network'])
                self.assertEqual(output['network_mode'], 'host')
                self.assertEqual(output['host_groups'], ['ubuntu-2404', 'ubuntu-2604'])
                self.assertFalse(output['needs_network_base'])
        for path in [
            'scripts/qemu/network/initial-timeout.sh',
            'scripts/qemu/network/compat-51.sh',
            '.github/workflows/test-qemu-custom.yml',
            '.github/workflows/test-flare-rescue-vm.yml',
            'lkit-cli/src/service/preflight.rs',
            'lkit-cli/src/proxy.rs',
        ]:
            for paths in ([path], [ubuntu, path]):
                with self.subTest(paths=paths):
                    self.assertTrue(plan.select(paths).outputs()['needs_network_base'])
        for paths in (['README.md'], [ubuntu, '.github/workflows/test-qemu-sysvinit.yml']):
            with self.subTest(paths=paths):
                self.assertFalse(plan.select(paths).outputs()['needs_network_base'])

    def test_unit_only_inputs_have_whole_module_coverage(self):
        root = Path(__file__).resolve().parents[2]
        manifest = set((root / 'scripts/ci/lkit-unit-tests.txt').read_text().splitlines())
        for source, modules in plan.CLI_UNIT_FILES.items():
            path = 'lkit-cli/src/' + source
            with self.subTest(path=path):
                self.assertTrue((root / path).is_file())
                self.assertTrue(set(modules.split()) <= manifest)
                self.assertEqual(plan.select([path]), plan.Plan(suites={'rust'}, packages={'lkit-cli'}))

    def test_test_only_exceptions_do_not_mask_other_inputs(self):
        production = 'lkit-cli/src/console/network_wizard/mod.rs'
        wizard = 'lkit-cli/src/console/tests/wizard.rs'
        selected = plan.select([wizard, production])
        self.assertEqual(selected, plan.select([production]))
        self.assertEqual(selected.network_mode, 'takeover')
        self.assertIn('network', selected.shards)
        self.assertIn('alpine', plan.select(['lkit-cli/src/software/new_tests.rs']).suites)
        self.assertIn('network', plan.select(['lkit-cli/src/daemon_operations/main.rs']).suites)
        self.assertEqual(plan.select([wizard, 'Cargo.lock']), plan.Plan.full())

    def test_all_existing_fixture_modules_are_classified(self):
        directory = Path('lkit-cli/tests/install_fixture_e2e')
        root = Path(__file__).resolve().parents[2]
        modules = {file.stem for file in (root / directory).glob('*.rs')} - {'main'}
        self.assertEqual({plan.fixture_domain(module) for module in modules}, plan.SHARDS)
        for module in modules:
            chosen = plan.select([str(directory / f'{module}.rs')])
            self.assertEqual(chosen.shards, {plan.fixture_domain(module)})

    def test_unknown_paths_and_build_inputs_always_select_full_regression(self):
        for path in ['Cargo.lock', '.cargo/config.toml', 'lkit-cli/Cargo.toml', 'rust-toolchain.toml',
                     'scripts/ci/plan.py', 'crates/new/src/lib.rs', 'lkit-cli/src/new.rs',
                     'lkit-cli/tests/install_fixture_e2e/new.rs', '.github/workflows/ci.yml']:
            with self.subTest(path=path):
                self.assertEqual(plan.select(['README.md', path]), plan.Plan.full())

    def test_unions_are_independent_of_file_order(self):
        narrow = ['service/preflight.rs', 'service/resolv.rs']
        for parts, expected in [(narrow, 'takeover'), (narrow + ['proxy.rs'], 'recovery'),
                                (narrow + ['proxy.rs', 'workflows/restore/mod.rs'], 'full')]:
            for ordering in itertools.permutations(parts):
                selected = plan.select(['lkit-cli/src/' + path for path in ordering])
                self.assertIn('network', selected.suites)
                self.assertEqual(selected.outputs()['network_mode'], expected)
        selected = plan.select(['.github/workflows/test-rust.yml', 'lkit-cli/src/mirror/apt/mod.rs'])
        self.assertEqual(selected.outputs()['packages'], ['workspace'])

    def test_pr_defers_long_scenarios_without_dropping_suites(self):
        for paths, pr_modes, branch_modes in [
            (['Cargo.lock'], ('quick', 'recovery'), ('full', 'full')),
            (['scripts/flare/e2e-connections.sh'], ('quick', ''), ('full', '')),
            (['lkit-cli/src/workflows/restore/mod.rs'], ('', 'recovery'), ('', 'full')),
            (['lkit-cli/src/proxy.rs'], ('', 'recovery'), ('', 'recovery')),
            (['lkit-cli/src/service/preflight.rs'], ('', 'takeover'), ('', 'takeover')),
            (['README.md'], ('', ''), ('', '')),
        ]:
            with self.subTest(paths=paths):
                selected = plan.select(paths)
                pr = selected.outputs(pull_request=True)
                branch = selected.outputs()
                self.assertEqual((pr['flare_mode'], pr['network_mode']), pr_modes)
                self.assertEqual((branch['flare_mode'], branch['network_mode']), branch_modes)
                for key in ('suites', 'packages', 'shards'):
                    self.assertEqual(pr[key], branch[key])

    @patch.object(plan, 'git')
    def test_rename_includes_deleted_source_and_new_destination(self, git):
        git.return_value = b'crates/lkit-hostnet/src/lib.rs\0docs/name with\nnewline.md\0'
        paths = plan.changes('old', 'new')
        git.assert_called_once_with('diff', '--no-renames', '--name-only', '-z', 'old', 'new', '--')
        self.assertEqual(paths[-1], 'docs/name with\nnewline.md')
        self.assertEqual(plan.select(paths).suites, {'rust', 'hostnet'})


class BaselineTests(unittest.TestCase):
    def setUp(self):
        self.base, self.before, self.head = 'a' * 40, 'b' * 40, 'c' * 40
        self.event = {
            'action': 'synchronize', 'before': self.before, 'repository': {'id': 2},
            'pull_request': {'number': 31, 'head': {'sha': self.head, 'ref': 'topic/ci+jobs', 'repo': {'id': 2}},
                             'base': {'sha': self.base}},
        }
        self.run = {'id': 99, 'path': '.github/workflows/ci.yml',
                    'head_sha': self.before, 'head_repository': {'id': 2},
                    'pull_requests': [{'number': 31}], 'conclusion': 'success'}
        self.parents = f'{self.base} {self.head}\n'.encode()
        self.marker = {'name': 'ci-plan-v2-31-' + self.base, 'expired': False}
        env = patch.dict(os.environ, GITHUB_RUN_ATTEMPT='1')
        env.start()
        self.addCleanup(env.stop)

    def select_pr(self, *, runs=None, artifacts=None, ancestor=True):
        metadata = [{'workflow_runs': [self.run] if runs is None else runs},
                    {'artifacts': [self.marker] if artifacts is None else artifacts}]
        with patch.object(plan, 'actions', side_effect=metadata), patch.object(plan, 'git') as git:
            git.side_effect = [self.parents, b'' if ancestor else subprocess.CalledProcessError(1, 'git')]
            with patch.object(plan, 'changes', return_value=['docs/test.md']) as changes:
                selected, scope, marker = plan.event_plan('pull_request', self.event)
                self.assertEqual(selected.suites, set())
                self.assertEqual(marker, self.marker['name'])
                return git.call_args, changes.call_args, scope

    def test_verified_previous_revision_allows_incremental_diff(self):
        ancestor, diff, scope = self.select_pr()
        self.assertEqual(ancestor, call('merge-base', '--is-ancestor', self.before, self.head))
        self.assertEqual(diff, call(self.before, self.head))
        self.assertEqual(scope, f'Incremental {self.before}..{self.head}')

    def test_unsuccessful_updates_keep_all_changes_since_verified_ancestor(self):
        baseline = 'd' * 40
        valid = dict(self.run, id=96, head_sha=baseline)
        for outcome in ['failure', 'cancelled', None]:
            runs = [dict(self.run, conclusion=outcome),
                    dict(self.run, head_repository={'id': 3}),
                    dict(self.run, pull_requests=[{'number': 17}]), valid]
            metadata = [{'workflow_runs': runs}, {'artifacts': [self.marker]}]
            paths = ['scripts/flare/e2e-connections.sh', 'lkit-cli/tests/install_fixture_e2e/install.rs']
            with self.subTest(outcome=outcome), patch.object(plan, 'git', return_value=self.parents) as git, \
                 patch.object(plan, 'actions', side_effect=metadata) as api, \
                 patch.object(plan, 'changes', return_value=paths) as changes:
                selected, scope, _ = plan.event_plan('pull_request', self.event)
                self.assertEqual(selected.suites, {'fixture', 'flare'})
                self.assertEqual(selected.shards, {'install'})
                changes.assert_called_once_with(baseline, self.head)
                self.assertIn(f'{baseline}..{self.head}', scope)
                self.assertIn('branch=topic%2Fci%2Bjobs', api.call_args_list[0].args[0])
                self.assertEqual(api.call_args, call('runs/96/artifacts?per_page=100'))
                git.assert_any_call('merge-base', '--is-ancestor', baseline, self.before)
                git.assert_any_call('merge-base', '--is-ancestor', self.before, self.head)

    def test_old_success_cannot_cross_a_rewrite_or_base_change(self):
        runs = [dict(self.run, conclusion='cancelled'), dict(self.run, id=96, head_sha='d' * 40)]
        self.assertEqual(self.select_pr(runs=runs, artifacts=[])[1], call(self.base, 'HEAD'))
        for checks in [(1,), (0, 1)]:
            statuses = [subprocess.CalledProcessError(i, 'git') if i else b'' for i in checks]
            metadata = [{'workflow_runs': runs}, {'artifacts': [self.marker]}]
            with self.subTest(checks=checks), patch.object(plan, 'git', side_effect=[self.parents, *statuses]), \
                 patch.object(plan, 'actions', side_effect=metadata), patch.object(plan, 'changes', return_value=[]) as changes:
                plan.event_plan('pull_request', self.event)
                changes.assert_called_once_with(self.base, 'HEAD')

    def test_stale_event_base_allows_reuse_only_on_matching_actual_base(self):
        self.event['pull_request']['base']['sha'] = 'd' * 40
        ancestor, diff, scope = self.select_pr()
        self.assertEqual(ancestor, call('merge-base', '--is-ancestor', self.before, self.head))
        self.assertEqual(diff, call(self.before, self.head))
        self.assertIn('event base differs from checkout', scope)

    def test_target_advanced_during_checkout_uses_actual_base_for_diff_and_marker(self):
        actual = 'd' * 40
        metadata = [{'workflow_runs': [self.run]}, {'artifacts': [self.marker]}]
        with patch.object(plan, 'git', return_value=f'{actual} {self.head}\n'.encode()) as git, \
             patch.object(plan, 'actions', side_effect=metadata), \
             patch.object(plan, 'changes', return_value=['scripts/flare/e2e-docker.sh']) as changes:
            selected, scope, marker = plan.event_plan('pull_request', self.event)
            git.assert_called_once_with('show', '-s', '--format=%P', 'HEAD')
            self.assertIn('no valid previous marker', scope)
            changes.assert_called_once_with(actual, 'HEAD')
            self.assertEqual(marker, 'ci-plan-v2-31-' + actual)
            self.assertEqual(selected.suites, {'flare'})

    def test_unverified_merge_runs_all_suites_without_an_incremental_marker(self):
        for parents in [b'', self.base.encode(), f'{self.base} {self.before}'.encode(),
                        f'{self.base} {self.head} {self.before}'.encode()]:
            with self.subTest(parents=parents), patch.object(plan, 'git', return_value=parents), \
                 patch.object(plan, 'actions') as actions:
                selected, _, marker = plan.event_plan('pull_request', self.event)
                self.assertEqual(selected, plan.Plan.full(include_custom=True))
                self.assertEqual(marker, '')
                actions.assert_not_called()

    def test_incomplete_or_unrelated_verification_falls_back_to_entire_pr(self):
        for kwargs in [
            {'runs': []}, {'runs': [dict(self.run, conclusion='failure')]},
            {'runs': [dict(self.run, conclusion='cancelled')]},
            {'runs': [dict(self.run, conclusion=None)]},
            {'runs': [dict(self.run, head_sha=self.head)]},
            {'runs': [dict(self.run, head_repository={'id': 3})]},
            {'runs': [dict(self.run, path='.github/workflows/test-rust.yml')]},
            {'runs': [dict(self.run, pull_requests=[{'number': 30}])]},
            {'artifacts': []}, {'artifacts': [dict(self.marker, expired=True)]},
            {'artifacts': [dict(self.marker, name='ci-plan-v2-31-another-base')]},
            {'artifacts': [dict(self.marker, name='ci-plan-31-' + self.base)]},
            {'ancestor': False},
        ]:
            with self.subTest(kwargs=kwargs):
                self.assertEqual(self.select_pr(**kwargs)[1], call(self.base, 'HEAD'))

    def test_forks_new_prs_and_reruns_do_not_consult_prior_results(self):
        def reason():
            return plan.incremental_blocker(self.event)

        with patch.object(plan, 'actions') as actions:
            with patch.dict(self.event, action='opened'):
                self.assertEqual(reason(), 'not a PR update')
            with patch.dict(self.event, before=''):
                self.assertEqual(reason(), 'missing previous revision')
            with patch.dict(self.event['repository'], id=3):
                self.assertEqual(reason(), 'fork PR')
            with patch.dict(os.environ, GITHUB_RUN_ATTEMPT='2'):
                self.assertEqual(reason(), 'workflow rerun')
            actions.assert_not_called()

    def test_missing_metadata_or_history_never_turns_into_zero_checks(self):
        with patch.object(plan, 'git', return_value=self.parents), \
             patch.object(plan, 'actions', side_effect=subprocess.TimeoutExpired('gh', 15)), \
             patch.object(plan, 'changes', side_effect=subprocess.CalledProcessError(1, 'git')):
            self.assertEqual(plan.event_plan('pull_request', self.event)[0], plan.Plan.full(include_custom=True))
        self.assertEqual(plan.event_plan('schedule', {})[0], plan.Plan.full())
        manual = plan.Plan.full()
        manual.suites.add('custom')
        self.assertEqual(plan.event_plan('workflow_dispatch', {})[0], plan.Plan.full())
        self.assertEqual(plan.event_plan('workflow_dispatch', {'inputs': {'include_custom': 'true'}})[0], manual)

    def test_custom_branch_always_selects_all_custom_groups_without_a_baseline(self):
        event = {'ref': 'refs/heads/ci-custom-deployment-e2e'}
        with patch.object(plan, 'last_push') as baseline:
            selected, _, marker = plan.event_plan('push', event)
            baseline.assert_not_called()
        self.assertEqual(selected.outputs()['suites'], ['custom'])
        self.assertEqual(marker, '')

    def test_push_uses_last_successful_ancestor_even_after_superseded_merges(self):
        event = {'ref': 'refs/heads/main', 'before': self.before, 'after': self.head}
        with patch.object(plan, 'actions', return_value={'workflow_runs': [{'head_sha': self.base}]}), \
             patch.object(plan, 'git') as git, patch.object(plan, 'changes', return_value=[]) as changes:
            plan.event_plan('push', event)
            git.assert_called_once_with('merge-base', '--is-ancestor', self.base, self.head)
            changes.assert_called_once_with(self.base, 'HEAD')
            git.side_effect = subprocess.CalledProcessError(1, 'git')
            self.assertEqual(plan.event_plan('push', event)[0], plan.Plan.full(include_custom=True))
        with patch.object(plan, 'actions', return_value={'workflow_runs': []}):
            self.assertEqual(plan.event_plan('push', event)[0], plan.Plan.full(include_custom=True))


if __name__ == '__main__':
    unittest.main()
