"""JNY-35. Explicitly roll back a blank-host restore, then retry in place."""

import json
import os
from pathlib import Path
import subprocess
import sys

from compat_15 import interfaces, transactions
from custom_guest import (BASE, BOOT, DAEMON, LIVE, ROOT, ROUTER, STATE, TX, assert_bootstrap_wan,
                          cli, digest, read, running, validate_commit)
from initial_timeout import PROFILE, original_network, output, services
from journey import PIN, VERSION, check, check_confirmation_window, durable_save, timestamp
from socket_guest import JOURNEY, OPS, wait

IMPORT = BASE / 'import.lkb'
FIRST = JOURNEY / 'compat-35-first.json'
RETRY = JOURNEY / 'compat-35-retry.json'
RESULT = JOURNEY / 'bootstrap.exit'
ARCHIVED = JOURNEY / 'bootstrap-first.exit'
ROLLBACK = JOURNEY / 'rollback.exit'


def target():
    return dict(boot=BOOT.read_text(), system=BASE.stat().st_dev, disk=Path('/srv').stat().st_dev,
                sha256=digest(IMPORT))


def pending(source_sha, first=None):
    records = transactions()
    operations = [op for op in map(read, OPS.glob('*.json')) if op['kind'] == 'bootstrap']
    count = 2 if first else 1
    check(len(records) == len(operations) == count, 'unexpected transaction or bootstrap count')
    tx, = (t for t in records if t['phase'] == 'awaiting_network_confirmation')
    identifier = tx['transaction_id']
    op, = (o for o in operations if o['transaction_id'] == identifier)
    guard = tx['network_takeover']
    request = op['bootstrap']
    current = target()
    check(current['system'] != current['disk'] == ROOT.stat().st_dev
          and guard['boot_id'] == current['boot'].strip(), 'wrong installation disk or boot')
    check(tx['operation'] == 'install' and tx.get('from_version') is None
          and tx['canonical_install_root'] == op['install_root'] == str(ROOT)
          and tx['target_version'] == request['version'] == VERSION
          and request['source'] == str(IMPORT) and request['sha256'] == current['sha256'] == source_sha
          and request['network'] == guard['plan'], 'unexpected backup installation request')
    check(op['status'] == 'awaiting_confirmation' and op['exit_code'] == 0
          and RESULT.read_text().strip() == '0' and not os.path.lexists(STATE),
          'restore did not return successfully with an uncommitted installation')
    state = read(TX.parent / guard['pending_state'])
    check(state['last_transaction_id'] == identifier and state['service']['verified']
          and state['frontend']['origin'] == 'backup', 'wrong pending installation state')
    deadline = guard['confirmation_deadline']
    check_confirmation_window(tx, deadline, 600)
    wan, lan = interfaces()
    check(any(c['uuid'] == PROFILE and c['interface'] == wan and c['ipv4'] and c['gateway4']
              for c in guard['network_manager']), 'missing original WAN recovery profile')
    services(True)
    if first:
        check(current == first['target'] and identifier != first['transaction']
              and op['id'] != first['operation'] and ARCHIVED.read_text().strip() == '0',
              'retry reused the first receipt or changed the boot, disks or backup')
        assert_bootstrap_wan(guard['plan'], 'pending')
        running(PIN['webserver_sha256'])
    else:
        # A bridge without an address can legitimately survive the rollback.
        # Only the first takeover must have observed a newly created bridge.
        bridge = guard['backup_bridge']
        check(guard['management_bridge_was_absent'] and bridge['members'] == [lan]
              and bridge['address'] == {'address': '192.168.10.1', 'prefix': 24},
              'missing rollback evidence for the new management address')
        check(not ARCHIVED.exists() and not ROLLBACK.exists(), 'stale CLI result')
        RESULT.rename(ARCHIVED)
    durable_save(RETRY if first else FIRST, dict(target=current, transaction=identifier,
                                                operation=op['id'], deadline=deadline))
    print(f"PASS: bootstrap {op['id']} awaits a decision for installation {identifier}")


