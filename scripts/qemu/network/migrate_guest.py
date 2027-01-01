"""JNY-33. Manual Landscape deployment and migration evidence in the disposable guest."""
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tomllib
import zipfile

from compat_14 import main_pid
from custom_guest import BASE, BINARY, CLI, LIVE, ROOT, ROUTER, STATE, TX, api, digest, read
from journey import DOMAIN_A, DOMAIN_B, DOMAIN_LATER, PIN, VERSION, check, durable_save, verify_backup

KIT = TX.parent
OLD = Path('/root/.landscape-router')
APP = Path('/opt/landscape')
UNIT = Path('/etc/systemd/system') / ROUTER
WANTS = UNIT.parent / 'multi-user.target.wants' / ROUTER
WORK = BASE / 'journey'
EVIDENCE = WORK / 'manual.json'
DISK = Path('/srv')


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, timeout=240).stdout


def iface(mac):
    device, = [p for p in Path('/sys/class/net').iterdir() if (p / 'address').read_text().strip() == mac]
    return device.name


def prepare():
    check(not any(os.path.lexists(p) for p in (STATE, ROOT, UNIT, WANTS, OLD, APP)),
          'expected a blank system without a Landscape installation')
    WORK.mkdir(mode=0o700)
    APP.mkdir(parents=True)
    OLD.mkdir()
    # Acquire the actual upstream assets before handing both NICs to Landscape.
    # Release tags may have a leading v. Neither download uses CI credentials.
    for asset, name, sha in [(PIN['webserver_asset'], BINARY, PIN['webserver_sha256']),
                             ('static.zip', 'static.zip', PIN['static_sha256'])]:
        for tag in ('v' + VERSION, VERSION):
            url = f"https://github.com/{PIN['repository']}/releases/download/{tag}/{asset}"
            result = subprocess.run(['curl', '-fsSL', '--retry', '3', '--max-time', '180',
                                     '-o', APP / name, url], capture_output=True, timeout=600)
            if result.returncode == 0:
                break
        check(result.returncode == 0 and digest(APP / name) == sha, f'official {asset} unavailable or changed')
    (APP / BINARY).chmod(0o755)
    with zipfile.ZipFile(APP / 'static.zip') as pages:
        pages.extractall(APP)
    check((APP / 'static/index.html').stat().st_size > 0, 'official frontend missing')

    # Keep the real password out of argv, terminal output and the unit definition.
    placeholder = b'QemuTemporary33'
    config = run(APP / BINARY, 'config', '--admin-user=admin', '--admin-pass=' + placeholder.decode(),
                 '--enable', 'firewall', '--disable', 'nat', '--wan-iface', iface('52:54:00:12:34:01'),
                 '--wan-mode', 'static', '--wan-ip', '10.0.2.15/24', '--wan-gateway', '10.0.2.2',
                 '--lan-iface', 'br_lan', '--lan-member', iface('52:54:00:12:34:02'),
                 '--lan-ip', '192.168.10.1/24', '--lan-dhcp-range', '192.168.10.100-192.168.10.200',
                 '--lan-dhcp-lease', '43200', '--stdout')
    password = (BASE / 'password').read_bytes().rstrip(b'\n')
    check(config.count(placeholder) == 1 and password.isalnum(), 'unexpected guest credential format')
    config = config.replace(placeholder, password)
    check(tomllib.loads(config.decode())['version'] == VERSION, 'wrong manual release')
    (OLD / 'landscape_init.toml').write_bytes(config)
    # The old installer used a plain file at the same path lkit must register.
    UNIT.write_text(f"""[Unit]
Description=Manual Landscape Router
After=network.target

[Service]
ExecStart={APP / BINARY} --config-dir {OLD} --web {APP / 'static'}
User=root
Restart=on-failure
LimitMEMLOCK=infinity

[Install]
WantedBy=multi-user.target
""")
    UNIT.chmod(0o644)
    run('systemctl', 'daemon-reload')
    print(f'PASS: prepared verified official Landscape {VERSION} and a manual systemd unit')


def start():
    run('systemctl', 'unset-environment', 'LANDSCAPE_LOG_TERMINAL')
    run('systemctl', 'mask', '--now', 'firewalld.service', 'systemd-resolved.service',
        'NetworkManager.service', 'systemd-networkd.socket', 'systemd-networkd.service')
    resolver = Path('/etc/resolv.conf')
    resolver.unlink(missing_ok=True)
    resolver.write_text('nameserver 10.0.2.3\n')
    run('systemctl', 'enable', '--now', ROUTER)


