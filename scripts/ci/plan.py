#!/usr/bin/env python3
"""Select CI suites from the tested Git trees. Only fixed identifiers reach Actions."""
import argparse
from dataclasses import dataclass, field
from fnmatch import fnmatchcase
import json
import os
from pathlib import Path
import re
import subprocess
from urllib.parse import urlencode


# Entries are additive. Unclassified files (including new crates and global
# build settings) deliberately select every suite. Globs match across '/'.
SUITES = {
    'rust', 'fixture', 'lifecycle', 'software', 'hostnet', 'publish', 'musl',
    'flare', 'rescue', 'network', 'alpine', 'sysvinit',
}
# Long domains run alone. Pack short domains into the same runner while
# keeping separate libtest processes and selecting only the affected domains.
FIXTURE_RUNNERS = (
    ('switch',), ('restore', 'fault-matrix'), ('repair',), ('migrate',),
    ('update', 'frontend'), ('console', 'daemon'), ('reinit', 'network'),
    ('install', 'uninstall', 'self', 'repair-service', 'manager-backends'),
)
SHARDS = {domain for runner in FIXTURE_RUNNERS for domain in runner}
# Short PR scenarios can share Docker's local build cache. Containerlab
# builds static binaries and manages its own topology on a separate runner.
FLARE_RUNNERS = (
    ('containerlab',), ('connections', 'double-capture'), ('docker', 'ratelimit'),
    ('same-segment', 'multiclient', 'daemon'),
)
# Ordered by coverage. "network" is the complete VM run, including the
# production 600-second timeout. A narrower match can never lower this level.
NETWORK_MODES = ('', 'takeover', 'recovery', 'network')
UBUNTU_GUESTS = {'ubuntu-2404', 'ubuntu-2604'}
TAKEOVER_GUESTS = UBUNTU_GUESTS | {'initial-timeout', 'wan-only'}
HOST_GUESTS = TAKEOVER_GUESTS | {'migrate', 'redeploy'}
HOST_SCRIPTS = {
    'ubuntu-networkd.sh ubuntu-networkd-guest.sh build-ubuntu-rootfs.sh': ' '.join(sorted(UBUNTU_GUESTS)),
    'initial-timeout.sh': 'initial-timeout',
    'initial_timeout.py': 'initial-timeout rescue',
    'wan-only.sh wan_only.py': 'wan-only',
    'migrate.sh migrate_guest.py': 'migrate',
    'redeploy.sh redeploy_guest.py': 'redeploy',
}
# Existing release helpers imported by the independent whole-host guests.
HOST_COMPAT_IMPORTS = {14: 'migrate', 15: 'initial-timeout redeploy rescue custom', 16: 'redeploy',
                       18: 'redeploy', 25: 'redeploy', 30: 'redeploy'}
