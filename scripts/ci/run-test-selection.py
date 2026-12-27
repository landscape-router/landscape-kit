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


def fixture_inventory(output, requested):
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
        groups[domain].append(name)
        tests.add(name)
    missing = [domain for domain, names in groups.items() if not names]
    if missing:
        raise ValueError(f'empty fixture groups: {missing}')
    selected = {key: names for key, names in groups.items() if not requested or key in requested}
    unselected = sorted(tests.difference(*selected.values()))
    return {'total': len(tests), 'selected_count': len(tests) - len(unselected),
            'filters': selected, 'empty_filters': [], 'unselected': unselected,
            'matrix': fixture_matrix(selected)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument('--manifest', type=Path)
    source.add_argument('--filter', action='append')
    source.add_argument('--fixture-matrix', type=json.loads)
    source.add_argument('--fixture-domain')
    parser.add_argument('--report', type=Path, required=True)
    parser.add_argument('--list-only', action='store_true')
    parser.add_argument('command', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command
    if command[:1] == ['--']:
        command = command[1:]
    if not command:
        parser.error('a cargo test command or libtest binary is required after --')
    if args.fixture_domain is not None and not args.list_only and os.environ.get('LKIT_E2E') != '1':
        raise ValueError('fixture execution requires LKIT_E2E=1')
    # Cargo needs a separator for harness flags; a compiled libtest binary does not.
    separator = ['--'] if Path(command[0]).name == 'cargo' else []
    result = subprocess.run(command + separator + ['--list'], check=True,
                            stdout=subprocess.PIPE, text=True)
    if args.fixture_domain is not None:
        report = fixture_inventory(result.stdout, args.fixture_domain.split('+'))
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
