"""Acceptance actions for the disposable systemd router, never the runner."""
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time

from journey import Api, PIN, VERSION, check, check_confirmation_window, durable_save, timestamp

BASE = Path('/var/lib/lkit-qemu')
ROOT = Path('/srv/landscape')
LIVE = ROOT / 'current'
STATE = Path('/root/.lkit/state/install-state.json')
TX = Path('/root/.lkit/transactions')
EVIDENCE = BASE / 'fault.json'
BOOT = Path('/proc/sys/kernel/random/boot_id')
ROUTER = 'landscape-router.service'
DAEMON = 'lkit.service'
BINARY = 'landscape-webserver'
MARKER = b'<html>QEMU custom build</html>'
CLI = ['/usr/local/bin/lkit', '--non-interactive']


def read(path):
    return json.loads(path.read_bytes())


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def pid(service):
    value = int(subprocess.check_output(['systemctl', 'show', '-p', 'MainPID', '--value', service]))
    check(value > 1, f'{service} has no main process')
    return value


def daemon_pid():
    # MainPID is the supervisor. Only its child owns the transaction.
    run = Path('/root/.lkit/run')
    child = int((run / 'lkit.pid').read_text())
    check(child > 1 and child == int((run / 'custom-v1.pid').read_text()), 'stale custom capability')
    process = Path(f'/proc/{child}')
    parent = int((process / 'stat').read_text().rsplit(')', 1)[1].split()[1])
    check(parent == pid(DAEMON) and (process / 'exe').samefile(CLI[0]), 'unexpected daemon identity')
    return child


def running(sha):
    process = pid(ROUTER)
    check(digest(LIVE / BINARY) == sha == digest(Path(f'/proc/{process}/exe')), 'wrong live backend')
    check(pid(ROUTER) == process, 'backend restarted during inspection')
    return process


def cli(*args):
    subprocess.run([*CLI, *args], check=True, timeout=300)


def api():
    return Api('https://127.0.0.1:6443', BASE / 'password')


def prepare_candidate():
    # Appending a marker leaves the executable ELF segments intact but makes
    # both deployment identities observably different at the same SemVer.
    binary = BASE / 'candidate'
    check(digest(LIVE / BINARY) == PIN['webserver_sha256'], 'unexpected base build')
    shutil.copyfile(LIVE / BINARY, binary)
    with binary.open('ab') as output:
        output.write(b'LKIT QEMU test build\n')
    pages = BASE / 'pages'
    pages.mkdir()
    (pages / 'index.html').write_bytes(MARKER)
    (pages / 'candidate.txt').write_bytes(MARKER)
    cli('package', 'create', '--binary', binary, '--version', VERSION, '--static', pages,
        '--build-id', 'qemu-same-version', '-o', BASE / 'candidate.lkp')


def custom(package, *args):
    return ['custom', package, '--no-probe', '--yes', '--expect-sha256', digest(package), *args]


def validate_rejection(tx, phases, code, target):
    check(code == 5 and tx['phase'] == 'rolled_back', 'expected automatic rollback and exit 5')
    check(tx['target_version'] == target, 'wrong rejected candidate')
    check('awaiting_trial_confirmation' not in phases and 'committed' not in phases,
          'invalid candidate received a trial or commit')
    check('verifying' in phases and 'rolling_back' in phases
          and phases.index('verifying') < phases.index('rolling_back'), 'candidate did not reach verification')