# JNY-32 and JNY-33 have separate redeploy and migrate jobs.
BOOTSTRAP_JOURNEYS = set(range(34, 46))
LIFECYCLE_JOURNEYS = set(range(46, 52))
COMPATIBILITY = set(range(14, 32)) | BOOTSTRAP_JOURNEYS | LIFECYCLE_JOURNEYS
# Scenarios that source or import another scenario's helpers.
COMPAT_CONSUMERS = {
    14: {20, 26, 29},
    15: {21, 27, 30, 34, 35, 36, 37, 45},
    16: {25},
    17: {44},
    18: {20, 23, 24, 27, 28, 30, 45, 50},
    19: {22, 23},
    20: {37},
    25: {27, 28, 30, 35, 37, 45},
    27: {39, 41, 42, 46, 47, 48, 49, 51},
    30: {42, 43, 44, 46, 47, 48},
    31: {37, 39},
    35: {40},
    36: {40},
    39: {48, 49},
    45: {48},
}
# Match production paths after the unit-only exclusions below. Take the union
# for changes spanning several domains (e.g. switch + restore).
COMPAT_CLI = [
    ('commands/self*.rs workflows/repair_service.rs daemon_supervisor.rs', {14, 20, 26, 29}),
    ('daemon.rs deployment/runtime.rs', {30}),
    ('daemon_operations/reinit.rs', {15, 21, 26, 30, 42}),
    ('daemon_operations/maintenance.rs', {14, 20, 23, 29, 31}),
    ('daemon_operations.rs daemon_operations/local.rs deployment/state.rs', COMPATIBILITY),
    ('deployment/transaction/*', {18, 19, 20, 22, 23, 28, 30}),
    ('network/takeover.rs network/recovery.rs commands/network.rs', {15, 18, 20, 21, 24, 26, 28, 30, 31}),
    ('network/discovery.rs service/networkd.rs service/host_network.rs', {26, 30, 31}),
    ('workflows/reinit* commands/reinit*.rs network/config_cli.rs workflows/install/init_config.rs',
     {15, 16, 21, 26, 30, 42}),
    ('workflows/switch* commands/switch.rs commands/update.rs workflows/install/switch_tests.rs',
     {16, 17, 18, 19, 21, 22, 23, 24, 25, 27, 28}),
    ('release/* proxy.rs', {17, 22, 23, 27, 29, 41, 44}),
    ('backup/* commands/backup/* strict_tar.rs', {14, 17, 18, 19, 20, 23, 24, 27, 28, 29, 30, 31}),
    ('commands/restore.rs workflows/restore/*', {18, 20, 24, 28, 31, 45}),
    ('workflows/bootstrap/* daemon_operations/bootstrap.rs', {27, 31}),
    ('network/config.rs workflows/install/native.rs commands/restore.rs network/takeover.rs', {27}),
    ('workflows/bootstrap/* daemon_operations/bootstrap.rs workflows/install/native.rs '
     'commands/restore.rs network/config.rs network/takeover.rs '
     'network/discovery.rs backup/lkb/* backup/export.rs backup/snapshot.rs '
     'commands/backup/create.rs strict_tar.rs', BOOTSTRAP_JOURNEYS),
    ('deployment/transaction/* network/recovery.rs commands/network.rs '
     'service/host_network.rs network/network_manager.rs service/resolv.rs', {34, 35, 36, 40, 42, 44, 45}),
    ('service/health.rs', {36, 40}),
    ('workflows/switch* commands/switch.rs commands/update.rs', {39, 41}),
    ('workflows/repair_service.rs commands/repair.rs service/manager*.rs service/systemd*.rs', {43}),
    ('workflows/uninstall/* commands/uninstall.rs commands/install*.rs workflows/install/* '
     'daemon_operations/install.rs', {44}),
    ('backup/rollback.rs', {41, 42, 44, 45}),
    ('commands/install*.rs daemon_operations/install.rs workflows/install/* network/config*.rs '
     'network/takeover.rs network/discovery.rs', {46, 47}),
    ('workflows/reinit* commands/reinit*.rs daemon_operations/reinit.rs', {47}),
    ('deployment/transaction/* network/recovery.rs commands/network.rs', {46, 47, 48, 49}),
    ('workflows/switch* commands/switch.rs release/* proxy.rs', {48, 49, 51}),
    ('commands/update.rs keys/update.rs keys/interactive.rs i18n.rs', {51}),
    ('commands/restore.rs workflows/restore/*', {48, 49}),
    ('backup/* commands/backup/* strict_tar.rs', {47, 48, 49, 51}),
    ('commands/auth.rs commands/custom.rs commands/package.rs package/* daemon_operations/custom.rs', {50}),
]
# Only cfg(test) files with a complete, reviewed module in the unit manifest
# can bypass their production directory's integration jobs. No *_tests globs.
CLI_UNIT_FILES = {
    'check/service_tests.rs': 'check::service::tests',
    'commands/self_upgrade_tests.rs': 'commands::lkit_self::upgrade_tests',
    'daemon_operations/tests.rs': 'daemon_operations::tests',
    'service/manager_enablement_restore_tests.rs': 'service::manager::enablement_restore_tests',
    'service/systemd_boot_tests.rs': 'service::systemd::boot::tests',
    'service/systemd_enablement_tests.rs': 'service::systemd::enablement::tests',
    'software/base/alpine_tests.rs': 'software::base::alpine_tests',
    'software/docker/apk_tests.rs': 'software::docker::apk_tests',
    'workflows/orphan_cleanup_tests.rs': ('workflows::uninstall::cleanup::orphan_cleanup_tests '
                                          'workflows::migrate::native::orphan_cleanup_tests'),
    'workflows/restore/confirmation_tests.rs': 'workflows::restore::confirmation::tests',
    **{f'console/tests/{name}.rs': f'console::tests::{name}' for name in (
        'app', 'backup', 'cgroup', 'daemon', 'gates', 'install', 'invariants', 'mirror', 'ops',
        'proxy', 'reinit', 'snapshots', 'software', 'sources', 'update', 'wizard',
    )},
}

