"""JNY-50. Exercise local recovery against the official and CI-built servers."""

from contextlib import closing
import json
import os
from pathlib import Path
import secrets
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request

from compat_18 import protection
from custom_guest import (BASE, BOOT, CLI, DAEMON, LIVE, ROOT, ROUTER, STATE, TX,
                          custom, daemon_pid, digest, pid, read, running)
from journey import Api, check, durable_save


VERSION = '0.29.2'
COMMIT = '62760d36d23e219d5eb4f7b358e8db86ad29760b'
PIN = read(Path(__file__).with_name('compat-releases.json'))[VERSION]
OLD = BASE / 'password'
NEW = BASE / 'compat-50-password'
BINARY = BASE / 'auth-webserver'
ARCHIVE = BASE / 'auth-static.zip'
PACKAGE = BASE / 'auth.lkp'
BEFORE = BASE / 'compat-50-before.json'
AFTER = BASE / 'compat-50-after.json'
DATA = ROOT / 'data'
DB = DATA / 'landscape_db.sqlite'
MIGRATION = 'm20261226_000002_auth_users_and_settings'
SESSION = '/api/v1/system/config/auth/session'


def prepare():
    # The host invokes this inside the guest before start_takeover installs Landscape.
    check(not STATE.exists() and not NEW.exists(), 'expected a fresh guest')
    for path in (OLD, NEW):
        path.write_text('Qa7' + secrets.token_hex(20) + '\n')
        check(path.stat().st_uid == 0 and path.stat().st_mode & 0o777 == 0o600,
              'expected a private password file')


def login(password, *, development=False, booting=False):
    deadline = time.monotonic() + 90
    while True:
        try:
            api = Api('https://127.0.0.1:6443', password, VERSION)
            break
        except OSError:
            if not booting or time.monotonic() >= deadline:
                raise
            time.sleep(1)
    api.assert_web()
    if development:
        session = api.call('GET', SESSION)
        check(session['username'] == 'admin' and session['mode'] == 'local'
              and session['must_change_password'] is False, 'expected the migrated local administrator')
    else:
        check(api.call('GET', '/api/v1/system/config/export')['version'] == VERSION,
              'official administrator cannot access the running configuration')
    return api


def rejected(api, password=None):
    if password is None:
        request = urllib.request.Request(api.address + SESSION, headers={'Authorization': 'Bearer ' + api.token})
        expected = 'auth.invalid_token'
    else:
        body = json.dumps(dict(username='admin', password=password.read_text().rstrip('\n'))).encode()
        request = urllib.request.Request(api.address + '/api/auth/login', body, {'Content-Type': 'application/json'})
        expected = 'auth.invalid_credentials'
    try:
        with api.opener.open(request, timeout=15):
            raise AssertionError(f'expected rejection with {expected}')
    except urllib.error.HTTPError as error:
        with error:
            check(error.code == 401 and json.load(error).get('error_id') == expected,
                  f'expected HTTP 401 with {expected}')


def initialization():
    return dict(database=DB.stat().st_ino, lock=(DATA / 'landscape_init.lock').stat().st_ino,
                seed=digest(DATA / 'landscape_init.toml'), config=digest(DATA / 'landscape.toml'))


def account(*, official=False):
    with closing(sqlite3.connect(DB.as_uri() + '?mode=ro', uri=True)) as db:
        migration = db.execute('SELECT applied_at FROM seaql_migrations WHERE version = ?', (MIGRATION,)).fetchone()
        if official:
            check(migration is None, 'unexpected auth migration on official 0.29.2')
            return
        check(migration is not None, 'auth migration missing')
        source = db.execute("SELECT value FROM system_settings WHERE key = 'auth.bootstrap'").fetchone()
        check(source is not None, 'auth bootstrap setting missing')
        bootstrap = json.loads(source[0])
        check(bootstrap['toml_migrated'] is True and bootstrap['source'] == 'toml',
              'expected one-time migration from the original TOML')
        rows = db.execute('SELECT hex(id), token_version FROM users WHERE username = ? AND is_super_admin = 1 '
                          'AND is_disabled = 0 AND must_change_password = 0', ('admin',)).fetchall()
        check(len(rows) == 1 and db.execute('SELECT count(*) FROM users').fetchone() == (1,),
              'expected exactly one enabled local administrator')
        identity, version = rows[0]
        return dict(identity=identity, version=version, migrated=migration[0])


def continuity():
    return (pid(ROUTER), pid(DAEMON), daemon_pid(), digest(STATE), initialization(),
            set(TX.glob('*.json')), set((TX.parent / 'run/operations').glob('*.json')))


