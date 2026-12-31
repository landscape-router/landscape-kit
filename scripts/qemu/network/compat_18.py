"""Guest assertions for restoring the protection snapshot of a real switch."""
import json
from pathlib import Path
import subprocess
import sys

from custom_guest import BASE, BOOT, CLI, LIVE, ROUTER, STATE, TX, cli, digest, pid, read, running
from journey import check, check_confirmation_window

OLD = '0.28.2'
NEW = '0.28.3'
JOURNEY = BASE / 'journey'
BACKUPS = TX.parent / 'backups'
EVIDENCE = JOURNEY / 'compat-18-before.json'


def protection(tx, version):
    ref = tx['backup']
    check(ref and not tx['no_backup'], f'missing protection backup for {version}')
    path = BACKUPS / (ref['backup_id'] + '.lkb')
    check(TX.parent / ref['path'] == path and digest(path) == ref['sha256'],
          'managed backup differs from the transaction reference')
    with path.open('rb') as stream:
        header = stream.read(32)
        check(header[:4] == b'LKB1', 'invalid protection backup header')
        metadata = json.loads(stream.read(int.from_bytes(header[6:10], 'little')))
    check(metadata['auto'] is True and metadata['backup_id'] == ref['backup_id']
          and metadata['landscape_version'] == version, f'wrong automatic backup for {version}')
    return ref


def prepare():
    before = STATE.read_bytes()
    state = json.loads(before)
    switch = read(TX / (state['last_transaction_id'] + '.json'))
    check(state['active_version'] == NEW and switch['operation'] == 'switch'
          and switch['phase'] == 'committed' and switch['from_version'] == OLD
          and switch['target_version'] == NEW, 'expected a committed upgrade from 0.28.2 to 0.28.3')
    backup = protection(switch, OLD)
    cli('backup', 'verify', '--backup', backup['backup_id'])

    process = pid(ROUTER)
    current = LIVE.readlink()
    transactions = set(TX.glob('*.json'))
    backups = set(BACKUPS.glob('*.lkb'))
    result = subprocess.run([*CLI, '--lang', 'en', 'switch', '--version', OLD],
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=300)
    check(result.returncode == 2 and f'downgrading from {NEW} to {OLD} is not supported' in result.stdout,
          f'expected explicit downgrade refusal, got exit {result.returncode}: {result.stdout}')
    check(STATE.read_bytes() == before and LIVE.readlink() == current and pid(ROUTER) == process,
          'rejected downgrade changed installation state, current or the running service')
    check(set(TX.glob('*.json')) == transactions and set(BACKUPS.glob('*.lkb')) == backups,
          'rejected downgrade changed the transaction or backup inventory')
    JOURNEY.mkdir(mode=0o700, exist_ok=True)
    EVIDENCE.write_text(json.dumps({'backup': backup, 'transactions': [p.name for p in transactions]}))
    # journey-guest.sh restore-id consumes this ID, never the newest .lkb.
    (JOURNEY / 'backup-id').write_text(backup['backup_id'])
    print('PASS: verified the switch snapshot and rejected direct downgrade without changing the installation')


def pending():
    # pending-id checks the original committed state byte-for-byte.
    before = read(EVIDENCE)
    created = [path for path in TX.glob('*.json') if path.name not in before['transactions']]
    check(len(created) == 1, 'expected exactly one new restore transaction')
    tx = read(created[0])
    check(tx['operation'] == 'restore' and tx['from_version'] == NEW and tx['target_version'] == OLD
          and tx['phase'] == 'awaiting_network_confirmation', 'wrong pending restore')
    target = tx['restore_backup']
    check(target['backup_id'] == before['backup']['backup_id']
          and target['sha256'] == before['backup']['sha256'] == digest(TX.parent / target['path']),
          'restore did not use the exact switch protection snapshot')
    check(protection(tx, NEW)['backup_id'] != target['backup_id'], 'restore reused its input as protection')
    guard = tx['restore_confirmation']
    check_confirmation_window(tx, guard['confirmation_deadline'], 600)
    state = read(TX.parent / guard['pending_state'])
    check(guard['boot_id'] == BOOT.read_text().strip() and state['active_version'] == OLD
          and state['last_transaction_id'] == tx['transaction_id'], 'wrong pending restore state or boot')
    running(state['assets']['webserver']['sha256'])
    (JOURNEY / 'compat-18-tx').write_text(tx['transaction_id'])
    print('PASS: 0.28.2 is running from the switch backup, with a separate 0.28.3 protection snapshot')


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu',
          'requires disposable router guest')
    {'prepare': prepare, 'pending': pending}[sys.argv[1]]()
