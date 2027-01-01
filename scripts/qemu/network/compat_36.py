"""JNY-36 and JNY-40. Stop the real router during a backup installation's stability check."""

from itertools import groupby
import json
import os
from pathlib import Path
import subprocess
import sys
import time

from custom_guest import (BASE, BOOT, CLI, DAEMON, LIVE, ROOT, ROUTER, STATE, TX, assert_bootstrap_wan,
                          cli, digest, read, running, validate_wan)
from initial_timeout import NET, PROFILE, SERVICES, UNIT, original_network, output, services
from journey import PIN, VERSION, check, check_confirmation_window, durable_save
from socket_guest import OPS, wait

ARCHIVE = BASE / 'import.lkb'
NUMBER = sys.argv[2] if __name__ == '__main__' and len(sys.argv) == 3 else '36'
EVIDENCE = BASE / f'compat-{NUMBER}.json'
BRIDGE = NET / 'br_lan'
ADDRESS = '192.168.10.1'
EXPECTED = [('br_lan', ADDRESS, 24)]
OBSERVING = {'step': 'observing_stability'}


def report(message):
    with open('/dev/ttyS0', 'wb', buffering=0) as serial:
        serial.write(f'\nJNY-{NUMBER} {message}\n'.encode())


def disks():
    return dict(system=BASE.stat().st_dev, installation=ROOT.parent.stat().st_dev,
                archive_inode=ARCHIVE.stat().st_ino)


def bridge(stage=None):
    addresses = json.loads(output('ip', '-j', '-4', 'addr', 'show'))
    # Include the management address even if it moved to a different interface.
    ipv4 = [(dev['ifname'], addr['local'], addr['prefixlen']) for dev in addresses
            for addr in dev['addr_info'] if dev['ifname'] == 'br_lan' or addr['local'] == ADDRESS]
    index = int((BRIDGE / 'ifindex').read_text()) if BRIDGE.exists() else None
    members = sorted(port.name for port in (BRIDGE / 'brif').glob('*'))
    if stage:
        report(f'{stage} br_lan ifindex={index} members={members} IPv4={ipv4}')
    return index, members, ipv4


def rollback_bridge(stage, original_index, guard):
    index, _, ipv4 = bridge(stage)
    # Before backup_bridge is recorded, lkit cannot attribute the address for
    # deletion. Never accept a moved, changed or persistent management address.
    if ipv4:
        check(index == original_index and ipv4 == EXPECTED and not guard.get('backup_bridge'),
              'unexpected address or tracked address left after rollback')
        report('RESIDUE untracked management address still present on the original bridge')
    return index, ipv4


def bootstrap(op, sha, *, bridge_absent=True):
    tx = read(TX / (op['transaction_id'] + '.json'))
    guard = tx['network_takeover']
    request = op['bootstrap']
    check(op['kind'] == 'bootstrap' and op['install_root'] == tx['canonical_install_root'] == str(ROOT)
          and tx['transaction_id'] == op['transaction_id'] and tx['operation'] == 'install'
          and tx['target_version'] == request['version'] == VERSION and request['source'] == str(ARCHIVE)
          and request['sha256'] == sha and request['network'] == guard['plan']
          and guard['plan']['mode'] == {'mode': 'backup'}
          and guard['management_bridge_was_absent'] is bridge_absent
          and guard['boot_id'] == BOOT.read_text().strip(), 'wrong backup, installation or boot')
    return tx


def stop_during_observation(command, network, sha):
    deadline = time.monotonic() + 360
    while True:
        code = command.poll()
        check(code is None, f'restore exited with {code} before the fault window')
        check(time.monotonic() < deadline, 'timed out waiting for startup observation')
        operations = [item for item in map(read, OPS.glob('*.json')) if item['kind'] == 'bootstrap']
        if operations:
            op, = operations
            events = OPS / (op['id'] + '.events')
            if (op['stage'] == 'verifying' and events.exists() and read(events)[-1]['event'] == OBSERVING
                    and bridge()[1:] == ([network['lan']], EXPECTED)):
                break
        time.sleep(0.1)

    tx = bootstrap(op, sha)
    guard = tx['network_takeover']
    check(tx['phase'] == 'verifying' and op['status'] == 'running'
          and not os.path.lexists(STATE) and not os.path.lexists(TX.parent / guard['pending_state']),
          'expected a live unconfirmed startup')
    services(True)
    pid = running(PIN['webserver_sha256'])
    index, members, ipv4 = bridge('before stop')
    check(index and members == [network['lan']] and ipv4 == EXPECTED,
          'expected a new bridge with the restored LAN address and physical port')
    check(read(events)[-1]['event'] == OBSERVING and command.poll() is None,
          'startup observation ended before stop')
    report(f"STOP operation={op['id']} transaction={tx['transaction_id']} pid={pid} "
           f"phase=verifying step=observing_stability tracked={bool(guard.get('backup_bridge'))}")
    subprocess.run(['systemctl', 'stop', ROUTER], check=True, timeout=120)
    check(not Path(f'/proc/{pid}').exists(), 'observed router process survived systemctl stop')
    return op, index


