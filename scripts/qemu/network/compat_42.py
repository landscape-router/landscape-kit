"""JNY-42. Reinitialize the confirmed backup installation on the second VM."""

from contextlib import closing
import json
import os
from pathlib import Path
import secrets
import sqlite3
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.request

import compat_15 as interactive
from compat_16 import DHCP, REDIRECTS, SERVER
from compat_18 import protection
from compat_25 import check_lease
from compat_27 import bootstrap_inputs
from compat_30 import bridge, original_data
from custom_guest import BASE, BOOT, CLI, LIVE, ROOT, STATE, TX, assert_bootstrap_wan, cli, digest, read
from journey import (Api, DOMAIN_A, DOMAIN_B, RULE_A, RULE_B, VERSION, assert_dns, check,
                     check_confirmation_window, durable_save, export_projection, rule)
from socket_guest import OPS, wait


DATA = ROOT / 'data'
EVIDENCE = BASE / 'compat-42.json'
PASSWORD = BASE / 'compat-42-password'
USER = 'reinit42'
POOL = {'ip_range_start': '192.168.10.180', 'ip_range_end': '192.168.10.220', 'address_lease_time': 43200}
DOMAIN = 'reinit42.lkit-journey.test'
ADDRESS = '198.51.100.142'
REDIRECT = rule('1054f7b9-625f-4e58-8241-77ea40226442', DOMAIN, ADDRESS)


def reinit():
    install, = interactive.transactions()
    state = read(STATE)
    check(install['operation'] == 'install' and install['phase'] == 'committed'
          and install['transaction_id'] == state['last_transaction_id'] and state['active_version'] == VERSION
          and install['network_takeover']['plan']['mode'] == {'mode': 'backup'}
          and state['frontend']['origin'] == 'backup', 'expected a confirmed backup installation')
    # The backup writer repacks static.zip. Pin the actual restored archive.
    saved = dict(state=digest(STATE), boot=BOOT.read_text().strip(), install=install['transaction_id'],
                 files=original_data(DATA), assets=state['assets'], frontend=state['frontend'])
    check(digest(LIVE / 'static.zip') == saved['assets']['static_archive']['sha256']
          == saved['frontend']['asset_sha256'], 'restored frontend differs from installation state')
    interactive.USER, interactive.PASSWORD = USER, PASSWORD
    interactive.POOL = POOL['ip_range_start'], POOL['ip_range_end']
    PASSWORD.write_text('Qa7' + secrets.token_hex(20))
    interactive.reinit()

    tx, = (t for t in interactive.transactions() if t['operation'] == 'reinit')
    op, = (o for o in map(read, OPS.glob('*.json')) if o['kind'] == 'reinit')
    check(op['transaction_id'] == tx['transaction_id'] and op['status'] == 'awaiting_confirmation'
          and op['exit_code'] == 0 and not op['cancellable'], 'wrong pending reinit operation')
    durable_save(EVIDENCE, dict(saved, transaction=tx['transaction_id'], operation=op['id'],
                                backup=tx['backup'], rebuilt=original_data(DATA)))


def dhcp(service):
    config = service['config']
    check(service['enable'] and service['iface_name'] == 'br_lan' and config['server_ip_addr'] == SERVER
          and config['network_mask'] == 24 and POOL.items() <= config.items() and not config.get('custom_options'),
          'expected the new DHCP pool and lease without the restored TFTP option')


def rebuilt(saved, tx):
    wan, lan = bridge(SERVER)
    mode = tx['network_takeover']['plan']['mode']
    check(mode['mode'] == 'routed_lan' and mode['wan'] == wan and mode['lan'] == [lan]
          and mode['management'] == {'address': SERVER, 'prefix': 24}
          and (mode['dhcp_start'], mode['dhcp_end']) == (POOL['ip_range_start'], POOL['ip_range_end']),
          'wrong reinit network plan')
    check(original_data(ROOT / tx['install_workspace'] / 'previous-data') == saved['files']
          and original_data(DATA) == saved['rebuilt']
          and all(saved['files'][key] != value for key, value in saved['rebuilt'].items()),
          'expected preserved restored data and a separate stable initialization, lock and database')
    seed = DATA / 'landscape_init.toml'
    init = tomllib.loads(seed.read_text())
    check(seed.stat().st_mode & 0o777 == 0o600 and init['version'] == VERSION and not init.get('dns_redirects')
          and init['config']['auth']['admin_user'] == USER, 'wrong initialization or retained DNS redirects')
    service, = init['dhcpv4_services']
    dhcp(service)
    with closing(sqlite3.connect((DATA / 'landscape_db.sqlite').as_uri() + '?mode=ro', uri=True)) as db:
        rows = db.execute('SELECT ip_range_start, ip_range_end, address_lease_time FROM dhcp_v4_server_configs '
                          "WHERE enable = 1 AND iface_name = 'br_lan'")
        check(rows.fetchall() == [(POOL['ip_range_start'], POOL['ip_range_end'], POOL['address_lease_time'])],
              'wrong rebuilt SQLite DHCP service')
        check(not db.execute('SELECT 1 FROM dns_redirect_rule_configs WHERE name IN (?, ?)',
                             (DOMAIN_A, DOMAIN_B)).fetchone(), 'restored DNS rules survived in SQLite')


