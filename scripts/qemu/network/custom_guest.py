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

from journey import Api, PIN, VERSION, check, durable_save, timestamp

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


def start_fault(fault):
    known = set(TX.glob('*.json'))
    state = read(STATE)
    evidence = dict(fault=fault, boot=BOOT.read_text(), daemon=daemon_pid(), supervisor=pid(DAEMON),
                    baseline=state['last_transaction_id'], index=digest(LIVE / 'static/index.html'))
    check(not (LIVE / 'static/candidate.txt').exists(), 'stale candidate marker')
    args = custom(BASE / 'candidate.lkp', '--allow-same-version')
    if fault == 'crash':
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
    check(tx['operation'] == 'switch' and tx['from_version'] == tx['target_version'] == VERSION
          and tx['backup'], 'expected protected same-version switch')
    durable_save(EVIDENCE, dict(evidence, transaction=tx['transaction_id']))
    print(f"PASS: {fault} injected or armed for {tx['transaction_id']}")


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
    if fault == 'crash':
        check(pid(DAEMON) == evidence['supervisor'] and daemon_pid() != evidence['daemon'],
              'expected the same supervisor to restart its daemon')
    check(read(STATE)['last_transaction_id'] == evidence['baseline'], 'changed committed state')
    running(PIN['webserver_sha256'])
    check(digest(LIVE / 'static.zip') == PIN['static_sha256']
          and digest(LIVE / 'static/index.html') == evidence['index']
          and not (LIVE / 'static/candidate.txt').exists(), 'incomplete page rollback')
    print(f'PASS: {fault} restored the original running binary, archive, pages and state')


def bootstrap_pending():
    tx, = (read(path) for path in TX.glob('*.json'))
    check(tx['operation'] == 'install' and tx['phase'] == 'awaiting_network_confirmation'
          and not STATE.exists(), 'expected uncommitted first installation')
    guard = tx['network_takeover']
    deadline = guard['confirmation_deadline']
    window = (timestamp(deadline) - timestamp(tx['updated_at'])).total_seconds()
    check(590 <= window <= 605, 'not using the production network window')
    running(PIN['webserver_sha256'])
    durable_save(EVIDENCE, dict(transaction=tx['transaction_id'], boot=BOOT.read_text(),
                                fault='timeout', deadline=deadline))


def bootstrap_recovered():
    evidence = read(EVIDENCE)
    tx = read(TX / (evidence['transaction'] + '.json'))
    validate_rollback(evidence, tx, BOOT.read_text())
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
               'prepare': prepare_candidate, 'start': start_fault, 'recovered': recovered,
               'fetch': fetch, 'offline': offline, 'official': official}
    actions[action](*args)


if __name__ == '__main__':
    main()
