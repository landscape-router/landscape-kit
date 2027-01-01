"""JNY-44. Uninstall a confirmed clone and install the official release on the same disks."""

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

from compat_15 import dhcp_pool, interfaces, transactions
from compat_16 import DATA, DHCP, REDIRECTS, SERVER
from compat_17 import INDEX, business_digest, verify_backup
from compat_18 import BACKUPS, protection
from compat_25 import check_lease
from compat_30 import bridge
from custom_guest import (BASE, BINARY, BOOT, CLI, DAEMON, LIVE, ROOT, ROUTER, STATE, TX,
                          api, cli, digest, read, running, validate_commit, validate_wan)
from initial_timeout import install, output, services
from journey import (Api, DOMAIN_A, DOMAIN_B, PIN, RULE_A, RULE_B, VERSION, assert_dns, check,
                     check_confirmation_window, durable_save, rule)
from redeploy_guest import DB, database, uninstalled
from socket_guest import JOURNEY, OPS, wait

EVIDENCE = JOURNEY / 'compat-44.json'
PASSWORD = BASE / 'compat-44-password'
IMPORT = BASE / 'import.lkb'
DEFAULT = {'ip_range_start': '192.168.10.100', 'ip_range_end': '192.168.10.255'}
DEFAULT_RANGE = (DEFAULT['ip_range_start'], DEFAULT['ip_range_end'])
POOL = {'ip_range_start': '192.168.10.170', 'ip_range_end': '192.168.10.190',
        'address_lease_time': 600}
DOMAIN, ADDRESS = 'fresh44.lkit.test', '198.51.100.44'
RULE = rule('afebf7b9-625f-4e58-8241-77ea40226444', DOMAIN, ADDRESS)


def signal_host(message):
    with open('/dev/ttyS0', 'wb', buffering=0) as serial:
        serial.write(f'\nJNY-44 {message}\n'.encode())


def uninstall(source_sha):
    state = read(STATE)
    check(VERSION == '0.28.3' and state['active_version'] == VERSION
          and state['canonical_install_root'] == str(ROOT) and state['frontend']['origin'] == 'backup'
          and digest(IMPORT) == source_sha and not any(BACKUPS.glob('*.lkb')),
          'expected the confirmed external backup on the target')
    database(ROOT)
    exported = api().call('GET', '/api/v1/system/config/export')
    original = {'version': VERSION, BINARY: PIN['webserver_sha256'], INDEX: digest(LIVE / INDEX),
                'business': business_digest(exported['content'], VERSION)}
    boot = BOOT.read_text()
    result = subprocess.run([*CLI, 'uninstall', '--yes'], capture_output=True, timeout=300)
    check(result.returncode == 0, f'uninstall exited with {result.returncode}')
    uninstalled()
    check(not os.path.lexists(DATA), 'default uninstall retained the data directory')
    tx, = transactions()
    check(tx['operation'] == 'uninstall' and tx['phase'] == 'committed' and not tx['uninstall_keep_data']
          and tx['canonical_install_root'] == str(ROOT) and tx['from_version'] == VERSION,
          'wrong default uninstall transaction')
    ref = protection(tx, VERSION)
    check(ref['backup_id'].encode() in result.stdout and not (TX.parent / ref['path']).stat().st_mode & 0o077,
          'missing protection ID or unsafe archive permissions')
    verify_backup(ref, original)
    signal_host('PASS default uninstall removed data and registration, retained masked services, verified protection')
    return dict(boot=boot, bootstrap=state['last_transaction_id'], uninstall=tx['transaction_id'],
                backup=ref, source=source_sha)


