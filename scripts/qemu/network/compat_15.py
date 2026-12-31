"""JNY-15 and JNY-21 interactive reinit and HTTPS checks from the QEMU LAN."""

import errno
import hashlib
import http.client
import json
import os
from pathlib import Path
import pty
import secrets
import ssl
import subprocess
import sys
import tarfile
import time
import tomllib


BASE = Path('/var/lib/lkit-qemu')
ROOT = Path('/srv/landscape')
DATA = ROOT / 'data'
TERRITORY = Path('/root/.lkit')
STATE = TERRITORY / 'state/install-state.json'
LEGACY = '0.25.0'
ADDRESS = '192.168.10.1'
POOL = ('192.168.10.121', '192.168.10.181')


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def transactions():
    return [json.loads(path.read_text()) for path in (TERRITORY / 'transactions').glob('*.json')]


def interfaces():
    # The bridge can share its member's MAC. Match only physical virtio NICs.
    names = {(nic / 'address').read_text().strip(): nic.name
             for nic in Path('/sys/class/net').iterdir() if (nic / 'device').exists()}
    check(len(names) == 2, 'expected two physical QEMU NICs')
    return names['52:54:00:12:34:01'], names['52:54:00:12:34:02']


def dhcp_pool(config):
    service, = config['dhcpv4_services']
    dhcp = service['config']
    check(service['enable'] and service['iface_name'] == 'br_lan'
          and dhcp['server_ip_addr'] == ADDRESS and dhcp['network_mask'] == 24,
          'unexpected LAN DHCP service')
    return dhcp['ip_range_start'], dhcp['ip_range_end']


def prepare():
    check(ROOT.stat().st_dev == TERRITORY.stat().st_dev, 'legacy install must use the system disk')
    records = transactions()
    check(any(tx['operation'] == 'install' and tx['schema_version'] == 4 and tx['phase'] == 'committed'
              and tx['canonical_install_root'] == str(ROOT) and tx['target_version'] == LEGACY
              and tx['network_takeover'] for tx in records), 'missing committed v0.6.2 takeover')
    help_text = subprocess.check_output(
        [ROOT / 'current/landscape-webserver', 'config', '--help'], text=True)
    seed = DATA / 'landscape_init.toml'
    original = tomllib.loads(seed.read_text())
    # A switch keeps the initial input. The live export in the reinit backup uses VERSION.
    check(original['version'] == LEGACY and original['config']['auth']['admin_user'] != USER
          and dhcp_pool(original) != POOL, 'initial deployment already matches the requested changes')
    if VERSION == LEGACY:
        check('--stdout' in help_text and '--admin-user' not in help_text and '--admin-pass' not in help_text,
              'expected the 0.25.0 config command without credential flags')
    else:
        upgraded = compat_21.upgraded_export(records, json.loads(STATE.read_text()), ROOT,
                                             help_text, BASE / 'password')
        check(dhcp_pool(upgraded) == dhcp_pool(original), 'upgrade changed the original LAN')
    BEFORE.write_text(json.dumps({'state': digest(STATE), 'seed': digest(seed),
                                  'database': (DATA / 'landscape_db.sqlite').stat().st_ino}))
    PASSWORD.write_text('Qa7' + secrets.token_hex(20))
    print(f'PASS: {VERSION} config CLI credential flags checked, original deployment recorded')


def reinit():
    wan, lan = interfaces()
    # Discovery sorts physical names and removes the selected WAN from the LAN list.
    index = sorted((wan, lan)).index(wan) + 1
    dialogue = [
        (b'Select the WAN interface:', str(index)),
        (b'Select the LAN interfaces:', '1'),
        (b'Management IPv4 address', ADDRESS + '/24'),
        (b'LAN DHCP range start', POOL[0]),
        (b'LAN DHCP range end', POOL[1]),
        (b'the database will be rebuilt', 'yes'),
        (b'A protection .lkb backup', 'yes'),
        (b'the reinit commits only after', 'yes'),
    ]
    pid, terminal = pty.fork()
    if pid == 0:
        os.execv('/usr/local/bin/lkit', [
            'lkit', '--lang', 'en', 'reinit', '--admin-user', USER, '--password-file', str(PASSWORD),
        ])
    complete = False
    try:
        pending = b''
        for prompt, answer in dialogue:
            while prompt not in pending:
                chunk = os.read(terminal, 8192)
                check(chunk, 'reinit ended before all expected prompts')
                pending = (pending + chunk)[-16384:]
            pending = pending.split(prompt, 1)[1]
            os.write(terminal, (answer + '\n').encode())
        complete = True
        # Drain the PTY privately. Neither terminal output nor secrets belong in CI logs.
        while os.read(terminal, 8192):
            pass
    except OSError as error:
        if error.errno != errno.EIO:  # Linux PTY EOF
            raise
    finally:
        os.close(terminal)
    code = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
    check(code == 0, f'interactive reinit exited with status {code}')
    check(complete, 'reinit ended before all expected prompts')


