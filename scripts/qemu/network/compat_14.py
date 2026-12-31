"""JNY-14 checks inside the disposable Debian guest, across one real reboot."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import time
import tomllib


CLI = Path('/usr/local/bin/lkit')
ROOT = Path('/srv/landscape')
KIT = Path('/root/.lkit')
BACKUPS = KIT / 'backups'
UNIT = 'landscape-router.service'
ORIGIN = ROOT / 'service' / UNIT
WORK = Path('/var/lib/lkit-qemu/compat-14')


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def run(*args):
    return subprocess.check_output(args, text=True, timeout=300).strip()


def main_pid(unit, executable):
    fields = dict(row.split('=', 1) for row in run(
        'systemctl', 'show', unit, '--property=ActiveState,UnitFileState,MainPID').splitlines())
    pid = int(fields['MainPID'])
    check(fields['ActiveState'] == 'active' and fields['UnitFileState'] == 'enabled'
          and pid > 0, f'{unit} must be active and permanently enabled')
    check(Path(f'/proc/{pid}/exe').samefile(executable), f'{unit} runs a different executable')
    return pid


def process_stat(pid):
    # Fields after the final ')' start at field 3, even if comm contains spaces.
    return Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()


def candidate_status():
    # systemd can report an active supervisor before the child serves the socket.
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        try:
            result = subprocess.run([CLI, 'status', '--json'], capture_output=True, timeout=10)
        except subprocess.TimeoutExpired:
            continue
        if result.returncode == 0:
            instance = json.loads(result.stdout)['daemon_id']
            check(instance, 'missing daemon instance ID')
            return instance
        time.sleep(1)
    raise AssertionError('candidate daemon did not serve status')


def snapshot(legacy):
    instance = None if legacy else candidate_status()
    main = main_pid('lkit.service', CLI)
    daemon = int((KIT / 'run/lkit.pid').read_text())
    check(daemon > 0 and Path(f'/proc/{daemon}/exe').samefile(CLI), 'wrong resident daemon')
    if legacy:
        check(main == daemon and run(CLI, '--version') == 'lkit 0.6.2',
              'expected the direct v0.6.2 daemon')
        check(Path('/etc/systemd/system', UNIT).readlink() == ORIGIN,
              'expected the v0.6.2 installation-local registration')
    else:
        check(int(process_stat(daemon)[1]) == main, 'daemon is not the supervised child')
    router = main_pid(UNIT, ROOT / 'current/landscape-webserver')
    print(f'active/enabled: Landscape PID={router}, lkit MainPID={main}, daemon PID={daemon}',
          flush=True)

    state = json.loads((KIT / 'state/install-state.json').read_text())
    check(ROOT.stat().st_dev == KIT.stat().st_dev, 'legacy install must stay on the system disk')
    service = state['service']
    check(service['enabled'] and service['registered'] and service['verified']
          and service['definition_sha256'] == digest(ORIGIN), 'invalid service state')
    check(('network startup-check' in ORIGIN.read_text()) == (not legacy),
          'unexpected Landscape startup guard')
    transactions = [json.loads(path.read_text()) for path in (KIT / 'transactions').glob('*.json')]
    check(all(tx['phase'] == 'committed' for tx in transactions), 'uncommitted transaction')
    current = [tx for tx in transactions if tx['transaction_id'] == state['last_transaction_id']]
    check(len(current) == 1 and current[0]['operation'] == ('install' if legacy else 'repair_service'),
          'state points at the wrong operation')
    config = KIT / 'config.toml'
    check(config.stat().st_mode & 0o077 == 0 and tomllib.loads(config.read_text())['flare']['psk'],
          'missing or exposed private Flare configuration')
    return {
        'boot': Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
        'router': [router, process_stat(router)[19]],
        'daemon': daemon, 'instance': instance, 'cli': digest(CLI),
        'transaction': state['last_transaction_id'],
        'installation': {key: state[key] for key in (
            'schema_version', 'layout_version', 'install_root', 'canonical_install_root',
            'active_version', 'assets', 'initialization')},
        'config': digest(config), 'landscape': digest(ROOT / 'data/landscape.toml'),
    }


def create_backup(stage):
    existing = set(BACKUPS.glob('*.lkb'))
    remark = f'JNY-14 {stage}'
    run(CLI, '--non-interactive', 'backup', 'create', '--remark', remark)
    created = set(BACKUPS.glob('*.lkb')) - existing
    check(len(created) == 1, 'expected one new local backup')
    path = created.pop()
    check(path.stat().st_mode & 0o077 == 0, 'manual backup is not private')
    run(CLI, 'backup', 'verify', '--backup', path.stem)
    with path.open('rb') as stream:
        header = stream.read(32)
        size = int.from_bytes(header[6:10], 'little')
        check(header[:6] == b'LKB1\x01\x00' and 0 < size <= 2**20 - 32, 'invalid LKB1 header')
        metadata = json.loads(stream.read(size))
    check(metadata['backup_id'] == path.stem and metadata['remark'] == remark
          and metadata['landscape_version'] == '0.28.3' and not metadata['auto']
          and metadata['lkit_version'] == run(CLI, '--version').split()[1],
          'backup does not identify the running release and manual checkpoint')
    return path, metadata


def check_interfaces(path, expected):
    # Stream the candidate's archive without extracting user configuration.
    with path.open('rb') as stream:
        stream.seek(2**20)
        with tarfile.open(fileobj=stream, mode='r|gz') as archive:
            for entry in archive:
                if entry.name == 'lkit-interfaces.json':
                    check(entry.isfile() and json.load(archive.extractfile(entry)) == expected,
                          'candidate backup changed legacy network interface identities')
                    return
    raise AssertionError('candidate backup failed to recover the v0.6.2 takeover interfaces')


def legacy_interfaces(transaction):
    install = json.loads((KIT / 'transactions' / (transaction + '.json')).read_text())
    check(install['schema_version'] == 4 and install['operation'] == 'install'
          and install['transaction_id'] == transaction and install['phase'] == 'committed',
          'missing committed v0.6.2 installation')
    interfaces = install['network_takeover']['plan']['selected_macs']
    check(len(interfaces) == 2, 'expected both WAN and LAN in the original takeover')
    return interfaces


def main(stage):
    check(os.geteuid() == 0 and Path('/etc/lkit-qemu-network').is_file()
          and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
          and not os.getenv('LKIT_TERRITORY') and not os.getenv('LKIT_GLOBAL_DIR'),
          'requires the disposable QEMU guest and production paths')
    check(stage in ('legacy', 'upgraded', 'rebooted'), 'unknown JNY-14 stage')
    os.umask(0o077)
    baseline = WORK / 'legacy.json'
    upgraded = WORK / 'upgraded.json'
    facts = snapshot(stage == 'legacy')
    if stage == 'legacy':
        WORK.mkdir(mode=0o700)
        path, metadata = create_backup(stage)
        check('backend' not in metadata, 'expected legacy backup without backend metadata')
        facts.update(backup=path.name, checksum=digest(path),
                     interfaces=legacy_interfaces(facts['transaction']))
        baseline.write_text(json.dumps(facts))
        print('PASS: v0.6.2 direct daemon, schema 4 takeover and verified legacy LKB1')
        return

    old = json.loads(baseline.read_text())
    check(legacy_interfaces(old['transaction']) == old['interfaces'],
          'service repair changed the original takeover interfaces')
    for field in ('installation', 'config', 'landscape'):
        check(facts[field] == old[field], f'upgrade changed {field}')
    path = BACKUPS / old['backup']
    check(path.stat().st_mode & 0o077 == 0 and digest(path) == old['checksum'],
          'original private backup changed')
    run(CLI, 'backup', 'verify', '--backup', path.stem)
    if stage == 'upgraded':
        check(facts['boot'] == old['boot'] and facts['router'] == old['router'],
              'Landscape restarted during candidate deployment or service repair')
        check(facts['cli'] != old['cli'] and facts['daemon'] != old['daemon'],
              'candidate did not replace the v0.6.2 daemon')
        upgraded.write_text(json.dumps(facts))
        print('PASS: candidate preserved the running router, configuration and legacy backup')
    else:
        before = json.loads(upgraded.read_text())
        check(facts['boot'] != before['boot'] and facts['instance'] != before['instance'],
              'expected a new boot and daemon instance')
        check(facts['cli'] == before['cli'] and facts['transaction'] == before['transaction'],
              'reboot lost the candidate or service repair')
        run(CLI, 'network', 'startup-check')
        fresh, metadata = create_backup(stage)
        check(metadata['backend']['binary_sha256'] == old['installation']['assets']['webserver']['sha256'],
              'candidate backup lost the installed backend identity')
        check_interfaces(fresh, old['interfaces'])
        print('PASS: rebooted candidate verified v0.6.2 backup and backed up original interfaces')


if __name__ == '__main__':
    main(sys.argv[1])