def reinstall(source_sha):
    saved = uninstall(source_sha)
    # The user has to supply connectivity after uninstall. Only provision the
    # disposable guest's user-mode uplink and DNS, leaving the LAN to Landscape.
    wan, lan = interfaces()
    output('ip', 'link', 'set', wan, 'up')
    output('ip', 'addr', 'replace', '10.0.2.15/24', 'dev', wan)
    output('ip', 'route', 'replace', 'default', 'via', '10.0.2.2', 'dev', wan)
    resolver = Path('/etc/resolv.conf')
    resolver.unlink(missing_ok=True)
    resolver.write_text('nameserver 10.0.2.3\n')
    resolver.chmod(0o644)
    output('getent', 'ahostsv4', 'api.github.com')
    signal_host('PASS guest WAN and DNS ready for official install')
    PASSWORD.write_text('Qa7' + secrets.token_hex(20))
    install(wan, lan, PASSWORD)

    tx, = (item for item in transactions() if item['operation'] == 'install')
    identifier = tx['transaction_id']
    guard = tx['network_takeover']
    op, = (item for item in map(read, OPS.glob('*.json')) if item['kind'] == 'install')
    check(identifier not in (saved['bootstrap'], saved['uninstall']) and op['transaction_id'] == identifier
          and op['install_root'] == str(ROOT) and op['install']['network'] == guard['plan']
          and op['install']['target'] == VERSION and not op.get('bootstrap')
          and op['status'] == 'awaiting_confirmation' and op['exit_code'] == 0,
          'expected a distinct first-install operation with the selected network')
    check_confirmation_window(tx, guard['confirmation_deadline'], 600)
    durable_save(EVIDENCE, dict(saved, transaction=identifier, operation=op['id'],
                                deadline=guard['confirmation_deadline'], init=digest(DATA / 'landscape_init.toml')))
    signal_host('PENDING')


def check_database(fresh):
    seed = tomllib.loads((DATA / 'landscape_init.toml').read_text())
    check(seed['version'] == VERSION and dhcp_pool(seed) == DEFAULT_RANGE
          and not any(r['name'] in (DOMAIN_A, DOMAIN_B, DOMAIN) for r in seed.get('dns_redirects', []))
          and (DATA / 'landscape_init.lock').is_file(), 'wrong first-install configuration')
    with closing(sqlite3.connect(DB.as_uri() + '?mode=ro', uri=True)) as db:
        check(db.execute('PRAGMA quick_check').fetchall() == [('ok',)], 'invalid new SQLite database')
        rows = db.execute('SELECT name, enable, result_info FROM dns_redirect_rule_configs '
                          'WHERE name IN (?, ?, ?)', (DOMAIN_A, DOMAIN_B, DOMAIN))
        check([(name, enabled, json.loads(value)) for name, enabled, value in rows]
              == ([] if fresh else [(DOMAIN, 1, [ADDRESS])]), 'wrong SQLite redirects')
        db.row_factory = sqlite3.Row
        pool, = db.execute('SELECT ip_range_start, ip_range_end, address_lease_time, custom_options '
                           "FROM dhcp_v4_server_configs WHERE iface_name = 'br_lan' AND enable = 1")
        expected = DEFAULT if fresh else POOL
        options = pool['custom_options']
        check(expected.items() <= dict(pool).items() and (options is None or not json.loads(options)),
              'wrong SQLite DHCP configuration or residual options')


def check_wan(wan, stage):
    mac = (Path('/sys/class/net') / wan / 'address').read_text().strip()
    deadline = time.monotonic() + 45
    while True:
        addresses = json.loads(output('ip', '-j', '-4', 'addr', 'show', 'dev', wan))
        routes = json.loads(output('ip', '-j', '-4', 'route', 'show', 'default'))
        # Only allow startup time on the new boot, and only for missing state.
        if (stage != 'rebooted' or time.monotonic() >= deadline
                or (any(dev['addr_info'] for dev in addresses) and routes)):
            validate_wan(wan, mac, addresses, routes)
            return
        time.sleep(1)


