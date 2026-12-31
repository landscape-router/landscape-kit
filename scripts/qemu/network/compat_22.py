"""Synchronize a QMP WAN cut with the production daemon's asset download."""
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

from compat_19 import TARGET, switches
from custom_guest import CLI, LIVE, ROOT, ROUTER, STATE, TX, daemon_pid, pid, read
from journey import check
from socket_guest import OPS, status


def wait_for_download(command):
    deadline = time.monotonic() + 360
    while command.poll() is None and time.monotonic() < deadline:
        for partial in TX.glob('*/target/releases/.install-0.28.3-*.tmp/webserver.download'):
            if partial.stat().st_size:
                tx, = switches().values()
                identifier = tx['transaction_id']
                check(tx['phase'] == 'preparing' and partial.is_relative_to(TX / identifier),
                      'download outside the preparing switch')
                op, = (record for record in map(read, OPS.glob('*.json'))
                       if record['kind'] == 'switch' and record['transaction_id'] == identifier)
                live = status(op['id'])
                check(live['kind'] == 'switch' and live['status'] == 'running'
                      and live['stage'] == 'downloading' and live['current_step'] == 'downloading_binary'
                      and live['target_version'] == '0.28.3' and live['total_bytes'], 'wrong live download')
                return identifier, op['id'], partial, live['total_bytes']
        time.sleep(0.01)
    raise AssertionError('switch ended or timed out before receiving 0.28.3 binary bytes')


def cut_wan(child, carrier, partial, total):
    # Pause the daemon across the SSH/QMP round trip, keeping Landscape
    # running. Resume well before the downloader's 30 s idle timeout.
    deadline = time.monotonic() + 10
    os.kill(child, signal.SIGSTOP)
    try:
        while Path(f'/proc/{child}/stat').read_text().rsplit(')', 1)[1].split()[0] != 'T':
            check(time.monotonic() < deadline, 'could not pause the downloader')
            time.sleep(0.01)
        size = partial.stat().st_size
        check(0 < size < total and carrier.read_text().strip() == '1', 'missed live WAN download')
        print(f'Downloading 0.28.3 binary ({size}/{total} bytes)', flush=True)
        while carrier.read_text().strip() != '0':
            check(time.monotonic() < deadline, 'WAN carrier did not drop during download')
            time.sleep(0.02)
        check(partial.stat().st_size == size, 'download advanced during QMP handshake')
    finally:
        os.kill(child, signal.SIGCONT)


def interrupt():
    before = STATE.read_bytes()
    installed = read(TX / (read(STATE)['last_transaction_id'] + '.json'))
    wan = installed['network_takeover']['plan']['mode']['wan']
    carrier = Path('/sys/class/net') / wan / 'carrier'
    router, child = pid(ROUTER), daemon_pid()
    current = LIVE.readlink()
    backups = set((TX.parent / 'backups').glob('*.lkb'))
    check(not switches() and not os.path.lexists(TARGET), 'expected an uncached first switch')
    # Raw CLI output and private daemon errors stay off the SSH stream.
    with subprocess.Popen([*CLI, '--lang', 'en', 'switch', '--version', '0.28.3'],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as command:
        identifier, operation, partial, total = wait_for_download(command)
        cut_wan(child, carrier, partial, total)
        check(command.wait(timeout=180) == 1, 'interrupted switch must exit 1')

    op = read(OPS / f'{operation}.json')
    check(carrier.read_text().strip() == '0' and status(operation)['current_step'] == 'downloading_binary'
          and op['status'] == 'failed' and op['exit_code'] == 1 and op['transaction_id'] == identifier
          and any(reason in (op['message'] or '') for reason in
                  ('repository request failed', 'network transfer timed out')),
          'missing repository network failure for the interrupted operation')
    tx = switches()[identifier]
    check(tx['phase'] == 'failed' and not tx.get('backup') and not tx.get('systemd_before')
          and set((TX.parent / 'backups').glob('*.lkb')) == backups,
          'download failure did not terminate before backup and service stop')
    check(not any(os.path.lexists(path) for path in (TX / identifier, ROOT / tx['install_workspace'], TARGET)),
          'interrupted switch leaked staging data or published the target release')
    check(STATE.read_bytes() == before and LIVE.readlink() == current
          and pid(ROUTER) == router and daemon_pid() == child,
          'download failure changed the installation or restarted a service')
    print(f'PASS: switch {identifier} failed on repository transfer, cleaned staging and kept 0.28.2 running')


def retried():
    records = switches()
    identifier = read(STATE)['last_transaction_id']
    retry = records.pop(identifier)
    failed, = records.values()
    check(failed['phase'] == 'failed' and retry['phase'] == 'committed' and retry['backup'],
          'expected a separate protected switch after the network failure')
    print(f'PASS: retry {identifier} committed 0.28.3 after WAN recovery')


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu',
          'requires disposable router guest')
    {'interrupt': interrupt, 'retried': retried}[sys.argv[1]]()