def database(directory, changed):
    path = directory / 'landscape_db.sqlite'
    check((directory / 'landscape_init.lock').is_file(), 'Landscape did not initialize')
    with closing(sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)) as db:
        check(db.execute('PRAGMA quick_check').fetchall() == [('ok',)], 'invalid Landscape SQLite')
        rows = db.execute('SELECT name, result_info FROM dns_redirect_rule_configs '
                          'WHERE enable = 1 AND name IN (?, ?, ?)', (DOMAIN_A, DOMAIN_B, DOMAIN_LATER))
        expected = ({DOMAIN_A: ['198.51.100.99'], DOMAIN_LATER: ['198.51.100.88']} if changed else
                    {DOMAIN_A: ['198.51.100.41'], DOMAIN_B: ['198.51.100.42']})
        check({name: json.loads(value) for name, value in rows} == expected, 'SQLite DNS rules differ')
        pool = db.execute('SELECT ip_range_start, ip_range_end, address_lease_time '
                          "FROM dhcp_v4_server_configs WHERE iface_name = 'br_lan' AND enable = 1").fetchall()
        check(pool == [('192.168.10.140', '192.168.10.160', 600 if changed else 1800)],
              'SQLite DHCP pool or lease differs')
    return [path.stat().st_dev, path.stat().st_ino]


def manual(changed):
    check(not os.path.lexists(STATE) and not any(TX.glob('*/pending-install-state.json')),
          'unexpected managed state')
    check(UNIT.is_file() and not UNIT.is_symlink() and WANTS.samefile(UNIT),
          'missing plain manual unit or startup membership')
    process = main_pid(ROUTER, APP / BINARY)
    check(digest(APP / BINARY) == PIN['webserver_sha256'], 'manual binary changed')
    return dict(pid=process, unit=digest(UNIT), seed=digest(OLD / 'landscape_init.toml'),
                index=digest(APP / 'static/index.html'), database=database(OLD, changed))


def baseline():
    before = manual(False)
    check(not any(TX.glob('*.json')) and not any((KIT / 'backups').glob('*.lkb')),
          'manual deployment already has lkit history')
    initial = tomllib.loads((OLD / 'landscape_init.toml').read_text())
    check(all(rule['name'] not in (DOMAIN_A, DOMAIN_B, DOMAIN_LATER) for rule in initial.get('dns_redirects', [])),
          'expected business data created after initialization')
    durable_save(EVIDENCE, before)
    durable_save(WORK / 'readonly.json', api().snapshot())
    run(*CLI, 'self', 'install')
    ROOT.mkdir()
    run('mount', '-o', 'remount,ro', DISK)
    check(os.statvfs(DISK).f_flag & os.ST_RDONLY, 'installation volume is writable')
    print('PASS: active manual service with populated SQLite on /dev/vda, read-only target on /dev/vdb')


def attempt(stage):
    # Publish success to the harness only for the exact expected CLI exit.
    path = WORK / f'migrate-{stage}.exit'
    status = 1
    try:
        result = subprocess.run([*CLI, '--lang', 'en', 'migrate', '--from', OLD,
                                 '--install-dir', ROOT, '--no-probe', '--yes'],
                                capture_output=True, timeout=220)
        expected = 5 if stage == 'readonly' else 0
        check(result.returncode == expected, f'{stage} migration returned {result.returncode}, expected {expected}')
        status = 0
    finally:
        tmp = path.with_suffix('.tmp')
        tmp.write_text(f'{status}\n')
        tmp.replace(path)


def transaction(stage, before):
    failed = stage == 'readonly'
    paths = list(TX.glob('*.json'))
    check(len(paths) == (1 if failed else 2), 'unexpected migration transaction count')
    path, = [p for p in paths if p.stem != before.get('rolled_back')]
    tx = read(path)
    check(tx['transaction_id'] == path.stem and tx['operation'] == 'migrate'
          and tx['target_version'] == VERSION and tx['canonical_install_root'] == str(ROOT)
          and tx['phase'] == ('rolled_back' if failed else 'committed'), 'wrong migration result')
    phases = [line[7:] for line in (KIT / tx['log_path']).read_text().splitlines() if line.startswith('phase: ')]
    ending = ['rolling_back', 'rolled_back'] if failed else ['verifying', 'committed']
    check(phases == ['preparing', 'prepared', 'stopping', 'activating', *ending],
          'migration did not progress through the expected stop and activation phases')
    legacy = tx['legacy_unit']
    check(legacy['unit'] == ROUTER and legacy['file_moved'] and legacy['file_path'] == str(UNIT)
          and legacy['file_sha256'] == before['unit'] and legacy['active'] and legacy['enable_state'] == 'enabled',
          'migration did not capture the running manual unit')
    op, = [record for record in map(read, (KIT / 'run/operations').glob('*.json'))
           if record.get('transaction_id') == path.stem and record['kind'] == 'migrate']
    source = op['migrate']['source']
    check(source['pid'] == before['pid'] and source['source'] == str(OLD) and source['unit'] == ROUTER
          and op['exit_code'] == (5 if failed else 0) and op['status'] == ('failed' if failed else 'succeeded'),
          'daemon receipt does not match the confirmed manual instance')
    if failed:
        check('os error 30' in op['message'], 'migration did not report EROFS')
    ref = tx['backup']
    check(ref['path'] == f"backups/{ref['backup_id']}.lkb" and digest(KIT / ref['path']) == ref['sha256'],
          'invalid migration backup reference')
    run(*CLI, 'backup', 'verify', '--backup', ref['backup_id'])
    verify_backup(WORK, KIT / ref['path'], stage + '.json')
    return tx


