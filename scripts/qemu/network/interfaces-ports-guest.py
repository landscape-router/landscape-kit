"""NET-30 networkd ownership and install evidence, observed over spare0."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tomllib

from custom_guest import BASE, ROOT, STATE, TX, read
from journey import check


def profile(name):
    return f'/etc/systemd/network/20-{name}.network'


def check_links(names, selected):
    check(os.environ['SSH_CONNECTION'].split()[2] == '10.0.3.15', 'expected spare0 SSH')
    status = json.loads(subprocess.check_output(['networkctl', '--json=short', 'list']))
    links = {item['Name']: item for item in status['Interfaces']}
    for name, mac in names.items():
        nic = Path('/sys/class/net') / name
        check((nic / 'address').read_text().strip() == mac, f'wrong MAC on {name}')
        link = links[name]
        if name in selected:
            check(link['AdministrativeState'] == 'unmanaged' and not link.get('DHCPv4Client'),
                  f'networkd did not release {name}')
            continue
        source = 'static' if name.startswith('lan') else 'DHCPv4'
        check(not (nic / 'master').exists() and link['NetworkFile'] == profile(name)
              and link['AdministrativeState'] == 'configured'
              and any(addr.get('ConfigState') == 'configured' and addr.get('ConfigSource') == source
                      for addr in link['Addresses']), f'expected networkd {source} on {name}')
    if not selected:
        check(not Path('/etc/systemd/network/00-lkit-unmanaged.network').exists(),
              'unexpected networkd unmanaged rule')


def check_install(stage, selected, lan):
    tx, = (item for item in map(read, TX.glob('*.json')) if item['operation'] == 'install')
    net = tx['network_takeover']
    plan = net['plan']
    mode = plan['mode']
    wan = mode['wan_ipv4'] if lan else mode
    check(wan['address'] == dict(address='10.0.2.15', prefix=24) and wan['gateway'] == '10.0.2.2',
          'wrong inherited WAN address or gateway')
    init = tomllib.loads((ROOT / 'data/landscape_init.toml').read_text())
    if lan:
        check(mode['mode'] == 'routed_lan' and mode['management'] == dict(address='192.168.10.1', prefix=24)
              and len(init['dhcpv4_services']) == 1, 'wrong bridge management or DHCP configuration')
    else:
        check(not init.get('dhcpv4_services'), 'WAN-only install enabled LAN DHCP')

    lease = net['interface_lease']
    snap = lease['snapshot']
    ports = [dict(name=name, mac=selected[name]) for name in sorted(selected)]
    check(sorted(plan['selected_macs'], key=lambda p: p['name']) == ports
          and snap['selection'] == dict(ports=ports, bridge=bool(lan)), 'wrong leased ports or bridge')
    saved = snap['backend']['networkd']['ports']
    check([port['name'] for port in saved] == sorted(selected)
          and all(p['configured'] and p['network_file'] == profile(p['name']) for p in saved),
          'wrong networkd restoration profiles')
    evidence = BASE / 'ports-lease.json'
    if stage == 'pending':
        check(not STATE.exists(), 'install was committed before confirmation')
        evidence.write_text(json.dumps(lease))
    else:
        check(lease == read(evidence) and read(STATE)['last_transaction_id'] == tx['transaction_id'],
              'confirmation changed the lease or committed another transaction')


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file(), 'requires QEMU network guest')
    topology, stage = sys.argv[1:]
    lan = {'wanonly': [], 'multilan': ['lan0', 'lan1']}[topology]
    names = dict(wan0='52:54:00:12:34:01', lan0='52:54:00:12:34:02', spare0='52:54:00:12:34:03')
    if lan:
        names['lan1'] = '52:54:00:12:34:04'
    selected = {}
    if stage in ('pending', 'committed'):
        selected = {name: names[name] for name in ['wan0', *lan]}
    check_links(names, selected)
    if selected:
        check_install(stage, selected, lan)
    print(f'PASS NET-30 {topology} {stage} spare0 SSH and networkd, selected={sorted(selected)}')
