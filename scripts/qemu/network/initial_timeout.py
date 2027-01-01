"""NET-17. Keep observing first-install recovery when neither NIC is reachable."""

from datetime import datetime, timezone
import errno
import json
import os
from pathlib import Path
import pty
import secrets
import subprocess
import sys
import time

from compat_15 import interfaces, transactions
from custom_guest import (BASE, BOOT, DAEMON, LIVE, ROOT, ROUTER, STATE, TX, check_network_timeout,
                          cli, digest, read, running, validate_wan, watch_network)
from journey import Api, PIN, VERSION, check, check_confirmation_window, durable_save, timestamp
from socket_guest import OPS, wait


FIRST = BASE / 'initial-timeout.json'
SECOND = BASE / 'initial-reinstall.json'
PROFILE = '1c776a18-1caf-4ac8-8f46-5573fb8db501'
SERVICES = ('NetworkManager.service', 'firewalld.service', 'systemd-resolved.service')
NET = Path('/sys/class/net')
UNIT = Path('/etc/systemd/system') / ROUTER


def signal_host(message):
    with open('/dev/ttyS0', 'wb', buffering=0) as serial:
        serial.write(f'\nNET-17 {message}\n'.encode())


def output(*command):
    return subprocess.check_output(command, text=True, timeout=15).strip()


def services(taken):
    for name in SERVICES:
        state = output('systemctl', 'show', '-p', 'ActiveState', '--value', name)
        startup = output('systemctl', 'show', '-p', 'UnitFileState', '--value', name)
        expected = ('inactive', 'masked') if taken else ('active', 'enabled')
        check((state, startup) == expected, f'{name} is {state}/{startup}, expected {expected}')


def original_network():
    services(False)
    wan, lan = interfaces()
    active = output('nmcli', '-t', '-f', 'UUID,DEVICE', 'connection', 'show', '--active')
    check(f'{PROFILE}:{wan}' in active.splitlines(), 'original NetworkManager WAN profile is inactive')
    addresses = json.loads(output('ip', '-j', '-4', 'addr', 'show'))
    routes = json.loads(output('ip', '-j', '-4', 'route', 'show', 'default'))
    validate_wan(wan, (NET / wan / 'address').read_text().strip(), addresses, routes)
    check(not any(a['local'] == '192.168.10.1' for dev in addresses for a in dev['addr_info']),
          'takeover management address still present')
    resolver = Path('/etc/resolv.conf')
    check(resolver.samefile('/run/systemd/resolve/stub-resolv.conf')
          and 'nameserver 127.0.0.53' in resolver.read_text(), 'resolved stub is not the system resolver')
    return dict(boot=BOOT.read_text().strip(), wan=wan, lan=lan, resolver=os.readlink(resolver),
                addresses=sorted(a['local'] + '/' + str(a['prefixlen']) for dev in addresses
                                 if dev['ifname'] == wan for a in dev['addr_info']),
                defaults=sorted([r['dev'], r.get('gateway', '')] for r in routes))


def install(wan, lan, password):
    # Same five answers as start_takeover. Give the CLI a controlling terminal
    # owned by the transient guest unit, independent of the original WAN SSH.
    index = sorted((wan, lan)).index(wan) + 1
    child, terminal = pty.fork()
    if child == 0:
        os.execv('/bin/bash', ['bash', str(BASE / 'install.sh'), '--takeover-network',
                               '--install-dir', str(ROOT), '--admin-user', 'admin',
                               '--password-file', str(password), '--version', VERSION])
    try:
        os.write(terminal, f'{index}\n1\n\n\n\n'.encode())
        # Never forward terminal output or credentials to serial or CI logs.
        while os.read(terminal, 8192):
            pass
    except OSError as error:
        if error.errno != errno.EIO:  # Linux PTY EOF
            raise
    finally:
        os.close(terminal)
    code = os.waitstatus_to_exitcode(os.waitpid(child, 0)[1])
    check(code == 0, f'installation CLI exited with {code}')