def finished(saved, rollback):
    identifier = saved['transaction']
    decision, = (op for op in map(read, OPS.glob('*.json')) if op.get('network_transaction') == identifier)
    wait(decision['id'], 'network_rollback' if rollback else 'network_confirm', 'succeeded')
    wait(saved['operation'], 'bootstrap', 'failed' if rollback else 'succeeded', 5 if rollback else 0)
    tx = read(TX / f'{identifier}.json')
    guard = tx['network_takeover']
    check(tx['transaction_id'] == identifier == decision['transaction_id']
          and tx['phase'] == ('rolled_back' if rollback else 'committed')
          and guard['confirmation_deadline'] == saved['deadline']
          and timestamp(tx['updated_at']) < timestamp(saved['deadline'])
          and not os.path.lexists(TX.parent / guard['pending_state']),
          'wrong transaction, missed explicit decision window or leftover pending state')
    return tx


def recovered():
    if not ROLLBACK.is_file():
        sys.exit(os.EX_TEMPFAIL)
    check(ROLLBACK.read_text().strip() == '0', 'network rollback CLI failed')
    first = read(FIRST)
    finished(first, rollback=True)
    check(target() == first['target'] and len(transactions()) == 1 and not RESULT.exists(),
          'unexpected reboot, disk, input or restore attempt')
    for path in (STATE, LIVE, ROOT / 'data', ROOT / 'service', ROOT / 'releases' / VERSION):
        check(not os.path.lexists(path), f'rollback left {path}')
    for directory in ('/etc/systemd', '/run/systemd/system'):
        check(not any(Path(directory).rglob(ROUTER)), f'router registration survived under {directory}')
    router = subprocess.run(['systemctl', 'show', '-p', 'LoadState', '-p', 'ActiveState', ROUTER],
                            capture_output=True, timeout=15)
    check({b'LoadState=not-found', b'ActiveState=inactive'} <= set(router.stdout.splitlines())
          and output('systemctl', 'is-active', DAEMON) == 'active', 'unexpected router or daemon state')
    host = original_network()
    check(host['addresses'] == ['10.0.2.15/24'] and host['defaults'] == [[host['wan'], '10.0.2.2']],
          'unexpected WAN addresses or default routes after rollback')
    routes = json.loads(output('ip', '-j', '-4', 'route', 'show'))
    check(not any(r.get('dst') == '192.168.10.0/24' for r in routes), 'leftover LAN route')
    print('PASS: explicit rollback restored WAN, host services and resolver, removed LAN address and deployment')


def confirm():
    first, retry = read(FIRST), read(RETRY)
    cli('network', 'confirm', '--transaction', retry['transaction'])
    tx = finished(retry, rollback=False)
    finished(first, rollback=True)
    check(len(transactions()) == 2 and target() == first['target'], 'unexpected restore or target change')
    state = read(STATE)
    evidence = dict(boot=retry['target']['boot'], transaction=retry['transaction'])
    validate_commit(evidence, tx, state, BOOT.read_text(), 'confirmed')
    check(state['canonical_install_root'] == str(ROOT) and state['service']['verified']
          and state['frontend']['origin'] == 'backup' and LIVE.resolve(strict=True) == ROOT / 'releases' / VERSION,
          'wrong committed deployment')
    for service in (DAEMON, ROUTER):
        for query in ('is-active', 'is-enabled'):
            subprocess.run(['systemctl', query, '--quiet', service], check=True, timeout=15)
    cli('network', 'startup-check')
    services(True)
    running(PIN['webserver_sha256'])
    assert_bootstrap_wan(tx['network_takeover']['plan'], 'confirmed')
    print(f"PASS: confirmed retry {retry['transaction']}, original {first['transaction']} remains rolled back")


if __name__ == '__main__':
    action = sys.argv[1]
    if action == 'lease':
        from compat_25 import check_lease
        check_lease(sys.argv[2], read(Path(sys.argv[3]))['dhcp']['config'])
    else:
        check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
              and Path('/srv').is_mount(), 'requires disposable QEMU guest and installation disk')
        if action == 'first':
            pending(sys.argv[2])
        elif action == 'retry':
            first = read(FIRST)
            pending(first['target']['sha256'], first)
        else:
            {'recovered': recovered, 'confirm': confirm}[action]()
