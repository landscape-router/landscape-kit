"""FLR-44. Rescue an unconfirmed installation from inside the disposable guest."""
import os
from pathlib import Path
import subprocess
import sys
import time

from compat_15 import transactions
from custom_guest import BASE, BOOT, CLI, ROUTER, STATE, TX, read
from host_probe import active_profiles, physical_clsact
from initial_timeout import original_network, output
from journey import VERSION, check, durable_save, timestamp
from socket_guest import OPS

EVIDENCE = BASE / 'flare-crash.json'


def signal_host(message):
    with open('/dev/ttyS0', 'w') as console:
        print('FLR-44', message, file=console)


def router_property(name):
    return output('systemctl', 'show', ROUTER, '-p', name, '--value')


def wan_filters(wan):
    tc = physical_clsact()[wan]
    result = {}
    for direction in ('ingress', 'egress'):
        ids = [f['options']['prog']['id'] for f in tc[direction]
               if f['kind'] == 'bpf' and 'options' in f]
        check(ids, f'missing WAN {direction} BPF program')
        result[direction] = sorted(ids)
    return result


def baseline():
    check(not transactions() and not physical_clsact(), 'expected clean guest before takeover')
    durable_save(EVIDENCE, dict(network=original_network(), profiles=active_profiles()))


def crash():
    before = read(EVIDENCE)
    tx, = transactions()
    check(tx['operation'] == 'install' and tx['phase'] == 'awaiting_network_confirmation'
          and tx['target_version'] == VERSION and tx['network_takeover']['boot_id'] == before['network']['boot'],
          'expected pending install of the pinned release')
    # Suppress automatic restart for this boot only, so the failed state persists.
    dropin = Path('/run/systemd/system') / (ROUTER + '.d')
    dropin.mkdir(exist_ok=True)
    (dropin / 'zz-flare-crash.conf').write_text('[Service]\nRestart=no\n')
    output('systemctl', 'daemon-reload')
    check(router_property('Restart') == 'no' and router_property('ActiveState') == 'active',
          'expected a running router without automatic restart')
    wan = before['network']['wan']
    filters = wan_filters(wan)
    output('systemctl', 'kill', '--signal=SIGKILL', ROUTER)
    for _ in range(100):
        if router_property('ActiveState') == 'failed':
            break
        time.sleep(0.1)
    check(router_property('ActiveState') == 'failed' and router_property('ExecMainStatus') == '9'
          and router_property('MainPID') == '0' and wan_filters(wan) == filters,
          'expected SIGKILL with unchanged WAN TC programs')
    before.update(transaction=tx['transaction_id'], deadline=tx['network_takeover']['confirmation_deadline'],
                  filters=filters)
    durable_save(EVIDENCE, before)
    print(f'PASS: SIGKILL left WAN TC program IDs {filters}')


def rescue():
    before = read(EVIDENCE)
    identifier = before['transaction']
    path = TX / f'{identifier}.json'
    check(BOOT.read_text().strip() == before['network']['boot'] and router_property('MainPID') == '0'
          and wan_filters(before['network']['wan']) == before['filters']
          and read(path)['phase'] == 'awaiting_network_confirmation', 'lost crash state before rescue')
    signal_host(f'Flare SSH reached pending install {identifier} with WAN TC intact')
    subprocess.run([*CLI, 'network', 'rollback', '--transaction', identifier],
                   check=True, timeout=210, capture_output=True)
    tx = read(path)
    op, = (item for item in map(read, OPS.glob('*.json')) if item['kind'] == 'network_rollback'
           and item.get('network_transaction') == identifier)
    check(tx['phase'] == 'rolled_back' and timestamp(tx['updated_at']) < timestamp(before['deadline'])
          and op['status'] == 'succeeded' and op['exit_code'] == 0,
          'missing successful explicit rollback before expiry')
    signal_host(f"REBOOT after successful rollback {op['id']}")
    output('systemctl', 'reboot')


def verify():
    before = read(EVIDENCE)
    boot = BOOT.read_text().strip()
    if boot == before['network']['boot']:
        sys.exit(os.EX_TEMPFAIL)
    # sshd can accept connections before the LAN profile or firewall is ready.
    if (active_profiles() != before['profiles'] or
            subprocess.run(['systemctl', 'is-active', '--quiet', 'firewalld.service']).returncode):
        sys.exit(os.EX_TEMPFAIL)
    check(original_network() == dict(before['network'], boot=boot)
          and active_profiles() == before['profiles'], 'original host network did not return')
    check(not physical_clsact() and not Path('/sys/class/net/br_lan').exists(), 'TC or bridge survived reboot')
    check(not STATE.exists() and router_property('LoadState') == 'not-found'
          and read(TX / (before['transaction'] + '.json'))['phase'] == 'rolled_back',
          'unexpected Landscape state after reboot')
    print('PASS: new boot, original profiles, services, WAN address and routes, no bridge or TC residue')


if __name__ == '__main__':
    check(os.geteuid() == 0 and Path('/etc/lkit-qemu-network').is_file()
          and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
          and Path('/srv').is_mount() and Path('/srv').stat().st_dev == Path('/dev/vdb').stat().st_rdev,
          'requires disposable two-disk QEMU guest')
    action, = sys.argv[1:]
    try:
        {'baseline': baseline, 'crash': crash, 'rescue': rescue, 'verify': verify}[action]()
    except Exception as error:
        if action == 'rescue':
            signal_host('FAILED ' + (str(error) if isinstance(error, AssertionError) else type(error).__name__))
        raise