def pending(stage, window):
    first = stage == 'first'
    if first:
        check(not transactions() and not any(os.path.lexists(p) for p in (ROOT, STATE, UNIT, NET / 'br_lan')),
              'expected a fresh system and installation disk')
        network = original_network()
        password = BASE / 'first-password'
        password.write_text('Qa7' + secrets.token_hex(20))
    else:
        network = read(FIRST)['network']
        check(original_network() == network, 'network changed before reinstall')
        password = BASE / 'password'
    try:
        install(network['wan'], network['lan'], password)
    finally:
        if first:
            password.unlink()

    tx, = (t for t in transactions() if t['phase'] == 'awaiting_network_confirmation')
    identifier = tx['transaction_id']
    guard = tx['network_takeover']
    deadline = guard['confirmation_deadline']
    check(tx['operation'] == 'install' and tx.get('from_version') is None and tx['target_version'] == VERSION
          and tx['canonical_install_root'] == str(ROOT) and guard['boot_id'] == network['boot']
          and not os.path.lexists(STATE), 'unexpected installation, boot or committed state')
    check_confirmation_window(tx, deadline, window)
    op, = (item for item in map(read, OPS.glob('*.json')) if item.get('transaction_id') == identifier
           and item['kind'] == 'install')
    check(op['status'] == 'awaiting_confirmation' and op['exit_code'] == 0, 'wrong pending install receipt')
    state = read(TX.parent / guard['pending_state'])
    check(state['last_transaction_id'] == identifier and state['active_version'] == VERSION
          and state['service']['verified'], 'unverified pending installation')
    mode = guard['plan']['mode']
    bridge, = json.loads(output('ip', '-j', '-4', 'addr', 'show', 'dev', 'br_lan'))
    check(mode['mode'] == 'routed_lan' and mode['wan'] == network['wan'] and mode['lan'] == [network['lan']]
          and mode['management'] == {'address': '192.168.10.1', 'prefix': 24}
          and [(a['local'], a['prefixlen']) for a in bridge['addr_info']] == [('192.168.10.1', 24)]
          and (NET / 'br_lan/brif' / network['lan']).exists(), 'wrong routed LAN plan or membership')
    check(any(c['uuid'] == PROFILE and c['interface'] == network['wan'] and c['ipv4'] and c['gateway4']
              for c in guard['network_manager']), 'missing WAN recovery snapshot')
    services(True)
    running(PIN['webserver_sha256'])
    check(digest(LIVE / 'static.zip') == PIN['static_sha256'], 'unexpected Landscape frontend')
    with (ROOT / 'data/landscape_db.sqlite').open('rb') as db:
        check(db.read(16) == b'SQLite format 3\0', 'missing Landscape database')
    evidence = dict(network=network, transaction=identifier, operation=op['id'], deadline=deadline)
    if first:
        check(guard['management_bridge_was_absent'] and len(transactions()) == 1, 'not an initial takeover')
    else:
        before = read(FIRST)
        check(identifier != before['transaction'] and op['id'] != before['operation']
              and len(transactions()) == 2, 'reinstall did not create a distinct transaction and operation')
    durable_save(FIRST if first else SECOND, evidence)
    signal_host(f'{stage} {identifier} {window}s deadline {deadline}')
    if first:
        # Do not count an outage that only occurred as rollback tore down the bridge.
        carriers = [NET / network[key] / 'carrier' for key in ('wan', 'lan')]
        while any(path.read_text().strip() != '0' for path in carriers):
            check(datetime.now(timezone.utc) < timestamp(deadline), 'both links must drop before expiry')
            time.sleep(0.05)
        check(datetime.now(timezone.utc) < timestamp(deadline), 'missed the pending window')
        watch_network()
        check_network_timeout(tx, deadline)
        signal_host('ROLLING_BACK')