def protection(tx, original):
    ref = tx['backup']
    check(not tx['no_backup'] and ref and ref['path'] == f"backups/{ref['backup_id']}.lkb",
          'reinit did not record its protection backup')
    path = TERRITORY / ref['path']
    check(digest(path) == ref['sha256'], 'protection backup digest differs from transaction')
    with path.open('rb') as stream:
        header = stream.read(32)
        metadata = json.loads(stream.read(int.from_bytes(header[6:10], 'little')))
        check(header[:4] == b'LKB1' and metadata['auto'] and metadata['landscape_version'] == VERSION
              and metadata['backup_id'] == ref['backup_id'], 'unexpected protection backup metadata')
        stream.seek(1024 * 1024)
        with tarfile.open(fileobj=stream, mode='r|gz') as archive:
            for member in archive:
                if member.name.removeprefix('./') == 'landscape_init.toml':
                    exported = tomllib.loads(archive.extractfile(member).read().decode())
                    check(exported['version'] == VERSION and dhcp_pool(exported) == dhcp_pool(original),
                          'protection backup omitted the original live DHCP configuration')
                    return
    raise AssertionError('missing configuration export in protection backup')


def deployment(stage):
    records = transactions()
    reinits = [record for record in records if record['operation'] == 'reinit']
    check(len(reinits) == 1, 'expected exactly one reinit transaction')
    tx = reinits[0]
    takeover = tx['network_takeover']
    pending = TERRITORY / takeover['pending_state']
    before = json.loads(BEFORE.read_text())
    check(tx['from_version'] == VERSION and tx['canonical_install_root'] == str(ROOT),
          'reinit used the wrong release or installation')
    if stage == 'pending':
        check(tx['phase'] == 'awaiting_network_confirmation' and digest(STATE) == before['state']
              and takeover['boot_id'] == Path('/proc/sys/kernel/random/boot_id').read_text().strip()
              and takeover['confirmation_deadline'], 'expected an uncommitted network confirmation window')
        operations = [json.loads(path.read_text()) for path in (TERRITORY / 'run/operations').glob('*.json')]
        check(any(op['kind'] == 'reinit' and op.get('transaction_id') == tx['transaction_id']
                  and op['status'] == 'awaiting_confirmation' for op in operations),
              'candidate daemon has no pending operation for this reinit')
        state = json.loads(pending.read_text())
        previous = ROOT / tx['install_workspace'] / 'previous-data'
        seed = previous / 'landscape_init.toml'
        check(digest(seed) == before['seed'] and (previous / 'landscape_db.sqlite').stat().st_ino
              == before['database'], 'original data did not move to the transaction workspace')
        protection(tx, tomllib.loads(seed.read_text()))
        print(f'PASS: original data retained and automatic backup contains the {VERSION} DHCP export')
    else:
        check(tx['phase'] == 'committed' and not pending.exists()
              and all(r['phase'] in ('committed', 'failed', 'rolled_back') for r in records),
              'reinit confirmation did not finish')
        state = json.loads(STATE.read_text())
        if VERSION != LEGACY and stage == 'committed':
            subprocess.run(['/usr/local/bin/lkit', 'backup', 'verify', '--backup', tx['backup']['backup_id']],
                           check=True, capture_output=True, timeout=120)
            print('PASS: reinit protection backup verified after confirmation')
    check(state['last_transaction_id'] == tx['transaction_id'] and state['active_version'] == VERSION
          and state['service']['verified'], 'installation state does not identify this verified reinit')

    wan, lan = interfaces()
    mode = takeover['plan']['mode']
    check(mode['mode'] == 'routed_lan' and mode['wan'] == wan and mode['lan'] == [lan]
          and (mode['dhcp_start'], mode['dhcp_end']) == POOL, 'unexpected reinit network plan')
    seed = DATA / 'landscape_init.toml'
    init = tomllib.loads(seed.read_text())
    auth = init['config']['auth']
    check(init['version'] == VERSION and seed.stat().st_mode & 0o777 == 0o600
          and auth['admin_user'] == USER and auth['admin_pass'] == PASSWORD.read_text()
          and tomllib.loads((DATA / 'landscape.toml').read_text())['auth'] == auth,
          'new initialization or persisted credentials differ')
    ifaces = {item['name']: item for item in init['ifaces']}
    check(set(ifaces) == {wan, lan, 'br_lan'}
          and ifaces[wan]['zone_type'] == 'wan' and ifaces['br_lan']['create_dev_type'] == 'bridge'
          and ifaces[lan]['controller_name'] == 'br_lan' and dhcp_pool(init) == POOL,
          'reinit network configuration differs')
    if VERSION == LEGACY:
        check(all(i['update_at'] == 0 for i in ifaces.values()), 'expected legacy LandscapeInit')
    else:
        compat_21.check_native(init, ifaces, wan, lan)
    check((Path('/sys/class/net/br_lan/brif') / lan).exists() and (DATA / 'landscape_init.lock').is_file(),
          'real LAN bridge membership or initialization lock missing')
    with (DATA / 'landscape_db.sqlite').open('rb') as database:
        check(os.fstat(database.fileno()).st_ino != before['database']
              and database.read(16) == b'SQLite format 3\0', 'expected a newly initialized SQLite database')
    print(f'PASS: {stage} {VERSION} reinit transaction, credentials and LAN, rebuilt SQLite and init lock')


