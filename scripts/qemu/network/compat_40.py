"""JNY-40. Retry a failed bootstrap on the live, untouched rollback target."""

import json
import os
from pathlib import Path
import subprocess
import sys

from compat_15 import interfaces
from compat_35 import finished
from compat_36 import ARCHIVE, EXPECTED, bridge, confirm_retry, disks, pending_retry
from custom_guest import (BASE, BOOT, DAEMON, LIVE, ROOT, ROUTER, STATE, TX, assert_bootstrap_wan,
                          cli, digest, read, running)
from initial_timeout import PROFILE, output, services
from journey import PIN, VERSION, check, durable_save
from socket_guest import JOURNEY, OPS

FIRST = BASE / 'compat-40.json'
RETRY = BASE / 'compat-40-retry.json'
RESULT = JOURNEY / 'bootstrap.exit'


def original_target(saved, stage):
    target = saved['disks']
    boot = BOOT.read_text().strip()
    check(boot == saved['network']['boot'] and disks() == target and digest(ARCHIVE) == saved['sha']
          and target['system'] != target['installation'], 'boot, disks or original archive changed')
    failed = read(OPS / (saved['operation'] + '.json'))
    check(failed['id'] == saved['operation'] and failed['kind'] == 'bootstrap'
          and failed['transaction_id'] == saved['transaction'] and failed['status'] == 'failed'
          and failed['exit_code'] == 5 and digest(TX / (saved['transaction'] + '.json')) == saved['receipt']
          and not any(op.get('network_transaction') == saved['transaction'] for op in map(read, OPS.glob('*.json'))),
          'failed bootstrap or automatic rollback changed')
    print(f"PASS: {stage} boot={boot} disks={target} original rollback={saved['transaction']}")


def network(saved, stage):
    original = saved['network']
    wan, lan = interfaces()
    check((wan, lan) == (original['wan'], original['lan']), 'physical NIC identity changed')
    index, members, ipv4 = bridge()
    routes = json.loads(output('ip', '-j', '-4', 'route', 'show'))
    defaults = sorted((r for r in routes if r['dst'] == 'default'), key=lambda r: r.get('metric', 0))
    # Ask the kernel which path it would use, without sending a packet.
    chosen, = json.loads(output('ip', '-j', '-4', 'route', 'get', '198.51.100.1'))
    connected = [(r.get('dev'), r.get('gateway')) for r in routes if r['dst'] == '192.168.10.0/24']
    addresses = json.loads(output('ip', '-j', '-4', 'addr', 'show'))
    physical = [(dev['ifname'], addr['local'], addr['prefixlen']) for dev in addresses
                for addr in dev['addr_info'] if dev['ifname'] in (wan, lan) or addr['local'] == '10.0.2.15']
    print(f'{stage} physical={physical} defaults={defaults} chosen={chosen} br_lan ifindex={index} '
          f'members={members} IPv4={ipv4} LAN routes={connected}', flush=True)
    check(original['addresses'] == ['10.0.2.15/24'] and physical == [(wan, '10.0.2.15', 24)]
          and original['defaults'] == [[wan, '10.0.2.2']] and defaults
          and all(r.get('dev') == wan and r.get('gateway') == '10.0.2.2' for r in [*defaults, chosen])
          and chosen.get('prefsrc') == '10.0.2.15', 'unexpected WAN address or default route')
    def original_dhcp(route):
        return (route.get('protocol') == 'dhcp' and route.get('prefsrc') == '10.0.2.15'
                and route.get('metric', 0) == original['dhcp_metric'])

    if stage == 'before':
        check(len(defaults) == 1 and original_dhcp(defaults[0]),
              'rollback did not restore the original DHCP default route')
        # If the fault left the untracked address behind, exercise exactly that
        # state. A clean rollback must also reach the retry without intervention.
        check(index == saved['remaining'] and members in ([], [lan])
              and ipv4 == (EXPECTED if saved['residue'] else []), 'bridge changed before retry')
    else:
        # The host DHCP lease can outlive NetworkManager on the same boot.
        # It must never compete with the restored static default.
        primary, *fallback = defaults
        check(primary.get('protocol') != 'dhcp' and len(fallback) <= 1
              and all(original_dhcp(r) and r.get('metric', 0) > primary.get('metric', 0) for r in fallback),
              'expected the static WAN route ahead of any retained DHCP route')
        check(index and members == [lan] and ipv4 == EXPECTED, 'retry has an incorrect management bridge')
    check(connected == ([('br_lan', None)] if ipv4 else []), 'unexpected LAN prefix route')
    services(stage != 'before')