def reject_candidate(fault, known):
    # Exercise real activation errors after the package passes preflight.
    target = VERSION
    binary = Path('/usr/bin/false')
    flags = ['--allow-same-version']
    if fault == 'mismatch':
        prefix, patch = VERSION.rsplit('.', 1)
        target = f'{prefix}.{int(patch) + 1}'
        binary = BASE / 'candidate'
        flags = []
    package = BASE / (fault + '.lkp')
    cli('package', 'create', '--binary', binary, '--version', target, '--static', BASE / 'pages',
        '-o', package)
    args = custom(package, *flags, '--trial', '5m')
    with subprocess.Popen([*CLI, *args]) as command:
        limit = time.monotonic() + 150
        while not (LIVE / 'static/candidate.txt').is_file():
            check(command.poll() is None and time.monotonic() < limit, 'candidate never published')
            time.sleep(0.01)
        check(digest(LIVE / BINARY) == digest(binary), 'wrong rejected build published')
        if fault == 'mismatch':
            # During stable observation, independently verify what is running.
            while True:
                try:
                    exported = api().call('GET', '/api/v1/system/config/export')
                    break
                except OSError:
                    check(command.poll() is None and time.monotonic() < limit, 'candidate never answered')
                    time.sleep(0.2)
            running(digest(binary))
            check(exported['version'] == VERSION != target, 'expected a live version mismatch')
        code = command.wait(timeout=150)
    tx, = (read(p) for p in set(TX.glob('*.json')) - known)
    phases = [line[7:] for line in (TX.parent / tx['log_path']).read_text().splitlines()
              if line.startswith('phase: ')]
    validate_rejection(tx, phases, code, target)
    if target != VERSION:
        check(not os.path.lexists(ROOT / 'releases' / target), 'rejected release survived')
    return tx


def start_fault(fault):
    known = set(TX.glob('*.json'))
    state = read(STATE)
    evidence = dict(fault=fault, boot=BOOT.read_text(), daemon=daemon_pid(), supervisor=pid(DAEMON),
                    baseline=state['last_transaction_id'], index=digest(LIVE / 'static/index.html'))
    check(not (LIVE / 'static/candidate.txt').exists(), 'stale candidate marker')
    args = custom(BASE / 'candidate.lkp', '--allow-same-version')
    if fault in ('exit', 'mismatch'):
        tx = reject_candidate(fault, known)
    elif fault == 'crash':
        # Detect publication on the live path, never in a staging directory.
        # Pin the daemon by pidfd and interrupt before service validation.
        fd = os.pidfd_open(evidence['daemon'])
        check(daemon_pid() == evidence['daemon'], 'daemon changed before switch')
        with subprocess.Popen([*CLI, *args]) as command:
            limit = time.monotonic() + 150
            while not (LIVE / 'static/candidate.txt').is_file():
                check(command.poll() is None and time.monotonic() < limit, 'missed release publication')
                time.sleep(0.005)
            signal.pidfd_send_signal(fd, signal.SIGSTOP)
            try:
                check(daemon_pid() == evidence['daemon'], 'daemon changed before fault')
                tx, = (read(p) for p in set(TX.glob('*.json')) - known)
                check(tx['phase'] in ('activating', 'verifying'), 'missed switch crash window')
                check(digest(LIVE / BINARY) == digest(BASE / 'candidate'), 'candidate not published')
            finally:
                signal.pidfd_send_signal(fd, signal.SIGKILL)
                os.close(fd)
            # The CLI observes the operation. Losing this observer must not
            # trigger another submission or prevent background recovery.
            if command.poll() is None:
                command.terminate()
    else:
        seconds = 45 if fault == 'timeout' else 600
        cli(*args, '--trial', f'{seconds}s')
        tx, = (read(p) for p in set(TX.glob('*.json')) - known)
        check(tx['phase'] == 'awaiting_trial_confirmation', 'not in trial window')
        trial = read(TX / tx['transaction_id'] / 'trial.json')
        check(trial['pending']['assets']['webserver']['sha256'] == digest(BASE / 'candidate'),
              'trial points to another build')
        running(digest(BASE / 'candidate'))
        check((LIVE / 'static/index.html').read_bytes() == MARKER, 'candidate page missing')
        check(read(STATE) == state, 'trial committed before confirmation')
        evidence['deadline'] = trial['deadline']
        remaining = (timestamp(trial['deadline']) - datetime.now(timezone.utc)).total_seconds()
        check(seconds - 20 <= remaining <= seconds + 1, 'incorrect trial window')
    check(tx['operation'] == 'switch' and tx['from_version'] == VERSION
          and (fault == 'mismatch' or tx['target_version'] == VERSION)
          and tx['backup'], 'expected protected switch')
    durable_save(EVIDENCE, dict(evidence, transaction=tx['transaction_id']))
    print(f"PASS: {fault} injected or armed for {tx['transaction_id']}")


