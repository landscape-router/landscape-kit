"""Check an unmodified backup against the NICs of a second disposable guest."""
import json
import os
from pathlib import Path
import subprocess
import sys

from custom_guest import BASE, BOOT, CLI, DAEMON, ROOT, ROUTER, STATE, TX, cli, digest, read, validate_wan
from journey import check

NET = Path('/sys/class/net')
JOURNEY = BASE / 'journey'
IMPORT = BASE / 'import.lkb'
WAN_PROFILE = '1c776a18-1caf-4ac8-8f46-5573fb8db501'


def interfaces():
    return {device.name: (device / 'address').read_text().strip()
            for device in NET.iterdir() if (device / 'device').exists() and (device / 'type').read_text().strip() == '1'}


def source():
    tx = read(TX / (read(STATE)['last_transaction_id'] + '.json'))
    check(tx['operation'] == 'install' and tx['phase'] == 'committed', 'source installation is not committed')
    plan = tx['network_takeover']['plan']
    wan = plan['mode']['wan']
    lan, = plan['mode']['lan']
    nics = interfaces()
    check(nics == {wan: '52:54:00:12:34:01', lan: '52:54:00:12:34:02'}
          == {nic['name']: nic['mac'] for nic in plan['selected_macs']},
          'source physical interfaces differ from the confirmed plan')
    identifier = (JOURNEY / 'backup-id').read_text().strip()
    sha = digest(JOURNEY / 'original.lkb')
    check(digest(TX.parent / 'backups' / (identifier + '.lkb')) == sha, 'source managed backup changed')
    return dict(boot=BOOT.read_text(), wan=wan, lan=lan, nics=nics, backup=identifier, sha256=sha,
                state=digest(STATE), database=(ROOT / 'data/landscape_db.sqlite').stat().st_ino)


def target_network(wan, nics):
    check(interfaces() == nics, 'expected identical interface names and only the LAN MAC replaced')
    check(not any(os.path.lexists(path) for path in (ROOT, STATE, NET / 'br_lan', Path('/etc/systemd/system') / ROUTER))
          and not any(TX.glob('*.json')), 'target must have no installation, transaction, bridge or router unit')
    units = {}
    for service in (DAEMON, 'NetworkManager.service', 'firewalld.service', 'systemd-resolved.service'):
        subprocess.run(['systemctl', 'is-active', '--quiet', service], check=True)
        units[service] = subprocess.check_output(['systemctl', 'show', '-p', 'InvocationID', '-p', 'UnitFileState', service])
    active = subprocess.check_output(['nmcli', '-t', '-f', 'UUID,DEVICE', 'connection', 'show', '--active'], text=True)
    check(f'{WAN_PROFILE}:{wan}' in active.splitlines(), 'target NetworkManager WAN profile is inactive')
    addresses = json.loads(subprocess.check_output(['ip', '-j', '-4', 'address', 'show']))
    routes = json.loads(subprocess.check_output(['ip', '-j', '-4', 'route', 'show']))
    validate_wan(wan, nics[wan], addresses, [route for route in routes if route['dst'] == 'default'])
    # Ignore DHCP lifetimes, which count down while the archive is inspected.
    ipv4 = sorted((dev['ifname'], addr['local'], addr['prefixlen']) for dev in addresses for addr in dev['addr_info'])
    profiles = Path('/etc/NetworkManager/system-connections')
    resolver = Path('/etc/resolv.conf')
    return dict(services=units, profiles={p.name: digest(p) for p in profiles.glob('*.nmconnection')},
                resolver=(resolver.readlink(), digest(resolver)), ipv4=ipv4, routes=routes,
                operations=set((TX.parent / 'run/operations').glob('*.json')))


def reject(saved):
    check(BOOT.read_text() != saved['boot'] and digest(IMPORT) == saved['sha256'],
          'expected a separate boot and a byte-identical copy of the source backup')
    cli('backup', 'verify', '--file', IMPORT)
    lan, wan = saved['lan'], saved['wan']
    nics = saved['nics'] | {lan: '52:54:00:12:34:31'}
    before = target_network(wan, nics)
    result = subprocess.run([*CLI, '--lang', 'en', 'restore', '--file', IMPORT, '--install-dir', ROOT,
                             '--yes', '--accept-network-config'], capture_output=True, timeout=300)
    reason = f"selected interface {lan} changed MAC from {saved['nics'][lan]} to {nics[lan]}"
    # Keep all raw CLI output private, including unexpected failures.
    check(result.returncode == 1 and reason.encode() in result.stderr,
          f'expected the LAN MAC preflight rejection, got exit {result.returncode}')
    check(digest(IMPORT) == saved['sha256'], 'restore modified its input')
    after = target_network(wan, nics)
    for key in before:
        check(after[key] == before[key], f'rejected restore changed target {key}')
    print(f'PASS: restore refused before submission ({reason}), original WAN and host services intact')


def rebooted(saved):
    current = source()
    check(current.pop('boot') != saved.pop('boot'), 'source did not cold boot')
    check(current == saved, 'source installation, database identity, NICs or backup changed')
    cli('backup', 'verify', '--backup', saved['backup'])
    print('PASS: original source disks retained the committed installation, database and verified backup')


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
          and Path('/srv').is_mount(), 'requires the disposable QEMU network guest and its installation disk')
    if sys.argv[1] == 'source':
        json.dump(source(), sys.stdout)
    else:
        {'reject': reject, 'rebooted': rebooted}[sys.argv[1]](json.load(sys.stdin))
