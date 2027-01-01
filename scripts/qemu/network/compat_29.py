"""JNY-29. Exercise both published upgraders before deploying the candidate."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import time

from compat_14 import BACKUPS, CLI, KIT, ORIGIN, ROOT, UNIT, main_pid, process_stat, run, snapshot
from custom_guest import BASE, BOOT, DAEMON, STATE, TX, digest, read
from journey import check, durable_save


SPEC = importlib.util.spec_from_file_location('upgrade_guest', Path(__file__).with_name('upgrade-guest.py'))
upgrade = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(upgrade)
LEGACY = upgrade.PIN['legacy']
BRIDGE = upgrade.PIN['source']
TARGET = upgrade.PIN['released_target']
JOURNEY = BASE / 'journey'
BEFORE = JOURNEY / 'compat-29-legacy.json'
AFTER = JOURNEY / 'compat-29-candidate.json'
SYSTEM = Path('/etc/systemd/system')


def self_upgrade():
    # Keep the optional API credential scoped to this command. Never log raw
    # downloader output, including URLs, on either the success or error path.
    env = os.environ.copy()
    credentials = BASE / 'github.env'
    if credentials.is_file():
        for line in credentials.read_text().splitlines():
            if line.startswith('GITHUB_TOKEN='):
                env['GITHUB_TOKEN'] = line.removeprefix('GITHUB_TOKEN=')
    return subprocess.run([CLI, 'self', 'upgrade', '--version', TARGET['tag']],
                          env=env, capture_output=True, text=True, timeout=300)


def direct_daemon(release):
    upgrade.verify_release(CLI, release)
    check((SYSTEM / DAEMON).readlink() == Path('/usr/local/lib/lkit/lkit.service'),
          'wrong global daemon registration')
    # systemd starts the direct daemon before it publishes its pidfile.
    pidfile = KIT / 'run/lkit.pid'
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        try:
            value = pidfile.read_text().strip()
            if value and value == run('systemctl', 'show', DAEMON, '-p', 'MainPID', '--value'):
                pid = main_pid(DAEMON, CLI)
                check(value == str(pid), 'daemon changed while checking its pidfile')
                return pid, process_stat(pid)[19], CLI.stat().st_ino
        except FileNotFoundError:
            pass
        time.sleep(0.2)
    raise AssertionError('published daemon did not write its systemd MainPID')


def legacy_state():
    check((SYSTEM / UNIT).readlink() == ORIGIN, 'lost the installation-local router registration')
    return {
        'state': digest(STATE), 'router_unit': digest(ORIGIN), 'daemon_unit': digest(SYSTEM / DAEMON),
        'transactions': {path.name: digest(path) for path in TX.glob('*.json')},
        'backups': sorted(path.name for path in BACKUPS.glob('*.lkb')),
    }


def rejected():
    daemon = direct_daemon(LEGACY)
    old = snapshot(legacy=True)
    identifier = (JOURNEY / 'backup-id').read_text()
    path = BACKUPS / (identifier + '.lkb')
    with path.open('rb') as stream:
        header = stream.read(32)
        check(header[:6] == b'LKB1\x01\x00', 'expected legacy LKB1')
        meta = json.loads(stream.read(int.from_bytes(header[6:10], 'little')))
    check(meta['backup_id'] == identifier and meta['lkit_version'] == LEGACY['version']
          and meta['landscape_version'] == '0.28.3' and meta['auto'] is False and 'backend' not in meta,
          'wrong legacy backup producer or format')
    old.update(backup=identifier, checksum=digest(path), original=legacy_state())
    durable_save(BEFORE, old)

    result = self_upgrade()
    # v0.6.2 fetches the GitHub release first, then requires a dotted numeric
    # prerelease segment. A network error or any other failure must fail CI.
    reason = 'lkit prerelease versions must carry a numeric segment like v0.2.0-rc.1, got "v0.7.1-rc4"'
    check(result.returncode == 2 and reason in result.stderr,
          f'expected the v0.6.2 rc4 tag rejection, got exit {result.returncode}')
    check(direct_daemon(LEGACY) == daemon, 'rejection replaced the CLI or restarted the daemon')
    print('PASS: v0.6.2 rejected self upgrade --version v0.7.1-rc4 with the numeric-segment error')


def bridge():
    direct_daemon(LEGACY)
    source = BASE / 'bridge-lkit'
    upgrade.verify_release(source, BRIDGE)
    upgrade.deploy(source)
    upgrade.verify_release(CLI, BRIDGE)
    run(CLI, '--non-interactive', 'self', 'install')
    direct_daemon(BRIDGE)
    print('PASS: explicitly installed the pinned v0.7.1-rc2 bridge and restarted its direct daemon')


def released():
    before = direct_daemon(BRIDGE)
    result = self_upgrade()
    check(result.returncode == 0, f'published rc2 self upgrade failed with exit {result.returncode}')
    after = direct_daemon(TARGET)
    check(before[:2] != after[:2] and before[2] != after[2],
          'self upgrade did not replace the executable and restart the daemon')
    print('PASS: v0.7.1-rc2 self upgrade installed the pinned v0.7.1-rc4 CLI and daemon from GitHub')


def candidate():
    direct_daemon(TARGET)
    upgrade.install_candidate()
    run(CLI, '--non-interactive', 'repair', 'service')


def check_stage(stage):
    old = read(BEFORE)
    if stage != 'rebooted':
        router = main_pid(UNIT, ROOT / 'current/landscape-webserver')
        check(BOOT.read_text().strip() == old['boot'] and [router, process_stat(router)[19]] == old['router'],
              'Landscape restarted before the requested reboot')
    path = BACKUPS / (old['backup'] + '.lkb')
    check(path.stat().st_mode & 0o077 == 0 and digest(path) == old['checksum'],
          'original private backup changed')
    run(CLI, 'backup', 'verify', '--backup', old['backup'])
    if stage in ('rejected', 'bridge', 'released'):
        check(legacy_state() == old['original'], 'published CLI changed installation or service state')
        config = KIT / 'config.toml'
        check(config.stat().st_mode & 0o077 == 0 and digest(config) == old['config']
              and digest(ROOT / 'data/landscape.toml') == old['landscape'], 'configuration changed')
    else:
        current = snapshot(legacy=False)
        check(current['cli'] == upgrade.candidate_digest(), 'unexpected candidate binary')
        upgrade.assert_boot_copy()
        for key in ('installation', 'config', 'landscape'):
            check(current[key] == old[key], f'candidate changed {key}')
        if stage == 'candidate':
            durable_save(AFTER, current)
        else:
            before = read(AFTER)
            check(current['boot'] != before['boot'] and current['instance'] != before['instance']
                  and current['transaction'] == before['transaction'], 'unexpected reboot or repair state')
            run(CLI, 'network', 'startup-check')
    print(f'PASS: {stage} service registration, configuration and verified original v0.6.2 backup')


if __name__ == '__main__':
    check(os.geteuid() == 0 and Path('/etc/lkit-qemu-network').is_file()
          and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
          and not os.getenv('LKIT_TERRITORY') and not os.getenv('LKIT_GLOBAL_DIR'),
          'requires disposable QEMU and production paths')
    check([release['tag'] for release in (LEGACY, BRIDGE, TARGET)]
          == ['v0.6.2', 'v0.7.1-rc2', 'v0.7.1-rc4'], 'unexpected JNY-29 release pins')
    os.umask(0o077)
    stage = sys.argv[1]
    if stage != 'rebooted':
        {'rejected': rejected, 'bridge': bridge, 'released': released, 'candidate': candidate}[stage]()
    check_stage(stage)