# path(s), additional suites, fixture shards. Every production CLI edit also
# runs the reviewed CLI manifest and i18n tests. Shared paths use broader rules.
CLI = [
    ('commands/auth.rs', '', 'console'),
    ('mirror/* commands/set_mirror.rs', '', ''),
    ('software/* commands/software.rs', 'software alpine', ''),
    ('flare/* commands/flare.rs', 'flare rescue alpine', 'daemon self network'),
    ('console/* interaction/presentation/* i18n.rs keys/*.rs', '', 'console'),
    ('console/network_wizard/*', 'takeover', 'network install reinit'),
    ('frontend/* commands/frontend.rs', 'lifecycle', 'console frontend switch update repair'),
    ('workflows/migrate/* commands/migrate*.rs', 'lifecycle migrate', 'console migrate'),
    ('workflows/repair*.rs commands/repair.rs', 'lifecycle', 'console repair repair-service'),
    ('commands/reconcile.rs', 'lifecycle', 'daemon install'),
    ('commands/service.rs', '', 'console daemon repair-service'),
    ('workflows/repair_service.rs', 'alpine sysvinit recovery', 'manager-backends self'),
    ('workflows/reinit* commands/reinit*.rs', 'recovery', 'console reinit network'),
    ('workflows/uninstall/* commands/uninstall.rs', 'lifecycle redeploy', 'console uninstall switch'),
    ('workflows/switch* workflows/trial.rs commands/switch.rs commands/update.rs '
     'commands/custom.rs package/* commands/package.rs', 'lifecycle',
     'switch update frontend repair console fault-matrix daemon'),
    ('backup/* commands/backup/* commands/restore.rs workflows/restore/* strict_tar.rs',
     'lifecycle network musl', '*'),
    ('network/* commands/network.rs', 'network rescue', 'network install reinit restore daemon console'),
    ('check/* commands/check.rs', 'takeover alpine sysvinit', 'install reinit console manager-backends'),
    ('service/openrc*.rs', 'alpine lifecycle', 'manager-backends self repair-service'),
    ('service/sysvinit.rs', 'sysvinit lifecycle', 'manager-backends self repair-service'),
    ('service/resolv.rs service/networkd.rs service/host_network.rs', 'takeover rescue',
     'network install reinit restore'),
    ('service/preflight.rs', 'takeover alpine sysvinit', 'install reinit console manager-backends'),
    ('service/manager*.rs service/process.rs service/systemd*.rs',
     'lifecycle recovery rescue alpine sysvinit', '*'),
    ('commands/self*.rs', 'recovery rescue alpine sysvinit', 'self repair-service manager-backends'),
    ('release/* proxy.rs', 'lifecycle recovery musl', '*'),
    ('workflows/install/* commands/install*.rs', 'lifecycle takeover rescue alpine sysvinit', '*'),
    ('daemon* deployment/* commands/manage.rs commands/existing.rs workflows/bootstrap/*',
     'lifecycle network rescue flare alpine sysvinit software musl', '*'),
    ('bin/* fixture_diagnostics_tests.rs', '', '*'),
]
# Cargo-only crates and system adapters are separate inputs. The publisher and
# CLI both depend on lkit-repository, but neither depends on lkit-hostnet.
RULES = [
    ('crates/lkit-hostnet/* docs/network/hostnet.md docs/testing/scenarios/functional/hostnet.md',
     'hostnet', '', 'lkit-hostnet'),
    ('crates/lkit-publish/*', 'publish lifecycle', '', 'lkit-publish'),
    ('crates/lkit-repository/*', 'publish lifecycle musl recovery', '*',
     'lkit-repository lkit-publish lkit-cli'),
    ('crates/lkit-test-fixture/*', 'lifecycle', '*', 'lkit-test-fixture lkit-cli'),
    ('landscape-terrain-proto/*', 'flare rescue musl alpine', 'daemon self network',
     'landscape-terrain-proto landscape-flare lkit-cli'),
    ('landscape-flare/*', 'flare rescue alpine', '', 'landscape-flare'),
    ('lkit-cli/locales/*', '', 'console', 'lkit-cli'),
    ('lkit-cli/tests/i18n_cli*', '', '', 'lkit-cli'),
    ('lkit-cli/tests/install_fixture_e2e/support/* lkit-cli/tests/install_fixture_e2e/main.rs', '', '*', ''),
    ('scripts/docker/lifecycle/* scripts/test-docker-lifecycle.sh', 'lifecycle', '', ''),
    ('scripts/lib/rustfs-test.sh', 'lifecycle publish', '', ''),
    ('scripts/lib/qemu-boot.sh', 'alpine sysvinit', '', ''),
    ('scripts/docker/software/* scripts/test-docker-software.sh', 'software', '', ''),
    ('scripts/flare/*', 'flare', '', ''),
    ('scripts/qemu/network/offline-source.json', 'custom', '', ''),
    ('scripts/qemu/network/* scripts/test-qemu-network-takeover.sh', 'network rescue', '', ''),
    ('scripts/qemu/sysvinit/* scripts/test-qemu-sysvinit.sh', 'sysvinit', '', ''),
    ('scripts/qemu/alpine/* scripts/docker/alpine/* scripts/test-qemu-alpine.sh '
     'scripts/install-lkit.sh scripts/test-install-lkit.sh', 'alpine', '', ''),
    ('scripts/build-musl-static.sh scripts/test-musl.sh .github/actions/setup-musl-tools/*',
     'musl alpine', '', ''),
    ('scripts/test-publish-http-repository.sh', 'publish', '', ''),
    ('scripts/ci/lkit-unit-tests.txt', '', '', 'lkit-cli'),
    ('scripts/ci/install-runner-tools.sh', 'musl alpine sysvinit network rescue', '', ''),
    ('scripts/lib/mirror-network-guard.sh scripts/test-mirror-network-guard.sh', 'alpine', '', ''),
    ('.github/workflows/test-flare-rescue-vm.yml', 'rescue', '', ''),
    ('.github/workflows/test-qemu-network-takeover.yml', 'network compatibility', '', ''),
    ('.github/workflows/test-qemu-network-restore.yml', 'network', '', ''),
    ('.github/workflows/test-qemu-compatibility.yml', 'compatibility', '', ''),
    ('.github/workflows/test-qemu-custom.yml', 'custom', '', ''),
    ('.github/workflows/run-qemu-network.yml', 'network custom compatibility', '', ''),
    ('.github/workflows/test-qemu-alpine.yml', 'alpine', '', ''),
    ('.github/workflows/test-qemu-sysvinit.yml', 'sysvinit', '', ''),
    ('.github/actions/prepare-vm/*', 'network rescue sysvinit', '', ''),
    ('.github/actions/build-test-image/*', 'lifecycle software', '', ''),
    ('.github/workflows/test-docker-lifecycle.yml', 'lifecycle', '', ''),
    ('.github/workflows/test-docker-software.yml', 'software', '', ''),
    ('.github/workflows/test-fixture-e2e.yml', '', '*', ''),
    ('.github/workflows/test-flare.yml', 'flare', '', ''),
    ('.github/workflows/test-hostnet-ifupdown.yml', 'hostnet', '', 'lkit-hostnet'),
    ('.github/workflows/test-publish-http-repository.yml', 'publish', '', 'lkit-publish'),
    ('.github/workflows/test-musl.yml', 'musl', '', ''),
    ('.github/workflows/test-rust.yml', '', '', 'workspace'),
    ('docs/* README*.md CONTRIBUTING*.md AGENTS.md LICENSE .github/*.md '
     '.github/ISSUE_TEMPLATE/*.yml .gitignore', '', '', ''),
]