def guest(stage):
    saved = read(EVIDENCE)
    tx = read(TX / (saved['transaction'] + '.json'))
    guard = tx['network_takeover']
    mode = guard['plan']['mode']
    wan, lan = bridge(SERVER)
    check(tx['operation'] == 'install' and tx.get('from_version') is None
          and tx['target_version'] == VERSION and tx['canonical_install_root'] == str(ROOT)
          and guard['boot_id'] == saved['boot'].strip() and guard['confirmation_deadline'] == saved['deadline']
          and mode['mode'] == 'routed_lan' and mode['wan'] == wan and mode['lan'] == [lan]
          and mode['management'] == {'address': SERVER, 'prefix': 24}
          and (mode['dhcp_start'], mode['dhcp_end']) == DEFAULT_RANGE
          and mode['wan_ipv4'] == {'mode': 'static', 'address': {'address': '10.0.2.15', 'prefix': 24},
                                   'gateway': '10.0.2.2'}, 'wrong fresh installation or network plan')
    pending = TX.parent / guard['pending_state']
    if stage == 'pending':
        check(tx['phase'] == 'awaiting_network_confirmation' and BOOT.read_text() == saved['boot']
              and not os.path.lexists(STATE), 'unexpected boot or premature install commit')
        state = read(pending)
    else:
        state = read(STATE)
        validate_commit(saved, tx, state, BOOT.read_text(), stage)
        check(not os.path.lexists(pending), 'pending state survived confirmation')
        if stage == 'confirmed':
            wait(saved['operation'], 'install', 'succeeded')
        cli('network', 'startup-check')
    check(state['active_version'] == VERSION and state['canonical_install_root'] == str(ROOT)
          and state['last_transaction_id'] == saved['transaction'] and state['service']['verified']
          and state['frontend']['origin'] == 'official' and digest(LIVE / 'static.zip') == PIN['static_sha256']
          and LIVE.resolve(strict=True) == ROOT / 'releases' / VERSION
          and digest(DATA / 'landscape_init.toml') == saved['init'], 'wrong official deployment or initialization')
    running(PIN['webserver_sha256'])
    for service in (DAEMON, ROUTER):
        for query in ('is-active', 'is-enabled'):
            subprocess.run(['systemctl', query, '--quiet', service], check=True, timeout=15)
    services(True)
    check_wan(wan, stage)
    check_database(stage == 'pending')
    receipt = read(TX / (saved['uninstall'] + '.json'))
    check(protection(receipt, VERSION) == saved['backup'] and digest(IMPORT) == saved['source'],
          'uninstall backup or original import changed')
    if stage == 'rebooted':
        cli('backup', 'verify', '--backup', saved['backup']['backup_id'])
        cli('backup', 'verify', '--file', IMPORT)
    print(f'PASS: {stage} official install, new SQLite, WAN/LAN and both backups')


def lan(stage, root, tap):
    password = root / PASSWORD.name
    check(password.read_text().strip() != (root / 'journey-password').read_text().strip(),
          'expected a different administrator password')
    deadline = time.monotonic() + 60
    while True:
        try:
            client = Api(f'https://{SERVER}:6443', password)
            break
        except OSError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(1)
    client.assert_web()
    if stage == 'confirmed':
        # Preserve the live revision. Never replay writes across a DHCP restart.
        client.call('POST', REDIRECTS, RULE)
        dhcp = client.call('GET', DHCP + '/br_lan')
        dhcp['config'].update(POOL)
        client.call('PUT', DHCP, dhcp)
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        try:
            if client.call('GET', DHCP + '/status').get('br_lan', {}).get('t') == 'running':
                current = client.snapshot()
                break
        except OSError:
            pass
        time.sleep(1)
    else:
        raise AssertionError('LAN or DHCP failed to become ready')
    fresh = stage == 'pending'
    exported = current['export']
    for rules in (current['redirects'], exported['dns_redirects']):
        check(not any(r['id'] in (RULE_A, RULE_B) or r['name'] in (DOMAIN_A, DOMAIN_B) for r in rules),
              'source DNS rules survived fresh installation')
        matches = [r for r in rules if r['id'] == RULE['id'] or r['name'] == DOMAIN]
        check(not matches if fresh else len(matches) == 1 and RULE.items() <= matches[0].items(),
              'unexpected fresh DNS rule')
    service, = exported['dhcpv4_services']
    for item in (current['dhcp'], service):
        config = item['config']
        check(item['enable'] and item['iface_name'] == 'br_lan' and not config.get('custom_options')
              and (DEFAULT if fresh else POOL).items() <= config.items(), 'unexpected DHCP settings')
    check(service['config']['address_lease_time'] == current['dhcp']['config']['address_lease_time'],
          'DHCP API and exported lease differ')
    if not fresh:
        assert_dns(SERVER, DOMAIN, ADDRESS)
    check_lease(tap, current['dhcp']['config'])
    print(f'PASS: {stage} new administrator, LAN frontend, API and exported DNS/DHCP settings')


if __name__ == '__main__':
    action = sys.argv[1]
    if action == 'lan':
        lan(sys.argv[2], Path(sys.argv[3]), sys.argv[4])
    else:
        check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
              and Path('/srv').is_mount(), 'requires disposable QEMU guest with its installation disk')
        os.umask(0o077)
        if action == 'run':
            try:
                reinstall(sys.argv[2])
            except Exception as error:
                reason = str(error) if isinstance(error, AssertionError) else type(error).__name__
                signal_host(f'FAILED {reason}')
                sys.exit(1)
        else:
            guest(action)