def pending(fault):
    evidence = read(EVIDENCE)
    tx = read(TX / (evidence['transaction'] + '.json'))
    check(evidence['fault'] == fault and tx['phase'] == 'awaiting_trial_confirmation'
          and tx['transaction_id'] == evidence['transaction'], 'trial ended during data mutations')
    running(digest(BASE / 'candidate'))
    check(datetime.now(timezone.utc) < timestamp(evidence['deadline']), 'missed trial window')
    print(f'PASS: {fault} candidate still running with mutated DNS and DHCP')
    return evidence


def validate_timeout_start(evidence, tx):
    delay = (timestamp(tx['updated_at']) - timestamp(evidence['deadline'])).total_seconds()
    check(tx['transaction_id'] == evidence['transaction'] and tx['phase'] == 'rolling_back'
          and 0 <= delay <= 30, 'wrong or mistimed rollback start')


def watch_network():
    # Run inside the guest so losing LAN during rollback cannot hide an early start.
    pending_tx, = (tx for tx in map(read, TX.glob('*.json'))
                   if tx['phase'] == 'awaiting_network_confirmation')
    identifier = pending_tx['transaction_id']
    guard = pending_tx.get('restore_confirmation') or pending_tx['network_takeover']
    deadline = timestamp(guard['confirmation_deadline'])
    while True:
        tx = read(TX / f'{identifier}.json')
        if tx['phase'] != 'awaiting_network_confirmation':
            check(tx['phase'] == 'rolling_back', 'missed network rollback start')
            durable_save(BASE / 'network-rollback-start.json',
                         {key: tx[key] for key in ('transaction_id', 'phase', 'updated_at')})
            return
        check((datetime.now(timezone.utc) - deadline).total_seconds() < 30,
              'network confirmation expired without rollback')
        time.sleep(0.05)


def check_network_timeout(tx, deadline):
    start = read(BASE / 'network-rollback-start.json')
    validate_timeout_start(dict(transaction=tx['transaction_id'], deadline=deadline), start)
    print(f"PASS: network rollback started at {start['updated_at']} for deadline {deadline}")


def watch():
    # Stay in the guest while LAN is disconnected. The terminal timestamp
    # alone cannot distinguish an early rollback from a slow one.
    evidence = pending('timeout')
    limit = time.monotonic() + 80
    while True:
        tx = read(TX / (evidence['transaction'] + '.json'))
        if tx['phase'] != 'awaiting_trial_confirmation':
            validate_timeout_start(evidence, tx)
            return
        check(time.monotonic() < limit, 'trial never started rollback')
        time.sleep(0.1)


def interrupt():
    evidence = pending('rollback-crash')
    identifier = evidence['transaction']
    permit = TX / identifier / 'restored-boot-id'
    check(not permit.exists(), 'stale restore permit')
    fd = os.pidfd_open(evidence['daemon'])
    check(daemon_pid() == evidence['daemon'], 'daemon changed before rollback')
    with subprocess.Popen([*CLI, 'custom', 'rollback']) as command:
        limit = time.monotonic() + 120
        # Wait past the durable rollback decision and actual data/release
        # restoration, before the daemon finishes its service health check.
        while not permit.exists():
            check(command.poll() is None and time.monotonic() < limit, 'missed restore permit')
            time.sleep(0.01)
        signal.pidfd_send_signal(fd, signal.SIGSTOP)
        try:
            tx = read(TX / (identifier + '.json'))
            check(tx['transaction_id'] == identifier and tx['phase'] == 'rolling_back'
                  and permit.read_text().strip() == evidence['boot'].strip(), 'missed active rollback')
            check(daemon_pid() == evidence['daemon'] and digest(LIVE / BINARY) == PIN['webserver_sha256'],
                  'original release not restored before interruption')
        finally:
            signal.pidfd_send_signal(fd, signal.SIGKILL)
            os.close(fd)
            if command.poll() is None:
                command.terminate()


