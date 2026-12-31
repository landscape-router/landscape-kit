"""Exercise a real ENOSPC during switch preparation on the guest installation disk."""
from contextlib import closing
import os
from pathlib import Path
import sqlite3
import subprocess
import sys

from compat_18 import protection
from compat_19 import switches
from custom_guest import BASE, CLI, LIVE, ROOT, ROUTER, STATE, TX, cli, digest, pid, read
from journey import check, durable_save

SRV = Path('/srv')
RESERVATION = SRV / '.compat-23-reservation'
EVIDENCE = Path('/run/compat-23.json')
DB = ROOT / 'data/landscape_db.sqlite'
MIB = 1024 * 1024


def guard():
    check(Path('/etc/lkit-qemu-network').read_text().strip() == 'Disposable QEMU network acceptance guest'
          and Path('/etc/hostname').read_text().strip() == 'lkit-qemu', 'requires the disposable network guest')
    device = SRV.stat().st_dev
    system = Path('/').stat().st_dev
    check(SRV.is_mount() and not SRV.is_symlink() and Path('/dev/vdb').is_block_device()
          and device == Path('/dev/vdb').stat().st_rdev
          and int(Path('/sys/class/block/vdb/size').read_text()) * 512 == 4096 * MIB
          and device != system and system == Path('/dev/vda').stat().st_rdev == STATE.stat().st_dev
          and ROOT.resolve(strict=True) == ROOT
          and ROOT.stat().st_dev == (ROOT / 'releases').stat().st_dev == DB.stat().st_dev == device,
          'expected a separate /dev/vdb installation disk at /srv and system state on /dev/vda')


def free(path):
    # Root may use the privileged block reserve, but not ext4's internal
    # metadata reserve. The test disk uses normal ext4 (one block per cluster).
    fs = os.statvfs(path)
    internal = int(Path('/sys/fs/ext4/vdb/reserved_clusters').read_text()) if path == SRV else 0
    return (fs.f_bfree - internal) * fs.f_frsize


def preserved(saved):
    with closing(sqlite3.connect(DB.as_uri() + '?mode=ro', uri=True)) as conn:
        check(DB.stat().st_ino == saved['database'] and conn.execute('PRAGMA quick_check').fetchall() == [('ok',)],
              'Landscape database was replaced or failed its SQLite consistency check')
    backup = TX.parent / 'backups' / (saved['backup'] + '.lkb')
    check(digest(backup) == saved['sha256'], 'manual backup changed')
    cli('backup', 'verify', '--backup', saved['backup'])


def exhaust():
    check(not switches() and not EVIDENCE.exists() and not os.path.lexists(ROOT / 'releases/0.28.3'),
          'expected a clean installation before the first switch')
    saved = dict(state=digest(STATE), process=pid(ROUTER), database=DB.stat().st_ino,
                 backup=(BASE / 'journey/backup-id').read_text().strip(),
                 sha256=digest(BASE / 'journey/original.lkb'))
    # Reserve real ext4 blocks without streaming gigabytes into the raw VM image.
    with RESERVATION.open('xb') as file:
        info = os.fstat(file.fileno())
        size = free(SRV) - 8 * MIB
        check(info.st_dev == SRV.stat().st_dev and 1024 * MIB < size < 4096 * MIB,
              'unexpected reservation device or size')
        os.posix_fallocate(file.fileno(), 0, size)
        saved['reservation'] = info.st_ino
    remaining = free(SRV)
    check(0 < remaining <= 12 * MIB and free(STATE) > 1024 * MIB, 'wrong disk under pressure')
    result = subprocess.run([*CLI, '--lang', 'en', 'switch', '--version', '0.28.3'],
                            capture_output=True, timeout=900)
    check(result.returncode == 1 and b'(os error 28)' in result.stderr and free(STATE) > 1024 * MIB,
          f'expected switch ENOSPC on the installation disk, got exit {result.returncode}')
    tx, = switches().values()
    lines = (TX.parent / tx['log_path']).read_text().splitlines()
    phases = [line for line in lines if line.startswith('phase: ')]
    check(tx['phase'] == 'failed' and phases == ['phase: preparing', 'phase: failed']
          and not os.path.lexists(ROOT / tx['install_workspace']) and not os.path.lexists(ROOT / 'releases/0.28.3'),
          'switch did not cleanly fail before stopping Landscape')
    check(digest(STATE) == saved['state'] and pid(ROUTER) == saved['process']
          and LIVE.readlink() == Path('releases/0.28.2'), 'failed switch changed the active installation')
    preserved(saved)
    saved['failed'] = tx['transaction_id']
    durable_save(EVIDENCE, saved)
    print(f"PASS: /srv had {remaining} bytes free, switch {saved['failed']} failed with ENOSPC "
          "before stopping 0.28.2, SQLite and the manual backup are intact")


def release():
    saved = read(EVIDENCE)
    check(RESERVATION.lstat().st_ino == saved['reservation'] and free(SRV) <= 12 * MIB
          and pid(ROUTER) == saved['process'], 'reservation or running service changed during LAN checks')
    RESERVATION.unlink()
    check(free(SRV) > 1024 * MIB, 'installation disk space was not reclaimed')
    print('PASS: released the guest reservation after LAN verification')


def retried():
    saved = read(EVIDENCE)
    records = switches()
    check(records.pop(saved['failed'])['phase'] == 'failed', 'failed transaction was rewritten')
    retry, = records.values()
    check(retry['phase'] == 'committed' and read(STATE)['last_transaction_id'] == retry['transaction_id'],
          'retry did not commit a distinct switch')
    ref = protection(retry, '0.28.2')
    check(ref['backup_id'] != saved['backup'], 'retry reused the manual backup')
    cli('backup', 'verify', '--backup', ref['backup_id'])
    preserved(saved)
    print(f"PASS: switch {retry['transaction_id']} committed 0.28.3 with a new protection backup, "
          "preserving SQLite and the manual backup")


if __name__ == '__main__':
    guard()
    {'exhaust': exhaust, 'release': release, 'retried': retried}[sys.argv[1]]()
