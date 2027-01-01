"""Disposable KVM experiment. The recovery path consumes only the host snapshot."""
import json
import os
from pathlib import Path
import subprocess
import sys
import time

from journey import Api, VERSION, check

ROUTER = 'landscape-router.service'
RESOLVER = Path('/etc/resolv.conf')
BOOT = Path('/proc/sys/kernel/random/boot_id')
BASELINE = Path('/run/host-probe.json')
LAN_ADDRESSES = {'192.0.2.1/24', '2001:db8:1::1/64'}


def report(stage, value):
    # The serial console survives loss of both networks. Never dump config or credentials.
    with open('/dev/ttyS0', 'w') as serial:
        print('HOST-PROBE', stage, json.dumps(value, sort_keys=True), file=serial)


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True, timeout=45).stdout.strip()


def ip(*args):
    return json.loads(run('ip', '-j', *args))


def units(names):
    return {name: run('systemctl', 'show', name, '-p', 'ActiveState', '-p', 'UnitFileState',
                      '--value').splitlines() for name in names}


def physical_clsact():
    # Inspect only the two physical ports of this disposable VM.
    result = {}
    for link in ip('link', 'show'):
        name = link['ifname']
        if not (Path('/sys/class/net') / name / 'device').exists():
            continue
        qdiscs = json.loads(run('tc', '-j', 'qdisc', 'show', 'dev', name))
        if any(q['kind'] == 'clsact' for q in qdiscs):
            result[name] = dict(index=link['ifindex'])
            for direction in ('ingress', 'egress'):
                result[name][direction] = json.loads(run('tc', '-j', 'filter', 'show', 'dev', name, direction))
    return result


def restore_clsact(original, running):
    # An empty clsact can survive graceful shutdown. A crash can leave filters too.
    current = physical_clsact()
    report('TC_BEFORE_CLEANUP', current)
    for name, state in current.items():
        check(BOOT.read_text() == original['boot'], 'boot changed before tc cleanup')
        prior = running.get(name)
        check(prior and prior['index'] == state['index'] == original['network']['physical'].get(name),
              'cannot attribute clsact')
        for direction in ('ingress', 'egress'):
            for entry in state[direction]:
                check(entry.get('kind') == 'bpf' and entry in prior[direction], 'unexpected tc filter')
    for name in current:
        run('tc', 'qdisc', 'del', 'dev', name, 'clsact')
    check(not physical_clsact(), 'residual clsact on physical port')


def snapshot():
    links = ip('-d', 'link', 'show')
    physical = {d['ifname']: d['ifindex'] for d in links
                if (Path('/sys/class/net') / d['ifname'] / 'device').exists()}
    members = {d['ifname']: d.get('master') for d in links if d['ifname'] != 'lo'}
    bridges = {d['ifname']: d['ifindex'] for d in links if d.get('linkinfo', {}).get('info_kind') == 'bridge'}
    addresses = {d['ifname']: sorted(f"{a['local']}/{a['prefixlen']}" for a in d['addr_info']
                                     if a['scope'] == 'global') for d in ip('addr', 'show') if d['ifname'] != 'lo'}
    routes = sorted([r['dst'], r.get('dev', ''), r.get('gateway', ''), r.get('metric', 0)]
                    for r in ip('-4', 'route', 'show', 'table', 'main'))
    return dict(physical=physical, members=members, bridges=bridges, addresses=addresses, routes=routes)


def active_profiles():
    return sorted(row for row in run('nmcli', '-t', '-f', 'UUID,DEVICE', 'connection', 'show',
                                    '--active').splitlines() if not row.endswith(':lo'))


def networkd_files():
    links = json.loads(run('networkctl', '--json=short', 'list'))['Interfaces']
    return {link['Name']: link['NetworkFile'] for link in links
            if link.get('AdministrativeState') == 'configured' and link.get('NetworkFile')}


