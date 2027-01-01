"""JNY-30. The guest observes reinit while the original LAN is unreachable."""

import errno
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import time
import tomllib

import compat_15 as interactive
from compat_18 import protection
from compat_25 import check_lease
from custom_guest import BASE, BOOT, ROOT, STATE, TX, check_network_timeout, digest, read, watch_network
from journey import check, check_confirmation_window, durable_save, timestamp


VERSION = '0.28.3'
ORIGINAL = '192.168.10.1'
MISTAKE = '192.168.30.1'
POOL = ('192.168.30.120', '192.168.30.180')
DATA = ROOT / 'data'
EVIDENCE = BASE / 'compat-30.json'
OPS = TX.parent / 'run/operations'


def probe(tap, reachable):
    check(tap == 'lkitlan0', 'expected the QEMU LAN TAP')
    for port in (22, 6443):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as client:
            client.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, tap.encode() + b'\0')
            client.bind(('192.168.10.2', 0))
            client.settimeout(5 if reachable else 1)
            try:
                client.connect((ORIGINAL, port))
            except OSError as error:
                if reachable or not (isinstance(error, TimeoutError) or error.errno == errno.EHOSTUNREACH):
                    raise
            else:
                check(reachable, f'original management port {port} still reachable during reinit')


def outage(tap, pid, serial, window):
    # Only read stage markers from QEMU. All network probes use the old LAN.
    with Path(serial).open('rb') as stream:
        tail = b''

        def observe():
            nonlocal tail
            os.kill(pid, 0)
            tail += stream.read()
            check(b'JNY-30 FAILED' not in tail, 'guest reinit observer failed, see serial marker')
            if b'JNY-30 ROLLING_BACK' in tail:
                return 'rollback'
            pending = b'JNY-30 PENDING' in tail
            tail = tail[-64:]
            return 'pending' if pending else None

        limit = time.monotonic() + 420
        while not (stage := observe()):
            check(time.monotonic() < limit, 'guest did not report a pending reinit')
            time.sleep(0.25)
        check(stage == 'pending', 'missed the reinit confirmation window')
        for _ in range(2):
            probe(tap, False)
            time.sleep(0.5)
        check(observe() != 'rollback', 'LAN probes crossed the start of rollback')
        print(f'PASS: original LAN SSH and HTTPS unreachable during pending reinit ({window}s)', flush=True)
        limit = time.monotonic() + window + 45
        while observe() != 'rollback':
            check(time.monotonic() < limit, 'guest did not report timeout rollback')
            time.sleep(1)


def signal_host(message):
    with open('/dev/ttyS0', 'wb', buffering=0) as serial:
        serial.write(f'\nJNY-30 {message}\n'.encode())


def bridge(expected):
    wan, lan = interactive.interfaces()
    link, = json.loads(subprocess.check_output(['ip', '-j', '-4', 'addr', 'show', 'dev', 'br_lan']))
    check((Path('/sys/class/net/br_lan/brif') / lan).exists()
          and [(a['local'], a['prefixlen']) for a in link['addr_info']] == [(expected, 24)],
          'unexpected live br_lan address or membership')
    return wan, lan


def original_data(directory):
    return {'database': (directory / 'landscape_db.sqlite').stat().st_ino,
            'init': digest(directory / 'landscape_init.toml'),
            'lock': (directory / 'landscape_init.lock').stat().st_ino}