def fault():
    check(not any(TX.glob('*.json')) and not any(os.path.lexists(p) for p in (ROOT, STATE, UNIT, BRIDGE)),
          'expected a blank target')
    network = original_network()
    if NUMBER == '40':
        route, = json.loads(output('ip', '-j', '-4', 'route', 'show', 'default'))
        check(route.get('protocol') == 'dhcp' and route.get('prefsrc') == '10.0.2.15',
              'expected the original NetworkManager DHCP default')
        network['dhcp_metric'] = route.get('metric', 0)
    target = disks()
    sha = digest(ARCHIVE)
    args = [*CLI, '--lang', 'en', 'restore', '--file', ARCHIVE, '--install-dir', ROOT,
            '--yes', '--accept-network-config']
    with subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as command:
        op, index = stop_during_observation(command, network, sha)
        code = command.wait(timeout=180)

    receipt = read(OPS / (op['id'] + '.json'))
    tx = bootstrap(receipt, sha)
    report(f"CLI exit={code} phase={tx['phase']} status={receipt['status']}")
    check(code in (5, 6), 'expected rollback or background recovery')
    if code == 6:
        # systemctl can report deactivating while the original PID is still
        # alive. The daemon must retry cleanup without a second submission.
        check(tx['phase'] in ('rolling_back', 'rolled_back')
              and receipt['status'] in ('recovering', 'failed'), 'unexpected recovery state')
        if receipt['status'] == 'recovering':
            check(receipt['exit_code'] == 6 and 'live Landscape router process' in (receipt.get('message') or ''),
                  'unexpected reason for deferring rollback')
        wait(op['id'], 'bootstrap', 'failed', 5)
        receipt = read(OPS / (op['id'] + '.json'))
        tx = bootstrap(receipt, sha)
    else:
        check('during observation' in (receipt.get('message') or ''), 'wrong startup failure')
    guard = tx['network_takeover']
    remaining, ipv4 = rollback_bridge('after terminal rollback', index, guard)
    phases = [line[7:] for line in (TX.parent / tx['log_path']).read_text().splitlines()
              if line.startswith('phase: ')]
    report(f"phase={tx['phase']} status={receipt['status']} tracked={bool(guard.get('backup_bridge'))}")
    check(receipt['id'] == op['id'] and receipt['transaction_id'] == op['transaction_id']
          and receipt['status'] == 'failed'
          and receipt['stage'] == 'finished' and receipt['exit_code'] == 5
          and not any(item.get('network_transaction') == op['transaction_id'] for item in map(read, OPS.glob('*.json'))),
          'expected automatic rollback with terminal exit 5 and no manual decision')
    # The install and network recovery paths can journal the same phase.
    transitions = [phase for phase, _ in groupby(phases)]
    check(tx['phase'] == 'rolled_back'
          and transitions[transitions.index('verifying'):] == ['verifying', 'rolling_back', 'rolled_back']
          and 'awaiting_network_confirmation' not in phases and 'committed' not in phases,
          'startup failure did not roll back directly from verification')
    durable_save(EVIDENCE, dict(network=network, disks=target, remaining=remaining, residue=bool(ipv4),
                                operation=op['id'], transaction=tx['transaction_id'],
                                sha=sha, index=index, receipt=digest(TX / (tx['transaction_id'] + '.json'))))
    report('ROLLED_BACK')