def matches(path, patterns):
    return any(fnmatchcase(path, pattern) for pattern in patterns.split())


@dataclass
class Plan:
    suites: set = field(default_factory=set)
    shards: set = field(default_factory=set)
    packages: set = field(default_factory=set)
    network_mode: str = ''
    compatibility: set = field(default_factory=set)
    host_groups: set = field(default_factory=set)

    def add_compat_script(self, number):
        # Only helper edits propagate to consumers, not unrelated product changes.
        pending = {number}
        visited = set()
        while pending:
            current = pending.pop()
            visited.add(current)
            pending.update(COMPAT_CONSUMERS.get(current, set()) - visited)
        self.compatibility.update(visited)

    def add(self, suites, shards, packages):
        jobs = set(suites.split())
        if jobs & HOST_GUESTS:
            self.host_groups.update(jobs & HOST_GUESTS)
            self.suites.add('network')
            jobs -= HOST_GUESTS
        if 'compatibility' in jobs:
            self.compatibility.update(COMPATIBILITY)
            jobs.remove('compatibility')
        for mode in NETWORK_MODES[1:]:
            if mode in jobs:
                if NETWORK_MODES.index(mode) > NETWORK_MODES.index(self.network_mode):
                    self.network_mode = mode
                self.suites.add('network')
                jobs.remove(mode)
        self.suites.update(jobs)
        self.shards.update(SHARDS if shards == '*' else shards.split())
        self.packages.update(packages.split())
        if self.packages:
            self.suites.add('rust')
        if self.shards:
            self.suites.add('fixture')

    @classmethod
    def full(cls, *, include_custom=False):
        suites = SUITES.copy()
        if include_custom:
            suites.add('custom')
        return cls(suites, SHARDS.copy(), {'workspace'}, 'network', COMPATIBILITY.copy())

    def outputs(self, *, pull_request=False):
        if not self.suites <= SUITES | {'custom'} or not self.shards <= SHARDS:
            raise ValueError('unknown CI suite or fixture shard')
        packages = ['workspace'] if 'workspace' in self.packages else sorted(self.packages)
        # Apply timing policy after path selection, including full-diff fallbacks.
        network = self.network_mode
        guests = self.host_groups.copy()
        if network:
            guests.update(TAKEOVER_GUESTS if network == 'takeover' else HOST_GUESTS)
        elif guests:
            network = 'host'
        if network == 'network':
            network = 'recovery' if pull_request else 'full'
        flare = 'quick' if pull_request else 'full'
        if not self.compatibility <= COMPATIBILITY:
            raise ValueError('unknown compatibility scenario')
        suites = self.suites | ({'compatibility'} if self.compatibility else set())
        # Ubuntu builds its own rootfs. Other suites can still need Debian in the same run.
        ubuntu_only = network == 'host' and guests <= UBUNTU_GUESTS
        needs_network_base = bool(suites & {'compatibility', 'custom', 'rescue'}) or (
            'network' in suites and not ubuntu_only)
        # Start the one upstream source build early, alongside the prebuilt guests.
        ordered = sorted(self.compatibility, key=lambda n: (n != 50, n))
        return {'suites': sorted(suites), 'shards': sorted(self.shards),
                'compatibility': [f'compat-{number}' for number in ordered],
                'packages': packages, 'host_groups': sorted(guests),
                'needs_network_base': needs_network_base,
                'network_mode': network, 'flare_mode': flare if 'flare' in self.suites else ''}


