"""JNY-47. Reinitialize an official 0.29.2 installation with a new LAN identity."""

from contextlib import closing
import json
import os
from pathlib import Path
import secrets
import sqlite3
import sys
import time
import tomllib
import urllib.error
import urllib.request
from uuid import UUID

import compat_15 as interactive
from compat_16 import DHCP, POOL as ORIGINAL, SERVER
from compat_18 import BACKUPS, protection
from compat_25 import check_lease
from compat_27 import bootstrap_inputs, for_toml, one
from compat_30 import bridge, original_data
from custom_guest import BASE, BOOT, ROOT, STATE, TX, cli, digest, read
from journey import Api, check, check_confirmation_window, durable_save
from socket_guest import OPS, wait


VERSION = '0.29.2'
DATA = ROOT / 'data'
INIT = 'landscape_init.toml'
EVIDENCE = BASE / 'compat-47.json'
PASSWORD = BASE / 'compat-47-password'
USER = 'reinit47'
POOL = {'ip_range_start': '192.168.10.50', 'ip_range_end': '192.168.10.80', 'address_lease_time': 43200}


def bindings(config, key, member, pool):
    network, = config['lan_networks']
    port, = config['lan_network_members']
    service, = config['dhcpv4_services']
    check(config['version'] == VERSION and str(UUID(key)) == key and UUID(key).int
          and network['id'] == port['lan_network_id'] == service['lan_network_id'] == key
          and network['mode'] == {'t': 'interface', 'iface_name': 'br_lan', 'create_bridge': True}
          and network['enable_routing'] and port['iface_name'] == member and not port['tagged']
          and not config.get('orphan_lan_services'), 'wrong LAN UUID, bridge or untagged member')
    check(service['enable'] and service['config'] == dict(pool, server_ip_addr=SERVER, network_mask=24,
                                                         custom_options=[]), 'wrong DHCP configuration')
    return service


def database(key, member, pool):
    with closing(sqlite3.connect((DATA / 'landscape_db.sqlite').as_uri() + '?mode=ro', uri=True)) as db:
        db.row_factory = sqlite3.Row
        network = one(db, 'SELECT * FROM lan_networks')
        port = one(db, 'SELECT * FROM lan_network_members')
        service = one(db, 'SELECT * FROM dhcp_v4_server_configs')
        check(network['id'] == port['lan_network_id'] == service['lan_network_id'] == key
              and network['iface_name'] == 'br_lan' and network['mode'] == 'interface'
              and network['create_bridge'] and network['enable_routing']
              and port['iface_name'] == member and not port['tagged']
              and not db.execute('SELECT 1 FROM orphan_lan_services').fetchone(),
              'SQLite LAN, member or DHCP binding differs from the generated LAN')
        check(service['enable'] and pool.items() <= service.items() and service['server_ip_addr'] == SERVER
              and service['network_mask'] == 24 and json.loads(service['custom_options']) == [],
              'unexpected SQLite DHCP service')


def reinit():
    install, = interactive.transactions()
    state = read(STATE)
    check(install['operation'] == 'install' and install['phase'] == 'committed'
          and install['transaction_id'] == state['last_transaction_id'] and state['active_version'] == VERSION
          and install['network_takeover']['plan']['mode']['mode'] == 'routed_lan'
          and not any(BACKUPS.glob('*.lkb')), 'expected a fresh, confirmed routed installation')
    wan, member = bridge(SERVER)
    initial = tomllib.loads((DATA / INIT).read_text())
    old, = initial['lan_networks']
    check(initial['config']['auth']['admin_user'] == 'admin'
          and initial['dhcpv4_services'][0]['config']['address_lease_time'] != ORIGINAL['address_lease_time'],
          'live DHCP edit must be distinct from the original init file')
    database(old['id'], member, ORIGINAL)
    saved = dict(boot=BOOT.read_text().strip(), install=install['transaction_id'], state=digest(STATE),
                 assets=state['assets'], frontend=state['frontend'], files=original_data(DATA),
                 wan=wan, member=member, old=old['id'])

    interactive.USER, interactive.PASSWORD = USER, PASSWORD
    interactive.POOL = POOL['ip_range_start'], POOL['ip_range_end']
    PASSWORD.write_text('Qa7' + secrets.token_hex(20))
    interactive.reinit()

    tx, = (t for t in interactive.transactions() if t['operation'] == 'reinit')
    op, = (o for o in map(read, OPS.glob('*.json')) if o['kind'] == 'reinit')
    check(op['transaction_id'] == tx['transaction_id'] and op['status'] == 'awaiting_confirmation'
          and op['exit_code'] == 0 and not op['cancellable'], 'missing pending daemon operation')
    network, = tomllib.loads((DATA / INIT).read_text())['lan_networks']
    check(network['id'] != old['id'], 'reinit reused the original LAN UUID')
    durable_save(EVIDENCE, dict(saved, transaction=tx['transaction_id'], operation=op['id'],
                                lan=network['id'], rebuilt=original_data(DATA), backup=tx['backup']))