def baseline():
    manager = 'NetworkManager.service' if Path('/usr/bin/nmcli').exists() else 'systemd-networkd.service'
    services = [manager, 'systemd-resolved.service', 'firewalld.service']
    if manager == 'systemd-networkd.service':
        services += sorted(p.name for p in Path('/usr/lib/systemd/system').glob('systemd-networkd*.socket'))
    active = [name for name in services if run('systemctl', 'show', name, '-p', 'ActiveState', '--value') == 'active']
    check(set(services[:3]) <= set(active), 'missing active host services')
    network = snapshot()
    check(not physical_clsact(), 'requires physical NICs without clsact')
    check(not network['bridges'] and len(network['members']) == 2, 'expected two standalone interfaces')
    check(network['physical'].keys() == network['members'].keys(), 'expected two physical ports')
    check(any(LAN_ADDRESSES <= set(addrs) for addrs in network['addresses'].values()), 'missing LAN baseline')
    check(any(r[0] == 'default' and r[2] == '10.0.2.2' for r in network['routes']), 'missing WAN gateway')
    original = dict(boot=BOOT.read_text(), network=network, resolver=os.readlink(RESOLVER),
                    units=units(services), active=active, manager=manager,
                    profiles=active_profiles() if manager == 'NetworkManager.service' else [],
                    files=networkd_files() if manager == 'systemd-networkd.service' else {})
    if manager == 'systemd-networkd.service':
        check(set(original['files']) == set(network['members']), 'networkd must own both NICs')
    else:
        check(len(original['profiles']) == 2, 'expected two active NM profiles')
    BASELINE.write_text(json.dumps(original))
    report('BASELINE', original)
    return original


def matches(original):
    current = snapshot()
    before = original['network']
    # Dynamic IPv6 router advertisements on the WAN can rotate across manager restarts.
    # Compare all IPv4 addresses and the explicit LAN IPv6 address, and retain the full samples.
    def stable(addrs):
        return {dev: [a for a in values if ':' not in a or a.startswith('2001:db8:')]
                for dev, values in addrs.items()}

    return (BOOT.read_text() == original['boot'] and RESOLVER.is_symlink()
            and os.readlink(RESOLVER) == original['resolver']
            and stable(current['addresses']) == stable(before['addresses'])
            and all(current[k] == before[k] for k in ('physical', 'bridges', 'members', 'routes'))
            and units(original['units']) == original['units']
            and (not original['files'] or networkd_files() == original['files'])
            and (not original['profiles'] or active_profiles() == original['profiles']))


def settled(original, seconds):
    deadline = time.monotonic() + seconds
    consecutive = 0
    while time.monotonic() < deadline:
        consecutive = consecutive + 1 if matches(original) else 0
        if consecutive >= 3:
            return True
        time.sleep(1)
    return False


def restore(original, running, running_tc):
    # First try restoring only the resolver and original services. Do not touch links here.
    check(BOOT.read_text() == original['boot'], 'boot changed before recovery')
    RESOLVER.unlink(missing_ok=True)
    RESOLVER.symlink_to(original['resolver'])
    run('systemctl', 'unmask', '--runtime', *original['units'])
    run('systemctl', 'start', *original['active'])
    network_matched = settled(original, 25)
    residual_tc = physical_clsact()
    automatic = network_matched and not residual_tc
    current = snapshot()
    report('SERVICES_ONLY', dict(matched=automatic, network_matched=network_matched,
                                 network=current, clsact=residual_tc))
    if not network_matched:
        check(BOOT.read_text() == original['boot'], 'boot changed before cleanup')
        # This experiment has one producer and two isolated NICs. A link delta alone
        # would not establish ownership on a shared production host.
        for name, index in current['bridges'].items():
            check(name not in original['network']['members'] and running['bridges'].get(name) == index,
                  'cannot attribute residual bridge')
            run('ip', 'link', 'delete', 'dev', name, 'type', 'bridge')
        run('systemctl', 'restart', original['manager'])
        for row in original['profiles']:
            uuid, device = row.split(':')
            run('nmcli', 'connection', 'up', 'uuid', uuid, 'ifname', device)
        recovered = settled(original, 45)
        report('AFTER_CLEANUP', snapshot())
        check(recovered, 'network differs after cleanup')
    # Give the runner a bounded window to test a new connection before changing TC.
    report('WAN_CHECK', {})
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline and not Path('/run/host-probe-wan').exists():
        time.sleep(0.25)
    report('WAN_BEFORE_TC', dict(connected=Path('/run/host-probe-wan').exists()))
    restore_clsact(original, running_tc)
    report('HOST_STATE_MATCHED', dict(services_only=automatic, boot=original['boot'].strip()))


