"""JNY-37. Decide from the untouched v0.6.2 archive before booting the target."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tomllib

import compat_31
from compat_14 import CLI, candidate_status, main_pid, run
from compat_20 import EVIDENCE, JOURNEY, VERSION
from compat_31 import IMPORT, target_network
from custom_guest import (BASE, BINARY, BOOT, DAEMON, LIVE, ROOT, STATE, TX,
                          bootstrap_committed, bootstrap_pending, cli, digest, read)
from journey import check


def archive_evidence(nics):
    files = {}
    with (JOURNEY / 'original.lkb').open('rb') as stream:
        stream.seek(1024 * 1024)
        with tarfile.open(fileobj=stream, mode='r|gz') as archive:
            for member in archive:
                name = member.name.removeprefix('./')
                if name in ('landscape_init.toml', 'lkit-interfaces.json'):
                    check(member.isfile() and name not in files, 'ambiguous archive evidence')
                    files[name] = archive.extractfile(member).read()
    init = files['landscape_init.toml']
    config = tomllib.loads(init.decode())
    check(config['version'] == VERSION, 'unexpected archived configuration version')

    # The installation plan is only an independent reference. Never fill in
    # a missing name or MAC from the live system, even on identical hardware.
    sidecar = json.loads(files.get('lkit-interfaces.json', b'[]'))
    bound = {nic['name']: nic['mac'].lower() for nic in sidecar}
    check(len(bound) == len(sidecar), 'duplicate name in the interface sidecar')
    embedded = {}
    for iface in config.get('ifaces', []):
        kind = iface.get('create_dev_type')
        if isinstance(kind, dict):
            kind = kind.get('t')
        name = iface['name']
        if kind != 'no_need_to_create' and name not in bound:
            continue
        check(name not in embedded, 'duplicate physical interface entry')
        values = [iface[key] for key in ('mac', 'mac_addr', 'mac_address') if key in iface]
        check(len(values) <= 1, 'ambiguous embedded MAC')
        mac = values[0].lower() if values and isinstance(values[0], str) else None
        embedded[name] = mac
        if name in bound:
            check(not values or mac == bound[name], 'conflicting archived MACs')
    identities = embedded | bound
    expected = 'import' if identities == nics else 'reject'
    return dict(expected=expected, sidecar=len(bound), embedded=sum(bool(m) for m in embedded.values()),
                init=hashlib.sha256(init).hexdigest())


def source():
    original = compat_31.source()
    legacy = read(EVIDENCE)
    check(legacy['sha256'] == original['sha256'] and legacy['id'] == original['backup'],
          'external backup differs from the v0.6.2 checkpoint')
    evidence = archive_evidence(original['nics'])
    json.dump(dict(evidence, source=original, assets=legacy['assets']), sys.stdout)


def prepare(stage, saved):
    original = saved['source']
    check(stage == saved['expected'] and BOOT.read_text() != original['boot']
          and Path('/srv').is_mount() and not any((TX.parent / 'backups').glob('*.lkb')),
          'expected a fresh target and the predetermined archive outcome')
    check(digest(CLI) == (BASE / 'candidate-lkit.sha256').read_text().strip(),
          'target CLI is not the staged candidate')
    candidate_status()
    main_pid(DAEMON, CLI)
    daemon = int((TX.parent / 'run/bootstrap-v2.pid').read_text())
    check(Path(f'/proc/{daemon}/exe').samefile(CLI), 'wrong daemon for backup installation')
    check(digest(IMPORT) == original['sha256'] and IMPORT.stat().st_mode & 0o077 == 0,
          'expected a private byte-identical external backup')
    details = run(CLI, 'backup', 'show', '--file', IMPORT).splitlines()
    check('backend_status: legacy' in details and f"backup_id: {original['backup']}" in details,
          'candidate did not recognize the original legacy backup')
    cli('backup', 'verify', '--file', IMPORT)
    before = target_network(original['wan'], original['nics'])
    if stage == 'import':
        print('PASS: both archived NIC identities match the blank candidate guest')
        return

    result = subprocess.run([CLI, '--non-interactive', '--lang', 'en', 'restore', '--file', IMPORT,
                             '--install-dir', ROOT, '--yes', '--accept-network-config'],
                            capture_output=True, timeout=300)
    reason = b'cannot verify physical interface identities in this backup'
    check(result.returncode == 1 and reason in result.stderr,
          f'expected the physical identity preflight rejection, got exit {result.returncode}')
    check(digest(IMPORT) == original['sha256'], 'rejected restore modified its input')
    after = target_network(original['wan'], original['nics'])
    for key in before:
        check(before[key] == after[key], f'rejected restore changed target {key}')
    print('PASS: missing physical identity evidence rejected before submission, target network intact')


def imported(stage, saved):
    check(saved['expected'] == 'import' and digest(IMPORT) == saved['source']['sha256'],
          'unexpected bootstrap or changed input')
    tx, = map(read, TX.glob('*.json'))
    guard = tx['network_takeover']
    if stage == 'pending':
        bootstrap_pending(600)
        op, = (op for op in map(read, (TX.parent / 'run/operations').glob('*.json'))
               if op['kind'] == 'bootstrap')
        request = op['bootstrap']
        check(op['transaction_id'] == tx['transaction_id'] and op['status'] == 'awaiting_confirmation'
              and request['source'] == str(IMPORT) and request['sha256'] == saved['source']['sha256']
              and request['network'] == guard['plan'] and guard['boot_id'] == BOOT.read_text().strip(),
              'pending installation does not match the external backup')
        state = read(TX.parent / guard['pending_state'])
    else:
        bootstrap_committed(stage)
        state = read(STATE)
    check(state['last_transaction_id'] == tx['transaction_id']
          and state['active_version'] == tx['target_version'] == VERSION
          and digest(ROOT / 'data/landscape_init.toml') == saved['init'],
          'wrong installation state or rewritten legacy configuration')
    backend = state['assets']['webserver']
    binary = saved['assets'][BINARY]
    static = saved['assets']['static.zip']
    check(backend['official_verification']['status'] == 'unverified'
          and backend['sha256'] == binary['sha256'] == digest(LIVE / BINARY)
          and backend['size'] == binary['size'] and state['assets']['static_archive'] == static
          and state['frontend']['origin'] == 'backup'
          and state['frontend']['asset_sha256'] == static['sha256'] == digest(LIVE / 'static.zip'),
          'legacy bootstrap changed the archived assets or their trust status')
    print(f'PASS: {stage} bootstrap retained the original configuration, backend and frontend')


if __name__ == '__main__':
    action = sys.argv[1]
    if action == 'lease':
        from compat_25 import check_lease
        check_lease(sys.argv[2])
        sys.exit(0)
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu',
          'requires the disposable router guest')
    if action == 'source':
        source()
    else:
        saved = json.load(sys.stdin)
        if action == 'original':
            check(run(CLI, '--version') == 'lkit 0.6.2', 'original host lost the legacy CLI')
            compat_31.rebooted(saved['source'])
        elif action in ('reject', 'import'):
            prepare(action, saved)
        else:
            check(action in ('pending', 'confirmed', 'rebooted'), 'invalid target stage')
            imported(action, saved)