def rebuilt(tx, saved):
    wan, member = bridge(SERVER)
    mode = tx['network_takeover']['plan']['mode']
    check((wan, member) == (saved['wan'], saved['member']) and mode['mode'] == 'routed_lan'
          and mode['wan'] == wan and mode['lan'] == [member]
          and mode['management'] == {'address': SERVER, 'prefix': 24}
          and (mode['dhcp_start'], mode['dhcp_end']) == (POOL['ip_range_start'], POOL['ip_range_end']),
          'wrong reinit network plan or physical interfaces')
    check(original_data(ROOT / tx['install_workspace'] / 'previous-data') == saved['files']
          and original_data(DATA) == saved['rebuilt']
          and all(saved['files'][key] != value for key, value in saved['rebuilt'].items()),
          'expected intact previous data and a separate, stable init file, lock and SQLite database')
    seed = DATA / INIT
    init = tomllib.loads(seed.read_text())
    auth = init['config']['auth']
    check(seed.stat().st_mode & 0o777 == 0o600 and auth['admin_user'] == USER
          and auth['admin_pass'] == PASSWORD.read_text()
          and tomllib.loads((DATA / 'landscape.toml').read_text())['auth'] == auth,
          'wrong init permissions or generated and persisted credentials')
    ifaces = {i['name']: i for i in init['ifaces']}
    link, = init['wan_links']
    check(set(ifaces) == {wan, member} and ifaces[wan]['zone_type'] == 'wan'
          and ifaces[member]['zone_type'] == 'lan'
          and all(i['lifecycle'] == 'external' and i['create_dev_type'] == {'t': 'no_need_to_create'}
                  and not i.get('controller_name') for i in ifaces.values())
          and link['attach_iface_name'] == wan and link['session']['kind'] == {'t': 'ethernet'}
          and link['session']['v4']['enable'] and link['session']['v4']['model']['default_router']
          and link['firewall']['enable'] and not link['nat']['enable'], 'wrong native interfaces or WAN session')
    bindings(init, saved['lan'], member, POOL)
    database(saved['lan'], member, POOL)


def verify(stage, saved):
    identifier = saved['transaction']
    tx = read(TX / (identifier + '.json'))
    guard = tx['network_takeover']
    pending = TX.parent / guard['pending_state']
    check(len(interactive.transactions()) == 2 and read(TX / (saved['install'] + '.json'))['phase'] == 'committed'
          and tx['transaction_id'] == identifier and tx['operation'] == 'reinit'
          and tx['from_version'] == VERSION and tx['canonical_install_root'] == str(ROOT)
          and guard['boot_id'] == saved['boot'] and (BOOT.read_text().strip() != saved['boot']) == (stage == 'rebooted'),
          'unexpected transaction, installation or boot')
    ref = protection(tx, VERSION)
    path = TX.parent / ref['path']
    check(ref == saved['backup'] and set(BACKUPS.glob('*.lkb')) == {path} and not path.stat().st_mode & 0o077,
          'expected one private, unchanged protection backup')
    if stage == 'pending':
        check(tx['phase'] == 'awaiting_network_confirmation' and digest(STATE) == saved['state'],
              'reinit bypassed confirmation or changed committed state')
        check_confirmation_window(tx, guard['confirmation_deadline'], 600)
        state = read(pending)
        exported = tomllib.loads(bootstrap_inputs(path)[INIT].decode())
        bindings(exported, saved['old'], saved['member'], ORIGINAL)
        auth = exported['config']['auth']
        check(auth['admin_user'] == 'admin' and auth['admin_pass'] == (BASE / 'password').read_text().rstrip('\n'),
              'backup lost the original administrator')
        print('PASS: private automatic backup includes original credentials, LAN UUID and live DHCP edit')
    else:
        check(tx['phase'] == 'committed' and not os.path.lexists(pending), 'reinit did not commit cleanly')
        state = read(STATE)
        if stage == 'confirmed':
            decision, = (o for o in map(read, OPS.glob('*.json')) if o.get('network_transaction') == identifier)
            wait(decision['id'], 'network_confirm', 'succeeded')
            wait(saved['operation'], 'reinit', 'succeeded')
            cli('backup', 'verify', '--backup', ref['backup_id'])
        cli('network', 'startup-check')
    check(state['last_transaction_id'] == identifier and state['active_version'] == VERSION
          and state['service']['verified'] and state['assets'] == saved['assets']
          and state['frontend'] == saved['frontend'], 'wrong state or changed release assets')
    rebuilt(tx, saved)
    print(f"PASS: {stage} reinit {identifier}, native {VERSION} configuration and rebuilt LAN {saved['lan']}")