def probe(action):
    # Suppress automatic restart so the kernel state after SIGKILL stays observable.
    dropin = Path('/run/systemd/system') / (ROUTER + '.d')
    dropin.mkdir()
    (dropin / 'probe.conf').write_text('[Service]\nRestart=no\n')
    run('systemctl', 'daemon-reload')
    run('systemctl', 'unset-environment', 'LANDSCAPE_LOG_TERMINAL')
    original = baseline()
    run('systemctl', 'mask', '--runtime', '--now', *original['units'])
    for name in original['units']:
        check(run('systemctl', 'show', name, '-p', 'ActiveState', '--value') == 'inactive',
              f'{name} still active')
    RESOLVER.unlink(missing_ok=True)
    RESOLVER.write_text('nameserver 10.0.2.3\n')
    inherited = snapshot()
    report('INHERITED', inherited)
    check(any(LAN_ADDRESSES <= set(values) for values in inherited['addresses'].values()),
          'manager removed LAN addresses before startup')
    run('systemctl', 'start', ROUTER)
    deadline = time.monotonic() + 100
    while time.monotonic() < deadline:
        if Path('/sys/class/net/br_lan/bridge').exists():
            try:
                Api('https://127.0.0.1:6443', Path('/var/lib/lkit-qemu/password')).assert_web()
                break
            except OSError:
                pass
        time.sleep(1)
    else:
        raise AssertionError('router did not expose bridge and web service')
    running = snapshot()
    check(list(running['members'].values()).count('br_lan') == 1, 'missing LAN member')
    check('192.168.10.1/24' in running['addresses']['br_lan'], 'missing management address')
    report('RUNNING', running)
    running_tc = physical_clsact()
    report('TC_RUNNING', running_tc)
    deadline = time.monotonic() + 80
    while not Path('/run/host-probe-stop').exists():
        check(time.monotonic() < deadline, 'no external LAN acknowledgement')
        time.sleep(0.25)
    if action == 'stop':
        run('systemctl', 'stop', ROUTER)
        check(run('systemctl', 'show', ROUTER, '-p', 'Result', '--value') == 'success', 'unclean stop')
    else:
        run('systemctl', 'kill', '--signal=SIGKILL', ROUTER)
        for _ in range(100):
            if run('systemctl', 'show', ROUTER, '-p', 'ActiveState', '--value') == 'failed':
                break
            time.sleep(0.1)
        check(run('systemctl', 'show', ROUTER, '-p', 'ExecMainStatus', '--value') == '9', 'expected SIGKILL')
    check(run('systemctl', 'show', ROUTER, '-p', 'MainPID', '--value') == '0', 'router still running')
    report('STOPPED', dict(action=action, network=snapshot()))
    report('TC_STOPPED', physical_clsact())
    restore(json.loads(BASELINE.read_text()), running, running_tc)


if __name__ == '__main__':
    action = sys.argv[1]
    if action == 'login':
        Api('https://192.168.10.1:6443', Path(sys.argv[2])).assert_web()
        print(f'PASS: Landscape {VERSION} external LAN login and frontend')
    else:
        check(os.geteuid() == 0 and Path('/etc/lkit-qemu-network').is_file()
              and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
              and Path('/srv').is_mount() and Path('/srv').stat().st_dev == Path('/dev/vdb').stat().st_rdev,
              'requires the disposable two-disk QEMU guest')
        if action == 'verify':
            check(matches(json.loads(BASELINE.read_text())), 'network changed on WAN reconnect')
            check(not physical_clsact(), 'clsact returned on WAN reconnect')
            check(run('systemctl', 'show', ROUTER, '-p', 'MainPID', '--value') == '0', 'router restarted')
        else:
            check(action in ('stop', 'kill'), 'unknown termination mode')
            try:
                probe(action)
            except subprocess.CalledProcessError as error:
                report('FAILED', dict(command=error.cmd[0], status=error.returncode, stderr=error.stderr[:300]))
                raise
            except Exception as error:
                report('FAILED', str(error) if isinstance(error, AssertionError) else type(error).__name__)
                raise
