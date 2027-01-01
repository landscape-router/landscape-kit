"""JNY-32. Keep the original data offline and redeploy its uninstall backup by ID."""

from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tarfile
import time

from compat_18 import BACKUPS, JOURNEY, protection
from compat_25 import check_lease
from compat_30 import bridge
from custom_guest import (BINARY, BOOT, CLI, DAEMON, ROOT, ROUTER, STATE, TX, api, cli,
                          digest, pid, read, validate_commit, validate_wan)
from journey import (DOMAIN_A, DOMAIN_B, PIN, VERSION, check, check_confirmation_window,
                     durable_save, export_projection)
from socket_guest import wait

TARGET = Path('/srv/landscape-redeployed')
EVIDENCE = JOURNEY / 'redeploy.json'
OPS = TX.parent / 'run/operations'
UNIT = Path('/etc/systemd/system') / ROUTER
DB = ROOT / 'data/landscape_db.sqlite'


def signal_host(message):
    # No forwarded SSH stream or dependency on either guest network manager.
    with open('/dev/ttyS0', 'wb', buffering=0) as serial:
        serial.write(f'\nJNY-32 {message}\n'.encode())


def command(stage, *args, expected=0):
    result = subprocess.run([*CLI, '--lang', 'en', *args], capture_output=True, timeout=360)
    # Never send raw CLI output or backup contents to the serial artifact.
    signal_host(f'{stage} exit={result.returncode}')
    check(result.returncode == expected, f'unexpected exit for {stage}')
    return result


def database(root):
    data = root / 'data'
    path = data / 'landscape_db.sqlite'
    with closing(sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)) as db:
        check(db.execute('PRAGMA quick_check').fetchall() == [('ok',)], 'invalid SQLite database')
        rules = db.execute('SELECT name, result_info FROM dns_redirect_rule_configs '
                           'WHERE enable = 1 AND name IN (?, ?) ORDER BY name', (DOMAIN_A, DOMAIN_B))
        check([(name, json.loads(value)) for name, value in rules] ==
              [(DOMAIN_A, ['198.51.100.41']), (DOMAIN_B, ['198.51.100.42'])], 'wrong SQLite DNS rules')
        pool = db.execute('SELECT ip_range_start, ip_range_end, address_lease_time '
                          "FROM dhcp_v4_server_configs WHERE iface_name = 'br_lan' AND enable = 1")
        check(pool.fetchall() == [('192.168.10.140', '192.168.10.160', 1800)], 'wrong SQLite DHCP pool')
    return dict(directory=data.stat().st_ino, database=path.stat().st_ino,
                init=digest(data / 'landscape_init.toml'), lock=digest(data / 'landscape_init.lock'))


def boot_copy(root):
    origin = root / 'service' / ROUTER
    return Path('/etc/systemd/lkit-managed') / hashlib.sha256(str(origin).encode()).hexdigest() / ROUTER


def uninstalled():
    absent = (STATE, UNIT, boot_copy(ROOT), ROOT / 'current', ROOT / 'releases', ROOT / 'service', TARGET)
    check(not any(os.path.lexists(p) for p in absent), 'incomplete uninstall or dirty target')
    subprocess.run(['systemctl', 'is-active', '--quiet', DAEMON], check=True)
    router = subprocess.run(['systemctl', 'show', '-p', 'LoadState', '-p', 'ActiveState', ROUTER],
                            capture_output=True)
    check({b'LoadState=not-found', b'ActiveState=inactive'} <= set(router.stdout.splitlines()),
          'router unit is still registered or active')
    for service in ('NetworkManager', 'firewalld', 'systemd-resolved'):
        status = subprocess.check_output(['systemctl', 'show', '-p', 'LoadState', '-p', 'ActiveState', service])
        check({b'LoadState=masked', b'ActiveState=inactive'} <= set(status.splitlines()),
              f'uninstall changed {service}')


