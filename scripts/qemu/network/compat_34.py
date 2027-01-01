"""JNY-34. Read-only observations on either side of a blank guest's power cut."""

from datetime import datetime, timezone
import json
import os
from pathlib import Path
import subprocess
import sys

from compat_15 import interfaces
from custom_guest import BASE, BINARY, BOOT, DAEMON, LIVE, ROOT, ROUTER, STATE, TX, digest, read
from initial_timeout import NET, PROFILE, UNIT, original_network, output, services
from journey import VERSION, check, timestamp
from socket_guest import OPS, status


def records():
    tx, = map(read, TX.glob('*.json'))
    identifier = tx['transaction_id']
    check(tx['operation'] == 'install' and tx.get('from_version') is None
          and tx['canonical_install_root'] == str(ROOT) and tx['target_version'] == VERSION
          and tx['target_release'] == f'releases/{VERSION}', 'expected a first installation')
    operations = list(map(read, OPS.glob('*.json')))
    check(not any(item.get('network_transaction') == identifier for item in operations),
          'unexpected manual network decision')
    op, = (item for item in operations if item['kind'] == 'bootstrap')
    guard = tx['network_takeover']
    check(op['transaction_id'] == identifier and op['install_root'] == str(ROOT)
          and op['bootstrap']['version'] == VERSION and op['bootstrap']['network'] == guard['plan']
          and guard['plan']['mode'] == {'mode': 'backup'}, 'wrong bootstrap request or transaction')
    wan, lan = interfaces()
    identity = dict(transaction=identifier, operation=op['id'], boot=guard['boot_id'],
                    deadline=guard['confirmation_deadline'], pending=guard['pending_state'],
                    sha256=op['bootstrap']['sha256'], wan=wan, lan=lan)
    return tx, op, identity


def pending():
    sha = sys.stdin.read().split()[0]
    check(digest(BASE / 'import.lkb') == sha, 'target did not receive the source backup')
    services(True)
    tx, op, saved = records()
    guard = tx['network_takeover']
    check(guard['management_bridge_was_absent'] and guard['backup_bridge']['members'] == [saved['lan']]
          and guard['backup_bridge']['address'] == {'address': '192.168.10.1', 'prefix': 24},
          'missing backup management bridge evidence')
    check(any(c['uuid'] == PROFILE and c['interface'] == saved['wan'] and c['ipv4'] and c['gateway4']
              for c in guard['network_manager']), 'missing original WAN profile snapshot')
    state = read(TX.parent / saved['pending'])
    check(state['last_transaction_id'] == saved['transaction'] and state['active_version'] == VERSION
          and state['service']['verified'] and state['frontend']['origin'] == 'backup'
          and not os.path.lexists(STATE), 'unexpected pending or committed installation state')
    check(LIVE.resolve(strict=True) == ROOT / tx['target_release'] and UNIT.is_file()
          and (ROOT / 'data/landscape_db.sqlite').is_file(), 'missing provisional deployment')
    check(saved['sha256'] == sha and op['status'] == 'awaiting_confirmation' and op['exit_code'] == 0
          and tx['phase'] == 'awaiting_network_confirmation' and BOOT.read_text().strip() == saved['boot']
          and datetime.now(timezone.utc) < timestamp(saved['deadline']), 'missed bootstrap confirmation window')
    json.dump(saved, sys.stdout)


def recovered(saved):
    tx, op, identity = records()
    check(identity == saved and BOOT.read_text().strip() != saved['boot'],
          'boot did not change or original bootstrap evidence changed')
    check(tx['phase'] in ('awaiting_network_confirmation', 'rolling_back', 'rolled_back')
          and op['status'] in ('awaiting_confirmation', 'recovering', 'failed'), 'unexpected recovery state')
    if tx['phase'] != 'rolled_back' or op['status'] != 'failed':
        sys.exit(os.EX_TEMPFAIL)
    check(timestamp(tx['updated_at']) < timestamp(saved['deadline']), 'rollback waited for timeout')
    check(op['stage'] == 'finished' and op['exit_code'] == 5 and not op['cancellable'],
          'wrong terminal bootstrap receipt')
    receipt = status(op['id'])
    check(receipt['failure_code'] == 'rolled_back'
          and all(receipt[k] == op[k] for k in ('kind', 'stage', 'status', 'exit_code')),
          'daemon socket and persisted bootstrap result disagree')

    for path in (STATE, TX.parent / saved['pending'], LIVE, ROOT / 'data', ROOT / tx['target_release'],
                 ROOT / 'releases' / f".native-install-{saved['transaction']}.tmp", ROOT / 'service' / ROUTER,
                 UNIT, UNIT.parent / 'multi-user.target.wants' / ROUTER, NET / 'br_lan'):
        check(not os.path.lexists(path), f'rollback left {path}')
    check(not any(Path('/etc/systemd/lkit-managed').glob(f'*/{ROUTER}')), 'router boot copy survived')
    # A rejected startup-check can leave a failed unit in systemd's cache.
    # Check for a surviving executable even if its backing file was unlinked.
    router = subprocess.run(['systemctl', 'is-active', ROUTER], capture_output=True, text=True, timeout=15)
    check(router.returncode in (3, 4) and router.stdout.strip() in ('inactive', 'unknown', 'failed'),
          'router still active after rollback')
    for exe in Path('/proc').glob('[0-9]*/exe'):
        try:
            name = exe.readlink().name
        except FileNotFoundError:
            continue
        check(name.removesuffix(' (deleted)') != BINARY, 'Landscape process survived rollback')
    network = original_network()
    check(output('systemctl', 'is-active', DAEMON) == 'active'
          and network['addresses'] == ['10.0.2.15/24'] and network['defaults'] == [[saved['wan'], '10.0.2.2']],
          'daemon or original WAN address and default route missing')
    print(f"PASS: cold boot {saved['boot']} -> {network['boot']}, install {saved['transaction']} "
          f"rolled_back at {tx['updated_at']} before {saved['deadline']}, bootstrap {op['id']} failed with exit 5, "
          'no manual decision or deployment, original WAN SSH, profile, services and resolver restored')


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
          and Path('/srv').is_mount(), 'requires the disposable QEMU guest and mounted installation disk')
    if sys.argv[1] == 'pending':
        pending()
    else:
        check(sys.argv[1] == 'recovered', 'unknown JNY-34 action')
        recovered(json.load(sys.stdin))
