"""Checks specific to the upgraded installation in the shared reinit journey."""

import json
import time
import tomllib

from journey import Api, check


def upgraded_export(records, state, root, help_text, password_file):
    check(any(tx['operation'] == 'switch' and tx['phase'] == 'committed'
              and tx['transaction_id'] == state['last_transaction_id']
              and tx['canonical_install_root'] == str(root) and tx['from_version'] == '0.25.0'
              and tx['target_version'] == '0.25.1' and not tx['no_backup'] and tx['backup']
              for tx in records), 'missing protected upgrade before reinit')
    check(all(flag in help_text for flag in ('--stdout', '--admin-user', '--admin-pass')),
          'expected native config credential flags')
    api = Api('https://127.0.0.1:6443', password_file)
    exported = api.call('GET', '/api/v1/system/config/export')
    config = tomllib.loads(exported['content'])
    check(exported['version'] == config['version'] == '0.25.1', 'wrong version after switch')
    print('PASS: protected switch to 0.25.1, original administrator login and live export')
    return config


def check_native(init, ifaces, wan, lan):
    # The official generator uses Unix milliseconds and samples one timestamp
    # for physical interfaces and DHCP. Legacy LandscapeInit hardcodes zero.
    dhcp, = init['dhcpv4_services']
    firewall, = init['firewalls']
    check(all(i['update_at'] > 1_000_000_000_000 for i in ifaces.values())
          and ifaces[wan]['update_at'] == ifaces[lan]['update_at'] == dhcp['update_at']
          and dhcp['config']['address_lease_time'] == 43200
          and firewall['iface_name'] == wan and firewall['enable'] and not init.get('nats'),
          'expected native 0.25.1 interface timestamps, DHCP lease and WAN services')
    print('PASS: native 0.25.1 initialization timestamps, DHCP lease and WAN services')


def check_live(request, headers, original_password_file):
    old = {'username': 'admin', 'password': original_password_file.read_text().rstrip('\n')}
    request('POST', '/api/auth/login', json.dumps(old), {'Content-Type': 'application/json'}, expected=401)
    deadline = time.monotonic() + 45
    while True:
        status = request('GET', '/api/v1/services/dhcp_v4/status', headers=headers)
        if status.get('br_lan', {}).get('t') == 'running':
            break
        check(time.monotonic() < deadline, 'br_lan DHCP did not reach running')
        time.sleep(1)
    print('PASS: original administrator rejected and br_lan DHCP running')