def recovered():
    before = read(EVIDENCE)
    tx = transaction('readonly', before)
    after = manual(False)
    check(after['pid'] != before['pid'] and dict(before, pid=after['pid']) == after,
          'rollback did not restart the same manual deployment')
    check(os.statvfs(DISK).f_flag & os.ST_RDONLY and not any(ROOT.iterdir()),
          'rollback left managed files or changed the mount')
    durable_save(EVIDENCE, dict(after, rolled_back=tx['transaction_id'], backup=tx['backup']))
    print('PASS: EROFS after stopping the old instance, exit 5, original unit, startup link and database restored')


def writable():
    before = read(EVIDENCE)
    check(all(before[key] == value for key, value in manual(True).items()), 'manual instance replaced after rollback')
    durable_save(WORK / 'retry.json', api().snapshot())
    run('mount', '-o', 'remount,rw', DISK)
    check(not os.statvfs(DISK).f_flag & os.ST_RDONLY, 'installation volume remains read-only')
    print('PASS: recovered database contains the later DNS and DHCP edits, same target is writable')


def managed(stage):
    before = read(EVIDENCE)
    if stage == 'committed':
        tx = transaction('retry', before)
        check(tx['backup']['backup_id'] != before['backup']['backup_id'], 'retry reused the first backup')
        durable_save(EVIDENCE, dict(before, committed=tx['transaction_id'], state=digest(STATE),
                                    managed_db=database(ROOT / 'data', True)))
        before = read(EVIDENCE)
    tx = read(TX / (before['committed'] + '.json'))
    state = read(STATE)
    check(digest(STATE) == before['state'] and state['last_transaction_id'] == tx['transaction_id']
          and tx['phase'] == 'committed' and state['active_version'] == VERSION
          and state['initialization']['status'] == 'complete' and state['service']['verified']
          and LIVE.readlink() == Path('releases') / VERSION, 'managed installation state differs')
    check(read(TX / (before['rolled_back'] + '.json'))['phase'] == 'rolled_back'
          and digest(KIT / before['backup']['path']) == before['backup']['sha256'],
          'retry lost the original rollback evidence')
    check(UNIT.is_symlink() and WANTS.samefile(UNIT)
          and digest(KIT / tx['legacy_unit']['file_backup']) == before['unit']
          and digest(ROOT / 'service' / ROUTER) == state['service']['definition_sha256'],
          'managed service registration or archived original unit differs')
    process = main_pid(ROUTER, LIVE / BINARY)
    args = Path(f'/proc/{process}/cmdline').read_bytes().split(b'\0')
    check(args[args.index(b'--config-dir') + 1] == bytes(ROOT / 'data')
          and args[args.index(b'--web') + 1] == bytes(LIVE / 'static'),
          'managed service still points at manual files')
    check(digest(LIVE / BINARY) == PIN['webserver_sha256'] == state['assets']['webserver']['sha256']
          and digest(LIVE / 'static/index.html') == before['index']
          and digest(LIVE / 'static.zip') == state['assets']['static_archive']['sha256'],
          'wrong managed binary or frontend')
    check(database(OLD, True) == before['database'] and digest(OLD / 'landscape_init.toml') == before['seed']
          and database(ROOT / 'data', True) == before['managed_db'] != before['database'],
          'expected separate initialized databases with the latest business data')
    print(f'PASS: {stage} managed Landscape {VERSION}, original unit archived, independent SQLite and source intact')


if __name__ == '__main__':
    try:
        check(os.geteuid() == 0 and Path('/etc/lkit-qemu-network').is_file()
              and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
              and DISK.is_mount() and DISK.stat().st_dev == Path('/dev/vdb').stat().st_rdev
              and DISK.stat().st_dev != Path('/').stat().st_dev == Path('/dev/vda').stat().st_rdev,
              'requires the two-disk disposable QEMU network guest')
        os.umask(0o077)
        action, = sys.argv[1:]
        if action in ('readonly', 'retry'):
            attempt(action)
        elif action in ('committed', 'rebooted'):
            managed(action)
        else:
            {'prepare': prepare, 'start': start, 'baseline': baseline,
             'recovered': recovered, 'writable': writable}[action]()
    except AssertionError as error:
        sys.exit(f'JNY-33: {error}')
    except subprocess.CalledProcessError as error:
        sys.exit(f'JNY-33: {action} failed running {error.cmd[0]} (exit {error.returncode})')
    except Exception as error:
        # Parser errors and process arguments can contain private configuration.
        sys.exit(f'JNY-33: {type(error).__name__}')