def validate_rollback(evidence, tx, boot):
    check(tx['transaction_id'] == evidence['transaction'] and tx['phase'] == 'rolled_back',
          'wrong or incomplete rollback')
    fault = evidence['fault']
    check((boot != evidence['boot']) == (fault == 'powercut'), 'unexpected boot identity')
    if fault == 'timeout':
        check(timestamp(tx['updated_at']) >= timestamp(evidence['deadline']), 'premature rollback')
    elif fault == 'powercut':
        check(timestamp(tx['updated_at']) < timestamp(evidence['deadline']), 'recovery waited for timeout')


def recovered(fault):
    evidence = read(EVIDENCE)
    check(evidence['fault'] == fault, 'stale fault evidence')
    tx = read(TX / (evidence['transaction'] + '.json'))
    if tx['phase'] in ('activating', 'verifying', 'awaiting_trial_confirmation', 'rolling_back'):
        sys.exit(os.EX_TEMPFAIL)
    validate_rollback(evidence, tx, BOOT.read_text())
    if fault in ('crash', 'rollback-crash'):
        check(pid(DAEMON) == evidence['supervisor'] and daemon_pid() != evidence['daemon'],
              'expected the same supervisor to restart its daemon')
    check(read(STATE)['last_transaction_id'] == evidence['baseline'], 'changed committed state')
    running(PIN['webserver_sha256'])
    check(digest(LIVE / 'static.zip') == PIN['static_sha256']
          and digest(LIVE / 'static/index.html') == evidence['index']
          and not (LIVE / 'static/candidate.txt').exists(), 'incomplete page rollback')
    print(f'PASS: {fault} restored the original running binary, archive, pages and state')


def bootstrap_pending(expected_window):
    tx, = (read(path) for path in TX.glob('*.json'))
    check(tx['operation'] == 'install' and tx['phase'] == 'awaiting_network_confirmation'
          and not STATE.exists(), 'expected uncommitted first installation')
    guard = tx['network_takeover']
    deadline = guard['confirmation_deadline']
    check_confirmation_window(tx, deadline, int(expected_window))
    assert_bootstrap_wan(guard['plan'], 'pending')
    running(PIN['webserver_sha256'])
    durable_save(EVIDENCE, dict(transaction=tx['transaction_id'], boot=BOOT.read_text(),
                                fault='timeout', deadline=deadline))


def validate_commit(evidence, tx, state, boot, stage):
    check(stage in ('confirmed', 'rebooted') and (boot != evidence['boot']) == (stage == 'rebooted'),
          'unexpected bootstrap boot identity')
    check(tx['operation'] == 'install' and tx['phase'] == 'committed'
          and tx['transaction_id'] == evidence['transaction'] == state['last_transaction_id']
          and state['active_version'] == VERSION, 'wrong committed bootstrap state')


def validate_wan(wan, mac, addresses, routes):
    check(mac == '52:54:00:12:34:01', 'wrong physical WAN after bootstrap')
    check(any(addr['local'] == '10.0.2.15' and addr['prefixlen'] == 24
              for iface in addresses if iface['ifname'] == wan for addr in iface['addr_info']),
          'QEMU WAN address missing after reboot')
    check(any(route.get('dev') == wan and route.get('gateway') == '10.0.2.2' for route in routes),
          'QEMU WAN default route missing after reboot')


