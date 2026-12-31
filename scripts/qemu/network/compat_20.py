"""JNY-20 guest checks for a same-version restore from an actual v0.6.2 backup."""
import hashlib
import json
from pathlib import Path
import sys
import tarfile

from compat_14 import CLI, run
from compat_18 import protection
from custom_guest import BASE, BINARY, BOOT, LIVE, STATE, TX, digest, read, running
from journey import check, check_confirmation_window, durable_save

VERSION = '0.28.3'
JOURNEY = BASE / 'journey'
EVIDENCE = JOURNEY / 'compat-20.json'
RESTORE_ID = JOURNEY / 'compat-20-tx'


def legacy():
    # journey-guest.sh backup has already compared the export and managed copy.
    identifier = (JOURNEY / 'backup-id').read_text()
    path = TX.parent / 'backups' / (identifier + '.lkb')
    check(run(CLI, '--version') == 'lkit 0.6.2', 'wrong backup producer')
    with path.open('rb') as stream:
        header = stream.read(32)
        check(header[:6] == b'LKB1\x01\x00', 'expected LKB1 v1')
        meta = json.loads(stream.read(int.from_bytes(header[6:10], 'little')))
        check(meta['backup_id'] == identifier and meta['lkit_version'] == '0.6.2'
              and meta['landscape_version'] == VERSION and meta['auto'] is False
              and 'backend' not in meta, 'expected a manual v0.6.2 backup without backend metadata')
        # v0.6.2 packs static.zip from the live tree. Hash both assets
        # in the stream without extracting private configuration.
        assets = {}
        stream.seek(1024 * 1024)
        with tarfile.open(fileobj=stream, mode='r|gz') as archive:
            for entry in archive:
                name = entry.name.removeprefix('./')
                if name in (BINARY, 'static.zip'):
                    check(entry.isfile() and name not in assets, 'invalid legacy asset')
                    sha = hashlib.file_digest(archive.extractfile(entry), 'sha256').hexdigest()
                    assets[name] = {'sha256': sha, 'size': entry.size}
    check(set(assets) == {BINARY, 'static.zip'}, 'missing legacy asset')
    durable_save(EVIDENCE, {'id': identifier, 'sha256': digest(path), 'assets': assets})
    print('PASS: recorded the original v0.6.2 backup and its binary and static archive identities')


def candidate():
    old = read(EVIDENCE)
    args = ('--backup', old['id'])
    details = run(CLI, 'backup', 'show', *args).splitlines()
    check('backend_status: legacy' in details, 'candidate did not recognize the legacy backup')
    run(CLI, 'backup', 'verify', *args)
    print('PASS: candidate recognized and verified the managed legacy backup')


def restored(pending):
    old = read(EVIDENCE)
    records = (read(path) for path in TX.glob('*.json'))
    tx, = (record for record in records if record['operation'] == 'restore')
    identifier = tx['transaction_id']
    target = tx['restore_backup']
    check(tx['from_version'] == tx['target_version'] == VERSION
          and target['backup_id'] == old['id'] and target['sha256'] == old['sha256'],
          'restore did not use the original v0.6.2 backup')
    if pending:
        check(tx['phase'] == 'awaiting_network_confirmation'
              and target['path'] == f'transactions/{identifier}/target-backup.lkb'
              and digest(TX.parent / target['path']) == old['sha256'],
              'pending restore input differs from the legacy backup')
        check(protection(tx, VERSION)['backup_id'] != old['id'], 'missing distinct protection backup')
        guard = tx['restore_confirmation']
        check_confirmation_window(tx, guard['confirmation_deadline'], 600)
        check(guard['boot_id'] == BOOT.read_text().strip(), 'incorrect restore boot')
        state = read(TX.parent / guard['pending_state'])
        RESTORE_ID.write_text(identifier)
    else:
        check(tx['phase'] == 'committed' and identifier == RESTORE_ID.read_text(),
              'the confirmed restore transaction was not committed')
        state = read(STATE)

    check(state['last_transaction_id'] == identifier and state['active_version'] == VERSION,
          'wrong restore state')
    backend = state['assets']['webserver']
    binary = old['assets'][BINARY]
    check(backend['official_verification']['status'] == 'unverified'
          and backend['sha256'] == binary['sha256'] and backend['size'] == binary['size'],
          'legacy backend must retain its actual identity without official verification')
    running(binary['sha256'])
    static = old['assets']['static.zip']
    check(state['assets']['static_archive'] == static and digest(LIVE / 'static.zip') == static['sha256']
          and state['frontend']['origin'] == 'backup' and state['frontend']['asset_sha256'] == static['sha256'],
          'restored frontend does not match the legacy static archive')
    print(f"PASS: {tx['phase']} restore has the v0.6.2 payload, unverified backend and backup frontend")


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu',
          'requires disposable router guest')
    {'legacy': legacy, 'candidate': candidate, 'pending': lambda: restored(True),
     'committed': lambda: restored(False)}[sys.argv[1]]()