def fixture_domain(module):
    return {'console_screen': 'console', 'self_cmd': 'self'}.get(module, module.replace('_', '-'))


def fixture_matrix(selected):
    return [{'domain': '+'.join(name for name in group if name in selected)}
            for group in FIXTURE_RUNNERS if any(name in selected for name in group)]


def flare_matrix(mode, scenario='all'):
    scenarios = [name for group in FLARE_RUNNERS for name in group]
    if mode not in ('quick', 'full'):
        raise ValueError('unknown Flare test mode')
    if scenario != 'all':
        if scenario not in scenarios:
            raise ValueError('unknown Linux Flare scenario')
        return [scenario]
    if mode == 'quick':
        return ['+'.join(group) for group in FLARE_RUNNERS]
    return scenarios


def select(paths):
    # Keep scanning after a full fallback: any path can still select custom,
    # which is outside the regular full matrix.
    full = False
    plan = Plan()
    for path in paths:
        if path.endswith('/Cargo.toml'):
            full = True
            continue
        if re.fullmatch(r'scripts/ci/test_\w+\.py', path):
            # The plan job always runs these tests, including on a docs-only PR.
            continue
        if matches(path, 'landscape-flare/src/tui/* landscape-flare/src/i18n.rs landscape-flare/locales/*'):
            plan.add('', '', 'landscape-flare')
            continue
        if path == 'crates/lkit-test-fixture/src/bin/lkit-fixture-release.rs':
            # Only Docker lifecycle calls this binary. The install tests build their own assets.
            plan.add('lifecycle', '', 'lkit-test-fixture')
            continue
        matched = False
        if path.startswith('lkit-cli/src/'):
            source = path.removeprefix('lkit-cli/src/')
            if source in CLI_UNIT_FILES or matches(source, 'console/tests/snapshots/*.snap'):
                plan.add('', '', 'lkit-cli')
                continue
            for patterns, scenarios in COMPAT_CLI:
                if matches(source, patterns):
                    plan.compatibility.update(scenarios)
            for patterns, suites, shards in CLI:
                if matches(source, patterns):
                    plan.add(suites, shards, 'lkit-cli')
                    matched = True
            if not matched and path.startswith('lkit-cli/src/service/'):
                plan.add('lifecycle network rescue alpine sysvinit', '*', 'lkit-cli')
                matched = True
        else:
            # JNY-51 matches both the English update dialogue and the numbered menu prompt.
            if path in {'lkit-cli/locales/en/update.en.toml', 'lkit-cli/locales/en/interactive.en.toml'}:
                plan.compatibility.add(51)
            host = next((groups for files, groups in HOST_SCRIPTS.items()
                         if path.startswith('scripts/qemu/network/') and Path(path).name in files.split()), '')
            if host:
                plan.add(host, '', '')
                if host == 'wan-only':
                    plan.compatibility.add(38)
                if path.endswith('/initial_timeout.py'):
                    plan.compatibility.update({34, 35, 36, 40, 43, 44, 46})
                if path.endswith('/redeploy_guest.py'):
                    plan.compatibility.update({43, 44})
                continue
            if path == 'scripts/qemu/network/restore-journey.sh':
                plan.add('network', '', '')
                plan.compatibility.update({37, 45})
                continue
            compat = re.fullmatch(r'scripts/qemu/network/compat[-_](\d+)\.(?:sh|py)', path)
            if compat and int(compat[1]) in COMPATIBILITY:
                plan.add_compat_script(int(compat[1]))
                if path.endswith('.py') and int(compat[1]) in HOST_COMPAT_IMPORTS:
                    plan.add(HOST_COMPAT_IMPORTS[int(compat[1])], '', '')
                continue
            if path == 'scripts/qemu/network/custom_guest.py':
                plan.add('custom', '', '')
                plan.compatibility.update({18, 20, 22, 23, 24, 27, 28, 29, 30, 31})
                plan.compatibility.update(BOOTSTRAP_JOURNEYS)
                plan.compatibility.update(LIFECYCLE_JOURNEYS)
            if path == 'scripts/qemu/network/custom.sh':
                plan.compatibility.update({34, 35, 36, 40, 42, 43, 44, 45})
                plan.add('custom', '', '')
            if path == 'scripts/qemu/network/socket_guest.py':
                plan.compatibility.update({22, 34, 35, 36, 40, 42, 43, 44, 45, 46, 47, 48})
            if matches(path, 'scripts/qemu/network/compat* scripts/qemu/network/journey* '
                       'scripts/qemu/network/setup.sh scripts/qemu/network/install.sh '
                       'scripts/qemu/network/build-rootfs.sh .github/actions/prepare-vm/* '
                       'scripts/qemu/network/restore-faults.sh '
                       'scripts/qemu/network/upgrade-guest.py scripts/qemu/network/*release*.json '
                       'scripts/test-qemu-network-takeover.sh'):
                plan.compatibility.update(COMPATIBILITY)
            if path.startswith('crates/lkit-repository/'):
                plan.compatibility.update({17, 22, 23, 27, 48, 49, 51})
            module = re.fullmatch(r'lkit-cli/tests/install_fixture_e2e/(\w+)\.rs', path)
            if module and fixture_domain(module[1]) in SHARDS:
                plan.add('', fixture_domain(module[1]), '')
                continue
            for patterns, suites, shards, packages in RULES:
                if matches(path, patterns):
                    plan.add(suites, shards, packages)
                    matched = True
        if not matched:
            full = True
    if full:
        return Plan.full(include_custom='custom' in plan.suites)
    return plan


