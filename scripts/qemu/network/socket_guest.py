"""Exercise the production root socket inside the disposable Debian router."""
from contextlib import contextmanager, closing
from http.client import HTTPConnection, RemoteDisconnected
import fcntl
import json
import os
from pathlib import Path
import select
import signal
import socket
import sys
import time
from uuid import UUID

from custom_guest import (BASE, DAEMON, LIVE, MARKER, STATE, TX, api, cli, daemon_pid,
                          digest, pid, prepare_candidate, read, running, validate_rejection)
from journey import PIN, VERSION, check

ENDPOINT = '/run/lkit/daemon.sock'
OPS = TX.parent / 'run/operations'
JOURNEY = BASE / 'journey'
BACKUP = JOURNEY / 'original.lkb'


class Daemon(HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(self.timeout)
        self.sock.connect(ENDPOINT)


def response(client, expected, error=None):
    with client.getresponse() as stream:
        reply = json.load(stream)
        code = reply.get('error', {}).get('code')
        check(stream.status == expected and code == error, f'HTTP {stream.status} returned {code}')
        return reply


def request(method, route, params=None, *, expected=200, error=None):
    with closing(Daemon('localhost', timeout=120)) as client:
        client.request(method, '/v1' + route, json.dumps(params) if params is not None else None,
                       {'Content-Type': 'application/json'})
        return response(client, expected, error)


@contextmanager
def begin(kind, path):
    size = path.stat().st_size
    uid = request('POST', '/uploads', dict(kind=kind, size=size), expected=201)['upload_id']
    check(str(UUID(uid)) == uid, 'invalid upload ID')
    with closing(Daemon('localhost', timeout=120)) as client:
        client.putrequest('PUT', f'/v1/uploads/{uid}/content')
        client.putheader('Content-Type', 'application/octet-stream')
        client.putheader('Content-Length', str(size))
        client.endheaders()
        yield client, uid


def confirm(kind, approval, **kwargs):
    params = dict(approval, kind=kind)
    uid = params.pop('upload_id')
    return request('POST', f'/uploads/{uid}/apply', params, **kwargs)


def upload(kind, path):
    before = set(OPS.glob('*.json'))
    with begin(kind, path) as (client, uid):
        with path.open('rb') as source:
            client.sock.sendfile(source)
        preview = response(client, 200)
    check(preview['kind'] == kind and preview['version'] == VERSION and preview['upload_id'] == uid
          and preview['sha256'] == digest(path) and preview['size'] == path.stat().st_size,
          'preview does not describe the uploaded file')
    check(request('GET', f'/uploads/{uid}') == preview, 'preview changed')
    approval = dict(upload_id=uid, sha256=preview['sha256'])
    if kind == 'package':
        check(preview['same_version'] and preview['frontend'] == 'package', 'wrong deployment plan')
        approval['allow_same_version'] = True
    else:
        check(preview['backup_id'] == (JOURNEY / 'backup-id').read_text(), 'wrong backup')
    confirm(kind, approval, expected=409, error='confirmation_required')
    check(set(OPS.glob('*.json')) == before, 'upload or unapproved request created a task')
    return dict(approval, authorize_root_execution=True)


def apply(kind, approval):
    op = confirm(kind, approval, expected=202)['operation_id']
    check(str(UUID(op)) == op, 'invalid operation id')
    receipt = read(OPS / f'{op}.json')
    check(receipt['upload']['id'] == approval['upload_id'], 'receipt references a different file')
    check(not (OPS / f".upload-{approval['upload_id']}.part").exists(), 'upload retained after submit')
    print(f"PASS: {kind} upload {approval['upload_id']} accepted as {op}", flush=True)
    return op


def status(op):
    result = request('GET', f'/operations/{op}')
    check(result['operation_id'] == op, 'wrong operation')
    return result


def wait(op, kind, expected, code=0):
    deadline = time.monotonic() + 165
    while True:
        result = status(op)
        check(result['kind'] == kind, f'unexpected operation kind for {op}')
        state = result['status']
        if state == expected:
            check(result['exit_code'] == code, f'{op} unexpected exit code')
            check(not (OPS / f'{op}.pkg').exists(), f'{op} leaked queue input')
            return result
        check(state in ('queued', 'running', 'recovering', 'awaiting_confirmation')
              and time.monotonic() < deadline, f"{op} expected {expected}, got {state} at {result['stage']}")
        time.sleep(0.3)


def transaction(op):
    receipt = read(OPS / f'{op}.json')
    tx = read(TX / (receipt['transaction_id'] + '.json'))
    check(tx['transaction_id'] == receipt['transaction_id'] and tx['backup'], 'missing protected transaction')
    return tx


def restart_during_upload():
    supervisor, child = pid(DAEMON), daemon_pid()
    with begin('backup', BACKUP) as (client, uid):
        with BACKUP.open('rb') as source:
            client.send(source.read(4096))
        partial = OPS / f'.upload-{uid}.part'
        check(partial.is_file(), 'partial upload not staged')
        request('GET', f'/uploads/{uid}', expected=503, error='busy')
        fd = os.pidfd_open(child)
        try:
            check(daemon_pid() == child, 'daemon changed before interruption')
            exited = select.poll()
            exited.register(fd, select.POLLIN)
            signal.pidfd_send_signal(fd, signal.SIGKILL)
            check(exited.poll(10000), 'daemon did not exit')
        finally:
            os.close(fd)
    deadline = time.monotonic() + 45
    while True:
        try:
            request('GET', '/info')
            break
        except (FileNotFoundError, ConnectionRefusedError, ConnectionResetError, RemoteDisconnected):
            check(time.monotonic() < deadline, 'daemon socket did not return')
            time.sleep(0.25)
    check(pid(DAEMON) == supervisor and daemon_pid() != child, 'supervisor did not replace daemon')
    request('GET', f'/uploads/{uid}', expected=404, error='upload_unavailable')
    check(not partial.exists(), 'partial upload survived restart')


def packages():
    prepare_candidate()
    baseline, index = read(STATE), digest(LIVE / 'static/index.html')
    invalid = BASE / 'fails-at-start.lkp'
    cli('package', 'create', '--binary', '/usr/bin/false', '--version', VERSION,
        '--static', BASE / 'pages', '-o', invalid)
    failed = apply('package', upload('package', invalid))
    result = wait(failed, 'custom', 'failed', 5)
    tx = transaction(failed)
    phases = [line[7:] for line in (TX.parent / tx['log_path']).read_text().splitlines()
              if line.startswith('phase: ')]
    validate_rejection(tx, phases, result['exit_code'], VERSION)
    running(PIN['webserver_sha256'])
    check(read(STATE)['last_transaction_id'] == baseline['last_transaction_id']
          and digest(LIVE / 'static/index.html') == index
          and not (LIVE / 'static/candidate.txt').exists(), 'failed deployment changed installation')
    api().assert_web()
    print('PASS: socket deployment failed during activation and restored the working release', flush=True)

    approval = upload('package', BASE / 'candidate.lkp')
    # Hold the same lock as a concurrent installation so the worker cannot
    # claim the durable task until we have observed the replacement daemon.
    with (OPS.parent / 'install.lock').open('rb') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        op = apply('package', approval)
        check(status(op)['status'] == 'queued', 'task ran despite installation lock')
        restart_during_upload()
        check(apply('package', approval) == op and status(op)['status'] == 'queued',
              'retry did not return the original queued task')
        check(digest(OPS / f'{op}.pkg') == approval['sha256'], 'queued input lost across crash')
    wait(op, 'custom', 'succeeded')
    state, tx = read(STATE), transaction(op)
    check(tx['phase'] == 'committed' and state['last_transaction_id'] == tx['transaction_id']
          and state['active_version'] == VERSION and state['frontend']['origin'] == 'package',
          'wrong committed package')
    running(digest(BASE / 'candidate'))
    client = api()
    check(client.call('GET', '/api/v1/system/config/export')['version'] == VERSION, 'wrong live version')
    with client.opener.open(client.address + '/', timeout=15) as page:
        check(page.read() == MARKER, 'wrong frontend served after deployment')
    print('PASS: daemon restart discarded partial backup, preserved package and served the confirmed build')


def restore():
    approval = upload('backup', BACKUP)
    op = apply('backup', approval)
    pending = wait(op, 'restore', 'awaiting_confirmation')
    tx = transaction(op)
    check(tx['phase'] == 'awaiting_network_confirmation' and pending['confirmation_deadline']
          and tx['restore_backup']['sha256'] == approval['sha256'], 'wrong pending restore')
    check(pending['backup_id'] == (JOURNEY / 'backup-id').read_text(), 'restored another backup')
    check(not (TX.parent / 'backups' / (pending['backup_id'] + '.lkb')).exists(),
          'uploaded backup unexpectedly entered the catalog')
    check(apply('backup', approval) == op, 'restore retry created another task')
    (JOURNEY / 'socket-restore-id').write_text(op)
    print('PASS: uploaded external backup awaits network confirmation')


def finish(action):
    op = (JOURNEY / 'socket-restore-id').read_text()
    if action == 'timeout':
        wait(op, 'restore', 'failed', 5)
        check(transaction(op)['phase'] == 'rolled_back', 'wrong expired restore')
        return
    decision = request('POST', f'/operations/{op}/confirm', {}, expected=202)['operation_id']
    wait(decision, 'network_confirm', 'succeeded')
    wait(op, 'restore', 'succeeded')
    tx = transaction(op)
    check(tx['phase'] == 'committed' and tx['transaction_id'] == read(STATE)['last_transaction_id'],
          'confirmed another restore')
    running(PIN['webserver_sha256'])
    check(not (LIVE / 'static/candidate.txt').exists(), 'package page survived restore')
    print('PASS: socket confirmation committed the uploaded backup and restored the original build')


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu',
          'requires disposable router guest')
    action = sys.argv[1]
    if action in ('confirm', 'timeout'):
        finish(action)
    else:
        {'packages': packages, 'restore': restore}[action]()