def backup_payload(ref, exported):
    path = TX.parent / ref['path']
    check(set(BACKUPS.glob('*.lkb')) == {path} and not path.stat().st_mode & 0o077,
          'expected a single private protection backup')
    command('verify', 'backup', 'verify', '--backup', ref['backup_id'])
    payload = {}
    with path.open('rb') as stream:
        stream.seek(1024 * 1024)
        with tarfile.open(fileobj=stream, mode='r|gz') as archive:
            for member in archive:
                name = member.name.removeprefix('./')
                check(name not in ('landscape_db.sqlite', 'landscape_api_token'), 'unexpected runtime data')
                if name in (BINARY, 'static.zip', 'landscape_init.toml'):
                    check(member.isfile() and name not in payload, 'invalid protection archive member')
                    with archive.extractfile(member) as source:
                        if name == 'landscape_init.toml':
                            content = source.read()
                            check(export_projection(content.decode()) == exported, 'wrong protected business data')
                            payload[name] = hashlib.sha256(content).hexdigest()
                        else:
                            payload[name] = hashlib.file_digest(source, 'sha256').hexdigest()
    check(len(payload) == 3 and payload[BINARY] == PIN['webserver_sha256'], 'wrong protected release')
    return payload


def retained(saved):
    check(database(ROOT) == saved['original'] and digest(DB) == saved['stopped_db'],
          'original data changed after uninstall')
    check(digest(TX / (saved['uninstall'] + '.json')) == saved['receipt']
          and digest(TX.parent / saved['backup']['path']) == saved['backup']['sha256'],
          'uninstall receipt or backup changed')


def inventory():
    return set(TX.glob('*.json')) | set(OPS.glob('*.json')) | set(BACKUPS.glob('*.lkb'))


def run():
    original = database(ROOT)
    exported = api().snapshot()['export']
    check(read(STATE)['canonical_install_root'] == str(ROOT) and not any(BACKUPS.glob('*.lkb')),
          'expected the original installation without earlier backups')
    result = command('uninstall', 'uninstall', '--keep-data', '--yes')
    uninstalled()
    receipt, = TX.glob('*.json')
    tx = read(receipt)
    check(tx['operation'] == 'uninstall' and tx['phase'] == 'committed' and tx['uninstall_keep_data']
          and tx['from_version'] == VERSION and tx['canonical_install_root'] == str(ROOT)
          and tx['transaction_id'] == receipt.stem, 'wrong uninstall receipt')
    ref = protection(tx, VERSION)
    check(ref['backup_id'].encode() in result.stdout, 'uninstall did not report the protection ID')
    check(database(ROOT) == original, 'uninstall changed original data')
    # Closing the live instance may checkpoint SQLite WAL pages. Pin the file
    # digest only after shutdown, but require the same inode and rows throughout.
    saved = dict(original=original, stopped_db=digest(DB), uninstall=receipt.stem,
                 receipt=digest(receipt), backup=ref, payload=backup_payload(ref, exported))
    signal_host('PASS retained original SQLite and verified uninstall protection')

    restore = ['restore', '--backup', ref['backup_id'], '--yes', '--accept-network-config', '--install-dir']
    before = inventory()
    rejected = command('same-root', *restore, ROOT, expected=1)
    check(b'backup installation requires an empty host: data already exists' in rejected.stderr,
          'same-root restore failed for the wrong reason')
    uninstalled()
    retained(saved)
    check(inventory() == before, 'same-root refusal changed the inventory')
    signal_host('PASS refused retained data directory before submission')

    command('clean-root', *restore, TARGET)
    operation, = (op for op in map(read, OPS.glob('*.json')) if op['kind'] == 'bootstrap')
    request = operation['bootstrap']
    check(operation['install_root'] == str(TARGET) and operation['status'] == 'awaiting_confirmation'
          and operation['exit_code'] == 0 and request['sha256'] == ref['sha256']
          and Path(request['source']) == TX.parent / ref['path'], 'wrong bootstrap operation or source')
    saved.update(transaction=operation['transaction_id'], operation=operation['id'],
                 boot=BOOT.read_text(), deployed=database(TARGET))
    durable_save(EVIDENCE, saved)
    signal_host('PENDING')