def git(*args):
    return subprocess.check_output(['git', *args])


def changes(base, head):
    # Do not parse newline-separated paths or let rename detection hide a deletion.
    data = git('diff', '--no-renames', '--name-only', '-z', base, head, '--')
    return [os.fsdecode(p) for p in data.split(b'\0') if p]


def actions(path):
    data = subprocess.check_output(
        ['gh', 'api', f"repos/{os.environ['GITHUB_REPOSITORY']}/actions/{path}"],
        timeout=15)
    return json.loads(data)


def incremental_blocker(event):
    """Reject updates that cannot reuse any previous run."""
    pr = event['pull_request']
    before = event.get('before', '')
    if event['action'] != 'synchronize':
        return 'not a PR update'
    if not re.fullmatch('[0-9a-f]{40}', before):
        return 'missing previous revision'
    if pr['head']['repo']['id'] != event['repository']['id']:
        return 'fork PR'
    if os.environ.get('GITHUB_RUN_ATTEMPT', '1') != '1':
        return 'workflow rerun'
    return None


def pr_baseline(event, marker):
    reason = incremental_blocker(event)
    if reason:
        return None, reason
    pr = event['pull_request']
    before = event['before']
    # A newer push can cancel an unfinished job. Compare against a successful
    # revision, never just the unverified event.before or a failed run's diff.
    query = urlencode({'event': 'pull_request', 'branch': pr['head']['ref'], 'per_page': 100})
    runs = actions('runs?' + query)['workflow_runs']
    seen = {pr['head']['sha']}
    for previous in runs:
        revision = previous['head_sha']
        if (previous['path'] != '.github/workflows/ci.yml' or revision in seen
                or not re.fullmatch('[0-9a-f]{40}', revision)
                or previous['head_repository']['id'] != event['repository']['id']
                or not any(p['number'] == pr['number'] for p in previous['pull_requests'])):
            continue
        # Only the latest result for each revision counts.
        seen.add(revision)
        if previous['conclusion'] == 'success':
            break
    else:
        return None, 'no successful run for this PR branch'
    # pull_requests[].base.sha in the runs API can change after a rebase.
    # Check the immutable plan artifact name. Never download code or results.
    artifacts = actions(f"runs/{previous['id']}/artifacts?per_page=100")['artifacts']
    if not any(a['name'] == marker and not a['expired'] for a in artifacts):
        return None, 'no valid previous marker for the checked-out base'
    try:
        git('merge-base', '--is-ancestor', before, pr['head']['sha'])
        if revision != before:
            git('merge-base', '--is-ancestor', revision, before)
    except subprocess.CalledProcessError:
        return None, 'previous revision is not a verified ancestor'
    return revision, None