def recovered(rebooted):
    saved = read(EVIDENCE)
    network = saved['network']
    boot = BOOT.read_text().strip()
    if rebooted and (boot == network['boot'] or any(
            output('systemctl', 'show', '-p', 'ActiveState', '--value', unit) != 'active'
            for unit in (*SERVICES, DAEMON))):
        sys.exit(os.EX_TEMPFAIL)
    path, = TX.glob('*.json')
    guard = read(path)['network_takeover']
    check(digest(path) == saved['receipt'] and digest(ARCHIVE) == saved['sha'], 'receipt or input changed')
    for item in (STATE, TX.parent / guard['pending_state'], LIVE, ROOT / 'data', ROOT / 'service',
                 ROOT / 'releases' / VERSION, UNIT):
        check(not os.path.lexists(item), f'rollback retained {item}')
    router = subprocess.run(['systemctl', 'show', '-p', 'LoadState', '-p', 'ActiveState', ROUTER],
                            capture_output=True, text=True, timeout=15)
    check(output('systemctl', 'show', '-p', 'ActiveState', '--value', DAEMON) == 'active'
          and {'LoadState=not-found', 'ActiveState=inactive'} <= set(router.stdout.splitlines()),
          'missing daemon or leftover router unit')
    if rebooted:
        index, _, ipv4 = bridge('rebooted')
        check(index is None and not ipv4 and original_network() == dict(network, boot=boot),
              'bridge, address or host network mismatch after reboot')
    else:
        check(boot == network['boot'], 'rollback required a reboot')
        index, ipv4 = rollback_bridge('WAN reconnected', saved['index'], guard)
        services(False)
        wan = network['wan']
        profile = output('nmcli', '-t', '-f', 'UUID,DEVICE', 'connection', 'show', '--active')
        check(f'{PROFILE}:{wan}' in profile.splitlines() and os.readlink('/etc/resolv.conf') == network['resolver'],
              'original WAN connection or resolver missing')
        validate_wan(wan, (NET / wan / 'address').read_text().strip(),
                     json.loads(output('ip', '-j', '-4', 'addr', 'show')),
                     json.loads(output('ip', '-j', '-4', 'route', 'show', 'default')))
    print(f'PASS: rollback, original host services and WAN SSH verified, rebooted={rebooted}, '
          f'br_lan ifindex={index}, IPv4={ipv4}')


def pending_retry(saved, *, bridge_absent):
    op, = (item for item in map(read, OPS.glob('*.json'))
           if item['kind'] == 'bootstrap' and item['id'] != saved['operation'])
    tx = bootstrap(op, saved['sha'], bridge_absent=bridge_absent)
    identifier = tx['transaction_id']
    guard = tx['network_takeover']
    check(op['status'] == 'awaiting_confirmation' and op['exit_code'] == 0
          and tx['phase'] == 'awaiting_network_confirmation'
          and identifier != saved['transaction'] and not os.path.lexists(STATE)
          and read(TX.parent / guard['pending_state'])['last_transaction_id'] == identifier,
          'retry did not reach a distinct pending installation')
    check_confirmation_window(tx, guard['confirmation_deadline'], 600)
    assert_bootstrap_wan(guard['plan'], 'pending')
    running(PIN['webserver_sha256'])
    return op, tx


def confirm_retry(saved, op):
    identifier = op['transaction_id']
    cli('network', 'confirm', '--transaction', identifier)
    wait(op['id'], 'bootstrap', 'succeeded')
    check(read(TX / (identifier + '.json'))['phase'] == 'committed'
          and read(STATE)['last_transaction_id'] == identifier and digest(ARCHIVE) == saved['sha']
          and digest(TX / (saved['transaction'] + '.json')) == saved['receipt'],
          'retry did not commit cleanly or changed the failed transaction')
    running(PIN['webserver_sha256'])
    print(f'PASS: same backup committed by retry {identifier}')


if __name__ == '__main__':
    check(os.geteuid() == 0 and Path('/etc/lkit-qemu-network').is_file()
          and Path('/etc/hostname').read_text().strip() == 'lkit-qemu' and Path('/srv').is_mount(),
          'requires a disposable QEMU router with an installation disk')
    check(len(sys.argv) in (2, 3) and NUMBER in ('36', '40'), 'invalid startup failure scenario')
    action = sys.argv[1]
    if action == 'fault':
        try:
            fault()
        except Exception as error:
            report('FAILED ' + (str(error) if isinstance(error, AssertionError) else type(error).__name__))
            raise
    elif action in ('recovered', 'rebooted'):
        recovered(action == 'rebooted')
    elif action == 'confirm' and NUMBER == '36':
        saved = read(EVIDENCE)
        op, _ = pending_retry(saved, bridge_absent=True)
        confirm_retry(saved, op)
    else:
        raise SystemExit(f'unknown JNY-{NUMBER} action')