def verify(stage, saved):
    identifier = saved['transaction']
    install = read(TX / (saved['install'] + '.json'))
    tx = read(TX / (identifier + '.json'))
    guard = tx['network_takeover']
    pending = TX.parent / guard['pending_state']
    check(install['phase'] == 'committed' and len(interactive.transactions()) == 2
          and tx['transaction_id'] == identifier and tx['operation'] == 'reinit'
          and tx['from_version'] == VERSION and tx['canonical_install_root'] == str(ROOT)
          and guard['boot_id'] == saved['boot'] and (BOOT.read_text().strip() != saved['boot']) == (stage == 'rebooted'),
          'wrong reinit transaction, installation or boot')
    check(protection(tx, VERSION) == saved['backup'], 'reinit protection backup changed')
    if stage == 'pending':
        check(tx['phase'] == 'awaiting_network_confirmation' and digest(STATE) == saved['state'],
              'reinit bypassed confirmation or changed committed state')
        check_confirmation_window(tx, guard['confirmation_deadline'], 600)
        state = read(pending)
        archive = TX.parent / tx['backup']['path']
        content = bootstrap_inputs(archive)['landscape_init.toml']
        expected = json.load(sys.stdin)['export']
        check(not archive.stat().st_mode & 0o077 and export_projection(content.decode()) == expected,
              'protection backup is exposed or differs from the original DNS, DHCP and network export')
        print('PASS: private automatic protection backup matches the source business configuration')
    else:
        check(tx['phase'] == 'committed' and not os.path.lexists(pending), 'reinit did not commit cleanly')
        state = read(STATE)
        if stage == 'confirmed':
            decision, = (o for o in map(read, OPS.glob('*.json')) if o.get('network_transaction') == identifier)
            wait(decision['id'], 'network_confirm', 'succeeded')
            wait(saved['operation'], 'reinit', 'succeeded')
            subprocess.run([*CLI, 'backup', 'verify', '--backup', tx['backup']['backup_id']],
                           check=True, capture_output=True, timeout=120)
        cli('network', 'startup-check')
    check(state['last_transaction_id'] == identifier and state['active_version'] == VERSION
          and state['service']['verified'] and state['assets'] == saved['assets']
          and state['frontend'] == saved['frontend'] and digest(LIVE / 'static.zip') == saved['frontend']['asset_sha256'],
          'wrong deployment or changed restored assets')
    rebuilt(saved, tx)
    assert_bootstrap_wan(install['network_takeover']['plan'], stage)
    print(f'PASS: {stage} reinit {identifier}, rebuilt data, retained backup, WAN and restored assets')


class ReinitApi(Api):
    def call(self, method, path, payload=None):
        # The shared LAN client defaults to the source administrator.
        if path == '/api/auth/login':
            payload = dict(payload, username=USER)
        return super().call(method, path, payload)


def lan(stage, directory, tap):
    deadline = time.monotonic() + 90
    while True:
        try:
            api = ReinitApi(f'https://{SERVER}:6443', directory / PASSWORD.name)
            break
        except OSError:
            check(time.monotonic() < deadline, 'new LAN login endpoint did not become reachable')
            time.sleep(1)
    api.assert_web()
    if stage == 'pending':
        old = dict(username='admin', password=(directory / 'journey-password').read_text().rstrip('\n'))
        request = urllib.request.Request(api.address + '/api/auth/login', json.dumps(old).encode(),
                                         {'Content-Type': 'application/json'})
        try:
            with api.opener.open(request, timeout=15) as response:
                check(json.load(response)['data']['success'] is False, 'restored administrator still accepted')
        except urllib.error.HTTPError as error:
            check(error.code == 401, f'unexpected old login HTTP status {error.code}')
    deadline = time.monotonic() + 45
    while api.call('GET', DHCP + '/status').get('br_lan', {}).get('t') != 'running':
        check(time.monotonic() < deadline, 'DHCP did not reach running')
        time.sleep(1)
    if stage == 'confirmed':
        # Submit this write once. The reboot must preserve it in the new database.
        created = api.call('POST', REDIRECTS, REDIRECT)
        check(created['id'] == REDIRECT['id'], 'new DNS rule was not accepted')
    current = api.snapshot()
    dhcp(current['dhcp'])
    service, = current['export']['dhcpv4_services']
    dhcp(service)
    for rules in (current['redirects'], current['export']['dns_redirects']):
        ids = {r['id'] for r in rules}
        check(ids.isdisjoint((RULE_A, RULE_B)) and (REDIRECT['id'] in ids) == (stage != 'pending'),
              'unexpected DNS redirects after reinit')
    if stage != 'pending':
        assert_dns(SERVER, DOMAIN, ADDRESS)
    check_lease(tap, POOL)
    print(f'PASS: {stage} new LAN administrator, frontend, DNS and DHCP configuration and live lease')


def main(action):
    check(VERSION == '0.28.3', 'JNY-42 requires Landscape 0.28.3')
    if action == 'lan':
        lan(sys.argv[2], Path(sys.argv[3]), sys.argv[4])
        return
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
          and Path('/srv').is_mount(), 'requires disposable QEMU guest and installation disk')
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
        # Keep PTY output, API responses and TOML parser diagnostics out of CI.
        reason = str(error) if isinstance(error, AssertionError) else type(error).__name__
        sys.exit(f'JNY-42 {sys.argv[1]}: {reason}')