def verify(stage):
    saved = read(EVIDENCE)
    retained(saved)
    tx = read(TX / (saved['transaction'] + '.json'))
    guard = tx['network_takeover']
    check(tx['operation'] == 'install' and tx['transaction_id'] == saved['transaction']
          and tx['canonical_install_root'] == str(TARGET) and tx['target_version'] == VERSION,
          'wrong first installation transaction')
    if stage == 'pending':
        check(tx['phase'] == 'awaiting_network_confirmation' and not os.path.lexists(STATE)
              and guard['boot_id'] == BOOT.read_text().strip(), 'premature commit or wrong boot')
        check_confirmation_window(tx, guard['confirmation_deadline'], 600)
        state = read(TX.parent / guard['pending_state'])
    else:
        state = read(STATE)
        validate_commit(saved, tx, state, BOOT.read_text(), stage)
        if stage == 'confirmed':
            wait(saved['operation'], 'bootstrap', 'succeeded')
        cli('network', 'startup-check')
    current = TARGET / 'current'
    check(state['canonical_install_root'] == str(TARGET) and state['active_version'] == VERSION
          and state['last_transaction_id'] == saved['transaction'] and state['frontend']['origin'] == 'backup'
          and current.resolve(strict=True) == TARGET / 'releases' / VERSION
          and UNIT.resolve(strict=True) == boot_copy(TARGET)
          and f'RequiresMountsFor="{TARGET}"' in UNIT.read_text().splitlines()
          and (current / BINARY).samefile(f'/proc/{pid(ROUTER)}/exe')
          and digest(current / BINARY) == PIN['webserver_sha256']
          and digest(current / 'static.zip') == saved['payload']['static.zip'], 'wrong live deployment')
    check(database(TARGET) == saved['deployed'] and saved['deployed']['database'] != saved['original']['database']
          and saved['deployed']['init'] == saved['payload']['landscape_init.toml'],
          'expected a fresh database initialized from the protection snapshot')
    for service in (DAEMON, ROUTER):
        subprocess.run(['systemctl', 'is-enabled', '--quiet', service], check=True)
        subprocess.run(['systemctl', 'is-active', '--quiet', service], check=True)

    wan, lan = bridge('192.168.10.1')
    mode = guard['plan']['mode']
    check(mode['wan'] == wan and mode['lan'] == [lan], 'wrong restored NIC roles')
    mac = (Path('/sys/class/net') / wan / 'address').read_text().strip()
    check(mac == '52:54:00:12:34:01', 'wrong physical WAN after redeployment')
    # Bootstrap can omit wan_ipv4 even though the export contains a static
    # wan_links entry. Confirmation then flushes the inherited address.
    allow_empty = stage == 'confirmed' and mode['mode'] == 'routed_lan' and mode.get('wan_ipv4') is None
    deadline = time.monotonic() + 45
    while True:
        addresses = json.loads(subprocess.check_output(['ip', '-j', '-4', 'addr', 'show', 'dev', wan]))
        routes = json.loads(subprocess.check_output(['ip', '-j', '-4', 'route', 'show', 'default']))
        ipv4 = {(a['local'], a['prefixlen']) for dev in addresses for a in dev['addr_info']}
        gateways = {(r.get('dev'), r.get('gateway')) for r in routes}
        check(ipv4 <= {('10.0.2.15', 24)} and gateways <= {(wan, '10.0.2.2')},
              f'unexpected {stage} WAN addresses or routes: {ipv4}, {gateways}')
        if ipv4 and gateways:
            validate_wan(wan, mac, addresses, routes)
            print(f'PASS: {stage} WAN address and gateway')
            break
        allow_empty = allow_empty and not ipv4 and not gateways
        if time.monotonic() >= deadline:
            check(allow_empty, f'{stage} WAN failed to acquire address and gateway')
            print('::warning::JNY-32 confirmation left WAN without IPv4 or a default route for 45s. '
                  'Checking recovery on real reboot.')
            break
        time.sleep(1)
    print(f'PASS: {stage} retained old data and backup, verified new release, SQLite and LAN')


if __name__ == '__main__':
    action = sys.argv[1]
    if action == 'lease':
        check_lease(sys.argv[2], read(Path(sys.argv[3]))['dhcp']['config'])
    else:
        check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
              and Path('/srv').is_mount(), 'requires disposable QEMU guest and installation disk')
        if action == 'run':
            try:
                run()
            except Exception as error:
                detail = str(error) if isinstance(error, AssertionError) else type(error).__name__
                signal_host(f'FAILED {detail}')
                raise
        else:
            verify(action)