def before(saved):
    check(not os.path.lexists(RESULT) and not RETRY.exists() and len(list(TX.glob('*.json'))) == 1,
          'stale retry or bootstrap CLI result')
    network(saved, 'before')


def deployment(saved, tx, state, stage):
    guard = tx['network_takeover']
    bridge_absent = saved['remaining'] is None
    check(len(list(TX.glob('*.json'))) == 2 and tx.get('from_version') is None
          and guard['boot_id'] == saved['network']['boot']
          and guard['management_bridge_was_absent'] is bridge_absent,
          'unexpected retry count, boot or bridge ownership')
    if not bridge_absent:
        check(guard.get('backup_bridge') is None, 'retry claimed a pre-existing management bridge')
    else:
        tracked = guard['backup_bridge']
        check(tracked['index'] == bridge()[0] and tracked['members'] == [saved['network']['lan']]
              and tracked['address'] == {'address': '192.168.10.1', 'prefix': 24},
              'retry did not track its newly created management bridge')
    check(any(c['uuid'] == PROFILE and c['interface'] == saved['network']['wan'] and c['ipv4'] and c['gateway4']
              for c in guard['network_manager']), 'missing original WAN profile in retry snapshot')
    check(ROOT.stat().st_dev == saved['disks']['installation'] and state['canonical_install_root'] == str(ROOT)
          and state['service']['verified'] and state['frontend']['origin'] == 'backup'
          and state['last_transaction_id'] == tx['transaction_id'] and state['active_version'] == VERSION
          and LIVE.resolve(strict=True) == ROOT / 'releases' / VERSION, 'incorrect retry deployment')
    network(saved, stage)


def confirm(saved):
    check(RESULT.read_text().strip() == '0', 'retry CLI failed')
    op, tx = pending_retry(saved, bridge_absent=saved['remaining'] is None)
    guard = tx['network_takeover']
    deployment(saved, tx, read(TX.parent / guard['pending_state']), 'pending')
    durable_save(RETRY, dict(operation=op['id'], transaction=tx['transaction_id'],
                             deadline=guard['confirmation_deadline']))
    confirm_retry(saved, op)


def confirmed(saved):
    retry = read(RETRY)
    tx = finished(retry, rollback=False)
    cli('network', 'startup-check')
    for service in (DAEMON, ROUTER):
        for query in ('is-active', 'is-enabled'):
            subprocess.run(['systemctl', query, '--quiet', service], check=True, timeout=15)
    running(PIN['webserver_sha256'])
    assert_bootstrap_wan(tx['network_takeover']['plan'], 'confirmed')
    deployment(saved, tx, read(STATE), 'confirmed')
    print(f"PASS: same-boot retry {retry['operation']} committed installation {retry['transaction']}")


if __name__ == '__main__':
    action = sys.argv[1]
    if action == 'lease':
        from compat_25 import check_lease
        check_lease(sys.argv[2], read(Path(sys.argv[3]))['dhcp']['config'])
    else:
        check(os.geteuid() == 0 and Path('/etc/lkit-qemu-network').is_file()
              and Path('/etc/hostname').read_text().strip() == 'lkit-qemu' and Path('/srv').is_mount(),
              'requires a disposable QEMU router with an installation disk')
        first = read(FIRST)
        original_target(first, action)
        {'before': before, 'confirm': confirm, 'confirmed': confirmed}[action](first)
