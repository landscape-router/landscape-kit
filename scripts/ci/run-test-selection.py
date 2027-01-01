#!/usr/bin/env python3
"""Validate libtest filters against the built binary before executing any tests."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

from plan import SHARDS, fixture_domain, fixture_matrix


def inventory(output, filters):
    names = sorted(line.removesuffix(': test') for line in output.splitlines()
                   if line.endswith(': test'))
    if not names or len(names) != len(set(names)):
        raise ValueError('empty or duplicate test inventory')
    paths = [f.removesuffix('::') for f in filters]
    if not paths or not all(paths) or len(paths) != len(set(paths)):
        raise ValueError('empty or duplicate test filters')
    matches = {f: [n for n in names if n == path or n.startswith(path + '::')]
               for f, path in zip(filters, paths)}
    selected = {n for group in matches.values() for n in group}
    return {'total': len(names), 'selected_count': len(selected),
            'filters': matches, 'empty_filters': [f for f, ns in matches.items() if not ns],
            'unselected': [n for n in names if n not in selected]}


# These cases exercise the production CLI's UID checks. Validate exact names
# even on partial runs so a rename cannot silently reduce root coverage.
ROOT_FIXTURES = {
    'restore::cancel_queued_protection_backup_deletion_during_restore_confirmation',
    'restore::native_restore_retries_rollback_after_service_start_failure',
    'self_cmd::repeated_self_install_restart_failure_restores_the_original_service',
    'self_cmd::self_install_and_restart_require_a_responsive_control_socket',
    'self_cmd::self_install_provisions_the_flare_psk_before_starting_the_daemon',
    'self_cmd::self_installs_and_removes_the_lkit_service',
    'self_cmd::self_upgrade_replaces_binary_and_restarts_active_daemon',
    'network::console_blocks_on_pending_network_takeover',
    'network::terminals::disconnected_confirmation_is_observed_and_reuses_its_receipt',
    'network::terminals::concurrent_clients_cannot_commit_opposite_network_decisions',
    'network::terminals::another_terminal_can_cancel_a_queued_confirmation_then_roll_back',
    'console_screen::daemon_preferences',
    'console_screen::auth_reset_password_rejects_invalid_input_and_retries',
    'console_screen::daemon_readiness_recovers_in_the_same_terminal',
    'console_screen::daemon_flare_preferences',
    'console_screen::daemon_source_preferences',
    'console_screen::daemon_frontend_preferences',
    'console_screen::daemon_backup_survives_console_exit_and_other_terminal_observes_one_result',
    'console_screen::console_redeploy_from_retained_backup_after_uninstall',
    'console_screen::console_restore_rejects_stale_confirmations_then_retries',
    'console_screen::daemon_trial_handoff_confirms_and_rolls_back_by_transaction',
    'install::corrupted_config_blocks_repository_commands_but_not_plain_reconcile',
    'install::explicit_repository_bypasses_preset_config_without_modifying_it',
    'install::reconcile_accepts_a_modified_service_unit',
}


def fixture_inventory(output, requested, mode='matrix'):
    """Validate ALL compiled tests even when executing just a subset."""
    if not isinstance(requested, list) or len(requested) != len(set(requested)):
        raise ValueError('expected a list of distinct fixture domains')
    if not set(requested) <= SHARDS:
        raise ValueError('unknown fixture domain')
    groups = {domain: [] for domain in sorted(SHARDS)}
    tests = set()
    for line in output.splitlines():
        if not line.endswith(': test'):
            continue
        name = line.removesuffix(': test')
        domain = fixture_domain(name.partition('::')[0])
        if domain not in groups or name in tests:
            raise ValueError(f'unassigned or duplicate fixture test: {name}')
        if name not in ROOT_FIXTURES:
            groups[domain].append(name)
        tests.add(name)
    if ROOT_FIXTURES - tests:
        raise ValueError(f'missing root fixtures: {sorted(ROOT_FIXTURES - tests)}')
    missing = [domain for domain, names in groups.items() if not names]
    if missing:
        raise ValueError(f'empty fixture groups: {missing}')
    selected = {key: names for key, names in groups.items() if not requested or key in requested}
    matrix = fixture_matrix(selected)
    # Network and console share the dual-terminal scenarios. Changes to the
    # daemon can affect every privileged entry point, including reconcile.
    domains = set(selected)
    if domains & {'console', 'network', 'daemon'}:
        domains.update({'console', 'network'})
    if 'daemon' in domains:
        domains.update({'install', 'self', 'restore'})
    root = sorted(name for name in ROOT_FIXTURES
                  if fixture_domain(name.partition('::')[0]) in domains)
    if mode == 'root':
        if not root:
            raise ValueError('no root fixtures selected')
        selected = {'root': root}
    elif mode == 'matrix' and root:
        selected['root'] = root
    unselected = sorted(tests.difference(*selected.values()))
    return {'total': len(tests), 'selected_count': len(tests) - len(unselected),
            'filters': selected, 'empty_filters': [], 'unselected': unselected,
            'matrix': matrix}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument('--manifest', type=Path)
    source.add_argument('--filter', action='append')
    source.add_argument('--fixture-matrix', type=json.loads)
    source.add_argument('--fixture-domain')
    source.add_argument('--fixture-root', type=json.loads)
    parser.add_argument('--report', type=Path, required=True)
    parser.add_argument('--list-only', action='store_true')
    parser.add_argument('command', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command
    if command[:1] == ['--']:
        command = command[1:]
    if not command:
        parser.error('a cargo test command or libtest binary is required after --')
    fixture = args.fixture_domain is not None or args.fixture_root is not None
    if fixture and not args.list_only:
        if os.environ.get('LKIT_E2E') != '1':
            raise ValueError('fixture execution requires LKIT_E2E=1')
        if args.fixture_root is not None and os.geteuid() != 0:
            raise ValueError('root fixtures require UID 0')
    # Cargo needs a separator for harness flags; a compiled libtest binary does not.
    separator = ['--'] if Path(command[0]).name == 'cargo' else []
    result = subprocess.run(command + separator + ['--list'], check=True,
                            stdout=subprocess.PIPE, text=True)
    if args.fixture_domain is not None:
        report = fixture_inventory(result.stdout, args.fixture_domain.split('+'), 'ordinary')
    elif args.fixture_root is not None:
        report = fixture_inventory(result.stdout, args.fixture_root, 'root')
        # libtest also lists #[ignore] cases and otherwise exits successfully
        # when every selected case is ignored.
        ignored = subprocess.run(command + separator + ['--list', '--ignored'], check=True,
                                 stdout=subprocess.PIPE, text=True)
        skipped = set(ignored.stdout.splitlines()) & {
            f'{name}: test' for name in report['filters']['root']}
        if skipped:
            raise ValueError(f'ignored root fixtures: {sorted(skipped)}')
    elif args.fixture_matrix is not None:
        if not args.list_only:
            parser.error('--fixture-matrix requires --list-only')
        report = fixture_inventory(result.stdout, args.fixture_matrix)
    else:
        filters = args.filter or [line.strip() for line in args.manifest.read_text().splitlines()
                                  if line.strip() and not line.lstrip().startswith('#')]
        report = inventory(result.stdout, filters)
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(json.dumps(report, indent=2) + '\n')
    print(f"Selected {report['selected_count']}/{report['total']} tests; "
          f"inventory: {args.report}", flush=True)
    if report['empty_filters']:
        raise ValueError(f"filters match zero tests: {report['empty_filters']}")
    if not args.list_only:
        # Preserve process isolation across reviewed groups. Never run a
        # test twice or select names outside the validated inventory.
        seen = set()
        failure = None
        for group in report['filters'].values():
            names = [name for name in group if name not in seen]
            if names:
                try:
                    subprocess.run(command + separator + ['--exact', *names], check=True)
                except subprocess.CalledProcessError as error:
                    if args.fixture_domain is None or error.returncode < 0:
                        raise
                    failure = failure or error
                seen.update(names)
        if failure:
            raise failure


if __name__ == '__main__':
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        print(f'test selection failed: {error}', file=sys.stderr)
        sys.exit(1)