def assert_bootstrap_wan(plan, stage):
    from compat_15 import interfaces
    wan, lan = interfaces()
    check(plan['mode'] == {'mode': 'backup'} and
          {nic['name']: nic['mac'] for nic in plan['selected_macs']} ==
          {wan: '52:54:00:12:34:01', lan: '52:54:00:12:34:02'},
          f'{stage} backup lost its physical NIC bindings')
    check((Path('/sys/class/net/br_lan/brif') / lan).exists(), 'wrong live LAN member')
    mac = (Path('/sys/class/net') / wan / 'address').read_text().strip()
    # During confirmation the address and route must remain usable. Only a
    # fresh boot can report service readiness before installing both.
    deadline = time.monotonic() + 45
    while True:
        addresses = json.loads(subprocess.check_output(['ip', '-j', '-4', 'addr', 'show', 'dev', wan]))
        routes = json.loads(subprocess.check_output(['ip', '-j', '-4', 'route', 'show', 'default']))
        ipv4 = {(a['local'], a['prefixlen']) for dev in addresses for a in dev['addr_info']}
        gateways = {(r.get('dev'), r.get('gateway')) for r in routes}
        check(ipv4 <= {('10.0.2.15', 24)} and gateways <= {(wan, '10.0.2.2')},
              f'unexpected {stage} WAN addresses or routes: {ipv4}, {gateways}')
        if ipv4 and gateways:
            validate_wan(wan, mac, addresses, routes)
            print(f'PASS: {stage} physical NIC bindings, live static WAN and default gateway')
            return
        check(stage == 'rebooted' and time.monotonic() < deadline,
              f'{stage} missing WAN address or route: {ipv4}, {gateways}')
        time.sleep(1)


def bootstrap_committed(stage):
    evidence = read(EVIDENCE)
    tx, = (read(path) for path in TX.glob('*.json'))
    validate_commit(evidence, tx, read(STATE), BOOT.read_text(), stage)
    for service in [DAEMON, ROUTER]:
        subprocess.run(['systemctl', 'is-enabled', '--quiet', service], check=True)
        subprocess.run(['systemctl', 'is-active', '--quiet', service], check=True)
    running(PIN['webserver_sha256'])
    cli('network', 'startup-check')
    assert_bootstrap_wan(tx['network_takeover']['plan'], stage)
    print(f'PASS: bootstrap {stage} retained committed transaction, enabled services and running build')


def bootstrap_recovered():
    evidence = read(EVIDENCE)
    tx = read(TX / (evidence['transaction'] + '.json'))
    check(tx['network_takeover']['confirmation_deadline'] == evidence['deadline'], 'bootstrap deadline changed')
    check_network_timeout(tx, evidence['deadline'])
    validate_rollback(evidence, tx, BOOT.read_text())
    check(tx['network_takeover']['backup_bridge']['address']['address'] == '192.168.10.1',
          'new management address was not recorded before confirmation')
    current = json.loads(subprocess.check_output(['ip', '-j', '-4', 'addr', 'show']))
    check(not any(a['local'] == '192.168.10.1' for dev in current for a in dev['addr_info']),
          'unconfirmed backup left its management address behind')
    check(not any(os.path.lexists(path) for path in (STATE, LIVE, ROOT / 'data',
              Path('/etc/systemd/system') / ROUTER)), 'bootstrap left installation or service behind')
    for service in [DAEMON, 'NetworkManager', 'systemd-resolved', 'firewalld']:
        subprocess.run(['systemctl', 'is-active', '--quiet', service], check=True)
    active = subprocess.check_output(['nmcli', '-t', '-f', 'UUID', 'con', 'show', '--active'])
    check(b'1c776a18-1caf-4ac8-8f46-5573fb8db501' in active, 'original WAN profile missing')
    print('PASS: unconfirmed bootstrap expired, restored host services and removed deployment')