def reset_password(*, supported):
    # Omitting --user exercises Landscape's default selection of the existing administrator.
    result = subprocess.run([*CLI, '--lang', 'en', 'auth', 'reset-password', '--password-file', NEW],
                            stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
    check(all(path.read_bytes().strip() not in result.stdout + result.stderr for path in (OLD, NEW)),
          'password appeared in CLI output')
    if supported:
        check(result.returncode == 0, 'local password reset failed')
    else:
        check(result.returncode == 2 and b'does not support auth reset-password --stdin' in result.stderr,
              'expected the unsupported capability diagnostic and exit 2')


def official():
    check(NEW.is_file() and OLD.read_bytes() != NEW.read_bytes(),
          'expected distinct guest credentials from the pre-install prepare step')
    login(OLD)
    before = continuity()
    account(official=True)
    reset_password(supported=False)
    rejected(login(OLD), NEW)
    account(official=True)
    check(continuity() == before, 'unsupported reset disturbed the original installation')
    durable_save(BEFORE, dict(boot=BOOT.read_text(), initialization=initialization()))
    print('PASS: official 0.29.2 rejected reset with exit 2, original admin and services unchanged')


def package(sha, ui_sha):
    check(digest(BINARY) == sha != PIN['webserver_sha256'], 'expected a distinct CI build')
    check(digest(ARCHIVE) == ui_sha != PIN['static_sha256'], 'expected the matching development UI')
    subprocess.run([*CLI, 'package', 'create', '--binary', BINARY, '--static', ARCHIVE,
                    '--version', VERSION, '--commit', COMMIT, '-o', PACKAGE],
                   check=True, capture_output=True, timeout=300)
    print('PASS: packaged the pinned development server and UI from the same commit')


def deploy():
    status = 1
    try:
        result = subprocess.run([*CLI, *custom(PACKAGE, '--allow-same-version')],
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=210)
        status = result.returncode
    finally:
        durable_save(BASE / 'journey/compat-50-switch.exit', status)
    check(status == 0, 'managed same-version deployment failed')


def deployment(sha, *, rebooted):
    before = read(BEFORE)
    check((BOOT.read_text() != before['boot']) == rebooted and initialization() == before['initialization'],
          'unexpected boot, replaced database or rewritten initialization')
    state = read(STATE)
    tx = read(TX / (state['last_transaction_id'] + '.json'))
    backend = state['assets']['webserver']
    check(tx['operation'] == 'switch' and tx['phase'] == 'committed'
          and tx['from_version'] == tx['target_version'] == state['active_version'] == VERSION
          and LIVE.resolve(strict=True) == ROOT / 'releases' / VERSION
          and backend['sha256'] == sha and backend['commit'] == COMMIT
          and backend['official_verification']['status'] == 'unverified'
          and state['frontend']['origin'] == 'package'
          and state['assets']['static_archive']['sha256'] == digest(LIVE / 'static.zip') == digest(ARCHIVE)
          and (LIVE / 'static/docs/index.html').is_file(),
          'wrong same-version transaction, backend or frontend')
    protection(tx, VERSION)
    running(sha)


def reset(sha):
    deployment(sha, rebooted=False)
    original = login(OLD, development=True)
    before = continuity()
    migrated = account()
    reset_password(supported=True)
    # A fresh login refreshes Landscape's cached auth snapshot before the old
    # session is checked. Never retry a rejected credential or the reset itself.
    fresh = login(NEW, development=True)
    rejected(original)
    rejected(fresh, OLD)
    updated = account()
    check(updated == dict(migrated, version=migrated['version'] + 1), 'unexpected account or token version')
    check(continuity() == before, 'reset restarted services or changed the deployment')
    durable_save(AFTER, dict(account=updated, state=digest(STATE)))
    print('PASS: migrated administrator reset in place, old login and session rejected, services retained')


def rebooted(sha):
    fresh = login(NEW, development=True, booting=True)
    rejected(fresh, OLD)
    deployment(sha, rebooted=True)
    check(read(AFTER) == dict(account=account(), state=digest(STATE)), 'account or deployment changed on reboot')
    OLD.unlink()
    NEW.unlink()
    print('PASS: same administrator and managed build after reboot, only the new password works')


if __name__ == '__main__':
    os.umask(0o077)
    check(os.geteuid() == 0 and Path('/etc/lkit-qemu-network').is_file()
          and Path('/etc/hostname').read_text().strip() == 'lkit-qemu' and Path('/srv').is_mount(),
          'requires the disposable QEMU network guest')
    actions = dict(prepare=prepare, official=official, package=package, deploy=deploy, reset=reset, rebooted=rebooted)
    try:
        actions[sys.argv[1]](*sys.argv[2:])
    except AssertionError as error:
        raise SystemExit(f'JNY-50 {sys.argv[1]}: {error}') from None
    except Exception as error:
        # Exceptions from commands and HTTP/JSON parsing may include sensitive data.
        raise SystemExit(f'JNY-50 {sys.argv[1]}: {type(error).__name__}') from None
