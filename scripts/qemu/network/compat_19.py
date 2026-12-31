"""Observe a real, interrupted repository switch inside the disposable VM."""

import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

from journey import Api, PIN, check, durable_save


ROOT = Path('/srv/landscape')
TARGET = ROOT / 'releases/0.28.3'
TERRITORY = Path('/root/.lkit')
STATE = TERRITORY / 'state/install-state.json'
BOOT = Path('/proc/sys/kernel/random/boot_id')
EVIDENCE = Path('/var/lib/lkit-qemu/compat-19.json')
ROUTER = 'landscape-router.service'


def read(path):
    return json.loads(path.read_bytes())


def switches():
    records = {}
    for path in (TERRITORY / 'transactions').glob('*.json'):
        tx = read(path)
        if tx['operation'] != 'switch':
            continue
        check(tx['transaction_id'] == path.stem and tx['canonical_install_root'] == str(ROOT)
              and tx['from_version'] == '0.28.2' and tx['target_version'] == '0.28.3',
              'unexpected switch transaction')
        records[path.stem] = tx
    return records


def hold():
    # ExecStartPost leaves the real router free to bring up the LAN, but
    # systemctl start cannot return to the daemon until this command exits.
    if (ROOT / 'current').resolve(strict=True) != TARGET:
        return
    tx, = switches().values()
    state = read(STATE)
    check(tx['phase'] == 'verifying' and state['active_version'] == '0.28.2',
          'candidate startup outside the uncommitted switch')
    durable_save(EVIDENCE, dict(boot=BOOT.read_text(), control=os.getpid(),
                                data_inode=(ROOT / 'data').stat().st_ino,
                                transaction=tx['transaction_id'], baseline=state['last_transaction_id']))
    signal.pause()  # Bounded by systemd TimeoutStartSec.


def blocked():
    if not EVIDENCE.exists():
        status = subprocess.check_output(
            ['systemctl', 'show', 'compat-19-switch.service', '-p', 'ActiveState', '--value'],
            text=True).strip()
        check(status in ('active', 'activating'), f'switch CLI ended before startup ({status})')
        sys.exit(75)
    saved = read(EVIDENCE)
    # The router can be executing before it has opened HTTPS. Require a
    # response from the new application before interrupting its start job.
    try:
        api = Api('https://127.0.0.1:6443', EVIDENCE.parent / 'password')
        exported = api.call('GET', '/api/v1/system/config/export')
    except OSError:
        sys.exit(75)
    check(exported['version'] == '0.28.3', 'candidate API reported another version')
    tx, = switches().values()
    check(tx['transaction_id'] == saved['transaction'] and tx['phase'] == 'verifying'
          and not tx.get('pending_start_boot_id') and tx['systemd_before']['active']
          and not tx['no_backup'] and (TERRITORY / tx['backup']['path']).is_file(),
          'missing in-flight switch with protection backup')
    props = subprocess.check_output(
        ['systemctl', 'show', ROUTER, '-p', 'SubState', '-p', 'ControlPID', '-p', 'MainPID'],
        text=True)
    unit = dict(line.split('=', 1) for line in props.splitlines())
    check(unit['SubState'] == 'start-post' and int(unit['ControlPID']) == saved['control']
          and BOOT.read_text() == saved['boot'], 'candidate startup is no longer blocked')
    exe = Path('/proc') / unit['MainPID'] / 'exe'
    check((ROOT / 'current').resolve(strict=True) == TARGET
          and exe.samefile(TARGET / 'landscape-webserver'), 'wrong live candidate')
    with exe.open('rb') as stream:
        check(PIN['version'] == '0.28.3'
              and hashlib.file_digest(stream, 'sha256').hexdigest() == PIN['webserver_sha256'],
              'live candidate differs from the pinned official binary')
    print(f"PASS: switch {saved['transaction']} blocked in verifying with official 0.28.3 running")


def after_boot(retried):
    saved = read(EVIDENCE)
    check(BOOT.read_text() != saved['boot'], 'same boot as interrupted switch')
    check(not Path('/run/systemd/system/landscape-router.service.d/compat-19.conf').exists(),
          'temporary startup override survived reboot')
    remaining = switches()
    first = remaining.pop(saved['transaction'])
    if not retried and first['phase'] in ('verifying', 'rolling_back'):
        sys.exit(75)
    check(first['phase'] == 'rolled_back', 'interrupted switch did not roll back')
    state = read(STATE)
    if not retried:
        failed = ROOT / first['install_workspace'] / 'failed-data'
        check(failed.is_dir() and failed.stat().st_ino == saved['data_inode']
              and (ROOT / 'data').stat().st_ino != saved['data_inode'],
              'rollback reused the candidate data directory instead of rebuilding it')
        check(not remaining and state['last_transaction_id'] == saved['baseline']
              and state['active_version'] == '0.28.2' and not os.path.lexists(TARGET),
              'rollback did not restore the original installation')
        print(f"PASS: new boot recovered switch {saved['transaction']} to 0.28.2")
        return
    retry, = remaining.values()
    check(retry['phase'] == 'committed' and state['last_transaction_id'] == retry['transaction_id']
          and state['active_version'] == '0.28.3', 'retry lacks its own committed switch')
    print(f"PASS: separate switch {retry['transaction_id']} committed 0.28.3")


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file(), 'expected a disposable network VM')
    actions = {'hold': hold, 'blocked': blocked, 'recovered': lambda: after_boot(False),
               'retried': lambda: after_boot(True)}
    actions[sys.argv[1]]()