def fetch():
    cli('self', 'install')
    for pin in [read(BASE / 'offline-source.json'), PIN]:
        package = BASE / (pin['version'] + '.lkp')
        cli('package', 'fetch', '--version', pin['version'], '-o', package)
        output = subprocess.check_output([*CLI, 'package', 'inspect', package, '--verify'])
        manifest = json.loads(output.split(b'\n', 1)[1])
        check(manifest['version'] == pin['version']
              and manifest['assets']['webserver']['sha256'] == pin['webserver_sha256']
              and manifest['assets']['static']['sha256'] == pin['static_sha256'], 'wrong release package')


def offline():
    wan, = [path for path in Path('/sys/class/net').iterdir()
            if (path / 'address').read_text().strip() == '52:54:00:12:34:01']
    check((wan / 'carrier').read_text().strip() == '0', 'WAN connected during offline install')
    check(not STATE.exists(), 'not a first installation')
    for pin in [read(BASE / 'offline-source.json'), PIN]:
        args = custom(BASE / (pin['version'] + '.lkp'))
        if not STATE.exists():
            args.extend(['--install-dir', ROOT, '--admin-user', 'admin', '--password-file', BASE / 'password'])
        cli(*args)
        state = read(STATE)
        check(state['active_version'] == pin['version'] and state['frontend']['origin'] == 'package',
              'unexpected offline deployment')
        running(pin['webserver_sha256'])
        check(digest(LIVE / 'static.zip') == pin['static_sha256'], 'wrong offline pages')
        client = api()
        client.assert_web()
        check(client.call('GET', '/api/v1/system/config/export')['version'] == pin['version'],
              'offline version contract failed')
        check((wan / 'carrier').read_text().strip() == '0', 'WAN came back')
        print('PASS: offline deployment', pin['version'])
    prepare_candidate()
    cli(*custom(BASE / 'candidate.lkp', '--allow-same-version', '--trial', '5m'))
    cli('custom', 'confirm')
    running(digest(BASE / 'candidate'))
    check(read(STATE)['assets']['webserver']['official_verification']['status'] == 'unverified',
          'custom build incorrectly verified')


def official():
    running(digest(BASE / 'candidate'))
    cli('repair', 'binary', '--yes')
    original = running(PIN['webserver_sha256'])
    check(read(STATE)['assets']['webserver']['official_verification']['status'] == 'verified',
          'official identity missing')
    print('PASS: repair replaced the custom binary with the verified official build')
    for _ in range(2):
        for origin, args in [('official', ['use', 'official']), ('local', ['apply', BASE / 'pages'])]:
            cli('frontend', *args, '--yes')
            check(read(STATE)['frontend']['origin'] == origin, 'incorrect frontend provenance')
            check(running(PIN['webserver_sha256']) == original, 'frontend switch restarted backend')
            client = api()
            with client.opener.open(client.address + '/', timeout=10) as response:
                page = response.read()
            check(page == (LIVE / 'static/index.html').read_bytes(), 'stale page served')
            check((page == MARKER) == (origin == 'local'), 'incorrect live frontend')
            if origin == 'official':
                check(digest(LIVE / 'static.zip') == PIN['static_sha256'], 'incorrect official archive')
    print('PASS: repeated frontend switches changed live pages without restarting Landscape')


def main():
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu',
          'requires disposable router guest')
    action, *args = sys.argv[1:]
    actions = {'bootstrap-pending': bootstrap_pending, 'bootstrap-recovered': bootstrap_recovered,
               'bootstrap-committed': bootstrap_committed,
               'pending': pending, 'watch': watch, 'watch-network': watch_network, 'interrupt': interrupt,
               'prepare': prepare_candidate, 'start': start_fault, 'recovered': recovered,
               'fetch': fetch, 'offline': offline, 'official': official}
    actions[action](*args)


if __name__ == '__main__':
    main()