def live(password, original_password_file):
    # Connect from the host across the tap. This disposable router issues its own certificate.
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.check_hostname = False
    context.verify_mode = ssl.CERT_NONE

    def request(method, path, body=None, headers=None, expected=200):
        connection = http.client.HTTPSConnection(ADDRESS, 6443, timeout=10, context=context)
        try:
            connection.request(method, path, body, headers or {})
            response = connection.getresponse()
            check(response.status == expected, f'{path} returned HTTP {response.status}, expected {expected}')
            if expected == 200:
                return json.load(response)['data']
        finally:
            connection.close()

    deadline = time.monotonic() + 120
    while True:
        try:
            login = request('POST', '/api/auth/login', json.dumps({'username': USER, 'password': password}),
                            {'Content-Type': 'application/json'})
            break
        except (OSError, http.client.HTTPException):
            if time.monotonic() >= deadline:
                raise
            time.sleep(2)
    check(login['success'] and login['token'], 'new administrator login failed')
    headers = {'Authorization': 'Bearer ' + login['token']}
    if VERSION != LEGACY:
        compat_21.check_live(request, headers, original_password_file)
    exported = request('GET', '/api/v1/system/config/export', headers=headers)
    config = tomllib.loads(exported['content'])
    check(exported['version'] == config['version'] == VERSION and dhcp_pool(config) == POOL,
          'running export differs from the new LAN plan')
    print(f'PASS: new administrator login and live {VERSION} DHCP export over LAN HTTPS')


if __name__ == '__main__':
    scenario, stage = sys.argv[1:3]
    VERSION = {'15': LEGACY, '21': '0.25.1'}[scenario]
    if scenario == '21':
        import compat_21
    USER = f'reinit{scenario}'
    PASSWORD = BASE / f'compat-{scenario}-password'
    BEFORE = BASE / f'compat-{scenario}-before.json'
    try:
        if stage == 'live':
            live(Path(sys.argv[3]).read_text(), Path(sys.argv[4]))
        else:
            check(Path('/etc/lkit-qemu-network').is_file(), 'expected disposable QEMU guest')
            os.umask(0o077)
            if stage == 'prepare':
                prepare()
            elif stage == 'reinit':
                reinit()
            elif stage in ('pending', 'committed', 'rebooted'):
                deployment(stage)
            else:
                raise ValueError
    except AssertionError as error:
        sys.exit(f'JNY-{scenario} {stage}: {error}')
    except Exception as error:
        # Parser diagnostics can include the source line, including an admin password.
        sys.exit(f'JNY-{scenario} {stage}: {type(error).__name__}')