def last_push(event):
    # Several merges may land while one run is executing. GitHub may replace
    # the pending run, so event.before alone would miss intermediate changes.
    branch = event['ref'].removeprefix('refs/heads/')
    query = urlencode({'event': 'push', 'branch': branch, 'status': 'success', 'per_page': 1})
    runs = actions('workflows/ci.yml/runs?' + query)['workflow_runs']
    if not runs or runs[0]['head_sha'] == event['after']:
        return None
    base = runs[0]['head_sha']
    git('merge-base', '--is-ancestor', base, event['after'])
    return base


def event_plan(kind, event):
    marker = ''
    details = ''
    if kind == 'pull_request':
        # A target-branch push can race the PR event. Bind both the diff and
        # the next run's evidence to the tree that actions/checkout tested.
        pr = event['pull_request']
        try:
            base, source = git('show', '-s', '--format=%P', 'HEAD').decode('ascii').split()
        except (ValueError, OSError, subprocess.SubprocessError):
            return Plan.full(include_custom=True), 'Cannot verify PR merge parents, full regression', ''
        if source != pr['head']['sha'] or not re.fullmatch('[0-9a-f]{40}', base):
            return Plan.full(include_custom=True), 'Unexpected PR merge parents, full regression', ''
        # Both v2 markers use the actual checkout. A stale event base alone
        # cannot invalidate a match or authorize reuse across target changes.
        marker = f"ci-plan-v2-{pr['number']}-{base}"
        try:
            if base != pr['base']['sha']:
                details = ' (event base differs from checkout)'
            verified, reason = pr_baseline(event, marker)
            if verified:
                if verified != event['before']:
                    details += ' (includes intervening unverified changes)'
                return select(changes(verified, source)), f'Incremental {verified}..{source}{details}', marker
        except (KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError) as exc:
            reason = f'previous revision unavailable ({type(exc).__name__})'
        details += f' ({reason})'
        head = 'HEAD'
    elif kind == 'push':
        # Always exercise all fault groups here, even on a docs-only follow-up.
        if event['ref'] == 'refs/heads/ci-custom-deployment-e2e':
            return Plan(suites={'custom'}), 'Dedicated custom deployment acceptance', ''
        try:
            base, head = last_push(event), 'HEAD'
        except (KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError):
            base = None
        if not base:
            return Plan.full(include_custom=True), 'No verified branch baseline, full regression', ''
    elif kind == 'workflow_dispatch' and event.get('inputs', {}).get('include_custom') == 'true':
        return Plan.full(include_custom=True), 'Full regression including custom deployments', ''
    elif kind == 'schedule' and event.get('schedule') == '17 20 * * 0-2,4-6':
        daily = Plan.full()
        daily.compatibility.clear()
        return daily, 'Daily regression without weekly release scenarios', ''
    else:
        return Plan.full(), 'Full regression', ''
    try:
        return select(changes(base, head)), f'{kind} {base}..{head}{details}', marker
    except subprocess.CalledProcessError:
        return Plan.full(include_custom=True), 'Base unavailable, full regression', ''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--base', help='Compare two local commits without Actions')
    parser.add_argument('--head', default='HEAD')
    parser.add_argument('--pull-request', action='store_true', help='Preview PR timing with --base')
    args = parser.parse_args()
    if args.base:
        selected = select(changes(args.base, args.head))
        print(json.dumps(selected.outputs(pull_request=args.pull_request), indent=2))
        return
    event = json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_bytes())
    kind = os.environ['GITHUB_EVENT_NAME']
    plan, scope, marker = event_plan(kind, event)
    values = plan.outputs(pull_request=kind == 'pull_request')
    record = json.dumps(dict(scope=scope, marker=marker, **values), indent=2)
    print(record)
    Path('ci-plan.json').write_text(record + '\n')
    with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as summary:
        print(f'### CI plan\n```json\n{record}\n```', file=summary)
    with open(os.environ['GITHUB_OUTPUT'], 'a') as output:
        print(f'marker={marker}', file=output)
        for key, value in values.items():
            print(f'{key}={json.dumps(value)}', file=output)


if __name__ == '__main__':
    main()