class ReinitApi(Api):
    def call(self, method, path, payload=None):
        if path == '/api/auth/login':
            payload = dict(payload, username=USER)
        return super().call(method, path, payload)


def reject_old_login(api, password):
    request = urllib.request.Request(api.address + '/api/auth/login',
                                     json.dumps(dict(username='admin', password=password)).encode(),
                                     {'Content-Type': 'application/json'})
    try:
        with api.opener.open(request, timeout=15):
            raise AssertionError('original administrator still accepted')
    except urllib.error.HTTPError as error:
        check(error.code == 401, f'unexpected old login status {error.code}')


def lan(stage, directory, tap):
    seed = stage == 'seed'
    old_password = directory / 'journey-password'
    client, password = (Api, old_password) if seed else (ReinitApi, directory / PASSWORD.name)
    deadline = time.monotonic() + 90
    while True:
        try:
            api = client(f'https://{SERVER}:6443', password, VERSION)
            break
        except OSError:
            check(time.monotonic() < deadline, 'LAN login endpoint did not become reachable')
            time.sleep(1)
    api.assert_web()
    if seed:
        # Distinguish a live protection export from a copy of the initial TOML.
        initial = tomllib.loads(api.call('GET', '/api/v1/system/config/export')['content'])
        network, = initial['lan_networks']
        port, = initial['lan_network_members']
        key, member, pool = network['id'], port['iface_name'], ORIGINAL
        path = DHCP + '/' + key
        service = api.call('GET', path)
        service['config'].update(pool)
        api.call('PUT', path, service)
    else:
        expected = read(directory / EVIDENCE.name)
        key, member, pool = expected['lan'], expected['member'], POOL
        reject_old_login(api, old_password.read_text().rstrip('\n'))

    # Only retry reads while the DHCP service reapplies the LAN configuration.
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        try:
            if api.call('GET', DHCP + '/status').get(key, {}).get('t') == 'running':
                break
        except OSError:
            pass
        time.sleep(1)
    else:
        raise AssertionError('DHCP did not reach running under the expected LAN UUID')
    exported = api.call('GET', '/api/v1/system/config/export')
    service = bindings(tomllib.loads(exported['content']), key, member, pool)
    check(exported['version'] == VERSION and for_toml(api.call('GET', DHCP + '/' + key)) == for_toml(service),
          'DHCP API differs from the live export')
    check_lease(tap, pool)
    print(f'PASS: {stage} LAN login, frontend, {VERSION} export and live DHCP for LAN {key}')


def main(action):
    if action == 'lan':
        lan(sys.argv[2], Path(sys.argv[3]), sys.argv[4])
        return
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/srv').is_mount()
          and Path('/etc/hostname').read_text().strip() == 'lkit-qemu', 'requires disposable QEMU router')
    os.umask(0o077)
    if action == 'reinit':
        reinit()
    elif action == 'confirm':
        cli('network', 'confirm', '--transaction', read(EVIDENCE)['transaction'])
    else:
        check(action in ('pending', 'confirmed', 'rebooted'), 'unexpected guest action')
        verify(action, read(EVIDENCE))


if __name__ == '__main__':
    try:
        main(sys.argv[1])
    except Exception as error:
        # Never emit private PTY output, API responses or TOML source lines.
        reason = str(error) if isinstance(error, AssertionError) else type(error).__name__
        sys.exit(f'JNY-47 {sys.argv[1]}: {reason}')