def recovered():
    before = read(FIRST)
    identifier = before['transaction']
    tx = read(TX / f'{identifier}.json')
    op = read(OPS / (before['operation'] + '.json'))
    guard = tx['network_takeover']
    check(BOOT.read_text().strip() == guard['boot_id'] == before['network']['boot']
          and tx['operation'] == 'install' and tx['transaction_id'] == identifier
          and guard['confirmation_deadline'] == before['deadline'], 'boot, transaction or deadline changed')
    check(op['kind'] == 'install' and op['id'] == before['operation'] and op['transaction_id'] == identifier
          and op['status'] in ('awaiting_confirmation', 'recovering', 'failed')
          and tx['phase'] in ('rolling_back', 'rolled_back'), 'unexpected recovery state')
    if tx['phase'] != 'rolled_back' or op['status'] != 'failed':
        sys.exit(os.EX_TEMPFAIL)
    check_network_timeout(tx, before['deadline'])
    # reconcile maps a rolled-back ordinary install to 1 (bootstrap uses 5).
    check(timestamp(tx['updated_at']) >= timestamp(before['deadline'])
          and op['exit_code'] == 1 and op['stage'] == 'finished', 'wrong terminal timeout result')
    check(not any(item.get('network_transaction') == identifier for item in map(read, OPS.glob('*.json'))),
          'unexpected explicit network decision')
    for path in (STATE, TX.parent / guard['pending_state'], LIVE, ROOT / 'data', ROOT / 'releases' / VERSION,
                 ROOT / 'service' / ROUTER, UNIT):
        check(not os.path.lexists(path), f'rollback left {path}')
    router = subprocess.run(['systemctl', 'is-active', ROUTER], text=True, capture_output=True, timeout=15)
    check(router.returncode in (3, 4) and router.stdout.strip() in ('inactive', 'unknown'),
          'Landscape still active after rollback')
    check(output('systemctl', 'is-active', DAEMON) == 'active' and original_network() == before['network'],
          'original network or recovery daemon missing')
    print(f"PASS: same boot, install {identifier} rolled back automatically, operation {op['id']} failed "
          'with exit 1, deployment removed, original WAN SSH, profile, IPv4, routes, managers and stub restored')


def confirm():
    before, second = read(FIRST), read(SECOND)
    identifier = second['transaction']
    check(BOOT.read_text().strip() == before['network']['boot'], 'unexpected reboot before confirmation')
    cli('network', 'confirm', '--transaction', identifier)
    wait(second['operation'], 'install', 'succeeded')
    decision, = (item for item in map(read, OPS.glob('*.json')) if item.get('network_transaction') == identifier)
    wait(decision['id'], 'network_confirm', 'succeeded')
    tx = read(TX / f'{identifier}.json')
    state = read(STATE)
    check(tx['phase'] == 'committed' and tx['network_takeover']['confirmation_deadline'] == second['deadline']
          and read(TX / (before['transaction'] + '.json'))['phase'] == 'rolled_back'
          and state['last_transaction_id'] == identifier and state['active_version'] == VERSION
          and state['service']['verified'] and not os.path.lexists(TX.parent / tx['network_takeover']['pending_state']),
          'reinstallation did not commit the new deployment cleanly')
    services(True)
    running(PIN['webserver_sha256'])
    wan, _ = interfaces()
    validate_wan(wan, (NET / wan / 'address').read_text().strip(),
                 json.loads(output('ip', '-j', '-4', 'addr', 'show')),
                 json.loads(output('ip', '-j', '-4', 'route', 'show', 'default')))
    print(f'PASS: confirmed distinct installation {identifier} in the default 600s window')


if __name__ == '__main__':
    action = sys.argv[1]
    if action == 'login':
        Api('https://192.168.10.1:6443', Path(sys.argv[2])).assert_web()
        print('PASS: LAN HTTPS login with the new password and official frontend')
    else:
        check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu',
              'requires the disposable Debian guest')
        os.umask(0o077)
        if action in ('first', 'reinstall'):
            try:
                pending(action, int(sys.argv[2]))
            except Exception as error:
                reason = str(error) if isinstance(error, AssertionError) else type(error).__name__
                signal_host(f'FAILED {action} {reason}')
                sys.exit(1)
        else:
            {'recovered': recovered, 'confirm': confirm}[action]()