def reinit(window):
    before = read(STATE)
    install = read(TX / (before['last_transaction_id'] + '.json'))
    check(before['active_version'] == VERSION and install['operation'] == 'install'
          and install['phase'] == 'committed' and install['network_takeover'],
          'expected confirmed candidate takeover')
    boot = BOOT.read_text().strip()
    state_hash = digest(STATE)
    files = original_data(DATA)
    wan, lan = bridge(ORIGINAL)

    # Use the same PTY dialogue as JNY-15, with a different routed LAN.
    interactive.ADDRESS, interactive.POOL = MISTAKE, POOL
    interactive.USER = 'reinit30'
    interactive.PASSWORD = BASE / 'compat-30-password'
    interactive.PASSWORD.write_text('Qa7' + secrets.token_hex(20))
    try:
        interactive.reinit()
    finally:
        interactive.PASSWORD.unlink()

    tx, = (item for item in interactive.transactions() if item['operation'] == 'reinit')
    identifier = tx['transaction_id']
    guard = tx['network_takeover']
    deadline = guard['confirmation_deadline']
    check(tx['phase'] == 'awaiting_network_confirmation' and tx['from_version'] == VERSION
          and tx['canonical_install_root'] == str(ROOT) and guard['boot_id'] == boot
          and digest(STATE) == state_hash, 'expected pending reinit and unchanged committed state')
    check_confirmation_window(tx, deadline, window)
    op, = (item for item in map(read, OPS.glob('*.json')) if item['kind'] == 'reinit')
    check(op['transaction_id'] == identifier and op['status'] == 'awaiting_confirmation'
          and op['exit_code'] == 0 and not op['cancellable'], 'wrong pending reinit receipt')
    pending = read(TX.parent / guard['pending_state'])
    check(pending['last_transaction_id'] == identifier and pending['active_version'] == VERSION
          and pending['service']['verified'], 'wrong provisional installation')
    mode = guard['plan']['mode']
    check(mode['mode'] == 'routed_lan' and mode['wan'] == wan and mode['lan'] == [lan]
          and mode['management'] == {'address': MISTAKE, 'prefix': 24}
          and (mode['dhcp_start'], mode['dhcp_end']) == POOL, 'wrong reinit network plan')
    bridge(MISTAKE)
    seed = tomllib.loads((DATA / 'landscape_init.toml').read_text())
    check(seed['version'] == VERSION and seed['config']['auth']['admin_user'] == interactive.USER
          and interactive.dhcp_pool(seed) == POOL and (DATA / 'landscape_init.lock').is_file()
          and (DATA / 'landscape_db.sqlite').stat().st_ino != files['database']
          and original_data(ROOT / tx['install_workspace'] / 'previous-data') == files,
          'expected new initialization and preserved original data')
    durable_save(EVIDENCE, dict(boot=boot, state=before, files=files, transaction=identifier,
                                operation=op['id'], deadline=deadline, backup=tx['backup']))
    signal_host('PENDING')
    watch_network()
    check_network_timeout(tx, deadline)
    signal_host('ROLLING_BACK')


def verify(rebooted):
    evidence = read(EVIDENCE)
    identifier = evidence['transaction']
    check((BOOT.read_text().strip() != evidence['boot']) == rebooted, 'unexpected guest boot')
    # SSH can come back before the restored service passes its stability
    # interval and the daemon reconciles the original operation.
    limit = time.monotonic() + 240
    while True:
        op = read(OPS / (evidence['operation'] + '.json'))
        tx = read(TX / f'{identifier}.json')
        if tx['phase'] == 'rolled_back' and op['status'] == 'failed':
            break
        check(not rebooted and time.monotonic() < limit
              and tx['phase'] in ('rolling_back', 'rolled_back')
              and op['status'] in ('awaiting_confirmation', 'recovering'),
              'reinit did not finalize its timeout rollback')
        time.sleep(1)

    guard = tx['network_takeover']
    check(tx['transaction_id'] == identifier and tx['operation'] == 'reinit'
          and guard['boot_id'] == evidence['boot'] and guard['confirmation_deadline'] == evidence['deadline']
          and timestamp(tx['updated_at']) >= timestamp(evidence['deadline']), 'wrong rollback or deadline')
    check_network_timeout(tx, evidence['deadline'])
    check(op['kind'] == 'reinit' and op['transaction_id'] == identifier and op['id'] == evidence['operation']
          and op['stage'] == 'finished' and op['exit_code'] == 5, 'wrong terminal reinit receipt')
    check(not any(item.get('network_transaction') == identifier for item in map(read, OPS.glob('*.json'))),
          'found an explicit confirmation or rollback for this reinit')
    check(all(item['phase'] == 'committed' and item['operation'] != 'reinit'
              for item in interactive.transactions() if item['transaction_id'] != identifier),
          'unexpected transaction after reinit')
    state = read(STATE)
    expected = evidence['state']
    expected.update(last_transaction_id=identifier, committed_at=state['committed_at'])
    check(state == expected and original_data(DATA) == evidence['files'], 'original deployment not restored')
    bridge(ORIGINAL)
    check(protection(tx, VERSION) == evidence['backup'], 'reinit protection backup changed')
    print(f"PASS: {'rebooted' if rebooted else 'recovered'} reinit {identifier} rolled_back, "
          f"operation {op['id']} failed with exit 5, no manual decision, "
          'original data, service state, LAN and protection backup')


if __name__ == '__main__':
    action = sys.argv[1]
    if action == 'lan':
        probe(sys.argv[2], True)
        check_lease(sys.argv[2])
    elif action == 'outage':
        outage(sys.argv[2], int(sys.argv[3]), sys.argv[4], int(sys.argv[5]))
    else:
        check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu',
              'requires disposable router guest')
        os.umask(0o077)
        try:
            if action == 'reinit':
                reinit(int(sys.argv[2]))
            else:
                check(action in ('recovered', 'rebooted'), 'invalid guest action')
                verify(action == 'rebooted')
        except Exception as error:
            # Never forward PTY output, configuration or parser diagnostics.
            reason = str(error) if isinstance(error, AssertionError) else type(error).__name__
            if action == 'reinit':
                signal_host(f'FAILED {reason}')
            sys.exit(f'JNY-30 {action}: {reason}')
